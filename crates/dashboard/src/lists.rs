//! Lists from IMDb, TV Time, MyAnimeList and Goodreads by file (ADR 0015).
//! The engine reads the file. Its path goes from the dialog to the engine;
//! the page only gets the entries and sends back the ids to import.

use std::sync::{Mutex, PoisonError};

use serde::Serialize;
use twologit_ipc::Client;
use twologit_ipc::model::{
    ImportedTitle, LetterboxdImported, ListFileItem, ListSource, SecretString,
};

use crate::file_dialog::pick_list_file;
use crate::{CmdResult, CommandError};

/// The file the page shows at the moment.
static OPENED: Mutex<Option<(ListSource, SecretString)>> = Mutex::new(None);

#[derive(Serialize)]
pub struct OpenedList {
    items: Vec<ListFileItem>,
    skipped: u64,
}

/// Pick a file and list what is in it. `null`: the dialog was closed.
#[tauri::command]
pub async fn read_list_file(
    window: tauri::WebviewWindow,
    source: ListSource,
) -> CmdResult<Option<OpenedList>> {
    let picked = pick_list_file(&window, source)
        .await
        .map_err(|message| CommandError {
            code: "dialog_error",
            message,
        })?;
    let Some(path) = picked else {
        return Ok(None);
    };
    let mut client = Client::connect_current_user().await?;
    let mut items = Vec::new();
    loop {
        let offset = items.len() as u64;
        let page = client.read_list_file(source, path.clone(), offset).await?;
        let last = page.items.is_empty();
        items.extend(page.items);
        if last || items.len() as u64 >= page.total {
            *OPENED.lock().unwrap_or_else(PoisonError::into_inner) = Some((source, path));
            return Ok(Some(OpenedList {
                items,
                skipped: page.skipped,
            }));
        }
    }
}

/// Add entries of the file that was read last (at most 200 at once).
#[tauri::command]
pub async fn import_list_file(
    source: ListSource,
    keys: Vec<String>,
) -> CmdResult<LetterboxdImported> {
    let opened = OPENED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let Some((_, path)) = opened.filter(|(of, _)| *of == source) else {
        return Err(CommandError {
            code: "bad_request",
            message: "Choose the file again.".into(),
        });
    };
    let mut client = Client::connect_current_user().await?;
    Ok(client.import_list_file(source, path, keys).await?)
}

/// What imported lists say about a movie or show.
#[tauri::command]
pub async fn imported_title(subject_id: i64) -> CmdResult<ImportedTitle> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.imported_title(subject_id).await?)
}

#[cfg(test)]
mod tests {
    use twologit_ipc::MAX_FRAME_LEN;
    use twologit_ipc::model::{LIST_FILE_PAGE, ListFile, ListItemKind, MarkStatus};

    use super::*;

    #[test]
    fn a_full_page_fits_in_a_message() {
        let item = ListFileItem {
            key: "k".repeat(64),
            kind: ListItemKind::Movie,
            title: "\u{1F600}".repeat(200),
            year: Some(2000),
            author: "\u{1F600}".repeat(200),
            status: Some(MarkStatus::InProgress),
            rating: Some(10),
            dates: vec!["2000-01-01".into(); 100],
            episodes: Some(u32::MAX),
            total: Some(u32::MAX),
        };
        let page = ListFile {
            items: vec![item; LIST_FILE_PAGE],
            total: 1,
            offset: 0,
            skipped: 0,
        };
        assert!(serde_json::to_vec(&page).unwrap().len() < MAX_FRAME_LEN);
    }
}
