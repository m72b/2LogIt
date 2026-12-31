//! Mirror imports: keep the spans of one import source equal to an external
//! data set (GameLobbies' play sessions, later Feature 8 services) without
//! ever modifying an observed row.
//!
//! * New external items become `imported_*` spans (idempotent per
//!   `(source, external_id)`).
//! * Spans whose external id is no longer in the data set (deleted there, or
//!   edited: the external id includes the times, so an edit is a new id) are
//!   hidden: recorded in `import_hidden` and excluded through the span's
//!   correction (the original stays in the database).
//! * A hidden span whose item comes back is shown again.
//!
//! The mirror's own state lives only in `import_hidden`, never in the
//! correction itself: hiding sets just the `excluded` flag of the correction
//! (keeping the user's note, subject and times), and showing again clears
//! the flag only if the import was the one that set it. A span the user had
//! already excluded stays excluded.
//!
//! The caller decides whether a plan is safe to apply (mass-deletion guard)
//! and runs plan and apply inside one transaction.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rusqlite::{Connection, OptionalExtension, params};
use twologit_core::{
    ActivityKind, Confidence, DeviceHint, ImportedSpan, ProviderMetadata, SourceId, SubjectRef,
    TrackingMethod, TzOffsetMin, UtcMillis,
};

use crate::edits;
use crate::error::Result;
use crate::spans;

/// One item of the external data set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorItem {
    pub external_id: String,
    /// Shared between the plays of one item (large histories repeat a few
    /// thousand items tens of thousands of times).
    pub subject: Arc<SubjectRef>,
    pub kind: ActivityKind,
    pub start_ms: UtcMillis,
    pub end_ms: UtcMillis,
    pub start_tz_offset_min: TzOffsetMin,
    pub end_tz_offset_min: TzOffsetMin,
    pub tracking: TrackingMethod,
    pub confidence: Confidence,
    /// Allow-listed span metadata (validated again on insert).
    pub metadata: Option<Arc<ProviderMetadata>>,
}

/// What a sync would change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MirrorPlan {
    /// Indexes into the items that are new.
    pub insert: Vec<usize>,
    /// Span ids to hide (gone from the data set).
    pub hide: Vec<i64>,
    /// Span ids hidden earlier whose item is back.
    pub unhide: Vec<i64>,
    /// Spans of the source not hidden by the mirror.
    pub visible_before: u64,
    /// Spans of the source hidden by the mirror.
    pub hidden_before: u64,
}

impl MirrorPlan {
    pub fn is_empty(&self) -> bool {
        self.insert.is_empty() && self.hide.is_empty() && self.unhide.is_empty()
    }
}

/// Counts after applying a plan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MirrorCounts {
    pub inserted: u64,
    pub duplicates: u64,
    pub hidden: u64,
    pub unhidden: u64,
}

/// Existing spans of `source`: external id -> (span id, hidden by the
/// mirror, start).
fn existing(conn: &Connection, source: &SourceId) -> Result<HashMap<String, (i64, bool, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT s.id, s.external_id, h.span_id IS NOT NULL, s.start_utc_ms
         FROM activity_spans AS s LEFT JOIN import_hidden AS h ON h.span_id = s.id
         WHERE s.source_id = ?1 AND s.external_id IS NOT NULL",
    )?;
    let rows = stmt.query_map([source.as_str()], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, bool>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, ext, hidden, start) = row?;
        out.insert(ext, (id, hidden, start));
    }
    Ok(out)
}

/// Compare the stored spans of `source` with `items`.
pub fn plan_mirror(
    conn: &Connection,
    source: &SourceId,
    items: &[MirrorItem],
) -> Result<MirrorPlan> {
    plan_mirror_since(conn, source, items, None)
}

