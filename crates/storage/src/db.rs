use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use twologit_core::AppPaths;

use crate::error::{Error, Result};
use crate::meta::AppMeta;
use crate::migrations;

pub(crate) const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Page cache of the read-only connection (KiB), kept small: it only
/// serves the occasional dashboard query.
const READER_CACHE_KIB: i64 = 1024;
/// Name given to the local device row; the user can rename it later. The
/// computer name is deliberately not stored.
pub const LOCAL_DEVICE_NAME: &str = "This PC";

/// An open, migrated 2LogIt database.
pub struct Database {
    conn: Connection,
    schema_version: i64,
    path: PathBuf,
    device_id: String,
}

impl Database {
    /// Open `<data dir>/2logit.db`.
    pub fn open_default(paths: &AppPaths) -> Result<Self> {
        paths.ensure_dirs()?;
        Self::open(&paths.database_path())
    }

    /// Open (creating if needed) the database at `path`, apply pragmas and
    /// run pending migrations.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let mut conn = Connection::open(path)?;
        configure(&conn)?;
        let schema_version = migrations::migrate(&mut conn)?;
        let meta = AppMeta::new(&conn);
        meta.initialise()?;
        let device_id = meta.device_id()?;
        crate::spans::ensure_local_device(&conn, &device_id, LOCAL_DEVICE_NAME)?;
        Ok(Self {
            conn,
            schema_version,
            path: path.to_path_buf(),
            device_id,
        })
    }

    pub fn schema_version(&self) -> i64 {
        self.schema_version
    }

    /// The database file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// This installation's device id (also the local row in `devices`).
    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// Mutable access for transactions (the writer thread).
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    pub fn app_meta(&self) -> AppMeta<'_> {
        AppMeta::new(&self.conn)
    }

    /// Escape hatch for repositories added by later features and for tests.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// A read-only connection for queries, used beside the single writer. With
/// WAL, readers never block the writer and the writer never blocks readers.
/// It never migrates: the schema must already be at this build's version.
pub struct ReadOnlyDatabase {
    conn: Connection,
    path: PathBuf,
}

impl ReadOnlyDatabase {
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.pragma_update(None, "query_only", "ON")?;
        conn.pragma_update(None, "cache_size", -READER_CACHE_KIB)?;
        let found = migrations::current_version(&conn)?;
        let expected = migrations::latest_version();
        if found != expected {
            return Err(Error::SchemaMismatch { found, expected });
        }
        Ok(Self {
            conn,
            path: path.to_path_buf(),
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Connection settings.
///
/// Durability trade-off (accepted): `journal_mode=WAL` with
/// `synchronous=NORMAL` never corrupts the database, but on power loss or an
/// OS crash the most recently committed transaction(s) may be lost, because
/// the WAL is not fsynced on every commit. A process crash loses nothing. For
/// activity tracking this is preferable to an fsync per write.
fn configure(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    // journal_mode returns the resulting mode as a row, so it needs a query.
    // SQLite silently keeps another mode where WAL is unavailable (e.g. some
    // network file systems), so check what we actually got.
    let mode =
        conn.pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get::<_, String>(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        tracing::warn!(
            journal_mode = %mode,
            "could not enable WAL journal mode; continuing with the reported mode"
        );
    }
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::migrations::{MIGRATIONS, latest_version};

    fn db_path() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nested").join("2logit.db");
        (tmp, path)
    }

    #[test]
    fn fresh_db_migrates() {
        let (_t, path) = db_path();
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version(), latest_version());
        assert_eq!(db.schema_version(), MIGRATIONS.len() as i64);
        let tables: Vec<String> = db
            .connection()
            .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<std::result::Result<_, _>>()
            .unwrap();
        assert_eq!(
            tables,
            [
                "activity_spans",
                "app_meta",
                "categories",
                "correction_history",
                "devices",
                "file_import_hides",
                "file_import_spans",
                "file_import_views",
                "file_imports",
                "game_candidates",
                "game_executables",
                "generic_cover_images",
                "import_hidden",
                "media_server_secrets",
                "media_servers",
                "media_title_cache",
                "media_views",
                "music_replaced",
                "music_service_secrets",
                "music_services",
                "music_track_lengths",
                "song_covers",
                "sources",
                "span_corrections",
                "span_tags",
                "sqlite_sequence",
                "subject_links",
                "subject_tags",
                "subjects",
                "sync_state",
                "tags",
                "trakt_account",
            ]
        );
        assert!(db.app_meta().created_at().unwrap().is_some());
    }

    #[test]
    fn reopen_is_idempotent_and_device_id_stable() {
        let (_t, path) = db_path();
        let (id, created) = {
            let db = Database::open(&path).unwrap();
            (
                db.app_meta().device_id().unwrap(),
                db.app_meta().created_at().unwrap(),
            )
        };
        assert_eq!(id.len(), 36, "uuid string");
        uuid::Uuid::parse_str(&id).unwrap();
        for _ in 0..3 {
            let db = Database::open(&path).unwrap();
            assert_eq!(db.schema_version(), latest_version());
            assert_eq!(db.app_meta().device_id().unwrap(), id);
            assert_eq!(db.app_meta().created_at().unwrap(), created);
        }
    }

    #[test]
    fn newer_database_is_rejected() {
        let (_t, path) = db_path();
        drop(Database::open(&path).unwrap());
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", latest_version() + 1)
                .unwrap();
        }
        match Database::open(&path) {
            Err(Error::SchemaTooNew { found, supported }) => {
                assert_eq!(found, latest_version() + 1);
                assert_eq!(supported, latest_version());
            }
            Err(other) => panic!("wrong error: {other}"),
            Ok(_) => panic!("newer database must be refused"),
        }
    }

    #[test]
    fn pragmas_applied() {
        let (_t, path) = db_path();
        let db = Database::open(&path).unwrap();
        let c = db.connection();
        let mode: String = c
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_lowercase(), "wal");
        let fk: i64 = c
            .pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
        let sync: i64 = c
            .pragma_query_value(None, "synchronous", |r| r.get(0))
            .unwrap();
        assert_eq!(sync, 1, "NORMAL");
        let busy: i64 = c
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap();
        assert_eq!(busy, BUSY_TIMEOUT.as_millis() as i64);
    }

    #[test]
    fn meta_get_set() {
        let (_t, path) = db_path();
        let db = Database::open(&path).unwrap();
        let m = db.app_meta();
        assert_eq!(m.get("k").unwrap(), None);
        m.set("k", "v1").unwrap();
        m.set("k", "v2").unwrap();
        assert_eq!(m.get("k").unwrap().as_deref(), Some("v2"));
        assert!(!m.set_if_absent("k", "v3").unwrap());
        assert_eq!(m.get("k").unwrap().as_deref(), Some("v2"));
    }
}
