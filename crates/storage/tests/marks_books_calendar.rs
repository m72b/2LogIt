//! Statuses and ratings, books and the Stremio calendar (migration 0011,
//! ADR 0012).

use rusqlite::Connection;
use twologit_core::query::{
    BookInput, BookQuery, BookSort, GameQuery, HistoryEdit, MarkStatus, MediaLibraryQuery,
    MediaSort, NextEpisodesQuery,
};
use twologit_core::{
    ActivityKind, EndReason, ImportedSpan, SourceId, SourceKind, SpanKey, SpanStart, SubjectKind,
    SubjectRef,
};
use twologit_storage::calendar::{self, EpisodeRow};
use twologit_storage::{
    Database, Error, books, edits, game_queries, history, marks, media_queries, migrations, spans,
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
            ("gamelobby", SourceKind::ExternalImport),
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

    fn conn_mut(&mut self) -> &mut Connection {
        self.db.connection_mut()
    }

    fn play(&mut self, subject: &SubjectRef, start: i64, end: i64) -> i64 {
        self.next += 1;
        let s = SpanStart::observed(
            SpanKey::new(SourceId::new("windows.media").unwrap(), self.next),
            subject.clone(),
            ActivityKind::MediaPlayback,
            start,
            0,
        );
        let conn = self.db.connection();
        let subject_id = spans::resolve_subject(conn, subject, NOW).unwrap();
        let device = self.db.device_id().to_owned();
        let id = spans::insert_open_span(conn, &s, subject_id, &device, None, NOW).unwrap();
        spans::close_span(conn, id, end, 0, EndReason::Paused, NOW).unwrap();
        subject_id
    }

    fn game(&mut self, key: &str, start: i64, end: i64) -> i64 {
        self.next += 1;
        let subject = SubjectRef::new(SubjectKind::Game, key, key).with_category_hint("games");
        let conn = self.db.connection();
        let subject_id = spans::resolve_subject(conn, &subject, NOW).unwrap();
        let span = ImportedSpan {
            source: SourceId::new("gamelobby").unwrap(),
            external_id: format!("{}", self.next),
            subject,
            kind: ActivityKind::GameSession,
            start_ms: start,
            end_ms: end,
            start_tz_offset_min: 0,
            end_tz_offset_min: 0,
            tracking: twologit_core::TrackingMethod::ImportedExact,
            confidence: twologit_core::Confidence::Exact,
            device: twologit_core::DeviceHint::Local,
            metadata: None,
        };
        let device = self.db.device_id().to_owned();
        assert!(spans::insert_imported_span(conn, &span, subject_id, &device, NOW).unwrap());
        subject_id
    }

    fn mark(
        &mut self,
        id: i64,
        status: Option<MarkStatus>,
        rating: Option<u8>,
    ) -> twologit_storage::Result<twologit_core::query::Mark> {
        marks::set_mark(self.conn_mut(), id, status, rating, NOW)
    }

    fn mark_at(&mut self, id: i64, status: Option<MarkStatus>, rating: Option<u8>, at: i64) {
        marks::set_mark(self.conn_mut(), id, status, rating, at).unwrap();
    }

    fn effective(&self, id: i64) -> (Option<MarkStatus>, Option<u8>) {
        let v = marks::effective_mark(self.conn(), id).unwrap();
        (v.status, v.rating)
    }

    fn rows(&self) -> i64 {
        self.conn()
            .query_row("SELECT count(*) FROM subject_marks", [], |r| r.get(0))
            .unwrap()
    }

    fn merge(&mut self, id: i64, into: i64) {
        history::apply(
            self.conn_mut(),
            &HistoryEdit::Merge {
                subject_id: id,
                into_subject_id: into,
            },
            NOW,
            |_| 0,
        )
        .unwrap();
    }

    fn separate(&mut self, id: i64) {
        history::apply(
            self.conn_mut(),
            &HistoryEdit::Separate { subject_id: id },
            NOW,
            |_| 0,
        )
        .unwrap();
    }
}

fn movie(key: &str) -> SubjectRef {
    SubjectRef::new(SubjectKind::Movie, key, key)
}

fn episode(show_key: &str, show_name: &str) -> SubjectRef {
    SubjectRef::new(
        SubjectKind::TvEpisode,
        format!("{show_key}|s01e01"),
        format!("{show_name} S01E01"),
    )
    .with_parent(SubjectRef::new(SubjectKind::TvShow, show_key, show_name))
}

