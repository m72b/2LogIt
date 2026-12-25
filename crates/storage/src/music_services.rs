//! Live music services (Feature 8b, ADR 0008): Spotify (recently played)
//! and Last.fm (scrobbles) accounts, their encrypted secrets, the Last.fm
//! track-length cache and the play import.
//!
//! * Secrets (Spotify tokens, the Last.fm API key) are stored only as
//!   DPAPI-protected blobs; the engine encrypts before calling in here.
//! * Plays are `media_playback` spans under [`source_id`]
//!   (`spotify.live.<id>`, `lastfm.<id>`), written by [`apply_plays`] in one
//!   IMMEDIATE transaction together with the account's cursor / backfill
//!   position, so a stopped engine resumes exactly where it was.
//! * **Who wins** for the same play (same subject, overlapping by at least
//!   half of the shorter play, 8a's rule): live tracking on this PC (7a,
//!   `local_observer`) over everything; Spotify (the 8a export
//!   `spotify.import`, or `spotify.live.*`; the first stored of those) over
//!   Last.fm. A Spotify play that arrives after a Last.fm copy hides that
//!   copy ([`hide_replaced`]: `import_hidden` + an exclusion correction,
//!   user corrections kept).
//! * Last.fm data is capped (API terms): [`lastfm_stored_bytes`] estimates
//!   what Last.fm-sourced rows occupy.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::query::{MusicServiceKind, MusicSyncCounts};
use twologit_core::{
    ActivityKind, Confidence, DeviceHint, ImportedSpan, ProviderMetadata, SourceId, SourceKind,
    SubjectRef, TrackingMethod, TzOffsetMin, UtcMillis, ValidationError,
};

use crate::edits;
use crate::error::{Error, Result};
use crate::file_imports::{self, SPOTIFY_SOURCE, SubjectCache, mostly_overlaps};
use crate::spans;

/// Most music service accounts a user can add.
pub const MAX_SERVICES: i64 = 8;
/// How far before a play the overlap search starts.
const OVERLAP_LOOKBACK_MS: i64 = 2 * 86_400_000;
/// Bytes counted per stored Last.fm play besides its strings (row, index
/// entries, page overhead; a deliberate over-estimate).
pub const ROW_OVERHEAD_BYTES: u64 = 160;

/// One `music_services` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceRow {
    pub id: i64,
    pub kind: MusicServiceKind,
    pub display_name: String,
    pub client_id: Option<String>,
    pub username: Option<String>,
    pub account_id: Option<String>,
    pub account_name: Option<String>,
    pub enabled: bool,
    /// `signed_out`, `signed_in` or `auth_failed`.
    pub status: String,
    pub cursor_utc_ms: Option<UtcMillis>,
    pub backfill: Backfill,
    pub last_attempt_utc_ms: Option<UtcMillis>,
    pub last_success_utc_ms: Option<UtcMillis>,
    pub last_error: Option<String>,
    pub counts: MusicSyncCounts,
    pub has_secret: bool,
}

/// Position of the Last.fm full-history backfill.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Backfill {
    /// Fixed upper bound of the backfill window (UNIX seconds), set when it
    /// starts.
    pub to_s: Option<i64>,
    /// Next page to read (1-based, newest first).
    pub page: u32,
    pub pages: Option<u32>,
    /// Start of the oldest scrobble read so far (the "next" play of the
    /// newest scrobble on the following page).
    pub next_ms: Option<UtcMillis>,
    pub done: bool,
}

/// `spotify.live.<id>` / `lastfm.<id>`.
pub fn source_id(kind: MusicServiceKind, id: i64) -> String {
    match kind {
        MusicServiceKind::Spotify => format!("spotify.live.{id}"),
        MusicServiceKind::Lastfm => format!("lastfm.{id}"),
    }
}

fn is_spotify_live(source: &str) -> bool {
    source.starts_with("spotify.live.")
}

fn is_lastfm(source: &str) -> bool {
    source.starts_with("lastfm.")
}

fn check_name(what: &'static str, s: &str, max: usize) -> Result<String> {
    let s = s.trim();
    if s.is_empty() || s.chars().count() > max || s.chars().any(char::is_control) {
        return Err(ValidationError::new(what, format!("must be 1-{max} characters")).into());
    }
    if twologit_core::activity::looks_like_url_or_path(s) {
        return Err(ValidationError::new(what, "must not be an address or a path").into());
    }
    Ok(s.to_owned())
}

