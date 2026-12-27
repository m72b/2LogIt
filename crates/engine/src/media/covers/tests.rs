//! Song covers: capture against fake sessions (race, bounds, types, hung
//! app), storage through a real writer and reader (Spotify in memory only,
//! proven by scanning the database files), the setting, exclusion and the
//! answer's size bound.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use twologit_core::cover::{CoverMime, CoverRelease, MAX_COVER_BYTES};
use twologit_core::query::{SongCoverSource, SongCoversQuery};
use twologit_core::{SubjectKind, SubjectRef};
use twologit_ipc::{DataQuery, MAX_FRAME_LEN, Response};
use twologit_storage::{Database, UtcClock, WriterConfig, WriterHandle, edits, song_covers};

use super::super::classify::{ReportedType, SessionMedia};
use super::super::tracker::{CoverRequest, PlayStatus, SessionInfo};
use super::super::{FakeBackend, FakeSessions, FakeThumb, SessionBackend};
use super::*;
use crate::reader::Reader;

/// A JPEG-looking blob carrying a 32-byte marker that is easy to find on disk.
fn jpeg(marker: u8, len: usize) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.extend(std::iter::repeat_n(marker, 32));
    v.extend(b"2LOGIT-COVER-TEST");
    v.resize(len.max(v.len()), 0x11);
    v
}

fn song(id: u64, app: &str, status: PlayStatus, title: &str, album: &str) -> SessionInfo {
    SessionInfo {
        id,
        app_id: app.into(),
        status,
        media: SessionMedia {
            title: title.into(),
            artist: "Band".into(),
            album_title: album.into(),
            reported: ReportedType::Music,
            ..SessionMedia::default()
        },
    }
}

fn request(id: u64, app: &str, title: &str, album: &str) -> CoverRequest {
    CoverRequest {
        session: id,
        key: format!("band|{}", title.to_lowercase()),
        release: CoverRelease {
            album: Some(album.into()),
            album_artist: None,
            artist: Some("band".into()),
        },
        app: app.into(),
    }
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<CapturedCover>>>);

impl CoverSink for Recorder {
    fn captured(&self, cover: CapturedCover) {
        self.0.lock().unwrap().push(cover);
    }
}

struct Rig {
    fake: FakeSessions,
    backend: FakeBackend,
    covers: MediaCovers,
    cache: Arc<CoverCache>,
    got: Recorder,
}

fn rig() -> Rig {
    let fake = FakeSessions::new();
    let cache = Arc::new(CoverCache::new(true));
    let got = Recorder::default();
    Rig {
        backend: FakeBackend(fake.clone()),
        covers: MediaCovers::new(cache.clone(), Box::new(got.clone())),
        fake,
        cache,
        got,
    }
}

impl Rig {
    fn capture(&mut self, req: &CoverRequest) -> Result<(), Skip> {
        self.covers.capture(&mut self.backend, req)
    }
    fn captured(&self) -> Vec<CapturedCover> {
        self.got.0.lock().unwrap().clone()
    }
}

/// The thumbnail session `id` currently hands out.
fn art_of(r: &Rig, id: u64) -> Vec<u8> {
    r.fake.thumbnail(id).unwrap_or_default()
}

fn thumb(bytes: Vec<u8>) -> Option<FakeThumb> {
    Some(FakeThumb {
        bytes,
        ..FakeThumb::default()
    })
}

#[test]
fn a_counted_song_gives_its_cover_once() {
    let mut r = rig();
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "One",
        "First",
    )]);
    r.fake.set_thumbnail(1, thumb(jpeg(1, 500)));
    let req = request(1, "aimp.exe", "One", "First");
    r.capture(&req).unwrap();
    let got = r.captured();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].mime, CoverMime::Jpeg);
    assert_eq!(
        (got[0].key.as_str(), got[0].app.as_str()),
        ("band|one", "aimp.exe")
    );
    assert!(!got[0].spotify);
    // Known now (the store marks it; here the index says so): not read again.
    r.cache
        .mark_stored(r.cache.generation().unwrap(), &got[0], &[]);
    assert_eq!(r.capture(&req), Err(Skip::Known));
    assert_eq!(r.fake.thumbnail_reads(), 1, "no second read");
}

#[test]
fn the_title_changing_during_the_read_drops_the_image() {
    let mut r = rig();
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "One",
        "First",
    )]);
    r.fake.set_thumbnail(
        1,
        Some(FakeThumb {
            bytes: jpeg(1, 500),
            then: Some(vec![song(
                1,
                "AIMP.exe",
                PlayStatus::Playing,
                "Two",
                "Second",
            )]),
            ..FakeThumb::default()
        }),
    );
    assert_eq!(
        r.capture(&request(1, "aimp.exe", "One", "First")),
        Err(Skip::ItemChanged)
    );
    // Asked for an item the session no longer plays: nothing is read.
    assert_eq!(
        r.capture(&request(1, "aimp.exe", "Three", "Third")),
        Err(Skip::ItemChanged)
    );
    assert_eq!(r.fake.thumbnail_reads(), 1);
    assert!(r.captured().is_empty());
}

#[test]
fn the_previous_tracks_image_is_never_taken_for_the_next_track() {
    let mut r = rig();
    let old = jpeg(1, 500);
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "One",
        "First",
    )]);
    r.fake.set_thumbnail(1, thumb(old.clone()));
    r.capture(&request(1, "aimp.exe", "One", "First")).unwrap();
    // The app updated the title but still hands out the old image.
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "Two",
        "Second",
    )]);
    assert_eq!(
        r.capture(&request(1, "aimp.exe", "Two", "Second")),
        Err(Skip::StaleImage)
    );
    // The same image for another track of the same album is fine.
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "Three",
        "First",
    )]);
    r.capture(&request(1, "aimp.exe", "Three", "First"))
        .unwrap();
    // Refused tracks are not read again in this run (see the refusal test);
    // in the next run, once the app has the new image, the track gets it.
    r.covers.reset();
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "Two",
        "Second",
    )]);
    r.fake.set_thumbnail(1, thumb(jpeg(2, 500)));
    r.capture(&request(1, "aimp.exe", "Two", "Second")).unwrap();
    let keys: Vec<String> = r.captured().into_iter().map(|c| c.key).collect();
    assert_eq!(keys, ["band|one", "band|three", "band|two"]);
}

