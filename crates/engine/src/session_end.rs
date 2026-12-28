//! Graceful shutdown when the user logs off or Windows shuts down.
//!
//! A release engine has no console, so it never sees console control events;
//! Windows tells GUI processes about the end of a session with
//! `WM_QUERYENDSESSION` / `WM_ENDSESSION`, which are delivered to top-level
//! windows only (not to message-only `HWND_MESSAGE` windows). This module
//! creates one hidden top-level window on a dedicated thread. The thread sits
//! in `GetMessageW`, which blocks in the kernel: no CPU is used while idle.
//!
//! * `WM_QUERYENDSESSION` -> `TRUE` (never veto).
//! * `WM_ENDSESSION(TRUE)` -> signal [`SessionEndWatcher::session_ending`]
//!   and block (bounded) until the engine calls
//!   [`SessionEndWatcher::shutdown_complete`], because the process may be
//!   terminated as soon as the window procedure returns.
//!
//! The same window also receives power and session notifications (Feature
//! 3), forwarded to the [`SystemEventHandler`] the engine installs with
//! [`SessionEndWatcher::set_handler`]:
//!
//! * `WM_POWERBROADCAST`: `PBT_APMSUSPEND` -> [`SystemEvent::Suspend`];
//!   `PBT_APMRESUMEAUTOMATIC` (always sent) and `PBT_APMRESUMESUSPEND`
//!   (sent if the user is present) -> [`SystemEvent::Resume`] (handlers must
//!   treat a second resume as a no-op).
//!   The window is also registered with `RegisterSuspendResumeNotification`
//!   (window-handle variant) so Modern Standby entry/exit is reported where
//!   `WM_POWERBROADCAST` alone may not be (not verified on Modern Standby
//!   hardware). Duplicates are possible; the engine handles them once.
//! * `WM_WTSSESSION_CHANGE` (registered with
//!   `WTSRegisterSessionNotification(NOTIFY_FOR_THIS_SESSION)`): lock,
//!   unlock, console/remote disconnect and connect. Logoff is handled by
//!   the end-session path above.
//!
//! The handler runs on this window thread; it may block briefly (suspend
//! handling waits up to ~2 s for spans to be closed).
//!
//! The tray icon ([`crate::tray`]) also lives on this window: it is added
//! on request ([`SessionEndWatcher::enable_tray`]) and removed on every way
//! out (request, `WM_ENDSESSION`, `WM_DESTROY`).

use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::watch;
use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    RegisterSuspendResumeNotification, UnregisterSuspendResumeNotification,
};
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::System::Threading::SetProcessShutdownParameters;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetWindowLongPtrW, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_NCCREATE,
    WM_NCDESTROY, WM_POWERBROADCAST, WM_QUERYENDSESSION, WM_WTSSESSION_CHANGE, WNDCLASSEXW,
    WS_OVERLAPPED, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT,
    WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows::core::{PCWSTR, w};

use crate::error::{EngineError, Result};
use crate::tray::Tray;
use twologit_core::UtcMillis;

/// Posted to the window: show the tray icon.
const WM_TRAY_ENABLE: u32 = WM_APP + 1;
/// Posted to the window: remove the tray icon.
const WM_TRAY_DISABLE: u32 = WM_APP + 2;
/// Callback message of the tray icon.
pub(crate) const WM_TRAY_CALLBACK: u32 = WM_APP + 3;
/// Posted to the window: the pause changed, update the icon's tooltip.
const WM_TRAY_REFRESH: u32 = WM_APP + 4;

/// How long `WM_ENDSESSION` may be held while the engine shuts down. Kept
/// below the ~5 s after which Windows considers an application hung during
/// shutdown.
pub const DEFAULT_BLOCK_TIMEOUT: Duration = Duration::from_millis(4500);

const CLASS_NAME: PCWSTR = w!("2LogIt.Engine.SessionEnd");
/// `SHUTDOWN_NORETRY`: if we overrun, terminate us instead of showing the
/// "this app is preventing shutdown" retry UI.
const SHUTDOWN_NORETRY: u32 = 0x1;
/// Default application shutdown level (applications: 0x100-0x3FF).
const SHUTDOWN_LEVEL_DEFAULT: u32 = 0x280;

