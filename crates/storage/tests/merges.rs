//! Merged entries (migration 0009): past and future time counts under the
//! target, nothing recorded changes, separating restores the former state,
//! and nothing excluded comes back.

use rusqlite::Connection;
use twologit_core::query::{
    GameQuery, HistoryEdit, HistoryResult, MediaDailyQuery, MediaLevel, MediaLibraryQuery,
    MediaSort, MediaType, MediaViewsDailyQuery, SpanQuery, SubjectQuery, TotalsGroupBy,
    TotalsQuery,
};
use twologit_core::{
    ActivityKind, EndReason, SourceId, SourceKind, SpanKey, SpanStart, SubjectKind, SubjectRef,
};
use twologit_storage::{
    Database, Error, edits, game_queries, history, media_queries, merges, migrations, queries,
    song_covers, spans,
};

const DAY: i64 = 86_400_000;
const H: i64 = 3_600_000;
const M: i64 = 60_000;
/// 2026-11-27 00:00 UTC.
const D0: i64 = 20_784 * DAY;
const NOW: i64 = D0 + 2 * DAY;

struct Db {
    _dir: tempfile::TempDir,
    db: Database,
    next: u64,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("2logit.db")).unwrap();
        Self::with(dir, db)
    }

    fn with(dir: tempfile::TempDir, db: Database) -> Self {
        for (id, kind) in [
            ("windows.media", SourceKind::LocalObserver),
            ("windows.apps", SourceKind::LocalObserver),
            ("youtube.import", SourceKind::ExternalImport),
        ] {
            spans::ensure_source(db.connection(), &SourceId::new(id).unwrap(), kind, id).unwrap();
        }
        Self {
            _dir: dir,
            db,
            next: 0,
        }
    }

    fn conn(&self) -> &Connection {
        self.db.connection()
    }

    fn span(
        &mut self,
        source: &str,
        kind: ActivityKind,
        subject: &SubjectRef,
        start: i64,
        end: i64,
    ) -> i64 {
        self.next += 1;
        let s = SpanStart::observed(
            SpanKey::new(SourceId::new(source).unwrap(), self.next),
            subject.clone(),
            kind,
            start,
            0,
        );
        let conn = self.db.connection();
        let subject_id = spans::resolve_subject(conn, subject, NOW).unwrap();
        let device = self.db.device_id().to_owned();
        let id = spans::insert_open_span(conn, &s, subject_id, &device, None, NOW).unwrap();
        spans::close_span(conn, id, end, 0, EndReason::Paused, NOW).unwrap();
        id
    }

    fn play(&mut self, subject: &SubjectRef, start: i64, end: i64) -> i64 {
        self.span(
            "windows.media",
            ActivityKind::MediaPlayback,
            subject,
            start,
            end,
        )
    }

    fn id(&self, kind: &str, key: &str) -> i64 {
        self.conn()
            .query_row(
                "SELECT id FROM subjects WHERE kind = ?1 AND canonical_key = ?2",
                [kind, key],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn edit(&mut self, edit: HistoryEdit) -> twologit_storage::Result<HistoryResult> {
        history::apply(self.db.connection_mut(), &edit, NOW, |_| 0)
    }

    fn merge(&mut self, id: i64, into: i64) -> twologit_storage::Result<HistoryResult> {
        self.edit(HistoryEdit::Merge {
            subject_id: id,
            into_subject_id: into,
        })
    }

    fn separate(&mut self, id: i64) -> twologit_storage::Result<HistoryResult> {
        self.edit(HistoryEdit::Separate { subject_id: id })
    }

    fn view(&self, subject: &SubjectRef, at: i64, external: &str) {
        let id = spans::resolve_subject(self.conn(), subject, NOW).unwrap();
        self.conn()
            .execute(
                "INSERT INTO media_views (subject_id, source_id, external_id, viewed_utc_ms,
                     tz_offset_min, created_utc_ms)
                 VALUES (?1, 'youtube.import', ?2, ?3, 0, ?4)",
                rusqlite::params![id, external, at, NOW],
            )
            .unwrap();
    }

    fn snapshot(&self) -> String {
        // Every recorded row, to show a merge changes none of them.
        let mut out = String::new();
        for table in [
            "activity_spans",
            "subjects",
            "span_corrections",
            "media_views",
        ] {
            let mut stmt = self
                .conn()
                .prepare(&format!("SELECT * FROM {table} ORDER BY 1"))
                .unwrap();
            let n = stmt.column_count();
            let rows = stmt
                .query_map([], |r| {
                    let mut line = String::new();
                    for i in 0..n {
                        let v: rusqlite::types::Value = r.get(i)?;
                        line.push_str(&format!("{v:?}|"));
                    }
                    Ok(line)
                })
                .unwrap();
            for row in rows {
                out.push_str(&row.unwrap());
                out.push('\n');
            }
        }
        out
    }
}

