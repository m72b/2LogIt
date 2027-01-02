//! Lists imported from IMDb, TV Time, MyAnimeList and Goodreads (migration
//! 0013, ADR 0015).
//!
//! An item keeps the site's own id, so importing a list again finds it. Only
//! what is missing is added, and a status or rating follows the list only
//! while it is still the one the list gave. Days and episodes watched never
//! add time to a total.

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::query::{
    BookInput, ImportedEpisode, ImportedProgress, ImportedTitle, LIST_FILE_PAGE,
    LetterboxdImported, ListSource, MarkStatus,
};
use twologit_core::{SubjectKind, SubjectRef, UtcMillis, ValidationError};

use crate::error::{Error, Result};
use crate::letterboxd::{Known, title_and_year, title_key};
use crate::marks::{effective_mark, write_mark};

/// Most episodes [`imported_title`] returns.
const MAX_EPISODES: i64 = 5_000;

/// An item of a list, checked, as [`import`] stores it.
#[derive(Debug, Clone)]
pub struct ListItem {
    /// The site's id.
    pub key: String,
    pub what: ListWhat,
    pub status: Option<MarkStatus>,
    pub rating: Option<u8>,
    pub watches: Vec<ListWatch>,
    /// Episodes watched, for a list that only counts them.
    pub watched: Option<u32>,
    pub total: Option<u32>,
}

#[derive(Debug, Clone)]
pub enum ListWhat {
    /// A movie or show.
    Title {
        subject: SubjectRef,
        year: Option<u16>,
    },
    /// Its status and rating are those of the [`ListItem`].
    Book(BookInput),
}

/// A day something was watched; `episode`: season and number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListWatch {
    pub episode: Option<(u32, u32)>,
    /// The local day (`YYYY-MM-DD`) and time; `None`: not known.
    pub at: Option<(String, UtcMillis)>,
}

/// What a list said about an item when it was imported last.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Said {
    status: Option<MarkStatus>,
    rating: Option<u8>,
    watched: Option<u32>,
    total: Option<u32>,
}

/// The value to keep: the list's, as long as nothing else was set here.
fn follow<T: PartialEq + Copy>(here: Option<T>, said: Option<T>, says: Option<T>) -> Option<T> {
    if here == said { says.or(here) } else { here }
}

fn follow_status(
    here: Option<MarkStatus>,
    said: Option<MarkStatus>,
    says: Option<MarkStatus>,
) -> Option<MarkStatus> {
    // "Want to watch" here and seen according to the list: it was seen. Not
    // when the list said so before: then the user wants to see it again.
    if here == Some(MarkStatus::Planned) && says.is_some() && says != said {
        return says;
    }
    follow(here, said, says)
}

/// Add items of a list, all or nothing. Importing them again changes nothing.
pub fn import(
    conn: &mut Connection,
    source: ListSource,
    items: &[ListItem],
    now: UtcMillis,
) -> Result<LetterboxdImported> {
    if items.is_empty() || items.len() > LIST_FILE_PAGE {
        return Err(ValidationError::new(
            "keys",
            format!("must have 1 to {LIST_FILE_PAGE} entries"),
        )
        .into());
    }
    let now = now.max(0);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let claimed = format!(
        "SELECT coalesce(lm.into_subject_id, l.subject_id) FROM list_items AS l
         LEFT JOIN subject_merges AS lm ON lm.subject_id = l.subject_id
         WHERE l.source = '{}' AND l.subject_id IS NOT NULL",
        source.as_str()
    );
    let titles = |kind: SubjectKind| -> Result<Known> {
        let names: Vec<(&str, Option<u16>)> = items
            .iter()
            .filter_map(|item| match &item.what {
                ListWhat::Title { subject, year } if subject.kind == kind => {
                    Some(name_and_year(subject, *year))
                }
                _ => None,
            })
            .collect();
        Known::load(&tx, kind, &names, &claimed)
    };
    let (movies, shows) = (titles(SubjectKind::Movie)?, titles(SubjectKind::TvShow)?);
    let books = KnownBooks::load(&tx, source)?;
    let mut taken = BTreeSet::new();
    let mut taken_books = BTreeSet::new();
    let mut done = LetterboxdImported::default();
    for item in items {
        let row = said(&tx, source, &item.key)?;
        let (new, changed) = match &item.what {
            ListWhat::Title { subject, year } => {
                let known = match subject.kind {
                    SubjectKind::Movie => &movies,
                    SubjectKind::TvShow => &shows,
                    _ => return Err(ValidationError::new("keys", "has another kind").into()),
                };
                let before = match row {
                    Some((id, _, _)) => id,
                    None => match unclaimed(&tx, source, subject)? {
                        Some(id) => Some(id),
                        None => {
                            let (name, year) = name_and_year(subject, *year);
                            known.similar(name, year, &taken)
                        }
                    },
                };
                let id = match before {
                    Some(id) => id,
                    None => new_title(&tx, source, &item.key, subject, now)?,
                };
                taken.insert(crate::merges::resolved(&tx, id)?);
                let last = row.map(|r| r.2);
                let changed = import_title(&tx, source, id, item, last, now)?;
                (before.is_none(), changed)
            }
            ListWhat::Book(book) => {
                let before = match row {
                    Some((_, id, _)) => id,
                    None => books.find(book, &taken_books),
                };
                let last = row.map(|r| r.2);
                let (id, mut changed) = import_book(&tx, before, item, book, last, now)?;
                taken_books.insert(id);
                changed |= say(&tx, source, item, None, Some(id), last)?;
                (before.is_none(), changed)
            }
        };
        match (new, changed) {
            (true, _) => done.added += 1,
            (false, true) => done.updated += 1,
            (false, false) => done.unchanged += 1,
        }
    }
    tx.commit()?;
    Ok(done)
}

