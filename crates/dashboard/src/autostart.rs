//! Start-at-sign-in for the engine, via the per-user `Run` registry key.
//!
//! * `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `2LogIt`
//!   (REG_SZ) = `"<abs path>\2logit-engine.exe" --autostart`. No admin rights.
//! * `HKCU\...\Explorer\StartupApproved\Run`, value `2LogIt` (12 bytes, written
//!   by Task Manager's Startup tab / Settings > Apps > Startup). The first
//!   byte decides: `02`/`06` enabled, `03`/`07` disabled by the user (this is
//!   observed Windows behaviour, not documented). The rest is a FILETIME of
//!   the moment the entry was disabled. We never override a disabled entry on
//!   our own: only an explicit "on" in our dashboard re-enables it, by writing
//!   `02` plus 11 zero bytes (what Windows writes itself for "Enabled").
//! * `HKCU\Software\2LogIt`, value `AutostartInitialized` (DWORD 1): set once
//!   the default "on" was applied, so that a later "off" by the user sticks.
//!   (A future installer will do the enabling instead of the first launch.)
//!
//! All key paths come from [`Keys`], so tests run against a throwaway key and
//! never touch the real `Run` key.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::Serialize;
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_BINARY, REG_DWORD, REG_EXPAND_SZ,
    REG_OPEN_CREATE_OPTIONS, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::core::{HSTRING, PCWSTR};

/// Registry value name used in the Run and StartupApproved keys.
pub const VALUE_NAME: &str = "2LogIt";
/// Flag the engine is started with at sign-in.
pub const AUTOSTART_FLAG: &str = "--autostart";
/// DWORD under the app key: the first-launch default has been applied.
pub const MARKER_NAME: &str = "AutostartInitialized";
/// File name of the engine, looked up next to the dashboard.
pub const ENGINE_EXE_NAME: &str = "2logit-engine.exe";

/// Registry key paths (relative to HKCU) that the logic works on.
#[derive(Clone, Debug)]
pub struct Keys {
    run: String,
    approved: String,
    app: String,
}

impl Keys {
    /// The real keys. Only the dashboard itself uses these.
    pub fn production() -> Self {
        Self {
            run: r"Software\Microsoft\Windows\CurrentVersion\Run".into(),
            approved: r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
                .into(),
            app: r"Software\2LogIt".into(),
        }
    }

    /// Keys below `base` (e.g. `Software\2LogIt-test-123`), for tests.
    #[cfg(test)]
    pub fn under(base: &str) -> Self {
        Self {
            run: format!(r"{base}\Run"),
            approved: format!(r"{base}\StartupApproved"),
            app: format!(r"{base}\App"),
        }
    }
}

/// An error with a human-readable message (registry or path problems).
#[derive(Debug)]
pub struct AutostartError(pub String);

impl fmt::Display for AutostartError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AutostartError {}

pub type Result<T> = std::result::Result<T, AutostartError>;

fn win_err(what: &str, code: WIN32_ERROR) -> AutostartError {
    let os = std::io::Error::from_raw_os_error(code.0 as i32);
    AutostartError(format!("{what}: {os}"))
}

/// Where we stand, as shown to the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Registered and not blocked.
    On,
    /// No Run value.
    Off,
    /// Registered, but switched off in Task Manager / Windows settings.
    DisabledByWindows,
    /// Registered with a command that is not the current engine's.
    Stale,
}

/// Snapshot for the page.
#[derive(Clone, Debug, Serialize)]
pub struct Info {
    pub state: State,
    /// The command line currently stored in the Run value, if any.
    pub stored_command: Option<String>,
    /// The command line we would store.
    pub expected_command: String,
    /// Whether the engine exe exists where we expect it.
    pub engine_found: bool,
    pub engine_path: String,
}

/// The engine exe next to the dashboard exe.
pub fn engine_path_next_to(dashboard_exe: &Path) -> PathBuf {
    let dir = dashboard_exe.parent().unwrap_or(Path::new(""));
    dir.join(ENGINE_EXE_NAME)
}

/// `"<path>" --autostart`. Windows file names cannot contain `"`, so plain
/// quoting is sufficient and the path stays one argument even with spaces.
pub fn command_line(engine: &Path) -> Result<String> {
    let mut path = engine.to_string_lossy().into_owned();
    // `\\?\` prefixes (from canonicalize) are not wanted in a Run value.
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        path = rest.to_owned();
    }
    if path.contains('"') || path.contains('\0') {
        return Err(AutostartError(
            "the engine path contains characters that cannot be quoted".into(),
        ));
    }
    if !Path::new(&path).is_absolute() {
        return Err(AutostartError(format!(
            "the engine path is not absolute: {path}"
        )));
    }
    Ok(format!("\"{path}\" {AUTOSTART_FLAG}"))
}

