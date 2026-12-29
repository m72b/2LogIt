//! "Clean up old entries" against a real SQLite file: what is deleted, what
//! always stays, the copy made first, and the totals before and after.

use std::collections::BTreeMap;
use std::path::PathBuf;

use rusqlite::{OptionalExtension, params};
use twologit_core::query::{CleanupCounts, HistoryEdit, TotalMetric, TotalsGroupBy, TotalsQuery};
use twologit_core::{SourceId, SourceKind, SubjectKind, SubjectRef};
use twologit_storage::cleanup::{self, Prepared};
use twologit_storage::{CLEANUP_BACKUP_INFIX, Database, Error, history, queries, spans};

const S: i64 = 1_000;
const NOW: i64 = 1_790_000_000_000;
/// Start of every scenario.
const T0: i64 = NOW - 10 * 3_600_000;
const HOSTS: &[&str] = &["explorer.exe", "cmd.exe"];

const OTHER_PC: &str = "00000000-0000-4000-8000-000000000001";

struct Db {
    _tmp: tempfile::TempDir,
    path: PathBuf,
    db: Database,
    /// Why the spans added next ended.
    reason: &'static str,
    /// The PC of the spans added next.
    device: String,
}

impl Db {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("2logit.db");
        let db = Database::open(&path).unwrap();
        let conn = db.connection();
        for (id, kind) in [
            ("windows.apps", SourceKind::LocalObserver),
            ("test.import", SourceKind::ExternalImport),
        ] {
            spans::ensure_source(conn, &SourceId::new(id).unwrap(), kind, "Test").unwrap();
        }
        conn.execute(
            "INSERT INTO devices (id, name, kind, is_local, first_seen_utc_ms)
             VALUES (?1, 'Other', 'pc', 0, 0)",
            [OTHER_PC],
        )
        .unwrap();
        Self {
            _tmp: tmp,
            path,
            device: db.device_id().to_string(),
            db,
            reason: "exited",
        }
    }

    fn app(&self, exe: &str) -> i64 {
        let subject = SubjectRef::application(exe, exe).unwrap();
        spans::resolve_subject(self.db.connection(), &subject, NOW).unwrap()
    }

    fn site(&self, host: &str) -> i64 {
        let subject = SubjectRef::website(host).unwrap();
        spans::resolve_subject(self.db.connection(), &subject, NOW).unwrap()
    }

    /// A span of the application tracker; `end: None` is still open.
    fn add(
        &self,
        subject: i64,
        kind: &str,
        start: i64,
        end: Option<i64>,
        parent: Option<i64>,
    ) -> i64 {
        self.insert(
            subject,
            kind,
            "windows.apps",
            "observed",
            T0 + start,
            end.map(|e| T0 + e),
            parent,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn insert(
        &self,
        subject: i64,
        kind: &str,
        source: &str,
        tracking: &str,
        start: i64,
        end: Option<i64>,
        parent: Option<i64>,
    ) -> i64 {
        let (status, tz, reason) = match end {
            Some(_) => ("closed", Some(60), Some(self.reason)),
            None => ("open", None, None),
        };
        self.db
            .connection()
            .query_row(
                "INSERT INTO activity_spans (uuid, subject_id, kind, device_id, source_id,
                     start_utc_ms, end_utc_ms, last_seen_utc_ms, start_tz_offset_min,
                     end_tz_offset_min, tracking_method, confidence, status, end_reason,
                     parent_span_id, external_id, created_utc_ms, updated_utc_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, coalesce(?7, ?6), 60, ?8, ?9, 'exact', ?10,
                         ?11, ?12, ?13, ?14, ?14)
                 RETURNING id",
                params![
                    uuid::Uuid::new_v4().to_string(),
                    subject,
                    kind,
                    self.device,
                    source,
                    start,
                    end,
                    tz,
                    tracking,
                    status,
                    reason,
                    parent,
                    (tracking != "observed").then(|| format!("x{start}-{kind}")),
                    NOW - 1_000,
                ],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn exists(&self, id: i64) -> bool {
        self.db
            .connection()
            .query_row("SELECT 1 FROM activity_spans WHERE id = ?1", [id], |_| {
                Ok(())
            })
            .optional()
            .unwrap()
            .is_some()
    }

    /// Every column of a span by name, as text (to show it did not change).
    fn row(&self, id: i64) -> BTreeMap<String, Option<String>> {
        let conn = self.db.connection();
        let mut stmt = conn
            .prepare("SELECT * FROM activity_spans WHERE id = ?1")
            .unwrap();
        let names: Vec<String> = stmt.column_names().map(str::to_owned).collect();
        stmt.query_row([id], |r| {
            names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    r.get_ref(i).map(|v| {
                        let text = match v {
                            rusqlite::types::ValueRef::Null => None,
                            rusqlite::types::ValueRef::Integer(i) => Some(i.to_string()),
                            rusqlite::types::ValueRef::Text(t) => {
                                Some(String::from_utf8_lossy(t).into_owned())
                            }
                            other => Some(format!("{other:?}")),
                        };
                        (name.clone(), text)
                    })
                })
                .collect()
        })
        .unwrap()
    }

    fn parent(&self, id: i64) -> Option<i64> {
        self.db
            .connection()
            .query_row(
                "SELECT parent_span_id FROM activity_spans WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.db
            .connection()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    fn edit(&mut self, edit: HistoryEdit) {
        history::apply(self.db.connection_mut(), &edit, NOW, |_| 60).unwrap();
    }

    fn preview(&self) -> CleanupCounts {
        cleanup::preview(self.db.connection(), HOSTS, NOW).unwrap()
    }

    fn run(&mut self) -> (Prepared, CleanupCounts) {
        let path = self.path.clone();
        cleanup::run(self.db.connection_mut(), &path, HOSTS, NOW, 2).unwrap()
    }

    fn copies(&self) -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(self.path.parent().unwrap())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.to_string_lossy().contains(CLEANUP_BACKUP_INFIX))
            .collect();
        found.sort();
        found
    }

    fn totals(&self) -> Vec<(TotalMetric, i64)> {
        let q = TotalsQuery {
            from_ms: T0,
            to_ms: T0 + 10_000 * S,
            group_by: TotalsGroupBy::Kind,
            limit: 100,
        };
        let mut rows: Vec<_> = queries::totals(self.db.connection(), &q, NOW)
            .unwrap()
            .rows
            .into_iter()
            .map(|r| (r.metric, r.total_ms))
            .collect();
        rows.sort();
        rows
    }
}

