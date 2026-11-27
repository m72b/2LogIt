//! The real [`AppOs`]: Win32 calls for windows, processes, idle state and
//! process-exit waits. Lives on the tracker thread (not `Send`).
//!
//! * Processes are opened with `PROCESS_QUERY_LIMITED_INFORMATION |
//!   SYNCHRONIZE` only (granted for elevated processes of the same user,
//!   no `PROCESS_VM_READ`), and only the image *file name* leaves this
//!   module; the full path is used in memory to read the version resource
//!   (cached per path) and is never stored or logged.
//! * Exits are observed with `RegisterWaitForSingleObject` on the thread
//!   pool (Windows 8+ waits use wait-completion packets, so many watched
//!   processes cost no extra threads); the callback reads the exact exit
//!   time with `GetProcessTimes` and posts it to the tracker thread.
//! * Process snapshots use `CreateToolhelp32Snapshot`: documented and stable,
//!   and it already yields the file name, so only matching processes are
//!   opened. (`NtQuerySystemInformation` would also give the session and
//!   creation time without opening anything, but its process-information
//!   layout is only partly documented; Toolhelp is built on it, so the
//!   kernel cost is the same.)

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::mpsc::Sender;

use twologit_core::{TzOffsetMin, UtcMillis};
use windows::Win32::Foundation::{
    CloseHandle, FILETIME, HANDLE, HWND, INVALID_HANDLE_VALUE, LPARAM, WPARAM,
};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::SystemInformation::{GetTickCount, GetTickCount64};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
    RegisterWaitForSingleObject, UnregisterWaitEx, WT_EXECUTEONLYONCE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GA_ROOT, GetAncestor, GetClassNameW, GetForegroundWindow,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, PostThreadMessageW,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

use super::WM_APP_WAKE;
use super::games::GameFolders;
use super::tracker::{AppOs, Fullscreen, Hwnd, Input, ProcId, ProcInfo, WatchId, WindowInfo};
use crate::clock::local_tz_offset_min;

/// Cached version-resource names per image path.
const MAX_NAME_CACHE: usize = 512;
const PATH_BUF: usize = 1024;
/// Longest Win32 path (`\\?\` long paths), in UTF-16 units.
const LONG_PATH_BUF: usize = 32_768;

#[derive(Clone, Default)]
struct VersionNames {
    product_name: Option<String>,
    publisher: Option<String>,
    product_version: Option<String>,
}

/// Shared with a thread-pool wait callback. Heap-allocated; freed only
/// after `UnregisterWaitEx(.., INVALID_HANDLE_VALUE)` has returned, which
/// guarantees the callback is not running.
struct WaitContext {
    watch: WatchId,
    /// Process handle as an integer (HANDLE is not `Send`).
    process: isize,
    tx: Sender<Input>,
    thread_id: u32,
}

struct Watch {
    wait: isize,
    process: isize,
    context: *mut WaitContext,
}

pub struct WinOs {
    session_id: u32,
    own_pid: u32,
    /// Where exit notifications go, and the thread to wake.
    tx: Sender<Input>,
    thread_id: u32,
    names: HashMap<String, VersionNames>,
    watches: HashMap<WatchId, Watch>,
    next_watch: WatchId,
    game_folders: GameFolders,
}

impl WinOs {
    /// `tx` / `thread_id`: the tracker thread's input channel and id.
    pub fn new(tx: Sender<Input>, thread_id: u32, game_folders: GameFolders) -> Self {
        // SAFETY: plain queries about our own process.
        let own_pid = unsafe { GetCurrentProcessId() };
        let mut session_id = 0;
        // SAFETY: valid out pointer.
        if unsafe { ProcessIdToSessionId(own_pid, &mut session_id) }.is_err() {
            tracing::warn!("could not read the engine's session id; assuming session 0");
        }
        Self {
            session_id,
            own_pid,
            tx,
            thread_id,
            names: HashMap::new(),
            watches: HashMap::new(),
            next_watch: 0,
            game_folders,
        }
    }