/// [`plan_mirror`] for data sets that drop their oldest entries on their own
/// (a media server pruning old play history): with `hide_from` set, only
/// stored spans starting at or after it can be hidden; older ones are kept as
/// they are (the server no longer covers that time, it did not delete them).
pub fn plan_mirror_since(
    conn: &Connection,
    source: &SourceId,
    items: &[MirrorItem],
    hide_from: Option<UtcMillis>,
) -> Result<MirrorPlan> {
    let existing = existing(conn, source)?;
    let mut plan = MirrorPlan::default();
    for (_, hidden, _) in existing.values() {
        if *hidden {
            plan.hidden_before += 1;
        } else {
            plan.visible_before += 1;
        }
    }
    let mut seen = HashSet::new();
    for (i, item) in items.iter().enumerate() {
        if !seen.insert(item.external_id.as_str()) {
            continue;
        }
        match existing.get(&item.external_id) {
            None => plan.insert.push(i),
            Some((id, true, _)) => plan.unhide.push(*id),
            Some((_, false, _)) => {}
        }
    }
    let mut hide: Vec<i64> = existing
        .iter()
        .filter(|(ext, (_, hidden, start))| {
            !hidden && !seen.contains(ext.as_str()) && hide_from.is_none_or(|from| *start >= from)
        })
        .map(|(_, (id, _, _))| *id)
        .collect();
    hide.sort_unstable();
    plan.hide = hide;
    plan.unhide.sort_unstable();
    Ok(plan)
}

/// Apply `plan` (from [`plan_mirror`] on the same items, in the same
/// transaction). Runs inside the caller's transaction.
pub fn apply_mirror(
    tx: &Connection,
    source: &SourceId,
    local_device_id: &str,
    items: &[MirrorItem],
    plan: &MirrorPlan,
    now: UtcMillis,
) -> Result<MirrorCounts> {
    let mut counts = MirrorCounts::default();
    for &i in &plan.insert {
        let item = &items[i];
        let subject_id = spans::resolve_subject(tx, &item.subject, now)?;
        let span = ImportedSpan {
            source: source.clone(),
            external_id: item.external_id.clone(),
            subject: (*item.subject).clone(),
            kind: item.kind,
            start_ms: item.start_ms,
            end_ms: item.end_ms,
            start_tz_offset_min: item.start_tz_offset_min,
            end_tz_offset_min: item.end_tz_offset_min,
            tracking: item.tracking,
            confidence: item.confidence,
            device: DeviceHint::Local,
            metadata: item.metadata.as_deref().cloned(),
        };
        if spans::insert_imported_span(tx, &span, subject_id, local_device_id, now)? {
            counts.inserted += 1;
        } else {
            counts.duplicates += 1;
        }
    }
    for &id in &plan.hide {
        let already_excluded = edits::span_correction(tx, id)?.excluded;
        if !already_excluded {
            edits::set_span_excluded_on(tx, id, true, None, None, now)?;
        }
        tx.execute(
            "INSERT INTO import_hidden (span_id, source_id, excluded_by_import, hidden_utc_ms)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (span_id) DO NOTHING",
            params![id, source.as_str(), !already_excluded, now],
        )?;
        counts.hidden += 1;
    }
    for &id in &plan.unhide {
        let by_import: Option<bool> = tx
            .query_row(
                "DELETE FROM import_hidden WHERE span_id = ?1 RETURNING excluded_by_import",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        if by_import == Some(true) {
            edits::set_span_excluded_on(tx, id, false, None, None, now)?;
        }
        counts.unhidden += 1;
    }
    Ok(counts)
}

/// (shown spans, spans hidden by the mirror, subjects with shown spans) of
/// `source`.
pub fn mirror_counts(conn: &Connection, source: &SourceId) -> Result<(u64, u64, u64)> {
    let (shown, hidden, subjects): (i64, i64, i64) = conn.query_row(
        "SELECT coalesce(sum(h.span_id IS NULL), 0),
                coalesce(sum(h.span_id IS NOT NULL), 0),
                count(DISTINCT CASE WHEN h.span_id IS NULL THEN s.subject_id END)
         FROM activity_spans AS s LEFT JOIN import_hidden AS h ON h.span_id = s.id
         WHERE s.source_id = ?1 AND s.external_id IS NOT NULL",
        [source.as_str()],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    Ok((shown as u64, hidden as u64, subjects as u64))
}
