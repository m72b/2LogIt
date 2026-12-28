//! "New game detected" toast notifications.
//!
//! WinRT `ToastNotificationManager` with the AppUserModelID [`AUMID`]
//! registered per user under `HKCU\Software\Classes\AppUserModelId\2LogIt`
//! (`DisplayName` = "2LogIt"), which is what an unpackaged app needs for
//! toasts. Clicking the toast launches the `2logit:` URI ([`URI_SCHEME`]),
//! registered per user under `HKCU\Software\Classes\2logit` with
//! `shell\open\command` = `"<engine dir>\2logit-dashboard.exe" "%1"`, so it
//! opens the dashboard (the dashboard receives `2logit:games` as its first
//! argument). Without a dashboard next to the engine the toast has no launch
//! target. Both keys are written on the first toast of an engine run (no
//! admin rights) and are the only registry changes of this module.
//!
//! Rate limit: one toast per candidate and at most [`MAX_PER_HOUR`] per
//! hour; the dashboard lists every candidate anyway. Everything runs on one
//! thread (`2logit-notify`), started on the first toast and blocked in
//! `recv()` afterwards; failures (and panics) are logged and never affect
//! tracking. Once loaded, the WinRT libraries stay mapped (about +9 MB
//! working set after the first toast).

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use windows::Data::Xml::Dom::XmlDocument;
use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegSetValueExW,
};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::{HSTRING, PCWSTR};

/// AppUserModelID of 2LogIt's toasts.
pub const AUMID: &str = "2LogIt";
/// URI scheme that opens the dashboard.
pub const URI_SCHEME: &str = "2logit";
/// Launch target of the "new game" toast.
pub const GAMES_URI: &str = "2logit:games";
pub const MAX_PER_HOUR: usize = 3;
const DASHBOARD_EXE: &str = "2logit-dashboard.exe";

/// Where the dashboard sits for an engine at `engine_exe` (not checked).
pub fn dashboard_beside(engine_exe: &Path) -> PathBuf {
    engine_exe.with_file_name(DASHBOARD_EXE)
}

struct Limits {
    shown: HashSet<i64>,
    recent: VecDeque<Instant>,
}

struct Inner {
    tx: Mutex<Option<Sender<String>>>,
    limits: Mutex<Limits>,
    dashboard: Option<PathBuf>,
}

/// Cheap, cloneable handle; every call is non-blocking.
#[derive(Clone)]
pub struct Notifier {
    inner: Arc<Inner>,
}

impl Notifier {
    /// `dashboard`: the dashboard executable the toast opens, if any.
    pub fn new(dashboard: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Inner {
                tx: Mutex::new(None),
                limits: Mutex::new(Limits {
                    shown: HashSet::new(),
                    recent: VecDeque::new(),
                }),
                dashboard,
            }),
        }
    }

    /// The dashboard next to the running engine, if it exists.
    pub fn dashboard_next_to_engine() -> Option<PathBuf> {
        Some(dashboard_beside(&std::env::current_exe().ok()?)).filter(|p| p.is_file())
    }

    /// Whether a toast for `candidate_id` may be shown now (and count it).
    fn allow(&self, candidate_id: i64, now: Instant) -> bool {
        let mut limits = self
            .inner
            .limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while limits
            .recent
            .front()
            .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(3600))
        {
            limits.recent.pop_front();
        }
        if limits.shown.contains(&candidate_id) || limits.recent.len() >= MAX_PER_HOUR {
            return false;
        }
        limits.shown.insert(candidate_id);
        limits.recent.push_back(now);
        true
    }

    /// Show "New game detected: <exe name> — open 2LogIt to confirm" (rate
    /// limited). `exe_name` is a file name, never a path.
    pub fn new_candidate(&self, candidate_id: i64, exe_name: &str) {
        if !self.allow(candidate_id, Instant::now()) {
            tracing::debug!(candidate_id, "game toast skipped (rate limit)");
            return;
        }
        let xml = toast_xml(exe_name, self.inner.dashboard.is_some());
        let mut tx = self.inner.tx.lock().unwrap_or_else(PoisonError::into_inner);
        if tx.is_none() {
            let (sender, rx) = mpsc::channel::<String>();
            let dashboard = self.inner.dashboard.clone();
            let spawned = std::thread::Builder::new()
                .name("2logit-notify".into())
                .spawn(move || {
                    // SAFETY: initialises WinRT for this thread only.
                    let initialised = unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.is_ok();
                    let mut registered = false;
                    for xml in rx {
                        let shown = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if !registered {
                                registered = true;
                                if let Err(e) = register(dashboard.as_deref()) {
                                    tracing::warn!(error = %e, "could not register 2LogIt for notifications");
                                }
                            }
                            show(&xml)
                        }));
                        match shown {
                            Ok(Ok(())) => tracing::info!("showed a 'new game detected' notification"),
                            Ok(Err(e)) => tracing::warn!(error = %e, "could not show a notification"),
                            Err(_) => tracing::error!("showing a notification panicked"),
                        }
                    }
                    if initialised {
                        // SAFETY: paired with the successful RoInitialize.
                        unsafe { RoUninitialize() };
                    }
                });
            match spawned {
                Ok(_) => *tx = Some(sender),
                Err(e) => {
                    tracing::warn!(error = %e, "could not start the notification thread");
                    return;
                }
            }
        }
        if let Some(sender) = tx.as_ref() {
            if sender.send(xml).is_err() {
                *tx = None;
            }
        }
    }
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// The toast's XML. With `launch`, clicking it opens [`GAMES_URI`].
pub fn toast_xml(exe_name: &str, launch: bool) -> String {
    let name: String = exe_name
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .chars()
        .take(100)
        .collect();
    let text = xml_escape(&format!(
        "New game detected: {name} \u{2014} open 2LogIt to confirm"
    ));
    let launch_attrs = if launch {
        format!(" launch=\"{GAMES_URI}\" activationType=\"protocol\"")
    } else {
        String::new()
    };
    format!(
        "<toast{launch_attrs}><visual><binding template=\"ToastGeneric\">\
         <text>{text}</text></binding></visual></toast>"
    )
}

