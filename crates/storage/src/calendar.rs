//! "Next episodes" (migration 0011, ADR 0012): the shows of the user's own
//! Stremio calendar and the release dates Cinemeta gives for them. Only the
//! shows Stremio sends are kept, nothing is suggested.
//!
//! * A calendar request replaces the shows; a last-videos request only adds
//!   (it leaves out shows whose notifications are off). Both record when
//!   Stremio last sent them (`app_meta`).
//! * Turning the feature off deletes everything ([`clear`]).
//! * The engine validates every id and every Cinemeta value before they
//!   reach these functions; the table CHECKs repeat the rules.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::query::{
    MAX_NEXT_EPISODES_DAYS, NextEpisode, NextEpisodes, NextEpisodesQuery, check_limit,
};
use twologit_core::{UtcMillis, ValidationError};

use crate::error::Result;
use crate::game_queries::MAX_TIME_MS;
use crate::meta::AppMeta;
use crate::queries::snapshot;

/// At most this many shows are kept (Stremio sends at most 100 per request;
/// last-videos requests add up).
pub const MAX_SHOWS: usize = 300;
/// At most this many episodes are kept per show.
pub const MAX_EPISODES_PER_SHOW: usize = 1000;

const KEY_RECEIVED: &str = "calendar_received_utc_ms";
const DAY_MS: i64 = 86_400_000;

/// One episode as the engine stores it (already validated).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpisodeRow {
    pub season: u32,
    pub episode: u32,
    pub title: Option<String>,
    pub released_utc_ms: UtcMillis,
}

fn set_received(conn: &Connection, now: UtcMillis) -> Result<()> {
    AppMeta::new(conn).set(KEY_RECEIVED, &now.to_string())
}

/// When Stremio last sent its calendar.
pub fn received(conn: &Connection) -> Result<Option<UtcMillis>> {
    Ok(AppMeta::new(conn)
        .get(KEY_RECEIVED)?
        .and_then(|v| v.parse().ok()))
}

/// The ids kept now, sorted.
pub fn show_ids(conn: &Connection) -> Result<Vec<String>> {
    Ok(conn
        .prepare("SELECT imdb_id FROM calendar_shows ORDER BY imdb_id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn show_count(conn: &Connection) -> Result<u64> {
    let n: i64 = conn.query_row("SELECT count(*) FROM calendar_shows", [], |r| r.get(0))?;
    Ok(n as u64)
}

fn insert_shows(conn: &Connection, ids: &[String], now: UtcMillis) -> Result<bool> {
    let mut count = show_count(conn)? as usize;
    let mut added = false;
    let mut insert = conn.prepare(
        "INSERT OR IGNORE INTO calendar_shows (imdb_id, name, added_utc_ms, fetched_utc_ms)
         VALUES (?1, NULL, ?2, NULL)",
    )?;
    for id in ids {
        if count >= MAX_SHOWS {
            break;
        }
        if insert.execute(params![id, now])? > 0 {
            count += 1;
            added = true;
        }
    }
    Ok(added)
}

/// A calendar request: the shows become exactly `ids` (at most
/// [`MAX_SHOWS`]). Returns whether the set of shows changed.
pub fn replace_shows(conn: &mut Connection, ids: &[String], now: UtcMillis) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let list = serde_json::Value::from(ids.to_vec()).to_string();
    let removed = tx.execute(
        "DELETE FROM calendar_shows WHERE imdb_id NOT IN (SELECT value FROM json_each(?1))",
        [list],
    )?;
    let added = insert_shows(&tx, ids, now)?;
    set_received(&tx, now)?;
    tx.commit()?;
    Ok(removed > 0 || added)
}

/// A last-videos request: `ids` are added to the shows. Returns whether the
/// set of shows changed.
pub fn add_shows(conn: &mut Connection, ids: &[String], now: UtcMillis) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let added = insert_shows(&tx, ids, now)?;
    set_received(&tx, now)?;
    tx.commit()?;
    Ok(added)
}

/// Delete every show, episode and the time Stremio last sent them.
pub fn clear(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM calendar_shows", [])?;
    conn.execute("DELETE FROM app_meta WHERE key = ?1", [KEY_RECEIVED])?;
    Ok(())
}

