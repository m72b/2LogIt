//! Windows media tracking (Feature 7a, ADR 0005): the `windows.media`
//! provider.
//!
//! One dedicated thread (`2logit-media`) owns everything. It blocks in
//! `recv()` while nothing needs a timer; the only timers are the 30 s
//! threshold of a watch that is playing but not counted yet, the settle
//! delay after a media-controls notification (150 ms) and, only while the
//! opt-in MPC web interface is on and an MPC process runs, its 5 s poll.
//!
//! * Windows media controls ([`gsmtc`], event-driven; WinRT is initialised
//!   on this thread only when the media controls are on).
//! * Local players: the application tracker reports their processes
//!   ([`crate::apps::PlayerHooks`]); the file they were opened with comes
//!   from the command line ([`cmdline`]) and optionally MPC's web interface
//!   ([`mpc_web`]).
//! * The logic is in [`tracker`] (unit-tested with fakes), names in
//!   [`classify`].

pub mod classify;
pub mod cmdline;
pub mod gsmtc;
pub mod mpc_web;
pub mod tracker;

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use twologit_core::config::MediaConfig;
use twologit_core::query::MediaStatus;
use twologit_core::{Provider, ProviderContext, TzOffsetMin, UtcMillis};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};

use crate::apps::{PlayerHooks, ProcId};
use tracker::{MediaOs, MediaTracker, SessionInfo, WebStatus};

pub use tracker::RemoteSession;

pub use classify::OpenedFile;

/// Provider id (also the source id of media-controls spans).
pub const PROVIDER_ID: &str = tracker::SOURCE_CONTROLS;
/// Wait after a media-controls notification before re-reading the sessions
/// (they come in bursts: status, then title, then type).
const SETTLE: Duration = Duration::from_millis(150);
/// How long a suspend waits for the media thread to end its spans.
pub const SUSPEND_ACK_TIMEOUT: Duration = Duration::from_millis(300);

/// Wakes the media thread (called from WinRT pool threads).
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// Where media-controls sessions come from.
pub trait SessionBackend {
    /// Start listening; every change calls `wake`.
    fn start(&mut self, wake: Wake) -> Result<(), String>;
    /// The current sessions.
    fn sessions(&mut self) -> Vec<SessionInfo>;
    /// Stop listening. Idempotent.
    fn stop(&mut self);
}

/// Which media-controls backend the provider uses.
#[derive(Clone, Debug, Default)]
pub enum MediaBackend {
    /// Windows' `GlobalSystemMediaTransportControlsSessionManager`.
    #[default]
    System,
    /// Sessions set by a test.
    Fake(FakeSessions),
}

/// Test sessions: [`FakeSessions::set`] replaces the list and notifies.
#[derive(Clone, Default)]
pub struct FakeSessions {
    inner: Arc<Mutex<FakeInner>>,
}

#[derive(Default)]
struct FakeInner {
    list: Vec<SessionInfo>,
    wake: Option<Wake>,
    fail: Option<String>,
}

impl std::fmt::Debug for FakeSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeSessions")
    }
}

impl FakeSessions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the sessions and notify the provider (like Windows would).
    pub fn set(&self, list: Vec<SessionInfo>) {
        let wake = {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.list = list;
            inner.wake.clone()
        };
        if let Some(wake) = wake {
            wake();
        }
    }

    /// Make the next `start` fail with this message.
    pub fn fail_start(&self, message: &str) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fail = Some(message.to_owned());
    }
}

struct FakeBackend(FakeSessions);

impl SessionBackend for FakeBackend {
    fn start(&mut self, wake: Wake) -> Result<(), String> {
        let mut inner = self.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(e) = inner.fail.take() {
            return Err(e);
        }
        inner.wake = Some(wake);
        Ok(())
    }

    fn sessions(&mut self) -> Vec<SessionInfo> {
        self.0
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .list
            .clone()
    }

    fn stop(&mut self) {
        self.0
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wake = None;
    }
}

/// The real [`MediaOs`].
struct WinMediaOs;

impl MediaOs for WinMediaOs {
    fn now_ms(&self) -> UtcMillis {
        twologit_storage::clock::system_now_ms()
    }

