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
//! * Song covers ([`covers`]): read once per counted music watch, on this
//!   thread, within one bounded budget, after the tracker has handled the
//!   event that made it count.

pub mod classify;
pub mod cmdline;
pub mod covers;
pub mod gsmtc;
pub mod mpc_web;
pub mod tracker;

use std::collections::HashMap;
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
use covers::{MediaCovers, ThumbRead};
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

/// What woke the media thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReason {
    /// The list of sessions changed (`SessionsChanged`,
    /// `CurrentSessionChanged`): a new session may not be listed at once.
    Sessions,
    /// One session's play state or item changed.
    Properties,
}

/// Wakes the media thread (called from WinRT pool threads).
pub type Wake = Arc<dyn Fn(WakeReason) + Send + Sync>;

/// Extra looks after the session list changed: Windows may list a new
/// session only a moment after announcing it. They end by themselves.
pub const FOLLOW_UPS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(5)];
/// Waits before trying again to subscribe to a listed session whose events
/// could not be subscribed (or that had no identity); then it gives up until
/// the next notification.
pub const SUBSCRIBE_RETRIES: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
];

/// When the media thread re-reads the sessions: after a notification (with
/// a short settle delay), a few follow-ups after the list changed, and a
/// backend's subscription retry. Nothing is pending once those have run, so
/// an idle engine has no timer.
#[derive(Debug, Default)]
pub(crate) struct Refreshes {
    settle: Option<Instant>,
    follow_ups: Vec<Instant>,
    retry: Option<Instant>,
}

impl Refreshes {
    pub(crate) fn woken(&mut self, reason: WakeReason, now: Instant) {
        self.settle.get_or_insert(now + SETTLE);
        if reason == WakeReason::Sessions {
            // Restarted, not added: a burst of notifications gives one set.
            self.follow_ups = FOLLOW_UPS.iter().map(|d| now + *d).collect();
        }
    }

    /// Re-read at once (start, resume).
    pub(crate) fn now(&mut self, now: Instant) {
        self.settle = Some(now);
    }

    /// The backend's next subscription retry, if any.
    pub(crate) fn set_retry(&mut self, at: Option<Instant>) {
        self.retry = at;
    }

    pub(crate) fn next(&self) -> Option<Instant> {
        self.settle
            .into_iter()
            .chain(self.follow_ups.iter().copied())
            .chain(self.retry)
            .min()
    }

    /// Whether a re-read is due at `now`; consumes everything due.
    pub(crate) fn take_due(&mut self, now: Instant) -> bool {
        let mut due = false;
        if self.settle.is_some_and(|at| at <= now) {
            self.settle = None;
            due = true;
        }
        let before = self.follow_ups.len();
        self.follow_ups.retain(|at| *at > now);
        due |= self.follow_ups.len() != before;
        if self.retry.is_some_and(|at| at <= now) {
            self.retry = None;
            due = true;
        }
        due
    }

    /// Nothing more (suspend, media controls off, stop).
    pub(crate) fn cancel(&mut self) {
        *self = Self::default();
    }
}

/// Bounded retries for sessions that could not be subscribed.
#[derive(Debug, Default, Clone)]
pub struct Backoff {
    tries: usize,
    next: Option<Instant>,
}

impl Backoff {
    /// A look found sessions it could not subscribe to.
    pub fn failed(&mut self, now: Instant) {
        self.next = SUBSCRIBE_RETRIES.get(self.tries).map(|d| now + *d);
        self.tries += 1;
    }

    /// A look subscribed to everything listed.
    pub fn succeeded(&mut self) {
        *self = Self::default();
    }

    /// A new notification: start the retries over.
    pub fn restart(&mut self) {
        self.tries = 0;
    }

    pub fn next(&self) -> Option<Instant> {
        self.next
    }
}