/// Process-wide shutdown policy: keep the default ordering, never show a
/// retry dialog for the engine. Best effort.
pub fn configure_process_shutdown() -> Result<()> {
    // SAFETY: plain Win32 call with constant arguments.
    unsafe { SetProcessShutdownParameters(SHUTDOWN_LEVEL_DEFAULT, SHUTDOWN_NORETRY) }
        .map_err(|e| EngineError::SessionWatch(format!("SetProcessShutdownParameters: {e}")))
}

/// A power or session change delivered to the hidden window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemEvent {
    /// The machine is about to sleep or hibernate.
    Suspend,
    /// The machine woke up (may arrive twice per wake-up).
    Resume,
    Lock,
    Unlock,
    /// The session lost its console or remote connection (fast user
    /// switching, RDP).
    Disconnect,
    /// The session got a console or remote connection again.
    Connect,
}

impl SystemEvent {
    /// Map a `WM_POWERBROADCAST` / `WM_WTSSESSION_CHANGE` message.
    pub fn from_message(msg: u32, wparam: usize) -> Option<Self> {
        let w = wparam as u32;
        match msg {
            WM_POWERBROADCAST => match w {
                PBT_APMSUSPEND => Some(SystemEvent::Suspend),
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => Some(SystemEvent::Resume),
                _ => None,
            },
            WM_WTSSESSION_CHANGE => match w {
                WTS_SESSION_LOCK => Some(SystemEvent::Lock),
                WTS_SESSION_UNLOCK => Some(SystemEvent::Unlock),
                WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT => Some(SystemEvent::Disconnect),
                WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => Some(SystemEvent::Connect),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Receives [`SystemEvent`]s on the window thread.
pub trait SystemEventHandler: Send + Sync {
    fn on_system_event(&self, event: SystemEvent);

    /// When the user's pause of tracking ends; `None`: not paused.
    fn paused_until(&self) -> Option<UtcMillis> {
        None
    }

    /// Pause tracking for `minutes` from now, or end the pause.
    fn set_pause(&self, _minutes: Option<u32>) {}
}

type HandlerSlot = Mutex<Option<Arc<dyn SystemEventHandler>>>;

struct Shared {
    ending: watch::Sender<bool>,
    complete: Mutex<bool>,
    complete_cv: Condvar,
    block_timeout: Duration,
    handler: HandlerSlot,
    tray: Tray,
}

impl Shared {
    fn handler(&self) -> Option<Arc<dyn SystemEventHandler>> {
        self.handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn dispatch(&self, event: SystemEvent) {
        match self.handler() {
            Some(handler) => {
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handler.on_system_event(event)
                }));
                if caught.is_err() {
                    tracing::error!(?event, "the power/session event handler panicked");
                }
            }
            None => tracing::debug!(?event, "power/session event with no handler installed"),
        }
    }
}

impl Shared {
    /// Called on the window thread for `WM_ENDSESSION(TRUE)`. Returns true if
    /// the engine finished within the timeout.
    fn on_session_end(&self) -> bool {
        self.ending.send_replace(true);
        let done = self.complete.lock().unwrap_or_else(PoisonError::into_inner);
        let (_done, wait) = self
            .complete_cv
            .wait_timeout_while(done, self.block_timeout, |done| !*done)
            .unwrap_or_else(PoisonError::into_inner);
        !wait.timed_out()
    }

    fn mark_complete(&self) {
        *self.complete.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.complete_cv.notify_all();
    }
}

/// Owns the hidden window and its thread. Dropping it marks shutdown as
/// complete (releasing a blocked `WM_ENDSESSION`), closes the window and
/// joins the thread.
pub struct SessionEndWatcher {
    shared: Arc<Shared>,
    // HWND is not Send; it is only used as an opaque value to post to.
    hwnd: isize,
    thread: Option<JoinHandle<()>>,
}

impl SessionEndWatcher {
    pub fn start() -> Result<Self> {
        Self::start_with_timeout(DEFAULT_BLOCK_TIMEOUT)
    }

    pub fn start_with_timeout(block_timeout: Duration) -> Result<Self> {
        let (ending, _) = watch::channel(false);
        let shared = Arc::new(Shared {
            ending,
            complete: Mutex::new(false),
            complete_cv: Condvar::new(),
            block_timeout,
            handler: Mutex::new(None),
            tray: Tray::new(),
        });
        let (ready_tx, ready_rx) = mpsc::channel();
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("session-end".into())
            .spawn(move || window_thread(thread_shared, ready_tx))
            .map_err(|e| EngineError::SessionWatch(format!("spawning thread: {e}")))?;
        match ready_rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self {
                shared,
                hwnd,
                thread: Some(thread),
            }),
            Ok(Err(message)) => {
                let _ = thread.join();
                Err(EngineError::SessionWatch(message))
            }
            Err(_) => {
                let _ = thread.join();
                Err(EngineError::SessionWatch(
                    "window thread exited during set-up".into(),
                ))
            }
        }
    }

