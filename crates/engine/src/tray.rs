//! Notification-area (tray) icon of the running engine.
//!
//! The icon belongs to the hidden window of [`crate::session_end`], so it
//! needs no thread of its own and no timer: Windows posts callback messages
//! to that window, which sits in `GetMessageW` otherwise. It uses
//! `NOTIFYICON_VERSION_4` with a plain `uID` (a GUID would be tied to the
//! executable's path).
//!
//! * Left click / Enter (`NIN_SELECT`, `NIN_KEYSELECT`): open the dashboard.
//! * Right click / context key: popup menu "Open 2LogIt" (default), "Pause
//!   tracking" for a fixed time or "Resume tracking", and "Stop tracking",
//!   which asks the engine to shut down cleanly.
//! * `TaskbarCreated` (Explorer restarted, or not ready at sign-in): add the
//!   icon again.
//!
//! The dashboard is started from the executable beside the engine. It is a
//! single-instance app: a second launch focuses the open window and exits
//! (see the dashboard's `single_instance`), so nothing is enumerated here.
//!
//! Only the real engine run shows the icon ([`allowed`]); `Engine::start`
//! (tests) and browser-helper mode never do, and neither does a run with
//! `TWOLOGIT_HOME` set. The popup menu runs a modal loop on the window
//! thread; end-session and power messages still reach the window procedure
//! during it, and no lock is held while it runs.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use tokio::sync::watch;
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NIM_SETVERSION,
    NIN_SELECT, NOTIFYICON_VERSION_4, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, DestroyIcon,
    DestroyMenu, EndMenu, HICON, HMENU, IDI_APPLICATION, LR_DEFAULTCOLOR, LoadIconW, MF_GRAYED,
    MF_POPUP, MF_SEPARATOR, MF_STRING, PostMessageW, RegisterWindowMessageW, SM_CXSMICON,
    SetForegroundWindow, SetMenuDefaultItem, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenuEx, WM_CONTEXTMENU, WM_NULL,
};
use windows::core::{HSTRING, PCWSTR, w};

use crate::session_end::SystemEventHandler;
use twologit_core::UtcMillis;

/// Tooltip of the icon.
fn tip(paused_until: Option<UtcMillis>) -> String {
    match paused_until {
        Some(until) => format!("2LogIt: paused until {}", clock_text(until)),
        None => "2LogIt: tracking".into(),
    }
}

/// Local time of day, as in the dashboard ("15:05").
fn clock_text(utc_ms: UtcMillis) -> String {
    let local = utc_ms / 60_000 + i64::from(crate::clock::tz_offset_at(utc_ms));
    let minute = local.rem_euclid(24 * 60);
    format!("{:02}:{:02}", minute / 60, minute % 60)
}
/// `uID` of our one icon.
const ICON_ID: u32 = 1;
/// `NIN_KEYSELECT` (not exported by the `windows` crate).
const NIN_KEYSELECT: u32 = NIN_SELECT | 1;
const ID_OPEN: u32 = 1;
const ID_STOP: u32 = 2;
const ID_RESUME: u32 = 3;
/// The pauses offered: menu id, minutes and text.
const PAUSES: [(u32, u32, PCWSTR); 3] = [
    (10, 15, w!("For 15 minutes")),
    (11, 60, w!("For 1 hour")),
    (12, 240, w!("For 4 hours")),
];
/// The dashboard's icon, also used by its window and installer.
static ICON_FILE: &[u8] = include_bytes!("../../dashboard/icons/icon.ico");

/// What the user asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Open,
    Stop,
    /// Pause tracking for this many minutes.
    Pause(u32),
    Resume,
}

/// A decoded icon callback message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Callback {
    /// Left click or Enter on the icon.
    Select,
    /// Right click or context key, with the anchor point in screen pixels.
    ContextMenu { x: i32, y: i32 },
}

