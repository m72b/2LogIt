//! The Stremio addon (Feature 7b, ADR 0006): a tiny HTTP listener on
//! `127.0.0.1:<port>` whose manifest declares only the `player` resource.
//! Stremio calls `/player/{type}/{videoID}/{extraArgs}.json` with
//! `action=start|pause|stop&currentTime=<ms>&duration=<ms>`; movies are
//! `tt1234567`, episodes `tt1234567:<season>:<episode>`.
//!
//! Any local program (and, through the browser, any web page) can call the
//! listener, so every request is validated strictly: only `GET` / `OPTIONS`,
//! a bounded request head, only IMDb ids and numbers, a bounded number of
//! connections; browser requests from other web origins are refused
//! (see [`origin_allowed`]). A forged event can at worst create a fake
//! watch record. Nothing here panics on input.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc};

use super::items::{ItemDesc, ItemKind, media_item};
use super::net::{self, BaseUrl, NetError, Request};
use crate::media::classify::MediaItem;

/// Largest request head accepted.
const MAX_HEAD: usize = 8 * 1024;
/// Longest request target.
const MAX_TARGET: usize = 512;
/// Concurrent connections served.
const MAX_CONNECTIONS: usize = 16;
/// A request must arrive within this time.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest time value accepted in an event (10 days, ms).
const MAX_TIME_MS: u64 = 10 * 86_400_000;

/// The manifest (player events only; no catalogs, streams, meta, subtitles).
pub fn manifest() -> String {
    serde_json::json!({
        "id": "app.twologit.watchlog",
        "version": "1.0.0",
        "name": "2LogIt",
        "description": "Records what you watch in Stremio in 2LogIt on this PC. Receives only \
                        play / pause / stop events; adds no catalogs or streams.",
        "resources": ["player"],
        "types": ["movie", "series"],
        "idPrefixes": ["tt"],
        "catalogs": [],
        "behaviorHints": {"configurable": false, "configurationRequired": false}
    })
    .to_string()
}

/// A validated video id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct VideoId {
    /// `tt` + 1..=10 digits.
    pub imdb: String,
    /// Season and episode of a series episode.
    pub episode: Option<(u32, u32)>,
}

impl VideoId {
    pub fn as_key(&self) -> String {
        match self.episode {
            Some((s, e)) => format!("{}:{s}:{e}", self.imdb),
            None => self.imdb.clone(),
        }
    }
}

/// What a player event says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Start,
    Pause,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerEvent {
    pub video: VideoId,
    pub action: Action,
    pub current_ms: Option<u64>,
    pub duration_ms: Option<u64>,
}

fn imdb_ok(id: &str) -> bool {
    id.len() >= 3
        && id.len() <= 12
        && id.starts_with("tt")
        && id[2..].bytes().all(|b| b.is_ascii_digit())
}

/// Percent-decode (strict: only `%XX` escapes, ASCII result).
fn decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = s.get(i + 1..i + 3)?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    let text = String::from_utf8(out).ok()?;
    text.is_ascii().then_some(text)
}

/// Parse `type` + `videoID` (already decoded).
pub fn parse_video(kind: &str, id: &str) -> Option<VideoId> {
    let parts: Vec<&str> = id.split(':').collect();
    match (kind, parts.as_slice()) {
        ("movie", [imdb]) if imdb_ok(imdb) => Some(VideoId {
            imdb: (*imdb).to_owned(),
            episode: None,
        }),
        ("series", [imdb, season, episode]) if imdb_ok(imdb) => {
            let num = |t: &str, max: u32| {
                (!t.is_empty() && t.len() <= 6 && t.bytes().all(|b| b.is_ascii_digit()))
                    .then(|| t.parse::<u32>().ok())
                    .flatten()
                    .filter(|n| *n <= max)
            };
            Some(VideoId {
                imdb: (*imdb).to_owned(),
                episode: Some((num(season, 1000)?, num(episode, 100_000)?)),
            })
        }
        _ => None,
    }
}

