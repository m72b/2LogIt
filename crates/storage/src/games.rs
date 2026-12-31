//! Game tracking state (Feature 6): executables linked to games, candidates
//! found by the engine's own detection, and the user's answers.
//!
//! Everything here runs on the writer's connection. Functions taking
//! `&mut Connection` own their transaction; `*_on` functions run inside the
//! caller's. Observed spans are never modified: hiding or re-attributing a
//! candidate's provisional sessions is done with span corrections (originals
//! preserved, every change in `correction_history`).
//!
//! Identity: games detected by the engine are `game` subjects with the key
//! `exe:<exe key>` (`exe:eldenring.exe`); a game may have several executables
//! (`game_executables`), e.g. after "same as an existing game". While a
//! candidate is pending its provisional subject is excluded, so its sessions
//! are hidden from every total.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::query::{CandidateAnswer, CandidateStatus, GameSignal};
use twologit_core::{SubjectKind, SubjectRef, UtcMillis, ValidationError};

use crate::edits::{self, SpanCorrection};
use crate::error::{Error, Result};
use crate::spans;

/// Prefix of the canonical key of games found by the engine's detection.
pub const ENGINE_GAME_PREFIX: &str = "exe:";
/// Correction note on provisional sessions the user said are not a game.
pub const NOT_A_GAME_NOTE: &str = "not a game (answered in 2LogIt)";
/// Correction note on provisional sessions re-attributed to another game.
pub const SAME_AS_NOTE: &str = "same game as another game (answered in 2LogIt)";
/// Category of game subjects.
pub const GAMES_CATEGORY: &str = "games";

/// A game subject as the tracker refers to it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct GameRef {
    pub canonical_key: String,
    /// Detected name (the user's rename lives in `subjects.user_name`).
    pub name: String,
}

impl GameRef {
    pub fn subject_ref(&self) -> SubjectRef {
        SubjectRef::new(SubjectKind::Game, &self.canonical_key, &self.name)
            .with_category_hint(GAMES_CATEGORY)
    }
}

/// `exe:<exe key>`.
pub fn engine_game_key(exe_key: &str) -> String {
    format!("{ENGINE_GAME_PREFIX}{exe_key}")
}

/// What the tracker needs at start-up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GamesState {
    /// Executables linked to a game.
    pub links: Vec<(String, GameRef)>,
    /// Pending candidates and their provisional game subject.
    pub pending: Vec<(String, GameRef)>,
    /// Every executable that must never be asked about (any candidate row
    /// or link).
    pub asked: Vec<String>,
}

pub fn games_state(conn: &Connection) -> Result<GamesState> {
    let mut state = GamesState::default();
    let mut stmt = conn.prepare(
        "SELECT e.exe_key, s.canonical_key, s.detected_name
         FROM game_executables AS e JOIN subjects AS s ON s.id = e.game_subject_id
         ORDER BY e.exe_key",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
        let (exe, canonical_key, name): (String, String, String) = row?;
        state.links.push((
            exe,
            GameRef {
                canonical_key,
                name,
            },
        ));
    }
    let mut stmt = conn.prepare(
        "SELECT c.exe_key, s.canonical_key, s.detected_name
         FROM game_candidates AS c JOIN subjects AS s ON s.id = c.subject_id
         WHERE c.status = 'pending' ORDER BY c.exe_key",
    )?;
    for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
        let (exe, canonical_key, name): (String, String, String) = row?;
        state.pending.push((
            exe,
            GameRef {
                canonical_key,
                name,
            },
        ));
    }
    let mut stmt = conn.prepare(
        "SELECT exe_key FROM game_candidates UNION SELECT exe_key FROM game_executables",
    )?;
    state.asked = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(state)
}

/// A new candidate found by the engine's detection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCandidate {
    /// Lowercase executable key (the application subject's key).
    pub exe_key: String,
    /// File name as on disk, for display.
    pub exe_name: String,
    pub suggested_name: Option<String>,
    pub signal: GameSignal,
    /// The provisional game subject its sessions are recorded under.
    pub game: GameRef,
    pub first_seen_utc_ms: UtcMillis,
}

