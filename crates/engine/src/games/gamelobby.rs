//! GameLobbies import (source `gamelobby`, Feature 6).
//!
//! GameLobbies is a separate (Tauri) app that keeps its library in
//! `%APPDATA%\app.gamelobby.desktop\library.sqlite` (WAL). Its play sessions
//! are mirrored into 2LogIt as `game_session` spans:
//!
//! * **Read-only and minimal.** The file is opened with
//!   `SQLITE_OPEN_READ_ONLY`, `query_only` and a 2 s busy timeout, on this
//!   module's own thread (never the writer or the tracker). For imports, only
//!   `games(id, title, store)` and `play_sessions(id, gameId, startedAt,
//!   endedAt, seconds, source, edited, interrupted)` are read; secrets,
//!   settings, connections, notes, memories, screenshots, routes and install
//!   paths are never touched. Times are UTC epoch milliseconds.
//! * **Schema check before every sync**: `user_version` <= 1 and every needed
//!   column present (extra columns and tables are fine). On a mismatch the
//!   import stops with a clear status and imports nothing.
//! * **Identity**: subject key = the GameLobbies id when it is store-qualified
//!   (`steam:620`, `gog:...`), else `gamelobby:<id>`; name = its title.
//!   Span `external_id` = `<session id>:<startedAt>:<endedAt>`, so an edited
//!   session becomes a new span; open sessions (`endedAt` NULL) wait until
//!   they end. Confidence `exact`, or `high` when GameLobbies marks the
//!   session `edited` (the user changed its times) or `interrupted` (closed
//!   after a crash at its last saved length).
//! * **Mirror**: spans whose session is gone from GameLobbies are hidden with
//!   a correction (originals kept); see `twologit_storage::imports`.
//! * **Mass-change guard**: if the database looks replaced (its oldest
//!   session changed identity), GameLobbies returns no sessions while some
//!   were imported, or a sync would hide more than 30 % (and more than 3) of
//!   the imported sessions, nothing at all is changed and the status asks for
//!   `gamelobby_accept_changes`.
//! * **Atomic and idempotent**: each sync is one writer transaction; running
//!   it again changes nothing.
//! * **Triggers**: engine start, a change of `library.sqlite*` in Game
//!   Lobby's folder (`ReadDirectoryChangesW`, event-driven, debounced 10 s),
//!   `gamelobby_sync_now`. Only while `[games] source = "gamelobby"`.
//!   Busy / I/O errors are retried with backoff (2 s .. 64 s, 6 times).

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};
use tokio::sync::oneshot;
use twologit_core::query::{GameLobbyCounts, GameLobbyStatus};
use twologit_core::{
    ActivityKind, Confidence, SourceId, SourceKind, SubjectKind, SubjectRef, TrackingMethod,
    TzOffsetMin, UtcMillis,
};
use twologit_storage::games::{self as store, GAMES_CATEGORY, SyncState};
use twologit_storage::imports::{self, MirrorItem};
use twologit_storage::{Clock, WriterClient, spans};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FILE_NOTIFY_INFORMATION, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
    ReadDirectoryChangesW,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects,
};
use windows::core::PCWSTR;

pub const SOURCE_ID: &str = "gamelobby";
pub const SOURCE_NAME: &str = "GameLobbies";
/// Highest GameLobbies `user_version` this build understands.
pub const KNOWN_USER_VERSION: i64 = 1;
/// A change is synced this long after it was noticed.
pub const DEBOUNCE: Duration = Duration::from_secs(10);
/// Hide at most this many sessions without asking ...
pub const GUARD_MIN_HIDDEN: usize = 3;
/// ... or at most this share (percent) of the imported sessions.
pub const GUARD_MAX_PERCENT: usize = 30;
const MAX_RETRIES: u32 = 6;
const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
/// Plausible session times: after 2000-01-01, at most 7 days long.
const MIN_TIME_MS: i64 = 946_684_800_000;
const MAX_SESSION_MS: i64 = 7 * 86_400_000;
/// How long the importer waits for the writer to apply a sync.
const APPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// Exactly the columns read; everything else in the file is ignored.
const REQUIRED_COLUMNS: &[(&str, &[&str])] = &[
    ("games", &["id", "title"]),
    (
        "play_sessions",
        &[
            "id",
            "gameId",
            "startedAt",
            "endedAt",
            "edited",
            "interrupted",
        ],
    ),
];

/// Executables of a running GameLobbies (lowercase).
const GAMELOBBY_EXECUTABLES: &[&str] = &["gamelobbies.exe", "game-lobby.exe"];

/// GameLobbies id prefixes that name a store, whose ids are kept as keys.
const STORE_PREFIXES: &[&str] = &[
    "steam",
    "gog",
    "epic",
    "xbox",
    "itch",
    "battlenet",
    "ea",
    "origin",
    "ubisoft",
    "uplay",
    "amazon",
    "riot",
    "humble",
];

/// `%APPDATA%\app.gamelobby.desktop\library.sqlite`.
pub fn default_db_path() -> Option<PathBuf> {
    let roaming = std::env::var_os("APPDATA").filter(|v| !v.is_empty())?;
    Some(
        PathBuf::from(roaming)
            .join("app.gamelobby.desktop")
            .join("library.sqlite"),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// The database file does not exist (GameLobbies not installed).
    Missing,
    /// Locked or busy: retry later.
    Busy(String),
    /// Cannot open / read / not a database: retry later.
    Io(String),
    /// Not the schema this build knows: import disabled until it matches.
    Schema(String),
    /// Too large to copy while GameLobbies is closed (bytes).
    TooLarge(u64),
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadError::Missing => f.write_str("GameLobbies' library database was not found"),
            ReadError::Busy(m) => write!(f, "GameLobbies' database is busy ({m})"),
            ReadError::Io(m) => write!(f, "GameLobbies' database could not be read ({m})"),
            ReadError::Schema(m) => write!(f, "import disabled: {m}"),
            ReadError::TooLarge(n) => write!(
                f,
                "GameLobbies' database ({} MB) is larger than the {} MB 2LogIt copies while GameLobbies \
                 is closed; open GameLobbies to sync",
                n / (1024 * 1024),
                MAX_IMAGE_BYTES / (1024 * 1024)
            ),
        }
    }
}

