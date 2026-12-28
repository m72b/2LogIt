//! Windows application tracking (Feature 3): the `windows.apps` provider.
//!
//! One dedicated thread (`2logit-apps`) owns everything:
//!
//! * `SetWinEventHook` (out of context, skipping our own process) for
//!   `EVENT_SYSTEM_FOREGROUND`, `EVENT_SYSTEM_MINIMIZESTART..MINIMIZEEND` and
//!   `EVENT_SYSTEM_DESKTOPSWITCH`. Out-of-context hooks are delivered to the
//!   installing thread while it retrieves messages.
//! * The loop sleeps in `MsgWaitForMultipleObjectsEx` with the tracker's
//!   next timer as the timeout, or `INFINITE` when no timer is needed (no
//!   foreground span, nothing to snapshot): no CPU while idle.
//! * Other threads (process-exit callbacks on the thread pool, IPC
//!   commands, power and session notifications) send [`Input`]s through a
//!   channel and wake the thread with `PostThreadMessageW(WM_APP_WAKE)`.
//!
//! The logic lives in [`tracker`] (unit-tested with a fake OS); the Win32
//! calls in [`os_win`].

pub mod games;
pub mod gate;
pub mod os_win;
pub mod tracker;

use std::cell::RefCell;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use twologit_core::config::WebConfig;
use twologit_core::{Provider, ProviderContext, UtcMillis};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, MSG, MWMO_INPUTAVAILABLE,
    MsgWaitForMultipleObjectsEx, OBJID_WINDOW, PM_NOREMOVE, PM_REMOVE, PeekMessageW,
    PostThreadMessageW, QS_ALLINPUT, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_APP,
    WM_QUIT,
};

pub use tracker::{
    AppsInit, CandidateInfo, GameHooks, GameRef, GamesInit, Input, PlayerHooks, ProcId,
    SessionChange,
};
use tracker::{Tracker, WinEventKind};

/// Thread message that only wakes the tracker loop.
pub(crate) const WM_APP_WAKE: u32 = WM_APP + 1;

/// How long a suspend notification waits for the tracker to emit its span
/// ends. Windows allows about 2 s for `PBT_APMSUSPEND`; the writer gets the
/// other 800 ms (see the engine).
pub const SUSPEND_ACK_TIMEOUT: Duration = Duration::from_millis(800);

struct ControlInner {
    tx: Sender<Input>,
    /// The tracker thread's id while it runs, 0 otherwise. Posting happens
    /// under this lock and the thread clears it (under the lock) before it
    /// exits, so a wake-up can never reach a later thread that reused the id.
    thread_id: Mutex<u32>,
}

/// Cheap, cloneable handle to the running provider: user exclusions,
/// settings, power and session changes. Every call is non-blocking (except
/// [`AppsControl::suspend`], bounded) and harmless if the provider is not
/// running.
#[derive(Clone)]
pub struct AppsControl {
    inner: Arc<ControlInner>,
}

