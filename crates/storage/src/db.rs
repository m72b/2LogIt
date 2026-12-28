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
        back_up_before_update(&conn, path);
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

/// File name suffix of the copy made before an update changes the schema.
pub const UPDATE_BACKUP_SUFFIX: &str = ".before-update";
/// How long that copy is kept.
const UPDATE_BACKUP_DAYS: u64 = 14;
/// Tables with (encrypted) sign-ins or pictures.
const PRIVATE_TABLES: [&str; 5] = [
    "media_server_secrets",
    "music_service_secrets",
    "trakt_account",
    "song_covers",
    "generic_cover_images",
];

/// Empty [`PRIVATE_TABLES`] in the copy at `path`, leaving no bytes behind.
fn remove_private_rows(path: &Path) -> rusqlite::Result<()> {
    let copy = Connection::open(path)?;
    copy.pragma_update(None, "foreign_keys", "OFF")?;
    for table in PRIVATE_TABLES {
        if copy.table_exists(None, table)? {
            copy.execute(&format!("DELETE FROM {table}"), [])?;
        }
    }
    copy.execute_batch("VACUUM")?;
    copy.close().map_err(|(_, e)| e)
}

/// Keep a copy of an existing database before a newer build migrates it, next
/// to the original (`2logit.db.before-update`; one copy, the latest). A failed
/// copy (e.g. disk full) is logged and does not stop the update: every
/// migration is a transaction of its own. Sign-ins and pictures are left out,
/// and the copy is deleted after [`UPDATE_BACKUP_DAYS`], so nothing the user
/// removes later lives on in it.
fn back_up_before_update(conn: &Connection, path: &Path) {
    let with_suffix = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let target = with_suffix(UPDATE_BACKUP_SUFFIX);
    match migrations::current_version(conn) {
        Ok(v) if v > 0 && v < migrations::latest_version() => {}
        _ => {
            let age = std::fs::metadata(&target)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok());
            if age.is_some_and(|a| a.as_secs() > UPDATE_BACKUP_DAYS * 86_400) {
                if let Err(e) = std::fs::remove_file(&target) {
                    tracing::warn!(error = %e, "could not delete the old database copy");
                }
            }
            return;
        }
    }
    // Written under another name first, so a failure never costs the
    // previous copy.
    let partial = with_suffix(".before-update.tmp");
    let _ = std::fs::remove_file(&partial);
    let copied = conn
        .execute("VACUUM INTO ?1", [partial.to_string_lossy()])
        .and_then(|_| remove_private_rows(&partial))
        .map_err(|e| e.to_string())
        .and_then(|()| std::fs::rename(&partial, &target).map_err(|e| e.to_string()));
    match copied {
        Ok(()) => tracing::info!("kept a copy of the database before updating it"),
        Err(e) => {
            let _ = std::fs::remove_file(&partial);
            tracing::warn!(error = %e, "could not copy the database before updating it");
        }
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
                "subject_merges",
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
    fn an_update_keeps_a_copy_of_the_old_database() {
        let (_t, path) = db_path();
        let backup = PathBuf::from(format!("{}{UPDATE_BACKUP_SUFFIX}", path.display()));
        drop(Database::open(&path).unwrap());
        drop(Database::open(&path).unwrap());
        assert!(!backup.exists(), "nothing to update, no copy");

        // An older database with data in it.
        std::fs::remove_file(&path).unwrap();
        {
            let mut conn = Connection::open(&path).unwrap();
            migrations::migrate_with(&mut conn, &MIGRATIONS[..7]).unwrap();
            AppMeta::new(&conn).set("k", "old").unwrap();
            conn.pragma_update(None, "foreign_keys", "OFF").unwrap();
            conn.execute(
                "INSERT INTO media_server_secrets SELECT * FROM (SELECT 1, CAST(?1 AS BLOB), 1)",
                ["secret-marker-0123456789"],
            )
            .unwrap();
        }
        let db = Database::open(&path).unwrap();
        assert_eq!(db.schema_version(), latest_version());
        assert_eq!(db.app_meta().get("k").unwrap().as_deref(), Some("old"));
        let copy = Connection::open(&backup).unwrap();
        assert_eq!(migrations::current_version(&copy).unwrap(), 7);
        let bytes = std::fs::read(&backup).unwrap();
        assert!(!bytes.windows(13).any(|w| w == b"secret-marker"));
        assert_eq!(
            AppMeta::new(&copy).get("k").unwrap().as_deref(),
            Some("old")
        );
        drop((db, copy));
        // Kept for a while, then deleted.
        drop(Database::open(&path).unwrap());
        assert!(backup.exists());
        let old = std::time::SystemTime::now() - Duration::from_secs(15 * 86_400);
        let file = std::fs::File::options().write(true).open(&backup).unwrap();
        file.set_modified(old).unwrap();
        drop(file);
        drop(Database::open(&path).unwrap());
        assert!(!backup.exists());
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