    fn tz_offset_min(&self) -> TzOffsetMin {
        crate::clock::local_tz_offset_min()
    }

    fn player_file(&mut self, proc: ProcId) -> Option<OpenedFile> {
        cmdline::player_file(proc)
    }

    fn mpc_web(&mut self, port: u16) -> Option<WebStatus> {
        mpc_web::query(port)
    }

    fn idle_ms(&self) -> u64 {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: initialised struct with its size.
        unsafe {
            if !GetLastInputInfo(&mut info).as_bool() {
                return 0;
            }
            u64::from(GetTickCount().wrapping_sub(info.dwTime))
        }
    }

    fn fullscreen(&self) -> bool {
        // SAFETY: no arguments.
        matches!(
            unsafe { SHQueryUserNotificationState() },
            Ok(QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN | QUNS_PRESENTATION_MODE)
        )
    }
}

/// What the media thread reacts to.
enum MediaInput {
    /// A media-controls notification.
    Wake,
    PlayerStarted {
        exe_key: String,
        proc: ProcId,
    },
    PlayerExited {
        proc: ProcId,
        at_ms: UtcMillis,
    },
    Settings(MediaConfig),
    IdleThreshold(u32),
    AppExcluded {
        key: String,
        excluded: bool,
    },
    Suspend {
        at_ms: UtcMillis,
        done: Sender<()>,
    },
    Resume {
        at_ms: UtcMillis,
    },
    /// All sessions of one media server (Feature 7b).
    Remote {
        source: String,
        source_name: String,
        detection: &'static str,
        sessions: Vec<RemoteSession>,
    },
    Stop,
}

/// Cheap, cloneable handle to the media provider. Every call is
/// non-blocking (except [`MediaControl::suspend`], bounded) and harmless if
/// the provider is not running.
#[derive(Clone)]
pub struct MediaControl {
    tx: Sender<MediaInput>,
    status: Arc<Mutex<MediaStatus>>,
}

impl MediaControl {
    /// New settings (already written to the config).
    pub fn set_settings(&self, settings: MediaConfig) {
        let _ = self.tx.send(MediaInput::Settings(settings));
    }

    /// End every media span at `at_ms` (reason `sleep`); waits (bounded)
    /// until the ends are queued.
    pub fn suspend(&self, at_ms: UtcMillis) -> bool {
        let (done, done_rx) = mpsc::channel();
        if self.tx.send(MediaInput::Suspend { at_ms, done }).is_err() {
            return true;
        }
        done_rx.recv_timeout(SUSPEND_ACK_TIMEOUT).is_ok()
    }

    pub fn resume(&self, at_ms: UtcMillis) {
        let _ = self.tx.send(MediaInput::Resume { at_ms });
    }

    /// The idle threshold changed (applies to command-line watches).
    pub fn set_idle_threshold(&self, secs: u32) {
        let _ = self.tx.send(MediaInput::IdleThreshold(secs));
    }

    /// The user excluded (or re-included) the application `key`.
    pub fn set_app_excluded(&self, key: String, excluded: bool) {
        let _ = self.tx.send(MediaInput::AppExcluded { key, excluded });
    }

    /// The full current session list of one media server (live source
    /// `source`); an empty list ends its sessions.
    pub fn remote_sessions(
        &self,
        source: &str,
        source_name: &str,
        detection: &'static str,
        sessions: Vec<RemoteSession>,
    ) {
        let _ = self.tx.send(MediaInput::Remote {
            source: source.to_owned(),
            source_name: source_name.to_owned(),
            detection,
            sessions,
        });
    }

    /// What the provider sees right now.
    pub fn status(&self) -> MediaStatus {
        self.status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The application tracker's hooks for local player processes.
    pub fn player_hooks(&self) -> Box<dyn PlayerHooks> {
        Box::new(Hooks(self.tx.clone()))
    }
}

struct Hooks(Sender<MediaInput>);

impl PlayerHooks for Hooks {
    fn wants(&self, exe_key: &str) -> bool {
        classify::is_local_player(exe_key)
    }