fn check_exe_key(exe_key: &str) -> Result<()> {
    let ok = !exe_key.is_empty()
        && exe_key.chars().count() <= 256
        && !exe_key.contains(['\\', '/', ':'])
        && exe_key == exe_key.to_lowercase()
        && !exe_key.chars().any(char::is_control);
    if ok {
        Ok(())
    } else {
        Err(ValidationError::new("executable key", "must be a lowercase file name").into())
    }
}

/// Check a game name given by the user (same rules as subject names).
pub fn check_game_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() {
        return Err(ValidationError::new("game name", "must not be empty").into());
    }
    SubjectRef::new(SubjectKind::Game, "x", name).validate()?;
    Ok(name.to_owned())
}

/// Record a candidate and its provisional (excluded) game subject. Returns
/// the candidate id, or `None` if the executable was asked about before or
/// is already linked to a game (nothing changes then).
pub fn create_candidate(conn: &mut Connection, c: &NewCandidate) -> Result<Option<i64>> {
    check_exe_key(&c.exe_key)?;
    if c.exe_name.is_empty()
        || c.exe_name.chars().count() > 260
        || c.exe_name.contains(['\\', '/', ':'])
    {
        return Err(ValidationError::new("executable name", "must be a file name").into());
    }
    let suggested = match c.suggested_name.as_deref().map(str::trim) {
        Some(s) if !s.is_empty() && check_game_name(s).is_ok() => {
            Some(s.chars().take(256).collect::<String>())
        }
        _ => None,
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let known: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM game_candidates WHERE exe_key = ?1)
             OR EXISTS (SELECT 1 FROM game_executables WHERE exe_key = ?1)",
        [&c.exe_key],
        |r| r.get(0),
    )?;
    if known {
        return Ok(None);
    }
    let subject_id = spans::resolve_subject(&tx, &c.game.subject_ref(), c.first_seen_utc_ms)?;
    tx.execute(
        "UPDATE subjects SET excluded = 1, updated_utc_ms = ?2 WHERE id = ?1 AND excluded = 0",
        params![subject_id, c.first_seen_utc_ms],
    )?;
    let id: i64 = tx.query_row(
        "INSERT INTO game_candidates (exe_key, exe_name, suggested_name, signal, status,
                                      subject_id, first_seen_utc_ms)
         VALUES (?1, ?2, ?3, ?4, 'pending', ?5, ?6) RETURNING id",
        params![
            c.exe_key,
            c.exe_name,
            suggested,
            c.signal.as_str(),
            subject_id,
            c.first_seen_utc_ms
        ],
        |r| r.get(0),
    )?;
    tx.commit()?;
    Ok(Some(id))
}

/// What an answer (or a manual mark) changed, for the tracker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkChange {
    pub exe_key: String,
    /// The game the executable now belongs to; `None`: not a game.
    pub link: Option<GameRef>,
}

struct CandidateRow {
    exe_key: String,
    status: CandidateStatus,
    subject_id: Option<i64>,
    game_subject_id: Option<i64>,
}