impl AppsControl {
    fn send(&self, input: Input) {
        if self.inner.tx.send(input).is_err() {
            return; // provider stopped
        }
        let thread = self
            .inner
            .thread_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *thread != 0 {
            // SAFETY: posting a payload-free message to our own thread.
            unsafe {
                let _ = PostThreadMessageW(*thread, WM_APP_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }

    /// The user excluded (or re-included) the application `key`.
    pub fn set_excluded(&self, key: String, excluded: bool) {
        self.send(Input::SetExcluded { key, excluded });
    }

    pub fn set_idle_threshold(&self, secs: u32) {
        self.send(Input::SetIdleThreshold { secs });
    }

    /// End every span with reason `sleep` at `at_ms` and pause. Waits (at
    /// most ~1 s) until the tracker has emitted the span ends, so they are
    /// queued before the caller closes the remaining spans in the writer.
    pub fn suspend(&self, at_ms: UtcMillis) -> bool {
        let (done_tx, done_rx) = mpsc::channel();
        self.send(Input::Suspend {
            at_ms,
            done: Some(done_tx),
        });
        done_rx.recv_timeout(SUSPEND_ACK_TIMEOUT).is_ok()
    }

    /// The user pauses tracking: end every span with reason `paused` and
    /// record nothing until [`Self::resume`].
    pub fn pause(&self, at_ms: UtcMillis) {
        self.send(Input::Pause { at_ms });
    }

    pub fn resume(&self, at_ms: UtcMillis) {
        self.send(Input::Resume { at_ms });
    }

    pub fn session(&self, change: SessionChange) {
        self.send(Input::Session(change));
    }

    /// The game source changed (`enabled`: the engine records games).
    pub fn set_games_enabled(&self, enabled: bool) {
        self.send(Input::GameMode { enabled });
    }

    /// An executable's game link changed (answer, mark, unmark).
    pub fn game_link(&self, exe_key: String, link: Option<GameRef>) {
        self.send(Input::GameLink { exe_key, link });
    }

    /// Website tracking was switched on or off, or its "never" list changed.
    pub fn set_web(&self, config: WebConfig) {
        self.send(Input::Web(config));
    }

    /// The user excluded (or re-included) a website.
    pub fn set_site_excluded(&self, site: String, excluded: bool) {
        self.send(Input::SetSiteExcluded { site, excluded });
    }

    /// The site in front in `browser`, as its extension reports it.
    pub fn site(&self, helper: u32, browser: String, site: Option<String>) {
        self.send(Input::Site {
            helper,
            browser,
            site,
        });
    }

    /// Application keys playing video now (idle never applies to them).
    pub fn set_media_playing(&self, keys: Vec<String>) {
        self.send(Input::MediaPlaying { keys });
    }
}

/// The `windows.apps` provider.
pub struct AppsProvider {
    control: AppsControl,
    rx: Mutex<Option<Receiver<Input>>>,
    init: Option<AppsInit>,
    hooks: Option<Box<dyn GameHooks>>,
    player_hooks: Option<Box<dyn PlayerHooks>>,
    thread: Option<JoinHandle<()>>,
}

impl AppsProvider {
    pub fn new(init: AppsInit) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            control: AppsControl {
                inner: Arc::new(ControlInner {
                    tx,
                    thread_id: Mutex::new(0),
                }),
            },
            rx: Mutex::new(Some(rx)),
            init: Some(init),
            hooks: None,
            player_hooks: None,
            thread: None,
        }
    }

    /// Where new game candidates go (see [`GameHooks`]).
    pub fn with_game_hooks(mut self, hooks: Box<dyn GameHooks>) -> Self {
        self.hooks = Some(hooks);
        self
    }

    /// Where local video player processes go (see [`PlayerHooks`]).
    pub fn with_player_hooks(mut self, hooks: Box<dyn PlayerHooks>) -> Self {
        self.player_hooks = Some(hooks);
        self
    }

    pub fn control(&self) -> AppsControl {
        self.control.clone()
    }

    /// The inputs sent to a provider that is not started.
    #[cfg(test)]
    pub(crate) fn take_inputs(&self) -> Vec<Input> {
        let rx = self.rx.lock().unwrap_or_else(PoisonError::into_inner);
        rx.as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default()
    }
}

impl Provider for AppsProvider {
    fn id(&self) -> &'static str {
        tracker::SOURCE_ID
    }

    fn display_name(&self) -> &str {
        tracker::SOURCE_NAME
    }

    fn start(&mut self, ctx: ProviderContext) -> twologit_core::Result<()> {
        let fail = |message: String| twologit_core::Error::Provider {
            id: tracker::SOURCE_ID.into(),
            message,
        };
        let rx = self
            .rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .ok_or_else(|| fail("already started".into()))?;
        let init = self.init.take().unwrap_or_default();
        let hooks = self.hooks.take();
        let player_hooks = self.player_hooks.take();
        let inner = self.control.inner.clone();
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("2logit-apps".into())
            .spawn(move || run(rx, inner, init, (hooks, player_hooks), ctx, ready_tx))
            .map_err(|e| fail(format!("spawning the tracking thread: {e}")))?;
        match ready_rx.recv() {
            Ok(Ok(())) => {
                self.thread = Some(thread);
                Ok(())
            }
            Ok(Err(message)) => {
                let _ = thread.join();
                Err(fail(message))
            }
            Err(_) => {
                let _ = thread.join();
                Err(fail("the tracking thread exited during start-up".into()))
            }
        }
    }

    fn stop(&mut self) -> twologit_core::Result<()> {
        if let Some(thread) = self.thread.take() {
            self.control.send(Input::Stop);
            if thread.join().is_err() {
                tracing::error!("the application tracking thread panicked");
            }
        }
        Ok(())
    }
}

