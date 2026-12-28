//! User edits: span corrections (stored beside the original, with history),
//! exclusion, tags and categories.
//!
//! Most user edits reach these through [`crate::history`]. They run on the
//! writer's connection (e.g. via [`crate::WriterHandle::exec`]) so the
//! single-writer rule holds.

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use twologit_core::UtcMillis;
use twologit_core::ValidationError;

use crate::error::{Error, Result};

/// The corrected values of a span. `None` keeps the original value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpanCorrection {
    pub start_utc_ms: Option<UtcMillis>,
    pub end_utc_ms: Option<UtcMillis>,
    pub subject_id: Option<i64>,
    pub excluded: bool,
    pub note: Option<String>,
}

impl SpanCorrection {
    fn is_empty(&self) -> bool {
        *self == SpanCorrection::default()
    }

    fn to_json(&self) -> Value {
        json!({
            "start_utc_ms": self.start_utc_ms,
            "end_utc_ms": self.end_utc_ms,
            "subject_id": self.subject_id,
            "excluded": self.excluded,
            "note": self.note,
        })
    }
}

/// Set (or with an empty correction, clear) the correction of a finished
/// span and append the change to `correction_history`, atomically. The
/// span's own columns are never modified.
pub fn set_span_correction(
    conn: &mut Connection,
    span_id: i64,
    correction: &SpanCorrection,
    now: UtcMillis,
) -> Result<()> {
    let tx = conn.transaction()?;
    set_span_correction_on(&tx, span_id, correction, now)?;
    tx.commit()?;
    Ok(())
}

/// [`set_span_correction`] on a connection whose transaction the caller
/// owns (importers and game answers that change many spans atomically).
pub fn set_span_correction_on(
    tx: &Connection,
    span_id: i64,
    c: &SpanCorrection,
    now: UtcMillis,
) -> Result<()> {
    set_span_correction_in(tx, span_id, c, now)
}

/// The current correction of a span (an empty one if it has none).
pub fn span_correction(conn: &Connection, span_id: i64) -> Result<SpanCorrection> {
    Ok(current_correction(conn, span_id)?.unwrap_or_default())
}

/// Exclude (or include again) one finished span, keeping every other field
/// of an existing correction. `note` replaces the note when given; when
/// including again, a note equal to `clear_note` is removed. Runs inside the
/// caller's transaction. Returns whether anything changed.
pub fn set_span_excluded_on(
    tx: &Connection,
    span_id: i64,
    excluded: bool,
    note: Option<&str>,
    clear_note: Option<&str>,
    now: UtcMillis,
) -> Result<bool> {
    let before = span_correction(tx, span_id)?;
    let mut after = before.clone();
    after.excluded = excluded;
    if let Some(note) = note {
        after.note = Some(note.to_owned());
    }
    if !excluded && after.note.as_deref().is_some_and(|n| Some(n) == clear_note) {
        after.note = None;
    }
    if after == before {
        return Ok(false);
    }
    set_span_correction_in(tx, span_id, &after, now)?;
    Ok(true)
}

