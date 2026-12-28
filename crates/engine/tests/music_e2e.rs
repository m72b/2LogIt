//! Music services (Feature 8b) through a real engine and the real client,
//! against fake Spotify (accounts + Web API) and Last.fm servers on
//! 127.0.0.1. Nothing leaves this PC.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use twologit_core::AppPaths;
use twologit_core::query::{
    MusicServiceKind, MusicServiceRecord, MusicServiceState, SpotifySignInState,
};
use twologit_core::secret::SecretString;
use twologit_engine::{Engine, EngineOptions, EngineSettings, MusicConfig};
use twologit_ipc::{Client, ErrorCode, IpcError};

// ---------------------------------------------------------------- fake HTTP server

#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

/// Pseudo header: the fake holds its answer back this many ms.
const DELAY_HEADER: &str = "x-test-delay-ms";

/// (status, extra headers, body).
type Reply = (u16, Vec<(String, String)>, String);

/// (method, path with query, headers, body) -> reply.
type Handler = Arc<dyn Fn(&str, &str, &HashMap<String, String>, &str) -> Reply + Send + Sync>;

#[derive(Clone)]
struct Fake {
    addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
    handler: Arc<Mutex<Handler>>,
}

impl Fake {
    async fn start(handler: Handler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake = Self {
            addr: listener.local_addr().unwrap(),
            seen: Arc::default(),
            handler: Arc::new(Mutex::new(handler)),
        };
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

    fn seen(&self, needle: &str) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.path.contains(needle))
            .cloned()
            .collect()
    }

    async fn serve(&self, mut stream: TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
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
        let body = String::from_utf8_lossy(&body).into_owned();
        let handler = self.handler.lock().unwrap().clone();
        let (status, mut extra, reply) = handler(&method, &path, &headers, &body);
        // A handler may ask to hold the answer back (never sent as a header).
        if let Some(i) = extra.iter().position(|(k, _)| k == DELAY_HEADER) {
            let (_, ms) = extra.remove(i);
            tokio::time::sleep(Duration::from_millis(ms.parse().unwrap())).await;
        }
        self.seen.lock().unwrap().push(Seen {
            method,
            path,
            headers,
            body,
        });
        let mut head = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
            reply.len()
        );
        for (k, v) in extra {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        let _ = stream.write_all(head.as_bytes()).await;
        let _ = stream.write_all(reply.as_bytes()).await;
    }
}

fn query(path: &str) -> HashMap<String, String> {
    path.split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| (k.to_owned(), decode(v)))
        .collect()
}

fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() + 1 {
            out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
            i += 3;
        } else {
            out.push(if b[i] == b'+' { b' ' } else { b[i] });
            i += 1;
        }
    }
    String::from_utf8(out).unwrap()
}

fn ok(body: impl Into<String>) -> Reply {
    (200, Vec::new(), body.into())
}

// ---------------------------------------------------------------- engine helpers

struct Harness {
    tmp: Option<tempfile::TempDir>,
    paths: AppPaths,
    pipe: String,
    engine: Option<Engine>,
    client: Client,
}

fn config(spotify: &str, lastfm: &str) -> MusicConfig {
    MusicConfig {
        spotify_accounts: spotify.into(),
        spotify_api: spotify.into(),
        lastfm_api: lastfm.into(),
        lastfm_min_interval: Duration::ZERO,
        lastfm_backoff: Duration::from_millis(5),
        spotify_callback_port: 0,
        ..MusicConfig::default()
    }
}

async fn start(name: &str, music: MusicConfig) -> Harness {
    let tmp = tempfile::tempdir().unwrap();
    let paths = AppPaths::under_root(tmp.path());
    let pipe = format!(r"\\.\pipe\2LogIt.test.music.{name}.{}", std::process::id());
    let (engine, client) = launch(&paths, &pipe, music).await;
    Harness {
        tmp: Some(tmp),
        paths,
        pipe,
        engine: Some(engine),
        client,
    }
}

async fn launch(paths: &AppPaths, pipe: &str, music: MusicConfig) -> (Engine, Client) {
    let engine = Engine::start(EngineOptions {
        paths: paths.clone(),
        pipe_name: pipe.to_owned(),
        settings: EngineSettings {
            music: Some(music),
            ..EngineSettings::without_tracking()
        },
    })
    .expect("engine starts");
    let client = Client::connect(pipe).await.unwrap();
    (engine, client)
}

impl Harness {
    async fn restart_engine(&mut self, music: MusicConfig) {
        let (engine, client) = launch(&self.paths, &self.pipe, music).await;
        self.engine = Some(engine);
        self.client = client;
    }

    async fn stop_engine(&mut self) {
        self.client.shutdown().await.unwrap();
        self.engine.take().unwrap().shutdown().await;
    }

