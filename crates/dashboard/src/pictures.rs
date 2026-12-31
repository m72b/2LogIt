//! Covers, banners and program icons kept on this PC (`<data dir>\pictures`),
//! so the dashboard shows them at once and asks online only for new ones.
//! File names are hashes; the files hold nothing but the picture. Losing the
//! folder costs nothing: every failure here means "not saved".

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use sha2::{Digest, Sha256};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_FOLDER_BYTES: u64 = 300 * 1024 * 1024;
/// A picture this old is still shown, and looked up again behind it.
const OLD: Duration = Duration::from_secs(60 * 86_400);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Online,
    Icon,
}

impl Kind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Online => "o-",
            Self::Icon => "i-",
        }
    }
}

pub struct Saved {
    /// Data URI.
    pub data: String,
    pub old: bool,
}

/// The folder, once the engine has made the data folder. Tests use it only
/// under a `TWOLOGIT_HOME` of their own, never the real one.
fn folder() -> Option<PathBuf> {
    if cfg!(test) && std::env::var_os("TWOLOGIT_HOME").is_none_or(|home| home.is_empty()) {
        return None;
    }
    let paths = twologit_ipc::AppPaths::resolve().ok()?;
    paths
        .data_dir()
        .is_dir()
        .then(|| paths.data_dir().join("pictures"))
}

/// The type of a picture by its first bytes; other files are refused.
pub fn data_uri(bytes: &[u8]) -> Option<String> {
    let mime = if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        return None;
    };
    Some(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

fn file(folder: &Path, kind: Kind, key: &[&str]) -> PathBuf {
    let mut hash = Sha256::new();
    for part in key {
        hash.update((part.len() as u64).to_le_bytes());
        hash.update(part.as_bytes());
    }
    let hex: String = hash
        .finalize()
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    folder.join(format!("{}{hex}", kind.prefix()))
}

fn load_from(folder: &Path, kind: Kind, key: &[&str]) -> Option<Saved> {
    let path = file(folder, kind, key);
    let meta = fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let old = meta
        .modified()
        .ok()
        .and_then(|time| SystemTime::now().duration_since(time).ok())
        .is_some_and(|age| age > OLD);
    let data = data_uri(&fs::read(&path).ok()?)?;
    Some(Saved { data, old })
}

fn save_to(folder: &Path, kind: Kind, key: &[&str], data: &str) -> Option<()> {
    static WRITING: Mutex<()> = Mutex::new(());
    let (_, encoded) = data.split_once(";base64,")?;
    let bytes = STANDARD.decode(encoded).ok()?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return None;
    }
    let _one = WRITING.lock().ok()?;
    fs::create_dir_all(folder).ok()?;
    let path = file(folder, kind, key);
    // Written aside first: a crash never leaves half a picture under its name.
    let aside = path.with_extension("new");
    fs::write(&aside, bytes).ok()?;
    fs::rename(&aside, &path).ok()
}

/// Remove the pictures fetched longest ago until the folder fits.
fn prune(folder: &Path, max_bytes: u64) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            meta.is_file()
                .then(|| Some((meta.modified().ok()?, meta.len(), entry.path())))?
        })
        .collect();
    let mut total: u64 = files.iter().map(|(_, bytes, _)| bytes).sum();
    files.sort();
    for (_, bytes, path) in files {
        if total <= max_bytes {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total -= bytes;
        }
    }
}

fn forget_online_in(folder: &Path) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(Kind::Online.prefix()))
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Counts how often the online pictures were forgotten, so that a lookup
/// that was still running then does not save its picture afterwards.
static FORGOTTEN: AtomicU64 = AtomicU64::new(0);

pub fn forgotten() -> u64 {
    FORGOTTEN.load(Ordering::SeqCst)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .ok()
        .flatten()
}

fn owned(key: &[&str]) -> Vec<String> {
    key.iter().map(|part| (*part).to_owned()).collect()
}