    fn version_names(&mut self, path: &str, wide: &[u16]) -> VersionNames {
        let cache_key = path.to_lowercase();
        if let Some(found) = self.names.get(&cache_key) {
            return found.clone();
        }
        let names = read_version_names(wide);
        if self.names.len() >= MAX_NAME_CACHE {
            self.names.clear();
        }
        self.names.insert(cache_key, names.clone());
        names
    }
}

impl Drop for WinOs {
    fn drop(&mut self) {
        let ids: Vec<WatchId> = self.watches.keys().copied().collect();
        for id in ids {
            self.unwatch(id);
        }
    }
}

fn hwnd(h: Hwnd) -> HWND {
    HWND(h as *mut c_void)
}

/// FILETIME (100 ns since 1601) -> Unix epoch milliseconds.
pub(crate) fn filetime_ms(ft: FILETIME) -> UtcMillis {
    let ticks = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    (ticks.saturating_sub(EPOCH_DIFF) / 10_000) as UtcMillis
}

/// (creation, exit) times of a process handle; exit is zero while running.
fn process_times(process: HANDLE) -> Option<(UtcMillis, UtcMillis)> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: valid handle with PROCESS_QUERY_LIMITED_INFORMATION; out
    // pointers are valid.
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }.ok()?;
    let exit = if exited.dwHighDateTime == 0 && exited.dwLowDateTime == 0 {
        0
    } else {
        filetime_ms(exited)
    };
    Some((filetime_ms(created), exit))
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: we own this handle.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open_process(pid: u32) -> Option<OwnedHandle> {
    // SAFETY: plain call; the handle is owned by the returned guard.
    unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    }
    .ok()
    .map(OwnedHandle)
}

/// The image path; retried with the longest possible (long-path) buffer if
/// it does not fit the usual one.
fn image_path(process: HANDLE) -> Option<Vec<u16>> {
    for size in [PATH_BUF, LONG_PATH_BUF] {
        let mut buf = vec![0u16; size];
        let mut len = buf.len() as u32;
        // SAFETY: buffer and length are valid; the call writes at most `len`.
        let ok = unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
        }
        .is_ok();
        if ok {
            buf.truncate(len as usize);
            return Some(buf);
        }
        // ERROR_INSUFFICIENT_BUFFER: try the large buffer; anything else
        // fails the same way again, so stop.
        // SAFETY: read right after the failing call.
        let error = unsafe { windows::Win32::Foundation::GetLastError() };
        if error != windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER {
            return None;
        }
    }
    None
}

impl AppOs for WinOs {
    fn now_ms(&self) -> UtcMillis {
        twologit_storage::clock::system_now_ms()
    }

    fn tz_offset_min(&self) -> TzOffsetMin {
        local_tz_offset_min()
    }

    fn mono_ms(&self) -> u64 {
        // SAFETY: no arguments.
        unsafe { GetTickCount64() }
    }

    fn foreground_window(&self) -> Hwnd {
        // SAFETY: no arguments.
        unsafe { GetForegroundWindow() }.0 as Hwnd
    }

    fn window_info(&self, h: Hwnd) -> Option<WindowInfo> {
        let w = hwnd(h);
        let mut pid = 0;
        // SAFETY: valid out pointer; a stale window handle only makes the
        // calls fail.
        unsafe {
            if GetWindowThreadProcessId(w, Some(&mut pid)) == 0 {
                return None;
            }
            let mut class = [0u16; 256];
            let n = GetClassNameW(w, &mut class).max(0) as usize;
            let mut cloaked = 0u32;
            let cloaked = DwmGetWindowAttribute(
                w,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                std::mem::size_of::<u32>() as u32,
            )
            .is_ok()
                && cloaked != 0;
            Some(WindowInfo {
                pid,
                class: String::from_utf16_lossy(&class[..n]),
                visible: IsWindowVisible(w).as_bool(),
                top_level: GetAncestor(w, GA_ROOT) == w,
                minimized: IsIconic(w).as_bool(),
                cloaked,
            })
        }
    }