fn classify(e: rusqlite::Error) -> ReadError {
    use rusqlite::ErrorCode as C;
    // SQLite messages carry no paths; cut them anyway.
    let message: String = e.to_string().chars().take(200).collect();
    match &e {
        rusqlite::Error::SqliteFailure(f, _)
            if matches!(f.code, C::DatabaseBusy | C::DatabaseLocked) =>
        {
            ReadError::Busy(message)
        }
        _ => ReadError::Io(message),
    }
}

/// One finished play session as read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlSession {
    pub id: i64,
    pub game_id: String,
    pub title: Option<String>,
    pub started: UtcMillis,
    pub ended: UtcMillis,
    pub edited: bool,
    pub interrupted: bool,
}

/// Everything one sync reads, from one read transaction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlSnapshot {
    pub sessions: Vec<GlSession>,
    /// Sessions still running in GameLobbies (`endedAt` NULL), skipped.
    pub open: u64,
    /// Rows with impossible values, skipped.
    pub invalid: u64,
    /// All session rows (finished, open and invalid).
    pub total_rows: u64,
    /// The lowest session id's row: the database's identity.
    pub first: Option<FirstSession>,
    pub max_id: Option<i64>,
}

/// The oldest session (lowest id), used to notice a replaced database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirstSession {
    pub id: i64,
    pub started: i64,
    /// FNV-1a hash of its `gameId` (the id itself is not stored).
    pub game_hash: u64,
    /// GameLobbies marks sessions whose times the user changed.
    pub edited: bool,
}

fn as_i64(v: &Value) -> Option<i64> {
    match v {
        Value::Integer(i) => Some(*i),
        Value::Real(f) if f.is_finite() && f.fract() == 0.0 => Some(*f as i64),
        Value::Text(t) => t.trim().parse().ok(),
        _ => None,
    }
}

fn as_text(v: &Value) -> Option<String> {
    match v {
        Value::Text(t) => Some(t.clone()),
        Value::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

fn as_flag(v: &Value) -> bool {
    as_i64(v).is_some_and(|n| n != 0)
}

/// Check `user_version` and the needed columns.
fn check_schema(conn: &Connection) -> Result<(), ReadError> {
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .map_err(classify)?;
    if !(0..=KNOWN_USER_VERSION).contains(&version) {
        return Err(ReadError::Schema(format!(
            "GameLobbies' database has schema version {version}, this 2LogIt understands up to \
             {KNOWN_USER_VERSION}; update 2LogIt"
        )));
    }
    for (table, needed) in REQUIRED_COLUMNS {
        let have: HashSet<String> = conn
            .prepare("SELECT name FROM pragma_table_info(?1)")
            .map_err(classify)?
            .query_map([table], |r| r.get(0))
            .map_err(classify)?
            .collect::<rusqlite::Result<_>>()
            .map_err(classify)?;
        if have.is_empty() {
            return Err(ReadError::Schema(format!(
                "GameLobbies' database has no '{table}' table"
            )));
        }
        let missing: Vec<&str> = needed
            .iter()
            .copied()
            .filter(|c| !have.contains(*c))
            .collect();
        if !missing.is_empty() {
            return Err(ReadError::Schema(format!(
                "GameLobbies' '{table}' table lacks {}",
                missing.join(", ")
            )));
        }
    }
    Ok(())
}

/// Largest database (plus WAL) copied while GameLobbies is closed.
const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn file_stamp(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// Whether a GameLobbies process is running (Toolhelp snapshot, names only).
pub fn gamelobby_process_running() -> Option<bool> {
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    // SAFETY: snapshot handle closed below; the entry is initialised with
    // its size as the API requires.
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return None;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = false;
        let mut ok = Process32FirstW(snapshot, &mut entry).is_ok();
        while ok && !found {
            let n = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..n]).to_lowercase();
            found = GAMELOBBY_EXECUTABLES.contains(&name.as_str());
            ok = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        Some(found)
    }
}

/// How [`read_snapshot`] may reach GameLobbies' files.
pub struct ReadEnv<'a> {
    /// Whether GameLobbies is running right now.
    pub gamelobby_running: &'a dyn Fn() -> Option<bool>,
    /// A private folder under 2LogIt's data directory for temporary copies.
    pub scratch_dir: &'a Path,
}

/// A temporary copy of GameLobbies' files; removed on drop.
struct TempCopy(PathBuf);

impl Drop for TempCopy {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// An open snapshot source. Field order: the connection closes before the
/// temporary copy is removed.
struct Opened {
    conn: Connection,
    _copy: Option<TempCopy>,
}

/// GameLobbies is closed and left no sidecar files: read an in-memory copy of
/// the file (a read-only SQLite connection on a WAL database would create
/// `-wal` / `-shm`). Accepted only if the file did not change while it was
/// read and no sidecar appeared; otherwise Busy (retried). Never falls back
/// to opening the file itself.
fn open_image(path: &Path) -> Result<Connection, ReadError> {
    let before = file_stamp(path).ok_or(ReadError::Missing)?;
    if before.0 > MAX_IMAGE_BYTES {
        return Err(ReadError::TooLarge(before.0));
    }
    let mut bytes = std::fs::read(path).map_err(|e| ReadError::Io(e.kind().to_string()))?;
    let written_meanwhile = ["-wal", "-shm", "-journal"]
        .iter()
        .any(|s| sidecar(path, s).exists());
    if file_stamp(path) != Some(before) || written_meanwhile || bytes.len() as u64 != before.0 {
        return Err(ReadError::Busy(
            "GameLobbies wrote to its database while it was read".into(),
        ));
    }
    // A WAL-mode file (format bytes 2/2) is presented to the in-memory copy
    // as a rollback-journal file (1/1); the content is the same.
    if bytes.len() >= 100 && bytes[18] == 2 && bytes[19] == 2 {
        bytes[18] = 1;
        bytes[19] = 1;
    }
    let open = || -> rusqlite::Result<Connection> {
        let mut conn = Connection::open_in_memory()?;
        conn.deserialize_read_exact(rusqlite::MAIN_DB, &bytes[..], bytes.len(), true)?;
        Ok(conn)
    };
    open().map_err(classify)
}

/// GameLobbies is running: its own files, read-only. SQLite then updates the
/// shared `-shm` (as every reader of a live WAL database does), but it never
/// checkpoints or deletes anything on close (`NO_CKPT_ON_CLOSE`, set before
/// the first read).
fn open_live(path: &Path) -> Result<Connection, ReadError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(classify)?;
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .map_err(classify)?;
    Ok(conn)
}

