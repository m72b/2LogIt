//! Write-side operations on the activity tables. They run on the single
//! writer's connection (usually inside its transaction); nothing here opens
//! or commits a transaction.

use rusqlite::{Connection, OptionalExtension, params};
use twologit_core::activity::{MAX_EXTERNAL_ID, check_tz, looks_like_url_or_path};
use twologit_core::{
    DeviceHint, EndReason, ImportedSpan, SourceId, SourceKind, SpanStart, SpanStatus, SubjectRef,
    TrackingMethod, TzOffsetMin, UtcMillis, ValidationError,
};

use crate::error::{Error, Result};

/// Make `device_id` the local device, inserting it if missing (first run or
/// v1 -> v2 upgrade). If `app_meta.device_id` was changed (restored backup,
/// manual edit), the previous local device is demoted to a remote one, so
/// its spans keep their device and opening never fails on it.
pub fn ensure_local_device(conn: &Connection, device_id: &str, name: &str) -> Result<()> {
    let now = crate::clock::system_now_ms();
    let demoted = conn.execute(
        "UPDATE devices SET is_local = 0 WHERE is_local = 1 AND id <> ?1",
        [device_id],
    )?;
    if demoted > 0 {
        tracing::warn!("the device id changed; the previous local device is now listed as remote");
    }
    conn.execute(
        "INSERT INTO devices (id, name, kind, is_local, first_seen_utc_ms)
         VALUES (?1, ?2, 'pc', 1, ?3)
         ON CONFLICT (id) DO UPDATE SET is_local = 1 WHERE is_local = 0",
        params![device_id, name, now],
    )?;
    Ok(())
}

/// Create or update a source row.
pub fn ensure_source(
    conn: &Connection,
    id: &SourceId,
    kind: SourceKind,
    display_name: &str,
) -> Result<()> {
    check_label("source display name", display_name, 128)?;
    conn.execute(
        "INSERT INTO sources (id, kind, display_name) VALUES (?1, ?2, ?3)
         ON CONFLICT (id) DO UPDATE SET kind = excluded.kind, display_name = excluded.display_name
         WHERE kind IS NOT excluded.kind OR display_name IS NOT excluded.display_name",
        params![id.as_str(), kind.as_str(), display_name],
    )?;
    Ok(())
}

fn require_source(conn: &Connection, id: &SourceId) -> Result<()> {
    let exists = conn
        .query_row("SELECT 1 FROM sources WHERE id = ?1", [id.as_str()], |_| {
            Ok(())
        })
        .optional()?
        .is_some();
    if exists {
        Ok(())
    } else {
        Err(Error::NotFound(format!(
            "source '{id}' is not registered (send RegisterSource first)"
        )))
    }
}

/// Resolve a device hint to a device id, creating a remote device on first
/// sight.
pub fn resolve_device(
    conn: &Connection,
    local_device_id: &str,
    hint: &DeviceHint,
    now: UtcMillis,
) -> Result<String> {
    match hint {
        DeviceHint::Local => Ok(local_device_id.to_owned()),
        DeviceHint::Other { id, name, kind } => {
            let id = uuid::Uuid::parse_str(id)
                .map_err(|_| ValidationError::new("device id", "must be a UUID"))?
                .hyphenated()
                .to_string();
            check_label("device name", name, 128)?;
            conn.execute(
                "INSERT INTO devices (id, name, kind, is_local, first_seen_utc_ms)
                 VALUES (?1, ?2, ?3, 0, ?4)
                 ON CONFLICT (id) DO NOTHING",
                params![id, name, kind.as_str(), now],
            )?;
            Ok(id)
        }
    }
}

/// Find or create the subject (and its parent chain). Updates the detected
/// name if the provider now reports a different one, and links a parent
/// that was not linked before. Returns the subject id.
pub fn resolve_subject(conn: &Connection, subject: &SubjectRef, now: UtcMillis) -> Result<i64> {
    subject.validate()?;
    resolve_validated(conn, subject, now)
}