fn counts(app_foreground: u64, web_active: u64, app_running: u64) -> CleanupCounts {
    CleanupCounts {
        app_foreground,
        web_active,
        app_running,
        total: app_foreground + web_active + app_running,
    }
}

#[test]
fn background_time_after_a_pause_or_sleep_stays_once_used() {
    let mut db = Db::new();
    let (used, never, rebooted) = (db.app("used.exe"), db.app("never.exe"), db.app("re.exe"));
    let mut run = |app: i64, reason: &'static str, start: i64| {
        db.reason = reason;
        db.add(app, "app_running", start * S, Some((start + 90) * S), None)
    };
    let kept = [
        run(used, "sleep", 0),
        run(used, "paused", 100),
        run(used, "sleep", 200),
        run(used, "exited", 300),
        run(rebooted, "shutdown", 0),
    ];
    let gone = [
        run(used, "sleep", 400),
        run(used, "exited", 500),
        run(never, "sleep", 0),
        run(never, "exited", 100),
        run(rebooted, "exited", 100),
    ];
    // Used again later: that does not reach back.
    let later = run(used, "exited", 600);
    db.add(used, "app_foreground", 10 * S, Some(30 * S), None);
    db.add(rebooted, "app_foreground", 10 * S, Some(30 * S), None);
    db.add(used, "app_foreground", 610 * S, Some(630 * S), None);

    assert_eq!(db.preview(), counts(0, 0, 5));
    // In batches of two, and again.
    assert_eq!(db.run().1, counts(0, 0, 5));
    assert_eq!(db.preview(), counts(0, 0, 0));
    assert!(kept.iter().chain([&later]).all(|id| db.exists(*id)));
    assert!(!gone.iter().any(|id| db.exists(*id)));
}

#[test]
fn another_pc_does_not_end_a_run_here() {
    let mut db = Db::new();
    let a = db.app("a.exe");
    let here = std::mem::replace(&mut db.device, OTHER_PC.into());
    db.add(a, "app_running", 0, Some(150 * S), None);
    db.device = here;
    db.reason = "paused";
    db.add(a, "app_running", 10 * S, Some(100 * S), None);
    db.add(a, "app_foreground", 20 * S, Some(40 * S), None);
    db.add(a, "app_running", 200 * S, Some(300 * S), None);
    assert_eq!(db.preview(), counts(0, 0, 0));
}

