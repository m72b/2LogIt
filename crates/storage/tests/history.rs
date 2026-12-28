//! The user's own changes to the history, against a real SQLite file.

use twologit_core::query::{HistoryEdit, HistoryResult, SpanDetail, SpanQuery};
use twologit_core::{
    ActivityKind, Confidence, DeviceHint, ImportedSpan, SourceId, SourceKind, SubjectKind,
    SubjectRef, TrackingMethod,
};
use twologit_storage::imports::{MirrorItem, apply_mirror, plan_mirror};
use twologit_storage::{Database, Error, history, queries, spans};

const H: i64 = 3_600_000;
const NOW: i64 = 1_000 * H;

struct Db {
    _tmp: tempfile::TempDir,
    db: Database,
}

impl Db {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(&tmp.path().join("t.db")).unwrap();
        Self { _tmp: tmp, db }
    }

    fn edit(&mut self, edit: HistoryEdit) -> Result<HistoryResult, Error> {
        history::apply(self.db.connection_mut(), &edit, NOW, |_| 60)
    }

    fn span(&mut self, edit: HistoryEdit) -> SpanDetail {
        match self.edit(edit).unwrap() {
            HistoryResult::Span(d) => *d,
            other => panic!("not a span: {other:?}"),
        }
    }

    fn list(&self, q: SpanQuery) -> Vec<i64> {
        let page = queries::list_spans(self.db.connection(), &q).unwrap();
        assert_eq!(page.total as usize, page.items.len());
        page.items.iter().map(|s| s.id).collect()
    }

    fn subject_of(&self, span: i64) -> i64 {
        queries::get_span_record(self.db.connection(), span)
            .unwrap()
            .unwrap()
            .effective_subject_id
    }

    fn device(&self) -> String {
        queries::list_devices(self.db.connection()).unwrap()[0]
            .id
            .clone()
    }

    fn play(&self, subject: SubjectRef, kind: ActivityKind, start: i64, end: i64) -> i64 {
        let conn = self.db.connection();
        let source = SourceId::new("test.import").unwrap();
        spans::ensure_source(conn, &source, SourceKind::ExternalImport, "Test").unwrap();
        let id = spans::resolve_subject(conn, &subject, NOW).unwrap();
        let span = ImportedSpan {
            source,
            external_id: format!("x{start}"),
            subject,
            kind,
            start_ms: start,
            end_ms: end,
            start_tz_offset_min: 0,
            end_tz_offset_min: 0,
            tracking: TrackingMethod::ImportedExact,
            confidence: Confidence::Exact,
            device: DeviceHint::Local,
            metadata: None,
        };
        assert!(spans::insert_imported_span(conn, &span, id, &self.device(), NOW).unwrap());
        conn.last_insert_rowid()
    }
}

fn episode() -> SubjectRef {
    SubjectRef::new(SubjectKind::TvEpisode, "show|1|1", "Pilot").with_parent(SubjectRef::new(
        SubjectKind::TvShow,
        "show",
        "Some Show",
    ))
}

#[test]
fn times_can_be_corrected_and_restored() {
    let mut db = Db::new();
    let id = db.play(episode(), ActivityKind::MediaPlayback, 10 * H, 11 * H);
    let set = |start_ms, end_ms| HistoryEdit::SetTimes {
        span_id: id,
        start_ms,
        end_ms,
    };
    let d = db.span(set(10 * H, 12 * H));
    assert_eq!(d.span.effective_end_utc_ms, Some(12 * H));
    assert_eq!(d.span.end_utc_ms, Some(11 * H), "the recorded end is kept");
    // Only the changed side is a correction.
    assert_eq!(d.correction.unwrap().corrected_start_utc_ms, None);

    for (s, e) in [(12 * H, 12 * H), (12 * H, 11 * H), (-1, H), (H, NOW + H)] {
        assert!(matches!(db.edit(set(s, e)), Err(Error::Invalid(_))));
    }
    let d = db.span(HistoryEdit::RestoreTimes { span_id: id });
    assert_eq!(d.span.effective_end_utc_ms, Some(11 * H));
    assert!(d.correction.is_none());
    assert_eq!(d.history_total, 2);
    let missing = HistoryEdit::RestoreTimes { span_id: 999 };
    assert!(matches!(db.edit(missing), Err(Error::NotFound(_))));
}

