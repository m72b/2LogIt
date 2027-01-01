//! Movies to and from Letterboxd by file (ADR 0014): one for its own import
//! page, written where the user says, and the export it gives its users, read
//! by the engine. 2LogIt never signs in to Letterboxd or sends it anything.

use serde::Deserialize;
use twologit_ipc::Client;
use twologit_ipc::model::{
    LetterboxdFileMovie, LetterboxdImported, LetterboxdMovie, LetterboxdQuery, Page,
};
use twologit_ipc::model::{check_rating, is_imdb_id, is_valid_date};

use crate::file_dialog::{SaveAs, pick_letterboxd_file, save_as};
use crate::{CmdResult, CommandError, open_in_browser};

const IMPORT_PAGE: &str = "https://letterboxd.com/import/";
const MAX_MOVIES: usize = 20_000;

/// One line of the file, as the user sees it in the list.
#[derive(Debug, Clone, Deserialize)]
pub struct FileMovie {
    title: String,
    year: Option<u16>,
    imdb_id: Option<String>,
    rating: Option<u8>,
    /// `YYYY-MM-DD`; without it Letterboxd adds no diary entry.
    watched_date: Option<String>,
}

fn refused(message: impl Into<String>) -> CommandError {
    CommandError {
        code: "bad_request",
        message: message.into(),
    }
}

fn csv(movies: &[FileMovie]) -> Result<String, String> {
    if movies.is_empty() || movies.len() > MAX_MOVIES {
        return Err(format!("Choose 1 to {MAX_MOVIES} movies."));
    }
    let mut out = String::from("imdbID,Title,Year,Rating10,WatchedDate\r\n");
    for m in movies {
        // Line breaks and other control characters have no place in a title.
        let title: String = m
            .title
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let imdb = m.imdb_id.as_deref().unwrap_or_default();
        let date = m.watched_date.as_deref().unwrap_or_default();
        if (title.trim().is_empty() && imdb.is_empty())
            || title.len() > 4096
            || !(imdb.is_empty() || is_imdb_id(imdb))
            || !(date.is_empty() || is_valid_date(date))
            || check_rating(m.rating).is_err()
        {
            return Err(format!(
                "\"{}\" has a value that is not valid.",
                title.trim()
            ));
        }
        // A movie still named by its IMDb id has no title to give.
        let title = if title.trim() == imdb {
            ""
        } else {
            title.trim()
        };
        let number = |n: Option<u16>| n.map(|n| n.to_string()).unwrap_or_default();
        out.push_str(&format!(
            "{imdb},\"{}\",{},{},{date}\r\n",
            title.replace('"', "\"\""),
            number(m.year),
            number(m.rating.map(u16::from)),
        ));
    }
    Ok(out)
}

/// Finished movies that are, or are not, on Letterboxd already.
#[tauri::command]
pub async fn list_letterboxd(query: LetterboxdQuery) -> CmdResult<Page<LetterboxdMovie>> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.list_letterboxd(query).await?)
}

#[tauri::command]
pub async fn set_letterboxd_sent(subject_ids: Vec<i64>, sent: bool) -> CmdResult<u64> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.set_letterboxd_sent(subject_ids, sent).await?)
}

/// Ask where to save the file, write it and open Letterboxd's import page.
/// `false`: the user closed the dialog; nothing was written or opened.
#[tauri::command]
pub async fn save_letterboxd_file(
    window: tauri::WebviewWindow,
    file_name: String,
    movies: Vec<FileMovie>,
) -> CmdResult<bool> {
    let date = file_name
        .strip_prefix("letterboxd-")
        .and_then(|rest| rest.strip_suffix(".csv"));
    if !date.is_some_and(is_valid_date) {
        return Err(refused("The file name is not valid."));
    }
    let text = csv(&movies).map_err(refused)?;
    let kind = SaveAs {
        title: "Save file for Letterboxd",
        extension: "csv",
        name: "CSV file (*.csv)",
        pattern: "*.csv",
    };
    let saved = save_as(&window, file_name, text.into_bytes(), kind)
        .await
        .map_err(|message| CommandError {
            code: "dialog_error",
            message,
        })?;
    if saved && !open_in_browser(IMPORT_PAGE) {
        return Err(CommandError {
            code: "browser_error",
            message: format!("The file is saved, but {IMPORT_PAGE} could not be opened."),
        });
    }
    Ok(saved)
}

