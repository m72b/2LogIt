//! Read-only queries behind the IPC inspection API. They work on any
//! connection (the engine uses a separate read-only one) and never write.
//! Functions that run several statements (a count plus a page, totals plus
//! background runtime, a span plus its history) run them inside one
//! deferred read transaction, so all parts come from the same snapshot.

use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;
use twologit_core::query::{
    ActivityDailyQuery, ActivityDailyView, CategoryRecord, CorrectionHistoryRecord, DbInfo,
    DeviceRecord, MAX_HISTORY_ENTRIES, MAX_SEARCH_LEN, Page, ReportTotalRow, ReportTotals,
    SourceRecord, SpanCorrectionRecord, SpanDetail, SpanQuery, SpanRecord, SubjectQuery,
    SubjectRecord, TableCount, TagRecord, TotalMetric, TotalRow, Totals, TotalsGroupBy,
    TotalsQuery, check_limit,
};
use twologit_core::{ActivityKind, UtcMillis, ValidationError};

use crate::error::{Error, Result};
use crate::meta::KEY_DEVICE_ID;
use crate::migrations;

fn parse<T: FromStr>(column: &'static str, value: String) -> Result<T> {
    value
        .parse()
        .map_err(|_| Error::BadStoredValue { column, value })
}

fn parse_opt<T: FromStr>(column: &'static str, value: Option<String>) -> Result<Option<T>> {
    value.map(|v| parse(column, v)).transpose()
}

fn parse_json(column: &'static str, value: Option<String>) -> Result<Option<Value>> {
    value
        .map(|v| {
            serde_json::from_str(&v).map_err(|_| Error::BadStoredValue {
                column,
                value: v.chars().take(64).collect(),
            })
        })
        .transpose()
}

/// Run `f` inside one read transaction (one WAL snapshot), unless the
/// caller already has a transaction open.
pub(crate) fn snapshot<T>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    if !conn.is_autocommit() {
        return f(conn);
    }
    let tx = conn.unchecked_transaction()?;
    let result = f(&tx);
    // Nothing was written; ending the read transaction either way is fine.
    let ended = tx.rollback();
    let value = result?;
    ended?;
    Ok(value)
}

pub(crate) fn offset_param(offset: u64) -> Result<i64> {
    i64::try_from(offset).map_err(|_| ValidationError::new("offset", "too large").into())
}

// ---------------------------------------------------------------- database info

/// Schema version, file sizes and row counts. `db_path` is the main file.
pub fn db_info(conn: &Connection, db_path: &Path) -> Result<DbInfo> {
    snapshot(conn, |c| db_info_in(c, db_path))
}

fn db_info_in(conn: &Connection, db_path: &Path) -> Result<DbInfo> {
    let names: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut tables = Vec::with_capacity(names.len());
    for name in names {
        // Names come from sqlite_master, not from the client; quoted anyway.
        let sql = format!("SELECT count(*) FROM \"{}\"", name.replace('"', "\"\""));
        let rows: i64 = conn.query_row(&sql, [], |r| r.get(0))?;
        tables.push(TableCount {
            table: name,
            rows: rows as u64,
        });
    }
    let device_id: String = conn
        .query_row(
            "SELECT value FROM app_meta WHERE key = ?1",
            [KEY_DEVICE_ID],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default();
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let mut wal = db_path.as_os_str().to_owned();
    wal.push("-wal");
    Ok(DbInfo {
        schema_version: migrations::current_version(conn)?,
        device_id,
        db_file_bytes: size(db_path),
        wal_file_bytes: size(Path::new(&wal)),
        tables,
    })
}

// ---------------------------------------------------------------- reference data

pub fn list_devices(conn: &Connection) -> Result<Vec<DeviceRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, kind, is_local, first_seen_utc_ms FROM devices
         ORDER BY is_local DESC, name, id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get(0)?,
            r.get(1)?,
            r.get::<_, String>(2)?,
            r.get(3)?,
            r.get(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, name, kind, is_local, first_seen_utc_ms) = row?;
        out.push(DeviceRecord {
            id,
            name,
            kind: parse("devices.kind", kind)?,
            is_local,
            first_seen_utc_ms,
        });
    }
    Ok(out)
}

pub fn list_sources(conn: &Connection) -> Result<Vec<SourceRecord>> {
    let mut stmt = conn.prepare("SELECT id, kind, display_name FROM sources ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?)))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, kind, display_name) = row?;
        out.push(SourceRecord {
            id,
            kind: parse("sources.kind", kind)?,
            display_name,
        });
    }
    Ok(out)
}

