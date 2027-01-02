//! Movies to and from Letterboxd (migration 0012, ADR 0014).
//!
//! Export: finished movies for Letterboxd's import page.
//! A movie is listed while its status is `finished`, or while it has a rating
//! and no status (rated before a rating set `finished`). "Sent" is what the user
//! said, never a guess: 2LogIt does not contact Letterboxd. Merged entries
//! (ADR 0011) count as one movie, which is sent when any of them is.
//!
//! Import: movies of the user's Letterboxd export. Only what is missing is
//! added: a status or rating the user set here stays. The days watched are
//! kept in `letterboxd_watches` and never add time to a total.

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::query::{LETTERBOXD_FILE_PAGE, LetterboxdImported, MAX_LETTERBOXD_DATES};
use twologit_core::query::{
    LetterboxdMovie, LetterboxdQuery, MAX_PAGE_LIMIT, MarkStatus, MediaLibraryQuery, MediaSort,
    MediaType, Page, check_limit, is_imdb_id,
};
use twologit_core::{SubjectKind, SubjectRef, UtcMillis, ValidationError};

use crate::error::{Error, Result};
use crate::marks::{effective_mark, write_mark};
use crate::queries::{offset_param, snapshot};

/// The finished movies that are sent, or are not, last watched first.
pub fn list_movies(
    conn: &Connection,
    q: &LetterboxdQuery,
    now: UtcMillis,
) -> Result<Page<LetterboxdMovie>> {
    snapshot(conn, |c| list_in(c, q, now))
}

fn list_in(
    conn: &Connection,
    q: &LetterboxdQuery,
    now: UtcMillis,
) -> Result<Page<LetterboxdMovie>> {
    check_limit(q.limit)?;
    if q.limit as usize > LETTERBOXD_FILE_PAGE {
        let most = format!("at most {LETTERBOXD_FILE_PAGE}");
        return Err(ValidationError::new("limit", most).into());
    }
    let offset = usize::try_from(offset_param(q.offset)?).unwrap_or(usize::MAX);
    let sent = sent_times(conn)?;
    let mut rows = crate::media_queries::library_rows(
        conn,
        &MediaLibraryQuery {
            media_types: vec![MediaType::Movie],
            sort: MediaSort::LastPlayed,
            ..MediaLibraryQuery::default()
        },
        now,
    )?;
    rows.retain(|r| {
        let watched = match r.status {
            Some(status) => status == MarkStatus::Finished,
            None => r.rating.is_some(),
        };
        r.subject_kind == SubjectKind::Movie && watched
    });
    let mut watched = crate::media_queries::movie_sittings(conn, now)?;
    for (id, at) in imported_days(conn)? {
        watched.entry(id).or_default().push(at);
    }
    // Entries of the same movie are one line, sent when any of them is.
    let mut movies: Vec<Listed> = Vec::new();
    let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
    let mut lines: HashMap<(String, Option<u16>), usize> = HashMap::new();
    for (r, key) in rows.iter().zip(same_movie_keys(&names)) {
        let at = *lines.entry(key).or_insert_with(|| {
            movies.push(Listed::default());
            movies.len() - 1
        });
        let movie = &mut movies[at];
        // The entry with a year names the movie.
        let has_year = title_and_year(&r.name).1.is_some();
        if movie.ids.is_empty() || (has_year && title_and_year(&movie.name).1.is_none()) {
            movie.ids.insert(0, r.subject_id);
            movie.name.clone_from(&r.name);
            movie.rating = r.rating.or(movie.rating);
        } else {
            movie.ids.push(r.subject_id);
            movie.rating = movie.rating.or(r.rating);
        }
        movie.sent = movie.sent.max(sent.get(&r.subject_id).copied());
        let days = watched.remove(&r.subject_id).unwrap_or_default();
        if days.is_empty() {
            movie.days.extend(r.last_played_utc_ms);
        }
        movie.days.extend(days);
    }
    movies.retain(|m| m.sent.is_some() == q.sent);
    let total = movies.len() as u64;
    let mut rows: Vec<_> = movies
        .into_iter()
        .map(|mut r| {
            let mut days = std::mem::take(&mut r.days);
            days.sort_unstable();
            days.dedup();
            days.drain(..days.len().saturating_sub(MAX_LETTERBOXD_DATES));
            (r, days)
        })
        .collect();
    rows.sort_by(|(_, a), (_, b)| b.last().cmp(&a.last()));
    let items = rows
        .into_iter()
        .skip(offset)
        .take(q.limit as usize)
        .map(|(r, days)| {
            let mut imdb = None;
            for id in &r.ids {
                if imdb.is_none() {
                    imdb = imdb_id(conn, *id, &r.name)?;
                }
            }
            let (title, year) = title_and_year(&r.name);
            Ok(LetterboxdMovie {
                subject_id: r.ids[0],
                duplicate_ids: r.ids[1..].to_vec(),
                title: title.to_owned(),
                year,
                imdb_id: imdb,
                rating: r.rating,
                last_watched_utc_ms: days.last().copied(),
                watched_utc_ms: days,
                sent_utc_ms: r.sent,
            })
        })
        .collect::<Result<_>>()?;
    Ok(Page {
        items,
        total,
        limit: q.limit,
        offset: q.offset,
    })
}

