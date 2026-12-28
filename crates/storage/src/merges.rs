//! Merged entries (migration 0009, ADR 0011): the user says two subjects
//! are the same item. Only `subject_merges` changes; every span, view and
//! subject stays as it was recorded, and trackers keep writing to the
//! original subject, so future time follows the merge and separating is
//! exact.
//!
//! * One level: a subject merged into another is never a target itself, and
//!   a subject that has entries merged into it is not merged away. (Moving
//!   those entries along would make separating inexact, and would show
//!   entries again that only their excluded target hides.)
//! * Only kinds of [`mergeable_kinds`] (same kind; movies with videos), and
//!   never the provisional game of an unanswered or rejected candidate.
//! * Exclusion: an entry is hidden while it or the entry it is merged into
//!   is excluded. A merge never shows anything the user excluded, and
//!   separating restores each entry's own state. Merging into an excluded
//!   entry deletes the song covers it now hides, as excluding would.
//!
//! Writes run on the writer's connection inside the caller's transaction
//! ([`crate::history::apply`]).

use rusqlite::{Connection, OptionalExtension, params};
use twologit_core::query::mergeable_kinds;
use twologit_core::{SubjectKind, UtcMillis, ValidationError};

use crate::error::{Error, Result};

/// The subject `id`, as these checks need it.
struct Entry {
    kind: SubjectKind,
    name: String,
    merged_into: Option<i64>,
}

fn entry(conn: &Connection, id: i64) -> Result<Entry> {
    let row: Option<(String, String, Option<i64>)> = conn
        .query_row(
            "SELECT s.kind, coalesce(s.user_name, s.detected_name), m.into_subject_id
             FROM subjects AS s LEFT JOIN subject_merges AS m ON m.subject_id = s.id
             WHERE s.id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((kind, name, merged_into)) = row else {
        return Err(Error::NotFound(format!("item {id} does not exist")));
    };
    Ok(Entry {
        kind: kind.parse().map_err(|_| Error::BadStoredValue {
            column: "subjects.kind",
            value: kind,
        })?,
        name,
        merged_into,
    })
}

/// The provisional subject of a candidate the user has not confirmed: its
/// time must stay hidden until the candidate is answered.
fn is_provisional_game(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM game_candidates
             WHERE subject_id = ?1 AND status IN ('pending', 'rejected')",
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Merge `id` into `into`. See the module docs for the rules.
pub fn merge(conn: &Connection, id: i64, into: i64, now: UtcMillis) -> Result<()> {
    if id == into {
        return Err(ValidationError::new("merge", "an item cannot be merged with itself").into());
    }
    let source = entry(conn, id)?;
    let target = entry(conn, into)?;
    if let Some(other) = source.merged_into {
        return Err(Error::Conflict(format!(
            "{} is already merged into item {other}; separate it first",
            source.name
        )));
    }
    if target.merged_into.is_some() {
        return Err(ValidationError::new(
            "merge",
            format!(
                "{} is itself merged into another item; merge into that one instead",
                target.name
            ),
        )
        .into());
    }
    if !mergeable_kinds(source.kind).contains(&target.kind) {
        return Err(ValidationError::new(
            "merge",
            format!(
                "a {} cannot be merged with a {}",
                source.kind.as_str().replace('_', " "),
                target.kind.as_str().replace('_', " ")
            ),
        )
        .into());
    }
    for (game, e) in [(id, &source), (into, &target)] {
        if e.kind == SubjectKind::Game && is_provisional_game(conn, game)? {
            return Err(ValidationError::new(
                "merge",
                format!(
                    "{} is still waiting for your answer in Games; answer it first",
                    e.name
                ),
            )
            .into());
        }
    }
    if !members(conn, id)?.is_empty() {
        return Err(ValidationError::new(
            "merge",
            format!(
                "other entries are merged into {}; separate them first, or keep it",
                source.name
            ),
        )
        .into());
    }
    conn.execute(
        "INSERT INTO subject_merges (subject_id, into_subject_id, merged_utc_ms)
         VALUES (?1, ?2, ?3)",
        params![id, into, now.max(0)],
    )?;
    // Now hidden through the target or its group: the covers go, as on
    // excluding.
    crate::song_covers::forget_hidden(conn)?;
    Ok(())
}

/// Undo the merge of `id`. `conflict` if it is not merged.
pub fn separate(conn: &Connection, id: i64) -> Result<()> {
    let source = entry(conn, id)?;
    if source.merged_into.is_none() {
        return Err(Error::Conflict(format!(
            "{} is not merged into another item",
            source.name
        )));
    }
    conn.execute("DELETE FROM subject_merges WHERE subject_id = ?1", [id])?;
    Ok(())
}

/// The subject `id` counts under (itself when it is not merged).
pub fn resolved(conn: &Connection, id: i64) -> Result<i64> {
    Ok(conn
        .query_row(
            "SELECT into_subject_id FROM subject_merges WHERE subject_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(id))
}

/// `id`'s whole group: the subject it counts under and every entry merged
/// into that one.
pub fn group(conn: &Connection, id: i64) -> Result<Vec<i64>> {
    let root = resolved(conn, id)?;
    let mut ids: Vec<i64> = conn
        .prepare("SELECT subject_id FROM subject_merges WHERE into_subject_id = ?1 ORDER BY 1")?
        .query_map([root], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    ids.insert(0, root);
    Ok(ids)
}

/// The entries merged into `id`, oldest merge first.
pub fn members(conn: &Connection, id: i64) -> Result<Vec<i64>> {
    Ok(conn
        .prepare(
            "SELECT subject_id FROM subject_merges WHERE into_subject_id = ?1
             ORDER BY merged_utc_ms, subject_id",
        )?
        .query_map([id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Whether a tracker records an application or website: its key and
/// whether it is hidden (own exclusion or that of its merge target).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackedExclusion {
    pub kind: SubjectKind,
    pub canonical_key: String,
    pub excluded: bool,
}

/// [`TrackedExclusion`] of those of `ids` that are applications or
/// websites (the kinds trackers stop recording live), in the order given.
pub fn tracked_exclusions(conn: &Connection, ids: &[i64]) -> Result<Vec<TrackedExclusion>> {
    let mut stmt = conn.prepare(
        "SELECT s.kind, s.canonical_key, e.excluded
         FROM subjects AS s JOIN subject_effective AS e ON e.id = s.id
         WHERE s.id = ?1 AND s.kind IN ('application', 'website')",
    )?;
    let mut out = Vec::new();
    for id in ids {
        let row: Option<(String, String, bool)> = stmt
            .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        if let Some((kind, canonical_key, excluded)) = row {
            out.push(TrackedExclusion {
                kind: kind.parse().map_err(|_| Error::BadStoredValue {
                    column: "subjects.kind",
                    value: kind,
                })?,
                canonical_key,
                excluded,
            });
        }
    }
    Ok(out)
}