#[test]
fn oversize_wrong_type_missing_paused_and_off_are_skipped() {
    let mut r = rig();
    let req = request(1, "aimp.exe", "One", "First");
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "One",
        "First",
    )]);
    r.fake.set_thumbnail(1, thumb(jpeg(1, MAX_COVER_BYTES + 1)));
    assert_eq!(r.capture(&req), Err(Skip::TooLarge));
    let mut gif = b"GIF89a".to_vec();
    gif.resize(400, 0);
    r.fake.set_thumbnail(1, thumb(gif));
    assert_eq!(r.capture(&req), Err(Skip::NotAnImage));
    let mut svg = b"<svg xmlns='http://www.w3.org/2000/svg'>".to_vec();
    svg.resize(400, b' ');
    r.fake.set_thumbnail(1, thumb(svg));
    assert_eq!(r.capture(&req), Err(Skip::NotAnImage));
    r.fake.set_thumbnail(1, None);
    assert_eq!(r.capture(&req), Err(Skip::NoThumbnail));
    r.fake.set_thumbnail(1, thumb(jpeg(1, 500)));
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Paused,
        "One",
        "First",
    )]);
    assert_eq!(r.capture(&req), Err(Skip::NotPlaying));
    r.fake.set(vec![]);
    assert_eq!(r.capture(&req), Err(Skip::ItemChanged), "session gone");
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "One",
        "First",
    )]);
    r.cache.set_enabled(false);
    assert_eq!(r.capture(&req), Err(Skip::Disabled));
    assert!(r.captured().is_empty());
}

#[test]
fn a_hung_app_costs_at_most_the_capture_budget() {
    let mut r = rig();
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "One",
        "First",
    )]);
    r.fake.set_thumbnail(
        1,
        Some(FakeThumb {
            hang: true,
            ..FakeThumb::default()
        }),
    );
    let started = Instant::now();
    assert_eq!(
        r.capture(&request(1, "aimp.exe", "One", "First")),
        Err(Skip::TimedOut)
    );
    let took = started.elapsed();
    assert!(
        took <= CAPTURE_BUDGET + Duration::from_millis(250),
        "{took:?}"
    );
    assert!(r.captured().is_empty());
}

#[test]
fn spotify_covers_are_marked_for_memory() {
    let mut r = rig();
    for (app, key) in [
        ("Spotify.exe", "spotify.exe"),
        (
            "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify",
            "spotifyab.spotifymusic_zpdnekdrzrea0!spotify",
        ),
    ] {
        r.fake
            .set(vec![song(1, app, PlayStatus::Playing, "One", "First")]);
        r.fake.set_thumbnail(1, thumb(jpeg(1, 500)));
        r.covers.reset();
        r.capture(&request(1, key, "One", "First")).unwrap();
    }
    let got = r.captured();
    assert_eq!(got.len(), 2);
    assert!(got.iter().all(|c| c.spotify));
}

#[test]
fn the_memory_cache_is_small_and_expires() {
    let cache = CoverCache::new(true);
    let generation = cache.generation().unwrap();
    let now = Instant::now();
    for i in 0..(MEMORY_ENTRIES as i64 + 5) {
        assert!(cache.put_memory(
            generation,
            MemCover {
                subject_id: i + 1,
                key: format!("a|{i}"),
                app: "spotify.exe".into(),
                mime: CoverMime::Jpeg,
                data: jpeg(1, 100).into(),
                digest: digest(&jpeg(1, 100)),
                release: CoverRelease::default(),
                at: now,
            },
        ));
    }
    assert_eq!(cache.memory_len(), MEMORY_ENTRIES);
    assert!(cache.memory(1).is_none(), "oldest dropped");
    assert!(cache.has_at("a|28", now));
    let later = now + MEMORY_TTL + Duration::from_secs(1);
    assert!(!cache.has_at("a|28", later));
    assert!(cache.memory_at(29, later).is_none());
    assert_eq!(cache.memory_len(), 0, "expired entries are dropped");
    // Large covers: the memory stays under its byte cap.
    for i in 0..10 {
        cache.put_memory(
            generation,
            MemCover {
                subject_id: 100 + i,
                key: format!("big|{i}"),
                app: "spotify.exe".into(),
                mime: CoverMime::Jpeg,
                data: jpeg(2, MAX_COVER_BYTES).into(),
                digest: [i as u8; 32],
                release: CoverRelease::default(),
                at: now,
            },
        );
    }
    assert_eq!(cache.memory_len(), MEMORY_MAX_BYTES / MAX_COVER_BYTES);
    assert!(cache.memory(109).is_some() && cache.memory(101).is_none());
    // A cover read under an older generation is not held.
    cache.set_enabled(false);
    cache.set_enabled(true);
    assert!(!cache.put_memory(
        generation,
        MemCover {
            subject_id: 1,
            key: "a|1".into(),
            app: "spotify.exe".into(),
            mime: CoverMime::Jpeg,
            data: jpeg(1, 100).into(),
            digest: [0; 32],
            release: CoverRelease::default(),
            at: now,
        },
    ));
}

// ------------------------------------------------------------------ store

struct Db {
    dir: tempfile::TempDir,
    writer: WriterHandle,
    reader: Arc<Reader>,
    store: CoverStore,
}

fn open_db() -> Db {
    open_db_with_cap(song_covers::TOTAL_CAP_BYTES)
}

