//! Looking up books and their covers at Open Library. Nothing here runs unless
//! the user pressed "Search" or chose a result; saved covers are shown without
//! the network.

use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::CommandError;
use crate::artwork::{artwork_client, artwork_response_bytes};
use crate::pictures;

const SEARCH_URL: &str = "https://openlibrary.org/search.json";
const SEARCH_FIELDS: &str =
    "key,title,author_name,first_publish_year,number_of_pages_median,cover_i";
const MAX_RESULTS: usize = 10;
const MAX_TEXT: usize = 200;
const MAX_AUTHORS: usize = 3;
const MAX_PAGES: u64 = 100_000;
const MAX_COVER_ID: i64 = 999_999_999_999;
/// Covers are sent on twice: covers.openlibrary.org, archive.org, then the
/// archive server that holds the file.
const MAX_REDIRECTS: usize = 3;

/// One result of a search, every part checked.
#[derive(Debug, PartialEq, Serialize)]
pub struct BookHit {
    pub title: String,
    pub author: String,
    pub year: Option<u16>,
    pub pages: Option<u32>,
    pub key: Option<String>,
    pub cover_id: Option<i64>,
}

fn failure(code: &'static str, message: &str) -> CommandError {
    CommandError {
        code,
        message: message.to_owned(),
    }
}

fn clean_text(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return None;
    }
    Some(text.chars().take(MAX_TEXT).collect())
}

/// `/works/OL<digits>W`, as the books list stores it.
fn valid_work_key(key: &str) -> bool {
    key.strip_prefix("/works/OL")
        .and_then(|rest| rest.strip_suffix('W'))
        .is_some_and(|digits| {
            (1..=12).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        })
}

fn valid_cover_id(id: i64) -> bool {
    (1..=MAX_COVER_ID).contains(&id)
}