/// The name without a "(2019)" at its end, and the year the list gives or
/// the name has: "Doctor Who (2005)" is a show's whole name in some lists.
fn name_and_year(subject: &SubjectRef, year: Option<u16>) -> (&str, Option<u16>) {
    let (name, named) = title_and_year(&subject.detected_name);
    match year {
        Some(y) if named != Some(y) => (&subject.detected_name, year),
        _ => (name, named),
    }
}

type SaidRow = (Option<i64>, Option<i64>, Said);

fn said(conn: &Connection, source: ListSource, key: &str) -> Result<Option<SaidRow>> {
    let row = conn
        .prepare_cached(
            "SELECT subject_id, book_id, status, rating, watched, total
             FROM list_items WHERE source = ?1 AND key = ?2",
        )?
        .query_row(params![source.as_str(), key], |r| {
            Ok((
                r.get::<_, Option<i64>>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<u8>>(3)?,
                r.get::<_, Option<u32>>(4)?,
                r.get::<_, Option<u32>>(5)?,
            ))
        })
        .optional()?;
    row.map(|(subject, book, status, rating, watched, total)| {
        let status = status
            .map(|s| {
                MarkStatus::parse(&s).ok_or(Error::BadStoredValue {
                    column: "list_items.status",
                    value: s,
                })
            })
            .transpose()?;
        Ok((
            subject,
            book,
            Said {
                status,
                rating,
                watched,
                total,
            },
        ))
    })
    .transpose()
}

/// Keep what the list says. Whether that is new.
fn say(
    conn: &Connection,
    source: ListSource,
    item: &ListItem,
    subject_id: Option<i64>,
    book_id: Option<i64>,
    last: Option<Said>,
) -> Result<bool> {
    let says = Said {
        status: item.status,
        rating: item.rating,
        watched: item.watched,
        total: item.total,
    };
    if last == Some(says) {
        return Ok(false);
    }
    conn.prepare_cached(
        "INSERT INTO list_items (source, key, subject_id, book_id, status, rating, watched, total)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (source, key) DO UPDATE SET
             status = excluded.status, rating = excluded.rating,
             watched = excluded.watched, total = excluded.total",
    )?
    .execute(params![
        source.as_str(),
        item.key,
        subject_id,
        book_id,
        says.status.map(MarkStatus::as_str),
        says.rating,
        says.watched,
        says.total
    ])?;
    Ok(true)
}

/// The entry with this key, unless another item of the list is in it.
fn unclaimed(conn: &Connection, source: ListSource, subject: &SubjectRef) -> Result<Option<i64>> {
    Ok(conn
        .prepare_cached(
            "SELECT id FROM subjects AS s WHERE kind = ?1 AND canonical_key = ?2
               AND NOT EXISTS (SELECT 1 FROM list_items AS l
                               WHERE l.subject_id = s.id AND l.source = ?3)",
        )?
        .query_row(
            params![
                subject.kind.as_str(),
                subject.canonical_key,
                source.as_str()
            ],
            |r| r.get(0),
        )
        .optional()?)
}

/// A new entry; with a key of its own when another item has this one.
fn new_title(
    conn: &Connection,
    source: ListSource,
    key: &str,
    subject: &SubjectRef,
    now: UtcMillis,
) -> Result<i64> {
    let taken: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM subjects WHERE kind = ?1 AND canonical_key = ?2)",
        )?
        .query_row(params![subject.kind.as_str(), subject.canonical_key], |r| {
            r.get(0)
        })?;
    let mut subject = subject.clone();
    if taken {
        subject.canonical_key = format!("list:{}:{key}", source.as_str());
    }
    crate::spans::resolve_subject(conn, &subject, now)
}

