//! Read-only game queries (Feature 6): pending candidates, per-game
//! summaries and the daily view.
//!
//! Storage keeps every session exactly; these views aggregate:
//!
//! * **Union across sources.** Per game, overlapping `game_session` time is
//!   merged before it is summed, so the same play recorded by GameLobbies and
//!   by the engine counts once. `session_count` is the number of separate
//!   sessions after merging.
//! * **Local days.** A span's local time is its UTC time plus its stored
//!   start offset; a session crossing local midnight is split across both
//!   days (in the offset it started with).
//! * **Active play** is the foreground time of the game's executables
//!   (`app_foreground` of the linked application subjects) inside the game's
//!   sessions.
//!
//! Only "real" games count: `game` subjects that are not excluded and are
//! not the provisional subject of a pending or rejected candidate. Excluded
//! and merged spans are left out; open sessions run until `now`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, params};
use twologit_core::query::{
    CandidateStatus, GameCandidateRecord, GameDayRow, GameQuery, GameSignal, GameSummary,
    GamesDaily, GamesDailyQuery, MAX_GAME_DAY_ROWS, MAX_SEARCH_LEN, Page, check_limit,
};
use twologit_core::{UtcMillis, ValidationError};

use crate::error::{Error, Result};
use crate::queries::{intersection_length, length, like_pattern, snapshot, union};

const DAY_MS: i64 = 86_400_000;
/// Longest range `games_daily` accepts.
pub const MAX_DAILY_RANGE_DAYS: i64 = 400;
/// Latest accepted time in range requests (year 3000).
pub const MAX_TIME_MS: i64 = 32_503_680_000_000;

/// SQL condition on a subjects row `g`: a game that counts.
/// An engine-named game (`exe:`) counts only while an executable is linked to
/// it (an answered candidate or a manual mark).
pub(crate) const COUNTING_GAME: &str = "g.kind = 'game' AND g.excluded = 0
     AND NOT EXISTS (SELECT 1 FROM game_candidates AS gc
                     WHERE gc.subject_id = g.id AND gc.status IN ('pending', 'rejected'))
     AND (g.canonical_key NOT LIKE 'exe:%'
          OR EXISTS (SELECT 1 FROM game_executables AS gx WHERE gx.game_subject_id = g.id))";

/// [`COUNTING_GAME`] for the subjects row `g0`: a game merged into another
/// counts there only while it would count on its own.
fn counting_member() -> String {
    COUNTING_GAME.replace("g.", "g0.")
}

/// Effective end used for open spans.
const END: &str = "coalesce(e.end_utc_ms, max(?1, e.last_seen_utc_ms))";

// ---------------------------------------------------------------- candidates

const CANDIDATE_COLUMNS: &str = "c.id, c.exe_name, c.suggested_name, c.signal, c.status, \
     c.first_seen_utc_ms, c.answered_utc_ms, c.subject_id, c.game_subject_id";

