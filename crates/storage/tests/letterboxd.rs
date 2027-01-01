//! Movies to and from Letterboxd (migration 0012, ADR 0014).

use twologit_core::query::{
    HistoryEdit, LetterboxdImported, LetterboxdMovie, LetterboxdQuery, MarkStatus,
    MediaLibraryQuery, MediaLibraryRow, MediaType,
};
use twologit_core::{
    ActivityKind, EndReason, SourceId, SourceKind, SpanKey, SpanStart, SubjectKind, SubjectRef,
};
use twologit_storage::letterboxd::ImportMovie;
use twologit_storage::{Database, Error, edits, history, letterboxd, marks, media_queries, spans};

const H: i64 = 3_600_000;
const NOW: i64 = 1_000 * H;

struct Db {
    _dir: tempfile::TempDir,
    db: Database,
    next: u64,
}

impl Db {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("2logit.db")).unwrap();
        let source = SourceId::new("windows.media").unwrap();
        spans::ensure_source(db.connection(), &source, SourceKind::LocalObserver, "media").unwrap();
        Self {
            _dir: dir,
            db,
            next: 0,
        }
    }

    /// An item watched for an hour from hour `at`, with a status.
    fn watched(
        &mut self,
        (kind, key, name): (SubjectKind, &str, &str),
        at: i64,
        status: Option<MarkStatus>,
        rating: Option<u8>,
    ) -> i64 {
        self.next += 1;
        let subject = SubjectRef::new(kind, key, name);
        let conn = self.db.connection();
        let id = spans::resolve_subject(conn, &subject, NOW).unwrap();
        let start = SpanStart::observed(
            SpanKey::new(SourceId::new("windows.media").unwrap(), self.next),
            subject,
            ActivityKind::MediaPlayback,
            at * H,
            0,
        );
        let span = spans::insert_open_span(conn, &start, id, self.db.device_id(), None, NOW);
        spans::close_span(
            conn,
            span.unwrap(),
            (at + 1) * H,
            0,
            EndReason::Stopped,
            NOW,
        )
        .unwrap();
        marks::set_mark(self.db.connection_mut(), id, status, rating, NOW).unwrap();
        id
    }

    fn film(&mut self, key: &str, name: &str, at: i64) -> i64 {
        let movie = (SubjectKind::Movie, key, name);
        self.watched(movie, at, Some(MarkStatus::Finished), Some(9))
    }

    fn list(&self, sent: bool) -> Vec<LetterboxdMovie> {
        let q = LetterboxdQuery {
            sent,
            ..LetterboxdQuery::default()
        };
        let page = letterboxd::list_movies(self.db.connection(), &q, NOW).unwrap();
        assert_eq!(page.total, page.items.len() as u64);
        page.items
    }

    fn ids(&self, sent: bool) -> Vec<i64> {
        self.list(sent).iter().map(|m| m.subject_id).collect()
    }

    fn send(&mut self, ids: &[i64], sent: bool) -> twologit_storage::Result<u64> {
        letterboxd::set_sent(self.db.connection_mut(), ids, sent, NOW)
    }

    fn import(&mut self, movies: &[ImportMovie]) -> [u64; 3] {
        let LetterboxdImported {
            added,
            updated,
            unchanged,
        } = letterboxd::import_movies(self.db.connection_mut(), movies, NOW).unwrap();
        [added, updated, unchanged]
    }

    fn library(&self) -> Vec<MediaLibraryRow> {
        let q = MediaLibraryQuery {
            media_types: vec![MediaType::Movie],
            ..MediaLibraryQuery::default()
        };
        let page = media_queries::list_media(self.db.connection(), &q, NOW).unwrap();
        page.items
    }

    fn row(&self, name: &str) -> MediaLibraryRow {
        let rows = self.library();
        let mut named = rows.into_iter().filter(|r| r.name == name);
        let row = named.next().unwrap_or_else(|| panic!("{name}"));
        assert!(named.next().is_none(), "{name} is there once");
        row
    }

    fn edit(&mut self, edit: &HistoryEdit) {
        history::apply(self.db.connection_mut(), edit, NOW, |_| 0).unwrap();
    }
}

