//! Last.fm (Feature 8b, ADR 0008): `user.getRecentTracks` (scrobbles, no
//! authentication: API key + user name) and `track.getInfo` (track length).
//!
//! * Only `https://ws.audioscrobbler.com/2.0/` is contacted (tests: a local
//!   fake, set in code only). One request at a time, at least
//!   [`super::MusicConfig::lastfm_min_interval`] apart (1 s).
//! * Last.fm reports errors as `{"error": n, "message": ".."}` with any
//!   HTTP status: 29 rate limit, 11 / 16 temporary, 26 suspended key, 10
//!   invalid key, 6 not found, 17 profile hides its listening.
//! * HTTP caching: the incremental request honours `Cache-Control: max-age`
//!   / `Expires` (no request while fresh) and revalidates with `ETag` /
//!   `Last-Modified` (304 = nothing new).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use sha2::{Digest, Sha256};
use twologit_core::secret::SecretString;

use crate::servers::net::{self, BaseUrl, NetError, Request};

/// Scrobbles per page (Last.fm's maximum).
pub const PAGE_LIMIT: u32 = 200;

/// Why a Last.fm request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LfmError {
    /// The API key is invalid (10) or suspended (26): the user must act.
    Key(String),
    /// Rate limit (29).
    RateLimited,
    /// Temporary (11, 16, 5xx, network): try again later.
    Temporary(String),
    /// The user does not exist (6) or hides their listening (17).
    User(String),
    /// `track.getInfo`: no such track (6).
    NotFound,
    Protocol(String),
}

impl std::fmt::Display for LfmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LfmError::Key(m) | LfmError::Temporary(m) | LfmError::User(m) => f.write_str(m),
            LfmError::RateLimited => f.write_str("Last.fm asked to slow down (rate limit)"),
            LfmError::NotFound => f.write_str("not found on Last.fm"),
            LfmError::Protocol(m) => write!(f, "unexpected answer from Last.fm: {m}"),
        }
    }
}

/// Spacing between Last.fm requests (all accounts share it).
pub struct Throttle {
    min: Duration,
    last: tokio::sync::Mutex<Option<Instant>>,
}

impl Throttle {
    pub fn new(min: Duration) -> Self {
        Self {
            min,
            last: tokio::sync::Mutex::new(None),
        }
    }

    /// Wait for the next request slot.
    pub async fn wait(&self) {
        let mut last = self.last.lock().await;
        if let Some(t) = *last {
            let next = t + self.min;
            let now = Instant::now();
            if next > now {
                tokio::time::sleep(next - now).await;
            }
        }
        *last = Some(Instant::now());
    }
}

#[derive(Debug, Clone)]
struct CacheEntry {
    fresh_until: Option<Instant>,
    etag: Option<String>,
    last_modified: Option<String>,
}

/// Validators and freshness of earlier answers, by request (hashed: the
/// request contains the API key). At most 64 entries.
#[derive(Default)]
pub struct HttpCache {
    entries: Mutex<HashMap<[u8; 16], CacheEntry>>,
}

fn cache_key(path: &str) -> [u8; 16] {
    let d = Sha256::digest(path.as_bytes());
    let mut k = [0u8; 16];
    k.copy_from_slice(&d[..16]);
    k
}

/// `max-age` from `Cache-Control`, unless `no-store` / `no-cache`.
pub fn max_age(cache_control: &str) -> Option<u64> {
    let mut age = None;
    for part in cache_control.split(',') {
        let p = part.trim().to_ascii_lowercase();
        if p == "no-store" || p == "no-cache" {
            return None;
        }
        if let Some(v) = p.strip_prefix("max-age=") {
            age = v.trim_matches('"').parse::<u64>().ok();
        }
    }
    age.map(|a| a.min(3600))
}