fn invalid<T: std::fmt::Debug>(r: twologit_storage::Result<T>) -> bool {
    matches!(r, Err(Error::Invalid(_)))
}

fn not_found<T: std::fmt::Debug>(r: twologit_storage::Result<T>) -> bool {
    matches!(r, Err(Error::NotFound(_)))
}

// ---------------------------------------------------------------- marks

#[test]
fn marks_are_checked_and_cleared() {
    let mut db = Db::new();
    let film = db.play(&movie("film"), D0, D0 + H);
    db.play(&episode("show", "Show"), D0 + H, D0 + 2 * H);
    let ep = spans::resolve_subject(db.conn(), &episode("show", "Show"), NOW).unwrap();
    let show = spans::resolve_subject(
        db.conn(),
        &SubjectRef::new(SubjectKind::TvShow, "show", "Show"),
        NOW,
    )
    .unwrap();
    assert!(not_found(db.mark(9_999, Some(MarkStatus::Planned), None)));
    assert!(
        invalid(db.mark(ep, Some(MarkStatus::Planned), None)),
        "episodes have no marks"
    );
    assert!(invalid(db.mark(film, None, Some(0))));
    assert!(invalid(db.mark(film, None, Some(11))));
    assert_eq!(db.rows(), 0, "nothing stored by a refused change");

    let m = db.mark(film, Some(MarkStatus::Finished), Some(9)).unwrap();
    assert_eq!(
        (m.subject_id, m.status, m.rating, m.updated_utc_ms),
        (film, Some(MarkStatus::Finished), Some(9), NOW)
    );
    db.mark(show, Some(MarkStatus::InProgress), None).unwrap();
    assert_eq!(db.effective(film), (Some(MarkStatus::Finished), Some(9)));
    assert_eq!(db.rows(), 2);
    // Clearing without merged members deletes the row.
    let m = db.mark(film, None, None).unwrap();
    assert_eq!((m.status, m.rating), (None, None));
    assert_eq!(db.rows(), 1);
    assert_eq!(db.effective(film), (None, None));
}

#[test]
fn marks_follow_merges_and_separating_restores_them() {
    let mut db = Db::new();
    let a = db.play(&movie("a"), D0, D0 + H);
    let b = db.play(&movie("b"), D0 + H, D0 + 2 * H);
    let c = db.play(&movie("c"), D0 + 2 * H, D0 + 3 * H);
    db.mark_at(b, Some(MarkStatus::Dropped), Some(3), NOW - 2 * M);
    db.mark_at(c, Some(MarkStatus::Planned), None, NOW - M);
    db.merge(b, a);
    db.merge(c, a);
    // The target has no row: the newest member's mark counts.
    assert_eq!(db.effective(a), (Some(MarkStatus::Planned), None));
    let all = marks::effective_marks(db.conn()).unwrap();
    assert_eq!(all.len(), 1, "keyed by the target only");
    assert_eq!(all[&a].status, Some(MarkStatus::Planned));

    // A change through a member is written to the target.
    let m = db.mark(b, Some(MarkStatus::Finished), Some(8)).unwrap();
    assert_eq!(m.subject_id, a);
    assert_eq!(db.effective(a), (Some(MarkStatus::Finished), Some(8)));
    // Clearing the target stores an empty row (a member has a mark), and the
    // target's own row wins even when it is empty.
    db.mark(a, None, None).unwrap();
    assert_eq!(db.effective(a), (None, None));
    assert_eq!(db.rows(), 3, "empty own row kept");
    assert!(marks::effective_marks(db.conn()).unwrap().is_empty());

    // Separating gives every entry its own mark back.
    db.separate(b);
    db.separate(c);
    assert_eq!(db.effective(b), (Some(MarkStatus::Dropped), Some(3)));
    assert_eq!(db.effective(c), (Some(MarkStatus::Planned), None));
    assert_eq!(db.effective(a), (None, None));
    // Now no member is marked: clearing deletes the row.
    db.mark(a, None, None).unwrap();
    assert_eq!(db.rows(), 2);
}