fn open_db_with_cap(cap_bytes: i64) -> Db {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("2logit.db");
    let db = Database::open(&path).unwrap();
    let clock: Arc<dyn twologit_storage::Clock> = Arc::new(UtcClock);
    let writer = WriterHandle::start(db, clock.clone(), WriterConfig::default()).unwrap();
    let cache = Arc::new(CoverCache::new(true));
    let reader = Reader::start_with_covers(path, clock.clone(), cache.clone()).unwrap();
    let store = CoverStore {
        writer: writer.client(),
        cache,
        clock,
        cap_bytes,
    };
    Db {
        dir,
        writer,
        reader,
        store,
    }
}

impl Db {
    fn track(&self, title: &str) -> i64 {
        let subject = SubjectRef::new(
            SubjectKind::MusicTrack,
            format!("band|{}", title.to_lowercase()),
            format!("Band - {title}"),
        )
        .with_parent(SubjectRef::new(SubjectKind::Artist, "band", "Band"));
        self.writer
            .exec_blocking(move |conn| twologit_storage::spans::resolve_subject(conn, &subject, 1))
            .unwrap()
    }

    fn cover(&self, title: &str, app: &str, data: Vec<u8>) -> CapturedCover {
        CapturedCover {
            key: format!("band|{}", title.to_lowercase()),
            app: app.into(),
            mime: CoverMime::sniff(&data).unwrap(),
            spotify: classify::is_spotify(app),
            digest: digest(&data),
            release: CoverRelease {
                album: Some("A".into()),
                album_artist: None,
                artist: Some("band".into()),
            },
            data,
            generation: self.store.cache.generation().unwrap_or(0),
        }
    }

    fn capture(&self, cover: CapturedCover) {
        self.store.captured(cover);
        self.writer.flush_blocking().unwrap();
        // The job runs after the flush message; wait for it with another.
        self.writer.exec_blocking(|_| Ok(())).unwrap();
    }

    async fn ask(&self, ids: Vec<i64>) -> Response {
        self.reader
            .query(DataQuery::SongCovers(SongCoversQuery { subject_ids: ids }))
            .await
    }

    async fn covers(&self, ids: Vec<i64>) -> SongCovers {
        match self.ask(ids).await {
            Response::SongCovers(c) => c,
            other => panic!("{other:?}"),
        }
    }
}

/// Whether any file under `dir` contains `needle`.
fn on_disk(dir: &Path, needle: &[u8]) -> bool {
    let files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    assert!(!files.is_empty());
    files.iter().any(|f| {
        let bytes = std::fs::read(f).unwrap_or_default();
        bytes.windows(needle.len()).any(|w| w == needle)
    })
}

fn marker(m: u8) -> Vec<u8> {
    jpeg(m, 4)[..36].to_vec()
}

#[tokio::test]
async fn spotify_covers_stay_in_memory_and_others_are_stored() {
    let db = open_db();
    let spotify_track = db.track("One");
    let other_track = db.track("Two");
    db.capture(db.cover("One", "spotify.exe", jpeg(0xA1, 2000)));
    db.capture(db.cover("Two", "musicbee.exe", jpeg(0xB2, 2000)));

    let answer = db.covers(vec![spotify_track, other_track, 999]).await;
    assert!(answer.deferred.is_empty());
    let a = answer.items[0].cover.as_ref().unwrap();
    assert_eq!(answer.items[0].subject_id, spotify_track);
    assert_eq!((a.source, a.exportable), (SongCoverSource::Spotify, false));
    assert!(
        a.data_uri.starts_with("data:image/jpeg;base64,/9j/"),
        "{}",
        &a.data_uri[..40]
    );
    let b = answer.items[1].cover.as_ref().unwrap();
    assert_eq!((b.source, b.exportable), (SongCoverSource::Windows, true));
    assert_eq!(answer.items[2].cover, None);
    assert!(db.store.cache.has("band|one") && db.store.cache.has("band|two"));

    // The Windows cover is on disk (the scan works) ...
    assert!(on_disk(db.dir.path(), &marker(0xB2)));
    // ... the Spotify one never, also after the WAL is checkpointed.
    assert!(!on_disk(db.dir.path(), &marker(0xA1)));
    let dir = db.dir;
    drop(db.reader);
    db.writer.shutdown();
    assert!(on_disk(dir.path(), &marker(0xB2)));
    assert!(!on_disk(dir.path(), &marker(0xA1)));
}

#[tokio::test]
async fn switching_covers_off_deletes_everything_and_drops_late_captures() {
    let db = open_db();
    let one = db.track("One");
    let two = db.track("Two");
    let late = db.cover("Two", "aimp.exe", jpeg(3, 900));
    db.capture(db.cover("One", "spotify.exe", jpeg(1, 900)));
    db.capture(db.cover("Two", "aimp.exe", jpeg(2, 900)));
    assert_eq!(db.store.cache.memory_len(), 1);

    db.store.set_enabled(false);
    db.writer.exec_blocking(|_| Ok(())).unwrap();
    assert_eq!(db.store.cache.memory_len(), 0);
    let usage = db
        .writer
        .exec_blocking(|conn| song_covers::usage(conn))
        .unwrap();
    assert_eq!(usage, (0, 0));
    let answer = db.covers(vec![one, two]).await;
    assert!(answer.items.iter().all(|e| e.cover.is_none()));

    // A cover read while it was still on arrives after the switch: dropped,
    // also once covers are on again.
    db.store.set_enabled(true);
    db.capture(late);
    assert_eq!(
        db.writer
            .exec_blocking(|conn| song_covers::usage(conn))
            .unwrap()
            .0,
        0
    );
    db.capture(db.cover("Two", "aimp.exe", jpeg(4, 900)));
    assert!(db.covers(vec![two]).await.items[0].cover.is_some());
}