fn resolve_validated(conn: &Connection, subject: &SubjectRef, now: UtcMillis) -> Result<i64> {
    let parent_id = match &subject.parent {
        Some(parent) => Some(resolve_validated(conn, parent, now)?),
        None => None,
    };
    // An empty detected name falls back to the key.
    let name = if subject.detected_name.is_empty() {
        subject.canonical_key.as_str()
    } else {
        subject.detected_name.as_str()
    };
    let existing: Option<(i64, String, Option<i64>)> = conn
        .query_row(
            "SELECT id, detected_name, parent_subject_id FROM subjects
             WHERE kind = ?1 AND canonical_key = ?2",
            params![subject.kind.as_str(), subject.canonical_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((id, old_name, old_parent)) = existing {
        let mut link_parent = old_parent.is_none() && parent_id.is_some();
        if let (true, Some(parent)) = (link_parent, parent_id) {
            if parent == id || is_ancestor(conn, id, parent)? {
                tracing::warn!(
                    kind = %subject.kind,
                    "not linking a parent subject: it would create a cycle"
                );
                link_parent = false;
            }
        }
        if old_name != name || link_parent {
            conn.execute(
                "UPDATE subjects
                 SET detected_name = ?1,
                     parent_subject_id = coalesce(parent_subject_id, ?2),
                     updated_utc_ms = ?3
                 WHERE id = ?4",
                params![name, if link_parent { parent_id } else { None }, now, id],
            )?;
        }
        return Ok(id);
    }
    let category_id: Option<i64> = match &subject.category_hint {
        Some(key) => conn
            .query_row("SELECT id FROM categories WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?,
        None => None,
    };
    // A game the engine's own detection names (`exe:<exe>`) only counts once
    // a game link says so (an answered candidate or a manual mark, which
    // include it explicitly). Created excluded, so its time can never count
    // by accident, e.g. if storing its candidate row failed.
    let excluded = subject.kind == twologit_core::SubjectKind::Game
        && subject
            .canonical_key
            .starts_with(crate::games::ENGINE_GAME_PREFIX);
    let id = conn.query_row(
        "INSERT INTO subjects (uuid, kind, canonical_key, detected_name, category_id,
                               parent_subject_id, excluded, created_utc_ms, updated_utc_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
         RETURNING id",
        params![
            uuid::Uuid::new_v4().to_string(),
            subject.kind.as_str(),
            subject.canonical_key,
            name,
            category_id,
            parent_id,
            excluded,
            now
        ],
        |r| r.get(0),
    )?;
    Ok(id)
}

/// Whether `ancestor` is `subject` itself or one of its parents (bounded walk).
fn is_ancestor(conn: &Connection, ancestor: i64, subject: i64) -> Result<bool> {
    let found: i64 = conn.query_row(
        "WITH RECURSIVE chain(id, depth) AS (
             SELECT ?2, 0
             UNION ALL
             SELECT s.parent_subject_id, chain.depth + 1
             FROM subjects AS s JOIN chain ON s.id = chain.id
             WHERE s.parent_subject_id IS NOT NULL AND chain.depth < 64
         )
         SELECT count(*) FROM chain WHERE id = ?1",
        params![ancestor, subject],
        |r| r.get(0),
    )?;
    Ok(found > 0)
}

/// Insert a new open span. `subject_id` and `parent_span_id` are already
/// resolved. Fails with [`Error::Conflict`] if the same subject already has
/// an open span of this kind from this source on this device.
pub fn insert_open_span(
    conn: &Connection,
    start: &SpanStart,
    subject_id: i64,
    device_id: &str,
    parent_span_id: Option<i64>,
    now: UtcMillis,
) -> Result<i64> {
    require_source(conn, &start.key.source)?;
    check_tz(start.tz_offset_min)?;
    check_time("start", start.at_ms)?;
    let metadata = start
        .metadata
        .as_ref()
        .filter(|m| !m.is_empty())
        .map(|m| m.to_json_string());
    let result = conn.query_row(
        "INSERT INTO activity_spans (
             uuid, subject_id, kind, device_id, source_id, start_utc_ms, last_seen_utc_ms,
             start_tz_offset_min, tracking_method, confidence, status, parent_span_id,
             provider_metadata, created_utc_ms, updated_utc_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, 'open', ?10, ?11, ?12, ?12)
         RETURNING id",
        params![
            uuid::Uuid::new_v4().to_string(),
            subject_id,
            start.kind.as_str(),
            device_id,
            start.key.source.as_str(),
            start.at_ms,
            start.tz_offset_min,
            start.tracking.as_str(),
            start.confidence.as_str(),
            parent_span_id,
            metadata,
            now
        ],
        |r| r.get(0),
    );
    match result {
        Ok(id) => Ok(id),
        Err(e) if is_unique_violation(&e) => Err(Error::Conflict(format!(
            "an open {} span for this subject from source '{}' already exists",
            start.kind, start.key.source
        ))),
        Err(e) => Err(e.into()),
    }
}

/// Insert a complete imported span. Returns `false` (and changes nothing)
/// if `(source, external_id)` was imported before.
pub fn insert_imported_span(
    conn: &Connection,
    span: &ImportedSpan,
    subject_id: i64,
    device_id: &str,
    now: UtcMillis,
) -> Result<bool> {
    require_source(conn, &span.source)?;
    if !matches!(
        span.tracking,
        TrackingMethod::ImportedExact | TrackingMethod::ImportedEstimated | TrackingMethod::Manual
    ) {
        return Err(ValidationError::new(
            "imported span",
            "tracking method must be imported_exact, imported_estimated or manual",
        )
        .into());
    }
    let id = &span.external_id;
    if id.is_empty()
        || id.chars().count() > MAX_EXTERNAL_ID
        || id.chars().any(char::is_control)
        || looks_like_url_or_path(id)
    {
        return Err(ValidationError::new(
            "external id",
            "must be 1-256 characters, no control characters, not a URL or path",
        )
        .into());
    }
    check_time("start", span.start_ms)?;
    if span.end_ms < span.start_ms {
        return Err(ValidationError::new("imported span", "ends before it starts").into());
    }
    check_tz(span.start_tz_offset_min)?;
    check_tz(span.end_tz_offset_min)?;
    let metadata = span
        .metadata
        .as_ref()
        .filter(|m| !m.is_empty())
        .map(|m| m.to_json_string());
    let inserted = conn.execute(
        "INSERT INTO activity_spans (
             uuid, subject_id, kind, device_id, source_id, start_utc_ms, end_utc_ms,
             last_seen_utc_ms, start_tz_offset_min, end_tz_offset_min, tracking_method,
             confidence, status, end_reason, external_id, provider_metadata,
             created_utc_ms, updated_utc_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?9, ?10, ?11, 'closed', 'imported', ?12,
                 ?13, ?14, ?14)
         ON CONFLICT (source_id, external_id) WHERE external_id IS NOT NULL DO NOTHING",
        params![
            uuid::Uuid::new_v4().to_string(),
            subject_id,
            span.kind.as_str(),
            device_id,
            span.source.as_str(),
            span.start_ms,
            span.end_ms,
            span.start_tz_offset_min,
            span.end_tz_offset_min,
            span.tracking.as_str(),
            span.confidence.as_str(),
            span.external_id,
            metadata,
            now
        ],
    )?;
    Ok(inserted > 0)
}