/// One line of [`list_movies`].
#[derive(Default)]
struct Listed {
    /// The entry that names the movie first.
    ids: Vec<i64>,
    name: String,
    rating: Option<u8>,
    days: Vec<UtcMillis>,
    sent: Option<UtcMillis>,
}

/// A title without case, punctuation and spaces, so the same movie written
/// in two ways is one. Very short ones are kept as they are: "+1" and "1"
/// are two movies.
pub(crate) fn title_key(title: &str) -> String {
    let lower = title.to_lowercase();
    let key: String = lower
        .replace('&', "and")
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect();
    if key.chars().count() < 3 {
        lower.trim().to_owned()
    } else {
        key
    }
}

/// The same key for names of the same movie: title and year. A name without
/// a year belongs to the movie of that title when there is only one.
fn same_movie_keys(names: &[&str]) -> Vec<(String, Option<u16>)> {
    let keys: Vec<_> = names
        .iter()
        .map(|name| {
            let (title, year) = title_and_year(name);
            (title_key(title), year)
        })
        .collect();
    let mut years: HashMap<&str, BTreeSet<u16>> = HashMap::new();
    for (title, year) in &keys {
        years.entry(title).or_default().extend(year);
    }
    keys.iter()
        .map(|(title, year)| {
            let all = &years[title.as_str()];
            let only = all.first().copied().filter(|_| all.len() == 1);
            (title.clone(), year.or(only))
        })
        .collect()
}

