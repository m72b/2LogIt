//! Media tracking logic, independent of WinRT and Win32 (unit-tested with a
//! fake OS and fake sessions).
//!
//! Inputs: the full list of Windows media-controls sessions (re-read after
//! every notification), local player processes (from the application
//! tracker), the MPC web interface (polled only while it is switched on and
//! an MPC process runs), settings, sleep and resume.
//!
//! Rules (ADR 0005):
//! * A **track** is one media-controls session or one player process. Its
//!   current item and play state give a **watch** (one item on one track).
//! * Only **playing** time is recorded: every stretch of playing is one
//!   `media_playback` span; pausing ends it (`paused`), resuming starts a new
//!   one. Another item ends it (`superseded`), the session going away
//!   `stopped`, the player exiting `exited` (exact exit time), sleep
//!   `sleep`, a setting switched off `user_edit`.
//! * **Minimum 30 s**: nothing is stored until a watch has played 30 s in
//!   total; its earlier stretches are then emitted with their real times.
//!   Watches that end below 30 s leave no trace, except movies and episodes
//!   from a server or the Stremio add-on, which count from 1 s.
//! * **One source per playback**: a player process is ignored while a
//!   media-controls session of the same app reports an item (the session
//!   knows play / pause and the current item). Without one, the MPC web
//!   interface (if on and reachable) gives item and state; otherwise the
//!   file from the command line is assumed to play while the process runs
//!   (confidence `estimated`). A media-controls session is ignored while a
//!   server or the Stremio add-on reports the same playback (ADR 0013).
//! * Video playing in an app (any track, also before 30 s) is reported to
//!   the application tracker, which never applies idle to that app.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use twologit_core::config::MediaConfig;
use twologit_core::query::{MediaNowPlaying, MediaStatus, MediaType};
use twologit_core::{
    ActivityKind, Confidence, EndReason, MetaKey, ProviderEvent, SharedSink, SourceId, SourceKind,
    SpanKey, SpanStart, SubjectKind, TrackingMethod, TzOffsetMin, UtcMillis,
};

use super::classify::{self, MediaItem, OpenedFile, SessionMedia};
use crate::apps::ProcId;

/// Source of media-controls spans.
pub const SOURCE_CONTROLS: &str = "windows.media";
pub const SOURCE_CONTROLS_NAME: &str = "Windows media controls";
/// Source of local-player spans (command line, MPC web interface).
pub const SOURCE_PLAYERS: &str = "windows.media.players";
pub const SOURCE_PLAYERS_NAME: &str = "Local video players";
/// A watch counts once it has played this long.
pub const MIN_PLAY_MS: i64 = 30_000;
/// A movie or episode a server names exactly counts from here when it ends.
const MIN_NAMED_PLAY_MS: i64 = 1_000;
/// MPC web interface poll interval (only while it is on and MPC runs).
pub const MPC_POLL_MS: i64 = 5_000;
/// Stretches held per uncounted watch (rapid pause / play).
const MAX_HELD: usize = 256;

/// A media-controls session's playback status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlayStatus {
    #[default]
    Closed,
    Opened,
    /// Between items; the previous state is kept.
    Changing,
    Stopped,
    Playing,
    Paused,
}

/// One media-controls session as reported (in memory).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionInfo {
    /// Stable for the session's lifetime (assigned by the backend).
    pub id: u64,
    /// `SourceAppUserModelId` (mapped to an application key, never stored
    /// as is).
    pub app_id: String,
    pub status: PlayStatus,
    pub media: SessionMedia,
}

/// MPC web interface play state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebState {
    /// No file open.
    Idle,
    Stopped,
    Paused,
    Playing,
}

/// What MPC's web interface reports (in memory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebStatus {
    pub state: WebState,
    pub file: Option<OpenedFile>,
    pub length_ms: Option<u64>,
}

/// The OS calls the media tracker needs.
pub trait MediaOs {
    fn now_ms(&self) -> UtcMillis;
    fn tz_offset_min(&self) -> TzOffsetMin;
    /// The video file a player process was started with (in memory only).
    fn player_file(&mut self, proc: ProcId) -> Option<OpenedFile>;
    /// MPC's web interface on 127.0.0.1:`port`; `None` if unreachable.
    fn mpc_web(&mut self, port: u16) -> Option<WebStatus>;
    /// Milliseconds since the last keyboard/mouse input.
    fn idle_ms(&self) -> u64;
    /// Some app runs full screen (a video player, a game, a presentation).
    fn fullscreen(&self) -> bool;
}

