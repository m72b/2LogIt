//! GameLobbies import against fake GameLobbies databases (and, `--ignored`,
//! a read-only dry run against the real one).

use super::*;

fn scratch() -> PathBuf {
    let thread = format!("{:?}", std::thread::current().id())
        .replace(|c: char| !c.is_ascii_alphanumeric(), "");
    std::env::temp_dir().join(format!(
        "2logit-gl-test-scratch-{}-{thread}",
        std::process::id()
    ))
}

/// Read with GameLobbies "not running".
fn read(path: &Path, now: i64) -> Result<GlSnapshot, ReadError> {
    let s = scratch();
    read_snapshot(
        path,
        now,
        &ReadEnv {
            gamelobby_running: &|| Some(false),
            scratch_dir: &s,
        },
    )
}

/// Read with GameLobbies "running" (live read-only connection).
fn read_live(path: &Path, now: i64) -> Result<GlSnapshot, ReadError> {
    let s = scratch();
    read_snapshot(
        path,
        now,
        &ReadEnv {
            gamelobby_running: &|| Some(true),
            scratch_dir: &s,
        },
    )
}

fn stat(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.len(), m.modified().ok()?))
}

/// Read-only dry run against the user's real GameLobbies database: prints
/// the two tables' CREATE statements and what an import would bring, and
/// checks that the database file was not modified. Never writes anywhere.
#[test]
#[ignore = "reads the real GameLobbies database (read-only); run manually"]
fn real_gamelobby_dry_run() {
    let Some(path) = default_db_path().filter(|p| p.is_file()) else {
        eprintln!("GameLobbies is not installed; nothing to check");
        return;
    };
    let wal = path.with_file_name("library.sqlite-wal");
    let shm = path.with_file_name("library.sqlite-shm");
    let before = (stat(&path), stat(&wal), stat(&shm));
    {
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        conn.pragma_update(None, "query_only", "ON").unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        eprintln!("user_version = {version}");
        let mut stmt = conn
            .prepare(
                "SELECT name, sql FROM sqlite_master
                 WHERE type = 'table' AND name IN ('games', 'play_sessions') ORDER BY name",
            )
            .unwrap();
        for row in stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
        {
            let (name, sql) = row.unwrap();
            eprintln!("-- {name}\n{sql};");
        }
    }
    let now = twologit_storage::clock::system_now_ms();
    let started = Instant::now();
    let s = scratch();
    let env = ReadEnv {
        gamelobby_running: &gamelobby_process_running,
        scratch_dir: &s,
    };
    eprintln!("GameLobbies running: {:?}", gamelobby_process_running());
    let snap = read_snapshot(&path, now, &env).expect("the real database passes the schema check");
    let read = started.elapsed();
    let items = snapshot_items(&snap, &crate::clock::tz_offset_at);
    let games: HashSet<&str> = items
        .iter()
        .map(|i| i.subject.canonical_key.as_str())
        .collect();
    eprintln!(
        "would import {} finished sessions of {} games; {} open, {} invalid, {} rows; \
         fingerprint {:?}; read in {:?}",
        items.len(),
        games.len(),
        snap.open,
        snap.invalid,
        snap.total_rows,
        fingerprint(&snap),
        read
    );
    for item in &items {
        assert!(item.subject.validate().is_ok());
        assert!(item.end_ms > item.start_ms);
    }
    let after = (stat(&path), stat(&wal), stat(&shm));
    assert_eq!(before.0, after.0, "library.sqlite size/mtime unchanged");
    eprintln!("wal before/after: {:?} / {:?}", before.1, after.1);
    eprintln!("shm before/after: {:?} / {:?}", before.2, after.2);
}

// ---------------------------------------------------------------- fake GameLobbies

/// Copied from the real database (read-only dry run above).
const GL_GAMES: &str = "CREATE TABLE games(id TEXT PRIMARY KEY,title TEXT NOT NULL COLLATE NOCASE,cover TEXT,defaultCover TEXT,store TEXT NOT NULL,genre TEXT,playtimeMinutes INTEGER NOT NULL DEFAULT 0,playtimeSeconds INTEGER NOT NULL DEFAULT 0,lastPlayed INTEGER,hidden INTEGER NOT NULL DEFAULT 0,favorite INTEGER NOT NULL DEFAULT 0,routes TEXT NOT NULL DEFAULT '[]')";
const GL_SESSIONS: &str = "CREATE TABLE play_sessions(id INTEGER PRIMARY KEY,gameId TEXT NOT NULL,startedAt INTEGER NOT NULL,endedAt INTEGER,seconds INTEGER NOT NULL DEFAULT 0,source TEXT NOT NULL, edited INTEGER NOT NULL DEFAULT 0, interrupted INTEGER NOT NULL DEFAULT 0)";

