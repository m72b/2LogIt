//! Application tracking logic, independent of Win32.
//!
//! The [`Tracker`] turns OS observations (foreground changes, process exits,
//! idle state, lock / sleep notifications, user exclusions) into
//! `app_running` and `app_foreground` spans. Everything it asks the OS goes
//! through the [`AppOs`] trait, so the logic is unit-tested with a fake OS
//! (see the tests at the bottom); `os_win.rs` is the real implementation.
//!
//! What it reports goes through the [`Gate`], which stores only
//! applications the user really had in front.
//!
//! Rules (see ADR 0003):
//! * An executable becomes a *known application* once one of its processes
//!   owns a visible, top-level, non-minimised foreground window. Known
//!   applications are persisted as `application` subjects, so on later runs
//!   they are tracked for `app_running` even when they start hidden.
//! * `app_running`: from the earliest creation time of the application's
//!   processes until its last process exits (exit time from the OS). All
//!   processes of one executable share one span (reference count). A start
//!   is never placed before the end of the application's previous
//!   `app_running` span or before the last resume from sleep.
//! * `app_foreground`: while the application owns the foreground window,
//!   the session is unlocked and connected, the machine is awake and the
//!   user is not idle.
//! * Identity: lowercase executable file name (`code.exe`); UWP apps hosted
//!   by `ApplicationFrameHost.exe` use their AppUserModelID. Display names
//!   come from the version resource. No paths, titles or command lines.
//! * Games (Feature 6, ADR 0004): executables linked to a game (or a pending
//!   candidate) also produce `game_session` spans on the game's subject,
//!   from the first linked process's start to the last one's exit (all
//!   executables of a game aggregate). Only while the game source is the
//!   engine. Idle never applies while such an executable is in front. New
//!   candidates are found on a strong signal (see [`super::games`]).
//! * Media (Feature 7a, ADR 0005): processes of known local video players are
//!   reported to [`PlayerHooks`] (start and exact exit), and idle never
//!   applies while the app in front plays video ([`Input::MediaPlaying`]).
//! * Websites (Feature 5, ADR 0009): the browser extension reports the host
//!   name in front ([`Input::Site`]). It becomes a `web_active` span only
//!   inside the foreground span of that browser, so idle, lock and sleep end
//!   it too. A report counts for [`SITE_LEASE_MS`]; the extension repeats it.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;

use twologit_core::config::{IDLE_THRESHOLD_RANGE_SECS, WebConfig};
use twologit_core::query::GameSignal;
use twologit_core::web::site_matches;
use twologit_core::{
    ActivityKind, EndReason, MetaKey, ProviderEvent, ProviderMetadata, SharedSink, SourceId,
    SourceKind, SpanKey, SpanStart, SubjectKind, SubjectRef, TzOffsetMin, UtcMillis,
};
pub use twologit_storage::games::GameRef;
use twologit_storage::games::engine_game_key;

use super::games::{GameDir, may_ask};
use super::gate::Gate;

/// Source id of this provider.
pub const SOURCE_ID: &str = "windows.apps";
pub const SOURCE_NAME: &str = "Windows applications";

/// Idle check interval while a foreground span is open.
pub const ACTIVE_IDLE_CHECK_MS: u64 = 30_000;
/// Idle check interval while idle (to notice the user coming back).
pub const IDLE_RESUME_CHECK_MS: u64 = 5_000;
/// With [`Fullscreen::Busy`] the user counts as idle only after this many
/// times the idle threshold without input.
pub const BUSY_IDLE_FACTOR: u64 = 2;
/// A foreground end caused by the shell, the secure desktop or an invisible
/// window is held this long: if the session locks meanwhile, the reason
/// becomes `lock` (the lock notification often arrives after the switch).
pub const LOCK_GRACE_MS: u64 = 2_000;
/// A running span may start at most this far after "now" (when the clock
/// went backwards behind the previous span's end); further ahead it is
/// postponed. Well inside the writer's 60 s future-time clamp.
pub const MAX_START_AHEAD_MS: UtcMillis = 30_000;
/// Process snapshot interval (hidden starts of known applications).
pub const SNAPSHOT_INTERVAL_MS: u64 = 60_000;
/// Re-check interval while the foreground window cannot be classified yet:
/// it is not visible yet (many apps are activated before they are shown,
/// and no new foreground event follows) or a UWP frame has no app window
/// yet. A short-lived timer only in that transient state.
pub const PENDING_RETRY_MS: u64 = 250;
/// Exclusive full screen counts as a game signal only when a check this long
/// after the first sighting still sees it with the same app in front.
pub const FULLSCREEN_CONFIRM_MS: u64 = 5_000;
/// Give up after this many re-checks (3 s).
pub const PENDING_MAX_RETRIES: u32 = 12;
/// At most this many processes are watched per application; the rest are
/// found by the re-scan when the watched ones have exited.
pub const MAX_WATCHED_PER_APP: usize = 64;
/// A reported site that was not repeated for this long is no longer in front
/// (the extension repeats it every 20 s; it may have been removed).
pub const SITE_LEASE_MS: u64 = 65_000;
/// Browser helpers remembered at once (one per open browser profile).
const MAX_SITE_REPORTS: usize = 32;
/// Remembered recently exited processes (guards against re-adopting a
/// process that is still listed while it is being torn down).
const MAX_DEAD: usize = 256;

/// Executables that never become applications: shell and system hosts
/// whose windows are part of Windows itself rather than an app the user
/// chose to use. The lock screen is handled separately
/// ([`LOCK_SCREEN_EXECUTABLES`]); `explorer.exe` counts only for file
/// windows ([`EXPLORER_APP_CLASSES`]).
pub const IGNORED_EXECUTABLES: &[&str] = &[
    // UWP frame whose app could not be resolved (yet).
    "applicationframehost.exe",
    // Start menu, search, taskbar flyouts, notification centre, quick settings.
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
    "searchui.exe",
    "shellhost.exe",
    // Touch keyboard / emoji panel / IME.
    "textinputhost.exe",
    "ctfmon.exe",
    // System processes and hosts.
    "dwm.exe",
    "csrss.exe",
    "winlogon.exe",
    "sihost.exe",
    "svchost.exe",
    "taskhostw.exe",
    "runtimebroker.exe",
    "backgroundtaskhost.exe",
    "dllhost.exe",
    "rundll32.exe",
    "consent.exe",
    "credentialuibroker.exe",
    "pickerhost.exe",
    "openwith.exe",
    "smartscreen.exe",
    // Our own engine (never has visible windows; listed for completeness).
    "2logit-engine.exe",
];

/// The lock / sign-in screen: foreground time ends with reason `lock`.
pub const LOCK_SCREEN_EXECUTABLES: &[&str] = &["lockapp.exe", "logonui.exe"];

/// `explorer.exe` windows that are a file manager the user works in. Every
/// other explorer window (desktop, taskbar, Alt+Tab, task view, dialogs)
/// is the shell and counts as "no application in front".
pub const EXPLORER_APP_CLASSES: &[&str] = &["CabinetWClass", "ExploreWClass"];

const FRAME_HOST: &str = "applicationframehost.exe";

pub type Hwnd = isize;
pub type WatchId = u64;

/// A process instance: pid plus creation time (pids are reused).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProcId {
    pub pid: u32,
    pub created_ms: UtcMillis,
}

/// What the OS layer reports about a process of the current session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    pub id: ProcId,
    /// File name of the image as on disk (`Code.exe`), never a path.
    pub exe_name: String,
    /// FileDescription, else ProductName, of the version resource.
    pub product_name: Option<String>,
    pub publisher: Option<String>,
    pub product_version: Option<String>,
    /// Whether the executable lives under a game library folder (decided
    /// from the path in memory by the OS layer; the path is not kept).
    pub game_dir: GameDir,
}

/// What the OS layer reports about a window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub pid: u32,
    pub class: String,
    pub visible: bool,
    /// The window is its own root (not a child window).
    pub top_level: bool,
    pub minimized: bool,
    /// Hidden by DWM (another virtual desktop, a suspended UWP frame).
    pub cloaked: bool,
}