/// Autostart logic bound to a set of keys and an engine path.
pub struct Autostart {
    keys: Keys,
    engine: PathBuf,
}

impl Autostart {
    pub fn new(keys: Keys, engine: PathBuf) -> Self {
        Self { keys, engine }
    }

    fn engine_found(&self) -> bool {
        self.engine.is_file()
    }

    pub fn info(&self) -> Result<Info> {
        let expected = command_line(&self.engine)?;
        let stored = read_string(&self.keys.run, VALUE_NAME)?;
        let state = match &stored {
            None => State::Off,
            Some(s) if !s.eq_ignore_ascii_case(&expected) => State::Stale,
            Some(_) if self.disabled_by_windows()? => State::DisabledByWindows,
            Some(_) => State::On,
        };
        Ok(Info {
            state,
            stored_command: stored,
            expected_command: expected,
            engine_found: self.engine_found(),
            engine_path: self.engine.to_string_lossy().into_owned(),
        })
    }

    /// True if Windows (Task Manager, Settings) switched the entry off.
    pub fn disabled_by_windows(&self) -> Result<bool> {
        Ok(read_binary(&self.keys.approved, VALUE_NAME)?
            .and_then(|b| b.first().copied())
            .is_some_and(approved_byte_is_disabled))
    }

    /// Write the Run value. If `reapprove` is set and Windows has the entry
    /// disabled, set it back to enabled (explicit user action only).
    fn register(&self, reapprove: bool) -> Result<()> {
        if !self.engine_found() {
            return Err(AutostartError(format!(
                "{ENGINE_EXE_NAME} was not found next to the dashboard ({})",
                self.engine.display()
            )));
        }
        let cmd = command_line(&self.engine)?;
        write_string(&self.keys.run, VALUE_NAME, &cmd)?;
        if reapprove && self.disabled_by_windows()? {
            write_binary(&self.keys.approved, VALUE_NAME, &APPROVED_ENABLED)?;
        }
        Ok(())
    }

    /// The user turned the switch on or off. Also records that the default has
    /// been decided, so the first-launch default never overrides it later.
    pub fn set_enabled(&self, enabled: bool) -> Result<()> {
        if enabled {
            self.register(true)?;
        } else {
            delete_value(&self.keys.run, VALUE_NAME)?;
        }
        self.set_marker()
    }

    /// Rewrite a stale Run value with the current engine path. Does not touch
    /// a Windows "disabled" flag.
    pub fn fix_path(&self) -> Result<()> {
        self.register(false)
    }

    pub fn marker_set(&self) -> Result<bool> {
        Ok(read_dword(&self.keys.app, MARKER_NAME)?.is_some())
    }

    fn set_marker(&self) -> Result<()> {
        write_dword(&self.keys.app, MARKER_NAME, 1)
    }

    /// First dashboard launch: if no marker exists, turn autostart on (without
    /// overriding a Windows "disabled" flag) and set the marker. Returns true
    /// if it did so. When the engine exe is missing nothing is done and the
    /// marker stays unset, so a later launch can try again.
    pub fn ensure_default(&self) -> Result<bool> {
        if self.marker_set()? || !self.engine_found() {
            return Ok(false);
        }
        self.register(false)?;
        self.set_marker()?;
        Ok(true)
    }
}

/// What Windows writes for an enabled startup entry: `02` + 11 zero bytes.
const APPROVED_ENABLED: [u8; 12] = [0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// `03` and `07` mean "disabled by the user"; `02`/`06` (and anything unknown)
/// count as enabled.
fn approved_byte_is_disabled(first: u8) -> bool {
    matches!(first, 0x03 | 0x07)
}

// ---- registry plumbing (HKCU only) ----

struct KeyGuard(HKEY);

impl Drop for KeyGuard {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by us and is closed exactly once.
        unsafe {
            let _ = RegCloseKey(self.0);
        }
    }
}

fn open_read(path: &str) -> Result<Option<KeyGuard>> {
    let mut key = HKEY::default();
    // SAFETY: valid NUL-terminated string and out pointer.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            KEY_READ,
            &mut key,
        )
    };
    match rc {
        ERROR_SUCCESS => Ok(Some(KeyGuard(key))),
        ERROR_FILE_NOT_FOUND => Ok(None),
        e => Err(win_err(&format!("cannot open HKCU\\{path}"), e)),
    }
}