/// Shows whose dates were never fetched, or last at or before `older_than`.
pub fn shows_due(conn: &Connection, older_than: UtcMillis) -> Result<Vec<String>> {
    Ok(conn
        .prepare(
            "SELECT imdb_id FROM calendar_shows
             WHERE fetched_utc_ms IS NULL OR fetched_utc_ms <= ?1 ORDER BY imdb_id",
        )?
        .query_map([older_than], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// When the dates of a show are due next, `every_ms` after its last fetch
/// (the same rule as [`shows_due`]): `None` without shows, 0 when a show was
/// never fetched.
pub fn next_due(conn: &Connection, every_ms: i64) -> Result<Option<UtcMillis>> {
    Ok(conn
        .query_row(
            "SELECT CASE WHEN count(*) = 0 THEN NULL
                         WHEN count(*) > count(fetched_utc_ms) THEN 0
                         ELSE min(fetched_utc_ms) + ?1 END
             FROM calendar_shows",
            [every_ms],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten())
}

/// Store Cinemeta's answer for one show: its name (kept when `None`) and
/// its episodes (replacing the old ones). A show that is no longer kept is
/// left alone. At most [`MAX_EPISODES_PER_SHOW`] episodes are stored.
pub fn store_episodes(
    conn: &mut Connection,
    imdb_id: &str,
    name: Option<&str>,
    episodes: &[EpisodeRow],
    now: UtcMillis,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let n = tx.execute(
        "UPDATE calendar_shows SET name = coalesce(?2, name), fetched_utc_ms = ?3
         WHERE imdb_id = ?1",
        params![imdb_id, name, now],
    )?;
    if n > 0 {
        tx.execute(
            "DELETE FROM calendar_episodes WHERE imdb_id = ?1",
            [imdb_id],
        )?;
        let mut insert = tx.prepare(
            "INSERT OR REPLACE INTO calendar_episodes
                 (imdb_id, season, episode, title, released_utc_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for e in episodes.iter().take(MAX_EPISODES_PER_SHOW) {
            insert.execute(params![
                imdb_id,
                e.season,
                e.episode,
                e.title,
                e.released_utc_ms
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Mark the shows as asked now without changing their dates (Cinemeta does
/// not know them): they are asked again a day later, like the others.
pub fn mark_fetched(conn: &Connection, ids: &[String], now: UtcMillis) -> Result<()> {
    let mut stmt =
        conn.prepare("UPDATE calendar_shows SET fetched_utc_ms = ?2 WHERE imdb_id = ?1")?;
    for id in ids {
        stmt.execute(params![id, now])?;
    }
    Ok(())
}

/// Episodes released in `[from_ms, to_ms)` (at most 400 days), oldest
/// first. `name_key` gives the canonical key of a show of that name (the
/// key the trackers use); the recorded show with that key or the key
/// `imdb:<id>` is the episode's `show_subject_id` (as the entry it counts
/// under). Episodes of shows the user hid are left out.
pub fn list_next_episodes(
    conn: &Connection,
    q: &NextEpisodesQuery,
    name_key: impl Fn(&str) -> Option<String>,
) -> Result<NextEpisodes> {
    snapshot(conn, |c| list_in(c, q, &name_key))
}

fn list_in(
    conn: &Connection,
    q: &NextEpisodesQuery,
    name_key: &dyn Fn(&str) -> Option<String>,
) -> Result<NextEpisodes> {
    check_limit(q.limit)?;
    if q.from_ms < -MAX_TIME_MS
        || q.to_ms > MAX_TIME_MS
        || q.to_ms <= q.from_ms
        || q.to_ms - q.from_ms > MAX_NEXT_EPISODES_DAYS * DAY_MS
    {
        return Err(ValidationError::new(
            "range",
            format!("must be a range of at most {MAX_NEXT_EPISODES_DAYS} days"),
        )
        .into());
    }
    let shows: Vec<(String, Option<String>)> = conn
        .prepare("SELECT imdb_id, name FROM calendar_shows")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    // The recorded show of each kept show, or that it is hidden.
    let mut lookup = conn.prepare_cached(
        "SELECT e.resolved_id, e.excluded FROM subjects AS s
         JOIN subject_effective AS e ON e.id = s.id
         WHERE s.kind = 'tv_show' AND s.canonical_key = ?1",
    )?;
    let mut subjects: std::collections::HashMap<String, Option<i64>> = Default::default();
    let mut hidden: std::collections::HashSet<String> = Default::default();
    for (imdb, name) in &shows {
        let mut keys = Vec::new();
        if let Some(k) = name.as_deref().and_then(name_key) {
            keys.push(k);
        }
        keys.push(format!("imdb:{imdb}"));
        let mut found = None;
        for key in keys {
            if let Some((id, excluded)) = lookup
                .query_row([&key], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, bool>(1)?)))
                .optional()?
            {
                if excluded {
                    hidden.insert(imdb.clone());
                }
                found = found.or(Some(id));
            }
        }
        subjects.insert(imdb.clone(), found);
    }
    let mut stmt = conn.prepare(
        "SELECT e.imdb_id, coalesce(s.name, e.imdb_id), e.season, e.episode, e.title,
                e.released_utc_ms
         FROM calendar_episodes AS e JOIN calendar_shows AS s ON s.imdb_id = e.imdb_id
         WHERE e.released_utc_ms >= ?1 AND e.released_utc_ms < ?2
         ORDER BY e.released_utc_ms, e.imdb_id, e.season, e.episode",
    )?;
    let rows = stmt.query_map(params![q.from_ms, q.to_ms], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, i64>(5)?,
        ))
    })?;
    let mut items = Vec::new();
    let mut seen: std::collections::HashSet<String> = Default::default();
    for row in rows {
        let (imdb_id, show_name, season, episode, title, released_utc_ms) = row?;
        if hidden.contains(&imdb_id) || (q.first_per_show && !seen.insert(imdb_id.clone())) {
            continue;
        }
        if items.len() >= q.limit as usize {
            break;
        }
        items.push(NextEpisode {
            show_subject_id: subjects.get(&imdb_id).copied().flatten(),
            imdb_id,
            show_name,
            season: u32::try_from(season).unwrap_or(0),
            episode: u32::try_from(episode).unwrap_or(0),
            title,
            released_utc_ms,
        });
    }
    let fetched: Option<i64> =
        conn.query_row("SELECT max(fetched_utc_ms) FROM calendar_shows", [], |r| {
            r.get(0)
        })?;
    Ok(NextEpisodes {
        items,
        show_count: shows.len() as u64,
        received_utc_ms: received(conn)?,
        fetched_utc_ms: fetched,
    })
}
