//! Media servers (Feature 7b): the `media_servers` rows, their encrypted
//! access tokens, the Cinemeta title cache and the history import.
//!
//! * Tokens are stored only as DPAPI-protected blobs (the engine encrypts
//!   before calling [`set_signed_in`]); nothing here ever sees a plain token.
//! * Live playback is stored by the media tracker under
//!   [`live_source_id`]; imported history under [`history_source_id`]
//!   through the generic mirror ([`crate::imports`]) with the same guard
//!   rules as the GameLobbies import (ADR 0004), plus two media rules:
//!   - the server prunes old history on its own, so only imported plays
//!     starting at or after the oldest play the server still returns can be
//!     hidden ([`crate::imports::plan_mirror_since`]);
//!   - a play that overlaps a live span of the same item from the same
//!     server is not imported (live tracking already recorded it).

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::query::{HistoryAvailability, MediaServerKind, MediaServerSyncCounts};
use twologit_core::{SourceId, SourceKind, SubjectKind, UtcMillis, ValidationError};

use crate::error::{Error, Result};
use crate::games::{self as store, SyncState};
use crate::imports::{self, MirrorItem};
use crate::spans;

/// A sync would hide more than this share (percent) of the shown plays ...
pub const GUARD_MAX_PERCENT: usize = 30;
/// ... and more than this many: held back for the user.
pub const GUARD_MIN_HIDDEN: usize = 3;
/// Most servers a user can add.
pub const MAX_SERVERS: i64 = 16;

/// One `media_servers` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRow {
    pub id: i64,
    pub kind: MediaServerKind,
    pub display_name: String,
    pub base_url: String,
    pub user_id: Option<String>,
    pub user_name: Option<String>,
    pub enabled: bool,
    /// `signed_out`, `signed_in` or `auth_failed`.
    pub status: String,
    pub server_identity: Option<String>,
    pub history: HistoryAvailability,
    pub history_message: Option<String>,
    pub has_secret: bool,
}

/// `jellyfin.<id>` / `plex.<id>`: live spans of a server.
pub fn live_source_id(kind: MediaServerKind, id: i64) -> String {
    format!("{}.{id}", kind.as_str())
}

/// `jellyfin.<id>.history` / `plex.<id>.history`: imported history.
pub fn history_source_id(kind: MediaServerKind, id: i64) -> String {
    format!("{}.{id}.history", kind.as_str())
}

fn history_str(h: HistoryAvailability) -> &'static str {
    match h {
        HistoryAvailability::Unknown => "unknown",
        HistoryAvailability::Available => "available",
        HistoryAvailability::Unavailable => "unavailable",
    }
}

fn parse_history(s: &str) -> HistoryAvailability {
    match s {
        "available" => HistoryAvailability::Available,
        "unavailable" => HistoryAvailability::Unavailable,
        _ => HistoryAvailability::Unknown,
    }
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

const COLUMNS: &str = "m.id, m.kind, m.display_name, m.base_url, m.user_id, m.user_name, m.enabled,
     m.status, m.server_identity, m.history, m.history_message,
     EXISTS (SELECT 1 FROM media_server_secrets AS s WHERE s.server_id = m.id)";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(ServerRow, String)> {
    let kind: String = r.get(1)?;
    Ok((
        ServerRow {
            id: r.get(0)?,
            kind: MediaServerKind::Jellyfin,
            display_name: r.get(2)?,
            base_url: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
            user_id: r.get(4)?,
            user_name: r.get(5)?,
            enabled: r.get(6)?,
            status: r.get(7)?,
            server_identity: r.get(8)?,
            history: parse_history(&r.get::<_, String>(9)?),
            history_message: r.get(10)?,
            has_secret: r.get(11)?,
        },
        kind,
    ))
}

fn finish(rows: Vec<(ServerRow, String)>) -> Result<Vec<ServerRow>> {
    rows.into_iter()
        .filter(|(_, kind)| kind != "stremio")
        .map(|(mut row, kind)| {
            row.kind = MediaServerKind::parse(&kind).ok_or(Error::BadStoredValue {
                column: "media_servers.kind",
                value: kind,
            })?;
            Ok(row)
        })
        .collect()
}

