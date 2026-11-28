//! The Windows file-open dialog for history imports (Feature 8a).
//!
//! A Rust command instead of Tauri's dialog plugin: no extra plugin, no
//! JavaScript file-system API or permission, and the picked path never
//! reaches the page (it goes from the dialog to the engine). The dialog is
//! the Common Item Dialog (`IFileOpenDialog`) on its own STA thread, owned by
//! the dashboard window (modal), filtered to `.zip` / `.json`, file-system
//! files only, and told not to add the file to Windows' recent items.

use twologit_ipc::model::{ImportHint, SecretString};
use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_DONTADDTORECENT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR,
    FOS_PATHMUSTEXIST, FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
use windows::core::{HSTRING, PCWSTR, w};

/// Show the dialog; `None` if the user cancelled.
pub async fn pick_history_file(
    owner: Option<isize>,
    kind: ImportHint,
) -> Result<Option<SecretString>, String> {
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

fn show(owner: Option<isize>, kind: ImportHint) -> Result<Option<SecretString>, String> {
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

unsafe fn show_in_com(
    owner: Option<isize>,
    kind: ImportHint,
) -> Result<Option<SecretString>, String> {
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
                "Choose your YouTube watch history (Takeout ZIP or watch-history.json)",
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
        let options = dialog.GetOptions().map_err(fail)?;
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
                return Ok(None);
            }
            return Err("the file dialog failed".into());
        }
        let item = dialog.GetResult().map_err(fail)?;
        let raw = item.GetDisplayName(SIGDN_FILESYSPATH).map_err(fail)?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0 as *const _));
        match path {
            Ok(p) if !p.is_empty() && p.len() <= 1024 => Ok(Some(SecretString::new(p))),
            Ok(_) => Err("the chosen path is too long".into()),
            Err(_) => Err("the chosen path could not be read".into()),
        }
    }
}
