//! Media servers through a real engine and the real client, against fake
//! Jellyfin, Plex (and plex.tv) and Cinemeta servers (HTTP + WebSocket on
//! 127.0.0.1) and a fake Stremio caller. Nothing leaves this PC.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::Message;
use twologit_core::AppPaths;
use twologit_core::query::{
    HistoryAvailability, MediaDailyQuery, MediaServerKind, MediaServerRecord, PlexPinState,
    ServerConnection, SpotifySignInState, StremioSettings, TraktStatus,
};
use twologit_core::secret::SecretString;
use twologit_engine::{
    Engine, EngineOptions, EngineSettings, FakeSessions, MediaBackend, ServersConfig,
};
use twologit_ipc::{Client, ErrorCode, IpcError};

// ---------------------------------------------------------------- fake HTTP + WebSocket server

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

#[derive(Default)]
struct FakeState {
    routes: HashMap<String, (u16, String)>,
    /// (path, text the request body contains, status, reply), checked first.
    body_routes: Vec<(String, String, u16, String)>,
    /// Generated answers (full path with query, body), checked before all.
    handler: Option<Handler>,
    seen: Vec<Seen>,
    ws_received: Vec<String>,
    ws_paths: Vec<String>,
}

type Handler = Arc<dyn Fn(&str, &str) -> Option<(u16, String)> + Send + Sync>;

#[derive(Clone)]
struct Fake {
    addr: SocketAddr,
    state: Arc<Mutex<FakeState>>,
    push: broadcast::Sender<String>,
}

impl Fake {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let (push, _) = broadcast::channel(64);
        let fake = Self { addr, state, push };
        let f = fake.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let f = f.clone();
                tokio::spawn(async move { f.serve(stream).await });
            }
        });
        fake
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn route(&self, path: &str, status: u16, body: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .routes
            .insert(path.into(), (status, body.into()));
    }

    fn route_body(&self, path: &str, needle: &str, status: u16, body: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .body_routes
            .insert(0, (path.into(), needle.into(), status, body.into()));
    }

    fn seen(&self, path_start: &str) -> Vec<Seen> {
        self.state
            .lock()
            .unwrap()
            .seen
            .iter()
            .filter(|s| s.path.starts_with(path_start))
            .cloned()
            .collect()
    }

    async fn serve(&self, mut stream: TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_len = loop {
            let n = match stream.read(&mut chunk).await {
                Ok(n) if n > 0 => n,
                _ => return,
            };
            buf.extend_from_slice(&chunk[..n]);
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
        };
        let (method, path, headers) = {
            let mut h = [httparse::EMPTY_HEADER; 64];
            let mut req = httparse::Request::new(&mut h);
            req.parse(&buf[..head_len]).unwrap();
            let headers: HashMap<String, String> = req
                .headers
                .iter()
                .map(|h| {
                    (
                        h.name.to_ascii_lowercase(),
                        String::from_utf8_lossy(h.value).into_owned(),
                    )
                })
                .collect();
            (
                req.method.unwrap().to_owned(),
                req.path.unwrap().to_owned(),
                headers,
            )
        };
        if headers
            .get("upgrade")
            .is_some_and(|u| u.eq_ignore_ascii_case("websocket"))
        {
            self.state.lock().unwrap().ws_paths.push(path.clone());
            let io = Prefixed {
                pre: buf,
                pos: 0,
                inner: stream,
            };
            let Ok(ws) = tokio_tungstenite::accept_async(io).await else {
                return;
            };
            let (mut tx, mut rx) = ws.split();
            let mut push = self.push.subscribe();
            let state = self.state.clone();
            loop {
                tokio::select! {
                    m = push.recv() => match m {
                        Ok(text) => if tx.send(Message::text(text)).await.is_err() { return },
                        Err(_) => return,
                    },
                    m = rx.next() => match m {
                        Some(Ok(Message::Text(t))) => state.lock().unwrap().ws_received.push(t.to_string()),
                        Some(Ok(_)) => {}
                        _ => return,
                    },
                }
            }
        }
        let length: usize = headers
            .get("content-length")
            .and_then(|l| l.parse().ok())
            .unwrap_or(0);
        let mut body = buf[head_len..].to_vec();
        while body.len() < length {
            let n = stream.read(&mut chunk).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        let route = path.split('?').next().unwrap_or("").to_owned();
        let (status, reply) = {
            let mut s = self.state.lock().unwrap();
            s.seen.push(Seen {
                method,
                path: path.clone(),
                headers,
                body: String::from_utf8_lossy(&body).into_owned(),
            });
            let body_text = String::from_utf8_lossy(&body).into_owned();
            let generated = s.handler.as_ref().and_then(|h| h(&path, &body_text));
            generated
                .or_else(|| {
                    s.body_routes
                        .iter()
                        .find(|(p, needle, _, _)| {
                            *p == route && body_text.contains(needle.as_str())
                        })
                        .map(|(_, _, status, reply)| (*status, reply.clone()))
                        .or_else(|| s.routes.get(&route).cloned())
                })
                .unwrap_or((404, "{}".into()))
        };
        let head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            reply.len()
        );
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(reply.as_bytes()).await;
    }
}

/// A stream that first replays bytes already read.
struct Prefixed {
    pre: Vec<u8>,
    pos: usize,
    inner: TcpStream,
}

