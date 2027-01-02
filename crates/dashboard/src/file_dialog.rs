//! The Windows file dialogs: opening history files (Feature 8a) and
//! exports of other sites, and saving files.
//!
//! A Rust command instead of Tauri's dialog plugin: no extra plugin, no
//! JavaScript file-system API or permission, and the picked path never
//! reaches the page (it goes from the dialog to the engine). The dialog is
//! the Common Item Dialog (`IFileOpenDialog`) on its own STA thread, owned by
//! the dashboard window (modal), filtered to the file types read, file-system
//! files only, and told not to add the file to Windows' recent items.

use std::sync::atomic::{AtomicBool, Ordering};

use base64::{Engine, engine::general_purpose::STANDARD};
use twologit_ipc::model::{ImportHint, ListSource, SecretString};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_ALLOWMULTISELECT, FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
    FOS_NOCHANGEDIR, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST, FileOpenDialog, FileSaveDialog,
    IFileOpenDialog, IFileSaveDialog, SIGDN_FILESYSPATH,
};
use windows::core::{HSTRING, PCWSTR};

/// More files than this are never one export.
const MAX_FILES: u32 = 500;

/// The words and file types of an open dialog.
#[derive(Clone, Copy)]
struct Pick {
    title: &'static str,
    name: &'static str,
    pattern: &'static str,
    several: bool,
}

/// For YouTube several files can be chosen: Google splits a large Takeout
/// export into parts.
pub async fn pick_history_files(
    window: &tauri::WebviewWindow,
    kind: ImportHint,
) -> Result<Vec<SecretString>, String> {
    let (name, title) = match kind {
        ImportHint::Spotify => (
            "Spotify data (*.zip; *.json)",
            "Choose your Spotify data (ZIP or JSON)",
        ),
        ImportHint::Youtube => (
            "Google Takeout (*.zip; *.json)",
            "Choose your YouTube watch history (all ZIP parts, or watch-history.json)",
        ),
        ImportHint::Auto => (
            "History files (*.zip; *.json)",
            "Choose a Spotify or YouTube history file",
        ),
    };
    let pick = Pick {
        title,
        name,
        pattern: "*.zip;*.json",
        several: kind == ImportHint::Youtube,
    };
    pick_files(window, pick).await
}

pub async fn pick_letterboxd_file(
    window: &tauri::WebviewWindow,
) -> Result<Option<SecretString>, String> {
    let pick = Pick {
        title: "Choose your Letterboxd export",
        name: "Letterboxd export (*.zip; *.csv)",
        pattern: "*.zip;*.csv",
        several: false,
    };
    Ok(pick_files(window, pick).await?.pop())
}

pub async fn pick_list_file(
    window: &tauri::WebviewWindow,
    source: ListSource,
) -> Result<Option<SecretString>, String> {
    let (title, name, pattern) = match source {
        ListSource::Imdb => ("Choose your IMDb list", "IMDb list (*.csv)", "*.csv"),
        ListSource::Tvtime => (
            "Choose your TV Time data",
            "TV Time data (*.zip; *.csv)",
            "*.zip;*.csv",
        ),
        ListSource::Myanimelist => (
            "Choose your MyAnimeList export",
            "MyAnimeList export (*.gz; *.xml)",
            "*.gz;*.xml",
        ),
        ListSource::Goodreads => (
            "Choose your Goodreads library",
            "Goodreads library (*.csv)",
            "*.csv",
        ),
    };
    let pick = Pick {
        title,
        name,
        pattern,
        several: false,
    };
    Ok(pick_files(window, pick).await?.pop())
}

/// Show the dialog; empty if the user cancelled.
async fn pick_files(
    window: &tauri::WebviewWindow,
    kind: Pick,
) -> Result<Vec<SecretString>, String> {
    /// Only one of them at a time (a second click while it is open).
    static OPEN: AtomicBool = AtomicBool::new(false);
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            OPEN.store(false, Ordering::SeqCst);
        }
    }
    if OPEN.swap(true, Ordering::SeqCst) {
        return Err("the file dialog is already open".into());
    }
    let _reset = Reset;
    let owner = window.hwnd().ok().map(|h| h.0 as isize);
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("2logit-file-dialog".into())
        .spawn(move || {
            let _ = tx.send(show(owner, kind));
        })
        .map_err(|_| "could not open the file dialog".to_owned())?;
    rx.await
        .map_err(|_| "the file dialog closed unexpectedly".to_owned())?
}

fn show(owner: Option<isize>, kind: Pick) -> Result<Vec<SecretString>, String> {
    // SAFETY: COM is initialised for this thread only and uninitialised
    // before it ends; every interface is released before that (scope).
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .map_err(|_| "could not open the file dialog".to_owned())?;
        let result = show_in_com(owner, kind);
        CoUninitialize();
        result
    }
}

#[tauri::command]
pub async fn save_calendar_png(
    window: tauri::WebviewWindow,
    file_name: String,
    png: String,
) -> Result<bool, String> {
    if file_name.len() > 64
        || !file_name.ends_with(".png")
        || !file_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        || png.len() > 12 * 1024 * 1024
    {
        return Err("Invalid calendar image or file name.".into());
    }
    let bytes = STANDARD
        .decode(png)
        .map_err(|_| "Invalid calendar image.")?;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("Invalid PNG image.".into());
    }
    let kind = SaveAs {
        title: "Save picture",
        extension: "png",
        name: "PNG image (*.png)",
        pattern: "*.png",
    };
    save_as(&window, file_name, bytes, kind).await
}

