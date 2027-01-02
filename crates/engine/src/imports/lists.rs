//! Lists from IMDb, TV Time, MyAnimeList and Goodreads (ADR 0015): the file
//! each site gives its users. Reading changes nothing; the user picks what to
//! import, and the file is read again for that, so the page never has to
//! send back more than the ids.
//!
//! Only these facts are kept: title, year, author, pages, status, rating and
//! what was watched or read when. Reviews, notes, tags, links and account
//! data are dropped. The path is never stored or logged, and messages never
//! contain it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::Read;

use twologit_core::query::{
    BookInput, LIST_FILE_PAGE, ListFile, ListFileItem, ListItemKind, ListSource, MarkStatus,
    is_imdb_id, is_valid_date,
};
use twologit_core::{SubjectKind, SubjectRef, TzOffsetMin, UtcMillis};
use twologit_ipc::ErrorCode;
use twologit_storage::lists::{ListItem, ListWatch, ListWhat, without_series};

use super::input::{self, Ext, FileLimits};
use super::letterboxd::{Records, Refusal, bad, noon, stars, whole};
use super::zip;
use crate::media::classify;

const MAX_FILE: u64 = 64 << 20;
const MAX_ITEMS: usize = 50_000;
const MAX_EPISODES: usize = 400_000;
/// Days listed per item (the newest), to choose a period by.
const MAX_LISTED_DAYS: usize = 100;
const DAY_MS: i64 = 86_400_000;
/// 2000-01-01: an earlier watch date in an app is a placeholder.
const OLDEST_WATCH: UtcMillis = 946_684_800_000;

/// The clock: now, and the time zone at a moment.
#[derive(Clone, Copy)]
pub struct Times {
    pub now: UtcMillis,
    pub tz_at: fn(UtcMillis) -> TzOffsetMin,
}

struct Found {
    shown: ListFileItem,
    item: ListItem,
}

#[derive(Default)]
struct List {
    found: Vec<Found>,
    keys: BTreeSet<String>,
    /// Entries of the file that have no place here (games, podcasts, names
    /// that cannot be stored).
    skipped: u64,
}

/// One page of the file, by title.
pub fn read_page(
    source: ListSource,
    path: &str,
    offset: u64,
    times: Times,
) -> Result<ListFile, Refusal> {
    let list = read(source, path, times)?;
    Ok(ListFile {
        total: list.found.len() as u64,
        offset,
        skipped: list.skipped,
        items: list
            .found
            .into_iter()
            .skip(usize::try_from(offset).unwrap_or(usize::MAX))
            .take(LIST_FILE_PAGE)
            .map(|f| f.shown)
            .collect(),
    })
}

/// The items with these keys.
pub fn read_items(
    source: ListSource,
    path: &str,
    keys: &[String],
    times: Times,
) -> Result<Vec<ListItem>, Refusal> {
    let wanted: BTreeSet<&str> = keys.iter().map(String::as_str).collect();
    if wanted.is_empty() || keys.len() > LIST_FILE_PAGE {
        return Err(bad(format!("choose 1 to {LIST_FILE_PAGE} entries at once")));
    }
    let items: Vec<ListItem> = read(source, path, times)?
        .found
        .into_iter()
        .map(|f| f.item)
        .filter(|item| wanted.contains(item.key.as_str()))
        .collect();
    if items.len() != wanted.len() {
        return Err(bad("the file has changed; choose it again"));
    }
    Ok(items)
}

fn read(source: ListSource, path: &str, times: Times) -> Result<List, Refusal> {
    let limits = FileLimits {
        max_json: MAX_FILE,
        ..FileLimits::default()
    };
    let opened = input::open(path, &limits).map_err(bad)?;
    let mut list = List::default();
    match (source, opened.ext) {
        (ListSource::Imdb, Ext::Csv) => imdb(&text_of(opened.file)?, &mut list, times)?,
        (ListSource::Goodreads, Ext::Csv) => goodreads(&text_of(opened.file)?, &mut list)?,
        (ListSource::Myanimelist, Ext::Xml) => mal(&text_of(opened.file)?, &mut list, times)?,
        (ListSource::Myanimelist, Ext::Gz) => {
            let unpacked = flate2::read::GzDecoder::new(opened.file);
            mal(&text_of(unpacked)?, &mut list, times)?;
        }
        (ListSource::Tvtime, Ext::Zip) => tv_time(zip_files(opened.file)?, &mut list, times)?,
        (ListSource::Tvtime, Ext::Csv) => {
            let text = text_of(opened.file)?;
            let Some(kind) = TvFile::of(&opened.name_lower).or_else(|| TvFile::of_header(&text))
            else {
                return Err(bad(
                    "this is not a list from TV Time; choose the ZIP it sent you",
                ));
            };
            tv_time(vec![(kind, text)], &mut list, times)?;
        }
        _ => {
            return Err(bad(match source {
                ListSource::Imdb => "choose the .csv file from IMDb",
                ListSource::Goodreads => "choose the .csv file from Goodreads",
                ListSource::Myanimelist => "choose the .xml or .xml.gz file from MyAnimeList",
                ListSource::Tvtime => "choose the .zip file from TV Time",
            }));
        }
    }
    if list.found.is_empty() {
        return Err((
            ErrorCode::NotFound,
            "nothing to import was found in this file".into(),
        ));
    }
    list.found
        .sort_by_cached_key(|f| (f.shown.title.to_lowercase(), f.shown.year));
    Ok(list)
}

fn text_of(reader: impl Read) -> Result<String, Refusal> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| bad("the file is damaged or could not be read"))?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(bad("the file is larger than such a list"));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The columns of a CSV file by lower-case name.
struct Columns(HashMap<String, usize>);

impl Columns {
    fn read(records: &mut Records<'_>) -> Self {
        let header = records.next().unwrap_or_default();
        let mut columns = HashMap::new();
        for (i, name) in header.iter().enumerate() {
            columns.entry(name.trim().to_lowercase()).or_insert(i);
        }
        Self(columns)
    }