fn candidate_row(
    conn: &Connection,
    sql_where: &str,
    key: &dyn rusqlite::ToSql,
) -> Result<Option<CandidateRow>> {
    let raw: Option<(String, String, Option<i64>, Option<i64>)> = conn
        .query_row(
            &format!(
                "SELECT exe_key, status, subject_id, game_subject_id FROM game_candidates
                 WHERE {sql_where}"
            ),
            [key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    raw.map(|(exe_key, status, subject_id, game_subject_id)| {
        Ok(CandidateRow {
            exe_key,
            status: status.parse().map_err(|_| Error::BadStoredValue {
                column: "game_candidates.status",
                value: status.clone(),
            })?,
            subject_id,
            game_subject_id,
        })
    })
    .transpose()
}

fn game_ref(conn: &Connection, subject_id: i64) -> Result<GameRef> {
    let (canonical_key, name) = conn.query_row(
        "SELECT canonical_key, detected_name FROM subjects WHERE id = ?1",
        [subject_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(GameRef {
        canonical_key,
        name,
    })
}

/// Whether `subject_id` is a game the user can link to: a game that counts
/// (not excluded, not a pending or rejected candidate's provisional subject,
/// an engine game only while linked).
fn is_linkable_game(conn: &Connection, subject_id: i64) -> Result<bool> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT 1 FROM subjects AS g WHERE g.id = ?1 AND {}",
                crate::game_queries::COUNTING_GAME
            ),
            [subject_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn link_exe(
    tx: &Connection,
    exe_key: &str,
    game_subject_id: i64,
    origin: &str,
    now: UtcMillis,
) -> Result<()> {
    tx.execute(
        "INSERT INTO game_executables (exe_key, game_subject_id, origin, created_utc_ms)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (exe_key) DO UPDATE SET game_subject_id = excluded.game_subject_id,
                                             origin = excluded.origin",
        params![exe_key, game_subject_id, origin, now],
    )?;
    Ok(())
}

/// Apply the user's answer to a pending candidate, atomically: candidate
/// status, executable link, subject changes and the corrections of its
/// finished provisional sessions. `NotFound` if it does not exist,
/// `Conflict` if it was answered before, `Invalid` for a bad name or target.
pub fn answer_candidate(
    conn: &mut Connection,
    candidate_id: i64,
    answer: &CandidateAnswer,
    now: UtcMillis,
) -> Result<LinkChange> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row = candidate_row(&tx, "id = ?1", &candidate_id)?
        .ok_or_else(|| Error::NotFound(format!("game candidate {candidate_id} does not exist")))?;
    if row.status != CandidateStatus::Pending {
        return Err(Error::Conflict(format!(
            "game candidate {candidate_id} was already answered"
        )));
    }
    let subject_id = row.subject_id.ok_or_else(|| {
        Error::NotFound(format!("the subject of candidate {candidate_id} is gone"))
    })?;
    let link = match answer {
        CandidateAnswer::Game { name } => {
            let name = check_game_name(name)?;
            tx.execute(
                "UPDATE subjects SET user_name = ?2, excluded = 0, updated_utc_ms = ?3 WHERE id = ?1",
                params![subject_id, name, now],
            )?;
            link_exe(&tx, &row.exe_key, subject_id, "candidate", now)?;
            set_status(
                &tx,
                candidate_id,
                CandidateStatus::Confirmed,
                Some(subject_id),
                now,
            )?;
            Some(game_ref(&tx, subject_id)?)
        }
        CandidateAnswer::NotGame => {
            set_status(&tx, candidate_id, CandidateStatus::Rejected, None, now)?;
            None
        }
        CandidateAnswer::SameAs { game_subject_id } => {
            if *game_subject_id == subject_id || !is_linkable_game(&tx, *game_subject_id)? {
                return Err(ValidationError::new(
                    "game_subject_id",
                    "must be an existing game (not a candidate)",
                )
                .into());
            }
            link_exe(&tx, &row.exe_key, *game_subject_id, "same_as", now)?;
            set_status(
                &tx,
                candidate_id,
                CandidateStatus::Confirmed,
                Some(*game_subject_id),
                now,
            )?;
            Some(game_ref(&tx, *game_subject_id)?)
        }
    };
    reconcile_candidate_on(&tx, &row.exe_key, now)?;
    tx.commit()?;
    Ok(LinkChange {
        exe_key: row.exe_key,
        link,
    })
}

fn set_status(
    tx: &Connection,
    id: i64,
    status: CandidateStatus,
    game_subject_id: Option<i64>,
    now: UtcMillis,
) -> Result<()> {
    tx.execute(
        "UPDATE game_candidates SET status = ?2, game_subject_id = ?3, answered_utc_ms = ?4
         WHERE id = ?1",
        params![id, status.as_str(), game_subject_id, now],
    )?;
    Ok(())
}

/// Bring the corrections of a candidate's finished provisional sessions in
/// line with its answer (idempotent): "not a game" hides them, "same as"
/// re-attributes them to the other game. Pending and "a game" candidates
/// need nothing. Returns the number of spans changed.
pub fn reconcile_candidate_on(tx: &Connection, exe_key: &str, now: UtcMillis) -> Result<usize> {
    let Some(row) = candidate_row(tx, "exe_key = ?1", &exe_key)? else {
        return Ok(0);
    };
    let Some(subject_id) = row.subject_id else {
        return Ok(0);
    };
    let target = match (row.status, row.game_subject_id) {
        (CandidateStatus::Rejected, _) => None,
        (CandidateStatus::Confirmed, Some(game)) if game != subject_id => Some(game),
        _ => return Ok(0),
    };
    let ids: Vec<i64> = tx
        .prepare(
            "SELECT id FROM activity_spans
             WHERE subject_id = ?1 AND kind = 'game_session' AND end_utc_ms IS NOT NULL
             ORDER BY id",
        )?
        .query_map([subject_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut changed = 0;
    for id in ids {
        match target {
            None => {
                if edits::set_span_excluded_on(tx, id, true, Some(NOT_A_GAME_NOTE), None, now)? {
                    changed += 1;
                }
            }
            Some(game) => {
                let before = edits::span_correction(tx, id)?;
                let after = SpanCorrection {
                    subject_id: Some(game),
                    note: Some(SAME_AS_NOTE.to_owned()),
                    ..before.clone()
                };
                if after != before {
                    edits::set_span_correction_on(tx, id, &after, now)?;
                    changed += 1;
                }
            }
        }
    }
    Ok(changed)
}

/// [`reconcile_candidate_on`] in its own transaction.
pub fn reconcile_candidate(conn: &mut Connection, exe_key: &str, now: UtcMillis) -> Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let n = reconcile_candidate_on(&tx, exe_key, now)?;
    tx.commit()?;
    Ok(n)
}

/// Reconcile every answered candidate (start-up: sessions that were still
/// open when the user answered and were closed by crash recovery).
pub fn reconcile_all(conn: &mut Connection, now: UtcMillis) -> Result<usize> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let keys: Vec<String> = tx
        .prepare("SELECT exe_key FROM game_candidates WHERE status <> 'pending'")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut n = 0;
    for key in keys {
        n += reconcile_candidate_on(&tx, &key, now)?;
    }
    tx.commit()?;
    Ok(n)
}

/// Mark an application as a game (or rename the game it already is).
/// Returns the change for the tracker and the game subject id. A pending
/// candidate for the same executable is confirmed (its provisional time
/// counts). `Invalid` if the subject is not an application.
pub fn mark_as_game(
    conn: &mut Connection,
    app_subject_id: i64,
    name: Option<&str>,
    now: UtcMillis,
) -> Result<(LinkChange, i64)> {
    let name = name.map(check_game_name).transpose()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let app: Option<(String, String, String)> = tx
        .query_row(
            "SELECT kind, canonical_key, coalesce(user_name, detected_name) FROM subjects
             WHERE id = ?1",
            [app_subject_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((kind, exe_key, app_name)) = app else {
        return Err(Error::NotFound(format!(
            "subject {app_subject_id} does not exist"
        )));
    };
    if kind != SubjectKind::Application.as_str() {
        return Err(ValidationError::new("subject_id", "must be an application").into());
    }
    check_exe_key(&exe_key)?;
    let linked: Option<i64> = tx
        .query_row(
            "SELECT game_subject_id FROM game_executables WHERE exe_key = ?1",
            [&exe_key],
            |r| r.get(0),
        )
        .optional()?;
    let candidate = candidate_row(&tx, "exe_key = ?1", &exe_key)?;
    let game_id = match (linked, &candidate) {
        (Some(game), _) => game,
        (None, Some(c)) if c.status == CandidateStatus::Pending && c.subject_id.is_some() => {
            let subject = c.subject_id.unwrap_or_default();
            tx.execute(
                "UPDATE subjects SET excluded = 0, updated_utc_ms = ?2 WHERE id = ?1",
                params![subject, now],
            )?;
            tx.execute(
                "UPDATE game_candidates SET status = 'confirmed', game_subject_id = ?2,
                                            answered_utc_ms = ?3
                 WHERE exe_key = ?1",
                params![exe_key, subject, now],
            )?;
            link_exe(&tx, &exe_key, subject, "candidate", now)?;
            subject
        }
        (None, _) => {
            let game = GameRef {
                canonical_key: engine_game_key(&exe_key),
                name: app_name,
            };
            let id = spans::resolve_subject(&tx, &game.subject_ref(), now)?;
            tx.execute(
                "UPDATE subjects SET excluded = 0, updated_utc_ms = ?2 WHERE id = ?1 AND excluded = 1",
                params![id, now],
            )?;
            link_exe(&tx, &exe_key, id, "manual", now)?;
            // Asked before and answered "not a game" (or unmarked): the row
            // now records the game, so the game counts again. Sessions hidden
            // by that answer keep their corrections and stay hidden.
            tx.execute(
                "UPDATE game_candidates SET status = 'confirmed', game_subject_id = ?2,
                                            answered_utc_ms = coalesce(answered_utc_ms, ?3)
                 WHERE exe_key = ?1 AND status = 'rejected'",
                params![exe_key, id, now],
            )?;
            id
        }
    };
    if let Some(name) = name {
        tx.execute(
            "UPDATE subjects SET user_name = ?2, updated_utc_ms = ?3 WHERE id = ?1",
            params![game_id, name, now],
        )?;
    }
    let link = game_ref(&tx, game_id)?;
    tx.commit()?;
    Ok((
        LinkChange {
            exe_key,
            link: Some(link),
        },
        game_id,
    ))
}

/// Unlink executables from games: for an application subject its own
/// executable, for a game subject all of its executables. The executables
/// are remembered so they are never asked about. A game the engine made
/// (`exe:` key) that is left without executables is excluded (hidden with
/// its sessions; marking the application again shows it again); games from
/// other sources keep their sessions. Returns what changed.
pub fn unmark_game(
    conn: &mut Connection,
    subject_id: i64,
    now: UtcMillis,
) -> Result<Vec<LinkChange>> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let subject: Option<(String, String)> = tx
        .query_row(
            "SELECT kind, canonical_key FROM subjects WHERE id = ?1",
            [subject_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((kind, key)) = subject else {
        return Err(Error::NotFound(format!(
            "subject {subject_id} does not exist"
        )));
    };
    let exes: Vec<String> = if kind == SubjectKind::Application.as_str() {
        vec![key]
    } else if kind == SubjectKind::Game.as_str() {
        if !crate::merges::members(&tx, subject_id)?.is_empty() {
            // Their executables would stay linked and keep counting here.
            return Err(ValidationError::new(
                "subject_id",
                "other games are merged into this one; separate them first",
            )
            .into());
        }
        tx.prepare("SELECT exe_key FROM game_executables WHERE game_subject_id = ?1")?
            .query_map([subject_id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?
    } else {
        return Err(ValidationError::new("subject_id", "must be an application or a game").into());
    };
    let mut changes = Vec::new();
    for exe in exes {
        let game: Option<(i64, String)> = tx
            .query_row(
                "SELECT s.id, s.canonical_key FROM game_executables AS e
                 JOIN subjects AS s ON s.id = e.game_subject_id WHERE e.exe_key = ?1",
                [&exe],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        tx.execute("DELETE FROM game_executables WHERE exe_key = ?1", [&exe])?;
        // A game the engine made from this executable alone is no game any
        // more: hide it (marking the application again shows it again).
        // Games from other sources (GameLobbies) stay.
        if let Some((game_id, key)) = game {
            let others: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM game_executables WHERE game_subject_id = ?1)",
                [game_id],
                |r| r.get(0),
            )?;
            if key.starts_with(ENGINE_GAME_PREFIX) && !others {
                tx.execute(
                    "UPDATE subjects SET excluded = 1, updated_utc_ms = ?2 WHERE id = ?1",
                    params![game_id, now],
                )?;
            }
        }
        if check_exe_key(&exe).is_ok() {
            let exe_name: String = exe.chars().take(260).collect();
            tx.execute(
                "INSERT INTO game_candidates (exe_key, exe_name, signal, status, first_seen_utc_ms,
                                              answered_utc_ms)
                 VALUES (?1, ?2, 'manual', 'rejected', ?3, ?3)
                 ON CONFLICT (exe_key) DO NOTHING",
                params![exe, exe_name, now],
            )?;
            // A still pending candidate becomes "not a game".
            tx.execute(
                "UPDATE game_candidates SET status = 'rejected', answered_utc_ms = ?2,
                                            game_subject_id = NULL
                 WHERE exe_key = ?1 AND status = 'pending'",
                params![exe, now],
            )?;
            // Answered "same as Y" before: point the row back at its own
            // provisional subject, so reconcile stops re-attributing to Y
            // (corrections already made stay).
            tx.execute(
                "UPDATE game_candidates SET game_subject_id = subject_id
                 WHERE exe_key = ?1 AND status = 'confirmed' AND subject_id IS NOT NULL
                   AND game_subject_id IS NOT subject_id",
                [&exe],
            )?;
            reconcile_candidate_on(&tx, &exe, now)?;
        }
        changes.push(LinkChange {
            exe_key: exe,
            link: None,
        });
    }
    tx.commit()?;
    Ok(changes)
}

// ---------------------------------------------------------------- sync state

/// One importer's sync state (`sync_state`), generic across importers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncState {
    pub source_id: String,
    /// `never`, `ok`, `error`, `disabled` or `guard`.
    pub status: String,
    pub last_attempt_utc_ms: Option<UtcMillis>,
    pub last_success_utc_ms: Option<UtcMillis>,
    pub last_error: Option<String>,
    pub fingerprint: Option<String>,
    pub guard_warning: Option<String>,
    pub counters_json: Option<String>,
}

impl SyncState {
    pub fn new(source_id: &str) -> Self {
        Self {
            source_id: source_id.to_owned(),
            status: "never".into(),
            last_attempt_utc_ms: None,
            last_success_utc_ms: None,
            last_error: None,
            fingerprint: None,
            guard_warning: None,
            counters_json: None,
        }
    }
}

pub fn load_sync_state(conn: &Connection, source_id: &str) -> Result<Option<SyncState>> {
    Ok(conn
        .query_row(
            "SELECT source_id, status, last_attempt_utc_ms, last_success_utc_ms, last_error,
                    fingerprint, guard_warning, counters_json
             FROM sync_state WHERE source_id = ?1",
            [source_id],
            |r| {
                Ok(SyncState {
                    source_id: r.get(0)?,
                    status: r.get(1)?,
                    last_attempt_utc_ms: r.get(2)?,
                    last_success_utc_ms: r.get(3)?,
                    last_error: r.get(4)?,
                    fingerprint: r.get(5)?,
                    guard_warning: r.get(6)?,
                    counters_json: r.get(7)?,
                })
            },
        )
        .optional()?)
}

fn cut(s: &Option<String>, max: usize) -> Option<String> {
    s.as_ref().map(|s| s.chars().take(max).collect())
}

pub fn save_sync_state(conn: &Connection, s: &SyncState, now: UtcMillis) -> Result<()> {
    conn.execute(
        "INSERT INTO sync_state (source_id, status, last_attempt_utc_ms, last_success_utc_ms,
                                 last_error, fingerprint, guard_warning, counters_json,
                                 updated_utc_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (source_id) DO UPDATE SET
             status = excluded.status,
             last_attempt_utc_ms = excluded.last_attempt_utc_ms,
             last_success_utc_ms = excluded.last_success_utc_ms,
             last_error = excluded.last_error,
             fingerprint = excluded.fingerprint,
             guard_warning = excluded.guard_warning,
             counters_json = excluded.counters_json,
             updated_utc_ms = excluded.updated_utc_ms",
        params![
            s.source_id,
            s.status,
            s.last_attempt_utc_ms,
            s.last_success_utc_ms,
            cut(&s.last_error, 1000),
            cut(&s.fingerprint, 256),
            cut(&s.guard_warning, 1000),
            s.counters_json,
            now
        ],
    )?;
    Ok(())
}
