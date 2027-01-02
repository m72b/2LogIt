//! File imports (Feature 8a) through a real engine and the IPC client, with
//! synthetic Spotify / YouTube exports written to a temp folder.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use twologit_core::AppPaths;
use twologit_core::query::{
    ImportHint, ImportKind, ImportRecord, ImportState, MediaDailyQuery, MediaType,
    MediaViewsDailyQuery, TotalsGroupBy, TotalsQuery,
};
use twologit_core::secret::SecretString;
use twologit_engine::imports::Limits;
use twologit_engine::{Engine, EngineOptions, EngineSettings};
use twologit_ipc::{Client, ErrorCode, IpcError};

const DAY: i64 = 86_400_000;

/// UTC epoch ms -> `YYYY-MM-DDTHH:MM:SSZ`.
fn iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A ZIP with deflated entries (no data descriptors).
fn zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let mut enc =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data).unwrap();
        let body = enc.finish().unwrap();
        let crc = crc32fast::hash(data);
        let fixed = |sig: u32, central: bool| {
            let mut h = Vec::new();
            h.extend_from_slice(&sig.to_le_bytes());
            if central {
                h.extend_from_slice(&20u16.to_le_bytes());
            }
            h.extend_from_slice(&20u16.to_le_bytes());
            h.extend_from_slice(&0x0800u16.to_le_bytes());
            h.extend_from_slice(&8u16.to_le_bytes());
            h.extend_from_slice(&[0; 4]);
            h.extend_from_slice(&crc.to_le_bytes());
            h.extend_from_slice(&(body.len() as u32).to_le_bytes());
            h.extend_from_slice(&(data.len() as u32).to_le_bytes());
            h.extend_from_slice(&(name.len() as u16).to_le_bytes());
            h.extend_from_slice(&0u16.to_le_bytes());
            if central {
                h.extend_from_slice(&[0; 10]);
                h.extend_from_slice(&offset.to_le_bytes());
            }
            h.extend_from_slice(name.as_bytes());
            h
        };
        out.extend(fixed(0x0403_4b50, false));
        out.extend_from_slice(&body);
        central.extend(fixed(0x0201_4b50, true));
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    let n = entries.len() as u16;
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

struct Harness {
    tmp: tempfile::TempDir,
    paths: AppPaths,
    engine: Option<Engine>,
    client: Client,
}

async fn start(name: &str, limits: Limits) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path().join("home"));
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.{name}.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings {
            import_limits: limits,
            ..EngineSettings::without_tracking()
        },
    })
    .expect("engine starts");
    let client = Client::connect(&pipe_name).await.unwrap();
    Harness {
        tmp,
        paths,
        engine: Some(engine),
        client,
    }
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

impl Harness {
    fn file(&self, name: &str, bytes: &[u8]) -> SecretString {
        let path = self.tmp.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        SecretString::new(path.to_str().unwrap().to_owned())
    }

    async fn import(&mut self, path: SecretString, hint: ImportHint) -> ImportRecord {
        let rec = self.client.import_file(path, hint).await.unwrap();
        assert_eq!(rec.state, ImportState::Running);
        assert!(rec.progress.is_some());
        self.wait(rec.id).await
    }