impl Drop for AppsProvider {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

thread_local! {
    /// Filled by the WinEvent callback (which runs inside PeekMessageW on
    /// the tracker thread), drained by the loop.
    static HOOK_EVENTS: RefCell<Vec<(WinEventKind, isize)>> = const { RefCell::new(Vec::new()) };
}

const CHILDID_SELF: i32 = 0;

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    let kind = match event {
        EVENT_SYSTEM_DESKTOPSWITCH => WinEventKind::DesktopSwitch,
        // Only events about the window itself, not about its parts.
        _ if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF => return,
        EVENT_SYSTEM_FOREGROUND => WinEventKind::Foreground,
        EVENT_SYSTEM_MINIMIZESTART => WinEventKind::MinimizeStart,
        EVENT_SYSTEM_MINIMIZEEND => WinEventKind::MinimizeEnd,
        _ => return,
    };
    HOOK_EVENTS.with(|events| {
        if let Ok(mut events) = events.try_borrow_mut() {
            events.push((kind, hwnd.0 as isize));
        }
    });
}

struct Hooks(Vec<HWINEVENTHOOK>);

impl Hooks {
    fn install() -> Result<Self, String> {
        let mut hooks = Hooks(Vec::new());
        for (min, max) in [
            (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
            (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
            (EVENT_SYSTEM_DESKTOPSWITCH, EVENT_SYSTEM_DESKTOPSWITCH),
        ] {
            // SAFETY: out-of-context hook with a static callback; removed in
            // Drop on this same thread.
            let hook = unsafe {
                SetWinEventHook(
                    min,
                    max,
                    None,
                    Some(win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                )
            };
            if hook.0.is_null() {
                return Err(format!("SetWinEventHook({min:#x}) failed"));
            }
            hooks.0.push(hook);
        }
        Ok(hooks)
    }
}

impl Drop for Hooks {
    fn drop(&mut self) {
        for hook in self.0.drain(..) {
            // SAFETY: a hook installed by this thread.
            unsafe {
                let _ = UnhookWinEvent(hook);
            }
        }
    }
}

/// The tracker's game and media hooks.
type TrackerHooks = (Option<Box<dyn GameHooks>>, Option<Box<dyn PlayerHooks>>);

fn run(
    rx: Receiver<Input>,
    inner: Arc<ControlInner>,
    init: AppsInit,
    (game_hooks, player_hooks): TrackerHooks,
    ctx: ProviderContext,
    ready: Sender<Result<(), String>>,
) {
    let mut msg = MSG::default();
    // SAFETY: creates this thread's message queue so PostThreadMessageW
    // works from now on.
    unsafe {
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
    }
    // SAFETY: no arguments.
    let thread_id = unsafe { GetCurrentThreadId() };
    let hooks = match Hooks::install() {
        Ok(hooks) => hooks,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    *inner
        .thread_id
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = thread_id;
    let folders = games::GameFolders::new(&init.extra_game_folders);
    let os = os_win::WinOs::new(inner.tx.clone(), thread_id, folders);
    let mut tracker = Tracker::new(os, ctx.sink.clone(), init);
    if let Some(game_hooks) = game_hooks {
        tracker.set_game_hooks(game_hooks);
    }
    if let Some(player_hooks) = player_hooks {
        tracker.set_player_hooks(player_hooks);
    }
    let _ = ready.send(Ok(()));
    tracker.start();
    tracing::debug!("application tracking started");

    'run: loop {
        // SAFETY: standard message retrieval on this thread; WinEvent
        // callbacks run inside PeekMessageW.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'run;
                }
                if !msg.hwnd.0.is_null() {
                    DispatchMessageW(&msg);
                }
            }
        }
        let events = HOOK_EVENTS.with(|e| std::mem::take(&mut *e.borrow_mut()));
        for (i, (kind, hwnd)) in events.iter().enumerate() {
            // A burst of foreground changes (Alt+Tab) only matters at its end.
            let superseded = kind == &WinEventKind::Foreground
                && events.get(i + 1).is_some_and(|(next, _)| next == kind);
            if !superseded {
                tracker.handle(Input::WinEvent {
                    kind: *kind,
                    hwnd: *hwnd,
                });
            }
        }
        while let Ok(input) = rx.try_recv() {
            if matches!(input, Input::Stop) {
                break 'run;
            }
            tracker.handle(input);
        }
        tracker.on_timer();
        let timeout = tracker
            .next_wake_in_ms()
            .map_or(u32::MAX, |ms| ms.min(u64::from(u32::MAX - 1)) as u32);
        // SAFETY: no handles; wakes on any message, a posted wake-up or
        // the timeout.
        unsafe {
            MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        }
    }
    // Every exit wait is unregistered (blocking) here, so no thread-pool
    // callback can post to this thread id afterwards.
    tracker.shutdown();
    drop(hooks);
    // Cleared while this thread is still alive (see ControlInner).
    *inner
        .thread_id
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = 0;
    tracing::debug!("application tracking stopped");
}

#[cfg(test)]
mod tests;