fn show(key: &str, name: &str) -> SubjectRef {
    SubjectRef::new(SubjectKind::TvShow, key, name)
}

fn episode(show_key: &str, show_name: &str, e: u32) -> SubjectRef {
    SubjectRef::new(
        SubjectKind::TvEpisode,
        format!("{show_key}|s01e{e:02}"),
        format!("{show_name} S01E{e:02}"),
    )
    .with_parent(show(show_key, show_name))
}

fn movie(key: &str) -> SubjectRef {
    SubjectRef::new(SubjectKind::Movie, key, key)
}

fn video(key: &str) -> SubjectRef {
    SubjectRef::new(SubjectKind::Video, key, key)
}

fn app(key: &str) -> SubjectRef {
    SubjectRef::new(SubjectKind::Application, key, key)
}

fn subject_totals(db: &Db) -> Vec<(i64, i64)> {
    let q = TotalsQuery {
        from_ms: 0,
        to_ms: NOW,
        group_by: TotalsGroupBy::Subject,
        limit: 500,
    };
    let mut rows: Vec<(i64, i64)> = queries::totals(db.conn(), &q, NOW)
        .unwrap()
        .rows
        .into_iter()
        .filter_map(|r| r.subject_id.map(|id| (id, r.total_ms)))
        .collect();
    rows.sort();
    rows
}

fn daily(db: &Db) -> Vec<(i64, i64)> {
    let d = media_queries::media_daily(
        db.conn(),
        &MediaDailyQuery {
            service: None,
            from_ms: D0 - DAY,
            to_ms: NOW,
            subject_id: None,
            media_types: vec![],
        },
        NOW,
    )
    .unwrap();
    let mut rows: Vec<(i64, i64)> = d.rows.iter().map(|r| (r.subject_id, r.total_ms)).collect();
    rows.sort();
    rows
}

fn library(db: &Db, q: MediaLibraryQuery) -> Vec<twologit_core::query::MediaLibraryRow> {
    media_queries::list_media(db.conn(), &q, NOW).unwrap().items
}

fn bad_request(r: twologit_storage::Result<HistoryResult>) -> bool {
    matches!(r, Err(Error::Invalid(_)))
}