/// A Spotify Client ID: 32 hex digits (lowercased).
pub fn normalize_client_id(s: &str) -> Result<String> {
    let s = s.trim().to_ascii_lowercase();
    if s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(s)
    } else {
        Err(ValidationError::new(
            "client id",
            "a Spotify Client ID is 32 characters 0-9 / a-f (copy it from your app's settings)",
        )
        .into())
    }
}

/// A Last.fm user name: 2-64 of letters, digits, `_`, `-`, `.`.
pub fn normalize_username(s: &str) -> Result<String> {
    let s = s.trim();
    if (2..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    {
        Ok(s.to_owned())
    } else {
        Err(ValidationError::new("user name", "enter your Last.fm user name").into())
    }
}

/// A Last.fm API key: 32 hex digits.
pub fn check_api_key(s: &str) -> Result<()> {
    if s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(ValidationError::new("api key", "a Last.fm API key is 32 characters 0-9 / a-f").into())
    }
}

const COLUMNS: &str = "m.id, m.kind, m.display_name, m.client_id, m.username, m.account_id,
     m.account_name, m.enabled, m.status, m.cursor_utc_ms, m.backfill_to_s, m.backfill_page,
     m.backfill_pages, m.backfill_next_ms, m.backfill_done, m.last_attempt_utc_ms,
     m.last_success_utc_ms, m.last_error, m.counts_json,
     EXISTS (SELECT 1 FROM music_service_secrets AS s WHERE s.service_id = m.id)";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(ServiceRow, String)> {
    let counts: Option<String> = r.get(18)?;
    Ok((
        ServiceRow {
            id: r.get(0)?,
            kind: MusicServiceKind::Spotify,
            display_name: r.get(2)?,
            client_id: r.get(3)?,
            username: r.get(4)?,
            account_id: r.get(5)?,
            account_name: r.get(6)?,
            enabled: r.get(7)?,
            status: r.get(8)?,
            cursor_utc_ms: r.get(9)?,
            backfill: Backfill {
                to_s: r.get(10)?,
                page: r.get::<_, i64>(11)?.clamp(1, i64::from(u32::MAX)) as u32,
                pages: r
                    .get::<_, Option<i64>>(12)?
                    .and_then(|p| u32::try_from(p).ok()),
                next_ms: r.get(13)?,
                done: r.get(14)?,
            },
            last_attempt_utc_ms: r.get(15)?,
            last_success_utc_ms: r.get(16)?,
            last_error: r.get(17)?,
            counts: counts
                .and_then(|c| serde_json::from_str(&c).ok())
                .unwrap_or_default(),
            has_secret: r.get(19)?,
        },
        r.get(1)?,
    ))
}

fn finish(rows: Vec<(ServiceRow, String)>) -> Result<Vec<ServiceRow>> {
    rows.into_iter()
        .map(|(mut row, kind)| {
            row.kind = MusicServiceKind::parse(&kind).ok_or(Error::BadStoredValue {
                column: "music_services.kind",
                value: kind,
            })?;
            Ok(row)
        })
        .collect()
}

pub fn list_services(conn: &Connection) -> Result<Vec<ServiceRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM music_services AS m ORDER BY m.id"
    ))?;
    let rows = stmt
        .query_map([], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    finish(rows)
}

pub fn get_service(conn: &Connection, id: i64) -> Result<Option<ServiceRow>> {
    let found = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM music_services AS m WHERE m.id = ?1"),
            [id],
            row,
        )
        .optional()?;
    Ok(finish(found.into_iter().collect())?.pop())
}

fn require(conn: &Connection, id: i64) -> Result<ServiceRow> {
    get_service(conn, id)?.ok_or_else(|| Error::NotFound(format!("music service {id}")))
}

/// What a new account is.
#[derive(Debug, Clone)]
pub enum NewService<'a> {
    Spotify {
        client_id: &'a str,
    },
    /// The API key is stored at once (already DPAPI-protected).
    Lastfm {
        username: &'a str,
        protected_key: &'a [u8],
    },
}