impl AsyncRead for Prefixed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos < self.pre.len() {
            let n = (self.pre.len() - self.pos).min(buf.remaining());
            let start = self.pos;
            buf.put_slice(&self.pre[start..start + n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Prefixed {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------- engine helpers

struct Harness {
    _tmp: tempfile::TempDir,
    paths: AppPaths,
    engine: Option<Engine>,
    client: Client,
}

async fn start(name: &str, servers: ServersConfig) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe_name = format!(r"\\.\pipe\2LogIt.test.{name}.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe_name.clone(),
        settings: EngineSettings {
            media_backend: Some(MediaBackend::Fake(FakeSessions::new())),
            servers: Some(servers),
            ..EngineSettings::without_tracking()
        },
    })
    .expect("engine starts");
    let client = Client::connect(&pipe_name).await.unwrap();
    Harness {
        _tmp: tmp,
        paths,
        engine: Some(engine),
        client,
    }
}

impl Harness {
    async fn wait_server(
        &mut self,
        id: i64,
        what: &str,
        ok: impl Fn(&MediaServerRecord) -> bool,
    ) -> MediaServerRecord {
        for _ in 0..200 {
            let r = self.client.media_server_status(id).await.unwrap();
            if ok(&r) {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!(
            "server never showed: {what}: {:?}",
            self.client.media_server_status(id).await
        );
    }

    async fn wait_playing(
        &mut self,
        what: &str,
        ok: impl Fn(&[twologit_core::query::MediaNowPlaying]) -> bool,
    ) -> Vec<twologit_core::query::MediaNowPlaying> {
        for _ in 0..200 {
            let s = self.client.media_status().await.unwrap();
            if ok(&s.now_playing) {
                return s.now_playing;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!(
            "now playing never showed: {what}: {:?}",
            self.client.media_status().await
        );
    }

    /// Shut down, then return everything 2LogIt wrote to disk.
    async fn finish(mut self) -> Vec<u8> {
        self.client.shutdown().await.unwrap();
        self.engine.take().unwrap().shutdown().await;
        let mut all = Vec::new();
        for dir in [self.paths.data_dir(), self.paths.config_dir()] {
            for entry in walk(dir) {
                all.extend(std::fs::read(entry).unwrap_or_default());
            }
        }
        all
    }
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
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

#[tokio::test]
async fn trakt_commands_are_available_on_the_engine_pipe() {
    let mut harness = start("trakt-commands", ServersConfig::default()).await;
    let client = &mut harness.client;
    assert_eq!(client.trakt_status().await.unwrap(), TraktStatus::default());
    assert!(matches!(
        client.trakt_sign_in_start("invalid client id".into()).await,
        Err(IpcError::Remote {
            code: ErrorCode::BadRequest,
            ..
        })
    ));
    assert!(matches!(
        client.trakt_sync_now().await,
        Err(IpcError::Remote {
            code: ErrorCode::Conflict,
            ..
        })
    ));
    assert_eq!(
        client.trakt_sign_in_poll(1).await.unwrap().state,
        SpotifySignInState::Expired
    );
    assert_eq!(
        client.trakt_disconnect().await.unwrap(),
        TraktStatus::default()
    );
    harness.finish().await;
}

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

fn code_of<T: std::fmt::Debug>(r: Result<T, IpcError>) -> ErrorCode {
    match r {
        Err(IpcError::Remote { code, .. }) => code,
        other => panic!("expected an engine error, got {other:?}"),
    }
}

const USER: &str = "0123456789abcdef0123456789abcdef";
const JF_TOKEN: &str = "tok-jellyfin-1234567890";
const PASSWORD: &str = "correct horse battery";

fn jf_session(user: &str, paused: bool) -> serde_json::Value {
    serde_json::json!({
        "Id": format!("sess-{user}"), "UserId": user, "DeviceName": "Living Room",
        "Client": "Jellyfin Android TV",
        "NowPlayingItem": {"Type": "Episode", "Name": "Pilot", "SeriesName": "Fake Show",
                           "ParentIndexNumber": 1, "IndexNumber": 2, "RunTimeTicks": 13_000_000_000i64},
        "PlayState": {"IsPaused": paused}
    })
}

#[tokio::test]
async fn jellyfin_sign_in_live_sessions_and_history() {
    let jf = Fake::start().await;
    jf.route(
        "/System/Info/Public",
        200,
        r#"{"ServerName":"Fake Jellyfin","Version":"10.10.3","Id":"jf-server-1"}"#,
    );
    jf.route("/Sessions", 200, "[]");
    let mut h = start("servers-jf", ServersConfig::default()).await;

    // Addresses: plain http only on the local network.
    assert_eq!(
        code_of(
            h.client
                .add_media_server(
                    MediaServerKind::Jellyfin,
                    "http://8.8.8.8:8096".into(),
                    None
                )
                .await
        ),
        ErrorCode::BadRequest
    );
    let server = h
        .client
        .add_media_server(
            MediaServerKind::Jellyfin,
            format!("{}/", jf.url()),
            Some("Home".into()),
        )
        .await
        .unwrap();
    assert_eq!(server.base_url, jf.url());
    assert_eq!(server.connection, ServerConnection::SignedOut);
    assert!(!server.signed_in);
    let id = server.id;
    let test = h.client.test_media_server(id).await.unwrap();
    assert!(test.reachable && !test.tls);
    assert_eq!(test.server_name.as_deref(), Some("Fake Jellyfin"));

    // A wrong password is refused; the right one gives a token.
    jf.route("/Users/AuthenticateByName", 401, "{}");
    assert_eq!(
        code_of(
            h.client
                .jellyfin_sign_in(id, "me".into(), SecretString::new("wrong".into()))
                .await
        ),
        ErrorCode::BadRequest
    );
    jf.route(
        "/Users/AuthenticateByName",
        200,
        serde_json::json!({"AccessToken": JF_TOKEN, "ServerId": "jf-server-1",
                           "User": {"Id": USER, "Name": "me"}})
        .to_string(),
    );
    let signed = h
        .client
        .jellyfin_sign_in(id, "me".into(), SecretString::new(PASSWORD.into()))
        .await
        .unwrap();
    assert!(signed.signed_in);
    assert_eq!(signed.user_name.as_deref(), Some("me"));
    let auth = jf.seen("/Users/AuthenticateByName").pop().unwrap();
    assert_eq!(auth.method, "POST");
    assert!(auth.body.contains(PASSWORD));
    assert!(auth.headers["authorization"].starts_with("MediaBrowser Client=\"2LogIt\""));

    // Live: the WebSocket with SessionsStart; only our user's sessions count.
    h.wait_server(id, "connected", |r| {
        r.connection == ServerConnection::Connected
    })
    .await;
    for _ in 0..100 {
        if !jf.state.lock().unwrap().ws_received.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let first = jf.state.lock().unwrap().ws_received[0].clone();
    assert!(first.contains("SessionsStart"), "{first}");
    let ws_path = jf.state.lock().unwrap().ws_paths[0].clone();
    assert_eq!(
        ws_path, "/socket",
        "the token goes in the header, not the URL"
    );
    let sessions = serde_json::json!({"MessageType": "Sessions", "Data": [
        jf_session(USER, false), jf_session("ffffffffffffffffffffffffffffffff", false)
    ]});
    jf.push.send(sessions.to_string()).unwrap();
    let playing = h.wait_playing("the episode", |n| !n.is_empty()).await;
    assert_eq!(playing.len(), 1, "another user's playback never counts");
    let np = &playing[0];
    assert_eq!(np.detection, "jellyfin");
    assert_eq!(np.name, "Fake Show S01E02");
    assert_eq!(
        np.device.as_deref(),
        Some("Living Room (Jellyfin Android TV)")
    );
    assert!(np.playing && !np.counted);
    let r = h.wait_server(id, "playing", |r| r.playing_now == 1).await;
    assert_eq!(r.live_source_id, format!("jellyfin.{id}"));
    jf.push
        .send(
            serde_json::json!({"MessageType": "Sessions", "Data": [jf_session(USER, true)]})
                .to_string(),
        )
        .unwrap();
    h.wait_playing("paused", |n| n.len() == 1 && !n[0].playing)
        .await;
    jf.push
        .send(serde_json::json!({"MessageType": "Sessions", "Data": []}).to_string())
        .unwrap();
    h.wait_playing("stopped", <[_]>::is_empty).await;

    // History without the plugin: unavailable, live only.
    let r = h.client.media_server_sync_now(id).await.unwrap();
    let r = if r.syncing {
        h.wait_server(id, "sync done", |r| !r.syncing).await
    } else {
        r
    };
    assert_eq!(r.history, HistoryAvailability::Unavailable);
    assert!(
        r.history_message
            .as_deref()
            .unwrap()
            .contains("Playback Reporting")
    );
    // With the plugin.
    let now = twologit_storage::clock::system_now_ms();
    let day_ms = 86_400_000;
    // 25 minutes from ten to midnight on this PC, whose days the daily view
    // uses: the play always counts for two of them.
    let tz_ms = i64::from(twologit_engine::clock::tz_offset_at(now - day_ms)) * 60_000;
    let played = (now + tz_ms).div_euclid(day_ms) * day_ms - tz_ms - day_ms - 600_000;
    let date = {
        // As the plugin writes it: the server's local time. The server runs
        // in UTC (Jellyfin in Docker), whatever this PC's zone.
        let t = played;
        let days = t.div_euclid(day_ms);
        let (y, m, d) = civil(days);
        let secs = t.rem_euclid(day_ms) / 1000;
        format!(
            "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.0000000",
            secs / 3600,
            secs / 60 % 60,
            secs % 60
        )
    };
    jf.route(
        "/user_usage_stats/submit_custom_query",
        200,
        serde_json::json!({
            // DateUtc is the server's own conversion (its historic rules);
            // it wins over the local DateCreated.
            "colums": ["rowid", "DateCreated", "DateUtc", "ItemId", "ItemType", "ItemName",
                       "DeviceName", "ClientName", "PlayDuration"],
            "results": [
                ["1", "2001-01-01 05:00:00.0000000", date, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                 "Episode", "Fake Show - s01e03 - Next", "Living Room", "Jellyfin Android TV", "1500"],
                ["2", "garbage", "garbage", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "Movie", "Bad", "TV", "x", "100"]
            ],
            "message": ""
        })
        .to_string(),
    );
    // The server's clock, read through the plugin: UTC.
    jf.route_body(
        "/user_usage_stats/submit_custom_query",
        "datetime('now'",
        200,
        r#"{"colums":["a","b"],"results":[["2026-11-28 10:00:00","2026-11-28 10:00:00"]],"message":""}"#,
    );
    jf.route(
        &format!("/Users/{USER}/Items"),
        200,
        r#"{"Items":[{"Id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","Type":"Episode","Name":"Next",
                     "SeriesName":"Fake Show","ParentIndexNumber":1,"IndexNumber":3}]}"#,
    );
    // `accept_changes` is not rate-limited like `sync_now`.
    h.client.media_server_accept_changes(id).await.unwrap();
    let r = h
        .wait_server(id, "history imported", |r| {
            r.counts.imported == 1 && !r.syncing
        })
        .await;
    assert_eq!(r.history, HistoryAvailability::Available);
    assert_eq!(
        (r.counts.last_inserted, r.counts.last_skipped_invalid),
        (1, 1)
    );
    let query = jf
        .seen("/user_usage_stats/submit_custom_query")
        .into_iter()
        .rfind(|q| q.body.contains("PlaybackActivity"))
        .unwrap();
    assert!(
        query.body.contains(&format!("UserId = '{USER}'")),
        "{}",
        query.body
    );
    let daily = h
        .client
        .media_daily(&MediaDailyQuery {
            service: None,
            from_ms: now - 3 * day_ms,
            to_ms: now,
            subject_id: None,
            media_types: vec![],
        })
        .await
        .unwrap();
    let rows: Vec<_> = daily
        .rows
        .iter()
        .filter(|r| r.name == "Fake Show")
        .collect();
    let mut per_day: Vec<_> = rows.iter().map(|r| r.total_ms).collect();
    per_day.sort_unstable();
    assert_eq!(per_day, [600_000, 900_000], "split at midnight");
    assert_eq!(r.history_message, None, "the server's own offset was used");
    let sessions = h
        .client
        .media_sessions(&twologit_core::query::MediaSessionsQuery {
            service: None,
            subject_id: rows[0].subject_id,
            from_ms: now - 3 * day_ms,
            to_ms: now,
            limit: 10,
            offset: 0,
        })
        .await
        .unwrap();
    assert_eq!(
        sessions.items[0].start_utc_ms, played,
        "UTC server time stored as UTC, not shifted by this PC's zone"
    );
    assert_eq!(rows[0].services, ["jellyfin"]);
    assert_eq!(rows[0].devices, ["Living Room (Jellyfin Android TV)"]);

    // The server's history emptied: held back until accepted.
    jf.route(
        "/user_usage_stats/submit_custom_query",
        200,
        r#"{"colums":["rowid","DateCreated","ItemId","ItemType","ItemName","DeviceName","ClientName","PlayDuration"],"results":[],"message":""}"#,
    );
    h.client.media_server_accept_changes(id).await.unwrap();
    let r = h
        .wait_server(id, "accepted", |r| !r.syncing && r.counts.hidden == 1)
        .await;
    assert_eq!(r.counts.imported, 0);

    // Switched off: disconnected; the token refused later: signed out.
    let r = h.client.set_media_server_enabled(id, false).await.unwrap();
    assert_eq!(r.connection, ServerConnection::Off);
    jf.route("/Sessions", 401, "{}");
    h.client.set_media_server_enabled(id, true).await.unwrap();
    let r = h
        .wait_server(id, "auth failed", |r| {
            r.connection == ServerConnection::AuthFailed
        })
        .await;
    assert!(r.signed_in, "a refused token is kept for a retry");
    assert!(
        r.last_error.as_deref().unwrap().contains("retrying"),
        "{r:?}"
    );
    let list = h.client.remove_media_server(id).await.unwrap();
    assert!(list.is_empty());

    // Nothing secret reached the disk (database, WAL, config, logs).
    let disk = h.finish().await;
    assert!(!contains(&disk, JF_TOKEN), "token stored in plain text");
    assert!(!contains(&disk, PASSWORD), "password stored");
    assert!(!contains(&disk, "tok-jellyfin"));
}

fn civil(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

const PLEX_TOKEN: &str = "plexTOKEN-abcdef123456";

#[tokio::test]
async fn plex_pin_sign_in_live_sessions_and_history() {
    let plex_tv = Fake::start().await;
    let pms = Fake::start().await;
    plex_tv.route(
        "/api/v2/pins",
        201,
        r#"{"id":42,"code":"ABCD1234","expiresIn":900}"#,
    );
    plex_tv.route("/api/v2/pins/42", 200, r#"{"id":42,"authToken":null}"#);
    plex_tv.route("/api/v2/user", 200, r#"{"id":555,"username":"plexuser"}"#);
    pms.route(
        "/identity",
        200,
        r#"{"MediaContainer":{"machineIdentifier":"pms-1","version":"1.41.0"}}"#,
    );
    pms.route("/status/sessions", 200, r#"{"MediaContainer":{"size":0}}"#);
    let mut h = start(
        "servers-plex",
        ServersConfig {
            plex_tv: plex_tv.url(),
            ..ServersConfig::default()
        },
    )
    .await;
    let id = h
        .client
        .add_media_server(MediaServerKind::Plex, pms.url(), None)
        .await
        .unwrap()
        .id;
    // A Jellyfin sign-in on a Plex server is refused.
    assert_eq!(
        code_of(
            h.client
                .jellyfin_sign_in(id, "me".into(), SecretString::new("x".into()))
                .await
        ),
        ErrorCode::BadRequest
    );

    // The PIN flow the UI drives.
    // A token of an account that is not the server owner is refused before
    // anything is stored (only the owner may read the sessions).
    pms.route("/status/sessions", 401, "{}");
    match h
        .client
        .plex_set_token(id, SecretString::new("someoneElse-123456".into()))
        .await
    {
        Err(IpcError::Remote { code, message }) => {
            assert_eq!(code, ErrorCode::BadRequest);
            assert!(message.contains("Only the server owner"), "{message}");
        }
        other => panic!("{other:?}"),
    }
    assert!(!h.client.media_server_status(id).await.unwrap().signed_in);
    pms.route("/status/sessions", 200, r#"{"MediaContainer":{"size":0}}"#);
    let pin = h.client.plex_pin_start(id).await.unwrap();
    assert_eq!((pin.pin_id, pin.code.as_str()), (42, "ABCD1234"));
    assert!(
        pin.auth_url
            .starts_with("https://app.plex.tv/auth#?clientID=2logit-")
    );
    assert!(pin.auth_url.contains("code=ABCD1234"));
    let st = h.client.plex_pin_poll(id, 42).await.unwrap();
    assert_eq!(st.state, PlexPinState::Waiting);
    // Polling faster than once a second does not reach plex.tv.
    h.client.plex_pin_poll(id, 42).await.unwrap();
    assert_eq!(plex_tv.seen("/api/v2/pins/42").len(), 1);
    assert_eq!(
        h.client.plex_pin_poll(id, 7).await.unwrap().state,
        PlexPinState::Expired
    );
    plex_tv.route(
        "/api/v2/pins/42",
        200,
        serde_json::json!({"id": 42, "authToken": PLEX_TOKEN}).to_string(),
    );
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let st = h.client.plex_pin_poll(id, 42).await.unwrap();
    assert_eq!(st.state, PlexPinState::Granted, "{st:?}");
    let server = st.server.unwrap();
    assert_eq!(server.user_name.as_deref(), Some("plexuser"));
    assert!(server.signed_in);
    let account = plex_tv.seen("/api/v2/user").pop().unwrap();
    assert_eq!(account.headers["x-plex-token"], PLEX_TOKEN);
    // A pasted token must look like one.
    assert_eq!(
        code_of(
            h.client
                .plex_set_token(id, SecretString::new("bad token!".into()))
                .await
        ),
        ErrorCode::BadRequest
    );

    // Live: a notification makes the engine read /status/sessions.
    h.wait_server(id, "connected", |r| {
        r.connection == ServerConnection::Connected
    })
    .await;
    pms.route(
        "/status/sessions",
        200,
        r#"{"MediaContainer":{"size":2,"Metadata":[
            {"sessionKey":"7","type":"movie","title":"Fake Movie","year":2019,"duration":6000000,
             "User":{"id":"1","title":"plexuser"},
             "Player":{"title":"Bedroom TV","product":"Plex for LG","state":"playing"}},
            {"sessionKey":"8","type":"movie","title":"Theirs","year":2001,
             "User":{"id":"999"},"Player":{"state":"playing"}}]}}"#,
    );
    pms.push
        .send(
            r#"{"NotificationContainer":{"type":"playing","size":1,"PlaySessionStateNotification":[{"sessionKey":"7","state":"playing","viewOffset":0}]}}"#
                .into(),
        )
        .unwrap();
    let playing = h.wait_playing("the movie", |n| !n.is_empty()).await;
    assert_eq!(playing.len(), 1);
    assert_eq!(playing[0].detection, "plex");
    assert_eq!(playing[0].name, "Fake Movie (2019)");
    assert_eq!(
        playing[0].device.as_deref(),
        Some("Bedroom TV (Plex for LG)")
    );
    let ws_path = pms.state.lock().unwrap().ws_paths[0].clone();
    assert_eq!(
        ws_path, "/:/websockets/notifications",
        "the token goes in the header"
    );
    let sessions_req = pms.seen("/status/sessions").pop().unwrap();
    assert_eq!(sessions_req.headers["x-plex-token"], PLEX_TOKEN);

    // History: one play of the account (owner id 1), one of another user.
    let viewed = twologit_storage::clock::system_now_ms() / 1000 - 3600;
    pms.route(
        "/status/sessions/history/all",
        200,
        serde_json::json!({"MediaContainer": {"size": 2, "totalSize": 2, "Metadata": [
            {"historyKey": "/status/sessions/history/11", "ratingKey": "123", "type": "episode",
             "title": "Pilot", "grandparentTitle": "Fake Show", "parentIndex": 1, "index": 1,
             "viewedAt": viewed, "accountID": 1},
            {"historyKey": "/status/sessions/history/12", "ratingKey": "124", "type": "movie",
             "title": "Theirs", "viewedAt": viewed, "accountID": 999}
        ]}})
        .to_string(),
    );
    pms.route(
        "/library/metadata/123",
        200,
        r#"{"MediaContainer":{"Metadata":[{"ratingKey":"123","type":"episode","title":"Pilot",
            "grandparentTitle":"Fake Show","parentIndex":1,"index":1,"duration":1800000}]}}"#,
    );
    h.client.media_server_sync_now(id).await.unwrap();
    let r = h
        .wait_server(id, "history", |r| r.counts.imported == 1 && !r.syncing)
        .await;
    assert_eq!(r.history, HistoryAvailability::Available);
    assert_eq!(r.history_source_id, format!("plex.{id}.history"));

    let disk = h.finish().await;
    assert!(!contains(&disk, PLEX_TOKEN), "token stored in plain text");
}

async fn http(port: u16, request: &str) -> String {
    // The helpers write `Host: 127.0.0.1` / `Host: x`; the addon wants
    // its own name with the port.
    let request = request
        .replace(
            "Host: 127.0.0.1\r\n",
            &format!("Host: 127.0.0.1:{port}\r\n"),
        )
        .replace("Host: x\r\n", &format!("Host: localhost:{port}\r\n"));
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    s.write_all(request.as_bytes()).await.unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), s.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

fn get(path: &str, extra: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra}\r\n")
}

#[tokio::test]
async fn stremio_addon_events_validation_and_cinemeta() {
    let cinemeta = Fake::start().await;
    cinemeta.route(
        "/meta/movie/tt0111161.json",
        200,
        r#"{"meta":{"id":"tt0111161","type":"movie","name":"The Shawshank Redemption","year":"1994"}}"#,
    );
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut h = start(
        "servers-stremio",
        ServersConfig {
            cinemeta: cinemeta.url(),
            ..ServersConfig::default()
        },
    )
    .await;
    // Off by default.
    let s = h.client.stremio_settings().await.unwrap();
    assert!(!s.enabled && !s.cinemeta);
    assert!(!h.client.stremio_status().await.unwrap().listening);
    assert_eq!(
        code_of(
            h.client
                .set_stremio_settings(StremioSettings {
                    enabled: true,
                    port: 80,
                    cinemeta: false,
                    calendar: false,
                })
                .await
        ),
        ErrorCode::BadRequest
    );
    h.client
        .set_stremio_settings(StremioSettings {
            enabled: true,
            port,
            cinemeta: false,
            calendar: false,
        })
        .await
        .unwrap();
    let mut status = h.client.stremio_status().await.unwrap();
    for _ in 0..100 {
        if status.listening {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        status = h.client.stremio_status().await.unwrap();
    }
    assert!(status.listening, "{status:?}");
    assert_eq!(
        status.addon_url.as_deref(),
        Some(format!("http://127.0.0.1:{port}/manifest.json").as_str())
    );

    // The manifest: player events only, CORS on every route.
    let manifest = http(port, &get("/manifest.json", "")).await;
    assert!(manifest.starts_with("HTTP/1.1 200"), "{manifest}");
    assert!(manifest.contains("Access-Control-Allow-Origin: *"));
    assert!(manifest.contains(r#""resources":["player","#), "{manifest}");
    assert!(manifest.contains(r#""version":"1.1.0""#), "{manifest}");
    let pre = http(port, "OPTIONS /player/movie/tt0111161/action=start.json HTTP/1.1\r\nHost: x\r\nAccess-Control-Request-Private-Network: true\r\n\r\n").await;
    assert!(
        pre.contains("Access-Control-Allow-Private-Network: true"),
        "{pre}"
    );

    // A start event (Stremio's own origin).
    let ok = http(
        port,
        &get(
            "/player/movie/tt0111161/action=start&currentTime=0&duration=8520000.json",
            "Origin: https://web.stremio.com\r\nSec-Fetch-Mode: cors\r\n",
        ),
    )
    .await;
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    let np = h.wait_playing("stremio", |n| !n.is_empty()).await;
    assert_eq!(
        (np[0].detection.as_str(), np[0].name.as_str()),
        ("stremio", "tt0111161")
    );
    assert!(np[0].playing);

    // Forged and garbage requests are refused and change nothing.
    let forged = http(
        port,
        &get(
            "/player/movie/tt0000001/action=start.json",
            "Origin: https://evil.example\r\nSec-Fetch-Mode: cors\r\n",
        ),
    )
    .await;
    assert!(forged.starts_with("HTTP/1.1 403"), "{forged}");
    let img = http(
        port,
        &get(
            "/player/movie/tt0000001/action=start.json",
            "Sec-Fetch-Mode: no-cors\r\n",
        ),
    )
    .await;
    assert!(img.starts_with("HTTP/1.1 403"), "{img}");
    for bad in [
        "/player/movie/nm0000001/action=start.json",
        "/player/movie/tt0111161/action=explode.json",
        "/player/movie/tt0111161/action=start&currentTime=-5.json",
        "/catalog/movie/top.json",
    ] {
        assert!(
            http(port, &get(bad, "")).await.starts_with("HTTP/1.1 404"),
            "{bad}"
        );
    }
    let huge = http(
        port,
        &format!(
            "GET /manifest.json HTTP/1.1\r\nX: {}\r\n\r\n",
            "a".repeat(9000)
        ),
    )
    .await;
    assert!(
        huge.starts_with("HTTP/1.1 431"),
        "{}",
        &huge[..huge.len().min(40)]
    );
    assert!(
        http(port, "POST /manifest.json HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .starts_with("HTTP/1.1 405")
    );
    // DNS rebinding: another host name that resolves to 127.0.0.1.
    let rebound = http(
        port,
        &format!("GET /player/movie/tt0000001/action=start.json HTTP/1.1\r\nHost: evil.example:{port}\r\n\r\n"),
    )
    .await;
    assert!(rebound.starts_with("HTTP/1.1 421"), "{rebound}");
    let status = h.client.stremio_status().await.unwrap();
    assert_eq!(status.events_received, 1);
    // Player events only: the refused catalog request is not one.
    assert_eq!(status.events_rejected, 6, "{status:?}");
    let np = h.client.media_status().await.unwrap().now_playing;
    assert_eq!(np.len(), 1, "forged events changed nothing");

    // Pause, then stop.
    http(
        port,
        &get(
            "/player/movie/tt0111161/action=pause&currentTime=60000&duration=8520000.json",
            "",
        ),
    )
    .await;
    h.wait_playing("paused", |n| n.len() == 1 && !n[0].playing)
        .await;
    http(
        port,
        &get(
            "/player/movie/tt0111161/action=stop&currentTime=60000.json",
            "",
        ),
    )
    .await;
    h.wait_playing("stopped", <[_]>::is_empty).await;

    // Names through Cinemeta (opt-in): only the IMDb id is sent.
    h.client
        .set_stremio_settings(StremioSettings {
            enabled: true,
            port,
            cinemeta: true,
            calendar: false,
        })
        .await
        .unwrap();
    let mut played = String::new();
    for _ in 0..100 {
        played = http(port, &get("/player/movie/tt0111161/action=start.json", "")).await;
        if played.starts_with("HTTP/1.1 200") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(played.starts_with("HTTP/1.1 200"), "{played}");
    let np = h
        .wait_playing("named", |n| {
            n.iter()
                .any(|p| p.name == "The Shawshank Redemption (1994)")
        })
        .await;
    assert_eq!(np.len(), 1);
    let asked = cinemeta.seen("/meta/");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].path, "/meta/movie/tt0111161.json");

    // Switched off: the listener is gone.
    h.client
        .set_stremio_settings(StremioSettings {
            enabled: false,
            port,
            cinemeta: true,
            calendar: false,
        })
        .await
        .unwrap();
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    h.finish().await;
}

// ---------------------------------------------------------------- Stremio calendar (ADR 0012)

/// RFC 3339 of `days` from now (UTC midnight + 20:00).
fn day_from_now(days: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    // Civil from days (Howard Hinnant).
    let z = now / 86_400 + days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T20:00:00.000Z")
}

fn calendar_meta(id: &str, name: &str, first_day: i64) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "type": "series",
        "name": name,
        "videos": [
            {"id": format!("{id}:1:1"), "season": 1, "episode": 1, "name": "Old", "released": day_from_now(-30)},
            {"id": format!("{id}:0:1"), "season": 0, "episode": 1, "name": "Special", "released": day_from_now(first_day)},
            {"id": format!("{id}:2:1"), "season": 2, "episode": 1, "name": "Next", "released": day_from_now(first_day)},
            {"id": format!("{id}:2:2"), "season": 2, "number": 2, "name": "After", "released": day_from_now(first_day + 7)},
            {"id": format!("{id}:9:9"), "season": 9, "episode": 9, "released": day_from_now(500)},
        ]
    })
}

async fn wait_status(
    h: &mut Harness,
    what: &str,
    ok: impl Fn(&twologit_core::query::StremioStatus) -> bool,
) -> twologit_core::query::StremioStatus {
    for _ in 0..200 {
        let s = h.client.stremio_status().await.unwrap();
        if ok(&s) {
            return s;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{what}: {:?}", h.client.stremio_status().await);
}

#[tokio::test]
async fn stremio_calendar_keeps_shows_and_next_episodes() {
    use twologit_core::query::NextEpisodesQuery;
    let cinemeta = Fake::start().await;
    {
        let handler: Handler = Arc::new(|path: &str, _| {
            let list = path
                .strip_prefix("/catalog/series/calendar-videos/calendarVideosIds=")?
                .strip_suffix(".json")?;
            let metas: Vec<serde_json::Value> = list
                .split(',')
                .filter_map(|id| match id {
                    "tt0944947" => Some(calendar_meta(id, "Game of Thrones", 3)),
                    "tt0903747" => Some(calendar_meta(id, "Breaking Bad", 1)),
                    _ => None,
                })
                .collect();
            Some((
                200,
                serde_json::json!({ "metasDetailed": metas }).to_string(),
            ))
        });
        cinemeta.state.lock().unwrap().handler = Some(handler);
    }
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut h = start(
        "servers-calendar",
        ServersConfig {
            cinemeta: cinemeta.url(),
            ..ServersConfig::default()
        },
    )
    .await;
    let settings = |calendar| StremioSettings {
        enabled: true,
        port,
        cinemeta: false,
        calendar,
    };
    assert!(
        !h.client.stremio_settings().await.unwrap().calendar,
        "off by default"
    );
    h.client
        .set_stremio_settings(settings(false))
        .await
        .unwrap();
    wait_status(&mut h, "listening", |s| s.listening).await;
    let stremio = "Origin: https://web.stremio.com\r\nSec-Fetch-Mode: cors\r\n";
    let both = "/catalog/series/calendar-videos/calendarVideosIds=tt0944947%2Ctt0903747.json";
    let query = NextEpisodesQuery {
        from_ms: 0,
        to_ms: 0,
        first_per_show: false,
        limit: 100,
    };
    let now_ms = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64
    };
    let window = || NextEpisodesQuery {
        from_ms: now_ms() - 86_400_000,
        to_ms: now_ms() + 399 * 86_400_000,
        ..query
    };

    // Off: answered, nothing kept, nothing asked.
    let answer = http(port, &get(both, stremio)).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(answer.ends_with(r#"{"metasDetailed":[]}"#), "{answer}");
    let manifest = http(port, &get("/manifest.json", "")).await;
    assert!(manifest.contains("calendar-videos"), "{manifest}");
    let s = h.client.stremio_status().await.unwrap();
    assert!(!s.calendar && s.calendar_shows == 0 && s.calendar_received_utc_ms.is_none());
    assert!(s.manifest_read_utc_ms.is_some(), "{s:?}");
    assert!(cinemeta.seen("/catalog/").is_empty());

    // On: the shows are kept and their dates fetched at once.
    h.client.set_stremio_settings(settings(true)).await.unwrap();
    wait_status(&mut h, "listening", |s| s.listening && s.calendar).await;
    // A forged web page is refused.
    let forged = http(
        port,
        &get(
            both,
            "Origin: https://evil.example\r\nSec-Fetch-Mode: cors\r\n",
        ),
    )
    .await;
    assert!(forged.starts_with("HTTP/1.1 403"), "{forged}");
    let answer = http(port, &get(both, stremio)).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let s = wait_status(&mut h, "two shows", |s| s.calendar_shows == 2).await;
    assert!(s.calendar_received_utc_ms.is_some());
    let mut next = h.client.list_next_episodes(window()).await.unwrap();
    for _ in 0..200 {
        if next.items.len() == 4 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
        next = h.client.list_next_episodes(window()).await.unwrap();
    }
    let got: Vec<(&str, u32, u32)> = next
        .items
        .iter()
        .map(|e| (e.show_name.as_str(), e.season, e.episode))
        .collect();
    assert_eq!(
        got,
        [
            ("Breaking Bad", 2, 1),
            ("Game of Thrones", 2, 1),
            ("Breaking Bad", 2, 2),
            ("Game of Thrones", 2, 2),
        ],
        "oldest first, no specials, nothing outside the window"
    );
    assert_eq!(next.show_count, 2);
    assert!(next.fetched_utc_ms.is_some());
    assert!(next.items.iter().all(|e| e.show_subject_id.is_none()));
    let asked = cinemeta.seen("/catalog/");
    assert_eq!(asked.len(), 1, "one request for both shows");
    assert!(
        asked[0].path.contains("tt0903747") && asked[0].path.contains("tt0944947"),
        "{}",
        asked[0].path
    );
    // The same set again: nothing is fetched (daily refresh only).
    http(port, &get(both, stremio)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(cinemeta.seen("/catalog/").len(), 1);

    // last-videos only adds; an unknown show is asked once.
    http(
        port,
        &get(
            "/catalog/series/last-videos/lastVideosIds=tt0000003.json",
            stremio,
        ),
    )
    .await;
    wait_status(&mut h, "three shows", |s| s.calendar_shows == 3).await;
    // calendar-videos replaces.
    http(
        port,
        &get(
            "/catalog/series/calendar-videos/calendarVideosIds=tt0944947.json",
            stremio,
        ),
    )
    .await;
    wait_status(&mut h, "one show", |s| s.calendar_shows == 1).await;
    let next = h.client.list_next_episodes(window()).await.unwrap();
    assert_eq!(next.show_count, 1);
    assert!(next.items.iter().all(|e| e.imdb_id == "tt0944947"));
    assert_eq!(next.items.len(), 2);
    // Bad queries are refused.
    for bad in [
        query,
        NextEpisodesQuery {
            from_ms: 0,
            to_ms: 401 * 86_400_000,
            ..query
        },
    ] {
        assert_eq!(
            code_of(h.client.list_next_episodes(bad).await),
            ErrorCode::BadRequest
        );
    }

    // Off again: everything is deleted.
    h.client
        .set_stremio_settings(settings(false))
        .await
        .unwrap();
    let s = wait_status(&mut h, "cleared", |s| !s.calendar && s.calendar_shows == 0).await;
    assert!(s.calendar_received_utc_ms.is_none());
    let next = h.client.list_next_episodes(window()).await.unwrap();
    assert!(next.items.is_empty() && next.show_count == 0);
    h.finish().await;
}

#[tokio::test]
async fn marks_and_books_through_the_engine() {
    use twologit_core::query::{BookInput, BookQuery, MarkStatus};
    let mut h = start("marks-books", ServersConfig::default()).await;
    let c = &mut h.client;
    assert_eq!(
        code_of(c.set_mark(999, Some(MarkStatus::Planned), None).await),
        ErrorCode::NotFound
    );
    assert_eq!(
        code_of(c.set_mark(999, None, Some(11)).await),
        ErrorCode::BadRequest
    );
    let book = c
        .save_book(
            None,
            BookInput {
                title: "  Dune ".into(),
                author: "Frank Herbert".into(),
                pages: Some(600),
                page: Some(10),
                ..BookInput::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(book.title, "Dune");
    assert_eq!(c.get_book(book.id).await.unwrap(), book);
    let bad = BookInput {
        title: "Dune".into(),
        pages: Some(5),
        page: Some(10),
        ..BookInput::default()
    };
    assert_eq!(
        code_of(c.save_book(Some(book.id), bad).await),
        ErrorCode::BadRequest
    );
    let page = c.list_books(BookQuery::default()).await.unwrap();
    assert_eq!((page.total, page.items.len()), (1, 1));
    assert_eq!(c.delete_book(book.id).await.unwrap(), book.id);
    assert_eq!(code_of(c.get_book(book.id).await), ErrorCode::NotFound);
    assert_eq!(code_of(c.delete_book(book.id).await), ErrorCode::NotFound);
    h.finish().await;
}

// ---------------------------------------------------------------- large history (measurement)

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

const PLAYS: i64 = 50_000;
const ITEMS: i64 = 3_000;

fn hex_id(i: i64) -> String {
    format!("{i:032x}")
}

/// Jellyfin's plugin and item lookup over 50 000 plays of 3 000 items
/// (5 000 per page, newest first, `ROWID < n` paging).
fn jellyfin_history(path: &str, body: &str) -> Option<(u16, String)> {
    let now = twologit_storage::clock::system_now_ms() / 1000;
    if path.starts_with("/user_usage_stats/submit_custom_query") {
        if body.contains("datetime('now'") {
            return Some((
                200,
                r#"{"colums":["a","b"],"results":[["2026-11-28 10:00:00","2026-11-28 10:00:00"]]}"#
                    .into(),
            ));
        }
        let before = body
            .split("ROWID < ")
            .nth(1)
            .and_then(|r| {
                r.split(|c: char| !c.is_ascii_digit())
                    .next()?
                    .parse::<i64>()
                    .ok()
            })
            .unwrap_or(PLAYS + 1);
        let rows: Vec<serde_json::Value> = (1..before)
            .rev()
            .take(2000)
            .map(|row| {
                let item = row % ITEMS;
                let t = now - (PLAYS - row) * 3600 - 86_400;
                let days = t.div_euclid(86_400);
                let (y, m, d) = civil(days);
                let s = t.rem_euclid(86_400);
                serde_json::json!([
                    row.to_string(),
                    format!(
                        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.0000000",
                        s / 3600,
                        s / 60 % 60,
                        s % 60
                    ),
                    hex_id(item),
                    "Episode",
                    format!("Show {} - s01e{:02} - Ep", item / 20, item % 20 + 1),
                    "Living Room",
                    "Jellyfin Android TV",
                    "1500"
                ])
            })
            .collect();
        return Some((200, serde_json::json!({
            "colums": ["rowid","DateCreated","ItemId","ItemType","ItemName","DeviceName","ClientName","PlayDuration"],
            "results": rows, "message": ""}).to_string()));
    }
    if path.contains("/Items?Ids=") {
        let ids = path.split("Ids=").nth(1)?.split('&').next()?;
        let items: Vec<serde_json::Value> = ids
            .split(',')
            .filter_map(|id| i64::from_str_radix(id, 16).ok())
            .map(|i| {
                serde_json::json!({"Id": hex_id(i), "Type": "Episode", "Name": "Ep",
                "SeriesName": format!("Show {}", i / 20), "ParentIndexNumber": 1,
                "IndexNumber": i % 20 + 1, "RunTimeTicks": 13_000_000_000i64,
                "Overview": "x".repeat(400), "People": [{"Name": "A"}, {"Name": "B"}]})
            })
            .collect();
        return Some((200, serde_json::json!({"Items": items}).to_string()));
    }
    None
}

/// Plex's history (500 per page, newest first) and library lookups.
fn plex_history(path: &str, _body: &str) -> Option<(u16, String)> {
    let now = twologit_storage::clock::system_now_ms() / 1000;
    if path.starts_with("/status/sessions/history/all") {
        let start: i64 = path
            .split("X-Plex-Container-Start=")
            .nth(1)?
            .split('&')
            .next()?
            .parse()
            .ok()?;
        let rows: Vec<serde_json::Value> = (start..(start + 500).min(PLAYS))
            .map(|i| {
                let item = 1 + i % ITEMS;
                serde_json::json!({"historyKey": format!("/status/sessions/history/{}", i + 1),
                    "ratingKey": item.to_string(), "type": "episode", "title": "Ep",
                    "grandparentTitle": format!("Show {}", item / 20), "parentIndex": 1,
                    "index": item % 20 + 1, "viewedAt": now - 86_400 - i * 3600, "accountID": 1,
                    "thumb": "/library/metadata/1/thumb/1", "deviceID": 3})
            })
            .collect();
        return Some((
            200,
            serde_json::json!({"MediaContainer": {"size": rows.len(),
            "totalSize": PLAYS, "Metadata": rows}})
            .to_string(),
        ));
    }
    if let Some(keys) = path.strip_prefix("/library/metadata/") {
        let items: Vec<serde_json::Value> = keys
            .split(',')
            .filter_map(|k| k.parse::<i64>().ok())
            .map(|k| serde_json::json!({"ratingKey": k.to_string(), "type": "episode", "title": "Ep",
                "grandparentTitle": format!("Show {}", k / 20), "parentIndex": 1, "index": k % 20 + 1,
                "duration": 1_800_000, "summary": "x".repeat(400),
                "Media": [{"Part": [{"file": "/data/x.mkv", "size": 123}]}]}))
            .collect();
        return Some((
            200,
            serde_json::json!({"MediaContainer": {"Metadata": items}}).to_string(),
        ));
    }
    None
}

/// Measurement, not a regular test (run with `--release -- --ignored`):
/// peak working set of the process while 50 000 plays of 3 000 items are
/// imported from each server. The fakes run in the same process.
#[tokio::test]
#[ignore = "measurement: run with --release -- --ignored --nocapture"]
async fn large_history_peak_memory() {
    let jf = Fake::start().await;
    jf.route(
        "/System/Info/Public",
        200,
        r#"{"ServerName":"Big","Version":"10.10.3","Id":"big"}"#,
    );
    jf.route("/Sessions", 200, "[]");
    jf.route(
        "/Users/AuthenticateByName",
        200,
        serde_json::json!({"AccessToken": JF_TOKEN, "ServerId": "big", "User": {"Id": USER, "Name": "me"}})
            .to_string(),
    );
    let plex_tv = Fake::start().await;
    plex_tv.route("/api/v2/user", 200, r#"{"id":555,"username":"plexuser"}"#);
    let pms = Fake::start().await;
    pms.route(
        "/identity",
        200,
        r#"{"MediaContainer":{"machineIdentifier":"big","version":"1"}}"#,
    );
    pms.route("/status/sessions", 200, r#"{"MediaContainer":{"size":0}}"#);
    let mut h = start(
        "servers-large",
        ServersConfig {
            plex_tv: plex_tv.url(),
            ..ServersConfig::default()
        },
    )
    .await;
    for (kind, fake, handler) in [
        (
            MediaServerKind::Jellyfin,
            &jf,
            jellyfin_history as fn(&str, &str) -> Option<(u16, String)>,
        ),
        (MediaServerKind::Plex, &pms, plex_history),
    ] {
        // One server per run, so each peak is its own (TWOLOGIT_LARGE=jellyfin|plex).
        if std::env::var("TWOLOGIT_LARGE").is_ok_and(|v| v != format!("{kind:?}").to_lowercase()) {
            continue;
        }
        let id = h
            .client
            .add_media_server(kind, fake.url(), None)
            .await
            .unwrap()
            .id;
        let (peak0, ws0) = peak_and_current_working_set();
        fake.state.lock().unwrap().handler = Some(Arc::new(handler));
        let started = std::time::Instant::now();
        match kind {
            MediaServerKind::Jellyfin => {
                h.client
                    .jellyfin_sign_in(id, "me".into(), SecretString::new(PASSWORD.into()))
                    .await
                    .unwrap();
            }
            MediaServerKind::Plex => {
                h.client
                    .plex_set_token(id, SecretString::new(PLEX_TOKEN.into()))
                    .await
                    .unwrap();
            }
        }
        let mut r = h.client.media_server_status(id).await.unwrap();
        for _ in 0..2400 {
            if r.counts.imported >= PLAYS as u64 - 10 && !r.syncing {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            r = h.client.media_server_status(id).await.unwrap();
        }
        let (peak1, ws1) = peak_and_current_working_set();
        println!(
            "{kind:?}: imported {} plays (invalid {}) in {:.1} s; process working set {:.1} MB before, \
             peak {:.1} MB during (peak before {:.1} MB), {:.1} MB after",
            r.counts.imported,
            r.counts.last_skipped_invalid,
            started.elapsed().as_secs_f64(),
            ws0 as f64 / 1048576.0,
            peak1 as f64 / 1048576.0,
            peak0 as f64 / 1048576.0,
            ws1 as f64 / 1048576.0,
        );
        assert!(r.counts.imported >= PLAYS as u64 - 10, "{r:?}");
    }
    h.finish().await;
}
