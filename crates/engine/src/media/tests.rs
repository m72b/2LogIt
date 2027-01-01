//! Media tracker logic against a fake OS and fake sessions.

use std::collections::HashMap;
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

use twologit_core::config::MediaConfig;
use twologit_core::query::{MediaStatus, MediaType};
use twologit_core::{
    ChannelSink, Confidence, EndReason, MetaKey, MetaValue, ProviderEvent, SpanKey, SpanStart,
    SubjectKind, TzOffsetMin, UtcMillis,
};

use super::classify::{OpenedFile, ReportedType, SessionMedia};
use super::tracker::*;
use crate::apps::ProcId;

#[derive(Default)]
struct State {
    now: UtcMillis,
    files: HashMap<u32, OpenedFile>,
    web: Option<WebStatus>,
    web_calls: usize,
    file_reads: usize,
    /// Time of the last input; `None` = the user is active right now.
    last_input: Option<UtcMillis>,
    fullscreen: bool,
}

#[derive(Clone, Default)]
struct FakeOs(Arc<Mutex<State>>);

impl MediaOs for FakeOs {
    fn now_ms(&self) -> UtcMillis {
        self.0.lock().unwrap().now
    }
    fn tz_offset_min(&self) -> TzOffsetMin {
        60
    }
    fn player_file(&mut self, proc: ProcId) -> Option<OpenedFile> {
        let mut s = self.0.lock().unwrap();
        s.file_reads += 1;
        s.files.get(&proc.pid).cloned()
    }
    fn mpc_web(&mut self, _port: u16) -> Option<WebStatus> {
        let mut s = self.0.lock().unwrap();
        s.web_calls += 1;
        s.web.clone()
    }
    fn idle_ms(&self) -> u64 {
        let s = self.0.lock().unwrap();
        s.last_input.map_or(0, |t| (s.now - t).max(0) as u64)
    }
    fn fullscreen(&self) -> bool {
        self.0.lock().unwrap().fullscreen
    }
}

/// A readable span: (source, subject key, start, end, reason).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Span(
    &'static str,
    String,
    UtcMillis,
    Option<UtcMillis>,
    Option<EndReason>,
);

struct H {
    os: FakeOs,
    t: MediaTracker<FakeOs>,
    rx: Receiver<ProviderEvent>,
    /// Open spans by key -> index in `spans`.
    open: HashMap<SpanKey, usize>,
    spans: Vec<Span>,
    starts: Vec<SpanStart>,
    video: Arc<Mutex<Vec<Vec<String>>>>,
    status: Arc<Mutex<MediaStatus>>,
}

fn src(s: &str) -> &'static str {
    match s {
        SOURCE_CONTROLS => "controls",
        SOURCE_PLAYERS => "players",
        "jellyfin.1" => "jellyfin",
        "plex.2" => "plex",
        "stremio" => "stremio",
        other => panic!("unknown source {other}"),
    }
}

impl H {
    fn new(settings: MediaConfig) -> Self {
        let os = FakeOs::default();
        os.0.lock().unwrap().now = 1_000_000;
        let (sink, rx) = ChannelSink::new();
        let status = Arc::new(Mutex::new(MediaStatus::default()));
        let mut t = MediaTracker::new(os.clone(), Arc::new(sink), settings, status.clone());
        let video = Arc::new(Mutex::new(Vec::new()));
        let v = video.clone();
        t.set_video_hook(Box::new(move |keys| v.lock().unwrap().push(keys)));
        t.set_backend_state(true, None);
        Self {
            os,
            t,
            rx,
            open: HashMap::new(),
            spans: Vec::new(),
            starts: Vec::new(),
            video,
            status,
        }
    }

    fn default() -> Self {
        Self::new(MediaConfig::default())
    }

    fn now(&self) -> UtcMillis {
        self.os.0.lock().unwrap().now
    }

    /// Move time forward, firing timers as they come due.
    fn advance_to(&mut self, to: UtcMillis) {
        loop {
            let now = self.now();
            match self.t.next_wake_in_ms() {
                Some(wait) if now + wait as i64 <= to => {
                    self.os.0.lock().unwrap().now = now + wait as i64;
                    self.t.on_timer();
                }
                _ => break,
            }
        }
        self.os.0.lock().unwrap().now = to;
        self.t.on_timer();
    }

    fn at(&mut self, offset_s: i64) -> &mut Self {
        self.advance_to(1_000_000 + offset_s * 1000);
        self
    }

    fn sessions(&mut self, list: Vec<SessionInfo>) {
        self.t.sessions_changed(list);
    }