/// Add an account. Returns its id.
pub fn add_service(
    conn: &mut Connection,
    new: &NewService<'_>,
    display_name: &str,
    now: UtcMillis,
) -> Result<i64> {
    let name = check_name("display name", display_name, 100)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let count: i64 = tx.query_row("SELECT count(*) FROM music_services", [], |r| r.get(0))?;
    if count >= MAX_SERVICES {
        return Err(Error::Conflict(format!(
            "at most {MAX_SERVICES} music service accounts can be added"
        )));
    }
    let id: i64 = match new {
        NewService::Spotify { client_id } => {
            let client_id = normalize_client_id(client_id)?;
            tx.query_row(
                "INSERT INTO music_services (kind, display_name, client_id, enabled, status,
                                             created_utc_ms, updated_utc_ms)
                 VALUES ('spotify', ?1, ?2, 1, 'signed_out', ?3, ?3) RETURNING id",
                params![name, client_id, now],
                |r| r.get(0),
            )?
        }
        NewService::Lastfm {
            username,
            protected_key,
        } => {
            let username = normalize_username(username)?;
            let taken: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM music_services
                                WHERE kind = 'lastfm' AND lower(username) = lower(?1))",
                [&username],
                |r| r.get(0),
            )?;
            if taken {
                return Err(Error::Conflict(
                    "this Last.fm profile is already connected".into(),
                ));
            }
            let id = tx.query_row(
                "INSERT INTO music_services (kind, display_name, username, enabled, status,
                                             created_utc_ms, updated_utc_ms)
                 VALUES ('lastfm', ?1, ?2, 1, 'signed_in', ?3, ?3) RETURNING id",
                params![name, username, now],
                |r| r.get(0),
            )?;
            put_secret(&tx, id, protected_key, now)?;
            id
        }
    };
    tx.commit()?;
    Ok(id)
}

fn put_secret(conn: &Connection, id: i64, protected: &[u8], now: UtcMillis) -> Result<()> {
    if !(16..=8192).contains(&protected.len()) {
        return Err(ValidationError::new("secret", "unexpected size").into());
    }
    conn.execute(
        "INSERT INTO music_service_secrets (service_id, protected, created_utc_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (service_id) DO UPDATE SET protected = excluded.protected,
                                                created_utc_ms = excluded.created_utc_ms",
        params![id, protected, now],
    )?;
    Ok(())
}

/// Remove an account and its secret. Its recorded plays stay (under its
/// source). Returns whether it existed.
pub fn remove_service(conn: &Connection, id: i64) -> Result<bool> {
    Ok(conn.execute("DELETE FROM music_services WHERE id = ?1", [id])? > 0)
}

pub fn set_enabled(conn: &Connection, id: i64, enabled: bool, now: UtcMillis) -> Result<()> {
    require(conn, id)?;
    conn.execute(
        "UPDATE music_services SET enabled = ?1, updated_utc_ms = ?2 WHERE id = ?3",
        params![enabled, now, id],
    )?;
    Ok(())
}

/// Changes of `configure_music_service`.
#[derive(Debug, Clone, Default)]
pub struct Configure<'a> {
    pub display_name: Option<&'a str>,
    /// Spotify: another Client ID signs the account out (tokens belong to
    /// the app that issued them).
    pub client_id: Option<&'a str>,
    /// Last.fm: a new (protected) API key; the account is signed in again.
    pub protected_key: Option<&'a [u8]>,
}

pub fn configure(
    conn: &mut Connection,
    id: i64,
    change: &Configure<'_>,
    now: UtcMillis,
) -> Result<ServiceRow> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row = require(&tx, id)?;
    if let Some(name) = change.display_name {
        let name = check_name("display name", name, 100)?;
        tx.execute(
            "UPDATE music_services SET display_name = ?1, updated_utc_ms = ?2 WHERE id = ?3",
            params![name, now, id],
        )?;
    }
    if let Some(client_id) = change.client_id {
        if row.kind != MusicServiceKind::Spotify {
            return Err(ValidationError::new("client id", "only for Spotify").into());
        }
        let client_id = normalize_client_id(client_id)?;
        if row.client_id.as_deref() != Some(client_id.as_str()) {
            tx.execute(
                "DELETE FROM music_service_secrets WHERE service_id = ?1",
                [id],
            )?;
            tx.execute(
                "UPDATE music_services SET client_id = ?1, status = 'signed_out',
                        updated_utc_ms = ?2 WHERE id = ?3",
                params![client_id, now, id],
            )?;
        }
    }
    if let Some(key) = change.protected_key {
        if row.kind != MusicServiceKind::Lastfm {
            return Err(ValidationError::new("api key", "only for Last.fm").into());
        }
        put_secret(&tx, id, key, now)?;
        tx.execute(
            "UPDATE music_services SET status = 'signed_in', last_error = NULL,
                    updated_utc_ms = ?1 WHERE id = ?2",
            params![now, id],
        )?;
    }
    let row = require(&tx, id)?;
    tx.commit()?;
    Ok(row)
}