/// Pick a Letterboxd export and list its movies. The path goes from the
/// dialog to the engine, never to the page. `null`: the dialog was closed.
#[tauri::command]
pub async fn read_letterboxd_file(
    window: tauri::WebviewWindow,
) -> CmdResult<Option<Vec<LetterboxdFileMovie>>> {
    let picked = pick_letterboxd_file(&window)
        .await
        .map_err(|message| CommandError {
            code: "dialog_error",
            message,
        })?;
    let Some(path) = picked else {
        return Ok(None);
    };
    let mut client = Client::connect_current_user().await?;
    let mut movies = Vec::new();
    loop {
        let offset = movies.len() as u64;
        let page = client.read_letterboxd_file(path.clone(), offset).await?;
        let last = page.items.is_empty();
        movies.extend(page.items);
        if last || movies.len() as u64 >= page.total {
            return Ok(Some(movies));
        }
    }
}

/// Add movies of a Letterboxd export (at most 200 at once).
#[tauri::command]
pub async fn import_letterboxd(movies: Vec<LetterboxdFileMovie>) -> CmdResult<LetterboxdImported> {
    let mut client = Client::connect_current_user().await?;
    Ok(client.import_letterboxd(movies).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use twologit_ipc::MAX_FRAME_LEN;
    use twologit_ipc::model::{LETTERBOXD_FILE_PAGE, MAX_LETTERBOXD_DATES};

    fn movie(title: &str) -> FileMovie {
        FileMovie {
            title: title.into(),
            year: None,
            imdb_id: None,
            rating: None,
            watched_date: None,
        }
    }

    #[test]
    fn the_file_is_what_letterboxd_reads() {
        let full = FileMovie {
            year: Some(2019),
            imdb_id: Some("tt0111161".into()),
            rating: Some(9),
            watched_date: Some("2026-12-31".into()),
            ..movie("The \"Long\" Way, Home\n=1")
        };
        let unnamed = FileMovie {
            imdb_id: Some("tt0111161".into()),
            ..movie("tt0111161")
        };
        assert_eq!(
            csv(&[full, movie("Über uns"), unnamed]).unwrap(),
            "imdbID,Title,Year,Rating10,WatchedDate\r\n\
             tt0111161,\"The \"\"Long\"\" Way, Home =1\",2019,9,2026-12-31\r\n\
             ,\"Über uns\",,,\r\n\
             tt0111161,\"\",,,\r\n"
        );
    }

    #[test]
    fn bad_values_are_refused() {
        for bad in [
            movie(" "),
            FileMovie {
                imdb_id: Some("tt1,x".into()),
                ..movie("a")
            },
            FileMovie {
                watched_date: Some("2026-02-30".into()),
                ..movie("a")
            },
            FileMovie {
                rating: Some(11),
                ..movie("a")
            },
        ] {
            assert!(csv(std::slice::from_ref(&bad)).is_err(), "{bad:?}");
        }
        assert!(csv(&[]).is_err());
    }

    /// A full page of movies with long names fits in one message.
    #[test]
    fn a_page_fits_in_a_message() {
        let item = LetterboxdMovie {
            subject_id: i64::MAX,
            duplicate_ids: vec![i64::MAX; 5],
            title: "x".repeat(1_500),
            year: Some(2019),
            imdb_id: Some("tt0123456789".into()),
            rating: Some(10),
            last_watched_utc_ms: Some(i64::MAX),
            watched_utc_ms: vec![4_102_444_800_000; MAX_LETTERBOXD_DATES],
            sent_utc_ms: Some(i64::MAX),
        };
        assert!(serde_json::to_string(&item).unwrap().len() * LETTERBOXD_FILE_PAGE < MAX_FRAME_LEN);
    }
}