fn set_span_correction_in(
    tx: &Connection,
    span_id: i64,
    c: &SpanCorrection,
    now: UtcMillis,
) -> Result<()> {
    let span: Option<(UtcMillis, Option<UtcMillis>, String)> = tx
        .query_row(
            "SELECT start_utc_ms, end_utc_ms, status FROM activity_spans WHERE id = ?1",
            [span_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((start, end, status)) = span else {
        return Err(Error::NotFound(format!("span {span_id} does not exist")));
    };
    let Some(end) = end else {
        return Err(Error::Conflict(format!(
            "span {span_id} is still {status}; only finished spans can be corrected"
        )));
    };
    let eff_start = c.start_utc_ms.unwrap_or(start);
    let eff_end = c.end_utc_ms.unwrap_or(end);
    if eff_start < 0 || eff_end < eff_start {
        return Err(
            ValidationError::new("correction", "the corrected span ends before it starts").into(),
        );
    }
    if let Some(note) = &c.note {
        if note.chars().count() > 2000 {
            return Err(
                ValidationError::new("correction note", "longer than 2000 characters").into(),
            );
        }
    }
    if let Some(subject_id) = c.subject_id {
        let exists = tx
            .query_row("SELECT 1 FROM subjects WHERE id = ?1", [subject_id], |_| {
                Ok(())
            })
            .optional()?
            .is_some();
        if !exists {
            return Err(Error::NotFound(format!(
                "subject {subject_id} does not exist"
            )));
        }
    }

    let before = current_correction(tx, span_id)?.map_or(Value::Null, |b| b.to_json());
    let after =
        if c.is_empty() {
            tx.execute("DELETE FROM span_corrections WHERE span_id = ?1", [span_id])?;
            Value::Null
        } else {
            tx.execute(
            "INSERT INTO span_corrections (span_id, corrected_start_utc_ms, corrected_end_utc_ms,
                                           corrected_subject_id, excluded, note, updated_utc_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (span_id) DO UPDATE SET
                 corrected_start_utc_ms = excluded.corrected_start_utc_ms,
                 corrected_end_utc_ms = excluded.corrected_end_utc_ms,
                 corrected_subject_id = excluded.corrected_subject_id,
                 excluded = excluded.excluded,
                 note = excluded.note,
                 updated_utc_ms = excluded.updated_utc_ms",
            params![span_id, c.start_utc_ms, c.end_utc_ms, c.subject_id, c.excluded, c.note, now],
        )?;
            c.to_json()
        };
    if before != after {
        tx.execute(
            "INSERT INTO correction_history (span_id, changed_utc_ms, before_json, after_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![span_id, now, before.to_string(), after.to_string()],
        )?;
    }
    Ok(())
}

fn current_correction(conn: &Connection, span_id: i64) -> Result<Option<SpanCorrection>> {
    Ok(conn
        .query_row(
            "SELECT corrected_start_utc_ms, corrected_end_utc_ms, corrected_subject_id, excluded, note
             FROM span_corrections WHERE span_id = ?1",
            [span_id],
            |r| {
                Ok(SpanCorrection {
                    start_utc_ms: r.get(0)?,
                    end_utc_ms: r.get(1)?,
                    subject_id: r.get(2)?,
                    excluded: r.get(3)?,
                    note: r.get(4)?,
                })
            },
        )
        .optional()?)
}

/// Exclude a subject (all its spans) from totals, or include it again.
/// Excluding also deletes the song covers it hides; both happen in one
/// savepoint (all or nothing, also inside a caller's transaction).
pub fn set_subject_excluded(
    conn: &Connection,
    subject_id: i64,
    excluded: bool,
    now: UtcMillis,
) -> Result<()> {
    // Outermost (no caller transaction): RELEASE commits, and a failed
    // commit must not leave the transaction open.
    let outermost = conn.is_autocommit();
    conn.execute_batch("SAVEPOINT set_subject_excluded")?;
    let undo = |conn: &Connection| {
        let _ =
            conn.execute_batch("ROLLBACK TO set_subject_excluded; RELEASE set_subject_excluded");
        if outermost && !conn.is_autocommit() {
            let _ = conn.execute_batch("ROLLBACK");
        }
    };
    match set_subject_excluded_inner(conn, subject_id, excluded, now) {
        Ok(()) => match conn.execute_batch("RELEASE set_subject_excluded") {
            Ok(()) => Ok(()),
            Err(e) => {
                undo(conn);
                Err(e.into())
            }
        },
        Err(e) => {
            undo(conn);
            Err(e)
        }
    }
}

fn set_subject_excluded_inner(
    conn: &Connection,
    subject_id: i64,
    excluded: bool,
    now: UtcMillis,
) -> Result<()> {
    let n = conn.execute(
        "UPDATE subjects SET excluded = ?1, updated_utc_ms = ?2 WHERE id = ?3",
        params![excluded, now, subject_id],
    )?;
    if n == 0 {
        return Err(Error::NotFound(format!(
            "subject {subject_id} does not exist"
        )));
    }
    if excluded {
        // Song covers of an excluded track, artist or application go too
        // (they are also never returned while excluded), also those of the
        // entries merged into it.
        crate::song_covers::forget_excluded(conn, subject_id)?;
        crate::song_covers::forget_hidden(conn)?;
    }
    Ok(())
}

/// Assign a subject to a category (or none).
pub fn set_subject_category(
    conn: &Connection,
    subject_id: i64,
    category_id: Option<i64>,
    now: UtcMillis,
) -> Result<()> {
    let n = conn.execute(
        "UPDATE subjects SET category_id = ?1, updated_utc_ms = ?2 WHERE id = ?3",
        params![category_id, now, subject_id],
    )?;
    if n == 0 {
        return Err(Error::NotFound(format!(
            "subject {subject_id} does not exist"
        )));
    }
    Ok(())
}

pub fn rename_category(conn: &Connection, category_id: i64, name: &str) -> Result<()> {
    check_name("category name", name, 64)?;
    let n = conn.execute(
        "UPDATE categories SET name = ?1 WHERE id = ?2",
        params![name, category_id],
    )?;
    if n == 0 {
        return Err(Error::NotFound(format!(
            "category {category_id} does not exist"
        )));
    }
    Ok(())
}

/// Delete a category (built-in ones too). Subjects in it become
/// uncategorised; child categories become top-level.
pub fn delete_category(conn: &Connection, category_id: i64) -> Result<()> {
    let n = conn.execute("DELETE FROM categories WHERE id = ?1", [category_id])?;
    if n == 0 {
        return Err(Error::NotFound(format!(
            "category {category_id} does not exist"
        )));
    }
    Ok(())
}

/// Find or create a tag by name (case-insensitive). Returns its id.
pub fn ensure_tag(conn: &Connection, name: &str, now: UtcMillis) -> Result<i64> {
    check_name("tag name", name, 64)?;
    conn.execute(
        "INSERT INTO tags (name, created_utc_ms) VALUES (?1, ?2) ON CONFLICT (name) DO NOTHING",
        params![name, now],
    )?;
    Ok(conn.query_row("SELECT id FROM tags WHERE name = ?1", [name], |r| r.get(0))?)
}

pub fn tag_span(conn: &Connection, span_id: i64, tag_id: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO span_tags (span_id, tag_id) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![span_id, tag_id],
    )?;
    Ok(())
}

pub fn tag_subject(conn: &Connection, subject_id: i64, tag_id: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO subject_tags (subject_id, tag_id) VALUES (?1, ?2) ON CONFLICT DO NOTHING",
        params![subject_id, tag_id],
    )?;
    Ok(())
}

pub(crate) fn check_name(what: &'static str, s: &str, max: usize) -> Result<()> {
    let s_trim = s.trim();
    if s_trim.is_empty() || s.chars().count() > max || s.chars().any(char::is_control) {
        return Err(ValidationError::new(
            what,
            format!("must be 1-{max} characters without control characters"),
        )
        .into());
    }
    Ok(())
}