/// Parse a request target: `Ok(None)` for the manifest.
pub fn parse_target(target: &str) -> Result<Option<PlayerEvent>, &'static str> {
    if target.len() > MAX_TARGET {
        return Err("too long");
    }
    let path = target.split('?').next().unwrap_or("");
    if path == "/manifest.json" {
        return Ok(None);
    }
    let rest = path.strip_prefix("/player/").ok_or("unknown route")?;
    let rest = rest.strip_suffix(".json").ok_or("unknown route")?;
    let segs: Vec<&str> = rest.split('/').collect();
    let [kind, id, extra] = segs.as_slice() else {
        return Err("bad player route");
    };
    let id = decode(id).ok_or("bad id")?;
    let video = parse_video(kind, &id).ok_or("bad id")?;
    let extra = decode(extra).ok_or("bad arguments")?;
    let mut action = None;
    let mut current = None;
    let mut duration = None;
    let pairs: Vec<&str> = extra.split('&').collect();
    if pairs.len() > 8 {
        return Err("bad arguments");
    }
    let time = |v: &str| {
        (!v.is_empty() && v.len() <= 12 && v.bytes().all(|b| b.is_ascii_digit()))
            .then(|| v.parse::<u64>().ok())
            .flatten()
            .filter(|t| *t <= MAX_TIME_MS)
    };
    for pair in pairs {
        let (k, v) = pair.split_once('=').ok_or("bad arguments")?;
        match k {
            "action" => {
                action = Some(match v {
                    "start" => Action::Start,
                    "pause" => Action::Pause,
                    "stop" => Action::Stop,
                    _ => return Err("bad action"),
                });
            }
            "currentTime" => current = Some(time(v).ok_or("bad time")?),
            "duration" => duration = Some(time(v).ok_or("bad time")?),
            _ => {}
        }
    }
    Ok(Some(PlayerEvent {
        video,
        action: action.ok_or("no action")?,
        current_ms: current,
        duration_ms: duration,
    }))
}

/// Browser requests (they carry `Sec-Fetch-*` headers) must come from
/// Stremio's own web origins (`https://*.strem.io`, `https://*.stremio.com`)
/// or this PC; requests without them (local programs, Stremio's native
/// shell) are accepted. Stops other web pages from forging events.
pub fn origin_allowed(origin: Option<&str>, browser: bool) -> bool {
    let Some(origin) = origin else {
        return !browser;
    };
    let o = origin.to_ascii_lowercase();
    if o == "null" {
        return false;
    }
    if let Some(host) = o.strip_prefix("https://") {
        let host = host.split(':').next().unwrap_or("");
        return host == "strem.io"
            || host.ends_with(".strem.io")
            || host == "stremio.com"
            || host.ends_with(".stremio.com");
    }
    if let Some(host) = o.strip_prefix("http://") {
        let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
        return host == "127.0.0.1" || host == "localhost";
    }
    false
}

/// What the listener hands on.
pub type EventTx = mpsc::Sender<PlayerEvent>;

/// Counters for the status.
pub trait Counters: Send + Sync {
    fn accepted(&self);
    fn rejected(&self);
}

/// Bind `127.0.0.1:port` (never another address).
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await
}

/// Serve until the task is aborted.
pub async fn serve(listener: TcpListener, port: u16, events: EventTx, counters: Arc<dyn Counters>) {
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        };
        if !peer.ip().is_loopback() {
            continue;
        }
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let (events, counters) = (events.clone(), counters.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let _ = tokio::time::timeout(
                READ_TIMEOUT * 2,
                handle(stream, port, events, counters.as_ref()),
            )
            .await;
        });
    }
}

async fn respond(stream: &mut TcpStream, status: &str, body: &str) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\n\
         Access-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, OPTIONS\r\n\
         Access-Control-Allow-Headers: *\r\nAccess-Control-Allow-Private-Network: true\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// `Host` must name this listener (`127.0.0.1:<port>` or
/// `localhost:<port>`): a page on another name that resolves to 127.0.0.1
/// (DNS rebinding) is refused, also in browsers without `Sec-Fetch-*`.
pub fn host_allowed(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return false;
    };
    let host = host.trim().to_ascii_lowercase();
    host == format!("127.0.0.1:{port}") || host == format!("localhost:{port}")
}