/// Spotify: store the account and its (protected) tokens. Signing in with
/// another account than the one this row was used with is refused
/// (`Conflict`): its plays would be mixed; remove and add the account again.
pub fn set_signed_in(
    conn: &mut Connection,
    id: i64,
    client_id: &str,
    account_id: &str,
    account_name: Option<&str>,
    protected: &[u8],
    now: UtcMillis,
) -> Result<ServiceRow> {
    let account_id = check_name("account id", account_id, 128)?;
    let account_name = match account_name.map(str::trim).filter(|n| !n.is_empty()) {
        Some(n) => Some(check_name(
            "account name",
            &n.chars().take(128).collect::<String>(),
            128,
        )?),
        None => None,
    };
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row = require(&tx, id)?;
    if !row
        .client_id
        .as_deref()
        .is_some_and(|id| id.eq_ignore_ascii_case(client_id))
    {
        return Err(Error::Conflict(
            "Spotify Client ID changed during sign-in; start sign-in again".into(),
        ));
    }
    if let Some(old) = &row.account_id {
        if old != &account_id {
            return Err(Error::Conflict(
                "this entry was used with another Spotify account; remove it and add it again \
                 to sign in with a different account"
                    .into(),
            ));
        }
    }
    put_secret(&tx, id, protected, now)?;
    tx.execute(
        "UPDATE music_services SET account_id = ?1, account_name = ?2, status = 'signed_in',
                last_error = NULL, updated_utc_ms = ?3 WHERE id = ?4",
        params![account_id, account_name, now, id],
    )?;
    let row = require(&tx, id)?;
    tx.commit()?;
    Ok(row)
}

/// Replace the stored secret (refreshed Spotify tokens). Nothing happens if
/// the account was removed or signed out meanwhile.
pub fn update_secret(conn: &Connection, id: i64, protected: &[u8], now: UtcMillis) -> Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM music_service_secrets WHERE service_id = ?1)",
        [id],
        |r| r.get(0),
    )?;
    if exists {
        put_secret(conn, id, protected, now)?;
    }
    Ok(())
}

/// The service refused the secret: show it; `forget` also deletes it.
pub fn set_auth_failed(
    conn: &Connection,
    id: i64,
    forget: bool,
    message: &str,
    now: UtcMillis,
) -> Result<()> {
    if forget {
        conn.execute(
            "DELETE FROM music_service_secrets WHERE service_id = ?1",
            [id],
        )?;
    }
    conn.execute(
        "UPDATE music_services SET status = 'auth_failed', last_error = ?1, updated_utc_ms = ?2
         WHERE id = ?3",
        params![clip(message), now, id],
    )?;
    Ok(())
}

/// The secret was accepted again after a refusal.
pub fn mark_signed_in(conn: &Connection, id: i64, now: UtcMillis) -> Result<()> {
    conn.execute(
        "UPDATE music_services SET status = 'signed_in', updated_utc_ms = ?1
         WHERE id = ?2 AND status = 'auth_failed'
           AND EXISTS (SELECT 1 FROM music_service_secrets WHERE service_id = ?2)",
        params![now, id],
    )?;
    Ok(())
}