/// Decode a version-4 callback: the low word of `lparam` is the event, the
/// high word the icon id; `wparam` carries the anchor point (signed words).
pub fn decode_callback(wparam: usize, lparam: isize) -> Option<Callback> {
    let event = (lparam & 0xFFFF) as u32;
    let id = ((lparam >> 16) & 0xFFFF) as u32;
    if id != ICON_ID {
        return None;
    }
    match event {
        NIN_SELECT | NIN_KEYSELECT => Some(Callback::Select),
        WM_CONTEXTMENU => Some(Callback::ContextMenu {
            x: i32::from(wparam as u16 as i16),
            y: i32::from((wparam >> 16) as u16 as i16),
        }),
        _ => None,
    }
}

/// Map a menu command id to its action.
pub fn menu_command(id: u32) -> Option<Action> {
    match id {
        ID_OPEN => Some(Action::Open),
        ID_STOP => Some(Action::Stop),
        ID_RESUME => Some(Action::Resume),
        _ => PAUSES
            .iter()
            .find(|(pause, _, _)| *pause == id)
            .map(|(_, minutes, _)| Action::Pause(*minutes)),
    }
}

/// Whether this run may show the icon: never with `TWOLOGIT_HOME` set, so
/// test and temporary profiles stay off the desktop.
pub fn allowed(home_override_set: bool) -> bool {
    !home_override_set
}