    fn hosted_app_pid(&self, frame: Hwnd, host_pid: u32) -> Option<u32> {
        /// Prefer the app's CoreWindow; any other foreign child is a fallback.
        struct Search {
            host_pid: u32,
            core: Option<u32>,
            other: Option<u32>,
        }
        const CORE_WINDOW: &str = "Windows.UI.Core.CoreWindow";
        unsafe extern "system" fn visit(child: HWND, lparam: LPARAM) -> BOOL {
            // SAFETY: lparam is the &mut Search passed below, alive for the
            // duration of EnumChildWindows.
            unsafe {
                let search = &mut *(lparam.0 as *mut Search);
                let mut pid = 0;
                GetWindowThreadProcessId(child, Some(&mut pid));
                if pid == 0 || pid == search.host_pid {
                    return BOOL(1);
                }
                let mut class = [0u16; 64];
                let n = GetClassNameW(child, &mut class).max(0) as usize;
                if String::from_utf16_lossy(&class[..n]) == CORE_WINDOW {
                    search.core = Some(pid);
                    return BOOL(0);
                }
                search.other.get_or_insert(pid);
                BOOL(1)
            }
        }
        let mut search = Search {
            host_pid,
            core: None,
            other: None,
        };
        // SAFETY: the callback only touches `search`, which outlives the call.
        unsafe {
            let _ = EnumChildWindows(
                Some(hwnd(frame)),
                Some(visit),
                LPARAM(&mut search as *mut Search as isize),
            );
        }
        search.core.or(search.other)
    }

    fn process_info(&mut self, pid: u32) -> Option<ProcInfo> {
        if pid == 0 || pid == self.own_pid {
            return None;
        }
        let mut session = 0;
        // SAFETY: valid out pointer.
        unsafe { ProcessIdToSessionId(pid, &mut session) }.ok()?;
        if session != self.session_id {
            return None;
        }
        let handle = open_process(pid)?;
        let (created_ms, exit_ms) = process_times(handle.0)?;
        if exit_ms != 0 {
            return None;
        }
        let wide = image_path(handle.0)?;
        drop(handle);
        let path = String::from_utf16_lossy(&wide);
        let exe_name = path.rsplit(['\\', '/']).next()?.to_owned();
        if exe_name.is_empty() {
            return None;
        }
        // Classified in memory; the path itself never leaves this function.
        let game_dir = self.game_folders.classify(&path);
        let mut nul_terminated = wide;
        nul_terminated.push(0);
        let names = self.version_names(&path, &nul_terminated);
        Some(ProcInfo {
            id: ProcId { pid, created_ms },
            exe_name,
            product_name: names.product_name,
            publisher: names.publisher,
            product_version: names.product_version,
            game_dir,
        })
    }

    fn app_user_model_id(&self, pid: u32) -> Option<String> {
        let handle = open_process(pid)?;
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        // SAFETY: buffer and length are valid.
        let status =
            unsafe { GetApplicationUserModelId(handle.0, &mut len, Some(PWSTR(buf.as_mut_ptr()))) };
        if status.0 != 0 || len == 0 {
            return None;
        }
        let n = (len as usize).min(buf.len());
        let text = String::from_utf16_lossy(&buf[..n]);
        let text = text.trim_end_matches('\0').to_owned();
        (!text.is_empty()).then_some(text)
    }

