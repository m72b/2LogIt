//! The Stremio addon (Feature 7b, ADR 0006): a tiny HTTP listener on
//! `127.0.0.1:<port>` whose manifest declares the `player` resource.
//! Stremio calls `/player/{type}/{videoID}/{extraArgs}.json` with
//! `action=start|pause|stop&currentTime=<ms>&duration=<ms>`; movies are
//! `tt1234567`, episodes `tt1234567:<season>:<episode>`.
//!
//! Next episodes (ADR 0012): the manifest also declares two `series`
//! catalogs whose only extra is required, so they never appear in Stremio's
//! lists. Stremio asks them for its calendar with the IMDb ids of the shows
//! in the user's library: `/catalog/series/calendar-videos/
//! calendarVideosIds=tt1,tt2.json` (and `last-videos` / `lastVideosIds`),
//! also percent-encoded. The answer is always empty: 2LogIt adds nothing to
//! Stremio; it only keeps the ids (while `[stremio] calendar` is on).
//!
//! Any local program (and, through the browser, any web page) can call the
//! listener, so every request is validated strictly: only `GET` / `OPTIONS`,
//! a bounded request head, only IMDb ids and numbers, a bounded number of
//! connections; browser requests from other web origins are refused
//! (see [`origin_allowed`]). A forged event can at worst create a fake
//! watch record or add a show to the calendar. Nothing here panics on input.

use std::collections::{BTreeMap, HashSet};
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
/// Longest request target of the catalog routes (100 percent-encoded ids).
const MAX_CATALOG_TARGET: usize = 2048;
/// At most this many ids in one catalog request (Stremio sends at most 100).
pub const MAX_CALENDAR_IDS: usize = 100;

/// The calendar catalogs: (catalog id, its required extra).
const CATALOGS: [(&str, &str); 2] = [
    ("calendar-videos", "calendarVideosIds"),
    ("last-videos", "lastVideosIds"),
];

/// The manifest: player events, and two catalogs that only receive the ids
/// of Stremio's calendar (no streams, meta, subtitles; the catalogs answer
/// nothing).
pub fn manifest() -> String {
    let catalogs: Vec<Value> = CATALOGS
        .iter()
        .map(|(id, extra)| {
            serde_json::json!({
                "type": "series",
                "id": id,
                "name": "2LogIt",
                "extra": [{"name": extra, "isRequired": true, "optionsLimit": MAX_CALENDAR_IDS}],
                "extraRequired": [extra],
                "extraSupported": [extra],
            })
        })
        .collect();
    serde_json::json!({
        "id": "app.twologit.watchlog",
        "version": "1.1.0",
        "name": "2LogIt",
        "description": "Records what you watch in Stremio in 2LogIt on this PC. Receives play / \
                        pause / stop events and, for Next episodes in 2LogIt, the IMDb ids of \
                        the shows in your library that Stremio's calendar asks about. Its two \
                        catalogs are hidden and always empty; it adds nothing to Stremio.",
        "resources": [
            "player",
            {"name": "catalog", "types": ["series"], "idPrefixes": ["tt"]}
        ],
        "types": ["movie", "series"],
        "idPrefixes": ["tt"],
        "catalogs": catalogs,
        "behaviorHints": {"configurable": false, "configurationRequired": false}
    })
    .to_string()
}

/// The answer to every catalog request: nothing.
pub const EMPTY_CATALOG: &str = r#"{"metasDetailed":[]}"#;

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

/// The shows of a calendar request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarIds {
    /// `calendar-videos`: the shows become exactly these; `last-videos`:
    /// these are added (it leaves out shows whose notifications are off).
    pub replace: bool,
    /// 1..=100 distinct IMDb ids, in Stremio's order.
    pub ids: Vec<String>,
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Manifest,
    Player(PlayerEvent),
    Calendar(CalendarIds),
}

/// Parse a request target.
pub fn parse_target(target: &str) -> Result<Route, &'static str> {
    if target.len() > MAX_CATALOG_TARGET {
        return Err("too long");
    }
    let path = target.split('?').next().unwrap_or("");
    if let Some(rest) = path.strip_prefix("/catalog/") {
        return parse_catalog(rest).map(Route::Calendar);
    }
    // The longer limit is only for the catalog routes.
    if target.len() > MAX_TARGET {
        return Err("too long");
    }
    if path == "/manifest.json" {
        return Ok(Route::Manifest);
    }
    parse_player(path).map(Route::Player)
}