    fn has(&self, names: &[&str]) -> bool {
        names.iter().all(|n| self.0.contains_key(*n))
    }

    /// Empty when the column or the value is missing.
    fn get<'r>(&self, record: &'r [String], name: &str) -> &'r str {
        let value = self.0.get(name).and_then(|i| record.get(*i));
        value.map_or("", |v| v.trim())
    }
}

impl List {
    /// `listed`: days to choose a period by, when they are not days watched.
    fn add(&mut self, mut item: ListItem, listed: Option<String>) -> Result<(), Refusal> {
        if !self.keys.insert(item.key.clone()) {
            return Ok(());
        }
        // One that cannot be stored would make the import of the others fail.
        if !(1..=500).contains(&item.key.chars().count()) || item.key.chars().any(char::is_control)
        {
            self.skipped += 1;
            return Ok(());
        }
        if self.found.len() >= MAX_ITEMS {
            return Err(bad(format!("the file has more than {MAX_ITEMS} entries")));
        }
        let (kind, title, year, author) = match &mut item.what {
            ListWhat::Title { subject, year } => {
                if subject.validate().is_err() {
                    self.skipped += 1;
                    return Ok(());
                }
                let (kind, name) = (subject.kind, subject.detected_name.clone());
                let title = match year {
                    Some(y) => name
                        .strip_suffix(&format!(" ({y})"))
                        .map(str::to_owned)
                        .unwrap_or(name),
                    None => name,
                };
                let kind = if kind == SubjectKind::Movie {
                    ListItemKind::Movie
                } else {
                    ListItemKind::Show
                };
                (kind, title, *year, String::new())
            }
            ListWhat::Book(book) => match book.validated() {
                Ok(valid) => {
                    *book = valid;
                    let (title, author) = (book.title.clone(), book.author.clone());
                    (ListItemKind::Book, title, None, author)
                }
                Err(_) => {
                    self.skipped += 1;
                    return Ok(());
                }
            },
        };
        let mut days: BTreeSet<String> = item
            .watches
            .iter()
            .filter_map(|w| w.at.as_ref().map(|(day, _)| day.clone()))
            .chain(listed)
            .collect();
        while days.len() > MAX_LISTED_DAYS {
            days.pop_first();
        }
        let episodes: BTreeSet<_> = item.watches.iter().filter_map(|w| w.episode).collect();
        let episodes = match episodes.len() {
            0 => item.watched,
            n => Some(n as u32),
        };
        self.found.push(Found {
            shown: ListFileItem {
                key: item.key.clone(),
                kind,
                title,
                year,
                author,
                status: item.status,
                rating: item.rating,
                dates: days.into_iter().collect(),
                episodes,
                total: item.total,
            },
            item,
        });
        Ok(())
    }
}

fn show(title: &str) -> Option<SubjectRef> {
    let name = classify::clean_text(title);
    (!name.is_empty()).then(|| {
        SubjectRef::new(SubjectKind::TvShow, name.to_lowercase(), name).with_category_hint("video")
    })
}

fn year_of(value: &str) -> Option<u16> {
    let year = value.get(..4)?.parse().ok()?;
    (1870..=2200).contains(&year).then_some(year)
}

/// A day without a time counts from its local noon, so it stays that day.
fn on(day: &str, times: Times) -> Option<ListWatch> {
    is_valid_date(day).then(|| ListWatch {
        episode: None,
        at: Some((day.to_owned(), noon(day, times.tz_at))),
    })
}

// ---- IMDb ----

/// "Your ratings" and "Your watchlist" as CSV. A rating is not a day
/// watched, so its date only serves to choose a period.
fn imdb(text: &str, list: &mut List, _times: Times) -> Result<(), Refusal> {
    let mut records = Records::of(text);
    let columns = Columns::read(&mut records);
    if !columns.has(&["const", "title", "title type"]) {
        return Err(bad(
            "this is not a list from IMDb; export your ratings or your watchlist there",
        ));
    }
    for record in records {
        let get = |name: &str| columns.get(&record, name);
        let id = get("const");
        let title = get("title");
        let kind: String = get("title type")
            .to_lowercase()
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect();
        let year = year_of(get("year"));
        let subject = match kind.as_str() {
            "movie" | "tvmovie" | "short" | "tvshort" | "video" | "tvspecial" => {
                classify::movie_item(title, year, None).map(|m| m.subject)
            }
            "tvseries" | "tvminiseries" => show(title),
            _ => None,
        };
        let Some(mut subject) = subject.filter(|_| is_imdb_id(id)) else {
            list.skipped += 1;
            continue;
        };
        // The key Stremio's titles have, so they meet.
        subject.canonical_key = format!("imdb:{id}");
        let movie = subject.kind == SubjectKind::Movie;
        let rating = whole(get("your rating"));
        // Rating a series does not say how much of it was seen.
        let status = match (rating, movie) {
            (Some(_), true) => Some(MarkStatus::Finished),
            (Some(_), false) => None,
            (None, _) => Some(MarkStatus::Planned),
        };
        let day = [get("date rated"), get("created")]
            .into_iter()
            .find(|d| is_valid_date(d))
            .map(str::to_owned);
        let item = ListItem {
            key: id.to_owned(),
            what: ListWhat::Title { subject, year },
            status,
            rating,
            watches: Vec::new(),
            watched: None,
            total: None,
        };
        list.add(item, day)?;
    }
    Ok(())
}

// ---- Goodreads ----

