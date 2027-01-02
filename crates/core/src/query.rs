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

// ---------------------------------------------------------------- clean-up

/// Entries "Clean up old entries" finds (protocol 15): finished entries of
/// the application and website tracker that 2LogIt no longer stores since
/// 0.7.0. Nothing the user changed and nothing another entry or an import
/// relies on is ever counted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupCounts {
    /// Applications in front for less than [`SHORT_SPAN_MS`].
    pub app_foreground: u64,
    /// Websites in front for less than [`SHORT_SPAN_MS`].
    pub web_active: u64,
    /// Running time of applications that were never in front meanwhile, and
    /// of the programs that run on behalf of others (consoles, the shell).
    pub app_running: u64,
    /// The sum of the three.
    pub total: u64,
}

impl CleanupCounts {
    /// Count one entry of `kind` (other kinds are ignored).
    pub fn add(&mut self, kind: ActivityKind, n: u64) {
        match kind {
            ActivityKind::AppForeground => self.app_foreground += n,
            ActivityKind::WebActive => self.web_active += n,
            ActivityKind::AppRunning => self.app_running += n,
            _ => return,
        }
        self.total += n;
    }

    /// Add another set of counts.
    pub fn merge(&mut self, other: &CleanupCounts) {
        self.app_foreground += other.app_foreground;
        self.web_active += other.web_active;
        self.app_running += other.app_running;
        self.total += other.total;
    }
}

/// Answer to `cleanup_preview`: what a clean-up would delete now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupPreview {
    pub entries: CleanupCounts,
    /// Size of the main database file (the copy made first needs about as
    /// much free space).
    pub db_file_bytes: u64,
}

/// Answer to `cleanup_run`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupResult {
    pub deleted: CleanupCounts,
    /// Where the copy of the database made before deleting is (next to the
    /// database); `None` when nothing was deleted and no copy was made.
    pub backup_path: Option<String>,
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
    /// Only the entries merged into this subject (protocol 13), excluded
    /// ones included. Without it, merged entries are left out: they count
    /// under the subject they are merged into.
    #[serde(default)]
    pub merged_into: Option<i64>,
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
            merged_into: None,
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
    /// The subject this one is merged into (protocol 13): its time counts
    /// there.
    #[serde(default)]
    pub merged_into_subject_id: Option<i64>,
    /// How many entries are merged into this one (list them with
    /// `SubjectQuery::merged_into`).
    #[serde(default)]
    pub merged_count: u64,
}

/// The kinds a subject of `kind` may be merged with (protocol 13): the same
/// kind, and movies with videos (the same film found once as a file or an
/// online video). Groups (shows, artists, albums, podcasts) only merge with
/// their own kind, so items always stay under a group of the right kind.
pub fn mergeable_kinds(kind: SubjectKind) -> &'static [SubjectKind] {
    match kind {
        SubjectKind::Movie | SubjectKind::Video => &[SubjectKind::Movie, SubjectKind::Video],
        SubjectKind::Application => &[SubjectKind::Application],
        SubjectKind::Website => &[SubjectKind::Website],
        SubjectKind::Game => &[SubjectKind::Game],
        SubjectKind::MusicTrack => &[SubjectKind::MusicTrack],
        SubjectKind::MusicAlbum => &[SubjectKind::MusicAlbum],
        SubjectKind::Artist => &[SubjectKind::Artist],
        SubjectKind::TvShow => &[SubjectKind::TvShow],
        SubjectKind::TvEpisode => &[SubjectKind::TvEpisode],
        SubjectKind::Podcast => &[SubjectKind::Podcast],
        SubjectKind::PodcastEpisode => &[SubjectKind::PodcastEpisode],
        SubjectKind::Audiobook => &[SubjectKind::Audiobook],
        SubjectKind::Custom => &[SubjectKind::Custom],
    }
}

// ---------------------------------------------------------------- spans

/// See [`SpanQuery::skip_short`].
pub const SHORT_SPAN_MS: i64 = 5_000;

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
    /// Part of the name of the item, its show or its artist.
    #[serde(default)]
    pub search: Option<String>,
    /// Leave out hidden entries, excluded items and merged spans.
    #[serde(default)]
    pub shown_only: bool,
    /// Leave out background time (`app_running`, `web_open`).
    #[serde(default)]
    pub active_only: bool,
    /// Leave out apps and websites that were in front for less than
    /// [`SHORT_SPAN_MS`] (switching past them), unless the user edited the
    /// entry. Totals always include them.
    #[serde(default)]
    pub skip_short: bool,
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
            search: None,
            shown_only: false,
            active_only: false,
            skip_short: false,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_album: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_album_artist: Option<String>,
    /// Name and id of the show an episode belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_subject_id: Option<i64>,
    /// Length of the played episode, when its player or server reported it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_length_ms: Option<i64>,
    /// Episodes in the played file: 2 for `S01E01-E02`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub episode_count: Option<i64>,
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
    /// Exclusion of the parent used by Media, when supported by the engine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_subject_excluded: Option<bool>,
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

// ---------------------------------------------------------------- user edits

/// A change the user makes to the history (protocol 11). Observed data is
/// kept: corrections are stored beside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum HistoryEdit {
    /// Correct the start and end of a finished entry.
    SetTimes {
        span_id: i64,
        start_ms: UtcMillis,
        end_ms: UtcMillis,
    },
    /// Go back to the recorded start and end.
    RestoreTimes {
        span_id: i64,
    },
    /// Hide one finished entry from every view and total, or show it again.
    SetHidden {
        span_id: i64,
        hidden: bool,
    },
    /// Name an item; without a name, use the detected one again.
    Rename {
        subject_id: i64,
        #[serde(default)]
        name: Option<String>,
    },
    SetCategory {
        subject_id: i64,
        #[serde(default)]
        category_id: Option<i64>,
    },
    /// Create a category, or rename an existing one.
    SaveCategory {
        #[serde(default)]
        category_id: Option<i64>,
        name: String,
    },
    /// Delete a category the user created; its items become uncategorised.
    DeleteCategory {
        category_id: i64,
    },
    /// Add time for the user's own activity, such as "Reading".
    AddEntry {
        name: String,
        start_ms: UtcMillis,
        end_ms: UtcMillis,
    },
    /// Start timing the user's own activity now.
    StartTimer {
        name: String,
    },
    StopTimer {
        span_id: i64,
    },
    /// Count `subject_id` as `into_subject_id` from now on, its past time
    /// included (protocol 13). Nothing recorded changes; `separate` undoes
    /// it. Entries already merged into `subject_id` move along. Answer: the
    /// subject it was merged into.
    Merge {
        subject_id: i64,
        into_subject_id: i64,
    },
    /// Undo a merge: `subject_id` counts on its own again. Answer: that
    /// subject.
    Separate {
        subject_id: i64,
    },
}

/// What a [`HistoryEdit`] changed, after the change.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum HistoryResult {
    Span(Box<SpanDetail>),
    Subject(Box<SubjectRecord>),
    Categories(Vec<CategoryRecord>),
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

/// One activity group in Reports, with its current subject details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportTotalRow {
    pub metric: TotalMetric,
    pub subject_id: Option<i64>,
    pub subject_name: Option<String>,
    pub subject_kind: Option<SubjectKind>,
    pub category_id: Option<i64>,
    pub total_ms: i64,
    pub span_count: u64,
    /// Latest activity end, clipped to the selected period.
    pub last_active_ms: Option<UtcMillis>,
}

/// Active-use totals, ordered by duration and capped at the requested limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportTotals {
    pub rows: Vec<ReportTotalRow>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityDailyView {
    Calendar,
    Report,
}

/// Union of activity in each pair of consecutive local day boundaries.
/// The caller supplies UTC instants to account for local clock changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityDailyQuery {
    pub day_boundaries_ms: Vec<UtcMillis>,
    pub view: ActivityDailyView,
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

// ---------------------------------------------------------------- games (protocol 4)

/// Why 2LogIt thinks a running executable may be a game.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameSignal {
    /// It ran in exclusive (Direct3D) full screen while in front.
    Fullscreen,
    /// Its executable lives under a typical game library folder
    /// (`\steamapps\common\`, `\Epic Games\`, ...).
    GameFolder,
    /// No detection: the user marked or unmarked the application as a game.
    Manual,
}

impl GameSignal {
    pub const fn as_str(self) -> &'static str {
        match self {
            GameSignal::Fullscreen => "fullscreen",
            GameSignal::GameFolder => "game_folder",
            GameSignal::Manual => "manual",
        }
    }
}

impl std::str::FromStr for GameSignal {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "fullscreen" => Ok(GameSignal::Fullscreen),
            "game_folder" => Ok(GameSignal::GameFolder),
            "manual" => Ok(GameSignal::Manual),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateStatus {
    /// Waiting for the user's answer; its sessions are hidden from totals.
    Pending,
    /// The user said it is a game (or the same as an existing game).
    Confirmed,
    /// The user said it is not a game; never asked again.
    Rejected,
}

impl CandidateStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            CandidateStatus::Pending => "pending",
            CandidateStatus::Confirmed => "confirmed",
            CandidateStatus::Rejected => "rejected",
        }
    }
}

impl std::str::FromStr for CandidateStatus {
    type Err = ();
    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "pending" => Ok(CandidateStatus::Pending),
            "confirmed" => Ok(CandidateStatus::Confirmed),
            "rejected" => Ok(CandidateStatus::Rejected),
            _ => Err(()),
        }
    }
}