#[test]
fn library_and_games_filter_by_status_with_totals_and_paging() {
    let mut db = Db::new();
    let mut ids = Vec::new();
    for (i, key) in ["a", "b", "c", "d"].into_iter().enumerate() {
        let start = D0 + i as i64 * H;
        ids.push(db.play(&movie(key), start, start + 10 * M));
    }
    db.play(&episode("show", "Show"), D0 + 5 * H, D0 + 6 * H);
    let show = spans::resolve_subject(
        db.conn(),
        &SubjectRef::new(SubjectKind::TvShow, "show", "Show"),
        NOW,
    )
    .unwrap();
    db.mark(ids[0], Some(MarkStatus::Finished), Some(10))
        .unwrap();
    db.mark(ids[2], Some(MarkStatus::Finished), None).unwrap();
    db.mark(ids[3], Some(MarkStatus::Planned), Some(4)).unwrap();
    db.mark(show, Some(MarkStatus::Finished), Some(7)).unwrap();
    let q = |status, offset, limit| MediaLibraryQuery {
        status,
        sort: MediaSort::Name,
        offset,
        limit,
        ..MediaLibraryQuery::default()
    };
    let all = media_queries::list_media(db.conn(), &q(None, 0, 100), NOW).unwrap();
    assert_eq!(all.total, 5);
    let a = all.items.iter().find(|r| r.subject_id == ids[0]).unwrap();
    assert_eq!((a.status, a.rating), (Some(MarkStatus::Finished), Some(10)));
    let b = all.items.iter().find(|r| r.subject_id == ids[1]).unwrap();
    assert_eq!((b.status, b.rating), (None, None));

    let finished =
        media_queries::list_media(db.conn(), &q(Some(MarkStatus::Finished), 0, 100), NOW).unwrap();
    let names: Vec<&str> = finished.items.iter().map(|r| r.name.as_str()).collect();
    assert_eq!((finished.total, names), (3, vec!["a", "c", "Show"]));
    let page =
        media_queries::list_media(db.conn(), &q(Some(MarkStatus::Finished), 1, 1), NOW).unwrap();
    assert_eq!(page.total, 3);
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].name, "c");
    let none =
        media_queries::list_media(db.conn(), &q(Some(MarkStatus::OnHold), 0, 100), NOW).unwrap();
    assert_eq!((none.total, none.items.len()), (0, 0));

    // Games.
    let g1 = db.game("gl:1", D0, D0 + H);
    let g2 = db.game("gl:2", D0 + 2 * H, D0 + 3 * H);
    db.mark(g2, Some(MarkStatus::OnHold), Some(6)).unwrap();
    let games = |status| {
        game_queries::list_games(
            db.conn(),
            &GameQuery {
                status,
                ..GameQuery::default()
            },
            NOW,
        )
        .unwrap()
    };
    let every = games(None);
    assert_eq!(every.total, 2);
    let held = games(Some(MarkStatus::OnHold));
    assert_eq!(held.total, 1);
    assert_eq!(held.items[0].subject_id, g2);
    assert_eq!(
        (held.items[0].status, held.items[0].rating),
        (Some(MarkStatus::OnHold), Some(6))
    );
    assert_eq!(held.items[0].total_ms, H);
    let plain = every.items.iter().find(|g| g.subject_id == g1).unwrap();
    assert_eq!((plain.status, plain.rating), (None, None));
    assert_eq!(games(Some(MarkStatus::Planned)).total, 0);
}

#[test]
fn hiding_or_cleaning_up_keeps_marks() {
    let mut db = Db::new();
    let film = db.play(&movie("film"), D0, D0 + 2_000);
    db.mark(film, Some(MarkStatus::Planned), None).unwrap();
    edits::set_subject_excluded(db.conn(), film, true, NOW).unwrap();
    let path = db._dir.path().join("2logit.db");
    // Cleanup deletes entries (spans), never subjects; the mark stays.
    twologit_storage::cleanup::run(db.conn_mut(), &path, &[], NOW, 100).unwrap();
    assert_eq!(db.effective(film), (Some(MarkStatus::Planned), None));
}

// ---------------------------------------------------------------- books

fn book(title: &str, author: &str) -> BookInput {
    BookInput {
        title: title.into(),
        author: author.into(),
        ..BookInput::default()
    }
}