fn goodreads(text: &str, list: &mut List) -> Result<(), Refusal> {
    let mut records = Records::of(text);
    let columns = Columns::read(&mut records);
    if !columns.has(&["title", "author", "exclusive shelf"]) {
        return Err(bad(
            "this is not a library export from Goodreads; export your library there",
        ));
    }
    // The volumes of a series that share a title keep what tells them apart.
    let mut volumes: HashMap<(String, String), u32> = HashMap::new();
    for record in Records::of(text).skip(1) {
        let title = without_series(columns.get(&record, "title")).to_lowercase();
        let author = columns.get(&record, "author").to_lowercase();
        *volumes.entry((title, author)).or_default() += 1;
    }
    for record in records {
        let get = |name: &str| columns.get(&record, name);
        let full = get("title");
        let short = without_series(full);
        let of = (short.to_lowercase(), get("author").to_lowercase());
        let one = volumes.get(&of).is_none_or(|n| *n == 1);
        let title = classify::clean_text(if one { short } else { full });
        let author = classify::clean_text(get("author"));
        let status = match get("exclusive shelf").to_lowercase().as_str() {
            "read" => Some(MarkStatus::Finished),
            "currently-reading" => Some(MarkStatus::InProgress),
            "to-read" => Some(MarkStatus::Planned),
            "did-not-finish" | "dnf" | "abandoned" => Some(MarkStatus::Dropped),
            _ => None,
        };
        let day = get("date read").replace('/', "-");
        let day = is_valid_date(&day).then_some(day);
        let id = get("book id");
        let key = if id.is_empty() {
            format!("{}|{}", title.to_lowercase(), author.to_lowercase())
        } else {
            id.chars().take(64).collect()
        };
        let pages = get("number of pages").parse::<u32>().ok();
        let item = ListItem {
            key,
            what: ListWhat::Book(BookInput {
                title,
                author,
                pages: pages.filter(|p| *p > 0),
                finished_date: day.clone(),
                ..BookInput::default()
            }),
            status,
            rating: stars(get("my rating")),
            watches: Vec::new(),
            watched: None,
            total: None,
        };
        list.add(item, day)?;
    }
    Ok(())
}

// ---- MyAnimeList ----

/// `&amp;` and the like.
fn unescape(text: &str, out: &mut String) {
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.bytes().take(12).position(|b| b == b';');
        let known = end.and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                name => {
                    let number = name.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, end + 1))
        });
        let (c, len) = known.unwrap_or(('&', 1));
        out.push(c);
        rest = &rest[len..];
    }
    out.push_str(rest);
}

/// Calls `each` for every `<anime>` and `<manga>` with its fields. Comments
/// of the user are text (`CDATA`), whatever they contain. `None`: not such a
/// file, or cut off.
fn mal_entries<'a>(
    text: &'a str,
    mut each: impl FnMut(&str, &HashMap<&'a str, String>) -> Result<(), Refusal>,
) -> Result<Option<()>, Refusal> {
    let mut rest = text;
    let mut root = false;
    let mut entry: Option<(&str, HashMap<&str, String>)> = None;
    let mut tag = "";
    let mut value = String::new();
    while let Some(at) = rest.find('<') {
        if !tag.is_empty() {
            unescape(&rest[..at], &mut value);
        }
        rest = &rest[at..];
        let (start, end) = if rest.starts_with("<![CDATA[") {
            (9, "]]>")
        } else if rest.starts_with("<!--") {
            (4, "-->")
        } else {
            (1, ">")
        };
        let Some(length) = rest[start..].find(end) else {
            return Ok(None);
        };
        let inner = &rest[start..start + length];
        rest = &rest[start + length + end.len()..];
        if start == 9 {
            if !tag.is_empty() {
                value.push_str(inner);
            }
            continue;
        }
        if start == 4 || inner.starts_with(['?', '!']) || inner.ends_with('/') {
            continue;
        }
        if let Some(closed) = inner.strip_prefix('/') {
            let closed = closed.trim();
            match &mut entry {
                Some((kind, fields)) if *kind == closed => {
                    each(kind, fields)?;
                    entry = None;
                }
                Some((_, fields)) if tag == closed => {
                    fields.insert(tag, value.trim().to_owned());
                }
                _ => {}
            }
            tag = "";
        } else {
            let name = inner.split_whitespace().next().unwrap_or_default();
            root |= name == "myanimelist";
            if entry.is_some() {
                tag = name;
            } else if name == "anime" || name == "manga" {
                entry = Some((name, HashMap::new()));
            }
        }
        value.clear();
    }
    Ok((root && entry.is_none()).then_some(()))
}

fn mal(text: &str, list: &mut List, times: Times) -> Result<(), Refusal> {
    let read = mal_entries(text, |kind, fields| {
        let get = |name: &str| fields.get(name).map_or("", String::as_str);
        let number = |name: &str| get(name).parse::<u32>().ok();
        let status = match get("my_status").to_lowercase().as_str() {
            "watching" | "reading" | "1" => Some(MarkStatus::InProgress),
            "completed" | "2" => Some(MarkStatus::Finished),
            "on-hold" | "3" => Some(MarkStatus::OnHold),
            "dropped" | "4" => Some(MarkStatus::Dropped),
            "plan to watch" | "plan to read" | "6" => Some(MarkStatus::Planned),
            _ => None,
        };
        let day = |name: &str| Some(get(name).to_owned()).filter(|d| is_valid_date(d));
        let (start, finish) = (day("my_start_date"), day("my_finish_date"));
        let manga = kind == "manga";
        let id = number(if manga {
            "manga_mangadb_id"
        } else {
            "series_animedb_id"
        });
        let title = get(if manga { "manga_title" } else { "series_title" });
        let series_type = get("series_type").to_lowercase();
        let (what, watches, watched, total) = if manga {
            let before = |s: &String| finish.as_ref().is_none_or(|f| s <= f);
            let book = BookInput {
                title: classify::clean_text(title),
                started_date: start.filter(before),
                finished_date: finish.clone(),
                ..BookInput::default()
            };
            (Some(ListWhat::Book(book)), Vec::new(), None, None)
        } else {
            let watches = finish.as_deref().and_then(|d| on(d, times));
            let watches: Vec<_> = watches.into_iter().collect();
            let title_of = |subject| ListWhat::Title {
                subject,
                year: None,
            };
            match series_type.as_str() {
                "music" => (None, watches, None, None),
                "movie" => {
                    let movie = classify::movie_item(title, None, None);
                    (movie.map(|m| title_of(m.subject)), watches, None, None)
                }
                _ => (
                    show(title).map(title_of),
                    watches,
                    number("my_watched_episodes"),
                    number("series_episodes").filter(|n| *n > 0),
                ),
            }
        };
        let (Some(id), Some(what)) = (id, what) else {
            list.skipped += 1;
            return Ok(());
        };
        let item = ListItem {
            key: format!("{kind}:{id}"),
            what,
            status,
            rating: whole(get("my_score")),
            watches,
            watched,
            total,
        };
        list.add(item, if manga { finish } else { None })
    })?;
    read.ok_or_else(|| bad("this is not a list from MyAnimeList, or it is damaged"))
}