#[tokio::test]
async fn excluding_the_artist_or_the_app_forgets_memory_and_stored_covers() {
    let db = open_db();
    let one = db.track("One");
    let two = db.track("Two");
    db.capture(db.cover("One", "spotify.exe", jpeg(1, 900)));
    db.capture(db.cover("Two", "aimp.exe", jpeg(2, 900)));
    let artist = db
        .writer
        .exec_blocking(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM subjects WHERE kind = 'artist' AND canonical_key = 'band'",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    let cache = db.store.cache.clone();
    db.writer
        .exec_blocking(move |conn| {
            edits::set_subject_excluded(conn, artist, true, 5)?;
            cache.after_exclusion(conn);
            Ok(())
        })
        .unwrap();
    assert_eq!(db.store.cache.memory_len(), 0);
    assert!(!db.store.cache.has("band|two"));
    let answer = db.covers(vec![one, two]).await;
    assert!(answer.items.iter().all(|e| e.cover.is_none()));
    // While excluded nothing new is kept.
    db.capture(db.cover("One", "spotify.exe", jpeg(1, 900)));
    assert_eq!(db.store.cache.memory_len(), 0);

    // Included again: an app exclusion hides what came from that app.
    db.writer
        .exec_blocking(move |conn| edits::set_subject_excluded(conn, artist, false, 6))
        .unwrap();
    db.capture(db.cover("One", "spotify.exe", jpeg(1, 900)));
    assert!(db.covers(vec![one]).await.items[0].cover.is_some());
    let spotify_app = db
        .writer
        .exec_blocking(|conn| {
            twologit_storage::spans::resolve_subject(
                conn,
                &SubjectRef::application("spotify.exe", "Spotify").unwrap(),
                1,
            )
        })
        .unwrap();
    db.writer
        .exec_blocking(move |conn| {
            conn.execute(
                "UPDATE subjects SET excluded = 1 WHERE id = ?1",
                [spotify_app],
            )?;
            Ok(())
        })
        .unwrap();
    assert!(
        db.covers(vec![one]).await.items[0].cover.is_none(),
        "hidden at read time even before the memory is cleaned"
    );
}

#[tokio::test]
async fn requests_are_validated_and_answers_fit_one_frame() {
    let db = open_db();
    for bad in [vec![], (1..=9).collect(), vec![0], vec![-3, 1]] {
        match db.ask(bad.clone()).await {
            Response::Error { code, .. } => {
                assert_eq!(code, twologit_ipc::ErrorCode::BadRequest, "{bad:?}")
            }
            other => panic!("{bad:?}: {other:?}"),
        }
    }
    let mut ids = Vec::new();
    for i in 0..8u8 {
        let title = format!("Big{i}");
        ids.push(db.track(&title));
        db.capture(db.cover(&title, "aimp.exe", jpeg(0x30 + i, MAX_COVER_BYTES)));
    }
    // Duplicates are ignored.
    let mut asked = ids.clone();
    asked.insert(1, ids[0]);
    asked.truncate(8);
    let answer = db.covers(asked).await;
    let with_cover = answer.items.iter().filter(|e| e.cover.is_some()).count();
    assert_eq!(with_cover, 1, "one 512 KiB cover per answer");
    assert_eq!(answer.items.len() + answer.deferred.len(), 7);
    let size = serde_json::to_vec(&Response::SongCovers(answer.clone()))
        .unwrap()
        .len();
    assert!(size < MAX_FRAME_LEN, "{size}");
    // The deferred ones come with the next request.
    let next = db.covers(answer.deferred.clone()).await;
    assert!(next.items[0].cover.is_some());
}

#[test]
fn reading_is_skipped_without_a_backend_thumbnail_api() {
    // A backend without thumbnails (the default trait methods) never gives
    // a cover.
    struct Bare;
    impl SessionBackend for Bare {
        fn start(&mut self, _wake: super::super::Wake) -> Result<(), String> {
            Ok(())
        }
        fn sessions(&mut self) -> Vec<SessionInfo> {
            Vec::new()
        }
        fn stop(&mut self) {}
    }
    let cache = Arc::new(CoverCache::new(true));
    let got = Recorder::default();
    let mut covers = MediaCovers::new(cache, Box::new(got.clone()));
    assert_eq!(
        covers.capture(&mut Bare, &request(1, "aimp.exe", "One", "First")),
        Err(Skip::ItemChanged)
    );
    assert!(got.0.lock().unwrap().is_empty());
}

/// The media thread's capture with the real store behind it.
fn live(db: &Db) -> (FakeSessions, FakeBackend, MediaCovers) {
    let fake = FakeSessions::new();
    let covers = MediaCovers::new(db.store.cache.clone(), Box::new(db.store.clone()));
    (fake.clone(), FakeBackend(fake), covers)
}

fn settle(db: &Db) {
    db.writer.flush_blocking().unwrap();
    db.writer.exec_blocking(|_| Ok(())).unwrap();
}

#[tokio::test]
async fn an_evicted_cover_is_read_again_at_the_next_counted_watch() {
    // Room for two 1000-byte covers.
    let db = open_db_with_cap(2500);
    let (fake, mut backend, mut covers) = live(&db);
    let mut ids = Vec::new();
    for (i, title) in ["T0", "T1", "T2"].iter().enumerate() {
        ids.push(db.track(title));
        fake.set(vec![song(1, "AIMP.exe", PlayStatus::Playing, title, "A")]);
        fake.set_thumbnail(1, thumb(jpeg(0x40 + i as u8, 1000)));
        covers
            .capture(&mut backend, &request(1, "aimp.exe", title, "A"))
            .unwrap();
        settle(&db);
    }
    // T0 was evicted by T2: no longer known, so its next watch reads it.
    assert!(!db.store.cache.has("band|t0"));
    assert!(db.store.cache.has("band|t1") && db.store.cache.has("band|t2"));
    assert!(db.covers(vec![ids[0]]).await.items[0].cover.is_none());
    fake.set(vec![song(1, "AIMP.exe", PlayStatus::Playing, "T0", "A")]);
    fake.set_thumbnail(1, thumb(jpeg(0x40, 1000)));
    covers
        .capture(&mut backend, &request(1, "aimp.exe", "T0", "A"))
        .unwrap();
    settle(&db);
    assert!(db.covers(vec![ids[0]]).await.items[0].cover.is_some());
    assert!(!db.store.cache.has("band|t1"), "now T1 was the oldest");
    assert_eq!(fake.thumbnail_reads(), 4);
}

#[tokio::test]
async fn a_stale_index_entry_heals_and_the_cover_is_read_again() {
    let db = open_db();
    let (fake, mut backend, mut covers) = live(&db);
    let id = db.track("One");
    fake.set(vec![song(1, "AIMP.exe", PlayStatus::Playing, "One", "A")]);
    fake.set_thumbnail(1, thumb(jpeg(7, 900)));
    let req = request(1, "aimp.exe", "One", "A");
    covers.capture(&mut backend, &req).unwrap();
    settle(&db);
    // The row disappears behind the index's back.
    db.writer
        .exec_blocking(|conn| song_covers::delete_all(conn))
        .unwrap();
    assert_eq!(covers.capture(&mut backend, &req), Err(Skip::Known));
    settle(&db);
    // The check forgot the entry: the next counted watch reads it again.
    covers.reset();
    covers.capture(&mut backend, &req).unwrap();
    settle(&db);
    assert!(db.covers(vec![id]).await.items[0].cover.is_some());
    // A cover that is really there stays known (and is not re-read).
    assert_eq!(covers.capture(&mut backend, &req), Err(Skip::Known));
    settle(&db);
    assert_eq!(covers.capture(&mut backend, &req), Err(Skip::Known));
    assert_eq!(fake.thumbnail_reads(), 2);
}

#[tokio::test]
async fn a_known_tracks_image_is_never_stored_for_the_next_track() {
    // Reviewer's case: One already has its cover (from an earlier run, so
    // this session never accepted it), then Two plays while the app still
    // hands out One's image.
    let db = open_db();
    let one = db.track("One");
    let two = db.track("Two");
    let art = jpeg(0x61, 800);
    let mut first = db.cover("One", "aimp.exe", art.clone());
    first.release.album = Some("First".into());
    db.capture(first);
    // A fresh media thread (engine restart): the index comes from the
    // database, the per-session memory is empty.
    let cache = Arc::new(CoverCache::new(true));
    cache.set_stored(
        db.writer
            .exec_blocking(|conn| song_covers::stored_index(conn))
            .unwrap(),
    );
    let store = CoverStore {
        cache: cache.clone(),
        ..db.store.clone()
    };
    let fake = FakeSessions::new();
    let mut backend = FakeBackend(fake.clone());
    let mut covers = MediaCovers::new(cache, Box::new(store.clone()));
    fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "One",
        "First",
    )]);
    fake.set_thumbnail(1, thumb(art.clone()));
    assert_eq!(
        covers.capture(&mut backend, &request(1, "aimp.exe", "One", "First")),
        Err(Skip::Known)
    );
    fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "Two",
        "Second",
    )]);
    assert_eq!(
        covers.capture(&mut backend, &request(1, "aimp.exe", "Two", "Second")),
        Err(Skip::StaleImage)
    );
    // Even if a capture slipped past the media thread, the database refuses.
    let mut slipped = db.cover("Two", "aimp.exe", art.clone());
    slipped.release.album = Some("Second".into());
    slipped.generation = store.cache.generation().unwrap();
    db.writer
        .exec_blocking(move |conn| {
            store.save(conn, slipped);
            Ok(())
        })
        .unwrap();
    assert!(db.covers(vec![two]).await.items[0].cover.is_none());
    // Another track of the same album of the same artist may share it.
    let three = db.track("Three");
    fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "Three",
        "First",
    )]);
    covers
        .capture(&mut backend, &request(1, "aimp.exe", "Three", "First"))
        .unwrap();
    settle(&db);
    let answer = db.covers(vec![one, three]).await;
    for e in &answer.items {
        assert_eq!(e.cover.as_ref().unwrap().album.as_deref(), Some("First"));
    }
    // A song without an album getting that image is refused, but the art
    // shared by two songs of one album is real album art: it stays.
    fake.set(vec![song(1, "AIMP.exe", PlayStatus::Playing, "Five", "")]);
    let mut no_album = request(1, "aimp.exe", "Five", "");
    no_album.release.album = None;
    assert_eq!(
        covers.capture(&mut backend, &no_album),
        Err(Skip::StaleImage)
    );
    settle(&db);
    let answer = db.covers(vec![one, three]).await;
    assert!(answer.items.iter().all(|e| e.cover.is_some()));
}