#[test]
fn books_are_validated_listed_and_deleted() {
    let mut db = Db::new();
    let conn = db.conn_mut();
    let dune = books::save_book(
        conn,
        None,
        &BookInput {
            status: Some(MarkStatus::InProgress),
            rating: Some(9),
            pages: Some(600),
            page: Some(100),
            started_date: Some("2026-01-02".into()),
            finished_date: Some(" ".into()),
            open_library_key: Some("/works/OL893415W".into()),
            cover_id: Some(1),
            ..book(" Dune ", "Frank Herbert")
        },
        NOW,
    )
    .unwrap();
    assert_eq!(
        (dune.title.as_str(), dune.finished_date.as_deref()),
        ("Dune", None)
    );
    assert_eq!((dune.created_utc_ms, dune.updated_utc_ms), (NOW, NOW));
    let emma = books::save_book(conn, None, &book("emma", "Austen"), NOW + 1).unwrap();
    let it = books::save_book(
        conn,
        None,
        &BookInput {
            rating: Some(4),
            ..book("It", "")
        },
        NOW + 2,
    )
    .unwrap();

    for bad in [
        book("", "x"),
        book(&"x".repeat(201), ""),
        book("x", &"y".repeat(201)),
        book("a\u{7}b", ""),
        BookInput {
            rating: Some(11),
            ..book("x", "")
        },
        BookInput {
            pages: Some(10),
            page: Some(11),
            ..book("x", "")
        },
        BookInput {
            pages: Some(100_001),
            ..book("x", "")
        },
        BookInput {
            started_date: Some("2026-02-30".into()),
            ..book("x", "")
        },
        BookInput {
            started_date: Some("2026-02-02".into()),
            finished_date: Some("2026-02-01".into()),
            ..book("x", "")
        },
        BookInput {
            open_library_key: Some("/books/OL1M".into()),
            ..book("x", "")
        },
        BookInput {
            cover_id: Some(0),
            ..book("x", "")
        },
    ] {
        assert!(invalid(books::save_book(conn, None, &bad, NOW)), "{bad:?}");
        assert!(
            invalid(books::save_book(conn, Some(dune.id), &bad, NOW)),
            "{bad:?}"
        );
    }
    assert!(not_found(books::save_book(
        conn,
        Some(9_999),
        &book("x", ""),
        NOW
    )));

    // An update keeps the creation time.
    let edited = books::save_book(
        conn,
        Some(emma.id),
        &BookInput {
            status: Some(MarkStatus::Finished),
            ..book("Emma", "Jane Austen")
        },
        NOW + 10,
    )
    .unwrap();
    assert_eq!(
        (edited.created_utc_ms, edited.updated_utc_ms),
        (NOW + 1, NOW + 10)
    );
    assert_eq!(
        books::get_book(conn, emma.id).unwrap(),
        Some(edited.clone())
    );

    let titles = |q: BookQuery| -> (u64, Vec<String>) {
        let p = books::list_books(conn, &q).unwrap();
        (p.total, p.items.into_iter().map(|b| b.title).collect())
    };
    let sorted = |sort| BookQuery {
        sort,
        ..BookQuery::default()
    };
    assert_eq!(titles(sorted(BookSort::Updated)).1, ["Emma", "It", "Dune"]);
    assert_eq!(titles(sorted(BookSort::Title)).1, ["Dune", "Emma", "It"]);
    assert_eq!(titles(sorted(BookSort::Author)).1, ["It", "Dune", "Emma"]);
    assert_eq!(titles(sorted(BookSort::Rating)).1, ["Dune", "It", "Emma"]);
    assert_eq!(
        titles(BookQuery {
            search: Some("AUST".into()),
            ..BookQuery::default()
        }),
        (1, vec!["Emma".to_owned()])
    );
    assert_eq!(
        titles(BookQuery {
            search: Some("%".into()),
            ..BookQuery::default()
        }),
        (0, vec![])
    );
    assert_eq!(
        titles(BookQuery {
            status: Some(MarkStatus::Finished),
            ..BookQuery::default()
        }),
        (1, vec!["Emma".to_owned()])
    );
    assert_eq!(
        titles(BookQuery {
            sort: BookSort::Title,
            offset: 1,
            limit: 1,
            ..BookQuery::default()
        }),
        (3, vec!["Emma".to_owned()])
    );
    for bad in [
        BookQuery {
            limit: 0,
            ..BookQuery::default()
        },
        BookQuery {
            search: Some("x".repeat(101)),
            ..BookQuery::default()
        },
    ] {
        assert!(invalid(books::list_books(conn, &bad)));
    }

    books::delete_book(conn, it.id).unwrap();
    assert_eq!(books::get_book(conn, it.id).unwrap(), None);
    assert!(not_found(books::delete_book(conn, it.id)));
}