fn open_write(path: &str) -> Result<KeyGuard> {
    let mut key = HKEY::default();
    // SAFETY: valid NUL-terminated strings and out pointer.
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            PCWSTR::null(),
            REG_OPEN_CREATE_OPTIONS(0),
            KEY_READ | KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(KeyGuard(key))
    } else {
        Err(win_err(
            &format!("cannot open HKCU\\{path} for writing"),
            rc,
        ))
    }
}

/// Raw value bytes and type, or `None` if the key or value does not exist.
fn read_raw(path: &str, name: &str) -> Result<Option<(REG_VALUE_TYPE, Vec<u8>)>> {
    let Some(key) = open_read(path)? else {
        return Ok(None);
    };
    let name = HSTRING::from(name);
    let mut buf = vec![0u8; 512];
    loop {
        let mut len = buf.len() as u32;
        let mut ty = REG_VALUE_TYPE(0);
        // SAFETY: `buf` is `len` bytes long; out pointers are valid.
        let rc = unsafe {
            RegQueryValueExW(
                key.0,
                &name,
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr()),
                Some(&mut len),
            )
        };
        match rc {
            ERROR_SUCCESS => {
                buf.truncate(len as usize);
                return Ok(Some((ty, buf)));
            }
            ERROR_FILE_NOT_FOUND => return Ok(None),
            ERROR_MORE_DATA if buf.len() < (1 << 20) => {
                buf.resize((len as usize).max(buf.len() * 2), 0)
            }
            e => return Err(win_err(&format!("cannot read HKCU\\{path}"), e)),
        }
    }
}

pub(crate) fn read_string(path: &str, name: &str) -> Result<Option<String>> {
    Ok(match read_raw(path, name)? {
        Some((ty, bytes)) if ty == REG_SZ || ty == REG_EXPAND_SZ => {
            let wide: Vec<u16> = bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .take_while(|&c| c != 0)
                .collect();
            Some(String::from_utf16_lossy(&wide))
        }
        // A value of an unexpected type is not ours: treat it as a stale entry.
        Some(_) => Some(String::new()),
        None => None,
    })
}

fn read_binary(path: &str, name: &str) -> Result<Option<Vec<u8>>> {
    Ok(match read_raw(path, name)? {
        Some((ty, bytes)) if ty == REG_BINARY => Some(bytes),
        _ => None,
    })
}

pub(crate) fn read_dword(path: &str, name: &str) -> Result<Option<u32>> {
    Ok(match read_raw(path, name)? {
        Some((ty, bytes)) if ty == REG_DWORD && bytes.len() >= 4 => {
            Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
        }
        _ => None,
    })
}

fn write_raw(path: &str, name: &str, ty: REG_VALUE_TYPE, data: &[u8]) -> Result<()> {
    let key = open_write(path)?;
    // SAFETY: valid key and data slice.
    let rc = unsafe { RegSetValueExW(key.0, &HSTRING::from(name), None, ty, Some(data)) };
    if rc == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(win_err(&format!("cannot write HKCU\\{path}"), rc))
    }
}

pub(crate) fn write_string(path: &str, name: &str, value: &str) -> Result<()> {
    let bytes: Vec<u8> = value
        .encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(u16::to_le_bytes)
        .collect();
    write_raw(path, name, REG_SZ, &bytes)
}

fn write_binary(path: &str, name: &str, data: &[u8]) -> Result<()> {
    write_raw(path, name, REG_BINARY, data)
}

pub(crate) fn write_dword(path: &str, name: &str, value: u32) -> Result<()> {
    write_raw(path, name, REG_DWORD, &value.to_le_bytes())
}

/// Delete a value; a missing key or value is fine.
pub(crate) fn delete_value(path: &str, name: &str) -> Result<()> {
    let Some(key) = open_write_existing(path)? else {
        return Ok(());
    };
    // SAFETY: valid key and string.
    let rc = unsafe { RegDeleteValueW(key.0, &HSTRING::from(name)) };
    match rc {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        e => Err(win_err(&format!("cannot delete HKCU\\{path}"), e)),
    }
}