pub fn list_categories(conn: &Connection) -> Result<Vec<CategoryRecord>> {
    let mut stmt =
        conn.prepare("SELECT id, key, name, parent_id, builtin FROM categories ORDER BY id")?;
    let rows = stmt.query_map([], |r| {
        Ok(CategoryRecord {
            id: r.get(0)?,
            key: r.get(1)?,
            name: r.get(2)?,
            parent_id: r.get(3)?,
            builtin: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// ---------------------------------------------------------------- subjects

const SUBJECT_COLUMNS: &str = "s.id, s.uuid, s.kind, s.canonical_key, s.detected_name, \
     s.user_name, s.category_id, s.parent_subject_id, s.excluded, s.user_metadata, \
     s.created_utc_ms, s.updated_utc_ms, \
     (SELECT m.into_subject_id FROM subject_merges AS m WHERE m.subject_id = s.id), \
     (SELECT count(*) FROM subject_merges AS m WHERE m.into_subject_id = s.id)";

type RawSubject = (
    i64,
    String,
    String,
    String,
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    bool,
    Option<String>,
    i64,
    i64,
    Option<i64>,
    i64,
);

fn raw_subject(r: &Row<'_>, at: usize) -> rusqlite::Result<RawSubject> {
    Ok((
        r.get(at)?,
        r.get(at + 1)?,
        r.get(at + 2)?,
        r.get(at + 3)?,
        r.get(at + 4)?,
        r.get(at + 5)?,
        r.get(at + 6)?,
        r.get(at + 7)?,
        r.get(at + 8)?,
        r.get(at + 9)?,
        r.get(at + 10)?,
        r.get(at + 11)?,
        r.get(at + 12)?,
        r.get(at + 13)?,
    ))
}

fn subject_record(raw: RawSubject) -> Result<SubjectRecord> {
    let (
        id,
        uuid,
        kind,
        canonical_key,
        detected_name,
        user_name,
        category_id,
        parent,
        excluded,
        meta,
        created,
        updated,
        merged_into,
        merged_count,
    ) = raw;
    Ok(SubjectRecord {
        id,
        uuid,
        kind: parse("subjects.kind", kind)?,
        display_name: user_name.clone().unwrap_or_else(|| detected_name.clone()),
        canonical_key,
        detected_name,
        user_name,
        category_id,
        parent_subject_id: parent,
        excluded,
        user_metadata: parse_json("subjects.user_metadata", meta)?,
        created_utc_ms: created,
        updated_utc_ms: updated,
        merged_into_subject_id: merged_into,
        merged_count: merged_count as u64,
    })
}

/// Escape `%`, `_` and `\` for `LIKE ... ESCAPE '\'`.
pub(crate) fn like_pattern(search: &str) -> String {
    let mut p = String::with_capacity(search.len() + 2);
    p.push('%');
    for c in search.chars() {
        if matches!(c, '%' | '_' | '\\') {
            p.push('\\');
        }
        p.push(c);
    }
    p.push('%');
    p
}

/// The `LIKE` pattern of a search text; `None` if there is nothing to find.
fn search_pattern(search: Option<&str>) -> Result<Option<String>> {
    match search.map(str::trim) {
        Some(s) if s.chars().count() > MAX_SEARCH_LEN => Err(ValidationError::new(
            "search",
            format!("longer than {MAX_SEARCH_LEN} characters"),
        )
        .into()),
        Some("") | None => Ok(None),
        Some(s) => Ok(Some(like_pattern(s))),
    }
}

pub fn list_subjects(conn: &Connection, q: &SubjectQuery) -> Result<Page<SubjectRecord>> {
    snapshot(conn, |c| list_subjects_in(c, q))
}

fn list_subjects_in(conn: &Connection, q: &SubjectQuery) -> Result<Page<SubjectRecord>> {
    check_limit(q.limit)?;
    let search = search_pattern(q.search.as_deref())?;
    let kind = q.kind.map(|k| k.as_str());
    // Merged entries count under their target: listed only when asked for
    // by target (then excluded ones too, so every merge can be undone).
    let filter = "(?1 IS NULL OR s.kind = ?1)
         AND (?2 OR ?4 IS NOT NULL OR s.excluded = 0)
         AND (?3 IS NULL OR s.detected_name LIKE ?3 ESCAPE '\\'
              OR s.user_name LIKE ?3 ESCAPE '\\' OR s.canonical_key LIKE ?3 ESCAPE '\\')
         AND CASE WHEN ?4 IS NULL
                  THEN NOT EXISTS (SELECT 1 FROM subject_merges AS mf WHERE mf.subject_id = s.id)
                  ELSE s.id IN (SELECT mf.subject_id FROM subject_merges AS mf
                                WHERE mf.into_subject_id = ?4) END";
    let offset = offset_param(q.offset)?;
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) FROM subjects AS s WHERE {filter}"),
        params![kind, q.include_excluded, search, q.merged_into],
        |r| r.get(0),
    )?;
    let sql = format!(
        "SELECT {SUBJECT_COLUMNS} FROM subjects AS s WHERE {filter}
         ORDER BY lower(coalesce(s.user_name, s.detected_name)), s.id
         LIMIT ?5 OFFSET ?6"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![
            kind,
            q.include_excluded,
            search,
            q.merged_into,
            q.limit,
            offset
        ],
        |r| raw_subject(r, 0),
    )?;
    let mut items = Vec::new();
    for row in rows {
        items.push(subject_record(row?)?);
    }
    Ok(Page {
        items,
        total: total as u64,
        limit: q.limit,
        offset: q.offset,
    })
}

pub fn get_subject(conn: &Connection, id: i64) -> Result<Option<SubjectRecord>> {
    let raw = conn
        .query_row(
            &format!("SELECT {SUBJECT_COLUMNS} FROM subjects AS s WHERE s.id = ?1"),
            [id],
            |r| raw_subject(r, 0),
        )
        .optional()?;
    raw.map(subject_record).transpose()
}

/// What the application tracker needs to know about one application
/// subject when it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppSubjectState {
    pub canonical_key: String,
    pub excluded: bool,
    /// Latest end of an `app_running` span of this subject on the local
    /// device (new spans must not start before it, or totals would count
    /// the overlap twice).
    pub last_running_end_utc_ms: Option<UtcMillis>,
}

/// Every `application` subject with its exclusion flag (also set while the
/// application it is merged into is excluded) and the end of its latest
/// local `app_running` span.
pub fn application_subjects(conn: &Connection) -> Result<Vec<AppSubjectState>> {
    let mut stmt = conn.prepare(
        "SELECT s.canonical_key, e.excluded,
                (SELECT max(a.end_utc_ms) FROM activity_spans AS a
                 WHERE a.subject_id = s.id AND a.kind = 'app_running'
                   AND a.device_id = (SELECT id FROM devices WHERE is_local = 1))
         FROM subjects AS s JOIN subject_effective AS e ON e.id = s.id
         WHERE s.kind = 'application'",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(AppSubjectState {
            canonical_key: r.get(0)?,
            excluded: r.get(1)?,
            last_running_end_utc_ms: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Websites the user excluded, also through the website they are merged
/// into (they are not recorded).
pub fn excluded_websites(conn: &Connection) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT s.canonical_key FROM subjects AS s JOIN subject_effective AS e ON e.id = s.id
         WHERE s.kind = 'website' AND e.excluded = 1",
    )?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// ---------------------------------------------------------------- spans

const SPAN_COLUMNS: &str = "e.id, e.uuid, e.kind, e.device_id, e.source_id, \
     e.original_subject_id, e.original_start_utc_ms, e.original_end_utc_ms, \
     e.start_tz_offset_min, e.end_tz_offset_min, e.last_seen_utc_ms, \
     e.subject_id, coalesce(subj.user_name, subj.detected_name), subj.kind, \
     e.start_utc_ms, e.end_utc_ms, e.tracking_method, e.confidence, e.status, e.end_reason, \
     e.external_id, e.parent_span_id, e.corrected, e.span_excluded, e.subject_excluded, \
     e.excluded, e.created_utc_ms, e.updated_utc_ms, \
     CASE WHEN subj.kind = 'music_track' AND p.kind = 'artist' THEN coalesce(p.user_name, p.detected_name) END, \
     json_extract(a.provider_metadata, '$.album'), coalesce(p0.excluded OR p.excluded, 0), \
     json_extract(a.provider_metadata, '$.album_artist'), \
     CASE WHEN p.kind = 'tv_show' THEN coalesce(p.user_name, p.detected_name) END, \
     CASE WHEN p.kind = 'tv_show' THEN p.id END, \
     CASE WHEN subj.kind = 'tv_episode' THEN json_extract(a.provider_metadata, '$.media_length_ms') END, \
     CASE WHEN subj.kind = 'tv_episode' THEN \
       max(1, coalesce(json_extract(a.provider_metadata, '$.episode_end_number') \
         - json_extract(a.provider_metadata, '$.episode_number') + 1, 1)) END";

const SPAN_FROM: &str =
    "FROM activity_effective AS e JOIN subjects AS subj ON subj.id = e.subject_id";

/// The group of a media item: `p0` its own show / artist / album / podcast,
/// `p` the one that counts (where `p0` is merged into, else `p0`). Both have
/// the same kind (groups only merge with their own kind).
pub(crate) const MEDIA_PARENT_JOIN: &str =
    "LEFT JOIN subjects AS p0 ON p0.id = subj.parent_subject_id
    AND subj.kind IN ('tv_episode', 'music_track', 'podcast_episode')
    AND p0.kind IN ('tv_show', 'artist', 'music_album', 'podcast')
    LEFT JOIN subject_merges AS pm ON pm.subject_id = p0.id
    LEFT JOIN subjects AS p ON p.id = coalesce(pm.into_subject_id, p0.id)";

/// The group of [`MEDIA_PARENT_JOIN`] is hidden: its own exclusion or that
/// of the group it is merged into (0 without a group).
pub(crate) const PARENT_EXCLUDED: &str = "coalesce(p0.excluded OR p.excluded, 0)";

/// The span's own metadata, for spans whose subject was not corrected (a
/// merge keeps it: the merged item is the same track or episode).
const TRACK_METADATA_JOIN: &str = "LEFT JOIN activity_spans AS a ON a.id = e.id
    AND subj.kind IN ('music_track', 'tv_episode') AND e.unmerged_subject_id = e.original_subject_id";

fn span_from_row(r: &Row<'_>) -> rusqlite::Result<Result<SpanRecord>> {
    let need = |v: Option<String>| v.unwrap_or_default();
    let id: i64 = r.get(0)?;
    let uuid: String = r.get(1)?;
    let kind: String = r.get(2)?;
    let device_id: String = r.get(3)?;
    let source_id: String = r.get(4)?;
    let subject_id: i64 = r.get(5)?;
    let start: i64 = r.get(6)?;
    let end: Option<i64> = r.get(7)?;
    let start_tz: i16 = r.get(8)?;
    let end_tz: Option<i16> = r.get(9)?;
    let last_seen: i64 = r.get(10)?;
    let eff_subject: i64 = r.get(11)?;
    let eff_name: Option<String> = r.get(12)?;
    let eff_kind: String = r.get(13)?;
    let eff_start: i64 = r.get(14)?;
    let eff_end: Option<i64> = r.get(15)?;
    let tracking: String = r.get(16)?;
    let confidence: String = r.get(17)?;
    let status: String = r.get(18)?;
    let end_reason: Option<String> = r.get(19)?;
    let external_id: Option<String> = r.get(20)?;
    let parent: Option<i64> = r.get(21)?;
    let corrected: bool = r.get(22)?;
    let span_excluded: bool = r.get(23)?;
    let subject_excluded: bool = r.get(24)?;
    let excluded: bool = r.get(25)?;
    let created: i64 = r.get(26)?;
    let updated: i64 = r.get(27)?;
    let track_artist = r.get(28)?;
    let track_album = r.get(29)?;
    let parent_subject_excluded = r.get(30)?;
    let track_album_artist = r.get(31)?;
    let show_name = r.get(32)?;
    let show_subject_id = r.get(33)?;
    let episode_length_ms = r.get(34)?;
    let episode_count = r.get(35)?;
    Ok((|| {
        Ok(SpanRecord {
            id,
            uuid,
            kind: parse("activity_spans.kind", kind)?,
            device_id,
            source_id,
            subject_id,
            start_utc_ms: start,
            end_utc_ms: end,
            start_tz_offset_min: start_tz,
            end_tz_offset_min: end_tz,
            last_seen_utc_ms: last_seen,
            effective_subject_id: eff_subject,
            effective_subject_name: need(eff_name),
            track_artist,
            track_album,
            track_album_artist,
            show_name,
            show_subject_id,
            episode_length_ms,
            episode_count,
            effective_subject_kind: parse("subjects.kind", eff_kind)?,
            effective_start_utc_ms: eff_start,
            effective_end_utc_ms: eff_end,
            tracking_method: parse("activity_spans.tracking_method", tracking)?,
            confidence: parse("activity_spans.confidence", confidence)?,
            status: parse("activity_spans.status", status)?,
            end_reason: parse_opt("activity_spans.end_reason", end_reason)?,
            external_id,
            parent_span_id: parent,
            corrected,
            span_excluded,
            subject_excluded,
            parent_subject_excluded: Some(parent_subject_excluded),
            excluded,
            created_utc_ms: created,
            updated_utc_ms: updated,
        })
    })())
}

const SPAN_FILTER: &str = "(?1 IS NULL OR e.kind = ?1)
     AND (?2 IS NULL OR e.subject_id = ?2 OR e.unmerged_subject_id = ?2)
     AND (?3 IS NULL OR e.source_id = ?3)
     AND (?4 IS NULL OR e.device_id = ?4)
     AND (?5 IS NULL OR e.end_utc_ms IS NULL OR e.end_utc_ms > ?5)
     AND (?6 IS NULL OR e.start_utc_ms < ?6)
     AND (?7 IS NULL OR e.status = ?7)
     AND (?8 IS NULL OR e.subject_id IN (
         SELECT coalesce(sm.into_subject_id, s.id) FROM subjects AS s
         LEFT JOIN subject_merges AS sm ON sm.subject_id = s.id
         LEFT JOIN subjects AS sp ON sp.id = s.parent_subject_id
         LEFT JOIN subject_merges AS spm ON spm.subject_id = sp.id
         LEFT JOIN subjects AS spt ON spt.id = spm.into_subject_id
         WHERE coalesce(s.user_name, s.detected_name) LIKE ?8 ESCAPE '\\'
            OR coalesce(sp.user_name, sp.detected_name) LIKE ?8 ESCAPE '\\'
            OR coalesce(spt.user_name, spt.detected_name) LIKE ?8 ESCAPE '\\'))
     AND (NOT ?9 OR (e.excluded = 0 AND e.status <> 'merged' AND NOT EXISTS (
         SELECT 1 FROM subjects AS s JOIN subject_effective AS sp ON sp.id = s.parent_subject_id
         WHERE s.id = e.subject_id AND sp.excluded = 1)))
     AND (NOT ?10 OR e.kind NOT IN ('app_running', 'web_open'))
     AND (?11 IS NULL OR e.kind NOT IN ('app_foreground', 'web_active') OR e.corrected
          OR e.end_utc_ms IS NULL OR e.end_utc_ms - e.start_utc_ms >= ?11)";

pub fn list_spans(conn: &Connection, q: &SpanQuery) -> Result<Page<SpanRecord>> {
    snapshot(conn, |c| list_spans_in(c, q))
}

fn list_spans_in(conn: &Connection, q: &SpanQuery) -> Result<Page<SpanRecord>> {
    check_limit(q.limit)?;
    if let (Some(from), Some(to)) = (q.from_ms, q.to_ms) {
        if to < from {
            return Err(ValidationError::new("time range", "to_ms is before from_ms").into());
        }
    }
    let kind = q.kind.map(|k| k.as_str());
    let status = q.status.map(|s| s.as_str());
    let search = search_pattern(q.search.as_deref())?;
    let shortest = q.skip_short.then_some(twologit_core::query::SHORT_SPAN_MS);
    let filter = params![
        kind,
        q.subject_id,
        q.source_id,
        q.device_id,
        q.from_ms,
        q.to_ms,
        status,
        search,
        q.shown_only,
        q.active_only,
        shortest
    ];
    let total: i64 = conn.query_row(
        &format!("SELECT count(*) FROM activity_effective AS e WHERE {SPAN_FILTER}"),
        filter,
        |r| r.get(0),
    )?;
    // The page is picked first, so names and details are only read for its
    // rows and not for the whole history. The `+` keeps SQLite from
    // walking all spans in the order of an index (one random read each,
    // 13 times slower on 300,000 spans).
    let sql = format!(
        "SELECT {SPAN_COLUMNS} {SPAN_FROM} {MEDIA_PARENT_JOIN} {TRACK_METADATA_JOIN}
         WHERE e.id IN (SELECT e.id FROM activity_effective AS e WHERE {SPAN_FILTER}
                        ORDER BY +e.start_utc_ms DESC, +e.id DESC LIMIT ?12 OFFSET ?13)
         ORDER BY e.start_utc_ms DESC, e.id DESC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![
            kind,
            q.subject_id,
            q.source_id,
            q.device_id,
            q.from_ms,
            q.to_ms,
            status,
            search,
            q.shown_only,
            q.active_only,
            shortest,
            q.limit,
            offset_param(q.offset)?
        ],
        span_from_row,
    )?;
    let mut items = Vec::new();
    for row in rows {
        items.push(row??);
    }
    Ok(Page {
        items,
        total: total as u64,
        limit: q.limit,
        offset: q.offset,
    })
}

pub fn get_span_record(conn: &Connection, id: i64) -> Result<Option<SpanRecord>> {
    conn.query_row(
        &format!(
            "SELECT {SPAN_COLUMNS} {SPAN_FROM} {MEDIA_PARENT_JOIN} {TRACK_METADATA_JOIN}
                  WHERE e.id = ?1"
        ),
        [id],
        span_from_row,
    )
    .optional()?
    .transpose()
}

/// Everything about one span, or `None` if it does not exist.
pub fn get_span(conn: &Connection, id: i64) -> Result<Option<SpanDetail>> {
    snapshot(conn, |c| get_span_in(c, id))
}

fn get_span_in(conn: &Connection, id: i64) -> Result<Option<SpanDetail>> {
    let Some(span) = get_span_record(conn, id)? else {
        return Ok(None);
    };
    let subject = get_subject(conn, span.effective_subject_id)?
        .ok_or_else(|| Error::NotFound(format!("subject {}", span.effective_subject_id)))?;
    let (provider_metadata, user_metadata): (Option<String>, Option<String>) = conn.query_row(
        "SELECT provider_metadata, user_metadata FROM activity_spans WHERE id = ?1",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let correction = conn
        .query_row(
            "SELECT corrected_start_utc_ms, corrected_end_utc_ms, corrected_subject_id, excluded,
                    note, updated_utc_ms
             FROM span_corrections WHERE span_id = ?1",
            [id],
            |r| {
                Ok(SpanCorrectionRecord {
                    corrected_start_utc_ms: r.get(0)?,
                    corrected_end_utc_ms: r.get(1)?,
                    corrected_subject_id: r.get(2)?,
                    excluded: r.get(3)?,
                    note: r.get(4)?,
                    updated_utc_ms: r.get(5)?,
                })
            },
        )
        .optional()?;
    let history_total: i64 = conn.query_row(
        "SELECT count(*) FROM correction_history WHERE span_id = ?1",
        [id],
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare(
        "SELECT id, changed_utc_ms, before_json, after_json FROM correction_history
         WHERE span_id = ?1 ORDER BY changed_utc_ms DESC, id DESC LIMIT ?2",
    )?;
    let raw: Vec<(i64, i64, String, String)> = stmt
        .query_map(params![id, MAX_HISTORY_ENTRIES], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut history = Vec::with_capacity(raw.len());
    for (hid, changed, before, after) in raw {
        history.push(CorrectionHistoryRecord {
            id: hid,
            changed_utc_ms: changed,
            before: parse_json("correction_history.before_json", Some(before))?
                .unwrap_or(Value::Null),
            after: parse_json("correction_history.after_json", Some(after))?.unwrap_or(Value::Null),
        });
    }
    let tags = conn
        .prepare(
            "SELECT t.id, t.name FROM span_tags AS st JOIN tags AS t ON t.id = st.tag_id
             WHERE st.span_id = ?1 ORDER BY t.name",
        )?
        .query_map([id], |r| {
            Ok(TagRecord {
                id: r.get(0)?,
                name: r.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(Some(SpanDetail {
        span,
        subject,
        provider_metadata: parse_json("activity_spans.provider_metadata", provider_metadata)?,
        user_metadata: parse_json("activity_spans.user_metadata", user_metadata)?,
        correction,
        history,
        history_total: history_total as u64,
        tags,
    }))
}

// ---------------------------------------------------------------- totals

/// Effective end of a span for totals: open spans run until `now` (or their
/// last checkpoint, if the clock went backwards).
const EFFECTIVE_END: &str = "coalesce(e.end_utc_ms, max(?3, e.last_seen_utc_ms))";

/// A span counts for totals only if it has a positive length inside
/// `[?1, ?2)` after clipping. Shared by the per-kind sums and background
/// runtime, so zero-length spans are left out of both alike.
const CLIPPED_POSITIVE: &str = "e.start_utc_ms < ?2 AND min(coalesce(e.end_utc_ms, max(?3, e.last_seen_utc_ms)), ?2) > max(e.start_utc_ms, ?1)";

const ACTIVE_USE: &str = "e.kind NOT IN ('app_running', 'web_open')";

fn check_range(from_ms: UtcMillis, to_ms: UtcMillis) -> Result<()> {
    if to_ms < from_ms {
        return Err(ValidationError::new("time range", "to_ms is before from_ms").into());
    }
    Ok(())
}

/// Per-kind (or per kind and subject) totals over `[from, to)`, each span
/// clipped to the range, plus the derived background runtime. Excluded and
/// merged spans are left out. Kinds are never mixed. Overlapping time is
/// counted once (see [`merged_totals`]). Spans with no length inside the
/// range, and metrics that sum to zero, produce no rows.
pub fn totals(conn: &Connection, q: &TotalsQuery, now: UtcMillis) -> Result<Totals> {
    snapshot(conn, |c| totals_in(c, q, now))
}

fn totals_in(conn: &Connection, q: &TotalsQuery, now: UtcMillis) -> Result<Totals> {
    check_limit(q.limit)?;
    check_range(q.from_ms, q.to_ms)?;
    let by_subject = q.group_by == TotalsGroupBy::Subject;
    let mut rows: Vec<TotalRow> = merged_totals(conn, q, now, "1")?
        .into_iter()
        .map(|r| TotalRow {
            metric: r.metric,
            subject_id: r.subject_id,
            subject_name: r.subject_name,
            total_ms: r.total_ms,
            span_count: r.span_count,
        })
        .collect();

    let background = background_runtime(conn, q.from_ms, q.to_ms, now)?;
    if by_subject {
        // Sum over devices per subject.
        let mut per_subject: BTreeMap<i64, (i64, u64)> = BTreeMap::new();
        for b in &background {
            let entry = per_subject.entry(b.subject_id).or_default();
            entry.0 += b.background_ms;
            entry.1 += b.running_spans;
        }
        for (subject_id, (total_ms, count)) in per_subject {
            if total_ms == 0 {
                continue;
            }
            let name: Option<String> = conn
                .query_row(
                    "SELECT coalesce(user_name, detected_name) FROM subjects WHERE id = ?1",
                    [subject_id],
                    |r| r.get(0),
                )
                .optional()?;
            rows.push(TotalRow {
                metric: TotalMetric::BackgroundRuntime,
                subject_id: Some(subject_id),
                subject_name: name,
                total_ms,
                span_count: count,
            });
        }
    } else {
        let total_ms: i64 = background.iter().map(|b| b.background_ms).sum();
        if total_ms > 0 {
            rows.push(TotalRow {
                metric: TotalMetric::BackgroundRuntime,
                subject_id: None,
                subject_name: None,
                total_ms,
                span_count: background.iter().map(|b| b.running_spans).sum(),
            });
        }
    }

    rows.sort_by(|a, b| {
        b.total_ms
            .cmp(&a.total_ms)
            .then(a.metric.cmp(&b.metric))
            .then(a.subject_id.cmp(&b.subject_id))
    });
    let truncated = rows.len() > q.limit as usize;
    rows.truncate(q.limit as usize);
    Ok(Totals {
        from_ms: q.from_ms,
        to_ms: q.to_ms,
        group_by: q.group_by,
        rows,
        truncated,
    })
}

/// Reports ranks active use and includes effective metadata for every ranked subject.
pub fn report_totals(conn: &Connection, q: &TotalsQuery, now: UtcMillis) -> Result<ReportTotals> {
    check_limit(q.limit)?;
    check_range(q.from_ms, q.to_ms)?;
    let filter = format!("{ACTIVE_USE} AND {PARENT_EXCLUDED} = 0");
    let mut rows = merged_totals(conn, q, now, &filter)?;
    rows.sort_by(|a, b| {
        b.total_ms
            .cmp(&a.total_ms)
            .then(a.metric.cmp(&b.metric))
            .then(a.subject_id.cmp(&b.subject_id))
    });
    let truncated = rows.len() > q.limit as usize;
    rows.truncate(q.limit as usize);
    Ok(ReportTotals { rows, truncated })
}

/// Unsorted totals of the spans matching `filter`, counting overlapping time
/// once: two sources that saw the same play do not double it. Per subject,
/// the union of its spans of one kind. Per kind, the union of all its spans,
/// except for `app_running` and `web_open`: many applications run side by
/// side, so their total stays the sum over subjects. Spans are streamed in
/// order, so memory does not grow with the history.
fn merged_totals(
    conn: &Connection,
    q: &TotalsQuery,
    now: UtcMillis,
    filter: &str,
) -> Result<Vec<ReportTotalRow>> {
    let by_subject = q.group_by == TotalsGroupBy::Subject;
    let group = if by_subject {
        "e.subject_id".to_owned()
    } else {
        format!("CASE WHEN {ACTIVE_USE} THEN 0 ELSE e.subject_id END")
    };
    let sql = format!(
        "SELECT e.kind, {group} AS grp, max(e.start_utc_ms, ?1), min({EFFECTIVE_END}, ?2),
                coalesce(subj.user_name, subj.detected_name), subj.kind, subj.category_id
         {SPAN_FROM} {MEDIA_PARENT_JOIN}
         WHERE e.excluded = 0 AND e.status <> 'merged' AND {CLIPPED_POSITIVE} AND {filter}
         ORDER BY e.kind, grp, e.start_utc_ms"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut raw = stmt.query(params![q.from_ms, q.to_ms, now])?;
    let mut rows: Vec<ReportTotalRow> = Vec::new();
    let mut group: Option<(ActivityKind, i64)> = None;
    // Everything of the current group up to here is counted.
    let mut counted_to = i64::MIN;
    while let Some(row) = raw.next()? {
        let kind: ActivityKind = row
            .get_ref(0)?
            .as_str()
            .ok()
            .and_then(|k| k.parse().ok())
            .ok_or_else(|| Error::BadStoredValue {
                column: "activity_spans.kind",
                value: String::new(),
            })?;
        let (id, start, end): (i64, i64, i64) = (row.get(1)?, row.get(2)?, row.get(3)?);
        if group != Some((kind, id)) {
            let same_row = !by_subject && group.is_some_and(|(k, _)| k == kind);
            group = Some((kind, id));
            counted_to = i64::MIN;
            if !same_row {
                rows.push(ReportTotalRow {
                    metric: kind.into(),
                    subject_id: by_subject.then_some(id),
                    subject_name: if by_subject { row.get(4)? } else { None },
                    subject_kind: if by_subject {
                        parse_opt("subjects.kind", row.get(5)?)?
                    } else {
                        None
                    },
                    category_id: if by_subject { row.get(6)? } else { None },
                    last_active_ms: None,
                    total_ms: 0,
                    span_count: 0,
                });
            }
        }
        if let Some(total) = rows.last_mut() {
            total.total_ms += (end - start.max(counted_to)).max(0);
            total.span_count += 1;
            if by_subject {
                total.last_active_ms = total.last_active_ms.max(Some(end));
            }
        }
        counted_to = counted_to.max(end);
    }
    Ok(rows)
}

/// One union of active intervals per caller-supplied local day.
pub fn activity_daily(
    conn: &Connection,
    q: &ActivityDailyQuery,
    now: UtcMillis,
) -> Result<Vec<i64>> {
    let days = &q.day_boundaries_ms;
    let max_days = crate::game_queries::MAX_DAILY_RANGE_DAYS as usize;
    if !(2..=max_days + 1).contains(&days.len())
        || days.windows(2).any(|pair| {
            pair[1]
                .checked_sub(pair[0])
                .is_none_or(|width| !(1..=48 * 60 * 60 * 1000).contains(&width))
        })
    {
        return Err(ValidationError::new(
            "day_boundaries_ms",
            format!("requires 1 to {max_days} increasing local day intervals"),
        )
        .into());
    }

    let (filter, span_end) = match q.view {
        ActivityDailyView::Calendar => ("1", "coalesce(e.end_utc_ms, e.last_seen_utc_ms, ?3)"),
        ActivityDailyView::Report => (ACTIVE_USE, EFFECTIVE_END),
    };
    let sql = format!(
        "SELECT max(e.start_utc_ms, ?1), min({span_end}, ?2)
         {SPAN_FROM} {MEDIA_PARENT_JOIN}
         WHERE e.excluded = 0 AND e.status <> 'merged' AND {filter}
           AND {PARENT_EXCLUDED} = 0
           AND e.start_utc_ms < ?2 AND min({span_end}, ?2) > max(e.start_utc_ms, ?1)
         ORDER BY e.start_utc_ms"
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut intervals = stmt.query(params![days[0], days[days.len() - 1], now])?;
    let mut totals = vec![0; days.len() - 1];
    let mut current: Option<(i64, i64)> = None;
    while let Some(row) = intervals.next()? {
        let (start, end) = (row.get(0)?, row.get(1)?);
        if let Some((from, to)) = current {
            if start <= to {
                current = Some((from, to.max(end)));
                continue;
            }
            add_daily_interval(days, &mut totals, from, to);
        }
        current = Some((start, end));
    }
    if let Some((from, to)) = current {
        add_daily_interval(days, &mut totals, from, to);
    }
    Ok(totals)
}

fn add_daily_interval(days: &[i64], totals: &mut [i64], mut start: i64, end: i64) {
    let mut i = days.partition_point(|&boundary| boundary <= start) - 1;
    while start < end {
        let next = days[i + 1].min(end);
        totals[i] += next - start;
        start = next;
        i += 1;
    }
}

/// Background runtime of one application on one device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundRuntime {
    pub subject_id: i64,
    pub device_id: String,
    /// Time inside the range the application was running but not in the
    /// foreground.
    pub background_ms: i64,
    /// `app_running` spans that overlapped the range.
    pub running_spans: u64,
}

/// Derive background runtime over `[from, to)`: for each (subject, device),
/// the union of its `app_running` spans minus the union of its
/// `app_foreground` spans, all clipped to the range. Overlapping spans are
/// never double counted. Excluded and merged spans are ignored; open spans
/// run until `now`. Rows are streamed one (subject, device) group at a
/// time, so memory is bounded by the largest group.
///
/// Consequence of excluding: if the user excludes a *foreground* span but
/// keeps the matching *running* span, that time counts as background
/// runtime (the application was running and is no longer known to have
/// been in front). Exclude the running span too to drop it entirely.
pub fn background_runtime(
    conn: &Connection,
    from_ms: UtcMillis,
    to_ms: UtcMillis,
    now: UtcMillis,
) -> Result<Vec<BackgroundRuntime>> {
    check_range(from_ms, to_ms)?;
    let sql = format!(
        "SELECT e.subject_id, e.device_id, e.kind,
                max(e.start_utc_ms, ?1), min({EFFECTIVE_END}, ?2)
         FROM activity_effective AS e
         WHERE e.kind IN ('app_running', 'app_foreground')
           AND e.excluded = 0 AND e.status <> 'merged' AND {CLIPPED_POSITIVE}
         ORDER BY e.subject_id, e.device_id"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![from_ms, to_ms, now], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    // The current (subject, device) group: running and foreground intervals.
    let mut current: Option<(i64, String)> = None;
    let (mut running, mut foreground) = (Vec::new(), Vec::new());
    for row in rows {
        let (subject_id, device_id, kind, start, end) = row?;
        let same = current
            .as_ref()
            .is_some_and(|(s, d)| *s == subject_id && *d == device_id);
        if !same {
            if let Some((s, d)) = current.take() {
                finish_group(&mut out, s, d, &mut running, &mut foreground);
            }
            current = Some((subject_id, device_id));
        }
        if end <= start {
            continue;
        }
        if kind == ActivityKind::AppRunning.as_str() {
            running.push((start, end));
        } else {
            foreground.push((start, end));
        }
    }
    if let Some((s, d)) = current {
        finish_group(&mut out, s, d, &mut running, &mut foreground);
    }
    Ok(out)
}

/// Compute one group's background runtime and clear the buffers for reuse.
fn finish_group(
    out: &mut Vec<BackgroundRuntime>,
    subject_id: i64,
    device_id: String,
    running: &mut Vec<(i64, i64)>,
    foreground: &mut Vec<(i64, i64)>,
) {
    if !running.is_empty() {
        let running_spans = running.len() as u64;
        let run = union(std::mem::take(running));
        let fg = union(std::mem::take(foreground));
        out.push(BackgroundRuntime {
            subject_id,
            device_id,
            background_ms: length(&run) - intersection_length(&run, &fg),
            running_spans,
        });
    }
    running.clear();
    foreground.clear();
}

/// Merge overlapping or touching intervals; result is sorted and disjoint.
pub(crate) fn union(mut v: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    v.sort_unstable();
    let mut out: Vec<(i64, i64)> = Vec::with_capacity(v.len());
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

pub(crate) fn length(v: &[(i64, i64)]) -> i64 {
    v.iter().map(|(s, e)| e - s).sum()
}

/// Total overlap of two sorted, disjoint interval lists.
pub(crate) fn intersection_length(a: &[(i64, i64)], b: &[(i64, i64)]) -> i64 {
    let (mut i, mut j, mut total) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if end > start {
            total += end - start;
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_math() {
        assert_eq!(
            union(vec![(5, 7), (0, 2), (1, 3), (3, 4)]),
            vec![(0, 4), (5, 7)]
        );
        let a = union(vec![(0, 10), (20, 30)]);
        let b = union(vec![(5, 25), (28, 40)]);
        assert_eq!(intersection_length(&a, &b), 5 + 5 + 2);
        assert_eq!(intersection_length(&a, &[]), 0);
        assert_eq!(length(&a), 20);
    }

    #[test]
    fn like_escaping() {
        assert_eq!(like_pattern("50%_a\\"), "%50\\%\\_a\\\\%");
    }
}