async fn handle(mut stream: TcpStream, port: u16, events: EventTx, counters: &dyn Counters) {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 2048];
    let head_len = loop {
        let n = match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => n,
            _ => return,
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            if i + 4 <= MAX_HEAD {
                break i + 4;
            }
        }
        if buf.len() > MAX_HEAD {
            respond(&mut stream, "431 Request Header Fields Too Large", "{}").await;
            return;
        }
    };
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut req = httparse::Request::new(&mut headers);
    if !matches!(
        req.parse(&buf[..head_len]),
        Ok(httparse::Status::Complete(_))
    ) {
        respond(&mut stream, "400 Bad Request", "{}").await;
        return;
    }
    let method = req.method.unwrap_or("");
    let target = req.path.unwrap_or("").to_owned();
    let header = |name: &str| {
        req.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .and_then(|h| std::str::from_utf8(h.value).ok())
    };
    let browser = req
        .headers
        .iter()
        .any(|h| h.name.len() > 10 && h.name[..10].eq_ignore_ascii_case("sec-fetch-"));
    let origin_ok = origin_allowed(header("origin"), browser);
    if !host_allowed(header("host"), port) {
        counters.rejected();
        respond(&mut stream, "421 Misdirected Request", "{}").await;
        return;
    }
    match method {
        "OPTIONS" => respond(&mut stream, "204 No Content", "").await,
        "GET" => match parse_target(&target) {
            Ok(None) => respond(&mut stream, "200 OK", &manifest()).await,
            Ok(Some(_)) if !origin_ok => {
                counters.rejected();
                respond(&mut stream, "403 Forbidden", "{}").await;
            }
            Ok(Some(event)) => {
                if events.try_send(event).is_ok() {
                    counters.accepted();
                } else {
                    counters.rejected();
                }
                respond(&mut stream, "200 OK", "{}").await;
            }
            Err(_) => {
                counters.rejected();
                respond(&mut stream, "404 Not Found", "{}").await;
            }
        },
        _ => respond(&mut stream, "405 Method Not Allowed", "{}").await,
    }
}

// ---------------------------------------------------------------- names

/// The item for a video, named by Cinemeta's (name, year) when known, else
/// by its IMDb id (`imdb:tt123` keys; the user can rename the subject).
pub fn video_item(video: &VideoId, title: Option<(&str, Option<u16>)>) -> Option<MediaItem> {
    let named = |name: &str, year: Option<u16>| {
        let desc = match video.episode {
            Some((s, e)) => ItemDesc {
                kind: Some(ItemKind::Episode),
                title: Some(name.to_owned()),
                show: Some(name.to_owned()),
                season: Some(i64::from(s)),
                episode: Some(i64::from(e)),
                ..ItemDesc::default()
            },
            None => ItemDesc {
                kind: Some(ItemKind::Movie),
                title: Some(name.to_owned()),
                year: year.map(i64::from),
                ..ItemDesc::default()
            },
        };
        media_item(&desc)
    };
    if let Some((name, year)) = title {
        if let Some(item) = named(name, year) {
            return Some(item);
        }
    }
    // Unnamed: keyed by the IMDb id, so it never merges with a named item.
    let mut item = named(&video.imdb, None)?;
    let key = match video.episode {
        Some((s, e)) => format!("imdb:{}|s{s:02}e{e:02}", video.imdb),
        None => format!("imdb:{}", video.imdb),
    };
    item.subject.canonical_key = key;
    if let Some(parent) = item.subject.parent.as_mut() {
        parent.canonical_key = format!("imdb:{}", video.imdb);
    }
    item.subject.validate().ok()?;
    Some(item)
}

