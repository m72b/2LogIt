//! The user's own changes to the history (Features 4 and 11): corrected
//! times, hidden entries, names, categories and manual activities. Observed
//! data is never overwritten: corrections are stored beside it and logged.
//! Every edit is one transaction on the writer's connection.

use rusqlite::{Connection, OptionalExtension, params};
use twologit_core::activity::looks_like_url_or_path;
use twologit_core::query::{HistoryEdit, HistoryResult};
use twologit_core::{
    ActivityKind, Confidence, DeviceHint, EndReason, ImportedSpan, SourceId, SpanKey, SpanStart,
    SubjectKind, SubjectRef, TrackingMethod, TzOffsetMin, UtcMillis, ValidationError,
};

use crate::error::{Error, Result};
use crate::{edits, merges, queries, spans};

/// Longest manual entry: a day (longer ones are almost always typing errors).
const MAX_ENTRY_MS: i64 = 24 * 60 * 60 * 1000;
/// Clock differences between the page and the engine.
const FUTURE_SLACK_MS: i64 = 60_000;

/// Apply one edit and return what it changed. `tz_at` gives the local UTC
/// offset at a time (historic DST rules).
pub fn apply(
    conn: &mut Connection,
    edit: &HistoryEdit,
    now: UtcMillis,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
) -> Result<HistoryResult> {
    let tx = conn.transaction()?;
    let result = apply_in(&tx, edit, now, tz_at)?;
    tx.commit()?;
    Ok(result)
}