/// An executable 2LogIt's own detection thinks may be a game
/// (`list_game_candidates`, `answer_game_candidate`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameCandidateRecord {
    pub id: i64,
    /// Executable file name as on disk (`EldenRing.exe`), never a path.
    pub exe_name: String,
    /// Name to prefill in "Yes, this is the game ...": the version
    /// resource's FileDescription / ProductName, else the game's folder
    /// name under its library folder.
    pub suggested_name: Option<String>,
    pub signal: GameSignal,
    pub status: CandidateStatus,
    pub first_seen_utc_ms: UtcMillis,
    pub answered_utc_ms: Option<UtcMillis>,
    /// Game-session time recorded provisionally while pending (open
    /// sessions count up to now).
    pub provisional_ms: i64,
    pub provisional_sessions: u64,
    /// The provisional `game` subject the sessions are recorded under.
    pub subject_id: i64,
    /// The game it became (confirmed only).
    pub game_subject_id: Option<i64>,
}

/// The user's answer to a candidate. Wire form (`kind` tag):
/// `{"kind":"game","name":"Elden Ring"}`, `{"kind":"not_game"}`,
/// `{"kind":"same_as","game_subject_id":42}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CandidateAnswer {
    /// It is a game with this name; its provisional time counts.
    Game { name: String },
    /// Not a game: remembered, its provisional time stays hidden.
    NotGame,
    /// Another executable of an existing game: linked to it and its
    /// provisional sessions are re-attributed (originals preserved).
    SameAs { game_subject_id: i64 },
}

/// Filter for `list_games`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameQuery {
    /// Case-insensitive substring of the game's name or key.
    #[serde(default)]
    pub search: Option<String>,
    /// Only games with this status (protocol 16); `total` counts the
    /// matches.
    #[serde(default)]
    pub status: Option<MarkStatus>,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u64,
}

impl Default for GameQuery {
    fn default() -> Self {
        Self {
            search: None,
            status: None,
            limit: DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

/// One game with its lifetime figures (`list_games`), most recently
/// played first. All durations are unions over the game's sessions from
/// every source, so play recorded by both GameLobbies and the engine counts
/// once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameSummary {
    pub subject_id: i64,
    pub name: String,
    /// `steam:620`, `gog:...`, `gamelobby:<id>` (GameLobbies) or
    /// `exe:<file name>` (2LogIt's own detection).
    pub canonical_key: String,
    /// Union of all `game_session` time (open sessions up to now).
    pub total_ms: i64,
    /// Foreground time of the game's executables inside its sessions
    /// (engine-detected games only; 0 for imported-only games).
    pub active_ms: i64,
    /// Number of separate sessions after merging overlaps across sources.
    pub session_count: u64,
    pub first_played_utc_ms: Option<UtcMillis>,
    pub last_played_utc_ms: Option<UtcMillis>,
    /// A session is open right now.
    pub playing_now: bool,
    /// Source ids that recorded sessions (`windows.apps`, `gamelobby`).
    pub sources: Vec<String>,
    /// Executable file names linked to this game (lowercase).
    pub executables: Vec<String>,
    /// The user's status and rating of the game (protocol 16, see
    /// [`Mark`]).
    #[serde(default)]
    pub status: Option<MarkStatus>,
    #[serde(default)]
    pub rating: Option<u8>,
}

/// Parameters of `games_daily`: rows for local days overlapping
/// `[from_ms, to_ms)`, optionally for one game.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamesDailyQuery {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    #[serde(default)]
    pub subject_id: Option<i64>,
}

/// One game on one local day (`games_daily`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameDayRow {
    /// `YYYY-MM-DD` in the local time of the session (each span's stored
    /// UTC offset at its start). Sessions crossing local midnight are split.
    pub local_date: String,
    pub subject_id: i64,
    pub name: String,
    /// Union of the day's `game_session` time across sources, clipped to
    /// the requested range.
    pub total_ms: i64,
    /// Foreground time of the game's executables inside that time.
    pub active_ms: i64,
    /// Separate sessions that day after merging overlaps.
    pub session_count: u64,
    pub sources: Vec<String>,
}

/// Result of `games_daily`: newest day first, then largest total.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamesDaily {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    pub rows: Vec<GameDayRow>,
    /// More rows existed than [`MAX_GAME_DAY_ROWS`].
    pub truncated: bool,
}

/// Most rows one `games_daily` answer carries.
pub const MAX_GAME_DAY_ROWS: usize = 3000;

/// `get_games_settings` / `set_games_settings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GamesSettings {
    /// `engine` or `gamelobby` (`[games] source`).
    pub source: crate::config::GameSource,
}

/// Figures of the GameLobbies import.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameLobbyCounts {
    /// Imported sessions currently shown (not hidden because they were
    /// changed or deleted in GameLobbies).
    pub imported_sessions: u64,
    /// Imported sessions hidden because GameLobbies changed or deleted them.
    pub hidden_sessions: u64,
    /// Games that have imported sessions.
    pub games: u64,
    /// Last sync: sessions added, hidden, shown again, still running in
    /// GameLobbies (skipped until they end), and invalid rows skipped.
    pub last_inserted: u64,
    pub last_hidden: u64,
    pub last_unhidden: u64,
    pub last_skipped_open: u64,
    pub last_skipped_invalid: u64,
}

/// `gamelobby_status` (also the answer to `gamelobby_sync_now` and
/// `gamelobby_accept_changes`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameLobbyStatus {
    /// GameLobbies' library database exists on this PC.
    pub installed: bool,
    /// `[games] source = "gamelobby"`: the import is on.
    pub mode_active: bool,
    /// A sync is running or scheduled.
    pub syncing: bool,
    /// Result of the last schema check (`None` before the first one).
    pub schema_ok: Option<bool>,
    pub last_attempt_utc_ms: Option<UtcMillis>,
    pub last_success_utc_ms: Option<UtcMillis>,
    /// Why the last attempt failed (schema mismatch, database busy, ...).
    pub last_error: Option<String>,
    /// Set when a sync would have hidden many sessions or the GameLobbies
    /// database looks replaced: nothing was changed, and the import waits
    /// for `gamelobby_accept_changes`.
    pub pending_guard_warning: Option<String>,
    pub counts: GameLobbyCounts,
}

// ---------------------------------------------------------------- media (protocol 5)

/// What a media row is about (`media_daily`), derived from the subject
/// kinds: `show` = TV episodes grouped by show, `movie`, `video` (online and
/// other videos), `music` = tracks grouped by artist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaType {
    Show,
    Movie,
    Video,
    Music,
    /// Podcast episodes grouped by podcast (protocol 7).
    Podcast,
    /// Audiobooks (protocol 7).
    Audiobook,
}

impl MediaType {
    pub const ALL: &'static [MediaType] = &[
        MediaType::Show,
        MediaType::Movie,
        MediaType::Video,
        MediaType::Music,
        MediaType::Podcast,
        MediaType::Audiobook,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            MediaType::Show => "show",
            MediaType::Movie => "movie",
            MediaType::Video => "video",
            MediaType::Music => "music",
            MediaType::Podcast => "podcast",
            MediaType::Audiobook => "audiobook",
        }
    }
}

/// Parameters of `media_daily`: rows for local days overlapping
/// `[from_ms, to_ms)` (at most 400 days).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDailyQuery {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    /// Restrict playback to a service such as `spotify` or `lastfm`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Only this group (show / movie / video / artist) or item (episode,
    /// track): rows of its group.
    #[serde(default)]
    pub subject_id: Option<i64>,
    /// Only these media types; empty = all (e.g. `["show","movie"]` hides
    /// online videos and music).
    #[serde(default)]
    pub media_types: Vec<MediaType>,
}

/// One show / movie / video / artist on one local day (`media_daily`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDayRow {
    /// `YYYY-MM-DD` in the local time of each span's start offset; spans
    /// crossing local midnight are split.
    pub local_date: String,
    pub media_type: MediaType,
    /// The group subject: a `tv_show` (episodes), `movie`, `video`,
    /// `artist` (tracks), or the item itself when it has no group
    /// (a `tv_episode` or `music_track` without a parent).
    pub subject_id: i64,
    pub subject_kind: SubjectKind,
    pub name: String,
    /// Union of the day's playing time of the group's items across sources
    /// (the same playback seen by two sources counts once), clipped to the
    /// requested range. Paused time is never recorded.
    pub total_ms: i64,
    /// Separate sessions that day after merging overlaps.
    pub session_count: u64,
    /// Distinct items played (episodes, tracks; 1 for a movie or video).
    pub item_count: u64,
    /// Source ids (`windows.media`, `windows.media.players`).
    pub sources: Vec<String>,
    /// Apps that played it (`chrome.exe`, `vlc.exe`, an AUMID), when known.
    pub apps: Vec<String>,
    /// Services the time came from (protocol 6): `windows` (media controls,
    /// local players), `jellyfin`, `plex`, `stremio` (see [`service_of`]).
    pub services: Vec<String>,
    /// Playback devices reported by a media server (protocol 6).
    pub devices: Vec<String>,
}

/// The service of a source id: `jellyfin.3` / `jellyfin.3.history` ->
/// `jellyfin`, `plex.*` -> `plex`, `stremio` -> `stremio`, `windows.*` ->
/// `windows`; anything else is its first dotted part.
pub fn service_of(source_id: &str) -> &str {
    source_id.split('.').next().unwrap_or(source_id)
}