/// Where media-controls sessions come from.
pub trait SessionBackend {
    /// Start listening; every change calls `wake`.
    fn start(&mut self, wake: Wake) -> Result<(), String>;
    /// The current sessions.
    fn sessions(&mut self) -> Vec<SessionInfo>;
    /// Stop listening. Idempotent.
    fn stop(&mut self);
    /// When the backend wants another look (a subscription retry).
    fn retry_at(&self) -> Option<Instant> {
        None
    }
    /// Re-read one session now (waiting at most `timeout`); `None` if it is
    /// gone or did not answer.
    fn session_now(&mut self, _session: u64, _timeout: Duration) -> Option<SessionInfo> {
        None
    }
    /// The bytes of one session's thumbnail, at most `max` bytes, waiting at
    /// most `timeout` in total (song covers).
    fn read_thumbnail(&mut self, _session: u64, _max: usize, _timeout: Duration) -> ThumbRead {
        ThumbRead::Unavailable
    }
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
    thumbs: HashMap<u64, FakeThumb>,
    thumb_reads: usize,
    /// Session id -> looks it is still not listed in (Windows announcing a
    /// session before listing it).
    unlisted: HashMap<u64, usize>,
    /// Session id -> looks its subscription still fails in.
    unsubscribable: HashMap<u64, usize>,
    backoff: Backoff,
    looks: usize,
}