#[test]
fn merging_counts_past_and_future_time_once_and_separating_restores_it() {
    let mut db = Db::new();
    let a = movie("the film");
    let b = movie("the film|2001");
    db.play(&a, D0, D0 + 60 * M);
    // Same playback seen under the other entry, overlapping by 30 minutes.
    db.play(&b, D0 + 30 * M, D0 + 90 * M);
    let (ia, ib) = (db.id("movie", "the film"), db.id("movie", "the film|2001"));
    let before_rows = db.snapshot();
    let before = daily(&db);
    assert_eq!(before, vec![(ia, 60 * M), (ib, 60 * M)]);

    let merged = db.merge(ib, ia).unwrap();
    let HistoryResult::Subject(target) = merged else {
        panic!("{merged:?}")
    };
    assert_eq!((target.id, target.merged_count), (ia, 1));
    assert_eq!(db.snapshot(), before_rows, "nothing recorded changes");
    assert_eq!(daily(&db), vec![(ia, 90 * M)], "overlap counts once");
    assert_eq!(subject_totals(&db), vec![(ia, 90 * M)]);

    // Future time of the merged entry counts under the target too.
    db.play(&b, D0 + 3 * H, D0 + 3 * H + 10 * M);
    assert_eq!(daily(&db), vec![(ia, 100 * M)]);

    // Lists: the member is left out, and listed under its target.
    let list = |merged_into| {
        queries::list_subjects(
            db.conn(),
            &SubjectQuery {
                kind: Some(SubjectKind::Movie),
                merged_into,
                ..SubjectQuery::default()
            },
        )
        .unwrap()
        .items
        .into_iter()
        .map(|s| (s.id, s.merged_into_subject_id))
        .collect::<Vec<_>>()
    };
    assert_eq!(list(None), vec![(ia, None)]);
    assert_eq!(list(Some(ia)), vec![(ib, Some(ia))]);
    assert_eq!(merges::members(db.conn(), ia).unwrap(), vec![ib]);

    // History spans of the member show under the target's name.
    let spans = queries::list_spans(db.conn(), &SpanQuery::default()).unwrap();
    assert!(spans.items.iter().all(|s| s.effective_subject_id == ia));
    let own = queries::list_spans(
        db.conn(),
        &SpanQuery {
            subject_id: Some(ib),
            ..SpanQuery::default()
        },
    )
    .unwrap();
    assert_eq!(
        own.items.len(),
        2,
        "a member's own spans can still be found"
    );

    let HistoryResult::Subject(back) = db.separate(ib).unwrap() else {
        panic!()
    };
    assert_eq!((back.id, back.merged_into_subject_id), (ib, None));
    assert_eq!(daily(&db), vec![(ia, 60 * M), (ib, 70 * M)]);
    assert!(matches!(db.separate(ib), Err(Error::Conflict(_))));
}

#[test]
fn no_chains_and_only_sensible_kinds() {
    let mut db = Db::new();
    for key in ["a", "b", "c"] {
        db.play(&movie(key), D0, D0 + M);
    }
    db.play(&video("clip"), D0, D0 + M);
    db.span(
        "windows.apps",
        ActivityKind::AppForeground,
        &app("x.exe"),
        D0,
        D0 + M,
    );
    db.play(&episode("s", "S", 1), D0, D0 + M);
    let (a, b, c) = (
        db.id("movie", "a"),
        db.id("movie", "b"),
        db.id("movie", "c"),
    );
    let clip = db.id("video", "clip");
    let x = db.id("application", "x.exe");
    let s = db.id("tv_show", "s");

    assert!(bad_request(db.merge(a, a)));
    assert!(bad_request(db.merge(a, x)), "movie with application");
    assert!(bad_request(db.merge(s, a)), "show with movie");
    assert!(matches!(db.merge(a, 999_999), Err(Error::NotFound(_))));

    db.merge(b, a).unwrap();
    assert!(bad_request(db.merge(c, b)), "a merged entry is no target");
    assert!(
        matches!(db.merge(b, c), Err(Error::Conflict(_))),
        "already merged"
    );
    // A target stays while it has entries: never a chain.
    assert!(bad_request(db.merge(a, c)));
    assert_eq!(daily(&db), vec![(a, M), (c, M), (clip, M), (s, M)]);
    db.merge(c, a).unwrap();
    // Movies and videos merge.
    db.merge(clip, a).unwrap();
    assert_eq!(merges::group(db.conn(), b).unwrap(), vec![a, b, c, clip]);
}