/// The OS calls the tracker needs. All methods are cheap and non-blocking.
pub trait AppOs {
    /// Wall clock, UTC epoch milliseconds.
    fn now_ms(&self) -> UtcMillis;
    fn tz_offset_min(&self) -> TzOffsetMin;
    /// Monotonic milliseconds (for timers).
    fn mono_ms(&self) -> u64;
    /// The current foreground window, 0 if none.
    fn foreground_window(&self) -> Hwnd;
    fn window_info(&self, hwnd: Hwnd) -> Option<WindowInfo>;
    /// The process of a child window of `frame` that does not belong to
    /// `host_pid` (a UWP app's CoreWindow inside its ApplicationFrameHost
    /// frame).
    fn hosted_app_pid(&self, frame: Hwnd, host_pid: u32) -> Option<u32>;
    /// Facts about a live process of this session; `None` for other
    /// sessions, our own process, or if it cannot be opened.
    fn process_info(&mut self, pid: u32) -> Option<ProcInfo>;
    /// The AppUserModelID of a packaged process.
    fn app_user_model_id(&self, pid: u32) -> Option<String>;
    /// Live processes of this session whose lowercase executable file name
    /// is in `exe_names`.
    fn find_processes(&mut self, exe_names: &HashSet<String>) -> Vec<ProcInfo>;
    /// Start watching a process for exit. The platform later delivers
    /// [`Input::ProcessExited`] with this id (immediately if it has already
    /// exited). `None` if the process cannot be opened or is not `proc`
    /// (pid reused).
    fn watch_exit(&mut self, proc: ProcId) -> Option<WatchId>;
    /// Stop watching and release the handle. Idempotent.
    fn unwatch(&mut self, watch: WatchId);
    /// Milliseconds since the last keyboard/mouse input in this session.
    fn idle_ms(&self) -> u64;
    /// Whether a full-screen app, game or presentation is running.
    fn fullscreen(&self) -> Fullscreen;
}

/// Full-screen state (`SHQueryUserNotificationState`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Fullscreen {
    #[default]
    No,
    /// `QUNS_BUSY`: some app is full screen (an F11 browser, a video
    /// player). Suppresses idle only up to [`BUSY_IDLE_FACTOR`] times the
    /// idle threshold.
    Busy,
    /// `QUNS_RUNNING_D3D_FULL_SCREEN` (exclusive full-screen game): never
    /// idle, and a game signal for the app in front.
    Exclusive,
    /// `QUNS_PRESENTATION_MODE`: never idle (not a game signal).
    Presentation,
}

/// The tracker's link to the rest of game tracking (engine side: writer
/// jobs and the toast notifier). Calls must not block.
pub trait GameHooks: Send {
    /// A new candidate was found. Called before its first provisional
    /// `game_session` span is emitted, so a writer job queued here runs
    /// before that span is stored.
    fn candidate_detected(&mut self, candidate: CandidateInfo);
    /// A candidate's open provisional session was just ended after an
    /// answer: bring its corrections up to date (queued after the end).
    fn reconcile(&mut self, exe_key: &str);
}

/// The tracker's link to media tracking: processes of local video players
/// (the hooks pick them by executable key). Calls must not block.
pub trait PlayerHooks: Send {
    /// Whether processes of this executable are of interest.
    fn wants(&self, exe_key: &str) -> bool;
    /// A process of a wanted executable is now tracked.
    fn started(&mut self, exe_key: &str, proc: ProcId);
    /// A tracked process of a wanted executable has exited (or stopped
    /// being tracked) at `at_ms`.
    fn exited(&mut self, proc: ProcId, at_ms: UtcMillis);
}

/// A candidate as the tracker found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateInfo {
    pub exe_key: String,
    /// File name as on disk.
    pub exe_name: String,
    pub suggested_name: Option<String>,
    pub signal: GameSignal,
    /// Provisional game subject (`exe:<exe key>`).
    pub game: GameRef,
    pub at_ms: UtcMillis,
}

/// Game state loaded at start-up.
#[derive(Debug, Clone, Default)]
pub struct GamesInit {
    /// `[games] source = "engine"`: record game sessions and look for
    /// candidates.
    pub enabled: bool,
    pub links: Vec<(String, GameRef)>,
    pub pending: Vec<(String, GameRef)>,
    /// Executables never to ask about.
    pub asked: Vec<String>,
}

#[derive(Debug, Clone)]
struct GameLink {
    game: GameRef,
    pending: bool,
}

