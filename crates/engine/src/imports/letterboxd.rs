//! Movies from a Letterboxd export (ADR 0014): the ZIP of its "Export your
//! data" page, or one CSV file of it. Reading a file changes nothing: the
//! user picks what to import from the list, and only that is written
//! (`twologit_storage::letterboxd::import_movies`).
//!
//! Only these facts are kept: title, year, rating and the days watched.
//! Reviews, tags, lists, links and the profile are dropped. The path is
//! never stored or logged, and messages never contain it.

use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::Read;

use twologit_core::query::{
    LETTERBOXD_FILE_PAGE, LetterboxdFileMovie, MAX_LETTERBOXD_DATES, Page, is_valid_date,
};
use twologit_core::{TzOffsetMin, UtcMillis, ValidationError};
use twologit_ipc::ErrorCode;
use twologit_storage::letterboxd::ImportMovie;

use super::input::{self, Ext, FileLimits};
use super::zip;
use crate::media::classify;

const MAX_CSV: u64 = 16 << 20;
/// Fields kept of one record (the widest known file, TV Time's, has 28).
const MAX_FIELDS: usize = 64;
const MAX_MOVIES: usize = 50_000;
/// Folders of the export with something else than the user's movies.
const OTHER_FOLDERS: [&str; 4] = ["deleted", "orphaned", "likes", "lists"];

/// What a CSV file of the export says, in the order the files are applied:
/// the rating in `ratings.csv` is the current one, so it comes last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Watchlist,
    Watched,
    Reviews,
    Diary,
    Ratings,
}

/// By the start of the name: a browser may save "diary (1).csv".
fn kind_of(name_lower: &str) -> Option<Kind> {
    [
        ("watchlist", Kind::Watchlist),
        ("watched", Kind::Watched),
        ("reviews", Kind::Reviews),
        ("diary", Kind::Diary),
        ("ratings", Kind::Ratings),
    ]
    .into_iter()
    .find(|(start, _)| name_lower.starts_with(start))
    .map(|(_, kind)| kind)
}

/// The kind of a ZIP entry: at the top, or inside the one folder a person
/// may have packed the files with.
fn entry_kind(name: &str) -> Option<Kind> {
    let lower = name.to_lowercase().replace('\\', "/");
    let (folder, base) = lower.rsplit_once('/').unwrap_or(("", &lower));
    if folder.contains('/') || OTHER_FOLDERS.contains(&folder) || !base.ends_with(".csv") {
        return None;
    }
    kind_of(base)
}

/// Why a file is refused.
pub(super) type Refusal = (ErrorCode, String);

pub(super) fn bad(message: impl Into<String>) -> Refusal {
    (ErrorCode::BadRequest, message.into())
}

/// The movies of the file, by title; [`LETTERBOXD_FILE_PAGE`] from `offset`.
pub fn read_page(path: &str, offset: u64) -> Result<Page<LetterboxdFileMovie>, Refusal> {
    let all = read(path)?;
    let total = all.len() as u64;
    Ok(Page {
        items: all
            .into_iter()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
            .take(LETTERBOXD_FILE_PAGE)
            .collect(),
        total,
        limit: LETTERBOXD_FILE_PAGE as u32,
        offset,
    })
}

fn read(path: &str) -> Result<Vec<LetterboxdFileMovie>, Refusal> {
    let limits = FileLimits {
        max_json: MAX_CSV,
        ..FileLimits::default()
    };
    let opened = input::open(path, &limits).map_err(bad)?;
    let mut movies = Movies::default();
    match opened.ext {
        Ext::Json | Ext::Xml | Ext::Gz => {
            return Err(bad("choose the .zip or a .csv file from Letterboxd"));
        }
        Ext::Csv => {
            let text = text_of(opened.file)?;
            movies.add_file(kind_of(&opened.name_lower), &text)?;
        }
        Ext::Zip => {
            for (kind, text) in zip_files(opened.file)? {
                movies.add_file(Some(kind), &text)?;
            }
        }
    }
    if movies.list.is_empty() {
        return Err((
            ErrorCode::NotFound,
            "no movies were found in this file".into(),
        ));
    }
    Ok(movies.finish())
}