/// The words and the one file type of a save dialog.
#[derive(Clone, Copy)]
pub struct SaveAs {
    pub title: &'static str,
    pub extension: &'static str,
    pub name: &'static str,
    pub pattern: &'static str,
}

/// Ask where to save `bytes` and write them; `false` if the user cancelled.
/// The page never learns the path.
pub async fn save_as(
    window: &tauri::WebviewWindow,
    file_name: String,
    bytes: Vec<u8>,
    kind: SaveAs,
) -> Result<bool, String> {
    let owner = window.hwnd().ok().map(|h| h.0 as isize);
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("2logit-save-dialog".into())
        .spawn(move || {
            let _ = tx.send(show_save(owner, &file_name, &bytes, kind));
        })
        .map_err(|_| "Could not open the save dialog.".to_owned())?;
    rx.await
        .map_err(|_| "The save dialog closed unexpectedly.".to_owned())?
}

fn show_save(
    owner: Option<isize>,
    file_name: &str,
    bytes: &[u8],
    kind: SaveAs,
) -> Result<bool, String> {
    // SAFETY: this dialog runs on its own STA thread. Its interfaces are
    // released inside the closure before COM is uninitialised.
    unsafe {
        let fail = |_| "Could not open the save dialog.".to_owned();
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .map_err(fail)?;
        let result = (|| {
            let dialog: IFileSaveDialog =
                CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).map_err(fail)?;
            dialog.SetTitle(&HSTRING::from(kind.title)).map_err(fail)?;
            dialog
                .SetFileName(&HSTRING::from(file_name))
                .map_err(fail)?;
            dialog
                .SetDefaultExtension(&HSTRING::from(kind.extension))
                .map_err(fail)?;
            let (name, pattern) = (HSTRING::from(kind.name), HSTRING::from(kind.pattern));
            dialog
                .SetFileTypes(&[COMDLG_FILTERSPEC {
                    pszName: PCWSTR(name.as_ptr()),
                    pszSpec: PCWSTR(pattern.as_ptr()),
                }])
                .map_err(fail)?;
            dialog
                .SetOptions(
                    dialog.GetOptions().map_err(fail)?
                        | FOS_FORCEFILESYSTEM
                        | FOS_PATHMUSTEXIST
                        | FOS_DONTADDTORECENT
                        | FOS_NOCHANGEDIR
                        | FOS_OVERWRITEPROMPT,
                )
                .map_err(fail)?;
            if let Err(error) = dialog.Show(owner.map(|h| HWND(h as *mut _))) {
                return if error.code() == ERROR_CANCELLED.to_hresult() {
                    Ok(false)
                } else {
                    Err(fail(error))
                };
            }
            let raw = dialog
                .GetResult()
                .map_err(fail)?
                .GetDisplayName(SIGDN_FILESYSPATH)
                .map_err(fail)?;
            let path = raw
                .to_string()
                .map_err(|_| "Could not read the export path.".to_owned());
            CoTaskMemFree(Some(raw.0 as *const _));
            std::fs::write(path?, bytes).map_err(|_| "Could not save the file.".to_owned())?;
            Ok(true)
        })();
        CoUninitialize();
        result
    }
}

unsafe fn show_in_com(owner: Option<isize>, kind: Pick) -> Result<Vec<SecretString>, String> {
    let fail = |_| "could not open the file dialog".to_owned();
    // SAFETY (whole function): plain COM calls on a live interface; strings
    // passed outlive the calls.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(fail)?;
        let (name, pattern) = (HSTRING::from(kind.name), HSTRING::from(kind.pattern));
        let filters = [COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(pattern.as_ptr()),
        }];
        dialog.SetFileTypes(&filters).map_err(fail)?;
        let mut options = dialog.GetOptions().map_err(fail)?;
        if kind.several {
            options |= FOS_ALLOWMULTISELECT;
        }
        dialog
            .SetOptions(
                options
                    | FOS_FILEMUSTEXIST
                    | FOS_PATHMUSTEXIST
                    | FOS_FORCEFILESYSTEM
                    | FOS_NOCHANGEDIR
                    | FOS_DONTADDTORECENT,
            )
            .map_err(fail)?;
        let title = HSTRING::from(kind.title);
        dialog.SetTitle(PCWSTR(title.as_ptr())).map_err(fail)?;
        let owner = owner.map(|h| HWND(h as *mut _));
        if let Err(e) = dialog.Show(owner) {
            if e.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(Vec::new());
            }
            return Err("the file dialog failed".into());
        }
        let items = dialog.GetResults().map_err(fail)?;
        let count = items.GetCount().map_err(fail)?;
        if count > MAX_FILES {
            return Err(format!("choose at most {MAX_FILES} files"));
        }
        (0..count)
            .map(|i| {
                let item = items.GetItemAt(i).map_err(fail)?;
                let raw = item.GetDisplayName(SIGDN_FILESYSPATH).map_err(fail)?;
                let path = raw.to_string();
                CoTaskMemFree(Some(raw.0 as *const _));
                match path {
                    Ok(p) if !p.is_empty() && p.len() <= 1024 => Ok(SecretString::new(p)),
                    Ok(_) => Err("the chosen path is too long".into()),
                    Err(_) => Err("the chosen path could not be read".into()),
                }
            })
            .collect()
    }
}
