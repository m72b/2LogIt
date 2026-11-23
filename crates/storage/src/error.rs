use std::path::PathBuf;

use twologit_core::paths::redact_user_profile;

pub type Result<T> = std::result::Result<T, Error>;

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
}