pub async fn load(kind: Kind, key: &[&str]) -> Option<Saved> {
    let key = owned(key);
    blocking(move || {
        let key: Vec<&str> = key.iter().map(String::as_str).collect();
        load_from(&folder()?, kind, &key)
    })
    .await
}

/// Keep a picture; `since` is [`forgotten`] from before it was looked up.
pub async fn save(kind: Kind, key: &[&str], data: &str, since: u64) {
    static SAVED: AtomicU64 = AtomicU64::new(0);
    let (key, data) = (owned(key), data.to_owned());
    blocking(move || {
        let folder = folder()?;
        if kind == Kind::Online && forgotten() != since {
            return None;
        }
        let key: Vec<&str> = key.iter().map(String::as_str).collect();
        save_to(&folder, kind, &key, &data)?;
        if SAVED.fetch_add(1, Ordering::Relaxed) % 50 == 0 {
            prune(&folder, MAX_FOLDER_BYTES);
        }
        Some(())
    })
    .await;
}

/// Online covers were turned off: remove what came from the internet.
pub async fn forget_online() {
    FORGOTTEN.fetch_add(1, Ordering::SeqCst);
    blocking(|| {
        forget_online_in(&folder()?);
        Some(())
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest";

    struct Temp(PathBuf);
    impl Temp {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("2logit-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            Self(dir)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_saved_picture_comes_back_and_only_for_its_own_name() {
        let dir = Temp::new("pictures-back");
        let data = data_uri(PNG).unwrap();
        save_to(&dir.0, Kind::Online, &["movie", "Dune (2021)"], &data).unwrap();
        let saved = load_from(&dir.0, Kind::Online, &["movie", "Dune (2021)"]).unwrap();
        assert_eq!((saved.data, saved.old), (data, false));
        for key in [
            ["movie", "Dune (1984)"],
            ["show", "Dune (2021)"],
            ["movieD", "une (2021)"],
        ] {
            assert!(load_from(&dir.0, Kind::Online, &key).is_none());
        }
        assert!(load_from(&dir.0, Kind::Icon, &["movie", "Dune (2021)"]).is_none());
        let name = fs::read_dir(&dir.0).unwrap().next().unwrap().unwrap();
        assert!(!name.file_name().to_string_lossy().contains("Dune"));
    }

    #[test]
    fn other_files_are_refused_and_old_pictures_are_marked() {
        let dir = Temp::new("pictures-old");
        let data = data_uri(PNG).unwrap();
        save_to(&dir.0, Kind::Icon, &["a.exe"], &data).unwrap();
        let path = file(&dir.0, Kind::Icon, &["a.exe"]);
        let set = |days: u64| {
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(days * 86_400))
                .unwrap();
        };
        set(61);
        assert!(load_from(&dir.0, Kind::Icon, &["a.exe"]).unwrap().old);
        fs::write(&path, b"<svg onload=alert(1)>").unwrap();
        assert!(load_from(&dir.0, Kind::Icon, &["a.exe"]).is_none());
    }

    #[test]
    fn the_oldest_go_first_and_forgetting_keeps_program_icons() {
        let dir = Temp::new("pictures-prune");
        let data = data_uri(PNG).unwrap();
        for (i, name) in ["first", "second", "third"].into_iter().enumerate() {
            save_to(&dir.0, Kind::Online, &[name], &data).unwrap();
            fs::File::options()
                .write(true)
                .open(file(&dir.0, Kind::Online, &[name]))
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(100 - i as u64 * 10))
                .unwrap();
        }
        prune(&dir.0, PNG.len() as u64 * 2);
        let there = |name: &str| load_from(&dir.0, Kind::Online, &[name]).is_some();
        assert!(!there("first") && there("second") && there("third"));
        save_to(&dir.0, Kind::Icon, &["a.exe"], &data).unwrap();
        forget_online_in(&dir.0);
        assert!(!there("second") && !there("third"));
        assert!(load_from(&dir.0, Kind::Icon, &["a.exe"]).is_some());
    }
}
