//! The Windows file-open dialog for history imports (Feature 8a).
//!
//! A Rust command instead of Tauri's dialog plugin: no extra plugin, no
//! JavaScript file-system API or permission, and the picked path never
//! reaches the page (it goes from the dialog to the engine). The dialog is
//! the Common Item Dialog (`IFileOpenDialog`) on its own STA thread, owned by
//! the dashboard window (modal), filtered to `.zip` / `.json`, file-system
//! files only, and told not to add the file to Windows' recent items.

use base64::{Engine, engine::general_purpose::STANDARD};
use twologit_ipc::model::{ImportHint, SecretString};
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
use windows::core::{HSTRING, PCWSTR, w};

/// More files than this are never one export.
const MAX_FILES: u32 = 500;

/// Show the dialog; empty if the user cancelled. For YouTube several files
/// can be chosen: Google splits a large Takeout export into parts.
pub async fn pick_history_files(
    owner: Option<isize>,
    kind: ImportHint,
) -> Result<Vec<SecretString>, String> {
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

fn show(owner: Option<isize>, kind: ImportHint) -> Result<Vec<SecretString>, String> {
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
    let owner = window.hwnd().ok().map(|h| h.0 as isize);
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("2logit-calendar-export".into())
        .spawn(move || {
            let _ = tx.send(save_png(owner, &file_name, &bytes));
        })
        .map_err(|_| "Could not open the save dialog.".to_owned())?;
    rx.await
        .map_err(|_| "The save dialog closed unexpectedly.".to_owned())?
}

fn save_png(owner: Option<isize>, file_name: &str, bytes: &[u8]) -> Result<bool, String> {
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
            dialog.SetTitle(w!("Save picture")).map_err(fail)?;
            dialog
                .SetFileName(&HSTRING::from(file_name))
                .map_err(fail)?;
            dialog.SetDefaultExtension(w!("png")).map_err(fail)?;
            dialog
                .SetFileTypes(&[COMDLG_FILTERSPEC {
                    pszName: w!("PNG image (*.png)"),
                    pszSpec: w!("*.png"),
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
            std::fs::write(path?, bytes)
                .map_err(|_| "Could not save the calendar image.".to_owned())?;
            Ok(true)
        })();
        CoUninitialize();
        result
    }
}

unsafe fn show_in_com(owner: Option<isize>, kind: ImportHint) -> Result<Vec<SecretString>, String> {
    let fail = |_| "could not open the file dialog".to_owned();
    // SAFETY (whole function): plain COM calls on a live interface; strings
    // passed outlive the calls.
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(fail)?;
        let (name, title) = match kind {
            ImportHint::Spotify => (
                w!("Spotify data (*.zip; *.json)"),
                "Choose your Spotify data (ZIP or JSON)",
            ),
            ImportHint::Youtube => (
                w!("Google Takeout (*.zip; *.json)"),
                "Choose your YouTube watch history (all ZIP parts, or watch-history.json)",
            ),
            ImportHint::Auto => (
                w!("History files (*.zip; *.json)"),
                "Choose a Spotify or YouTube history file",
            ),
        };
        let filters = [COMDLG_FILTERSPEC {
            pszName: name,
            pszSpec: w!("*.zip;*.json"),
        }];
        dialog.SetFileTypes(&filters).map_err(fail)?;
        let mut options = dialog.GetOptions().map_err(fail)?;
        if kind == ImportHint::Youtube {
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
        let title = HSTRING::from(title);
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