impl HttpCache {
    fn lookup(&self, path: &str) -> Option<CacheEntry> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&cache_key(path))
            .cloned()
    }

    /// Apply the validators a pass collected; only called after the whole
    /// pass was stored (review finding 3: a 304 / fresh answer must never
    /// hide content an earlier, failed pass did not store).
    pub fn commit(&self, pending: &PendingCache) {
        let updates = std::mem::take(
            &mut *pending
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (key, entry) in updates {
            if entries.len() >= 64 {
                entries.clear();
            }
            match entry {
                Some(e) => entries.insert(key, e),
                None => entries.remove(&key),
            };
        }
    }

    #[cfg(test)]
    pub fn entry_count(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// Validators of one pass, applied with [`HttpCache::commit`] when the pass
/// succeeded and dropped otherwise.
#[derive(Default)]
pub struct PendingCache(Mutex<Vec<([u8; 16], Option<CacheEntry>)>>);

impl PendingCache {
    #[cfg(test)]
    pub fn record_for_test(&self, path: &str, etag: Option<&str>) {
        let entry = etag.map(|e| CacheEntry {
            fresh_until: None,
            etag: Some(e.to_owned()),
            last_modified: None,
        });
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((cache_key(path), entry));
    }

    fn record(&self, path: &str, r: &net::Response, prior: Option<&CacheEntry>) {
        let age = r
            .header("cache-control")
            .and_then(max_age)
            .map(|a| a.saturating_sub(r.header("age").and_then(|a| a.parse().ok()).unwrap_or(0)));
        // A 304 may leave out the validators: keep the earlier ones.
        let entry = CacheEntry {
            fresh_until: age
                .filter(|a| *a > 0)
                .map(|a| Instant::now() + Duration::from_secs(a)),
            etag: r
                .header("etag")
                .map(str::to_owned)
                .or_else(|| prior.and_then(|p| p.etag.clone())),
            last_modified: r
                .header("last-modified")
                .map(str::to_owned)
                .or_else(|| prior.and_then(|p| p.last_modified.clone())),
        };
        let keep =
            entry.fresh_until.is_some() || entry.etag.is_some() || entry.last_modified.is_some();
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((cache_key(path), keep.then_some(entry)));
    }
}

/// What a client needs.
pub struct Client<'a> {
    pub base: &'a BaseUrl,
    pub key: &'a SecretString,
    pub throttle: &'a Throttle,
    pub cache: &'a HttpCache,
    /// Validators of this pass (committed by the caller on success).
    pub pending: &'a PendingCache,
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<i64>,
    #[serde(default)]
    message: Option<String>,
}

fn classify_error(code: i64, message: Option<String>) -> LfmError {
    let _ = message;
    match code {
        29 => LfmError::RateLimited,
        11 | 16 | 8 => LfmError::Temporary("Last.fm is temporarily unavailable".into()),
        26 => LfmError::Key("Last.fm suspended this API key; create a new one".into()),
        10 | 4 => LfmError::Key("Last.fm does not accept this API key; check it".into()),
        6 => LfmError::NotFound,
        17 => LfmError::User(
            "this Last.fm profile hides its recent listening (Last.fm privacy settings)".into(),
        ),
        n => LfmError::Protocol(format!("Last.fm error {n}")),
    }
}

/// One request. `Ok(None)`: not modified (304) or still fresh in the cache.
async fn call(
    c: &Client<'_>,
    query: &str,
    cached: bool,
    cap: usize,
) -> Result<Option<net::Response>, LfmError> {
    let mut path = format!("/2.0/?{query}&api_key={}&format=json", c.key.expose());
    let entry = if cached { c.cache.lookup(&path) } else { None };
    if entry
        .as_ref()
        .and_then(|e| e.fresh_until)
        .is_some_and(|t| t > Instant::now())
    {
        twologit_core::secret::zero_string(&mut path);
        return Ok(None);
    }
    c.throttle.wait().await;
    let mut req = Request::get(c.base, path.clone())
        .header("Accept", "application/json")
        .cap(cap)
        .deadline(Duration::from_secs(20));
    if let Some(e) = &entry {
        if let Some(etag) = &e.etag {
            req = req.header("If-None-Match", etag.clone());
        }
        if let Some(lm) = &e.last_modified {
            req = req.header("If-Modified-Since", lm.clone());
        }
    }
    let result = net::send_any(req).await;
    let response = match result {
        Ok(r) => r,
        Err(e) => {
            twologit_core::secret::zero_string(&mut path);
            return Err(match e {
                NetError::Policy(m) => LfmError::Protocol(m),
                NetError::TooLarge => LfmError::Protocol("answer too large".into()),
                e => LfmError::Temporary(e.to_string()),
            });
        }
    };
    if response.status == 304 {
        if cached {
            c.pending.record(&path, &response, entry.as_ref());
        }
        twologit_core::secret::zero_string(&mut path);
        return Ok(None);
    }
    // Last.fm's error object comes with any status.
    if let Ok(ErrorBody {
        error: Some(code),
        message,
    }) = serde_json::from_slice::<ErrorBody>(&response.body)
    {
        twologit_core::secret::zero_string(&mut path);
        return Err(classify_error(code, message));
    }
    match response.status {
        200..=299 => {}
        500..=599 => {
            twologit_core::secret::zero_string(&mut path);
            return Err(LfmError::Temporary(format!(
                "Last.fm answered with HTTP status {}",
                response.status
            )));
        }
        // A plain 403 without Last.fm's error object (a proxy, a CDN
        // hiccup) says nothing about the key: only errors 10 / 26 do
        // (review nit 9).
        403 => {
            twologit_core::secret::zero_string(&mut path);
            return Err(LfmError::Temporary(
                "Last.fm refused the request (HTTP status 403)".into(),
            ));
        }
        s => {
            twologit_core::secret::zero_string(&mut path);
            return Err(LfmError::Protocol(format!("HTTP status {s}")));
        }
    }
    if cached {
        c.pending.record(&path, &response, None);
    }
    twologit_core::secret::zero_string(&mut path);
    Ok(Some(response))
}

/// A number Last.fm sends as a string or a number.
#[derive(Debug, Default, Clone, Copy)]
struct Num(Option<i64>);

impl<'de> Deserialize<'de> for Num {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let v = serde_json::Value::deserialize(d)?;
        Ok(Num(match v {
            serde_json::Value::Number(n) => n.as_i64(),
            serde_json::Value::String(s) => s.trim().parse().ok(),
            _ => None,
        }))
    }
}