pub fn load_secret(conn: &Connection, id: i64) -> Result<Option<Vec<u8>>> {
    Ok(conn
        .query_row(
            "SELECT protected FROM music_service_secrets WHERE service_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

fn clip(s: &str) -> String {
    s.chars().take(1000).collect()
}

/// Record a sync attempt: `error` `None` = success.
pub fn record_sync(
    conn: &Connection,
    id: i64,
    error: Option<&str>,
    counts: &MusicSyncCounts,
    now: UtcMillis,
) -> Result<()> {
    let json = serde_json::to_string(counts).unwrap_or_else(|_| "{}".into());
    match error {
        None => conn.execute(
            "UPDATE music_services SET last_attempt_utc_ms = ?1, last_success_utc_ms = ?1,
                    last_error = NULL, counts_json = ?2, updated_utc_ms = ?1 WHERE id = ?3",
            params![now, json, id],
        )?,
        Some(m) => conn.execute(
            "UPDATE music_services SET last_attempt_utc_ms = ?1, last_error = ?2,
                    counts_json = ?3, updated_utc_ms = ?1 WHERE id = ?4",
            params![now, clip(m), json, id],
        )?,
    };
    Ok(())
}

/// Plays stored under an account's source.
pub fn play_count(conn: &Connection, kind: MusicServiceKind, id: i64) -> Result<u64> {
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM activity_spans WHERE source_id = ?1",
        [source_id(kind, id)],
        |r| r.get(0),
    )?;
    Ok(n as u64)
}

/// Start the Last.fm backfill window (only if it has none yet).
pub fn start_backfill(conn: &Connection, id: i64, to_s: i64) -> Result<Backfill> {
    conn.execute(
        "UPDATE music_services SET backfill_to_s = ?1, backfill_page = 1, backfill_pages = NULL,
                backfill_next_ms = NULL, backfill_done = 0,
                cursor_utc_ms = coalesce(cursor_utc_ms, ?1 * 1000)
         WHERE id = ?2 AND backfill_to_s IS NULL",
        params![to_s, id],
    )?;
    Ok(require(conn, id)?.backfill)
}

// ---------------------------------------------------------------- track lengths

/// Cached Last.fm track lengths of `keys`: key -> `Some(length)` or `None`
/// (looked up, unknown). Keys never looked up are absent.
pub fn track_lengths(conn: &Connection, keys: &[&str]) -> Result<HashMap<String, Option<i64>>> {
    let mut stmt =
        conn.prepare_cached("SELECT length_ms FROM music_track_lengths WHERE canonical_key = ?1")?;
    let mut out = HashMap::new();
    for k in keys {
        if let Some(len) = stmt
            .query_row([k], |r| r.get::<_, Option<i64>>(0))
            .optional()?
        {
            out.insert((*k).to_owned(), len);
        }
    }
    Ok(out)
}

pub fn put_track_length(
    conn: &Connection,
    key: &str,
    length_ms: Option<i64>,
    now: UtcMillis,
) -> Result<()> {
    if key.is_empty() || key.len() > 512 {
        return Err(ValidationError::new("track key", "1-512 bytes").into());
    }
    let length_ms = length_ms.filter(|l| (1..=86_400_000).contains(l));
    conn.execute(
        "INSERT INTO music_track_lengths (canonical_key, length_ms, fetched_utc_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (canonical_key) DO UPDATE SET length_ms = excluded.length_ms,
                                                   fetched_utc_ms = excluded.fetched_utc_ms",
        params![key, length_ms, now],
    )?;
    Ok(())
}

/// Estimated bytes of Last.fm-sourced data (every Last.fm account): the
/// strings of each play (external id, metadata, item name), a fixed
/// per-row overhead, and the length cache. An over-estimate on purpose.
pub fn lastfm_stored_bytes(conn: &Connection) -> Result<u64> {
    let (n, strings): (i64, i64) = conn.query_row(
        "SELECT count(*), coalesce(sum(length(a.external_id)
                                       + coalesce(length(a.provider_metadata), 0)
                                       + length(s.detected_name)), 0)
         FROM activity_spans AS a JOIN subjects AS s ON s.id = a.subject_id
         WHERE a.source_id >= 'lastfm.' AND a.source_id < 'lastfm/'",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let cache: i64 = conn.query_row(
        "SELECT coalesce(sum(length(canonical_key) + 40), 0) FROM music_track_lengths",
        [],
        |r| r.get(0),
    )?;
    Ok(n as u64 * ROW_OVERHEAD_BYTES + strings as u64 + cache as u64)
}

/// The estimate [`lastfm_stored_bytes`] adds for one play.
pub fn play_bytes(play: &ServicePlay) -> u64 {
    ROW_OVERHEAD_BYTES
        + play.external_id.len() as u64
        + play
            .metadata
            .as_ref()
            .map_or(0, |m| m.to_json_string().len() as u64)
        + play.subject.detected_name.len() as u64
}

