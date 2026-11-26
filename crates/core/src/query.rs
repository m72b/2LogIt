//! Read-only query parameters and result records.
//!
//! These types are produced by storage and sent unchanged over IPC (they are
//! embedded in `twologit_ipc::Request` / `Response`), so **any change here is
//! a protocol change** and must bump `twologit_ipc::PROTOCOL_VERSION`.
//!
//! Conventions:
//! * times are UTC epoch milliseconds (`*_utc_ms`), offsets minutes;
//! * time ranges are half-open `[from_ms, to_ms)` and select spans that
//!   *overlap* the range;
//! * "original" columns are what was observed/imported; "effective" columns
//!   have the user's corrections applied;
//! * lists are paginated with `limit` (1..=[`MAX_PAGE_LIMIT`]) and `offset`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::activity::{
    ActivityKind, Confidence, DeviceKind, EndReason, SourceKind, SpanStatus, SubjectKind,
    TrackingMethod, TzOffsetMin, UtcMillis, ValidationError,
};

/// Largest accepted page size.
pub const MAX_PAGE_LIMIT: u32 = 500;
/// Default page size when a request omits `limit`.
pub const DEFAULT_PAGE_LIMIT: u32 = 100;
/// Longest accepted subject search string (characters).
pub const MAX_SEARCH_LEN: usize = 100;
/// At most this many correction-history entries are returned per span.
pub const MAX_HISTORY_ENTRIES: u32 = 50;

fn default_limit() -> u32 {
    DEFAULT_PAGE_LIMIT
}

/// Check a page size.
pub fn check_limit(limit: u32) -> Result<(), ValidationError> {
    if (1..=MAX_PAGE_LIMIT).contains(&limit) {
        Ok(())
    } else {
        Err(ValidationError::new(
            "limit",
            format!("must be between 1 and {MAX_PAGE_LIMIT}"),
        ))
    }
}

/// One page of results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T> {
    pub items: Vec<T>,
    /// Number of rows matching the filter, ignoring `limit`/`offset`.
    pub total: u64,
    pub limit: u32,
    pub offset: u64,
}

