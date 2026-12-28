use std::path::PathBuf;

use twologit_core::paths::redact_user_profile;

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// A failure of the database environment rather than of the data: disk
    /// full, I/O error, busy/locked, out of memory, read-only, cannot open,
    /// corrupt. Retrying later may succeed; the writer keeps the batch.
    pub fn is_environmental(&self) -> bool {
        use rusqlite::ErrorCode as C;
        let code = match self {
            Error::Sqlite(rusqlite::Error::SqliteFailure(f, _)) => f.code,
            Error::Migration {
                source: rusqlite::Error::SqliteFailure(f, _),
                ..
            } => f.code,
            Error::Io { .. } => return true,
            _ => return false,
        };
        matches!(
            code,
            C::DiskFull
                | C::SystemIoFailure
                | C::DatabaseBusy
                | C::DatabaseLocked
                | C::OutOfMemory
                | C::ReadOnly
                | C::CannotOpen
                | C::DatabaseCorrupt
                | C::NotADatabase
        )
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("database error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error(
        "could not prepare database directory {}: {source}",
        redact_user_profile(.path)
    )]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error(
        "database schema version {found} is newer than this build supports ({supported}); \
         update 2LogIt instead of opening this database with an older version"
    )]
    SchemaTooNew { found: i64, supported: i64 },

    #[error("migration {version} ({name}) failed: {source}")]
    Migration {
        version: i64,
        name: &'static str,
        #[source]
        source: rusqlite::Error,
    },

    #[error("migration {version} ({name}) left {violations} foreign key violation(s); rolled back")]
    MigrationForeignKeys {
        version: i64,
        name: &'static str,
        violations: usize,
    },

    #[error("PRAGMA foreign_keys is {actual} after a migration, expected {expected}")]
    ForeignKeysNotRestored { expected: i64, actual: i64 },

    #[error(transparent)]
    Core(#[from] twologit_core::Error),

    /// Input that breaks a data-model rule (privacy, range, unknown value).
    #[error(transparent)]
    Invalid(#[from] twologit_core::ValidationError),

    /// The event or request refers to something that does not exist.
    #[error("{0}")]
    NotFound(String),

    /// The event conflicts with existing data (e.g. a second open span for
    /// the same subject, kind, device and source).
    #[error("{0}")]
    Conflict(String),

    /// The database writer thread has stopped.
    #[error("the database writer is not running")]
    WriterStopped,

    /// The database was not migrated to the version this build expects
    /// (read-only connections never migrate).
    #[error("database schema version {found} does not match this build ({expected})")]
    SchemaMismatch { found: i64, expected: i64 },

    /// The copy of the database could not be made (disk full, ...); the
    /// message names what failed, never a path.
    #[error("could not copy the database: {0}")]
    Backup(String),

    /// A stored value is not valid for its column (corrupt or foreign data).
    #[error("invalid stored value in {column}: {value}")]
    BadStoredValue { column: &'static str, value: String },
}