/// Result of `media_daily`: newest day first, then largest total.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDaily {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    pub rows: Vec<MediaDayRow>,
    /// More rows existed than [`MAX_MEDIA_DAY_ROWS`].
    pub truncated: bool,
}

/// Most rows one `media_daily` answer carries.
pub const MAX_MEDIA_DAY_ROWS: usize = 3000;

/// Parameters of `media_sessions`: the playback spans ("sessions") of one
/// group (all its items) or one item, overlapping `[from_ms, to_ms)`,
/// newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSessionsQuery {
    pub subject_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u64,
}

/// One playback span (`media_sessions`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSessionRecord {
    pub span_id: i64,
    pub source_id: String,
    /// The item played (episode, movie, video, track).
    pub item_subject_id: i64,
    pub item_kind: SubjectKind,
    pub item_name: String,
    /// Its group (show, artist; the item itself when it has none).
    pub group_subject_id: i64,
    pub group_name: String,
    pub media_type: MediaType,
    pub season: Option<u64>,
    pub episode: Option<u64>,
    pub episode_end: Option<u64>,
    pub year: Option<u64>,
    pub track_number: Option<u64>,
    /// Album of a track (Spotify imports, protocol 7).
    pub album: Option<String>,
    /// Chapter of an audiobook (Spotify imports, protocol 7).
    pub chapter: Option<String>,
    /// App that played it, when known.
    pub media_app: Option<String>,
    /// `windows`, `jellyfin`, `plex` or `stremio` (protocol 6).
    pub service: String,
    /// Playback device reported by a media server (protocol 6).
    pub device: Option<String>,
    /// Effective (corrected) times; `end_utc_ms` is `None` while playing.
    pub start_utc_ms: UtcMillis,
    pub end_utc_ms: Option<UtcMillis>,
    pub start_tz_offset_min: TzOffsetMin,
    /// Playing time of this span (open spans up to now).
    pub duration_ms: i64,
    pub open: bool,
    pub confidence: Confidence,
    pub end_reason: Option<EndReason>,
}

/// What the rows of `list_media` are (protocol 13).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaLevel {
    /// Shows, artists, podcasts, movies, videos, audiobooks: the groups of
    /// `media_daily`.
    #[default]
    Group,
    /// Episodes, tracks, movies, videos: what was played.
    Item,
}

/// Order of `list_media` rows (protocol 13). Ties go by name, then id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSort {
    /// Most playing time first (then most views).
    #[default]
    Time,
    /// Most recently played or viewed first.
    LastPlayed,
    /// By name, A to Z.
    Name,
    /// Most plays plus views first.
    Plays,
}

/// Parameters of `list_media` (protocol 13): lifetime figures per show,
/// movie, artist, ... (`group`) or per episode, track, ... (`item`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaLibraryQuery {
    /// Only these media types (of the group); empty = all.
    #[serde(default)]
    pub media_types: Vec<MediaType>,
    #[serde(default)]
    pub level: MediaLevel,
    /// Only the items of this group (implies `level: item`).
    #[serde(default)]
    pub group_subject_id: Option<i64>,
    /// Case-insensitive part of the name (for items also of the group's name).
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub sort: MediaSort,
    /// Only movies and shows with this status (protocol 16); `total` counts
    /// the matches.
    #[serde(default)]
    pub status: Option<MarkStatus>,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u64,
}

impl Default for MediaLibraryQuery {
    fn default() -> Self {
        Self {
            media_types: Vec::new(),
            level: MediaLevel::Group,
            group_subject_id: None,
            search: None,
            sort: MediaSort::Time,
            status: None,
            limit: DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

/// One show / movie / artist / ... (or one episode / track / ...) with its
/// lifetime figures (`list_media`). Excluded, merged and hidden plays are
/// left out exactly as in `media_daily`, and merged entries count under the
/// entry they are merged into.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaLibraryRow {
    pub subject_id: i64,
    pub subject_kind: SubjectKind,
    pub media_type: MediaType,
    pub name: String,
    /// For items: the group (show, artist, podcast), if it has one.
    pub group_subject_id: Option<i64>,
    pub group_name: Option<String>,
    /// Union of all playing time across sources (the same playback seen by
    /// two sources counts once); open playback up to now. For a period,
    /// `media_daily` gives the same figure as the sum of its rows.
    pub total_ms: i64,
    /// Separate sessions after merging overlaps.
    pub session_count: u64,
    /// Recorded plays (spans) from every source.
    pub play_count: u64,
    /// Views without a duration (YouTube history); never part of `total_ms`.
    pub view_count: u64,
    /// Distinct items played or viewed (episodes, tracks; 1 for an item).
    pub item_count: u64,
    pub first_played_utc_ms: Option<UtcMillis>,
    /// Latest end of playback or latest view.
    pub last_played_utc_ms: Option<UtcMillis>,
    pub playing_now: bool,
    /// Services the plays and views came from (see [`service_of`]).
    pub services: Vec<String>,
    /// Entries merged into this one (see `SubjectQuery::merged_into`).
    pub merged_count: u64,
    /// The user's status and rating (protocol 16, see [`Mark`]): only for
    /// movies and shows, `None` for every other kind.
    #[serde(default)]
    pub status: Option<MarkStatus>,
    #[serde(default)]
    pub rating: Option<u8>,
}

/// `get_media_settings` / `set_media_settings` (`[media]` in
/// `config.toml`). Applied live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaSettings {
    /// Windows media controls (browsers, Spotify, Media Player, ...).
    pub media_controls: bool,
    /// Video files opened in known local players.
    pub local_players: bool,
    /// MPC-HC / MPC-BE web interface on 127.0.0.1 (opt-in).
    pub mpc_web: bool,
    /// Its port (1024..=65535, default 13579).
    pub mpc_web_port: u16,
    /// Song covers from Windows' media controls (protocol 10). Always set
    /// in answers. Optional in `set_media_settings`: absent (a page that
    /// does not know the field) keeps the current value, so an older
    /// settings page can never switch covers off (or on) by accident.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub song_covers: Option<bool>,
}

impl MediaSettings {
    pub fn from_config(c: &crate::config::MediaConfig) -> Self {
        Self {
            media_controls: c.media_controls,
            local_players: c.local_players,
            mpc_web: c.mpc_web,
            mpc_web_port: c.mpc_web_port,
            song_covers: Some(c.song_covers),
        }
    }

    /// The config these settings ask for; an absent `song_covers` means
    /// the default (on). Use [`MediaSettings::apply_to`] for a change.
    pub fn to_config(&self) -> crate::config::MediaConfig {
        self.apply_to(&crate::config::MediaConfig::default())
    }

    /// `current` changed as these settings ask (an absent `song_covers`
    /// keeps `current.song_covers`).
    pub fn apply_to(&self, current: &crate::config::MediaConfig) -> crate::config::MediaConfig {
        crate::config::MediaConfig {
            media_controls: self.media_controls,
            local_players: self.local_players,
            mpc_web: self.mpc_web,
            mpc_web_port: self.mpc_web_port,
            song_covers: self.song_covers.unwrap_or(current.song_covers),
        }
    }
}

/// At most this many subjects per `get_song_covers` request.
pub const MAX_SONG_COVER_IDS: usize = 8;
/// Data URIs of one `song_covers` answer stay below this many bytes in
/// total (the IPC frame is 1 MiB); covers past it are listed in
/// `deferred` and must be asked for again. The first cover always fits: a
/// 512 KiB image is about 683 KiB as a data URI.
pub const SONG_COVERS_RESPONSE_BUDGET: usize = 900 * 1024;

/// `get_song_covers {subject_ids}` (protocol 10): 1..=8 `music_track`
/// subject ids; duplicates are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongCoversQuery {
    pub subject_ids: Vec<i64>,
}

/// Where a song cover came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SongCoverSource {
    /// A music app's thumbnail in Windows' media controls, kept in the
    /// database.
    Windows,
    /// The Spotify app's thumbnail: held in engine memory only (Spotify's
    /// terms forbid keeping copies of its artwork); never put it in an
    /// export.
    Spotify,
}

/// One song cover, ready for an `<img src>` (CSP `img-src 'self' data:`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongCover {
    /// `image/png` | `image/jpeg` | `image/webp` (by magic bytes).
    pub mime: String,
    /// `data:<mime>;base64,...`.
    pub data_uri: String,
    pub source: SongCoverSource,
    /// `false` for Spotify covers: show them, never export them (PNG/JPEG
    /// calendar exports, saved files).
    pub exportable: bool,
    /// The album the track was playing under when the cover was captured,
    /// as the app reported it (`None` if it named none). The cover is the
    /// art of that release: use it for an album only if the names match.
    /// A track keeps its first cover even when later played under another
    /// album.
    pub album: Option<String>,
}

/// The answer for one asked subject; `cover` is `None` when there is none
/// (or the track, its artist or the app it came from is excluded).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongCoverEntry {
    pub subject_id: i64,
    pub cover: Option<SongCover>,
}

/// `song_covers` (protocol 10). `items` keeps the order of the request
/// (without duplicates and without the deferred ids); `deferred` lists ids
/// whose cover did not fit into this answer: ask for them again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongCovers {
    pub items: Vec<SongCoverEntry>,
    pub deferred: Vec<i64>,
}