#[test]
fn only_what_was_counted_is_deleted() {
    // Overlapping runs, as after a clock change.
    let mut db = Db::new();
    let (a, b) = (db.app("a.exe"), db.app("b.exe"));
    db.add(b, "app_running", 0, Some(10 * S), None);
    db.add(a, "app_running", 0, Some(1_000 * S), None);
    db.add(a, "app_foreground", 10 * S, Some(30 * S), None);
    db.add(a, "app_running", 100 * S, Some(200 * S), None);
    db.add(a, "app_foreground", 250 * S, Some(260 * S), None);
    db.add(a, "app_running", 300 * S, Some(400 * S), None);
    let before = db.preview();
    let path = db.path.clone();
    let deleted = cleanup::run(db.db.connection_mut(), &path, HOSTS, NOW, 1)
        .unwrap()
        .1;
    assert_eq!(deleted, before);
    assert_eq!(db.preview(), counts(0, 0, 0));
}

#[test]
fn open_and_crashed_entries_are_not_short() {
    let db = Db::new();
    let a = db.app("a.exe");
    db.add(a, "app_foreground", 0, Some(S), None);
    let open = db.add(a, "app_foreground", 10 * S, None, None);
    let path = db.path.clone();
    let prepared = cleanup::prepare(db.db.connection(), &path, HOSTS, NOW).unwrap();
    assert_eq!(prepared.counts, counts(1, 0, 0));
    assert!(
        !prepared.ids.contains(&open),
        "the copy has it without an end"
    );
    // Found open after a crash: the end is only the last sign of life.
    db.db
        .connection()
        .execute(
            "UPDATE activity_spans SET status = 'recovered', end_reason = 'crash_recovered',
                 end_utc_ms = start_utc_ms + 1000, last_seen_utc_ms = start_utc_ms + 1000,
                 end_tz_offset_min = 60 WHERE id = ?1",
            [open],
        )
        .unwrap();
    assert_eq!(db.preview(), counts(1, 0, 0));
}

#[test]
fn a_very_long_entry_still_counts_as_use() {
    let mut db = Db::new();
    let a = db.app("a.exe");
    let hour = 3_600 * S;
    db.add(a, "app_foreground", 0, Some(8 * hour), None);
    db.add(a, "app_running", 7 * hour, Some(8 * hour), None);
    let gone = db.add(a, "app_running", 9 * hour, Some(9 * hour + S), None);
    assert_eq!(db.preview(), counts(0, 0, 1));
    db.run();
    assert!(!db.exists(gone));
}

#[test]
fn short_entries_go_and_five_seconds_stay() {
    let mut db = Db::new();
    let (a, browser) = (db.app("a.exe"), db.app("browser.exe"));
    let site = db.site("example.com");
    let run = db.add(a, "app_running", 0, Some(100 * S), None);
    let short = db.add(a, "app_foreground", 10 * S, Some(10 * S + 4_999), Some(run));
    let five = db.add(a, "app_foreground", 20 * S, Some(25 * S), Some(run));
    let zero = db.add(a, "app_foreground", 30 * S, Some(30 * S), Some(run));
    let open = db.add(a, "app_foreground", 90 * S, None, None);
    let brun = db.add(browser, "app_running", 0, Some(100 * S), None);
    let front = db.add(browser, "app_foreground", 40 * S, Some(70 * S), Some(brun));
    let web_short = db.add(
        site,
        "web_active",
        41 * S,
        Some(41 * S + 4_999),
        Some(front),
    );
    let web_five = db.add(site, "web_active", 50 * S, Some(55 * S), Some(front));

    assert_eq!(db.preview(), counts(2, 1, 0));
    let (prepared, deleted) = db.run();
    assert_eq!(prepared.counts, counts(2, 1, 0));
    assert_eq!(deleted, counts(2, 1, 0));
    for gone in [short, zero, web_short] {
        assert!(!db.exists(gone), "{gone}");
    }
    for kept in [run, five, open, brun, front, web_five] {
        assert!(db.exists(kept), "{kept}");
    }
}