#[test]
fn the_same_album_needs_the_same_artist_and_gone_sessions_are_forgotten() {
    let mut r = rig();
    let art = jpeg(5, 500);
    r.fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "One",
        "Hits",
    )]);
    r.fake.set_thumbnail(1, thumb(art.clone()));
    r.capture(&request(1, "aimp.exe", "One", "Hits")).unwrap();
    // Same album name, another artist: refused (one pair is no proof that
    // the picture is generic: it could be a compilation).
    let mut other = song(1, "AIMP.exe", PlayStatus::Playing, "Two", "Hits");
    other.media.artist = "Someone Else".into();
    r.fake.set(vec![other]);
    let req = CoverRequest {
        session: 1,
        key: "someone else|two".into(),
        release: CoverRelease {
            album: Some("Hits".into()),
            album_artist: None,
            artist: Some("someone else".into()),
        },
        app: "aimp.exe".into(),
    };
    assert_eq!(r.capture(&req), Err(Skip::StaleImage));
    assert!(!r.cache.is_generic(&digest(&art)));
    // The session is gone: its memory goes too.
    r.fake.set(vec![song(
        2,
        "AIMP.exe",
        PlayStatus::Playing,
        "Six",
        "Other",
    )]);
    r.fake.set_thumbnail(2, thumb(jpeg(6, 500)));
    r.capture(&request(2, "aimp.exe", "Six", "Other")).unwrap();
    assert_eq!(r.covers.last.len(), 2);
    r.covers.retain_sessions(&[3]);
    assert!(r.covers.last.is_empty());
}