/// Something playing (or paused) right now (`media_status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaNowPlaying {
    /// `media_controls`, `command_line`, `player_web`, or (protocol 6) the
    /// media server's service: `jellyfin`, `plex`, `stremio`.
    pub detection: String,
    /// The app (`chrome.exe`, `vlc.exe`, ...), when known.
    pub app: Option<String>,
    /// Playback device reported by a media server (protocol 6).
    pub device: Option<String>,
    pub media_type: MediaType,
    /// Display name of the item (episode, movie, video, track).
    pub name: String,
    pub playing: bool,
    /// Played long enough (30 s) to be recorded.
    pub counted: bool,
    /// Playing time of the current watch before the stretch playing now.
    pub played_ms: i64,
    /// Start of the stretch playing now (`None` while paused). Played so
    /// far = `played_ms + (now - playing_since_utc_ms)`.
    pub playing_since_utc_ms: Option<UtcMillis>,
}

/// `media_status`: what the media provider sees right now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaStatus {
    /// The media provider runs. It runs whenever the engine has a media
    /// backend (always in the real engine, also with app tracking off; then
    /// only media-controls sessions are seen, no player processes).
    pub running: bool,
    /// Windows media controls are being listened to.
    pub media_controls_active: bool,
    /// Why the media controls could not be used, if they could not.
    pub media_controls_error: Option<String>,
    /// Media-controls sessions currently reported by Windows.
    pub media_sessions: u32,
    /// Running processes of known local players.
    pub players_running: u32,
    /// Result of the last MPC-HC web interface request (`None` while it is
    /// off or no MPC process runs).
    pub mpc_web_reachable: Option<bool>,
    pub now_playing: Vec<MediaNowPlaying>,
}

// ---------------------------------------------------------------- media servers (protocol 6)

/// A media server kind the user can add (`add_media_server`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaServerKind {
    Jellyfin,
    Plex,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraktStatus {
    pub signed_in: bool,
    pub syncing: bool,
    pub last_sync_utc_ms: Option<UtcMillis>,
    pub last_error: Option<String>,
    pub imported: u64,
    pub skipped: u64,
    pub history_limited: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraktSignIn {
    pub sign_in_id: i64,
    pub auth_url: String,
    pub expires_utc_ms: UtcMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraktSignInStatus {
    pub state: SpotifySignInState,
    pub message: Option<String>,
}

impl MediaServerKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            MediaServerKind::Jellyfin => "jellyfin",
            MediaServerKind::Plex => "plex",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "jellyfin" => Some(MediaServerKind::Jellyfin),
            "plex" => Some(MediaServerKind::Plex),
            _ => None,
        }
    }
}

/// Live connection state of a media server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerConnection {
    /// The server is switched off (`enabled` false).
    Off,
    /// No access token yet: sign in first.
    #[default]
    SignedOut,
    /// Connecting (or waiting before the next reconnect attempt).
    Connecting,
    /// Live updates are being received.
    Connected,
    /// The server refused the access token: sign in again.
    AuthFailed,
    /// The last attempt failed (`last_error`); retrying with backoff.
    Error,
}

/// Whether the server's play history can be imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryAvailability {
    /// Not checked yet.
    #[default]
    Unknown,
    /// Imported (Plex: always; Jellyfin: the Playback Reporting plugin).
    Available,
    /// Not available (`history_message` says why); only live playback from
    /// now on is recorded.
    Unavailable,
}

/// Figures of a server's history import.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaServerSyncCounts {
    /// Imported plays currently shown / hidden because the server no longer
    /// has them.
    pub imported: u64,
    pub hidden: u64,
    /// Last sync: plays added, hidden, shown again, skipped because live
    /// tracking already recorded them, skipped as invalid / unknown length.
    pub last_inserted: u64,
    pub last_hidden: u64,
    pub last_unhidden: u64,
    pub last_skipped_live: u64,
    pub last_skipped_invalid: u64,
}

/// One media server (`list_media_servers`, and the answer to most server
/// requests). Never contains a token or password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaServerRecord {
    pub id: i64,
    pub kind: MediaServerKind,
    pub display_name: String,
    /// The address the user entered (normalised: scheme, host, port, path
    /// prefix; no query, no user info).
    pub base_url: String,
    /// The signed-in account (Jellyfin user name, Plex user name).
    pub user_name: Option<String>,
    /// An access token is stored (encrypted for this Windows user).
    pub signed_in: bool,
    pub enabled: bool,
    pub connection: ServerConnection,
    /// Last connection error (no addresses or tokens in it).
    pub last_error: Option<String>,
    /// Sessions of the signed-in account playing right now.
    pub playing_now: u32,
    /// Live spans go to `live_source_id`, imported history to
    /// `history_source_id`.
    pub live_source_id: String,
    pub history_source_id: String,
    pub history: HistoryAvailability,
    pub history_message: Option<String>,
    /// History sync: `never`, `ok`, `error` or `guard`.
    pub sync_status: String,
    pub syncing: bool,
    pub last_sync_attempt_utc_ms: Option<UtcMillis>,
    pub last_sync_success_utc_ms: Option<UtcMillis>,
    pub last_sync_error: Option<String>,
    /// Set when a sync was held back (the server looks replaced, or it would
    /// hide many imported plays): nothing changed until
    /// `media_server_accept_changes`.
    pub pending_guard_warning: Option<String>,
    pub counts: MediaServerSyncCounts,
}

/// Result of `test_media_server` (an unauthenticated identity request).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaServerTest {
    pub reachable: bool,
    /// The server's own name / version, when it answered.
    pub server_name: Option<String>,
    pub version: Option<String>,
    /// The connection used TLS (https).
    pub tls: bool,
    pub error: Option<String>,
}

/// Answer to `plex_pin_start`: open `auth_url` in the browser (the
/// dashboard does it), then poll with `plex_pin_poll`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlexPin {
    pub server_id: i64,
    pub pin_id: i64,
    /// The code shown on plex.tv's page.
    pub code: String,
    /// `https://app.plex.tv/auth#?...` (only this prefix is ever returned).
    pub auth_url: String,
    pub expires_utc_ms: UtcMillis,
}

/// State of a Plex PIN (`plex_pin_poll`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlexPinState {
    /// Not granted yet: poll again (at most once per second).
    Waiting,
    /// Signed in: the token is stored; `server` is the updated record.
    Granted,
    /// The PIN expired or is unknown: start again.
    Expired,
    /// plex.tv or the account check failed (`message`).
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlexPinStatus {
    pub state: PlexPinState,
    pub message: Option<String>,
    pub server: Option<MediaServerRecord>,
}

/// `get_web_settings` / `set_web_settings` (`[web]` in `config.toml`).
/// Applied live.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebSettings {
    /// Record the site in front in browsers with the extension.
    pub enabled: bool,
    /// Sites never recorded, with their subdomains.
    pub never: Vec<String>,
}

impl WebSettings {
    pub fn from_config(c: &crate::config::WebConfig) -> Self {
        Self {
            enabled: c.enabled,
            never: c.never.clone(),
        }
    }

    pub fn to_config(&self) -> crate::config::WebConfig {
        crate::config::WebConfig {
            enabled: self.enabled,
            never: self.never.clone(),
        }
        .normalized()
    }
}

/// `web_status`: the browsers whose extension reported since the engine
/// started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebStatus {
    pub enabled: bool,
    pub browsers: Vec<WebBrowser>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebBrowser {
    /// Executable name (`firefox.exe`).
    pub browser: String,
    pub last_report_utc_ms: UtcMillis,
}

/// `get_stremio_settings` / `set_stremio_settings` (`[stremio]` in
/// `config.toml`). Applied live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StremioSettings {
    /// Run the local addon listener (127.0.0.1 only).
    pub enabled: bool,
    /// 1024..=65535 (default 47710).
    pub port: u16,
    /// Look titles up on Stremio's Cinemeta service (only the IMDb id is
    /// sent). Without it items are named by their IMDb id.
    pub cinemeta: bool,
    /// "Next episodes" from the user's Stremio calendar (protocol 16, ADR
    /// 0012): keep the shows Stremio sends and ask Cinemeta for their
    /// episode dates. Missing = off.
    #[serde(default)]
    pub calendar: bool,
}

impl StremioSettings {
    pub fn from_config(c: &crate::config::StremioConfig) -> Self {
        Self {
            enabled: c.enabled,
            port: c.port,
            cinemeta: c.cinemeta,
            calendar: c.calendar,
        }
    }

    pub fn to_config(self) -> crate::config::StremioConfig {
        crate::config::StremioConfig {
            enabled: self.enabled,
            port: self.port,
            cinemeta: self.cinemeta,
            calendar: self.calendar,
        }
    }
}

/// `stremio_status`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StremioStatus {
    pub enabled: bool,
    /// The listener is bound.
    pub listening: bool,
    /// `http://127.0.0.1:<port>/manifest.json`, to install in Stremio
    /// (when enabled).
    pub addon_url: Option<String>,
    /// Why the listener could not start (port in use, ...).
    pub error: Option<String>,
    pub cinemeta: bool,
    /// Player events accepted / rejected since the engine started.
    pub events_received: u64,
    pub events_rejected: u64,
    pub last_event_utc_ms: Option<UtcMillis>,
    /// `[stremio] calendar` (protocol 16).
    #[serde(default)]
    pub calendar: bool,
    /// When Stremio last sent the shows of its calendar (kept across
    /// restarts; `None` while the calendar is off or before the first one).
    #[serde(default)]
    pub calendar_received_utc_ms: Option<UtcMillis>,
    /// Shows of the calendar kept now.
    #[serde(default)]
    pub calendar_shows: u64,
    /// When Stremio last read the manifest since the engine started.
    #[serde(default)]
    pub manifest_read_utc_ms: Option<UtcMillis>,
}