#[test]
fn at_most_20000_books() {
    let mut db = Db::new();
    let conn = db.conn_mut();
    conn.execute_batch(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 19999)
         INSERT INTO books (uuid, title, author, created_utc_ms, updated_utc_ms)
         SELECT printf('00000000-0000-4000-8000-%012d', i), 'b' || i, '', 0, 0 FROM n;",
    )
    .unwrap();
    let last = books::save_book(conn, None, &book("last", ""), NOW).unwrap();
    assert!(invalid(books::save_book(
        conn,
        None,
        &book("one more", ""),
        NOW
    )));
    // Editing still works at the limit.
    books::save_book(conn, Some(last.id), &book("edited", ""), NOW).unwrap();
}

// ---------------------------------------------------------------- calendar

fn ids(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

fn ep(season: u32, episode: u32, at: i64) -> EpisodeRow {
    EpisodeRow {
        season,
        episode,
        title: Some(format!("E{episode}")),
        released_utc_ms: at,
    }
}

#[test]
fn calendar_replace_adds_and_clears() {
    let mut db = Db::new();
    let conn = db.conn_mut();
    assert_eq!(
        calendar::next_due(conn, DAY).unwrap(),
        None,
        "no shows: no timer"
    );
    assert!(calendar::replace_shows(conn, &ids(&["tt1", "tt2"]), NOW).unwrap());
    assert!(
        !calendar::replace_shows(conn, &ids(&["tt2", "tt1"]), NOW).unwrap(),
        "same set"
    );
    assert_eq!(calendar::received(conn).unwrap(), Some(NOW));
    assert_eq!(
        calendar::next_due(conn, DAY).unwrap(),
        Some(0),
        "never fetched"
    );
    assert_eq!(
        calendar::shows_due(conn, NOW - DAY).unwrap(),
        ids(&["tt1", "tt2"])
    );
    calendar::store_episodes(
        conn,
        "tt1",
        Some("One"),
        &[ep(1, 1, NOW + DAY), ep(1, 2, NOW + 8 * DAY)],
        NOW,
    )
    .unwrap();
    calendar::store_episodes(conn, "tt2", None, &[ep(2, 1, NOW + 2 * DAY)], NOW + 5).unwrap();
    assert_eq!(calendar::next_due(conn, DAY).unwrap(), Some(NOW + DAY));
    assert!(calendar::shows_due(conn, NOW - DAY).unwrap().is_empty());

    // last-videos only adds.
    assert!(calendar::add_shows(conn, &ids(&["tt3"]), NOW + 1).unwrap());
    assert!(!calendar::add_shows(conn, &ids(&["tt1"]), NOW + 2).unwrap());
    assert_eq!(
        calendar::show_ids(conn).unwrap(),
        ids(&["tt1", "tt2", "tt3"])
    );
    assert_eq!(calendar::received(conn).unwrap(), Some(NOW + 2));
    // calendar-videos replaces; the episodes of a dropped show go too.
    assert!(calendar::replace_shows(conn, &ids(&["tt1", "tt3"]), NOW + 3).unwrap());
    let q = NextEpisodesQuery {
        from_ms: NOW,
        to_ms: NOW + 30 * DAY,
        first_per_show: false,
        limit: 100,
    };
    let next = calendar::list_next_episodes(conn, &q, |_| None).unwrap();
    let got: Vec<(&str, &str, u32)> = next
        .items
        .iter()
        .map(|e| (e.imdb_id.as_str(), e.show_name.as_str(), e.episode))
        .collect();
    assert_eq!(got, [("tt1", "One", 1), ("tt1", "One", 2)]);
    assert_eq!(next.show_count, 2);
    assert_eq!(next.received_utc_ms, Some(NOW + 3));
    assert_eq!(next.fetched_utc_ms, Some(NOW));
    // Dates for a show that is no longer kept are ignored.
    calendar::store_episodes(conn, "tt2", None, &[ep(1, 1, NOW + DAY)], NOW).unwrap();
    assert_eq!(calendar::show_count(conn).unwrap(), 2);
    let episodes: i64 = conn
        .query_row("SELECT count(*) FROM calendar_episodes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(episodes, 2);
    // A refetch replaces the show's episodes.
    calendar::store_episodes(conn, "tt1", Some("One"), &[ep(1, 3, NOW + DAY)], NOW + 9).unwrap();
    let next = calendar::list_next_episodes(conn, &q, |_| None).unwrap();
    assert_eq!(next.items.len(), 1);
    assert_eq!(next.items[0].episode, 3);
    assert_eq!(next.items[0].title.as_deref(), Some("E3"));

    // Off: everything goes.
    calendar::clear(conn).unwrap();
    assert_eq!(calendar::show_count(conn).unwrap(), 0);
    assert_eq!(calendar::received(conn).unwrap(), None);
    let left: i64 = conn
        .query_row("SELECT count(*) FROM calendar_episodes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(left, 0);
}

#[test]
fn calendar_is_bounded_and_ranges_are_checked() {
    let mut db = Db::new();
    let conn = db.conn_mut();
    let many: Vec<String> = (0..400).map(|i| format!("tt{i}")).collect();
    for chunk in many.chunks(100) {
        calendar::add_shows(conn, chunk, NOW).unwrap();
    }
    assert_eq!(
        calendar::show_count(conn).unwrap(),
        300,
        "at most 300 shows"
    );
    let ok = NextEpisodesQuery {
        from_ms: NOW,
        to_ms: NOW + 400 * DAY,
        first_per_show: false,
        limit: 500,
    };
    calendar::list_next_episodes(conn, &ok, |_| None).unwrap();
    for bad in [
        NextEpisodesQuery {
            to_ms: NOW + 400 * DAY + 1,
            ..ok
        },
        NextEpisodesQuery { to_ms: NOW, ..ok },
        NextEpisodesQuery { limit: 0, ..ok },
        NextEpisodesQuery { limit: 501, ..ok },
    ] {
        assert!(
            invalid(calendar::list_next_episodes(conn, &bad, |_| None)),
            "{bad:?}"
        );
    }
}

#[test]
fn next_episodes_name_their_show_and_leave_out_hidden_ones() {
    let mut db = Db::new();
    // Recorded shows: one under its IMDb key, one under its name key.
    db.play(&episode("imdb:tt1", "tt1"), D0, D0 + H);
    db.play(&episode("named show", "Named Show"), D0, D0 + H);
    db.play(&episode("hidden show", "Hidden Show"), D0, D0 + H);
    let show = |db: &Db, key: &str| {
        db.conn()
            .query_row(
                "SELECT id FROM subjects WHERE kind = 'tv_show' AND canonical_key = ?1",
                [key],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    let (by_id, by_name, hidden) = (
        show(&db, "imdb:tt1"),
        show(&db, "named show"),
        show(&db, "hidden show"),
    );
    edits::set_subject_excluded(db.conn(), hidden, true, NOW).unwrap();
    // The named show is merged into another entry: it counts under that one.
    db.play(&episode("target", "Target"), D0 + 2 * H, D0 + 3 * H);
    let target = show(&db, "target");
    db.merge(by_name, target);

    let conn = db.conn_mut();
    calendar::replace_shows(conn, &ids(&["tt1", "tt2", "tt3", "tt4"]), NOW).unwrap();
    calendar::store_episodes(
        conn,
        "tt1",
        Some("Whatever"),
        &[ep(1, 1, NOW + 4 * DAY)],
        NOW,
    )
    .unwrap();
    calendar::store_episodes(
        conn,
        "tt2",
        Some("Named Show"),
        &[ep(1, 1, NOW + 3 * DAY)],
        NOW,
    )
    .unwrap();
    calendar::store_episodes(
        conn,
        "tt3",
        Some("Hidden Show"),
        &[ep(1, 1, NOW + 2 * DAY)],
        NOW,
    )
    .unwrap();
    calendar::store_episodes(
        conn,
        "tt4",
        Some("Unknown"),
        &[ep(1, 1, NOW + DAY), ep(1, 2, NOW + 2 * DAY)],
        NOW,
    )
    .unwrap();
    let key = |name: &str| Some(name.to_lowercase());
    let next = calendar::list_next_episodes(
        conn,
        &NextEpisodesQuery {
            from_ms: NOW,
            to_ms: NOW + 10 * DAY,
            first_per_show: false,
            limit: 3,
        },
        key,
    )
    .unwrap();
    let got: Vec<(&str, u32, Option<i64>)> = next
        .items
        .iter()
        .map(|e| (e.imdb_id.as_str(), e.episode, e.show_subject_id))
        .collect();
    assert_eq!(
        got,
        [("tt4", 1, None), ("tt4", 2, None), ("tt2", 1, Some(target))],
        "oldest first, hidden shows left out, limited"
    );
    let all = calendar::list_next_episodes(
        conn,
        &NextEpisodesQuery {
            from_ms: NOW,
            to_ms: NOW + 10 * DAY,
            first_per_show: false,
            limit: 100,
        },
        key,
    )
    .unwrap();
    assert_eq!(all.items.last().unwrap().show_subject_id, Some(by_id));
    assert!(all.items.iter().all(|e| e.imdb_id != "tt3"));
    assert_eq!(all.show_count, 4);
    // One per show: the frequent show (two episodes) leaves room for others.
    let first = calendar::list_next_episodes(
        conn,
        &NextEpisodesQuery {
            from_ms: NOW,
            to_ms: NOW + 10 * DAY,
            first_per_show: true,
            limit: 2,
        },
        key,
    )
    .unwrap();
    let got: Vec<(&str, u32)> = first
        .items
        .iter()
        .map(|e| (e.imdb_id.as_str(), e.episode))
        .collect();
    assert_eq!(got, [("tt4", 1), ("tt2", 1)]);
}

// ---------------------------------------------------------------- migration

#[test]
fn a_version_10_database_upgrades() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("2logit.db");
    let tables = |conn: &Connection| -> Vec<String> {
        conn.prepare("SELECT name FROM sqlite_schema WHERE type IN ('table', 'view') ORDER BY name")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let (before, subjects) = {
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(
            migrations::migrate_with(&mut conn, &migrations::MIGRATIONS[..10]).unwrap(),
            10
        );
        conn.execute_batch(
            "INSERT INTO subjects (id, uuid, kind, canonical_key, detected_name,
                     parent_subject_id, excluded, created_utc_ms, updated_utc_ms) VALUES
                 (1, '00000000-0000-4000-8000-000000000011', 'movie', 'film', 'Film', NULL, 0, 0, 0),
                 (2, '00000000-0000-4000-8000-000000000012', 'game', 'gl:1', 'Game', NULL, 0, 0, 0);",
        )
        .unwrap();
        let subjects: i64 = conn
            .query_row("SELECT count(*) FROM subjects", [], |r| r.get(0))
            .unwrap();
        (tables(&conn), subjects)
    };
    let upgraded = Database::open(&path).unwrap();
    assert_eq!(upgraded.schema_version(), migrations::latest_version());
    let after = tables(upgraded.connection());
    let mut added: Vec<&String> = after.iter().filter(|t| !before.contains(t)).collect();
    added.sort();
    assert_eq!(
        added,
        [
            "books",
            "calendar_episodes",
            "calendar_shows",
            "letterboxd_sent",
            "letterboxd_titles",
            "letterboxd_watches",
            "list_items",
            "list_watches",
            "subject_marks"
        ]
    );
    assert!(before.iter().all(|t| after.contains(t)), "nothing removed");
    let n: i64 = upgraded
        .connection()
        .query_row("SELECT count(*) FROM subjects", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, subjects);
    let mut db = Db::with(dir, upgraded);
    db.mark(1, Some(MarkStatus::Finished), Some(10)).unwrap();
    db.mark(2, Some(MarkStatus::Planned), None).unwrap();
    assert_eq!(db.effective(1), (Some(MarkStatus::Finished), Some(10)));
    // The schema refuses what the code would never write.
    db.conn().execute("DELETE FROM subject_marks", []).unwrap();
    for bad in [
        "INSERT INTO subject_marks VALUES (1, 'nope', NULL, 0)",
        "INSERT INTO subject_marks VALUES (2, NULL, 11, 0)",
        "INSERT INTO calendar_shows (imdb_id, added_utc_ms) VALUES ('nm1', 0)",
        "INSERT INTO books (uuid, title, author, page, pages, created_utc_ms, updated_utc_ms)
             VALUES ('00000000-0000-4000-8000-000000000099', 't', '', 5, 4, 0, 0)",
    ] {
        assert!(db.conn().execute(bad, []).is_err(), "{bad}");
    }
}