// ---- TV Time ----

/// The files of the export that are read, in the order they are applied:
/// the newest log of episodes wins over the older ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TvFile {
    Shows,
    Movies,
    Seen,
    Followed,
    Ratings,
}

impl TvFile {
    /// By the start of the name: a browser may save "… (1).csv".
    fn of(name_lower: &str) -> Option<Self> {
        let base = name_lower.rsplit(['/', '\\']).next()?;
        if !base.ends_with(".csv") {
            return None;
        }
        [
            ("tracking-prod-records-v2", Self::Shows),
            ("tracking-prod-records", Self::Movies),
            ("seen_episode", Self::Seen),
            ("followed_tv_show", Self::Followed),
            ("tv_show_rate", Self::Ratings),
        ]
        .into_iter()
        .find(|(start, _)| base.starts_with(start))
        .map(|(_, file)| file)
    }

    fn of_header(text: &str) -> Option<Self> {
        let columns = Columns::read(&mut Records::of(text));
        [
            (&["key", "s_id", "series_name"][..], Self::Shows),
            (&["type", "entity_type", "movie_name"][..], Self::Movies),
        ]
        .into_iter()
        .find(|(names, _)| columns.has(names))
        .map(|(_, file)| file)
    }
}

fn zip_files(mut file: File) -> Result<Vec<(TvFile, String)>, Refusal> {
    let limits = zip::Limits {
        max_selected: 16,
        max_entry: MAX_FILE,
        max_total: 4 * MAX_FILE,
        ..zip::Limits::default()
    };
    let kind = |name: &str| TvFile::of(&name.to_lowercase());
    let entries = zip::list_entries(&mut file, &limits, |name| kind(name).is_some())
        .map_err(|e| bad(e.to_string()))?;
    let mut files = Vec::new();
    for entry in entries {
        if let Some(kind) = kind(&entry.name) {
            let reader = zip::open_entry(&mut file, &entry).map_err(|e| bad(e.to_string()))?;
            files.push((kind, text_of(reader)?));
        }
    }
    if files.is_empty() {
        return Err((
            ErrorCode::NotFound,
            "this ZIP is not an export from TV Time: it has none of its tracking files".into(),
        ));
    }
    files.sort_by_key(|(kind, _)| *kind);
    Ok(files)
}

#[derive(Default)]
struct TvShow {
    id: String,
    name: String,
    followed: bool,
    later: bool,
    archived: bool,
    rating: Option<u8>,
    /// Season and number -> when it was watched (`None`: not known).
    episodes: BTreeMap<(u32, u32), BTreeSet<Option<UtcMillis>>>,
}

#[derive(Default)]
struct TvMovie {
    name: String,
    year: Option<u16>,
    watched: bool,
    later: bool,
    days: BTreeSet<UtcMillis>,
}

#[derive(Default)]
struct TvTime {
    shows: Vec<TvShow>,
    by_id: HashMap<String, usize>,
    by_name: HashMap<String, usize>,
    movies: BTreeMap<String, TvMovie>,
    episodes: usize,
    /// The log the episodes are from.
    log: Option<TvFile>,
}

/// A whole number; the export writes some as `1e+00`.
fn int(value: &str) -> Option<u32> {
    value.parse().ok().or_else(|| {
        let n = value.parse::<f64>().ok()?;
        (n.fract() == 0.0 && (0.0..1e9).contains(&n)).then_some(n as u32)
    })
}

fn yes(value: &str) -> bool {
    value == "1" || value.eq_ignore_ascii_case("true")
}

/// `2021-11-12 17:11:33`, `2022-03-18T00:03:26Z`: UTC.
fn utc(value: &str) -> Option<UtcMillis> {
    let day = value.get(..10).filter(|d| is_valid_date(d))?;
    let part = |range: std::ops::Range<usize>| value.get(range)?.parse::<i64>().ok();
    let (h, m, s) = (part(11..13)?, part(14..16)?, part(17..19)?);
    if !(0..24).contains(&h) || !(0..60).contains(&m) || !(0..=60).contains(&s) {
        return None;
    }
    Some(noon(day, |_| 0) - DAY_MS / 2 + ((h * 60 + m) * 60 + s) * 1000)
}

impl TvTime {
    /// The show with this id, or with this name where a file has no ids.
    fn show(&mut self, id: &str, name: &str) -> Option<&mut TvShow> {
        let id = if id == "0" { "" } else { id };
        let name = classify::clean_text(name);
        let lower = name.to_lowercase();
        let named = self.by_name.get(&lower).copied();
        let at = match self.by_id.get(id) {
            Some(at) if !id.is_empty() => *at,
            _ => match named.filter(|at| id.is_empty() || self.shows[*at].id.is_empty()) {
                Some(at) if !lower.is_empty() => at,
                _ if id.is_empty() && lower.is_empty() => return None,
                _ => {
                    self.shows.push(TvShow::default());
                    self.shows.len() - 1
                }
            },
        };
        if !id.is_empty() {
            self.shows[at].id = id.chars().take(64).collect();
            self.by_id.insert(id.to_owned(), at);
        }
        if !lower.is_empty() {
            self.by_name.entry(lower).or_insert(at);
            if self.shows[at].name.is_empty() {
                self.shows[at].name = name;
            }
        }
        Some(&mut self.shows[at])
    }