#[test]
fn only_finished_movies_are_listed_until_they_are_sent() {
    let mut db = Db::new();
    let old = db.film("film|2019", "Film (2019)", 1);
    let new = db.film("imdb:tt0111161", "The Long Way", 5);
    let movie = |key| (SubjectKind::Movie, key, key);
    db.watched(movie("dropped"), 2, Some(MarkStatus::Dropped), Some(2));
    db.watched(movie("planned"), 3, Some(MarkStatus::Planned), Some(7));
    db.watched(movie("plain"), 3, None, None);
    let show = (SubjectKind::TvShow, "show", "Show");
    let show = db.watched(show, 4, Some(MarkStatus::Finished), None);

    let ready = db.list(false);
    assert_eq!(
        ready,
        [
            LetterboxdMovie {
                subject_id: new,
                duplicate_ids: vec![],
                title: "The Long Way".into(),
                year: None,
                imdb_id: Some("tt0111161".into()),
                rating: Some(9),
                last_watched_utc_ms: Some(5 * H),
                watched_utc_ms: vec![5 * H],
                sent_utc_ms: None,
            },
            LetterboxdMovie {
                subject_id: old,
                duplicate_ids: vec![],
                title: "Film".into(),
                year: Some(2019),
                imdb_id: None,
                rating: Some(9),
                last_watched_utc_ms: Some(H),
                watched_utc_ms: vec![H],
                sent_utc_ms: None,
            },
        ]
    );

    assert_eq!(db.send(&[old], true).unwrap(), 1);
    assert_eq!((db.ids(false), db.ids(true)), (vec![new], vec![old]));
    assert_eq!(db.list(true)[0].sent_utc_ms, Some(NOW));
    // Watching or rating it again does not put it back.
    db.film("film|2019", "Film (2019)", 9);
    assert_eq!(db.ids(false), [new]);
    db.send(&[old], false).unwrap();
    assert_eq!((db.ids(false), db.ids(true)), (vec![old, new], vec![]));

    // All or nothing.
    for bad in [vec![new, show], vec![], vec![new; 501]] {
        assert!(matches!(db.send(&bad, true), Err(Error::Invalid(_))));
    }
    assert!(matches!(
        db.send(&[new, 9_999], true),
        Err(Error::NotFound(_))
    ));
    assert_eq!(db.ids(true), [0_i64; 0]);
}

#[test]
fn movies_rated_without_a_status_are_listed() {
    let mut db = Db::new();
    let rated = db.watched((SubjectKind::Movie, "r", "R"), 3, None, Some(7));
    assert_eq!(db.ids(false), [rated]);
}

#[test]
fn a_movie_was_watched_when_the_last_sitting_began() {
    let mut db = Db::new();
    db.film("film", "Film", 1);
    // Past midnight, with a two-hour break; the first sitting was days before.
    db.film("film", "Film", 70);
    db.film("film", "Film", 73);
    let film = &db.list(false)[0];
    assert_eq!(film.last_watched_utc_ms, Some(70 * H));
    assert_eq!(film.watched_utc_ms, [H, 70 * H], "the first one too");
}

#[test]
fn merged_movies_count_once() {
    let mut db = Db::new();
    let a = db.film("film|2019", "Film (2019)", 1);
    let b = db.film("imdb:tt0111161", "tt0111161", 2);
    db.send(&[b], true).unwrap();
    db.edit(&HistoryEdit::Merge {
        subject_id: b,
        into_subject_id: a,
    });
    assert_eq!((db.ids(false), db.ids(true)), (vec![], vec![a]));
    assert_eq!(db.list(true)[0].imdb_id.as_deref(), Some("tt0111161"));
    // Named by either entry.
    db.send(&[b], false).unwrap();
    assert_eq!(db.ids(false), [a]);
    db.send(&[b], true).unwrap();
    db.edit(&HistoryEdit::Separate { subject_id: b });
    assert_eq!(
        (db.ids(false), db.ids(true)),
        (vec![], vec![b, a]),
        "both stay sent"
    );
}

#[test]
fn the_imdb_id_of_a_named_movie_is_used_only_when_it_is_certain() {
    let mut db = Db::new();
    db.film("film|2019", "Film (2019)", 1);
    let add = |db: &Db, id: &str, kind: &str| {
        let sql = "INSERT INTO media_title_cache VALUES (?1, ?2, 'Film', 2019, 0)";
        db.db.connection().execute(sql, [id, kind]).unwrap();
    };
    add(&db, "tt0000001", "series");
    assert_eq!(db.list(false)[0].imdb_id, None);
    add(&db, "tt0000002", "movie");
    assert_eq!(db.list(false)[0].imdb_id.as_deref(), Some("tt0000002"));
    add(&db, "tt0000003", "movie");
    assert_eq!(db.list(false)[0].imdb_id, None, "two films, same name");
}

