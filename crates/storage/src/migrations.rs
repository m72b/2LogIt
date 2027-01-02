//! Minimal migration runner.
//!
//! Migrations are numbered SQL files embedded at compile time. Each runs in
//! its own `BEGIN IMMEDIATE` transaction together with the
//! `PRAGMA user_version` bump, so a failed migration leaves the database
//! exactly at the previous version. The version is re-read inside that
//! transaction (which holds the write lock), so if another connection applied
//! the same migration in the meantime it is skipped rather than run twice.
//! Databases with a version newer than this build knows are refused.
//!
//! Rules for migration SQL:
//!
//! * Never edit a migration that any build has run, not even a test build on
//!   the owner's PC: add a new one (0010 repairs such an edit of 0006).
//! * It must **not** contain `BEGIN`, `COMMIT`, `ROLLBACK` or `SAVEPOINT`
//!   statements: the runner owns the transaction.
//! * It must not change `PRAGMA foreign_keys` (a no-op inside a transaction
//!   anyway). A migration that needs foreign keys off, typically the
//!   "create new table, copy, drop old, rename" rebuild, sets
//!   [`Migration::disable_foreign_keys`]; the runner then turns enforcement
//!   off before the transaction, runs `PRAGMA foreign_key_check` before
//!   committing (rolling back if any row violates a constraint), and restores
//!   the previous setting afterwards, also on failure.

use rusqlite::{Connection, TransactionBehavior};

use crate::error::{Error, Result};

pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
    /// Run with `PRAGMA foreign_keys = OFF` and verify with
    /// `PRAGMA foreign_key_check` before committing.
    pub disable_foreign_keys: bool,
}

/// All migrations, in ascending, gap-free version order starting at 1.
pub const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "app_meta",
        sql: include_str!("../migrations/0001_app_meta.sql"),
        disable_foreign_keys: false,
    },
    Migration {
        version: 2,
        name: "activity_model",
        sql: include_str!("../migrations/0002_activity_model.sql"),
        // Only creates tables; nothing is rebuilt.
        disable_foreign_keys: false,
    },
    Migration {
        version: 3,
        name: "games",
        sql: include_str!("../migrations/0003_games.sql"),
        // Only creates tables.
        disable_foreign_keys: false,
    },
    Migration {
        version: 4,
        name: "media_servers",
        sql: include_str!("../migrations/0004_media_servers.sql"),
        // Only creates tables.
        disable_foreign_keys: false,
    },
    Migration {
        version: 5,
        name: "file_imports",
        sql: include_str!("../migrations/0005_file_imports.sql"),
        // Only creates tables.
        disable_foreign_keys: false,
    },
    Migration {
        version: 6,
        name: "music_services",
        sql: include_str!("../migrations/0006_music_services.sql"),
        // Only creates tables.
        disable_foreign_keys: false,
    },
    Migration {
        version: 7,
        name: "trakt",
        sql: include_str!("../migrations/0007_trakt.sql"),
        disable_foreign_keys: false,
    },
    Migration {
        version: 8,
        name: "song_covers",
        sql: include_str!("../migrations/0008_song_covers.sql"),
        // Only creates a table.
        disable_foreign_keys: false,
    },
    Migration {
        version: 9,
        name: "subject_merges",
        sql: include_str!("../migrations/0009_subject_merges.sql"),
        // Creates a table and replaces views; no table is rebuilt.
        disable_foreign_keys: false,
    },
    Migration {
        version: 10,
        name: "repair_music_replaced",
        sql: include_str!("../migrations/0010_repair_music_replaced.sql"),
        // Creates a table where it is missing.
        disable_foreign_keys: false,
    },
    Migration {
        version: 11,
        name: "marks_books_calendar",
        sql: include_str!("../migrations/0011_marks_books_calendar.sql"),
        // Only creates tables.
        disable_foreign_keys: false,
    },
    Migration {
        version: 12,
        name: "letterboxd",
        sql: include_str!("../migrations/0012_letterboxd.sql"),
        // Only creates tables.
        disable_foreign_keys: false,
    },
    Migration {
        version: 13,
        name: "list_imports",
        sql: include_str!("../migrations/0013_list_imports.sql"),
        // Only creates tables.
        disable_foreign_keys: false,
    },
];

/// Highest schema version this build understands.
pub fn latest_version() -> i64 {
    MIGRATIONS.last().map_or(0, |m| m.version)
}

pub fn current_version(conn: &Connection) -> Result<i64> {
    Ok(conn.pragma_query_value(None, "user_version", |r| r.get(0))?)
}

/// Apply all pending built-in migrations. Returns the resulting version.
pub fn migrate(conn: &mut Connection) -> Result<i64> {
    migrate_with(conn, MIGRATIONS)
}