    /// Resolves once Windows has announced that the session is ending.
    pub async fn session_ending(&self) {
        let mut rx = self.shared.ending.subscribe();
        // Err only if the sender is dropped, which `self` prevents.
        let _ = rx.wait_for(|ending| *ending).await;
    }

    pub fn is_session_ending(&self) -> bool {
        *self.shared.ending.borrow()
    }

    /// Tell a blocked `WM_ENDSESSION` handler that the engine has finished
    /// shutting down, so it may return (and Windows may end the process).
    pub fn shutdown_complete(&self) {
        self.shared.mark_complete();
    }

    /// Install (or with `None` remove) the receiver of power and session
    /// events. Events arriving without a handler are ignored.
    pub fn set_handler(&self, handler: Option<Arc<dyn SystemEventHandler>>) {
        *self
            .shared
            .handler
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = handler;
    }

    /// Show the tray icon (asynchronously, on the window thread).
    pub fn enable_tray(&self) {
        self.post_tray(WM_TRAY_ENABLE);
    }

    /// Remove the tray icon (asynchronously, on the window thread).
    pub fn disable_tray(&self) {
        self.post_tray(WM_TRAY_DISABLE);
    }

    /// Show the current pause in the tray icon's tooltip (asynchronously).
    pub fn refresh_tray(&self) {
        self.post_tray(WM_TRAY_REFRESH);
    }

    /// Resolves when "Stop tracking" was chosen in the tray menu.
    pub async fn tray_stop_requested(&self) {
        self.shared.tray.stop_requested().await;
    }

    fn post_tray(&self, msg: u32) {
        // SAFETY: posting to a window we created; if it is already gone the
        // call simply fails.
        let posted = unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as *mut c_void)),
                msg,
                WPARAM(0),
                LPARAM(0),
            )
        };
        if let Err(e) = posted {
            tracing::warn!(error = %e, "could not reach the tray window");
        }
    }

    /// The hidden window, for tests that send it messages.
    #[doc(hidden)]
    pub fn hwnd_raw(&self) -> isize {
        self.hwnd
    }
}

impl Drop for SessionEndWatcher {
    fn drop(&mut self) {
        self.shared.mark_complete();
        // SAFETY: posting to a window we created; if it is already gone the
        // call simply fails.
        let posted = unsafe {
            PostMessageW(
                Some(HWND(self.hwnd as *mut c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            )
        };
        // If the close could not be posted the thread is left detached
        // rather than risking a hang here.
        if let (Some(thread), true) = (self.thread.take(), posted.is_ok()) {
            let _ = thread.join();
        }
    }
}

fn register_class(instance: HINSTANCE) -> std::result::Result<(), String> {
    static REGISTERED: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    REGISTERED
        .get_or_init(|| {
            let class = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: CLASS_NAME,
                ..Default::default()
            };
            // SAFETY: `class` is fully initialised and the class name is a
            // static string.
            if unsafe { RegisterClassExW(&class) } != 0 {
                return Ok(());
            }
            // SAFETY: read immediately after the failing call.
            let error = unsafe { GetLastError() };
            if error == ERROR_CLASS_ALREADY_EXISTS {
                Ok(())
            } else {
                Err(format!("RegisterClassExW failed: {error:?}"))
            }
        })
        .clone()
}

fn window_thread(shared: Arc<Shared>, ready: mpsc::Sender<std::result::Result<isize, String>>) {
    // SAFETY: standard window creation and message loop on this thread. The
    // window procedure borrows `shared` through GWLP_USERDATA; `shared` is
    // kept alive on this stack frame until after the window is destroyed.
    unsafe {
        let instance: HINSTANCE = match GetModuleHandleW(PCWSTR::null()) {
            Ok(module) => module.into(),
            Err(e) => {
                let _ = ready.send(Err(format!("GetModuleHandleW: {e}")));
                return;
            }
        };
        if let Err(e) = register_class(instance) {
            let _ = ready.send(Err(e));
            return;
        }
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            CLASS_NAME,
            w!("2LogIt engine"),
            // Top-level (no parent, not HWND_MESSAGE) and never shown.
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            Some(Arc::as_ptr(&shared).cast::<c_void>()),
        ) {
            Ok(hwnd) => hwnd,
            Err(e) => {
                let _ = ready.send(Err(format!("CreateWindowExW: {e}")));
                return;
            }
        };
        // Lock/unlock/connect notifications. Best effort: without them the
        // lock screen is still noticed through the foreground window.
        let session_notifications =
            WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION).is_ok();
        if !session_notifications {
            tracing::warn!("WTSRegisterSessionNotification failed; lock/unlock events unavailable");
        }
        // Suspend/resume also on Modern Standby systems, where a plain
        // top-level window may not get PBT_APMSUSPEND/RESUME* otherwise.
        // Delivered as WM_POWERBROADCAST too, so a notification can arrive
        // twice; the handler is idempotent.
        let power_notify =
            match RegisterSuspendResumeNotification(HANDLE(hwnd.0), DEVICE_NOTIFY_WINDOW_HANDLE) {
                Ok(handle) => Some(handle),
                Err(e) => {
                    tracing::warn!(error = %e, "RegisterSuspendResumeNotification failed");
                    None
                }
            };
        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        // 0 = WM_QUIT, -1 = error; both end the loop.
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
        }
        if session_notifications {
            let _ = WTSUnRegisterSessionNotification(hwnd);
        }
        if let Some(handle) = power_notify {
            let _ = UnregisterSuspendResumeNotification(handle);
        }
        // Normally already destroyed via WM_CLOSE; make sure before `shared`
        // goes away.
        let _ = DestroyWindow(hwnd);
    }
    drop(shared);
}