/// Idle check interval while a command-line watch plays.
pub const ESTIMATED_IDLE_CHECK_MS: i64 = 30_000;
/// Check interval while a command-line watch is paused by idle.
pub const ESTIMATED_RESUME_CHECK_MS: i64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TrackId {
    Session(u64),
    Player(ProcId),
    /// A media server session (Feature 7b), interned id.
    Remote(u64),
}

/// One playback session reported by a media server (Jellyfin, Plex) or the
/// Stremio addon (Feature 7b): already filtered to the signed-in account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteSession {
    /// The server's session key (unique per server while it plays).
    pub key: String,
    pub item: MediaItem,
    pub playing: bool,
    /// Playback device label (`Living Room TV (Jellyfin Android TV)`).
    pub device: Option<String>,
}

struct RemoteTrack {
    source: SourceId,
    source_name: String,
    detection: &'static str,
    session: RemoteSession,
}

struct SessionTrack {
    app: Option<String>,
    item: Option<MediaItem>,
    status: PlayStatus,
}

struct PlayerTrack {
    exe_key: String,
    /// `None` until read (reading waits until local players are on).
    file_item: Option<Option<MediaItem>>,
    /// From the MPC web interface: (item, playing).
    web: Option<(Option<MediaItem>, bool)>,
}

struct Desired {
    item: MediaItem,
    playing: bool,
    source: SourceId,
    source_name: String,
    app: Option<String>,
    device: Option<String>,
    confidence: Confidence,
    detection: &'static str,
}

struct Watch {
    item: MediaItem,
    source: SourceId,
    source_name: String,
    app: Option<String>,
    device: Option<String>,
    confidence: Confidence,
    detection: &'static str,
    /// Playing time of closed stretches.
    played_ms: i64,
    /// Closed stretches before the watch counted.
    held: Vec<(UtcMillis, UtcMillis)>,
    /// Start of the stretch playing now.
    seg_start: Option<UtcMillis>,
    counted: bool,
    /// Local key of the open span.
    span: Option<u64>,
    /// End of the last closed stretch (a new one never starts before it).
    last_end: UtcMillis,
    /// A command-line watch stopped because the user is idle (it resumes
    /// when input returns).
    idle_paused: bool,
    /// A command-line watch reached the item's known length.
    capped: bool,
    /// Its song cover was asked for (once per watch).
    cover_asked: bool,
}

/// A song cover the media thread should read now: the music item of
/// media-controls session `session` counted and is playing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverRequest {
    pub session: u64,
    /// `music_track` key of the item.
    pub key: String,
    /// Its album as reported and the album's owner.
    pub release: twologit_core::cover::CoverRelease,
    /// Application key of the session.
    pub app: String,
}

impl Watch {
    fn estimated(&self) -> bool {
        self.confidence == Confidence::Estimated
    }

    fn length_ms(&self) -> Option<i64> {
        match self.item.metadata.get(MetaKey::MediaLengthMs) {
            Some(twologit_core::MetaValue::Count(n)) => i64::try_from(*n).ok().filter(|n| *n > 0),
            _ => None,
        }
    }
}

impl Watch {
    fn played_until(&self, now: UtcMillis) -> i64 {
        self.played_ms
            .saturating_add(self.seg_start.map_or(0, |s| now.saturating_sub(s).max(0)))
    }
}

type VideoHook = Box<dyn FnMut(Vec<String>) + Send>;

pub struct MediaTracker<O: MediaOs> {
    os: O,
    sink: SharedSink,
    controls: SourceId,
    players_source: SourceId,
    registered: HashSet<String>,
    settings: MediaConfig,
    sessions: HashMap<u64, SessionTrack>,
    players: HashMap<ProcId, PlayerTrack>,
    watches: HashMap<TrackId, Watch>,
    remotes: HashMap<u64, RemoteTrack>,
    remote_ids: HashMap<(String, String), u64>,
    next_remote: u64,
    next_span: u64,
    suspended: bool,
    /// (kind, key) of open spans: one open span per item at a time, across
    /// sources (the same playback seen by a media server and by Windows'
    /// media controls is recorded once; the database allows one per source).
    open_subjects: HashSet<(SubjectKind, String)>,
    video_apps: Vec<String>,
    video_hook: Option<VideoHook>,
    mpc_poll_at: Option<UtcMillis>,
    mpc_reachable: Option<bool>,
    backend_active: bool,
    backend_error: Option<String>,
    status: Arc<Mutex<MediaStatus>>,
    /// Application keys the user excluded: nothing is recorded for them.
    excluded: HashSet<String>,
    idle_threshold_ms: i64,
    /// Next idle check for command-line watches.
    idle_check_at: Option<UtcMillis>,
    /// Last check that saw full screen while there was no input: an idle
    /// end is never backdated before it.
    fullscreen_seen: Option<UtcMillis>,
    /// Song covers to read (see [`MediaTracker::take_cover_requests`]).
    cover_requests: Vec<CoverRequest>,
}

