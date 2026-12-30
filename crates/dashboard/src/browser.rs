//! Sets browsers up for website tracking (Feature 5, ADR 0009): writes the
//! extension and the native messaging manifests to `<data dir>\browser` and
//! registers them for the current user (`HKCU\Software\<browser>\
//! NativeMessagingHosts\app.twologit.browser`). The registration only lets
//! our own extension start the helper; it exists only while website tracking
//! is on. The helper is a copy of the engine executable: browsers keep it
//! running for hours, which would block updates of the installed file.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use twologit_ipc::web::{
    CHROME_EXTENSION_IDS, CHROME_STORE_EXTENSION_ID, FIREFOX_EXTENSION_ID, NATIVE_HOST,
};

use crate::autostart::{delete_value, read_string, write_string};

const SCRIPT: &[u8] = include_bytes!("../../../extension/background.js");
const CHROME_MANIFEST: &[u8] = include_bytes!("../../../extension/chrome/manifest.json");
/// The Firefox extension as signed by Mozilla: Firefox installs nothing else
/// for good. Any change of the extension needs a newly signed file.
const FIREFOX_XPI: &[u8] = include_bytes!("../../../extension/firefox/2logit-firefox.xpi");
const ICON: &[u8] = include_bytes!("../../../extension/icon.png");

const HELPER: &str = "2logit-browser.exe";
const XPI_NAME: &str = "2logit-firefox.xpi";

type Result<T> = std::result::Result<T, String>;

/// Browsers that install the extension from the Chrome Web Store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreBrowser {
    Chrome,
    Edge,
    Brave,
}

impl StoreBrowser {
    const ALL: [Self; 3] = [Self::Chrome, Self::Edge, Self::Brave];

    fn program(self) -> (&'static str, &'static str) {
        match self {
            Self::Chrome => ("Chrome", "chrome.exe"),
            Self::Edge => ("Edge", "msedge.exe"),
            Self::Brave => ("Brave", "brave.exe"),
        }
    }
}

/// What the settings page shows.
#[derive(Debug, Clone, Serialize)]
pub struct Info {
    /// Installed browsers that can use the Chrome Web Store.
    pub store_browsers: Vec<StoreBrowser>,
    /// The browsers know the helper of this installation.
    pub registered: bool,
}

pub struct BrowserSetup {
    dir: PathBuf,
    engine: PathBuf,
    /// Parent of `Google\Chrome\NativeMessagingHosts` etc. under HKCU.
    root: String,
}

impl BrowserSetup {
    pub fn new(data_dir: &Path, engine: PathBuf) -> Self {
        Self {
            dir: data_dir.join("browser"),
            engine,
            root: "Software".into(),
        }
    }

    /// (registry key, host manifest file) per browser.
    fn hosts(&self) -> [(String, PathBuf); 4] {
        let key = |browser: &str| {
            format!(
                r"{}\{browser}\NativeMessagingHosts\{NATIVE_HOST}",
                self.root
            )
        };
        let chrome = self.dir.join("native-chrome.json");
        [
            (key(r"Google\Chrome"), chrome.clone()),
            (key(r"Microsoft\Edge"), chrome.clone()),
            (key(r"BraveSoftware\Brave-Browser"), chrome),
            (key("Mozilla"), self.dir.join("native-firefox.json")),
        ]
    }

    pub fn info(&self) -> Result<Info> {
        let mut registered = true;
        for (key, file) in self.hosts() {
            let stored = read_string(&key, "").map_err(|e| e.to_string())?;
            registered &= stored.is_some_and(|s| s == file.to_string_lossy());
        }
        Ok(Info {
            store_browsers: StoreBrowser::ALL
                .into_iter()
                .filter(|browser| installed(browser.program().1).is_some())
                .collect(),
            registered,
        })
    }