#[test]
fn provisional_games_are_not_merged() {
    let mut db = Db::new();
    let game = |key: &str| SubjectRef::new(SubjectKind::Game, key, key);
    db.span(
        "windows.apps",
        ActivityKind::GameSession,
        &game("exe:new.exe"),
        D0,
        D0 + M,
    );
    db.span(
        "windows.apps",
        ActivityKind::GameSession,
        &game("gl:1"),
        D0,
        D0 + M,
    );
    let (pending, real) = (db.id("game", "exe:new.exe"), db.id("game", "gl:1"));
    db.conn()
        .execute(
            "INSERT INTO game_candidates (exe_key, exe_name, signal, status, subject_id,
                 first_seen_utc_ms)
             VALUES ('new.exe', 'new.exe', 'fullscreen', 'pending', ?1, ?2)",
            rusqlite::params![pending, NOW],
        )
        .unwrap();
    assert!(bad_request(db.merge(pending, real)));
    assert!(bad_request(db.merge(real, pending)));
}

#[test]
fn games_merge_with_their_executables() {
    let mut db = Db::new();
    let game = |key: &str| SubjectRef::new(SubjectKind::Game, key, key);
    db.span(
        "windows.apps",
        ActivityKind::GameSession,
        &game("gl:1"),
        D0,
        D0 + 30 * M,
    );
    db.span(
        "windows.apps",
        ActivityKind::GameSession,
        &game("gl:2"),
        D0 + H,
        D0 + 2 * H,
    );
    db.span(
        "windows.apps",
        ActivityKind::AppForeground,
        &app("two.exe"),
        D0 + H,
        D0 + H + 20 * M,
    );
    let (one, two) = (db.id("game", "gl:1"), db.id("game", "gl:2"));
    db.conn()
        .execute(
            "INSERT INTO game_executables (exe_key, game_subject_id, origin, created_utc_ms)
             VALUES ('two.exe', ?1, 'manual', ?2)",
            rusqlite::params![two, NOW],
        )
        .unwrap();
    db.merge(two, one).unwrap();
    let games = game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
        .unwrap()
        .items;
    assert_eq!(games.len(), 1);
    let g = &games[0];
    assert_eq!(g.subject_id, one);
    assert_eq!(g.total_ms, 90 * M);
    assert_eq!(g.active_ms, 20 * M, "the member's executable counts");
    assert_eq!(g.executables, ["two.exe"]);
    db.separate(two).unwrap();
    let games = game_queries::list_games(db.conn(), &GameQuery::default(), NOW)
        .unwrap()
        .items;
    assert_eq!(games.len(), 2);
}

#[test]
fn episodes_of_a_merged_show_count_for_the_target_show() {
    let mut db = Db::new();
    db.play(&episode("show a", "Show A", 1), D0, D0 + 20 * M);
    db.play(&episode("show b", "Show B", 2), D0 + H, D0 + H + 20 * M);
    db.view(&episode("show b", "Show B", 3), D0 + 3 * H, "v1");
    let (a, b) = (db.id("tv_show", "show a"), db.id("tv_show", "show b"));
    db.merge(b, a).unwrap();
    assert_eq!(daily(&db), vec![(a, 40 * M)]);
    let rows = library(&db, MediaLibraryQuery::default());
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].subject_id,
            rows[0].total_ms,
            rows[0].item_count,
            rows[0].view_count
        ),
        (a, 40 * M, 3, 1)
    );
    let views = media_queries::media_views_daily(
        db.conn(),
        &MediaViewsDailyQuery {
            from_ms: D0 - DAY,
            to_ms: NOW,
            subject_id: Some(a),
            media_types: vec![],
        },
    )
    .unwrap();
    assert_eq!(views.rows.len(), 1);
    assert_eq!(views.rows[0].subject_id, a);
    // The spans name the target show.
    let spans = queries::list_spans(db.conn(), &SpanQuery::default()).unwrap();
    assert!(spans.items.iter().all(|s| s.show_subject_id == Some(a)));
    db.separate(b).unwrap();
    assert_eq!(daily(&db), vec![(a, 20 * M), (b, 20 * M)]);
}