/// The image data best suited to a `want` x `want` icon from an `.ico`
/// file: the smallest entry that is at least that large, else the largest.
/// Entries whose data lies outside the file (truncated) are skipped.
pub fn choose_icon(ico: &[u8], want: u32) -> Option<&[u8]> {
    let word = |at: usize| -> Option<u32> {
        Some(u32::from(u16::from_le_bytes(
            ico.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    let dword = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(ico.get(at..at + 4)?.try_into().ok()?))
    };
    // Reserved = 0, type = 1 (icon).
    if word(0)? != 0 || word(2)? != 1 {
        return None;
    }
    let mut best: Option<(u32, u32, &[u8])> = None; // (width, bits, data)
    for index in 0..word(4)? as usize {
        let entry = 6 + 16 * index;
        let (Some(&width), Some(bits)) = (ico.get(entry), word(entry + 6)) else {
            break;
        };
        let (Some(size), Some(offset)) = (dword(entry + 8), dword(entry + 12)) else {
            break;
        };
        let start = offset as usize;
        let Some(data) = start
            .checked_add(size as usize)
            .and_then(|end| ico.get(start..end))
            .filter(|data| !data.is_empty())
        else {
            continue;
        };
        // 0 means 256.
        let width = if width == 0 { 256 } else { u32::from(width) };
        let better = match best {
            None => true,
            Some((best_width, best_bits, _)) => {
                let fits = width >= want;
                let best_fits = best_width >= want;
                match (fits, best_fits) {
                    (true, false) => true,
                    (false, true) => false,
                    (true, true) => width < best_width || (width == best_width && bits > best_bits),
                    (false, false) => {
                        width > best_width || (width == best_width && bits > best_bits)
                    }
                }
            }
        };
        if better {
            best = Some((width, bits, data));
        }
    }
    best.map(|(_, _, data)| data)
}

/// The registered `TaskbarCreated` message (Explorer restarted).
pub fn taskbar_created_message() -> u32 {
    static MESSAGE: OnceLock<u32> = OnceLock::new();
    // SAFETY: plain call with a static string.
    *MESSAGE.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

struct State {
    /// The icon should be shown (set between `enable` and `disable`).
    wanted: bool,
    /// Our `HICON` as an integer (0 = none); only used on the window thread.
    icon: isize,
    /// When the user's pause ends, for the tooltip.
    paused_until: Option<UtcMillis>,
}

/// Tray state shared with the window procedure. All methods run on the
/// window thread.
pub struct Tray {
    state: Mutex<State>,
    stop: watch::Sender<bool>,
    menu_open: AtomicBool,
}

impl Tray {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(State {
                wanted: false,
                icon: 0,
                paused_until: None,
            }),
            stop: watch::channel(false).0,
            menu_open: AtomicBool::new(false),
        }
    }

    /// Resolves when "Stop tracking" was chosen.
    pub async fn stop_requested(&self) {
        let mut rx = self.stop.subscribe();
        // Err only if the sender is dropped, which `self` prevents.
        let _ = rx.wait_for(|stop| *stop).await;
    }

    /// Create the icon image and add the icon.
    pub fn enable(&self, hwnd: HWND) {
        let (icon, paused_until) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.wanted = true;
            (state.icon, state.paused_until)
        };
        let icon = if icon != 0 { icon } else { load_icon(hwnd) };
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .icon = icon;
        add_icon(hwnd, HICON(icon as *mut _), &tip(paused_until));
    }

    /// The pause changed: say so in the tooltip.
    pub fn refresh(&self, hwnd: HWND, paused_until: Option<UtcMillis>) {
        let (wanted, icon) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.paused_until = paused_until;
            (state.wanted, state.icon)
        };
        if wanted {
            let data = notify_data(hwnd, HICON(icon as *mut _), &tip(paused_until));
            // SAFETY: `data` is fully initialised; a missing icon just fails.
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) };
        }
    }

    /// Remove the icon and free its image, and close an open menu (the
    /// engine is stopping). Safe to call repeatedly.
    pub fn disable(&self, hwnd: HWND) {
        if self.menu_open.load(Ordering::SeqCst) {
            // SAFETY: ends the menu of this thread, which owns it.
            let _ = unsafe { EndMenu() };
        }
        let icon = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let was = state.wanted;
            state.wanted = false;
            (was, std::mem::take(&mut state.icon))
        };
        if icon.0 {
            delete_icon(hwnd);
        }
        if icon.1 != 0 {
            // SAFETY: an icon from `load_icon`, no longer referenced by the
            // shell after NIM_DELETE.
            let _ = unsafe { DestroyIcon(HICON(icon.1 as *mut _)) };
        }
    }

    /// Explorer restarted: its icons are gone, add ours again.
    pub fn taskbar_created(&self, hwnd: HWND) {
        let (wanted, icon, paused_until) = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (state.wanted, state.icon, state.paused_until)
        };
        if wanted {
            add_icon(hwnd, HICON(icon as *mut _), &tip(paused_until));
        }
    }

    /// Handle the icon's callback message. `engine` takes the pause.
    pub fn callback(
        &self,
        hwnd: HWND,
        wparam: WPARAM,
        lparam: LPARAM,
        engine: Option<&dyn SystemEventHandler>,
    ) {
        match decode_callback(wparam.0, lparam.0) {
            Some(Callback::Select) => open_dashboard(),
            Some(Callback::ContextMenu { x, y }) => {
                // No second menu while one is open (its loop dispatches
                // messages, including this one).
                if self.menu_open.swap(true, Ordering::SeqCst) {
                    return;
                }
                let paused_until = engine.and_then(|e| e.paused_until());
                let action = show_menu(hwnd, x, y, paused_until);
                self.menu_open.store(false, Ordering::SeqCst);
                match action {
                    Some(Action::Open) => open_dashboard(),
                    Some(Action::Stop) => {
                        tracing::info!("Stop tracking chosen in the tray menu");
                        self.stop.send_replace(true);
                    }
                    // The tooltip follows through `refresh`.
                    Some(Action::Pause(minutes)) => {
                        if let Some(engine) = engine {
                            engine.set_pause(Some(minutes));
                        }
                    }
                    Some(Action::Resume) => {
                        if let Some(engine) = engine {
                            engine.set_pause(None);
                        }
                    }
                    None => {}
                }
            }
            None => {}
        }
    }
}