fn open_write_existing(path: &str) -> Result<Option<KeyGuard>> {
    let mut key = HKEY::default();
    // SAFETY: valid NUL-terminated string and out pointer.
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            &HSTRING::from(path),
            None,
            KEY_WRITE,
            &mut key,
        )
    };
    match rc {
        ERROR_SUCCESS => Ok(Some(KeyGuard(key))),
        ERROR_FILE_NOT_FOUND => Ok(None),
        e => Err(win_err(&format!("cannot open HKCU\\{path}"), e)),
    }
}

/// Delete a whole key tree under HKCU (test cleanup). Missing is fine.
#[cfg(test)]
pub(crate) fn delete_tree(path: &str) {
    use windows::Win32::System::Registry::RegDeleteTreeW;
    // SAFETY: valid string.
    let _ = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(path)) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A throwaway key tree under HKCU, removed on drop. Never the real Run key.
    struct TestRoot {
        base: String,
        keys: Keys,
    }

    impl TestRoot {
        fn new() -> Self {
            static N: AtomicU32 = AtomicU32::new(0);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let base = format!(
                r"Software\2LogIt-test-{}-{nanos}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            );
            let keys = Keys::under(&base);
            assert!(!keys.run.contains("CurrentVersion"));
            Self { base, keys }
        }

        fn autostart(&self, engine: &Path) -> Autostart {
            Autostart::new(self.keys.clone(), engine.to_path_buf())
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            delete_tree(&self.base);
        }
    }

    /// A real file standing in for the engine exe.
    fn fake_engine(dir: &Path) -> PathBuf {
        let p = dir.join(ENGINE_EXE_NAME);
        std::fs::write(&p, b"MZ").unwrap();
        p
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "2logit-autostart-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn command_line_quotes_paths_with_spaces() {
        let cmd =
            command_line(Path::new(r"C:\Program Files\2LogIt App\2logit-engine.exe")).unwrap();
        assert_eq!(
            cmd,
            r#""C:\Program Files\2LogIt App\2logit-engine.exe" --autostart"#
        );
    }

    #[test]
    fn command_line_rejects_relative_and_quoted_paths() {
        assert!(command_line(Path::new("2logit-engine.exe")).is_err());
        assert!(command_line(Path::new("C:\\a\"b\\e.exe")).is_err());
    }

    #[test]
    fn command_line_strips_verbatim_prefix() {
        let cmd = command_line(Path::new(r"\\?\C:\x y\2logit-engine.exe")).unwrap();
        assert_eq!(cmd, r#""C:\x y\2logit-engine.exe" --autostart"#);
    }

    #[test]
    fn engine_path_is_next_to_dashboard() {
        assert_eq!(
            engine_path_next_to(Path::new(r"C:\App Dir\2logit-dashboard.exe")),
            PathBuf::from(r"C:\App Dir\2logit-engine.exe")
        );
    }

    #[test]
    fn approved_byte_semantics() {
        assert!(!approved_byte_is_disabled(0x02));
        assert!(!approved_byte_is_disabled(0x06));
        assert!(approved_byte_is_disabled(0x03));
        assert!(approved_byte_is_disabled(0x07));
    }

    #[test]
    fn set_get_remove() {
        let root = TestRoot::new();
        let dir = temp_dir("sgr");
        let engine = fake_engine(&dir);
        let a = root.autostart(&engine);

        let info = a.info().unwrap();
        assert_eq!(info.state, State::Off);
        assert!(info.engine_found);
        assert_eq!(info.stored_command, None);

        a.set_enabled(true).unwrap();
        let info = a.info().unwrap();
        assert_eq!(info.state, State::On);
        assert_eq!(
            info.stored_command.as_deref(),
            Some(info.expected_command.as_str())
        );
        assert!(info.expected_command.ends_with(" --autostart"));
        assert!(info.expected_command.starts_with('"'));

        a.set_enabled(false).unwrap();
        assert_eq!(a.info().unwrap().state, State::Off);
        // Removing again is not an error.
        a.set_enabled(false).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn enabling_without_engine_fails_and_writes_nothing() {
        let root = TestRoot::new();
        let dir = temp_dir("noeng");
        let a = root.autostart(&dir.join(ENGINE_EXE_NAME));
        assert!(!a.info().unwrap().engine_found);
        assert!(a.set_enabled(true).is_err());
        assert_eq!(a.info().unwrap().state, State::Off);
        assert!(!a.marker_set().unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn first_run_enables_once_and_off_sticks() {
        let root = TestRoot::new();
        let dir = temp_dir("first");
        let engine = fake_engine(&dir);
        let a = root.autostart(&engine);

        assert!(!a.marker_set().unwrap());
        assert!(a.ensure_default().unwrap(), "first launch enables");
        assert!(a.marker_set().unwrap());
        assert_eq!(a.info().unwrap().state, State::On);

        // The user turns it off; later launches must leave it off.
        a.set_enabled(false).unwrap();
        assert!(!a.ensure_default().unwrap());
        assert_eq!(a.info().unwrap().state, State::Off);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn first_run_without_engine_leaves_marker_unset() {
        let root = TestRoot::new();
        let dir = temp_dir("firstnoeng");
        let a = root.autostart(&dir.join(ENGINE_EXE_NAME));
        assert!(!a.ensure_default().unwrap());
        assert!(!a.marker_set().unwrap());
        assert_eq!(a.info().unwrap().state, State::Off);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn stale_path_is_detected_and_fixed() {
        let root = TestRoot::new();
        let old_dir = temp_dir("old");
        let new_dir = temp_dir("new dir");
        let old = root.autostart(&fake_engine(&old_dir));
        old.set_enabled(true).unwrap();

        let new_engine = fake_engine(&new_dir);
        let new = root.autostart(&new_engine);
        let info = new.info().unwrap();
        assert_eq!(info.state, State::Stale);
        assert!(
            info.stored_command
                .as_deref()
                .unwrap()
                .contains(&*old_dir.to_string_lossy())
        );

        new.fix_path().unwrap();
        let info = new.info().unwrap();
        assert_eq!(info.state, State::On);
        assert!(
            info.stored_command
                .as_deref()
                .unwrap()
                .contains(&*new_dir.to_string_lossy())
        );
        let _ = std::fs::remove_dir_all(old_dir);
        let _ = std::fs::remove_dir_all(new_dir);
    }

    #[test]
    fn path_case_differences_are_not_stale() {
        let root = TestRoot::new();
        let dir = temp_dir("case");
        let engine = fake_engine(&dir);
        let a = root.autostart(&engine);
        let upper = command_line(&engine).unwrap().to_uppercase();
        write_string(&root.keys.run, VALUE_NAME, &upper).unwrap();
        assert_eq!(a.info().unwrap().state, State::On);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn disabled_in_task_manager_is_reported_and_not_overridden() {
        let root = TestRoot::new();
        let dir = temp_dir("tm");
        let engine = fake_engine(&dir);
        let a = root.autostart(&engine);
        a.set_enabled(true).unwrap();

        // Task Manager's "Disabled": 03 + FILETIME.
        let mut disabled = [0u8; 12];
        disabled[0] = 0x03;
        disabled[4] = 0x99;
        write_binary(&root.keys.approved, VALUE_NAME, &disabled).unwrap();
        assert!(a.disabled_by_windows().unwrap());
        assert_eq!(a.info().unwrap().state, State::DisabledByWindows);

        // Neither the first-launch default nor a path fix re-enables it.
        a.fix_path().unwrap();
        assert_eq!(a.info().unwrap().state, State::DisabledByWindows);
        let marker_dir = root.autostart(&engine);
        assert!(!marker_dir.ensure_default().unwrap());
        assert_eq!(
            read_binary(&root.keys.approved, VALUE_NAME)
                .unwrap()
                .unwrap(),
            disabled
        );

        // An explicit "on" in the dashboard does.
        a.set_enabled(true).unwrap();
        assert_eq!(
            read_binary(&root.keys.approved, VALUE_NAME)
                .unwrap()
                .unwrap(),
            APPROVED_ENABLED
        );
        assert_eq!(a.info().unwrap().state, State::On);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn enabled_flag_in_startup_approved_is_on() {
        let root = TestRoot::new();
        let dir = temp_dir("approved");
        let engine = fake_engine(&dir);
        let a = root.autostart(&engine);
        a.set_enabled(true).unwrap();
        write_binary(&root.keys.approved, VALUE_NAME, &APPROVED_ENABLED).unwrap();
        assert_eq!(a.info().unwrap().state, State::On);
        write_binary(&root.keys.approved, VALUE_NAME, &[0x06, 0, 0, 0]).unwrap();
        assert_eq!(a.info().unwrap().state, State::On);
        write_binary(&root.keys.approved, VALUE_NAME, &[0x07, 0, 0, 0]).unwrap();
        assert_eq!(a.info().unwrap().state, State::DisabledByWindows);
        let _ = std::fs::remove_dir_all(dir);
    }
}