fn apply_in(
    tx: &Connection,
    edit: &HistoryEdit,
    now: UtcMillis,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
) -> Result<HistoryResult> {
    match edit {
        HistoryEdit::SetTimes {
            span_id,
            start_ms,
            end_ms,
        } => {
            check_times(*start_ms, *end_ms, now)?;
            let original: Option<(UtcMillis, Option<UtcMillis>)> = tx
                .query_row(
                    "SELECT start_utc_ms, end_utc_ms FROM activity_spans WHERE id = ?1",
                    [span_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((start, end)) = original else {
                return Err(no_entry(*span_id));
            };
            let mut correction = edits::span_correction(tx, *span_id)?;
            correction.start_utc_ms = (*start_ms != start).then_some(*start_ms);
            correction.end_utc_ms = (Some(*end_ms) != end).then_some(*end_ms);
            edits::set_span_correction_on(tx, *span_id, &correction, now)?;
            span(tx, *span_id)
        }
        HistoryEdit::RestoreTimes { span_id } => {
            let mut correction = edits::span_correction(tx, *span_id)?;
            correction.start_utc_ms = None;
            correction.end_utc_ms = None;
            edits::set_span_correction_on(tx, *span_id, &correction, now)?;
            span(tx, *span_id)
        }
        HistoryEdit::SetHidden { span_id, hidden } => {
            edits::set_span_excluded_on(tx, *span_id, *hidden, None, None, now)?;
            // From now on this is the user's decision: a later sync must not
            // show the entry again.
            tx.execute(
                "UPDATE import_hidden SET excluded_by_import = 0 WHERE span_id = ?1",
                [span_id],
            )?;
            span(tx, *span_id)
        }
        HistoryEdit::Rename { subject_id, name } => {
            let name = name.as_deref().map(str::trim).filter(|n| !n.is_empty());
            if let Some(name) = name {
                check_text("name", name, 200)?;
            }
            let changed = tx.execute(
                "UPDATE subjects SET user_name = ?1, updated_utc_ms = ?2 WHERE id = ?3",
                params![name, now, subject_id],
            )?;
            if changed == 0 {
                return Err(Error::NotFound(format!("item {subject_id} does not exist")));
            }
            subject(tx, *subject_id)
        }
        HistoryEdit::SetCategory {
            subject_id,
            category_id,
        } => {
            if let Some(id) = category_id {
                category_is_builtin(tx, *id)?;
            }
            edits::set_subject_category(tx, *subject_id, *category_id, now)?;
            subject(tx, *subject_id)
        }
        HistoryEdit::SaveCategory { category_id, name } => {
            let name = name.trim();
            check_text("category name", name, 64)?;
            let taken = queries::list_categories(tx)?.iter().any(|c| {
                Some(c.id) != *category_id && c.name.to_lowercase() == name.to_lowercase()
            });
            if taken {
                return Err(Error::Conflict(format!(
                    "a category named \"{name}\" already exists"
                )));
            }
            match category_id {
                Some(id) => edits::rename_category(tx, *id, name)?,
                None => {
                    tx.execute("INSERT INTO categories (name) VALUES (?1)", [name])?;
                }
            }
            categories(tx)
        }
        HistoryEdit::DeleteCategory { category_id } => {
            if category_is_builtin(tx, *category_id)? {
                return Err(Error::Conflict(
                    "built-in categories can be renamed, not deleted".into(),
                ));
            }
            edits::delete_category(tx, *category_id)?;
            categories(tx)
        }
        HistoryEdit::AddEntry {
            name,
            start_ms,
            end_ms,
        } => {
            check_times(*start_ms, *end_ms, now)?;
            if end_ms - start_ms > MAX_ENTRY_MS {
                return Err(ValidationError::new("entry", "is longer than 24 hours").into());
            }
            let subject = custom_subject(name)?;
            let subject_id = spans::resolve_subject(tx, &subject, now)?;
            let entry = ImportedSpan {
                source: SourceId::manual(),
                external_id: format!("manual.{}", uuid::Uuid::new_v4()),
                subject,
                kind: ActivityKind::Custom,
                start_ms: *start_ms,
                end_ms: *end_ms,
                start_tz_offset_min: tz_at(*start_ms),
                end_tz_offset_min: tz_at(*end_ms),
                tracking: TrackingMethod::Manual,
                confidence: Confidence::Exact,
                device: DeviceHint::Local,
                metadata: None,
            };
            spans::insert_imported_span(tx, &entry, subject_id, &local_device(tx)?, now)?;
            span(tx, tx.last_insert_rowid())
        }
        HistoryEdit::StartTimer { name } => {
            let subject = custom_subject(name)?;
            let subject_id = spans::resolve_subject(tx, &subject, now)?;
            let start = SpanStart {
                tracking: TrackingMethod::Manual,
                ..SpanStart::observed(
                    SpanKey::new(SourceId::manual(), 0),
                    subject,
                    ActivityKind::Custom,
                    now,
                    tz_at(now),
                )
            };
            let device = local_device(tx)?;
            let id = spans::insert_open_span(tx, &start, subject_id, &device, None, now).map_err(
                |e| match e {
                    Error::Conflict(_) => {
                        Error::Conflict("a timer for this activity is already running".into())
                    }
                    e => e,
                },
            )?;
            span(tx, id)
        }
        HistoryEdit::StopTimer { span_id } => {
            let is_timer = tx
                .query_row(
                    "SELECT 1 FROM activity_spans WHERE id = ?1 AND source_id = 'manual'",
                    [span_id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !is_timer {
                return Err(no_entry(*span_id));
            }
            // Already stopped (sleep, restart, second click): nothing to do.
            spans::close_span(tx, *span_id, now, tz_at(now), EndReason::Stopped, now)?;
            span(tx, *span_id)
        }
        HistoryEdit::Merge {
            subject_id,
            into_subject_id,
        } => {
            merges::merge(tx, *subject_id, *into_subject_id, now)?;
            subject(tx, *into_subject_id)
        }
        HistoryEdit::Separate { subject_id } => {
            merges::separate(tx, *subject_id)?;
            subject(tx, *subject_id)
        }
    }
}

/// Names never hold addresses or paths, also when typed (or pasted) here.
fn check_text(what: &'static str, text: &str, max: usize) -> Result<()> {
    edits::check_name(what, text, max)?;
    if looks_like_url_or_path(text) {
        return Err(ValidationError::new(what, "must not be a web address or a file path").into());
    }
    Ok(())
}

fn check_times(start: UtcMillis, end: UtcMillis, now: UtcMillis) -> Result<()> {
    if start < 0 || end <= start {
        return Err(ValidationError::new("times", "the end must be after the start").into());
    }
    if end > now + FUTURE_SLACK_MS {
        return Err(ValidationError::new("times", "the end is in the future").into());
    }
    Ok(())
}

/// A user-defined activity: the same name (in any case) is the same activity.
fn custom_subject(name: &str) -> Result<SubjectRef> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    edits::check_name("activity name", &name, 100)?;
    let subject = SubjectRef::new(SubjectKind::Custom, name.to_lowercase(), name);
    subject.validate()?;
    Ok(subject)
}

fn local_device(tx: &Connection) -> Result<String> {
    Ok(
        tx.query_row("SELECT id FROM devices WHERE is_local = 1", [], |r| {
            r.get(0)
        })?,
    )
}

fn category_is_builtin(tx: &Connection, id: i64) -> Result<bool> {
    tx.query_row("SELECT builtin FROM categories WHERE id = ?1", [id], |r| {
        r.get(0)
    })
    .optional()?
    .ok_or_else(|| Error::NotFound(format!("category {id} does not exist")))
}

fn no_entry(id: i64) -> Error {
    Error::NotFound(format!("entry {id} does not exist"))
}

fn span(tx: &Connection, id: i64) -> Result<HistoryResult> {
    let detail = queries::get_span(tx, id)?.ok_or_else(|| no_entry(id))?;
    Ok(HistoryResult::Span(Box::new(detail)))
}

fn subject(tx: &Connection, id: i64) -> Result<HistoryResult> {
    queries::get_subject(tx, id)?
        .map(|s| HistoryResult::Subject(Box::new(s)))
        .ok_or_else(|| Error::NotFound(format!("item {id} does not exist")))
}

fn categories(tx: &Connection) -> Result<HistoryResult> {
    Ok(HistoryResult::Categories(queries::list_categories(tx)?))
}