    fn find_processes(&mut self, exe_names: &HashSet<String>) -> Vec<ProcInfo> {
        let mut pids = Vec::new();
        // SAFETY: snapshot handle owned by the guard; the entry struct is
        // initialised with its size as the API requires.
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
                tracing::debug!("process snapshot failed");
                return Vec::new();
            };
            let snapshot = OwnedHandle(snapshot);
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut ok = Process32FirstW(snapshot.0, &mut entry).is_ok();
            while ok {
                let n = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..n]).to_lowercase();
                if exe_names.contains(&name) && entry.th32ProcessID != self.own_pid {
                    pids.push(entry.th32ProcessID);
                }
                ok = Process32NextW(snapshot.0, &mut entry).is_ok();
            }
        }
        pids.into_iter()
            .filter_map(|pid| self.process_info(pid))
            .filter(|p| exe_names.contains(&p.exe_name.to_lowercase()))
            .collect()
    }

    fn watch_exit(&mut self, proc: ProcId) -> Option<WatchId> {
        let handle = open_process(proc.pid)?;
        let (created, _) = process_times(handle.0)?;
        if created != proc.created_ms {
            return None; // pid reused by another process
        }
        self.next_watch += 1;
        let watch = self.next_watch;
        let context = Box::into_raw(Box::new(WaitContext {
            watch,
            process: handle.0.0 as isize,
            tx: self.tx.clone(),
            thread_id: self.thread_id,
        }));
        let mut wait = HANDLE::default();
        // SAFETY: the process handle and `context` stay valid until
        // `unwatch` has unregistered the wait (blocking), see WaitContext.
        let registered = unsafe {
            RegisterWaitForSingleObject(
                &mut wait,
                handle.0,
                Some(on_process_exit),
                Some(context as *const c_void),
                u32::MAX, // INFINITE
                WT_EXECUTEONLYONCE,
            )
        };
        if registered.is_err() {
            // SAFETY: never handed to the thread pool.
            drop(unsafe { Box::from_raw(context) });
            return None;
        }
        let process = handle.0.0 as isize;
        std::mem::forget(handle); // owned by the Watch now
        self.watches.insert(
            watch,
            Watch {
                wait: wait.0 as isize,
                process,
                context,
            },
        );
        Some(watch)
    }

    fn unwatch(&mut self, watch: WatchId) {
        let Some(w) = self.watches.remove(&watch) else {
            return;
        };
        // SAFETY: INVALID_HANDLE_VALUE makes UnregisterWaitEx wait for a
        // running callback to finish, so the context can be freed after it.
        // This thread never runs the callback, so this cannot deadlock.
        unsafe {
            if let Err(e) =
                UnregisterWaitEx(HANDLE(w.wait as *mut c_void), Some(INVALID_HANDLE_VALUE))
            {
                // The thread pool may still use the context and the handle:
                // leaking them (a few dozen bytes) is the only safe choice.
                tracing::error!(error = %e, "could not unregister a process wait; leaking it");
                return;
            }
            drop(Box::from_raw(w.context));
            let _ = CloseHandle(HANDLE(w.process as *mut c_void));
        }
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
            // Both are 32-bit tick counts; wrapping subtraction handles the
            // 49.7-day wrap.
            u64::from(GetTickCount().wrapping_sub(info.dwTime))
        }
    }

    fn fullscreen(&self) -> Fullscreen {
        // SAFETY: no arguments.
        match unsafe { SHQueryUserNotificationState() } {
            Ok(QUNS_RUNNING_D3D_FULL_SCREEN) => Fullscreen::Exclusive,
            Ok(QUNS_PRESENTATION_MODE) => Fullscreen::Presentation,
            Ok(QUNS_BUSY) => Fullscreen::Busy,
            _ => Fullscreen::No,
        }
    }
}

/// Thread-pool callback: the watched process has exited.
unsafe extern "system" fn on_process_exit(context: *mut c_void, _timed_out: bool) {
    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `context` is the WaitContext registered with this wait; it
        // is freed only after the wait is unregistered (see WinOs::unwatch).
        let ctx = unsafe { &*(context as *const WaitContext) };
        let process = HANDLE(ctx.process as *mut c_void);
        let exit_ms = match process_times(process) {
            Some((_, exit)) if exit != 0 => exit,
            _ => twologit_storage::clock::system_now_ms(),
        };
        let _ = ctx.tx.send(Input::ProcessExited {
            watch: ctx.watch,
            exit_ms,
        });
        // SAFETY: posting to our own thread; failure only delays handling
        // until the next wake.
        unsafe {
            let _ = PostThreadMessageW(ctx.thread_id, WM_APP_WAKE, WPARAM(0), LPARAM(0));
        }
    });
}

