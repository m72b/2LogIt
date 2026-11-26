//! Application tracking logic, independent of Win32.
//!
//! The [`Tracker`] turns OS observations (foreground changes, process exits,
//! idle state, lock / sleep notifications, user exclusions) into
//! `app_running` and `app_foreground` spans. Everything it asks the OS goes
//! through the [`AppOs`] trait, so the logic is unit-tested with a fake OS
//! (see the tests at the bottom); `os_win.rs` is the real implementation.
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

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;

use twologit_core::config::IDLE_THRESHOLD_RANGE_SECS;
use twologit_core::{
    ActivityKind, EndReason, MetaKey, ProviderEvent, ProviderMetadata, SharedSink, SourceId,
    SourceKind, SpanKey, SpanStart, SubjectRef, TzOffsetMin, UtcMillis,
};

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
/// Give up after this many re-checks (3 s).
pub const PENDING_MAX_RETRIES: u32 = 12;
/// At most this many processes are watched per application; the rest are
/// found by the re-scan when the watched ones have exited.
pub const MAX_WATCHED_PER_APP: usize = 64;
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
    /// `QUNS_RUNNING_D3D_FULL_SCREEN` (exclusive full-screen game) or
    /// `QUNS_PRESENTATION_MODE`: never idle.
    Exclusive,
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
    Resume {
        at_ms: UtcMillis,
    },
    Session(SessionChange),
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
}

pub struct Tracker<O: AppOs> {
    os: O,
    sink: SharedSink,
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
}

impl<O: AppOs> Tracker<O> {
    pub fn new(os: O, sink: SharedSink, init: AppsInit) -> Self {
        let excluded: HashSet<String> = init.excluded.into_iter().collect();
        let known = init
            .known
            .into_iter()
            .filter(|k| !excluded.contains(k) && !is_ignored(k))
            .collect();
        Self {
            os,
            sink,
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
            suspended: false,
            min_start_ms: 0,
            idle_check_at: None,
            snapshot_at: None,
            pending_retry: None,
            deferred_end: None,
            unwatchable: HashMap::new(),
        }
    }

    /// Register the source, pick up running known applications and the
    /// current foreground window.
    pub fn start(&mut self) {
        self.sink.emit(ProviderEvent::RegisterSource {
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
                self.suspend(at_ms);
                if let Some(done) = done {
                    let _ = done.send(());
                }
            }
            Input::Resume { at_ms } => self.resume(at_ms),
            Input::Session(change) => self.session(change),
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
        self.sink.emit(ProviderEvent::SpanStarted(start));
        if let Some(fg) = &mut self.fg {
            fg.open_since = Some(at);
        }
        self.idle_check_at = Some(self.os.mono_ms() + ACTIVE_IDLE_CHECK_MS);
    }

    fn end_foreground(&mut self, at: UtcMillis, reason: EndReason) {
        let Some(fg) = &mut self.fg else { return };
        let Some(since) = fg.open_since.take() else {
            return;
        };
        let key = fg.key.clone();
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

    /// Whether `idle_ms` without input counts as idle, given the
    /// full-screen state (see [`Fullscreen`]).
    fn user_idle(&self, idle_ms: u64) -> bool {
        if idle_ms < self.idle_threshold_ms {
            return false;
        }
        match self.os.fullscreen() {
            Fullscreen::No => true,
            Fullscreen::Busy => idle_ms >= self.idle_threshold_ms * BUSY_IDLE_FACTOR,
            Fullscreen::Exclusive => false,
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
            if self.user_idle(idle_ms) {
                let last_input = now.saturating_sub(idle_ms as UtcMillis);
                self.end_foreground(last_input, EndReason::Idle);
                self.idle = true;
                self.idle_check_at = Some(self.os.mono_ms() + IDLE_RESUME_CHECK_MS);
            } else {
                self.idle_check_at = Some(self.os.mono_ms() + ACTIVE_IDLE_CHECK_MS);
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

    fn suspend(&mut self, at: UtcMillis) {
        if self.suspended {
            return;
        }
        self.flush_deferred_end(EndReason::Superseded);
        self.end_foreground(at, EndReason::Sleep);
        let keys: Vec<String> = self.apps.keys().cloned().collect();
        for key in keys {
            self.end_running(&key, at, EndReason::Sleep);
        }
        self.suspended = true;
        self.idle = false;
        self.idle_check_at = None;
        self.snapshot_at = None;
        self.pending_retry = None;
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
            if let Some(app) = self.apps.remove(&key) {
                for watch in app.procs.into_values() {
                    self.watches.remove(&watch);
                    self.os.unwatch(watch);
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
        });
        // Keep the name current (e.g. after an update).
        entry.subject = app.subject.clone();
        entry.metadata = app.metadata.clone();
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
            }
        }
        if entry.procs.is_empty() {
            // Nothing could be watched, so an end could never be observed.
            // Try again at most every snapshot interval (not on every
            // foreground change).
            let open = entry.running_since.is_some();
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
        self.sink.emit(ProviderEvent::SpanStarted(start));
        if let Some(app) = self.apps.get_mut(key) {
            app.running_since = Some(at);
        }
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
        self.sink.emit(ProviderEvent::SpanEnded {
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