/// `series/{calendar-videos|last-videos}/{extra}.json` (after `/catalog/`).
/// The extra must name the catalog's own key once; its value is a comma
/// list of at most 100 ids. Entries that are not IMDb ids (shows of other
/// add-ons) are left out, whatever they look like; a list without one IMDb
/// id is refused.
fn parse_catalog(rest: &str) -> Result<CalendarIds, &'static str> {
    let rest = rest.strip_suffix(".json").ok_or("unknown route")?;
    let segs: Vec<&str> = rest.splitn(4, '/').collect();
    let [kind, catalog, extra] = segs.as_slice() else {
        return Err("unknown route");
    };
    if *kind != "series" {
        return Err("unknown route");
    }
    let (replace, key) = match *catalog {
        "calendar-videos" => (true, CATALOGS[0].1),
        "last-videos" => (false, CATALOGS[1].1),
        _ => return Err("unknown route"),
    };
    let extra = decode(extra).ok_or("bad arguments")?;
    let pairs: Vec<&str> = extra.split('&').collect();
    if pairs.len() > 4 {
        return Err("bad arguments");
    }
    let mut list = None;
    for pair in pairs {
        let (k, v) = pair.split_once('=').ok_or("bad arguments")?;
        // The key twice is refused (which one would count?).
        if k == key && list.replace(v).is_some() {
            return Err("bad arguments");
        }
    }
    let list = list.ok_or("no ids")?;
    let mut ids: Vec<String> = Vec::new();
    for (i, entry) in list.split(',').enumerate() {
        if i >= MAX_CALENDAR_IDS {
            return Err("bad ids");
        }
        if imdb_ok(entry) && !ids.iter().any(|id| id == entry) {
            ids.push(entry.to_owned());
        }
    }
    if ids.is_empty() {
        return Err("no ids");
    }
    Ok(CalendarIds { replace, ids })
}

/// `/player/{type}/{videoID}/{extraArgs}.json`.
fn parse_player(path: &str) -> Result<PlayerEvent, &'static str> {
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
    Ok(PlayerEvent {
        video,
        action: action.ok_or("no action")?,
        current_ms: current,
        duration_ms: duration,
    })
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
/// Calendar ids; `None` while the calendar is off (the ids are dropped).
pub type CalendarTx = Option<mpsc::Sender<CalendarIds>>;

/// Counters for the status.
pub trait Counters: Send + Sync {
    fn accepted(&self);
    fn rejected(&self);
    /// Stremio read the manifest.
    fn manifest_read(&self);
}

/// Bind `127.0.0.1:port` (never another address).
pub async fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await
}