#[test]
fn lists_are_paged() {
    let mut db = Db::new();
    let ids: Vec<i64> = (0..5)
        .map(|i| db.film(&format!("f{i}"), &format!("F{i}"), i))
        .collect();
    let q = LetterboxdQuery {
        sent: false,
        limit: 2,
        offset: 2,
    };
    let page = letterboxd::list_movies(db.db.connection(), &q, NOW).unwrap();
    let got: Vec<i64> = page.items.iter().map(|m| m.subject_id).collect();
    assert_eq!((page.total, got), (5, vec![ids[2], ids[1]]));
    let bad = LetterboxdQuery { limit: 0, ..q };
    assert!(letterboxd::list_movies(db.db.connection(), &bad, NOW).is_err());
}

/// "Film (2019)" with a rating, watched at these hours.
fn imported(name: &str, rating: Option<u8>, at: &[i64]) -> ImportMovie {
    let key = name.to_lowercase().replace(" (", "|").replace(')', "");
    ImportMovie {
        subject: SubjectRef::new(SubjectKind::Movie, key, name),
        rating,
        dates: at
            .iter()
            .map(|h| (format!("2024-01-{:02}", h + 1), h * H))
            .collect(),
        watched: true,
    }
}

fn watchlist(name: &str) -> ImportMovie {
    ImportMovie {
        watched: false,
        ..imported(name, None, &[])
    }
}

#[test]
fn imported_movies_are_in_the_library_and_on_letterboxd() {
    let mut db = Db::new();
    let movies = [
        imported("Film (2019)", Some(8), &[3, 9]),
        imported("Undated (2001)", None, &[]),
        watchlist("Later (2030)"),
    ];
    assert_eq!(db.import(&movies), [3, 0, 0]);
    assert_eq!(db.import(&movies), [0, 0, 3], "again changes nothing");

    let film = db.row("Film (2019)");
    assert_eq!(
        (film.status, film.rating),
        (Some(MarkStatus::Finished), Some(8))
    );
    assert_eq!((film.total_ms, film.play_count, film.view_count), (0, 0, 2));
    assert_eq!(
        (film.first_played_utc_ms, film.last_played_utc_ms),
        (Some(3 * H), Some(9 * H))
    );
    assert_eq!(film.services, ["letterboxd"]);
    let undated = db.row("Undated (2001)");
    assert_eq!(undated.status, Some(MarkStatus::Finished));
    assert_eq!((undated.view_count, undated.last_played_utc_ms), (0, None));
    assert_eq!(db.row("Later (2030)").status, Some(MarkStatus::Planned));

    // They are there already, so the next file leaves them out.
    assert_eq!(db.ids(false), [0_i64; 0]);
    let sent = db.list(true);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].last_watched_utc_ms, Some(9 * H));

    // Hidden here stays hidden.
    edits::set_subject_excluded(db.db.connection(), film.subject_id, true, NOW).unwrap();
    db.import(&[imported("Film (2019)", Some(8), &[11])]);
    assert!(db.library().iter().all(|r| r.name != "Film (2019)"));
}

#[test]
fn an_import_only_adds_what_is_missing() {
    let mut db = Db::new();
    let movie = |key, name| (SubjectKind::Movie, key, name);
    let rated = db.film("film|2019", "Film (2019)", 5);
    db.watched(
        movie("b|2019", "B (2019)"),
        1,
        Some(MarkStatus::Dropped),
        None,
    );
    db.watched(
        movie("c|2019", "C (2019)"),
        1,
        Some(MarkStatus::Planned),
        Some(3),
    );
    db.watched(movie("d|2019", "D (2019)"), 1, None, None);
    // Stremio's key is the IMDb id.
    let stremio = db.watched(movie("imdb:tt0111161", "E (1994)"), 1, None, None);
    let got = db.import(&[
        imported("Film (2019)", Some(2), &[20]),
        imported("B (2019)", Some(4), &[]),
        imported("C (2019)", Some(8), &[]),
        watchlist("D (2019)"),
        imported("E (1994)", Some(7), &[]),
    ]);
    assert_eq!(got, [0, 5, 0]);
    let mark = |name: &str| (db.row(name).status, db.row(name).rating);
    assert_eq!(mark("Film (2019)"), (Some(MarkStatus::Finished), Some(9)));
    assert_eq!(mark("B (2019)"), (Some(MarkStatus::Dropped), Some(4)));
    assert_eq!(mark("C (2019)"), (Some(MarkStatus::Finished), Some(3)));
    assert_eq!(mark("D (2019)"), (None, None), "watched here already");
    assert_eq!(mark("E (1994)"), (Some(MarkStatus::Finished), Some(7)));
    assert_eq!(db.row("E (1994)").subject_id, stremio);
    // What was recorded here keeps its own figures...
    let film = db.row("Film (2019)");
    assert_eq!((film.subject_id, film.total_ms), (rated, H));
    assert_eq!((film.view_count, film.last_played_utc_ms), (0, Some(6 * H)));
    // ...but the later day counts on the Letterboxd page.
    let sent = db.list(true);
    let film = sent.iter().find(|m| m.subject_id == rated).unwrap();
    assert_eq!(film.last_watched_utc_ms, Some(20 * H));
    assert_eq!(film.watched_utc_ms, [5 * H, 20 * H]);
    assert_eq!(sent[0].subject_id, rated, "by the day shown");
}