/// Whether anything changed.
fn import_title(
    conn: &Connection,
    source: ListSource,
    id: i64,
    item: &ListItem,
    last: Option<Said>,
    now: UtcMillis,
) -> Result<bool> {
    let target = crate::merges::resolved(conn, id)?;
    let mark = effective_mark(conn, target)?;
    let before = last.unwrap_or_default();
    let mut wanted = mark;
    wanted.status = follow_status(mark.status, before.status, item.status);
    wanted.rating = follow(mark.rating, before.rating, item.rating);
    // Something rated or already seen is not waiting to be seen.
    if wanted.status == Some(MarkStatus::Planned)
        && mark.status.is_none()
        && (mark.rating.is_some() || is_seen(conn, target)?)
    {
        wanted.status = None;
    }
    // A title the user merged into a video has no mark.
    let markable: bool = conn.query_row(
        "SELECT kind IN ('movie', 'tv_show') FROM subjects WHERE id = ?1",
        [target],
        |r| r.get(0),
    )?;
    let mut changed = false;
    if markable && wanted != mark {
        write_mark(conn, target, wanted, now)?;
        changed = true;
    }
    changed |= say(conn, source, item, Some(id), None, last)?;
    let mut add = conn.prepare_cached(
        "INSERT INTO list_watches (subject_id, source, season, episode, watched_date, watched_utc_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6) ON CONFLICT DO NOTHING",
    )?;
    for watch in &item.watches {
        let (season, episode) = match watch.episode {
            Some((s, e)) => (i64::from(s), i64::from(e)),
            None => (-1, -1),
        };
        let (day, at) = match &watch.at {
            Some((day, at)) => (day.as_str(), Some(*at)),
            None => ("", None),
        };
        changed |= add.execute(params![id, source.as_str(), season, episode, day, at])? > 0;
    }
    Ok(changed)
}