#[test]
fn a_merge_never_shows_what_was_excluded() {
    let mut db = Db::new();
    db.play(&movie("shown"), D0, D0 + 10 * M);
    db.play(&movie("hidden"), D0 + H, D0 + H + 10 * M);
    db.view(&movie("hidden"), D0 + 2 * H, "v1");
    let (shown, hidden) = (db.id("movie", "shown"), db.id("movie", "hidden"));
    edits::set_subject_excluded(db.conn(), hidden, true, NOW).unwrap();
    let base = daily(&db);
    assert_eq!(base, vec![(shown, 10 * M)]);

    // An excluded entry merged into a shown one stays hidden.
    db.merge(hidden, shown).unwrap();
    assert_eq!(daily(&db), base);
    assert_eq!(library(&db, MediaLibraryQuery::default())[0].view_count, 0);
    db.separate(hidden).unwrap();

    // A shown entry merged into an excluded one is hidden while merged,
    // and shown again after separating.
    db.merge(shown, hidden).unwrap();
    assert_eq!(daily(&db), vec![]);
    assert!(library(&db, MediaLibraryQuery::default()).is_empty());
    db.separate(shown).unwrap();
    assert_eq!(daily(&db), base);

    // Excluding a target hides its members; including it shows them again.
    edits::set_subject_excluded(db.conn(), hidden, false, NOW).unwrap();
    db.merge(hidden, shown).unwrap();
    assert_eq!(daily(&db), vec![(shown, 20 * M)]);
    edits::set_subject_excluded(db.conn(), shown, true, NOW).unwrap();
    assert_eq!(daily(&db), vec![]);
    edits::set_subject_excluded(db.conn(), shown, false, NOW).unwrap();
    assert_eq!(daily(&db), vec![(shown, 20 * M)]);
}

#[test]
fn an_excluded_show_keeps_its_episodes_hidden_after_a_merge() {
    let mut db = Db::new();
    db.play(&episode("a", "A", 1), D0, D0 + 10 * M);
    db.play(&episode("b", "B", 1), D0 + H, D0 + H + 10 * M);
    let (a, b) = (db.id("tv_show", "a"), db.id("tv_show", "b"));
    let ep_b = db.id("tv_episode", "b|s01e01");
    let ep_a = db.id("tv_episode", "a|s01e01");
    edits::set_subject_excluded(db.conn(), b, true, NOW).unwrap();
    // Show B is excluded: merging it into A keeps its episodes hidden...
    db.merge(b, a).unwrap();
    assert_eq!(daily(&db), vec![(a, 10 * M)]);
    db.separate(b).unwrap();
    // ...and so does merging one of its episodes into an episode of A.
    db.merge(ep_b, ep_a).unwrap();
    assert_eq!(daily(&db), vec![(a, 10 * M)]);
    let spans = queries::list_spans(
        db.conn(),
        &SpanQuery {
            shown_only: true,
            ..SpanQuery::default()
        },
    )
    .unwrap();
    assert_eq!(spans.items.len(), 1);
}

