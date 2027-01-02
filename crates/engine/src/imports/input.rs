//! Opening the file the user picked, strictly (ADR 0007): a regular local
//! file, `.zip`, `.json`, `.csv`, `.xml` or `.gz`, within the size caps. The path is used only
//! here, in memory; it is never stored or logged, and error messages never
//! contain it.

use std::fs::File;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE,
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_FLAG_SEQUENTIAL_SCAN, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ, FILE_NAME_NORMALIZED,
    FILE_REMOTE_PROTOCOL_INFO, FILE_SHARE_READ, FILE_TYPE_DISK, FileAttributeTagInfo,
    FileRemoteProtocolInfo, GetDriveTypeW, GetFileInformationByHandle,
    GetFileInformationByHandleEx, GetFileType, GetFinalPathNameByHandleW, OPEN_EXISTING,
};
use windows::core::PCWSTR;

/// Size caps of the picked file.
#[derive(Debug, Clone, Copy)]
pub struct FileLimits {
    /// A `.zip`. No limit by default: only its directory and the selected
    /// history entries are read (which have their own caps, `zip::Limits`),
    /// and a Google Takeout part with the user's videos can be 50 GB.
    pub max_zip: u64,
    /// Any other file.
    pub max_json: u64,
}

impl Default for FileLimits {
    fn default() -> Self {
        Self {
            max_zip: u64::MAX,
            max_json: 1 << 30,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ext {
    Zip,
    Json,
    /// Letterboxd and the lists; each reader refuses the kinds it does not
    /// know.
    Csv,
    /// MyAnimeList, as it is or packed.
    Xml,
    Gz,
}

/// The opened file.
pub struct Opened {
    pub file: File,
    pub len: u64,
    pub ext: Ext,
    /// Lowercase file name (in memory only: used to recognise the format).
    pub name_lower: String,
}

/// `IO_REPARSE_TAG_CLOUD*` (OneDrive and other cloud placeholders).
fn is_cloud_tag(tag: u32) -> bool {
    tag & 0xFFFF_0FFF == 0x9000_001A
}

/// Reparse tags whose file is ordinary data stored differently (an
/// allow-list): cloud placeholders, WOF / CompactOS compression
/// (`IO_REPARSE_TAG_WOF`) and Data Deduplication (`IO_REPARSE_TAG_DEDUP`).
/// Everything else (symbolic links, junctions, mount points, app
/// execution aliases, ...) is refused.
fn is_data_tag(tag: u32) -> bool {
    is_cloud_tag(tag) || tag == 0x8000_0017 || tag == 0x8000_0013
}

/// (volume serial, file index): the file's identity.
fn identity(file: &File) -> Result<(u32, u64), String> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: valid handle and a writable struct.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|_| "the file could not be inspected".to_owned())?;
    Ok((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

/// Whether the open file lives on a network share (also through a link or
/// mount point in the middle of a local-looking path).
fn is_remote(file: &File) -> bool {
    let handle = HANDLE(file.as_raw_handle());
    let mut info = FILE_REMOTE_PROTOCOL_INFO::default();
    // SAFETY: valid handle; a writable struct of the size passed. Succeeds
    // only for files opened over a network redirector.
    let remote = unsafe {
        GetFileInformationByHandleEx(
            handle,
            FileRemoteProtocolInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_REMOTE_PROTOCOL_INFO>() as u32,
        )
    }
    .is_ok();
    if remote {
        return true;
    }
    let mut buf = vec![0u16; 1024];
    // SAFETY: valid handle and buffer.
    let n = unsafe { GetFinalPathNameByHandleW(handle, &mut buf, FILE_NAME_NORMALIZED) } as usize;
    if n == 0 || n > buf.len() {
        // Unknown final path: refuse rather than guess.
        return true;
    }
    let path = String::from_utf16_lossy(&buf[..n]).to_ascii_uppercase();
    path.starts_with(r"\\?\UNC\") || path.starts_with(r"\\") && !path.starts_with(r"\\?\")
}

fn open_raw(wide: &[u16], flags: FILE_FLAGS_AND_ATTRIBUTES) -> Result<File, String> {
    // SAFETY: `wide` is NUL-terminated and outlives the call.
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0,
            // No FILE_SHARE_WRITE: a file another program is writing is
            // refused ("in use") instead of being read while it changes.
            FILE_SHARE_READ,
            None,
            OPEN_EXISTING,
            flags | FILE_FLAG_SEQUENTIAL_SCAN,
            None,
        )
    }
    .map_err(|_| "the file could not be opened (missing, in use or not accessible)".to_owned())?;
    // SAFETY: a valid handle we own; `File` closes it.
    Ok(unsafe { File::from_raw_handle(handle.0) })
}

/// (attributes, reparse tag) of an open file.
fn attribute_tag(file: &File) -> Result<(u32, u32), String> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: valid handle; `info` is a writable FILE_ATTRIBUTE_TAG_INFO of
    // the size passed.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    }
    .map_err(|_| "the file could not be inspected".to_owned())?;
    Ok((info.FileAttributes, info.ReparseTag))
}

fn is_disk_file(file: &File) -> bool {
    // SAFETY: valid handle.
    unsafe { GetFileType(HANDLE(file.as_raw_handle())) == FILE_TYPE_DISK }
}

/// Check the path's shape (before touching the file system).
pub fn check_path(path: &str) -> Result<(Ext, String), String> {
    let b = path.as_bytes();
    if path.is_empty() || path.len() > 1024 || path.contains('\0') {
        return Err("the path is empty or too long".into());
    }
    if path.starts_with("\\\\") || path.starts_with("//") {
        return Err(
            "network paths and device paths are not accepted; copy the file to a local folder"
                .into(),
        );
    }
    let drive =
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    if !drive {
        return Err("choose a file on a local drive (a full path like C:\\...)".into());
    }
    if path[2..].contains(':') {
        return Err("alternate data streams are not accepted".into());
    }
    let name = path
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let ext = if name.ends_with(".zip") {
        Ext::Zip
    } else if name.ends_with(".json") {
        Ext::Json
    } else if name.ends_with(".csv") {
        Ext::Csv
    } else if name.ends_with(".xml") {
        Ext::Xml
    } else if name.ends_with(".gz") {
        Ext::Gz
    } else if name.ends_with(".html") || name.ends_with(".htm") {
        return Err(
            "this is the HTML version of the history; in Google Takeout choose the JSON format \
             for the YouTube history and export again"
                .into(),
        );
    } else {
        return Err("choose a .zip or .json file".into());
    };
    Ok((ext, name))
}

/// Open the picked file (see the module docs).
pub fn open(path: &str, limits: &FileLimits) -> Result<Opened, String> {
    let (ext, name_lower) = check_path(path)?;
    let root: Vec<u16> = path[..3].encode_utf16().chain([0]).collect();
    // SAFETY: NUL-terminated root path.
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) };
    // 2 removable, 3 fixed, 5 optical, 6 RAM disk; 4 = network, 0/1 = none.
    if !matches!(drive_type, 2 | 3 | 5 | 6) {
        return Err(
            "the file is not on a local drive; copy it to a local folder (e.g. Downloads) first"
                .into(),
        );
    }
    let wide: Vec<u16> = std::ffi::OsStr::new(path)
        .encode_wide()
        .chain([0])
        .collect();
    let mut file = open_raw(&wide, FILE_FLAG_OPEN_REPARSE_POINT).map_err(|e| {
        if std::path::Path::new(path).is_dir() {
            "this is a folder; choose the .zip or .json file inside it".to_owned()
        } else {
            e
        }
    })?;
    let (attrs, tag) = attribute_tag(&file)?;
    if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        return Err("this is a folder; choose the .zip or .json file inside it".into());
    }
    if attrs & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        if !is_data_tag(tag) {
            return Err(
                "links, junctions and other redirected files are not followed; choose the file \
                 itself"
                    .into(),
            );
        }
        // A cloud placeholder whose content is not on this PC would be
        // downloaded on the first read (possibly longer than the request
        // may take): refused with advice instead.
        let not_local = FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0
            | FILE_ATTRIBUTE_RECALL_ON_OPEN.0
            | FILE_ATTRIBUTE_OFFLINE.0;
        if is_cloud_tag(tag) && attrs & not_local != 0 {
            return Err(
                "the file is in the cloud and not downloaded yet; open it once or choose \
                 \"Always keep on this device\", then import it"
                    .into(),
            );
        }
        // Its data is read through a normal open; it must still be the
        // same file (nothing swapped in between).
        let before = identity(&file)?;
        drop(file);
        file = open_raw(&wide, FILE_FLAGS_AND_ATTRIBUTES(0))?;
        if identity(&file)? != before {
            return Err("the file changed while it was opened".into());
        }
        let (attrs, _) = attribute_tag(&file)?;
        if attrs & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
            return Err("this is a folder; choose the .zip or .json file inside it".into());
        }
    }
    if !is_disk_file(&file) {
        return Err("this is not a regular file".into());
    }
    if is_remote(&file) {
        return Err(
            "the file is on a network share; copy it to a local folder (e.g. Downloads) first"
                .into(),
        );
    }
    let len = file
        .metadata()
        .map_err(|_| "the file could not be inspected".to_owned())?
        .len();
    let max = match ext {
        Ext::Zip => limits.max_zip,
        Ext::Json | Ext::Csv | Ext::Xml | Ext::Gz => limits.max_json,
    };
    if len > max {
        return Err(format!(
            "the file is larger than {} MiB; a listening or watch history is much smaller",
            max >> 20
        ));
    }
    if len == 0 {
        return Err("the file is empty".into());
    }
    Ok(Opened {
        file,
        len,
        ext,
        name_lower,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_checked_strictly() {
        for bad in [
            "",
            r"\\server\share\x.zip",
            r"\\?\C:\x.zip",
            r"\\.\PhysicalDrive0",
            "//server/x.zip",
            r"relative\x.zip",
            "x.zip",
            r"C:x.zip",
            r"C:\x.json:stream",
            r"C:\x.exe",
            r"C:\x.zip.txt",
            r"C:\x",
        ] {
            assert!(check_path(bad).is_err(), "{bad}");
        }
        let err = check_path(r"C:\t\watch-history.html").unwrap_err();
        assert!(err.contains("JSON format"), "{err}");
        assert_eq!(
            check_path(r"C:\Users\x\Downloads\My_Spotify_Data.ZIP").unwrap(),
            (Ext::Zip, "my_spotify_data.zip".into())
        );
        assert_eq!(check_path("D:/a/b.json").unwrap().0, Ext::Json);
        assert!(check_path(&format!(r"C:\{}.json", "a".repeat(1100))).is_err());
    }

    #[test]
    fn files_are_opened_strictly() {
        let dir = tempfile::tempdir().unwrap();
        let limits = FileLimits {
            max_zip: 100,
            max_json: 10,
        };
        let ok = dir.path().join("a.json");
        std::fs::write(&ok, b"[1]").unwrap();
        let opened = open(ok.to_str().unwrap(), &limits).unwrap();
        assert_eq!((opened.len, opened.ext), (3, Ext::Json));
        let big = dir.path().join("b.json");
        std::fs::write(&big, [b' '; 11]).unwrap();
        assert!(open(big.to_str().unwrap(), &limits).is_err());
        let empty = dir.path().join("c.json");
        std::fs::write(&empty, b"").unwrap();
        assert!(open(empty.to_str().unwrap(), &limits).is_err());
        let folder = dir.path().join("d.zip");
        std::fs::create_dir(&folder).unwrap();
        let err = open(folder.to_str().unwrap(), &limits).err().unwrap();
        assert!(err.contains("folder"), "{err}");
        let missing = dir.path().join("missing.zip");
        let err = open(missing.to_str().unwrap(), &limits).err().unwrap();
        assert!(!err.contains("missing.zip"), "no path in messages: {err}");
        // A device name is not a regular file.
        assert!(open(r"C:\NUL.json", &limits).is_err());
        assert!(open(r"C:\CON.json", &limits).is_err());
        // Reparse tags: only data tags are opened.
        assert!(is_data_tag(0x9000_001A) && is_data_tag(0x9000_101A));
        assert!(is_data_tag(0x8000_0017) && is_data_tag(0x8000_0013));
        assert!(!is_data_tag(0xA000_000C), "symbolic link");
        assert!(!is_data_tag(0xA000_0003), "mount point / junction");
        assert!(!is_data_tag(0x8000_001B), "app execution alias");
        // A local file is not remote; a file being written elsewhere is
        // refused (no write sharing).
        let f = File::open(&ok).unwrap();
        assert!(!is_remote(&f));
        drop(f);
        drop(opened);
        let writer = std::fs::OpenOptions::new().write(true).open(&ok).unwrap();
        let err = open(ok.to_str().unwrap(), &limits).err().unwrap();
        assert!(err.contains("in use"), "{err}");
        drop(writer);
        // A symbolic link (needs developer mode or admin; skipped otherwise).
        let link = dir.path().join("link.json");
        if std::os::windows::fs::symlink_file(&ok, &link).is_ok() {
            let err = open(link.to_str().unwrap(), &limits).err().unwrap();
            assert!(err.contains("links"), "{err}");
        }
    }
}