    fn started(&mut self, exe_key: &str, proc: ProcId) {
        let _ = self.0.send(MediaInput::PlayerStarted {
            exe_key: exe_key.to_owned(),
            proc,
        });
    }

    fn exited(&mut self, proc: ProcId, at_ms: UtcMillis) {
        let _ = self.0.send(MediaInput::PlayerExited { proc, at_ms });
    }
}

type VideoHook = Box<dyn FnMut(Vec<String>) + Send>;

/// The `windows.media` provider.
pub struct MediaProvider {
    control: MediaControl,
    rx: Option<Receiver<MediaInput>>,
    settings: MediaConfig,
    backend: MediaBackend,
    video_hook: Option<VideoHook>,
    init: MediaInit,
    thread: Option<JoinHandle<()>>,
}

/// Start-up state from the database and config.
#[derive(Debug, Clone, Default)]
pub struct MediaInit {
    /// Keys of excluded application subjects.
    pub excluded_apps: Vec<String>,
    /// `[tracking] idle_threshold_secs`.
    pub idle_threshold_secs: u32,
}

impl MediaProvider {
    pub fn new(settings: MediaConfig, backend: MediaBackend) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            control: MediaControl {
                tx,
                status: Arc::new(Mutex::new(MediaStatus::default())),
            },
            rx: Some(rx),
            settings,
            backend,
            video_hook: None,
            init: MediaInit {
                excluded_apps: Vec::new(),
                idle_threshold_secs: twologit_core::config::DEFAULT_IDLE_THRESHOLD_SECS,
            },
            thread: None,
        }
    }

    /// Excluded apps and the idle threshold at start-up.
    pub fn with_init(mut self, init: MediaInit) -> Self {
        self.init = init;
        self
    }

    /// Called with the app keys playing video whenever that set changes
    /// (the application tracker's idle rule).
    pub fn with_video_hook(mut self, hook: VideoHook) -> Self {
        self.video_hook = Some(hook);
        self
    }

    pub fn control(&self) -> MediaControl {
        self.control.clone()
    }
}

impl Provider for MediaProvider {
    fn id(&self) -> &'static str {
        PROVIDER_ID
    }

    fn display_name(&self) -> &str {
        "Windows media"
    }

    fn start(&mut self, ctx: ProviderContext) -> twologit_core::Result<()> {
        let rx = self
            .rx
            .take()
            .ok_or_else(|| twologit_core::Error::Provider {
                id: PROVIDER_ID.into(),
                message: "already started".into(),
            })?;
        let control = self.control.clone();
        let settings = self.settings;
        let backend = self.backend.clone();
        let hook = self.video_hook.take();
        let init = self.init.clone();
        let thread = std::thread::Builder::new()
            .name("2logit-media".into())
            .spawn(move || run(rx, control, settings, backend, (hook, init), ctx))
            .map_err(|e| twologit_core::Error::Provider {
                id: PROVIDER_ID.into(),
                message: format!("spawning the media thread: {e}"),
            })?;
        self.thread = Some(thread);
        Ok(())
    }

    fn stop(&mut self) -> twologit_core::Result<()> {
        if let Some(thread) = self.thread.take() {
            let _ = self.control.tx.send(MediaInput::Stop);
            if thread.join().is_err() {
                tracing::error!("the media thread panicked");
            }
        }
        Ok(())
    }
}

impl Drop for MediaProvider {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// The media-controls backend, started and stopped with the setting.
struct Backend {
    inner: Box<dyn SessionBackend>,
    system: bool,
    winrt: bool,
    on: bool,
}

impl Backend {
    /// Start or stop listening per the setting; returns whether the
    /// sessions should be re-read.
    fn apply<O: MediaOs>(&mut self, wanted: bool, wake: &Wake, t: &mut MediaTracker<O>) -> bool {
        if wanted == self.on {
            return false;
        }
        if !wanted {
            self.inner.stop();
            self.on = false;
            t.set_backend_state(false, None);
            tracing::info!("Windows media controls: off");
            return false;
        }
        if self.system && !self.winrt {
            // SAFETY: initialises WinRT for this thread only (paired with
            // RoUninitialize when the thread ends).
            self.winrt = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
        }
        match self.inner.start(wake.clone()) {
            Ok(()) => {
                self.on = true;
                t.set_backend_state(true, None);
                tracing::info!("Windows media controls: listening");
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "Windows media controls are not available");
                t.set_backend_state(false, Some(e));
                false
            }
        }
    }
}

