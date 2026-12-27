//! Song covers (migration 0008): upgrade from version 7, the size cap with
//! oldest-first eviction, the Spotify refusal and exclusion.

use rusqlite::Connection;
use twologit_core::cover::{CoverMime, CoverRelease, MAX_COVER_BYTES};
use twologit_storage::song_covers::{self, NewCover, SaveOutcome};
use twologit_storage::{Database, edits};

const NOW: i64 = 1_800_000_000_000;

fn jpeg(seed: u8, len: usize) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.resize(len, seed);
    v
}

fn subject(conn: &Connection, kind: &str, key: &str, parent: Option<i64>) -> i64 {
    let n: i64 = conn
        .query_row("SELECT count(*) FROM subjects", [], |r| r.get(0))
        .unwrap();
    conn.execute(
        "INSERT INTO subjects (uuid, kind, canonical_key, detected_name, parent_subject_id,
                               created_utc_ms, updated_utc_ms)
         VALUES (printf('00000000-0000-4000-8000-%012d', ?1), ?2, ?3, ?3, ?4, 0, 0)",
        rusqlite::params![n + 1, kind, key, parent],
    )
    .unwrap();
    conn.last_insert_rowid()
}

fn digest(data: &[u8]) -> Vec<u8> {
    use std::hash::{Hash, Hasher};
    (0u8..4)
        .flat_map(|salt| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (salt, data).hash(&mut h);
            h.finish().to_le_bytes()
        })
        .collect()
}

fn release(key: &str, album: Option<&str>) -> CoverRelease {
    CoverRelease {
        album: album.map(str::to_owned),
        album_artist: None,
        artist: key.split('|').next().map(str::to_owned),
    }
}

fn save_as(
    conn: &mut Connection,
    key: &str,
    app: &str,
    data: &[u8],
    album: Option<&str>,
    now: i64,
    cap: i64,
) -> twologit_storage::Result<SaveOutcome> {
    let d = digest(data);
    song_covers::save(
        conn,
        NewCover {
            key,
            app_key: app,
            data,
            digest: &d,
            release: &release(key, album),
        },
        now,
        cap,
    )
}

fn save(
    conn: &mut Connection,
    key: &str,
    app: &str,
    data: &[u8],
    now: i64,
    cap: i64,
) -> twologit_storage::Result<SaveOutcome> {
    save_as(conn, key, app, data, Some("Album"), now, cap)
}

fn db() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(&dir.path().join("2logit.db")).unwrap();
    (dir, db)
}

#[test]
fn a_version_7_database_upgrades_to_8_and_keeps_its_data() {
    use twologit_storage::migrations::{self, MIGRATIONS};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("2logit.db");
    {
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(
            migrations::migrate_with(&mut conn, &MIGRATIONS[..7]).unwrap(),
            7
        );
        let artist = subject(&conn, "artist", "band", None);
        subject(&conn, "music_track", "band|song", Some(artist));
    }
    let mut db = Database::open(&path).unwrap();
    assert_eq!(db.schema_version(), 8);
    assert_eq!(migrations::latest_version(), 8);
    let conn = db.connection_mut();
    let kept: i64 = conn
        .query_row("SELECT count(*) FROM subjects", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 2);
    let saved = save(
        conn,
        "band|song",
        "foobar2000.exe",
        &jpeg(1, 100),
        NOW,
        song_covers::TOTAL_CAP_BYTES,
    )
    .unwrap();
    assert!(matches!(saved, SaveOutcome::Saved { .. }), "{saved:?}");
    let strict: String = conn
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = 'song_covers'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(strict.trim_end().ends_with("STRICT"), "{strict}");
}

