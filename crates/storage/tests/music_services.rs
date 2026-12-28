//! Music services (Feature 8b): accounts and secrets, the play batches with
//! their cursor / backfill position, and who wins for the same play across
//! live tracking on this PC (7a), the Spotify file import (8a), Spotify live
//! and Last.fm.

use twologit_core::query::{ImportCounts, ImportKind, MusicServiceKind};
use twologit_core::{
    ActivityKind, Confidence, EndReason, SourceId, SourceKind, SpanKey, SpanStart, SubjectKind,
    SubjectRef, TrackingMethod,
};
use twologit_storage::file_imports::{self as imports, PlayItem};
use twologit_storage::music_services::{
    self as store, Backfill, Configure, NewService, Progress, ServicePlay,
};
use twologit_storage::{Database, Error, spans};

const DAY: i64 = 86_400_000;
const M: i64 = 60_000;
const D0: i64 = 20_784 * DAY;
const NOW: i64 = D0 + 30 * DAY;
const CLIENT: &str = "0123456789ABCDEF0123456789abcdef";
const BLOB: &[u8] = &[7u8; 64];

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

fn play(prefix: &str, n: u32, start: i64, len: i64) -> ServicePlay {
    ServicePlay {
        external_id: format!("{prefix}:{start}:{n}"),
        subject: track(n),
        start_ms: start,
        end_ms: start + len,
        start_tz_offset_min: 60,
        end_tz_offset_min: 60,
        confidence: Confidence::Estimated,
        metadata: None,
    }
}

fn spotify(db: &mut Database) -> i64 {
    let id = store::add_service(
        db.connection_mut(),
        &NewService::Spotify { client_id: CLIENT },
        "Spotify",
        NOW,
    )
    .unwrap();
    store::set_signed_in(
        db.connection_mut(),
        id,
        CLIENT,
        "acct-1",
        Some("Me"),
        BLOB,
        NOW,
    )
    .unwrap();
    id
}

fn lastfm(db: &mut Database, user: &str) -> i64 {
    store::add_service(
        db.connection_mut(),
        &NewService::Lastfm {
            username: user,
            protected_key: BLOB,
        },
        "Last.fm",
        NOW,
    )
    .unwrap()
}

fn apply(db: &mut Database, id: i64, plays: &[ServicePlay]) -> store::PlayCounts {
    store::apply_plays(
        db.connection_mut(),
        id,
        plays,
        Progress::default(),
        &mut Default::default(),
        NOW,
    )
    .unwrap()
}