// ---------------------------------------------------------------- file imports (protocol 7)

/// What an imported file is (detected from its content, ADR 0007).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportKind {
    /// Spotify "Extended streaming history" (`Streaming_History_Audio_*.json`,
    /// `Streaming_History_Video_*.json`): every play since the account began,
    /// times to the second.
    SpotifyExtended,
    /// Spotify "Account data" streaming history of the past year
    /// (`StreamingHistory_music_*.json`, `StreamingHistory_podcast_*.json`):
    /// end times to the minute.
    SpotifyAccount,
    /// Google Takeout YouTube / YouTube Music watch history
    /// (`watch-history.json`): views without durations.
    Youtube,
}

impl ImportKind {
    pub const ALL: &'static [ImportKind] = &[
        ImportKind::SpotifyExtended,
        ImportKind::SpotifyAccount,
        ImportKind::Youtube,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            ImportKind::SpotifyExtended => "spotify_extended",
            ImportKind::SpotifyAccount => "spotify_account",
            ImportKind::Youtube => "youtube",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.as_str() == s)
    }
}

/// What the user says the file is (`import_file.kind`); `auto` detects it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportHint {
    #[default]
    Auto,
    Spotify,
    Youtube,
}

/// Lifecycle of an import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportState {
    /// Reading / writing now (see `progress`).
    Running,
    /// Finished.
    Done,
    /// Finished, but hiding earlier imported plays that are missing from this
    /// file was held back by the mass-change guard (`message`); apply with
    /// `import_accept_changes`.
    Guard,
    /// The file was refused or reading it failed (`message`). Plays written
    /// before a failure in the write phase stay until the import is removed.
    Failed,
    /// Cancelled by the user or by the engine stopping; as `failed`.
    Cancelled,
}

impl ImportState {
    pub const fn as_str(self) -> &'static str {
        match self {
            ImportState::Running => "running",
            ImportState::Done => "done",
            ImportState::Guard => "guard",
            ImportState::Failed => "failed",
            ImportState::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [
            ImportState::Running,
            ImportState::Done,
            ImportState::Guard,
            ImportState::Failed,
            ImportState::Cancelled,
        ]
        .into_iter()
        .find(|k| k.as_str() == s)
    }
}

/// Figures of one import (plays for Spotify, views for YouTube).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportCounts {
    /// Entries read from the file.
    pub entries: u64,
    /// Plays / views of this file now in the database (`inserted` +
    /// `already_present`).
    pub imported: u64,
    /// New plays / views stored by this import.
    pub inserted: u64,
    /// Already stored by an earlier import (same play, or the same play in
    /// the other Spotify format).
    pub already_present: u64,
    /// Played less than 30 s (Spotify; same rule as live media tracking).
    pub skipped_short: u64,
    /// Played in a Spotify private session (`incognito_mode`).
    pub skipped_private: u64,
    /// Already recorded live on this PC (Windows media controls).
    pub skipped_live: u64,
    /// YouTube ads ("From Google Ads").
    pub skipped_ads: u64,
    /// Removed / private videos, entries without a title.
    pub skipped_removed: u64,
    /// Anything else not imported: other entry types (searches, the other
    /// format), bad times, names failing the privacy checks.
    pub skipped_other: u64,
    /// Plays of earlier imports of the same kind hidden because this (newer)
    /// file covers their time but no longer contains them.
    pub hidden: u64,
    /// Hidden plays shown again because this file contains them.
    pub unhidden: u64,
    /// Plays that would be hidden, held back by the guard (`state: guard`).
    pub pending_hide: u64,
    /// (protocol 8) Last.fm plays hidden because this file has the same play
    /// (Spotify wins over Last.fm); shown again when the import is removed.
    #[serde(default)]
    pub replaced_lastfm: u64,
}

/// Phase of a running import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportPhase {
    /// Reading the whole file once to validate it (nothing written yet).
    Checking,
    /// Reading it again and writing plays in batches.
    Writing,
    /// Mirror step (hiding plays missing from a newer file).
    Finishing,
}

/// Progress of a running import (`bytes_*` of the decompressed JSON).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportProgress {
    pub phase: ImportPhase,
    pub bytes_done: u64,
    pub bytes_total: u64,
    pub entries_done: u64,
}

/// One file import (`import_file`, `import_status`, `list_imports`). The
/// file's path and name are never stored or returned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportRecord {
    pub id: i64,
    /// `None` until the file's content was recognised.
    pub kind: Option<ImportKind>,
    pub state: ImportState,
    pub started_utc_ms: UtcMillis,
    pub finished_utc_ms: Option<UtcMillis>,
    /// Time span of the file's plays / views (first start .. last end).
    pub window_from_utc_ms: Option<UtcMillis>,
    pub window_to_utc_ms: Option<UtcMillis>,
    pub counts: ImportCounts,
    /// Why it failed, the guard's warning, or a note.
    pub message: Option<String>,
    /// A complete export (a ZIP with all history files of its kind): only such
    /// imports hide earlier plays missing from them. A single JSON file only
    /// adds (alse).
    pub mirror: bool,
    /// While `running`.
    pub progress: Option<ImportProgress>,
}

/// Parameters of `media_views_daily` (protocol 7): YouTube views per local
/// day for days overlapping `[from_ms, to_ms)` (at most 400 days).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaViewsDailyQuery {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    /// Only this group (video, artist) or item.
    #[serde(default)]
    pub subject_id: Option<i64>,
    /// Only these media types (`video`, `music`); empty = all.
    #[serde(default)]
    pub media_types: Vec<MediaType>,
}

/// Views of one video / artist on one local day (`media_views_daily`).
/// Views have no duration and are never part of any time total.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaViewDayRow {
    /// `YYYY-MM-DD` in the view's local time.
    pub local_date: String,
    pub media_type: MediaType,
    /// The group subject (a `video`, or the `artist` of a YouTube Music track).
    pub subject_id: i64,
    pub subject_kind: SubjectKind,
    pub name: String,
    pub view_count: u64,
    /// Distinct items viewed (videos, tracks).
    pub item_count: u64,
    /// `youtube`.
    pub services: Vec<String>,
    /// Channel names of the views, when known.
    pub channels: Vec<String>,
}

/// Result of `media_views_daily`: newest day first, then most views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaViewsDaily {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    pub rows: Vec<MediaViewDayRow>,
    /// More rows existed than [`MAX_MEDIA_DAY_ROWS`].
    pub truncated: bool,
}

// ---------------------------------------------------------------- music services (protocol 8)

/// A live music service account (`add_music_service`, ADR 0008).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MusicServiceKind {
    /// Spotify Web API (recently played), through the user's own Spotify
    /// developer app (Client ID) and a PKCE sign-in.
    Spotify,
    /// Last.fm scrobbles (`user.getRecentTracks`), with the user's own API key.
    Lastfm,
}

impl MusicServiceKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            MusicServiceKind::Spotify => "spotify",
            MusicServiceKind::Lastfm => "lastfm",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "spotify" => Some(MusicServiceKind::Spotify),
            "lastfm" => Some(MusicServiceKind::Lastfm),
            _ => None,
        }
    }
}

/// What a music service account is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MusicServiceState {
    /// Switched off (`enabled` false).
    Off,
    /// Spotify: not signed in yet (no token). Last.fm: no API key.
    #[default]
    SignedOut,
    /// Waiting for the next sync (`next_sync_utc_ms`).
    Idle,
    /// A sync (or the Last.fm backfill) is running.
    Syncing,
    /// The service refused the token / API key (`last_error`). Spotify: sign
    /// in again; Last.fm: enter the API key again.
    AuthFailed,
    /// The last sync failed (`last_error`); retried at the next sync.
    Error,
    /// Rate limit or quota reached; waiting until `rate_limited_until_utc_ms`.
    RateLimited,
    /// Last.fm: the stored Last.fm data reached the usage cap
    /// (`stored_bytes` / `cap_bytes`); nothing more is imported.
    Capped,
}

/// Figures of a music service's imports.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicSyncCounts {
    /// Plays of this account stored (shown or hidden).
    pub imported: u64,
    /// Last sync: plays added; already stored; skipped because live tracking
    /// on this PC recorded them; skipped because another service (Spotify
    /// import / Spotify live / another Last.fm account) has the same play;
    /// Last.fm plays hidden because this Spotify play replaces them; shorter
    /// than 30 s; invalid.
    pub last_inserted: u64,
    pub last_already_present: u64,
    pub last_skipped_live: u64,
    pub last_skipped_duplicate: u64,
    pub last_replaced: u64,
    pub last_skipped_short: u64,
    pub last_skipped_invalid: u64,
    /// Last.fm track lengths looked up (track.getInfo) since the engine started.
    pub lengths_looked_up: u64,
}

/// Progress of the one-time Last.fm full-history backfill.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicBackfill {
    pub done: bool,
    /// Pages of 200 scrobbles read so far / reported by Last.fm.
    pub pages_done: u32,
    pub pages_total: Option<u32>,
    /// Scrobbles Last.fm reported for the backfill window.
    pub scrobbles_total: Option<u64>,
}

/// What Last.fm reports as playing now (not stored until it becomes a dated
/// scrobble).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicNowPlaying {
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
    /// When 2LogIt first saw it playing.
    pub seen_since_utc_ms: UtcMillis,
}