/// GameLobbies is not running but left sidecar files (killed, crashed, ended
/// by a shutdown): copy `library.sqlite` and its `-wal` / `-journal` into a
/// private folder and read the copy, so SQLite never touches GameLobbies'
/// own files. Accepted only if every original's size and mtime are
/// unchanged after the copy (else Busy).
fn open_copy(path: &Path, scratch: &Path) -> Result<Opened, ReadError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let originals: Vec<(PathBuf, &str)> = ["", "-wal", "-journal"]
        .into_iter()
        .map(|s| (sidecar(path, s), s))
        .filter(|(p, s)| s.is_empty() || p.exists())
        .collect();
    let stamps: Vec<_> = originals.iter().map(|(p, _)| file_stamp(p)).collect();
    let total: u64 = stamps.iter().flatten().map(|s| s.0).sum();
    if stamps[0].is_none() {
        return Err(ReadError::Missing);
    }
    if total > MAX_IMAGE_BYTES {
        return Err(ReadError::TooLarge(total));
    }
    let dir = scratch.join(format!(
        "copy-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let io = |e: std::io::Error| ReadError::Io(e.kind().to_string());
    std::fs::create_dir_all(&dir).map_err(io)?;
    let copy = TempCopy(dir.clone());
    let target = dir.join("library.sqlite");
    for (original, suffix) in &originals {
        std::fs::copy(original, sidecar(&target, suffix)).map_err(io)?;
    }
    let unchanged = originals
        .iter()
        .zip(&stamps)
        .all(|((p, _), before)| file_stamp(p) == *before);
    if !unchanged || sidecar(path, "-wal").exists() != originals.iter().any(|(_, s)| *s == "-wal") {
        return Err(ReadError::Busy(
            "GameLobbies' files changed while they were copied".into(),
        ));
    }
    // A private copy: a normal connection recovers its WAL / journal.
    let conn = Connection::open(&target).map_err(classify)?;
    Ok(Opened {
        conn,
        _copy: Some(copy),
    })
}

fn open_source(path: &Path, env: &ReadEnv<'_>) -> Result<Opened, ReadError> {
    let sidecars = ["-wal", "-shm", "-journal"]
        .iter()
        .any(|s| sidecar(path, s).exists());
    if !sidecars {
        return open_image(path).map(|conn| Opened { conn, _copy: None });
    }
    match (env.gamelobby_running)() {
        Some(true) => open_live(path).map(|conn| Opened { conn, _copy: None }),
        Some(false) => open_copy(path, env.scratch_dir),
        None => Err(ReadError::Busy(
            "could not check whether GameLobbies is running".into(),
        )),
    }
}

fn read_cover_files(path: &Path, env: &ReadEnv<'_>, key: &str) -> Result<Vec<String>, ReadError> {
    let opened = open_source(path, env)?;
    let conn = &opened.conn;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(classify)?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(classify)?;
    let mut stmt = conn
        .prepare("SELECT id, cover, defaultCover FROM games")
        .map_err(classify)?;
    let mut rows = stmt.query([]).map_err(classify)?;
    while let Some(row) = rows.next().map_err(classify)? {
        let id: Value = row.get(0).map_err(classify)?;
        if !as_text(&id).is_some_and(|id| game_subject(&id, None).canonical_key == key) {
            continue;
        }
        let mut files = Vec::new();
        for i in [1, 2] {
            let value: Value = row.get(i).map_err(classify)?;
            let Some(value) = as_text(&value) else {
                continue;
            };
            let Some(name) = value.strip_prefix("lobby-cover://") else {
                continue;
            };
            if !name.is_empty()
                && name.len() <= 128
                && name != "."
                && !name.contains("..")
                && name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
                && !files.iter().any(|file| file == name)
            {
                files.push(name.to_owned());
            }
        }
        return Ok(files);
    }
    Ok(Vec::new())
}

/// Read one consistent snapshot of GameLobbies' sessions, never writing to
/// GameLobbies' files (see [`open_source`]).
pub fn read_snapshot(
    path: &Path,
    now: UtcMillis,
    env: &ReadEnv<'_>,
) -> Result<GlSnapshot, ReadError> {
    if !path.is_file() {
        return Err(ReadError::Missing);
    }
    let opened = open_source(path, env)?;
    let conn = &opened.conn;
    conn.busy_timeout(BUSY_TIMEOUT).map_err(classify)?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(classify)?;
    // One read transaction: games and sessions from the same snapshot.
    let tx = conn.unchecked_transaction().map_err(classify)?;
    check_schema(&tx)?;
    let mut titles: HashMap<String, Option<String>> = HashMap::new();
    {
        let mut stmt = tx
            .prepare("SELECT id, title FROM games")
            .map_err(classify)?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, Value>(0)?, r.get::<_, Value>(1)?)))
            .map_err(classify)?;
        for row in rows {
            let (id, title) = row.map_err(classify)?;
            if let Some(id) = as_text(&id) {
                titles.insert(id, as_text(&title));
            }
        }
    }
    let mut snap = GlSnapshot::default();
    {
        let mut stmt = tx
            .prepare(
                "SELECT id, gameId, startedAt, endedAt, edited, interrupted FROM play_sessions
                 ORDER BY id",
            )
            .map_err(classify)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, Value>(0)?,
                    r.get::<_, Value>(1)?,
                    r.get::<_, Value>(2)?,
                    r.get::<_, Value>(3)?,
                    r.get::<_, Value>(4)?,
                    r.get::<_, Value>(5)?,
                ))
            })
            .map_err(classify)?;
        for row in rows {
            let (id, game, started, ended, edited, interrupted) = row.map_err(classify)?;
            snap.total_rows += 1;
            let (Some(id), Some(started)) = (as_i64(&id), as_i64(&started)) else {
                snap.invalid += 1;
                continue;
            };
            if snap.first.is_none_or(|first| id < first.id) {
                snap.first = Some(FirstSession {
                    id,
                    started,
                    game_hash: fnv1a(as_text(&game).unwrap_or_default().trim()),
                    edited: as_flag(&edited),
                });
            }
            snap.max_id = Some(snap.max_id.map_or(id, |m| m.max(id)));
            if matches!(ended, Value::Null) {
                snap.open += 1;
                continue;
            }
            let game_id = as_text(&game).map(|g| g.trim().to_owned());
            let (Some(ended), Some(game_id)) = (as_i64(&ended), game_id) else {
                snap.invalid += 1;
                continue;
            };
            let plausible = id > 0
                && started >= MIN_TIME_MS
                && ended > started
                && ended - started <= MAX_SESSION_MS
                && ended <= now + 86_400_000
                && !game_id.is_empty()
                && game_id.chars().count() <= 200
                && !game_id.chars().any(char::is_control);
            if !plausible {
                snap.invalid += 1;
                continue;
            }
            snap.sessions.push(GlSession {
                id,
                title: titles.get(&game_id).cloned().flatten(),
                game_id,
                started,
                ended,
                edited: as_flag(&edited),
                interrupted: as_flag(&interrupted),
            });
        }
    }
    drop(tx); // ends the read transaction (nothing was written)
    drop(opened);
    Ok(snap)
}

