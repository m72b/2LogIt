//! One dashboard window per user session.
//!
//! The first dashboard holds a named mutex for as long as it runs. A second
//! launch (for example the user clicking a "new game detected" toast, which
//! starts `2logit-dashboard.exe 2logit:games`) finds the mutex taken, looks
//! for the running dashboard's top-level window, restores and focuses it, and
//! exits. The window is recognised by its title *and* by belonging to a
//! process whose image file is named like this executable, so an unrelated
//! window that happens to be called "2LogIt" (an Explorer folder, say) is not
//! touched. The running window is only focused: it does not switch view, so a
//! toast click while the dashboard is already open does not jump to Games.
//!
//! This is deliberately small. If it ever needs to pass arguments to the
//! running instance, switch to `tauri-plugin-single-instance`.

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND, LPARAM, MAX_PATH,
};
use windows::Win32::System::Threading::{
    CreateMutexW, OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_RESTORE,
    SetForegroundWindow, ShowWindow,
};
use windows::core::{BOOL, PWSTR, w};

/// Must match `app.windows[0].title` in `tauri.conf.json`.
const WINDOW_TITLE: &str = "2LogIt";

/// Keeps the mutex alive (and so the "first instance" claim) until dropped.
pub struct Guard(#[allow(dead_code)] Option<HANDLE>);

pub enum Outcome {
    /// This process is the first dashboard: carry on.
    First(Guard),
    /// Another dashboard runs; it was brought to the front. Exit.
    AlreadyRunning,
}

pub fn acquire() -> Outcome {
    // SAFETY: plain Win32 calls with valid arguments; the handle is kept for
    // the life of the process (the OS releases it on exit).
    unsafe {
        let handle = match CreateMutexW(None, false, w!("Local\\2LogIt.Dashboard.SingleInstance")) {
            Ok(h) => h,
            // Cannot tell: better a second window than no window.
            Err(_) => return Outcome::First(Guard(None)),
        };
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = CloseHandle(handle);
            focus_running_dashboard();
            return Outcome::AlreadyRunning;
        }
        Outcome::First(Guard(Some(handle)))
    }
}

fn own_file_name() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(exe.file_name()?.to_string_lossy().to_ascii_lowercase())
}

fn focus_running_dashboard() {
    let Some(name) = own_file_name() else { return };
    let mut ctx = (name, false);
    // SAFETY: the callback only dereferences `ctx`, which outlives the call.
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut _ as isize));
    }
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `&mut (String, bool)` passed by
    // `focus_running_dashboard`.
    let ctx = unsafe { &mut *(lparam.0 as *mut (String, bool)) };
    if unsafe { is_dashboard_window(hwnd, &ctx.0) } {
        unsafe {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(hwnd);
        }
        ctx.1 = true;
        return BOOL(0); // stop enumerating
    }
    BOOL(1)
}

unsafe fn is_dashboard_window(hwnd: HWND, own_name: &str) -> bool {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        let mut title = [0u16; 64];
        let n = GetWindowTextW(hwnd, &mut title);
        if n <= 0 || String::from_utf16_lossy(&title[..n as usize]) != WINDOW_TITLE {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return false;
        }
        let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let mut buf = [0u16; MAX_PATH as usize];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(process);
        if !ok {
            return false;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]).to_ascii_lowercase();
        path.rsplit('\\').next() == Some(own_name)
    }
}