/// One music service account (`list_music_services` and most answers).
/// Never contains a token or API key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicServiceRecord {
    pub id: i64,
    pub kind: MusicServiceKind,
    pub display_name: String,
    /// Spotify: the Client ID of the user's Spotify app (public).
    pub client_id: Option<String>,
    /// Last.fm: the profile name.
    pub username: Option<String>,
    /// Spotify: the signed-in account's display name.
    pub account_name: Option<String>,
    /// Spotify: a token is stored; Last.fm: an API key is stored (both
    /// encrypted for this Windows user).
    pub signed_in: bool,
    pub enabled: bool,
    pub state: MusicServiceState,
    /// Last error (no tokens, keys or user names in it).
    pub last_error: Option<String>,
    /// Plays go to this source (`spotify.live.<id>` / `lastfm.<id>`).
    pub source_id: String,
    /// Spotify: the redirect URI to register in the Spotify app (exactly).
    pub redirect_uri: Option<String>,
    pub syncing: bool,
    pub last_sync_attempt_utc_ms: Option<UtcMillis>,
    pub last_sync_success_utc_ms: Option<UtcMillis>,
    /// When the next automatic sync is due (every 30 min).
    pub next_sync_utc_ms: Option<UtcMillis>,
    /// Rate limit / quota: no request before this time.
    pub rate_limited_until_utc_ms: Option<UtcMillis>,
    /// Spotify answered 429 with `QUOTA_EXCEEDED` (the developer app's quota).
    pub quota_exceeded: bool,
    /// Last.fm: the full-history backfill.
    pub backfill: Option<MusicBackfill>,
    /// Last.fm: estimated bytes of stored Last.fm data (all accounts) and the
    /// cap (Last.fm's API terms allow at most 100 MB; 2LogIt stops at 90 MB).
    pub stored_bytes: Option<u64>,
    pub cap_bytes: Option<u64>,
    pub counts: MusicSyncCounts,
    /// Last.fm: the track playing now, if any.
    pub now_playing: Option<MusicNowPlaying>,
}

/// Answer to `spotify_sign_in_start`: open `auth_url` in the browser (the
/// dashboard does it), then poll `spotify_sign_in_poll`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotifySignIn {
    pub service_id: i64,
    pub sign_in_id: i64,
    /// `https://accounts.spotify.com/authorize?...` (only this prefix).
    pub auth_url: String,
    /// The redirect URI used (`http://127.0.0.1:<port>/2logit/spotify/callback`).
    pub redirect_uri: String,
    pub expires_utc_ms: UtcMillis,
}

/// State of a Spotify sign-in (`spotify_sign_in_poll`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpotifySignInState {
    /// Waiting for the browser (poll again in 1-2 s).
    Waiting,
    /// Signed in: tokens stored; `service` is the updated record.
    Granted,
    /// The user declined on Spotify's page.
    Denied,
    /// No answer within 5 minutes, or unknown sign-in: start again.
    Expired,
    /// The code exchange or the account check failed (`message`).
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpotifySignInStatus {
    pub state: SpotifySignInState,
    pub message: Option<String>,
    pub service: Option<MusicServiceRecord>,
}

/// Result of `test_music_service`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MusicServiceTest {
    pub ok: bool,
    /// Spotify: the account's display name; Last.fm: the profile name.
    pub account_name: Option<String>,
    pub error: Option<String>,
}

// ---------------------------------------------------------------- statuses, books, next episodes (protocol 16)

/// The user's status of a movie, show, game or book (ADR 0012). Never
/// guessed: only what the user set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkStatus {
    Planned,
    InProgress,
    Finished,
    OnHold,
    Dropped,
}

impl MarkStatus {
    pub const ALL: &'static [MarkStatus] = &[
        MarkStatus::Planned,
        MarkStatus::InProgress,
        MarkStatus::Finished,
        MarkStatus::OnHold,
        MarkStatus::Dropped,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            MarkStatus::Planned => "planned",
            MarkStatus::InProgress => "in_progress",
            MarkStatus::Finished => "finished",
            MarkStatus::OnHold => "on_hold",
            MarkStatus::Dropped => "dropped",
        }
    }

    pub fn parse(s: &str) -> Option<MarkStatus> {
        MarkStatus::ALL.iter().copied().find(|m| m.as_str() == s)
    }
}

/// Ratings are 1 to 10 (shown as five stars with halves).
pub const RATING_RANGE: std::ops::RangeInclusive<u8> = 1..=10;

/// Check an optional rating.
pub fn check_rating(rating: Option<u8>) -> Result<(), ValidationError> {
    match rating {
        Some(r) if !RATING_RANGE.contains(&r) => Err(ValidationError::new(
            "rating",
            format!(
                "must be between {} and {}",
                RATING_RANGE.start(),
                RATING_RANGE.end()
            ),
        )),
        _ => Ok(()),
    }
}

/// The subject kinds that can have a [`Mark`].
pub const MARKABLE_KINDS: &[SubjectKind] =
    &[SubjectKind::Movie, SubjectKind::TvShow, SubjectKind::Game];

/// Answer to `set_mark`: the mark of `subject_id` (the subject the entry
/// counts under when it is merged, ADR 0011) after the change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub subject_id: i64,
    pub status: Option<MarkStatus>,
    pub rating: Option<u8>,
    pub updated_utc_ms: UtcMillis,
}

/// At most this many books are kept.
pub const MAX_BOOKS: u64 = 20_000;
/// Longest title and author (characters).
pub const MAX_BOOK_TEXT: usize = 200;
/// Largest page count.
pub const MAX_BOOK_PAGES: u32 = 100_000;

/// A book the user entered (ADR 0012). Books are not subjects and have no
/// time, so they never count in a total.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    pub id: i64,
    pub title: String,
    /// May be empty.
    pub author: String,
    pub status: Option<MarkStatus>,
    pub rating: Option<u8>,
    pub pages: Option<u32>,
    /// The page the user is on.
    pub page: Option<u32>,
    /// `YYYY-MM-DD`.
    pub started_date: Option<String>,
    pub finished_date: Option<String>,
    /// Open Library work (`/works/OL123W`), when the book was found there.
    pub open_library_key: Option<String>,
    /// Open Library cover id.
    pub cover_id: Option<i64>,
    pub created_utc_ms: UtcMillis,
    pub updated_utc_ms: UtcMillis,
}

/// `save_book`'s `book`: what the user entered. See [`BookInput::validated`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookInput {
    pub title: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub status: Option<MarkStatus>,
    #[serde(default)]
    pub rating: Option<u8>,
    #[serde(default)]
    pub pages: Option<u32>,
    #[serde(default)]
    pub page: Option<u32>,
    #[serde(default)]
    pub started_date: Option<String>,
    #[serde(default)]
    pub finished_date: Option<String>,
    #[serde(default)]
    pub open_library_key: Option<String>,
    #[serde(default)]
    pub cover_id: Option<i64>,
}

/// `YYYY-MM-DD` of a real date (years 1000 to 9999).
pub fn is_valid_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    let num = |r: std::ops::Range<usize>| -> Option<u32> {
        let part = &s[r];
        part.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| part.parse().ok())
            .flatten()
    };
    let (Some(y), Some(m), Some(d)) = (num(0..4), num(5..7), num(8..10)) else {
        return false;
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    (1000..=9999).contains(&y) && (1..=days).contains(&d)
}

/// `/works/OL<digits>W`.
pub fn is_open_library_work(s: &str) -> bool {
    s.strip_prefix("/works/OL")
        .and_then(|r| r.strip_suffix('W'))
        .is_some_and(|digits| {
            (1..=12).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
        })
}

impl BookInput {
    /// The input trimmed and checked: title 1 to 200 characters, author up
    /// to 200 (may be empty), no control characters, rating 1 to 10, pages
    /// and page 0 to 100,000 with `page <= pages` when both are known, real
    /// `YYYY-MM-DD` dates with the finish not before the start, an Open
    /// Library work key and a positive cover id. Empty optional texts count
    /// as missing.
    pub fn validated(&self) -> Result<BookInput, ValidationError> {
        fn text(what: &'static str, s: &str, min: usize) -> Result<String, ValidationError> {
            let t = s.trim();
            let n = t.chars().count();
            if n < min || n > MAX_BOOK_TEXT {
                return Err(ValidationError::new(
                    what,
                    format!("must be {min} to {MAX_BOOK_TEXT} characters"),
                ));
            }
            if t.chars().any(char::is_control) {
                return Err(ValidationError::new(
                    what,
                    "must not contain control characters",
                ));
            }
            Ok(t.to_owned())
        }
        let optional = |s: &Option<String>| {
            s.as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
        };
        let title = text("title", &self.title, 1)?;
        let author = text("author", &self.author, 0)?;
        check_rating(self.rating)?;
        for (what, n) in [("pages", self.pages), ("page", self.page)] {
            if n.is_some_and(|n| n > MAX_BOOK_PAGES) {
                return Err(ValidationError::new(
                    what,
                    format!("must be between 0 and {MAX_BOOK_PAGES}"),
                ));
            }
        }
        if let (Some(page), Some(pages)) = (self.page, self.pages) {
            if page > pages {
                return Err(ValidationError::new("page", "is past the last page"));
            }
        }
        let started = optional(&self.started_date);
        let finished = optional(&self.finished_date);
        for (what, d) in [("started_date", &started), ("finished_date", &finished)] {
            if d.as_deref().is_some_and(|d| !is_valid_date(d)) {
                return Err(ValidationError::new(what, "must be a date as YYYY-MM-DD"));
            }
        }
        if let (Some(s), Some(f)) = (&started, &finished) {
            if f < s {
                return Err(ValidationError::new("finished_date", "is before the start"));
            }
        }
        let key = optional(&self.open_library_key);
        if key.as_deref().is_some_and(|k| !is_open_library_work(k)) {
            return Err(ValidationError::new(
                "open_library_key",
                "must be an Open Library work such as /works/OL123W",
            ));
        }
        if self.cover_id.is_some_and(|c| c <= 0) {
            return Err(ValidationError::new(
                "cover_id",
                "must be a positive number",
            ));
        }
        Ok(BookInput {
            title,
            author,
            status: self.status,
            rating: self.rating,
            pages: self.pages,
            page: self.page,
            started_date: started,
            finished_date: finished,
            open_library_key: key,
            cover_id: self.cover_id,
        })
    }
}