// ---------------------------------------------------------------- plays

/// One play to store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePlay {
    pub external_id: String,
    pub subject: SubjectRef,
    pub start_ms: UtcMillis,
    pub end_ms: UtcMillis,
    pub start_tz_offset_min: TzOffsetMin,
    pub end_tz_offset_min: TzOffsetMin,
    pub confidence: Confidence,
    pub metadata: Option<ProviderMetadata>,
}

/// What a batch did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayCounts {
    pub inserted: u64,
    pub already_present: u64,
    pub skipped_live: u64,
    pub skipped_duplicate: u64,
    pub replaced: u64,
    pub skipped_invalid: u64,
    /// Estimated bytes of the inserted plays ([`play_bytes`]).
    pub bytes: u64,
}

/// Where the account's import stands after a batch (stored with it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// New cursor (newest play stored), if it moved forward.
    pub cursor_utc_ms: Option<UtcMillis>,
    /// New backfill position (Last.fm).
    pub backfill: Option<Backfill>,
}

/// Spans of the music services overlapping a play of `subject_id`.
#[derive(Debug, Default)]
pub(crate) struct ServiceOverlaps {
    /// A shown span of the Spotify file import (`spotify.import`; removable).
    pub import: Option<i64>,
    /// Shown Spotify live spans (`spotify.live.*`).
    pub live: Vec<i64>,
    /// Shown Last.fm spans.
    pub lastfm: Vec<i64>,
}

impl ServiceOverlaps {
    /// A shown Spotify copy of either kind.
    pub fn spotify(&self) -> Option<i64> {
        self.import.or_else(|| self.live.first().copied())
    }
}

/// Shown spans of the other music sources (not `own_source`) that are the
/// same play as `[s, e)` of `subject_id` (8a's overlap rule).
pub(crate) fn service_overlaps(
    conn: &Connection,
    subject_id: i64,
    own_source: &str,
    s: i64,
    e: i64,
) -> Result<ServiceOverlaps> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.id, a.source_id, a.start_utc_ms, a.end_utc_ms
         FROM activity_spans AS a
         WHERE a.subject_id = ?1 AND a.kind = 'media_playback'
           AND a.start_utc_ms < ?3 AND a.start_utc_ms > ?2 - ?5
           AND a.external_id IS NOT NULL AND a.source_id <> ?4
           AND (a.source_id = 'spotify.import'
                OR (a.source_id >= 'spotify.live.' AND a.source_id < 'spotify.live/')
                OR (a.source_id >= 'lastfm.' AND a.source_id < 'lastfm/'))
           AND NOT EXISTS (SELECT 1 FROM import_hidden AS h WHERE h.span_id = a.id)",
    )?;
    let rows = stmt.query_map(
        params![subject_id, s, e, own_source, OVERLAP_LOOKBACK_MS],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<i64>>(3)?,
            ))
        },
    )?;
    let mut out = ServiceOverlaps::default();
    for row in rows {
        let (id, source, a, b) = row?;
        let Some(b) = b else { continue };
        if !mostly_overlaps(s, e, a, b) {
            continue;
        }
        if is_lastfm(&source) {
            out.lastfm.push(id);
        } else if is_spotify_live(&source) {
            out.live.push(id);
        } else {
            out.import.get_or_insert(id);
        }
    }
    Ok(out)
}

/// Hide a play that a better copy of the same play replaces (inside the
/// caller's transaction): an exclusion correction (unless the user already
/// excluded it), `import_hidden`, and the `music_replaced` mark, so
/// [`recheck_replaced`] can show it again when no better copy is left.
/// Returns whether it was hidden now.
pub(crate) fn hide_replaced(tx: &Connection, span_id: i64, now: UtcMillis) -> Result<bool> {
    let source: Option<String> = tx
        .query_row(
            "SELECT source_id FROM activity_spans WHERE id = ?1",
            [span_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(source) = source else {
        return Ok(false);
    };
    let already_hidden: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM import_hidden WHERE span_id = ?1)",
        [span_id],
        |r| r.get(0),
    )?;
    if already_hidden {
        return Ok(false);
    }
    let already_excluded = edits::span_correction(tx, span_id)?.excluded;
    if !already_excluded {
        edits::set_span_excluded_on(tx, span_id, true, None, None, now)?;
    }
    tx.execute(
        "INSERT INTO import_hidden (span_id, source_id, excluded_by_import, hidden_utc_ms)
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT (span_id) DO NOTHING",
        params![span_id, source, !already_excluded, now],
    )?;
    tx.execute(
        "INSERT INTO music_replaced (span_id, hidden_utc_ms) VALUES (?1, ?2)
         ON CONFLICT (span_id) DO NOTHING",
        params![span_id, now],
    )?;
    Ok(true)
}