/// `"track"` is an array, or a single object when there is one.
#[derive(Deserialize)]
#[serde(untagged)]
enum OneOrMany<T> {
    Many(Vec<T>),
    One(T),
}

impl<T> Default for OneOrMany<T> {
    fn default() -> Self {
        OneOrMany::Many(Vec::new())
    }
}

impl<T> OneOrMany<T> {
    fn into_vec(self) -> Vec<T> {
        match self {
            OneOrMany::Many(v) => v,
            OneOrMany::One(t) => vec![t],
        }
    }
}

#[derive(Deserialize)]
struct RecentAnswer {
    #[serde(default)]
    recenttracks: Option<Recent>,
}

#[derive(Deserialize)]
struct Recent {
    #[serde(default)]
    track: OneOrMany<RawTrack>,
    #[serde(rename = "@attr", default)]
    attr: Option<PageAttr>,
}

#[derive(Deserialize, Default)]
struct PageAttr {
    #[serde(default)]
    page: Num,
    #[serde(rename = "totalPages", default)]
    total_pages: Num,
    #[serde(default)]
    total: Num,
}

#[derive(Deserialize)]
struct Text {
    #[serde(rename = "#text", default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct NowAttr {
    #[serde(default)]
    nowplaying: Option<String>,
}

#[derive(Deserialize)]
struct Date {
    #[serde(default)]
    uts: Num,
}

#[derive(Deserialize)]
struct RawTrack {
    #[serde(default)]
    artist: Option<Text>,
    #[serde(default)]
    album: Option<Text>,
    #[serde(default)]
    name: Option<String>,
    #[serde(rename = "@attr", default)]
    attr: Option<NowAttr>,
    #[serde(default)]
    date: Option<Date>,
}

/// One dated scrobble (the play's start).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scrobble {
    pub uts: i64,
    pub artist: String,
    pub title: String,
    pub album: Option<String>,
}

/// One page of scrobbles (newest first).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    pub scrobbles: Vec<Scrobble>,
    /// The track playing now: (artist, title, album).
    pub now_playing: Option<(String, String, Option<String>)>,
    pub page: u32,
    pub total_pages: u32,
    pub total: u64,
    /// Entries without a usable date / name.
    pub invalid: u64,
}