impl<O: MediaOs> MediaTracker<O> {
    pub fn new(
        os: O,
        sink: SharedSink,
        settings: MediaConfig,
        status: Arc<Mutex<MediaStatus>>,
    ) -> Self {
        Self {
            os,
            sink,
            controls: SourceId::new(SOURCE_CONTROLS).expect("valid source id"),
            players_source: SourceId::new(SOURCE_PLAYERS).expect("valid source id"),
            registered: HashSet::new(),
            settings,
            sessions: HashMap::new(),
            players: HashMap::new(),
            watches: HashMap::new(),
            remotes: HashMap::new(),
            remote_ids: HashMap::new(),
            next_remote: 0,
            next_span: 0,
            suspended: false,
            open_subjects: HashSet::new(),
            video_apps: Vec::new(),
            video_hook: None,
            mpc_poll_at: None,
            mpc_reachable: None,
            backend_active: false,
            backend_error: None,
            status,
            excluded: HashSet::new(),
            idle_threshold_ms: i64::from(twologit_core::config::DEFAULT_IDLE_THRESHOLD_SECS) * 1000,
            idle_check_at: None,
            fullscreen_seen: None,
            cover_requests: Vec::new(),
        }
    }

    /// Song covers to read now. One request per watch: a music item of a
    /// media-controls session that counted (30 s) and still plays, while
    /// song covers and the media controls are on. Excluded apps have no
    /// watches, so they never ask.
    pub fn take_cover_requests(&mut self) -> Vec<CoverRequest> {
        std::mem::take(&mut self.cover_requests)
    }

    fn collect_cover_requests(&mut self) {
        if !(self.settings.song_covers && self.settings.media_controls) || self.suspended {
            return;
        }
        for (id, w) in self.watches.iter_mut() {
            let TrackId::Session(session) = *id else {
                continue;
            };
            let playing_now = self
                .sessions
                .get(&session)
                .is_some_and(|s| s.status == PlayStatus::Playing);
            if w.cover_asked
                || !w.counted
                || w.seg_start.is_none()
                || !playing_now
                || w.item.media_type != MediaType::Music
                || w.item.subject.kind != SubjectKind::MusicTrack
            {
                continue;
            }
            let Some(app) = w.app.clone() else { continue };
            if self.excluded.contains(&app) {
                continue;
            }
            w.cover_asked = true;
            self.cover_requests.push(CoverRequest {
                session,
                key: w.item.subject.canonical_key.clone(),
                release: classify::release_of(&w.item),
                app,
            });
        }
    }

    /// The user's idle threshold (applies to command-line watches).
    pub fn set_idle_threshold(&mut self, secs: u32) {
        self.idle_threshold_ms = i64::from(secs.max(1)) * 1000;
        let now = self.os.now_ms();
        if self.idle_check_at.is_some() {
            self.idle_check_at = Some(now);
        }
        self.on_timer();
    }

    /// Excluded applications (lowercase keys) at start-up.
    pub fn set_excluded_apps(&mut self, keys: impl IntoIterator<Item = String>) {
        self.excluded = keys.into_iter().map(|k| k.trim().to_lowercase()).collect();
        let now = self.os.now_ms();
        self.reconcile(now, EndReason::UserEdit);
    }

    /// The user excluded (or re-included) the application `key`: its media
    /// spans end at once (`user_edit`) and nothing more is recorded.
    pub fn set_app_excluded(&mut self, key: &str, excluded: bool) {
        let key = key.trim().to_lowercase();
        if excluded {
            self.excluded.insert(key);
        } else {
            self.excluded.remove(&key);
        }
        let now = self.os.now_ms();
        self.reconcile(now, EndReason::UserEdit);
    }

    fn app_excluded(&self, app: Option<&str>) -> bool {
        app.is_some_and(|a| self.excluded.contains(a))
    }

    /// Called with the app keys playing video whenever that set changes.
    pub fn set_video_hook(&mut self, hook: VideoHook) {
        self.video_hook = Some(hook);
    }

    pub fn settings(&self) -> &MediaConfig {
        &self.settings
    }

    /// Whether the media-controls backend runs (for the status).
    pub fn set_backend_state(&mut self, active: bool, error: Option<String>) {
        self.backend_active = active;
        self.backend_error = error;
        if !active {
            self.sessions.clear();
        }
        let now = self.os.now_ms();
        self.reconcile(now, EndReason::Stopped);
    }

    // ------------------------------------------------------------ inputs