// ---------------------------------------------------------------- database

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DbInfo {
    pub schema_version: i64,
    /// This installation's device id (`app_meta.device_id`).
    pub device_id: String,
    /// Size of the main database file.
    pub db_file_bytes: u64,
    /// Size of the write-ahead log (`-wal`), 0 if absent.
    pub wal_file_bytes: u64,
    /// Row count of every table, by table name, sorted by name.
    pub tables: Vec<TableCount>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableCount {
    pub table: String,
    pub rows: u64,
}

// ---------------------------------------------------------------- reference data

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceRecord {
    pub id: String,
    pub name: String,
    pub kind: DeviceKind,
    pub is_local: bool,
    pub first_seen_utc_ms: UtcMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRecord {
    pub id: String,
    pub kind: SourceKind,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRecord {
    pub id: i64,
    /// Stable key of a built-in category (`productivity`, `games`, ...);
    /// `None` for user-created ones.
    pub key: Option<String>,
    pub name: String,
    pub parent_id: Option<i64>,
    pub builtin: bool,
}

// ---------------------------------------------------------------- subjects

/// Filter for `ListSubjects`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectQuery {
    #[serde(default)]
    pub kind: Option<SubjectKind>,
    /// Case-insensitive substring of the detected name, user name or key.
    #[serde(default)]
    pub search: Option<String>,
    /// Include subjects the user excluded from tracking.
    #[serde(default)]
    pub include_excluded: bool,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u64,
}

impl Default for SubjectQuery {
    fn default() -> Self {
        Self {
            kind: None,
            search: None,
            include_excluded: false,
            limit: DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubjectRecord {
    pub id: i64,
    pub uuid: String,
    pub kind: SubjectKind,
    pub canonical_key: String,
    pub detected_name: String,
    /// The user's rename, if any.
    pub user_name: Option<String>,
    /// `user_name` if set, else `detected_name`.
    pub display_name: String,
    pub category_id: Option<i64>,
    pub parent_subject_id: Option<i64>,
    pub excluded: bool,
    pub user_metadata: Option<Value>,
    pub created_utc_ms: UtcMillis,
    pub updated_utc_ms: UtcMillis,
}

// ---------------------------------------------------------------- spans

/// Filter for `ListSpans`. Every field is optional; results are ordered by
/// effective start time, newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanQuery {
    #[serde(default)]
    pub kind: Option<ActivityKind>,
    /// Matches the *effective* (corrected) subject.
    #[serde(default)]
    pub subject_id: Option<i64>,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub device_id: Option<String>,
    /// Spans whose effective time range overlaps `[from_ms, to_ms)`; open
    /// spans count as reaching into the future.
    #[serde(default)]
    pub from_ms: Option<UtcMillis>,
    #[serde(default)]
    pub to_ms: Option<UtcMillis>,
    #[serde(default)]
    pub status: Option<SpanStatus>,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u64,
}

impl Default for SpanQuery {
    fn default() -> Self {
        Self {
            kind: None,
            subject_id: None,
            source_id: None,
            device_id: None,
            from_ms: None,
            to_ms: None,
            status: None,
            limit: DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

/// One span with both its original and its effective (corrected) values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanRecord {
    pub id: i64,
    pub uuid: String,
    pub kind: ActivityKind,
    pub device_id: String,
    pub source_id: String,
    // Original (observed / imported) values; never changed by corrections.
    pub subject_id: i64,
    pub start_utc_ms: UtcMillis,
    /// `None` while the span is open.
    pub end_utc_ms: Option<UtcMillis>,
    pub start_tz_offset_min: TzOffsetMin,
    pub end_tz_offset_min: Option<TzOffsetMin>,
    /// Last moment the activity was known to be going on.
    pub last_seen_utc_ms: UtcMillis,
    // Effective values (corrections applied).
    pub effective_subject_id: i64,
    /// Display name of the effective subject.
    pub effective_subject_name: String,
    pub effective_subject_kind: SubjectKind,
    pub effective_start_utc_ms: UtcMillis,
    pub effective_end_utc_ms: Option<UtcMillis>,
    pub tracking_method: TrackingMethod,
    pub confidence: Confidence,
    pub status: SpanStatus,
    pub end_reason: Option<EndReason>,
    pub external_id: Option<String>,
    pub parent_span_id: Option<i64>,
    /// A correction row exists for this span.
    pub corrected: bool,
    /// Excluded by a span correction.
    pub span_excluded: bool,
    /// The effective subject is excluded.
    pub subject_excluded: bool,
    /// `span_excluded || subject_excluded`; excluded spans never count in totals.
    pub excluded: bool,
    pub created_utc_ms: UtcMillis,
    pub updated_utc_ms: UtcMillis,
}

/// The user's correction of a span (stored beside the original).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanCorrectionRecord {
    pub corrected_start_utc_ms: Option<UtcMillis>,
    pub corrected_end_utc_ms: Option<UtcMillis>,
    pub corrected_subject_id: Option<i64>,
    pub excluded: bool,
    pub note: Option<String>,
    pub updated_utc_ms: UtcMillis,
}

/// One change to a span's correction. `before`/`after` are the correction
/// as JSON (`null` when there was none).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrectionHistoryRecord {
    pub id: i64,
    pub changed_utc_ms: UtcMillis,
    pub before: Value,
    pub after: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagRecord {
    pub id: i64,
    pub name: String,
}

/// Everything about one span (`GetSpan`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpanDetail {
    pub span: SpanRecord,
    /// The effective subject.
    pub subject: SubjectRecord,
    pub provider_metadata: Option<Value>,
    pub user_metadata: Option<Value>,
    pub correction: Option<SpanCorrectionRecord>,
    /// Newest first, at most [`MAX_HISTORY_ENTRIES`].
    pub history: Vec<CorrectionHistoryRecord>,
    pub history_total: u64,
    pub tags: Vec<TagRecord>,
}

// ---------------------------------------------------------------- totals

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TotalsGroupBy {
    /// One row per metric.
    Kind,
    /// One row per (metric, subject).
    Subject,
}

/// Parameters of `GetTotals`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotalsQuery {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    pub group_by: TotalsGroupBy,
    /// Maximum rows (largest totals first), 1..=[`MAX_PAGE_LIMIT`].
    #[serde(default = "default_limit")]
    pub limit: u32,
}

/// What a totals row measures: one activity kind, or the derived background
/// runtime (`app_running` minus `app_foreground` of the same application on
/// the same device). Serialized as the plain string, e.g. `"app_running"`
/// or `"background_runtime"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TotalMetric {
    AppRunning,
    AppForeground,
    MediaPlayback,
    GameSession,
    WebActive,
    WebOpen,
    Custom,
    /// Derived, never stored.
    BackgroundRuntime,
}

impl From<ActivityKind> for TotalMetric {
    fn from(kind: ActivityKind) -> Self {
        match kind {
            ActivityKind::AppRunning => TotalMetric::AppRunning,
            ActivityKind::AppForeground => TotalMetric::AppForeground,
            ActivityKind::MediaPlayback => TotalMetric::MediaPlayback,
            ActivityKind::GameSession => TotalMetric::GameSession,
            ActivityKind::WebActive => TotalMetric::WebActive,
            ActivityKind::WebOpen => TotalMetric::WebOpen,
            ActivityKind::Custom => TotalMetric::Custom,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TotalRow {
    pub metric: TotalMetric,
    /// Set when grouped by subject.
    pub subject_id: Option<i64>,
    pub subject_name: Option<String>,
    /// Summed duration inside the range (each span clipped to it).
    pub total_ms: i64,
    /// Spans that contributed (for background runtime: `app_running` spans).
    pub span_count: u64,
}

/// Result of `GetTotals`. Excluded spans and subjects are left out; open
/// spans count up to "now" (clipped to the range). Rows never mix kinds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    pub group_by: TotalsGroupBy,
    /// Largest first.
    pub rows: Vec<TotalRow>,
    /// More rows existed than `limit`.
    pub truncated: bool,
}

// ---------------------------------------------------------------- settings

/// Engine settings the dashboard can read (`get_settings`) and change
/// (`set_settings`). Stored in `config.toml`; changes apply immediately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// Seconds without keyboard/mouse input after which foreground time
    /// stops (`[tracking] idle_threshold_secs`).
    pub idle_threshold_secs: u32,
    /// Smallest accepted `idle_threshold_secs` (for the UI's input limits).
    pub idle_threshold_min_secs: u32,
    /// Largest accepted `idle_threshold_secs`.
    pub idle_threshold_max_secs: u32,
}

impl Settings {
    pub fn from_config(config: &crate::config::Config) -> Self {
        let range = crate::config::IDLE_THRESHOLD_RANGE_SECS;
        Self {
            idle_threshold_secs: config.tracking.idle_threshold_secs,
            idle_threshold_min_secs: *range.start(),
            idle_threshold_max_secs: *range.end(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_strings() {
        assert_eq!(
            serde_json::to_string(&TotalMetric::BackgroundRuntime).unwrap(),
            "\"background_runtime\""
        );
        for kind in ActivityKind::ALL {
            assert_eq!(
                serde_json::to_string(&TotalMetric::from(*kind)).unwrap(),
                format!("\"{kind}\"")
            );
        }
    }

    #[test]
    fn query_defaults_from_sparse_json() {
        let q: SpanQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(q, SpanQuery::default());
        let q: SubjectQuery = serde_json::from_str(r#"{"kind":"website","limit":5}"#).unwrap();
        assert_eq!(q.kind, Some(SubjectKind::Website));
        assert_eq!(q.limit, 5);
        assert!(check_limit(0).is_err());
        assert!(check_limit(501).is_err());
        assert!(check_limit(500).is_ok());
    }
}
