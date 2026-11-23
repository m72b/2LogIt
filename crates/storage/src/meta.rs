use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use crate::error::Result;

pub const KEY_DEVICE_ID: &str = "device_id";
pub const KEY_CREATED_AT: &str = "created_at";

/// Repository for the `app_meta` key/value table.
pub struct AppMeta<'a> {
    conn: &'a Connection,
}

impl<'a> AppMeta<'a> {
    pub(crate) fn new(conn: &'a Connection) -> Self {
        Self { conn }
    }

    pub fn get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM app_meta WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO app_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Insert only if the key does not exist yet. Returns true if inserted.
    pub fn set_if_absent(&self, key: &str, value: &str) -> Result<bool> {
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO app_meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(n > 0)
    }

    /// The stable per-installation id (UUID v4), created on first use.
    pub fn device_id(&self) -> Result<String> {
        self.set_if_absent(KEY_DEVICE_ID, &uuid::Uuid::new_v4().to_string())?;
        // Present now, either just inserted or from a previous run.
        Ok(self.get(KEY_DEVICE_ID)?.unwrap_or_default())
    }

    /// Unix seconds when this database was first initialised.
    pub fn created_at(&self) -> Result<Option<i64>> {
        Ok(self.get(KEY_CREATED_AT)?.and_then(|v| v.parse().ok()))
    }

    /// Ensure the first-run metadata exists.
    pub(crate) fn initialise(&self) -> Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.set_if_absent(KEY_CREATED_AT, &now.to_string())?;
        self.device_id()?;
        Ok(())
    }
}
