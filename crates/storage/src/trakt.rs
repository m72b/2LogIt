//! Single-account credentials and append-only Trakt watch history.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::{SourceId, SourceKind, UtcMillis};

use crate::error::{Error, Result};
use crate::imports::{MirrorItem, MirrorPlan, apply_mirror};
use crate::spans;

pub const SOURCE_ID: &str = "trakt.history";

pub struct Account {
    pub client_id: String,
    pub protected: Vec<u8>,
    pub last_sync_utc_ms: Option<UtcMillis>,
}

pub fn account(conn: &Connection) -> Result<Option<Account>> {
    Ok(conn
        .query_row(
            "SELECT client_id, protected, last_sync_utc_ms FROM trakt_account WHERE id = 1",
            [],
            |row| {
                Ok(Account {
                    client_id: row.get(0)?,
                    protected: row.get(1)?,
                    last_sync_utc_ms: row.get(2)?,
                })
            },
        )
        .optional()?)
}

/// Save refreshed credentials without losing the sync position for this app.
pub fn save_account(conn: &Connection, client_id: &str, protected: &[u8]) -> Result<()> {
    conn.execute(
        "INSERT INTO trakt_account (id, client_id, protected) VALUES (1, ?1, ?2)
         ON CONFLICT (id) DO UPDATE SET
             last_sync_utc_ms = CASE WHEN trakt_account.client_id = excluded.client_id
                                     THEN trakt_account.last_sync_utc_ms END,
             client_id = excluded.client_id,
             protected = excluded.protected",
        params![client_id, protected],
    )?;
    Ok(())
}

/// Disconnect the account and retain playback the user already imported.
pub fn clear_account(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM trakt_account WHERE id = 1", [])?;
    Ok(())
}

pub fn finish_sync(conn: &Connection, now: UtcMillis) -> Result<()> {
    let updated = conn.execute(
        "UPDATE trakt_account SET last_sync_utc_ms = max(coalesce(last_sync_utc_ms, ?1), ?1)
         WHERE id = 1",
        [now],
    )?;
    if updated == 0 {
        return Err(Error::NotFound("Trakt account is disconnected".into()));
    }
    Ok(())
}

/// Append a complete page. Replaying its event IDs is safe even if the
/// connection was lost before the sync's final success was saved.
pub fn apply_history(conn: &mut Connection, items: &[MirrorItem], now: UtcMillis) -> Result<u64> {
    if items.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let connected: bool =
        tx.query_row("SELECT EXISTS (SELECT 1 FROM trakt_account)", [], |row| {
            row.get(0)
        })?;
    if !connected {
        return Err(Error::NotFound("Trakt account is disconnected".into()));
    }
    let source = SourceId::new(SOURCE_ID.to_owned())?;
    spans::ensure_source(&tx, &source, SourceKind::ExternalImport, "Trakt")?;
    let device: String = tx.query_row("SELECT id FROM devices WHERE is_local = 1", [], |row| {
        row.get(0)
    })?;
    let plan = MirrorPlan {
        insert: (0..items.len()).collect(),
        ..MirrorPlan::default()
    };
    let counts = apply_mirror(&tx, &source, &device, items, &plan, now)?;
    tx.commit()?;
    Ok(counts.inserted)
}