/// Look a title up on Cinemeta (`/meta/{movie|series}/{id}.json`); only the
/// IMDb id is sent. `Ok(None)`: Cinemeta does not know it.
pub async fn cinemeta(
    base: &BaseUrl,
    imdb: &str,
    series: bool,
) -> Result<Option<(String, Option<u16>)>, NetError> {
    if !imdb_ok(imdb) {
        return Ok(None);
    }
    let path = format!(
        "/meta/{}/{imdb}.json",
        if series { "series" } else { "movie" }
    );
    let r = net::send(
        Request::get(base, path)
            .header("Accept", "application/json")
            .cap(4 << 20)
            .deadline(Duration::from_secs(10)),
    )
    .await;
    let v: Value = match r {
        Ok(r) => r.json()?,
        Err(NetError::Status(404)) => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = v.get("meta").cloned().unwrap_or_default();
    let name = super::items::s(&meta, "name")
        .map(|n| n.trim().chars().take(200).collect::<String>())
        .filter(|n| !n.is_empty());
    let year = super::items::s(&meta, "year")
        .or_else(|| super::items::s(&meta, "releaseInfo"))
        .and_then(|y| y.get(..4).and_then(|y| y.parse::<u16>().ok()))
        .filter(|y| (1870..=2999).contains(y));
    Ok(name.map(|n| (n, year)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use twologit_core::SubjectKind;

    #[test]
    fn player_routes_are_validated_strictly() {
        let e = parse_target(
            "/player/movie/tt0111161/action=start&currentTime=0&duration=8520000.json",
        )
        .unwrap()
        .unwrap();
        assert_eq!(e.video.imdb, "tt0111161");
        assert_eq!(
            (e.action, e.current_ms, e.duration_ms),
            (Action::Start, Some(0), Some(8_520_000))
        );
        let e = parse_target(
            "/player/series/tt0944947%3A1%3A2/action%3Dpause%26currentTime%3D5000.json",
        )
        .unwrap()
        .unwrap();
        assert_eq!(e.video.episode, Some((1, 2)));
        assert_eq!(e.action, Action::Pause);
        assert_eq!(parse_target("/manifest.json").unwrap(), None);
        for bad in [
            "/player/movie/tt0111161/action=play.json",
            "/player/movie/nm0000001/action=start.json",
            "/player/movie/tt12/x.json",
            "/player/movie/tt0111161:1:2/action=start.json",
            "/player/series/tt0944947/action=start.json",
            "/player/series/tt0944947:1:x/action=start.json",
            "/player/movie/tt0111161/action=start&currentTime=-1.json",
            "/player/movie/tt0111161/action=start&currentTime=99999999999999.json",
            "/player/movie/tt0111161/currentTime=5.json",
            "/player/movie/tt0111161/action=start&a=1&b=2&c=3&d=4&e=5&f=6&g=7&h=8.json",
            "/player/movie/tt0111161/action=start%ZZ.json",
            "/player/movie/tt0111161/action=start%C3%A9.json",
            "/player/movie/../../etc/passwd",
            "/catalog/movie/top.json",
            "/stream/movie/tt0111161.json",
            "/",
        ] {
            assert!(parse_target(bad).is_err(), "{bad}");
        }
        assert!(parse_target(&format!("/player/movie/tt1/{}.json", "a".repeat(600))).is_err());
    }

    #[test]
    fn hosts() {
        assert!(host_allowed(Some("127.0.0.1:47710"), 47710));
        assert!(host_allowed(Some("LOCALHOST:47710"), 47710));
        for bad in [
            None,
            Some("127.0.0.1"),
            Some("127.0.0.1:1"),
            Some("evil.example:47710"),
            Some("127.0.0.1.evil.example:47710"),
        ] {
            assert!(!host_allowed(bad, 47710), "{bad:?}");
        }
    }

    #[test]
    fn origins() {
        assert!(origin_allowed(None, false));
        assert!(!origin_allowed(None, true));
        assert!(origin_allowed(Some("https://web.stremio.com"), true));
        assert!(origin_allowed(Some("https://app.strem.io"), true));
        assert!(origin_allowed(Some("http://127.0.0.1:11470"), true));
        assert!(!origin_allowed(Some("https://evil.example"), true));
        assert!(!origin_allowed(
            Some("https://stremio.com.evil.example"),
            true
        ));
        assert!(!origin_allowed(Some("http://web.stremio.com"), true));
        assert!(!origin_allowed(Some("null"), true));
    }

    #[test]
    fn items_by_id_or_name() {
        let movie = parse_video("movie", "tt0111161").unwrap();
        let item = video_item(&movie, None).unwrap();
        assert_eq!(item.id(), (SubjectKind::Movie, "imdb:tt0111161"));
        assert_eq!(item.display_name(), "tt0111161");
        let named = video_item(&movie, Some(("The Shawshank Redemption", Some(1994)))).unwrap();
        assert_eq!(
            named.id(),
            (SubjectKind::Movie, "the shawshank redemption|1994")
        );
        let ep = parse_video("series", "tt0944947:1:2").unwrap();
        let item = video_item(&ep, None).unwrap();
        assert_eq!(item.id(), (SubjectKind::TvEpisode, "imdb:tt0944947|s01e02"));
        assert_eq!(
            item.subject.parent.as_ref().unwrap().canonical_key,
            "imdb:tt0944947"
        );
        let named = video_item(&ep, Some(("Game of Thrones", Some(2011)))).unwrap();
        assert_eq!(
            named.id(),
            (SubjectKind::TvEpisode, "game of thrones|s01e02")
        );
        let m: Value = serde_json::from_str(&manifest()).unwrap();
        assert_eq!(m["resources"], serde_json::json!(["player"]));
        assert_eq!(m["catalogs"], serde_json::json!([]));
    }
}