    async fn wait(
        &mut self,
        id: i64,
        what: &str,
        ok: impl Fn(&MusicServiceRecord) -> bool,
    ) -> MusicServiceRecord {
        for _ in 0..600 {
            let r = self.client.music_service_status(id).await.unwrap();
            if ok(&r) {
                return r;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!(
            "never showed: {what}: {:?}",
            self.client.music_service_status(id).await
        );
    }

    /// Shut down, then return everything 2LogIt wrote to disk.
    async fn finish(mut self) -> Vec<u8> {
        self.stop_engine().await;
        let mut all = Vec::new();
        for dir in [self.paths.data_dir(), self.paths.config_dir()] {
            for entry in walk(dir) {
                all.extend(std::fs::read(entry).unwrap_or_default());
            }
        }
        drop(self.tmp.take());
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

fn contains(hay: &[u8], needle: &str) -> bool {
    hay.windows(needle.len()).any(|w| w == needle.as_bytes())
}

fn code_of<T: std::fmt::Debug>(r: Result<T, IpcError>) -> ErrorCode {
    match r {
        Err(IpcError::Remote { code, .. }) => code,
        other => panic!("expected an engine error, got {other:?}"),
    }
}

const CLIENT_ID: &str = "0123456789abcdef0123456789abcdef";
const API_KEY: &str = "fedcba9876543210fedcba9876543210";

fn b64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..=c.len() {
            out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// What a browser does with the redirect: GET it on 127.0.0.1.
async fn browser_get(url: &str, host_override: Option<&str>) -> String {
    let rest = url.strip_prefix("http://").unwrap();
    let (authority, target) = rest.split_at(rest.find('/').unwrap());
    let mut s = TcpStream::connect(authority).await.unwrap();
    let host = host_override.unwrap_or(authority);
    s.write_all(format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

// ---------------------------------------------------------------- Spotify

/// ISO time of `ms`.
fn iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // civil_from_days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms.rem_euclid(1000)
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

fn recent_json(items: &[(i64, &str, &str, i64)]) -> String {
    let items: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(i, (played_at, artist, title, dur))| {
            format!(
                r#"{{"track":{{"id":"{:0>22}","name":"{title}","duration_ms":{dur},"artists":[{{"name":"{artist}"}}],"album":{{"name":"Album"}}}},"played_at":"{}","context":null}}"#,
                i + 1,
                iso(*played_at)
            )
        })
        .collect();
    format!(
        r#"{{"items":[{}],"next":null,"cursors":null,"limit":50}}"#,
        items.join(",")
    )
}

#[derive(Default)]
struct SpotifyState {
    /// The access token the API accepts.
    access: String,
    /// The refresh token the accounts service accepts.
    refresh: String,
    issued: u32,
    recent: String,
    /// Answer the next recently-played request with this status / body.
    fail_recent: Option<Reply>,
    /// A refresh request arrived (set before the delay below).
    refresh_started: bool,
    /// Hold refresh answers this long (blocks one test runtime thread).
    refresh_delay_ms: u64,
}

fn spotify_handler(state: Arc<Mutex<SpotifyState>>) -> Handler {
    Arc::new(move |method, path, headers, body| {
        let mut s = state.lock().unwrap();
        let route = path.split('?').next().unwrap_or("");
        match (method, route) {
            ("POST", "/api/token") => {
                let form = query(&format!("?{body}"));
                let grant = form.get("grant_type").cloned().unwrap_or_default();
                // The answer is held back by the server loop (see serve).
                let delay = if grant == "refresh_token" && s.refresh_delay_ms > 0 {
                    s.refresh_started = true;
                    Some(s.refresh_delay_ms)
                } else {
                    None
                };
                let accepted = match grant.as_str() {
                    "authorization_code" => form.get("code").is_some_and(|c| c == "the-code"),
                    "refresh_token" => form.get("refresh_token") == Some(&s.refresh),
                    _ => false,
                };
                if !accepted || form.contains_key("client_secret") {
                    return (400, Vec::new(), r#"{"error":"invalid_grant"}"#.into());
                }
                s.issued += 1;
                s.access = format!("access-{}", s.issued);
                s.refresh = format!("refresh-{}", s.issued);
                let mut reply = ok(format!(
                    r#"{{"access_token":"{}","token_type":"Bearer","expires_in":3600,"refresh_token":"{}","scope":"user-read-recently-played"}}"#,
                    s.access, s.refresh
                ));
                if let Some(ms) = delay {
                    reply.1.push((DELAY_HEADER.into(), ms.to_string()));
                }
                reply
            }
            ("GET", r) if r.starts_with("/v1/") => {
                if headers.get("authorization") != Some(&format!("Bearer {}", s.access)) {
                    return (
                        401,
                        Vec::new(),
                        r#"{"error":{"status":401,"message":"The access token expired"}}"#.into(),
                    );
                }
                if r == "/v1/me" {
                    return ok(
                        r#"{"id":"spotify-user-42","display_name":"Ann","country":"SE","email":"ann@example.com","product":"premium"}"#,
                    );
                }
                if let Some(f) = s.fail_recent.take() {
                    return f;
                }
                ok(s.recent.clone())
            }
            _ => (404, Vec::new(), "{}".into()),
        }
    })
}

#[derive(Default)]
struct LastfmState {
    /// Newest first: (uts, artist, title).
    scrobbles: Vec<(i64, String, String)>,
    now_playing: Option<(String, String)>,
    /// method + page -> error code to answer once (or always if negative).
    errors: HashMap<String, i64>,
    lengths: HashMap<String, i64>,
    /// Incremental answers carry an ETag and honour If-None-Match.
    etag: bool,
    /// Backfill page -> answer it empty this many times (negative: always).
    empty_pages: HashMap<String, i64>,
}

fn etag_of(body: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut h);
    format!("\"{:x}\"", h.finish())
}

fn lastfm_page(s: &LastfmState, q: &HashMap<String, String>) -> String {
    let limit: usize = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(50);
    let page: usize = q.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    let from: i64 = q
        .get("from")
        .and_then(|v| v.parse().ok())
        .unwrap_or(i64::MIN);
    let to: i64 = q.get("to").and_then(|v| v.parse().ok()).unwrap_or(i64::MAX);
    let all: Vec<&(i64, String, String)> = s
        .scrobbles
        .iter()
        .filter(|(u, _, _)| *u >= from && *u <= to)
        .collect();
    let pages = all.len().div_ceil(limit);
    let mut tracks: Vec<String> = Vec::new();
    if page == 1 && q.get("to").is_none() {
        if let Some((a, t)) = &s.now_playing {
            tracks.push(format!(
                r##"{{"artist":{{"mbid":"","#text":"{a}"}},"name":"{t}","album":{{"#text":""}},"@attr":{{"nowplaying":"true"}},"image":[],"url":"https://www.last.fm/x"}}"##
            ));
        }
    }
    for (u, a, t) in all.iter().skip((page - 1) * limit).take(limit) {
        tracks.push(format!(
            r##"{{"artist":{{"mbid":"","#text":"{a}"}},"streamable":"0","image":[{{"size":"small","#text":"https://lastfm.freetls.fastly.net/i/u/34s/x.png"}}],"mbid":"","album":{{"mbid":"","#text":"Album"}},"name":"{t}","url":"https://www.last.fm/music/x","date":{{"uts":"{u}","#text":"x"}}}}"##
        ));
    }
    format!(
        r#"{{"recenttracks":{{"track":[{}],"@attr":{{"user":"x","totalPages":"{pages}","page":"{page}","perPage":"{limit}","total":"{}"}}}}}}"#,
        tracks.join(","),
        all.len()
    )
}

fn lastfm_handler(state: Arc<Mutex<LastfmState>>) -> Handler {
    Arc::new(move |_method, path, headers, _body| {
        let q = query(path);
        let mut s = state.lock().unwrap();
        if q.get("api_key").map(String::as_str) != Some(API_KEY) {
            return (
                403,
                Vec::new(),
                r#"{"error":10,"message":"Invalid API key"}"#.into(),
            );
        }
        let method = q.get("method").cloned().unwrap_or_default();
        let key = format!("{method}:{}", q.get("page").cloned().unwrap_or_default());
        if let Some(code) = s.errors.get(&key).copied() {
            if code > 0 {
                s.errors.remove(&key);
            }
            return (
                if code.abs() == 29 { 429 } else { 200 },
                Vec::new(),
                format!(r#"{{"error":{},"message":"x"}}"#, code.abs()),
            );
        }
        match method.as_str() {
            "user.getrecenttracks" => {
                if q.get("user").map(String::as_str) != Some("ann_fm") {
                    return ok(r#"{"error":6,"message":"User not found"}"#);
                }
                let page = q.get("page").cloned().unwrap_or_default();
                if q.contains_key("to") {
                    if let Some(n) = s.empty_pages.get(&page).copied() {
                        if n > 0 {
                            *s.empty_pages.get_mut(&page).unwrap() -= 1;
                            if n == 1 {
                                s.empty_pages.remove(&page);
                            }
                        }
                        let full = lastfm_page(&s, &q);
                        let attr = full.find(r#""@attr":{"user""#).unwrap();
                        return ok(format!(
                            r#"{{"recenttracks":{{"track":[],{}"#,
                            &full[attr..]
                        ));
                    }
                }
                let body = lastfm_page(&s, &q);
                if s.etag && !q.contains_key("to") {
                    let tag = etag_of(&body);
                    if headers.get("if-none-match") == Some(&tag) {
                        return (304, vec![("ETag".into(), tag)], String::new());
                    }
                    return (200, vec![("ETag".into(), tag)], body);
                }
                ok(body)
            }
            "track.getinfo" => {
                let title = q.get("track").cloned().unwrap_or_default();
                match s.lengths.get(&title) {
                    Some(l) => ok(format!(
                        r#"{{"track":{{"name":"{title}","duration":"{l}","listeners":"5","toptags":{{"tag":[]}}}}}}"#
                    )),
                    None => ok(r#"{"error":6,"message":"Track not found"}"#),
                }
            }
            _ => ok(r#"{"error":3,"message":"Invalid Method"}"#),
        }
    })
}

#[tokio::test]
async fn spotify_sign_in_sync_refresh_and_lastfm_dedup() {
    let sp_state = Arc::new(Mutex::new(SpotifyState::default()));
    let sp = Fake::start(spotify_handler(sp_state.clone())).await;
    let lf_state = Arc::new(Mutex::new(LastfmState::default()));
    let lf = Fake::start(lastfm_handler(lf_state.clone())).await;
    let now = now_ms();
    let base = now - 3_600_000;
    // Last.fm already has two of the plays Spotify will report.
    {
        let mut s = lf_state.lock().unwrap();
        s.scrobbles = vec![
            (base / 1000 + 400, "Band".into(), "Song 3".into()),
            (base / 1000 + 200, "Band".into(), "Song 2".into()),
        ];
        s.lengths.insert("Song 2".into(), 180_000);
        s.lengths.insert("Song 3".into(), 180_000);
    }
    let mut h = start("spotify", config(&sp.url(), &lf.url())).await;
    let lastfm = h
        .client
        .add_music_service(
            MusicServiceKind::Lastfm,
            None,
            None,
            Some("ann_fm".into()),
            Some(SecretString::new(API_KEY.into())),
        )
        .await
        .unwrap();
    let lastfm = h
        .wait(lastfm.id, "Last.fm backfilled", |r| {
            r.backfill.as_ref().is_some_and(|b| b.done) && r.counts.imported == 2
        })
        .await;
    assert_eq!(lastfm.source_id, format!("lastfm.{}", lastfm.id));

    // Spotify: add, then the sign-in the UI drives.
    let rec = h
        .client
        .add_music_service(
            MusicServiceKind::Spotify,
            Some("Ann's Spotify".into()),
            Some(CLIENT_ID.to_uppercase()),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(rec.state, MusicServiceState::SignedOut);
    assert_eq!(rec.client_id.as_deref(), Some(CLIENT_ID));
    assert_eq!(
        rec.redirect_uri.as_deref(),
        Some("http://127.0.0.1:47821/2logit/spotify/callback")
    );
    assert_eq!(
        code_of(h.client.music_service_sync_now(rec.id).await),
        ErrorCode::Conflict
    );
    assert!(!h.client.test_music_service(rec.id).await.unwrap().ok);
    let sign_in = h.client.spotify_sign_in_start(rec.id).await.unwrap();
    assert!(
        sign_in
            .auth_url
            .starts_with(&format!("{}/authorize?", sp.url()))
    );
    assert!(sign_in.redirect_uri.starts_with("http://127.0.0.1:"));
    assert!(sign_in.redirect_uri.ends_with("/2logit/spotify/callback"));
    let q = query(&sign_in.auth_url);
    assert_eq!(q["client_id"], CLIENT_ID);
    assert_eq!(q["redirect_uri"], sign_in.redirect_uri);
    assert_eq!(q["code_challenge_method"], "S256");
    assert_eq!(q["scope"], "user-read-recently-played");
    let state = q["state"].clone();
    let poll = h
        .client
        .spotify_sign_in_poll(rec.id, sign_in.sign_in_id)
        .await
        .unwrap();
    assert_eq!(poll.state, SpotifySignInState::Waiting);
    // A forged answer (wrong state) is refused and the sign-in goes on.
    let r = browser_get(
        &format!("{}?code=the-code&state=forged", sign_in.redirect_uri),
        None,
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 400"), "{r}");
    let r = browser_get(
        &format!("{}?code=the-code&state={state}", sign_in.redirect_uri),
        Some("attacker.example"),
    )
    .await;
    assert!(r.starts_with("HTTP/1.1 421"), "{r}");
    let poll = h
        .client
        .spotify_sign_in_poll(rec.id, sign_in.sign_in_id)
        .await
        .unwrap();
    assert_eq!(poll.state, SpotifySignInState::Waiting);
    // Spotify's recently played: songs 1-3, songs 2 and 3 are the ones Last.fm has.
    sp_state.lock().unwrap().recent = recent_json(&[
        (base + 200_000 + 180_000, "Band", "Song 2", 180_000),
        (base + 400_000 + 180_000, "Band", "Song 3", 180_000),
        (base + 180_000, "Band", "Song 1", 180_000),
    ]);
    let r = browser_get(
        &format!("{}?code=the-code&state={state}", sign_in.redirect_uri),
        None,
    )
    .await;
    assert!(
        r.starts_with("HTTP/1.1 200") && r.contains("close this tab"),
        "{r}"
    );
    let mut granted = None;
    for _ in 0..200 {
        let p = h
            .client
            .spotify_sign_in_poll(rec.id, sign_in.sign_in_id)
            .await
            .unwrap();
        if p.state != SpotifySignInState::Waiting {
            granted = Some(p);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let granted = granted.unwrap();
    assert_eq!(granted.state, SpotifySignInState::Granted, "{granted:?}");
    let service = granted.service.unwrap();
    assert!(service.signed_in);
    assert_eq!(service.account_name.as_deref(), Some("Ann"));
    // The token request used PKCE: the verifier matches the challenge, no secret.
    let token_req = sp.seen("/api/token").pop().unwrap();
    assert_eq!(token_req.method, "POST");
    let form = query(&format!("?{}", token_req.body));
    assert_eq!(form["grant_type"], "authorization_code");
    assert_eq!(form["redirect_uri"], sign_in.redirect_uri);
    assert_eq!(form["client_id"], CLIENT_ID);
    assert!(!form.contains_key("client_secret"));
    let verifier = &form["code_verifier"];
    assert!((43..=128).contains(&verifier.len()));
    assert_eq!(
        b64url(&Sha256::digest(verifier.as_bytes())),
        q["code_challenge"]
    );
    assert_eq!(
        token_req.headers["content-type"],
        "application/x-www-form-urlencoded"
    );
    // A second answer cannot reach the closed listener.
    assert!(
        TcpStream::connect(
            sign_in
                .redirect_uri
                .trim_start_matches("http://")
                .split('/')
                .next()
                .unwrap()
        )
        .await
        .is_err()
    );

    // The first sync: song 1 new, songs 2 and 3 replace Last.fm's copies.
    let synced = h
        .wait(rec.id, "Spotify synced", |r| r.counts.imported == 3)
        .await;
    assert_eq!(synced.counts.last_replaced, 2, "{synced:?}");
    assert_eq!(synced.source_id, format!("spotify.live.{}", rec.id));
    assert_eq!(synced.state, MusicServiceState::Idle);
    let recent_reqs = sp.seen("/v1/me/player/recently-played");
    assert!(recent_reqs[0].path.contains("limit=50"));
    assert!(!recent_reqs[0].path.contains("after="), "no cursor yet");
    assert!(h.client.test_music_service(rec.id).await.unwrap().ok);

    // Token refresh: the API stops accepting the access token; the engine
    // refreshes (the refresh token rotates) and asks again. Song 4 is new.
    {
        let mut s = sp_state.lock().unwrap();
        s.access = "revoked".into();
        s.recent = recent_json(&[(now - 60_000, "Band", "Song 4", 200_000)]);
    }
    let r = h.client.music_service_sync_now(rec.id).await.unwrap();
    let r = if r.counts.imported == 4 {
        r
    } else {
        h.wait(rec.id, "after refresh", |r| r.counts.imported == 4)
            .await
    };
    assert_eq!(r.counts.last_inserted, 1);
    let after = sp.seen("recently-played").last().unwrap().path.clone();
    assert!(after.contains("after="), "{after}");
    let refreshes: Vec<Seen> = sp
        .seen("/api/token")
        .into_iter()
        .filter(|s| s.body.contains("grant_type=refresh_token"))
        .collect();
    assert_eq!(refreshes.len(), 1);
    assert!(refreshes[0].body.contains("refresh_token=refresh-1"));

    // 429 with a quota reason: shown, and nothing is asked before Retry-After.
    tokio::time::sleep(Duration::from_millis(5_100)).await;
    sp_state.lock().unwrap().fail_recent = Some((
        429,
        vec![("Retry-After".into(), "120".into())],
        r#"{"error":{"status":429,"message":"x","reason":"QUOTA_EXCEEDED"}}"#.into(),
    ));
    let before = sp.seen("recently-played").len();
    h.client.music_service_sync_now(rec.id).await.unwrap();
    let r = h
        .wait(rec.id, "rate limited", |r| {
            r.state == MusicServiceState::RateLimited
        })
        .await;
    assert!(r.quota_exceeded);
    assert!(r.rate_limited_until_utc_ms.unwrap() > now_ms() + 100_000);
    assert_eq!(sp.seen("recently-played").len(), before + 1);
    // "Sync now" while waiting: no request before Retry-After.
    tokio::time::sleep(Duration::from_millis(5_100)).await;
    let r = h.client.music_service_sync_now(rec.id).await.unwrap();
    assert_eq!(r.state, MusicServiceState::RateLimited);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(sp.seen("recently-played").len(), before + 1);

    // Another account on the same entry is refused; Last.fm's view of it.
    let all = h.client.music_services().await.unwrap();
    assert_eq!(all.len(), 2);
    let lf_rec = all
        .iter()
        .find(|r| r.kind == MusicServiceKind::Lastfm)
        .unwrap();
    assert_eq!(
        lf_rec.counts.imported, 2,
        "Last.fm's copies stay stored (hidden)"
    );

    // Remove: the list shrinks, the plays stay.
    let left = h.client.remove_music_service(rec.id).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(
        code_of(h.client.music_service_status(rec.id).await),
        ErrorCode::NotFound
    );

    let disk = h.finish().await;
    for secret in [
        "access-1",
        "access-2",
        "refresh-1",
        "refresh-2",
        API_KEY,
        "the-code",
        "spotify-user-42",
        "ann@example.com",
    ] {
        assert!(
            !contains(&disk, secret),
            "{secret} must not be stored in clear"
        );
    }
}

#[tokio::test]
async fn spotify_refused_refresh_and_denied_sign_in() {
    let sp_state = Arc::new(Mutex::new(SpotifyState::default()));
    let sp = Fake::start(spotify_handler(sp_state.clone())).await;
    let mut cfg = config(&sp.url(), "http://127.0.0.1:9");
    cfg.sign_in_timeout = Duration::from_secs(30);
    let mut h = start("spotify-refused", cfg).await;
    let rec = h
        .client
        .add_music_service(
            MusicServiceKind::Spotify,
            None,
            Some(CLIENT_ID.into()),
            None,
            None,
        )
        .await
        .unwrap();
    // Declined on Spotify's page.
    let sign_in = h.client.spotify_sign_in_start(rec.id).await.unwrap();
    let state = query(&sign_in.auth_url)["state"].clone();
    browser_get(
        &format!("{}?error=access_denied&state={state}", sign_in.redirect_uri),
        None,
    )
    .await;
    let mut p = h
        .client
        .spotify_sign_in_poll(rec.id, sign_in.sign_in_id)
        .await
        .unwrap();
    for _ in 0..100 {
        if p.state != SpotifySignInState::Waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        p = h
            .client
            .spotify_sign_in_poll(rec.id, sign_in.sign_in_id)
            .await
            .unwrap();
    }
    assert_eq!(p.state, SpotifySignInState::Denied);
    // An unknown sign-in id is expired.
    let p = h.client.spotify_sign_in_poll(rec.id, 999).await.unwrap();
    assert_eq!(p.state, SpotifySignInState::Expired);
    // A wrong code: the exchange fails.
    let sign_in = h.client.spotify_sign_in_start(rec.id).await.unwrap();
    let state = query(&sign_in.auth_url)["state"].clone();
    browser_get(
        &format!("{}?code=wrong&state={state}", sign_in.redirect_uri),
        None,
    )
    .await;
    let mut p = h
        .client
        .spotify_sign_in_poll(rec.id, sign_in.sign_in_id)
        .await
        .unwrap();
    for _ in 0..100 {
        if p.state != SpotifySignInState::Waiting {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        p = h
            .client
            .spotify_sign_in_poll(rec.id, sign_in.sign_in_id)
            .await
            .unwrap();
    }
    assert_eq!(p.state, SpotifySignInState::Failed, "{p:?}");
    // Sign in properly, then the refresh token is revoked.
    sp_state.lock().unwrap().recent = recent_json(&[]);
    let sign_in = h.client.spotify_sign_in_start(rec.id).await.unwrap();
    let state = query(&sign_in.auth_url)["state"].clone();
    browser_get(
        &format!("{}?code=the-code&state={state}", sign_in.redirect_uri),
        None,
    )
    .await;
    h.wait(rec.id, "signed in and synced", |r| {
        r.signed_in && r.last_sync_success_utc_ms.is_some()
    })
    .await;
    {
        let mut s = sp_state.lock().unwrap();
        s.access = "revoked".into();
        s.refresh = "revoked".into();
    }
    h.client.music_service_sync_now(rec.id).await.unwrap();
    let r = h
        .wait(rec.id, "refused", |r| {
            r.state == MusicServiceState::AuthFailed
        })
        .await;
    assert!(r.signed_in, "a first refusal keeps the tokens");
    assert!(r.last_error.unwrap().contains("refused"));
    h.finish().await;
}

// ---------------------------------------------------------------- Last.fm

fn synthetic(n: usize, tracks: usize, newest: i64, gap_s: i64) -> Vec<(i64, String, String)> {
    (0..n)
        .map(|i| {
            (
                newest - i as i64 * gap_s,
                // Each track has one artist (a catalogue of `tracks` items).
                format!("Artist {}", (i % tracks) % 97),
                format!("Track {}", i % tracks),
            )
        })
        .collect()
}

#[tokio::test]
async fn lastfm_backfill_resumes_incremental_now_playing_and_errors() {
    let state = Arc::new(Mutex::new(LastfmState::default()));
    let lf = Fake::start(lastfm_handler(state.clone())).await;
    let now_s = now_ms() / 1000;
    {
        let mut s = state.lock().unwrap();
        // 23 scrobbles, 4 minutes apart, ending an hour ago; pages of 5.
        s.scrobbles = synthetic(23, 7, now_s - 3600, 240);
        for t in 0..5 {
            s.lengths.insert(format!("Track {t}"), 200_000);
        }
        // A rate limit and a temporary error are retried; page 3 fails for good.
        s.errors.insert("user.getrecenttracks:2".into(), 29);
        s.errors.insert("track.getinfo:".into(), 16);
        s.errors.insert("user.getrecenttracks:3".into(), -11);
    }
    let mut cfg = config("http://127.0.0.1:9", &lf.url());
    cfg.lastfm_page_limit = 5;
    let mut h = start("lastfm", cfg.clone()).await;
    // Bad input is refused before anything is stored.
    assert_eq!(
        code_of(
            h.client
                .add_music_service(
                    MusicServiceKind::Lastfm,
                    None,
                    None,
                    Some("ann_fm".into()),
                    Some(SecretString::new("short".into()))
                )
                .await
        ),
        ErrorCode::BadRequest
    );
    assert_eq!(
        code_of(
            h.client
                .add_music_service(
                    MusicServiceKind::Lastfm,
                    None,
                    None,
                    None,
                    Some(SecretString::new(API_KEY.into()))
                )
                .await
        ),
        ErrorCode::BadRequest
    );
    let rec = h
        .client
        .add_music_service(
            MusicServiceKind::Lastfm,
            Some("Ann".into()),
            None,
            Some("ann_fm".into()),
            Some(SecretString::new(API_KEY.into())),
        )
        .await
        .unwrap();
    assert!(rec.signed_in);
    assert_eq!(rec.cap_bytes, Some(90_000_000));
    // Pages 1-2 are stored, page 3 keeps failing: the sync ends with an error.
    let r = h
        .wait(rec.id, "failed at page 3", |r| {
            r.state == MusicServiceState::Error
        })
        .await;
    assert_eq!(r.counts.imported, 10, "{r:?}");
    let b = r.backfill.unwrap();
    assert_eq!((b.done, b.pages_done, b.pages_total), (false, 2, Some(5)));
    assert!(r.last_error.unwrap().contains("temporarily"));
    // The engine stops and starts again; the backfill continues at page 3.
    h.stop_engine().await;
    state.lock().unwrap().errors.clear();
    let seen_before = lf.seen("method=user.getrecenttracks").len();
    h.restart_engine(cfg.clone()).await;
    let r = h
        .wait(rec.id, "backfill done", |r| {
            // The total is counted when the sync ends.
            !r.syncing && r.backfill.as_ref().is_some_and(|b| b.done)
        })
        .await;
    assert_eq!(r.counts.imported, 23, "{r:?}");
    let pages_after: Vec<String> = lf.seen("method=user.getrecenttracks")[seen_before..]
        .iter()
        .filter(|s| s.path.contains("&to="))
        .map(|s| query(&s.path)["page"].clone())
        .collect();
    assert_eq!(pages_after, ["3", "4", "5"], "pages 1-2 are not read again");
    // Every track (artist + title) was looked up once, also the ones Last.fm
    // does not know (Track 5 and 6), across the restart.
    let lookups = lf.seen("method=track.getinfo");
    let distinct: std::collections::HashSet<(String, String)> = lookups
        .iter()
        .map(|s| {
            let q = query(&s.path);
            (q["artist"].clone(), q["track"].clone())
        })
        .collect();
    assert_eq!(distinct.len(), 7);
    assert_eq!(lookups.len(), 8, "one retry after error 16");

    // New scrobbles and a track playing now.
    {
        let mut s = state.lock().unwrap();
        s.scrobbles
            .insert(0, (now_s - 600, "Artist 1".into(), "Track 1".into()));
        s.now_playing = Some(("Artist 2".into(), "Now Song".into()));
    }
    tokio::time::sleep(Duration::from_millis(5_100)).await;
    let r = h.client.music_service_sync_now(rec.id).await.unwrap();
    let r = if r.counts.imported == 24 {
        r
    } else {
        h.wait(rec.id, "incremental", |r| r.counts.imported == 24)
            .await
    };
    assert_eq!(r.now_playing.as_ref().unwrap().title, "Now Song");
    let inc = lf
        .seen("method=user.getrecenttracks")
        .last()
        .unwrap()
        .path
        .clone();
    assert!(inc.contains("&from=") && !inc.contains("&to="), "{inc}");
    let status = h.client.media_status().await.unwrap();
    let np = status
        .now_playing
        .iter()
        .find(|n| n.detection == "lastfm")
        .unwrap();
    assert_eq!(np.name, "Artist 2 - Now Song");
    assert_eq!(np.device.as_deref(), Some("Last.fm"));
    assert!(!np.counted, "not stored until it is a dated scrobble");
    assert!(r.stored_bytes.unwrap() > 24 * 160);

    // A wrong API key: refused, kept for the user to replace.
    let r = h
        .client
        .configure_music_service(
            rec.id,
            None,
            None,
            Some(SecretString::new("00000000000000000000000000000000".into())),
        )
        .await
        .unwrap();
    assert!(r.signed_in);
    let r = h
        .wait(rec.id, "key refused", |r| {
            r.state == MusicServiceState::AuthFailed
        })
        .await;
    assert!(r.last_error.unwrap().contains("API key"));
    let r = h
        .client
        .configure_music_service(rec.id, None, None, Some(SecretString::new(API_KEY.into())))
        .await
        .unwrap();
    assert!(r.signed_in);
    h.wait(rec.id, "key accepted", |r| {
        r.state == MusicServiceState::Idle
    })
    .await;
    assert!(h.client.test_music_service(rec.id).await.unwrap().ok);
    // An unknown user.
    let other = h
        .client
        .add_music_service(
            MusicServiceKind::Lastfm,
            None,
            None,
            Some("nobody".into()),
            Some(SecretString::new(API_KEY.into())),
        )
        .await
        .unwrap();
    let r = h
        .wait(other.id, "unknown user", |r| {
            r.state == MusicServiceState::Error
        })
        .await;
    assert!(r.last_error.unwrap().contains("does not know"));
    let disk = h.finish().await;
    assert!(
        !contains(&disk, API_KEY),
        "the API key is stored encrypted only"
    );
}

#[tokio::test]
async fn lastfm_stops_at_the_usage_cap() {
    let state = Arc::new(Mutex::new(LastfmState::default()));
    let lf = Fake::start(lastfm_handler(state.clone())).await;
    state.lock().unwrap().scrobbles = synthetic(400, 50, now_ms() / 1000 - 3600, 200);
    let mut cfg = config("http://127.0.0.1:9", &lf.url());
    cfg.lastfm_page_limit = 50;
    cfg.lastfm_cap_bytes = 20_000;
    let mut h = start("lastfm-cap", cfg).await;
    let rec = h
        .client
        .add_music_service(
            MusicServiceKind::Lastfm,
            None,
            None,
            Some("ann_fm".into()),
            Some(SecretString::new(API_KEY.into())),
        )
        .await
        .unwrap();
    let r = h
        .wait(rec.id, "capped", |r| r.state == MusicServiceState::Capped)
        .await;
    assert!(r.counts.imported > 0 && r.counts.imported < 400, "{r:?}");
    assert!(r.stored_bytes.unwrap() >= 20_000);
    assert!(r.last_error.unwrap().contains("100 MB"));
    assert!(!r.backfill.unwrap().done);
    h.finish().await;
}

// ---------------------------------------------------------------- review fixes

async fn wait_sign_in(h: &mut Harness, service_id: i64, sign_in_id: i64) -> SpotifySignInState {
    for _ in 0..200 {
        let p = h
            .client
            .spotify_sign_in_poll(service_id, sign_in_id)
            .await
            .unwrap();
        if p.state != SpotifySignInState::Waiting {
            return p.state;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the sign-in never finished");
}

#[tokio::test]
async fn spotify_retries_on_the_same_callback_port() {
    let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = reserved.local_addr().unwrap().port();
    let mut cfg = config("http://127.0.0.1:9", "http://127.0.0.1:9");
    cfg.spotify_callback_port = port;
    let mut h = start("spotify-fixed-port", cfg).await;
    let service = h
        .client
        .add_music_service(
            MusicServiceKind::Spotify,
            None,
            Some(CLIENT_ID.into()),
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(
        code_of(h.client.spotify_sign_in_start(service.id).await),
        ErrorCode::Conflict
    );
    drop(reserved);

    let first = h.client.spotify_sign_in_start(service.id).await.unwrap();
    let second = h.client.spotify_sign_in_start(service.id).await.unwrap();
    let expected = format!("http://127.0.0.1:{port}/2logit/spotify/callback");
    assert_eq!(first.redirect_uri, expected);
    assert_eq!(second.redirect_uri, expected);
    assert_eq!(query(&second.auth_url)["redirect_uri"], expected);
    assert_ne!(
        query(&first.auth_url)["state"],
        query(&second.auth_url)["state"]
    );
    assert_eq!(
        h.client
            .spotify_sign_in_poll(service.id, first.sign_in_id)
            .await
            .unwrap()
            .state,
        SpotifySignInState::Expired
    );
    h.finish().await;
}

#[tokio::test]
async fn spotify_sign_in_rejects_a_client_id_changed_during_authorization() {
    let state = Arc::new(Mutex::new(SpotifyState::default()));
    let spotify = Fake::start(spotify_handler(state)).await;
    let mut h = start(
        "stale-spotify-sign-in",
        config(&spotify.url(), "http://127.0.0.1:9"),
    )
    .await;
    let rec = h
        .client
        .add_music_service(
            MusicServiceKind::Spotify,
            None,
            Some(CLIENT_ID.into()),
            None,
            None,
        )
        .await
        .unwrap();
    let sign_in = h.client.spotify_sign_in_start(rec.id).await.unwrap();
    h.client
        .configure_music_service(
            rec.id,
            None,
            Some("fedcba9876543210fedcba9876543210".into()),
            None,
        )
        .await
        .unwrap();
    let state = query(&sign_in.auth_url)["state"].clone();
    browser_get(
        &format!("{}?code=the-code&state={state}", sign_in.redirect_uri),
        None,
    )
    .await;
    assert_eq!(
        wait_sign_in(&mut h, rec.id, sign_in.sign_in_id).await,
        SpotifySignInState::Failed
    );
    assert!(
        !h.client
            .music_service_status(rec.id)
            .await
            .unwrap()
            .signed_in
    );
    h.finish().await;
}

/// A worker stopped while Spotify answers a refresh must retain the new tokens.
#[tokio::test]
async fn a_refresh_in_flight_survives_stopping_the_worker() {
    let sp_state = Arc::new(Mutex::new(SpotifyState::default()));
    let sp = Fake::start(spotify_handler(sp_state.clone())).await;
    sp_state.lock().unwrap().recent = recent_json(&[]);
    let mut h = start("refresh-abort", config(&sp.url(), "http://127.0.0.1:9")).await;
    let rec = h
        .client
        .add_music_service(
            MusicServiceKind::Spotify,
            None,
            Some(CLIENT_ID.into()),
            None,
            None,
        )
        .await
        .unwrap();
    let sign_in = h.client.spotify_sign_in_start(rec.id).await.unwrap();
    let state = query(&sign_in.auth_url)["state"].clone();
    browser_get(
        &format!("{}?code=the-code&state={state}", sign_in.redirect_uri),
        None,
    )
    .await;
    assert_eq!(
        wait_sign_in(&mut h, rec.id, sign_in.sign_in_id).await,
        SpotifySignInState::Granted
    );
    h.wait(rec.id, "first sync", |r| {
        r.last_sync_success_utc_ms.is_some()
    })
    .await;
    // A rename alone does not restart (and so not re-sync) the account.
    let before = sp.seen("recently-played").len();
    let r = h
        .client
        .configure_music_service(rec.id, Some("Renamed".into()), None, None)
        .await
        .unwrap();
    assert_eq!(r.display_name, "Renamed");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sp.seen("recently-played").len(), before);
    // The access token is refused; the refresh answer is slow; the account
    // is switched off while Spotify is answering it.
    {
        let mut s = sp_state.lock().unwrap();
        s.access = "revoked".into();
        s.refresh_delay_ms = 1500;
    }
    let pipe = h.pipe.clone();
    let id = rec.id;
    let sync = tokio::spawn(async move {
        let mut c = Client::connect(&pipe).await.unwrap();
        let _ = c.music_service_sync_now(id).await;
    });
    for _ in 0..200 {
        if sp_state.lock().unwrap().refresh_started {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(sp_state.lock().unwrap().refresh_started);
    h.client
        .set_music_service_enabled(rec.id, false)
        .await
        .unwrap();
    sync.await.unwrap();
    tokio::time::sleep(Duration::from_millis(2000)).await;
    sp_state.lock().unwrap().refresh_delay_ms = 0;
    // Switched on again: the stored tokens are the rotated ones.
    let last = h
        .client
        .music_service_status(rec.id)
        .await
        .unwrap()
        .last_sync_success_utc_ms;
    h.client
        .set_music_service_enabled(rec.id, true)
        .await
        .unwrap();
    let r = h
        .wait(rec.id, "synced with the rotated tokens", |r| {
            r.last_sync_success_utc_ms > last && r.state == MusicServiceState::Idle
        })
        .await;
    assert!(r.signed_in);
    let refreshes = sp
        .seen("/api/token")
        .into_iter()
        .filter(|s| s.body.contains("grant_type=refresh_token"))
        .count();
    assert_eq!(refreshes, 1, "no second refresh with a stale refresh token");
    h.finish().await;
}

/// Review finding 3: validators of a pass that failed must not make the
/// next pass skip the new scrobbles (304 = "nothing new").
#[tokio::test]
async fn lastfm_validators_of_a_failed_pass_are_not_kept() {
    let state = Arc::new(Mutex::new(LastfmState::default()));
    let lf = Fake::start(lastfm_handler(state.clone())).await;
    let now_s = now_ms() / 1000;
    {
        let mut s = state.lock().unwrap();
        s.scrobbles = synthetic(6, 3, now_s - 7200, 240);
        s.etag = true;
    }
    let mut h = start("lastfm-etag", config("http://127.0.0.1:9", &lf.url())).await;
    let rec = h
        .client
        .add_music_service(
            MusicServiceKind::Lastfm,
            None,
            None,
            Some("ann_fm".into()),
            Some(SecretString::new(API_KEY.into())),
        )
        .await
        .unwrap();
    h.wait(rec.id, "backfilled", |r| {
        r.counts.imported == 6 && r.state == MusicServiceState::Idle
    })
    .await;
    // A new scrobble of a new track; its length look-up keeps failing, so
    // the pass that read it fails.
    {
        let mut s = state.lock().unwrap();
        s.scrobbles
            .insert(0, (now_s - 600, "Artist 9".into(), "Fresh".into()));
        s.errors.insert("track.getinfo:".into(), -11);
    }
    tokio::time::sleep(Duration::from_millis(5_100)).await;
    h.client.music_service_sync_now(rec.id).await.unwrap();
    h.wait(rec.id, "failed pass", |r| {
        r.state == MusicServiceState::Error
    })
    .await;
    // Fixed: the next pass reads the scrobble and stores it.
    state.lock().unwrap().errors.clear();
    tokio::time::sleep(Duration::from_millis(5_100)).await;
    h.client.music_service_sync_now(rec.id).await.unwrap();
    let r = h
        .wait(rec.id, "stored after all", |r| r.counts.imported == 7)
        .await;
    assert_eq!(r.state, MusicServiceState::Idle);
    // A pass with nothing new is answered 304 (the validators of the
    // successful pass are used).
    tokio::time::sleep(Duration::from_millis(5_100)).await;
    h.client.music_service_sync_now(rec.id).await.unwrap();
    h.wait(rec.id, "idle again", |r| r.state == MusicServiceState::Idle)
        .await;
    let last = lf
        .seen("method=user.getrecenttracks")
        .into_iter()
        .rfind(|s| !s.path.contains("&to="))
        .unwrap();
    assert!(last.headers.contains_key("if-none-match"), "{last:?}");
    h.finish().await;
}

/// Review finding 4: an empty page before the last one does not end the
/// backfill.
#[tokio::test]
async fn an_empty_lastfm_page_does_not_end_the_backfill() {
    let state = Arc::new(Mutex::new(LastfmState::default()));
    let lf = Fake::start(lastfm_handler(state.clone())).await;
    {
        let mut s = state.lock().unwrap();
        s.scrobbles = synthetic(19, 4, now_ms() / 1000 - 3600, 240);
        // Page 2 is empty once (retried at once) ...
        s.empty_pages.insert("2".into(), 1);
        // ... page 3 stays empty for now.
        s.empty_pages.insert("3".into(), -1);
    }
    let mut cfg = config("http://127.0.0.1:9", &lf.url());
    cfg.lastfm_page_limit = 5;
    let mut h = start("lastfm-empty", cfg).await;
    let rec = h
        .client
        .add_music_service(
            MusicServiceKind::Lastfm,
            None,
            None,
            Some("ann_fm".into()),
            Some(SecretString::new(API_KEY.into())),
        )
        .await
        .unwrap();
    let r = h
        .wait(rec.id, "stopped at page 3", |r| {
            r.state == MusicServiceState::Error
        })
        .await;
    let b = r.backfill.unwrap();
    assert_eq!((b.done, b.pages_done), (false, 2), "page 3 not skipped");
    assert_eq!(r.counts.imported, 10);
    assert!(r.last_error.unwrap().contains("empty page 3"));
    // Last.fm answers again: the backfill continues at page 3 and finishes.
    state.lock().unwrap().empty_pages.clear();
    tokio::time::sleep(Duration::from_millis(5_100)).await;
    h.client.music_service_sync_now(rec.id).await.unwrap();
    let r = h
        .wait(rec.id, "done", |r| {
            r.backfill.as_ref().is_some_and(|b| b.done)
        })
        .await;
    assert_eq!(r.counts.imported, 19);
    h.finish().await;
}

// ---------------------------------------------------------------- measurement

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

/// Measurement, not a regular test (run with `--release -- --ignored`):
/// a 100 000-scrobble Last.fm backfill (5 000 distinct tracks, lengths
/// looked up) from the fake server, no request spacing. The fake runs in
/// the same process.
#[tokio::test]
#[ignore = "measurement: run with --release -- --ignored --nocapture"]
async fn lastfm_backfill_100k_peak_memory() {
    const N: usize = 100_000;
    let state = Arc::new(Mutex::new(LastfmState::default()));
    {
        let mut s = state.lock().unwrap();
        s.scrobbles = synthetic(N, 5_000, now_ms() / 1000 - 3600, 200);
        for t in 0..4_000 {
            s.lengths.insert(format!("Track {t}"), 150_000 + t as i64);
        }
    }
    let lf = Fake::start(lastfm_handler(state.clone())).await;
    let mut h = start("lastfm-100k", config("http://127.0.0.1:9", &lf.url())).await;
    let (peak0, ws0) = peak_and_current_working_set();
    let started = std::time::Instant::now();
    let rec = h
        .client
        .add_music_service(
            MusicServiceKind::Lastfm,
            None,
            None,
            Some("ann_fm".into()),
            Some(SecretString::new(API_KEY.into())),
        )
        .await
        .unwrap();
    let mut r = h.client.music_service_status(rec.id).await.unwrap();
    while !r.backfill.as_ref().is_some_and(|b| b.done) {
        tokio::time::sleep(Duration::from_millis(100)).await;
        r = h.client.music_service_status(rec.id).await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(1200), "{r:?}");
    }
    let elapsed = started.elapsed();
    let (peak1, ws1) = peak_and_current_working_set();
    println!(
        "Last.fm backfill: {} plays (short {}, invalid {}, duplicate {}), {} pages, {} length \
         lookups in {:.1} s; process working set {:.1} MB before, peak {:.1} MB during (peak \
         before {:.1} MB), {:.1} MB after; stored estimate {:.1} MB",
        r.counts.imported,
        r.counts.last_skipped_short,
        r.counts.last_skipped_invalid,
        r.counts.last_skipped_duplicate,
        r.backfill.as_ref().unwrap().pages_done,
        r.counts.lengths_looked_up,
        elapsed.as_secs_f64(),
        ws0 as f64 / 1048576.0,
        peak1 as f64 / 1048576.0,
        peak0 as f64 / 1048576.0,
        ws1 as f64 / 1048576.0,
        r.stored_bytes.unwrap_or(0) as f64 / 1e6,
    );
    assert!(r.counts.imported >= N as u64 - 10, "{r:?}");
    h.finish().await;
}