fn fnv1a(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The `game` subject of a GameLobbies game.
pub fn game_subject(game_id: &str, title: Option<&str>) -> SubjectRef {
    let id = game_id.trim();
    let store_qualified = id
        .split_once(':')
        .is_some_and(|(prefix, rest)| STORE_PREFIXES.contains(&prefix) && !rest.trim().is_empty());
    let preferred = if store_qualified {
        id.to_owned()
    } else {
        format!("gamelobby:{id}")
    };
    let valid = |key: &str, name: &str| {
        SubjectRef::new(SubjectKind::Game, key, name)
            .validate()
            .is_ok()
    };
    // An id that could carry a path (or is too long) is replaced by a
    // stable hash, so nothing path-like is ever stored.
    let key = if valid(&preferred, "x") {
        preferred
    } else {
        format!("gamelobby:h{:016x}", fnv1a(id))
    };
    let name = [title.map(str::trim), Some(id)]
        .into_iter()
        .flatten()
        .find(|n| !n.is_empty() && valid(&key, n))
        .unwrap_or("GameLobbies game")
        .to_owned();
    SubjectRef::new(SubjectKind::Game, key, name).with_category_hint(GAMES_CATEGORY)
}

/// The spans a snapshot stands for.
pub fn snapshot_items(
    snap: &GlSnapshot,
    tz_at: &dyn Fn(UtcMillis) -> TzOffsetMin,
) -> Vec<MirrorItem> {
    snap.sessions
        .iter()
        .map(|s| MirrorItem {
            external_id: format!("{}:{}:{}", s.id, s.started, s.ended),
            subject: std::sync::Arc::new(game_subject(&s.game_id, s.title.as_deref())),
            kind: ActivityKind::GameSession,
            start_ms: s.started,
            end_ms: s.ended,
            start_tz_offset_min: tz_at(s.started),
            end_tz_offset_min: tz_at(s.ended),
            tracking: TrackingMethod::ImportedExact,
            confidence: if s.edited || s.interrupted {
                Confidence::High
            } else {
                Confidence::Exact
            },
            metadata: None,
        })
        .collect()
}

/// `v2:<first id>:<its startedAt>:<hash of its gameId>:<max id>`.
pub fn fingerprint(snap: &GlSnapshot) -> Option<String> {
    snap.first.map(|f| {
        format!(
            "v2:{}:{}:{:016x}:{}",
            f.id,
            f.started,
            f.game_hash,
            snap.max_id.unwrap_or(f.id)
        )
    })
}

/// The database was replaced (re-created, restored from elsewhere): its
/// oldest session is not the one seen before. Not a replacement: deleting
/// the oldest session (the first id goes up) or editing its times (GameLobbies
/// marks it `edited`). An unknown stored format never counts.
pub fn looks_replaced(stored: &str, first: &FirstSession) -> bool {
    let parts: Vec<&str> = stored.split(':').collect();
    let ["v2", id, start, hash, _max] = parts.as_slice() else {
        return false;
    };
    let (Ok(old_id), Ok(old_start), Ok(old_hash)) = (
        id.parse::<i64>(),
        start.parse::<i64>(),
        u64::from_str_radix(hash, 16),
    ) else {
        return false;
    };
    if first.id != old_id {
        return first.id < old_id;
    }
    first.game_hash != old_hash || (first.started != old_start && !first.edited)
}
/// What one sync hands to the writer.
#[derive(Debug, Clone)]
pub struct SyncRequest {
    pub items: Vec<MirrorItem>,
    pub fingerprint: Option<String>,
    pub first: Option<FirstSession>,
    pub total_rows: u64,
    pub open: u64,
    pub invalid: u64,
    /// Apply even if the guard would hold it back (`accept_changes`).
    pub accept: bool,
}

/// Outcome of [`apply_sync`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncOutcome {
    pub guarded: Option<String>,
    pub counts: GameLobbyCounts,
    pub state: SyncState,
}