/// When each movie was sent, keyed by the entry it counts under.
fn sent_times(conn: &Connection) -> Result<HashMap<i64, UtcMillis>> {
    let mut stmt = conn.prepare(
        "SELECT coalesce(m.into_subject_id, l.subject_id), max(l.sent_utc_ms)
         FROM letterboxd_sent AS l LEFT JOIN subject_merges AS m ON m.subject_id = l.subject_id
         GROUP BY 1",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The imported days of movies, with the entry each counts under.
fn imported_days(conn: &Connection) -> Result<Vec<(i64, UtcMillis)>> {
    let mut stmt = conn.prepare(
        "SELECT coalesce(m.into_subject_id, w.subject_id), w.watched_utc_ms
         FROM letterboxd_watches AS w
         JOIN subjects AS s ON s.id = w.subject_id
         LEFT JOIN subject_merges AS m ON m.subject_id = w.subject_id
         WHERE w.watched_utc_ms IS NOT NULL AND s.excluded = 0
         UNION ALL
         SELECT coalesce(m.into_subject_id, w.subject_id), w.watched_utc_ms
         FROM list_watches AS w
         JOIN subjects AS s ON s.id = w.subject_id
         LEFT JOIN subject_merges AS m ON m.subject_id = w.subject_id
         WHERE w.watched_utc_ms IS NOT NULL AND w.episode = -1 AND s.excluded = 0",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// An imported movie or show (or the entry it is merged into) that is not
/// hidden, with what Letterboxd and the lists (ADR 0015) say was watched:
/// days of a movie, episodes of a show.
pub(crate) struct Imported {
    pub subject_id: i64,
    pub kind: SubjectKind,
    pub name: String,
    pub days: u64,
    pub first: Option<UtcMillis>,
    pub last: Option<UtcMillis>,
    /// Where it was imported from.
    pub sources: Vec<String>,
}

pub(crate) fn imported(conn: &Connection) -> Result<Vec<Imported>> {
    let mut stmt = conn.prepare_cached(
        "WITH w (subject_id, source, day, episode, counted, watched_utc_ms) AS (
             SELECT subject_id, 'letterboxd', nullif(watched_date, ''), NULL, 0, watched_utc_ms
             FROM letterboxd_watches
             UNION ALL
             SELECT subject_id, source, NULL, NULL, coalesce(watched, 0), NULL
             FROM list_items WHERE subject_id IS NOT NULL
             UNION ALL
             SELECT subject_id, source, iif(episode = -1, watched_date, NULL),
                    iif(episode = -1, NULL, season || 'x' || episode), 0, watched_utc_ms
             FROM list_watches)
         SELECT s.id, s.kind, coalesce(s.user_name, s.detected_name),
                iif(s.kind = 'tv_show', max(count(DISTINCT w.episode), max(w.counted)),
                    count(DISTINCT w.day)),
                min(w.watched_utc_ms), max(w.watched_utc_ms), group_concat(DISTINCT w.source)
         FROM w
         JOIN subjects AS s0 ON s0.id = w.subject_id
         LEFT JOIN subject_merges AS m ON m.subject_id = s0.id
         JOIN subjects AS s ON s.id = coalesce(m.into_subject_id, s0.id)
         WHERE s0.excluded = 0 AND s.excluded = 0
         GROUP BY s.id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<i64>>(4)?,
            r.get::<_, Option<i64>>(5)?,
            r.get::<_, String>(6)?,
        ))
    })?;
    rows.map(|row| {
        let (subject_id, kind, name, days, first, last, sources) = row?;
        Ok(Imported {
            subject_id,
            kind: crate::media_queries::parse_kind(&kind)?,
            name,
            days: days as u64,
            first,
            last,
            sources: sources.split(',').map(str::to_owned).collect(),
        })
    })
    .collect()
}

/// A movie of a Letterboxd export, as [`import_movies`] stores it.
#[derive(Debug, Clone)]
pub struct ImportMovie {
    pub subject: SubjectRef,
    pub rating: Option<u8>,
    /// The days watched (`YYYY-MM-DD`) with their local noon.
    pub dates: Vec<(String, UtcMillis)>,
    /// `false`: only on the watchlist.
    pub watched: bool,
}

/// Add movies of a Letterboxd export, all or nothing. Importing the same
/// movies again changes nothing.
pub fn import_movies(
    conn: &mut Connection,
    movies: &[ImportMovie],
    now: UtcMillis,
) -> Result<LetterboxdImported> {
    if movies.is_empty() || movies.len() > LETTERBOXD_FILE_PAGE {
        return Err(ValidationError::new(
            "movies",
            format!("must have 1 to {LETTERBOXD_FILE_PAGE} entries"),
        )
        .into());
    }
    let now = now.max(0);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut done = LetterboxdImported::default();
    let names: Vec<_> = movies
        .iter()
        .map(|movie| title_and_year(&movie.subject.detected_name))
        .collect();
    let claimed = "SELECT coalesce(lm.into_subject_id, l.subject_id) FROM letterboxd_titles AS l
                   LEFT JOIN subject_merges AS lm ON lm.subject_id = l.subject_id";
    let known = Known::load(&tx, SubjectKind::Movie, &names, claimed)?;
    // The entries the movies of this import went into.
    let mut taken = BTreeSet::new();
    for movie in movies {
        if movie.subject.kind != SubjectKind::Movie {
            return Err(ValidationError::new("movies", "only movies can be imported").into());
        }
        let (id, new) = match known.find(&tx, &movie.subject, &taken)? {
            Some(id) => (id, false),
            None => (new_entry(&tx, &movie.subject, now)?, true),
        };
        taken.insert(crate::merges::resolved(&tx, id)?);
        let changed = import_one(&tx, id, movie, now)?;
        match (new, changed) {
            (true, _) => done.added += 1,
            (false, true) => done.updated += 1,
            (false, false) => done.unchanged += 1,
        }
    }
    tx.commit()?;
    Ok(done)
}