#[test]
fn imported_movies_follow_a_merge() {
    let mut db = Db::new();
    db.import(&[
        imported("A (2019)", Some(8), &[1, 2]),
        imported("B (2019)", None, &[2, 3]),
    ]);
    let (a, b) = (db.row("A (2019)").subject_id, db.row("B (2019)").subject_id);
    db.edit(&HistoryEdit::Merge {
        subject_id: b,
        into_subject_id: a,
    });
    assert_eq!(db.library().len(), 1);
    assert_eq!(db.row("A (2019)").view_count, 3, "the same day counts once");
    assert_eq!(db.import(&[imported("B (2019)", None, &[3])]), [0, 0, 1]);
    assert_eq!(db.ids(true), [a]);
}

#[test]
fn merged_entries_with_one_name_are_one_movie() {
    let mut db = Db::new();
    let a = db.film("imdb:tt0000001", "Film (2019)", 1);
    let b = db.film("imdb:tt0000002", "Film (2019)", 2);
    let film = [imported("Film (2019)", None, &[3])];
    db.edit(&HistoryEdit::Merge {
        subject_id: b,
        into_subject_id: a,
    });
    assert_eq!(db.import(&film), [0, 1, 0]);
    assert_eq!(db.row("Film (2019)").subject_id, a);
}

#[test]
fn entries_of_one_movie_are_exported_once() {
    let mut db = Db::new();
    let finished = Some(MarkStatus::Finished);
    let movie = |key, name| (SubjectKind::Movie, key, name);
    let plain = db.watched(movie("spider-man", "Spider-Man"), 9, finished, None);
    let named = db.watched(
        movie("imdb:tt0000001", "Spider Man (2002)"),
        1,
        finished,
        Some(7),
    );
    // Two movies of one title: an entry without a year could be either.
    db.film("dune|1984", "Dune (1984)", 2);
    db.film("dune|2021", "Dune (2021)", 3);
    db.film("dune", "Dune", 4);
    let ready = db.list(false);
    assert_eq!(ready.len(), 4);
    let film = &ready[0];
    assert_eq!(
        (film.subject_id, &film.duplicate_ids),
        (named, &vec![plain])
    );
    assert_eq!((film.title.as_str(), film.year), ("Spider Man", Some(2002)));
    assert_eq!(
        (film.rating, film.imdb_id.as_deref()),
        (Some(7), Some("tt0000001"))
    );
    assert_eq!(film.watched_utc_ms, [H, 9 * H]);
    // One of them is enough to say that the movie is there.
    db.send(&[plain], true).unwrap();
    assert_eq!((db.ids(false).len(), db.ids(true)), (3, vec![named]));
    db.send(&[named, plain], false).unwrap();
    assert_eq!(db.ids(false).len(), 4);
}

#[test]
fn an_import_finds_the_same_movie_written_differently() {
    let mut db = Db::new();
    db.film("imdb:tt0000001", "WALL-E (2008)", 1);
    db.film("fast and furious|2009", "Fast and Furious (2009)", 1);
    db.film("heat", "Heat", 1);
    db.film("dune", "Dune", 1);
    db.film("1|2013", "1 (2013)", 1);
    let movies = [
        imported("Wall\u{b7}E (2008)", None, &[3]),
        imported("Fast & Furious (2009)", None, &[3]),
        imported("Heat (1995)", None, &[3]),
    ];
    assert_eq!(db.import(&movies), [0, 3, 0]);
    assert_eq!(db.import(&movies), [0, 0, 3]);
    assert_eq!(db.library().len(), 5);
    // Not the same: two movies for one entry, another year, another title.
    let others = [
        imported("Dune (1984)", None, &[]),
        imported("Dune (2021)", None, &[]),
        imported("WALL-E (2009)", None, &[]),
        imported("+1 (2013)", None, &[]),
    ];
    assert_eq!(db.import(&others), [4, 0, 0]);
    assert_eq!(db.import(&others), [0, 0, 4]);
}