/// Apply one snapshot atomically (one IMMEDIATE transaction on the writer's
/// connection): plan, guard, mirror, sync state.
pub fn apply_sync(
    conn: &mut Connection,
    req: &SyncRequest,
    now: UtcMillis,
) -> twologit_storage::Result<SyncOutcome> {
    let source = SourceId::new(SOURCE_ID).expect("valid source id");
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    spans::ensure_source(&tx, &source, SourceKind::ExternalImport, SOURCE_NAME)?;
    let device: String = tx.query_row("SELECT id FROM devices WHERE is_local = 1", [], |r| {
        r.get(0)
    })?;
    let mut state =
        store::load_sync_state(&tx, SOURCE_ID)?.unwrap_or_else(|| SyncState::new(SOURCE_ID));
    let plan = imports::plan_mirror(&tx, &source, &req.items)?;
    let visible = plan.visible_before as usize;
    let replaced = match (state.fingerprint.as_deref(), req.first) {
        (Some(old), Some(first)) => looks_replaced(old, &first),
        _ => false,
    };
    let emptied = req.total_rows == 0 && visible > 0;
    let mass =
        plan.hide.len() > GUARD_MIN_HIDDEN && plan.hide.len() * 100 > visible * GUARD_MAX_PERCENT;
    state.last_attempt_utc_ms = Some(now);
    let mut counts = GameLobbyCounts {
        last_skipped_open: req.open,
        last_skipped_invalid: req.invalid,
        ..GameLobbyCounts::default()
    };
    let guard = if replaced {
        Some(
            "GameLobbies' database looks replaced (its oldest session is a different one). \
             Nothing was changed; accept the changes to mirror it as it is now."
                .to_owned(),
        )
    } else if emptied {
        Some(format!(
            "GameLobbies reports no play sessions, but {visible} were imported. Nothing was \
             changed; accept the changes to hide them."
        ))
    } else if mass {
        Some(format!(
            "This sync would hide {} of {visible} imported sessions (changed or deleted in GameLobbies). \
             Nothing was changed; accept the changes to apply it.",
            plan.hide.len()
        ))
    } else {
        None
    };
    if let (Some(warning), false) = (&guard, req.accept) {
        let (shown, hidden, games) = imports::mirror_counts(&tx, &source)?;
        counts.imported_sessions = shown;
        counts.hidden_sessions = hidden;
        counts.games = games;
        state.status = "guard".into();
        state.guard_warning = Some(warning.clone());
        state.last_error = None;
        state.counters_json = serde_json::to_string(&counts).ok();
        store::save_sync_state(&tx, &state, now)?;
        tx.commit()?;
        return Ok(SyncOutcome {
            guarded: Some(warning.clone()),
            counts,
            state,
        });
    }
    let applied = imports::apply_mirror(&tx, &source, &device, &req.items, &plan, now)?;
    let (shown, hidden, games) = imports::mirror_counts(&tx, &source)?;
    counts.imported_sessions = shown;
    counts.hidden_sessions = hidden;
    counts.games = games;
    counts.last_inserted = applied.inserted;
    counts.last_hidden = applied.hidden;
    counts.last_unhidden = applied.unhidden;
    state.status = "ok".into();
    state.last_success_utc_ms = Some(now);
    state.last_error = None;
    state.guard_warning = None;
    state.fingerprint = req.fingerprint.clone();
    state.counters_json = serde_json::to_string(&counts).ok();
    store::save_sync_state(&tx, &state, now)?;
    tx.commit()?;
    Ok(SyncOutcome {
        guarded: None,
        counts,
        state,
    })
}

/// Record a failed attempt (`error` or `disabled`) in `sync_state`.
pub fn record_failure(
    conn: &mut Connection,
    status: &str,
    message: &str,
    now: UtcMillis,
) -> twologit_storage::Result<()> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut state =
        store::load_sync_state(&tx, SOURCE_ID)?.unwrap_or_else(|| SyncState::new(SOURCE_ID));
    state.status = status.into();
    state.last_attempt_utc_ms = Some(now);
    state.last_error = Some(message.chars().take(1000).collect());
    state.guard_warning = None;
    store::save_sync_state(&tx, &state, now)?;
    tx.commit()?;
    Ok(())
}

/// The status as persisted, for start-up.
pub fn status_from_state(state: Option<&SyncState>) -> GameLobbyStatus {
    let Some(s) = state else {
        return GameLobbyStatus::default();
    };
    GameLobbyStatus {
        schema_ok: match s.status.as_str() {
            "disabled" => Some(false),
            "ok" | "guard" => Some(true),
            _ => None,
        },
        last_attempt_utc_ms: s.last_attempt_utc_ms,
        last_success_utc_ms: s.last_success_utc_ms,
        last_error: s.last_error.clone(),
        pending_guard_warning: s.guard_warning.clone(),
        counts: s
            .counters_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok())
            .unwrap_or_default(),
        ..GameLobbyStatus::default()
    }
}

// ---------------------------------------------------------------- the importer thread

enum Msg {
    Sync {
        accept: bool,
        done: Option<oneshot::Sender<()>>,
    },
    CoverFiles {
        key: String,
        done: oneshot::Sender<Vec<String>>,
    },
    SetActive(bool),
    Stop,
}

/// An auto-reset event handle shared with other threads.
struct Event(isize);

impl Event {
    fn new() -> std::io::Result<Self> {
        // SAFETY: plain event creation; the handle is owned by `Event`.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(Self(handle.0 as isize))
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }

    fn set(&self) {
        // SAFETY: a valid event handle owned by self.
        unsafe {
            let _ = SetEvent(self.handle());
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: owned handle.
        unsafe {
            let _ = CloseHandle(self.handle());
        }
    }
}

struct Shared {
    tx: Mutex<Option<Sender<Msg>>>,
    wake: Event,
    status: Mutex<GameLobbyStatus>,
}

/// Cheap, cloneable handle to the importer. All calls are non-blocking.
#[derive(Clone)]
pub struct GlControl {
    shared: Arc<Shared>,
}

impl GlControl {
    fn send(&self, msg: Msg) -> bool {
        let sent = self
            .shared
            .tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|tx| tx.send(msg).is_ok());
        if sent {
            self.shared.wake.set();
        }
        sent
    }

    pub fn status(&self) -> GameLobbyStatus {
        self.shared
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Sync now (`accept`: also apply a change the guard held back). The
    /// receiver resolves after the attempt (or immediately if the import is
    /// off).
    pub fn sync_now(&self, accept: bool) -> Option<oneshot::Receiver<()>> {
        let (tx, rx) = oneshot::channel();
        self.send(Msg::Sync {
            accept,
            done: Some(tx),
        })
        .then_some(rx)
    }

    pub fn set_active(&self, active: bool) {
        self.send(Msg::SetActive(active));
    }

    pub fn cover_files(&self, key: String) -> Option<oneshot::Receiver<Vec<String>>> {
        if key.is_empty() || key.chars().count() > 256 || key.chars().any(char::is_control) {
            return None;
        }
        let (done, rx) = oneshot::channel();
        self.send(Msg::CoverFiles { key, done }).then_some(rx)
    }
}

/// The GameLobbies importer thread (`2logit-gamelobby`). Blocked in
/// `WaitForMultipleObjects` while idle; watches GameLobbies' folder only
/// while the import is on.
pub struct GlImporter {
    control: GlControl,
    thread: Option<JoinHandle<()>>,
}

/// What the importer runs with.
pub struct GlConfig {
    pub db_path: PathBuf,
    pub active: bool,
    pub writer: WriterClient,
    pub clock: Arc<dyn Clock>,
    pub tz_at: fn(UtcMillis) -> TzOffsetMin,
    pub initial: Option<SyncState>,
    /// Delay between a noticed change and the sync ([DEBOUNCE]).
    pub debounce: Duration,
    /// Private folder for temporary copies (under 2LogIt's data directory).
    pub scratch_dir: PathBuf,
    /// Whether GameLobbies runs ([gamelobby_process_running]).
    pub gamelobby_running: fn() -> Option<bool>,
}

impl GlImporter {
    pub fn start(config: GlConfig) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let mut status = status_from_state(config.initial.as_ref());
        status.installed = config.db_path.is_file();
        status.mode_active = config.active;
        let shared = Arc::new(Shared {
            tx: Mutex::new(Some(tx)),
            wake: Event::new()?,
            status: Mutex::new(status),
        });
        let thread_shared = shared.clone();
        let thread = std::thread::Builder::new()
            .name("2logit-gamelobby".into())
            .spawn(move || run(rx, thread_shared, config))?;
        Ok(Self {
            control: GlControl { shared },
            thread: Some(thread),
        })
    }

    pub fn control(&self) -> GlControl {
        self.control.clone()
    }

    /// End the thread (a running sync finishes first). Idempotent.
    pub fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.control.send(Msg::Stop);
            drop(
                self.control
                    .shared
                    .tx
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take(),
            );
            if thread.join().is_err() {
                tracing::error!("the GameLobbies importer thread panicked");
            }
        }
    }
}

impl Drop for GlImporter {
    fn drop(&mut self) {
        self.stop();
    }
}

enum Attempt {
    Done,
    Retry,
}

fn update(shared: &Shared, f: impl FnOnce(&mut GameLobbyStatus)) {
    f(&mut shared.status.lock().unwrap_or_else(PoisonError::into_inner));
}