#[test]
fn trackers_see_the_exclusion_of_a_merge_target() {
    let mut db = Db::new();
    db.span(
        "windows.apps",
        ActivityKind::AppForeground,
        &app("old.exe"),
        D0,
        D0 + M,
    );
    db.span(
        "windows.apps",
        ActivityKind::AppForeground,
        &app("new.exe"),
        D0,
        D0 + M,
    );
    let (old, new) = (
        db.id("application", "old.exe"),
        db.id("application", "new.exe"),
    );
    edits::set_subject_excluded(db.conn(), new, true, NOW).unwrap();
    db.merge(old, new).unwrap();
    let excluded = |db: &Db| {
        let mut keys: Vec<String> = queries::application_subjects(db.conn())
            .unwrap()
            .into_iter()
            .filter(|s| s.excluded)
            .map(|s| s.canonical_key)
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(excluded(&db), ["new.exe", "old.exe"]);
    let tracked =
        merges::tracked_exclusions(db.conn(), &merges::group(db.conn(), old).unwrap()).unwrap();
    assert!(tracked.iter().all(|t| t.excluded));
    db.separate(old).unwrap();
    assert_eq!(excluded(&db), ["new.exe"]);
}

#[test]
fn library_matches_media_daily_and_pages() {
    let mut db = Db::new();
    for i in 0..5u32 {
        db.play(
            &episode("show", "Show", i + 1),
            D0 + i64::from(i) * H,
            D0 + i64::from(i) * H + 20 * M,
        );
    }
    db.play(&movie("film"), D0 + 10 * H, D0 + 12 * H);
    db.play(&movie("film"), D0 + 11 * H, D0 + 13 * H);
    db.view(&video("clip"), D0 + 20 * H, "v1");
    db.view(&video("clip"), D0 + 21 * H, "v2");
    let groups = library(&db, MediaLibraryQuery::default());
    let mut lib: Vec<(i64, i64)> = groups
        .iter()
        .filter(|r| r.total_ms > 0)
        .map(|r| (r.subject_id, r.total_ms))
        .collect();
    lib.sort();
    assert_eq!(lib, daily(&db), "same time as media_daily");
    let names: Vec<&str> = groups.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["film", "Show", "clip"], "by time, then views");
    let film = &groups[0];
    assert_eq!(
        (film.play_count, film.session_count, film.total_ms),
        (1, 1, 3 * H),
        "overlapping: one play"
    );
    assert_eq!(groups[2].view_count, 2);
    assert_eq!(groups[2].services, ["youtube"]);

    let q = |sort, offset, limit| MediaLibraryQuery {
        sort,
        offset,
        limit,
        ..MediaLibraryQuery::default()
    };
    let page = media_queries::list_media(db.conn(), &q(MediaSort::Name, 1, 1), NOW).unwrap();
    assert_eq!((page.total, page.items[0].name.as_str()), (3, "film"));
    let last = library(&db, q(MediaSort::LastPlayed, 0, 10));
    assert_eq!(last[0].name, "clip");
    let plays = library(&db, q(MediaSort::Plays, 0, 10));
    assert_eq!(plays[0].name, "Show");
    assert!(media_queries::list_media(db.conn(), &q(MediaSort::Time, 0, 0), NOW).is_err());
    assert!(media_queries::list_media(db.conn(), &q(MediaSort::Time, 0, 501), NOW).is_err());

    // Items of one group, with the group's name; search and type filters.
    let show = db.id("tv_show", "show");
    let items = library(
        &db,
        MediaLibraryQuery {
            group_subject_id: Some(show),
            sort: MediaSort::Name,
            ..MediaLibraryQuery::default()
        },
    );
    assert_eq!(items.len(), 5);
    assert!(
        items
            .iter()
            .all(|r| r.group_name.as_deref() == Some("Show"))
    );
    let found = library(
        &db,
        MediaLibraryQuery {
            level: MediaLevel::Item,
            search: Some("show".into()),
            ..MediaLibraryQuery::default()
        },
    );
    assert_eq!(found.len(), 5, "found by the group's name");
    let movies = library(
        &db,
        MediaLibraryQuery {
            media_types: vec![MediaType::Movie],
            ..MediaLibraryQuery::default()
        },
    );
    assert_eq!(movies.len(), 1);
    let long = "x".repeat(101);
    assert!(
        media_queries::list_media(
            db.conn(),
            &MediaLibraryQuery {
                search: Some(long),
                ..MediaLibraryQuery::default()
            },
            NOW
        )
        .is_err()
    );
}

