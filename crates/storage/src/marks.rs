//! Statuses and ratings of movies, shows and games (migration 0011, ADR
//! 0012). Only what the user set is stored; nothing is ever guessed.
//!
//! Merged entries (ADR 0011):
//! * a mark is written to the subject the entry counts under (the target);
//! * reading, the target's own row wins, even when it is empty; without
//!   one, the newest row of the entries merged into it counts;
//! * clearing a mark while an entry merged into the target has one stores an
//!   empty row (so the member's mark does not show through), otherwise it
//!   deletes the row;
//! * separating needs nothing here: every entry kept its own row, so it gets
//!   its own mark back.
//!
//! Subjects are never deleted by "Clean up old entries" (it deletes spans
//! only), so marks stay; `ON DELETE CASCADE` removes a mark with its subject.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::query::{MARKABLE_KINDS, Mark, MarkStatus, check_rating};
use twologit_core::{SubjectKind, UtcMillis, ValidationError};

use crate::error::{Error, Result};

/// A status and rating as stored (either may be missing).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MarkValue {
    pub status: Option<MarkStatus>,
    pub rating: Option<u8>,
}

impl MarkValue {
    pub fn is_empty(&self) -> bool {
        self.status.is_none() && self.rating.is_none()
    }
}

fn parse_status(s: Option<String>) -> Result<Option<MarkStatus>> {
    s.map(|s| {
        MarkStatus::parse(&s).ok_or(Error::BadStoredValue {
            column: "status",
            value: s,
        })
    })
    .transpose()
}

fn parse_rating(r: Option<i64>) -> Option<u8> {
    r.and_then(|r| u8::try_from(r).ok())
        .filter(|r| check_rating(Some(*r)).is_ok())
}

/// Replace the mark of `subject_id` (written to the subject it counts
/// under). `not_found` for a missing subject, `bad_request` for a subject
/// that is not a movie, show or game, or a rating outside 1 to 10.
pub fn set_mark(
    conn: &mut Connection,
    subject_id: i64,
    status: Option<MarkStatus>,
    rating: Option<u8>,
    now: UtcMillis,
) -> Result<Mark> {
    check_rating(rating)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let target = crate::merges::resolved(&tx, subject_id)?;
    let kind: Option<String> = tx
        .query_row("SELECT kind FROM subjects WHERE id = ?1", [target], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(kind) = kind else {
        return Err(Error::NotFound(format!("item {subject_id} does not exist")));
    };
    let kind: SubjectKind = kind.parse().map_err(|_| Error::BadStoredValue {
        column: "subjects.kind",
        value: kind,
    })?;
    if !MARKABLE_KINDS.contains(&kind) {
        return Err(ValidationError::new(
            "subject_id",
            "only movies, shows and games have a status and rating",
        )
        .into());
    }
    let now = now.max(0);
    write_mark(&tx, target, MarkValue { status, rating }, now)?;
    tx.commit()?;
    Ok(Mark {
        subject_id: target,
        status,
        rating,
        updated_utc_ms: now,
    })
}

/// Store the mark of `target`, a movie, show or game that is not merged into
/// another, inside the caller's transaction.
pub(crate) fn write_mark(
    conn: &Connection,
    target: i64,
    value: MarkValue,
    now: UtcMillis,
) -> Result<()> {
    let member_marked: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM subject_marks AS k
                            JOIN subject_merges AS m ON m.subject_id = k.subject_id
                            WHERE m.into_subject_id = ?1
                              AND (k.status IS NOT NULL OR k.rating IS NOT NULL))",
        [target],
        |r| r.get(0),
    )?;
    if value.is_empty() && !member_marked {
        conn.execute("DELETE FROM subject_marks WHERE subject_id = ?1", [target])?;
    } else {
        conn.execute(
            "INSERT INTO subject_marks (subject_id, status, rating, updated_utc_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (subject_id) DO UPDATE SET
                 status = excluded.status, rating = excluded.rating,
                 updated_utc_ms = excluded.updated_utc_ms",
            params![
                target,
                value.status.map(MarkStatus::as_str),
                value.rating,
                now
            ],
        )?;
    }
    Ok(())
}

/// The mark every subject shows, keyed by the subject the marked entries
/// count under (merged entries resolved, see the module docs). Subjects
/// without a mark, or whose mark is empty, are left out. One pass over the
/// small `subject_marks` table.
pub fn effective_marks(conn: &Connection) -> Result<HashMap<i64, MarkValue>> {
    let mut stmt = conn.prepare_cached(
        "SELECT coalesce(m.into_subject_id, k.subject_id), k.subject_id, k.status, k.rating,
                k.updated_utc_ms
         FROM subject_marks AS k LEFT JOIN subject_merges AS m ON m.subject_id = k.subject_id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<i64>>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    // Per target: (own row, (updated, member id) of the best member row).
    let mut best: HashMap<i64, (bool, (i64, i64), MarkValue)> = HashMap::new();
    for row in rows {
        let (target, own_id, status, rating, updated) = row?;
        let value = MarkValue {
            status: parse_status(status)?,
            rating: parse_rating(rating),
        };
        let own = own_id == target;
        let rank = (updated, own_id);
        match best.get(&target) {
            Some((true, _, _)) => {}
            Some((false, r, _)) if !own && *r >= rank => {}
            _ => {
                best.insert(target, (own, rank, value));
            }
        }
    }
    Ok(best
        .into_iter()
        .filter(|(_, (_, _, v))| !v.is_empty())
        .map(|(id, (_, _, v))| (id, v))
        .collect())
}

/// The mark `id` shows (as [`effective_marks`]; `id` should be a subject
/// that is not merged into another).
pub fn effective_mark(conn: &Connection, id: i64) -> Result<MarkValue> {
    let own: Option<(Option<String>, Option<i64>)> = conn
        .query_row(
            "SELECT status, rating FROM subject_marks WHERE subject_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let row = match own {
        Some(row) => Some(row),
        None => conn
            .query_row(
                "SELECT k.status, k.rating FROM subject_marks AS k
                 JOIN subject_merges AS m ON m.subject_id = k.subject_id
                 WHERE m.into_subject_id = ?1
                 ORDER BY k.updated_utc_ms DESC, k.subject_id DESC LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?,
    };
    Ok(match row {
        Some((status, rating)) => MarkValue {
            status: parse_status(status)?,
            rating: parse_rating(rating),
        },
        None => MarkValue::default(),
    })
}