    async fn wait(&mut self, id: i64) -> ImportRecord {
        for _ in 0..1200 {
            let r = self.client.import_status(id).await.unwrap();
            if r.state != ImportState::Running {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("import {id} never finished");
    }

    async fn refused(&mut self, path: SecretString, hint: ImportHint) -> String {
        match self.client.import_file(path, hint).await {
            Err(IpcError::Remote {
                code: ErrorCode::BadRequest | ErrorCode::NotFound,
                message,
            }) => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    async fn stop(&mut self) {
        self.client.shutdown().await.unwrap();
        self.engine.take().unwrap().shutdown().await;
    }

    /// Shut down, then return everything 2LogIt wrote to disk.
    async fn finish(mut self) -> Vec<u8> {
        self.stop().await;
        let mut all = Vec::new();
        for dir in [self.paths.data_dir(), self.paths.config_dir()] {
            for entry in walk(dir) {
                all.extend(std::fs::read(entry).unwrap_or_default());
            }
        }
        all
    }
}

fn contains(hay: &[u8], needle: &str) -> bool {
    let n = needle.as_bytes();
    hay.windows(n.len()).any(|w| w == n) || {
        // UTF-16 (e.g. inside SQLite text stored as UTF-16, or logs).
        let wide: Vec<u8> = needle.encode_utf16().flat_map(u16::to_le_bytes).collect();
        hay.windows(wide.len()).any(|w| w == wide)
    }
}

fn spotify_audio(t: i64) -> String {
    serde_json::json!([
        {"ts": iso(t), "username": "secretuser123", "platform": "TestPlatformXYZ",
         "ms_played": 200_000, "conn_country": "ZZ", "ip_addr": "203.0.113.77",
         "user_agent_decrypted": "UA-MARKER", "offline_timestamp": 1_700_000_000,
         "master_metadata_track_name": "Song", "master_metadata_album_artist_name": "Band",
         "master_metadata_album_album_name": "Album", "spotify_track_uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC",
         "episode_name": null, "episode_show_name": null, "spotify_episode_uri": null,
         "reason_start": "trackdone", "reason_end": "trackdone", "shuffle": false,
         "skipped": null, "offline": false, "incognito_mode": false},
        {"ts": iso(t + 3_600_000), "ms_played": 100_000, "master_metadata_track_name": "Song",
         "master_metadata_album_artist_name": "Band", "incognito_mode": false},
        {"ts": iso(t + 2 * 3_600_000), "ms_played": 100_000, "master_metadata_track_name": "Secret Song",
         "master_metadata_album_artist_name": "Band", "incognito_mode": true},
        {"ts": iso(t + 3 * 3_600_000), "ms_played": 10_000, "master_metadata_track_name": "Skipped",
         "master_metadata_album_artist_name": "Band"},
        {"ts": iso(t + 4 * 3_600_000), "ms_played": 1_000_000, "episode_name": "Ep 1",
         "episode_show_name": "The Pod", "spotify_episode_uri": "spotify:episode:0000000000000000000001"},
        {"ts": iso(t + 5 * 3_600_000), "ms_played": 500_000, "audiobook_title": "A Book",
         "audiobook_chapter_title": "Chapter 3"},
        {"ts": iso(t + 6 * 3_600_000), "ms_played": 100_000, "master_metadata_track_name": null},
        5
    ])
    .to_string()
}

#[tokio::test]
async fn spotify_zip_import_reimport_and_removal() {
    let mut h = start("imports-spotify", Limits::default()).await;
    let t = now_ms() - 3 * DAY;
    let audio = spotify_audio(t);
    let video = serde_json::json!([
        {"ts": iso(t + 7 * 3_600_000), "ms_played": 60_000, "episode_name": "A Video Pod",
         "episode_show_name": "Show"}
    ])
    .to_string();
    let bytes = zip(&[
        (
            "Spotify Extended Streaming History/Streaming_History_Audio_2024.json",
            audio.as_bytes(),
        ),
        (
            "Spotify Extended Streaming History/Streaming_History_Video_2024.json",
            video.as_bytes(),
        ),
        ("../../evil/StreamingHistory_music_0.json", b"[]"),
        (
            "Spotify Extended Streaming History/ReadMeFirst.pdf",
            b"%PDF",
        ),
    ]);
    let path = h.file("my_spotify_data_e2e_marker.zip", &bytes);
    let rec = h.import(path.clone(), ImportHint::Auto).await;
    assert_eq!(rec.state, ImportState::Done, "{rec:?}");
    assert_eq!(rec.kind, Some(ImportKind::SpotifyExtended));
    let c = rec.counts;
    assert_eq!(
        (
            c.entries,
            c.inserted,
            c.skipped_private,
            c.skipped_short,
            c.skipped_removed,
            c.skipped_other
        ),
        (9, 5, 1, 1, 1, 1),
        "{c:?}"
    );
    assert!(rec.window_from_utc_ms.unwrap() < rec.window_to_utc_ms.unwrap());
    // The Media view shows music, podcast, audiobook and the video.
    let daily = h
        .client
        .media_daily(&MediaDailyQuery {
            service: None,
            from_ms: t - DAY,
            to_ms: t + DAY,
            subject_id: None,
            media_types: vec![],
        })
        .await
        .unwrap();
    let mut types: Vec<(MediaType, String)> = daily
        .rows
        .iter()
        .map(|r| (r.media_type, r.name.clone()))
        .collect();
    types.sort();
    types.dedup();
    assert_eq!(
        types,
        [
            (MediaType::Video, "A Video Pod".to_owned()),
            (MediaType::Music, "Band".to_owned()),
            (MediaType::Podcast, "The Pod".to_owned()),
            (MediaType::Audiobook, "A Book".to_owned()),
        ]
    );
    assert!(daily.rows.iter().all(|r| r.services == ["spotify"]));
    let music: i64 = daily
        .rows
        .iter()
        .filter(|r| r.media_type == MediaType::Music)
        .map(|r| r.total_ms)
        .sum();
    assert_eq!(music, 300_000);
    // The same file again: nothing new.
    let again = h.import(path, ImportHint::Spotify).await;
    assert_eq!(
        (again.counts.inserted, again.counts.already_present),
        (0, 5)
    );
    let list = h.client.list_imports().await.unwrap();
    assert_eq!(list.len(), 2);
    // Removing the first keeps the plays (the second contains them),
    // removing the second deletes them.
    let left = h.client.remove_import(rec.id).await.unwrap();
    assert_eq!(left.len(), 1);
    let q = TotalsQuery {
        from_ms: t - DAY,
        to_ms: t + DAY,
        group_by: TotalsGroupBy::Kind,
        limit: 10,
    };
    assert_eq!(h.client.totals(&q).await.unwrap().rows[0].span_count, 5);
    assert!(h.client.remove_import(again.id).await.unwrap().is_empty());
    assert!(h.client.totals(&q).await.unwrap().rows.is_empty());
    assert!(matches!(
        h.client.import_status(again.id).await,
        Err(IpcError::Remote {
            code: ErrorCode::NotFound,
            ..
        })
    ));
    let disk = h.finish().await;
    for secret in [
        "203.0.113.77",
        "secretuser123",
        "TestPlatformXYZ",
        "UA-MARKER",
        "my_spotify_data_e2e_marker",
        "Secret Song",
    ] {
        assert!(!contains(&disk, secret), "{secret} reached the disk");
    }
}

#[tokio::test]
async fn youtube_views_are_counted_but_not_timed() {
    let mut h = start("imports-youtube", Limits::default()).await;
    let t = now_ms() - 2 * DAY;
    let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
    let history = serde_json::json!([
        {"header": "YouTube", "title": "Watched My Trip Vlog", "titleUrl": url,
         "subtitles": [{"name": "Some Channel", "url": "https://www.youtube.com/channel/UCxyz"}],
         "time": iso(t), "products": ["YouTube"], "activityControls": ["YouTube watch history"]},
        {"header": "YouTube", "title": "Watched My Trip Vlog", "titleUrl": url,
         "subtitles": [{"name": "Some Channel"}], "time": iso(t + 60_000)},
        {"header": "YouTube Music", "title": "Watched Song", "titleUrl": "https://music.youtube.com/watch?v=abcdefghijk",
         "subtitles": [{"name": "Band - Topic"}], "time": iso(t + 120_000)},
        {"header": "YouTube", "title": "Watched Buy Now", "titleUrl": "https://www.youtube.com/watch?v=adadadadada",
         "time": iso(t + 180_000), "details": [{"name": "From Google Ads"}]},
        {"header": "YouTube", "title": "Watched a video that has been removed", "time": iso(t + 240_000)},
        {"header": "YouTube", "title": "Searched for cats", "titleUrl": "https://www.youtube.com/results?search_query=cats", "time": iso(t)}
    ])
    .to_string();
    let rec = h
        .import(
            h.file("watch-history.json", history.as_bytes()),
            ImportHint::Youtube,
        )
        .await;
    assert_eq!(rec.state, ImportState::Done, "{rec:?}");
    assert_eq!(rec.kind, Some(ImportKind::Youtube));
    let c = rec.counts;
    assert_eq!(
        (
            c.entries,
            c.inserted,
            c.skipped_ads,
            c.skipped_removed,
            c.skipped_other
        ),
        (6, 3, 1, 1, 1),
        "{c:?}"
    );
    let views = h
        .client
        .media_views_daily(&MediaViewsDailyQuery {
            from_ms: t - DAY,
            to_ms: t + DAY,
            subject_id: None,
            media_types: vec![],
        })
        .await
        .unwrap();
    let total: u64 = views.rows.iter().map(|r| r.view_count).sum();
    assert_eq!(total, 3);
    let vlog = views
        .rows
        .iter()
        .find(|r| r.name == "My Trip Vlog")
        .unwrap();
    assert_eq!((vlog.view_count, vlog.media_type), (2, MediaType::Video));
    assert_eq!(vlog.channels, ["Some Channel"]);
    assert!(
        views
            .rows
            .iter()
            .any(|r| r.media_type == MediaType::Music && r.name == "Band")
    );
    // No time anywhere.
    let totals = h
        .client
        .totals(&TotalsQuery {
            from_ms: t - DAY,
            to_ms: t + DAY,
            group_by: TotalsGroupBy::Subject,
            limit: 10,
        })
        .await
        .unwrap();
    assert!(totals.rows.is_empty());
    let daily = h
        .client
        .media_daily(&MediaDailyQuery {
            service: None,
            from_ms: t - DAY,
            to_ms: t + DAY,
            subject_id: None,
            media_types: vec![],
        })
        .await
        .unwrap();
    assert!(daily.rows.is_empty());
    // A Spotify hint on this file fails with a clear message.
    let path = h.file("history.json", history.as_bytes());
    let id = h
        .client
        .import_file(path, ImportHint::Spotify)
        .await
        .unwrap()
        .id;
    let r = h.wait(id).await;
    assert_eq!(r.state, ImportState::Failed);
    assert!(r.message.unwrap().contains("not a Spotify"));
    let disk = h.finish().await;
    for secret in ["dQw4w9WgXcQ", "youtube.com/watch", "UCxyz", "watch-history"] {
        assert!(!contains(&disk, secret), "{secret} reached the disk");
    }
}

#[tokio::test]
async fn bad_files_are_refused() {
    let mut h = start("imports-refused", Limits::default()).await;
    let html = h.file("watch-history.html", b"<html></html>");
    assert!(
        h.refused(html, ImportHint::Auto)
            .await
            .contains("JSON format")
    );
    let html_json = h.file("watch-history.json", b"<!DOCTYPE html><html>");
    assert!(
        h.refused(html_json, ImportHint::Auto)
            .await
            .contains("JSON format")
    );
    let takeout = zip(&[(
        "Takeout/YouTube and YouTube Music/history/watch-history.html",
        b"<html></html>",
    )]);
    let takeout = h.file("takeout.zip", &takeout);
    assert!(
        h.refused(takeout, ImportHint::Auto)
            .await
            .contains("JSON format")
    );
    let utf16 = h.file("StreamingHistory_music_0.json", b"\xFF\xFE[\x00]\x00");
    assert!(h.refused(utf16, ImportHint::Auto).await.contains("UTF-16"));
    let txt = h.file("notes.txt", b"[]");
    assert!(
        h.refused(txt, ImportHint::Auto)
            .await
            .contains(".zip or .json")
    );
    let folder = h.tmp.path().join("folder.zip");
    std::fs::create_dir(&folder).unwrap();
    let folder = SecretString::new(folder.to_str().unwrap().to_owned());
    assert!(h.refused(folder, ImportHint::Auto).await.contains("folder"));
    assert!(
        h.refused(
            SecretString::new(r"\\server\share\x.zip".into()),
            ImportHint::Auto
        )
        .await
        .contains("network")
    );
    let not_zip = h.file("x.zip", b"this is not a zip");
    assert!(h.refused(not_zip, ImportHint::Auto).await.contains("ZIP"));
    let nothing = zip(&[("photos/a.jpg", b"x")]);
    let nothing = h.file("nothing.zip", &nothing);
    assert!(h.refused(nothing, ImportHint::Auto).await.contains("found"));
    // A zip bomb: an entry declaring more than 1 GiB is refused before
    // anything is read; one that lies about its size stops at the declared
    // size (the import fails, nothing was written).
    let mut bomb = zip(&[("Streaming_History_Audio_0.json", b"[]")]);
    let cd = bomb.len() - 22 - (46 + "Streaming_History_Audio_0.json".len());
    bomb[cd + 24..cd + 28].copy_from_slice(&(3000u32 << 20).to_le_bytes());
    let bomb = h.file("bomb.zip", &bomb);
    assert!(h.refused(bomb, ImportHint::Auto).await.contains("larger"));
    let big = format!(
        "[{}]",
        vec![r#"{"ts":"2024-01-01T00:00:00Z","ms_played":1}"#; 20_000].join(",")
    );
    let mut liar = zip(&[("Streaming_History_Audio_0.json", big.as_bytes())]);
    let cd = liar.len() - 22 - (46 + "Streaming_History_Audio_0.json".len());
    liar[cd + 24..cd + 28].copy_from_slice(&4096u32.to_le_bytes());
    liar[18 + 4..18 + 8].copy_from_slice(&4096u32.to_le_bytes());
    let liar = h.file("liar.zip", &liar);
    let id = h
        .client
        .import_file(liar, ImportHint::Auto)
        .await
        .unwrap()
        .id;
    let r = h.wait(id).await;
    assert_eq!(r.state, ImportState::Failed, "{r:?}");
    assert_eq!(r.counts.inserted, 0);
    // Nothing usable.
    let empty = h.file(
        "Streaming_History_Audio_1.json",
        br#"[{"ts":"2024-01-01T00:00:00Z","ms_played":1000,"master_metadata_track_name":"x"}]"#,
    );
    let id = h
        .client
        .import_file(empty, ImportHint::Auto)
        .await
        .unwrap()
        .id;
    let r = h.wait(id).await;
    assert_eq!(r.state, ImportState::Failed);
    assert!(r.message.unwrap().contains("shorter than 30 s"));
    h.finish().await;
}

/// A long JSON export (many short batches, so the import takes a while).
fn long_export(n: usize, t: i64) -> String {
    let mut s = String::from("[");
    for i in 0..n {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            r#"{{"ts":"{}","ms_played":60000,"master_metadata_track_name":"Song {}","master_metadata_album_artist_name":"Band {}"}}"#,
            iso(t + i as i64 * 120_000),
            i % 500,
            i % 50
        ));
    }
    s.push(']');
    s
}

#[tokio::test]
async fn imports_can_be_cancelled_and_stop_with_the_engine() {
    // Enough batches to observe a running import. The ignored benchmark covers large exports.
    const PLAYS: usize = 6_000;
    let limits = Limits {
        batch: 20,
        ..Limits::default()
    };
    let mut h = start("imports-cancel", limits).await;
    let t = now_ms() - 200 * DAY;
    let export = long_export(PLAYS, t);
    let path = h.file("Streaming_History_Audio_2020.json", export.as_bytes());
    let rec = h
        .client
        .import_file(path.clone(), ImportHint::Auto)
        .await
        .unwrap();
    // A second import while one runs is refused.
    assert!(matches!(
        h.client.import_file(path.clone(), ImportHint::Auto).await,
        Err(IpcError::Remote {
            code: ErrorCode::Conflict,
            ..
        })
    ));
    // Wait until it writes, then cancel.
    for _ in 0..400 {
        let r = h.client.import_status(rec.id).await.unwrap();
        if r.progress.is_some_and(|p| {
            p.phase == twologit_core::query::ImportPhase::Writing && p.entries_done > 100
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let r = h.client.cancel_import(rec.id).await.unwrap();
    assert_eq!(r.state, ImportState::Cancelled, "{r:?}");
    assert!(r.counts.inserted < PLAYS as u64);
    assert!(matches!(
        h.client.cancel_import(rec.id).await,
        Err(IpcError::Remote {
            code: ErrorCode::Conflict,
            ..
        })
    ));
    // Importing again completes it; the cancelled import can be removed.
    let done = h.import(path.clone(), ImportHint::Auto).await;
    assert_eq!(done.state, ImportState::Done);
    assert_eq!(done.counts.imported, PLAYS as u64);
    h.client.remove_import(rec.id).await.unwrap();
    // An import running when the engine stops ends cleanly as cancelled.
    let path2 = h.file(
        "Streaming_History_Audio_2021.json",
        long_export(PLAYS, t + 100 * DAY).as_bytes(),
    );
    let running = h.client.import_file(path2, ImportHint::Auto).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.stop().await;
    let db_path = walk(h.paths.data_dir())
        .into_iter()
        .find(|p| p.extension().is_some_and(|e| e == "db" || e == "sqlite"))
        .expect("database file");
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let (state, message): (String, Option<String>) = conn
        .query_row(
            "SELECT state, message FROM file_imports WHERE id = ?1",
            [running.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(state == "cancelled" || state == "done", "{state}");
    if state == "cancelled" {
        assert!(message.unwrap().contains("engine stopped"));
    }
}

/// Measurement, not a regular test (run with `--release -- --ignored
/// --nocapture`): peak working set of this process while 300 000 Spotify
/// plays are imported from a ZIP. The ZIP is written to disk first in a
/// streaming way, so generating it does not raise the peak.
#[tokio::test]
#[ignore = "measurement: run with --release -- --ignored --nocapture"]
async fn large_import_peak_memory() {
    const PLAYS: usize = 300_000;
    let mut h = start("imports-large", Limits::default()).await;
    let t = now_ms() - 400 * DAY;
    let path = h.tmp.path().join("my_spotify_data.zip");
    write_large_zip(&path, PLAYS, t);
    let (peak0, ws0) = peak_and_current_working_set();
    let started = std::time::Instant::now();
    let rec = h
        .client
        .import_file(
            SecretString::new(path.to_str().unwrap().to_owned()),
            ImportHint::Auto,
        )
        .await
        .unwrap();
    let mut r = rec.clone();
    let mut checked = None;
    for _ in 0..12_000 {
        r = h.client.import_status(rec.id).await.unwrap();
        if r.state != ImportState::Running {
            break;
        }
        if checked.is_none()
            && r.progress
                .is_some_and(|p| p.phase != twologit_core::query::ImportPhase::Checking)
        {
            checked = Some(started.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let elapsed = started.elapsed();
    println!(
        "check pass {:.1} s",
        checked.unwrap_or_default().as_secs_f64()
    );
    let (peak1, ws1) = peak_and_current_working_set();
    // Re-import (all present) and removal timings.
    let t2 = std::time::Instant::now();
    let again = h
        .client
        .import_file(
            SecretString::new(path.to_str().unwrap().to_owned()),
            ImportHint::Auto,
        )
        .await
        .unwrap();
    let again = h.wait(again.id).await;
    let reimport = t2.elapsed();
    let t3 = std::time::Instant::now();
    h.client.remove_import(again.id).await.unwrap();
    h.client.remove_import(rec.id).await.unwrap();
    let removal = t3.elapsed();
    let (peak2, _) = peak_and_current_working_set();
    println!(
        "imported {} plays ({} entries) in {:.1} s; working set {:.1} MB before, peak {:.1} MB \
         during (peak before {:.1} MB), {:.1} MB after; re-import {:.1} s ({} present); removing \
         both {:.1} s; peak overall {:.1} MB; zip {:.1} MB",
        r.counts.inserted,
        r.counts.entries,
        elapsed.as_secs_f64(),
        ws0 as f64 / 1048576.0,
        peak1 as f64 / 1048576.0,
        peak0 as f64 / 1048576.0,
        ws1 as f64 / 1048576.0,
        reimport.as_secs_f64(),
        again.counts.already_present,
        removal.as_secs_f64(),
        peak2 as f64 / 1048576.0,
        std::fs::metadata(&path).unwrap().len() as f64 / 1048576.0,
    );
    assert_eq!(r.state, ImportState::Done, "{r:?}");
    assert_eq!(r.counts.inserted as usize, PLAYS);
    h.finish().await;
}

/// A ZIP of several extended-history files, written entry by entry with a
/// data descriptor (sizes in the central directory only).
fn write_large_zip(path: &Path, plays: usize, t: i64) {
    use std::io::BufWriter;
    let mut out = BufWriter::new(std::fs::File::create(path).unwrap());
    let mut written: u64 = 0;
    let mut central = Vec::new();
    let per_file = 20_000;
    for f in 0..plays.div_ceil(per_file) {
        let name = format!("Spotify Extended Streaming History/Streaming_History_Audio_{f}.json");
        let offset = written as u32;
        let mut local = Vec::new();
        local.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        local.extend_from_slice(&20u16.to_le_bytes());
        local.extend_from_slice(&0x0808u16.to_le_bytes());
        local.extend_from_slice(&8u16.to_le_bytes());
        local.extend_from_slice(&[0; 16]);
        local.extend_from_slice(&(name.len() as u16).to_le_bytes());
        local.extend_from_slice(&0u16.to_le_bytes());
        local.extend_from_slice(name.as_bytes());
        out.write_all(&local).unwrap();
        written += local.len() as u64;
        struct Counting<W> {
            inner: W,
            n: u64,
        }
        impl<W: Write> Write for Counting<W> {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                let n = self.inner.write(b)?;
                self.n += n as u64;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.inner.flush()
            }
        }
        let mut enc = flate2::write::DeflateEncoder::new(
            Counting {
                inner: &mut out,
                n: 0,
            },
            flate2::Compression::fast(),
        );
        let mut crc = crc32fast::Hasher::new();
        let mut size: u64 = 0;
        let mut put = |enc: &mut flate2::write::DeflateEncoder<_>, s: &str| {
            enc.write_all(s.as_bytes()).unwrap();
            crc.update(s.as_bytes());
            size += s.len() as u64;
        };
        put(&mut enc, "[");
        let first = f * per_file;
        for i in first..(first + per_file).min(plays) {
            let entry = format!(
                r#"{}{{"ts":"{}","username":"u","platform":"windows","ms_played":{},"conn_country":"ZZ","ip_addr":"203.0.113.9","master_metadata_track_name":"Song {}","master_metadata_album_artist_name":"Artist {}","master_metadata_album_album_name":"Album {}","spotify_track_uri":"spotify:track:{:022}","episode_name":null,"episode_show_name":null,"spotify_episode_uri":null,"reason_start":"trackdone","reason_end":"trackdone","shuffle":false,"skipped":false,"offline":false,"offline_timestamp":0,"incognito_mode":false}}"#,
                if i == first { "" } else { "," },
                iso(t + i as i64 * 100_000),
                60_000 + (i % 120) * 1000,
                i % 30_000,
                i % 3_000,
                i % 6_000,
                i % 30_000
            );
            put(&mut enc, &entry);
        }
        put(&mut enc, "]");
        let counting = enc.finish().unwrap();
        let compressed = counting.n;
        let crc = crc.finalize();
        written += compressed;
        let mut desc = Vec::new();
        desc.extend_from_slice(&0x0807_4b50u32.to_le_bytes());
        desc.extend_from_slice(&crc.to_le_bytes());
        desc.extend_from_slice(&(compressed as u32).to_le_bytes());
        desc.extend_from_slice(&(size as u32).to_le_bytes());
        out.write_all(&desc).unwrap();
        written += desc.len() as u64;
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0808u16.to_le_bytes());
        central.extend_from_slice(&8u16.to_le_bytes());
        central.extend_from_slice(&[0; 4]);
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(compressed as u32).to_le_bytes());
        central.extend_from_slice(&(size as u32).to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0; 12]);
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = written as u32;
    out.write_all(&central).unwrap();
    let n = plays.div_ceil(per_file) as u16;
    let mut eocd = Vec::new();
    eocd.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd.extend_from_slice(&[0; 4]);
    eocd.extend_from_slice(&n.to_le_bytes());
    eocd.extend_from_slice(&n.to_le_bytes());
    eocd.extend_from_slice(&(central.len() as u32).to_le_bytes());
    eocd.extend_from_slice(&cd_offset.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    out.write_all(&eocd).unwrap();
    out.flush().unwrap();
}

fn peak_and_current_working_set() -> (usize, usize) {
    use windows::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: the current process's pseudo handle and a sized struct.
    unsafe {
        let _ = K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb);
    }
    (c.PeakWorkingSetSize, c.WorkingSetSize)
}

fn play_json(t: i64, title: &str, ms: i64) -> serde_json::Value {
    serde_json::json!({"ts": iso(t), "ms_played": ms, "master_metadata_track_name": title,
                       "master_metadata_album_artist_name": "Band"})
}

#[tokio::test]
async fn a_single_file_after_the_full_export_hides_nothing() {
    let mut h = start("imports-single", Limits::default()).await;
    let t = now_ms() - 10 * DAY;
    let audio: Vec<_> = (0..6)
        .map(|i| play_json(t + i * 3_600_000, "Song", 120_000))
        .collect();
    let video = serde_json::json!([
        {"ts": iso(t + 90 * 60_000), "ms_played": 60_000, "episode_name": "A Video", "episode_show_name": "Show"},
        {"ts": iso(t + 150 * 60_000), "ms_played": 60_000, "episode_name": "B Video", "episode_show_name": "Show"}
    ]);
    let full = zip(&[
        (
            "Spotify Extended Streaming History/Streaming_History_Audio_2025.json",
            serde_json::Value::from(audio.clone())
                .to_string()
                .as_bytes(),
        ),
        (
            "Spotify Extended Streaming History/Streaming_History_Video_2025.json",
            video.to_string().as_bytes(),
        ),
    ]);
    let rec = h.import(h.file("full.zip", &full), ImportHint::Auto).await;
    assert_eq!(
        (rec.state, rec.counts.inserted, rec.mirror),
        (ImportState::Done, 8, true)
    );
    // Later, only the audio file of a newer export (it covers the videos'
    // time and a later play, but contains no video plays).
    let mut newer = audio;
    newer.push(play_json(t + 2 * DAY, "Song 2", 120_000));
    let part = h.file(
        "Streaming_History_Audio_2026.json",
        serde_json::Value::from(newer).to_string().as_bytes(),
    );
    let rec = h.import(part, ImportHint::Auto).await;
    assert_eq!(rec.state, ImportState::Done, "{rec:?}");
    assert!(!rec.mirror);
    assert_eq!((rec.counts.inserted, rec.counts.hidden), (1, 0));
    let daily = h
        .client
        .media_daily(&MediaDailyQuery {
            service: None,
            from_ms: t - DAY,
            to_ms: t + 3 * DAY,
            subject_id: None,
            media_types: vec![MediaType::Video],
        })
        .await
        .unwrap();
    assert_eq!(daily.rows.len(), 2, "video plays are still shown");
    h.finish().await;
}

#[tokio::test]
async fn deep_nesting_in_a_zip_fails_without_memory() {
    let mut h = start("imports-deep", Limits::default()).await;
    let bytes = {
        let deep = "[".repeat(8 << 20);
        zip(&[("Streaming_History_Audio_0.json", deep.as_bytes())])
    };
    assert!(bytes.len() < 200_000, "deflates to {} bytes", bytes.len());
    let path = h.file("deep.zip", &bytes);
    drop(bytes);
    let (peak0, _) = peak_and_current_working_set();
    let id = h
        .client
        .import_file(path, ImportHint::Auto)
        .await
        .unwrap()
        .id;
    let r = h.wait(id).await;
    let (peak1, _) = peak_and_current_working_set();
    assert_eq!(r.state, ImportState::Failed);
    assert!(r.message.unwrap().contains("nested"));
    assert!(
        peak1.saturating_sub(peak0) < 32 << 20,
        "peak grew by {} MiB",
        (peak1 - peak0) >> 20
    );
    h.finish().await;
}

#[tokio::test]
async fn takeout_youtube_files_are_recognised_by_their_entries() {
    let mut h = start("imports-takeout", Limits::default()).await;
    let t = now_ms() - DAY;
    let watches = serde_json::json!([
        {"header": "YouTube", "title": "Angesehen: Ein Video", "titleUrl": "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "time": iso(t)}
    ]);
    let searches = serde_json::json!([
        {"header": "YouTube", "title": "Gesucht nach: Katzen", "titleUrl": "https://www.youtube.com/results?search_query=katzen", "time": iso(t)}
    ]);
    let takeout = zip(&[
        (
            "Takeout/YouTube und YouTube Music/Verlauf/Wiedergabeverlauf.json",
            watches.to_string().as_bytes(),
        ),
        (
            "Takeout/YouTube und YouTube Music/Verlauf/Suchverlauf.json",
            searches.to_string().as_bytes(),
        ),
    ]);
    let rec = h
        .import(h.file("takeout.zip", &takeout), ImportHint::Auto)
        .await;
    assert_eq!(rec.state, ImportState::Done, "{rec:?}");
    assert_eq!(
        (rec.counts.entries, rec.counts.inserted),
        (1, 1),
        "only the watch history is read"
    );
    let only_searches = zip(&[(
        "Takeout/YouTube und YouTube Music/Verlauf/Suchverlauf.json",
        searches.to_string().as_bytes(),
    )]);
    let msg = h
        .refused(h.file("searches.zip", &only_searches), ImportHint::Auto)
        .await;
    assert!(msg.contains("found"), "{msg}");
    h.finish().await;
}

/// A part of a large Takeout export: a 12 GB video first, the history behind
/// it, so sizes and offsets need ZIP64. The file is sparse (a few KB on disk).
fn huge_takeout(path: &Path, history: &[u8]) {
    use std::io::{Seek, SeekFrom};
    const VIDEO: u64 = 12 << 30;
    let entry = |name: &str, crc: u32, size: u64, offset: u64| {
        let field = |v: u64| v.min(0xFFFF_FFFF) as u32;
        let mut extra = Vec::new();
        for v in [size, size, offset] {
            if v >= 0xFFFF_FFFF {
                extra.extend_from_slice(&v.to_le_bytes());
            }
        }
        let mut h = Vec::new();
        h.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        h.extend_from_slice(&[45, 0, 45, 0, 0, 8, 0, 0, 0, 0, 0, 0]);
        h.extend_from_slice(&crc.to_le_bytes());
        h.extend_from_slice(&field(size).to_le_bytes());
        h.extend_from_slice(&field(size).to_le_bytes());
        h.extend_from_slice(&(name.len() as u16).to_le_bytes());
        h.extend_from_slice(&(extra.len() as u16 + 4).to_le_bytes());
        h.extend_from_slice(&[0; 10]);
        h.extend_from_slice(&field(offset).to_le_bytes());
        h.extend_from_slice(name.as_bytes());
        h.extend_from_slice(&1u16.to_le_bytes());
        h.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        h.extend_from_slice(&extra);
        h
    };
    let name = "Takeout/YouTube and YouTube Music/history/watch-history.json";
    let crc = crc32fast::hash(history);
    let mut tail = Vec::new();
    tail.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    tail.extend_from_slice(&[45, 0, 0, 8, 0, 0, 0, 0, 0, 0]);
    tail.extend_from_slice(&crc.to_le_bytes());
    tail.extend_from_slice(&(history.len() as u32).to_le_bytes());
    tail.extend_from_slice(&(history.len() as u32).to_le_bytes());
    tail.extend_from_slice(&(name.len() as u16).to_le_bytes());
    tail.extend_from_slice(&0u16.to_le_bytes());
    tail.extend_from_slice(name.as_bytes());
    tail.extend_from_slice(history);
    let start = VIDEO + 100;
    let cd_offset = start + tail.len() as u64;
    let mut cd = entry(
        "Takeout/YouTube and YouTube Music/videos/a.mp4",
        0,
        VIDEO,
        0,
    );
    cd.extend(entry(name, crc, history.len() as u64, start));
    tail.extend_from_slice(&cd);
    let record = start + tail.len() as u64;
    tail.extend_from_slice(&0x0606_4b50u32.to_le_bytes());
    tail.extend_from_slice(&44u64.to_le_bytes());
    tail.extend_from_slice(&[45, 0, 45, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    for v in [2, 2, cd.len() as u64, cd_offset] {
        tail.extend_from_slice(&v.to_le_bytes());
    }
    tail.extend_from_slice(&0x0706_4b50u32.to_le_bytes());
    tail.extend_from_slice(&0u32.to_le_bytes());
    tail.extend_from_slice(&record.to_le_bytes());
    tail.extend_from_slice(&1u32.to_le_bytes());
    tail.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    tail.extend_from_slice(&[0; 4]);
    tail.extend_from_slice(&[0xFF; 12]);
    tail.extend_from_slice(&0u16.to_le_bytes());

    let mut file = std::fs::File::create(path).unwrap();
    // Without the sparse flag Windows would write 12 GB of zeros.
    let sparse = std::process::Command::new("fsutil")
        .args(["sparse", "setflag"])
        .arg(path)
        .status()
        .unwrap();
    assert!(sparse.success(), "the test file could not be made sparse");
    file.seek(SeekFrom::Start(start)).unwrap();
    file.write_all(&tail).unwrap();
}

#[tokio::test]
async fn a_huge_takeout_part_is_imported_and_parts_without_history_say_so() {
    let mut h = start("imports-huge", Limits::default()).await;
    let watches = serde_json::json!([
        {"header": "YouTube", "title": "Watched A video", "titleUrl": "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "time": iso(now_ms() - DAY)}
    ]);
    let path = h.tmp.path().join("takeout-001.zip");
    huge_takeout(&path, watches.to_string().as_bytes());
    assert!(std::fs::metadata(&path).unwrap().len() > 12 << 30);
    let rec = h
        .import(
            SecretString::new(path.to_str().unwrap().to_owned()),
            ImportHint::Youtube,
        )
        .await;
    assert_eq!(rec.state, ImportState::Done, "{rec:?}");
    assert_eq!((rec.counts.entries, rec.counts.inserted), (1, 1));

    // A part with only videos: a code of its own, so the dashboard goes on
    // with the next part.
    let videos = zip(&[("Takeout/YouTube and YouTube Music/videos/b.mp4", b"x")]);
    let videos = h.file("takeout-002.zip", &videos);
    assert!(matches!(
        h.client.import_file(videos, ImportHint::Youtube).await,
        Err(IpcError::Remote {
            code: ErrorCode::NotFound,
            ..
        })
    ));
    h.finish().await;
}

#[tokio::test]
async fn many_video_descriptions_do_not_hide_the_history() {
    let mut h = start("imports-videos", Limits::default()).await;
    let watches = serde_json::json!([
        {"header": "YouTube", "title": "Angesehen: Ein Video", "titleUrl": "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "time": iso(now_ms() - DAY)}
    ])
    .to_string();
    let names: Vec<String> = (0..200)
        .map(|i| format!("Takeout/YouTube/videos/clip {i}.json"))
        .collect();
    // Many folders with JSON files and no history: nothing found, not an error.
    let folders: Vec<String> = (0..100)
        .map(|i| format!("Takeout/YouTube/folder {i}/a.json"))
        .collect();
    let entries: Vec<(&str, &[u8])> = folders.iter().map(|n| (n.as_str(), &b"[{}]"[..])).collect();
    let folders = h.file("folders.zip", &zip(&entries));
    assert!(matches!(
        h.client.import_file(folders, ImportHint::Youtube).await,
        Err(IpcError::Remote {
            code: ErrorCode::NotFound,
            ..
        })
    ));
    for history in [
        "Verlauf/Wiedergabeverlauf.json",
        "history/watch-history.json",
    ] {
        let history = format!("Takeout/YouTube/{history}");
        let mut entries: Vec<(&str, &[u8])> =
            names.iter().map(|n| (n.as_str(), &b"[{}]"[..])).collect();
        entries.push((&history, watches.as_bytes()));
        let file = h.file("takeout.zip", &zip(&entries));
        let rec = h.import(file, ImportHint::Youtube).await;
        assert_eq!(rec.state, ImportState::Done, "{rec:?}");
        assert_eq!(rec.counts.entries, 1);
    }
    h.finish().await;
}

#[tokio::test]
async fn a_list_is_read_then_imported_by_key() {
    use twologit_core::query::{BookQuery, ListSource, MediaLibraryQuery};
    let mut h = start("lists", Limits::default()).await;
    let shows = b"key,s_id,series_name,s_no,ep_no,created_at,bulk_type,is_followed\n\
        user-series-1,11,Secret Show,,,2021-01-01 00:00:00,,true\n\
        watch-episode-1,11,Secret Show,1,1,2021-11-12 12:00:00,,\n\
        user-series-2,12,Left Out,,,2021-01-01 00:00:00,,true\n";
    let data = zip(&[("tracking-prod-records-v2.csv", shows)]);
    let path = h.file("tv-time-someone.zip", &data);
    let source = ListSource::Tvtime;
    let file = h.client.read_list_file(source, path.clone(), 0).await;
    let file = file.unwrap();
    assert_eq!((file.total, file.skipped), (2, 0));
    let library = MediaLibraryQuery::default();
    let before = h.client.list_media(&library).await.unwrap();
    assert_eq!(before.total, 0, "reading writes nothing");

    let picked = vec![file.items[1].key.clone()];
    let done = h
        .client
        .import_list_file(source, path.clone(), picked)
        .await
        .unwrap();
    assert_eq!((done.added, done.updated, done.unchanged), (1, 0, 0));
    let shows = h.client.list_media(&library).await.unwrap();
    assert_eq!(
        (shows.total, shows.items[0].name.as_str()),
        (1, "Secret Show")
    );
    let said = h.client.imported_title(shows.items[0].subject_id).await;
    assert_eq!(said.unwrap().episodes.len(), 1);
    let wrong = vec!["nothing".to_owned()];
    let wrong = h.client.import_list_file(source, path, wrong).await;
    assert!(wrong.is_err());

    let csv = h.file(
        "goodreads.csv",
        b"Title,Author,Exclusive Shelf,Book Id\nA Book,Someone,read,1\n",
    );
    let source = ListSource::Goodreads;
    let done = h
        .client
        .import_list_file(source, csv, vec!["1".into()])
        .await;
    assert_eq!(done.unwrap().added, 1);
    let books = h.client.list_books(BookQuery::default()).await.unwrap();
    assert_eq!(books.total, 1);

    h.engine.take().unwrap().shutdown().await;
    for file in walk(h.tmp.path().join("home").as_path()) {
        let bytes = std::fs::read(&file).unwrap_or_default();
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(!has(b"tv-time-someone"), "{}", file.display());
        if file.extension().is_some_and(|e| e == "log") {
            assert!(!has(b"Secret Show"), "no titles in the log");
        }
    }
}

#[tokio::test]
async fn letterboxd_export_is_read_then_imported() {
    use twologit_core::query::{LetterboxdQuery, MediaLibraryQuery};
    let mut h = start("letterboxd", Limits::default()).await;
    let data = zip(&[
        (
            "diary.csv",
            b"Date,Name,Year,Letterboxd URI,Rating,Rewatch,Tags,Watched Date\n\
              2024-03-02,Secret Film,2019,https://boxd.it/a,4,,,2024-03-01\n",
        ),
        ("watchlist.csv", b"Date,Name,Year\n2024-03-02,Later,2030\n"),
    ]);
    let path = h.file("letterboxd-someone.zip", &data);
    let page = h.client.read_letterboxd_file(path, 0).await.unwrap();
    assert_eq!(page.total, 2);
    let library = MediaLibraryQuery::default();
    let before = h.client.list_media(&library).await.unwrap();
    assert_eq!(before.total, 0, "reading writes nothing");

    let done = h.client.import_letterboxd(page.items).await.unwrap();
    assert_eq!((done.added, done.updated, done.unchanged), (2, 0, 0));
    assert_eq!(h.client.list_media(&library).await.unwrap().total, 2);
    let sent = LetterboxdQuery {
        sent: true,
        ..LetterboxdQuery::default()
    };
    let sent = h.client.list_letterboxd(sent).await.unwrap();
    assert_eq!(
        (sent.items[0].title.as_str(), sent.total),
        ("Secret Film", 1)
    );

    // A history import does not take it, and nothing names the file.
    let csv = h.file("diary.csv", b"Name,Year\n");
    let refused = h.client.import_file(csv, ImportHint::Auto).await;
    assert!(matches!(
        refused,
        Err(IpcError::Remote {
            code: ErrorCode::BadRequest,
            ..
        })
    ));
    h.engine.take().unwrap().shutdown().await;
    for file in walk(h.tmp.path().join("home").as_path()) {
        let bytes = std::fs::read(&file).unwrap_or_default();
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(!has(b"letterboxd-someone"), "{}", file.display());
        if file.extension().is_some_and(|e| e == "log") {
            assert!(!has(b"Secret Film"), "no titles in the log");
        }
    }
}