/// A test session's thumbnail.
#[derive(Debug, Clone, Default)]
pub struct FakeThumb {
    pub bytes: Vec<u8>,
    /// The read never answers (a hung app): it waits out its timeout.
    pub hang: bool,
    /// Sessions that replace the list while the image is read (the app
    /// moved to the next track meanwhile).
    pub then: Option<Vec<SessionInfo>>,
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
            wake(WakeReason::Sessions);
        }
    }

    /// Session `id` is listed only from the `looks + 1`-th look on.
    pub fn unlisted_for(&self, id: u64, looks: usize) {
        self.lock().unlisted.insert(id, looks);
    }

    /// Subscribing to session `id` fails for the next `looks` looks (it is
    /// not reported meanwhile and a retry is scheduled, like the real
    /// backend).
    pub fn subscription_fails(&self, id: u64, looks: usize) {
        self.lock().unsubscribable.insert(id, looks);
    }

    /// How many times the sessions were read.
    pub fn looks(&self) -> usize {
        self.lock().looks
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Make the next `start` fail with this message.
    pub fn fail_start(&self, message: &str) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .fail = Some(message.to_owned());
    }

    /// Set (or with `None` remove) the thumbnail of session `id`.
    pub fn set_thumbnail(&self, id: u64, thumb: Option<FakeThumb>) {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match thumb {
            Some(t) => inner.thumbs.insert(id, t),
            None => inner.thumbs.remove(&id),
        };
    }

    /// The thumbnail session `id` hands out now (tests).
    pub fn thumbnail(&self, id: u64) -> Option<Vec<u8>> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .thumbs
            .get(&id)
            .map(|t| t.bytes.clone())
    }

    /// How many thumbnails were read so far.
    pub fn thumbnail_reads(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .thumb_reads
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
        let mut inner = self.0.lock();
        inner.looks += 1;
        let FakeInner {
            list,
            unlisted,
            unsubscribable,
            ..
        } = &mut *inner;
        let mut failed = false;
        let out = list
            .iter()
            .filter(|s| {
                if let Some(n) = unlisted.get_mut(&s.id).filter(|n| **n > 0) {
                    *n -= 1;
                    return false;
                }
                if let Some(n) = unsubscribable.get_mut(&s.id).filter(|n| **n > 0) {
                    *n -= 1;
                    failed = true;
                    return false;
                }
                true
            })
            .cloned()
            .collect();
        if failed {
            inner.backoff.failed(Instant::now());
        } else {
            inner.backoff.succeeded();
        }
        out
    }

    fn retry_at(&self) -> Option<Instant> {
        self.0.lock().backoff.next()
    }

    fn stop(&mut self) {
        self.0
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .wake = None;
    }

    fn session_now(&mut self, session: u64, _timeout: Duration) -> Option<SessionInfo> {
        let inner = self.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.list.iter().find(|s| s.id == session).cloned()
    }

    fn read_thumbnail(&mut self, session: u64, max: usize, timeout: Duration) -> ThumbRead {
        let thumb = {
            let mut inner = self.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.thumb_reads += 1;
            inner.thumbs.get(&session).cloned()
        };
        let Some(thumb) = thumb else {
            return ThumbRead::Unavailable;
        };
        if thumb.hang {
            std::thread::sleep(timeout);
            return ThumbRead::TimedOut;
        }
        if let Some(list) = thumb.then {
            // Like Windows: the list changes, then the app notifies.
            let wake = {
                let mut inner = self.0.inner.lock().unwrap_or_else(PoisonError::into_inner);
                inner.list = list;
                inner.wake.clone()
            };
            if let Some(wake) = wake {
                wake(WakeReason::Properties);
            }
        }
        if thumb.bytes.len() > max {
            return ThumbRead::TooLarge;
        }
        ThumbRead::Bytes(thumb.bytes)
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
    Wake(WakeReason),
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
    /// The user pauses tracking; goes on with `Resume`.
    Pause {
        at_ms: UtcMillis,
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

    /// The user pauses tracking: end every span and record nothing until
    /// [`Self::resume`].
    pub fn pause(&self, at_ms: UtcMillis) {
        let _ = self.tx.send(MediaInput::Pause { at_ms });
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
    covers: Option<MediaCovers>,
    thread: Option<JoinHandle<()>>,
}

/// Start-up state from the database and config.
#[derive(Debug, Clone, Default)]
pub struct MediaInit {
    /// The user's pause is still on: record nothing until `Resume`.
    pub paused: bool,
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
                paused: false,
                excluded_apps: Vec::new(),
                idle_threshold_secs: twologit_core::config::DEFAULT_IDLE_THRESHOLD_SECS,
            },
            covers: None,
            thread: None,
        }
    }

    /// Read song covers and hand them to `covers` (without it, none are
    /// read).
    pub fn with_covers(mut self, covers: MediaCovers) -> Self {
        self.covers = Some(covers);
        self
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
        let covers = self.covers.take();
        let thread = std::thread::Builder::new()
            .name("2logit-media".into())
            .spawn(move || run(rx, control, settings, backend, (hook, init, covers), ctx))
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
    /// After a failed start: when to try again and how many tries were made
    /// (Windows' media controls can be slow to answer right after sign-in).
    retry: Option<(Instant, usize)>,
}

/// Waits before the next start attempt after a failure (then it gives up
/// until the setting changes).
const START_RETRIES: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