/// FileDescription (else ProductName), CompanyName and ProductVersion of an
/// executable's version resource. `path` is NUL-terminated.
fn read_version_names(path: &[u16]) -> VersionNames {
    let path = PCWSTR(path.as_ptr());
    // SAFETY: `path` is NUL-terminated; the buffer has the size the API
    // asked for, and VerQueryValueW returns pointers into it.
    unsafe {
        let size = GetFileVersionInfoSizeW(path, None);
        if size == 0 {
            return VersionNames::default();
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(path, None, size, data.as_mut_ptr().cast()).is_err() {
            return VersionNames::default();
        }
        let block = data.as_ptr().cast::<c_void>();
        let mut languages: Vec<(u16, u16)> = Vec::new();
        let mut ptr: *mut c_void = std::ptr::null_mut();
        let mut len = 0u32;
        let sub: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
        if VerQueryValueW(block, PCWSTR(sub.as_ptr()), &mut ptr, &mut len).as_bool()
            && !ptr.is_null()
        {
            let pairs = std::slice::from_raw_parts(ptr.cast::<u16>(), (len / 2) as usize);
            languages.extend(pairs.chunks_exact(2).map(|p| (p[0], p[1])));
        }
        languages.extend([(0x0409, 0x04B0), (0x0409, 0x04E4), (0x0000, 0x04B0)]);
        let query = |field: &str| -> Option<String> {
            languages.iter().find_map(|(lang, cp)| {
                let sub: Vec<u16> = format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\{field}\0")
                    .encode_utf16()
                    .collect();
                let mut ptr: *mut c_void = std::ptr::null_mut();
                let mut len = 0u32;
                if !VerQueryValueW(block, PCWSTR(sub.as_ptr()), &mut ptr, &mut len).as_bool()
                    || ptr.is_null()
                    || len == 0
                {
                    return None;
                }
                let chars = std::slice::from_raw_parts(ptr.cast::<u16>(), len as usize);
                let n = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
                clean_name(&String::from_utf16_lossy(&chars[..n]))
            })
        };
        let product_name = query("FileDescription").or_else(|| query("ProductName"));
        VersionNames {
            product_name,
            publisher: query("CompanyName"),
            product_version: query("ProductVersion"),
        }
    }
}

/// Trim, drop control characters and cap the length of a resource string.
fn clean_name(raw: &str) -> Option<String> {
    let cleaned: String = raw.chars().filter(|c| !c.is_control()).take(128).collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filetime_conversion() {
        // 2024-01-01T00:00:00Z = 1_704_067_200_000 ms.
        let ticks: u64 = 1_704_067_200_000 * 10_000 + 116_444_736_000_000_000;
        let ft = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        assert_eq!(filetime_ms(ft), 1_704_067_200_000);
    }

    #[test]
    fn version_names_of_a_system_executable() {
        let path: Vec<u16> = r"C:\Windows\System32\charmap.exe\0"
            .replace(r"\0", "\0")
            .encode_utf16()
            .collect();
        let names = read_version_names(&path);
        // Localised, so only check that something sensible came back.
        let name = names.product_name.expect("charmap has a FileDescription");
        assert!(!name.is_empty() && !name.contains('\\'), "{name}");
        assert!(names.publisher.is_some());
    }

    #[test]
    fn own_process_is_never_reported_and_idle_is_sane() {
        let (tx, _rx) = std::sync::mpsc::channel();
        let mut os = WinOs::new(tx, 0, GameFolders::default());
        // SAFETY: no arguments.
        let me = unsafe { GetCurrentProcessId() };
        assert!(os.process_info(me).is_none());
        // explorer.exe normally runs in an interactive session; if it does,
        // it is found with a file name, never a path.
        let found = os.find_processes(&HashSet::from(["explorer.exe".to_owned()]));
        for p in &found {
            assert_eq!(p.exe_name.to_lowercase(), "explorer.exe");
            assert!(p.id.created_ms > 0);
        }
        let _ = os.idle_ms();
        let _ = os.fullscreen();
        assert!(clean_name("  \u{7}Name\n ").as_deref() == Some("Name"));
    }
}