const T0: i64 = 1_790_000_000_000;
const H: i64 = 3_600_000;

struct Gl {
    _dir: tempfile::TempDir,
    path: PathBuf,
}

impl Gl {
    fn new() -> Self {
        Self::with(
            &[
                GL_GAMES,
                GL_SESSIONS,
                "CREATE TABLE secrets(key TEXT PRIMARY KEY,value BLOB NOT NULL)",
            ],
            1,
        )
    }

    fn with(schema: &[&str], user_version: i64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("library.sqlite");
        let conn = Connection::open(&path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        for sql in schema {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", user_version)
            .unwrap();
        Self { _dir: dir, path }
    }

    fn conn(&self) -> Connection {
        Connection::open(&self.path).unwrap()
    }

    fn game(&self, id: &str, title: &str) {
        self.conn()
            .execute(
                "INSERT INTO games(id,title,store,routes) VALUES (?1,?2,'steam','[{\"path\":\"C:\\\\x\"}]')",
                rusqlite::params![id, title],
            )
            .unwrap();
    }

    fn session(&self, id: i64, game: &str, start: i64, end: Option<i64>) {
        self.conn()
            .execute(
                "INSERT INTO play_sessions(id,gameId,startedAt,endedAt,seconds,source)
                 VALUES (?1,?2,?3,?4,0,'tracker')",
                rusqlite::params![id, game, start, end],
            )
            .unwrap();
    }

    fn exec(&self, sql: &str) {
        self.conn().execute_batch(sql).unwrap();
    }
}

struct Ours {
    _dir: tempfile::TempDir,
    db: twologit_storage::Database,
}

impl Ours {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = twologit_storage::Database::open(&dir.path().join("2logit.db")).unwrap();
        Self { _dir: dir, db }
    }

    fn sync(&mut self, gl: &Gl, accept: bool) -> SyncOutcome {
        let snap = read(&gl.path, T0 + 1000 * H).unwrap();
        let request = SyncRequest {
            items: snapshot_items(&snap, &|_| 60),
            fingerprint: fingerprint(&snap),
            first: snap.first,
            total_rows: snap.total_rows,
            open: snap.open,
            invalid: snap.invalid,
            accept,
        };
        apply_sync(self.db.connection_mut(), &request, T0 + 1000 * H).unwrap()
    }

    /// (external id, start, end) of the shown gamelobby spans, sorted.
    fn shown(&self) -> Vec<(String, i64, i64)> {
        let mut stmt = self
            .db
            .connection()
            .prepare(
                "SELECT external_id, start_utc_ms, end_utc_ms FROM activity_effective
                 WHERE source_id = 'gamelobby' AND excluded = 0 ORDER BY external_id",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn count(&self, sql: &str) -> i64 {
        self.db
            .connection()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }
}

fn three_sessions() -> Gl {
    let gl = Gl::new();
    gl.game("steam:620", "Portal 2");
    gl.game("custom:4f1c", "My Game");
    gl.session(1, "steam:620", T0, Some(T0 + H));
    gl.session(2, "steam:620", T0 + 5 * H, Some(T0 + 6 * H));
    gl.session(3, "custom:4f1c", T0 + 7 * H, Some(T0 + 8 * H));
    gl
}

#[test]
fn imports_finished_sessions_with_their_identity() {
    let gl = three_sessions();
    gl.session(4, "steam:620", T0 + 9 * H, None); // still running in GameLobbies
    let mut ours = Ours::new();
    let out = ours.sync(&gl, false);
    assert_eq!(out.guarded, None);
    assert_eq!(out.counts.last_inserted, 3);
    assert_eq!(out.counts.last_skipped_open, 1);
    assert_eq!(out.counts.imported_sessions, 3);
    assert_eq!(out.counts.games, 2);
    assert_eq!(
        ours.shown(),
        vec![
            (format!("1:{T0}:{}", T0 + H), T0, T0 + H),
            (
                format!("2:{}:{}", T0 + 5 * H, T0 + 6 * H),
                T0 + 5 * H,
                T0 + 6 * H
            ),
            (
                format!("3:{}:{}", T0 + 7 * H, T0 + 8 * H),
                T0 + 7 * H,
                T0 + 8 * H
            ),
        ]
    );
    let keys: Vec<(String, String)> = ours
        .db
        .connection()
        .prepare("SELECT canonical_key, detected_name FROM subjects WHERE kind = 'game' ORDER BY 1")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert_eq!(
        keys,
        [
            ("gamelobby:custom:4f1c".to_owned(), "My Game".to_owned()),
            ("steam:620".to_owned(), "Portal 2".to_owned()),
        ]
    );
    let (tracking, confidence, kind): (String, String, String) = ours
        .db
        .connection()
        .query_row(
            "SELECT tracking_method, confidence, kind FROM activity_spans WHERE source_id = 'gamelobby' LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        (tracking.as_str(), confidence.as_str(), kind.as_str()),
        ("imported_exact", "exact", "game_session")
    );
    // Nothing path-like (routes) was stored anywhere.
    assert_eq!(ours.count("SELECT count(*) FROM subjects WHERE detected_name LIKE '%\\%' OR canonical_key LIKE '%\\%'"), 0);
    // The open session is imported once it ends.
    gl.exec(&format!(
        "UPDATE play_sessions SET endedAt = {} WHERE id = 4",
        T0 + 10 * H
    ));
    let out = ours.sync(&gl, false);
    assert_eq!(
        (out.counts.last_inserted, out.counts.imported_sessions),
        (1, 4)
    );
}

#[test]
fn edited_and_interrupted_sessions_have_high_confidence() {
    let gl = three_sessions();
    gl.exec("UPDATE play_sessions SET edited = 1 WHERE id = 1; UPDATE play_sessions SET interrupted = 1 WHERE id = 2;");
    let mut ours = Ours::new();
    ours.sync(&gl, false);
    assert_eq!(
        ours.count("SELECT count(*) FROM activity_spans WHERE confidence = 'high'"),
        2
    );
    assert_eq!(
        ours.count("SELECT count(*) FROM activity_spans WHERE confidence = 'exact'"),
        1
    );
}

#[test]
fn resync_is_idempotent() {
    let gl = three_sessions();
    let mut ours = Ours::new();
    ours.sync(&gl, false);
    let before = (
        ours.count("SELECT count(*) FROM activity_spans"),
        ours.count("SELECT count(*) FROM span_corrections"),
        ours.count("SELECT count(*) FROM correction_history"),
        ours.count("SELECT count(*) FROM subjects"),
    );
    for _ in 0..3 {
        let out = ours.sync(&gl, false);
        assert_eq!(
            (
                out.counts.last_inserted,
                out.counts.last_hidden,
                out.counts.last_unhidden
            ),
            (0, 0, 0)
        );
    }
    let after = (
        ours.count("SELECT count(*) FROM activity_spans"),
        ours.count("SELECT count(*) FROM span_corrections"),
        ours.count("SELECT count(*) FROM correction_history"),
        ours.count("SELECT count(*) FROM subjects"),
    );
    assert_eq!(before, after);
}

#[test]
fn edit_becomes_a_new_span_and_the_old_one_is_hidden() {
    let gl = three_sessions();
    let mut ours = Ours::new();
    ours.sync(&gl, false);
    gl.exec(&format!(
        "UPDATE play_sessions SET startedAt = {}, edited = 1 WHERE id = 2",
        T0 + 5 * H + 600_000
    ));
    let out = ours.sync(&gl, false);
    assert_eq!((out.counts.last_inserted, out.counts.last_hidden), (1, 1));
    let shown = ours.shown();
    assert_eq!(shown.len(), 3);
    assert!(shown.iter().any(|s| s.1 == T0 + 5 * H + 600_000));
    // The original is still there, hidden (recorded in import_hidden, its
    // correction only excludes it; no note is written).
    let (start, note, by_import): (i64, Option<String>, bool) = ours
        .db
        .connection()
        .query_row(
            "SELECT s.start_utc_ms, c.note, h.excluded_by_import FROM activity_spans AS s
             JOIN span_corrections AS c ON c.span_id = s.id
             JOIN import_hidden AS h ON h.span_id = s.id WHERE c.excluded = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((start, note, by_import), (T0 + 5 * H, None, true));
    assert_eq!(out.counts.hidden_sessions, 1);
}

#[test]
fn deleted_session_is_hidden_and_comes_back_if_restored() {
    let gl = three_sessions();
    let mut ours = Ours::new();
    ours.sync(&gl, false);
    gl.exec("DELETE FROM play_sessions WHERE id = 3");
    let out = ours.sync(&gl, false);
    assert_eq!(out.counts.last_hidden, 1);
    assert_eq!(ours.shown().len(), 2);
    assert_eq!(
        ours.count("SELECT count(*) FROM activity_spans"),
        3,
        "original kept"
    );
    gl.session(3, "custom:4f1c", T0 + 7 * H, Some(T0 + 8 * H));
    let out = ours.sync(&gl, false);
    assert_eq!(out.counts.last_unhidden, 1);
    assert_eq!(ours.shown().len(), 3);
    assert_eq!(
        ours.count("SELECT count(*) FROM span_corrections"),
        0,
        "the hiding correction is gone"
    );
}

#[test]
fn mass_deletion_is_held_until_accepted() {
    let gl = Gl::new();
    gl.game("steam:1", "A");
    for i in 1..=10 {
        gl.session(i, "steam:1", T0 + i * 2 * H, Some(T0 + i * 2 * H + H));
    }
    let mut ours = Ours::new();
    ours.sync(&gl, false);
    gl.exec("DELETE FROM play_sessions WHERE id > 5");
    gl.session(11, "steam:1", T0 + 30 * H, Some(T0 + 31 * H));
    let out = ours.sync(&gl, false);
    let warning = out.guarded.expect("guarded");
    assert!(warning.contains("5 of 10"), "{warning}");
    assert_eq!(ours.shown().len(), 10, "nothing hidden");
    assert_eq!(
        ours.count("SELECT count(*) FROM activity_spans"),
        10,
        "nothing inserted either"
    );
    assert_eq!(out.state.status, "guard");
    // Repeating it is held again; accepting applies it.
    assert!(ours.sync(&gl, false).guarded.is_some());
    let out = ours.sync(&gl, true);
    assert_eq!(out.guarded, None);
    assert_eq!((out.counts.last_hidden, out.counts.last_inserted), (5, 1));
    assert_eq!(ours.shown().len(), 6);
    assert_eq!(out.state.status, "ok");
    assert_eq!(out.state.guard_warning, None);
    // Three deletions out of six stay below the guard's minimum.
    gl.exec("DELETE FROM play_sessions WHERE id IN (1, 2, 3)");
    assert_eq!(ours.sync(&gl, false).guarded, None);
}

#[test]
fn empty_or_replaced_database_is_held() {
    let gl = three_sessions();
    let mut ours = Ours::new();
    ours.sync(&gl, false);
    // GameLobbies suddenly has no sessions at all.
    gl.exec("DELETE FROM play_sessions");
    let out = ours.sync(&gl, false);
    assert!(out.guarded.unwrap().contains("no play sessions"));
    assert_eq!(ours.shown().len(), 3);

    // A different database (fresh install): ids start again at 1.
    let other = Gl::new();
    other.game("steam:620", "Portal 2");
    other.session(1, "steam:620", T0 + 50 * H, Some(T0 + 51 * H));
    other.session(2, "steam:620", T0 + 52 * H, Some(T0 + 53 * H));
    other.session(3, "steam:620", T0 + 54 * H, Some(T0 + 55 * H));
    other.session(4, "steam:620", T0 + 56 * H, Some(T0 + 57 * H));
    let out = ours.sync(&other, false);
    assert!(out.guarded.unwrap().contains("replaced"));
    assert_eq!(ours.shown().len(), 3);
    let out = ours.sync(&other, true);
    assert_eq!(out.guarded, None);
    assert_eq!(ours.shown().len(), 4);
    assert_eq!(
        out.state.fingerprint.as_deref(),
        Some(format!("v2:1:{}:{:016x}:4", T0 + 50 * H, fnv1a("steam:620")).as_str())
    );
}

#[test]
fn deleting_the_oldest_session_is_not_a_replacement() {
    let first = |id, started, game: &str, edited| FirstSession {
        id,
        started,
        game_hash: fnv1a(game),
        edited,
    };
    let stored = format!("v2:1:100:{:016x}:9", fnv1a("steam:1"));
    // Deleting the oldest session: the first id goes up.
    assert!(!looks_replaced(&stored, &first(2, 300, "gog:2", false)));
    // Editing its times: GameLobbies marks it edited.
    assert!(!looks_replaced(&stored, &first(1, 160, "steam:1", true)));
    assert!(!looks_replaced(&stored, &first(1, 100, "steam:1", false)));
    // Another database: different start without an edit, another game, or
    // lower ids.
    assert!(looks_replaced(&stored, &first(1, 101, "steam:1", false)));
    assert!(looks_replaced(&stored, &first(1, 100, "steam:2", false)));
    let stored5 = format!("v2:5:100:{:016x}:9", fnv1a("steam:1"));
    assert!(looks_replaced(&stored5, &first(1, 100, "steam:1", false)));
    assert!(!looks_replaced("garbage", &first(1, 1, "x", false)));
    assert!(
        !looks_replaced("1:100:9", &first(1, 5, "x", false)),
        "old format"
    );
}

#[test]
fn schema_is_checked_before_every_sync() {
    // Extra tables and columns are fine.
    let extra = Gl::with(
        &[
            &GL_GAMES.replace("routes TEXT", "newThing TEXT, routes TEXT"),
            &GL_SESSIONS.replace(", interrupted", ", mood TEXT, interrupted"),
            "CREATE TABLE game_notes(gameId TEXT PRIMARY KEY, notes TEXT)",
        ],
        1,
    );
    assert!(read(&extra.path, T0).is_ok());
    // Missing column.
    let missing = Gl::with(
        &[
            GL_GAMES,
            &GL_SESSIONS.replace(", interrupted INTEGER NOT NULL DEFAULT 0", ""),
        ],
        1,
    );
    match read(&missing.path, T0) {
        Err(ReadError::Schema(m)) => assert!(m.contains("interrupted"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Missing table.
    let no_table = Gl::with(&[GL_GAMES], 1);
    assert!(matches!(
        read(&no_table.path, T0),
        Err(ReadError::Schema(_))
    ));
    // A newer GameLobbies schema version.
    let newer = Gl::with(&[GL_GAMES, GL_SESSIONS], 2);
    match read(&newer.path, T0) {
        Err(ReadError::Schema(m)) => assert!(m.contains("version 2"), "{m}"),
        other => panic!("{other:?}"),
    }
    // Not a database at all.
    let dir = tempfile::tempdir().unwrap();
    let junk = dir.path().join("library.sqlite");
    std::fs::write(
        &junk,
        b"this is not sqlite, just some bytes that are long enough............",
    )
    .unwrap();
    assert!(matches!(read(&junk, T0), Err(ReadError::Io(_))));
    // Missing file.
    assert_eq!(
        read(&dir.path().join("nope.sqlite"), T0),
        Err(ReadError::Missing)
    );
}

#[test]
fn invalid_rows_are_skipped() {
    let gl = three_sessions();
    gl.session(10, "steam:620", T0, Some(T0 - 1)); // ends before it starts
    gl.session(11, "steam:620", 5, Some(10)); // 1970
    gl.session(12, "steam:620", T0, Some(T0 + 8 * 86_400_000)); // 8 days
    gl.exec("INSERT INTO play_sessions(id,gameId,startedAt,endedAt,seconds,source) VALUES (13,'steam:620','soon',NULL,0,'x')");
    let snap = read(&gl.path, T0 + 1000 * H).unwrap();
    assert_eq!((snap.sessions.len(), snap.invalid, snap.open), (3, 4, 0));
}

#[test]
fn locked_database_is_busy_and_never_written() {
    let gl = three_sessions();
    // Another process holds the WAL database exclusively: readers get
    // SQLITE_BUSY (after the busy timeout).
    let locker = gl.conn();
    locker
        .execute_batch(
            "PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;
             UPDATE games SET title = title || ''; COMMIT;",
        )
        .unwrap();
    let before = stat(&gl.path);
    let started = Instant::now();
    let result = read_live(&gl.path, T0);
    assert!(matches!(result, Err(ReadError::Busy(_))), "{result:?}");
    assert!(
        started.elapsed() >= Duration::from_millis(1500),
        "waited for the busy timeout"
    );
    drop(locker);
    assert!(read_live(&gl.path, T0).is_ok());
    assert_eq!(stat(&gl.path).map(|s| s.0), before.map(|s| s.0));
}

#[test]
fn reading_never_modifies_the_game_lobby_database() {
    let gl = three_sessions();
    // Close every writer so the WAL is checkpointed away.
    let before = stat(&gl.path);
    let wal = gl.path.with_file_name("library.sqlite-wal");
    let shm = gl.path.with_file_name("library.sqlite-shm");
    let sidecars = (wal.exists(), shm.exists());
    for _ in 0..3 {
        read(&gl.path, T0).unwrap();
    }
    assert_eq!(stat(&gl.path), before);
    // GameLobbies closed (no -wal / -shm): reading leaves none behind.
    assert_eq!(
        (wal.exists(), shm.exists()),
        sidecars,
        "sidecar files unchanged"
    );
    // The read-only connection refuses writes outright.
    let conn = Connection::open_with_flags(&gl.path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert!(conn.execute("DELETE FROM games", []).is_err());
}

#[test]
fn identities_never_carry_paths() {
    assert_eq!(
        game_subject("steam:620", Some("Portal 2")).canonical_key,
        "steam:620"
    );
    assert_eq!(
        game_subject("gog:1207658924", None).canonical_key,
        "gog:1207658924"
    );
    assert_eq!(
        game_subject("emu:abc", Some("Tetris")).canonical_key,
        "gamelobby:emu:abc"
    );
    let s = game_subject(r"local:C:\Games\Secret\x.exe", Some(r"C:\Games\Secret"));
    assert!(
        s.canonical_key.starts_with("gamelobby:h"),
        "{}",
        s.canonical_key
    );
    assert!(!s.detected_name.contains('\\'), "{}", s.detected_name);
    assert!(s.validate().is_ok());
    assert_eq!(s.category_hint.as_deref(), Some("games"));
}

// ---------------------------------------------------------------- the importer thread

fn importer(
    gl: &Gl,
    active: bool,
) -> (
    tempfile::TempDir,
    twologit_storage::WriterHandle,
    GlImporter,
) {
    let dir = tempfile::tempdir().unwrap();
    let db = twologit_storage::Database::open(&dir.path().join("2logit.db")).unwrap();
    let clock: Arc<dyn Clock> = Arc::new(twologit_storage::UtcClock);
    let writer =
        twologit_storage::WriterHandle::start(db, clock.clone(), Default::default()).unwrap();
    let imp = GlImporter::start(GlConfig {
        db_path: gl.path.clone(),
        active,
        writer: writer.client(),
        clock,
        tz_at: |_| 0,
        initial: None,
        debounce: Duration::from_millis(200),
        scratch_dir: scratch(),
        gamelobby_running: || Some(false),
    })
    .unwrap();
    (dir, writer, imp)
}

fn wait_for(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

#[test]
fn importer_syncs_at_start_on_changes_and_on_request_only_while_active() {
    let gl = three_sessions();
    gl.exec("UPDATE games SET cover='lobby-cover://custom.png' WHERE id='steam:620'");
    let (_dir, writer, mut imp) = importer(&gl, false);
    let control = imp.control();
    // Off: a sync request returns at once and imports nothing.
    block_on(control.sync_now(false).unwrap()).unwrap();
    assert_eq!(control.status().counts.imported_sessions, 0);
    assert!(!control.status().mode_active);
    assert!(
        block_on(control.cover_files("steam:620".into()).unwrap())
            .unwrap()
            .is_empty()
    );

    // Switching it on syncs right away (like an engine start in that mode).
    control.set_active(true);
    wait_for("the first sync", || {
        control.status().counts.imported_sessions == 3
    });
    let status = control.status();
    assert!(status.mode_active && status.installed);
    assert_eq!(status.schema_ok, Some(true));
    assert!(status.last_success_utc_ms.is_some());
    assert_eq!(
        block_on(control.cover_files("steam:620".into()).unwrap()).unwrap(),
        ["custom.png"]
    );

    // A change in GameLobbies' folder triggers a (debounced) sync.
    gl.session(4, "steam:620", T0 + 20 * H, Some(T0 + 21 * H));
    wait_for("the change to be imported", || {
        control.status().counts.imported_sessions == 4
    });

    // Off again: changes are not followed.
    control.set_active(false);
    wait_for("the switch", || !control.status().mode_active);
    gl.session(5, "steam:620", T0 + 22 * H, Some(T0 + 23 * H));
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(control.status().counts.imported_sessions, 4);

    // A schema mismatch disables the sync with a clear status.
    control.set_active(true);
    wait_for("the re-sync", || {
        control.status().counts.imported_sessions == 5
    });
    gl.exec("ALTER TABLE play_sessions DROP COLUMN interrupted");
    block_on(control.sync_now(false).unwrap()).unwrap();
    let status = control.status();
    assert_eq!(status.schema_ok, Some(false));
    assert!(status.last_error.unwrap().contains("interrupted"));
    imp.stop();
    let stats = writer.shutdown();
    assert_eq!(stats.events_rejected, 0);
}

#[test]
fn folder_watch_reports_only_library_files() {
    let dir = tempfile::tempdir().unwrap();
    let mut watch = DirWatch::open(dir.path()).unwrap();
    let wait = |w: &DirWatch| unsafe { WaitForMultipleObjects(&[w.event()], false, 3000) };
    std::fs::write(dir.path().join("other.txt"), b"x").unwrap();
    assert_eq!(wait(&watch), WAIT_OBJECT_0);
    assert_eq!(watch.take(), Some(false));
    std::fs::write(dir.path().join("library.sqlite-wal"), b"x").unwrap();
    // Several events may be queued; one of them names the WAL.
    let mut seen = false;
    for _ in 0..5 {
        if wait(&watch) != WAIT_OBJECT_0 {
            break;
        }
        seen |= watch.take() == Some(true);
        if seen {
            break;
        }
    }
    assert!(seen);
}

/// Leftover sidecar files of a GameLobbies that was killed: a copy of the
/// three files taken while a writer still had uncheckpointed data in the WAL.
fn crashed_gamelobby() -> (tempfile::TempDir, PathBuf) {
    let live = three_sessions();
    let conn = live.conn();
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    conn.execute(
        "UPDATE games SET cover='lobby-cover://../secret.png', defaultCover='lobby-cover://fallback.png' WHERE id='steam:620'",
        [],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO play_sessions(id,gameId,startedAt,endedAt,seconds,source) VALUES (9,'steam:620',?1,?2,0,'t')",
        rusqlite::params![T0 + 40 * H, T0 + 41 * H],
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    for suffix in ["", "-wal", "-shm"] {
        std::fs::copy(
            sidecar(&live.path, suffix),
            dir.path().join(format!("library.sqlite{suffix}")),
        )
        .unwrap();
    }
    drop(conn);
    let path = dir.path().join("library.sqlite");
    (dir, path)
}

/// Bytes and (size, mtime) of a file.
type FileState = (Vec<u8>, Option<(u64, std::time::SystemTime)>);

fn fingerprints(path: &Path) -> Vec<FileState> {
    ["", "-wal", "-shm"]
        .iter()
        .map(|s| {
            let p = sidecar(path, s);
            (std::fs::read(&p).unwrap(), stat(&p))
        })
        .collect()
}

#[test]
fn covers_use_the_private_wal_copy_and_only_return_filenames() {
    let (_dir, path) = crashed_gamelobby();
    let before = fingerprints(&path);
    let scratch_dir = scratch();
    let env = ReadEnv {
        gamelobby_running: &|| Some(false),
        scratch_dir: &scratch_dir,
    };
    assert_eq!(
        read_cover_files(&path, &env, "steam:620").unwrap(),
        ["fallback.png"]
    );
    assert!(read_cover_files(&path, &env, "steam:1").unwrap().is_empty());
    let unknown = ReadEnv {
        gamelobby_running: &|| None,
        ..env
    };
    assert!(matches!(
        read_cover_files(&path, &unknown, "steam:620"),
        Err(ReadError::Busy(_))
    ));
    assert_eq!(before, fingerprints(&path));
}

#[test]
fn leftover_sidecars_of_a_closed_game_lobby_are_never_touched() {
    let (_dir, path) = crashed_gamelobby();
    let before = fingerprints(&path);
    for _ in 0..3 {
        let snap = read(&path, T0 + 1000 * H).unwrap();
        // The session that is only in the WAL is seen (read from the copy).
        assert_eq!(snap.sessions.len(), 4);
    }
    assert_eq!(
        fingerprints(&path),
        before,
        "library.sqlite, -wal and -shm byte-identical"
    );
    // The temporary copies are gone.
    let left: Vec<_> = std::fs::read_dir(scratch())
        .map(|d| d.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn the_watch_ignores_shm() {
    assert!(is_relevant_change("library.sqlite"));
    assert!(is_relevant_change("Library.SQLite-WAL"));
    for no in [
        "library.sqlite-shm",
        "library.sqlite.before-update-0.5.0.bak",
        "covers",
        "tray-hint-shown",
    ] {
        assert!(!is_relevant_change(no), "{no}");
    }
    let dir = tempfile::tempdir().unwrap();
    let mut watch = DirWatch::open(dir.path()).unwrap();
    std::fs::write(dir.path().join("library.sqlite-shm"), b"x").unwrap();
    // SAFETY: the watch's own event handle.
    assert_eq!(
        unsafe { WaitForMultipleObjects(&[watch.event()], false, 3000) },
        WAIT_OBJECT_0
    );
    assert_eq!(watch.take(), Some(false));
}

#[test]
fn editing_the_oldest_session_is_not_a_replaced_database() {
    let gl = three_sessions();
    let mut ours = Ours::new();
    ours.sync(&gl, false);
    gl.exec(&format!(
        "UPDATE play_sessions SET startedAt = {}, edited = 1 WHERE id = 1",
        T0 + 600_000
    ));
    let out = ours.sync(&gl, false);
    assert_eq!(out.guarded, None);
    assert_eq!((out.counts.last_inserted, out.counts.last_hidden), (1, 1));
}

#[test]
fn a_too_large_closed_database_is_not_opened() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("library.sqlite");
    std::fs::File::create(&path)
        .unwrap()
        .set_len(MAX_IMAGE_BYTES + 1)
        .unwrap();
    assert!(matches!(read(&path, T0), Err(ReadError::TooLarge(_))));
    // No sidecar appeared: SQLite never opened the file.
    assert!(!sidecar(&path, "-wal").exists() && !sidecar(&path, "-shm").exists());
}

#[test]
fn user_corrections_survive_the_mirror() {
    let gl = three_sessions();
    let mut ours = Ours::new();
    ours.sync(&gl, false);
    let span = |ours: &Ours, ext_prefix: &str| -> i64 {
        ours.db
            .connection()
            .query_row(
                "SELECT id FROM activity_spans WHERE external_id LIKE ?1",
                [format!("{ext_prefix}:%")],
                |r| r.get(0),
            )
            .unwrap()
    };
    let correction = |ours: &Ours, id: i64| {
        twologit_storage::edits::span_correction(ours.db.connection(), id).unwrap()
    };
    // The user excluded session 2 and annotated session 3 themselves.
    let s2 = span(&ours, "2");
    let s3 = span(&ours, "3");
    twologit_storage::edits::set_span_correction(
        ours.db.connection_mut(),
        s2,
        &twologit_storage::edits::SpanCorrection {
            excluded: true,
            note: Some("mine".into()),
            ..Default::default()
        },
        T0,
    )
    .unwrap();
    twologit_storage::edits::set_span_correction(
        ours.db.connection_mut(),
        s3,
        &twologit_storage::edits::SpanCorrection {
            note: Some("great run".into()),
            ..Default::default()
        },
        T0,
    )
    .unwrap();
    // GameLobbies deletes both, then they come back.
    gl.exec("DELETE FROM play_sessions WHERE id IN (2, 3)");
    let out = ours.sync(&gl, true);
    assert_eq!(out.counts.last_hidden, 2);
    assert_eq!(correction(&ours, s2).note.as_deref(), Some("mine"));
    let c3 = correction(&ours, s3);
    assert!(c3.excluded);
    assert_eq!(c3.note.as_deref(), Some("great run"), "the note is kept");
    gl.session(2, "steam:620", T0 + 5 * H, Some(T0 + 6 * H));
    gl.session(3, "custom:4f1c", T0 + 7 * H, Some(T0 + 8 * H));
    let out = ours.sync(&gl, false);
    assert_eq!(out.counts.last_unhidden, 2);
    let c2 = correction(&ours, s2);
    assert!(c2.excluded, "the user's own exclusion stays");
    assert_eq!(c2.note.as_deref(), Some("mine"));
    let c3 = correction(&ours, s3);
    assert!(!c3.excluded, "shown again");
    assert_eq!(c3.note.as_deref(), Some("great run"));
    assert_eq!(ours.count("SELECT count(*) FROM import_hidden"), 0);
}
