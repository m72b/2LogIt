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
    #[serde(default = "default_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u64,
}

impl Default for GameQuery {
    fn default() -> Self {
        Self {
            search: None,
            limit: DEFAULT_PAGE_LIMIT,
            offset: 0,
        }
    }
}

/// One game with its lifetime figures (`list_games`), most recently
/// played first. All durations are unions over the game's sessions from
/// every source, so play recorded by both Game Lobby and the engine counts
/// once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameSummary {
    pub subject_id: i64,
    pub name: String,
    /// `steam:620`, `gog:...`, `gamelobby:<id>` (Game Lobby) or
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

/// Figures of the Game Lobby import.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameLobbyCounts {
    /// Imported sessions currently shown (not hidden because they were
    /// changed or deleted in Game Lobby).
    pub imported_sessions: u64,
    /// Imported sessions hidden because Game Lobby changed or deleted them.
    pub hidden_sessions: u64,
    /// Games that have imported sessions.
    pub games: u64,
    /// Last sync: sessions added, hidden, shown again, still running in
    /// Game Lobby (skipped until they end), and invalid rows skipped.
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
    /// Game Lobby's library database exists on this PC.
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
    /// Set when a sync would have hidden many sessions or the Game Lobby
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
}

impl MediaType {
    pub const ALL: &'static [MediaType] = &[
        MediaType::Show,
        MediaType::Movie,
        MediaType::Video,
        MediaType::Music,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            MediaType::Show => "show",
            MediaType::Movie => "movie",
            MediaType::Video => "video",
            MediaType::Music => "music",
        }
    }
}

/// Parameters of `media_daily`: rows for local days overlapping
/// `[from_ms, to_ms)` (at most 400 days).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaDailyQuery {
    pub from_ms: UtcMillis,
    pub to_ms: UtcMillis,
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
    /// App that played it, when known.
    pub media_app: Option<String>,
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
}

impl MediaSettings {
    pub fn from_config(c: &crate::config::MediaConfig) -> Self {
        Self {
            media_controls: c.media_controls,
            local_players: c.local_players,
            mpc_web: c.mpc_web,
            mpc_web_port: c.mpc_web_port,
        }
    }

    pub fn to_config(&self) -> crate::config::MediaConfig {
        crate::config::MediaConfig {
            media_controls: self.media_controls,
            local_players: self.local_players,
            mpc_web: self.mpc_web,
            mpc_web_port: self.mpc_web_port,
        }
    }
}

/// Something playing (or paused) right now (`media_status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaNowPlaying {
    /// `media_controls`, `command_line` or `player_web`.
    pub detection: String,
    /// The app (`chrome.exe`, `vlc.exe`, ...), when known.
    pub app: Option<String>,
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

#[cfg(test)]
mod tests {
    use super::*;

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
            r#"{"media_controls":true,"local_players":true,"mpc_web":false,"mpc_web_port":13579}"#
        );
        assert_eq!(s.to_config(), crate::config::MediaConfig::default());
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
}
