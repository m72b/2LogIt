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
    // Never created here: a missing copy must be an error, not an empty copy.
    let copy = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    copy.pragma_update(None, "foreign_keys", "OFF")?;
    for table in PRIVATE_TABLES {
        if copy.table_exists(None, table)? {
            copy.execute(&format!("DELETE FROM {table}"), [])?;
        }
    }
    copy.execute_batch("VACUUM")?;
    copy.close().map_err(|(_, e)| e)
}

/// `path` with `suffix` appended to its file name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Whether the file at `path` was last changed more than [`UPDATE_BACKUP_DAYS`]
/// ago.
fn is_expired(path: &Path) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|a| a.as_secs() > UPDATE_BACKUP_DAYS * 86_400)
}

/// Copy the database of `conn` to `target`: written under another name
/// first, so a failure (e.g. disk full) never leaves a half copy and never
/// costs an earlier copy at `target`. Sign-ins and pictures are left out.
/// The error names only what failed, never a path.
fn copy_database(conn: &Connection, target: &Path) -> std::result::Result<(), String> {
    let partial = with_suffix(target, ".tmp");
    let _ = std::fs::remove_file(&partial);
    let copied = conn
        .execute("VACUUM INTO ?1", [partial.to_string_lossy()])
        .and_then(|_| remove_private_rows(&partial))
        .map_err(|e| match e.sqlite_error_code() {
            Some(code) => format!("{code:?}"),
            None => "database error".to_owned(),
        })
        .and_then(|()| std::fs::rename(&partial, target).map_err(|e| format!("{:?}", e.kind())));
    if copied.is_err() {
        let _ = std::fs::remove_file(&partial);
    }
    copied
}

/// Keep a copy of an existing database before a newer build migrates it, next
/// to the original (`2logit.db.before-update`; one copy, the latest). A failed
/// copy (e.g. disk full) is logged and does not stop the update: every
/// migration is a transaction of its own. Sign-ins and pictures are left out,
/// and the copy is deleted after [`UPDATE_BACKUP_DAYS`], so nothing the user
/// removes later lives on in it. Copies made before a clean-up
/// ([`back_up_before_cleanup`]) are pruned here the same way.
fn back_up_before_update(conn: &Connection, path: &Path) {
    prune_copies(path, CLEANUP_BACKUP_INFIX);
    prune_copies(path, APP_UPDATE_BACKUP_INFIX);
    let target = with_suffix(path, UPDATE_BACKUP_SUFFIX);
    match migrations::current_version(conn) {
        Ok(v) if v > 0 && v < migrations::latest_version() => {}
        _ => {
            if is_expired(&target) {
                if let Err(e) = std::fs::remove_file(&target) {
                    tracing::warn!(error = %e, "could not delete the old database copy");
                }
            }
            return;
        }
    }
    match copy_database(conn, &target) {
        Ok(()) => tracing::info!("kept a copy of the database before updating it"),
        Err(e) => tracing::warn!(error = %e, "could not copy the database before updating it"),
    }
}

/// File name part of the copies made before a clean-up:
/// `2logit.db.before-cleanup-20261228-153045`.
pub const CLEANUP_BACKUP_INFIX: &str = ".before-cleanup-";

/// Copy the database before "Clean up old entries" deletes anything, next to
/// it, under a name with the UTC time (`now_ms`), so an earlier copy (from
/// an earlier clean-up or an update) is never overwritten. Like the update
/// copy it leaves out sign-ins and pictures (the clean-up never touches
/// those) and is deleted after [`UPDATE_BACKUP_DAYS`]. Returns the copy's
/// path; on any failure (disk full, ...) nothing is left behind and the
/// caller must not delete anything.
pub fn back_up_before_cleanup(conn: &Connection, db_path: &Path, now_ms: i64) -> Result<PathBuf> {
    prune_copies(db_path, CLEANUP_BACKUP_INFIX);
    let target = unused_copy_name(db_path, CLEANUP_BACKUP_INFIX, now_ms);
    copy_database(conn, &target).map_err(Error::Backup)?;
    Ok(target)
}

/// File name part of the copy made before the app installs an update:
/// `2logit.db.before-app-update-20261229-153045`.
pub const APP_UPDATE_BACKUP_INFIX: &str = ".before-app-update-";