/// # Safety
/// Called by Windows for windows of our class only.
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: GWLP_USERDATA holds either 0 or the `Shared` pointer stored at
    // WM_NCCREATE, which outlives the window (see window_thread).
    unsafe {
        match msg {
            WM_NCCREATE => {
                let create = &*(lparam.0 as *const CREATESTRUCTW);
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            WM_QUERYENDSESSION => LRESULT(1),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
                    if let Some(shared) = shared.as_ref() {
                        // No lingering icon after the process is gone.
                        shared.tray.disable(hwnd);
                        shared.on_session_end();
                    }
                }
                LRESULT(0)
            }
            WM_TRAY_ENABLE | WM_TRAY_DISABLE | WM_TRAY_CALLBACK | WM_TRAY_REFRESH => {
                let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
                if let Some(shared) = shared.as_ref() {
                    let handler = shared.handler();
                    let handler = handler.as_deref();
                    let paused = handler.and_then(|h| h.paused_until());
                    match msg {
                        WM_TRAY_ENABLE => {
                            shared.tray.refresh(hwnd, paused);
                            shared.tray.enable(hwnd);
                        }
                        WM_TRAY_DISABLE => shared.tray.disable(hwnd),
                        WM_TRAY_REFRESH => shared.tray.refresh(hwnd, paused),
                        _ => shared.tray.callback(hwnd, wparam, lparam, handler),
                    }
                }
                LRESULT(0)
            }
            // Explorer restarted (registered message, so not a constant).
            m if m != 0 && m == crate::tray::taskbar_created_message() => {
                let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
                if let Some(shared) = shared.as_ref() {
                    shared.tray.taskbar_created(hwnd);
                }
                LRESULT(0)
            }
            WM_POWERBROADCAST | WM_WTSSESSION_CHANGE => {
                if let Some(event) = SystemEvent::from_message(msg, wparam.0) {
                    let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
                    if let Some(shared) = shared.as_ref() {
                        shared.dispatch(event);
                    }
                }
                // TRUE for WM_POWERBROADCAST (never deny a suspend).
                LRESULT(1)
            }
            WM_DESTROY => {
                let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
                if let Some(shared) = shared.as_ref() {
                    shared.tray.disable(hwnd);
                }
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    use windows::Win32::UI::WindowsAndMessaging::SendMessageW;

    use super::*;

    fn send(hwnd: isize, msg: u32, wparam: usize) -> LRESULT {
        // SAFETY: synchronous message to our own window.
        unsafe {
            SendMessageW(
                HWND(hwnd as *mut c_void),
                msg,
                Some(WPARAM(wparam)),
                Some(LPARAM(0)),
            )
        }
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn query_end_session_is_allowed_and_does_not_signal() {
        let watcher = SessionEndWatcher::start().unwrap();
        assert_eq!(send(watcher.hwnd_raw(), WM_QUERYENDSESSION, 0), LRESULT(1));
        assert!(!watcher.is_session_ending());
    }

    #[test]
    fn cancelled_end_session_is_ignored() {
        let watcher = SessionEndWatcher::start().unwrap();
        let started = Instant::now();
        assert_eq!(send(watcher.hwnd_raw(), WM_ENDSESSION, 0), LRESULT(0));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(!watcher.is_session_ending());
    }

    #[test]
    fn end_session_signals_and_blocks_until_shutdown_completes() {
        let watcher = SessionEndWatcher::start_with_timeout(Duration::from_secs(20)).unwrap();
        let hwnd = watcher.hwnd_raw();
        let returned = Arc::new(AtomicBool::new(false));
        let sender = {
            let returned = returned.clone();
            std::thread::spawn(move || {
                send(hwnd, WM_ENDSESSION, 1);
                returned.store(true, Ordering::SeqCst);
            })
        };

        block_on(async {
            tokio::time::timeout(Duration::from_secs(5), watcher.session_ending())
                .await
                .expect("session end is signalled");
        });
        assert!(watcher.is_session_ending());
        std::thread::sleep(Duration::from_millis(200));
        assert!(
            !returned.load(Ordering::SeqCst),
            "WM_ENDSESSION must block until shutdown completes"
        );

        let released = Instant::now();
        watcher.shutdown_complete();
        sender.join().unwrap();
        assert!(returned.load(Ordering::SeqCst));
        assert!(released.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn end_session_block_is_bounded() {
        let watcher = SessionEndWatcher::start_with_timeout(Duration::from_millis(300)).unwrap();
        let started = Instant::now();
        send(watcher.hwnd_raw(), WM_ENDSESSION, 1);
        let blocked = started.elapsed();
        assert!(blocked >= Duration::from_millis(250), "{blocked:?}");
        assert!(blocked < Duration::from_secs(5), "{blocked:?}");
        assert!(watcher.is_session_ending());
    }

    #[test]
    fn power_and_session_messages_reach_the_handler() {
        struct Record(Mutex<Vec<SystemEvent>>);
        impl SystemEventHandler for Record {
            fn on_system_event(&self, event: SystemEvent) {
                self.0.lock().unwrap().push(event);
            }
        }
        let watcher = SessionEndWatcher::start().unwrap();
        let hwnd = watcher.hwnd_raw();
        // Without a handler: ignored, still answered TRUE.
        assert_eq!(
            send(hwnd, WM_POWERBROADCAST, PBT_APMSUSPEND as usize),
            LRESULT(1)
        );
        let record = Arc::new(Record(Mutex::new(Vec::new())));
        watcher.set_handler(Some(record.clone()));
        for (msg, w) in [
            (WM_POWERBROADCAST, PBT_APMSUSPEND),
            (WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC),
            (WM_POWERBROADCAST, PBT_APMRESUMESUSPEND),
            (WM_POWERBROADCAST, 0x000A), // PBT_APMPOWERSTATUSCHANGE: ignored
            (WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK),
            (WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK),
            (WM_WTSSESSION_CHANGE, WTS_CONSOLE_DISCONNECT),
            (WM_WTSSESSION_CHANGE, WTS_REMOTE_CONNECT),
            (WM_WTSSESSION_CHANGE, 5), // WTS_SESSION_LOGON: ignored
        ] {
            send(hwnd, msg, w as usize);
        }
        assert_eq!(
            *record.0.lock().unwrap(),
            [
                SystemEvent::Suspend,
                SystemEvent::Resume,
                SystemEvent::Resume,
                SystemEvent::Lock,
                SystemEvent::Unlock,
                SystemEvent::Disconnect,
                SystemEvent::Connect,
            ]
        );
        watcher.set_handler(None);
        send(hwnd, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK as usize);
        assert_eq!(record.0.lock().unwrap().len(), 7);
        // End-session handling is unaffected.
        assert_eq!(send(hwnd, WM_QUERYENDSESSION, 0), LRESULT(1));
    }

    #[test]
    fn drop_closes_the_window_thread() {
        let watcher = SessionEndWatcher::start().unwrap();
        let hwnd = watcher.hwnd_raw();
        drop(watcher);
        // The window is gone: posting to it fails.
        // SAFETY: posting to a (now invalid) window handle is harmless.
        let posted = unsafe {
            PostMessageW(
                Some(HWND(hwnd as *mut c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            )
        };
        assert!(posted.is_err());
    }
}