fn show(xml: &str) -> windows::core::Result<()> {
    let doc = XmlDocument::new()?;
    doc.LoadXml(&HSTRING::from(xml))?;
    let toast = ToastNotification::CreateToastNotification(&doc)?;
    let notifier = ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?;
    notifier.Show(&toast)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Create `HKCU\<subkey>` and set string values (`None` name = default).
fn set_values(subkey: &str, values: &[(Option<&str>, &str)]) -> windows::core::Result<()> {
    let key_name = wide(subkey);
    let mut key = HKEY::default();
    // SAFETY: valid NUL-terminated names; the key is closed below.
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_name.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(status.to_hresult().into());
    }
    let mut result = Ok(());
    for (name, value) in values {
        let name_w = name.map(wide);
        let data: Vec<u8> = wide(value).iter().flat_map(|u| u.to_le_bytes()).collect();
        // SAFETY: open key, NUL-terminated REG_SZ data.
        let status = unsafe {
            RegSetValueExW(
                key,
                name_w
                    .as_ref()
                    .map_or(PCWSTR::null(), |n| PCWSTR(n.as_ptr())),
                None,
                REG_SZ,
                Some(&data),
            )
        };
        if status != ERROR_SUCCESS {
            result = Err(status.to_hresult().into());
            break;
        }
    }
    // SAFETY: the key opened above.
    unsafe {
        let _ = RegCloseKey(key);
    }
    result
}

/// Per-user registration: the toast identity and the `2logit:` URI.
fn register(dashboard: Option<&Path>) -> windows::core::Result<()> {
    set_values(
        &format!(r"Software\Classes\AppUserModelId\{AUMID}"),
        &[(Some("DisplayName"), "2LogIt")],
    )?;
    if let Some(dashboard) = dashboard {
        let command = format!("\"{}\" \"%1\"", dashboard.display());
        set_values(
            &format!(r"Software\Classes\{URI_SCHEME}"),
            &[(None, "URL:2LogIt"), (Some("URL Protocol"), "")],
        )?;
        set_values(
            &format!(r"Software\Classes\{URI_SCHEME}\shell\open\command"),
            &[(None, command.as_str())],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_is_escaped_and_names_only_the_file() {
        let xml = toast_xml(r"C:\Games\A&B <x>.exe", true);
        assert!(
            xml.contains(
                "New game detected: A&amp;B &lt;x&gt;.exe \u{2014} open 2LogIt to confirm"
            ),
            "{xml}"
        );
        assert!(!xml.contains("Games"), "{xml}");
        assert!(xml.contains("launch=\"2logit:games\" activationType=\"protocol\""));
        assert!(!toast_xml("x.exe", false).contains("launch"));
    }

    #[test]
    fn rate_limited_per_candidate_and_hour() {
        let n = Notifier::new(None);
        let t = Instant::now();
        assert!(n.allow(1, t));
        assert!(!n.allow(1, t), "once per candidate");
        assert!(n.allow(2, t));
        assert!(n.allow(3, t));
        assert!(!n.allow(4, t), "at most 3 per hour");
        assert!(n.allow(4, t + Duration::from_secs(3601)));
    }
}