/// At most [`MAX_RESULTS`] results from an Open Library search answer. A result
/// without a usable title is left out; other parts that are not valid are left
/// empty.
fn book_hits(response: &Value) -> Vec<BookHit> {
    let Some(docs) = response["docs"].as_array() else {
        return Vec::new();
    };
    docs.iter()
        .filter_map(|doc| {
            let title = clean_text(&doc["title"])?;
            let author = doc["author_name"]
                .as_array()
                .map(|names| {
                    names
                        .iter()
                        .filter_map(clean_text)
                        .take(MAX_AUTHORS)
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
                .chars()
                .take(MAX_TEXT)
                .collect();
            let year = doc["first_publish_year"]
                .as_u64()
                .filter(|year| (1..=2200).contains(year))
                .and_then(|year| u16::try_from(year).ok());
            let pages = doc["number_of_pages_median"]
                .as_u64()
                .filter(|pages| (1..=MAX_PAGES).contains(pages))
                .and_then(|pages| u32::try_from(pages).ok());
            let key = doc["key"]
                .as_str()
                .filter(|key| valid_work_key(key))
                .map(str::to_owned);
            let cover_id = doc["cover_i"].as_i64().filter(|id| valid_cover_id(*id));
            Some(BookHit {
                title,
                author,
                year,
                pages,
                key,
                cover_id,
            })
        })
        .take(MAX_RESULTS)
        .collect()
}

/// Search Open Library for the text the user typed (sent as it is).
#[tauri::command]
pub async fn search_books(query: String) -> Result<Vec<BookHit>, CommandError> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > MAX_TEXT || query.chars().any(char::is_control) {
        return Err(failure(
            "bad_request",
            "Type a title or an author to search for.",
        ));
    }
    let unavailable = || {
        failure(
            "books_error",
            "Open Library did not answer. Try again later.",
        )
    };
    let client = artwork_client().ok_or_else(unavailable)?;
    let limit = MAX_RESULTS.to_string();
    let request = client.get(SEARCH_URL).query(&[
        ("q", query),
        ("limit", limit.as_str()),
        ("fields", SEARCH_FIELDS),
    ]);
    let answer = tokio::time::timeout(Duration::from_secs(10), async {
        let bytes = artwork_response_bytes(request.send().await.ok()?).await?;
        serde_json::from_slice::<Value>(&bytes).ok()
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(unavailable)?;
    Ok(book_hits(&answer))
}

fn cover_url(id: i64) -> String {
    format!("https://covers.openlibrary.org/b/id/{id}-M.jpg?default=false")
}

/// `ia<digits>.us.archive.org`: the servers Internet Archive keeps the files on.
fn is_archive_server(host: &str) -> bool {
    host.strip_suffix(".us.archive.org")
        .and_then(|name| name.strip_prefix("ia"))
        .is_some_and(|digits| {
            (1..=8).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        })
}

/// Only the three places a cover comes from, over https on the usual port.
fn approved_cover_url(url: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    (matches!(host, "covers.openlibrary.org" | "archive.org") || is_archive_server(host))
        .then_some(url)
}

/// The cover as a data URI. The client follows no redirects: each step is
/// checked here against [`approved_cover_url`].
async fn fetch_cover(client: &reqwest::Client, id: i64) -> Option<String> {
    let mut url = approved_cover_url(&cover_url(id))?;
    for _ in 0..=MAX_REDIRECTS {
        let response = client.get(url.clone()).send().await.ok()?;
        if response.status().is_redirection() {
            let location = response.headers().get("location")?.to_str().ok()?;
            url = approved_cover_url(url.join(location).ok()?.as_str())?;
            continue;
        }
        return pictures::data_uri(&artwork_response_bytes(response).await?);
    }
    None
}

/// The cover of a book: from this PC first. It is fetched only when `picked`
/// (the user just chose it in a search) or `online` (the page says online
/// covers are on), and then kept on this PC.
#[tauri::command]
pub async fn book_cover(cover_id: i64, picked: bool, online: bool) -> Option<String> {
    if !valid_cover_id(cover_id) {
        return None;
    }
    let id = cover_id.to_string();
    let file = ["book", id.as_str()];
    if let Some(saved) = pictures::load(pictures::Kind::Online, &file).await {
        return Some(saved.data);
    }
    if !picked && !online {
        return None;
    }
    let since = pictures::forgotten();
    let client = artwork_client()?;
    let data = tokio::time::timeout(Duration::from_secs(12), fetch_cover(client, cover_id))
        .await
        .ok()??;
    pictures::save(pictures::Kind::Online, &file, &data, since).await;
    Some(data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn results_are_checked_and_bounded() {
        let mut docs = vec![
            json!({"title": " The Hobbit ", "author_name": ["J.R.R. Tolkien"], "first_publish_year": 1937,
                   "number_of_pages_median": 310, "key": "/works/OL27482W", "cover_i": 14627509}),
            json!({"title": "No details"}),
            json!({"author_name": ["Nobody"], "key": "/works/OL1W"}),
            json!({"title": "Bad parts", "author_name": ["A", "B", "C", "D", 5, "bad\u{0}name"],
                   "first_publish_year": 99999, "number_of_pages_median": 100001,
                   "key": "/books/OL1M", "cover_i": -4}),
            json!({"title": "bad\nline"}),
        ];
        for n in 0..20 {
            docs.push(json!({"title": format!("More {n}")}));
        }
        let hits = book_hits(&json!({ "docs": docs }));
        assert_eq!(hits.len(), 10);
        assert_eq!(
            hits[0],
            BookHit {
                title: "The Hobbit".into(),
                author: "J.R.R. Tolkien".into(),
                year: Some(1937),
                pages: Some(310),
                key: Some("/works/OL27482W".into()),
                cover_id: Some(14_627_509),
            }
        );
        assert_eq!(hits[1].title, "No details");
        assert_eq!(
            (hits[1].year, hits[1].pages, hits[1].key.is_none()),
            (None, None, true)
        );
        assert_eq!(hits[2].title, "Bad parts");
        assert_eq!(hits[2].author, "A, B, C");
        assert_eq!(
            (
                hits[2].year,
                hits[2].pages,
                hits[2].key.clone(),
                hits[2].cover_id
            ),
            (None, None, None, None)
        );
        assert!(book_hits(&json!({"docs": "x"})).is_empty());
        assert!(book_hits(&json!(null)).is_empty());
    }

    #[test]
    fn long_texts_are_cut() {
        let hits = book_hits(&json!({"docs": [{"title": "x".repeat(500)}]}));
        assert_eq!(hits[0].title.chars().count(), MAX_TEXT);
    }

    #[test]
    fn work_keys_and_cover_ids() {
        assert!(valid_work_key("/works/OL27482W"));
        for bad in [
            "",
            "/works/OLW",
            "/works/OL1",
            "/works/OL1M",
            "/works/OLxW",
            "works/OL1W",
            "/works/OL1234567890123W",
        ] {
            assert!(!valid_work_key(bad), "{bad}");
        }
        assert!(valid_cover_id(1) && valid_cover_id(MAX_COVER_ID));
        assert!(!valid_cover_id(0) && !valid_cover_id(-1) && !valid_cover_id(MAX_COVER_ID + 1));
    }

    #[test]
    fn covers_come_only_from_open_library_and_the_archive() {
        assert_eq!(
            cover_url(8_739_161),
            "https://covers.openlibrary.org/b/id/8739161-M.jpg?default=false"
        );
        for good in [
            "https://covers.openlibrary.org/b/id/8739161-M.jpg",
            "https://archive.org/download/m_covers_0008/m_covers_0008_73.zip/0008739161-M.jpg",
            "https://ia600703.us.archive.org/view_archive.php?archive=/4/items/m_covers_0008/m_covers_0008_73.zip&file=0008739161-M.jpg",
            "https://ia800000.us.archive.org/1/x.jpg",
        ] {
            assert!(approved_cover_url(good).is_some(), "{good}");
        }
        for bad in [
            "http://covers.openlibrary.org/b/id/1-M.jpg",
            "https://covers.openlibrary.org:8443/b/id/1-M.jpg",
            "https://user@covers.openlibrary.org/b/id/1-M.jpg",
            "https://covers.openlibrary.org.evil.example/b/id/1-M.jpg",
            "https://evil.example/covers.openlibrary.org",
            "https://openlibrary.org/b/id/1-M.jpg",
            "https://www.archive.org/x.jpg",
            "https://web.archive.org/x.jpg",
            "https://evilarchive.org/x.jpg",
            "https://archive.org.evil.example/x.jpg",
            "https://ia.us.archive.org/x.jpg",
            "https://iaX00.us.archive.org/x.jpg",
            "https://ia600703.eu.archive.org/x.jpg",
            "https://x.ia600703.us.archive.org/x.jpg",
            "https://ia123456789.us.archive.org/x.jpg",
            "https://127.0.0.1/x.jpg",
            "file:///C:/x.jpg",
            "data:image/png;base64,AAAA",
        ] {
            assert!(approved_cover_url(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_redirect_can_only_lead_to_an_approved_place() {
        let from = reqwest::Url::parse("https://covers.openlibrary.org/b/id/1-M.jpg").unwrap();
        let next = |location: &str| approved_cover_url(from.join(location).unwrap().as_str());
        assert!(next("https://archive.org/download/a/b.jpg").is_some());
        assert!(next("/b/id/2-M.jpg").is_some());
        assert!(next("https://evil.example/x.jpg").is_none());
        assert!(next("http://archive.org/x.jpg").is_none());
        assert!(next("//evil.example/x.jpg").is_none());
    }

    /// Goes online: a real search, and the cover behind its redirects.
    #[test]
    #[ignore]
    fn a_real_search_finds_a_book_and_its_cover() {
        let hits = tauri::async_runtime::block_on(search_books("The Hobbit Tolkien".into()));
        let hits = hits.unwrap_or_default();
        let id = hits
            .iter()
            .find_map(|hit| hit.cover_id)
            .expect("a result with a cover");
        let cover =
            tauri::async_runtime::block_on(fetch_cover(artwork_client().expect("a client"), id));
        assert!(cover.is_some_and(|data| data.starts_with("data:image/")));
    }

    #[test]
    fn a_cover_is_not_looked_up_for_a_bad_id() {
        let none = tauri::async_runtime::block_on(book_cover(0, true, true));
        assert!(none.is_none());
        let none = tauri::async_runtime::block_on(book_cover(MAX_COVER_ID + 1, true, true));
        assert!(none.is_none());
    }
}