fn run(
    rx: Receiver<MediaInput>,
    control: MediaControl,
    settings: MediaConfig,
    choice: MediaBackend,
    (hook, init): (Option<VideoHook>, MediaInit),
    ctx: ProviderContext,
) {
    let mut tracker = MediaTracker::new(
        WinMediaOs,
        ctx.sink.clone(),
        settings,
        control.status.clone(),
    );
    if let Some(hook) = hook {
        tracker.set_video_hook(hook);
    }
    tracker.set_idle_threshold(init.idle_threshold_secs);
    tracker.set_excluded_apps(init.excluded_apps);
    let (inner, system): (Box<dyn SessionBackend>, bool) = match choice {
        MediaBackend::System => (Box::new(gsmtc::GsmtcBackend::default()), true),
        MediaBackend::Fake(f) => (Box::new(FakeBackend(f)), false),
    };
    let mut backend = Backend {
        inner,
        system,
        winrt: false,
        on: false,
    };
    let wake: Wake = {
        let tx = control.tx.clone();
        let tx = Mutex::new(tx);
        Arc::new(move || {
            let _ = tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .send(MediaInput::Wake);
        })
    };
    tracker.on_timer();
    let mut refresh_at: Option<Instant> = None;
    if backend.apply(settings.media_controls, &wake, &mut tracker) {
        refresh_at = Some(Instant::now());
    }
    tracing::debug!("media tracking started");
    loop {
        let refresh_in = refresh_at.map(|at| at.saturating_duration_since(Instant::now()));
        let timer_in = tracker.next_wake_in_ms().map(Duration::from_millis);
        let timeout = [refresh_in, timer_in].into_iter().flatten().min();
        let input = match timeout {
            Some(t) => rx.recv_timeout(t),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match input {
            Ok(MediaInput::Wake) => {
                refresh_at.get_or_insert_with(|| Instant::now() + SETTLE);
            }
            Ok(MediaInput::PlayerStarted { exe_key, proc }) => {
                tracker.player_started(&exe_key, proc);
            }
            Ok(MediaInput::PlayerExited { proc, at_ms }) => tracker.player_exited(proc, at_ms),
            Ok(MediaInput::Settings(s)) => {
                let wanted = s.media_controls;
                tracker.set_settings(s);
                if backend.apply(wanted, &wake, &mut tracker) {
                    refresh_at = Some(Instant::now());
                }
            }
            Ok(MediaInput::IdleThreshold(secs)) => tracker.set_idle_threshold(secs),
            Ok(MediaInput::AppExcluded { key, excluded }) => {
                tracker.set_app_excluded(&key, excluded);
            }
            Ok(MediaInput::Suspend { at_ms, done }) => {
                tracker.suspend(at_ms);
                let _ = done.send(());
            }
            Ok(MediaInput::Resume { at_ms }) => {
                tracker.resume(at_ms);
                refresh_at = Some(Instant::now());
            }
            Ok(MediaInput::Remote {
                source,
                source_name,
                detection,
                sessions,
            }) => tracker.remote_changed(&source, &source_name, detection, sessions),
            Ok(MediaInput::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if refresh_at.is_some_and(|at| at <= Instant::now()) {
            refresh_at = None;
            if backend.on {
                let sessions = backend.inner.sessions();
                tracker.sessions_changed(sessions);
            }
        }
        tracker.on_timer();
    }
    backend.inner.stop();
    drop(backend.inner);
    if backend.winrt {
        // SAFETY: paired with the successful RoInitialize on this thread.
        unsafe { RoUninitialize() };
    }
    control
        .status
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .running = false;
    tracing::debug!("media tracking stopped");
}

#[cfg(test)]
mod tests;