#[test]
fn background_running_time_goes() {
    let mut db = Db::new();
    let span = |exe: &str, kind: &str, start: i64, end: Option<i64>, parent: Option<i64>| {
        let subject = db.app(exe);
        db.add(subject, kind, start * S, end.map(|e| e * S), parent)
    };
    // Never in front.
    let never = span("b.exe", "app_running", 0, Some(100), None);
    // Only switched past.
    let passed = span("c.exe", "app_running", 0, Some(100), None);
    let passed_front = span("c.exe", "app_foreground", 10, Some(12), Some(passed));
    // In front, though the foreground span has no parent.
    let used = span("d.exe", "app_running", 0, Some(100), None);
    let used_front = span("d.exe", "app_foreground", 50, Some(200), None);
    // In front only after it ended (touching is no overlap).
    let later = span("e.exe", "app_running", 0, Some(100), None);
    let later_front = span("e.exe", "app_foreground", 100, Some(200), None);
    // Host programs: the running time goes, their time in front stays.
    let host = span("explorer.exe", "app_running", 0, Some(100), None);
    let host_front = span("explorer.exe", "app_foreground", 10, Some(60), Some(host));
    let host_front_before = db.row(host_front);
    // Used under the entry it is merged with.
    let merged = span("f.exe", "app_running", 0, Some(100), None);
    let merged_front = span("g.exe", "app_foreground", 10, Some(60), None);
    let (f, g) = (db.app("f.exe"), db.app("g.exe"));
    // Used, as the user corrected another entry's item to this one.
    let corrected = span("h.exe", "app_running", 0, Some(100), None);
    let moved = span("i.exe", "app_foreground", 10, Some(60), None);
    let h = db.app("h.exe");
    db.db
        .connection()
        .execute(
            "INSERT INTO span_corrections (span_id, corrected_subject_id, updated_utc_ms)
             VALUES (?1, ?2, ?3)",
            params![moved, h, NOW],
        )
        .unwrap();
    // Still running, or in front right now.
    let open = span("j.exe", "app_running", 0, None, None);
    let now_running = span("k.exe", "app_running", 0, Some(100), None);
    let now_front = span("k.exe", "app_foreground", 50, None, None);
    db.edit(HistoryEdit::Merge {
        subject_id: g,
        into_subject_id: f,
    });

    assert_eq!(db.preview(), counts(1, 0, 4));
    let (_, deleted) = db.run();
    assert_eq!(deleted, counts(1, 0, 4));
    for gone in [never, passed, passed_front, later, host] {
        assert!(!db.exists(gone), "{gone}");
    }
    for kept in [
        used,
        used_front,
        later_front,
        host_front,
        merged,
        merged_front,
        corrected,
        moved,
        open,
        now_running,
        now_front,
    ] {
        assert!(db.exists(kept), "{kept}");
    }
    // ON DELETE SET NULL cleared only the parent; the triggers that keep
    // recorded columns unchanged did not object, and nothing else changed.
    assert_eq!(db.parent(host_front), None);
    let mut expected = host_front_before;
    assert_eq!(expected["parent_span_id"], Some(host.to_string()));
    expected.insert("parent_span_id".into(), None);
    assert_eq!(db.row(host_front), expected);
}

#[test]
fn deleting_a_parent_only_clears_the_link_of_its_children() {
    // What the foreign key really does, without the clean-up's rules.
    let db = Db::new();
    let a = db.app("a.exe");
    let run = db.add(a, "app_running", 0, Some(100 * S), None);
    let front = db.add(a, "app_foreground", 10 * S, Some(20 * S), Some(run));
    let other = db.add(a, "app_running", 200 * S, Some(300 * S), None);
    let other_front = db.add(a, "app_foreground", 210 * S, Some(220 * S), Some(other));
    let before = db.row(front);
    let conn = db.db.connection();
    conn.execute("DELETE FROM activity_spans WHERE id = ?1", [run])
        .unwrap();
    let mut expected = before;
    assert_eq!(expected["parent_span_id"], Some(run.to_string()));
    expected.insert("parent_span_id".into(), None);
    assert_eq!(db.row(front), expected);
    // Parent and child in one statement.
    conn.execute(
        "DELETE FROM activity_spans WHERE id IN (?1, ?2)",
        [other, other_front],
    )
    .unwrap();
    assert!(!db.exists(other) && !db.exists(other_front));
    // A real change of a recorded column is still refused.
    assert!(
        conn.execute(
            "UPDATE activity_spans SET start_utc_ms = start_utc_ms + 1 WHERE id = ?1",
            [front]
        )
        .is_err()
    );
}