#[test]
fn a_sync_never_shows_an_entry_the_user_hid() {
    let mut db = Db::new();
    let id = db.play(episode(), ActivityKind::MediaPlayback, 10 * H, 11 * H);
    let source = SourceId::new("test.import").unwrap();
    let device = db.device();
    let item = MirrorItem {
        external_id: format!("x{}", 10 * H),
        subject: episode().into(),
        kind: ActivityKind::MediaPlayback,
        start_ms: 10 * H,
        end_ms: 11 * H,
        start_tz_offset_min: 0,
        end_tz_offset_min: 0,
        tracking: TrackingMethod::ImportedExact,
        confidence: Confidence::Exact,
        metadata: None,
    };
    let sync = |db: &mut Db, items: &[MirrorItem]| {
        let conn = db.db.connection();
        let plan = plan_mirror(conn, &source, items).unwrap();
        apply_mirror(conn, &source, &device, items, &plan, NOW).unwrap()
    };
    // The service dropped the play, the user hides it too, the play is back.
    assert_eq!(sync(&mut db, &[]).hidden, 1);
    db.span(HistoryEdit::SetHidden {
        span_id: id,
        hidden: true,
    });
    sync(&mut db, std::slice::from_ref(&item));
    let shown = SpanQuery {
        shown_only: true,
        ..SpanQuery::default()
    };
    assert!(db.list(shown.clone()).is_empty(), "still hidden");
    let d = db.span(HistoryEdit::SetHidden {
        span_id: id,
        hidden: false,
    });
    assert!(!d.span.excluded);
    assert_eq!(db.list(shown), [id]);
}

#[test]
fn search_finds_names_shows_and_renamed_items() {
    let mut db = Db::new();
    let ep = db.play(episode(), ActivityKind::MediaPlayback, 10 * H, 11 * H);
    let app = SubjectRef::application("code.exe", "Code").unwrap();
    let run = db.play(app.clone(), ActivityKind::AppRunning, 12 * H, 13 * H);
    let front = db.play(app, ActivityKind::AppForeground, 14 * H, 15 * H);
    let find = |db: &Db, search: &str, active_only| {
        db.list(SpanQuery {
            search: Some(search.into()),
            active_only,
            ..SpanQuery::default()
        })
    };
    assert_eq!(find(&db, "some sh", true), [ep]);
    assert_eq!(find(&db, "pilot", false), [ep]);
    assert_eq!(find(&db, "code", false), [front, run]);
    assert_eq!(find(&db, "code", true), [front]);
    assert!(find(&db, "%", false).is_empty(), "wildcards are plain text");

    let subject_id = db.subject_of(front);
    let rename = |name: Option<&str>| HistoryEdit::Rename {
        subject_id,
        name: name.map(Into::into),
    };
    db.edit(rename(Some("  Editor "))).unwrap();
    assert_eq!(find(&db, "editor", true), [front]);
    for bad in ["a\nb", "https://example.com/x?token=1", r"C:\Users\x"] {
        let refused = db.edit(rename(Some(bad)));
        assert!(matches!(refused, Err(Error::Invalid(_))), "{bad}");
    }
    db.edit(rename(None)).unwrap();
    assert_eq!(find(&db, "code", true), [front]);
}

#[test]
fn quick_switches_can_be_left_out() {
    let mut db = Db::new();
    let app = SubjectRef::application("code.exe", "Code").unwrap();
    let site = SubjectRef::website("example.com").unwrap();
    let front = ActivityKind::AppForeground;
    let pass = db.play(app.clone(), front, H, H + 4_999);
    let used = db.play(app.clone(), front, 2 * H, 2 * H + 5_000);
    let page = db.play(site, ActivityKind::WebActive, 3 * H, 3 * H + 1_000);
    // Only apps and websites in front: a short game or song is no switch.
    let run = db.play(app, ActivityKind::AppRunning, 4 * H, 4 * H + 1_000);
    let clip = db.play(episode(), ActivityKind::MediaPlayback, 5 * H, 5 * H + 1_000);
    let list = |db: &Db, skip_short| {
        db.list(SpanQuery {
            skip_short,
            ..SpanQuery::default()
        })
    };
    assert_eq!(list(&db, false), [clip, run, page, used, pass]);
    assert_eq!(list(&db, true), [clip, run, used]);
    // An entry the user shortened stays where they can find it.
    db.span(HistoryEdit::SetTimes {
        span_id: used,
        start_ms: 2 * H,
        end_ms: 2 * H + 1_000,
    });
    assert_eq!(list(&db, true), [clip, run, used]);
}