fn run(rx: Receiver<Msg>, shared: Arc<Shared>, config: GlConfig) {
    let GlConfig {
        db_path,
        mut active,
        writer,
        clock,
        tz_at,
        debounce,
        scratch_dir,
        gamelobby_running,
        ..
    } = config;
    // Copies left by an engine that died mid-sync.
    let _ = std::fs::remove_dir_all(&scratch_dir);
    let env = ReadEnv {
        gamelobby_running: &gamelobby_running,
        scratch_dir: &scratch_dir,
    };
    let dir = db_path.parent().map(Path::to_path_buf);
    let mut watch: Option<DirWatch> = None;
    // Engine start is a trigger.
    let mut due: Option<Instant> = active.then(Instant::now);
    let mut retries = 0u32;
    let mut accept = false;
    let mut waiters: Vec<oneshot::Sender<()>> = Vec::new();
    tracing::debug!(active, "GameLobbies importer started");
    'run: loop {
        if active && watch.is_none() {
            watch = dir.as_deref().and_then(DirWatch::open);
        } else if !active {
            watch = None;
        }
        update(&shared, |s| {
            s.mode_active = active;
            s.syncing = due.is_some();
        });
        // Messages first (a wake-up may have been consumed already).
        loop {
            match rx.try_recv() {
                Ok(Msg::Stop) | Err(mpsc::TryRecvError::Disconnected) => break 'run,
                Ok(Msg::SetActive(a)) => {
                    if a != active {
                        tracing::info!(active = a, "GameLobbies import switched");
                    }
                    active = a;
                    due = if active { Some(Instant::now()) } else { None };
                    retries = 0;
                    update(&shared, |s| s.mode_active = active);
                }
                Ok(Msg::Sync { accept: a, done }) => {
                    if active {
                        accept |= a;
                        due = Some(Instant::now());
                        waiters.extend(done);
                    } else if let Some(done) = done {
                        let _ = done.send(());
                    }
                }
                Ok(Msg::CoverFiles { key, done }) => {
                    if !done.is_closed() {
                        let files = if active {
                            read_cover_files(&db_path, &env, &key).unwrap_or_default()
                        } else {
                            Vec::new()
                        };
                        let _ = done.send(files);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }
        if !active {
            for w in waiters.drain(..) {
                let _ = w.send(());
            }
            due = None;
        }
        let now = Instant::now();
        if active && due.is_some_and(|d| d <= now) {
            due = None;
            update(&shared, |s| s.syncing = true);
            let started = Instant::now();
            let attempt = sync_once(
                &shared,
                &db_path,
                &env,
                &writer,
                clock.as_ref(),
                tz_at,
                accept,
            );
            match attempt {
                Attempt::Done => {
                    retries = 0;
                    accept = false;
                }
                Attempt::Retry if retries < MAX_RETRIES => {
                    retries += 1;
                    due = Some(Instant::now() + Duration::from_secs(1 << retries));
                }
                Attempt::Retry => {
                    retries = 0;
                    accept = false;
                    tracing::warn!(
                        "GameLobbies sync gave up after retries; waiting for the next change"
                    );
                }
            }
            tracing::debug!(
                elapsed_ms = started.elapsed().as_millis() as u64,
                "GameLobbies sync attempt"
            );
            update(&shared, |s| s.syncing = due.is_some());
            for w in waiters.drain(..) {
                let _ = w.send(());
            }
            continue;
        }
        let timeout = due.map_or(INFINITE, |d| {
            d.saturating_duration_since(now)
                .as_millis()
                .min(u128::from(INFINITE - 1)) as u32
        });
        let mut handles = vec![shared.wake.handle()];
        if let Some(w) = &watch {
            handles.push(w.event());
        }
        // SAFETY: valid handles that outlive the call.
        let result = unsafe { WaitForMultipleObjects(&handles, false, timeout) };
        if result == WAIT_TIMEOUT || result == WAIT_OBJECT_0 {
            continue;
        }
        if result.0 == WAIT_OBJECT_0.0 + 1 {
            let relevant = match watch.as_mut().map(DirWatch::take) {
                Some(Some(relevant)) => relevant,
                // The watch broke (folder removed): reopen next round.
                Some(None) => {
                    watch = None;
                    true
                }
                None => false,
            };
            if relevant && active && due.is_none() {
                due = Some(Instant::now() + debounce);
            }
            continue;
        }
        // WAIT_FAILED: avoid spinning.
        tracing::warn!("waiting for GameLobbies changes failed; retrying in 1 s");
        std::thread::sleep(Duration::from_secs(1));
    }
    for w in waiters.drain(..) {
        let _ = w.send(());
    }
    drop(watch);
    tracing::debug!("GameLobbies importer stopped");
}

fn sync_once(
    shared: &Shared,
    path: &Path,
    env: &ReadEnv<'_>,
    writer: &WriterClient,
    clock: &dyn Clock,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
    accept: bool,
) -> Attempt {
    let now = clock.now_ms();
    let started = Instant::now();
    update(shared, |s| {
        s.last_attempt_utc_ms = Some(now);
        s.installed = path.is_file();
    });
    let snap = match read_snapshot(path, now, env) {
        Ok(snap) => snap,
        Err(e) => {
            let message = e.to_string();
            let (status, retry) = match &e {
                ReadError::Missing | ReadError::TooLarge(_) => ("error", false),
                ReadError::Schema(_) => ("disabled", false),
                ReadError::Busy(_) | ReadError::Io(_) => ("error", true),
            };
            tracing::warn!(error = %message, "GameLobbies sync failed");
            update(shared, |s| {
                s.last_error = Some(message.clone());
                if matches!(e, ReadError::Schema(_)) {
                    s.schema_ok = Some(false);
                }
                if matches!(e, ReadError::Missing) {
                    s.installed = false;
                }
            });
            let msg = message.clone();
            let _ = writer.exec(move |conn| {
                if let Err(e) = record_failure(conn, status, &msg, now) {
                    tracing::error!(error = %e, "could not record the GameLobbies sync state");
                }
            });
            return if retry { Attempt::Retry } else { Attempt::Done };
        }
    };
    let read_ms = started.elapsed().as_millis() as u64;
    let request = SyncRequest {
        items: snapshot_items(&snap, &tz_at),
        fingerprint: fingerprint(&snap),
        first: snap.first,
        total_rows: snap.total_rows,
        open: snap.open,
        invalid: snap.invalid,
        accept,
    };
    let (tx, rx) = mpsc::channel();
    let queued = writer.exec(move |conn| {
        let outcome = apply_sync(conn, &request, now);
        if outcome.as_ref().is_ok_and(|o| o.guarded.is_none()) {
            // The game itself must not count as an application too (ADR 0013).
            match twologit_storage::duplicates::hide_game_applications(
                conn,
                now,
                crate::apps::games::may_ask,
            ) {
                Ok(0) => {}
                Ok(n) => tracing::info!(spans = n, "hid applications that are GameLobbies games"),
                Err(e) => tracing::warn!(error = %e, "could not look for games recorded twice"),
            }
        }
        let _ = tx.send(outcome);
    });
    if queued.is_err() {
        return Attempt::Done; // the engine is stopping
    }
    match rx.recv_timeout(APPLY_TIMEOUT) {
        Ok(Ok(outcome)) => {
            tracing::info!(
                sessions = snap.sessions.len(),
                inserted = outcome.counts.last_inserted,
                hidden = outcome.counts.last_hidden,
                unhidden = outcome.counts.last_unhidden,
                open = snap.open,
                invalid = snap.invalid,
                guarded = outcome.guarded.is_some(),
                read_ms,
                total_ms = started.elapsed().as_millis() as u64,
                "GameLobbies sync finished"
            );
            update(shared, |s| {
                s.schema_ok = Some(true);
                s.installed = true;
                s.last_error = None;
                s.last_success_utc_ms = outcome.state.last_success_utc_ms;
                s.pending_guard_warning = outcome.guarded.clone();
                s.counts = outcome.counts.clone();
            });
            Attempt::Done
        }
        Ok(Err(e)) => {
            tracing::error!(error = %e, "could not apply the GameLobbies sync");
            update(shared, |s| {
                s.last_error = Some("the sync could not be saved; see the engine log".into());
            });
            if e.is_environmental() {
                Attempt::Retry
            } else {
                Attempt::Done
            }
        }
        Err(_) => {
            update(shared, |s| {
                s.last_error = Some("the database writer did not answer in time".into());
            });
            Attempt::Retry
        }
    }
}

// ---------------------------------------------------------------- folder watch

/// Overlapped `ReadDirectoryChangesW` on GameLobbies' folder (not its
/// sub-folders): file name, size and last-write changes.
struct DirWatch {
    dir: HANDLE,
    event: HANDLE,
    // Boxed: the kernel writes to these addresses while a read is pending.
    overlapped: Box<OVERLAPPED>,
    buffer: Box<[u32; 2048]>,
    pending: bool,
}

impl DirWatch {
    fn open(dir: &Path) -> Option<Self> {
        if !dir.is_dir() {
            return None;
        }
        let wide: Vec<u16> = dir.as_os_str().encode_wide_nul();
        // SAFETY: NUL-terminated path; the handle is owned by DirWatch.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_LIST_DIRECTORY.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                None,
            )
        }
        .ok()?;
        // SAFETY: manual-reset event owned by DirWatch.
        let event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
            Ok(event) => event,
            Err(_) => {
                // SAFETY: owned handle.
                unsafe {
                    let _ = CloseHandle(handle);
                }
                return None;
            }
        };
        let mut watch = Self {
            dir: handle,
            event,
            overlapped: Box::default(),
            buffer: Box::new([0u32; 2048]),
            pending: false,
        };
        watch.arm().then_some(watch)
    }

    fn event(&self) -> HANDLE {
        self.event
    }

    fn arm(&mut self) -> bool {
        // SAFETY: the event is ours; the buffer and OVERLAPPED stay at fixed
        // heap addresses until the read completes or is cancelled in Drop.
        unsafe {
            let _ = ResetEvent(self.event);
            *self.overlapped = OVERLAPPED::default();
            self.overlapped.hEvent = self.event;
            let ok = ReadDirectoryChangesW(
                self.dir,
                self.buffer.as_mut_ptr().cast(),
                std::mem::size_of_val(&*self.buffer) as u32,
                false,
                FILE_NOTIFY_CHANGE_FILE_NAME
                    | FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE,
                None,
                Some(&mut *self.overlapped),
                None,
            )
            .is_ok();
            self.pending = ok;
            ok
        }
    }

    /// After the event fired: whether `library.sqlite` or its `-wal` changed
    /// (`Some(true)` also on a buffer overflow), re-arming the watch.
    /// `None` if the watch broke.
    fn take(&mut self) -> Option<bool> {
        let mut bytes = 0u32;
        // SAFETY: the read was issued on this handle with this OVERLAPPED.
        let ok =
            unsafe { GetOverlappedResult(self.dir, &*self.overlapped, &mut bytes, false) }.is_ok();
        self.pending = false;
        if !ok {
            return None;
        }
        let relevant = bytes == 0 || self.parse(bytes as usize);
        self.arm().then_some(relevant)
    }

    fn parse(&self, len: usize) -> bool {
        let base = self.buffer.as_ptr().cast::<u8>();
        let mut offset = 0usize;
        let header = std::mem::size_of::<FILE_NOTIFY_INFORMATION>();
        while offset + header <= len {
            // SAFETY: inside the buffer the kernel filled; records are
            // DWORD-aligned and their lengths are checked against `len`.
            let info = unsafe { &*(base.add(offset) as *const FILE_NOTIFY_INFORMATION) };
            let name_bytes = info.FileNameLength as usize;
            let name_start = offset + std::mem::offset_of!(FILE_NOTIFY_INFORMATION, FileName);
            if name_start + name_bytes > len {
                break;
            }
            // SAFETY: bounds checked above; UTF-16 units.
            let name = unsafe {
                std::slice::from_raw_parts(base.add(name_start).cast::<u16>(), name_bytes / 2)
            };
            if is_relevant_change(&String::from_utf16_lossy(name)) {
                return true;
            }
            if info.NextEntryOffset == 0 {
                break;
            }
            offset += info.NextEntryOffset as usize;
        }
        false
    }
}

impl Drop for DirWatch {
    fn drop(&mut self) {
        // SAFETY: cancel the pending read and wait for it to finish before
        // the buffer is freed; then close our handles.
        unsafe {
            if self.pending {
                let _ = CancelIoEx(self.dir, Some(&*self.overlapped));
                let mut bytes = 0u32;
                let _ = GetOverlappedResult(self.dir, &*self.overlapped, &mut bytes, true);
            }
            let _ = CloseHandle(self.dir);
            let _ = CloseHandle(self.event);
        }
    }
}

/// Changes that mean new data: the database and its WAL. Never `-shm`: every
/// reader (2LogIt's own live read included) writes it, so following it would
/// re-sync forever.
fn is_relevant_change(name: &str) -> bool {
    let name = name.to_lowercase();
    name == "library.sqlite" || name == "library.sqlite-wal"
}

trait EncodeWideNul {
    fn encode_wide_nul(&self) -> Vec<u16>;
}

impl EncodeWideNul for std::ffi::OsStr {
    fn encode_wide_nul(&self) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        self.encode_wide().chain(std::iter::once(0)).collect()
    }
}

#[cfg(test)]
#[path = "gamelobby_tests.rs"]
mod tests;
