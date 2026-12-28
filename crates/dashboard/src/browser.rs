//! Sets browsers up for website tracking (Feature 5, ADR 0009): writes the
//! extension and the native messaging manifests to `<data dir>\browser` and
//! registers them for the current user (`HKCU\Software\<browser>\
//! NativeMessagingHosts\app.twologit.browser`). The registration only lets
//! our own extension start the helper; it exists only while website tracking
//! is on. The helper is a copy of the engine executable: browsers keep it
//! running for hours, which would block updates of the installed file.

use std::path::{Path, PathBuf};

use serde::Serialize;
use twologit_ipc::web::{CHROME_EXTENSION_ID, FIREFOX_EXTENSION_ID, NATIVE_HOST};

use crate::autostart::{delete_value, read_string, write_string};

const SCRIPT: &[u8] = include_bytes!("../../../extension/background.js");
const CHROME_MANIFEST: &[u8] = include_bytes!("../../../extension/chrome/manifest.json");
const FIREFOX_MANIFEST: &[u8] = include_bytes!("../../../extension/firefox/manifest.json");
const ICON: &[u8] = include_bytes!("../icons/icon.png");

const HELPER: &str = "2logit-browser.exe";

type Result<T> = std::result::Result<T, String>;

/// Where the user finds the extension.
#[derive(Debug, Clone, Serialize)]
pub struct Info {
    /// Folder to load in Chrome, Edge and other Chromium browsers.
    pub chrome_folder: String,
    /// `manifest.json` to load in Firefox for one session.
    pub firefox_manifest: String,
    /// The same extension as one file, to have it signed by Mozilla.
    pub firefox_zip: String,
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
        let shown = |p: PathBuf| p.to_string_lossy().into_owned();
        Ok(Info {
            chrome_folder: shown(self.dir.join("chrome")),
            firefox_manifest: shown(self.dir.join("firefox").join("manifest.json")),
            firefox_zip: shown(self.dir.join("2logit-firefox.zip")),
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

    /// Bring the helper up to date. A running one cannot be overwritten, but
    /// Windows lets it be renamed; it is deleted once it has ended.
    fn copy_helper(&self) -> std::io::Result<()> {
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
        if helper.exists() && std::fs::remove_file(&helper).is_err() {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            std::fs::rename(&helper, self.dir.join(format!("helper-{unique}.old")))?;
        }
        std::fs::write(&helper, engine)
    }

    fn write_files(&self) -> Result<()> {
        let host = |allowed: &str, id: String| {
            let manifest = serde_json::json!({
                "name": NATIVE_HOST,
                "description": "2LogIt website tracking",
                "path": self.dir.join(HELPER).to_string_lossy(),
                "type": "stdio",
                allowed: [id],
            });
            manifest.to_string().into_bytes()
        };
        let chrome_origin = format!("chrome-extension://{CHROME_EXTENSION_ID}/");
        let firefox: [(&str, &[u8]); 3] = [
            ("manifest.json", FIREFOX_MANIFEST),
            ("background.js", SCRIPT),
            ("icon.png", ICON),
        ];
        let mut files = vec![
            (
                "native-chrome.json".to_owned(),
                host("allowed_origins", chrome_origin),
            ),
            (
                "native-firefox.json".to_owned(),
                host("allowed_extensions", FIREFOX_EXTENSION_ID.into()),
            ),
            (r"chrome\manifest.json".to_owned(), CHROME_MANIFEST.to_vec()),
            (r"chrome\background.js".to_owned(), SCRIPT.to_vec()),
            (r"chrome\icon.png".to_owned(), ICON.to_vec()),
            ("2logit-firefox.zip".to_owned(), zip(&firefox)),
        ];
        for (name, data) in firefox {
            files.push((format!(r"firefox\{name}"), data.to_vec()));
        }
        let failed = |e: std::io::Error| format!("the extension could not be written: {e}");
        for sub in ["chrome", "firefox"] {
            std::fs::create_dir_all(self.dir.join(sub)).map_err(failed)?;
        }
        self.copy_helper().map_err(failed)?;
        for (name, data) in files {
            let path = self.dir.join(name);
            // A browser may be reading it: leave an up-to-date file alone.
            if std::fs::read(&path).is_ok_and(|old| old == data) {
                continue;
            }
            std::fs::write(&path, data).map_err(failed)?;
        }
        Ok(())
    }
}

/// A ZIP archive with uncompressed entries (all Mozilla's signing page needs).
fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for (name, data) in files {
        let offset = out.len() as u32;
        // Version 2.0, no flags, stored, 1980-01-01 00:00, crc, sizes, name.
        let mut common = Vec::new();
        for field in [20u16, 0, 0, 0, 0x21] {
            common.extend(field.to_le_bytes());
        }
        for field in [crc32(data), data.len() as u32, data.len() as u32] {
            common.extend(field.to_le_bytes());
        }
        common.extend((name.len() as u16).to_le_bytes());
        common.extend(0u16.to_le_bytes());

        out.extend(b"PK\x03\x04");
        out.extend(&common);
        out.extend(name.as_bytes());
        out.extend(*data);

        directory.extend(b"PK\x01\x02");
        directory.extend(20u16.to_le_bytes());
        directory.extend(&common);
        // No comment, disk 0, no attributes.
        directory.extend([0u8; 10]);
        directory.extend(offset.to_le_bytes());
        directory.extend(name.as_bytes());
    }
    let start = out.len() as u32;
    let count = files.len() as u16;
    out.extend(&directory);
    out.extend(b"PK\x05\x06\0\0\0\0");
    out.extend(count.to_le_bytes());
    out.extend(count.to_le_bytes());
    out.extend((directory.len() as u32).to_le_bytes());
    out.extend(start.to_le_bytes());
    out.extend(0u16.to_le_bytes());
    out
}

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
        assert!(!setup.info().unwrap().registered);
        std::fs::write(&engine, b"").unwrap();
        setup.enable().unwrap();
        let info = setup.info().unwrap();
        assert!(info.registered);
        assert!(Path::new(&info.firefox_manifest).is_file());
        assert!(
            Path::new(&info.chrome_folder)
                .join("background.js")
                .is_file()
        );

        let read = |name: &str| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(setup.dir.join(name)).unwrap()).unwrap()
        };
        let chrome = read("native-chrome.json");
        let helper = setup.dir.join(HELPER);
        assert_eq!(chrome["path"], helper.to_string_lossy().as_ref());
        assert_eq!(
            chrome["allowed_origins"],
            serde_json::json!([format!("chrome-extension://{CHROME_EXTENSION_ID}/")])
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
        // The old one goes away at the next start.
        setup.copy_helper().unwrap();
        assert_eq!(std::fs::read_dir(&setup.dir).unwrap().count(), 1);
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

    #[test]
    fn zip_checksum() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert!(zip(&[("a", b"b")]).starts_with(b"PK\x03\x04"));
    }
}