impl Backend {
    /// Start or stop listening per the setting; returns whether the
    /// sessions should be re-read.
    fn apply<O: MediaOs>(&mut self, wanted: bool, wake: &Wake, t: &mut MediaTracker<O>) -> bool {
        if wanted == self.on {
            return false;
        }
        if !wanted {
            self.retry = None;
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
                self.retry = None;
                t.set_backend_state(true, None);
                tracing::info!("Windows media controls: listening");
                true
            }
            Err(e) => {
                tracing::warn!(error = %e, "Windows media controls are not available");
                t.set_backend_state(false, Some(e));
                let tries = self.retry.map_or(0, |(_, n)| n);
                self.retry = START_RETRIES
                    .get(tries)
                    .map(|wait| (Instant::now() + *wait, tries + 1));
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
    (hook, init, mut covers): (Option<VideoHook>, MediaInit, Option<MediaCovers>),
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
    if init.paused {
        // Nothing is open yet: only keeps it from recording.
        tracker.pause(0, twologit_core::EndReason::Paused);
    }
    let (inner, system): (Box<dyn SessionBackend>, bool) = match choice {
        MediaBackend::System => (Box::new(gsmtc::GsmtcBackend::default()), true),
        MediaBackend::Fake(f) => (Box::new(FakeBackend(f)), false),
    };
    let mut backend = Backend {
        inner,
        system,
        winrt: false,
        on: false,
        retry: None,
    };
    let wake: Wake = {
        let tx = control.tx.clone();
        let tx = Mutex::new(tx);
        Arc::new(move |reason| {
            let _ = tx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .send(MediaInput::Wake(reason));
        })
    };
    tracker.on_timer();
    let mut refresh = Refreshes::default();
    if backend.apply(settings.media_controls, &wake, &mut tracker) {
        refresh.now(Instant::now());
    }
    tracing::debug!("media tracking started");
    loop {
        let refresh_in = refresh
            .next()
            .map(|at| at.saturating_duration_since(Instant::now()));
        let timer_in = tracker.next_wake_in_ms().map(Duration::from_millis);
        let retry_in = backend
            .retry
            .map(|(at, _)| at.saturating_duration_since(Instant::now()));
        let timeout = [refresh_in, timer_in, retry_in].into_iter().flatten().min();
        let input = match timeout {
            Some(t) => rx.recv_timeout(t),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match input {
            Ok(MediaInput::Wake(reason)) => {
                if backend.on {
                    refresh.woken(reason, Instant::now());
                }
            }
            Ok(MediaInput::PlayerStarted { exe_key, proc }) => {
                tracker.player_started(&exe_key, proc);
            }
            Ok(MediaInput::PlayerExited { proc, at_ms }) => tracker.player_exited(proc, at_ms),
            Ok(MediaInput::Settings(s)) => {
                let wanted = s.media_controls;
                if !(s.song_covers && wanted) {
                    if let Some(c) = covers.as_mut() {
                        c.reset();
                    }
                }
                tracker.set_settings(s);
                if backend.apply(wanted, &wake, &mut tracker) {
                    refresh.now(Instant::now());
                }
                if !backend.on {
                    refresh.cancel();
                }
            }
            Ok(MediaInput::IdleThreshold(secs)) => tracker.set_idle_threshold(secs),
            Ok(MediaInput::AppExcluded { key, excluded }) => {
                tracker.set_app_excluded(&key, excluded);
            }
            Ok(MediaInput::Suspend { at_ms, done }) => {
                tracker.suspend(at_ms);
                refresh.cancel();
                let _ = done.send(());
            }
            Ok(MediaInput::Pause { at_ms }) => {
                tracker.pause(at_ms, twologit_core::EndReason::Paused);
                refresh.cancel();
            }
            Ok(MediaInput::Resume { at_ms }) => {
                tracker.resume(at_ms);
                refresh.now(Instant::now());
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
        if backend.retry.is_some_and(|(at, _)| at <= Instant::now()) {
            let wanted = tracker.settings().media_controls;
            if !wanted {
                backend.retry = None;
            } else if backend.apply(wanted, &wake, &mut tracker) {
                tracing::info!("Windows media controls answered on a later try");
                refresh.now(Instant::now());
            }
        }
        // Always consumed, so nothing due stays pending while switched off.
        let due = refresh.take_due(Instant::now());
        if due && backend.on {
            let sessions = backend.inner.sessions();
            refresh.set_retry(backend.inner.retry_at());
            if let Some(c) = covers.as_mut() {
                let live: Vec<u64> = sessions.iter().map(|s| s.id).collect();
                c.retain_sessions(&live);
            }
            tracker.sessions_changed(sessions);
        }
        tracker.on_timer();
        // Song covers last: the spans of this event are already queued.
        let requests = tracker.take_cover_requests();
        if !requests.is_empty() && backend.on {
            if let Some(c) = covers.as_mut() {
                c.process(backend.inner.as_mut(), requests);
            }
        }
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
