//! Lists from IMDb, TV Time, MyAnimeList and Goodreads (migration 0013, ADR
//! 0015).

use twologit_core::query::{
    Book, BookInput, BookQuery, HistoryEdit, LetterboxdQuery, ListSource, MarkStatus, MediaLevel,
    MediaLibraryQuery, MediaLibraryRow,
};
use twologit_core::{
    ActivityKind, EndReason, SourceId, SourceKind, SpanKey, SpanStart, SubjectKind, SubjectRef,
};
use twologit_storage::lists::{self, ListItem, ListWatch, ListWhat};
use twologit_storage::{Database, books, history, letterboxd, marks, media_queries, spans};

const H: i64 = 3_600_000;
const NOW: i64 = 1_000 * H;

use ListSource::{Goodreads, Imdb, Myanimelist, Tvtime};
use MarkStatus::{Dropped, Finished, InProgress, Planned};

struct Db {
    _dir: tempfile::TempDir,
    db: Database,
    next: u64,
}

fn item(key: &str, subject: SubjectRef, year: Option<u16>, status: Option<MarkStatus>) -> ListItem {
    ListItem {
        key: key.into(),
        what: ListWhat::Title { subject, year },
        status,
        rating: None,
        watches: Vec::new(),
        watched: None,
        total: None,
    }
}

fn movie(key: &str, subject_key: &str, title: &str, year: u16) -> ListItem {
    let subject = SubjectRef::new(SubjectKind::Movie, subject_key, format!("{title} ({year})"));
    item(key, subject, Some(year), Some(Finished))
}

fn show(key: &str, title: &str, status: Option<MarkStatus>) -> ListItem {
    let subject = SubjectRef::new(SubjectKind::TvShow, title.to_lowercase(), title);
    item(key, subject, None, status)
}

fn book(key: &str, title: &str, author: &str, status: Option<MarkStatus>) -> ListItem {
    let what = ListWhat::Book(BookInput {
        title: title.into(),
        author: author.into(),
        ..BookInput::default()
    });
    ListItem {
        what,
        ..show(key, "x", status)
    }
}

fn seen(episode: Option<(u32, u32)>, day: Option<i64>) -> ListWatch {
    ListWatch {
        episode,
        at: day.map(|d| (format!("2020-01-{d:02}"), d * 24 * H)),
    }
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

    fn played(&mut self, subject: SubjectRef) -> i64 {
        self.next += 1;
        let conn = self.db.connection();
        let id = spans::resolve_subject(conn, &subject, NOW).unwrap();
        let key = SpanKey::new(SourceId::new("windows.media").unwrap(), self.next);
        let start = SpanStart::observed(key, subject, ActivityKind::MediaPlayback, H, 0);
        let span = spans::insert_open_span(conn, &start, id, self.db.device_id(), None, NOW);
        spans::close_span(conn, span.unwrap(), 2 * H, 0, EndReason::Stopped, NOW).unwrap();
        id
    }

    fn mark(&mut self, id: i64, status: Option<MarkStatus>, rating: Option<u8>) {
        marks::set_mark(self.db.connection_mut(), id, status, rating, NOW).unwrap();
    }

    fn import(&mut self, source: ListSource, items: &[ListItem]) -> [u64; 3] {
        let done = lists::import(self.db.connection_mut(), source, items, NOW).unwrap();
        [done.added, done.updated, done.unchanged]
    }

    fn library(&self) -> Vec<MediaLibraryRow> {
        let q = MediaLibraryQuery::default();
        media_queries::list_media(self.db.connection(), &q, NOW)
            .unwrap()
            .items
    }

    fn row(&self, name: &str) -> MediaLibraryRow {
        let mut named = self.library().into_iter().filter(|r| r.name == name);
        let row = named.next().unwrap_or_else(|| panic!("{name}"));
        assert!(named.next().is_none(), "{name} is there once");
        row
    }

    fn books(&self) -> Vec<Book> {
        books::list_books(self.db.connection(), &BookQuery::default())
            .unwrap()
            .items
    }
}