impl Default for Tray {
    fn default() -> Self {
        Self::new()
    }
}

/// The icon at the small-icon size for the window's DPI. Falls back to the
/// stock application icon (shared: `DestroyIcon` ignores it).
fn load_icon(hwnd: HWND) -> isize {
    // SAFETY: plain Win32 calls; the image bytes are static and the size
    // arguments come from the system.
    unsafe {
        let dpi = GetDpiForWindow(hwnd).max(96);
        let size = GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16);
        if let Some(data) = choose_icon(ICON_FILE, size as u32) {
            match CreateIconFromResourceEx(data, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR) {
                Ok(icon) => return icon.0 as isize,
                Err(e) => tracing::warn!(error = %e, "could not create the tray icon image"),
            }
        }
        LoadIconW(None, IDI_APPLICATION).map_or(0, |icon| icon.0 as isize)
    }
}

fn notify_data(hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
        uCallbackMessage: crate::session_end::WM_TRAY_CALLBACK,
        hIcon: icon,
        ..Default::default()
    };
    for (slot, unit) in data.szTip.iter_mut().zip(tip.encode_utf16()) {
        *slot = unit;
    }
    data
}

fn add_icon(hwnd: HWND, icon: HICON, tip: &str) {
    let mut data = notify_data(hwnd, icon, tip);
    // SAFETY: `data` is fully initialised and outlives the calls.
    unsafe {
        if !Shell_NotifyIconW(NIM_ADD, &data).as_bool() {
            // At sign-in Explorer may not be ready; TaskbarCreated follows.
            tracing::warn!("could not add the tray icon (will retry if Explorer restarts)");
            return;
        }
        data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        if !Shell_NotifyIconW(NIM_SETVERSION, &data).as_bool() {
            tracing::warn!("could not switch the tray icon to version 4");
        }
    }
}

fn delete_icon(hwnd: HWND) {
    let data = notify_data(hwnd, HICON::default(), "");
    // SAFETY: `data` is fully initialised; a missing icon just fails.
    let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &data) };
}

/// Fill the popup menu.
///
/// # Safety
/// `menu` is a menu the caller owns.
unsafe fn build_menu(menu: HMENU, paused_until: Option<UtcMillis>) -> windows::core::Result<()> {
    // SAFETY: plain Win32 calls; the texts outlive them (menus copy text).
    unsafe {
        AppendMenuW(menu, MF_STRING, ID_OPEN as usize, w!("Open 2LogIt"))?;
        AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null())?;
        if let Some(until) = paused_until {
            let text = HSTRING::from(format!("Paused until {}", clock_text(until)));
            AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, &text)?;
            AppendMenuW(menu, MF_STRING, ID_RESUME as usize, w!("Resume tracking"))?;
        } else {
            let pauses = CreatePopupMenu()?;
            let filled = PAUSES
                .iter()
                .try_for_each(|(id, _, text)| AppendMenuW(pauses, MF_STRING, *id as usize, *text))
                .and_then(|()| {
                    let text = w!("Pause tracking");
                    AppendMenuW(menu, MF_POPUP, pauses.0 as usize, text)
                });
            if let Err(e) = filled {
                // Not part of `menu`, which would free it.
                let _ = DestroyMenu(pauses);
                return Err(e);
            }
        }
        AppendMenuW(menu, MF_STRING, ID_STOP as usize, w!("Stop tracking"))
    }
}