    fn episode(
        &mut self,
        (id, name): (&str, &str),
        number: Option<(u32, u32)>,
        at: Option<UtcMillis>,
    ) -> Result<(), Refusal> {
        let Some((season, episode)) = number.filter(|(s, e)| *s <= 100_000 && *e <= 100_000) else {
            return Ok(());
        };
        self.episodes += 1;
        if self.episodes > MAX_EPISODES {
            return Err(bad("the file has more episodes than can be imported"));
        }
        if let Some(show) = self.show(id, name) {
            show.episodes
                .entry((season, episode))
                .or_default()
                .insert(at);
        }
        Ok(())
    }

    fn add_file(&mut self, file: TvFile, text: &str, times: Times) -> Result<(), Refusal> {
        let mut records = Records::of(text);
        let columns = Columns::read(&mut records);
        // An older log is read only when there is no newer one.
        let log = self.log.is_none_or(|from| from == file);
        let (mut rows, mut known) = (false, false);
        for record in records {
            if self.shows.len() + self.movies.len() > MAX_ITEMS {
                return Err(bad(format!("the file has more than {MAX_ITEMS} entries")));
            }
            let get = |name: &str| columns.get(&record, name);
            // Marked as seen together with others: the day is when that was.
            let when = |at: Option<UtcMillis>| {
                at.filter(|_| get("bulk_type").is_empty())
                    .filter(|at| (OLDEST_WATCH..=times.now + DAY_MS).contains(at))
            };
            let number = || {
                let pair = |s: &str, e: &str| Some((int(get(s))?, int(get(e))?));
                pair("s_no", "ep_no")
                    .filter(|(_, e)| *e > 0)
                    .or_else(|| pair("season_number", "episode_number"))
            };
            let series = (get("s_id"), get("series_name"));
            match file {
                TvFile::Shows => {
                    let key = get("key");
                    rows = true;
                    known |= [
                        "user-series-",
                        "watch-episode-",
                        "rewatch-episode-",
                        "tracking-",
                    ]
                    .iter()
                    .any(|start| key.starts_with(start));
                    if key.starts_with("user-series-") {
                        let (followed, later, archived) = (
                            yes(get("is_followed")),
                            yes(get("is_for_later")),
                            yes(get("is_archived")),
                        );
                        if let Some(show) = self.show(series.0, series.1) {
                            show.followed |= followed;
                            show.later |= later;
                            show.archived |= archived;
                        }
                    } else if key.starts_with("watch-episode-")
                        || key.starts_with("rewatch-episode-")
                    {
                        self.episode(series, number(), when(utc(get("created_at"))))?;
                    }
                }
                TvFile::Movies => {
                    let kind = get("type");
                    let seen = matches!(kind, "watch" | "rewatch");
                    if get("entity_type") == "movie" {
                        self.movie(&columns, &record, seen, when);
                    } else if seen && log && !series.1.is_empty() {
                        let id = Some(series.0).filter(|id| !id.is_empty());
                        let series = (id.unwrap_or(get("series_id")), series.1);
                        self.episode(series, number(), when(utc(get("created_at"))))?;
                    }
                }
                TvFile::Seen if log => {
                    let number = int(get("episode_season_number")).zip(int(get("episode_number")));
                    let at = when(utc(get("created_at")));
                    self.episode(("", get("tv_show_name")), number, at)?;
                }
                TvFile::Seen => break,
                TvFile::Followed => {
                    if let Some(show) = self.show(get("tv_show_id"), get("tv_show_name")) {
                        show.followed = true;
                        show.archived |= yes(get("archived"));
                    }
                }
                TvFile::Ratings => {
                    let rating = stars(get("rating"));
                    if let Some(show) = self.show(get("tv_show_id"), get("tv_show_name")) {
                        show.rating = rating.or(show.rating);
                    }
                }
            }
        }
        if rows && !known {
            return Err(bad(
                "this TV Time file is written in a way 2LogIt does not know; please report it",
            ));
        }
        if self.episodes > 0 {
            self.log.get_or_insert(file);
        }
        Ok(())
    }

    fn movie(
        &mut self,
        columns: &Columns,
        record: &[String],
        seen: bool,
        when: impl Fn(Option<UtcMillis>) -> Option<UtcMillis>,
    ) {
        let get = |name: &str| columns.get(record, name);
        let name = classify::clean_text(get("movie_name"));
        let uuid = get("uuid");
        let later = get("type") == "towatch";
        if name.is_empty() || !(seen || later) {
            return;
        }
        let key = if uuid.is_empty() {
            format!("movie:{}", name.to_lowercase())
        } else {
            format!("movie:{}", uuid.chars().take(64).collect::<String>())
        };
        let movie = self.movies.entry(key).or_default();
        movie.name = name;
        movie.year = movie.year.or(year_of(get("release_date")));
        movie.watched |= seen;
        movie.later |= later;
        if seen {
            // The day of the watch is in a key ("watch-date-1636736493").
            let exact = get("watch_date_range_key")
                .split_once("watch-date-")
                .and_then(|(_, rest)| rest.split(|c: char| !c.is_ascii_digit()).next())
                .and_then(|digits| digits.parse::<i64>().ok())
                .and_then(|secs| secs.checked_mul(1000));
            movie
                .days
                .extend(when(exact).or_else(|| when(utc(get("created_at")))));
        }
    }
}