type RawCandidate = (
    i64,
    String,
    Option<String>,
    String,
    String,
    i64,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

fn candidate_from(
    conn: &Connection,
    raw: RawCandidate,
    now: UtcMillis,
) -> Result<GameCandidateRecord> {
    let (id, exe_name, suggested_name, signal, status, first_seen, answered, subject_id, game) =
        raw;
    let subject_id = subject_id.unwrap_or(0);
    let intervals: Vec<(i64, i64)> = conn
        .prepare(&format!(
            "SELECT e.start_utc_ms, {END} FROM activity_spans AS e
             WHERE e.subject_id = ?2 AND e.kind = 'game_session' AND e.status <> 'merged'"
        ))?
        .query_map(params![now, subject_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let merged = union(intervals.into_iter().filter(|(s, e)| e > s).collect());
    Ok(GameCandidateRecord {
        id,
        exe_name,
        suggested_name,
        signal: signal
            .parse::<GameSignal>()
            .map_err(|_| Error::BadStoredValue {
                column: "game_candidates.signal",
                value: signal.clone(),
            })?,
        status: status
            .parse::<CandidateStatus>()
            .map_err(|_| Error::BadStoredValue {
                column: "game_candidates.status",
                value: status.clone(),
            })?,
        first_seen_utc_ms: first_seen,
        answered_utc_ms: answered,
        provisional_ms: length(&merged),
        provisional_sessions: merged.len() as u64,
        subject_id,
        game_subject_id: game,
    })
}

fn raw_candidate(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawCandidate> {
    Ok((
        r.get(0)?,
        r.get(1)?,
        r.get(2)?,
        r.get(3)?,
        r.get(4)?,
        r.get(5)?,
        r.get(6)?,
        r.get(7)?,
        r.get(8)?,
    ))
}

/// Pending candidates, newest first.
pub fn list_candidates(conn: &Connection, now: UtcMillis) -> Result<Vec<GameCandidateRecord>> {
    snapshot(conn, |c| {
        let raws: Vec<RawCandidate> = c
            .prepare(&format!(
                "SELECT {CANDIDATE_COLUMNS} FROM game_candidates AS c
                 WHERE c.status = 'pending' AND c.subject_id IS NOT NULL
                 ORDER BY c.first_seen_utc_ms DESC, c.id DESC LIMIT 500"
            ))?
            .query_map([], raw_candidate)?
            .collect::<rusqlite::Result<_>>()?;
        raws.into_iter()
            .map(|raw| candidate_from(c, raw, now))
            .collect()
    })
}

/// One candidate in any status.
pub fn get_candidate(
    conn: &Connection,
    id: i64,
    now: UtcMillis,
) -> Result<Option<GameCandidateRecord>> {
    let raw = conn
        .query_row(
            &format!("SELECT {CANDIDATE_COLUMNS} FROM game_candidates AS c WHERE c.id = ?1"),
            [id],
            raw_candidate,
        )
        .optional()?;
    raw.map(|raw| candidate_from(conn, raw, now)).transpose()
}

// ---------------------------------------------------------------- shared loading

/// One `game_session` span as the views need it.
struct GameSpan {
    subject_id: i64,
    source: String,
    start: i64,
    end: i64,
    tz_min: i64,
    open: bool,
}

/// Game sessions of counting games overlapping `[from, to)` (all time when
/// `None`), optionally of one game.
fn game_spans(
    conn: &Connection,
    range: Option<(i64, i64)>,
    subject_id: Option<i64>,
    now: UtcMillis,
) -> Result<Vec<GameSpan>> {
    let (from, to) = range.unwrap_or((i64::MIN, i64::MAX));
    // `g` is the game the time counts under, `g0` the game it was recorded
    // for (the same unless merged); both must count.
    let member = counting_member();
    let sql = format!(
        "SELECT e.subject_id, e.source_id, e.start_utc_ms, {END}, e.start_tz_offset_min,
                e.status = 'open'
         FROM activity_effective AS e JOIN subjects AS g ON g.id = e.subject_id
         JOIN subjects AS g0 ON g0.id = e.unmerged_subject_id
         WHERE e.kind = 'game_session' AND e.excluded = 0 AND e.status <> 'merged'
           AND {COUNTING_GAME} AND {member}
           AND (?2 IS NULL OR e.subject_id = ?2)
           AND e.start_utc_ms < ?4 AND {END} > ?3"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![now, subject_id, from, to], |r| {
        Ok(GameSpan {
            subject_id: r.get(0)?,
            source: r.get(1)?,
            start: r.get(2)?,
            end: r.get(3)?,
            tz_min: r.get(4)?,
            open: r.get(5)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        let span = row?;
        if span.end > span.start {
            out.push(span);
        }
    }
    Ok(out)
}

/// Per game subject: union of the foreground time of its linked
/// executables (also those of the games merged into it), clipped to
/// `[from, to)`. An executable's own application spans count, whatever
/// application they are merged into.
fn active_intervals(
    conn: &Connection,
    range: Option<(i64, i64)>,
    now: UtcMillis,
) -> Result<HashMap<i64, Vec<(i64, i64)>>> {
    let (from, to) = range.unwrap_or((i64::MIN, i64::MAX));
    let sql = format!(
        "SELECT coalesce(gm.into_subject_id, ge.game_subject_id),
                max(e.start_utc_ms, ?2), min({END}, ?3)
         FROM game_executables AS ge
         LEFT JOIN subject_merges AS gm ON gm.subject_id = ge.game_subject_id
         JOIN subjects AS a ON a.kind = 'application' AND a.canonical_key = ge.exe_key
         JOIN activity_effective AS e ON e.unmerged_subject_id = a.id
         WHERE e.kind = 'app_foreground' AND e.excluded = 0 AND e.status <> 'merged'
           AND e.start_utc_ms < ?3 AND {END} > ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![now, from, to], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let mut out: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
    for row in rows {
        let (game, s, e) = row?;
        if e > s {
            out.entry(game).or_default().push((s, e));
        }
    }
    Ok(out.into_iter().map(|(game, v)| (game, union(v))).collect())
}

// ---------------------------------------------------------------- per-game summary

/// Every counting game with its lifetime figures, most recently played
/// first (never-played games last, by name).
pub fn list_games(conn: &Connection, q: &GameQuery, now: UtcMillis) -> Result<Page<GameSummary>> {
    snapshot(conn, |c| list_games_in(c, q, now))
}

fn list_games_in(conn: &Connection, q: &GameQuery, now: UtcMillis) -> Result<Page<GameSummary>> {
    check_limit(q.limit)?;
    let search = match q.search.as_deref().map(str::trim) {
        Some(s) if s.chars().count() > MAX_SEARCH_LEN => {
            return Err(ValidationError::new(
                "search",
                format!("longer than {MAX_SEARCH_LEN} characters"),
            )
            .into());
        }
        Some("") | None => None,
        Some(s) => Some(like_pattern(s)),
    };
    // Statuses and ratings (protocol 16); with a status filter, the other
    // games are dropped before any span is read.
    let marks = crate::marks::effective_marks(conn)?;
    let mut games: Vec<(i64, String, String)> = conn
        .prepare(&format!(
            "SELECT g.id, coalesce(g.user_name, g.detected_name), g.canonical_key
             FROM subjects AS g
             WHERE {COUNTING_GAME}
               AND NOT EXISTS (SELECT 1 FROM subject_merges AS gm WHERE gm.subject_id = g.id)
               AND (?1 IS NULL OR g.detected_name LIKE ?1 ESCAPE '\\'
                    OR g.user_name LIKE ?1 ESCAPE '\\' OR g.canonical_key LIKE ?1 ESCAPE '\\')"
        ))?
        .query_map([search], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if let Some(status) = q.status {
        games.retain(|(id, _, _)| marks.get(id).is_some_and(|m| m.status == Some(status)));
    }
    let only = match games.as_slice() {
        [] => {
            return Ok(Page {
                items: Vec::new(),
                total: 0,
                limit: q.limit,
                offset: q.offset,
            });
        }
        // One game: read only its sessions.
        [(id, _, _)] => Some(*id),
        _ => None,
    };
    let mut spans: HashMap<i64, Vec<GameSpan>> = HashMap::new();
    for span in game_spans(conn, None, only, now)? {
        spans.entry(span.subject_id).or_default().push(span);
    }
    let active = active_intervals(conn, None, now)?;
    let mut exes: HashMap<i64, Vec<String>> = HashMap::new();
    {
        // Executables of merged games are listed under the game they count as.
        let mut stmt = conn.prepare(
            "SELECT coalesce(gm.into_subject_id, ge.game_subject_id), ge.exe_key
             FROM game_executables AS ge
             LEFT JOIN subject_merges AS gm ON gm.subject_id = ge.game_subject_id
             ORDER BY ge.exe_key",
        )?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))? {
            let (game, exe) = row?;
            exes.entry(game).or_default().push(exe);
        }
    }
    let mut items: Vec<GameSummary> = games
        .into_iter()
        .map(|(id, name, key)| {
            let own = spans.remove(&id).unwrap_or_default();
            let merged = union(own.iter().map(|s| (s.start, s.end)).collect());
            let sources: BTreeSet<String> = own.iter().map(|s| s.source.clone()).collect();
            let active_ms = active
                .get(&id)
                .map_or(0, |fg| intersection_length(&merged, fg));
            let mark = marks.get(&id).copied().unwrap_or_default();
            GameSummary {
                status: mark.status,
                rating: mark.rating,
                subject_id: id,
                name,
                canonical_key: key,
                total_ms: length(&merged),
                active_ms,
                session_count: merged.len() as u64,
                first_played_utc_ms: merged.first().map(|m| m.0),
                last_played_utc_ms: merged.last().map(|m| m.1),
                playing_now: own.iter().any(|s| s.open),
                sources: sources.into_iter().collect(),
                executables: exes.remove(&id).unwrap_or_default(),
            }
        })
        .collect();
    items.sort_by(|a, b| {
        b.last_played_utc_ms
            .cmp(&a.last_played_utc_ms)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then(a.subject_id.cmp(&b.subject_id))
    });
    let total = items.len() as u64;
    let start = usize::try_from(q.offset)
        .unwrap_or(usize::MAX)
        .min(items.len());
    let items: Vec<GameSummary> = items
        .into_iter()
        .skip(start)
        .take(q.limit as usize)
        .collect();
    Ok(Page {
        items,
        total,
        limit: q.limit,
        offset: q.offset,
    })
}

// ---------------------------------------------------------------- daily view

/// `YYYY-MM-DD` of a day number (days since 1970-01-01).
pub fn civil_date(days: i64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

/// Split `[start, end)` (UTC) at local midnights of a fixed offset.
/// Returns (local day number, UTC piece).
pub fn split_by_local_day(start: i64, end: i64, tz_min: i64) -> Vec<(i64, (i64, i64))> {
    let offset = tz_min * 60_000;
    let mut out = Vec::new();
    let mut s = start;
    while s < end {
        let day = (s + offset).div_euclid(DAY_MS);
        let next_midnight_utc = (day + 1) * DAY_MS - offset;
        let e = end.min(next_midnight_utc);
        out.push((day, (s, e)));
        s = e;
    }
    out
}

/// One row per game per local day for days overlapping `[from, to)`.
pub fn games_daily(conn: &Connection, q: &GamesDailyQuery, now: UtcMillis) -> Result<GamesDaily> {
    snapshot(conn, |c| games_daily_in(c, q, now))
}

fn games_daily_in(conn: &Connection, q: &GamesDailyQuery, now: UtcMillis) -> Result<GamesDaily> {
    if q.to_ms < q.from_ms {
        return Err(ValidationError::new("time range", "to_ms is before from_ms").into());
    }
    let plausible = |t: i64| (0..=MAX_TIME_MS).contains(&t);
    if !plausible(q.from_ms) || !plausible(q.to_ms) {
        return Err(
            ValidationError::new("time range", "times must be between 1970 and 3000").into(),
        );
    }
    if q.to_ms
        .checked_sub(q.from_ms)
        .is_none_or(|len| len > MAX_DAILY_RANGE_DAYS * DAY_MS)
    {
        return Err(ValidationError::new(
            "time range",
            format!("at most {MAX_DAILY_RANGE_DAYS} days"),
        )
        .into());
    }
    let range = Some((q.from_ms, q.to_ms));
    // (day, subject) -> (pieces, sources)
    type Cell = (Vec<(i64, i64)>, BTreeSet<String>);
    let mut cells: BTreeMap<(i64, i64), Cell> = BTreeMap::new();
    for span in game_spans(conn, range, q.subject_id, now)? {
        let (s, e) = (span.start.max(q.from_ms), span.end.min(q.to_ms));
        if e <= s {
            continue;
        }
        for (day, piece) in split_by_local_day(s, e, span.tz_min) {
            let cell = cells.entry((day, span.subject_id)).or_default();
            cell.0.push(piece);
            cell.1.insert(span.source.clone());
        }
    }
    let active = active_intervals(conn, range, now)?;
    let mut names: HashMap<i64, String> = HashMap::new();
    let mut rows = Vec::with_capacity(cells.len());
    for ((day, subject_id), (pieces, sources)) in cells {
        let merged = union(pieces);
        let name = match names.get(&subject_id) {
            Some(n) => n.clone(),
            None => {
                let n: String = conn.query_row(
                    "SELECT coalesce(user_name, detected_name) FROM subjects WHERE id = ?1",
                    [subject_id],
                    |r| r.get(0),
                )?;
                names.insert(subject_id, n.clone());
                n
            }
        };
        rows.push(GameDayRow {
            local_date: civil_date(day),
            subject_id,
            name,
            total_ms: length(&merged),
            active_ms: active
                .get(&subject_id)
                .map_or(0, |fg| intersection_length(&merged, fg)),
            session_count: merged.len() as u64,
            sources: sources.into_iter().collect(),
        });
    }
    rows.sort_by(|a, b| {
        b.local_date
            .cmp(&a.local_date)
            .then(b.total_ms.cmp(&a.total_ms))
            .then(a.subject_id.cmp(&b.subject_id))
    });
    let truncated = rows.len() > MAX_GAME_DAY_ROWS;
    rows.truncate(MAX_GAME_DAY_ROWS);
    Ok(GamesDaily {
        from_ms: q.from_ms,
        to_ms: q.to_ms,
        rows,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(-1), "1969-12-31");
        // 2024-02-29 = day 19782.
        assert_eq!(civil_date(19_782), "2024-02-29");
        assert_eq!(civil_date(20_454), "2026-01-01");
    }

    #[test]
    fn split_at_local_midnight() {
        // 2024-01-01 23:00 local (UTC+1) = 22:00 UTC, for 2 h.
        let day = 19_723; // 2024-01-01
        let start = day * DAY_MS + 22 * 3_600_000;
        let pieces = split_by_local_day(start, start + 2 * 3_600_000, 60);
        assert_eq!(pieces.len(), 2);
        assert_eq!(pieces[0].0, day);
        assert_eq!(pieces[0].1, (start, start + 3_600_000));
        assert_eq!(pieces[1].0, day + 1);
        assert_eq!(pieces[1].1, (start + 3_600_000, start + 2 * 3_600_000));
        // Negative offsets work the same way.
        let pieces = split_by_local_day(0, 3_600_000, -300);
        assert_eq!(pieces, vec![(-1, (0, 3_600_000))]);
    }
}
