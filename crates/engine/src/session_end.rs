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

use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use tokio::sync::watch;
use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::SetProcessShutdownParameters;
use windows::Win32::UI::WindowsAndMessaging::{
    CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA,
    GetMessageW, GetWindowLongPtrW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW,
    SetWindowLongPtrW, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_NCCREATE,
    WM_NCDESTROY, WM_QUERYENDSESSION, WNDCLASSEXW, WS_OVERLAPPED,
};
use windows::core::{PCWSTR, w};

use crate::error::{EngineError, Result};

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

struct Shared {
    ending: watch::Sender<bool>,
    complete: Mutex<bool>,
    complete_cv: Condvar,
    block_timeout: Duration,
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
        let _ = ready.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        // 0 = WM_QUIT, -1 = error; both end the loop.
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            DispatchMessageW(&msg);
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
                        shared.on_session_end();
                    }
                }
                LRESULT(0)
            }
            WM_DESTROY => {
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