#[test]
fn a_list_fills_in_what_is_missing_once() {
    let mut db = Db::new();
    let film = SubjectRef::new(SubjectKind::Movie, "film|2019", "Film (2019)");
    let film = db.played(film);
    db.mark(film, Some(Dropped), None);
    let items = [
        ListItem {
            rating: Some(8),
            ..movie("tt0000001", "imdb:tt0000001", "Film", 2019)
        },
        movie("tt0000002", "imdb:tt0000002", "Film", 2020),
        ListItem {
            status: None,
            rating: Some(7),
            ..show("tt0000003", "Series", None)
        },
    ];
    assert_eq!(db.import(Imdb, &items), [2, 1, 0]);
    assert_eq!(db.import(Imdb, &items), [0, 0, 3]);
    let row = db.row("Film (2019)");
    assert_eq!(
        (row.subject_id, row.status, row.rating),
        (film, Some(Dropped), Some(8)),
        "the status set here stays"
    );
    let row = db.row("Series");
    assert_eq!((row.status, row.rating, row.total_ms), (None, Some(7), 0));
    assert_eq!(row.services, ["imdb"]);

    // Stremio plays the same film later: its key finds the entry.
    let played = SubjectRef::new(SubjectKind::Movie, "imdb:tt0000002", "Film (2020)");
    db.played(played);
    assert_eq!(db.library().len(), 3);
    // What is finished can go to Letterboxd.
    let q = LetterboxdQuery::default();
    let ready = letterboxd::list_movies(db.db.connection(), &q, NOW).unwrap();
    assert_eq!(ready.total, 1);
}

#[test]
fn a_status_follows_the_list_until_it_is_changed_here() {
    let mut db = Db::new();
    let say = |status, rating| {
        [ListItem {
            rating,
            ..show("anime:1", "Bebop", Some(status))
        }]
    };
    let now = |db: &Db| {
        let row = db.row("Bebop");
        (row.status, row.rating)
    };
    assert_eq!(db.import(Myanimelist, &say(InProgress, None)), [1, 0, 0]);
    assert_eq!(db.import(Myanimelist, &say(Finished, Some(8))), [0, 1, 0]);
    assert_eq!(now(&db), (Some(Finished), Some(8)));
    assert_eq!(db.import(Myanimelist, &say(Finished, Some(9))), [0, 1, 0]);
    assert_eq!(now(&db), (Some(Finished), Some(9)));
    // Changed, then cleared here: the list does not bring it back.
    let id = db.row("Bebop").subject_id;
    db.mark(id, Some(Planned), Some(3));
    assert_eq!(db.import(Myanimelist, &say(Finished, Some(9))), [0, 0, 1]);
    assert_eq!(now(&db), (Some(Planned), Some(3)), "to be seen again");
    db.mark(id, None, None);
    db.import(Myanimelist, &say(Finished, Some(10)));
    assert_eq!(now(&db), (None, None));
}

#[test]
fn episodes_are_kept_with_their_days() {
    let mut db = Db::new();
    // Recorded here under another key, as Stremio's shows are.
    let parent = SubjectRef::new(SubjectKind::TvShow, "imdb:tt0000009", "Long Show");
    let episode = SubjectRef::new(SubjectKind::TvEpisode, "imdb:tt0000009|s01e01", "Pilot");
    db.played(episode.with_parent(parent));
    let long = ListItem {
        watches: vec![
            seen(Some((1, 1)), Some(3)),
            seen(Some((1, 1)), Some(9)),
            seen(Some((1, 2)), None),
        ],
        ..show("11", "Long show", Some(Planned))
    };
    let other = ListItem {
        watches: vec![seen(Some((2, 1)), Some(4)), seen(Some((2, 2)), Some(5))],
        ..show("12", "Other", Some(InProgress))
    };
    let counted = ListItem {
        watched: Some(12),
        total: Some(24),
        ..show("anime:5", "Other", Some(InProgress))
    };
    assert_eq!(db.import(Tvtime, &[long.clone(), other.clone()]), [1, 1, 0]);
    assert_eq!(db.import(Tvtime, &[long, other]), [0, 0, 2]);
    assert_eq!(db.import(Myanimelist, &[counted]), [0, 1, 0]);

    let row = db.row("Long Show");
    assert_eq!(row.status, None, "played here, so not waiting to be seen");
    assert_eq!(row.total_ms, H, "no time is added");
    let said = lists::imported_title(db.db.connection(), row.subject_id).unwrap();
    let days: Vec<_> = said
        .episodes
        .iter()
        .map(|e| (e.season, e.episode, e.watched_utc_ms))
        .collect();
    assert_eq!(days, [(1, 1, Some(9 * 24 * H)), (1, 2, None)]);

    let row = db.row("Other");
    assert_eq!(row.item_count, 12, "the list that saw more");
    assert_eq!(row.last_played_utc_ms, Some(5 * 24 * H));
    assert_eq!(row.services, ["myanimelist", "tvtime"]);
    let said = lists::imported_title(db.db.connection(), row.subject_id).unwrap();
    assert_eq!(
        (said.progress[0].watched, said.progress[0].total),
        (12, Some(24))
    );
    // A show is not an item.
    let q = MediaLibraryQuery {
        level: MediaLevel::Item,
        ..MediaLibraryQuery::default()
    };
    let items = media_queries::list_media(db.db.connection(), &q, NOW).unwrap();
    assert!(items.items.iter().all(|r| r.name != "Other"));
}