#[test]
fn a_spotify_image_in_memory_is_not_taken_for_another_track() {
    let cache = Arc::new(CoverCache::new(true));
    let art = jpeg(9, 400);
    assert!(cache.put_memory(
        cache.generation().unwrap(),
        MemCover {
            subject_id: 1,
            key: "band|one".into(),
            app: "spotify.exe".into(),
            mime: CoverMime::Jpeg,
            data: art.clone().into(),
            digest: digest(&art),
            release: CoverRelease {
                album: Some("First".into()),
                album_artist: None,
                artist: Some("band".into()),
            },
            at: Instant::now(),
        },
    ));
    let got = Recorder::default();
    let mut covers = MediaCovers::new(cache, Box::new(got.clone()));
    let fake = FakeSessions::new();
    let mut backend = FakeBackend(fake.clone());
    fake.set(vec![song(
        1,
        "AIMP.exe",
        PlayStatus::Playing,
        "Two",
        "Second",
    )]);
    fake.set_thumbnail(1, thumb(art));
    assert_eq!(
        covers.capture(&mut backend, &request(1, "aimp.exe", "Two", "Second")),
        Err(Skip::StaleImage)
    );
    assert!(got.0.lock().unwrap().is_empty());
}

#[test]
fn any_app_naming_spotify_is_memory_only() {
    for key in [
        "spotify.exe",
        "spotifyab.spotifymusic_zpdnekdrzrea0!spotify",
        "spotifylauncher.exe",
        "com.example.myspotify!app",
        "SPOTIFY.EXE",
    ] {
        assert!(classify::is_spotify(key), "{key}");
    }
    for key in ["aimp.exe", "chrome.exe", "musicbee.exe", "foobar2000.exe"] {
        assert!(!classify::is_spotify(key), "{key}");
    }
}

fn credited(id: u64, title: &str, artist: &str, album: &str, album_artist: &str) -> SessionInfo {
    let mut s = song(id, "Chrome", PlayStatus::Playing, title, album);
    s.media.artist = artist.into();
    s.media.album_artist = album_artist.into();
    s
}

/// The tracker's request for what `info` plays now.
fn request_for(info: &SessionInfo) -> CoverRequest {
    let app = classify::app_key(&info.app_id).unwrap();
    let item = classify::classify_session(&info.media, Some(&app)).unwrap();
    CoverRequest {
        session: info.id,
        key: item.subject.canonical_key.clone(),
        release: classify::release_of(&item),
        app,
    }
}

#[tokio::test]
async fn featured_artists_without_an_album_artist_share_the_album_art() {
    let db = open_db();
    let (fake, mut backend, mut covers) = live(&db);
    let art = jpeg(0x71, 700);
    fake.set_thumbnail(1, thumb(art.clone()));
    let mut ok = Vec::new();
    for (title, artist, album_artist) in [
        ("One", "Band", ""),
        ("Two", "Band feat. Guest", ""),
        ("Three", "Band, Guest", ""),
        ("Four", "Guest", "Band"),
    ] {
        let info = credited(1, title, artist, "Album", album_artist);
        fake.set(vec![info.clone()]);
        let req = request_for(&info);
        db.writer
            .exec_blocking({
                let key = req.key.clone();
                move |conn| {
                    let artist = SubjectRef::new(SubjectKind::Artist, "x", "x");
                    twologit_storage::spans::resolve_subject(
                        conn,
                        &SubjectRef::new(SubjectKind::MusicTrack, key, "t").with_parent(artist),
                        1,
                    )
                }
            })
            .unwrap();
        covers.capture(&mut backend, &req).unwrap();
        settle(&db);
        ok.push(req.key);
    }
    let stored = db
        .writer
        .exec_blocking(|conn| song_covers::stored_keys(conn))
        .unwrap();
    assert_eq!(stored.len(), 4, "{stored:?}");
    // Another artist with the same album name, and an empty album: refused;
    // the art four songs of the album share is kept.
    for (title, artist, album) in [("Five", "Other", "Album"), ("Six", "Band", "")] {
        // AIMP: a music app, music also without an album.
        let mut info = credited(1, title, artist, album, "");
        info.app_id = "AIMP.exe".into();
        fake.set(vec![info.clone()]);
        assert_eq!(
            covers.capture(&mut backend, &request_for(&info)),
            Err(Skip::StaleImage),
            "{title}"
        );
    }
    settle(&db);
    let stored = db
        .writer
        .exec_blocking(|conn| song_covers::stored_keys(conn))
        .unwrap();
    assert_eq!(stored.len(), 4, "shared album art is never thrown away");
}

#[test]
fn greatest_hits_by_two_artists_do_not_share_and_a_refusal_is_not_read_again() {
    let mut r = rig();
    let art = jpeg(0x72, 600);
    r.fake.set_thumbnail(1, thumb(art));
    let queen = credited(1, "One", "Queen", "Greatest Hits", "");
    r.fake.set(vec![queen.clone()]);
    r.capture(&request_for(&queen)).unwrap();
    let abba = credited(1, "Two", "ABBA", "Greatest Hits", "");
    r.fake.set(vec![abba.clone()]);
    let req = request_for(&abba);
    // Two artists, one picture: refused, but one pair proves nothing.
    assert_eq!(r.capture(&req), Err(Skip::StaleImage));
    assert!(!r.cache.is_generic(&digest(&art_of(&r, 1))));
    assert_eq!(r.fake.thumbnail_reads(), 2);
    // The next counted watch of the same track: not read again while the
    // picture still belongs to the other track.
    assert_eq!(r.capture(&req), Err(Skip::RefusedBefore));
    assert_eq!(r.fake.thumbnail_reads(), 2, "no re-reading");
    // Once the other track's picture is gone (session forgotten), it is.
    r.covers.retain_sessions(&[]);
    r.fake.set(vec![abba]);
    r.capture(&req).unwrap();
    assert_eq!(r.fake.thumbnail_reads(), 3);
}