/// Order of `list_books`. Ties go by title, then id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BookSort {
    /// Most recently changed first.
    #[default]
    Updated,
    /// By title, A to Z.
    Title,
    /// By author, A to Z.
    Author,
    /// Highest rating first, unrated last.
    Rating,
}

/// Parameters of `list_books`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookQuery {
    #[serde(default)]
    pub status: Option<MarkStatus>,
    /// Case-insensitive part of the title or author.
    #[serde(default)]
    pub search: Option<String>,
    #[serde(default)]
    pub sort: BookSort,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u64,
}

impl Default for BookQuery {
    fn default() -> Self {
        Self {
            status: None,
            search: None,
            sort: BookSort::Updated,
            limit: DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

/// `tt` and 1 to 10 digits.
pub fn is_imdb_id(s: &str) -> bool {
    s.strip_prefix("tt").is_some_and(|digits| {
        (1..=10).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

/// Parameters of `list_letterboxd`: the finished movies the user has
/// (`sent`) or has not said are on Letterboxd, last watched first. At most
/// [`LETTERBOXD_FILE_PAGE`] per page, so an answer fits in a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterboxdQuery {
    #[serde(default)]
    pub sent: bool,
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u64,
}

impl Default for LetterboxdQuery {
    fn default() -> Self {
        Self {
            sent: false,
            limit: DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

/// A finished movie with what Letterboxd's import file needs (ADR 0014).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterboxdMovie {
    pub subject_id: i64,
    /// Other entries of the same movie (not merged), counted in here.
    pub duplicate_ids: Vec<i64>,
    /// Without the year when it is known.
    pub title: String,
    pub year: Option<u16>,
    /// Only when it is certain.
    pub imdb_id: Option<String>,
    pub rating: Option<u8>,
    /// When the last sitting began.
    pub last_watched_utc_ms: Option<UtcMillis>,
    /// When each sitting began, with the days from Letterboxd; oldest first,
    /// at most [`MAX_LETTERBOXD_DATES`] (the newest).
    pub watched_utc_ms: Vec<UtcMillis>,
    pub sent_utc_ms: Option<UtcMillis>,
}

/// Movies per page of a Letterboxd export, and the most imported at once.
pub const LETTERBOXD_FILE_PAGE: usize = 200;
/// Most days kept per movie (the newest).
pub const MAX_LETTERBOXD_DATES: usize = 200;

/// A movie of a Letterboxd export file (ADR 0014).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterboxdFileMovie {
    pub title: String,
    #[serde(default)]
    pub year: Option<u16>,
    #[serde(default)]
    pub rating: Option<u8>,
    /// The days watched, `YYYY-MM-DD`, oldest first.
    #[serde(default)]
    pub dates: Vec<String>,
    /// `false`: only on the watchlist.
    pub watched: bool,
}

impl LetterboxdFileMovie {
    pub fn validate(&self) -> Result<(), ValidationError> {
        check_rating(self.rating)?;
        if self.title.trim().is_empty() || self.title.len() > 1024 {
            return Err(ValidationError::new("title", "is empty or too long"));
        }
        if self.year.is_some_and(|y| !(1000..=9999).contains(&y)) {
            return Err(ValidationError::new("year", "is not valid"));
        }
        if self.dates.len() > MAX_LETTERBOXD_DATES || !self.dates.iter().all(|d| is_valid_date(d)) {
            return Err(ValidationError::new("dates", "are not valid"));
        }
        Ok(())
    }
}

/// Entries per page of a list file, and the most imported at once.
pub const LIST_FILE_PAGE: usize = 200;

/// A site whose list can be imported from a file (ADR 0015).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListSource {
    Imdb,
    Tvtime,
    Myanimelist,
    Goodreads,
}

impl ListSource {
    pub const ALL: &'static [ListSource] = &[
        ListSource::Imdb,
        ListSource::Tvtime,
        ListSource::Myanimelist,
        ListSource::Goodreads,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ListSource::Imdb => "imdb",
            ListSource::Tvtime => "tvtime",
            ListSource::Myanimelist => "myanimelist",
            ListSource::Goodreads => "goodreads",
        }
    }

    pub fn parse(s: &str) -> Option<ListSource> {
        ListSource::ALL.iter().copied().find(|l| l.as_str() == s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListItemKind {
    Movie,
    Show,
    Book,
}

/// An entry of a list file, as the user picks it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListFileItem {
    /// The site's id; `import_list` takes it.
    pub key: String,
    pub kind: ListItemKind,
    pub title: String,
    pub year: Option<u16>,
    /// Empty when it is not a book, or not known.
    pub author: String,
    pub status: Option<MarkStatus>,
    pub rating: Option<u8>,
    /// Days watched or read (IMDb: rated or added), oldest first; the newest
    /// 100.
    pub dates: Vec<String>,
    /// Episodes watched, of `total`.
    pub episodes: Option<u32>,
    pub total: Option<u32>,
}

/// One page of a list file. `skipped`: entries with no place here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListFile {
    pub items: Vec<ListFileItem>,
    pub total: u64,
    pub offset: u64,
    pub skipped: u64,
}

/// What imported lists say about a movie or show.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedTitle {
    pub progress: Vec<ImportedProgress>,
    pub episodes: Vec<ImportedEpisode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedProgress {
    pub source: ListSource,
    pub watched: u32,
    pub total: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedEpisode {
    pub season: u32,
    pub episode: u32,
    /// The last time; `None`: not known.
    pub watched_utc_ms: Option<UtcMillis>,
}

/// Result of `import_letterboxd` and `import_list`, in entries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LetterboxdImported {
    /// Not known here before.
    pub added: u64,
    /// Known, with something new.
    pub updated: u64,
    pub unchanged: u64,
}

/// Longest range of `list_next_episodes` (days).
pub const MAX_NEXT_EPISODES_DAYS: i64 = 400;

/// Parameters of `list_next_episodes`: episodes released in
/// `[from_ms, to_ms)` (at most 400 days), oldest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextEpisodesQuery {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
    /// Only the first episode of each show in the range, so that shows with
    /// many episodes do not use up `limit`.
    #[serde(default)]
    pub first_per_show: bool,
    #[serde(default = "default_limit")]
    pub limit: u32,
}

/// One episode of a show of the user's Stremio calendar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextEpisode {
    pub imdb_id: String,
    /// Cinemeta's name of the show (the IMDb id until it is known).
    pub show_name: String,
    /// The recorded show with the same `imdb:` key or the same name, as
    /// the entry it counts under (ADR 0011); `None` if there is none.
    pub show_subject_id: Option<i64>,
    pub season: u32,
    pub episode: u32,
    pub title: Option<String>,
    pub released_utc_ms: UtcMillis,
}

/// Answer to `list_next_episodes`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NextEpisodes {
    pub items: Vec<NextEpisode>,
    /// Shows of the calendar kept now.
    pub show_count: u64,
    /// When Stremio last sent its calendar.
    pub received_utc_ms: Option<UtcMillis>,
    /// When Cinemeta's dates were last fetched.
    pub fetched_utc_ms: Option<UtcMillis>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_and_book_wire_forms() {
        for s in MarkStatus::ALL {
            assert_eq!(
                serde_json::to_string(s).unwrap(),
                format!("\"{}\"", s.as_str())
            );
            assert_eq!(MarkStatus::parse(s.as_str()), Some(*s));
        }
        assert_eq!(MarkStatus::parse("watching"), None);
        assert!(check_rating(None).is_ok() && check_rating(Some(10)).is_ok());
        assert!(check_rating(Some(0)).is_err() && check_rating(Some(11)).is_err());
        let q: BookQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(q, BookQuery::default());
        let q: BookQuery =
            serde_json::from_str(r#"{"status":"on_hold","sort":"rating","limit":50}"#).unwrap();
        assert_eq!(
            (q.status, q.sort, q.limit),
            (Some(MarkStatus::OnHold), BookSort::Rating, 50)
        );
        let q: GameQuery = serde_json::from_str(r#"{"status":"planned"}"#).unwrap();
        assert_eq!(q.status, Some(MarkStatus::Planned));
        let q: MediaLibraryQuery = serde_json::from_str(r#"{"status":"dropped"}"#).unwrap();
        assert_eq!(q.status, Some(MarkStatus::Dropped));
        // Older pages send no `calendar`.
        let s: StremioSettings =
            serde_json::from_str(r#"{"enabled":true,"port":47710,"cinemeta":false}"#).unwrap();
        assert!(!s.calendar);
        let b: BookInput = serde_json::from_str(r#"{"title":"Dune"}"#).unwrap();
        assert_eq!(b.validated().unwrap().author, "");
    }

    #[test]
    fn book_input_rules() {
        let ok = BookInput {
            title: "  Dune ".into(),
            author: " Frank Herbert ".into(),
            rating: Some(9),
            pages: Some(412),
            page: Some(412),
            started_date: Some("2024-02-29".into()),
            finished_date: Some("2024-02-29".into()),
            open_library_key: Some("/works/OL893415W".into()),
            cover_id: Some(1),
            ..BookInput::default()
        };
        let v = ok.validated().unwrap();
        assert_eq!(
            (v.title.as_str(), v.author.as_str()),
            ("Dune", "Frank Herbert")
        );
        let blank = BookInput {
            started_date: Some("  ".into()),
            open_library_key: Some(String::new()),
            ..ok.clone()
        };
        let v = blank.validated().unwrap();
        assert_eq!((v.started_date, v.open_library_key), (None, None));
        let bad: Vec<BookInput> = vec![
            BookInput {
                title: "  ".into(),
                ..ok.clone()
            },
            BookInput {
                title: "x".repeat(201),
                ..ok.clone()
            },
            BookInput {
                title: "a\u{7}b".into(),
                ..ok.clone()
            },
            BookInput {
                author: "y".repeat(201),
                ..ok.clone()
            },
            BookInput {
                rating: Some(0),
                ..ok.clone()
            },
            BookInput {
                rating: Some(11),
                ..ok.clone()
            },
            BookInput {
                pages: Some(100_001),
                page: None,
                ..ok.clone()
            },
            BookInput {
                page: Some(413),
                ..ok.clone()
            },
            BookInput {
                started_date: Some("2023-02-29".into()),
                ..ok.clone()
            },
            BookInput {
                started_date: Some("2024-2-1".into()),
                ..ok.clone()
            },
            BookInput {
                finished_date: Some("2024-02-28".into()),
                ..ok.clone()
            },
            BookInput {
                open_library_key: Some("/books/OL1M".into()),
                ..ok.clone()
            },
            BookInput {
                open_library_key: Some("/works/OLW".into()),
                ..ok.clone()
            },
            BookInput {
                open_library_key: Some("/works/OL1W/x".into()),
                ..ok.clone()
            },
            BookInput {
                cover_id: Some(0),
                ..ok.clone()
            },
        ];
        for b in bad {
            assert!(b.validated().is_err(), "{b:?}");
        }
        assert!(is_valid_date("2000-02-29") && !is_valid_date("1900-02-29"));
        assert!(!is_valid_date("2024-13-01") && !is_valid_date("2024-04-31"));
    }

    #[test]
    fn music_wire_forms() {
        assert_eq!(
            serde_json::to_string(&MusicServiceKind::Lastfm).unwrap(),
            "\"lastfm\""
        );
        assert_eq!(
            MusicServiceKind::parse("spotify"),
            Some(MusicServiceKind::Spotify)
        );
        assert_eq!(
            serde_json::to_string(&MusicServiceState::RateLimited).unwrap(),
            "\"rate_limited\""
        );
        assert_eq!(
            serde_json::to_string(&SpotifySignInState::Denied).unwrap(),
            "\"denied\""
        );
    }

    #[test]
    fn import_wire_forms() {
        assert_eq!(
            serde_json::to_string(&ImportKind::SpotifyExtended).unwrap(),
            "\"spotify_extended\""
        );
        for k in ImportKind::ALL {
            assert_eq!(ImportKind::parse(k.as_str()), Some(*k));
        }
        assert_eq!(ImportState::parse("guard"), Some(ImportState::Guard));
        assert_eq!(ImportState::parse("x"), None);
        let h: ImportHint = serde_json::from_str("\"youtube\"").unwrap();
        assert_eq!(h, ImportHint::Youtube);
        assert_eq!(ImportHint::default(), ImportHint::Auto);
        let q: MediaViewsDailyQuery = serde_json::from_str(r#"{"from_ms":0,"to_ms":1}"#).unwrap();
        assert!(q.media_types.is_empty() && q.subject_id.is_none());
    }

    #[test]
    fn media_wire_forms() {
        let q: MediaDailyQuery =
            serde_json::from_str(r#"{"from_ms":0,"to_ms":5,"media_types":["show","music"]}"#)
                .unwrap();
        assert_eq!(q.media_types, [MediaType::Show, MediaType::Music]);
        assert_eq!(q.subject_id, None);
        let q: MediaDailyQuery = serde_json::from_str(r#"{"from_ms":0,"to_ms":5}"#).unwrap();
        assert!(q.media_types.is_empty());
        let q: MediaSessionsQuery =
            serde_json::from_str(r#"{"subject_id":3,"from_ms":0,"to_ms":5}"#).unwrap();
        assert_eq!((q.limit, q.offset), (DEFAULT_PAGE_LIMIT, 0));
        for t in MediaType::ALL {
            assert_eq!(
                serde_json::to_string(t).unwrap(),
                format!("\"{}\"", t.as_str())
            );
        }
        let s = MediaSettings::from_config(&crate::config::MediaConfig::default());
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"media_controls":true,"local_players":true,"mpc_web":false,"mpc_web_port":13579,"song_covers":true}"#
        );
        assert_eq!(s.to_config(), crate::config::MediaConfig::default());
        // A page that does not know `song_covers` keeps the current value.
        let old: MediaSettings = serde_json::from_str(
            r#"{"media_controls":true,"local_players":true,"mpc_web":false,"mpc_web_port":13579}"#,
        )
        .unwrap();
        assert_eq!(old.song_covers, None);
        let off = crate::config::MediaConfig {
            song_covers: false,
            ..crate::config::MediaConfig::default()
        };
        assert!(!old.apply_to(&off).song_covers);
        assert!(
            old.apply_to(&crate::config::MediaConfig::default())
                .song_covers
        );
        let explicit = MediaSettings {
            song_covers: Some(false),
            ..old.clone()
        };
        assert!(
            !explicit
                .apply_to(&crate::config::MediaConfig::default())
                .song_covers
        );
        let cover = SongCovers {
            items: vec![SongCoverEntry {
                subject_id: 4,
                cover: Some(SongCover {
                    mime: "image/png".into(),
                    data_uri: "data:image/png;base64,AA==".into(),
                    source: SongCoverSource::Spotify,
                    exportable: false,
                    album: Some("Album".into()),
                }),
            }],
            deferred: vec![5],
        };
        assert_eq!(
            serde_json::to_string(&cover).unwrap(),
            r#"{"items":[{"subject_id":4,"cover":{"mime":"image/png","data_uri":"data:image/png;base64,AA==","source":"spotify","exportable":false,"album":"Album"}}],"deferred":[5]}"#
        );
    }

    #[test]
    fn game_wire_forms() {
        let a: CandidateAnswer =
            serde_json::from_str(r#"{"kind":"game","name":"Elden Ring"}"#).unwrap();
        assert_eq!(
            a,
            CandidateAnswer::Game {
                name: "Elden Ring".into()
            }
        );
        assert_eq!(
            serde_json::to_string(&CandidateAnswer::NotGame).unwrap(),
            r#"{"kind":"not_game"}"#
        );
        assert_eq!(
            serde_json::to_string(&CandidateAnswer::SameAs { game_subject_id: 4 }).unwrap(),
            r#"{"kind":"same_as","game_subject_id":4}"#
        );
        assert_eq!(
            serde_json::to_string(&GameSignal::GameFolder).unwrap(),
            "\"game_folder\""
        );
        let s = GamesSettings {
            source: crate::config::GameSource::Gamelobby,
        };
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"source":"gamelobby"}"#
        );
        let q: GameQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(q, GameQuery::default());
    }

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

    #[test]
    fn merge_and_library_wire_forms() {
        let edit: HistoryEdit =
            serde_json::from_str(r#"{"action":"merge","subject_id":3,"into_subject_id":4}"#)
                .unwrap();
        assert_eq!(
            edit,
            HistoryEdit::Merge {
                subject_id: 3,
                into_subject_id: 4
            }
        );
        let edit: HistoryEdit =
            serde_json::from_str(r#"{"action":"separate","subject_id":3}"#).unwrap();
        assert_eq!(edit, HistoryEdit::Separate { subject_id: 3 });
        let q: SubjectQuery = serde_json::from_str(r#"{"merged_into":4}"#).unwrap();
        assert_eq!(q.merged_into, Some(4));
        let q: MediaLibraryQuery = serde_json::from_str("{}").unwrap();
        assert_eq!(q, MediaLibraryQuery::default());
        let q: MediaLibraryQuery = serde_json::from_str(
            r#"{"media_types":["show"],"level":"item","sort":"last_played","search":"x"}"#,
        )
        .unwrap();
        assert_eq!(
            (q.level, q.sort, q.media_types),
            (
                MediaLevel::Item,
                MediaSort::LastPlayed,
                vec![MediaType::Show]
            )
        );
    }

    #[test]
    fn mergeable_kinds_are_symmetric() {
        for kind in SubjectKind::ALL {
            assert!(mergeable_kinds(*kind).contains(kind));
            for other in mergeable_kinds(*kind) {
                assert!(mergeable_kinds(*other).contains(kind), "{kind} {other}");
            }
        }
        assert!(!mergeable_kinds(SubjectKind::TvShow).contains(&SubjectKind::Movie));
    }
}
