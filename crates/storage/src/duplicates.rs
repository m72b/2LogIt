//! Hiding what was recorded twice (ADR 0013).
//!
//! Two sources can see one activity under different names, so the union per
//! entry cannot join them:
//!
//! * Stremio, seen by its add-on and by Windows' media controls;
//! * a game, imported from GameLobbies and seen as an application.
//!
//! The weaker recording is hidden through its correction, like an entry the
//! user hides: nothing is deleted, and "Show again" in History brings it
//! back. A span the user (or an importer) ever corrected is never touched,
//! so an entry shown again stays shown.

use rusqlite::{Connection, TransactionBehavior, params};
use twologit_core::UtcMillis;

use crate::edits::set_span_excluded_on;
use crate::error::Result;
use crate::queries::union;

/// How far the start and the end of an application's run may be from those
/// of the GameLobbies session.
const GAME_TOLERANCE_MS: i64 = 180_000;
/// Shorter GameLobbies sessions are not matched: too many programs start
/// and end within the tolerance.
const MIN_GAME_MS: i64 = 2 * GAME_TOLERANCE_MS;

/// SQL: span `a` was never corrected, now or in the past.
const UNTOUCHED: &str = "(NOT EXISTS (SELECT 1 FROM span_corrections AS c WHERE c.span_id = a.id)
           AND NOT EXISTS (SELECT 1 FROM correction_history AS h WHERE h.span_id = a.id))";

/// Hide what Windows' media controls recorded of the Stremio app while the
/// add-on recorded for at least half of that time. Returns how many spans
/// were hidden.
pub fn hide_stremio_doubles(conn: &mut Connection, now: UtcMillis) -> Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut doubles = Vec::new();
    {
        // Each list is read once, in order, and compared in memory.
        let read = |sql: &str| -> Result<Vec<(i64, i64, i64)>> {
            Ok(tx
                .prepare(sql)?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?)
        };
        let seen = read(&format!(
            "SELECT a.id, a.start_utc_ms, a.end_utc_ms
             FROM activity_spans AS a
             WHERE a.kind = 'media_playback' AND a.source_id = 'windows.media'
               AND a.status NOT IN ('open', 'merged') AND a.end_utc_ms > a.start_utc_ms
               AND json_extract(a.provider_metadata, '$.media_app') LIKE 'stremio%'
               AND {UNTOUCHED}
             ORDER BY a.start_utc_ms"
        ))?;
        let addon = if seen.is_empty() {
            Vec::new()
        } else {
            read(
                "SELECT e.id, e.start_utc_ms, coalesce(e.end_utc_ms, e.last_seen_utc_ms)
                 FROM activity_effective AS e
                 WHERE e.kind = 'media_playback' AND e.source_id = 'stremio'
                   AND e.excluded = 0 AND e.status <> 'merged'",
            )?
        };
        let addon = union(
            addon
                .into_iter()
                .filter(|(_, start, end)| end > start)
                .map(|(_, start, end)| (start, end))
                .collect(),
        );
        for (id, start, end) in seen {
            let first = addon.partition_point(|(_, e)| *e <= start);
            let both: i64 = addon[first..]
                .iter()
                .take_while(|(s, _)| *s < end)
                .map(|(s, e)| (*e).min(end) - (*s).max(start))
                .sum();
            if both * 2 >= end - start {
                doubles.push(id);
            }
        }
    }
    for id in &doubles {
        set_span_excluded_on(&tx, *id, true, None, None, now)?;
    }
    tx.commit()?;
    Ok(doubles.len())
}

/// Hide the application that is the game of a GameLobbies session: of the
/// programs that started and ended with the session (and may be games,
/// `may_be_game` gets the executable name), the one that was in front the
/// longest. Its run and its foreground time during that run are hidden. If
/// that run was ever corrected (hidden before, or shown again by the user),
/// the session is done: no other program takes its place.
/// Returns how many spans were hidden.
pub fn hide_game_applications(
    conn: &mut Connection,
    now: UtcMillis,
    may_be_game: impl Fn(&str) -> bool,
) -> Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut doubles = Vec::new();
    {
        let mut sessions = tx.prepare(
            "SELECT e.start_utc_ms, e.end_utc_ms FROM activity_effective AS e
             WHERE e.kind = 'game_session' AND e.source_id = 'gamelobby'
               AND e.excluded = 0 AND e.status NOT IN ('open', 'merged')
               AND e.end_utc_ms - e.start_utc_ms >= ?1",
        )?;
        let mut runs = tx.prepare(&format!(
            "SELECT a.id, a.subject_id, s.canonical_key, a.start_utc_ms, a.end_utc_ms, {UNTOUCHED}
             FROM activity_spans AS a JOIN subjects AS s ON s.id = a.subject_id
             WHERE a.kind = 'app_running' AND s.kind = 'application'
               AND a.start_utc_ms BETWEEN ?1 - ?3 AND ?1 + ?3
               AND a.end_utc_ms BETWEEN ?2 - ?3 AND ?2 + ?3
               AND a.status NOT IN ('open', 'merged')"
        ))?;
        let mut front = tx.prepare(&format!(
            "SELECT a.id, a.end_utc_ms - a.start_utc_ms, {UNTOUCHED} FROM activity_spans AS a
             WHERE a.kind = 'app_foreground' AND a.subject_id = ?1
               AND a.start_utc_ms >= ?2 AND a.end_utc_ms <= ?3
               AND a.status NOT IN ('open', 'merged')"
        ))?;
        let sessions = sessions
            .query_map([MIN_GAME_MS], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(i64, i64)>>>()?;
        for (start, end) in sessions {
            let candidates = runs
                .query_map([start, end, GAME_TOLERANCE_MS], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, bool>(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut best: Option<(i64, Vec<i64>)> = None;
            for (run, subject, exe, from, to, untouched) in candidates {
                if !may_be_game(&exe) {
                    continue;
                }
                let shown = front
                    .query_map(params![subject, from, to], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })?
                    .collect::<rusqlite::Result<Vec<(i64, i64, bool)>>>()?;
                let time: i64 = shown.iter().map(|(_, ms, _)| ms).sum();
                if time > best.as_ref().map_or(0, |(ms, _)| *ms) {
                    let ids = if untouched {
                        let free = shown.into_iter().filter(|(_, _, free)| *free);
                        free.map(|(id, _, _)| id).chain([run]).collect()
                    } else {
                        Vec::new()
                    };
                    best = Some((time, ids));
                }
            }
            doubles.extend(best.map(|(_, ids)| ids).unwrap_or_default());
        }
    }
    doubles.sort_unstable();
    doubles.dedup();
    for id in &doubles {
        set_span_excluded_on(&tx, *id, true, None, None, now)?;
    }
    tx.commit()?;
    Ok(doubles.len())
}