/// Whether the entry, one of its episodes, or an entry merged into it was
/// played here or watched according to a list.
fn is_seen(conn: &Connection, target: i64) -> Result<bool> {
    let mut stmt = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM activity_spans AS a JOIN subjects AS s ON s.id = a.subject_id
                        WHERE s.id = ?1 OR s.parent_subject_id = ?1)
             OR EXISTS (SELECT 1 FROM list_watches WHERE subject_id = ?1)
             OR EXISTS (SELECT 1 FROM letterboxd_watches
                        WHERE subject_id = ?1 AND watched_utc_ms IS NOT NULL)",
    )?;
    for id in crate::merges::group(conn, target)? {
        if stmt.query_row([id], |r| r.get(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// "Dune (Dune Chronicles, #1)" -> "Dune", the way Goodreads names books.
pub fn without_series(title: &str) -> &str {
    // The bracket that belongs to the last one.
    let mut depth = 0;
    let open = title.ends_with(')').then(|| {
        title.char_indices().rev().find_map(|(at, c)| {
            match c {
                ')' => depth += 1,
                '(' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(at)
        })
    });
    let Some(at) = open.flatten() else {
        return title;
    };
    let (name, series) = title.split_at(at);
    if series.contains('#') && name.ends_with(' ') && !name.trim().is_empty() {
        name.trim_end()
    } else {
        title
    }
}

/// The books here no item of the list is in yet, by title key: the author's
/// key and the id. Without an author only when the user entered the book: a
/// manga from MyAnimeList has none, and is not the novel of that name.
struct KnownBooks(HashMap<String, Vec<(String, i64)>>);

fn author_key(author: &str) -> String {
    let all = author.to_lowercase();
    all.chars().filter(|c| c.is_alphanumeric()).collect()
}

impl KnownBooks {
    fn load(conn: &Connection, source: ListSource) -> Result<Self> {
        let mut books: HashMap<String, Vec<(String, i64)>> = HashMap::new();
        let mut stmt = conn.prepare(
            "SELECT id, title, author FROM books
             WHERE NOT EXISTS (SELECT 1 FROM list_items AS l
                               WHERE l.book_id = books.id
                                 AND (l.source = ?1 OR books.author = ''))
             ORDER BY id",
        )?;
        let mut rows = stmt.query([source.as_str()])?;
        while let Some(row) = rows.next()? {
            let (title, author): (String, String) = (row.get(1)?, row.get(2)?);
            let id: i64 = row.get(0)?;
            let (full, short) = (title_key(&title), title_key(without_series(&title)));
            if short != full {
                books
                    .entry(short)
                    .or_default()
                    .push((author_key(&author), id));
            }
            books
                .entry(full)
                .or_default()
                .push((author_key(&author), id));
        }
        Ok(Self(books))
    }

    /// The same title and author; a book without an author here counts too.
    fn find(&self, book: &BookInput, taken: &BTreeSet<i64>) -> Option<i64> {
        let here = self.0.get(&title_key(&book.title))?;
        let author = author_key(&book.author);
        let free = |wanted: &str| {
            here.iter()
                .find(|(a, id)| a == wanted && !taken.contains(id))
                .map(|(_, id)| *id)
        };
        free(&author).or_else(|| free(""))
    }
}

/// The book's id and whether anything changed. Author, pages and dates are
/// filled in the first time, or when the list has a new status: what the user
/// cleared stays cleared.
fn import_book(
    conn: &Connection,
    id: Option<i64>,
    item: &ListItem,
    book: &BookInput,
    last: Option<Said>,
    now: UtcMillis,
) -> Result<(i64, bool)> {
    let Some(id) = id else {
        let book = BookInput {
            status: item.status,
            rating: item.rating,
            ..book.clone()
        };
        return Ok((crate::books::save_in(conn, None, &book, now)?, true));
    };
    let here =
        crate::books::get_book(conn, id)?.ok_or_else(|| Error::NotFound(format!("book {id}")))?;
    let here = BookInput {
        title: here.title,
        author: here.author,
        status: here.status,
        rating: here.rating,
        pages: here.pages,
        page: here.page,
        started_date: here.started_date,
        finished_date: here.finished_date,
        open_library_key: here.open_library_key,
        cover_id: here.cover_id,
    };
    let mut wanted = here.clone();
    let before = last.unwrap_or_default();
    wanted.status = follow_status(here.status, before.status, item.status);
    wanted.rating = follow(here.rating, before.rating, item.rating);
    if last.is_some() && wanted.status == here.status {
        if wanted != here {
            crate::books::save_in(conn, Some(id), &wanted, now)?;
        }
        return Ok((id, wanted != here));
    }
    if wanted.author.is_empty() {
        wanted.author.clone_from(&book.author);
    }
    wanted.pages = here.pages.or(book
        .pages
        .filter(|p| here.page.is_none_or(|page| page <= *p)));
    // A day that does not fit the other one is left out.
    let fits = |start: &Option<String>, end: &Option<String>| match (start, end) {
        (Some(start), Some(end)) => start <= end,
        _ => true,
    };
    if here.finished_date.is_none() && fits(&here.started_date, &book.finished_date) {
        wanted.finished_date.clone_from(&book.finished_date);
    }
    if here.started_date.is_none() && fits(&book.started_date, &wanted.finished_date) {
        wanted.started_date.clone_from(&book.started_date);
    }
    if wanted != here {
        crate::books::save_in(conn, Some(id), &wanted, now)?;
    }
    Ok((id, wanted != here))
}

/// What lists say about a movie or show and the entries merged into it.
pub fn imported_title(conn: &Connection, subject_id: i64) -> Result<ImportedTitle> {
    let target = crate::merges::resolved(conn, subject_id)?;
    let mut found = ImportedTitle::default();
    let mut counted = conn.prepare_cached(
        "SELECT source, watched, total FROM list_items
         WHERE subject_id = ?1 AND watched IS NOT NULL ORDER BY source, key",
    )?;
    let mut episodes = conn.prepare_cached(
        "SELECT season, episode, max(watched_utc_ms) FROM list_watches
         WHERE subject_id = ?1 AND episode >= 0
         GROUP BY season, episode ORDER BY season, episode LIMIT ?2",
    )?;
    for id in crate::merges::group(conn, target)? {
        for row in counted.query_map([id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, u32>(1)?,
                r.get::<_, Option<u32>>(2)?,
            ))
        })? {
            let (source, watched, total) = row?;
            let source = ListSource::parse(&source).ok_or(Error::BadStoredValue {
                column: "list_items.source",
                value: source,
            })?;
            found.progress.push(ImportedProgress {
                source,
                watched,
                total,
            });
        }
        let left = MAX_EPISODES - found.episodes.len() as i64;
        for row in episodes.query_map(params![id, left.max(0)], |r| {
            Ok(ImportedEpisode {
                season: r.get(0)?,
                episode: r.get(1)?,
                watched_utc_ms: r.get(2)?,
            })
        })? {
            found.episodes.push(row?);
        }
    }
    Ok(found)
}