/// The movies (or shows) that are here already, by title.
pub(crate) struct Known {
    /// Title key -> (year, the entry it counts under). Visible entries
    /// first, then the oldest. Without entries another title of the same
    /// source was imported into.
    by_title: HashMap<String, Vec<(Option<u16>, i64)>>,
    /// The title keys and years of this import, once per movie.
    wanted: Vec<(String, Option<u16>)>,
}

impl Known {
    /// `names`: the titles and years of the import. `claimed`: SQL that
    /// selects the entries a title of the source is in.
    pub(crate) fn load(
        conn: &Connection,
        kind: SubjectKind,
        names: &[(&str, Option<u16>)],
        claimed: &str,
    ) -> Result<Self> {
        let wanted: Vec<_> = names
            .iter()
            .map(|(title, year)| (title_key(title), *year))
            .collect();
        let titles: BTreeSet<&str> = wanted.iter().map(|(title, _)| title.as_str()).collect();
        let mut by_title: HashMap<String, Vec<(Option<u16>, i64)>> = HashMap::new();
        if titles.is_empty() {
            return Ok(Self { by_title, wanted });
        }
        let mut stmt = conn.prepare(&format!(
            "SELECT coalesce(s.user_name, s.detected_name), t.id
             FROM subjects AS s LEFT JOIN subject_merges AS m ON m.subject_id = s.id
             JOIN subjects AS t ON t.id = coalesce(m.into_subject_id, s.id)
             WHERE s.kind = ?1 AND t.id NOT IN ({claimed})
             ORDER BY (s.excluded OR t.excluded), s.id"
        ))?;
        let mut rows = stmt.query([kind.as_str()])?;
        while let Some(row) = rows.next()? {
            let name: String = row.get(0)?;
            let (title, year) = title_and_year(&name);
            let title = title_key(title);
            if titles.contains(title.as_str()) {
                by_title.entry(title).or_default().push((year, row.get(1)?));
            }
        }
        Ok(Self { by_title, wanted })
    }

    /// The entry of this movie: the one it was imported into before, the one
    /// with the same key, or one with the same title (see [`title_key`]) and
    /// year. Where one side has no year, or the import has several movies it
    /// could be, a new entry is safer: two can be merged, one not split.
    /// Nor is one in `taken` used, except by key.
    fn find(
        &self,
        conn: &Connection,
        subject: &SubjectRef,
        taken: &BTreeSet<i64>,
    ) -> Result<Option<i64>> {
        let same: Option<i64> = conn
            .prepare_cached(
                "SELECT subject_id FROM letterboxd_titles WHERE title = ?1
                 UNION ALL
                 SELECT id FROM subjects AS s WHERE kind = 'movie' AND canonical_key = ?1
                   AND NOT EXISTS (SELECT 1 FROM letterboxd_titles WHERE subject_id = s.id)
                 LIMIT 1",
            )?
            .query_row([&subject.canonical_key], |r| r.get(0))
            .optional()?;
        if same.is_some() {
            return Ok(same);
        }
        let (title, year) = title_and_year(&subject.detected_name);
        Ok(self.similar(title, year, taken))
    }