    /// The full current list of media-controls sessions.
    pub fn sessions_changed(&mut self, list: Vec<SessionInfo>) {
        let now = self.os.now_ms();
        let mut sessions = HashMap::new();
        for info in list {
            let app = classify::app_key(&info.app_id);
            let item = classify::classify_session(&info.media, app.as_deref());
            sessions.insert(
                info.id,
                SessionTrack {
                    app,
                    item,
                    status: info.status,
                },
            );
        }
        self.sessions = sessions;
        self.reconcile(now, EndReason::Stopped);
    }

    /// The full current list of sessions of one media server (live source
    /// `source`, e.g. `jellyfin.3`); an empty list ends them all.
    pub fn remote_changed(
        &mut self,
        source: &str,
        source_name: &str,
        detection: &'static str,
        sessions: Vec<RemoteSession>,
    ) {
        let Ok(source_id) = SourceId::new(source) else {
            return;
        };
        let keys: HashSet<String> = sessions.iter().map(|s| s.key.clone()).collect();
        let gone: Vec<(String, String)> = self
            .remote_ids
            .keys()
            .filter(|(src, key)| src == source && !keys.contains(key))
            .cloned()
            .collect();
        for k in gone {
            if let Some(id) = self.remote_ids.remove(&k) {
                self.remotes.remove(&id);
            }
        }
        for session in sessions {
            let slot = (source.to_owned(), session.key.clone());
            let id = match self.remote_ids.get(&slot) {
                Some(id) => *id,
                None => {
                    self.next_remote += 1;
                    self.remote_ids.insert(slot, self.next_remote);
                    self.next_remote
                }
            };
            self.remotes.insert(
                id,
                RemoteTrack {
                    source: source_id.clone(),
                    source_name: source_name.to_owned(),
                    detection,
                    session,
                },
            );
        }
        let now = self.os.now_ms();
        self.reconcile(now, EndReason::Stopped);
    }

    pub fn player_started(&mut self, exe_key: &str, proc: ProcId) {
        if self.players.contains_key(&proc) {
            return;
        }
        let mut track = PlayerTrack {
            exe_key: exe_key.to_owned(),
            file_item: None,
            web: None,
        };
        if self.settings.local_players {
            track.file_item = Some(self.read_file(proc));
        }
        self.players.insert(proc, track);
        let now = self.os.now_ms();
        self.schedule_mpc(now);
        self.reconcile(now, EndReason::Superseded);
    }

    pub fn player_exited(&mut self, proc: ProcId, at_ms: UtcMillis) {
        if self.players.remove(&proc).is_none() {
            return;
        }
        self.finish(TrackId::Player(proc), at_ms, EndReason::Exited);
        let now = self.os.now_ms();
        self.schedule_mpc(now);
        self.reconcile(now, EndReason::Stopped);
    }

    pub fn set_settings(&mut self, settings: MediaConfig) {
        let web_changed = settings.mpc_web != self.settings.mpc_web
            || settings.mpc_web_port != self.settings.mpc_web_port;
        self.settings = settings;
        if !settings.song_covers {
            self.cover_requests.clear();
        }
        if web_changed {
            self.mpc_reachable = None;
            self.mpc_poll_at = None;
            for p in self.players.values_mut() {
                p.web = None;
            }
        }
        if self.settings.local_players {
            let unread: Vec<ProcId> = self
                .players
                .iter()
                .filter(|(_, p)| p.file_item.is_none())
                .map(|(id, _)| *id)
                .collect();
            for proc in unread {
                let item = self.read_file(proc);
                if let Some(p) = self.players.get_mut(&proc) {
                    p.file_item = Some(item);
                }
            }
        }
        let now = self.os.now_ms();
        self.schedule_mpc(now);
        if web_changed && self.mpc_poll_at.is_some() {
            self.mpc_poll_at = Some(now);
        }
        self.reconcile(now, EndReason::UserEdit);
        self.on_timer();
    }

    /// End everything at `at_ms` (reason `sleep`) and pause until resume.
    pub fn suspend(&mut self, at_ms: UtcMillis) {
        self.pause(at_ms, EndReason::Sleep);
    }

    /// End everything at `at_ms` and record nothing until resume.
    pub fn pause(&mut self, at_ms: UtcMillis, reason: EndReason) {
        if self.suspended {
            return;
        }
        let ids: Vec<TrackId> = self.watches.keys().copied().collect();
        for id in ids {
            self.finish(id, at_ms, reason);
        }
        self.suspended = true;
        if reason == EndReason::Sleep {
            // Server sessions are re-sent after the resume (reconnect /
            // refresh). During the user's pause the servers stay connected
            // and only report changes, so what they said last is kept.
            self.remotes.clear();
            self.remote_ids.clear();
        }
        self.mpc_poll_at = None;
        self.publish();
    }