/// Make sure `info`'s track exists as a subject (as the writer would after
/// its span events), then capture its cover on the media thread.
fn play(
    db: &Db,
    fake: &FakeSessions,
    backend: &mut FakeBackend,
    covers: &mut MediaCovers,
    info: &SessionInfo,
) -> Result<(), Skip> {
    fake.set(vec![info.clone()]);
    let req = request_for(info);
    let key = req.key.clone();
    db.writer
        .exec_blocking(move |conn| {
            twologit_storage::spans::resolve_subject(
                conn,
                &SubjectRef::new(SubjectKind::MusicTrack, key, "t").with_parent(SubjectRef::new(
                    SubjectKind::Artist,
                    "x",
                    "x",
                )),
                1,
            )
        })
        .unwrap();
    let result = covers.capture(backend, &req);
    settle(db);
    result
}

fn kept(db: &Db) -> Vec<String> {
    let mut keys = db
        .writer
        .exec_blocking(|conn| song_covers::stored_keys(conn))
        .unwrap();
    keys.sort();
    keys
}

#[tokio::test]
async fn a_browsers_placeholder_never_stays_a_songs_cover_also_after_a_restart() {
    let db = open_db();
    let (fake, mut backend, mut covers) = live(&db);
    let real = jpeg(0x11, 400);
    let placeholder = jpeg(0x99, 16_000);
    // A real cover, then the first song without artwork: the browser hands
    // out its placeholder, and nothing can tell it apart yet.
    fake.set_thumbnail(1, thumb(real.clone()));
    play(
        &db,
        &fake,
        &mut backend,
        &mut covers,
        &credited(1, "Real", "Band", "Alpha", ""),
    )
    .unwrap();
    fake.set_thumbnail(1, thumb(placeholder.clone()));
    play(
        &db,
        &fake,
        &mut backend,
        &mut covers,
        &credited(1, "Artless", "Band", "Gamma", ""),
    )
    .unwrap();
    assert_eq!(kept(&db), ["band|artless", "band|real"]);
    // The second artless song (another artist): refused, but one pair
    // proves nothing (a stuck player, a compilation).
    let mut play_as = |title: &str, artist: &str, album: &str| {
        play(
            &db,
            &fake,
            &mut backend,
            &mut covers,
            &credited(1, title, artist, album, ""),
        )
    };
    assert_eq!(play_as("Other", "Someone", "Delta"), Err(Skip::StaleImage));
    assert_eq!(kept(&db), ["band|artless", "band|real"]);
    // A third artist on another album: no real art does that. Generic; the
    // first artless song loses it, the real cover stays.
    assert_eq!(
        play_as("Third", "Third Act", "Epsilon"),
        Err(Skip::GenericImage)
    );
    assert_eq!(kept(&db), ["band|real"], "only the real cover stays");
    let now = twologit_storage::clock::system_now_ms();
    let p2 = placeholder.clone();
    assert!(
        db.writer
            .exec_blocking(move |conn| song_covers::is_generic(conn, &digest(&p2), now))
            .unwrap()
    );
    // Any later artless song is refused at once, also by the same artist.
    assert_eq!(play_as("Fourth", "Band", "Eta"), Err(Skip::GenericImage));
    // After a restart the engine still knows it (from the database).
    let cache = Arc::new(CoverCache::new(true));
    cache.set_generic(
        db.writer
            .exec_blocking(move |conn| song_covers::generic_digests(conn, now))
            .unwrap(),
    );
    cache.set_stored(
        db.writer
            .exec_blocking(|conn| song_covers::stored_index(conn))
            .unwrap(),
    );
    let store = CoverStore {
        cache: cache.clone(),
        ..db.store.clone()
    };
    let mut covers = MediaCovers::new(cache, Box::new(store));
    assert_eq!(
        play(
            &db,
            &fake,
            &mut backend,
            &mut covers,
            &credited(1, "Fresh", "New", "Zeta", "")
        ),
        Err(Skip::GenericImage)
    );
    assert_eq!(kept(&db), ["band|real"]);
}

#[tokio::test]
async fn shared_album_art_survives_and_one_artists_placeholder_needs_three_albums() {
    let db = open_db();
    let (fake, mut backend, mut covers) = live(&db);
    // Two songs of one album share real art; a third artist showing it
    // (a stuck app) is refused but does not destroy it.
    let art = jpeg(0x21, 500);
    fake.set_thumbnail(1, thumb(art));
    for title in ["A1", "A2"] {
        play(
            &db,
            &fake,
            &mut backend,
            &mut covers,
            &credited(1, title, "Band", "Album", ""),
        )
        .unwrap();
    }
    assert_eq!(
        play(
            &db,
            &fake,
            &mut backend,
            &mut covers,
            &credited(1, "B", "Other", "Else", "")
        ),
        Err(Skip::StaleImage)
    );
    assert_eq!(kept(&db), ["band|a1", "band|a2"]);
    // One artist's songs on different albums with one picture: generic only
    // at the third album (a single and its album may share art).
    let pic = jpeg(0x22, 500);
    fake.set_thumbnail(1, thumb(pic));
    play(
        &db,
        &fake,
        &mut backend,
        &mut covers,
        &credited(1, "S1", "Solo", "One", ""),
    )
    .unwrap();
    assert_eq!(
        play(
            &db,
            &fake,
            &mut backend,
            &mut covers,
            &credited(1, "S2", "Solo", "Two", "")
        ),
        Err(Skip::StaleImage)
    );
    assert!(kept(&db).contains(&"solo|s1".to_owned()));
    assert_eq!(
        play(
            &db,
            &fake,
            &mut backend,
            &mut covers,
            &credited(1, "S3", "Solo", "Three", "")
        ),
        Err(Skip::GenericImage)
    );
    assert!(!kept(&db).contains(&"solo|s1".to_owned()));
    assert_eq!(kept(&db), ["band|a1", "band|a2"]);
}