    /// The entry with the same title and year, by the rules of
    /// [`Known::find`].
    pub(crate) fn similar(
        &self,
        title: &str,
        year: Option<u16>,
        taken: &BTreeSet<i64>,
    ) -> Option<i64> {
        let title = title_key(title);
        let here = self.by_title.get(&title)?;
        let wanted = |any_year: bool| {
            self.wanted
                .iter()
                .filter(|(t, y)| *t == title && (any_year || *y == year))
                .count()
        };
        if let Some((_, id)) = here.iter().find(|(y, _)| *y == year) {
            return (wanted(false) == 1 && !taken.contains(id)).then_some(*id);
        }
        let years: BTreeSet<_> = here.iter().filter_map(|(y, _)| *y).collect();
        let only = wanted(true) == 1
            && match year {
                Some(_) => years.is_empty(),
                None => years.len() == 1,
            };
        let first = here.first().map(|(_, id)| *id);
        first.filter(|id| only && !taken.contains(id))
    }
}

/// A new entry. When an entry with this key is there, another title was
/// imported into it, so this movie gets a key of its own.
fn new_entry(conn: &Connection, subject: &SubjectRef, now: UtcMillis) -> Result<i64> {
    let taken: bool = conn
        .prepare_cached(
            "SELECT EXISTS (SELECT 1 FROM subjects WHERE kind = 'movie' AND canonical_key = ?1)",
        )?
        .query_row([&subject.canonical_key], |r| r.get(0))?;
    let mut subject = subject.clone();
    if taken {
        subject.canonical_key.push_str("|letterboxd");
    }
    crate::spans::resolve_subject(conn, &subject, now)
}

/// Whether anything changed.
fn import_one(conn: &Connection, id: i64, movie: &ImportMovie, now: UtcMillis) -> Result<bool> {
    let group = crate::merges::group(conn, id)?;
    let target = crate::merges::resolved(conn, id)?;
    let mark = effective_mark(conn, target)?;
    let mut wanted = mark;
    if movie.watched {
        if matches!(mark.status, None | Some(MarkStatus::Planned)) {
            wanted.status = Some(MarkStatus::Finished);
        }
        wanted.rating = mark.rating.or(movie.rating);
    } else if mark.is_empty() && !is_watched(conn, &group)? {
        wanted.status = Some(MarkStatus::Planned);
    }
    // A movie the user merged into a video has no mark.
    let markable = conn.query_row(
        "SELECT kind = 'movie' FROM subjects WHERE id = ?1",
        [target],
        |r| r.get(0),
    )?;
    let mut changed = false;
    if markable && wanted != mark {
        write_mark(conn, target, wanted, now)?;
        changed = true;
    }
    conn.prepare_cached(
        "INSERT INTO letterboxd_titles (title, subject_id) VALUES (?1, ?2)
         ON CONFLICT DO NOTHING",
    )?
    .execute(params![movie.subject.canonical_key, id])?;
    // The row without a day says that the movie was imported.
    let mut add = conn.prepare_cached(
        "INSERT INTO letterboxd_watches (subject_id, watched_date, watched_utc_ms)
         VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING",
    )?;
    changed |= add.execute(params![id, "", None::<i64>])? > 0;
    for (day, at) in &movie.dates {
        changed |= add.execute(params![id, day, at])? > 0;
    }
    if movie.watched {
        let mut send = conn.prepare_cached(
            "INSERT INTO letterboxd_sent (subject_id, sent_utc_ms) VALUES (?1, ?2)
             ON CONFLICT DO NOTHING",
        )?;
        for member in group {
            changed |= send.execute(params![member, now])? > 0;
        }
    }
    Ok(changed)
}