/// After better copies may have gone (an import was removed): show again
/// every replaced play starting in `[from - lookback, to]` that no shown
/// better copy covers any more (inside the caller's transaction). Spotify
/// live plays are checked before Last.fm plays, so a Spotify play shown
/// again keeps its Last.fm copy hidden. Returns how many were shown.
pub(crate) fn recheck_replaced(
    tx: &Connection,
    from: UtcMillis,
    to: UtcMillis,
    now: UtcMillis,
) -> Result<u64> {
    let candidates: Vec<(i64, i64, String, i64, i64, bool)> = {
        let mut stmt = tx.prepare(
            "SELECT a.id, a.subject_id, a.source_id, a.start_utc_ms, a.end_utc_ms,
                    coalesce(h.excluded_by_import, 0)
             FROM music_replaced AS r
             JOIN activity_spans AS a ON a.id = r.span_id
             LEFT JOIN import_hidden AS h ON h.span_id = a.id
             WHERE a.start_utc_ms > ?1 - ?3 AND a.start_utc_ms <= ?2
               AND a.end_utc_ms IS NOT NULL
             ORDER BY (a.source_id >= 'lastfm.' AND a.source_id < 'lastfm/'), a.id",
        )?;
        stmt.query_map(params![from, to, OVERLAP_LOOKBACK_MS], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut shown = 0;
    for (span_id, subject_id, source, s, e, by_import) in candidates {
        let better = service_overlaps(tx, subject_id, &source, s, e)?;
        if better.spotify().is_some() || (is_lastfm(&source) && !better.lastfm.is_empty()) {
            continue;
        }
        tx.execute("DELETE FROM import_hidden WHERE span_id = ?1", [span_id])?;
        tx.execute("DELETE FROM music_replaced WHERE span_id = ?1", [span_id])?;
        if by_import {
            edits::set_span_excluded_on(tx, span_id, false, None, None, now)?;
        }
        if is_spotify_live(&source) && !edits::span_correction(tx, span_id)?.excluded {
            for copy in better.lastfm {
                hide_replaced(tx, copy, now)?;
            }
        }
        shown += 1;
    }
    Ok(shown)
}

/// Store a batch of plays of account `id` and its new position (one
/// IMMEDIATE transaction). Idempotent: a play already stored (same external
/// id) is counted as present. An account removed meanwhile writes nothing
/// (`NotFound`).
pub fn apply_plays(
    conn: &mut Connection,
    id: i64,
    plays: &[ServicePlay],
    progress: Progress,
    cache: &mut SubjectCache,
    now: UtcMillis,
) -> Result<PlayCounts> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let row = require(&tx, id)?;
    let source_name = source_id(row.kind, id);
    let source = SourceId::new(source_name.clone())?;
    let label: String = match row.kind {
        MusicServiceKind::Spotify => format!("Spotify ({})", row.display_name),
        MusicServiceKind::Lastfm => format!("Last.fm ({})", row.display_name),
    }
    .chars()
    .take(128)
    .collect();
    spans::ensure_source(&tx, &source, SourceKind::ExternalImport, &label)?;
    let device: String = tx.query_row("SELECT id FROM devices WHERE is_local = 1", [], |r| {
        r.get(0)
    })?;
    let mut counts = PlayCounts::default();
    let (from, to) = plays.iter().fold((i64::MAX, i64::MIN), |(f, t), p| {
        (f.min(p.start_ms), t.max(p.end_ms))
    });
    let live = if plays.is_empty() {
        file_imports::LiveSpans::default()
    } else {
        file_imports::live_spans(&tx, from, to, now)?
    };
    let mut exists = tx.prepare_cached(
        "SELECT EXISTS (SELECT 1 FROM activity_spans WHERE source_id = ?1 AND external_id = ?2)",
    )?;
    for play in plays {
        if play.end_ms <= play.start_ms {
            counts.skipped_invalid += 1;
            continue;
        }
        if exists.query_row(params![source_name, play.external_id], |r| {
            r.get::<_, bool>(0)
        })? {
            counts.already_present += 1;
            continue;
        }
        if live.covers(&play.subject, play.start_ms, play.end_ms) {
            counts.skipped_live += 1;
            continue;
        }
        let subject_id = match file_imports_subject(&tx, cache, &play.subject, now) {
            Ok(sid) => sid,
            Err(Error::Invalid(_)) => {
                counts.skipped_invalid += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        let others = service_overlaps(&tx, subject_id, &source_name, play.start_ms, play.end_ms)?;
        // A copy that loses only to the (removable) file import is stored
        // hidden, so removing the import shows it again.
        let (replace, hide_new) = match row.kind {
            MusicServiceKind::Spotify => {
                if !others.live.is_empty() {
                    counts.skipped_duplicate += 1;
                    continue;
                }
                if others.import.is_some() {
                    (Vec::new(), true)
                } else {
                    (others.lastfm, false)
                }
            }
            MusicServiceKind::Lastfm => {
                if !others.live.is_empty() || !others.lastfm.is_empty() {
                    counts.skipped_duplicate += 1;
                    continue;
                }
                (Vec::new(), others.import.is_some())
            }
        };
        let span = ImportedSpan {
            source: source.clone(),
            external_id: play.external_id.clone(),
            subject: play.subject.clone(),
            kind: ActivityKind::MediaPlayback,
            start_ms: play.start_ms,
            end_ms: play.end_ms,
            start_tz_offset_min: play.start_tz_offset_min,
            end_tz_offset_min: play.end_tz_offset_min,
            tracking: TrackingMethod::ImportedEstimated,
            confidence: play.confidence,
            device: DeviceHint::Local,
            metadata: play.metadata.clone(),
        };
        match spans::insert_imported_span(&tx, &span, subject_id, &device, now) {
            Ok(true) if hide_new => {
                let new_id = tx.last_insert_rowid();
                hide_replaced(&tx, new_id, now)?;
                counts.skipped_duplicate += 1;
                counts.bytes += play_bytes(play);
            }
            Ok(true) => {
                counts.inserted += 1;
                counts.bytes += play_bytes(play);
            }
            Ok(false) => counts.already_present += 1,
            Err(Error::Invalid(_)) => {
                counts.skipped_invalid += 1;
                continue;
            }
            Err(e) => return Err(e),
        }
        for hidden in replace {
            if hide_replaced(&tx, hidden, now)? {
                counts.replaced += 1;
            }
        }
    }
    drop(exists);
    if let Some(cursor) = progress.cursor_utc_ms {
        tx.execute(
            "UPDATE music_services SET cursor_utc_ms = max(coalesce(cursor_utc_ms, 0), ?1)
             WHERE id = ?2",
            params![cursor, id],
        )?;
    }
    if let Some(b) = progress.backfill {
        tx.execute(
            "UPDATE music_services SET backfill_to_s = ?1, backfill_page = ?2, backfill_pages = ?3,
                    backfill_next_ms = ?4, backfill_done = ?5
             WHERE id = ?6",
            params![
                b.to_s,
                i64::from(b.page.max(1)),
                b.pages.map(i64::from),
                b.next_ms,
                b.done,
                id
            ],
        )?;
    }
    tx.commit()?;
    Ok(counts)
}

fn file_imports_subject(
    tx: &Connection,
    cache: &mut SubjectCache,
    subject: &SubjectRef,
    now: UtcMillis,
) -> Result<i64> {
    let key = (subject.kind, subject.canonical_key.clone());
    if let Some(id) = cache.get(&key) {
        return Ok(*id);
    }
    let id = spans::resolve_subject(tx, subject, now)?;
    if cache.len() >= file_imports::MAX_CACHED_SUBJECTS {
        cache.clear();
    }
    cache.insert(key, id);
    Ok(id)
}

/// Whether `source` belongs to a music service (for the views).
pub fn is_music_service_source(source: &str) -> bool {
    is_spotify_live(source) || is_lastfm(source) || source == SPOTIFY_SOURCE
}