#[test]
fn two_movies_of_one_export_stay_two() {
    // At once, one after the other, and with one of them recorded here.
    for together in [true, false] {
        for recorded in [true, false] {
            let mut db = Db::new();
            if recorded {
                db.watched(
                    (SubjectKind::Movie, "mother!|2017", "Mother! (2017)"),
                    1,
                    None,
                    None,
                );
            }
            let a = imported("Mother (2017)", Some(2), &[2]);
            let b = imported("Mother! (2017)", Some(9), &[3]);
            if together {
                db.import(&[a.clone(), b.clone()]);
            } else {
                db.import(std::slice::from_ref(&b));
                db.import(std::slice::from_ref(&a));
            }
            assert_eq!(db.row("Mother (2017)").rating, Some(2));
            assert_eq!(db.row("Mother! (2017)").rating, Some(9));
            assert_eq!(db.import(&[a, b]), [0, 0, 2]);
        }
    }
    // The other one first, into the entry recorded here.
    let mut db = Db::new();
    db.watched(
        (SubjectKind::Movie, "mother!|2017", "Mother! (2017)"),
        1,
        None,
        None,
    );
    let a = imported("Mother (2017)", Some(2), &[2]);
    let b = imported("Mother! (2017)", Some(9), &[3]);
    assert_eq!(db.import(std::slice::from_ref(&a)), [0, 1, 0]);
    assert_eq!(db.import(std::slice::from_ref(&b)), [1, 0, 0]);
    let mut ratings: Vec<_> = db.library().iter().map(|r| r.rating).collect();
    ratings.sort_unstable();
    assert_eq!(ratings, [Some(2), Some(9)]);
    assert_eq!(db.import(&[a, b]), [0, 0, 2]);
    // An entry without a year takes one of them, not both.
    let mut db = Db::new();
    db.film("dune", "Dune", 1);
    let (old, new) = (
        imported("Dune (1984)", None, &[2]),
        imported("Dune (2021)", None, &[3]),
    );
    assert_eq!(db.import(std::slice::from_ref(&old)), [0, 1, 0]);
    assert_eq!(db.import(std::slice::from_ref(&new)), [1, 0, 0]);
    assert_eq!(db.import(&[old, new]), [0, 0, 2]);
}

#[test]
fn a_renamed_entry_takes_one_movie_of_an_import() {
    let mut db = Db::new();
    let id = db.watched(
        (SubjectKind::Movie, "alpha|2019", "Alpha (2019)"),
        1,
        None,
        None,
    );
    db.edit(&HistoryEdit::Rename {
        subject_id: id,
        name: Some("Beta (2019)".into()),
    });
    let a = imported("Alpha (2019)", Some(2), &[2]);
    let b = imported("Beta (2019)", Some(9), &[3]);
    assert_eq!(db.import(&[a.clone(), b.clone()]), [1, 1, 0]);
    let mut ratings: Vec<_> = db.library().iter().map(|r| r.rating).collect();
    ratings.sort_unstable();
    assert_eq!(ratings, [Some(2), Some(9)]);
    assert_eq!(db.import(&[a, b]), [0, 0, 2]);
}

#[test]
fn a_hidden_entry_is_not_chosen_over_a_visible_one() {
    let mut db = Db::new();
    let hidden = db.film("imdb:tt0000001", "Film (2019)", 1);
    let movie = (SubjectKind::Movie, "imdb:tt0000002", "Film (2019)");
    let visible = db.watched(movie, 2, None, None);
    edits::set_subject_excluded(db.db.connection(), hidden, true, NOW).unwrap();
    assert_eq!(
        db.import(&[imported("Film (2019)", Some(6), &[3])]),
        [0, 1, 0]
    );
    let film = db.row("Film (2019)");
    assert_eq!((film.subject_id, film.rating), (visible, Some(6)));
}

#[test]
fn an_import_is_all_or_nothing() {
    let mut db = Db::new();
    let show = ImportMovie {
        subject: SubjectRef::new(SubjectKind::TvShow, "show", "Show"),
        ..imported("Film (2019)", None, &[])
    };
    let film = imported("Film (2019)", None, &[1]);
    for bad in [vec![], vec![film.clone(), show], vec![film; 201]] {
        let result = letterboxd::import_movies(db.db.connection_mut(), &bad, NOW);
        assert!(matches!(result, Err(Error::Invalid(_))));
    }
    assert!(db.library().is_empty());
}