/// Apply `migrations` (must be ascending). Exposed for tests.
pub fn migrate_with(conn: &mut Connection, migrations: &[Migration]) -> Result<i64> {
    let supported = migrations.last().map_or(0, |m| m.version);
    let too_new = |found: i64| Error::SchemaTooNew { found, supported };

    let start_version = current_version(conn)?;
    if start_version > supported {
        return Err(too_new(start_version));
    }
    for m in migrations.iter().filter(|m| m.version > start_version) {
        if apply(conn, m)? {
            tracing::info!(version = m.version, name = m.name, "applied migration");
        }
    }
    // Another connection may have moved the schema on while we ran.
    let version = current_version(conn)?;
    if version > supported {
        return Err(too_new(version));
    }
    Ok(version)
}

/// Apply one migration unless the database is already at or past its
/// version. Returns whether it was applied.
fn apply(conn: &mut Connection, m: &Migration) -> Result<bool> {
    let fk_before = if m.disable_foreign_keys {
        let before: i64 = conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))?;
        conn.pragma_update(None, "foreign_keys", "OFF")?;
        Some(before)
    } else {
        None
    };

    let result = apply_in_transaction(conn, m);

    if let Some(before) = fk_before {
        // Restore even when the migration failed; the transaction is over
        // either way, so the pragma takes effect. Re-read it: the pragma is a
        // silent no-op if a transaction is somehow still open.
        let restored = conn
            .pragma_update(None, "foreign_keys", before)
            .and_then(|()| conn.pragma_query_value(None, "foreign_keys", |r| r.get::<_, i64>(0)));
        match restored {
            Ok(now) if now == before => {}
            Ok(now) => {
                tracing::error!(
                    expected = before,
                    actual = now,
                    "PRAGMA foreign_keys was not restored after migration"
                );
                if result.is_ok() {
                    return Err(Error::ForeignKeysNotRestored {
                        expected: before,
                        actual: now,
                    });
                }
            }
            Err(e) => {
                tracing::error!(error = %e, "could not restore PRAGMA foreign_keys after migration");
                if result.is_ok() {
                    return Err(e.into());
                }
            }
        }
    }
    result
}

fn apply_in_transaction(conn: &mut Connection, m: &Migration) -> Result<bool> {
    let migration_error = |source| Error::Migration {
        version: m.version,
        name: m.name,
        source,
    };
    // IMMEDIATE takes the write lock up front, so the version check below
    // and the migration are atomic with respect to other connections.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(migration_error)?;
    if current_version(&tx)? >= m.version {
        // Dropping `tx` rolls back the (empty) transaction.
        return Ok(false);
    }
    tx.execute_batch(m.sql).map_err(migration_error)?;
    if m.disable_foreign_keys {
        let violations = count_foreign_key_violations(&tx).map_err(migration_error)?;
        if violations > 0 {
            return Err(Error::MigrationForeignKeys {
                version: m.version,
                name: m.name,
                violations,
            });
        }
    }
    tx.pragma_update(None, "user_version", m.version)
        .map_err(migration_error)?;
    tx.commit().map_err(migration_error)?;
    Ok(true)
}