/// Run the popup menu (modal) and return the chosen action.
fn show_menu(hwnd: HWND, x: i32, y: i32, paused_until: Option<UtcMillis>) -> Option<Action> {
    // SAFETY: plain Win32 calls on a menu created and destroyed here.
    unsafe {
        let menu = CreatePopupMenu().ok()?;
        if let Err(e) = build_menu(menu, paused_until) {
            tracing::warn!(error = %e, "could not build the tray menu");
            let _ = DestroyMenu(menu);
            return None;
        }
        let _ = SetMenuDefaultItem(menu, ID_OPEN, 0);
        // Required so the menu closes when the user clicks elsewhere.
        let _ = SetForegroundWindow(hwnd);
        let flags = (TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_BOTTOMALIGN).0;
        let command = TrackPopupMenuEx(menu, flags, x, y, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
        menu_command(command.0 as u32)
    }
}

/// Start the dashboard beside the engine; a running one focuses itself.
fn open_dashboard() {
    let path = match std::env::current_exe() {
        Ok(exe) => crate::games::toast::dashboard_beside(&exe),
        Err(e) => {
            tracing::warn!(error = %e, "cannot locate the dashboard: no engine path");
            return;
        }
    };
    spawn_dashboard(&path);
}

fn spawn_dashboard(path: &Path) {
    if !path.is_file() {
        tracing::warn!(path = %path.display(), "no dashboard next to the engine");
        return;
    }
    match std::process::Command::new(path).spawn() {
        // Lets the new process (or the window it focuses) come to the front.
        // SAFETY: plain call with a process id.
        Ok(child) => {
            let _ = unsafe { AllowSetForegroundWindow(child.id()) };
        }
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "could not start the dashboard")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lparam(event: u32, id: u32) -> isize {
        ((id << 16) | event) as isize
    }

    /// An `.ico` with the given `(width byte, bits, data)` entries.
    fn ico(entries: &[(u8, u16, &[u8])]) -> Vec<u8> {
        let mut out = vec![0, 0, 1, 0];
        out.extend((entries.len() as u16).to_le_bytes());
        let mut offset = 6 + 16 * entries.len();
        for (width, bits, data) in entries {
            out.extend([*width, *width, 0, 0, 1, 0]);
            out.extend(bits.to_le_bytes());
            out.extend((data.len() as u32).to_le_bytes());
            out.extend((offset as u32).to_le_bytes());
            offset += data.len();
        }
        for (_, _, data) in entries {
            out.extend(*data);
        }
        out
    }

    #[test]
    fn select_events_open_and_others_are_ignored() {
        assert_eq!(
            decode_callback(0, lparam(NIN_SELECT, 1)),
            Some(Callback::Select)
        );
        assert_eq!(
            decode_callback(0, lparam(NIN_KEYSELECT, 1)),
            Some(Callback::Select)
        );
        assert_eq!(NIN_KEYSELECT, 0x401);
        // Mouse move, button down/up, another icon's id.
        for event in [0x200, 0x201, 0x202, 0x205] {
            assert_eq!(decode_callback(0, lparam(event, 1)), None);
        }
        assert_eq!(decode_callback(0, lparam(NIN_SELECT, 2)), None);
    }

    #[test]
    fn context_menu_carries_signed_anchor_point() {
        let at = |x: i16, y: i16| ((y as u16 as usize) << 16) | x as u16 as usize;
        assert_eq!(
            decode_callback(at(1200, 780), lparam(WM_CONTEXTMENU, 1)),
            Some(Callback::ContextMenu { x: 1200, y: 780 })
        );
        // A monitor left of / above the primary one has negative coordinates.
        assert_eq!(
            decode_callback(at(-1900, -20), lparam(WM_CONTEXTMENU, 1)),
            Some(Callback::ContextMenu { x: -1900, y: -20 })
        );
    }

    #[test]
    fn menu_commands_map_to_actions() {
        assert_eq!(menu_command(ID_OPEN), Some(Action::Open));
        assert_eq!(menu_command(ID_STOP), Some(Action::Stop));
        assert_eq!(menu_command(ID_RESUME), Some(Action::Resume));
        assert_eq!(menu_command(11), Some(Action::Pause(60)));
        // TrackPopupMenuEx returns 0 when the menu is dismissed.
        assert_eq!(menu_command(0), None);
        assert_eq!(menu_command(99), None);
    }

    #[test]
    fn the_tooltip_and_menu_show_a_pause() {
        use windows::Win32::UI::WindowsAndMessaging::GetMenuItemCount;
        assert_eq!(tip(None), "2LogIt: tracking");
        let text = tip(Some(1_700_000_000_000));
        let time = text.strip_prefix("2LogIt: paused until ").unwrap();
        assert_eq!((time.len(), &time[2..3]), (5, ":"));
        // The longest text fits the tooltip and its terminating zero.
        assert!(text.encode_utf16().count() < 128);
        for (paused, items) in [(None, 4), (Some(1_700_000_000_000), 5)] {
            // SAFETY: a menu that is built and freed, never shown.
            unsafe {
                let menu = CreatePopupMenu().unwrap();
                build_menu(menu, paused).unwrap();
                assert_eq!(GetMenuItemCount(Some(menu)), items);
                DestroyMenu(menu).unwrap();
            }
        }
    }

    #[test]
    fn tray_is_not_allowed_with_a_home_override() {
        assert!(allowed(false));
        assert!(!allowed(true));
    }

    #[test]
    fn dashboard_is_found_beside_the_engine() {
        let engine = Path::new(r"C:\Apps\2LogIt\2logit-engine.exe");
        assert_eq!(
            crate::games::toast::dashboard_beside(engine),
            Path::new(r"C:\Apps\2LogIt\2logit-dashboard.exe")
        );
    }

    #[test]
    fn icon_choice_prefers_the_smallest_entry_that_fits() {
        let file = ico(&[
            (16, 32, b"s16"),
            (24, 32, b"s24"),
            (32, 32, b"s32"),
            (0, 32, b"s256"),
        ]);
        assert_eq!(choose_icon(&file, 16), Some(&b"s16"[..]));
        assert_eq!(choose_icon(&file, 20), Some(&b"s24"[..]));
        assert_eq!(choose_icon(&file, 32), Some(&b"s32"[..]));
        // Larger than all but the 256 one.
        assert_eq!(choose_icon(&file, 48), Some(&b"s256"[..]));
        // Nothing fits: the largest.
        let small = ico(&[(16, 32, b"s16"), (24, 32, b"s24")]);
        assert_eq!(choose_icon(&small, 64), Some(&b"s24"[..]));
        // Same size: more colours win.
        let depth = ico(&[(16, 8, b"p8"), (16, 32, b"p32")]);
        assert_eq!(choose_icon(&depth, 16), Some(&b"p32"[..]));
    }

    #[test]
    fn icon_choice_survives_truncated_or_bad_data() {
        let file = ico(&[(16, 32, b"s16"), (32, 32, b"s32")]);
        // The last entry's data is cut off: use what is complete.
        assert_eq!(choose_icon(&file[..file.len() - 1], 32), Some(&b"s16"[..]));
        // Cut inside the directory, header or empty.
        assert_eq!(choose_icon(&file[..10], 16), None);
        assert_eq!(choose_icon(&file[..4], 16), None);
        assert_eq!(choose_icon(&[], 16), None);
        // Not an icon file (type 2 = cursor) and a count beyond the data.
        let mut cursor = file.clone();
        cursor[2] = 2;
        assert_eq!(choose_icon(&cursor, 16), None);
        let mut many = file.clone();
        many[4] = 200;
        assert!(choose_icon(&many, 16).is_some());
    }

    #[test]
    fn the_bundled_icon_has_usable_sizes() {
        for want in [16, 20, 24, 32, 48] {
            let data = choose_icon(ICON_FILE, want).expect("an entry");
            // SAFETY: static bytes; the image is created and freed, never shown.
            unsafe {
                let size = want as i32;
                let icon =
                    CreateIconFromResourceEx(data, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR)
                        .expect("Windows accepts the image");
                DestroyIcon(icon).unwrap();
            }
        }
    }
}