#[test]
fn a_version_8_database_upgrades_to_9_with_the_same_totals() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("2logit.db");
    // Every column the version-8 view had, per span.
    let view = "SELECT id, kind, source_id, subject_id, original_subject_id, start_utc_ms,
                       end_utc_ms, status, corrected, span_excluded, subject_excluded, excluded
                FROM activity_effective ORDER BY id";
    let read = |conn: &Connection| -> Vec<String> {
        let mut stmt = conn.prepare(view).unwrap();
        stmt.query_map([], |r| {
            let mut line = String::new();
            for i in 0..12 {
                let v: rusqlite::types::Value = r.get(i)?;
                line.push_str(&format!("{v:?}|"));
            }
            Ok(line)
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    };
    let before = {
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(
            migrations::migrate_with(&mut conn, &migrations::MIGRATIONS[..8]).unwrap(),
            8
        );
        // Written with plain SQL: the version-8 schema, no code of this build.
        conn.execute_batch(&format!(
            "INSERT INTO devices (id, name, kind, is_local, first_seen_utc_ms)
                 VALUES ('00000000-0000-4000-8000-000000000001', 'PC', 'pc', 1, 0);
             INSERT INTO sources (id, kind, display_name) VALUES
                 ('windows.media', 'local_observer', 'Media'),
                 ('trakt.history', 'external_import', 'Trakt');
             INSERT INTO subjects (id, uuid, kind, canonical_key, detected_name,
                     parent_subject_id, excluded, created_utc_ms, updated_utc_ms) VALUES
                 (1, '00000000-0000-4000-8000-000000000011', 'tv_show', 'show', 'Show', NULL, 0, 0, 0),
                 (2, '00000000-0000-4000-8000-000000000012', 'tv_episode', 'show|s01e01', 'Show S01E01', 1, 0, 0, 0),
                 (3, '00000000-0000-4000-8000-000000000013', 'movie', 'film', 'Film', NULL, 0, 0, 0),
                 (4, '00000000-0000-4000-8000-000000000014', 'movie', 'hidden', 'Hidden', NULL, 1, 0, 0),
                 (5, '00000000-0000-4000-8000-000000000015', 'tv_show', 'gone', 'Gone', NULL, 1, 0, 0),
                 (6, '00000000-0000-4000-8000-000000000016', 'tv_episode', 'gone|s01e01', 'Gone S01E01', 5, 0, 0, 0);
             INSERT INTO activity_spans (id, uuid, subject_id, kind, device_id, source_id,
                     start_utc_ms, end_utc_ms, last_seen_utc_ms, start_tz_offset_min,
                     end_tz_offset_min, tracking_method, confidence, status, end_reason,
                     created_utc_ms, updated_utc_ms)
             SELECT n.id, printf('00000000-0000-4000-8000-%012x', 100 + n.id), n.subject,
                    'media_playback', '00000000-0000-4000-8000-000000000001', n.source,
                    {D0} + n.start, {D0} + n.end, {D0} + n.end, 0, 0, n.method, 'exact',
                    'closed', 'paused', 0, 0
             FROM (SELECT 1 AS id, 2 AS subject, 'windows.media' AS source, 0 AS start,
                          {} AS end, 'observed' AS method
                   UNION ALL SELECT 2, 3, 'windows.media', {}, {}, 'observed'
                   UNION ALL SELECT 3, 3, 'trakt.history', {}, {}, 'imported_exact'
                   UNION ALL SELECT 4, 4, 'windows.media', {}, {}, 'observed'
                   UNION ALL SELECT 5, 6, 'windows.media', {}, {}, 'observed'
                   UNION ALL SELECT 6, 2, 'windows.media', {}, {}, 'observed') AS n;
             INSERT INTO span_corrections (span_id, corrected_end_utc_ms, corrected_subject_id,
                     updated_utc_ms)
                 VALUES (6, {}, 3, 0);",
            20 * M,
            H,
            2 * H,
            H + M,
            2 * H - M,
            3 * H,
            4 * H,
            5 * H,
            6 * H,
            7 * H,
            8 * H,
            D0 + 7 * H + 30 * M,
        ))
        .unwrap();
        read(&conn)
    };
    assert_eq!(before.len(), 6);
    let upgraded = Database::open(&path).unwrap();
    assert_eq!(upgraded.schema_version(), migrations::latest_version());
    assert_eq!(
        read(upgraded.connection()),
        before,
        "same view rows after the upgrade"
    );
    let db = Db::with(dir, upgraded);
    // Episode 20 min; the film 1 h (Trakt's copy of it is a duplicate) plus
    // the corrected span (30 min); the excluded film and the episode of the
    // excluded show are left out (raw totals only leave out the own flag).
    assert_eq!(daily(&db), vec![(1, 20 * M), (3, 90 * M)]);
    assert_eq!(subject_totals(&db), vec![(2, 20 * M), (3, 90 * M), (6, H)]);
}

#[test]
fn covers_follow_the_exclusion_of_a_merge_target() {
    let mut db = Db::new();
    let track = |k: &str| SubjectRef::new(SubjectKind::MusicTrack, format!("band|{k}"), k);
    db.play(&track("a"), D0, D0 + M);
    db.play(&track("b"), D0, D0 + M);
    let (a, b) = (
        db.id("music_track", "band|a"),
        db.id("music_track", "band|b"),
    );
    edits::set_subject_excluded(db.conn(), b, true, NOW).unwrap();
    assert!(song_covers::eligible_subject(db.conn(), a, None).unwrap());
    db.merge(a, b).unwrap();
    assert!(!song_covers::eligible_subject(db.conn(), a, None).unwrap());
    db.separate(a).unwrap();
    assert!(song_covers::eligible_subject(db.conn(), a, None).unwrap());
}

#[test]
fn an_entry_hidden_by_its_target_stays_hidden() {
    let mut db = Db::new();
    for (key, at) in [("x.exe", 0), ("y.exe", 2), ("t.exe", 4)] {
        let start = D0 + at * H;
        db.span(
            "windows.apps",
            ActivityKind::AppForeground,
            &app(key),
            start,
            start + H,
        );
    }
    let id = |db: &Db, key: &str| db.id("application", key);
    let (x, y, t) = (id(&db, "x.exe"), id(&db, "y.exe"), id(&db, "t.exe"));
    db.merge(y, x).unwrap();
    for app in [x, t] {
        edits::set_subject_excluded(db.conn(), app, true, NOW).unwrap();
    }
    assert!(bad_request(db.merge(x, t)));
    edits::set_subject_excluded(db.conn(), t, false, NOW).unwrap();
    assert!(bad_request(db.merge(x, t)));
    let apps = queries::application_subjects(db.conn()).unwrap();
    let y_app = apps.iter().find(|a| a.canonical_key == "y.exe").unwrap();
    assert!(y_app.excluded);
}

#[test]
fn covers_follow_the_artist_of_a_merge_target() {
    let mut db = Db::new();
    let track = |artist: &str| {
        SubjectRef::new(SubjectKind::MusicTrack, format!("{artist}|song"), "Song")
            .with_parent(SubjectRef::new(SubjectKind::Artist, artist, artist))
    };
    db.play(&track("one"), D0, D0 + M);
    db.play(&track("two"), D0, D0 + M);
    let (a, b) = (
        db.id("music_track", "one|song"),
        db.id("music_track", "two|song"),
    );
    let two = db.id("artist", "two");
    let store = |db: &Db| {
        db.conn()
            .execute(
                "INSERT INTO song_covers (subject_id, mime, data, digest, app_key, captured_utc_ms)
                 VALUES (?1, 'image/png', zeroblob(16), zeroblob(32), 'player.exe', 1)",
                [a],
            )
            .unwrap();
    };
    let stored = |db: &Db| {
        db.conn()
            .query_row("SELECT count(*) FROM song_covers", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
    };
    // Excluded after the merge.
    store(&db);
    db.merge(a, b).unwrap();
    assert_eq!(stored(&db), 1);
    edits::set_subject_excluded(db.conn(), two, true, NOW).unwrap();
    assert!(!song_covers::eligible_subject(db.conn(), a, None).unwrap());
    assert_eq!(stored(&db), 0);
    // Merged after the exclusion.
    db.separate(a).unwrap();
    assert!(song_covers::eligible_subject(db.conn(), a, None).unwrap());
    store(&db);
    db.merge(a, b).unwrap();
    assert_eq!(stored(&db), 0);
}