/// Record that an open span was still going on at `at_ms`.
pub fn touch_span(conn: &Connection, span_id: i64, at_ms: UtcMillis) -> Result<bool> {
    let n = conn.execute(
        "UPDATE activity_spans SET last_seen_utc_ms = max(last_seen_utc_ms, ?1)
         WHERE id = ?2 AND status = 'open'",
        params![at_ms, span_id],
    )?;
    Ok(n > 0)
}

/// Close one open span. The end is clamped to the start if the clock went
/// backwards. Returns whether a span was closed.
pub fn close_span(
    conn: &Connection,
    span_id: i64,
    at_ms: UtcMillis,
    tz: TzOffsetMin,
    reason: EndReason,
    now: UtcMillis,
) -> Result<bool> {
    check_tz(tz)?;
    let n = conn.execute(
        "UPDATE activity_spans
         SET end_utc_ms = max(?1, start_utc_ms),
             end_tz_offset_min = ?2,
             end_reason = ?3,
             status = 'closed',
             last_seen_utc_ms = max(last_seen_utc_ms, ?1),
             updated_utc_ms = ?4
         WHERE id = ?5 AND status = 'open'",
        params![at_ms, tz, reason.as_str(), now, span_id],
    )?;
    Ok(n > 0)
}

/// Close every open span on this device at `at_ms` (shutdown, sleep, ...).
/// Returns the number closed.
pub fn close_all_open(
    conn: &Connection,
    device_id: &str,
    at_ms: UtcMillis,
    tz: TzOffsetMin,
    reason: EndReason,
    now: UtcMillis,
) -> Result<usize> {
    check_tz(tz)?;
    Ok(conn.execute(
        "UPDATE activity_spans
         SET end_utc_ms = max(?1, start_utc_ms),
             end_tz_offset_min = ?2,
             end_reason = ?3,
             status = 'closed',
             last_seen_utc_ms = max(last_seen_utc_ms, ?1),
             updated_utc_ms = ?4
         WHERE status = 'open' AND device_id = ?5",
        params![at_ms, tz, reason.as_str(), now, device_id],
    )?)
}

/// Extend `last_seen` of every open span on this device to `now`.
pub fn checkpoint_open(conn: &Connection, device_id: &str, now: UtcMillis) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE activity_spans SET last_seen_utc_ms = max(last_seen_utc_ms, ?1)
         WHERE status = 'open' AND device_id = ?2",
        params![now, device_id],
    )?)
}

/// Crash recovery: every span still open was left behind by an engine that
/// did not shut down cleanly. Close it at its last checkpoint with status
/// `recovered` / end reason `crash_recovered`. The end offset is taken from
/// the start (the offset at the moment of the crash is unknown).
pub fn recover_open_spans(conn: &Connection, now: UtcMillis) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE activity_spans
         SET end_utc_ms = last_seen_utc_ms,
             end_tz_offset_min = start_tz_offset_min,
             end_reason = ?1,
             status = ?2,
             updated_utc_ms = ?3
         WHERE status = 'open'",
        params![
            EndReason::CrashRecovered.as_str(),
            SpanStatus::Recovered.as_str(),
            now
        ],
    )?)
}

fn check_time(what: &'static str, t: UtcMillis) -> Result<()> {
    if t < 0 {
        return Err(ValidationError::new(what, "is before 1970").into());
    }
    Ok(())
}

/// A short human-readable label: 1..=max characters, no control characters.
fn check_label(what: &'static str, s: &str, max: usize) -> Result<()> {
    if s.is_empty() || s.chars().count() > max || s.chars().any(char::is_control) {
        return Err(ValidationError::new(
            what,
            format!("must be 1-{max} characters without control characters"),
        )
        .into());
    }
    Ok(())
}

pub(crate) fn is_unique_violation(e: &rusqlite::Error) -> bool {
    matches!(
        e,
        rusqlite::Error::SqliteFailure(f, _)
            if f.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
    )
}