fn count_foreign_key_violations(conn: &Connection) -> rusqlite::Result<usize> {
    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = stmt.query([])?;
    let mut n = 0;
    while rows.next()?.is_some() {
        n += 1;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn m(version: i64, name: &'static str, sql: &'static str) -> Migration {
        Migration {
            version,
            name,
            sql,
            disable_foreign_keys: false,
        }
    }

    fn table_exists(conn: &Connection, name: &str) -> bool {
        conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [name],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            > 0
    }

    fn foreign_keys(conn: &Connection) -> i64 {
        conn.pragma_query_value(None, "foreign_keys", |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn migrations_are_ordered_and_gap_free() {
        for (i, m) in MIGRATIONS.iter().enumerate() {
            assert_eq!(m.version, i as i64 + 1, "migration {} out of order", m.name);
        }
    }

    #[test]
    fn failed_migration_rolls_back() {
        let mut conn = Connection::open_in_memory().unwrap();
        let ms = [
            m(1, "ok", "CREATE TABLE a(x);"),
            m(2, "broken", "CREATE TABLE b(x); THIS IS NOT SQL;"),
        ];
        let err = migrate_with(&mut conn, &ms).unwrap_err();
        assert!(matches!(err, Error::Migration { version: 2, .. }));
        assert_eq!(current_version(&conn).unwrap(), 1);
        assert!(
            !table_exists(&conn, "b"),
            "partial migration must be rolled back"
        );
    }

    #[test]
    fn already_applied_migration_is_skipped_inside_the_transaction() {
        let mut conn = Connection::open_in_memory().unwrap();
        // Not idempotent: running it twice would fail.
        let one = m(1, "a", "CREATE TABLE a(x);");
        assert!(apply(&mut conn, &one).unwrap());
        assert!(!apply(&mut conn, &one).unwrap(), "re-read version skips it");
        assert_eq!(current_version(&conn).unwrap(), 1);
    }

    #[test]
    fn concurrent_migrators_apply_each_migration_once() {
        static MS: [Migration; 3] = [
            m(1, "a", "CREATE TABLE a(x);"),
            m(2, "b", "CREATE TABLE b(x); INSERT INTO a VALUES (1);"),
            m(3, "c", "CREATE TABLE c(x);"),
        ];
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("race.db");
        for _ in 0..5 {
            let _ = std::fs::remove_file(&path);
            let barrier = std::sync::Barrier::new(4);
            std::thread::scope(|s| {
                for _ in 0..4 {
                    s.spawn(|| {
                        let mut conn = Connection::open(&path).unwrap();
                        conn.busy_timeout(std::time::Duration::from_secs(10))
                            .unwrap();
                        barrier.wait();
                        assert_eq!(migrate_with(&mut conn, &MS).unwrap(), 3);
                    });
                }
            });
            let conn = Connection::open(&path).unwrap();
            let rows: i64 = conn
                .query_row("SELECT count(*) FROM a", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 1, "migration 2 ran exactly once");
        }
    }

    const FK_SCHEMA: &str = "
        CREATE TABLE parent(id INTEGER PRIMARY KEY, name TEXT);
        CREATE TABLE child(id INTEGER PRIMARY KEY,
                           parent_id INTEGER NOT NULL REFERENCES parent(id));
        INSERT INTO parent VALUES (1, 'p');
        INSERT INTO child VALUES (10, 1);
    ";
    // The classic table rebuild: impossible with enforcement on, because
    // dropping `parent` would orphan `child`.
    const REBUILD_PARENT: &str = "
        CREATE TABLE parent_new(id INTEGER PRIMARY KEY, name TEXT NOT NULL DEFAULT '');
        INSERT INTO parent_new SELECT id, coalesce(name, '') FROM parent;
        DROP TABLE parent;
        ALTER TABLE parent_new RENAME TO parent;
    ";

    fn fk_db() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", "ON").unwrap();
        migrate_with(&mut conn, &[m(1, "schema", FK_SCHEMA)]).unwrap();
        conn
    }

    #[test]
    fn rebuild_needs_foreign_keys_off() {
        let mut conn = fk_db();
        let ms = [m(1, "schema", FK_SCHEMA), m(2, "rebuild", REBUILD_PARENT)];
        assert!(matches!(
            migrate_with(&mut conn, &ms),
            Err(Error::Migration { version: 2, .. })
        ));
        assert_eq!(current_version(&conn).unwrap(), 1);
    }

    #[test]
    fn rebuild_with_foreign_keys_disabled_succeeds_and_restores_enforcement() {
        let mut conn = fk_db();
        let ms = [
            m(1, "schema", FK_SCHEMA),
            Migration {
                disable_foreign_keys: true,
                ..m(2, "rebuild", REBUILD_PARENT)
            },
        ];
        assert_eq!(migrate_with(&mut conn, &ms).unwrap(), 2);
        assert_eq!(foreign_keys(&conn), 1, "enforcement restored");
        let child_parent: i64 = conn
            .query_row("SELECT parent_id FROM child WHERE id = 10", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(child_parent, 1);
        // Enforcement is really back on.
        assert!(
            conn.execute("INSERT INTO child VALUES (11, 999)", [])
                .is_err()
        );
    }

    #[test]
    fn foreign_key_violation_rolls_back_and_restores_enforcement() {
        let mut conn = fk_db();
        let ms = [
            m(1, "schema", FK_SCHEMA),
            Migration {
                disable_foreign_keys: true,
                ..m(
                    2,
                    "orphaning",
                    "CREATE TABLE marker(x); DELETE FROM parent;",
                )
            },
        ];
        match migrate_with(&mut conn, &ms) {
            Err(Error::MigrationForeignKeys {
                version: 2,
                violations: 1,
                ..
            }) => {}
            other => panic!("expected a foreign key violation error, got {other:?}"),
        }
        assert_eq!(current_version(&conn).unwrap(), 1);
        assert!(!table_exists(&conn, "marker"), "rolled back");
        let parents: i64 = conn
            .query_row("SELECT count(*) FROM parent", [], |r| r.get(0))
            .unwrap();
        assert_eq!(parents, 1, "delete rolled back");
        assert_eq!(foreign_keys(&conn), 1, "enforcement restored after failure");
    }
}