    /// Back from sleep; the caller re-reads the sessions afterwards.
    pub fn resume(&mut self, at_ms: UtcMillis) {
        if !self.suspended {
            return;
        }
        self.suspended = false;
        self.schedule_mpc(at_ms);
        self.reconcile(at_ms, EndReason::Stopped);
    }

    /// Milliseconds until the next timer (30 s threshold, MPC poll).
    pub fn next_wake_in_ms(&self) -> Option<u64> {
        let now = self.os.now_ms();
        self.watches
            .values()
            .filter(|w| !w.counted)
            .filter_map(|w| {
                w.seg_start
                    .map(|s| s.saturating_add(MIN_PLAY_MS - w.played_ms))
            })
            .chain(self.mpc_poll_at)
            .chain(self.idle_check_at)
            .chain(self.watches.values().filter_map(Self::cap_at))
            .min()
            .map(|at| at.saturating_sub(now).max(0) as u64)
    }

    /// Run the due timers.
    pub fn on_timer(&mut self) {
        let now = self.os.now_ms();
        if self.mpc_poll_at.is_some_and(|at| at <= now) {
            self.poll_mpc(now);
        }
        self.cap_due(now);
        if self.idle_check_at.is_some_and(|at| at <= now) {
            self.idle_check(now);
        }
        self.count_due(now);
        self.retry_blocked(now);
        self.schedule_idle_check(now);
        self.collect_cover_requests();
        self.publish();
    }

    // ------------------------------------------------------------ estimated

    /// When a playing command-line watch reaches the item's known length.
    fn cap_at(w: &Watch) -> Option<UtcMillis> {
        let (start, len) = (w.seg_start?, w.length_ms()?);
        (w.estimated() && !w.capped).then(|| start.saturating_add(len - w.played_ms))
    }