fn count(db: &Database, sql: &str) -> i64 {
    db.connection().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn shown(db: &Database, source: &str) -> i64 {
    db.connection()
        .query_row(
            "SELECT count(*) FROM activity_effective WHERE source_id = ?1 AND excluded = 0",
            [source],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn accounts_are_validated_and_secrets_kept_apart() {
    let (_d, mut db) = db();
    let bad = store::add_service(
        db.connection_mut(),
        &NewService::Spotify {
            client_id: "not-a-client-id",
        },
        "Spotify",
        NOW,
    );
    assert!(matches!(bad, Err(Error::Invalid(_))), "{bad:?}");
    let sp = spotify(&mut db);
    let row = store::get_service(db.connection(), sp).unwrap().unwrap();
    assert_eq!(row.kind, MusicServiceKind::Spotify);
    assert_eq!(
        row.client_id.as_deref(),
        Some(CLIENT.to_ascii_lowercase().as_str())
    );
    assert!(row.has_secret && row.status == "signed_in");
    // Another Spotify account on the same entry is refused.
    let other = store::set_signed_in(db.connection_mut(), sp, CLIENT, "acct-2", None, BLOB, NOW);
    assert!(matches!(other, Err(Error::Conflict(_))), "{other:?}");
    // A new Client ID signs out (tokens belong to the app that issued them).
    let row = store::configure(
        db.connection_mut(),
        sp,
        &Configure {
            client_id: Some("ffffffffffffffffffffffffffffffff"),
            ..Configure::default()
        },
        NOW,
    )
    .unwrap();
    assert!(!row.has_secret && row.status == "signed_out");
    let stale = store::set_signed_in(db.connection_mut(), sp, CLIENT, "acct-1", None, BLOB, NOW);
    assert!(matches!(stale, Err(Error::Conflict(_))));
    assert!(
        !store::get_service(db.connection(), sp)
            .unwrap()
            .unwrap()
            .has_secret
    );

    let lf = lastfm(&mut db, "Some_User");
    assert!(
        store::get_service(db.connection(), lf)
            .unwrap()
            .unwrap()
            .has_secret
    );
    let dup = store::add_service(
        db.connection_mut(),
        &NewService::Lastfm {
            username: "some_user",
            protected_key: BLOB,
        },
        "Again",
        NOW,
    );
    assert!(matches!(dup, Err(Error::Conflict(_))), "{dup:?}");
    for bad_user in ["a", "has space", "x/../y", "https://x"] {
        let r = store::add_service(
            db.connection_mut(),
            &NewService::Lastfm {
                username: bad_user,
                protected_key: BLOB,
            },
            "L",
            NOW,
        );
        assert!(matches!(r, Err(Error::Invalid(_))), "{bad_user}: {r:?}");
    }
    let tiny = store::add_service(
        db.connection_mut(),
        &NewService::Lastfm {
            username: "other",
            protected_key: &[1, 2, 3],
        },
        "L",
        NOW,
    );
    assert!(matches!(tiny, Err(Error::Invalid(_))));
    assert!(store::check_api_key("0123456789abcdef0123456789abcdef").is_ok());
    assert!(store::check_api_key("0123").is_err());
    // Refusal: kept, then forgotten.
    store::set_auth_failed(db.connection(), lf, false, "refused", NOW).unwrap();
    let row = store::get_service(db.connection(), lf).unwrap().unwrap();
    assert!(row.has_secret && row.status == "auth_failed");
    store::mark_signed_in(db.connection(), lf, NOW).unwrap();
    assert_eq!(
        store::get_service(db.connection(), lf)
            .unwrap()
            .unwrap()
            .status,
        "signed_in"
    );
    store::set_auth_failed(db.connection(), lf, true, "refused", NOW).unwrap();
    assert!(
        !store::get_service(db.connection(), lf)
            .unwrap()
            .unwrap()
            .has_secret
    );
    // Removing an account deletes its secret, keeps its plays.
    let sp2 = spotify_second(&mut db);
    apply(&mut db, sp2, &[play("spl", 1, D0, 3 * M)]);
    assert!(store::remove_service(db.connection(), sp2).unwrap());
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM music_service_secrets WHERE service_id NOT IN (SELECT id FROM music_services)"
        ),
        0
    );
    assert_eq!(shown(&db, &format!("spotify.live.{sp2}")), 1);
    let gone = store::apply_plays(
        db.connection_mut(),
        sp2,
        &[play("spl", 2, D0 + DAY, 3 * M)],
        Progress::default(),
        &mut Default::default(),
        NOW,
    );
    assert!(
        matches!(gone, Err(Error::NotFound(_))),
        "a removed account writes nothing"
    );
}

fn spotify_second(db: &mut Database) -> i64 {
    store::add_service(
        db.connection_mut(),
        &NewService::Spotify { client_id: CLIENT },
        "Second",
        NOW,
    )
    .unwrap()
}

#[test]
fn batches_are_idempotent_and_store_their_position() {
    let (_d, mut db) = db();
    let lf = lastfm(&mut db, "user1");
    let b = store::start_backfill(db.connection(), lf, NOW / 1000).unwrap();
    assert_eq!((b.to_s, b.page, b.done), (Some(NOW / 1000), 1, false));
    let row = store::get_service(db.connection(), lf).unwrap().unwrap();
    assert_eq!(
        row.cursor_utc_ms,
        Some(NOW / 1000 * 1000),
        "the cursor starts at the window"
    );
    let page: Vec<ServicePlay> = (1..=5)
        .map(|n| play("lfm", n, D0 + i64::from(n) * 10 * M, 3 * M))
        .collect();
    let next = Backfill {
        to_s: b.to_s,
        page: 2,
        pages: Some(9),
        next_ms: Some(D0 + 10 * M),
        done: false,
    };
    let c = store::apply_plays(
        db.connection_mut(),
        lf,
        &page,
        Progress {
            cursor_utc_ms: None,
            backfill: Some(next),
        },
        &mut Default::default(),
        NOW,
    )
    .unwrap();
    assert_eq!((c.inserted, c.already_present), (5, 0));
    assert!(c.bytes > 5 * store::ROW_OVERHEAD_BYTES);
    let row = store::get_service(db.connection(), lf).unwrap().unwrap();
    assert_eq!(row.backfill, next, "resumes at page 2");
    // The same page again (a restart before the position was stored).
    let c = apply(&mut db, lf, &page);
    assert_eq!((c.inserted, c.already_present), (0, 5));
    assert_eq!(
        store::play_count(db.connection(), MusicServiceKind::Lastfm, lf).unwrap(),
        5
    );
    // The cursor only moves forward.
    store::apply_plays(
        db.connection_mut(),
        lf,
        &[],
        Progress {
            cursor_utc_ms: Some(1),
            backfill: None,
        },
        &mut Default::default(),
        NOW,
    )
    .unwrap();
    assert_eq!(
        store::get_service(db.connection(), lf)
            .unwrap()
            .unwrap()
            .cursor_utc_ms,
        Some(NOW / 1000 * 1000)
    );
    // Stored-bytes estimate and the length cache.
    let bytes = store::lastfm_stored_bytes(db.connection()).unwrap();
    assert!(bytes >= 5 * store::ROW_OVERHEAD_BYTES, "{bytes}");
    store::put_track_length(db.connection(), "band|song 1", Some(200_000), NOW).unwrap();
    store::put_track_length(db.connection(), "band|song 2", None, NOW).unwrap();
    store::put_track_length(db.connection(), "band|song 3", Some(-5), NOW).unwrap();
    let got = store::track_lengths(
        db.connection(),
        &["band|song 1", "band|song 2", "band|song 3", "band|song 4"],
    )
    .unwrap();
    assert_eq!(got.get("band|song 1"), Some(&Some(200_000)));
    assert_eq!(got.get("band|song 2"), Some(&None));
    assert_eq!(
        got.get("band|song 3"),
        Some(&None),
        "implausible lengths are unknown"
    );
    assert!(!got.contains_key("band|song 4"));
    assert!(store::lastfm_stored_bytes(db.connection()).unwrap() > bytes);
}

fn live_span(db: &mut Database, subject: SubjectRef, start: i64, len: i64) {
    let live = SourceId::new("windows.media").unwrap();
    spans::ensure_source(db.connection(), &live, SourceKind::LocalObserver, "Media").unwrap();
    let device = db.device_id().to_owned();
    let sid = spans::resolve_subject(db.connection(), &subject, NOW).unwrap();
    let st = SpanStart::observed(
        SpanKey::new(live, start as u64),
        subject,
        ActivityKind::MediaPlayback,
        start,
        60,
    );
    let span = spans::insert_open_span(db.connection(), &st, sid, &device, None, NOW).unwrap();
    spans::close_span(
        db.connection(),
        span,
        start + len,
        60,
        EndReason::Stopped,
        NOW,
    )
    .unwrap();
}

#[test]
fn live_wins_then_spotify_then_lastfm() {
    let (_d, mut db) = db();
    let sp = spotify(&mut db);
    let lf = lastfm(&mut db, "user1");
    let lf2 = lastfm(&mut db, "user2");
    let (sp_src, lf_src) = (format!("spotify.live.{sp}"), format!("lastfm.{lf}"));
    // Song 1 was recorded live on this PC (Windows media controls, with the
    // artists as one string).
    live_span(
        &mut db,
        SubjectRef::new(SubjectKind::MusicTrack, "band, guest|song 1", "x"),
        D0,
        3 * M,
    );
    // Spotify live: song 1 (live wins), song 2, song 3.
    let c = apply(
        &mut db,
        sp,
        &[
            play("spl", 1, D0 + 10_000, 3 * M),
            play("spl", 2, D0 + 10 * M, 3 * M),
            play("spl", 3, D0 + 20 * M, 3 * M),
        ],
    );
    assert_eq!((c.inserted, c.skipped_live), (2, 1));
    // Last.fm: the same songs 1-3 (start times, estimated ends), and song 4.
    let c = apply(
        &mut db,
        lf,
        &[
            play("lfm", 1, D0 + 5_000, 4 * M),
            play("lfm", 2, D0 + 10 * M + 2_000, 4 * M),
            play("lfm", 3, D0 + 20 * M - 1_000, 2 * M),
            play("lfm", 4, D0 + 30 * M, 3 * M),
        ],
    );
    assert_eq!(
        (c.inserted, c.skipped_live, c.skipped_duplicate),
        (1, 1, 2),
        "Spotify's copies win; live wins"
    );
    // A second Last.fm account with the same scrobble: one copy.
    let c = apply(&mut db, lf2, &[play("lfm2", 4, D0 + 30 * M, 3 * M)]);
    assert_eq!((c.inserted, c.skipped_duplicate), (0, 1));
    // Last.fm first, Spotify later: the Spotify play replaces Last.fm's copy.
    let c = apply(&mut db, lf, &[play("lfm", 5, D0 + 40 * M, 4 * M)]);
    assert_eq!(c.inserted, 1);
    assert_eq!(shown(&db, &lf_src), 2);
    let c = apply(&mut db, sp, &[play("spl", 5, D0 + 40 * M + 3_000, 3 * M)]);
    assert_eq!((c.inserted, c.replaced), (1, 1));
    assert_eq!(shown(&db, &lf_src), 1, "Last.fm's song 5 is hidden");
    assert_eq!(shown(&db, &sp_src), 3);
    // Re-fetching that scrobble does not bring it back.
    let c = apply(&mut db, lf, &[play("lfm", 5, D0 + 40 * M, 4 * M)]);
    assert_eq!((c.inserted, c.already_present), (0, 1));
    assert_eq!(shown(&db, &lf_src), 1);
    // A repeat right after a play (touching, not overlapping) is another play.
    let c = apply(&mut db, lf, &[play("lfm", 4, D0 + 33 * M, 3 * M)]);
    assert_eq!(c.inserted, 1);
}

fn import(db: &mut Database, items: &[PlayItem]) -> (imports::BatchCounts, i64) {
    import_with_mirror(db, items, false)
}

fn import_with_mirror(
    db: &mut Database,
    items: &[PlayItem],
    mirror: bool,
) -> (imports::BatchCounts, i64) {
    let kind = ImportKind::SpotifyExtended;
    let id = imports::create_import(db.connection(), NOW).unwrap();
    let win = (
        items.iter().map(|p| p.start_ms).min().unwrap(),
        items.iter().map(|p| p.end_ms).max().unwrap(),
    );
    imports::set_kind_and_window(db.connection(), id, kind, win, mirror).unwrap();
    let b = imports::apply_play_batch(
        db.connection_mut(),
        id,
        kind,
        true,
        items,
        &mut Default::default(),
        NOW,
    )
    .unwrap();
    imports::finish_import(
        db.connection_mut(),
        id,
        ImportCounts {
            inserted: b.inserted,
            ..ImportCounts::default()
        },
        NOW,
    )
    .unwrap();
    (b, id)
}

fn import_play(n: u32, start: i64) -> PlayItem {
    PlayItem {
        external_id: format!("sx:{n:04}-{start}"),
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

#[test]
fn mirroring_and_removing_an_export_switches_the_visible_copy_once() {
    let (_d, mut db) = db();
    let lf = lastfm(&mut db, "user1");
    let sp = spotify(&mut db);
    let lf_src = format!("lastfm.{lf}");
    let sp_src = format!("spotify.live.{sp}");
    let before = import_play(1, D0);
    let middle = import_play(2, D0 + 10 * M);
    let after = import_play(3, D0 + 20 * M);
    import_with_mirror(&mut db, &[before.clone(), middle, after], true);
    apply(&mut db, lf, &[play("lfm", 2, D0 + 10 * M, 3 * M)]);
    apply(&mut db, sp, &[play("spl", 2, D0 + 10 * M, 3 * M)]);
    assert_eq!(
        (
            shown(&db, "spotify.import"),
            shown(&db, &sp_src),
            shown(&db, &lf_src)
        ),
        (3, 0, 0)
    );

    let (_, mirror) = import_with_mirror(&mut db, &[before, import_play(4, D0 + 30 * M)], true);
    assert_eq!(
        (
            shown(&db, "spotify.import"),
            shown(&db, &sp_src),
            shown(&db, &lf_src)
        ),
        (2, 1, 0)
    );

    imports::remove_import(db.connection_mut(), mirror, NOW).unwrap();
    assert_eq!(
        (
            shown(&db, "spotify.import"),
            shown(&db, &sp_src),
            shown(&db, &lf_src)
        ),
        (3, 0, 0)
    );
}

#[test]
fn restoring_an_export_suppresses_all_overlapping_spotify_live_plays() {
    restoring_an_export(false);
}

/// The copies are stored under the merged track, not under its target.
#[test]
fn restoring_an_export_finds_the_copies_of_a_merged_track() {
    restoring_an_export(true);
}

fn restoring_an_export(merged: bool) {
    let (_d, mut db) = db();
    let sp = spotify(&mut db);
    let sp_src = format!("spotify.live.{sp}");
    let before = import_play(1, D0);
    let mut middle = import_play(2, D0 + 10 * M);
    middle.end_ms = middle.start_ms + 6 * M;
    import_with_mirror(
        &mut db,
        &[before.clone(), middle, import_play(3, D0 + 20 * M)],
        true,
    );
    let (_, mirror) = import_with_mirror(&mut db, &[before, import_play(4, D0 + 30 * M)], true);
    apply(
        &mut db,
        sp,
        &[
            play("spl", 2, D0 + 10 * M, 3 * M),
            play("spl", 2, D0 + 13 * M, 3 * M),
        ],
    );
    assert_eq!(shown(&db, &sp_src), 2);
    if merged {
        let conn = db.connection();
        let track = count(
            &db,
            &format!("SELECT DISTINCT subject_id FROM activity_spans WHERE source_id = '{sp_src}'"),
        );
        let other = count(
            &db,
            &format!("SELECT min(id) FROM subjects WHERE kind = 'music_track' AND id <> {track}"),
        );
        twologit_storage::merges::merge(conn, track, other, NOW).unwrap();
    }

    imports::remove_import(db.connection_mut(), mirror, NOW).unwrap();
    assert_eq!(shown(&db, &sp_src), 0);
    assert_eq!(shown(&db, "spotify.import"), 3);
}

#[test]
fn the_spotify_file_import_and_the_services_do_not_duplicate() {
    let (_d, mut db) = db();
    let sp = spotify(&mut db);
    let lf = lastfm(&mut db, "user1");
    let lf_src = format!("lastfm.{lf}");
    // Spotify live has song 1; Last.fm has songs 2 and 3.
    apply(&mut db, sp, &[play("spl", 1, D0, 3 * M)]);
    apply(
        &mut db,
        lf,
        &[
            play("lfm", 2, D0 + 10 * M, 4 * M),
            play("lfm", 3, D0 + 20 * M, 4 * M),
        ],
    );
    // The export has songs 1-4: song 1 is already there (first stored of the
    // Spotify copies wins), songs 2-3 replace Last.fm's estimated copies.
    let items: Vec<PlayItem> = (1..=4)
        .map(|n| import_play(n, D0 + i64::from(n - 1) * 10 * M + 2_000))
        .collect();
    let (b, import_id) = import(&mut db, &items);
    assert_eq!(
        (b.inserted, b.already_present, b.replaced_lastfm),
        (3, 1, 2),
        "{b:?}"
    );
    assert_eq!(shown(&db, &lf_src), 0);
    assert_eq!(shown(&db, "spotify.import"), 3);
    // Spotify live / Last.fm arriving after the import: duplicates, stored
    // hidden (the import can be removed).
    let c = apply(&mut db, sp, &[play("spl", 4, D0 + 30 * M + 5_000, 3 * M)]);
    assert_eq!((c.inserted, c.skipped_duplicate), (0, 1));
    let c = apply(&mut db, lf, &[play("lfm", 4, D0 + 30 * M, 4 * M)]);
    assert_eq!((c.inserted, c.skipped_duplicate), (0, 1));
    let sp_src = format!("spotify.live.{sp}");
    assert_eq!(shown(&db, &sp_src), 1);
    assert_eq!(shown(&db, &lf_src), 0);
    // Removing the import shows Last.fm's copies of songs 2-3 and Spotify
    // live's song 4 again; Last.fm's song 4 stays hidden behind Spotify's.
    let removed = imports::remove_import(db.connection_mut(), import_id, NOW).unwrap();
    assert_eq!(removed.shown_again, 3);
    assert_eq!(shown(&db, &lf_src), 2);
    assert_eq!(shown(&db, &sp_src), 2);
    assert_eq!(shown(&db, "spotify.import"), 0);
    assert_eq!(count(&db, "SELECT count(*) FROM music_replaced"), 1);
}

/// Review finding 1: a Last.fm copy hidden by an older export must stay
/// hidden when that export is removed while a newer export still has the
/// play.
#[test]
fn removing_an_older_import_keeps_lastfm_hidden_while_another_has_the_play() {
    let (_d, mut db) = db();
    let lf = lastfm(&mut db, "user1");
    let lf_src = format!("lastfm.{lf}");
    apply(&mut db, lf, &[play("lfm", 2, D0 + 10 * M, 4 * M)]);
    let items = vec![import_play(2, D0 + 10 * M + 2_000)];
    let (b1, x) = import(&mut db, &items);
    assert_eq!(b1.replaced_lastfm, 1);
    let (b2, y) = import(&mut db, &items);
    assert_eq!(b2.already_present, 1);
    let removed = imports::remove_import(db.connection_mut(), x, NOW).unwrap();
    assert_eq!(removed.shown_again, 0);
    assert_eq!(shown(&db, "spotify.import"), 1);
    assert_eq!(shown(&db, &lf_src), 0, "the play is not counted twice");
    // Removing the last export that has it shows Last.fm's copy again.
    let removed = imports::remove_import(db.connection_mut(), y, NOW).unwrap();
    assert_eq!(removed.shown_again, 1);
    assert_eq!((shown(&db, "spotify.import"), shown(&db, &lf_src)), (0, 1));
}

#[test]
fn removing_an_export_restores_only_one_of_two_lastfm_accounts() {
    let (_d, mut db) = db();
    let first = lastfm(&mut db, "user1");
    let second = lastfm(&mut db, "user2");
    let (_, import) = import(&mut db, &[import_play(2, D0)]);
    apply(&mut db, first, &[play("lfm1", 2, D0, 3 * M)]);
    apply(&mut db, second, &[play("lfm2", 2, D0, 3 * M)]);

    let removed = imports::remove_import(db.connection_mut(), import, NOW).unwrap();
    assert_eq!(removed.shown_again, 1);
    assert_eq!(shown(&db, &format!("lastfm.{first}")), 1);
    assert_eq!(shown(&db, &format!("lastfm.{second}")), 0);
}

#[test]
fn a_restored_spotify_play_replaces_lastfm_even_when_the_export_did_not_overlap_it() {
    let (_d, mut db) = db();
    let sp = spotify(&mut db);
    let lf = lastfm(&mut db, "user1");
    let sp_src = format!("spotify.live.{sp}");
    let lf_src = format!("lastfm.{lf}");
    let (_, export) = import(&mut db, &[import_play(2, D0)]);
    apply(&mut db, lf, &[play("lfm", 2, D0 + 3 * M, 3 * M)]);
    apply(&mut db, sp, &[play("spl", 2, D0 + M, 4 * M)]);
    assert_eq!((shown(&db, &sp_src), shown(&db, &lf_src)), (0, 1));

    imports::remove_import(db.connection_mut(), export, NOW).unwrap();
    assert_eq!((shown(&db, &sp_src), shown(&db, &lf_src)), (1, 0));
}

/// Review nit 3: a Spotify live play that arrives after an export with the
/// same play is kept (hidden) and shown again when the export is removed.
#[test]
fn spotify_live_seen_after_an_import_returns_when_the_import_is_removed() {
    let (_d, mut db) = db();
    let sp = spotify(&mut db);
    let sp_src = format!("spotify.live.{sp}");
    let (_b, x) = import(&mut db, &[import_play(2, D0 + 10 * M + 2_000)]);
    let c = apply(&mut db, sp, &[play("spl", 2, D0 + 10 * M + 5_000, 3 * M)]);
    assert_eq!((c.inserted, c.skipped_duplicate), (0, 1));
    assert_eq!(shown(&db, &sp_src), 0);
    // A re-read of the same play changes nothing.
    let c = apply(&mut db, sp, &[play("spl", 2, D0 + 10 * M + 5_000, 3 * M)]);
    assert_eq!(c.already_present, 1);
    imports::remove_import(db.connection_mut(), x, NOW).unwrap();
    assert_eq!(shown(&db, &sp_src), 1, "the live play is not lost");
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM activity_effective WHERE excluded = 0"
        ),
        1
    );
    // A user exclusion made while it was hidden is kept.
    let (_b, x) = import(&mut db, &[import_play(3, D0 + 20 * M)]);
    apply(&mut db, sp, &[play("spl", 3, D0 + 20 * M + 1_000, 3 * M)]);
    let hidden: i64 = db
        .connection()
        .query_row("SELECT span_id FROM music_replaced", [], |r| r.get(0))
        .unwrap();
    db.connection()
        .execute(
            "UPDATE import_hidden SET excluded_by_import = 0 WHERE span_id = ?1",
            [hidden],
        )
        .unwrap();
    imports::remove_import(db.connection_mut(), x, NOW).unwrap();
    assert_eq!(shown(&db, &sp_src), 1, "the user's own exclusion stays");
}