    /// Spans so far (open ones without an end).
    fn spans(&mut self) -> Vec<Span> {
        for e in self.rx.try_iter() {
            match e {
                ProviderEvent::RegisterSource { .. } => {}
                ProviderEvent::SpanStarted(s) => {
                    assert_eq!(s.kind, twologit_core::ActivityKind::MediaPlayback);
                    s.subject.validate().expect("valid subject");
                    self.open.insert(s.key.clone(), self.spans.len());
                    self.spans.push(Span(
                        src(s.key.source.as_str()),
                        s.subject.canonical_key.clone(),
                        s.at_ms,
                        None,
                        None,
                    ));
                    self.starts.push(s);
                }
                ProviderEvent::SpanEnded {
                    key, at_ms, reason, ..
                } => {
                    let i = self.open.remove(&key).expect("ended an open span");
                    self.spans[i].3 = Some(at_ms);
                    self.spans[i].4 = Some(reason);
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        self.spans.clone()
    }
}

const T0: i64 = 1_000_000;

fn s(sec: i64) -> i64 {
    T0 + sec * 1000
}

fn session(id: u64, app: &str, status: PlayStatus, title: &str) -> SessionInfo {
    SessionInfo {
        id,
        app_id: app.into(),
        status,
        media: SessionMedia {
            title: title.into(),
            reported: ReportedType::Video,
            ..SessionMedia::default()
        },
    }
}

fn song(id: u64, status: PlayStatus, title: &str, artist: &str) -> SessionInfo {
    SessionInfo {
        id,
        app_id: "Spotify.exe".into(),
        status,
        media: SessionMedia {
            title: title.into(),
            artist: artist.into(),
            album_title: "Album".into(),
            reported: ReportedType::Music,
            track_number: Some(3),
            length_ms: Some(200_000),
            ..SessionMedia::default()
        },
    }
}

fn closed(src: &'static str, key: &str, a: i64, b: i64, r: EndReason) -> Span {
    Span(src, key.into(), s(a), Some(s(b)), Some(r))
}

fn open(src: &'static str, key: &str, a: i64) -> Span {
    Span(src, key.into(), s(a), None, None)
}

use EndReason::{Exited, Paused, Sleep, Stopped, Superseded, UserEdit};
use PlayStatus::{Changing, Playing};

#[test]
fn plays_shorter_than_30_s_leave_no_trace() {
    let mut h = H::default();
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    h.at(29);
    h.sessions(vec![]);
    h.at(100);
    assert_eq!(h.spans(), []);
    assert_eq!(h.t.next_wake_in_ms(), None, "no timer while nothing plays");
}

#[test]
fn counted_from_its_real_start_once_it_reaches_30_s() {
    let mut h = H::default();
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    assert_eq!(h.t.next_wake_in_ms(), Some(30_000));
    h.at(29);
    assert_eq!(h.spans(), []);
    h.at(30);
    assert_eq!(h.spans(), [open("controls", "clip", 0)]);
    assert_eq!(h.t.next_wake_in_ms(), None, "counted: no timer");
    let meta = h.starts[0].metadata.as_ref().unwrap();
    assert_eq!(
        meta.get(MetaKey::MediaApp),
        Some(&MetaValue::Text("chrome.exe".into()))
    );
    assert_eq!(h.starts[0].confidence, Confidence::Exact);
    h.at(40);
    h.sessions(vec![]);
    assert_eq!(h.spans(), [closed("controls", "clip", 0, 40, Stopped)]);
}

#[test]
fn paused_time_is_not_counted_and_early_stretches_keep_their_times() {
    let mut h = H::default();
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    h.at(20);
    h.sessions(vec![session(1, "Chrome", PlayStatus::Paused, "Clip")]);
    assert_eq!(h.t.next_wake_in_ms(), None, "paused: no timer");
    h.at(100);
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    // 20 s + 10 s = 30 s at 110 s.
    h.at(109);
    assert_eq!(h.spans(), []);
    h.at(110);
    assert_eq!(
        h.spans(),
        [
            closed("controls", "clip", 0, 20, Paused),
            open("controls", "clip", 100)
        ]
    );
    h.at(130);
    h.sessions(vec![session(1, "Chrome", PlayStatus::Paused, "Clip")]);
    h.at(200);
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    h.at(210);
    h.sessions(vec![session(1, "Chrome", Playing, "Next")]);
    assert_eq!(
        h.spans(),
        [
            closed("controls", "clip", 0, 20, Paused),
            closed("controls", "clip", 100, 130, Paused),
            closed("controls", "clip", 200, 210, Superseded),
        ]
    );
}

#[test]
fn a_watch_reaching_30_s_exactly_when_it_ends_counts() {
    let mut h = H::default();
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    // The timer has not run yet when the session goes away at 30 s.
    h.os.0.lock().unwrap().now = s(30);
    h.sessions(vec![]);
    assert_eq!(h.spans(), [closed("controls", "clip", 0, 30, Stopped)]);
}

#[test]
fn music_has_an_artist_parent_and_does_not_block_idle() {
    let mut h = H::default();
    h.sessions(vec![song(1, Playing, "Track", "Band")]);
    h.at(31);
    assert_eq!(h.spans(), [open("controls", "band|track", 0)]);
    let subject = &h.starts[0].subject;
    assert_eq!(subject.kind, SubjectKind::MusicTrack);
    assert_eq!(subject.detected_name, "Band - Track");
    let parent = subject.parent.as_ref().unwrap();
    assert_eq!(
        (parent.kind, parent.canonical_key.as_str()),
        (SubjectKind::Artist, "band")
    );
    let meta = h.starts[0].metadata.as_ref().unwrap();
    assert_eq!(meta.get(MetaKey::TrackNumber), Some(&MetaValue::Count(3)));
    assert_eq!(
        meta.get(MetaKey::MediaLengthMs),
        Some(&MetaValue::Count(200_000))
    );
    assert!(h.video.lock().unwrap().is_empty(), "music is not video");
    // The next song supersedes the first.
    h.at(40);
    h.sessions(vec![song(1, Playing, "Other", "Band")]);
    assert_eq!(
        h.spans()[0],
        closed("controls", "band|track", 0, 40, Superseded)
    );
}

#[test]
fn video_apps_are_reported_for_the_idle_rule() {
    let mut h = H::default();
    h.sessions(vec![session(1, "MSEdge", Playing, "Clip")]);
    h.sessions(vec![
        session(1, "MSEdge", Playing, "Clip"),
        song(2, Playing, "Track", "Band"),
    ]);
    h.at(5);
    h.sessions(vec![session(1, "MSEdge", PlayStatus::Paused, "Clip")]);
    assert_eq!(
        *h.video.lock().unwrap(),
        [vec!["msedge.exe".to_owned()], vec![]],
        "reported at once (before 30 s), cleared on pause"
    );
}

#[test]
fn changing_keeps_the_play_state_and_two_tabs_record_one_span() {
    let mut h = H::default();
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    h.at(10);
    h.sessions(vec![session(1, "Chrome", Changing, "Clip")]);
    h.at(31);
    assert_eq!(
        h.spans(),
        [open("controls", "clip", 0)],
        "no gap at Changing"
    );
    // The same video in a second browser: no second, overlapping span.
    h.sessions(vec![
        session(1, "Chrome", Playing, "Clip"),
        session(2, "Firefox.exe", Playing, "Clip"),
    ]);
    h.at(100);
    assert_eq!(h.spans().len(), 1);
}

fn player(pid: u32, created: i64) -> ProcId {
    ProcId {
        pid,
        created_ms: created,
    }
}

fn file(name: &str, parents: &[&str]) -> OpenedFile {
    OpenedFile {
        file_name: name.into(),
        parents: parents.iter().map(|p| (*p).to_owned()).collect(),
    }
}

#[test]
fn a_player_records_the_parsed_file_until_it_exits() {
    let mut h = H::default();
    h.os.0.lock().unwrap().files.insert(
        7,
        file("Test.Show.S01E02.720p.mkv", &["Season 1", "Test Show"]),
    );
    h.t.player_started("vlc.exe", player(7, 5));
    h.at(31);
    assert_eq!(h.spans(), [open("players", "test show|s01e02", 0)]);
    let start = &h.starts[0];
    assert_eq!(start.confidence, Confidence::Estimated);
    assert_eq!(start.subject.kind, SubjectKind::TvEpisode);
    assert_eq!(start.subject.detected_name, "Test Show S01E02");
    assert_eq!(
        start.subject.parent.as_ref().unwrap().detected_name,
        "Test Show"
    );
    let meta = start.metadata.as_ref().unwrap();
    assert_eq!(meta.get(MetaKey::SeasonNumber), Some(&MetaValue::Count(1)));
    assert_eq!(meta.get(MetaKey::EpisodeNumber), Some(&MetaValue::Count(2)));
    assert_eq!(
        meta.get(MetaKey::MediaApp),
        Some(&MetaValue::Text("vlc.exe".into()))
    );
    // Nothing path-like reaches the event.
    let json = format!("{:?}", h.starts[0]);
    assert!(
        !json.contains("Season 1") && !json.contains(".mkv"),
        "{json}"
    );
    assert!(
        h.video.lock().unwrap().is_empty(),
        "a command-line watch (play state unknown) never holds off idle"
    );
    h.at(100);
    h.t.player_exited(player(7, 5), s(90));
    assert_eq!(
        h.spans(),
        [closed("players", "test show|s01e02", 0, 90, Exited)],
        "ends at the exact exit time"
    );
    // A player without a video file records nothing.
    h.t.player_started("vlc.exe", player(8, 6));
    h.at(200);
    assert_eq!(h.spans().len(), 1);
}

#[test]
fn media_controls_win_over_the_command_line_of_the_same_player() {
    let mut h = H::default();
    h.os.0
        .lock()
        .unwrap()
        .files
        .insert(7, file("Some.Movie.2019.mkv", &[]));
    h.t.player_started("mpc-be64.exe", player(7, 5));
    h.at(10);
    // MPC-BE reports to the media controls: its session is the truth.
    h.sessions(vec![session(
        1,
        "mpc-be64.exe",
        Playing,
        "Some.Movie.2019.mkv",
    )]);
    h.at(50);
    assert_eq!(
        h.spans(),
        [open("controls", "some movie|2019", 10)],
        "the command-line watch (10 s) is dropped, not doubled"
    );
    // The session goes away while the player still runs: back to the file.
    h.sessions(vec![]);
    h.at(90);
    assert_eq!(
        h.spans(),
        [
            closed("controls", "some movie|2019", 10, 50, Stopped),
            open("players", "some movie|2019", 50)
        ]
    );
}

#[test]
fn mpc_web_interface_gives_play_state_and_file() {
    let mut h = H::new(MediaConfig {
        mpc_web: true,
        ..MediaConfig::default()
    });
    h.os.0.lock().unwrap().web = Some(WebStatus {
        state: WebState::Playing,
        file: Some(file("Show.S02E03.mkv", &["Show"])),
        length_ms: Some(2_400_000),
    });
    // The process was started without a file; the web interface knows it.
    h.t.player_started("mpc-hc64.exe", player(7, 5));
    // The media thread runs the timers after every input.
    h.t.on_timer();
    assert_eq!(h.os.0.lock().unwrap().web_calls, 1, "polled at once");
    // Changes are seen at the next 5 s poll: paused at 22 -> seen at 25,
    // playing at 62 -> seen at 65; 25 + 5 s = 30 s at 70.
    h.at(22);
    h.os.0.lock().unwrap().web.as_mut().unwrap().state = WebState::Paused;
    h.at(62);
    h.os.0.lock().unwrap().web.as_mut().unwrap().state = WebState::Playing;
    h.at(69);
    assert_eq!(h.spans(), [], "not 30 s yet");
    h.at(70);
    let spans = h.spans();
    assert_eq!(
        spans,
        [
            closed("players", "show|s02e03", 0, 25, Paused),
            open("players", "show|s02e03", 65)
        ]
    );
    assert_eq!(h.starts[0].confidence, Confidence::Exact);
    assert_eq!(
        h.starts[0]
            .metadata
            .as_ref()
            .unwrap()
            .get(MetaKey::MediaLengthMs),
        Some(&MetaValue::Count(2_400_000))
    );
    assert_eq!(h.status.lock().unwrap().mpc_web_reachable, Some(true));
    // Unreachable: the command line (here: none) is used.
    h.os.0.lock().unwrap().web = None;
    h.at(100);
    assert_eq!(h.status.lock().unwrap().mpc_web_reachable, Some(false));
    assert_eq!(h.spans()[1].4, Some(Stopped));
    // No MPC process: no polling at all.
    h.t.player_exited(player(7, 5), s(101));
    let calls = h.os.0.lock().unwrap().web_calls;
    h.at(1000);
    assert_eq!(h.os.0.lock().unwrap().web_calls, calls);
    assert_eq!(h.t.next_wake_in_ms(), None);
}

#[test]
fn mpc_web_is_off_by_default() {
    let mut h = H::default();
    h.t.player_started("mpc-hc64.exe", player(7, 5));
    h.at(100);
    assert_eq!(h.os.0.lock().unwrap().web_calls, 0);
    assert_eq!(h.t.next_wake_in_ms(), None);
}

#[test]
fn settings_switch_sources_off_and_on_live() {
    let mut h = H::default();
    h.os.0
        .lock()
        .unwrap()
        .files
        .insert(7, file("Movie.2010.mkv", &[]));
    h.t.player_started("vlc.exe", player(7, 5));
    h.sessions(vec![song(1, Playing, "Track", "Band")]);
    h.at(40);
    h.t.set_settings(MediaConfig {
        local_players: false,
        ..MediaConfig::default()
    });
    h.at(50);
    h.t.set_settings(MediaConfig {
        media_controls: false,
        local_players: false,
        ..MediaConfig::default()
    });
    let mut spans = h.spans();
    spans.sort_by_key(|s| s.3);
    assert_eq!(
        spans,
        [
            closed("players", "movie|2010", 0, 40, UserEdit),
            closed("controls", "band|track", 0, 50, UserEdit),
        ]
    );
    // Players on again: a new watch from now (no backfill).
    h.at(60);
    h.t.set_settings(MediaConfig {
        media_controls: false,
        ..MediaConfig::default()
    });
    h.at(95);
    assert_eq!(h.spans()[2], open("players", "movie|2010", 60));
}

#[test]
fn players_seen_while_local_players_are_off_are_read_when_switched_on() {
    let mut h = H::new(MediaConfig {
        local_players: false,
        ..MediaConfig::default()
    });
    h.os.0
        .lock()
        .unwrap()
        .files
        .insert(7, file("Movie.2010.mkv", &[]));
    h.t.player_started("vlc.exe", player(7, 5));
    assert_eq!(h.os.0.lock().unwrap().file_reads, 0, "not read while off");
    h.t.set_settings(MediaConfig::default());
    assert_eq!(h.os.0.lock().unwrap().file_reads, 1);
}

#[test]
fn sleep_ends_everything_and_resume_starts_over() {
    let mut h = H::default();
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    h.at(40);
    h.t.suspend(s(40));
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    h.at(500);
    assert_eq!(h.spans(), [closed("controls", "clip", 0, 40, Sleep)]);
    h.t.resume(s(500));
    h.at(531);
    assert_eq!(h.spans()[1], open("controls", "clip", 500));
}

#[test]
fn a_pause_ends_everything_until_it_is_over() {
    let mut h = H::default();
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    h.at(40);
    h.t.pause(s(40), EndReason::Paused);
    h.sessions(vec![session(2, "Chrome", Playing, "Other")]);
    h.at(500);
    assert_eq!(
        h.spans(),
        [closed("controls", "clip", 0, 40, EndReason::Paused)]
    );
    h.t.resume(s(500));
    h.at(531);
    assert_eq!(h.spans().len(), 2);
    assert_eq!(h.spans()[1], open("controls", "other", 500));
}

/// Media servers only report changes: an episode that plays on through a
/// pause counts again from its end.
#[test]
fn a_server_session_goes_on_after_a_pause() {
    let mut h = H::default();
    h.t.remote_changed(
        "plex.2",
        "Plex",
        "plex",
        vec![remote("s1", "Show", 2, true)],
    );
    h.at(40);
    h.t.pause(s(40), EndReason::Paused);
    h.at(100);
    let before = h.spans().len();
    assert_eq!(before, 1);
    h.t.resume(s(100));
    h.at(200);
    assert_eq!(h.spans().len(), 2, "recorded again");
}

#[test]
fn status_shows_what_plays() {
    let mut h = H::default();
    h.sessions(vec![session(1, "Chrome", Playing, "Clip")]);
    h.at(10);
    let st = h.status.lock().unwrap().clone();
    assert!(st.running && st.media_controls_active);
    assert_eq!(st.media_sessions, 1);
    assert_eq!(st.now_playing.len(), 1);
    let np = &st.now_playing[0];
    assert_eq!(np.media_type, MediaType::Video);
    assert_eq!(
        (
            np.playing,
            np.counted,
            np.played_ms,
            np.playing_since_utc_ms
        ),
        (true, false, 0, Some(s(0)))
    );
    assert_eq!(np.app.as_deref(), Some("chrome.exe"));
    h.sessions(vec![session(1, "Chrome", PlayStatus::Paused, "Clip")]);
    let np = h.status.lock().unwrap().now_playing[0].clone();
    assert_eq!((np.played_ms, np.playing_since_utc_ms), (10_000, None));
    assert_eq!(np.detection, "media_controls");
    h.t.set_backend_state(false, Some("unavailable".into()));
    let st = h.status.lock().unwrap().clone();
    assert!(!st.media_controls_active);
    assert_eq!(st.media_controls_error.as_deref(), Some("unavailable"));
    assert!(st.now_playing.is_empty());
}

#[test]
fn a_command_line_watch_stops_while_the_user_is_idle() {
    let mut h = H::default();
    h.t.set_idle_threshold(300);
    h.os.0
        .lock()
        .unwrap()
        .files
        .insert(7, file("Movie.2010.mkv", &[]));
    h.t.player_started("vlc.exe", player(7, 5));
    h.at(100);
    // Last input at 100 s; idle (300 s) is noticed by the 30 s checks.
    h.os.0.lock().unwrap().last_input = Some(s(100));
    h.at(420);
    assert_eq!(
        h.spans(),
        [closed("players", "movie|2010", 0, 100, EndReason::Idle)],
        "ends at the last input"
    );
    assert_eq!(
        h.t.next_wake_in_ms(),
        Some(ESTIMATED_RESUME_CHECK_MS as u64),
        "cheap checks while idle"
    );
    // Input at 1000 s: a new stretch of the same watch starts at the input.
    h.at(1000);
    h.os.0.lock().unwrap().last_input = Some(s(1000));
    h.at(1005);
    assert_eq!(h.spans()[1], open("players", "movie|2010", 1000));
}

#[test]
fn a_command_line_watch_in_full_screen_is_not_cut_off_by_idle() {
    let mut h = H::default();
    h.t.set_idle_threshold(300);
    h.os.0
        .lock()
        .unwrap()
        .files
        .insert(7, file("Movie.2010.mkv", &[]));
    h.t.player_started("vlc.exe", player(7, 5));
    {
        let mut st = h.os.0.lock().unwrap();
        st.last_input = Some(s(10));
        st.fullscreen = true;
    }
    h.at(3600);
    assert_eq!(h.spans(), [open("players", "movie|2010", 0)]);
    // Full screen ends: the stretch ends at the last check that still saw
    // it (3600 s), not at the last input (10 s).
    h.os.0.lock().unwrap().fullscreen = false;
    h.at(3630);
    assert_eq!(
        h.spans(),
        [closed("players", "movie|2010", 0, 3600, EndReason::Idle)]
    );
}

#[test]
fn switching_to_the_web_interface_makes_the_watch_exact() {
    let mut h = H::default();
    h.os.0
        .lock()
        .unwrap()
        .files
        .insert(7, file("Show.S02E03.mkv", &["Show"]));
    h.os.0.lock().unwrap().web = Some(WebStatus {
        state: WebState::Playing,
        file: Some(file("Show.S02E03.mkv", &["Show"])),
        length_ms: None,
    });
    h.t.player_started("mpc-hc64.exe", player(7, 5));
    h.at(10);
    assert!(
        h.video.lock().unwrap().is_empty(),
        "command line: estimated"
    );
    h.t.set_settings(MediaConfig {
        mpc_web: true,
        ..MediaConfig::default()
    });
    h.at(40);
    assert_eq!(
        *h.video.lock().unwrap(),
        [vec!["mpc-hc64.exe".to_owned()]],
        "same item, now exact: holds off idle"
    );
    assert_eq!(
        h.status.lock().unwrap().now_playing[0].detection,
        "player_web"
    );
    assert_eq!(h.spans(), [open("players", "show|s02e03", 0)], "one watch");
    assert_eq!(h.starts[0].confidence, Confidence::Exact);
}

#[test]
fn excluded_apps_record_no_media() {
    let mut h = H::default();
    h.t.set_excluded_apps(["chrome.exe".to_owned()]);
    h.sessions(vec![
        session(1, "Chrome", Playing, "Clip"),
        song(2, Playing, "Track", "Band"),
    ]);
    h.os.0
        .lock()
        .unwrap()
        .files
        .insert(7, file("Movie.2010.mkv", &[]));
    h.t.player_started("vlc.exe", player(7, 5));
    h.at(40);
    let mut keys: Vec<String> = h.spans().into_iter().map(|s| s.1).collect();
    keys.sort();
    assert_eq!(
        keys,
        ["band|track", "movie|2010"],
        "nothing from the excluded browser"
    );
    // Excluding apps live ends their spans at once.
    h.t.set_app_excluded("Spotify.exe", true);
    h.t.set_app_excluded("vlc.exe", true);
    let mut ended: Vec<Span> = h.spans();
    ended.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        ended,
        [
            closed("controls", "band|track", 0, 40, UserEdit),
            closed("players", "movie|2010", 0, 40, UserEdit),
        ]
    );
    // Included again: recorded from now (30 s rule again).
    h.t.set_app_excluded("chrome.exe", false);
    h.at(71);
    assert_eq!(h.spans()[2], open("controls", "clip", 40));
}

// ---------------------------------------------------------------- media servers (Feature 7b)

fn remote(key: &str, show: &str, episode: u32, playing: bool) -> RemoteSession {
    RemoteSession {
        key: key.into(),
        item: crate::media::classify::episode_item(show, Some(1), episode, None, None, None)
            .unwrap(),
        playing,
        device: Some("Living Room (Jellyfin Android TV)".into()),
    }
}

#[test]
fn server_sessions_follow_the_30_second_rule_and_pause() {
    let mut h = H::default();
    h.t.remote_changed(
        "jellyfin.1",
        "Jellyfin",
        "jellyfin",
        vec![remote("s1", "Show", 2, true)],
    );
    h.at(29);
    assert_eq!(h.spans(), [], "not 30 s yet");
    h.at(40);
    assert_eq!(h.spans(), [open("jellyfin", "show|s01e02", 0)]);
    let start = h.starts.last().unwrap();
    assert_eq!(
        start.metadata.as_ref().unwrap().get(MetaKey::MediaDevice),
        Some(&MetaValue::Text("Living Room (Jellyfin Android TV)".into()))
    );
    assert_eq!(start.confidence, Confidence::Exact);
    let status = h.status.lock().unwrap().clone();
    assert_eq!(status.now_playing[0].detection, "jellyfin");
    assert_eq!(
        status.now_playing[0].device.as_deref(),
        Some("Living Room (Jellyfin Android TV)")
    );
    // Paused on the TV, then resumed, then the next episode.
    h.t.remote_changed(
        "jellyfin.1",
        "Jellyfin",
        "jellyfin",
        vec![remote("s1", "Show", 2, false)],
    );
    h.at(50);
    h.t.remote_changed(
        "jellyfin.1",
        "Jellyfin",
        "jellyfin",
        vec![remote("s1", "Show", 2, true)],
    );
    h.at(60);
    h.t.remote_changed(
        "jellyfin.1",
        "Jellyfin",
        "jellyfin",
        vec![remote("s1", "Show", 3, true)],
    );
    h.at(70);
    // The server disconnects for good: an empty list ends everything.
    h.t.remote_changed("jellyfin.1", "Jellyfin", "jellyfin", vec![]);
    assert_eq!(
        h.spans(),
        [
            closed("jellyfin", "show|s01e02", 0, 40, EndReason::Paused),
            closed("jellyfin", "show|s01e02", 50, 60, EndReason::Superseded),
            closed("jellyfin", "show|s01e03", 60, 70, EndReason::Stopped),
        ],
        "an episode a server names counts although it played only 10 s"
    );
}

#[test]
fn stremio_counts_once_although_windows_names_it_differently() {
    let mut h = H::default();
    let movie = |playing| {
        let item = crate::media::classify::movie_item("Everything", Some(2022), None).unwrap();
        let session = RemoteSession {
            key: "player".into(),
            item,
            playing,
            device: None,
        };
        vec![session]
    };
    let windows = |status, reported| {
        let mut s = session(1, "stremio-shell-ng.exe", status, "Everything");
        s.media.reported = reported;
        s.media.artist = "Stremio".into();
        vec![s]
    };
    h.sessions(windows(Playing, ReportedType::Music));
    h.at(2);
    let stremio = "stremio";
    h.t.remote_changed(stremio, "Stremio", stremio, movie(true));
    h.at(60);
    assert_eq!(h.t.video_apps(), ["stremio-shell-ng.exe"], "never idle");
    // Paused: Windows may still say it plays for a moment.
    h.t.remote_changed(stremio, "Stremio", stremio, movie(false));
    h.at(70);
    h.sessions(windows(PlayStatus::Paused, ReportedType::Video));
    assert!(h.t.video_apps().is_empty());
    h.at(120);
    h.sessions(windows(Playing, ReportedType::Video));
    h.t.remote_changed(stremio, "Stremio", stremio, movie(true));
    h.at(125);
    h.t.remote_changed(stremio, "Stremio", stremio, vec![]);
    h.sessions(vec![]);
    let key = "everything|2022";
    let once = [
        closed(stremio, key, 2, 60, Paused),
        closed(stremio, key, 120, 125, Stopped),
    ];
    assert_eq!(h.spans(), once);
    // Without the add-on Windows' record is all there is: a video, no song.
    h.at(200);
    h.sessions(windows(Playing, ReportedType::Music));
    h.at(240);
    assert_eq!(h.spans()[2], open("controls", "everything", 200));
    assert_eq!(h.starts[2].subject.kind, SubjectKind::Video);
}

#[test]
fn the_same_playback_seen_by_a_server_and_the_media_controls_is_one_span() {
    let mut h = H::default();
    // The Plex app on this PC reports to the media controls ...
    h.sessions(vec![session(1, "Plex.exe", Playing, "Show S01E02")]);
    // ... and the Plex server reports the same playback a moment later.
    h.at(5);
    h.t.remote_changed("plex.2", "Plex", "plex", vec![remote("7", "Show", 2, true)]);
    h.at(45);
    assert_eq!(h.spans(), [open("plex", "show|s01e02", 5)], "the server's");
    // The app closes; the server still says it plays.
    h.sessions(vec![]);
    h.at(60);
    assert_eq!(h.spans(), [open("plex", "show|s01e02", 5)]);
    // Sleep ends server sessions too; they are re-sent after the resume.
    h.t.suspend(s(70));
    h.t.resume(s(80));
    h.at(200);
    assert_eq!(h.spans().len(), 1);
    assert!(h.spans()[0].3.is_some(), "ended at the suspend");
}

// ---------------------------------------------------------------- song covers

fn requested(h: &mut H) -> Vec<(u64, String, Option<String>, String)> {
    h.t.take_cover_requests()
        .into_iter()
        .map(|r| (r.session, r.key, r.release.album, r.app))
        .collect()
}

#[test]
fn a_song_cover_is_asked_for_once_when_the_watch_counts() {
    let mut h = H::default();
    h.sessions(vec![song(1, Playing, "Track", "Band")]);
    h.at(29);
    assert_eq!(requested(&mut h), [], "not before 30 s");
    h.at(30);
    assert_eq!(
        requested(&mut h),
        [(
            1,
            "band|track".to_owned(),
            Some("Album".to_owned()),
            "spotify.exe".to_owned()
        )]
    );
    h.at(90);
    assert_eq!(requested(&mut h), [], "once per watch, no polling");
    // Pause and resume: the same watch, not asked again.
    h.sessions(vec![song(1, PlayStatus::Paused, "Track", "Band")]);
    h.at(100);
    h.sessions(vec![song(1, Playing, "Track", "Band")]);
    h.at(200);
    assert_eq!(requested(&mut h), []);
    // The next song is asked for at its own 30 s point.
    h.sessions(vec![song(1, Playing, "Next", "Band")]);
    h.at(229);
    assert_eq!(requested(&mut h), []);
    h.at(230);
    assert_eq!(requested(&mut h)[0].1, "band|next");
}

#[test]
fn no_song_covers_for_video_short_plays_paused_items_excluded_apps_or_when_off() {
    // Video (also a music-typed browser video) and plays under 30 s.
    let mut h = H::default();
    h.sessions(vec![
        session(1, "Chrome", Playing, "Holiday Clip"),
        session(
            2,
            "Microsoft.ZuneVideo_8wekyb3d8bbwe!Microsoft.ZuneVideo",
            Playing,
            "Show S01E02",
        ),
    ]);
    h.at(10);
    h.sessions(vec![
        session(1, "Chrome", Playing, "Holiday Clip"),
        session(
            2,
            "Microsoft.ZuneVideo_8wekyb3d8bbwe!Microsoft.ZuneVideo",
            Playing,
            "Show S01E02",
        ),
        song(3, Playing, "Short", "Band"),
    ]);
    h.at(25);
    h.sessions(vec![
        session(1, "Chrome", Playing, "Holiday Clip"),
        session(
            2,
            "Microsoft.ZuneVideo_8wekyb3d8bbwe!Microsoft.ZuneVideo",
            Playing,
            "Show S01E02",
        ),
    ]);
    h.at(120);
    assert_eq!(requested(&mut h), []);
    assert_eq!(h.spans().len(), 2, "the videos were recorded");

    // A song that reaches 30 s only when it ends (superseded) is not asked:
    // the session already plays something else.
    let mut h = H::default();
    h.sessions(vec![song(1, Playing, "Track", "Band")]);
    h.at(20);
    h.sessions(vec![song(1, PlayStatus::Paused, "Track", "Band")]);
    h.at(25);
    h.sessions(vec![song(1, Playing, "Track", "Band")]);
    h.at(34);
    h.os.0.lock().unwrap().now = s(35);
    h.sessions(vec![song(1, Playing, "Other", "Band")]);
    assert_eq!(
        h.spans(),
        [
            closed("controls", "band|track", 0, 20, Paused),
            closed("controls", "band|track", 25, 35, Superseded),
        ],
        "it counted"
    );
    assert_eq!(requested(&mut h), []);

    // Excluded app.
    let mut h = H::default();
    h.t.set_excluded_apps(["spotify.exe".to_owned()]);
    h.sessions(vec![song(1, Playing, "Track", "Band")]);
    h.at(60);
    assert_eq!(requested(&mut h), []);

    // Song covers off; switched on mid-watch it is asked for at the next
    // event.
    let mut h = H::new(MediaConfig {
        song_covers: false,
        ..MediaConfig::default()
    });
    h.sessions(vec![song(1, Playing, "Track", "Band")]);
    h.at(60);
    assert_eq!(requested(&mut h), []);
    h.t.set_settings(MediaConfig::default());
    assert_eq!(requested(&mut h).len(), 1);
    // Off again: pending requests are dropped.
    h.sessions(vec![song(1, Playing, "Next", "Band")]);
    h.at(100);
    h.t.set_settings(MediaConfig {
        song_covers: false,
        ..MediaConfig::default()
    });
    assert_eq!(requested(&mut h), []);
}

// ---------------------------------------------------------------- session refreshes

#[test]
fn a_session_list_change_gets_two_follow_up_looks_that_end_by_themselves() {
    use super::{FOLLOW_UPS, Refreshes, SETTLE, WakeReason};
    use std::time::{Duration, Instant};
    let t0 = Instant::now();
    let mut r = Refreshes::default();
    assert_eq!(r.next(), None, "idle: no timer");
    r.woken(WakeReason::Sessions, t0);
    // A burst does not add more looks.
    r.woken(WakeReason::Properties, t0 + Duration::from_millis(10));
    r.woken(WakeReason::Sessions, t0 + Duration::from_millis(20));
    assert_eq!(r.next(), Some(t0 + SETTLE));
    let mut looks = Vec::new();
    while let Some(at) = r.next() {
        assert!(r.take_due(at));
        looks.push(at - t0);
        assert!(looks.len() < 10, "never ends");
    }
    let ms = Duration::from_millis(20);
    assert_eq!(looks, [SETTLE, FOLLOW_UPS[0] + ms, FOLLOW_UPS[1] + ms]);
    assert_eq!(r.next(), None, "idle again: no timer left");
    // A property change alone: just the settle look.
    r.woken(WakeReason::Properties, t0);
    assert!(r.take_due(t0 + SETTLE));
    assert_eq!(r.next(), None);
    // Suspend / switching off / stop cancel everything pending.
    r.woken(WakeReason::Sessions, t0);
    r.set_retry(Some(t0 + Duration::from_secs(30)));
    r.cancel();
    assert_eq!(r.next(), None);
    assert!(!r.take_due(t0 + Duration::from_secs(60)));
}

#[test]
fn subscription_retries_are_bounded() {
    use super::{Backoff, SUBSCRIBE_RETRIES};
    use std::time::Instant;
    let t0 = Instant::now();
    let mut b = Backoff::default();
    for wait in SUBSCRIBE_RETRIES {
        b.failed(t0);
        assert_eq!(b.next(), Some(t0 + wait));
    }
    b.failed(t0);
    assert_eq!(b.next(), None, "gives up until the next notification");
    b.succeeded();
    b.failed(t0);
    assert_eq!(b.next(), Some(t0 + SUBSCRIBE_RETRIES[0]));
}

#[test]
fn extra_looks_at_the_same_sessions_neither_double_spans_nor_restart_the_30_s() {
    let mut h = H::default();
    let list = vec![song(1, Playing, "Track", "Band")];
    h.sessions(list.clone());
    // The follow-up looks and retries re-read the same list.
    for t in [1, 5, 6, 31, 35] {
        h.at(t);
        h.sessions(list.clone());
    }
    h.at(60);
    assert_eq!(
        h.spans(),
        [open("controls", "band|track", 0)],
        "counted from 0 s, once"
    );
}