#[test]
fn covers_are_checked_kept_once_and_deleted_with_their_subject() {
    let (_d, mut db) = db();
    let conn = db.connection_mut();
    let artist = subject(conn, "artist", "band", None);
    let track = subject(conn, "music_track", "band|song", Some(artist));
    subject(conn, "video", "clip", None);
    let cap = song_covers::TOTAL_CAP_BYTES;
    // Not a track, unknown track, not an image, too large.
    assert_eq!(
        save(conn, "clip", "aimp.exe", &jpeg(1, 100), NOW, cap).unwrap(),
        SaveOutcome::NotEligible
    );
    assert_eq!(
        save(conn, "band|other", "aimp.exe", &jpeg(1, 100), NOW, cap).unwrap(),
        SaveOutcome::NotEligible
    );
    assert!(save(conn, "band|song", "aimp.exe", b"GIF89a.........", NOW, cap).is_err());
    assert!(
        save(
            conn,
            "band|song",
            "aimp.exe",
            &jpeg(1, MAX_COVER_BYTES + 1),
            NOW,
            cap
        )
        .is_err()
    );
    let first = jpeg(1, 200);
    assert!(matches!(
        save(conn, "band|song", "aimp.exe", &first, NOW, cap).unwrap(),
        SaveOutcome::Saved { subject_id, .. } if subject_id == track
    ));
    // A second capture never replaces the first.
    assert_eq!(
        save(conn, "band|song", "aimp.exe", &jpeg(2, 300), NOW + 1, cap).unwrap(),
        SaveOutcome::AlreadyStored
    );
    let c = song_covers::cover(conn, track).unwrap().unwrap();
    assert_eq!((c.mime, c.data), (CoverMime::Jpeg, first));
    assert_eq!(song_covers::stored_keys(conn).unwrap(), ["band|song"]);
    // The database itself refuses bytes that are not an image or too large,
    // and any Spotify app key.
    for (mime, data, app) in [
        ("image/gif", jpeg(1, 100), "aimp.exe"),
        ("image/jpeg", vec![1u8; 4], "aimp.exe"),
        ("image/jpeg", jpeg(1, MAX_COVER_BYTES + 1), "aimp.exe"),
        ("image/jpeg", jpeg(1, 100), "spotify.exe"),
        ("image/jpeg", jpeg(1, 100), "Spotify.exe"),
        (
            "image/jpeg",
            jpeg(1, 100),
            "spotifyab.spotifymusic_zpdnekdrzrea0!spotify",
        ),
        ("image/jpeg", jpeg(1, 100), "SpotifyLauncher.exe"),
        ("image/jpeg", jpeg(1, 100), "com.example.myspotify!app"),
    ] {
        let other = subject(
            conn,
            "music_track",
            &format!("x|{app}{mime}{}", data.len()),
            None,
        );
        assert!(
            conn.execute(
                "INSERT INTO song_covers (subject_id, mime, data, digest, app_key, captured_utc_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)",
                rusqlite::params![other, mime, data, digest(&data), app],
            )
            .is_err(),
            "{mime} {app} {}",
            data.len()
        );
    }
    // ON DELETE CASCADE.
    conn.execute("DELETE FROM subjects WHERE id = ?1", [track])
        .unwrap();
    assert_eq!(song_covers::usage(conn).unwrap(), (0, 0));
}