    /// Command-line watches never play longer than the item's length.
    fn cap_due(&mut self, now: UtcMillis) {
        let ids: Vec<TrackId> = self
            .watches
            .iter()
            .filter(|(_, w)| Self::cap_at(w).is_some_and(|at| at <= now))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(mut w) = self.watches.remove(&id) {
                let at = Self::cap_at(&w).unwrap_or(now);
                self.count_if_due(&mut w, at);
                self.close_stretch(&mut w, at, EndReason::Stopped);
                w.capped = true;
                self.watches.insert(id, w);
            }
        }
    }

    /// Command-line watches (no play state known) count only while the
    /// user is not idle, unless something runs full screen: an idle user
    /// ends the stretch at the last input (`idle`, never before the last
    /// check that saw full screen); input coming back starts a new stretch
    /// at that input, in the same watch.
    fn idle_check(&mut self, now: UtcMillis) {
        self.idle_check_at = None;
        let idle_ms = i64::try_from(self.os.idle_ms()).unwrap_or(i64::MAX);
        let idle = idle_ms >= self.idle_threshold_ms;
        let fullscreen = idle && self.os.fullscreen();
        if fullscreen {
            self.fullscreen_seen = Some(now);
        }
        let last_input = now.saturating_sub(idle_ms);
        let ids: Vec<TrackId> = self
            .watches
            .iter()
            .filter(|(_, w)| w.estimated() && !w.capped)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let Some(mut w) = self.watches.remove(&id) else {
                continue;
            };
            if idle && !fullscreen && w.seg_start.is_some() {
                let at = last_input.max(self.fullscreen_seen.unwrap_or(i64::MIN));
                self.count_if_due(&mut w, at);
                self.close_stretch(&mut w, at, EndReason::Idle);
                w.idle_paused = true;
            } else if !idle && w.idle_paused {
                w.idle_paused = false;
                let at = last_input.max(w.last_end).min(now);
                w.seg_start = Some(at);
                if w.counted {
                    self.open_span(&mut w, at);
                }
            }
            self.watches.insert(id, w);
        }
        self.count_due(now);
    }

    fn schedule_idle_check(&mut self, now: UtcMillis) {
        let playing = self
            .watches
            .values()
            .any(|w| w.estimated() && !w.capped && w.seg_start.is_some());
        let waiting = self
            .watches
            .values()
            .any(|w| w.estimated() && w.idle_paused);
        let interval = if playing {
            Some(ESTIMATED_IDLE_CHECK_MS)
        } else if waiting {
            Some(ESTIMATED_RESUME_CHECK_MS)
        } else {
            None
        };
        match interval {
            None => self.idle_check_at = None,
            Some(i) => {
                let due = now + i;
                if self.idle_check_at.is_none_or(|at| at > due) {
                    self.idle_check_at = Some(due);
                }
            }
        }
    }

    // ------------------------------------------------------------ players

    fn read_file(&mut self, proc: ProcId) -> Option<MediaItem> {
        let file = self.os.player_file(proc)?;
        classify::classify_file(&file)
    }

    fn mpc_target(&self) -> Option<ProcId> {
        self.players
            .iter()
            .filter(|(_, p)| classify::is_mpc(&p.exe_key))
            .min_by_key(|(id, _)| (id.created_ms, id.pid))
            .map(|(id, _)| *id)
    }

    fn schedule_mpc(&mut self, now: UtcMillis) {
        let wanted = self.settings.mpc_web
            && self.settings.local_players
            && !self.suspended
            && self.mpc_target().is_some();
        if !wanted {
            self.mpc_poll_at = None;
            self.mpc_reachable = None;
            for p in self.players.values_mut() {
                p.web = None;
            }
        } else if self.mpc_poll_at.is_none() {
            self.mpc_poll_at = Some(now);
        }
    }

    fn poll_mpc(&mut self, now: UtcMillis) {
        self.mpc_poll_at = Some(now + MPC_POLL_MS);
        let Some(target) = self.mpc_target() else {
            self.mpc_poll_at = None;
            return;
        };
        let status = self.os.mpc_web(self.settings.mpc_web_port);
        self.mpc_reachable = Some(status.is_some());
        for p in self.players.values_mut() {
            p.web = None;
        }
        if let (Some(status), Some(track)) = (status, self.players.get_mut(&target)) {
            let item = match status.state {
                WebState::Idle => None,
                _ => status.file.as_ref().and_then(|f| {
                    let mut item = classify::classify_file(f)?;
                    if let Some(len) = status.length_ms {
                        let _ = item.metadata.insert(MetaKey::MediaLengthMs, len);
                    }
                    Some(item)
                }),
            };
            track.web = Some((item, status.state == WebState::Playing));
        }
        self.reconcile(now, EndReason::Stopped);
    }

    // ------------------------------------------------------------ watches

    /// A media server or the Stremio add-on reports what this media-controls
    /// session plays: the Stremio app while its add-on has an item playing,
    /// or the same title playing. (While the add-on's item is paused, the app
    /// may play something the add-on is not told about, such as a trailer.)
    fn reported_by_remote(&self, s: &SessionTrack, item: &MediaItem) -> bool {
        self.remotes.values().any(|r| {
            r.session.playing
                && ((r.source.as_str() == crate::servers::STREMIO_SOURCE
                    && s.app.as_deref().is_some_and(classify::is_stremio))
                    || classify::same_title(&r.session.item, item))
        })
    }

    fn desired(&self) -> HashMap<TrackId, Desired> {
        let mut out = HashMap::new();
        if self.suspended {
            return out;
        }
        if self.settings.media_controls {
            for (id, s) in &self.sessions {
                let Some(item) = &s.item else { continue };
                if self.app_excluded(s.app.as_deref()) || self.reported_by_remote(s, item) {
                    continue;
                }
                let track = TrackId::Session(*id);
                let playing = match s.status {
                    PlayStatus::Playing => true,
                    PlayStatus::Changing => self
                        .watches
                        .get(&track)
                        .is_some_and(|w| w.seg_start.is_some()),
                    _ => false,
                };
                out.insert(
                    track,
                    Desired {
                        item: item.clone(),
                        playing,
                        source: self.controls.clone(),
                        source_name: SOURCE_CONTROLS_NAME.into(),
                        app: s.app.clone(),
                        device: None,
                        confidence: Confidence::Exact,
                        detection: "media_controls",
                    },
                );
            }
        }
        if self.settings.local_players {
            for (proc, p) in &self.players {
                let reported = self.settings.media_controls
                    && self
                        .sessions
                        .values()
                        .any(|s| s.item.is_some() && s.app.as_deref() == Some(p.exe_key.as_str()));
                if reported || self.app_excluded(Some(p.exe_key.as_str())) {
                    continue;
                }
                let (item, playing, confidence, detection) = match &p.web {
                    Some((item, playing)) => {
                        (item.clone(), *playing, Confidence::Exact, "player_web")
                    }
                    None => (
                        p.file_item.clone().flatten(),
                        true,
                        Confidence::Estimated,
                        "command_line",
                    ),
                };
                let Some(item) = item else { continue };
                out.insert(
                    TrackId::Player(*proc),
                    Desired {
                        item,
                        playing,
                        source: self.players_source.clone(),
                        source_name: SOURCE_PLAYERS_NAME.into(),
                        app: Some(p.exe_key.clone()),
                        device: None,
                        confidence,
                        detection,
                    },
                );
            }
        }
        for (id, r) in &self.remotes {
            out.insert(
                TrackId::Remote(*id),
                Desired {
                    item: r.session.item.clone(),
                    playing: r.session.playing,
                    source: r.source.clone(),
                    source_name: r.source_name.clone(),
                    app: None,
                    device: r.session.device.clone(),
                    confidence: Confidence::Exact,
                    detection: r.detection,
                },
            );
        }
        out
    }

    /// Bring the watches in line with the tracks. Watches whose track is
    /// gone end with `gone`; watches whose item changed with `superseded`.
    fn reconcile(&mut self, now: UtcMillis, gone: EndReason) {
        let desired = self.desired();
        let ids: Vec<TrackId> = self.watches.keys().copied().collect();
        for id in ids {
            let reason = match desired.get(&id) {
                Some(d) => {
                    let w = &self.watches[&id];
                    if w.item.id() == d.item.id() && w.source == d.source {
                        continue;
                    }
                    EndReason::Superseded
                }
                None => gone,
            };
            self.finish(id, now, reason);
        }
        for (id, d) in desired {
            let mut w = self.watches.remove(&id).unwrap_or_else(|| Watch {
                item: d.item.clone(),
                source: d.source.clone(),
                source_name: d.source_name.clone(),
                app: d.app.clone(),
                device: d.device.clone(),
                confidence: d.confidence,
                detection: d.detection,
                played_ms: 0,
                held: Vec::new(),
                seg_start: None,
                counted: false,
                span: None,
                last_end: 0,
                idle_paused: false,
                capped: false,
                cover_asked: false,
            });
            w.detection = d.detection;
            w.confidence = d.confidence;
            w.device = d.device.clone();
            if !w.estimated() {
                w.idle_paused = false;
                w.capped = false;
            }
            let playing = d.playing && !w.idle_paused && !w.capped;
            if playing && w.seg_start.is_none() {
                w.seg_start = Some(now);
                if w.counted {
                    self.open_span(&mut w, now);
                }
            } else if !playing && w.seg_start.is_some() {
                self.close_stretch(&mut w, now, EndReason::Paused);
            }
            self.watches.insert(id, w);
        }
        self.count_due(now);
        self.retry_blocked(now);
        self.collect_cover_requests();
        self.publish();
    }

    /// Counted watches playing without a span because the same item was
    /// already playing elsewhere: open their span once it is free.
    fn retry_blocked(&mut self, now: UtcMillis) {
        let ids: Vec<TrackId> = self
            .watches
            .iter()
            .filter(|(_, w)| w.counted && w.seg_start.is_some() && w.span.is_none())
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(mut w) = self.watches.remove(&id) {
                if !self.open_subjects.contains(&Self::subject_slot(&w)) {
                    let at = now.max(w.seg_start.unwrap_or(now));
                    self.open_span(&mut w, at);
                }
                self.watches.insert(id, w);
            }
        }
    }

    /// End a watch at `at` (counting it first if it reached 30 s).
    fn finish(&mut self, id: TrackId, at: UtcMillis, reason: EndReason) {
        let Some(mut w) = self.watches.remove(&id) else {
            return;
        };
        let named = matches!(id, TrackId::Remote(_))
            && matches!(
                w.item.subject.kind,
                SubjectKind::Movie | SubjectKind::TvEpisode
            );
        let min = if named {
            MIN_NAMED_PLAY_MS
        } else {
            MIN_PLAY_MS
        };
        self.count_from(&mut w, at, min);
        self.close_stretch(&mut w, at, reason);
    }

    fn count_due(&mut self, now: UtcMillis) {
        let ids: Vec<TrackId> = self
            .watches
            .iter()
            .filter(|(_, w)| !w.counted)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(mut w) = self.watches.remove(&id) {
                self.count_if_due(&mut w, now);
                self.watches.insert(id, w);
            }
        }
    }

    /// Once a watch has played 30 s: store its held stretches with their
    /// real times and open the span of the stretch playing now.
    fn count_if_due(&mut self, w: &mut Watch, now: UtcMillis) {
        self.count_from(w, now, MIN_PLAY_MS);
    }

    fn count_from(&mut self, w: &mut Watch, now: UtcMillis, min_ms: i64) {
        if w.counted || w.played_until(now) < min_ms {
            return;
        }
        w.counted = true;
        for (start, end) in std::mem::take(&mut w.held) {
            if let Some(local) = self.start_span(w, start) {
                self.end_span(w, local, end, EndReason::Paused);
            }
        }
        if let Some(start) = w.seg_start {
            self.open_span(w, start);
        }
    }

    /// The stretch playing now ends at `at`.
    fn close_stretch(&mut self, w: &mut Watch, at: UtcMillis, reason: EndReason) {
        let Some(start) = w.seg_start.take() else {
            return;
        };
        let at = at.max(start);
        if let Some(local) = w.span.take() {
            self.end_span(w, local, at, reason);
        } else if !w.counted && at > start && w.held.len() < MAX_HELD {
            w.held.push((start, at));
        }
        w.played_ms = w.played_ms.saturating_add(at - start);
        w.last_end = at;
    }

    fn open_span(&mut self, w: &mut Watch, at: UtcMillis) {
        if w.span.is_none() {
            w.span = self.start_span(w, at);
        }
    }

    fn subject_slot(w: &Watch) -> (SubjectKind, String) {
        let (kind, key) = w.item.id();
        (kind, key.to_owned())
    }

    fn start_span(&mut self, w: &Watch, at: UtcMillis) -> Option<u64> {
        let slot = Self::subject_slot(w);
        if self.open_subjects.contains(&slot) {
            // The same item plays on another track right now (two browser
            // tabs, or a media server and Windows' media controls seeing the
            // same playback): one span covers it.
            tracing::debug!("media item already playing on another track; not doubled");
            return None;
        }
        if self.registered.insert(w.source.as_str().to_owned()) {
            self.sink.emit(ProviderEvent::RegisterSource {
                id: w.source.clone(),
                kind: SourceKind::LocalObserver,
                display_name: w.source_name.clone(),
            });
        }
        self.next_span += 1;
        let local = self.next_span;
        let mut metadata = w.item.metadata.clone();
        if let Some(app) = &w.app {
            let _ = metadata.insert(MetaKey::MediaApp, app.as_str());
        }
        if let Some(device) = &w.device {
            let _ = metadata.insert(MetaKey::MediaDevice, device.as_str());
        }
        self.sink.emit(ProviderEvent::SpanStarted(SpanStart {
            key: SpanKey::new(w.source.clone(), local),
            subject: w.item.subject.clone(),
            kind: ActivityKind::MediaPlayback,
            at_ms: at,
            tz_offset_min: self.os.tz_offset_min(),
            tracking: TrackingMethod::Observed,
            confidence: w.confidence,
            parent: None,
            metadata: (!metadata.is_empty()).then_some(metadata),
        }));
        self.open_subjects.insert(slot);
        Some(local)
    }

    fn end_span(&mut self, w: &Watch, local: u64, at: UtcMillis, reason: EndReason) {
        self.sink.emit(ProviderEvent::SpanEnded {
            key: SpanKey::new(w.source.clone(), local),
            at_ms: at,
            tz_offset_min: self.os.tz_offset_min(),
            reason,
        });
        self.open_subjects.remove(&Self::subject_slot(w));
    }

    // ------------------------------------------------------------ outputs

    fn publish(&mut self) {
        let mut video: Vec<String> = self
            .watches
            .values()
            // Command-line watches (play state unknown) never hold off idle.
            .filter(|w| {
                w.seg_start.is_some() && w.item.media_type != MediaType::Music && !w.estimated()
            })
            .filter_map(|w| w.app.clone())
            .collect();
        // Apps whose playback a server reports instead still play video.
        if self.settings.media_controls && !self.suspended {
            video.extend(
                self.sessions
                    .values()
                    .filter(|s| s.status == PlayStatus::Playing)
                    .filter(|s| !self.app_excluded(s.app.as_deref()))
                    .filter(|s| {
                        s.item.as_ref().is_some_and(|i| {
                            i.media_type != MediaType::Music && self.reported_by_remote(s, i)
                        })
                    })
                    .filter_map(|s| s.app.clone()),
            );
        }
        video.sort();
        video.dedup();
        if video != self.video_apps {
            self.video_apps = video.clone();
            if let Some(hook) = self.video_hook.as_mut() {
                hook(video);
            }
        }
        let mut now_playing: Vec<MediaNowPlaying> = self
            .watches
            .values()
            .map(|w| MediaNowPlaying {
                detection: w.detection.to_owned(),
                app: w.app.clone(),
                device: w.device.clone(),
                media_type: w.item.media_type,
                name: w.item.display_name().to_owned(),
                playing: w.seg_start.is_some(),
                counted: w.counted,
                played_ms: w.played_ms,
                playing_since_utc_ms: w.seg_start,
            })
            .collect();
        now_playing.sort_by(|a, b| b.playing.cmp(&a.playing).then(a.name.cmp(&b.name)));
        let status = MediaStatus {
            running: true,
            media_controls_active: self.backend_active && self.settings.media_controls,
            media_controls_error: self.backend_error.clone(),
            media_sessions: self.sessions.len() as u32,
            players_running: self.players.len() as u32,
            mpc_web_reachable: self.mpc_reachable,
            now_playing,
        };
        *self.status.lock().unwrap_or_else(PoisonError::into_inner) = status;
    }

    /// Video apps currently reported (tests).
    pub fn video_apps(&self) -> &[String] {
        &self.video_apps
    }
}
