//! File imports (Feature 8a): batches, membership, re-import idempotence,
//! live-overlap skip, the other Spotify format, the mirror with its guard and
//! window, removal, and views that never enter a time total.

use twologit_core::query::{
    ImportCounts, ImportKind, ImportState, MediaDailyQuery, MediaType, MediaViewsDailyQuery,
    TotalsGroupBy, TotalsQuery,
};
use twologit_core::{
    ActivityKind, Confidence, EndReason, SourceId, SourceKind, SpanKey, SpanStart, SubjectKind,
    SubjectRef, TrackingMethod,
};
use twologit_storage::file_imports::{self as store, PlayItem, ViewItem};
use twologit_storage::{Database, Error, edits, media_queries, queries, spans};

const DAY: i64 = 86_400_000;
const M: i64 = 60_000;
/// 2026-11-27 00:00 UTC.
const D0: i64 = 20_784 * DAY;
const NOW: i64 = D0 + 30 * DAY;

fn db() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("2logit.db")).unwrap();
    (dir, db)
}

fn track(n: u32) -> SubjectRef {
    SubjectRef::new(
        SubjectKind::MusicTrack,
        format!("band|song {n}"),
        format!("Band - Song {n}"),
    )
    .with_parent(SubjectRef::new(SubjectKind::Artist, "band", "Band"))
}

fn play(kind: ImportKind, n: u32, start: i64) -> PlayItem {
    PlayItem {
        external_id: format!("{}{n:04}-{start}", store::id_prefix(kind)),
        subject: track(n),
        start_ms: start,
        end_ms: start + 3 * M,
        start_tz_offset_min: 60,
        end_tz_offset_min: 60,
        tracking: TrackingMethod::ImportedExact,
        confidence: Confidence::High,
        metadata: None,
    }
}

/// Plays 1..=n, one every 10 minutes from D0.
fn plays(kind: ImportKind, n: u32) -> Vec<PlayItem> {
    (1..=n)
        .map(|i| play(kind, i, D0 + i64::from(i) * 10 * M))
        .collect()
}

fn window(items: &[PlayItem]) -> (i64, i64) {
    (
        items.iter().map(|p| p.start_ms).min().unwrap(),
        items.iter().map(|p| p.end_ms).max().unwrap(),
    )
}

/// One whole import of a complete export: create, kind + window, one
/// batch, finish.
fn run(
    db: &mut Database,
    kind: ImportKind,
    items: &[PlayItem],
    win: (i64, i64),
) -> (store::BatchCounts, twologit_core::query::ImportRecord) {
    run_with(db, kind, items, win, true)
}

/// [`run`] with `mirror` false: a single file, add-only.
fn run_with(
    db: &mut Database,
    kind: ImportKind,
    items: &[PlayItem],
    win: (i64, i64),
    mirror: bool,
) -> (store::BatchCounts, twologit_core::query::ImportRecord) {
    let id = store::create_import(db.connection(), NOW).unwrap();
    store::set_kind_and_window(db.connection(), id, kind, win, mirror).unwrap();
    let newest = store::is_newest(db.connection(), id, kind, win.1).unwrap();
    let b = store::apply_play_batch(
        db.connection_mut(),
        id,
        kind,
        newest,
        items,
        &mut Default::default(),
        NOW,
    )
    .unwrap();
    let counts = ImportCounts {
        inserted: b.inserted,
        already_present: b.already_present,
        skipped_live: b.skipped_live,
        ..ImportCounts::default()
    };
    let rec = store::finish_import(db.connection_mut(), id, counts, NOW).unwrap();
    (b, rec)
}