    /// Write the files, then register them.
    pub fn enable(&self) -> Result<()> {
        if !self.engine.is_file() {
            return Err("2logit-engine.exe was not found next to the dashboard".into());
        }
        self.write_files()?;
        for (key, file) in self.hosts() {
            write_string(&key, "", &file.to_string_lossy()).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Remove the registration (only if it is ours). The files stay, so an
    /// extension that is still loaded keeps its folder.
    pub fn disable(&self) -> Result<()> {
        for (key, file) in self.hosts() {
            let stored = read_string(&key, "").map_err(|e| e.to_string())?;
            if stored.is_some_and(|s| s == file.to_string_lossy()) {
                delete_value(&key, "").map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    /// After an update: bring the files of a set-up installation up to date.
    pub fn refresh(&self) -> Result<()> {
        if self.info()?.registered && self.engine.is_file() {
            self.write_files()?;
        }
        Ok(())
    }

    /// Open the signed extension in Firefox, which asks the user to add it.
    pub fn add_to_firefox(&self) -> Result<()> {
        if !self.info()?.registered {
            return Err("turn on “Record the sites I use” first".into());
        }
        self.write_files()?;
        start(
            "Firefox",
            "firefox.exe",
            self.dir.join(XPI_NAME).as_os_str(),
        )
    }

    /// Open the extension's page of the Chrome Web Store in `browser`.
    pub fn open_store(&self, browser: StoreBrowser) -> Result<()> {
        if !self.info()?.registered {
            return Err("turn on “Record the sites I use” first".into());
        }
        self.write_files()?;
        let (name, exe) = browser.program();
        start(name, exe, store_url().as_ref())
    }

    /// Bring the helper up to date. Windows (a virus scanner, a program that
    /// is just starting) can hold a file for a moment: try again for a second.
    fn copy_helper(&self) -> std::io::Result<()> {
        for _ in 0..10 {
            match self.try_copy_helper() {
                Err(e) if is_in_use(&e) => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                done => return done,
            }
        }
        self.try_copy_helper()
    }

    /// A running one cannot be overwritten, but Windows lets it be renamed; it
    /// is deleted once it has ended. The new one is written beside it first,
    /// so that a browser finds a whole helper at any time.
    fn try_copy_helper(&self) -> std::io::Result<()> {
        for entry in std::fs::read_dir(&self.dir)?.flatten() {
            if entry.path().extension().is_some_and(|e| e == "old") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let engine = std::fs::read(&self.engine)?;
        let helper = self.dir.join(HELPER);
        if std::fs::read(&helper).is_ok_and(|old| old == engine) {
            return Ok(());
        }
        let new = self.dir.join("helper.new");
        std::fs::write(&new, engine)?;
        if std::fs::rename(&new, &helper).is_err() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            std::fs::rename(&helper, self.dir.join(format!("helper-{unique}.old")))?;
            std::fs::rename(&new, &helper)?;
        }
        Ok(())
    }

    fn write_files(&self) -> Result<()> {
        let host = |allowed: &str, ids: Vec<String>| {
            let manifest = serde_json::json!({
                "name": NATIVE_HOST,
                "description": "2LogIt website tracking",
                "path": self.dir.join(HELPER).to_string_lossy(),
                "type": "stdio",
                allowed: ids,
            });
            manifest.to_string().into_bytes()
        };
        let chrome_origins = CHROME_EXTENSION_IDS.map(|id| format!("chrome-extension://{id}/"));
        let files = [
            (
                "native-chrome.json".to_owned(),
                host("allowed_origins", chrome_origins.to_vec()),
            ),
            (
                "native-firefox.json".to_owned(),
                host("allowed_extensions", vec![FIREFOX_EXTENSION_ID.into()]),
            ),
            (r"chrome\manifest.json".to_owned(), CHROME_MANIFEST.to_vec()),
            (r"chrome\background.js".to_owned(), SCRIPT.to_vec()),
            (r"chrome\icon.png".to_owned(), ICON.to_vec()),
            (XPI_NAME.to_owned(), FIREFOX_XPI.to_vec()),
        ];
        let failed = |e: std::io::Error| format!("the extension could not be written: {e}");
        std::fs::create_dir_all(self.dir.join("chrome")).map_err(failed)?;
        self.copy_helper().map_err(failed)?;
        for (name, data) in files {
            let path = self.dir.join(name);
            // A browser may be reading it: leave an up-to-date file alone.
            if std::fs::read(&path).is_ok_and(|old| old == data) {
                continue;
            }
            // Replaced in one step: nobody reads half a file.
            let new = path.with_extension("new");
            std::fs::write(&new, data).map_err(failed)?;
            std::fs::rename(&new, &path).map_err(failed)?;
        }
        Ok(())
    }
}

fn store_url() -> String {
    format!("https://chromewebstore.google.com/detail/{CHROME_STORE_EXTENSION_ID}")
}

/// Start an installed browser with one argument, by its full path and without
/// a shell that would search for it.
fn start(name: &str, exe: &str, argument: &std::ffi::OsStr) -> Result<()> {
    let program = installed(exe).ok_or_else(|| format!("{name} was not found on this PC"))?;
    let mut command = std::process::Command::new(&program);
    if let Some(folder) = program.parent() {
        command.current_dir(folder);
    }
    command
        .arg(argument)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|_| format!("{name} could not be started"))
}

/// Where a browser's installer registered it, for this user or for everyone.
fn installed(exe: &str) -> Option<PathBuf> {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
        .into_iter()
        .filter_map(|root| app_path(root, exe))
        .find(|exe| exe.is_absolute() && exe.is_file())
}

fn app_path(root: windows::Win32::System::Registry::HKEY, exe: &str) -> Option<PathBuf> {
    use windows::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};
    use windows::core::{HSTRING, PCWSTR};
    let key = HSTRING::from(format!(
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}"
    ));
    let mut text = [0u16; 1024];
    let mut bytes = size_of_val(&text) as u32;
    // SAFETY: NUL-terminated names; the buffer is valid for `bytes` bytes.
    let result = unsafe {
        RegGetValueW(
            root,
            &key,
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            Some(text.as_mut_ptr().cast()),
            Some(&mut bytes),
        )
    };
    if result.is_err() {
        return None;
    }
    let end = text.iter().position(|c| *c == 0)?;
    let path = String::from_utf16(&text[..end]).ok()?;
    Some(PathBuf::from(path.trim_matches('"')))
}

/// Access denied, sharing violation or lock violation.
fn is_in_use(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(test)]
fn crc32(data: &[u8]) -> u32 {
    !data.iter().fold(!0u32, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |c, _| {
            (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autostart::delete_tree;

    const FIREFOX_MANIFEST: &[u8] = include_bytes!("../../../extension/firefox/manifest.json");

    struct Cleanup(String, PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            delete_tree(&self.0);
            let _ = std::fs::remove_dir_all(&self.1);
        }
    }

    #[test]
    fn set_up_and_removed_again() {
        let tag = format!("2LogIt-test-browser-{}", std::process::id());
        let dir = std::env::temp_dir().join(&tag);
        std::fs::create_dir_all(&dir).unwrap();
        let engine = dir.join("2logit-engine.exe");
        let setup = BrowserSetup {
            root: format!(r"Software\{tag}"),
            ..BrowserSetup::new(&dir, engine.clone())
        };
        let _cleanup = Cleanup(setup.root.clone(), dir.clone());

        assert!(setup.enable().is_err(), "no engine, nothing registered");
        assert!(setup.add_to_firefox().is_err(), "not turned on");
        assert!(setup.open_store(StoreBrowser::Chrome).is_err());
        assert!(!setup.info().unwrap().registered);
        std::fs::write(&engine, b"").unwrap();
        setup.enable().unwrap();
        let info = setup.info().unwrap();
        assert!(info.registered);
        assert_eq!(
            std::fs::read(setup.dir.join(XPI_NAME)).unwrap(),
            FIREFOX_XPI
        );
        // Still written: a copy loaded from this folder keeps working.
        assert!(setup.dir.join("chrome").join("background.js").is_file());
        assert_eq!(
            store_url(),
            "https://chromewebstore.google.com/detail/cgbpjfgepggnbalcbbniahmjpkadolma"
        );
        assert!(installed("no-such-browser-2logit.exe").is_none());

        let read = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(setup.dir.join(name)).unwrap()).unwrap()
        };
        let chrome = read("native-chrome.json");
        let helper = setup.dir.join(HELPER);
        assert_eq!(chrome["path"], helper.to_string_lossy().as_ref());
        assert_eq!(
            chrome["allowed_origins"],
            serde_json::json!(CHROME_EXTENSION_IDS.map(|id| format!("chrome-extension://{id}/")))
        );
        let firefox = read("native-firefox.json");
        assert_eq!(
            firefox["allowed_extensions"],
            serde_json::json!([FIREFOX_EXTENSION_ID])
        );

        setup.disable().unwrap();
        assert!(!setup.info().unwrap().registered);
        // Somebody else's registration is left alone.
        let (key, _) = &setup.hosts()[2];
        write_string(key, "", r"C:\other.json").unwrap();
        setup.disable().unwrap();
        assert_eq!(
            read_string(key, "").unwrap().as_deref(),
            Some(r"C:\other.json")
        );
    }

    /// Not a test: the program that is "running" in the next one.
    #[test]
    #[ignore = "helper process"]
    fn sleeper() {
        std::thread::sleep(std::time::Duration::from_secs(20));
    }

    #[test]
    fn a_running_helper_does_not_block_an_update() {
        let dir = std::env::temp_dir().join(format!("2LogIt-test-helper-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("browser")).unwrap();
        let engine = dir.join("engine.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &engine).unwrap();
        let setup = BrowserSetup::new(&dir, engine.clone());
        let helper = setup.dir.join(HELPER);
        setup.copy_helper().unwrap();
        let mut running = std::process::Command::new(&helper)
            .args(["browser::tests::sleeper", "--exact", "--ignored"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        assert!(std::fs::write(&helper, b"x").is_err(), "it is running");

        std::fs::write(&engine, b"new").unwrap();
        let updated = setup.copy_helper();
        let _ = running.kill();
        let _ = running.wait();
        updated.unwrap();
        assert_eq!(std::fs::read(&helper).unwrap(), b"new");
        // The old one goes away at a next start, once nothing holds it.
        let files = || std::fs::read_dir(&setup.dir).unwrap().count();
        for _ in 0..100 {
            setup.copy_helper().unwrap();
            if files() == 1 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(files(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_briefly_locked_file_is_tried_again() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("2LogIt-test-locked-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("browser")).unwrap();
        let engine = dir.join("engine.exe");
        std::fs::write(&engine, b"new").unwrap();
        let setup = BrowserSetup::new(&dir, engine);
        let helper = setup.dir.join(HELPER);
        std::fs::write(&helper, b"old").unwrap();
        // Nobody else may read, write, rename or delete it meanwhile.
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&helper)
            .unwrap();
        assert!(is_in_use(&setup.try_copy_helper().unwrap_err()));
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            drop(held);
        });
        setup.copy_helper().unwrap();
        release.join().unwrap();
        assert_eq!(std::fs::read(&helper).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The extension asks for nothing beyond what it needs, and its ids are
    /// the ones the engine and the registration expect.
    #[test]
    fn extension_manifests() {
        for (text, key) in [(CHROME_MANIFEST, "key"), (FIREFOX_MANIFEST, "background")] {
            let m: serde_json::Value = serde_json::from_slice(text).unwrap();
            assert_eq!(
                m["permissions"],
                serde_json::json!(["tabs", "nativeMessaging"])
            );
            assert_eq!(m["incognito"], "not_allowed");
            // The icon has the size the manifest gives (PNG header).
            assert_eq!(m["icons"], serde_json::json!({"128": "icon.png"}));
            assert_eq!(ICON[16..24], [0, 0, 0, 128, 0, 0, 0, 128]);
            assert!(!m[key].is_null());
            assert!(m["host_permissions"].is_null() && m["content_scripts"].is_null());
        }
        let m: serde_json::Value = serde_json::from_slice(FIREFOX_MANIFEST).unwrap();
        assert_eq!(
            m["browser_specific_settings"]["gecko"]["id"],
            FIREFOX_EXTENSION_ID
        );
        let script = std::str::from_utf8(SCRIPT).unwrap();
        assert!(script.contains(&format!("\"{NATIVE_HOST}\"")));
        assert!(!script.contains("fetch(") && !script.contains(".title"));
    }

    /// The signed file holds the script and icon of this version: after a
    /// change it has to be signed again.
    #[test]
    fn the_signed_extension_is_up_to_date() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        // Checksum of an entry in the archive's directory.
        let stored = |name: &str| {
            let at = FIREFOX_XPI
                .windows(4)
                .enumerate()
                .filter(|(_, w)| w == b"PK\x01\x02")
                .map(|(i, _)| &FIREFOX_XPI[i..])
                .find(|e| e[46..].starts_with(name.as_bytes()))
                .unwrap_or_else(|| panic!("no {name}"));
            u32::from_le_bytes(at[16..20].try_into().unwrap())
        };
        // Git may have checked the script out with Windows line ends.
        let script = std::str::from_utf8(SCRIPT).unwrap().replace("\r\n", "\n");
        assert_eq!(stored("background.js"), crc32(script.as_bytes()));
        assert_eq!(stored("icon.png"), crc32(ICON));
        stored("META-INF/mozilla.rsa");
    }
}