fn text(t: Option<Text>) -> Option<String> {
    t.and_then(|t| t.text)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Parse a `user.getRecentTracks` answer.
pub fn parse_page(body: &[u8]) -> Result<Page, LfmError> {
    let answer: RecentAnswer = serde_json::from_slice(body)
        .map_err(|_| LfmError::Protocol("not the expected recent-tracks answer".into()))?;
    let recent = answer
        .recenttracks
        .ok_or_else(|| LfmError::Protocol("no recenttracks".into()))?;
    let pagination_error =
        || LfmError::Protocol("missing or invalid recent-tracks pagination".into());
    let attr = recent.attr.ok_or_else(pagination_error)?;
    let page_number = attr
        .page
        .0
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n != 0)
        .ok_or_else(pagination_error)?;
    let total_pages = attr
        .total_pages
        .0
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(pagination_error)?;
    let mut page = Page {
        page: page_number,
        total_pages,
        total: attr.total.0.unwrap_or(0).max(0) as u64,
        ..Page::default()
    };
    for t in recent.track.into_vec() {
        let now = t
            .attr
            .as_ref()
            .and_then(|a| a.nowplaying.as_deref())
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let title = t
            .name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let artist = text(t.artist);
        let album = text(t.album);
        let (Some(title), Some(artist)) = (title, artist) else {
            page.invalid += 1;
            continue;
        };
        if now {
            page.now_playing = Some((artist, title, album));
            continue;
        }
        match t.date.and_then(|d| d.uts.0) {
            // 2002-01-01 .. 2100: anything else is not a real scrobble time.
            Some(uts) if (1_009_843_200..4_102_444_800).contains(&uts) => {
                page.scrobbles.push(Scrobble {
                    uts,
                    artist,
                    title,
                    album,
                });
            }
            _ => page.invalid += 1,
        }
    }
    Ok(page)
}

/// `user.getRecentTracks`, newest first. `cached`: honour / record HTTP
/// caching (the incremental request); `Ok(None)` = nothing new.
pub async fn recent_tracks(
    c: &Client<'_>,
    user: &str,
    page: u32,
    from_s: Option<i64>,
    to_s: Option<i64>,
    limit: u32,
    cached: bool,
) -> Result<Option<Page>, LfmError> {
    let mut q = format!(
        "method=user.getrecenttracks&user={}&limit={}&page={}&extended=0",
        net::encode_query(user),
        limit.clamp(1, PAGE_LIMIT),
        page.max(1)
    );
    if let Some(f) = from_s {
        q.push_str(&format!("&from={f}"));
    }
    if let Some(t) = to_s {
        q.push_str(&format!("&to={t}"));
    }
    let r = match call(c, &q, cached, 8 * 1024 * 1024).await {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(None),
        Err(LfmError::NotFound) => {
            return Err(LfmError::User(
                "Last.fm does not know this user name".into(),
            ));
        }
        Err(e) => return Err(e),
    };
    let answer = parse_page(&r.body)?;
    if answer.page != page.max(1) {
        return Err(LfmError::Protocol(
            "Last.fm returned a different page than requested".into(),
        ));
    }
    Ok(Some(answer))
}

#[derive(Deserialize)]
struct InfoAnswer {
    #[serde(default)]
    track: Option<InfoTrack>,
}

#[derive(Deserialize)]
struct InfoTrack {
    #[serde(default)]
    duration: Num,
}

/// The length Last.fm has for a track (`None`: unknown / not found).
pub async fn track_length(
    c: &Client<'_>,
    artist: &str,
    title: &str,
) -> Result<Option<i64>, LfmError> {
    let q = format!(
        "method=track.getinfo&artist={}&track={}&autocorrect=0",
        net::encode_query(artist),
        net::encode_query(title)
    );
    let r = match call(c, &q, false, 1024 * 1024).await {
        Ok(Some(r)) => r,
        Ok(None) => return Ok(None),
        Err(LfmError::NotFound) => return Ok(None),
        Err(e) => return Err(e),
    };
    let info: InfoAnswer = serde_json::from_slice(&r.body)
        .map_err(|_| LfmError::Protocol("not the expected track answer".into()))?;
    Ok(info
        .track
        .and_then(|t| t.duration.0)
        .filter(|d| (1_000..=86_400_000).contains(d)))
}

/// External id of a scrobble: time + a hash of the item's key.
pub fn external_id(uts: i64, key: &str) -> String {
    let digest = Sha256::digest(key.as_bytes());
    let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    format!("lfm:{uts}:{hex}")
}