/// Copy the database at `db_path` before the app installs an update. Reads
/// only, so it works beside a running engine and without one. Only the newest
/// of these copies is kept, for [`UPDATE_BACKUP_DAYS`]; like the others it
/// leaves out sign-ins and pictures. `None` if there is no database yet; on
/// any failure nothing is left behind and the update must not go on.
pub fn back_up_before_app_update(db_path: &Path, now_ms: i64) -> Result<Option<PathBuf>> {
    if !db_path.exists() {
        return Ok(None);
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    prune_copies(db_path, APP_UPDATE_BACKUP_INFIX);
    let target = unused_copy_name(db_path, APP_UPDATE_BACKUP_INFIX, now_ms);
    copy_database(&conn, &target).map_err(Error::Backup)?;
    for older in copies(db_path, APP_UPDATE_BACKUP_INFIX) {
        if older != target {
            let _ = std::fs::remove_file(older);
        }
    }
    Ok(Some(target))
}

/// A name with the UTC time that no copy (or half-written copy) has yet.
fn unused_copy_name(db_path: &Path, infix: &str, now_ms: i64) -> PathBuf {
    let stamp = utc_stamp(now_ms);
    let mut target = with_suffix(db_path, &format!("{infix}{stamp}"));
    let mut n = 1;
    while target.exists() || with_suffix(&target, ".tmp").exists() {
        n += 1;
        target = with_suffix(db_path, &format!("{infix}{stamp}-{n}"));
    }
    target
}

/// The copies next to the database whose name has `infix` (left-over `.tmp`
/// files too).
fn copies(db_path: &Path, infix: &str) -> Vec<PathBuf> {
    let (Some(dir), Some(name)) = (db_path.parent(), db_path.file_name()) else {
        return Vec::new();
    };
    let prefix = format!("{}{infix}", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .map(|e| e.path())
        .collect()
}

/// `<copy>.tmp` or one of SQLite's files beside it.
fn is_half_written(path: &Path) -> bool {
    path.extension().is_some_and(|e| {
        ["tmp", "tmp-journal", "tmp-wal", "tmp-shm"]
            .iter()
            .any(|t| e == *t)
    })
}

/// Delete those copies when they are older than [`UPDATE_BACKUP_DAYS`], and
/// half-written ones at once: they can still contain sign-ins. (One that is
/// being written right now is locked and stays.)
fn prune_copies(db_path: &Path, infix: &str) {
    for path in copies(db_path, infix) {
        if is_expired(&path) || is_half_written(&path) {
            if let Err(e) = std::fs::remove_file(&path) {
                tracing::warn!(error = %e, "could not delete an old database copy");
            }
        }
    }
}

/// `YYYYMMDD-HHMMSS` in UTC.
fn utc_stamp(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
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

    #[test]
    fn a_copy_is_made_before_an_app_update_with_and_without_an_engine() {
        let (_t, path) = db_path();
        assert_eq!(back_up_before_app_update(&path, 0).unwrap(), None);
        let db = Database::open(&path).unwrap();
        let id = db.device_id().to_owned();
        // While an engine has it open...
        let first = back_up_before_app_update(&path, 1_000).unwrap().unwrap();
        assert!(
            first
                .to_string_lossy()
                .ends_with(".before-app-update-19700101-000001")
        );
        drop(db);
        // ...and after it closed the database. Only the newest copy stays.
        let second = back_up_before_app_update(&path, 1_000).unwrap().unwrap();
        let third = back_up_before_app_update(&path, 90_000_000)
            .unwrap()
            .unwrap();
        assert!(!first.exists() && !second.exists() && third.is_file());
        let copy = Connection::open(&third).unwrap();
        let found: String = copy
            .query_row("SELECT id FROM devices", [], |r| r.get(0))
            .unwrap();
        assert_eq!(found, id);
        assert_eq!(
            copies(&path, APP_UPDATE_BACKUP_INFIX),
            std::slice::from_ref(&third)
        );

        // A copy that was cut off is deleted the next time an engine starts.
        let half = with_suffix(&path, ".before-app-update-20200101-000000.tmp");
        let journal = with_suffix(&half, "-journal");
        std::fs::write(&half, "x").unwrap();
        std::fs::write(&journal, "x").unwrap();
        drop(Database::open(&path).unwrap());
        assert!(!half.exists() && !journal.exists() && third.is_file());
        assert!(remove_private_rows(&half).is_err() && !half.exists());

        // Not a database: an error, and the earlier copy stays.
        std::fs::write(&path, "not a database").unwrap();
        assert!(back_up_before_app_update(&path, 180_000_000).is_err());
        assert_eq!(copies(&path, APP_UPDATE_BACKUP_INFIX), [third]);
    }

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
                "books",
                "calendar_episodes",
                "calendar_shows",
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
                "letterboxd_sent",
                "letterboxd_titles",
                "letterboxd_watches",
                "list_items",
                "list_watches",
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
                "subject_marks",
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
    fn utc_stamps() {
        assert_eq!(utc_stamp(0), "19700101-000000");
        // 2026-12-28 15:30:45 UTC.
        assert_eq!(utc_stamp(1_798_471_845_000), "20261228-153045");
        assert_eq!(utc_stamp(951_782_400_000), "20000229-000000");
    }

    #[test]
    fn clean_up_copies_never_replace_each_other_and_expire() {
        let (_t, path) = db_path();
        let db = Database::open(&path).unwrap();
        db.app_meta().set("k", "v").unwrap();
        let update = PathBuf::from(format!("{}{UPDATE_BACKUP_SUFFIX}", path.display()));
        std::fs::write(&update, b"older copy").unwrap();
        let first = back_up_before_cleanup(db.connection(), &path, 1_000).unwrap();
        let second = back_up_before_cleanup(db.connection(), &path, 1_000).unwrap();
        assert_ne!(first, second);
        assert!(
            first
                .to_string_lossy()
                .ends_with(".before-cleanup-19700101-000001")
        );
        assert_eq!(std::fs::read(&update).unwrap(), b"older copy", "kept");
        let copy = Connection::open(&first).unwrap();
        assert_eq!(AppMeta::new(&copy).get("k").unwrap().as_deref(), Some("v"));
        drop(copy);
        // Old copies go when the database is opened again.
        let old = std::time::SystemTime::now() - Duration::from_secs(15 * 86_400);
        let file = std::fs::File::options().write(true).open(&first).unwrap();
        file.set_modified(old).unwrap();
        drop((file, db));
        drop(Database::open(&path).unwrap());
        assert!(!first.exists());
        assert!(second.exists());
    }

    #[test]
    fn a_failed_clean_up_copy_leaves_nothing() {
        let (tmp, path) = db_path();
        let db = Database::open(&path).unwrap();
        let elsewhere = tmp.path().join("missing").join("2logit.db");
        let err = back_up_before_cleanup(db.connection(), &elsewhere, 0).unwrap_err();
        assert!(matches!(err, Error::Backup(_)), "{err}");
        assert!(!err.to_string().contains("missing"), "no path: {err}");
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