/// All Jellyfin / Plex servers, oldest first.
pub fn list_servers(conn: &Connection) -> Result<Vec<ServerRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM media_servers AS m ORDER BY m.id"
    ))?;
    let rows = stmt
        .query_map([], row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    finish(rows)
}

pub fn get_server(conn: &Connection, id: i64) -> Result<Option<ServerRow>> {
    let found = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM media_servers AS m WHERE m.id = ?1"),
            [id],
            row,
        )
        .optional()?;
    Ok(finish(found.into_iter().collect())?.pop())
}

fn require(conn: &Connection, id: i64) -> Result<ServerRow> {
    get_server(conn, id)?.ok_or_else(|| Error::NotFound(format!("media server {id}")))
}

/// Add a server. `base_url` must already be validated and normalised by the
/// engine (address policy); this only re-checks its shape.
pub fn add_server(
    conn: &Connection,
    kind: MediaServerKind,
    display_name: &str,
    base_url: &str,
    now: UtcMillis,
) -> Result<i64> {
    let name = check_name("server name", display_name, 100)?;
    if !(base_url.starts_with("http://") || base_url.starts_with("https://"))
        || base_url.len() > 512
        || base_url.contains(['?', '#', '@', ' '])
    {
        return Err(ValidationError::new("server address", "must be an http(s) address").into());
    }
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM media_servers WHERE kind <> 'stremio'",
        [],
        |r| r.get(0),
    )?;
    if count >= MAX_SERVERS {
        return Err(Error::Conflict(format!(
            "at most {MAX_SERVERS} media servers can be added"
        )));
    }
    Ok(conn.query_row(
        "INSERT INTO media_servers (kind, display_name, base_url, enabled, status, history,
                                    created_utc_ms, updated_utc_ms)
         VALUES (?1, ?2, ?3, 1, 'signed_out', 'unknown', ?4, ?4) RETURNING id",
        params![kind.as_str(), name, base_url, now],
        |r| r.get(0),
    )?)
}

/// Remove a server, its token and its sync state. Its recorded playback
/// stays (under its sources). Returns whether it existed.
pub fn remove_server(conn: &mut Connection, id: i64) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(server) = get_server(&tx, id)? else {
        return Ok(false);
    };
    tx.execute(
        "DELETE FROM sync_state WHERE source_id = ?1",
        [history_source_id(server.kind, id)],
    )?;
    tx.execute("DELETE FROM media_servers WHERE id = ?1", [id])?;
    tx.commit()?;
    Ok(true)
}

pub fn set_enabled(conn: &Connection, id: i64, enabled: bool, now: UtcMillis) -> Result<()> {
    require(conn, id)?;
    conn.execute(
        "UPDATE media_servers SET enabled = ?1, updated_utc_ms = ?2 WHERE id = ?3",
        params![enabled, now, id],
    )?;
    Ok(())
}