/// Whether any of these entries was played here or watched on Letterboxd.
fn is_watched(conn: &Connection, ids: &[i64]) -> Result<bool> {
    let mut stmt = conn.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM activity_spans WHERE subject_id = ?1)
             OR EXISTS (SELECT 1 FROM letterboxd_sent WHERE subject_id = ?1)",
    )?;
    for id in ids {
        if stmt.query_row([id], |r| r.get(0))? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// "Film (2019)" -> ("Film", 2019), the way movies are named here.
pub(crate) fn title_and_year(name: &str) -> (&str, Option<u16>) {
    let split = name
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .filter(|(title, year)| {
            !title.trim().is_empty() && year.len() == 4 && year.bytes().all(|b| b.is_ascii_digit())
        });
    match split {
        Some((title, year)) => (title.trim_end(), year.parse().ok()),
        None => (name, None),
    }
}

/// The IMDb id of a movie: its own key (Stremio), else the one title looked
/// up for Stremio with exactly this name and year. `None` when unsure.
fn imdb_id(conn: &Connection, id: i64, name: &str) -> Result<Option<String>> {
    let mut key = conn.prepare_cached("SELECT canonical_key FROM subjects WHERE id = ?1")?;
    for member in crate::merges::group(conn, id)? {
        let key: Option<String> = key.query_row([member], |r| r.get(0)).optional()?;
        if let Some(imdb) = key.as_deref().and_then(|k| k.strip_prefix("imdb:"))
            && is_imdb_id(imdb)
        {
            return Ok(Some(imdb.to_owned()));
        }
    }
    let (title, Some(year)) = title_and_year(name) else {
        return Ok(None);
    };
    let mut known = conn.prepare_cached(
        "SELECT imdb_id FROM media_title_cache
         WHERE kind = 'movie' AND name = ?1 AND year = ?2 LIMIT 2",
    )?;
    let ids: Vec<String> = known
        .query_map(params![title, year], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(match <[String; 1]>::try_from(ids) {
        Ok([only]) if is_imdb_id(&only) => Some(only),
        _ => None,
    })
}

/// Say that movies are on Letterboxd, or are to be offered again. All or
/// nothing: `bad_request` for an entry that is not a movie.
pub fn set_sent(conn: &mut Connection, ids: &[i64], sent: bool, now: UtcMillis) -> Result<u64> {
    if ids.is_empty() || ids.len() > MAX_PAGE_LIMIT as usize {
        return Err(ValidationError::new(
            "subject_ids",
            format!("must have 1 to {MAX_PAGE_LIMIT} entries"),
        )
        .into());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for &id in ids {
        let group = crate::merges::group(&tx, id)?;
        let target = crate::merges::resolved(&tx, id)?;
        let kind: Option<String> = tx
            .query_row("SELECT kind FROM subjects WHERE id = ?1", [target], |r| {
                r.get(0)
            })
            .optional()?;
        match kind.as_deref() {
            None => return Err(Error::NotFound(format!("item {id} does not exist"))),
            Some(k) if k == SubjectKind::Movie.as_str() => {}
            Some(_) => {
                return Err(ValidationError::new("subject_ids", "only movies can be sent").into());
            }
        }
        // Every entry of a merged movie: any of them may be what Letterboxd
        // got, and separating them must not offer it again.
        for member in group {
            if sent {
                tx.execute(
                    "INSERT INTO letterboxd_sent (subject_id, sent_utc_ms) VALUES (?1, ?2)
                     ON CONFLICT (subject_id) DO UPDATE SET sent_utc_ms = excluded.sent_utc_ms",
                    params![member, now.max(0)],
                )?;
            } else {
                tx.execute(
                    "DELETE FROM letterboxd_sent WHERE subject_id = ?1",
                    [member],
                )?;
            }
        }
    }
    tx.commit()?;
    Ok(ids.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_year_is_taken_from_the_end_of_the_name() {
        for (name, title, year) in [
            ("Film (2019)", "Film", Some(2019)),
            ("1917 (2019)", "1917", Some(2019)),
            ("Blade Runner 2049", "Blade Runner 2049", None),
            ("Film (Part 2)", "Film (Part 2)", None),
            ("(2019)", "(2019)", None),
            (" (2019)", " (2019)", None),
            ("Was für ein Film (1999)", "Was für ein Film", Some(1999)),
        ] {
            assert_eq!(title_and_year(name), (title, year), "{name}");
        }
    }
}