#[test]
fn what_the_user_or_an_import_touched_stays() {
    let mut db = Db::new();
    let a = db.app("a.exe");
    let short =
        |db: &Db, n: i64| db.add(a, "app_foreground", n * 10 * S, Some(n * 10 * S + S), None);
    let hidden = short(&db, 1);
    let restored = short(&db, 2);
    let tagged = short(&db, 3);
    let noted = short(&db, 4);
    let import_hidden = short(&db, 5);
    let in_import = short(&db, 6);
    let import_hid = short(&db, 7);
    let replaced = short(&db, 8);
    let control = short(&db, 9);
    db.edit(HistoryEdit::SetHidden {
        span_id: hidden,
        hidden: true,
    });
    // A correction that was undone again still has its history.
    db.edit(HistoryEdit::SetTimes {
        span_id: restored,
        start_ms: T0 + 20 * S,
        end_ms: T0 + 22 * S,
    });
    db.edit(HistoryEdit::RestoreTimes { span_id: restored });
    let conn = db.db.connection();
    conn.execute_batch(&format!(
        "INSERT INTO tags (id, name, created_utc_ms) VALUES (1, 'work', 0);
         INSERT INTO span_tags (span_id, tag_id) VALUES ({tagged}, 1);
         UPDATE activity_spans SET user_metadata = '{{\"note\":1}}' WHERE id = {noted};
         INSERT INTO import_hidden (span_id, source_id, excluded_by_import, hidden_utc_ms)
             VALUES ({import_hidden}, 'test.import', 0, 0);
         INSERT INTO file_imports (id, kind, state, started_utc_ms, finished_utc_ms)
             VALUES (1, 'spotify_extended', 'done', 0, 1);
         INSERT INTO file_import_spans (import_id, span_id) VALUES (1, {in_import});
         INSERT INTO file_import_hides (span_id, import_id) VALUES ({import_hid}, 1);
         INSERT INTO music_replaced (span_id, hidden_utc_ms) VALUES ({replaced}, 0);"
    ))
    .unwrap();
    // Not from the live tracker.
    let imported = db.insert(
        a,
        "app_foreground",
        "test.import",
        "imported_exact",
        T0,
        Some(T0 + S),
        None,
    );
    // A game, and an application that may be one.
    let game_exe = db.app("game.exe");
    let maybe_game = db.app("maybe.exe");
    let game = spans::resolve_subject(
        conn,
        &SubjectRef::new(SubjectKind::Game, "some-game", "Some Game"),
        NOW,
    )
    .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO game_executables (exe_key, game_subject_id, origin, created_utc_ms)
             VALUES ('game.exe', {game}, 'manual', 0);
         INSERT INTO game_candidates (exe_key, exe_name, signal, status, first_seen_utc_ms)
             VALUES ('maybe.exe', 'maybe.exe', 'fullscreen', 'pending', 0);"
    ))
    .unwrap();
    let game_front = db.add(game_exe, "app_foreground", 0, Some(S), None);
    let game_run = db.add(game_exe, "app_running", 0, Some(100 * S), None);
    let maybe_run = db.add(maybe_game, "app_running", 0, Some(100 * S), None);
    // Running time whose only (short) foreground span is tagged, and
    // running time the user tagged itself.
    let b = db.app("b.exe");
    let parent = db.add(b, "app_running", 0, Some(100 * S), None);
    let tagged_child = db.add(b, "app_foreground", 10 * S, Some(11 * S), Some(parent));
    let c = db.app("c.exe");
    let tagged_run = db.add(c, "app_running", 0, Some(100 * S), None);
    db.db
        .connection()
        .execute_batch(&format!(
            "INSERT INTO span_tags (span_id, tag_id) VALUES ({tagged_child}, 1), ({tagged_run}, 1);"
        ))
        .unwrap();
    let touched = [
        "SELECT count(*) FROM span_corrections",
        "SELECT count(*) FROM correction_history",
        "SELECT count(*) FROM span_tags",
        "SELECT count(*) FROM import_hidden",
        "SELECT count(*) FROM file_import_spans",
        "SELECT count(*) FROM file_import_hides",
        "SELECT count(*) FROM music_replaced",
    ]
    .map(|q| db.count(q));

    assert_eq!(db.preview(), counts(1, 0, 0));
    let (_, deleted) = db.run();
    assert_eq!(deleted, counts(1, 0, 0));
    assert!(!db.exists(control));
    for kept in [
        hidden,
        restored,
        tagged,
        noted,
        import_hidden,
        in_import,
        import_hid,
        replaced,
        imported,
        game_front,
        game_run,
        maybe_run,
        parent,
        tagged_child,
        tagged_run,
    ] {
        assert!(db.exists(kept), "{kept}");
    }
    let after = [
        "SELECT count(*) FROM span_corrections",
        "SELECT count(*) FROM correction_history",
        "SELECT count(*) FROM span_tags",
        "SELECT count(*) FROM import_hidden",
        "SELECT count(*) FROM file_import_spans",
        "SELECT count(*) FROM file_import_hides",
        "SELECT count(*) FROM music_replaced",
    ]
    .map(|q| db.count(q));
    assert_eq!(after, touched);
}