struct OpenGame {
    since: UtcMillis,
    exes: HashSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinEventKind {
    Foreground,
    MinimizeStart,
    MinimizeEnd,
    DesktopSwitch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionChange {
    Lock,
    Unlock,
    /// Console or remote disconnect (fast user switching, RDP).
    Disconnect,
    Connect,
}

/// Everything the tracker reacts to.
#[derive(Debug)]
pub enum Input {
    WinEvent {
        kind: WinEventKind,
        hwnd: Hwnd,
    },
    ProcessExited {
        watch: WatchId,
        exit_ms: UtcMillis,
    },
    /// The user excluded (or re-included) the application `key`.
    SetExcluded {
        key: String,
        excluded: bool,
    },
    SetIdleThreshold {
        secs: u32,
    },
    /// The machine is going to sleep; `done` is signalled once every span
    /// end has been emitted.
    Suspend {
        at_ms: UtcMillis,
        done: Option<mpsc::Sender<()>>,
    },
    /// The user pauses tracking; goes on with [`Input::Resume`].
    Pause {
        at_ms: UtcMillis,
    },
    Resume {
        at_ms: UtcMillis,
    },
    Session(SessionChange),
    /// The game source changed: `enabled` = the engine records games.
    GameMode {
        enabled: bool,
    },
    /// An executable's game link changed (answer, mark, unmark): `link` is
    /// its game now, `None` for "not a game".
    GameLink {
        exe_key: String,
        link: Option<GameRef>,
    },
    /// Application keys that are playing video right now (media tracking):
    /// idle never applies while one of them is in front.
    MediaPlaying {
        keys: Vec<String>,
    },
    /// Website tracking settings.
    Web(WebConfig),
    /// The user excluded (or re-included) a website.
    SetSiteExcluded {
        site: String,
        excluded: bool,
    },
    /// The site in front in `browser` (an application key), reported by the
    /// helper process `helper`; `None`: no site.
    Site {
        helper: u32,
        browser: String,
        site: Option<String>,
    },
    /// End the provider thread (handled by the thread loop).
    Stop,
}

/// Start-up state loaded from the database.
#[derive(Debug, Clone, Default)]
pub struct AppsInit {
    /// Keys of application subjects that are not excluded.
    pub known: Vec<String>,
    /// Keys of excluded application subjects.
    pub excluded: Vec<String>,
    /// Per key: end of the latest local `app_running` span.
    pub last_running_end: HashMap<String, UtcMillis>,
    pub idle_threshold_secs: u32,
    pub games: GamesInit,
    /// `[games] extra_game_folders` (used by the OS layer).
    pub extra_game_folders: Vec<String>,
    /// `[web]`.
    pub web: WebConfig,
    /// Websites the user excluded.
    pub excluded_sites: Vec<String>,
    /// The user's pause is still on: record nothing until [`Input::Resume`].
    pub paused: bool,
    /// Report every span, also those the [`Gate`] would leave out (tests).
    pub record_all: bool,
}

/// What one browser helper last said.
struct SiteReport {
    browser: String,
    site: Option<String>,
    /// Order in which the site changed: the latest one is in front.
    changed: u64,
    at_ms: UtcMillis,
    mono_ms: u64,
}

/// One application as resolved from a window or process.
#[derive(Debug, Clone)]
struct Resolved {
    key: String,
    subject: SubjectRef,
    metadata: Option<ProviderMetadata>,
    proc: ProcInfo,
    /// Key is the exe name (findable by a process snapshot), not an AUMID.
    exe_key: bool,
}

/// What is in front.
enum Target {
    /// No application: no window, the desktop / taskbar / shell, a
    /// minimised or invisible window, an ignored or excluded executable.
    Nothing,
    /// The lock screen.
    LockScreen,
    /// Not classifiable yet: an invisible or cloaked window, or a UWP
    /// frame whose app window is not attached yet. Re-checked shortly.
    /// `key` is the executable key when the owning process is known.
    Pending {
        key: Option<String>,
    },
    App(Box<Resolved>),
}

struct Foreground {
    key: String,
    hwnd: Hwnd,
    subject: SubjectRef,
    metadata: Option<ProviderMetadata>,
    /// Start of the open foreground span, if one is open.
    open_since: Option<UtcMillis>,
}

struct App {
    subject: SubjectRef,
    metadata: Option<ProviderMetadata>,
    exe_key: bool,
    procs: HashMap<ProcId, WatchId>,
    /// Start of the open `app_running` span, if one is open.
    running_since: Option<UtcMillis>,
    /// For game candidates: file name, product name and game folder.
    exe_name: String,
    product_name: Option<String>,
    game_dir: GameDir,
}

pub struct Tracker<O: AppOs> {
    os: O,
    out: Gate,
    source: SourceId,
    idle_threshold_ms: u64,
    known: HashSet<String>,
    excluded: HashSet<String>,
    last_running_end: HashMap<String, UtcMillis>,
    /// Applications with watched processes.
    apps: HashMap<String, App>,
    watches: HashMap<WatchId, (String, ProcId)>,
    dead: Vec<ProcId>,
    key_ids: HashMap<String, u64>,
    next_key_id: u64,
    fg: Option<Foreground>,
    idle: bool,
    locked: bool,
    disconnected: bool,
    suspended: bool,
    /// No span may start before this (last resume from sleep).
    min_start_ms: UtcMillis,
    idle_check_at: Option<u64>,
    snapshot_at: Option<u64>,
    pending_retry: Option<(Hwnd, u32, u64)>,
    /// A held foreground end: (app key, end time, mono deadline).
    deferred_end: Option<(String, UtcMillis, u64)>,
    /// Apps none of whose processes could be watched, with the mono time
    /// of the last attempt (looked up again at most every
    /// [`SNAPSHOT_INTERVAL_MS`]).
    unwatchable: HashMap<String, u64>,
    // ---- games
    games_enabled: bool,
    game_hooks: Option<Box<dyn GameHooks>>,
    /// Executable -> its game (or pending candidate).
    game_links: HashMap<String, GameLink>,
    /// Executables never to ask about again.
    game_asked: HashSet<String>,
    /// Open `game_session` spans by game key.
    games_open: HashMap<String, OpenGame>,
    /// Executable -> the game key whose open session it counts for.
    exe_in_game: HashMap<String, String>,
    /// First sighting of exclusive full screen: (app in front, mono time).
    /// The signal counts only if a later check still sees it with the same
    /// app in front (the state is system-wide and lags an Alt+Tab).
    fullscreen_probe: Option<(String, u64)>,
    /// The confirming check.
    fullscreen_check_at: Option<u64>,
    // ---- media
    player_hooks: Option<Box<dyn PlayerHooks>>,
    /// Application keys playing video (never idle while in front).
    media_video: HashSet<String>,
    /// Last moment idle was known not to apply to the app in front (video,
    /// game, full screen): idle ends are never backdated before it.
    exempt_seen: Option<(String, UtcMillis)>,
    // ---- websites
    web: WebConfig,
    excluded_sites: HashSet<String>,
    site_reports: HashMap<u32, SiteReport>,
    site_changes: u64,
    /// The open `web_active` span: site and start.
    site_open: Option<(String, UtcMillis)>,
}

impl<O: AppOs> Tracker<O> {
    pub fn new(os: O, sink: SharedSink, init: AppsInit) -> Self {
        let excluded: HashSet<String> = init.excluded.into_iter().collect();
        let mut game_links = HashMap::new();
        for (exe, game) in init.games.links {
            game_links.insert(
                exe,
                GameLink {
                    game,
                    pending: false,
                },
            );
        }
        for (exe, game) in init.games.pending {
            game_links.insert(
                exe,
                GameLink {
                    game,
                    pending: true,
                },
            );
        }
        let mut game_asked: HashSet<String> = init.games.asked.into_iter().collect();
        game_asked.extend(game_links.keys().cloned());
        // Game executables are known applications (found by the snapshot
        // even when they start without a window in front).
        let known = init
            .known
            .into_iter()
            .chain(game_links.keys().cloned())
            .filter(|k| !excluded.contains(k) && !is_ignored(k))
            .collect();
        Self {
            os,
            out: Gate::new(sink, init.record_all),
            source: SourceId::new(SOURCE_ID).expect("valid source id"),
            idle_threshold_ms: u64::from(clamp_threshold(init.idle_threshold_secs)) * 1000,
            known,
            excluded,
            last_running_end: init.last_running_end,
            apps: HashMap::new(),
            watches: HashMap::new(),
            dead: Vec::new(),
            key_ids: HashMap::new(),
            next_key_id: 0,
            fg: None,
            idle: false,
            locked: false,
            disconnected: false,
            suspended: init.paused,
            min_start_ms: 0,
            idle_check_at: None,
            snapshot_at: None,
            pending_retry: None,
            deferred_end: None,
            unwatchable: HashMap::new(),
            games_enabled: init.games.enabled,
            game_hooks: None,
            game_links,
            game_asked,
            games_open: HashMap::new(),
            exe_in_game: HashMap::new(),
            fullscreen_probe: None,
            fullscreen_check_at: None,
            player_hooks: None,
            media_video: HashSet::new(),
            exempt_seen: None,
            web: init.web,
            excluded_sites: init.excluded_sites.into_iter().collect(),
            site_reports: HashMap::new(),
            site_changes: 0,
            site_open: None,
        }
    }

    /// Where processes of local video players are reported (media tracking).
    pub fn set_player_hooks(&mut self, hooks: Box<dyn PlayerHooks>) {
        self.player_hooks = Some(hooks);
    }

    fn player_started(&mut self, key: &str, proc: ProcId) {
        if let Some(hooks) = self.player_hooks.as_mut().filter(|h| h.wants(key)) {
            hooks.started(key, proc);
        }
    }

    fn player_exited(&mut self, key: &str, proc: ProcId, at: UtcMillis) {
        if let Some(hooks) = self.player_hooks.as_mut().filter(|h| h.wants(key)) {
            hooks.exited(proc, at);
        }
    }

    /// Media tracking reports which apps play video now.
    fn set_media_playing(&mut self, keys: Vec<String>) {
        let keys: HashSet<String> = keys.into_iter().map(|k| k.trim().to_lowercase()).collect();
        // Video stopped in the app in front: it was in use (watched) until
        // now, so a later idle end is never backdated before this moment.
        if let Some(key) = self
            .fg
            .as_ref()
            .filter(|f| self.media_video.contains(&f.key) && !keys.contains(&f.key))
            .map(|f| f.key.clone())
        {
            self.note_exempt(&key);
        }
        self.media_video = keys;
        // Video started in the app in front while the user counted as idle:
        // its foreground time resumes now (not backdated).
        let waiting = self
            .fg
            .as_ref()
            .is_some_and(|f| f.open_since.is_none() && self.media_video.contains(&f.key));
        if self.idle && waiting && self.can_track_foreground() {
            let now = self.os.now_ms();
            self.start_foreground(now);
        }
    }

    /// Where new game candidates go. Without hooks, known games are still
    /// recorded but nothing new is detected.
    pub fn set_game_hooks(&mut self, hooks: Box<dyn GameHooks>) {
        self.game_hooks = Some(hooks);
    }

    /// Register the source, pick up running known applications and the
    /// current foreground window.
    pub fn start(&mut self) {
        self.emit(ProviderEvent::RegisterSource {
            id: self.source.clone(),
            kind: SourceKind::LocalObserver,
            display_name: SOURCE_NAME.into(),
        });
        self.snapshot();
        let hwnd = self.os.foreground_window();
        self.foreground_changed(hwnd);
        self.reschedule_snapshot();
    }

    /// Release every process watch (the thread is ending). Open spans are
    /// closed by the writer at shutdown.
    pub fn shutdown(&mut self) {
        // A held end keeps its real time instead of the shutdown time.
        self.flush_deferred_end(EndReason::Superseded);
        self.out.flush_due(self.os.mono_ms());
        for (watch, _) in self.watches.drain() {
            self.os.unwatch(watch);
        }
        self.apps.clear();
    }

    pub fn handle(&mut self, input: Input) {
        match input {
            Input::WinEvent { kind, hwnd } => self.win_event(kind, hwnd),
            Input::ProcessExited { watch, exit_ms } => self.process_exited(watch, exit_ms),
            Input::SetExcluded { key, excluded } => self.set_excluded(&key, excluded),
            Input::SetIdleThreshold { secs } => self.set_idle_threshold(secs),
            Input::Suspend { at_ms, done } => {
                self.suspend(at_ms, EndReason::Sleep);
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
            Input::Pause { at_ms } => self.suspend(at_ms, EndReason::Paused),
            Input::Resume { at_ms } => self.resume(at_ms),
            Input::Session(change) => self.session(change),
            Input::GameMode { enabled } => self.set_games_enabled(enabled),
            Input::GameLink { exe_key, link } => self.game_link_changed(&exe_key, link),
            Input::MediaPlaying { keys } => self.set_media_playing(keys),
            Input::Web(config) => {
                self.web = config;
                if !self.web.enabled {
                    self.site_reports.clear();
                }
                self.sync_site(self.os.now_ms(), EndReason::UserEdit);
            }
            Input::SetSiteExcluded { site, excluded } => {
                if excluded {
                    self.excluded_sites.insert(site);
                } else {
                    self.excluded_sites.remove(&site);
                }
                self.sync_site(self.os.now_ms(), EndReason::UserEdit);
            }
            Input::Site {
                helper,
                browser,
                site,
            } => self.site_reported(helper, browser, site),
            Input::Stop => {}
        }
        self.reschedule_snapshot();
    }

    /// Milliseconds until the next timer, `None` if no timer is needed.
    pub fn next_wake_in_ms(&self) -> Option<u64> {
        let now = self.os.mono_ms();
        [
            self.idle_check_at,
            self.snapshot_at,
            self.pending_retry.map(|(_, _, at)| at),
            self.deferred_end.as_ref().map(|(_, _, at)| *at),
            self.fullscreen_check_at,
            self.site_lease_ends_at(),
            // While an end is held, whether the span was long enough is
            // only known afterwards.
            self.out.next_due().filter(|_| self.deferred_end.is_none()),
        ]
        .into_iter()
        .flatten()
        .min()
        .map(|at| at.saturating_sub(now))
    }

    /// Run the timers that are due.
    pub fn on_timer(&mut self) {
        let now = self.os.mono_ms();
        if self
            .deferred_end
            .as_ref()
            .is_some_and(|(_, _, at)| *at <= now)
        {
            self.flush_deferred_end(EndReason::Superseded);
        }
        if let Some((hwnd, attempt, at)) = self.pending_retry {
            if at <= now {
                self.pending_retry = None;
                if self.os.foreground_window() == hwnd {
                    self.foreground_changed_attempt(hwnd, attempt + 1);
                }
            }
        }
        if self.idle_check_at.is_some_and(|at| at <= now) {
            self.idle_check();
        }
        if self.fullscreen_check_at.is_some_and(|at| at <= now) {
            self.fullscreen_check_at = None;
            self.check_fullscreen_candidate();
        }
        self.expire_site_reports(now);
        if self.deferred_end.is_none() {
            self.out.flush_due(now);
        }
        if self.snapshot_at.is_some_and(|at| at <= now) {
            self.snapshot_at = None;
            self.snapshot();
        }
        self.reschedule_snapshot();
    }

    // ------------------------------------------------------------ events

    fn win_event(&mut self, kind: WinEventKind, hwnd: Hwnd) {
        match kind {
            WinEventKind::Foreground => self.foreground_changed(hwnd),
            WinEventKind::MinimizeStart => {
                // The window may still report "not minimised" while the
                // animation runs, so act on the event itself.
                if self.fg.as_ref().is_some_and(|f| f.hwnd == hwnd) {
                    let now = self.os.now_ms();
                    self.end_foreground(now, EndReason::Superseded);
                    self.fg = None;
                    self.idle_check_at = None;
                }
            }
            WinEventKind::MinimizeEnd | WinEventKind::DesktopSwitch => {
                let current = self.os.foreground_window();
                self.foreground_changed(current);
            }
        }
    }

    fn foreground_changed(&mut self, hwnd: Hwnd) {
        self.foreground_changed_attempt(hwnd, 0);
    }

    fn foreground_changed_attempt(&mut self, hwnd: Hwnd, attempt: u32) {
        if self.suspended {
            return;
        }
        let now = self.os.now_ms();
        if attempt == 0 {
            self.pending_retry = None;
        }
        // Back from idle before the next idle check noticed it: credit the
        // app that is still in front from the last input on.
        self.resume_if_input();
        match self.classify(hwnd) {
            Target::App(app) => {
                let app = *app;
                self.known.insert(app.key.clone());
                self.adopt_for_foreground(&app);
                if let Some(fg) = self.fg.as_mut().filter(|f| f.key == app.key) {
                    // Another window of the same app: the span continues.
                    fg.hwnd = hwnd;
                    self.start_foreground(now);
                    return;
                }
                self.end_foreground(now, EndReason::Superseded);
                self.fg = Some(Foreground {
                    key: app.key,
                    hwnd,
                    subject: app.subject,
                    metadata: app.metadata,
                    open_since: None,
                });
                self.start_foreground(now);
            }
            Target::LockScreen => {
                self.flush_deferred_end(EndReason::Lock);
                self.end_foreground(now, EndReason::Lock);
                self.fg = None;
                self.idle_check_at = None;
            }
            Target::Pending { key } => {
                if attempt < PENDING_MAX_RETRIES {
                    self.pending_retry =
                        Some((hwnd, attempt, self.os.mono_ms() + PENDING_RETRY_MS));
                }
                if key.is_some() && self.fg.as_ref().map(|f| &f.key) == key.as_ref() {
                    // Another (not yet visible) window of the app in front:
                    // its span continues.
                    return;
                }
                self.defer_end_foreground(now);
                self.fg = None;
                self.idle_check_at = None;
            }
            Target::Nothing => {
                self.defer_end_foreground(now);
                self.fg = None;
                self.idle_check_at = None;
            }
        }
    }

    fn classify(&mut self, hwnd: Hwnd) -> Target {
        if hwnd == 0 {
            return Target::Nothing;
        }
        let Some(window) = self.os.window_info(hwnd) else {
            return Target::Nothing;
        };
        if !window.top_level || window.minimized {
            return Target::Nothing;
        }
        let proc = self.os.process_info(window.pid);
        let exe = proc.as_ref().map(|p| p.exe_name.to_lowercase());
        if !window.visible || window.cloaked {
            let key = exe.filter(|e| e != FRAME_HOST);
            return Target::Pending { key };
        }
        let (Some(proc), Some(exe)) = (proc, exe) else {
            return Target::Nothing;
        };
        if LOCK_SCREEN_EXECUTABLES.contains(&exe.as_str()) {
            return Target::LockScreen;
        }
        if exe == FRAME_HOST {
            // A UWP app: the frame belongs to ApplicationFrameHost, the
            // content (CoreWindow) to the app's own process.
            let Some(app_pid) = self.os.hosted_app_pid(hwnd, window.pid) else {
                return Target::Pending { key: None };
            };
            let Some(app_proc) = self.os.process_info(app_pid) else {
                return Target::Pending { key: None };
            };
            let aumid = self.os.app_user_model_id(app_pid);
            return self.resolve(app_proc, aumid);
        }
        if exe == "explorer.exe" && !EXPLORER_APP_CLASSES.contains(&window.class.as_str()) {
            return Target::Nothing;
        }
        self.resolve(proc, None)
    }

    /// Build the application identity for a process (`aumid` for UWP apps).
    fn resolve(&self, proc: ProcInfo, aumid: Option<String>) -> Target {
        let exe = proc.exe_name.to_lowercase();
        let (key, exe_key) = match &aumid {
            Some(id) => (id.trim().to_lowercase(), false),
            None => (exe.clone(), true),
        };
        if key.is_empty() || is_ignored(&exe) || is_ignored(&key) || self.excluded.contains(&key) {
            return Target::Nothing;
        }
        let stem = proc
            .exe_name
            .rsplit_once('.')
            .map_or(proc.exe_name.as_str(), |(stem, _)| stem);
        let subject = [proc.product_name.as_deref(), Some(stem)]
            .into_iter()
            .flatten()
            .filter(|name| !name.trim().is_empty())
            .find_map(|name| SubjectRef::application(&key, name).ok());
        let Some(subject) = subject else {
            tracing::debug!("skipping an application whose key is not a valid subject");
            return Target::Nothing;
        };
        let mut meta = ProviderMetadata::new();
        let mut put = |k: MetaKey, v: Option<&str>| {
            if let Some(v) = v.map(str::trim).filter(|v| !v.is_empty()) {
                let _ = meta.insert(k, v);
            }
        };
        put(MetaKey::Publisher, proc.publisher.as_deref());
        put(MetaKey::ProductVersion, proc.product_version.as_deref());
        if !exe_key {
            put(MetaKey::AppId, aumid.as_deref());
            put(MetaKey::ExeName, Some(&exe));
        }
        Target::App(Box::new(Resolved {
            key,
            subject,
            metadata: (!meta.is_empty()).then_some(meta),
            proc,
            exe_key,
        }))
    }

    fn can_track_foreground(&self) -> bool {
        !self.suspended && !self.locked && !self.disconnected
    }

    /// Open the foreground span of the current foreground app at `at`,
    /// unless tracking is paused or the user is idle.
    fn start_foreground(&mut self, at: UtcMillis) {
        if !self.can_track_foreground() {
            return;
        }
        if self.fg.as_ref().is_none_or(|f| f.open_since.is_some()) {
            return;
        }
        let idle_ms = self.os.idle_ms();
        if self.user_idle(idle_ms) {
            self.idle = true;
            self.idle_check_at = Some(self.os.mono_ms() + IDLE_RESUME_CHECK_MS);
            return;
        }
        // A held end must reach the writer before any new start.
        self.flush_deferred_end(EndReason::Superseded);
        let Some(fg) = &self.fg else { return };
        let (key, subject, metadata) = (fg.key.clone(), fg.subject.clone(), fg.metadata.clone());
        self.idle = false;
        let at = at.max(self.min_start_ms);
        let running = self
            .apps
            .get(&key)
            .is_some_and(|a| a.running_since.is_some());
        let parent = running.then(|| self.span_key(&key, ActivityKind::AppRunning));
        let mut start = SpanStart::observed(
            self.span_key(&key, ActivityKind::AppForeground),
            subject,
            ActivityKind::AppForeground,
            at,
            self.os.tz_offset_min(),
        );
        start.parent = parent;
        start.metadata = metadata;
        self.emit(ProviderEvent::SpanStarted(start));
        if let Some(fg) = &mut self.fg {
            fg.open_since = Some(at);
        }
        self.idle_check_at = Some(self.os.mono_ms() + ACTIVE_IDLE_CHECK_MS);
        self.sync_site(at, EndReason::Superseded);
        self.check_fullscreen_candidate();
    }

    fn end_foreground(&mut self, at: UtcMillis, reason: EndReason) {
        let Some(fg) = &mut self.fg else { return };
        let Some(since) = fg.open_since.take() else {
            return;
        };
        let key = fg.key.clone();
        self.end_site(at.max(since), reason);
        self.emit_end(&key, ActivityKind::AppForeground, at.max(since), reason);
    }

    /// End the foreground span at `at`, but hold the end for
    /// [`LOCK_GRACE_MS`]: the shell, the secure desktop or an invisible
    /// window in front often precedes `WTS_SESSION_LOCK`, which then turns
    /// the reason into `lock`.
    fn defer_end_foreground(&mut self, at: UtcMillis) {
        let Some(fg) = &mut self.fg else { return };
        let Some(since) = fg.open_since.take() else {
            return;
        };
        let key = fg.key.clone();
        self.end_site(at.max(since), EndReason::Superseded);
        self.flush_deferred_end(EndReason::Superseded);
        let deadline = self.os.mono_ms() + LOCK_GRACE_MS;
        self.deferred_end = Some((key, at.max(since), deadline));
    }

    /// Emit a held foreground end with `reason`.
    fn flush_deferred_end(&mut self, reason: EndReason) {
        if let Some((key, at, _)) = self.deferred_end.take() {
            self.emit_end(&key, ActivityKind::AppForeground, at, reason);
        }
    }

    // ------------------------------------------------------------ websites

    fn site_reported(&mut self, helper: u32, browser: String, site: Option<String>) {
        if !self.web.enabled {
            return;
        }
        let (at_ms, mono_ms) = (self.os.now_ms(), self.os.mono_ms());
        let same = self
            .site_reports
            .get(&helper)
            .filter(|r| r.browser == browser && r.site == site)
            .map(|r| r.changed);
        let changed = same.unwrap_or_else(|| {
            self.site_changes += 1;
            self.site_changes
        });
        if site.is_none() {
            // Nothing to remember.
            self.site_reports.remove(&helper);
        } else if self.site_reports.len() < MAX_SITE_REPORTS
            || self.site_reports.contains_key(&helper)
        {
            self.site_reports.insert(
                helper,
                SiteReport {
                    browser,
                    site,
                    changed,
                    at_ms,
                    mono_ms,
                },
            );
        }
        self.sync_site(at_ms, EndReason::Superseded);
    }

    /// The site to record now: what the browser with an open foreground span
    /// reported last, unless the user does not want it recorded.
    fn site_in_front(&self) -> Option<&str> {
        let fg = self.fg.as_ref().filter(|f| f.open_since.is_some())?;
        let site = self
            .site_reports
            .values()
            .filter(|r| r.browser == fg.key)
            .max_by_key(|r| r.changed)?
            .site
            .as_deref()?;
        let recorded = self.web.enabled
            && !self.excluded_sites.contains(site)
            && !self.web.never.iter().any(|rule| site_matches(site, rule));
        recorded.then_some(site)
    }

    /// Make the open `web_active` span match the site in front, from `at`.
    fn sync_site(&mut self, at: UtcMillis, reason: EndReason) {
        let site = self.site_in_front().map(str::to_owned);
        if self.site_open.as_ref().map(|(open, _)| open) == site.as_ref() {
            return;
        }
        if site.is_some() && self.user_idle(self.os.idle_ms()) {
            // The page changed by itself: the next idle check ends the open
            // spans at the last input.
            return;
        }
        self.end_site(at, reason);
        let Some(site) = site else { return };
        let Some((browser, since)) = self
            .fg
            .as_ref()
            .and_then(|f| Some((f.key.clone(), f.open_since?)))
        else {
            return;
        };
        let Ok(subject) = SubjectRef::website(&site) else {
            return;
        };
        let at = at.max(since);
        let mut start = SpanStart::observed(
            self.site_span_key(),
            subject,
            ActivityKind::WebActive,
            at,
            self.os.tz_offset_min(),
        );
        start.parent = Some(self.span_key(&browser, ActivityKind::AppForeground));
        let mut meta = ProviderMetadata::new();
        if meta.insert(MetaKey::Browser, browser.as_str()).is_ok() {
            start.metadata = Some(meta);
        }
        self.emit(ProviderEvent::SpanStarted(start));
        self.site_open = Some((site, at));
    }

    fn end_site(&mut self, at: UtcMillis, reason: EndReason) {
        let Some((_, since)) = self.site_open.take() else {
            return;
        };
        let key = self.site_span_key();
        self.emit(ProviderEvent::SpanEnded {
            key,
            at_ms: at.max(since),
            tz_offset_min: self.os.tz_offset_min(),
            reason,
        });
    }

    /// One key for all sites: at most one is open (a name no application key
    /// can have).
    fn site_span_key(&mut self) -> SpanKey {
        self.span_key("\u{1}site", ActivityKind::WebActive)
    }

    fn site_lease_ends_at(&self) -> Option<u64> {
        let oldest = self.site_reports.values().map(|r| r.mono_ms).min()?;
        Some(oldest + SITE_LEASE_MS)
    }

    /// Forget reports that were not repeated. The open span ends when its
    /// site was last heard of.
    fn expire_site_reports(&mut self, mono_now: u64) {
        let mut last_heard = None;
        let front = self.fg.as_ref().map(|f| f.key.clone());
        self.site_reports.retain(|_, r| {
            let keep = r.mono_ms + SITE_LEASE_MS > mono_now;
            if !keep && front.as_ref() == Some(&r.browser) {
                last_heard = last_heard.max(Some(r.at_ms));
            }
            keep
        });
        if let Some(at) = last_heard {
            self.sync_site(at, EndReason::Superseded);
        }
    }

    // ------------------------------------------------------------ idle

    /// Whether `idle_ms` without input counts as idle, given the
    /// full-screen state (see [`Fullscreen`]).
    fn user_idle(&self, idle_ms: u64) -> bool {
        if idle_ms < self.idle_threshold_ms || self.idle_exempt() {
            return false;
        }
        match self.os.fullscreen() {
            Fullscreen::Busy => idle_ms >= self.idle_threshold_ms * BUSY_IDLE_FACTOR,
            _ => true,
        }
    }

    /// Idle never applies right now, however long there was no input: a
    /// game (or pending candidate) in front (gamepad input is not input for
    /// Windows), the app in front playing video, exclusive full screen or
    /// presentation mode. (`QUNS_BUSY` only delays idle; see
    /// [`Self::user_idle`].)
    fn idle_exempt(&self) -> bool {
        let front = |set: &dyn Fn(&str) -> bool| self.fg.as_ref().is_some_and(|f| set(&f.key));
        front(&|k| self.game_links.contains_key(k))
            || front(&|k| self.media_video.contains(k))
            || matches!(
                self.os.fullscreen(),
                Fullscreen::Exclusive | Fullscreen::Presentation
            )
    }

    /// The app `key` in front was in use until now for a reason that does
    /// not show as input (see [`Self::idle_exempt`]).
    fn note_exempt(&mut self, key: &str) {
        if self
            .fg
            .as_ref()
            .is_some_and(|f| f.key == key && f.open_since.is_some())
        {
            self.exempt_seen = Some((key.to_owned(), self.os.now_ms()));
        }
    }

    /// Where an idle end of the app in front goes: the last input, but
    /// never before the last moment idle was known not to apply (video
    /// stopped, game unmarked, full screen left), so the time watched or
    /// played without input is kept.
    fn idle_end_at(&self, last_input: UtcMillis) -> UtcMillis {
        match (&self.exempt_seen, &self.fg) {
            (Some((key, at)), Some(f)) if *key == f.key => last_input.max(*at),
            _ => last_input,
        }
    }

    /// If the user is idle but has provided input since, reopen the
    /// foreground span of the app in front from that input (the latest
    /// input Windows reports, so a lower bound of the time credited).
    fn resume_if_input(&mut self) {
        let waiting = self.fg.as_ref().is_some_and(|f| f.open_since.is_none());
        if !self.idle || !waiting || !self.can_track_foreground() {
            return;
        }
        let idle_ms = self.os.idle_ms();
        if idle_ms < self.idle_threshold_ms {
            let now = self.os.now_ms();
            self.start_foreground(now.saturating_sub(idle_ms as UtcMillis));
        }
    }

    fn idle_check(&mut self) {
        self.idle_check_at = None;
        if !self.can_track_foreground() || self.fg.is_none() {
            self.idle = false;
            return;
        }
        let now = self.os.now_ms();
        let idle_ms = self.os.idle_ms();
        let open = self.fg.as_ref().and_then(|f| f.open_since);
        if open.is_some() {
            if idle_ms >= self.idle_threshold_ms && self.idle_exempt() {
                // No input, but in use (game, video, full screen).
                if let Some(key) = self.fg.as_ref().map(|f| f.key.clone()) {
                    self.note_exempt(&key);
                }
            }
            if self.user_idle(idle_ms) {
                let last_input = now.saturating_sub(idle_ms as UtcMillis);
                let at = self.idle_end_at(last_input);
                self.end_foreground(at, EndReason::Idle);
                self.idle = true;
                self.idle_check_at = Some(self.os.mono_ms() + IDLE_RESUME_CHECK_MS);
            } else {
                self.idle_check_at = Some(self.os.mono_ms() + ACTIVE_IDLE_CHECK_MS);
                // Games often switch to exclusive full screen after start.
                self.check_fullscreen_candidate();
            }
        } else if idle_ms < self.idle_threshold_ms {
            // Back: foreground time resumes at the first new input.
            self.idle = false;
            self.start_foreground(now.saturating_sub(idle_ms as UtcMillis));
        } else {
            self.idle = true;
            self.idle_check_at = Some(self.os.mono_ms() + IDLE_RESUME_CHECK_MS);
        }
    }

    fn set_idle_threshold(&mut self, secs: u32) {
        self.idle_threshold_ms = u64::from(clamp_threshold(secs)) * 1000;
        if self.fg.is_some() && self.can_track_foreground() {
            // Re-evaluate with the new threshold right away.
            self.idle_check_at = Some(self.os.mono_ms());
        }
    }

    fn session(&mut self, change: SessionChange) {
        let now = self.os.now_ms();
        match change {
            SessionChange::Lock => {
                // A switch to the shell / secure desktop just before the
                // lock was the lock: its held end gets reason `lock`.
                self.flush_deferred_end(EndReason::Lock);
                self.end_foreground(now, EndReason::Lock);
                self.locked = true;
            }
            SessionChange::Disconnect => {
                self.flush_deferred_end(EndReason::UserSwitch);
                self.end_foreground(now, EndReason::UserSwitch);
                self.disconnected = true;
            }
            SessionChange::Unlock => self.locked = false,
            SessionChange::Connect => self.disconnected = false,
        }
        self.idle = false;
        self.idle_check_at = None;
        if self.can_track_foreground() {
            let hwnd = self.os.foreground_window();
            self.foreground_changed(hwnd);
        }
    }

    /// End everything at `at` and record nothing until [`Self::resume`].
    fn suspend(&mut self, at: UtcMillis, reason: EndReason) {
        if self.suspended {
            return;
        }
        self.flush_deferred_end(EndReason::Superseded);
        self.end_foreground(at, reason);
        let keys: Vec<String> = self.apps.keys().cloned().collect();
        for key in keys {
            self.end_running(&key, at, reason);
        }
        self.suspended = true;
        self.idle = false;
        self.idle_check_at = None;
        self.snapshot_at = None;
        self.pending_retry = None;
        self.fullscreen_probe = None;
        self.fullscreen_check_at = None;
    }

    fn resume(&mut self, at: UtcMillis) {
        if !self.suspended {
            return;
        }
        self.suspended = false;
        self.min_start_ms = self.min_start_ms.max(at);
        let keys: Vec<String> = self.apps.keys().cloned().collect();
        for key in keys {
            self.start_running(&key);
        }
        self.snapshot();
        if let Some(fg) = &mut self.fg {
            fg.open_since = None;
        }
        let hwnd = self.os.foreground_window();
        self.foreground_changed(hwnd);
    }

    fn set_excluded(&mut self, key: &str, excluded: bool) {
        let key = key.trim().to_lowercase();
        let now = self.os.now_ms();
        if excluded {
            self.flush_deferred_end(EndReason::Superseded);
            self.unwatchable.remove(&key);
            self.excluded.insert(key.clone());
            self.known.remove(&key);
            if self.fg.as_ref().is_some_and(|f| f.key == key) {
                self.end_foreground(now, EndReason::UserEdit);
                self.fg = None;
                self.idle_check_at = None;
            }
            self.end_running(&key, now, EndReason::UserEdit);
            let run = self.span_key(&key, ActivityKind::AppRunning);
            self.out.forget(&run);
            if let Some(app) = self.apps.remove(&key) {
                for (proc, watch) in app.procs {
                    self.watches.remove(&watch);
                    self.os.unwatch(watch);
                    self.player_exited(&key, proc, now);
                }
            }
        } else if self.excluded.remove(&key) {
            if !is_ignored(&key) {
                self.known.insert(key.clone());
            }
            // Nothing is recorded for the time it was excluded.
            self.last_running_end
                .entry(key.clone())
                .and_modify(|t| *t = (*t).max(now))
                .or_insert(now);
            self.snapshot();
            let hwnd = self.os.foreground_window();
            self.foreground_changed(hwnd);
        }
    }

    // ------------------------------------------------------------ processes

    /// The foreground app's processes: the foreground process plus every
    /// other live process of the same executable.
    fn adopt_for_foreground(&mut self, app: &Resolved) {
        let already = self
            .apps
            .get(&app.key)
            .is_some_and(|a| a.procs.contains_key(&app.proc.id));
        if already || self.recently_unwatchable(&app.key) {
            return;
        }
        let mut procs = vec![app.proc.clone()];
        if app.exe_key && !self.apps.contains_key(&app.key) {
            let names = HashSet::from([app.key.clone()]);
            procs.extend(
                self.os
                    .find_processes(&names)
                    .into_iter()
                    .filter(|p| p.id != app.proc.id),
            );
        }
        self.adopt(app, procs);
    }

    /// Watch `procs` as processes of `app` and open its running span.
    fn adopt(&mut self, app: &Resolved, procs: Vec<ProcInfo>) {
        let entry = self.apps.entry(app.key.clone()).or_insert_with(|| App {
            subject: app.subject.clone(),
            metadata: app.metadata.clone(),
            exe_key: app.exe_key,
            procs: HashMap::new(),
            running_since: None,
            exe_name: app.proc.exe_name.clone(),
            product_name: app.proc.product_name.clone(),
            game_dir: app.proc.game_dir.clone(),
        });
        // Keep the name current (e.g. after an update).
        entry.subject = app.subject.clone();
        entry.metadata = app.metadata.clone();
        if app.proc.game_dir.in_game_folder {
            entry.game_dir = app.proc.game_dir.clone();
        }
        let mut adopted = Vec::new();
        for proc in procs {
            if entry.procs.contains_key(&proc.id)
                || entry.procs.len() >= MAX_WATCHED_PER_APP
                || self.dead.contains(&proc.id)
            {
                continue;
            }
            if let Some(watch) = self.os.watch_exit(proc.id) {
                entry.procs.insert(proc.id, watch);
                self.watches.insert(watch, (app.key.clone(), proc.id));
                adopted.push(proc.id);
            }
        }
        let empty = entry.procs.is_empty();
        if app.exe_key {
            for proc in adopted {
                self.player_started(&app.key, proc);
            }
        }
        if empty {
            // Nothing could be watched, so an end could never be observed.
            // Try again at most every snapshot interval (not on every
            // foreground change).
            let open = self
                .apps
                .get(&app.key)
                .is_some_and(|a| a.running_since.is_some());
            let now = self.os.mono_ms();
            self.unwatchable.insert(app.key.clone(), now);
            if !open {
                self.apps.remove(&app.key);
            }
            // With a span still open (the re-scan after the last exit) the
            // entry stays, so the caller can end the span (`exited`).
            return;
        }
        self.unwatchable.remove(&app.key);
        self.start_running(&app.key);
        if self
            .apps
            .get(&app.key)
            .is_some_and(|a| a.game_dir.in_game_folder)
        {
            self.maybe_candidate(&app.key, GameSignal::GameFolder);
        }
    }

    fn recently_unwatchable(&self, key: &str) -> bool {
        let now = self.os.mono_ms();
        self.unwatchable
            .get(key)
            .is_some_and(|at| now < at + SNAPSHOT_INTERVAL_MS)
    }

    fn start_running(&mut self, key: &str) {
        if self.suspended {
            return;
        }
        let Some(app) = self.apps.get(key) else {
            return;
        };
        if app.running_since.is_some() {
            return;
        }
        let Some(earliest) = app.procs.keys().map(|p| p.created_ms).min() else {
            return;
        };
        let floor = self
            .last_running_end
            .get(key)
            .copied()
            .unwrap_or(0)
            .max(self.min_start_ms);
        let now = self.os.now_ms();
        // Never before the previous span's end (no overlap), even if the
        // wall clock went backwards. A start slightly ahead of "now" is
        // fine (the writer accepts up to 60 s); further ahead, the start is
        // postponed: the app stays tracked without a span and the next
        // snapshot tries again.
        let at = earliest.max(floor);
        if at > now + MAX_START_AHEAD_MS {
            tracing::warn!(
                ahead_ms = at - now,
                "the clock is behind the end of an earlier span; postponing a running span"
            );
            return;
        }
        let (subject, metadata) = (app.subject.clone(), app.metadata.clone());
        let mut start = SpanStart::observed(
            self.span_key(key, ActivityKind::AppRunning),
            subject,
            ActivityKind::AppRunning,
            at,
            self.os.tz_offset_min(),
        );
        start.metadata = metadata;
        self.emit(ProviderEvent::SpanStarted(start));
        if let Some(app) = self.apps.get_mut(key) {
            app.running_since = Some(at);
        }
        self.game_exe_started(key, at);
    }

    fn end_running(&mut self, key: &str, at: UtcMillis, reason: EndReason) {
        let Some(app) = self.apps.get_mut(key) else {
            return;
        };
        let Some(since) = app.running_since.take() else {
            return;
        };
        let at = at.max(since);
        self.emit_end(key, ActivityKind::AppRunning, at, reason);
        let end = self.last_running_end.entry(key.to_owned()).or_insert(at);
        *end = (*end).max(at);
        self.game_exe_ended(key, at, reason);
    }

    // ------------------------------------------------------------ games

    /// The span key of a game's `game_session` (stable per game and run;
    /// a name no application key can have).
    fn game_span_key(&mut self, game_key: &str) -> SpanKey {
        self.span_key(&format!("\u{1}game:{game_key}"), ActivityKind::GameSession)
    }

    /// A linked executable's running span opened at `at`: open (or join)
    /// its game's session.
    fn game_exe_started(&mut self, exe: &str, at: UtcMillis) {
        if !self.games_enabled || self.suspended || self.exe_in_game.contains_key(exe) {
            return;
        }
        let Some(link) = self.game_links.get(exe) else {
            return;
        };
        let game_key = link.game.canonical_key.clone();
        let subject = link.game.subject_ref();
        self.exe_in_game.insert(exe.to_owned(), game_key.clone());
        if let Some(open) = self.games_open.get_mut(&game_key) {
            open.exes.insert(exe.to_owned());
            return;
        }
        let at = at.max(self.min_start_ms);
        let start = SpanStart::observed(
            self.game_span_key(&game_key),
            subject,
            ActivityKind::GameSession,
            at,
            self.os.tz_offset_min(),
        );
        self.emit(ProviderEvent::SpanStarted(start));
        self.games_open.insert(
            game_key,
            OpenGame {
                since: at,
                exes: HashSet::from([exe.to_owned()]),
            },
        );
    }

    /// A linked executable stopped running at `at`: its game's session ends
    /// when no other executable of the game is running.
    fn game_exe_ended(&mut self, exe: &str, at: UtcMillis, reason: EndReason) {
        let Some(game_key) = self.exe_in_game.remove(exe) else {
            return;
        };
        let Some(open) = self.games_open.get_mut(&game_key) else {
            return;
        };
        open.exes.remove(exe);
        if !open.exes.is_empty() {
            return;
        }
        let since = open.since;
        self.games_open.remove(&game_key);
        let key = self.game_span_key(&game_key);
        self.emit(ProviderEvent::SpanEnded {
            key,
            at_ms: at.max(since),
            tz_offset_min: self.os.tz_offset_min(),
            reason,
        });
    }

    /// Switch game recording on (engine is the game source) or off.
    fn set_games_enabled(&mut self, enabled: bool) {
        if enabled == self.games_enabled {
            return;
        }
        let now = self.os.now_ms();
        if !enabled {
            let exes: Vec<String> = self.exe_in_game.keys().cloned().collect();
            for exe in exes {
                self.game_exe_ended(&exe, now, EndReason::UserEdit);
            }
            self.games_enabled = false;
            return;
        }
        self.games_enabled = true;
        // Running games start now (nothing is backfilled).
        let running: Vec<String> = self
            .apps
            .iter()
            .filter(|(_, a)| a.running_since.is_some())
            .map(|(k, _)| k.clone())
            .collect();
        for exe in running {
            self.game_exe_started(&exe, now);
            if self
                .apps
                .get(&exe)
                .is_some_and(|a| a.game_dir.in_game_folder)
            {
                self.maybe_candidate(&exe, GameSignal::GameFolder);
            }
        }
        self.check_fullscreen_candidate();
    }

    /// The user answered a candidate or (un)marked a game.
    fn game_link_changed(&mut self, exe: &str, link: Option<GameRef>) {
        let exe = exe.trim().to_lowercase();
        // In front as a game until now (idle may apply from here on).
        if self.game_links.contains_key(&exe) {
            self.note_exempt(&exe);
        }
        self.game_asked.insert(exe.clone());
        let old = self.game_links.get(&exe).cloned();
        if let (Some(old), Some(new)) = (&old, &link) {
            if old.game.canonical_key == new.canonical_key {
                // Confirmed as itself ("yes, a game named ..."): the open
                // session simply continues and now counts.
                self.game_links.insert(
                    exe,
                    GameLink {
                        game: new.clone(),
                        pending: false,
                    },
                );
                return;
            }
        }
        let now = self.os.now_ms();
        if self.exe_in_game.contains_key(&exe) {
            self.game_exe_ended(&exe, now, EndReason::UserEdit);
        }
        match link {
            Some(game) => {
                self.game_links.insert(
                    exe.clone(),
                    GameLink {
                        game,
                        pending: false,
                    },
                );
                if !self.excluded.contains(&exe) && !is_ignored(&exe) {
                    self.known.insert(exe.clone());
                }
            }
            None => {
                self.game_links.remove(&exe);
            }
        }
        if old.is_some_and(|o| o.pending) {
            if let Some(hooks) = self.game_hooks.as_mut() {
                hooks.reconcile(&exe);
            }
        }
        if self
            .apps
            .get(&exe)
            .is_some_and(|a| a.running_since.is_some())
        {
            self.game_exe_started(&exe, now);
        }
    }

    /// The app in front runs in exclusive full screen: a game signal.
    fn check_fullscreen_candidate(&mut self) {
        if !self.games_enabled || self.game_hooks.is_none() {
            return;
        }
        let Some(key) = self
            .fg
            .as_ref()
            .filter(|f| f.open_since.is_some())
            .map(|f| f.key.clone())
        else {
            return;
        };
        if self.game_asked.contains(&key) || self.game_links.contains_key(&key) {
            self.fullscreen_probe = None;
            return;
        }
        if self.os.fullscreen() != Fullscreen::Exclusive {
            self.fullscreen_probe = None;
            self.fullscreen_check_at = None;
            return;
        }
        let now = self.os.mono_ms();
        match &self.fullscreen_probe {
            Some((probe, since)) if *probe == key && now >= since + FULLSCREEN_CONFIRM_MS => {
                self.fullscreen_probe = None;
                self.fullscreen_check_at = None;
                self.maybe_candidate(&key, GameSignal::Fullscreen);
            }
            Some((probe, since)) if *probe == key => {
                self.fullscreen_check_at = Some(since + FULLSCREEN_CONFIRM_MS);
            }
            _ => {
                self.fullscreen_probe = Some((key, now));
                self.fullscreen_check_at = Some(now + FULLSCREEN_CONFIRM_MS);
            }
        }
    }

    /// Ask about `exe` (once), and record its sessions provisionally.
    fn maybe_candidate(&mut self, exe: &str, signal: GameSignal) {
        if !self.games_enabled
            || self.game_hooks.is_none()
            || self.game_asked.contains(exe)
            || self.game_links.contains_key(exe)
            || self.excluded.contains(exe)
            || !may_ask(exe)
        {
            return;
        }
        let Some(app) = self.apps.get(exe) else {
            return;
        };
        let suggested = [app.product_name.clone(), app.game_dir.folder_name.clone()]
            .into_iter()
            .flatten()
            .map(|n| n.trim().to_owned())
            .find(|n| {
                !n.is_empty()
                    && SubjectRef::new(SubjectKind::Game, "x", n)
                        .validate()
                        .is_ok()
            });
        let stem = app
            .exe_name
            .rsplit_once('.')
            .map_or(app.exe_name.as_str(), |(stem, _)| stem)
            .to_owned();
        let game_key = engine_game_key(exe);
        let name = suggested
            .clone()
            .into_iter()
            .chain([stem, exe.to_owned()])
            .find(|n| {
                SubjectRef::new(SubjectKind::Game, &game_key, n)
                    .validate()
                    .is_ok()
            });
        let Some(name) = name else {
            return;
        };
        let game = GameRef {
            canonical_key: game_key,
            name,
        };
        if game.subject_ref().validate().is_err() {
            return;
        }
        let candidate = CandidateInfo {
            exe_key: exe.to_owned(),
            exe_name: app.exe_name.clone(),
            suggested_name: suggested,
            signal,
            game: game.clone(),
            at_ms: self.os.now_ms(),
        };
        let since = app.running_since;
        self.game_asked.insert(exe.to_owned());
        if let Some(hooks) = self.game_hooks.as_mut() {
            hooks.candidate_detected(candidate);
        }
        self.game_links.insert(
            exe.to_owned(),
            GameLink {
                game,
                pending: true,
            },
        );
        // Provisional session from the process start (hidden until answered).
        if let Some(since) = since {
            self.game_exe_started(exe, since);
        }
    }

    fn process_exited(&mut self, watch: WatchId, exit_ms: UtcMillis) {
        self.os.unwatch(watch);
        let Some((key, proc)) = self.watches.remove(&watch) else {
            return;
        };
        if self.dead.len() >= MAX_DEAD {
            self.dead.remove(0);
        }
        self.dead.push(proc);
        self.player_exited(&key, proc, exit_ms);
        let Some(app) = self.apps.get_mut(&key) else {
            return;
        };
        app.procs.remove(&proc);
        if !app.procs.is_empty() {
            return;
        }
        // The last watched process is gone. Unwatched processes of the same
        // executable (started after we looked, or beyond the watch limit)
        // keep the application running.
        if app.exe_key && !self.suspended {
            let names = HashSet::from([key.clone()]);
            let others: Vec<ProcInfo> = self
                .os
                .find_processes(&names)
                .into_iter()
                .filter(|p| !self.dead.contains(&p.id))
                .collect();
            if !others.is_empty() {
                let app = &self.apps[&key];
                let resolved = Resolved {
                    key: key.clone(),
                    subject: app.subject.clone(),
                    metadata: app.metadata.clone(),
                    proc: others[0].clone(),
                    exe_key: true,
                };
                self.adopt(&resolved, others);
                if self.apps.get(&key).is_some_and(|a| !a.procs.is_empty()) {
                    return;
                }
            }
        }
        if self.fg.as_ref().is_some_and(|f| f.key == key) {
            self.end_foreground(exit_ms, EndReason::Exited);
            self.fg = None;
            self.idle_check_at = None;
        }
        self.end_running(&key, exit_ms, EndReason::Exited);
        let run = self.span_key(&key, ActivityKind::AppRunning);
        self.out.forget(&run);
        self.apps.remove(&key);
    }

    /// Find running known applications that are not tracked yet (hidden or
    /// tray starts, or started while the engine was not running).
    fn snapshot(&mut self) {
        if self.suspended {
            return;
        }
        // Apps whose running span was postponed (clock behind).
        let postponed: Vec<String> = self
            .apps
            .iter()
            .filter(|(_, a)| a.running_since.is_none() && !a.procs.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        for key in postponed {
            self.start_running(&key);
        }
        let names = self.snapshot_targets();
        if names.is_empty() {
            return;
        }
        let mut found: HashMap<String, Vec<ProcInfo>> = HashMap::new();
        for proc in self.os.find_processes(&names) {
            found
                .entry(proc.exe_name.to_lowercase())
                .or_default()
                .push(proc);
        }
        for (key, procs) in found {
            if self.excluded.contains(&key) || !self.known.contains(&key) {
                continue;
            }
            if let Target::App(app) = self.resolve(procs[0].clone(), None) {
                self.adopt(&app, procs);
            }
        }
    }

    /// Known executable keys without a tracked process.
    fn snapshot_targets(&self) -> HashSet<String> {
        self.known
            .iter()
            .filter(|k| is_exe_key(k) && !self.apps.contains_key(*k))
            .cloned()
            .collect()
    }

    fn has_snapshot_targets(&self) -> bool {
        self.known
            .iter()
            .any(|k| is_exe_key(k) && !self.apps.contains_key(k))
            || self.apps.values().any(|a| a.running_since.is_none())
    }

    fn reschedule_snapshot(&mut self) {
        if self.suspended {
            self.snapshot_at = None;
        } else if self.snapshot_at.is_none() && self.has_snapshot_targets() {
            self.snapshot_at = Some(self.os.mono_ms() + SNAPSHOT_INTERVAL_MS);
        }
    }

    // ------------------------------------------------------------ events out

    fn emit(&mut self, event: ProviderEvent) {
        let (now, mono) = (self.os.now_ms(), self.os.mono_ms());
        self.out.emit(event, now, mono);
    }

    /// Stable per (application, kind) for this engine run.
    fn span_key(&mut self, key: &str, kind: ActivityKind) -> SpanKey {
        let next = &mut self.next_key_id;
        let id = *self.key_ids.entry(key.to_owned()).or_insert_with(|| {
            *next += 1;
            *next
        });
        let local = id * 2 + u64::from(kind == ActivityKind::AppForeground);
        SpanKey::new(self.source.clone(), local)
    }

    fn emit_end(&mut self, key: &str, kind: ActivityKind, at: UtcMillis, reason: EndReason) {
        let span = self.span_key(key, kind);
        self.emit(ProviderEvent::SpanEnded {
            key: span,
            at_ms: at,
            tz_offset_min: self.os.tz_offset_min(),
            reason,
        });
    }
}

/// Built-in ignore list, by lowercase executable name.
pub fn is_ignored(exe_lower: &str) -> bool {
    IGNORED_EXECUTABLES.contains(&exe_lower) || LOCK_SCREEN_EXECUTABLES.contains(&exe_lower)
}

/// An AUMID key (`family!app`) cannot be found by executable name.
fn is_exe_key(key: &str) -> bool {
    !key.contains('!')
}

fn clamp_threshold(secs: u32) -> u32 {
    secs.clamp(
        *IDLE_THRESHOLD_RANGE_SECS.start(),
        *IDLE_THRESHOLD_RANGE_SECS.end(),
    )
}

#[cfg(test)]
#[path = "tracker_tests.rs"]
mod tests;