#[test]
fn the_size_cap_deletes_the_oldest_covers_first() {
    let (_d, mut db) = db();
    let conn = db.connection_mut();
    for i in 0..5 {
        subject(conn, "music_track", &format!("a|t{i}"), None);
    }
    let cap = 3 * 1000;
    let mut evicted_all = Vec::new();
    for i in 0..5 {
        match save(
            conn,
            &format!("a|t{i}"),
            "aimp.exe",
            &jpeg(i as u8, 1000),
            NOW + i,
            cap,
        )
        .unwrap()
        {
            SaveOutcome::Saved { evicted, .. } => evicted_all.extend(evicted),
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(evicted_all, ["a|t0", "a|t1"]);
    let mut keys = song_covers::stored_keys(conn).unwrap();
    keys.sort();
    assert_eq!(keys, ["a|t2", "a|t3", "a|t4"]);
    assert_eq!(song_covers::usage(conn).unwrap(), (3, 3000));
    assert!(song_covers::has_key(conn, "a|t4").unwrap());
    assert!(!song_covers::has_key(conn, "a|t0").unwrap());
    // The clock went backwards: the cover just stored is still kept.
    subject(conn, "music_track", "a|late", None);
    match save(
        conn,
        "a|late",
        "aimp.exe",
        &jpeg(9, 1000),
        NOW - 60_000,
        cap,
    )
    .unwrap()
    {
        SaveOutcome::Saved { evicted, .. } => assert_eq!(evicted, ["a|t2"]),
        other => panic!("{other:?}"),
    }
    assert!(song_covers::has_key(conn, "a|late").unwrap());
    assert_eq!(song_covers::delete_all(conn).unwrap(), 3);
}

#[test]
fn excluding_a_track_an_artist_or_the_app_hides_and_deletes_its_covers() {
    let (_d, mut db) = db();
    let conn = db.connection_mut();
    let cap = song_covers::TOTAL_CAP_BYTES;
    let artist = subject(conn, "artist", "band", None);
    let t1 = subject(conn, "music_track", "band|one", Some(artist));
    let t2 = subject(conn, "music_track", "band|two", Some(artist));
    let t3 = subject(conn, "music_track", "solo|three", None);
    let app = subject(conn, "application", "musicbee.exe", None);
    for key in ["band|one", "band|two"] {
        save(conn, key, "aimp.exe", &jpeg(1, 100), NOW, cap).unwrap();
    }
    save(conn, "solo|three", "musicbee.exe", &jpeg(3, 100), NOW, cap).unwrap();
    assert_eq!(song_covers::usage(conn).unwrap().0, 3);

    // Hidden at once, even before anything is deleted.
    conn.execute("UPDATE subjects SET excluded = 1 WHERE id = ?1", [t1])
        .unwrap();
    assert_eq!(song_covers::cover(conn, t1).unwrap(), None);
    assert!(!song_covers::eligible_subject(conn, t1, None).unwrap());
    conn.execute("UPDATE subjects SET excluded = 0 WHERE id = ?1", [t1])
        .unwrap();
    assert!(song_covers::cover(conn, t1).unwrap().is_some());

    // Excluding the artist deletes its tracks' covers and blocks new ones.
    edits::set_subject_excluded(conn, artist, true, NOW).unwrap();
    assert_eq!(song_covers::cover(conn, t1).unwrap(), None);
    assert_eq!(song_covers::cover(conn, t2).unwrap(), None);
    assert_eq!(song_covers::usage(conn).unwrap().0, 1);
    assert_eq!(
        save(conn, "band|one", "aimp.exe", &jpeg(1, 100), NOW, cap).unwrap(),
        SaveOutcome::NotEligible
    );
    edits::set_subject_excluded(conn, artist, false, NOW).unwrap();
    assert!(song_covers::eligible_subject(conn, t1, Some("aimp.exe")).unwrap());

    // Excluding the app deletes what was captured from it.
    assert!(song_covers::cover(conn, t3).unwrap().is_some());
    edits::set_subject_excluded(conn, app, true, NOW).unwrap();
    assert_eq!(song_covers::cover(conn, t3).unwrap(), None);
    assert_eq!(song_covers::usage(conn).unwrap().0, 0);
    assert!(!song_covers::eligible_subject(conn, t3, Some("musicbee.exe")).unwrap());
    assert_eq!(
        save(conn, "solo|three", "musicbee.exe", &jpeg(3, 100), NOW, cap).unwrap(),
        SaveOutcome::NotEligible
    );

    // Excluding the track itself.
    save(conn, "solo|three", "aimp.exe", &jpeg(3, 100), NOW, cap).unwrap();
    edits::set_subject_excluded(conn, t3, true, NOW).unwrap();
    assert_eq!(song_covers::usage(conn).unwrap().0, 0);
}

#[test]
fn an_image_kept_for_another_track_is_refused_unless_it_is_the_same_release() {
    let (_d, mut db) = db();
    let conn = db.connection_mut();
    let cap = song_covers::TOTAL_CAP_BYTES;
    for key in [
        "band|one",
        "band|two",
        "band|three",
        "other|four",
        "band|five",
    ] {
        subject(conn, "music_track", key, None);
    }
    let art = jpeg(1, 300);
    assert!(matches!(
        save_as(conn, "band|one", "aimp.exe", &art, Some("First"), NOW, cap).unwrap(),
        SaveOutcome::Saved { .. }
    ));
    // Another album, another artist, no album: the previous track's art.
    assert_eq!(
        save_as(conn, "band|two", "aimp.exe", &art, Some("Second"), NOW, cap).unwrap(),
        SaveOutcome::ImageOfAnotherTrack
    );
    assert_eq!(
        save_as(
            conn,
            "other|four",
            "aimp.exe",
            &art,
            Some("First"),
            NOW,
            cap
        )
        .unwrap(),
        SaveOutcome::ImageOfAnotherTrack
    );
    assert_eq!(
        save_as(conn, "band|five", "aimp.exe", &art, None, NOW, cap).unwrap(),
        SaveOutcome::ImageOfAnotherTrack
    );
    // The same album of the same artist may share it.
    assert!(matches!(
        save_as(
            conn,
            "band|three",
            "aimp.exe",
            &art,
            Some("first"),
            NOW,
            cap
        )
        .unwrap(),
        SaveOutcome::Saved { .. }
    ));
    // Each cover remembers its album; the index carries digests, no bytes.
    let one = conn
        .query_row(
            "SELECT id FROM subjects WHERE canonical_key = 'band|one'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        song_covers::cover(conn, one)
            .unwrap()
            .unwrap()
            .album
            .as_deref(),
        Some("First")
    );
    let mut index = song_covers::stored_index(conn).unwrap();
    index.sort_by(|a, b| a.key.cmp(&b.key));
    assert_eq!(index.len(), 2);
    assert_eq!(index[0].digest, digest(&art));
    assert_eq!(index[0].release, release("band|one", Some("First")));
    // A wrong digest length is refused.
    assert!(
        song_covers::save(
            conn,
            NewCover {
                key: "band|two",
                app_key: "aimp.exe",
                data: &jpeg(2, 300),
                digest: &[0; 8],
                release: &CoverRelease::default(),
            },
            NOW,
            cap,
        )
        .is_err()
    );
}

/// Whether any file of the database contains `needle`.
fn on_disk(dir: &std::path::Path, needle: &[u8]) -> bool {
    std::fs::read_dir(dir).unwrap().any(|e| {
        let bytes = std::fs::read(e.unwrap().path()).unwrap_or_default();
        bytes.windows(needle.len()).any(|w| w == needle)
    })
}

#[test]
fn deleted_covers_do_not_linger_in_the_database_files() {
    let (dir, mut db) = db();
    let conn = db.connection_mut();
    let cap = song_covers::TOTAL_CAP_BYTES;
    let mut marked = jpeg(0, 20_000);
    let needle: Vec<u8> = (0..64u8).map(|i| i.wrapping_mul(37) ^ 0x5A).collect();
    marked[100..164].copy_from_slice(&needle);
    let track = subject(conn, "music_track", "band|one", None);
    save(conn, "band|one", "aimp.exe", &marked, NOW, cap).unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    assert!(on_disk(dir.path(), &needle), "stored (the scan works)");
    assert_eq!(song_covers::delete_all(conn).unwrap(), 1);
    assert!(
        !on_disk(dir.path(), &needle),
        "overwritten and the WAL truncated"
    );
    let secure: i64 = conn
        .pragma_query_value(None, "secure_delete", |r| r.get(0))
        .unwrap();
    assert_eq!(secure, 0, "restored for other deletes");

    // Exclusion deletes securely too, in one savepoint with the update.
    save(conn, "band|one", "aimp.exe", &marked, NOW, cap).unwrap();
    edits::set_subject_excluded(conn, track, true, NOW).unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    assert!(!on_disk(dir.path(), &needle));
    // A failed exclusion changes nothing.
    assert!(edits::set_subject_excluded(conn, 999_999, true, NOW).is_err());
    let tx = conn.unchecked_transaction().unwrap();
    edits::set_subject_excluded(&tx, track, false, NOW).unwrap();
    tx.rollback().unwrap();
    let excluded: bool = conn
        .query_row(
            "SELECT excluded FROM subjects WHERE id = ?1",
            [track],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        excluded,
        "works inside a caller's transaction and rolls back with it"
    );
}

#[test]
fn a_failed_commit_of_an_exclusion_leaves_no_transaction_open() {
    let (_d, mut db) = db();
    let conn = db.connection_mut();
    let track = subject(conn, "music_track", "band|one", None);
    // Make the final RELEASE (the commit) fail: a deferred foreign key
    // violation created by a trigger during the update.
    conn.execute_batch(&format!(
        "CREATE TEMP TRIGGER orphan AFTER UPDATE OF excluded ON subjects BEGIN
             INSERT INTO song_covers (subject_id, mime, data, digest, app_key, captured_utc_ms)
             VALUES (999999, 'image/jpeg', x'{}', zeroblob(32), 'aimp.exe', 0);
         END;
         PRAGMA defer_foreign_keys = ON;",
        jpeg(1, 64)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    ))
    .unwrap();
    assert!(edits::set_subject_excluded(conn, track, true, NOW).is_err());
    assert!(conn.is_autocommit(), "rolled back, nothing left open");
    let excluded: bool = conn
        .query_row(
            "SELECT excluded FROM subjects WHERE id = ?1",
            [track],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!excluded);
    conn.execute_batch("DROP TRIGGER orphan").unwrap();
    edits::set_subject_excluded(conn, track, true, NOW).unwrap();
}

#[test]
fn featured_artists_on_one_album_may_share_an_image_other_artists_may_not() {
    let (_d, mut db) = db();
    let conn = db.connection_mut();
    let cap = song_covers::TOTAL_CAP_BYTES;
    let art = jpeg(4, 300);
    let save_rel = |conn: &mut Connection, key: &str, rel: CoverRelease| {
        subject(conn, "music_track", key, None);
        let d = digest(&art);
        song_covers::save(
            conn,
            NewCover {
                key,
                app_key: "chrome.exe",
                data: &art,
                digest: &d,
                release: &rel,
            },
            NOW,
            cap,
        )
        .unwrap()
    };
    let rel = |album: &str, album_artist: Option<&str>, artist: &str| CoverRelease {
        album: Some(album.into()),
        album_artist: album_artist.map(str::to_owned),
        artist: Some(artist.into()),
    };
    assert!(matches!(
        save_rel(conn, "band|one", rel("Album", None, "band")),
        SaveOutcome::Saved { .. }
    ));
    for (key, r) in [
        (
            "band feat. guest|two",
            rel("Album", None, "band feat. guest"),
        ),
        ("band, guest|three", rel("Album", None, "band, guest")),
        ("band|four", rel("Album", Some("band"), "band")),
    ] {
        assert!(
            matches!(save_rel(conn, key, r), SaveOutcome::Saved { .. }),
            "{key}"
        );
    }
    for (key, r) in [
        ("other|five", rel("Album", None, "other")),
        ("band|six", rel("Greatest Hits", None, "band")),
        ("band|seven", rel("Album", Some("various artists"), "band")),
    ] {
        assert_eq!(
            save_rel(conn, key, r),
            SaveOutcome::ImageOfAnotherTrack,
            "{key}"
        );
    }
}

#[test]
fn generic_pictures_are_remembered_bounded_and_their_covers_deleted() {
    let (_d, mut db) = db();
    let conn = db.connection_mut();
    let cap = song_covers::TOTAL_CAP_BYTES;
    subject(conn, "music_track", "band|one", None);
    subject(conn, "music_track", "band|two", None);
    let placeholder = jpeg(7, 500);
    save(conn, "band|one", "chrome.exe", &placeholder, NOW, cap).unwrap();
    let gone = song_covers::mark_generic(conn, &digest(&placeholder), "chrome.exe", NOW).unwrap();
    assert_eq!(gone, ["band|one"]);
    assert_eq!(song_covers::usage(conn).unwrap().0, 0);
    assert_eq!(
        save(conn, "band|two", "chrome.exe", &placeholder, NOW, cap).unwrap(),
        SaveOutcome::GenericImage
    );
    // At most MAX_GENERIC digests, the oldest dropped.
    for i in 0..(song_covers::MAX_GENERIC + 5) {
        let d = digest(&i.to_le_bytes());
        song_covers::mark_generic(conn, &d, "chrome.exe", NOW + 1 + i).unwrap();
    }
    let all = song_covers::generic_digests(conn, NOW + 1000).unwrap();
    assert_eq!(all.len() as i64, song_covers::MAX_GENERIC);
    assert!(
        !song_covers::is_generic(conn, &digest(&placeholder), NOW + 1000).unwrap(),
        "oldest dropped"
    );
    assert!(song_covers::mark_generic(conn, &[0; 4], "x", NOW).is_err());
}