#[test]
fn two_entries_of_a_list_stay_two() {
    // The same name twice, at once and one after the other.
    for together in [true, false] {
        let mut db = Db::new();
        db.played(SubjectRef::new(SubjectKind::TvShow, "castle", "Castle"));
        let (a, b) = (
            show("1", "Castle", Some(InProgress)),
            show("2", "Castle", Some(Dropped)),
        );
        if together {
            db.import(Tvtime, &[a.clone(), b.clone()]);
        } else {
            db.import(Tvtime, std::slice::from_ref(&a));
            db.import(Tvtime, std::slice::from_ref(&b));
        }
        let mut statuses: Vec<_> = db.library().iter().filter_map(|r| r.status).collect();
        statuses.sort_by_key(|s| s.as_str());
        assert_eq!(statuses, [Dropped, InProgress], "{together}");
        assert_eq!(db.import(Tvtime, &[a, b]), [0, 0, 2]);
    }
}

#[test]
fn merged_and_hidden_entries_stay_so() {
    let mut db = Db::new();
    let items = [
        show("1", "One", Some(InProgress)),
        show("2", "Two", Some(Finished)),
    ];
    db.import(Tvtime, &items);
    let (one, two) = (db.row("One").subject_id, db.row("Two").subject_id);
    let merge = HistoryEdit::Merge {
        subject_id: two,
        into_subject_id: one,
    };
    history::apply(db.db.connection_mut(), &merge, NOW, |_| 0).unwrap();
    assert_eq!(db.import(Tvtime, &items), [0, 0, 2]);
    assert_eq!(db.library().len(), 1);
    assert_eq!(db.row("One").status, Some(InProgress));
    twologit_storage::edits::set_subject_excluded(db.db.connection(), one, true, NOW).unwrap();
    db.import(Tvtime, &items);
    assert!(db.library().is_empty());
}

#[test]
fn books_are_matched_by_title_and_author() {
    let mut db = Db::new();
    let mine = BookInput {
        title: "Dune".into(),
        author: "Frank Herbert".into(),
        rating: Some(6),
        page: Some(50),
        started_date: Some("2024-05-01".into()),
        ..BookInput::default()
    };
    let mine = books::save_book(db.db.connection_mut(), None, &mine, NOW).unwrap();
    let with = |mut item: ListItem, pages, finished: &str| {
        if let ListWhat::Book(b) = &mut item.what {
            b.pages = Some(pages);
            b.finished_date = Some(finished.into());
        }
        item
    };
    let dune = ListItem {
        rating: Some(10),
        // Fewer pages than read, and finished before it was begun here.
        ..with(
            book("1", "Dune", "Frank Herbert", Some(Finished)),
            40,
            "2020-01-01",
        )
    };
    let items = [
        dune,
        book("2", "Dune", "Someone Else", Some(Planned)),
        with(book("3", "New", "A", Some(Finished)), 300, "2021-01-01"),
    ];
    assert_eq!(db.import(Goodreads, &items), [2, 1, 0]);
    assert_eq!(db.import(Goodreads, &items), [0, 0, 3]);
    assert_eq!(db.books().len(), 3);
    let dune = books::get_book(db.db.connection(), mine.id)
        .unwrap()
        .unwrap();
    assert_eq!(
        (dune.title.as_str(), dune.status, dune.rating),
        ("Dune", Some(Finished), Some(6))
    );
    assert_eq!((dune.pages, dune.finished_date), (None, None));
    // A book without an author only takes one without an author here.
    db.import(Myanimelist, &[book("manga:1", "Dune", "", Some(Planned))]);
    assert_eq!(db.books().len(), 4);

    // Deleted here: importing it again adds it again.
    let new = db.books().into_iter().find(|b| b.title == "New").unwrap();
    assert_eq!(
        (new.pages, new.finished_date.as_deref()),
        (Some(300), Some("2021-01-01"))
    );
    books::delete_book(db.db.connection(), new.id).unwrap();
    assert_eq!(db.import(Goodreads, &items), [1, 0, 2]);
}