fn tv_time(files: Vec<(TvFile, String)>, list: &mut List, times: Times) -> Result<(), Refusal> {
    let mut all = TvTime::default();
    for (file, text) in files {
        all.add_file(file, &text, times)?;
    }
    let local = |at: UtcMillis| {
        let days = (at + i64::from((times.tz_at)(at)) * 60_000).div_euclid(DAY_MS);
        (twologit_storage::game_queries::civil_date(days), at)
    };
    for show_ in all.shows {
        let seen = !show_.episodes.is_empty();
        if !(seen || show_.followed || show_.later || show_.archived || show_.rating.is_some()) {
            continue;
        }
        let Some(subject) = show(&show_.name) else {
            list.skipped += 1;
            continue;
        };
        // TV Time does not say that a show is finished.
        let status = match (seen, show_.later || show_.archived) {
            (true, true) => Some(MarkStatus::OnHold),
            (true, false) if show_.followed => Some(MarkStatus::InProgress),
            (false, _) if show_.later || show_.followed && !show_.archived => {
                Some(MarkStatus::Planned)
            }
            _ => None,
        };
        let watches = show_
            .episodes
            .into_iter()
            .flat_map(|(number, mut at)| {
                if at.len() > 1 {
                    at.remove(&None);
                }
                at.into_iter().map(move |at| (number, at))
            })
            .map(|(number, at)| ListWatch {
                episode: Some(number),
                at: at.map(local),
            })
            .collect();
        let key = if show_.id.is_empty() {
            format!("show:{}", show_.name.to_lowercase())
        } else {
            show_.id
        };
        let item = ListItem {
            key,
            what: ListWhat::Title {
                subject,
                year: None,
            },
            status,
            rating: show_.rating,
            watches,
            watched: None,
            total: None,
        };
        list.add(item, None)?;
    }
    for (key, movie) in all.movies {
        let Some(found) = classify::movie_item(&movie.name, movie.year, None) else {
            list.skipped += 1;
            continue;
        };
        let item = ListItem {
            key,
            what: ListWhat::Title {
                subject: found.subject,
                year: movie.year,
            },
            status: Some(if movie.watched {
                MarkStatus::Finished
            } else {
                MarkStatus::Planned
            }),
            rating: None,
            watches: movie
                .days
                .into_iter()
                .map(|at| ListWatch {
                    episode: None,
                    at: Some(local(at)),
                })
                .collect(),
            watched: None,
            total: None,
        };
        list.add(item, None)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::zip::testzip::{TestEntry, build};
    use super::*;

    const TIMES: Times = Times {
        now: 1_800_000_000_000,
        tz_at: |_| 120,
    };

    fn open(source: ListSource, name: &str, bytes: &[u8]) -> Result<List, Refusal> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        read(source, path.to_str().unwrap(), TIMES)
    }

    fn shown(list: &List) -> Vec<&ListFileItem> {
        list.found.iter().map(|f| &f.shown).collect()
    }

    /// (title, kind, status, rating), by title.
    fn short(list: &List) -> Vec<(&str, ListItemKind, Option<MarkStatus>, Option<u8>)> {
        shown(list)
            .iter()
            .map(|i| (i.title.as_str(), i.kind, i.status, i.rating))
            .collect()
    }

    use ListItemKind::{Book, Movie, Show};
    use MarkStatus::{Dropped, Finished, InProgress, OnHold, Planned};

    #[test]
    fn imdb_ratings_and_watchlist() {
        let ratings = "Const,Your Rating,Date Rated,Title,Original Title,URL,Title Type,IMDb Rating,Runtime (mins),Year,Genres,Num Votes,Release Date,Directors\n\
            tt0000001,9,2024-03-01,\"Film, The\",x,https://x/,Movie,8.1,120,2019,\"Drama, War\",5,2019-01-01,Someone\n\
            tt0000002,7,2024-03-02,Series,x,https://x/,TV Series,8.1,50,2008,Drama,5,2008-01-01,\n\
            tt0000003,8,2024-03-02,Series: Pilot,x,https://x/,TV Episode,8.1,50,2008,Drama,5,2008-01-01,\n\
            tt0000004,8,2024-03-02,Game,x,https://x/,Video Game,8.1,50,2008,Drama,5,2008-01-01,\n\
            bad,8,2024-03-02,No id,x,https://x/,Movie,8.1,50,2008,Drama,5,2008-01-01,\n";
        let list = open(ListSource::Imdb, "ratings.csv", ratings.as_bytes()).unwrap();
        assert_eq!(
            short(&list),
            [
                ("Film, The", Movie, Some(Finished), Some(9)),
                ("Series", Show, None, Some(7)),
            ]
        );
        assert_eq!(list.skipped, 3);
        let film = &list.found[0];
        assert_eq!(
            (film.shown.year, &film.shown.dates[..]),
            (Some(2019), &["2024-03-01".to_owned()][..])
        );
        assert!(
            film.item.watches.is_empty(),
            "the day it was rated, not watched"
        );
        let ListWhat::Title { subject, .. } = &film.item.what else {
            panic!()
        };
        assert_eq!(
            (
                subject.canonical_key.as_str(),
                subject.detected_name.as_str()
            ),
            ("imdb:tt0000001", "Film, The (2019)")
        );

        // The columns are found by name, and older files write the types so.
        let watchlist = "\u{feff}Position,Const,Created,Modified,Description,Title,URL,Title Type,Year,Your Rating,Date Rated\r\n\
            1,tt0000005,2024-05-01,2024-05-01,,Later,https://x/,movie,2030,,\r\n\
            2,tt0000006,2024-05-01,2024-05-01,,Soon,https://x/,tvMiniSeries,2030,,\r\n\
            3,tt0000007,2024-05-01,2024-05-01,,Seen,https://x/,tvMovie,2010,6,2023-01-01\r\n";
        let list = open(ListSource::Imdb, "x.csv", watchlist.as_bytes()).unwrap();
        assert_eq!(
            short(&list),
            [
                ("Later", Movie, Some(Planned), None),
                ("Seen", Movie, Some(Finished), Some(6)),
                ("Soon", Show, Some(Planned), None),
            ]
        );
    }

    #[test]
    fn a_goodreads_library() {
        let csv = "Book Id,Title,Author,Author l-f,Additional Authors,ISBN,ISBN13,My Rating,Average Rating,Publisher,Binding,Number of Pages,Year Published,Original Publication Year,Date Read,Date Added,Bookshelves,Bookshelves with positions,Exclusive Shelf,My Review,Spoiler,Private Notes,Read Count,Owned Copies\n\
            1,\"Dune (Dune, #1)\",Frank  Herbert,\"Herbert, Frank\",,\"=\"\"0441\"\"\",\"=\"\"978\"\"\",5,4.2,Ace,Paperback,604,1990,1965,2024/03/01,2023/01/05,,,read,\"Long,\nreview\",,,1,0\n\
            2,Now,A,,,,,0,4,,,,,,,2023/01/05,,,currently-reading,,,,1,0\n\
            3,Later (2nd Edition),B,,,,,0,4,,,0,,,,2023/01/05,,,to-read,,,,0,0\n\
            4,Never,C,,,,,2,4,,,10,,,,2023/01/05,,,did-not-finish,,,,0,0\n\
            5,Kept,D,,,,,0,4,,,10,,,,2023/01/05,,,my-own-shelf,,,,0,0\n";
        let list = open(
            ListSource::Goodreads,
            "goodreads_library_export.csv",
            csv.as_bytes(),
        )
        .unwrap();
        assert_eq!(
            short(&list),
            [
                ("Dune", Book, Some(Finished), Some(10)),
                ("Kept", Book, None, None),
                ("Later (2nd Edition)", Book, Some(Planned), None),
                ("Never", Book, Some(Dropped), Some(4)),
                ("Now", Book, Some(InProgress), None),
            ]
        );
        let ListWhat::Book(dune) = &list.found[0].item.what else {
            panic!()
        };
        assert_eq!(
            (
                dune.author.as_str(),
                dune.pages,
                dune.finished_date.as_deref()
            ),
            ("Frank Herbert", Some(604), Some("2024-03-01"))
        );
        assert_eq!(list.found[0].item.key, "1");
    }

    const MAL: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" ?>\n<!-- Created by XML Export <anime> -->\n\
        <myanimelist>\n<myinfo><user_id>1</user_id><user_name>someone</user_name></myinfo>\n\
        <anime><series_animedb_id>1</series_animedb_id><series_title><![CDATA[Bebop & Co <3]]></series_title><series_type>TV</series_type><series_episodes>26</series_episodes><my_watched_episodes>26</my_watched_episodes><my_start_date>0000-00-00</my_start_date><my_finish_date>2020-02-02</my_finish_date><my_score>9</my_score><my_status>Completed</my_status><my_comments><![CDATA[</anime><my_score>1</my_score>]]></my_comments><my_tags/></anime>\n\
        <anime><series_animedb_id>2</series_animedb_id><series_title>A Film &amp; More &#33;</series_title><series_type>Movie</series_type><series_episodes>1</series_episodes><my_watched_episodes>0</my_watched_episodes><my_finish_date>0000-00-00</my_finish_date><my_score>0</my_score><my_status>Plan to Watch</my_status></anime>\n\
        <anime><series_animedb_id>3</series_animedb_id><series_title>Song</series_title><series_type>Music</series_type><my_status>Completed</my_status></anime>\n\
        </myanimelist>";

    #[test]
    fn a_myanimelist_list_packed_or_not() {
        let list = open(ListSource::Myanimelist, "animelist.xml", MAL.as_bytes()).unwrap();
        assert_eq!(
            short(&list),
            [
                ("A Film & More !", Movie, Some(Planned), None),
                ("Bebop & Co <3", Show, Some(Finished), Some(9)),
            ]
        );
        assert_eq!(list.skipped, 1);
        let show = shown(&list)[1];
        assert_eq!(
            (show.episodes, show.total, show.dates.len()),
            (Some(26), Some(26), 1)
        );

        use std::io::Write;
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(MAL.as_bytes()).unwrap();
        let packed = open(
            ListSource::Myanimelist,
            "animelist.xml.gz",
            &gz.finish().unwrap(),
        )
        .unwrap();
        assert_eq!(short(&packed), short(&list));

        let manga = "<myanimelist><manga><manga_mangadb_id>7</manga_mangadb_id><manga_title><![CDATA[Ink]]></manga_title><my_start_date>2021-01-01</my_start_date><my_finish_date>0000-00-00</my_finish_date><my_score>8</my_score><my_status>Reading</my_status></manga></myanimelist>";
        let manga = open(ListSource::Myanimelist, "mangalist.xml", manga.as_bytes()).unwrap();
        assert_eq!(short(&manga), [("Ink", Book, Some(InProgress), Some(8))]);
        // Cut off in the middle: not half a list.
        let cut = &MAL.as_bytes()[..MAL.len() - 200];
        assert!(open(ListSource::Myanimelist, "a.xml", cut).is_err());
    }

    const SHOWS: &str = "key,s_id,series_name,s_no,ep_no,season_number,episode_number,created_at,bulk_type,is_followed,is_for_later,is_archived\n\
        tracking-stats,,,,,,,2021-01-01 00:00:00,,,,\n\
        user-series-1,11,Long Show,,,,,2021-01-01 00:00:00,,true,false,false\n\
        watch-episode-1,11,Long Show,1,1,,,2021-11-12 23:11:33,,,,\n\
        rewatch-episode-1,11,Long Show,1,1,,,2022-03-18T00:03:26Z,,,,\n\
        watch-episode-2,11,Long Show,,,1,2,2021-11-13 10:00:00,season,,,\n\
        watch-episode-3,11,Long Show,0,1,,,0001-01-01 00:00:00,,,,\n\
        user-series-2,12,Set Aside,,,,,2021-01-01 00:00:00,,true,false,true\n\
        watch-episode-4,12,Set Aside,2e+00,3e+00,,,2021-11-12 10:00:00,,,,\n\
        user-series-3,13,Not Begun,,,,,2021-01-01 00:00:00,,true,true,false\n\
        user-series-4,14,Left,,,,,2021-01-01 00:00:00,,false,false,false\n";
    const MOVIES: &str = "type,entity_type,uuid,movie_name,release_date,watch_date_range_key,created_at,series_name,season_number,episode_number\n\
        watch,movie,u1,Film,2019-05-01 00:00:00,watch-date-1636736493,2021-11-20 00:00:00,,,\n\
        rewatch,movie,u1,Film,2019-05-01 00:00:00,,2022-01-01 12:00:00,,,\n\
        towatch,movie,u2,Later,0001-01-01,,2022-01-01 12:00:00,,,\n\
        follow,movie,u3,Only Followed,2001-01-01,,2022-01-01 12:00:00,,,\n\
        count-watch-movie,,,,,,,,,\n\
        watch,episode,u9,,,,2015-01-01 12:00:00,Long Show,9,9\n";

    #[test]
    fn a_tv_time_export() {
        let zip = build(&[
            TestEntry::new("tracking-prod-records.csv", MOVIES.as_bytes()),
            TestEntry::new("gdpr/tracking-prod-records-v2.csv", SHOWS.as_bytes()),
            TestEntry::new(
                "tv_show_rate.csv",
                b"tv_show_id,tv_show_name,rating\n11,Long Show,4.5\n",
            ),
            TestEntry::new(
                "followed_tv_show.csv",
                b"tv_show_id,tv_show_name,archived\n15,Old Follow,0\n",
            ),
            TestEntry::new("user.csv", b"email\nme@example.com\n"),
        ]);
        let list = open(ListSource::Tvtime, "tv-time.zip", &zip).unwrap();
        assert_eq!(
            short(&list),
            [
                ("Film", Movie, Some(Finished), None),
                ("Later", Movie, Some(Planned), None),
                ("Long Show", Show, Some(InProgress), Some(9)),
                ("Not Begun", Show, Some(Planned), None),
                ("Old Follow", Show, Some(Planned), None),
                ("Set Aside", Show, Some(OnHold), None),
            ]
        );
        let long = &list.found[2];
        assert_eq!(long.item.key, "11");
        assert_eq!(long.shown.episodes, Some(3), "the older log adds nothing");
        // 23:11 UTC is the next day here.
        assert_eq!(long.shown.dates, ["2021-11-13", "2022-03-18"]);
        let unknown: Vec<_> = long
            .item
            .watches
            .iter()
            .filter(|w| w.at.is_none())
            .filter_map(|w| w.episode)
            .collect();
        assert_eq!(unknown, [(0, 1), (1, 2)], "no day is made up");
        assert_eq!(list.found[0].shown.dates, ["2021-11-12", "2022-01-01"]);
        assert_eq!(list.found[1].shown.year, None);
        assert_eq!(list.found[5].item.watches[0].episode, Some((2, 3)));

        // One file alone, also under another name; and only the old log.
        let one = open(ListSource::Tvtime, "renamed.csv", MOVIES.as_bytes()).unwrap();
        assert_eq!(short(&one).len(), 3);
        let seen = "episode_season_number,episode_number,user_id,episode_id,created_at,updated_at,tv_show_name\n1,2,5,6,2018-01-01 10:00:00,,Old Show\n";
        let old = open(
            ListSource::Tvtime,
            "seen_episode_latest.csv",
            seen.as_bytes(),
        )
        .unwrap();
        assert_eq!(
            (short(&old)[0].0, old.found[0].shown.episodes),
            ("Old Show", Some(1))
        );
        let more = "episode_season_number,episode_number,created_at,tv_show_name\n1,3,2018-01-01 10:00:00,Old Show\n";
        let zip = build(&[
            TestEntry::new("seen_episode_latest.csv", seen.as_bytes()),
            TestEntry::new("seen_episode.csv", more.as_bytes()),
        ]);
        let both = open(ListSource::Tvtime, "old.zip", &zip).unwrap();
        assert_eq!(both.found[0].shown.episodes, Some(2));
        let other = "key,s_id,series_name\nsomething-new,1,Show\n";
        assert!(open(ListSource::Tvtime, "x.csv", other.as_bytes()).is_err());
    }

    #[test]
    fn other_files_are_refused() {
        for source in ListSource::ALL {
            for (name, bytes) in [
                ("a.csv", &b"a,b\n1,2\n"[..]),
                ("a.xml", b"<html><body>no</body></html>"),
                ("a.xml.gz", b"not packed"),
                ("a.zip", b"PK"),
                ("a.json", b"{}"),
            ] {
                let refused = open(*source, name, bytes)
                    .err()
                    .unwrap_or_else(|| panic!("{source:?} {name}"));
                assert!(!refused.1.contains("a."), "no path: {}", refused.1);
            }
        }
        // Two volumes of one title stay two, and odd keys are left out.
        let long = "x".repeat(600);
        let csv = format!(
            "Book Id,Title,Author,Exclusive Shelf\n1,\"Bone (Bone, #1)\",S,read\n2,\"Bone (Bone, #2)\",S,read\n\
             3,\"T (Series (Sub), #1)\",S,read\n\u{0}4,Odd,S,read\n,{long},{long},read\n"
        );
        let list = open(ListSource::Goodreads, "g.csv", csv.as_bytes()).unwrap();
        let titles: Vec<_> = shown(&list).iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles[..3], ["Bone (Bone, #1)", "Bone (Bone, #2)", "T"]);
        assert_eq!((list.found.len(), list.skipped), (4, 1));
        // Names that cannot be stored are left out, so the rest can be.
        let csv = "Const,Title,Title Type,Your Rating\ntt0000001,http://example,Movie,5\ntt0000002,Fine,Movie,5\n";
        let list = open(ListSource::Imdb, "r.csv", csv.as_bytes()).unwrap();
        assert_eq!((list.found.len(), list.skipped), (1, 1));
    }
}