fn count(db: &Database, sql: &str) -> i64 {
    db.connection().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn shown_spotify(db: &Database) -> i64 {
    count(
        db,
        "SELECT count(*) FROM activity_effective
         WHERE source_id = 'spotify.import' AND excluded = 0",
    )
}

#[test]
fn reimport_is_idempotent_and_one_import_runs_at_a_time() {
    let (_d, mut db) = db();
    let items = plays(ImportKind::SpotifyExtended, 5);
    let (b, rec) = run(&mut db, ImportKind::SpotifyExtended, &items, window(&items));
    assert_eq!((b.inserted, b.already_present), (5, 0));
    assert_eq!(rec.state, ImportState::Done);
    assert_eq!(rec.kind, Some(ImportKind::SpotifyExtended));
    // The same export again: nothing new, every play now in both imports.
    let (b, rec2) = run(&mut db, ImportKind::SpotifyExtended, &items, window(&items));
    assert_eq!((b.inserted, b.already_present), (0, 5));
    assert_eq!(rec2.counts.hidden, 0);
    assert_eq!(shown_spotify(&db), 5);
    assert_eq!(count(&db, "SELECT count(*) FROM file_import_spans"), 10);
    // The same id twice in one batch is stored once.
    let dup = vec![
        play(ImportKind::SpotifyExtended, 9, D0 + DAY),
        play(ImportKind::SpotifyExtended, 9, D0 + DAY),
    ];
    let (b, _) = run(&mut db, ImportKind::SpotifyExtended, &dup, window(&dup));
    assert_eq!((b.inserted, b.already_present), (1, 1));
    // A running import cannot be removed.
    let id = store::create_import(db.connection(), NOW).unwrap();
    assert!(matches!(
        store::remove_import(db.connection_mut(), id, NOW),
        Err(Error::Conflict(_))
    ));
    // A crash leaves it running: marked failed at the next start, or (if
    // that failed) when the next import is created, since the engine never
    // creates one while another is live.
    assert_eq!(store::fail_interrupted(db.connection(), NOW).unwrap(), 1);
    let stale = store::create_import(db.connection(), NOW).unwrap();
    let next = store::create_import(db.connection(), NOW).unwrap();
    assert_eq!(
        store::get_import(db.connection(), stale)
            .unwrap()
            .unwrap()
            .state,
        ImportState::Failed
    );
    store::end_import(
        db.connection(),
        next,
        ImportState::Cancelled,
        "x",
        &ImportCounts::default(),
        NOW,
    )
    .unwrap();
    let rec = store::get_import(db.connection(), id).unwrap().unwrap();
    assert_eq!(rec.state, ImportState::Failed);
    assert!(rec.message.unwrap().contains("stopped"));
    // Batches of a finished import are refused.
    assert!(matches!(
        store::apply_play_batch(
            db.connection_mut(),
            id,
            ImportKind::SpotifyExtended,
            true,
            &items,
            &mut Default::default(),
            NOW
        ),
        Err(Error::Conflict(_))
    ));
    let list = store::list_imports(db.connection()).unwrap();
    assert_eq!(list.len(), 6);
    assert!(list[0].id > list[1].id, "newest first");
}

#[test]
fn live_spans_win_and_the_other_format_is_recognised() {
    let (_d, mut db) = db();
    // Windows' media controls recorded song 2 live, and song 3 with two
    // artists ("Band, Guest") as Spotify's desktop app reports it.
    let live = SourceId::new("windows.media").unwrap();
    spans::ensure_source(db.connection(), &live, SourceKind::LocalObserver, "Media").unwrap();
    let device = db.device_id().to_owned();
    let three_live = SubjectRef::new(SubjectKind::MusicTrack, "band, guest|song 3", "x");
    for (local, subject, start) in [
        (1, track(2), D0 + 20 * M + 5_000),
        (2, three_live, D0 + 30 * M),
    ] {
        let sid = spans::resolve_subject(db.connection(), &subject, NOW).unwrap();
        let st = SpanStart::observed(
            SpanKey::new(live.clone(), local),
            subject,
            ActivityKind::MediaPlayback,
            start,
            60,
        );
        let span = spans::insert_open_span(db.connection(), &st, sid, &device, None, NOW).unwrap();
        spans::close_span(
            db.connection(),
            span,
            start + 3 * M,
            60,
            EndReason::Stopped,
            NOW,
        )
        .unwrap();
    }
    let items = plays(ImportKind::SpotifyExtended, 5);
    let (b, _) = run(&mut db, ImportKind::SpotifyExtended, &items, window(&items));
    assert_eq!((b.inserted, b.skipped_live), (3, 2));
    // The account-data export of the same plays (minute precision, shifted
    // by up to 30 s): recognised as the same plays, nothing new.
    let acc: Vec<PlayItem> = plays(ImportKind::SpotifyAccount, 5)
        .into_iter()
        .map(|mut p| {
            p.start_ms += 20_000;
            p.end_ms += 20_000;
            p.tracking = TrackingMethod::ImportedEstimated;
            p
        })
        .collect();
    let (b, rec) = run(&mut db, ImportKind::SpotifyAccount, &acc, window(&acc));
    assert_eq!((b.inserted, b.already_present, b.skipped_live), (0, 3, 2));
    assert_eq!(rec.counts.hidden, 0, "the other format is never hidden");
    assert_eq!(shown_spotify(&db), 3);
    // A play 2 minutes later is another play (a repeat).
    let repeat = vec![play(ImportKind::SpotifyAccount, 1, D0 + 10 * M + 3 * M)];
    let (b, _) = run(
        &mut db,
        ImportKind::SpotifyAccount,
        &repeat,
        window(&repeat),
    );
    assert_eq!(b.inserted, 1);
}

#[test]
fn mirror_hides_within_the_window_with_guard_accept_and_removal() {
    let (_d, mut db) = db();
    let all = plays(ImportKind::SpotifyExtended, 10);
    let (_, first) = run(&mut db, ImportKind::SpotifyExtended, &all, window(&all));
    // The user excluded play 9 themselves (kept excluded throughout).
    let nine: i64 = count(
        &db,
        "SELECT a.id FROM activity_spans a JOIN subjects s ON s.id = a.subject_id
         WHERE s.canonical_key = 'band|song 9'",
    );
    edits::set_span_excluded_on(db.connection(), nine, true, Some("mine"), None, NOW).unwrap();
    // A newer export without plays 2, 3, 4, 5, 9 (it covers the whole time):
    // more than 3 and more than 30 % -> held.
    let newer: Vec<PlayItem> = all
        .iter()
        .filter(|p| {
            ![2, 3, 4, 5, 9].contains(&p.subject.canonical_key[10..].parse::<u32>().unwrap())
        })
        .cloned()
        .collect();
    let win = (window(&all).0, window(&all).1 + DAY);
    let (_, held) = run(&mut db, ImportKind::SpotifyExtended, &newer, win);
    assert_eq!(held.state, ImportState::Guard);
    assert_eq!(
        held.counts.pending_hide, 5,
        "play 9 too (it stays excluded by the user)"
    );
    assert!(held.message.unwrap().contains("accept"));
    assert_eq!(shown_spotify(&db), 9);
    let done = store::accept_changes(db.connection_mut(), held.id, NOW).unwrap();
    assert_eq!((done.state, done.counts.hidden), (ImportState::Done, 5));
    assert_eq!(shown_spotify(&db), 5);
    assert!(matches!(
        store::accept_changes(db.connection_mut(), held.id, NOW),
        Err(Error::Conflict(_))
    ));
    // An older, narrower export hides nothing (and unhides nothing).
    let old = plays(ImportKind::SpotifyExtended, 2);
    let (b, rec) = run(&mut db, ImportKind::SpotifyExtended, &old, window(&old));
    assert_eq!((b.unhidden, rec.counts.hidden), (0, 0));
    assert!(rec.message.unwrap().contains("newer"));
    // Removing the newer import shows its hidden plays again; play 9 stays
    // excluded by the user, with the note.
    store::remove_import(db.connection_mut(), done.id, NOW).unwrap();
    assert_eq!(shown_spotify(&db), 9);
    let c = edits::span_correction(db.connection(), nine).unwrap();
    assert!(c.excluded);
    assert_eq!(c.note.as_deref(), Some("mine"));
    // Removing the first import deletes the plays only it contained (all
    // but 1 and 2, which the old export also has).
    let removed = store::remove_import(db.connection_mut(), first.id, NOW).unwrap();
    assert_eq!(removed.deleted, 8);
    assert_eq!(shown_spotify(&db), 2);
    assert_eq!(
        count(&db, "SELECT count(*) FROM span_corrections"),
        0,
        "cascade"
    );
    assert!(matches!(
        store::remove_import(db.connection_mut(), first.id, NOW),
        Err(Error::NotFound(_))
    ));
}

#[test]
fn a_newer_export_hides_a_few_and_shows_returning_plays() {
    let (_d, mut db) = db();
    let all = plays(ImportKind::SpotifyExtended, 20);
    run(&mut db, ImportKind::SpotifyExtended, &all, window(&all));
    // Plays outside the new file's window are never hidden (a one-year
    // export after a lifetime one): the window starts at play 5.
    let newer: Vec<PlayItem> = all[4..]
        .iter()
        .filter(|p| !p.subject.canonical_key.ends_with(" 7"))
        .cloned()
        .collect();
    let win = (newer[0].start_ms, newer.last().unwrap().end_ms);
    let (_, rec) = run(&mut db, ImportKind::SpotifyExtended, &newer, win);
    assert_eq!((rec.state, rec.counts.hidden), (ImportState::Done, 1));
    assert_eq!(shown_spotify(&db), 19);
    // The play comes back in an even newer export: shown again.
    let back = all[4..].to_vec();
    let win = (back[0].start_ms, back.last().unwrap().end_ms + M);
    let (b, rec) = run(&mut db, ImportKind::SpotifyExtended, &back, win);
    assert_eq!((b.unhidden, rec.counts.hidden), (1, 0));
    assert_eq!(shown_spotify(&db), 20);
}

fn view(n: u32, at: i64) -> ViewItem {
    ViewItem {
        external_id: format!("yt:{n:04}-{at}"),
        subject: SubjectRef::new(
            SubjectKind::Video,
            format!("video {n}"),
            format!("Video {n}"),
        ),
        viewed_ms: at,
        tz_offset_min: 60,
        channel: Some("Channel".into()),
    }
}

#[test]
fn views_are_counted_per_day_and_never_in_time_totals() {
    let (_d, mut db) = db();
    let views = vec![view(1, D0 + M), view(1, D0 + 5 * M), view(2, D0 + DAY + M)];
    let id = store::create_import(db.connection(), NOW).unwrap();
    store::set_kind_and_window(
        db.connection(),
        id,
        ImportKind::Youtube,
        (D0, D0 + DAY + M),
        true,
    )
    .unwrap();
    let b = store::apply_view_batch(
        db.connection_mut(),
        id,
        true,
        &views,
        &mut Default::default(),
        NOW,
    )
    .unwrap();
    assert_eq!(b.inserted, 3);
    // Hostile values are skipped, not stored.
    let mut bad = view(3, D0);
    bad.channel = Some("https://evil.example/x".into());
    let mut bad_id = view(4, D0);
    bad_id.external_id = "sx:wrong".into();
    let b = store::apply_view_batch(
        db.connection_mut(),
        id,
        true,
        &[bad, bad_id],
        &mut Default::default(),
        NOW,
    )
    .unwrap();
    assert_eq!(b.skipped_invalid, 2);
    store::finish_import(db.connection_mut(), id, ImportCounts::default(), NOW).unwrap();
    let q = MediaViewsDailyQuery {
        from_ms: D0,
        to_ms: D0 + 2 * DAY,
        subject_id: None,
        media_types: vec![],
    };
    let daily = media_queries::media_views_daily(db.connection(), &q).unwrap();
    assert_eq!(daily.rows.len(), 2);
    let first_day = daily
        .rows
        .iter()
        .find(|r| r.local_date == "2026-11-27")
        .unwrap();
    assert_eq!((first_day.view_count, first_day.item_count), (2, 1));
    assert_eq!(first_day.media_type, MediaType::Video);
    assert_eq!(first_day.services, ["youtube"]);
    assert_eq!(first_day.channels, ["Channel"]);
    // No time query sees them.
    let totals = queries::totals(
        db.connection(),
        &TotalsQuery {
            from_ms: D0 - DAY,
            to_ms: D0 + 3 * DAY,
            group_by: TotalsGroupBy::Subject,
            limit: 100,
        },
        NOW,
    )
    .unwrap();
    assert!(totals.rows.is_empty(), "{:?}", totals.rows);
    let media = media_queries::media_daily(
        db.connection(),
        &MediaDailyQuery {
            service: None,
            from_ms: D0 - DAY,
            to_ms: D0 + 3 * DAY,
            subject_id: None,
            media_types: vec![],
        },
        NOW,
    )
    .unwrap();
    assert!(media.rows.is_empty());
    // Re-import: nothing new; a newer export without the second view hides
    // it, and removing that export shows it again.
    let id2 = store::create_import(db.connection(), NOW).unwrap();
    store::set_kind_and_window(
        db.connection(),
        id2,
        ImportKind::Youtube,
        (D0, D0 + 2 * DAY),
        true,
    )
    .unwrap();
    let b = store::apply_view_batch(
        db.connection_mut(),
        id2,
        true,
        &views[..2],
        &mut Default::default(),
        NOW,
    )
    .unwrap();
    assert_eq!((b.inserted, b.already_present), (0, 2));
    let rec = store::finish_import(db.connection_mut(), id2, ImportCounts::default(), NOW).unwrap();
    assert_eq!(rec.counts.hidden, 1);
    let daily = media_queries::media_views_daily(db.connection(), &q).unwrap();
    assert_eq!(daily.rows.len(), 1);
    store::remove_import(db.connection_mut(), id2, NOW).unwrap();
    assert_eq!(
        media_queries::media_views_daily(db.connection(), &q)
            .unwrap()
            .rows
            .len(),
        2
    );
    // Excluding the subject hides its views.
    let sid: i64 = count(
        &db,
        "SELECT id FROM subjects WHERE canonical_key = 'video 1'",
    );
    edits::set_subject_excluded(db.connection(), sid, true, NOW).unwrap();
    assert_eq!(
        media_queries::media_views_daily(db.connection(), &q)
            .unwrap()
            .rows
            .len(),
        1
    );
    // Removing the only import deletes the views.
    let removed = store::remove_import(db.connection_mut(), id, NOW).unwrap();
    assert_eq!(removed.deleted, 3);
    assert_eq!(count(&db, "SELECT count(*) FROM media_views"), 0);
}

#[test]
fn podcasts_and_audiobooks_have_their_own_media_types() {
    let (_d, mut db) = db();
    let ep = SubjectRef::new(SubjectKind::PodcastEpisode, "pod|ep 1", "Ep 1")
        .with_parent(SubjectRef::new(SubjectKind::Podcast, "pod", "Pod"));
    let book = SubjectRef::new(SubjectKind::Audiobook, "a book", "A Book");
    let items = vec![
        PlayItem {
            subject: ep,
            ..play(ImportKind::SpotifyExtended, 1, D0 + M)
        },
        PlayItem {
            subject: book,
            metadata: Some(
                twologit_core::ProviderMetadata::new()
                    .with(twologit_core::MetaKey::ChapterTitle, "Chapter 3")
                    .unwrap(),
            ),
            ..play(ImportKind::SpotifyExtended, 2, D0 + 10 * M)
        },
    ];
    run(&mut db, ImportKind::SpotifyExtended, &items, window(&items));
    let daily = media_queries::media_daily(
        db.connection(),
        &MediaDailyQuery {
            service: None,
            from_ms: D0,
            to_ms: D0 + DAY,
            subject_id: None,
            media_types: vec![MediaType::Podcast, MediaType::Audiobook],
        },
        NOW,
    )
    .unwrap();
    let mut types: Vec<_> = daily
        .rows
        .iter()
        .map(|r| (r.media_type, r.name.clone()))
        .collect();
    types.sort();
    assert_eq!(
        types,
        [
            (MediaType::Podcast, "Pod".to_owned()),
            (MediaType::Audiobook, "A Book".to_owned())
        ]
    );
    assert_eq!(daily.rows[0].services, ["spotify"]);
    let book_id = daily
        .rows
        .iter()
        .find(|r| r.media_type == MediaType::Audiobook)
        .unwrap()
        .subject_id;
    let sessions = media_queries::media_sessions(
        db.connection(),
        &twologit_core::query::MediaSessionsQuery {
            service: None,
            subject_id: book_id,
            from_ms: D0,
            to_ms: D0 + DAY,
            limit: 10,
            offset: 0,
        },
        NOW,
    )
    .unwrap();
    assert_eq!(sessions.items[0].chapter.as_deref(), Some("Chapter 3"));
}

#[test]
fn large_imports_are_removed_in_steps() {
    let (_d, mut db) = db();
    let all = plays(ImportKind::SpotifyExtended, 10);
    let (_, a) = run(&mut db, ImportKind::SpotifyExtended, &all, window(&all));
    let (_, b) = run(
        &mut db,
        ImportKind::SpotifyExtended,
        &all[..4],
        window(&all),
    );
    // b hid plays 5..=10 (6 of 10: held), so nothing hidden yet; a's plays
    // 1..=4 are shared with b.
    assert_eq!(b.state, ImportState::Guard);
    let mut deleted = 0;
    let mut steps = 0;
    loop {
        let (n, more) = store::remove_import_chunk(db.connection_mut(), a.id, 3, NOW).unwrap();
        deleted += n;
        steps += 1;
        if !more {
            break;
        }
    }
    assert_eq!(
        (deleted, steps),
        (6, 3),
        "only the plays b does not contain"
    );
    let rest = store::remove_import(db.connection_mut(), a.id, NOW).unwrap();
    assert_eq!(rest.deleted, 0);
    assert_eq!(shown_spotify(&db), 4);
}

#[test]
fn single_files_only_add_and_large_hides_are_accepted_in_steps() {
    let (_d, mut db) = db();
    let all = plays(ImportKind::SpotifyExtended, 10);
    let (_, full) = run(&mut db, ImportKind::SpotifyExtended, &all, window(&all));
    assert!(full.mirror);
    // One file of a newer export (e.g. only Streaming_History_Audio_2024):
    // it covers a later window but lacks the other files' plays -> add-only.
    let mut part = all[..3].to_vec();
    part.push(play(ImportKind::SpotifyExtended, 11, D0 + 5 * DAY));
    let win = (window(&all).0, window(&all).1 + 5 * DAY + 4 * M);
    let (b, rec) = run_with(&mut db, ImportKind::SpotifyExtended, &part, win, false);
    assert_eq!(
        (b.inserted, rec.state, rec.counts.hidden),
        (1, ImportState::Done, 0)
    );
    assert!(!rec.mirror);
    assert!(rec.message.unwrap().contains("single history file"));
    assert_eq!(shown_spotify(&db), 11, "nothing hidden");
    // A later complete export still mirrors (the single file does not count
    // as newer): 8 of 11 missing -> guard; accepted in steps.
    let newer = vec![all[0].clone(), all[1].clone(), part[3].clone()];
    let (_, held) = run(&mut db, ImportKind::SpotifyExtended, &newer, win);
    assert_eq!(
        (held.state, held.counts.pending_hide),
        (ImportState::Guard, 8)
    );
    let (rec, more) = store::accept_changes_chunk(db.connection_mut(), held.id, 3, NOW).unwrap();
    assert!(more);
    assert_eq!(
        (rec.state, rec.counts.hidden, rec.counts.pending_hide),
        (ImportState::Guard, 3, 5)
    );
    let rec = store::accept_changes(db.connection_mut(), held.id, NOW).unwrap();
    assert_eq!(
        (rec.state, rec.counts.hidden, rec.counts.pending_hide),
        (ImportState::Done, 8, 0)
    );
    assert_eq!(shown_spotify(&db), 3);
    // Removal in steps shows them again first.
    loop {
        let (_, more) = store::remove_import_chunk(db.connection_mut(), held.id, 2, NOW).unwrap();
        if !more {
            break;
        }
    }
    store::remove_import(db.connection_mut(), held.id, NOW).unwrap();
    assert_eq!(shown_spotify(&db), 11);
}