fn text_of(reader: impl Read) -> Result<String, Refusal> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_CSV + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| bad("the file is damaged or could not be read"))?;
    if bytes.len() as u64 > MAX_CSV {
        return Err(bad("the file is larger than a Letterboxd export"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn zip_files(mut file: File) -> Result<Vec<(Kind, String)>, Refusal> {
    let limits = zip::Limits {
        max_selected: 16,
        max_entry: MAX_CSV,
        max_total: 4 * MAX_CSV,
        ..zip::Limits::default()
    };
    let entries = zip::list_entries(&mut file, &limits, |name| entry_kind(name).is_some())
        .map_err(|e| bad(e.to_string()))?;
    let mut files = Vec::new();
    for entry in entries {
        if let Some(kind) = entry_kind(&entry.name) {
            let reader = zip::open_entry(&mut file, &entry).map_err(|e| bad(e.to_string()))?;
            files.push((kind, text_of(reader)?));
        }
    }
    if files.is_empty() {
        return Err((
            ErrorCode::NotFound,
            "this ZIP is not a Letterboxd export: it has no diary, ratings, watched or watchlist \
             file"
                .into(),
        ));
    }
    files.sort_by_key(|(kind, _)| *kind);
    Ok(files)
}

/// The records of a CSV file (RFC 4180: quoted fields may contain commas,
/// quotes and line breaks), one at a time and without empty lines.
pub(super) struct Records<'a> {
    chars: std::iter::Peekable<std::str::Chars<'a>>,
}

impl<'a> Records<'a> {
    pub(super) fn of(text: &'a str) -> Self {
        Self {
            chars: text.trim_start_matches('\u{feff}').chars().peekable(),
        }
    }
}

/// Fields beyond [`MAX_FIELDS`] are dropped.
fn push_field(record: &mut Vec<String>, field: &mut String) {
    let field = std::mem::take(field);
    if record.len() < MAX_FIELDS {
        record.push(field);
    }
}

impl Iterator for Records<'_> {
    type Item = Vec<String>;

    fn next(&mut self) -> Option<Vec<String>> {
        let mut record = Vec::new();
        let mut field = String::new();
        let mut quoted = false;
        while let Some(c) = self.chars.next() {
            match c {
                '"' if quoted && self.chars.peek() == Some(&'"') => {
                    self.chars.next();
                    field.push('"');
                }
                '"' if quoted => quoted = false,
                '"' if field.is_empty() => quoted = true,
                ',' if !quoted => push_field(&mut record, &mut field),
                '\r' if !quoted => {}
                // An empty line is no record.
                '\n' if !quoted && record.is_empty() && field.is_empty() => {}
                '\n' if !quoted => break,
                c => field.push(c),
            }
        }
        if record.is_empty() && field.is_empty() {
            return None;
        }
        push_field(&mut record, &mut field);
        Some(record)
    }
}

/// Half to five stars, as 1 to 10.
pub(super) fn stars(value: &str) -> Option<u8> {
    let tens = value.trim().parse::<f64>().ok()? * 2.0;
    (tens.fract() == 0.0 && (1.0..=10.0).contains(&tens)).then_some(tens as u8)
}

pub(super) fn whole(value: &str) -> Option<u8> {
    value.trim().parse().ok().filter(|r| (1..=10).contains(r))
}

#[derive(Default)]
struct Entry {
    title: String,
    year: Option<u16>,
    rating: Option<u8>,
    dates: BTreeSet<String>,
    watched: bool,
}

/// The movies so far. Two entries are one movie when title and year are the
/// same: the links in the diary name diary entries, not movies.
#[derive(Default)]
struct Movies {
    list: Vec<Entry>,
    by_name: HashMap<(String, Option<u16>), usize>,
}

impl Movies {
    /// `kind`: `None` for a single file whose name says nothing. It counts
    /// only if it has ratings or days watched.
    fn add_file(&mut self, kind: Option<Kind>, text: &str) -> Result<(), Refusal> {
        let mut records = Records::of(text);
        let header = records.next().unwrap_or_default();
        let column = |names: &[&str]| {
            header
                .iter()
                .position(|h| names.iter().any(|n| h.trim().eq_ignore_ascii_case(n)))
        };
        let title = column(&["Name", "Title"]);
        let year = column(&["Year"]);
        let (rating, rating10) = (column(&["Rating"]), column(&["Rating10"]));
        let day = column(&["Watched Date", "WatchedDate"]);
        let known = kind.is_some() || rating.is_some() || rating10.is_some() || day.is_some();
        let (Some(title), Some(year), true) = (title, year, known) else {
            return Err(bad(
                "this is not a movie list from Letterboxd; choose the ZIP of its export, or the \
                 diary, ratings, watched or watchlist file in it",
            ));
        };
        for record in records {
            let get = |i: Option<usize>| i.and_then(|i| record.get(i)).map_or("", |s| s.trim());
            let name = classify::clean_text(get(Some(title)));
            if name.is_empty() {
                continue;
            }
            let year = get(Some(year)).parse::<u16>().ok();
            let year = year.filter(|y| (1000..=9999).contains(y));
            // A few names cannot be stored (they look like an address or a
            // path). Offering one would make the import of the others fail.
            if classify::movie_item(&name, year, None).is_none() {
                continue;
            }
            let key = (name.to_lowercase(), year);
            let at = match self.by_name.get(&key) {
                Some(at) => *at,
                None if self.list.len() >= MAX_MOVIES => {
                    return Err(bad(format!("the file has more than {MAX_MOVIES} movies")));
                }
                None => {
                    self.list.push(Entry {
                        title: name,
                        year,
                        ..Entry::default()
                    });
                    self.by_name.insert(key, self.list.len() - 1);
                    self.list.len() - 1
                }
            };
            let movie = &mut self.list[at];
            movie.watched |= kind != Some(Kind::Watchlist);
            if let Some(rating) = whole(get(rating10)).or_else(|| stars(get(rating))) {
                movie.rating = Some(rating);
            }
            let day = get(day);
            if is_valid_date(day) {
                movie.dates.insert(day.to_owned());
                if movie.dates.len() > MAX_LETTERBOXD_DATES {
                    movie.dates.pop_first();
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Vec<LetterboxdFileMovie> {
        let mut list: Vec<LetterboxdFileMovie> = self
            .list
            .into_iter()
            .map(|m| LetterboxdFileMovie {
                title: m.title,
                year: m.year,
                rating: m.rating,
                dates: m.dates.into_iter().collect(),
                watched: m.watched,
            })
            .collect();
        list.sort_by_cached_key(|m| (m.title.to_lowercase(), m.year));
        list
    }
}

/// The movies to write, checked. A day counts from its local noon, so it is
/// shown as the same day.
pub fn to_import(
    movies: Vec<LetterboxdFileMovie>,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
) -> Result<Vec<ImportMovie>, ValidationError> {
    movies
        .into_iter()
        .map(|m| {
            m.validate()?;
            let subject = classify::movie_item(&m.title, m.year, None)
                .ok_or_else(|| ValidationError::new("title", "is not valid"))?
                .subject;
            let dates = m
                .dates
                .into_iter()
                .map(|day| {
                    let at = noon(&day, tz_at);
                    (day, at)
                })
                .collect();
            Ok(ImportMovie {
                subject,
                rating: m.rating,
                dates,
                watched: m.watched,
            })
        })
        .collect()
}

/// Local noon of a valid `YYYY-MM-DD`.
pub(super) fn noon(day: &str, tz_at: fn(UtcMillis) -> TzOffsetMin) -> UtcMillis {
    let number = |range: std::ops::Range<usize>| day[range].parse::<u32>().unwrap_or(1);
    let days =
        crate::servers::days_from_civil(i64::from(number(0..4)), number(5..7), number(8..10));
    crate::servers::jellyfin::local_to_utc(days * 86_400_000 + 12 * 3_600_000, &tz_at)
}

#[cfg(test)]
mod tests {
    use super::super::zip::testzip::{TestEntry, build};
    use super::*;

    const DIARY: &str = "Date,Name,Year,Letterboxd URI,Rating,Rewatch,Tags,Watched Date\n\
        2024-03-02,Film,2019,https://boxd.it/a,4,,\"home, late\",2024-03-01\n\
        2025-01-05,Film,2019,https://boxd.it/b,3.5,Yes,,2025-01-04\n\
        2025-01-06,\"The \"\"Long\"\" Way, Home\",2020,https://boxd.it/c,,,,2025-01-06\n";
    const RATINGS: &str = "Date,Name,Year,Letterboxd URI,Rating\n\
        2025-02-01,Film,2019,https://boxd.it/x,4.5\n";
    const WATCHED: &str = "Date,Name,Year,Letterboxd URI\n\
        2023-01-01,Film,2019,https://boxd.it/x\n2023-01-01,Über uns,2001,https://boxd.it/y\n";
    const WATCHLIST: &str = "Date,Name,Year,Letterboxd URI\n\
        2023-01-01,Later,2030,https://boxd.it/z\n2023-01-01,Film,2019,https://boxd.it/x\n";

    fn write(dir: &tempfile::TempDir, name: &str, bytes: &[u8]) -> String {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        path.to_str().unwrap().to_owned()
    }

    fn movie(title: &str, year: u16, rating: Option<u8>, dates: &[&str]) -> LetterboxdFileMovie {
        LetterboxdFileMovie {
            title: title.into(),
            year: Some(year),
            rating,
            dates: dates.iter().map(|d| (*d).to_owned()).collect(),
            watched: true,
        }
    }

    #[test]
    fn an_export_is_one_list() {
        let dir = tempfile::tempdir().unwrap();
        let zip = build(&[
            TestEntry::new("ratings.csv", RATINGS.as_bytes()),
            TestEntry::new("diary.csv", DIARY.as_bytes()),
            TestEntry::new("watched.csv", WATCHED.as_bytes()),
            TestEntry::new("watchlist.csv", WATCHLIST.as_bytes()),
            TestEntry::new(
                "profile.csv",
                b"Username,Email Address\nme,me@example.com\n",
            ),
            TestEntry::new("deleted/diary.csv", b"Name,Year\nGone,1999\n"),
            TestEntry::new("lists/watched.csv", b"Name,Year\nListed,1999\n"),
        ]);
        let page = read_page(&write(&dir, "letterboxd-me.zip", &zip), 0).unwrap();
        assert_eq!(
            page.items,
            [
                // The current rating, and both days.
                movie("Film", 2019, Some(9), &["2024-03-01", "2025-01-04"]),
                LetterboxdFileMovie {
                    watched: false,
                    ..movie("Later", 2030, None, &[])
                },
                movie("The \"Long\" Way, Home", 2020, None, &["2025-01-06"]),
                movie("Über uns", 2001, None, &[]),
            ]
        );
        assert_eq!(page.total, 4);
    }

    #[test]
    fn a_single_file_works_too() {
        let dir = tempfile::tempdir().unwrap();
        let read = |name: &str, text: &str| read_page(&write(&dir, name, text.as_bytes()), 0);
        assert_eq!(read("diary (1).csv", DIARY).unwrap().total, 2);
        assert!(!read("watchlist.csv", WATCHLIST).unwrap().items[0].watched);
        // The file 2LogIt itself writes, with a byte order mark.
        let own = "\u{feff}imdbID,Title,Year,Rating10,WatchedDate\r\n,\"Film\",2019,7,2024-03-01";
        let own = read("letterboxd-2026-01-01.csv", own).unwrap();
        assert_eq!(own.items, [movie("Film", 2019, Some(7), &["2024-03-01"])]);
        // Bad values are left out, not guessed.
        let odd = "Name,Year,Rating,Watched Date\nFilm,20,9,2024-02-31\n,2019,1,2024-01-01\nA\n";
        let odd = read("x.csv", odd).unwrap();
        assert_eq!(odd.total, 2);
        assert_eq!((odd.items[1].year, odd.items[1].rating), (None, None));
        assert_eq!(odd.items[1].dates, [""; 0]);
        // All that is listed can be imported.
        let names = "Name,Year\nhttp://example,2019\nSite.com/Love,2019\nFace/Off,1997\n";
        let listed = read("watched.csv", names).unwrap().items;
        assert!(listed.iter().any(|m| m.title == "Face/Off"), "{listed:?}");
        assert!(listed.iter().all(|m| !m.title.contains("http")));
        assert!(to_import(listed, |_| 0).is_ok());
    }

    #[test]
    fn other_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let code = |name: &str, bytes: &[u8]| {
            let (code, message) = read_page(&write(&dir, name, bytes), 0).unwrap_err();
            assert!(!message.contains(name), "no file name: {message}");
            code
        };
        let empty = build(&[TestEntry::new("profile.csv", b"a")]);
        assert_eq!(code("a.zip", &empty), ErrorCode::NotFound);
        // Nothing but line breaks or commas takes no memory to speak of.
        let breaks = vec![b'\n'; 4 << 20];
        assert_eq!(code("diary.csv", &breaks), ErrorCode::BadRequest);
        assert_eq!(
            Records::of(&",".repeat(1000)).next().unwrap().len(),
            MAX_FIELDS
        );
        assert_eq!(code("b.zip", b"nope"), ErrorCode::BadRequest);
        assert_eq!(code("c.json", b"[]"), ErrorCode::BadRequest);
        assert_eq!(code("films.csv", WATCHED.as_bytes()), ErrorCode::BadRequest);
        assert_eq!(code("diary.csv", b"a,b\n1,2\n"), ErrorCode::BadRequest);
        assert_eq!(code("watched.csv", b"Name,Year\n"), ErrorCode::NotFound);
    }

    #[test]
    fn long_lists_come_in_pages_that_fit_in_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let mut text = String::from("Name,Year,Watched Date\n");
        for i in 0..LETTERBOXD_FILE_PAGE + 1 {
            let title = format!("{i:04}{}", "\u{1F3AC}".repeat(300));
            for day in 1..=28 {
                text.push_str(&format!("{title},2019,2024-01-{day:02}\n"));
            }
        }
        let path = write(&dir, "diary.csv", text.as_bytes());
        let first = read_page(&path, 0).unwrap();
        assert_eq!(first.items.len(), LETTERBOXD_FILE_PAGE);
        assert!(serde_json::to_vec(&first).unwrap().len() < twologit_ipc::MAX_FRAME_LEN);
        let rest = read_page(&path, LETTERBOXD_FILE_PAGE as u64).unwrap();
        assert_eq!((rest.items.len(), rest.total), (1, first.total));
    }

    #[test]
    fn days_become_local_noon() {
        let east = to_import(vec![movie("Film", 2019, None, &["2024-03-01"])], |_| 780).unwrap();
        // 2024-03-01T12:00 at UTC+13.
        assert_eq!(east[0].dates, [("2024-03-01".into(), 1_709_247_600_000)]);
        assert_eq!(east[0].subject.canonical_key, "film|2019");
        for bad in [
            movie("", 2019, None, &[]),
            movie("Film", 2019, Some(11), &[]),
            movie("Film", 2019, None, &["2024-02-31"]),
        ] {
            assert!(to_import(vec![bad], |_| 0).is_err());
        }
    }
}