#[test]
fn subjects_categories_and_settings_stay() {
    let mut db = Db::new();
    let a = db.app("a.exe");
    db.add(a, "app_running", 0, Some(10 * S), None);
    db.db.app_meta().set("some.setting", "1").unwrap();
    let before = [
        "SELECT count(*) FROM subjects",
        "SELECT count(*) FROM categories",
        "SELECT count(*) FROM app_meta",
    ]
    .map(|q| db.count(q));
    let (_, deleted) = db.run();
    assert_eq!(deleted, counts(0, 0, 1));
    let after = [
        "SELECT count(*) FROM subjects",
        "SELECT count(*) FROM categories",
        "SELECT count(*) FROM app_meta",
    ]
    .map(|q| db.count(q));
    assert_eq!(after, before);
}

#[test]
fn a_copy_is_made_first_and_a_failed_copy_deletes_nothing() {
    let mut db = Db::new();
    let a = db.app("a.exe");
    let span = db.add(a, "app_running", 0, Some(10 * S), None);
    let elsewhere = db.path.parent().unwrap().join("missing").join("2logit.db");
    let err = cleanup::run(db.db.connection_mut(), &elsewhere, HOSTS, NOW, 100).unwrap_err();
    assert!(matches!(err, Error::Backup(_)), "{err}");
    assert!(db.exists(span));
    assert!(db.copies().is_empty());

    let (prepared, deleted) = db.run();
    assert_eq!(deleted, counts(0, 0, 1));
    assert!(!db.exists(span));
    let copy = prepared.backup.unwrap();
    assert_eq!(db.copies(), std::slice::from_ref(&copy));
    // The copy still has the entry.
    let copy = rusqlite::Connection::open(&copy).unwrap();
    let found: i64 = copy
        .query_row(
            "SELECT count(*) FROM activity_spans WHERE id = ?1",
            [span],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(found, 1);
}

#[test]
fn a_second_run_finds_nothing_and_makes_no_copy() {
    let mut db = Db::new();
    let (a, site) = (db.app("a.exe"), db.site("example.com"));
    let run = db.add(a, "app_running", 0, Some(100 * S), None);
    let front = db.add(a, "app_foreground", 0, Some(50 * S), Some(run));
    db.add(a, "app_foreground", 60 * S, Some(61 * S), Some(run));
    db.add(site, "web_active", 10 * S, Some(11 * S), Some(front));
    db.add(db.app("b.exe"), "app_running", 0, Some(100 * S), None);
    let (_, deleted) = db.run();
    assert_eq!(deleted, counts(1, 1, 1));
    assert_eq!(db.copies().len(), 1);
    let spans_left = db.count("SELECT count(*) FROM activity_spans");

    assert_eq!(db.preview(), CleanupCounts::default());
    let (prepared, deleted) = db.run();
    assert_eq!(deleted, CleanupCounts::default());
    assert_eq!(prepared.backup, None);
    assert_eq!(db.copies().len(), 1);
    assert_eq!(db.count("SELECT count(*) FROM activity_spans"), spans_left);
}

#[test]
fn totals_change_only_by_the_deleted_entries() {
    let mut db = Db::new();
    let (a, b, z) = (db.app("a.exe"), db.app("b.exe"), db.app("z.exe"));
    let site = db.site("example.com");
    let ra = db.add(a, "app_running", 0, Some(100 * S), None);
    db.add(a, "app_foreground", 10 * S, Some(40 * S), Some(ra));
    db.add(a, "app_foreground", 50 * S, Some(53 * S), Some(ra));
    db.add(b, "app_running", 0, Some(60 * S), None);
    let rz = db.add(z, "app_running", 200 * S, Some(300 * S), None);
    let fz = db.add(z, "app_foreground", 200 * S, Some(300 * S), Some(rz));
    db.add(site, "web_active", 210 * S, Some(214 * S), Some(fz));
    db.add(site, "web_active", 220 * S, Some(240 * S), Some(fz));
    // Other kinds and sources are never touched.
    let song = spans::resolve_subject(
        db.db.connection(),
        &SubjectRef::new(SubjectKind::MusicTrack, "x|y", "Y"),
        NOW,
    )
    .unwrap();
    db.insert(
        song,
        "media_playback",
        "test.import",
        "imported_exact",
        T0,
        Some(T0 + 2 * S),
        None,
    );

    use TotalMetric::*;
    assert_eq!(
        db.totals(),
        [
            (AppRunning, 260 * S),
            (AppForeground, 133 * S),
            (MediaPlayback, 2 * S),
            (WebActive, 24 * S),
            (BackgroundRuntime, 127 * S),
        ]
    );
    let (_, deleted) = db.run();
    assert_eq!(deleted, counts(1, 1, 1));
    // Foreground -3 s and websites -4 s (the short entries), running -60 s
    // (b.exe). Background: b.exe's 60 s go; the 3 s a.exe was in front
    // briefly now count as a.exe running in the background (+3 s).
    assert_eq!(
        db.totals(),
        [
            (AppRunning, 200 * S),
            (AppForeground, 130 * S),
            (MediaPlayback, 2 * S),
            (WebActive, 20 * S),
            (BackgroundRuntime, 70 * S),
        ]
    );
}

#[test]
fn batches_check_every_entry_again() {
    let mut db = Db::new();
    let a = db.app("a.exe");
    let ids: Vec<i64> = (0..5)
        .map(|n| db.add(a, "app_foreground", n * 10 * S, Some(n * 10 * S + S), None))
        .collect();
    let path = db.path.clone();
    let prepared = cleanup::prepare(db.db.connection(), &path, HOSTS, NOW).unwrap();
    assert_eq!(prepared.counts, counts(5, 0, 0));
    assert!(prepared.backup.is_some());
    // Recorded after the copy: not in it, so not deleted now.
    let late = db.add(a, "app_foreground", 100 * S, Some(101 * S), None);

    let conn = db.db.connection_mut();
    let mut deleted = cleanup::delete_batch(conn, HOSTS, &prepared.ids[..2], NOW).unwrap();
    assert_eq!(deleted, counts(2, 0, 0));
    // The user tags one between two batches.
    conn.execute_batch(&format!(
        "INSERT INTO tags (id, name, created_utc_ms) VALUES (1, 'keep', 0);
         INSERT INTO span_tags (span_id, tag_id) VALUES ({}, 1);",
        ids[3]
    ))
    .unwrap();
    for part in prepared.ids[2..].chunks(2) {
        deleted.merge(&cleanup::delete_batch(conn, HOSTS, part, NOW).unwrap());
    }
    assert_eq!(deleted, counts(4, 0, 0));
    assert!(db.exists(ids[3]));
    assert!(db.exists(late));
    assert_eq!(db.preview(), counts(1, 0, 0), "only the late one is left");
}

/// Test builds from before Feature 8b was finished ran a draft of migration
/// 0006 without `music_replaced`: the clean-up failed there with "no such
/// table". Migration 0010 adds it, and leaves every other database alone.
#[test]
fn a_database_without_music_replaced_is_repaired() {
    let mut db = Db::new();
    let app = db.app("app.exe");
    let short = db.add(app, "app_foreground", 0, Some(S), None);
    let used = db.add(app, "app_foreground", 60 * S, Some(120 * S), None);
    let marked = db.add(app, "app_foreground", 200 * S, Some(201 * S), None);
    let reopen = |db: &mut Db| {
        let elsewhere = Database::open(&db.path.with_file_name("other.db")).unwrap();
        drop(std::mem::replace(&mut db.db, elsewhere));
        db.db = Database::open(&db.path).unwrap();
    };
    let table = "SELECT sql FROM sqlite_master WHERE name = 'music_replaced'";
    let definition = |db: &Db| -> String {
        db.db
            .connection()
            .query_row(table, [], |r| r.get::<_, String>(0))
            .unwrap()
            .replace("\r\n", "\n")
    };
    let expected = definition(&db);

    // Version 9 with the table: its rows stay.
    db.db
        .connection()
        .execute_batch(&format!(
            "INSERT INTO music_replaced (span_id, hidden_utc_ms) VALUES ({marked}, 5);
             PRAGMA user_version = 9;"
        ))
        .unwrap();
    reopen(&mut db);
    assert_eq!(db.count("SELECT hidden_utc_ms FROM music_replaced"), 5);
    assert_eq!(definition(&db), expected);

    // Version 9 without it.
    db.db
        .connection()
        .execute_batch("DROP TABLE music_replaced; PRAGMA user_version = 9;")
        .unwrap();
    let err = cleanup::preview(db.db.connection(), HOSTS, NOW).unwrap_err();
    assert!(err.to_string().contains("music_replaced"), "{err}");
    let copy = db.path.with_file_name("2logit.db.before-update");
    std::fs::remove_file(&copy).unwrap();
    let before = db.row(used);
    reopen(&mut db);
    assert_eq!(definition(&db), expected);
    assert!(copy.exists(), "copied before the repair");
    assert_eq!(db.preview().app_foreground, 2);
    let (prepared, deleted) = db.run();
    assert!(prepared.backup.is_some());
    assert_eq!(deleted.app_foreground, 2);
    assert!(!db.exists(short) && !db.exists(marked));
    assert_eq!(db.row(used), before);
}
/// About 200,000 spans of the application tracker. Ignored by default; run
/// it in release:
/// `cargo test --release -p twologit-storage --test cleanup -- --ignored --nocapture`
#[test]
#[ignore = "measurement, not a check"]
fn clean_up_200k_spans() {
    use std::time::Instant;
    let mut db = Db::new();
    let conn = db.db.connection();
    conn.execute(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
         INSERT INTO subjects (uuid, kind, canonical_key, detected_name, created_utc_ms,
             updated_utc_ms)
         SELECT printf('%08x-0000-4000-8000-%012x', i, i),
                CASE WHEN i <= 250 THEN 'application' ELSE 'website' END,
                CASE WHEN i = 1 THEN 'explorer.exe' WHEN i <= 250 THEN 'app' || i || '.exe'
                     ELSE 'site' || i || '.example' END,
                'Item ' || i, ?1, ?1 FROM n",
        [NOW],
    )
    .unwrap();
    // Two years: per slot of 10 minutes one running span (every 4th never
    // in front), its foreground spans (half of them shorter than 5 s) and a
    // website span inside every third foreground span.
    let device = db.db.device_id().to_owned();
    let slots = 66_000i64;
    let tx = db.db.connection_mut().transaction().unwrap();
    {
        let mut insert = tx
            .prepare(
                "INSERT INTO activity_spans (uuid, subject_id, kind, device_id, source_id,
                     start_utc_ms, end_utc_ms, last_seen_utc_ms, start_tz_offset_min,
                     end_tz_offset_min, tracking_method, confidence, status, end_reason,
                     parent_span_id, created_utc_ms, updated_utc_ms)
                 VALUES (?1, ?2, ?3, ?4, 'windows.apps', ?5, ?6, ?6, 0, 0, 'observed', 'exact',
                         'closed', 'exited', ?7, ?8, ?8)",
            )
            .unwrap();
        let mut add = |subject: i64, kind: &str, start: i64, end: i64, parent: Option<i64>| {
            insert
                .execute(params![
                    uuid::Uuid::new_v4().to_string(),
                    subject,
                    kind,
                    device,
                    start,
                    end,
                    parent,
                    NOW
                ])
                .unwrap();
            tx.last_insert_rowid()
        };
        let start0 = NOW - slots * 600 * S;
        for slot in 0..slots {
            let t = start0 + slot * 600 * S;
            let app = 1 + slot % 250;
            let run = add(app, "app_running", t, t + 500 * S, None);
            if slot % 4 == 3 {
                continue;
            }
            for k in 0..2 {
                let f0 = t + k * 100 * S;
                let len = if k == 0 { 3 * S } else { 60 * S };
                let front = add(app, "app_foreground", f0, f0 + len, Some(run));
                if slot % 3 == 0 {
                    let site = 251 + slot % 50;
                    let web = if k == 0 { 2 * S } else { 30 * S };
                    add(site, "web_active", f0, f0 + web, Some(front));
                }
            }
        }
    }
    tx.commit().unwrap();
    let total = db.count("SELECT count(*) FROM activity_spans");
    let size = std::fs::metadata(&db.path).unwrap().len() / (1 << 20);
    println!("{total} spans, {size} MiB");

    let t = Instant::now();
    let preview = db.preview();
    println!("preview: {} ms, {preview:?}", t.elapsed().as_millis());

    let path = db.path.clone();
    let conn = db.db.connection_mut();
    let t = Instant::now();
    let prepared = cleanup::prepare(conn, &path, HOSTS, NOW).unwrap();
    println!("count + copy: {} ms", t.elapsed().as_millis());
    let (mut longest, mut batches) = (0, 0);
    let t = Instant::now();
    for ids in prepared.ids.chunks(cleanup::DEFAULT_BATCH) {
        let b0 = Instant::now();
        cleanup::delete_batch(conn, HOSTS, ids, NOW).unwrap();
        longest = longest.max(b0.elapsed().as_millis());
        batches += 1;
    }
    println!(
        "delete: {} ms in {batches} batches, longest batch {longest} ms",
        t.elapsed().as_millis()
    );
    let t = Instant::now();
    assert_eq!(db.preview(), CleanupCounts::default());
    println!("second preview: {} ms", t.elapsed().as_millis());
    assert_eq!(prepared.counts, preview);
    println!(
        "{} spans left",
        db.count("SELECT count(*) FROM activity_spans")
    );
}