#[tokio::test]
async fn a_browsers_transparent_placeholder_is_refused_the_first_time() {
    let db = open_db();
    let (fake, mut backend, mut covers) = live(&db);
    let png = |colour: u8, seed: u8| {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        v.extend(13u32.to_be_bytes());
        v.extend(b"IHDR");
        v.extend([0, 0, 1, 0, 0, 0, 1, 0, 8, colour, 0, 0, 0]);
        v.extend([0; 4]);
        v.extend(8u32.to_be_bytes());
        v.extend(b"IDAT");
        v.extend([seed; 8]);
        v.extend([0; 4]);
        v
    };
    // Chrome's logo (RGBA) for the very first artless song: refused.
    fake.set_thumbnail(1, thumb(png(6, 1)));
    assert_eq!(
        play(
            &db,
            &fake,
            &mut backend,
            &mut covers,
            &credited(1, "Artless", "Band", "Gamma", "")
        ),
        Err(Skip::GenericImage)
    );
    // Real artwork, which the browser hands on opaque (RGB): kept.
    fake.set_thumbnail(1, thumb(png(2, 2)));
    play(
        &db,
        &fake,
        &mut backend,
        &mut covers,
        &credited(1, "Real", "Band", "Alpha", ""),
    )
    .unwrap();
    assert_eq!(kept(&db), ["band|real"]);
    // A music app may hand on artwork with an alpha channel: not refused.
    let mut info = credited(1, "Player", "Band", "Beta", "");
    info.app_id = "AIMP.exe".into();
    fake.set_thumbnail(1, thumb(png(6, 3)));
    play(&db, &fake, &mut backend, &mut covers, &info).unwrap();
    assert_eq!(kept(&db), ["band|player", "band|real"]);
}

#[tokio::test]
async fn compilations_and_one_stuck_song_never_delete_real_art() {
    let db = open_db();
    let (fake, mut backend, mut covers) = live(&db);
    let art = jpeg(0x31, 500);
    fake.set_thumbnail(1, thumb(art.clone()));
    let mut play_as = |title: &str, artist: &str, album: &str| {
        play(
            &db,
            &fake,
            &mut backend,
            &mut covers,
            &credited(1, title, artist, album, ""),
        )
    };
    // A compilation in a browser (no album artist): every artist on "Now
    // 50" shows the same real art. Refused for the later songs (one cover
    // per picture unless the release matches), never proof of a
    // placeholder, however many artists.
    play_as("A", "Artist1", "Now 50").unwrap();
    for (title, artist) in [("B", "Artist2"), ("C", "Artist3"), ("D", "Artist4")] {
        assert_eq!(
            play_as(title, artist, "Now 50"),
            Err(Skip::StaleImage),
            "{artist}"
        );
    }
    assert_eq!(kept(&db), ["artist1|a"]);
    assert!(!db.store.cache.is_generic(&digest(&art)));
    // A stuck player showing the previous artist's art for ONE next song
    // on another album: refused, the real cover stays.
    let real = jpeg(0x32, 500);
    fake.set_thumbnail(1, thumb(real.clone()));
    play_as("Hit", "Band", "Alpha").unwrap();
    assert_eq!(play_as("Next", "Other", "Beta"), Err(Skip::StaleImage));
    assert!(kept(&db).contains(&"band|hit".to_owned()));
    assert!(!db.store.cache.is_generic(&digest(&real)));
}

#[tokio::test]
async fn generic_marks_expire_and_switching_covers_off_forgets_them() {
    let db = open_db();
    let placeholder = jpeg(0x41, 500);
    let d = digest(&placeholder);
    let now = twologit_storage::clock::system_now_ms();
    // A mark older than 30 days no longer blocks (database and memory).
    db.writer
        .exec_blocking(move |conn| {
            song_covers::mark_generic(
                conn,
                &d,
                "chrome.exe",
                now - song_covers::GENERIC_TTL_MS - 1,
            )
            .map(|_| ())
        })
        .unwrap();
    let (old, fresh) = db
        .writer
        .exec_blocking(move |conn| {
            Ok((
                song_covers::is_generic(conn, &d, now)?,
                song_covers::generic_digests(conn, now)?.len(),
            ))
        })
        .unwrap();
    assert!(!old && fresh == 0);
    db.store
        .cache
        .set_generic([(d.to_vec(), now - song_covers::GENERIC_TTL_MS - 1)]);
    assert!(!db.store.cache.is_generic(&d), "expired in memory too");
    // A fresh mark blocks; switching covers off forgets it everywhere.
    db.writer
        .exec_blocking(move |conn| {
            song_covers::mark_generic(conn, &d, "chrome.exe", now).map(|_| ())
        })
        .unwrap();
    db.store.cache.set_generic([(d.to_vec(), now)]);
    assert!(db.store.cache.is_generic(&d));
    db.store.set_enabled(false);
    db.writer.exec_blocking(|_| Ok(())).unwrap();
    assert!(!db.store.cache.is_generic(&d));
    let left = db
        .writer
        .exec_blocking(move |conn| song_covers::generic_digests(conn, now))
        .unwrap();
    assert!(left.is_empty(), "switching off clears the marks");
    db.store.set_enabled(true);
}