/// Serve until the task is aborted.
pub async fn serve(
    listener: TcpListener,
    port: u16,
    events: EventTx,
    calendar: CalendarTx,
    counters: Arc<dyn Counters>,
) {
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
        let (events, calendar, counters) = (events.clone(), calendar.clone(), counters.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let _ = tokio::time::timeout(
                READ_TIMEOUT * 2,
                handle(stream, port, events, calendar, counters.as_ref()),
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

async fn handle(
    mut stream: TcpStream,
    port: u16,
    events: EventTx,
    calendar: CalendarTx,
    counters: &dyn Counters,
) {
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
            Ok(Route::Manifest) => {
                counters.manifest_read();
                respond(&mut stream, "200 OK", &manifest()).await;
            }
            Ok(route @ (Route::Player(_) | Route::Calendar(_))) if !origin_ok => {
                // The counter is about player events.
                if matches!(route, Route::Player(_)) {
                    counters.rejected();
                }
                respond(&mut stream, "403 Forbidden", "{}").await;
            }
            Ok(Route::Calendar(ids)) => {
                // Off: dropped at once. A full queue drops it too (Stremio
                // asks again).
                if let Some(tx) = &calendar {
                    let _ = tx.try_send(ids);
                }
                respond(&mut stream, "200 OK", EMPTY_CATALOG).await;
            }
            Ok(Route::Player(event)) => {
                if events.try_send(event).is_ok() {
                    counters.accepted();
                } else {
                    counters.rejected();
                }
                respond(&mut stream, "200 OK", "{}").await;
            }
            Err(_) => {
                if !target.starts_with("/catalog/") {
                    counters.rejected();
                }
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

// ---------------------------------------------------------------- calendar (ADR 0012)

/// Episode dates kept: from this long ago ...
const CALENDAR_PAST_MS: i64 = 7 * 86_400_000;
/// ... to this far ahead.
const CALENDAR_AHEAD_MS: i64 = 400 * 86_400_000;
/// At most this many shows and videos per show are read from an answer.
const MAX_CALENDAR_METAS: usize = MAX_CALENDAR_IDS;
const MAX_CALENDAR_VIDEOS: usize = 3000;
/// Longest show name and episode title kept (characters).
const MAX_CALENDAR_TEXT: usize = 200;

/// Cinemeta's answer for one show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalendarShow {
    pub imdb: String,
    pub name: Option<String>,
    pub episodes: Vec<twologit_storage::calendar::EpisodeRow>,
}

/// Untrusted text: control characters dropped, whitespace collapsed, at
/// most 200 characters; `None` if nothing is left.
fn clean_text(s: &str) -> Option<String> {
    let words: Vec<&str> = s
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect();
    let text: String = words.join(" ").chars().take(MAX_CALENDAR_TEXT).collect();
    let text = text.trim_end().to_owned();
    (!text.is_empty()).then_some(text)
}

/// Read Cinemeta's calendar answer (`{"metasDetailed":[{id, name,
/// videos:[{season, episode|number, name|title, released}]}]}`). Only the
/// shows asked for are taken; specials (season 0) and episodes without a
/// valid date, or dated before 7 days ago or more than 400 days ahead, are
/// left out; every number and text is bounded. Never fails: whatever does
/// not fit is skipped.
pub fn parse_calendar(v: &Value, asked: &[String], now: i64) -> Vec<CalendarShow> {
    let asked: HashSet<&str> = asked.iter().map(String::as_str).collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for meta in super::items::arr(v, "metasDetailed", MAX_CALENDAR_METAS) {
        let Some(imdb) = super::items::s(meta, "id") else {
            continue;
        };
        if !imdb_ok(&imdb) || !asked.contains(imdb.as_str()) || !seen.insert(imdb.clone()) {
            continue;
        }
        let name = super::items::s(meta, "name").and_then(|n| clean_text(&n));
        let mut episodes: BTreeMap<(u32, u32), twologit_storage::calendar::EpisodeRow> =
            BTreeMap::new();
        for video in super::items::arr(meta, "videos", MAX_CALENDAR_VIDEOS) {
            let number = |key: &str, max: i64| {
                super::items::n(video, key)
                    .filter(|n| (0..=max).contains(n))
                    .map(|n| n as u32)
            };
            let (Some(season), Some(episode)) = (
                number("season", 1000),
                number("episode", 100_000).or_else(|| number("number", 100_000)),
            ) else {
                continue;
            };
            if season == 0 {
                continue;
            }
            let Some(released) = super::items::s(video, "released")
                .and_then(|r| crate::imports::parse::parse_utc(&r))
                .filter(|t| (now - CALENDAR_PAST_MS..=now + CALENDAR_AHEAD_MS).contains(t))
            else {
                continue;
            };
            let title = super::items::s(video, "name")
                .or_else(|| super::items::s(video, "title"))
                .and_then(|t| clean_text(&t));
            episodes.insert(
                (season, episode),
                twologit_storage::calendar::EpisodeRow {
                    season,
                    episode,
                    title,
                    released_utc_ms: released,
                },
            );
        }
        out.push(CalendarShow {
            imdb,
            name,
            episodes: episodes.into_values().collect(),
        });
    }
    out
}

/// Ask Cinemeta's own calendar catalog (what Stremio itself uses) for the
/// episodes of up to 100 shows. Only the ids are sent.
pub async fn cinemeta_calendar(
    base: &BaseUrl,
    ids: &[String],
    now: i64,
) -> Result<Vec<CalendarShow>, NetError> {
    let ids: Vec<String> = ids
        .iter()
        .filter(|id| imdb_ok(id))
        .take(MAX_CALENDAR_IDS)
        .cloned()
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let path = format!(
        "/catalog/series/calendar-videos/calendarVideosIds={}.json",
        ids.join(",")
    );
    let r = net::send(
        Request::get(base, path)
            .header("Accept", "application/json")
            .cap(8 << 20)
            .deadline(Duration::from_secs(20)),
    )
    .await;
    let v: Value = match r {
        Ok(r) => r.json()?,
        // Cinemeta knows none of them.
        Err(NetError::Status(404)) => Value::Null,
        Err(e) => return Err(e),
    };
    Ok(parse_calendar(&v, &ids, now))
}

/// The canonical key the trackers give a show of this name (as for a
/// Stremio episode named through Cinemeta).
pub fn show_name_key(name: &str) -> Option<String> {
    let video = VideoId {
        imdb: "tt0".into(),
        episode: Some((1, 1)),
    };
    let item = video_item(&video, Some((name, None)))?;
    let parent = item.subject.parent?;
    // Without a usable name the item falls back to the IMDb id.
    (!parent.canonical_key.starts_with("imdb:")).then_some(parent.canonical_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use twologit_core::SubjectKind;

    fn player(target: &str) -> PlayerEvent {
        match parse_target(target) {
            Ok(Route::Player(e)) => e,
            other => panic!("{target}: {other:?}"),
        }
    }

    fn calendar(target: &str) -> CalendarIds {
        match parse_target(target) {
            Ok(Route::Calendar(c)) => c,
            other => panic!("{target}: {other:?}"),
        }
    }

    #[test]
    fn player_routes_are_validated_strictly() {
        let e = player("/player/movie/tt0111161/action=start&currentTime=0&duration=8520000.json");
        assert_eq!(e.video.imdb, "tt0111161");
        assert_eq!(
            (e.action, e.current_ms, e.duration_ms),
            (Action::Start, Some(0), Some(8_520_000))
        );
        let e = player("/player/series/tt0944947%3A1%3A2/action%3Dpause%26currentTime%3D5000.json");
        assert_eq!(e.video.episode, Some((1, 2)));
        assert_eq!(e.action, Action::Pause);
        assert_eq!(parse_target("/manifest.json").unwrap(), Route::Manifest);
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
        // The longer limit of the catalog routes does not apply to players.
        assert!(
            parse_target(&format!(
                "/player/movie/tt0111161/action=start&x={}.json",
                "1".repeat(600)
            ))
            .is_err()
        );
    }

    #[test]
    fn calendar_routes_are_validated_strictly() {
        let c =
            calendar("/catalog/series/calendar-videos/calendarVideosIds=tt0944947,tt0903747.json");
        assert!(c.replace);
        assert_eq!(c.ids, ["tt0944947", "tt0903747"]);
        // Percent-encoded, as stremio-core sends the extra.
        let c = calendar(
            "/catalog/series/last-videos/lastVideosIds%3Dtt0944947%2Ctt0903747%2Ctt0944947.json",
        );
        assert!(!c.replace);
        assert_eq!(c.ids, ["tt0944947", "tt0903747"], "duplicates once");
        let c = calendar(
            "/catalog/series/calendar-videos/calendarVideosIds=tt1%2Ckitsu%3A1%2Ctt2.json",
        );
        assert_eq!(c.ids, ["tt1", "tt2"], "ids of other add-ons are left out");
        let c = calendar(
            "/catalog/series/calendar-videos/calendarVideosIds=tt1,,<script>,tt2,x~y!.json",
        );
        assert_eq!(c.ids, ["tt1", "tt2"], "whatever they look like");
        let hundred: Vec<String> = (0..100)
            .map(|i| format!("tt{:07}", 1_000_000 + i))
            .collect();
        let c = calendar(&format!(
            "/catalog/series/calendar-videos/calendarVideosIds={}.json",
            hundred.join("%2C")
        ));
        assert_eq!(c.ids.len(), 100);
        let mut too_many = hundred.clone();
        too_many.push("tt1".into());
        for bad in [
            format!(
                "/catalog/series/calendar-videos/calendarVideosIds={}.json",
                too_many.join(",")
            ),
            format!(
                "/catalog/series/calendar-videos/calendarVideosIds=tt{}.json",
                "1".repeat(2100)
            ),
            "/catalog/series/calendar-videos/calendarVideosIds=.json".into(),
            "/catalog/series/calendar-videos/calendarVideosIds=kitsu:1.json".into(),
            "/catalog/series/calendar-videos/calendarVideosIds=tt1%00.json".into(),
            "/catalog/series/calendar-videos/calendarVideosIds=tt1%ZZ.json".into(),
            "/catalog/series/calendar-videos/calendarVideosIds=tt1%C3%A9.json".into(),
            "/catalog/series/calendar-videos/lastVideosIds=tt1.json".into(),
            "/catalog/series/calendar-videos/calendarVideosIds=tt1&calendarVideosIds=tt2.json"
                .into(),
            "/catalog/series/calendar-videos/calendarVideosIds=tt1&a=1&b=2&c=3&d=4.json".into(),
            "/catalog/series/calendar-videos/calendarVideosIds=tt1".into(),
            "/catalog/series/calendar-videos/x/calendarVideosIds=tt1.json".into(),
            "/catalog/series/calendar-videos.json".into(),
            "/catalog/movie/calendar-videos/calendarVideosIds=tt1.json".into(),
            "/catalog/series/top/calendarVideosIds=tt1.json".into(),
            format!(
                "/catalog/series/{}/calendarVideosIds=tt1.json",
                "a".repeat(40)
            ),
        ] {
            assert!(parse_target(&bad).is_err(), "{bad}");
        }
    }

    /// Goes online: Cinemeta's real calendar answer for long-running shows.
    #[test]
    #[ignore]
    fn the_real_cinemeta_calendar_is_understood() {
        let base = BaseUrl::parse("https://v3-cinemeta.strem.io").unwrap();
        let ids = ["tt0096697", "tt0072562", "tt0413573", "tt0203259"].map(String::from);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let shows = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(cinemeta_calendar(&base, &ids, now))
            .unwrap();
        for s in &shows {
            println!("{} {:?}: {} episodes", s.imdb, s.name, s.episodes.len());
        }
        assert_eq!(shows.len(), ids.len());
        assert!(shows.iter().all(|s| s.name.is_some()));
        assert!(shows.iter().any(|s| !s.episodes.is_empty()));
    }

    #[test]
    fn cinemeta_calendar_answers_are_bounded() {
        let now = crate::imports::parse::parse_utc("2026-12-31T12:00:00Z").unwrap();
        let v: Value = serde_json::json!({"metasDetailed": [
            {"id": "tt0944947", "name": "  Game\tof\u{0}Thrones ", "videos": [
                {"season": 1, "episode": 1, "name": "Pilot", "released": "2027-01-05T01:00:00.000Z"},
                {"season": 1, "number": 2, "title": "Two", "released": "2027-01-12T01:00:00.000Z"},
                {"season": 0, "episode": 1, "released": "2027-01-05T01:00:00.000Z"},
                {"season": 1, "episode": 3, "released": "2020-01-01T00:00:00Z"},
                {"season": 1, "episode": 4, "released": "2030-01-01T00:00:00Z"},
                {"season": 1, "episode": 5, "released": "soon"},
                {"season": -1, "episode": 6, "released": "2027-01-05T01:00:00Z"},
                {"season": 1, "episode": 7, "name": "x".repeat(500), "released": "2027-01-01T00:00:00Z"},
                {"season": "1", "episode": "8", "released": "2027-01-02T00:00:00Z"},
            ]},
            {"id": "tt9999999", "name": "Not asked", "videos": []},
            {"id": "../etc", "videos": []},
            {"id": "tt0944947", "name": "Twice", "videos": []},
            "garbage",
        ]});
        let shows = parse_calendar(&v, &["tt0944947".into()], now);
        assert_eq!(shows.len(), 1);
        let s = &shows[0];
        assert_eq!(s.name.as_deref(), Some("Game of Thrones"));
        let eps: Vec<(u32, u32)> = s.episodes.iter().map(|e| (e.season, e.episode)).collect();
        assert_eq!(eps, [(1, 1), (1, 2), (1, 7), (1, 8)]);
        assert_eq!(s.episodes[1].title.as_deref(), Some("Two"));
        assert_eq!(s.episodes[2].title.as_ref().unwrap().chars().count(), 200);
        assert!(parse_calendar(&Value::Null, &["tt1".into()], now).is_empty());
        assert!(parse_calendar(&serde_json::json!({"metasDetailed": 5}), &[], now).is_empty());
        assert_eq!(
            show_name_key("Game of Thrones").as_deref(),
            Some("game of thrones")
        );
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
        assert_eq!(m["version"], "1.1.0");
        assert_eq!(m["resources"][0], "player");
        assert_eq!(
            m["resources"][1],
            serde_json::json!({"name":"catalog","types":["series"],"idPrefixes":["tt"]})
        );
        for (i, (id, extra)) in CATALOGS.iter().enumerate() {
            let c = &m["catalogs"][i];
            assert_eq!(
                (c["type"].as_str(), c["id"].as_str()),
                (Some("series"), Some(*id))
            );
            assert_eq!(c["extra"][0]["isRequired"], true);
            assert_eq!(c["extra"][0]["optionsLimit"], 100);
            assert_eq!(c["extraRequired"], serde_json::json!([extra]));
        }
    }
}