#[test]
fn own_activities_by_timer_and_by_hand() {
    let mut db = Db::new();
    let start = |name: &str| HistoryEdit::StartTimer { name: name.into() };
    let timer = db.span(start(" Board   games "));
    assert_eq!(timer.subject.display_name, "Board games");
    assert_eq!(timer.span.effective_end_utc_ms, None);
    assert_eq!(timer.span.kind, ActivityKind::Custom);
    // The same name in another case is the same activity.
    let twice = db.edit(start("board GAMES"));
    assert!(matches!(twice, Err(Error::Conflict(_))));
    let span_id = timer.span.id;
    let hide_running = db.edit(HistoryEdit::SetHidden {
        span_id,
        hidden: true,
    });
    assert!(matches!(hide_running, Err(Error::Conflict(_))));
    let stopped = db.span(HistoryEdit::StopTimer { span_id });
    assert_eq!(stopped.span.effective_end_utc_ms, Some(NOW));
    db.span(HistoryEdit::StopTimer { span_id }); // a second click is harmless

    let add = |name: &str, start_ms, end_ms| HistoryEdit::AddEntry {
        name: name.into(),
        start_ms,
        end_ms,
    };
    let entry = db.span(add("Board games", 20 * H, 22 * H));
    assert_eq!(entry.subject.id, timer.subject.id);
    assert_eq!(entry.span.tracking_method, TrackingMethod::Manual);
    assert_eq!(entry.span.start_tz_offset_min, 60);
    for bad in [
        add("", 0, H),
        add("x", 0, 25 * H),
        add("https://example.com/a", 0, H),
    ] {
        assert!(matches!(db.edit(bad), Err(Error::Invalid(_))));
    }
    // Only manual entries can be stopped by hand.
    let other = db.play(episode(), ActivityKind::MediaPlayback, 10 * H, 11 * H);
    let stop_other = db.edit(HistoryEdit::StopTimer { span_id: other });
    assert!(matches!(stop_other, Err(Error::NotFound(_))));
}

#[test]
fn categories_can_be_added_renamed_assigned_and_deleted() {
    let mut db = Db::new();
    let save = |category_id, name: &str| HistoryEdit::SaveCategory {
        category_id,
        name: name.into(),
    };
    let HistoryResult::Categories(all) = db.edit(save(None, "Hobbies")).unwrap() else {
        panic!("categories expected");
    };
    let id = all.iter().find(|c| c.name == "Hobbies").unwrap().id;
    let builtin = all.iter().find(|c| c.builtin).unwrap().id;
    let same_name = db.edit(save(None, "hobbies"));
    assert!(matches!(same_name, Err(Error::Conflict(_))));
    let address = db.edit(save(None, "https://example.com/x"));
    assert!(matches!(address, Err(Error::Invalid(_))));
    db.edit(save(Some(id), "Crafts")).unwrap();
    let span = db.play(episode(), ActivityKind::MediaPlayback, 10 * H, 11 * H);
    let subject_id = db.subject_of(span);
    let assign = |category_id| HistoryEdit::SetCategory {
        subject_id,
        category_id,
    };
    let category = |db: &Db| {
        queries::get_subject(db.db.connection(), subject_id)
            .unwrap()
            .unwrap()
            .category_id
    };
    db.edit(assign(Some(id))).unwrap();
    assert_eq!(category(&db), Some(id));
    let unknown = db.edit(assign(Some(9_999)));
    assert!(matches!(unknown, Err(Error::NotFound(_))));
    db.edit(HistoryEdit::DeleteCategory { category_id: id })
        .unwrap();
    assert_eq!(category(&db), None);
    let delete_builtin = db.edit(HistoryEdit::DeleteCategory {
        category_id: builtin,
    });
    assert!(matches!(delete_builtin, Err(Error::Conflict(_))));
}