#[test]
fn a_rated_or_seen_title_is_not_waiting_to_be_seen() {
    let mut db = Db::new();
    let film = SubjectRef::new(SubjectKind::Movie, "film|2019", "Film (2019)");
    let id = spans::resolve_subject(db.db.connection(), &film, NOW).unwrap();
    db.mark(id, None, Some(9));
    let mut film = movie("tt0000001", "imdb:tt0000001", "Film", 2019);
    film.status = Some(Planned);
    db.import(Imdb, &[film]);
    assert_eq!(db.row("Film (2019)").status, None);
    let left = ListItem {
        watches: vec![seen(Some((1, 1)), None)],
        ..show("1", "Left", None)
    };
    db.import(Tvtime, &[left]);
    db.import(Myanimelist, &[show("anime:1", "Left", Some(Planned))]);
    assert_eq!(db.row("Left").status, None);
}

#[test]
fn a_year_in_the_name_of_a_show_is_its_year() {
    let mut db = Db::new();
    let named = "Doctor Who (2005)";
    db.played(SubjectRef::new(
        SubjectKind::TvShow,
        "imdb:tt0436992",
        named,
    ));
    db.import(Tvtime, &[show("1", named, Some(InProgress))]);
    assert_eq!(db.library().len(), 1);
    // IMDb has the year beside the name.
    let mut db = Db::new();
    let mut who = show("tt0436992", "Doctor Who", Some(Planned));
    if let ListWhat::Title { year, .. } = &mut who.what {
        *year = Some(2005);
    }
    db.import(Imdb, &[who]);
    db.import(Tvtime, &[show("1", named, Some(InProgress))]);
    assert_eq!(db.library().len(), 1);
}

#[test]
fn a_manga_is_not_the_novel_of_that_name() {
    let mut db = Db::new();
    db.import(
        Myanimelist,
        &[book("manga:1", "Monster", "", Some(Finished))],
    );
    let novel = book("1", "Monster", "Walter Dean Myers", Some(Planned));
    assert_eq!(db.import(Goodreads, &[novel]), [1, 0, 0]);
    assert_eq!(db.books().len(), 2);
}

#[test]
fn what_was_cleared_in_a_book_stays_cleared() {
    let mut db = Db::new();
    let mut read = book("1", "Read", "A", Some(Finished));
    if let ListWhat::Book(b) = &mut read.what {
        b.pages = Some(300);
        b.finished_date = Some("2021-01-01".into());
    }
    let begun = ListItem {
        status: Some(InProgress),
        ..book("1", "Read", "A", None)
    };
    db.import(Goodreads, std::slice::from_ref(&begun));
    // Finished there since: the day arrives with the status.
    assert_eq!(db.import(Goodreads, std::slice::from_ref(&read)), [0, 1, 0]);
    let here = db.books().remove(0);
    assert_eq!(here.finished_date.as_deref(), Some("2021-01-01"));
    let again = BookInput {
        title: here.title,
        author: here.author,
        status: Some(InProgress),
        ..BookInput::default()
    };
    books::save_book(db.db.connection_mut(), Some(here.id), &again, NOW).unwrap();
    assert_eq!(db.import(Goodreads, &[read]), [0, 0, 1]);
    let here = db.books().remove(0);
    assert_eq!((here.pages, here.finished_date), (None, None));
}

#[test]
fn a_show_counts_episodes_not_days() {
    let mut db = Db::new();
    let done = ListItem {
        watches: vec![seen(None, Some(5))],
        watched: Some(26),
        total: Some(26),
        ..show("anime:1", "Bebop", Some(Finished))
    };
    db.import(Myanimelist, &[done]);
    assert_eq!(db.row("Bebop").item_count, 26);
    db.import(Imdb, &[show("tt0000001", "Only Rated", None)]);
    assert_eq!(db.row("Only Rated").item_count, 0);
}

#[test]
fn an_import_is_all_or_nothing() {
    let mut db = Db::new();
    let song = SubjectRef::new(SubjectKind::MusicTrack, "a|b", "a - b");
    let items = [show("1", "One", None), item("2", song, None, None)];
    assert!(lists::import(db.db.connection_mut(), Imdb, &items, NOW).is_err());
    assert!(lists::import(db.db.connection_mut(), Imdb, &[], NOW).is_err());
    assert!(db.library().is_empty());
}