/// Store the account and its DPAPI-protected token (one transaction). A
/// sign-in with another account on the same server is refused while the
/// server has recorded playback of the first one would be mixed: the caller
/// removes and re-adds the server instead (`Conflict`).
pub fn set_signed_in(
    conn: &mut Connection,
    id: i64,
    user_id: &str,
    user_name: &str,
    protected_token: &[u8],
    now: UtcMillis,
) -> Result<ServerRow> {
    let user_id = check_name("account id", user_id, 128)?;
    let user_name = check_name("account name", user_name, 128)?;
    if !(16..=8192).contains(&protected_token.len()) {
        return Err(ValidationError::new("token", "unexpected size").into());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let server = require(&tx, id)?;
    if let Some(old) = &server.user_id {
        if !old.eq_ignore_ascii_case(&user_id) {
            return Err(Error::Conflict(
                "this server was used with another account; remove it and add it again to \
                 sign in with a different account"
                    .into(),
            ));
        }
    }
    tx.execute(
        "UPDATE media_servers SET user_id = ?1, user_name = ?2, status = 'signed_in',
                updated_utc_ms = ?3 WHERE id = ?4",
        params![user_id, user_name, now, id],
    )?;
    tx.execute(
        "INSERT INTO media_server_secrets (server_id, protected, created_utc_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT (server_id) DO UPDATE SET protected = excluded.protected,
                                               created_utc_ms = excluded.created_utc_ms",
        params![id, protected_token, now],
    )?;
    let row = require(&tx, id)?;
    tx.commit()?;
    Ok(row)
}

/// The server refused the token: forget it (the user signs in again).
pub fn set_auth_failed(conn: &Connection, id: i64, now: UtcMillis) -> Result<()> {
    conn.execute(
        "DELETE FROM media_server_secrets WHERE server_id = ?1",
        [id],
    )?;
    conn.execute(
        "UPDATE media_servers SET status = 'auth_failed', updated_utc_ms = ?1 WHERE id = ?2",
        params![now, id],
    )?;
    Ok(())
}

/// The server refused the token once: show it, keep the token (a one-off
/// refusal, e.g. by a reverse proxy, must not cost the sign-in).
pub fn mark_auth_failed(conn: &Connection, id: i64, now: UtcMillis) -> Result<()> {
    conn.execute(
        "UPDATE media_servers SET status = 'auth_failed', updated_utc_ms = ?1
         WHERE id = ?2 AND status <> 'auth_failed'",
        params![now, id],
    )?;
    Ok(())
}

/// The token was accepted again after a refusal.
pub fn mark_signed_in(conn: &Connection, id: i64, now: UtcMillis) -> Result<()> {
    conn.execute(
        "UPDATE media_servers SET status = 'signed_in', updated_utc_ms = ?1
         WHERE id = ?2 AND status = 'auth_failed'
           AND EXISTS (SELECT 1 FROM media_server_secrets WHERE server_id = ?2)",
        params![now, id],
    )?;
    Ok(())
}

/// The DPAPI-protected token, if one is stored.
pub fn load_secret(conn: &Connection, id: i64) -> Result<Option<Vec<u8>>> {
    Ok(conn
        .query_row(
            "SELECT protected FROM media_server_secrets WHERE server_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

pub fn set_identity(conn: &Connection, id: i64, identity: &str, now: UtcMillis) -> Result<()> {
    let identity: String = identity.chars().take(128).collect();
    if identity.is_empty() {
        return Ok(());
    }
    conn.execute(
        "UPDATE media_servers SET server_identity = ?1, updated_utc_ms = ?2 WHERE id = ?3",
        params![identity, now, id],
    )?;
    Ok(())
}

pub fn set_history(
    conn: &Connection,
    id: i64,
    history: HistoryAvailability,
    message: Option<&str>,
    now: UtcMillis,
) -> Result<()> {
    let message: Option<String> = message.map(|m| m.chars().take(300).collect());
    conn.execute(
        "UPDATE media_servers SET history = ?1, history_message = ?2, updated_utc_ms = ?3
         WHERE id = ?4",
        params![history_str(history), message, now, id],
    )?;
    Ok(())
}

/// The random client id 2LogIt presents to media servers and plex.tv
/// (`app_meta.media_client_id`, created on first use; not the device id).
pub fn client_id(conn: &Connection) -> Result<String> {
    let meta = crate::meta::AppMeta::new(conn);
    meta.set_if_absent(
        "media_client_id",
        &uuid::Uuid::new_v4().simple().to_string(),
    )?;
    Ok(meta.get("media_client_id")?.unwrap_or_default())
}

// ---------------------------------------------------------------- Cinemeta cache

/// A cached Cinemeta answer: `(name, year, fetched)`; `name` `None` = not
/// found.
pub type CachedTitle = (Option<String>, Option<u16>, UtcMillis);

pub fn get_title(conn: &Connection, imdb_id: &str) -> Result<Option<CachedTitle>> {
    Ok(conn
        .query_row(
            "SELECT name, year, fetched_utc_ms FROM media_title_cache WHERE imdb_id = ?1",
            [imdb_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<i64>>(1)?
                        .and_then(|y| u16::try_from(y).ok()),
                    r.get(2)?,
                ))
            },
        )
        .optional()?)
}

pub fn put_title(
    conn: &Connection,
    imdb_id: &str,
    series: bool,
    name: Option<&str>,
    year: Option<u16>,
    now: UtcMillis,
) -> Result<()> {
    let name = match name {
        Some(n) => Some(check_name("title", n, 200)?),
        None => None,
    };
    conn.execute(
        "INSERT INTO media_title_cache (imdb_id, kind, name, year, fetched_utc_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (imdb_id) DO UPDATE SET kind = excluded.kind, name = excluded.name,
             year = excluded.year, fetched_utc_ms = excluded.fetched_utc_ms",
        params![
            imdb_id,
            if series { "series" } else { "movie" },
            name,
            year.map(i64::from),
            now
        ],
    )?;
    Ok(())
}

// ---------------------------------------------------------------- history import

/// One history sync of a server.
#[derive(Debug, Clone)]
pub struct HistorySync {
    pub kind: MediaServerKind,
    pub server_id: i64,
    pub display_name: String,
    pub items: Vec<MirrorItem>,
    /// Identity of the server (a different one than last time = the guard).
    pub fingerprint: Option<String>,
    /// Rows skipped while reading (bad times, unknown item length).
    pub invalid: u64,
    /// Apply even if the guard holds it back (`accept_changes`).
    pub accept: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryOutcome {
    pub guarded: Option<String>,
    pub counts: MediaServerSyncCounts,
    pub state: SyncState,
}

/// (kind, key) -> [(start, end)] of live spans.
type LiveSpans = HashMap<(String, String), Vec<(i64, i64)>>;

/// Live spans of `live_source`.
fn live_spans(conn: &Connection, live_source: &str, now: UtcMillis) -> Result<LiveSpans> {
    let mut stmt = conn.prepare(
        "SELECT s.kind, s.canonical_key, a.start_utc_ms, coalesce(a.end_utc_ms, max(?2, a.last_seen_utc_ms))
         FROM activity_spans AS a JOIN subjects AS s ON s.id = a.subject_id
         WHERE a.source_id = ?1 AND a.external_id IS NULL",
    )?;
    let rows = stmt.query_map(params![live_source, now], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut out: LiveSpans = HashMap::new();
    for row in rows {
        let (kind, key, start, end) = row?;
        out.entry((kind, key)).or_default().push((start, end));
    }
    Ok(out)
}

fn overlaps_live(live: &LiveSpans, kind: SubjectKind, key: &str, start: i64, end: i64) -> bool {
    live.get(&(kind.as_str().to_owned(), key.to_owned()))
        .is_some_and(|spans| spans.iter().any(|(s, e)| *s < end && *e > start))
}

/// Apply one history sync atomically (one IMMEDIATE transaction): plan,
/// guard, mirror, sync state. Idempotent.
pub fn apply_history_sync(
    conn: &mut Connection,
    req: &HistorySync,
    now: UtcMillis,
) -> Result<HistoryOutcome> {
    let source_id = history_source_id(req.kind, req.server_id);
    let source = SourceId::new(source_id.clone())?;
    let live_source = live_source_id(req.kind, req.server_id);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // A server removed while its sync ran: write nothing (no source, sync
    // state or plays come back).
    require(&tx, req.server_id)?;
    let name: String = format!("{} (history)", req.display_name)
        .chars()
        .take(128)
        .collect();
    spans::ensure_source(&tx, &source, SourceKind::ExternalImport, &name)?;
    let device: String = tx.query_row("SELECT id FROM devices WHERE is_local = 1", [], |r| {
        r.get(0)
    })?;
    let mut state =
        store::load_sync_state(&tx, &source_id)?.unwrap_or_else(|| SyncState::new(&source_id));
    let hide_from = req.items.iter().map(|i| i.start_ms).min();
    let mut plan = imports::plan_mirror_since(&tx, &source, &req.items, hide_from)?;
    let live = live_spans(&tx, &live_source, now)?;
    let before = plan.insert.len();
    plan.insert.retain(|&i| {
        let item = &req.items[i];
        !overlaps_live(
            &live,
            item.subject.kind,
            &item.subject.canonical_key,
            item.start_ms,
            item.end_ms,
        )
    });
    let mut counts = MediaServerSyncCounts {
        last_skipped_live: (before - plan.insert.len()) as u64,
        last_skipped_invalid: req.invalid,
        ..MediaServerSyncCounts::default()
    };
    let visible = plan.visible_before as usize;
    let replaced = matches!(
        (state.fingerprint.as_deref(), req.fingerprint.as_deref()),
        (Some(old), Some(new)) if old != new
    );
    let emptied = req.items.is_empty() && visible > 0;
    let mass =
        plan.hide.len() > GUARD_MIN_HIDDEN && plan.hide.len() * 100 > visible * GUARD_MAX_PERCENT;
    state.last_attempt_utc_ms = Some(now);
    let guard = if replaced {
        Some(
            "A different server answers at this address (its identity changed). Nothing was \
             changed; accept the changes to mirror its history as it is now."
                .to_owned(),
        )
    } else if emptied {
        Some(format!(
            "The server reports no play history, but {visible} plays were imported. Nothing was \
             changed; accept the changes to hide them."
        ))
    } else if mass {
        Some(format!(
            "This sync would hide {} of {visible} imported plays (deleted on the server). \
             Nothing was changed; accept the changes to apply it.",
            plan.hide.len()
        ))
    } else {
        None
    };
    let held = guard.is_some() && !req.accept;
    if !held {
        let applied = imports::apply_mirror(&tx, &source, &device, &req.items, &plan, now)?;
        counts.last_inserted = applied.inserted;
        counts.last_hidden = applied.hidden;
        counts.last_unhidden = applied.unhidden;
    }
    let (shown, hidden, _) = imports::mirror_counts(&tx, &source)?;
    counts.imported = shown;
    counts.hidden = hidden;
    if held {
        state.status = "guard".into();
        state.guard_warning.clone_from(&guard);
    } else {
        state.status = "ok".into();
        state.last_success_utc_ms = Some(now);
        state.guard_warning = None;
        // An unknown identity this time keeps the one seen before.
        if req.fingerprint.is_some() {
            state.fingerprint.clone_from(&req.fingerprint);
        }
    }
    state.last_error = None;
    state.counters_json = serde_json::to_string(&counts_json(&counts)).ok();
    store::save_sync_state(&tx, &state, now)?;
    tx.commit()?;
    Ok(HistoryOutcome {
        guarded: if held { guard } else { None },
        counts,
        state,
    })
}

fn counts_json(c: &MediaServerSyncCounts) -> serde_json::Value {
    serde_json::json!({
        "imported": c.imported,
        "hidden": c.hidden,
        "last_inserted": c.last_inserted,
        "last_hidden": c.last_hidden,
        "last_unhidden": c.last_unhidden,
        "last_skipped_live": c.last_skipped_live,
        "last_skipped_invalid": c.last_skipped_invalid,
    })
}

/// The counters stored with a sync state.
pub fn counts_from_state(state: &SyncState) -> MediaServerSyncCounts {
    let v: serde_json::Value = state
        .counters_json
        .as_deref()
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();
    let n = |k: &str| v.get(k).and_then(serde_json::Value::as_u64).unwrap_or(0);
    MediaServerSyncCounts {
        imported: n("imported"),
        hidden: n("hidden"),
        last_inserted: n("last_inserted"),
        last_hidden: n("last_hidden"),
        last_unhidden: n("last_unhidden"),
        last_skipped_live: n("last_skipped_live"),
        last_skipped_invalid: n("last_skipped_invalid"),
    }
}

/// Record a failed history sync.
pub fn record_history_failure(
    conn: &Connection,
    kind: MediaServerKind,
    server_id: i64,
    message: &str,
    now: UtcMillis,
) -> Result<SyncState> {
    require(conn, server_id)?;
    let source_id = history_source_id(kind, server_id);
    let mut state =
        store::load_sync_state(conn, &source_id)?.unwrap_or_else(|| SyncState::new(&source_id));
    state.status = "error".into();
    state.last_attempt_utc_ms = Some(now);
    state.last_error = Some(message.chars().take(1000).collect());
    state.guard_warning = None;
    store::save_sync_state(conn, &state, now)?;
    Ok(state)
}

/// The sync state of a server's history source.
pub fn history_state(
    conn: &Connection,
    kind: MediaServerKind,
    server_id: i64,
) -> Result<Option<SyncState>> {
    store::load_sync_state(conn, &history_source_id(kind, server_id))
}
