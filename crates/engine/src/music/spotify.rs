//! Spotify (Feature 8b, ADR 0008): the PKCE sign-in with a one-shot
//! loopback listener, token exchange / refresh, and the recently-played list.
//!
//! * Each user registers their own Spotify app and gives 2LogIt its Client
//!   ID (public). Authorization Code with PKCE (S256): no client secret.
//! * The user registers [`REGISTER_URI`] with an explicit port because
//!   Spotify's dashboard can reject a portless URL. The listener binds
//!   `127.0.0.1` only, serves
//!   until one valid answer (matching `state`) or the timeout, then closes.
//! * Only `https://accounts.spotify.com` and `https://api.spotify.com` are
//!   contacted (tests: local fakes, set in code only).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::mpsc;
use twologit_core::secret::{SecretString, zero_bytes, zero_string};
use twologit_core::{Confidence, MetaKey, TzOffsetMin, UtcMillis};
use twologit_storage::music_services::ServicePlay;

use crate::imports::parse::parse_utc;
use crate::media::classify;
use crate::servers::net::{self, BaseUrl, NetError, Request};
use crate::servers::secret::random_bytes;

/// Path of the loopback redirect.
pub const CALLBACK_PATH: &str = "/2logit/spotify/callback";
pub const CALLBACK_PORT: u16 = 47821;
/// Exact redirect URI registered in the Spotify Developer Dashboard.
pub const REGISTER_URI: &str = "http://127.0.0.1:47821/2logit/spotify/callback";
/// The only scope asked for.
pub const SCOPE: &str = "user-read-recently-played";
/// Most items `recently-played` returns.
pub const PAGE_LIMIT: u32 = 50;
/// Plays shorter than this are not stored (7a's rule).
const MIN_PLAY_MS: i64 = 30_000;
const MAX_PLAY_MS: i64 = 6 * 3_600_000;
/// Browsers open spare connections; at most this many are served at once.
const MAX_CONNECTIONS: usize = 32;
/// Largest callback request head.
const MAX_HEAD: usize = 8 * 1024;

/// URL-safe base64 without padding (RFC 4648 section 5).
pub fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let chars = chunk.len() + 1;
        for i in 0..chars {
            out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

/// A PKCE pair (RFC 7636, S256).
pub struct Pkce {
    /// 64 characters of `[A-Za-z0-9-_]` from 48 CSPRNG bytes (43..=128 allowed).
    pub verifier: SecretString,
    pub challenge: String,
}

pub fn challenge_of(verifier: &str) -> String {
    base64url(&Sha256::digest(verifier.as_bytes()))
}

pub fn new_pkce() -> Result<Pkce, String> {
    let mut bytes = random_bytes(48)?;
    let verifier = base64url(&bytes);
    zero_bytes(&mut bytes);
    let challenge = challenge_of(&verifier);
    Ok(Pkce {
        verifier: SecretString::new(verifier),
        challenge,
    })
}

/// The OAuth `state`: 24 CSPRNG bytes, URL-safe.
pub fn new_state() -> Result<String, String> {
    Ok(base64url(&random_bytes(24)?))
}

pub fn redirect_uri(port: u16) -> String {
    format!("http://127.0.0.1:{port}{CALLBACK_PATH}")
}

/// `<accounts>/authorize?...` for the sign-in page.
pub fn authorize_url(
    accounts: &str,
    client_id: &str,
    redirect: &str,
    challenge: &str,
    state: &str,
) -> String {
    format!(
        "{}/authorize?client_id={}&response_type=code&redirect_uri={}&code_challenge_method=S256\
         &code_challenge={}&state={}&scope={}",
        accounts.trim_end_matches('/'),
        net::encode_query(client_id),
        net::encode_query(redirect),
        net::encode_query(challenge),
        net::encode_query(state),
        net::encode_query(SCOPE),
    )
}

/// Byte-wise comparison in constant time (for `state`).
pub fn same_secret(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------------------------------------------------------------- tokens

/// Stored (DPAPI-encrypted, as JSON) for a signed-in account.
#[derive(Serialize, Deserialize, Default)]
pub struct Tokens {
    #[serde(rename = "r")]
    pub refresh: String,
    #[serde(rename = "a")]
    pub access: String,
    /// When the access token expires (UTC ms).
    #[serde(rename = "e")]
    pub expires_ms: i64,
}

impl Drop for Tokens {
    fn drop(&mut self) {
        zero_string(&mut self.refresh);
        zero_string(&mut self.access);
    }
}

impl std::fmt::Debug for Tokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Tokens(<redacted>)")
    }
}

impl Tokens {
    pub fn to_secret(&self) -> SecretString {
        SecretString::new(serde_json::to_string(self).unwrap_or_default())
    }

    pub fn from_secret(s: &SecretString) -> Option<Self> {
        serde_json::from_str(s.expose())
            .ok()
            .filter(|t: &Tokens| !t.refresh.is_empty())
    }

    /// The access token is usable for at least another minute.
    pub fn fresh(&self, now: UtcMillis) -> bool {
        !self.access.is_empty() && self.expires_ms > now + 60_000
    }
}

/// Why a Spotify request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// The token (or the authorization code / refresh token) was refused.
    Auth(String),
    /// 403: the account may not use this app (Development Mode allow-list).
    Forbidden,
    /// 429: wait `retry_after_s`; `quota` = Spotify said QUOTA_EXCEEDED.
    RateLimited {
        retry_after_s: u64,
        quota: bool,
    },
    Net(NetError),
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ApiError::Auth(m) => f.write_str(m),
            ApiError::Forbidden => f.write_str(
                "Spotify refused access: add this Spotify account under User Management of your \
                 Spotify app (Development Mode), and check that the app owner has Premium",
            ),
            ApiError::RateLimited { quota: true, .. } => {
                f.write_str("the Spotify app's request quota is used up; waiting")
            }
            ApiError::RateLimited { .. } => f.write_str("Spotify asked to wait (rate limit)"),
            ApiError::Net(e) => write!(f, "{e}"),
        }
    }
}

/// `Retry-After` in seconds (1..=86400; 60 if absent or a date).
pub fn retry_after(response: &net::Response) -> u64 {
    response
        .header("retry-after")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(60)
        .clamp(1, 86_400)
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<serde_json::Value>,
}

/// The `reason` of a 429 body (`{"error":{"status":429,"reason":"QUOTA_EXCEEDED"}}`
/// or a top-level `reason`).
fn quota_exceeded(body: &[u8]) -> bool {
    let v: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let reason = v
        .get("error")
        .and_then(|e| e.get("reason"))
        .or_else(|| v.get("reason"))
        .and_then(serde_json::Value::as_str);
    reason == Some("QUOTA_EXCEEDED")
}

fn status_error(r: &net::Response) -> ApiError {
    match r.status {
        401 => ApiError::Auth("Spotify refused the access token".into()),
        403 => ApiError::Forbidden,
        429 => ApiError::RateLimited {
            retry_after_s: retry_after(r),
            quota: quota_exceeded(&r.body),
        },
        s => ApiError::Net(NetError::Status(s)),
    }
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
}

impl Drop for TokenAnswer {
    fn drop(&mut self) {
        zero_string(&mut self.access_token);
        if let Some(r) = &mut self.refresh_token {
            zero_string(r);
        }
    }
}

async fn token_request(
    accounts: &BaseUrl,
    form: Vec<u8>,
    old_refresh: Option<&str>,
    now: UtcMillis,
) -> Result<Tokens, ApiError> {
    let mut req = Request::post_json(accounts, "/api/token", form);
    req.headers[0].1 = "application/x-www-form-urlencoded".into();
    let req = req.cap(64 * 1024);
    let r = net::send_any(req).await.map_err(ApiError::Net)?;
    match r.status {
        200..=299 => {}
        400 | 401 => {
            let body: ErrorBody =
                serde_json::from_slice(&r.body).unwrap_or(ErrorBody { error: None });
            let code = body
                .error
                .as_ref()
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned();
            return Err(ApiError::Auth(match code.as_str() {
                "invalid_client" => {
                    "Spotify does not know this Client ID; check it in your Spotify app".into()
                }
                "invalid_grant" => "Spotify refused the sign-in; sign in again".into(),
                _ => "Spotify refused the sign-in".into(),
            }));
        }
        _ => return Err(status_error(&r)),
    }
    let answer: TokenAnswer = r.json().map_err(ApiError::Net)?;
    let refresh = match (&answer.refresh_token, old_refresh) {
        (Some(r), _) if !r.is_empty() => r.clone(),
        (_, Some(old)) => old.to_owned(),
        _ => {
            return Err(ApiError::Net(NetError::Protocol(
                "no refresh token in Spotify's answer".into(),
            )));
        }
    };
    Ok(Tokens {
        refresh,
        access: answer.access_token.clone(),
        expires_ms: now + answer.expires_in.unwrap_or(3600).clamp(60, 86_400) * 1000,
    })
}

/// Exchange the authorization code (PKCE: the verifier instead of a secret).
pub async fn exchange_code(
    accounts: &BaseUrl,
    client_id: &str,
    code: &SecretString,
    redirect: &str,
    verifier: &SecretString,
    now: UtcMillis,
) -> Result<Tokens, ApiError> {
    let form = net::form_body(&[
        ("grant_type", "authorization_code"),
        ("code", code.expose()),
        ("redirect_uri", redirect),
        ("client_id", client_id),
        ("code_verifier", verifier.expose()),
    ]);
    token_request(accounts, form, None, now).await
}

/// A new access token (and possibly a new refresh token).
pub async fn refresh(
    accounts: &BaseUrl,
    client_id: &str,
    tokens: &Tokens,
    now: UtcMillis,
) -> Result<Tokens, ApiError> {
    let form = net::form_body(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", &tokens.refresh),
        ("client_id", client_id),
    ]);
    token_request(accounts, form, Some(&tokens.refresh), now).await
}

async fn api_get(api: &BaseUrl, path: String, access: &str) -> Result<net::Response, ApiError> {
    let req = Request::get(api, path)
        .header("Authorization", format!("Bearer {access}"))
        .header("Accept", "application/json")
        .cap(2 * 1024 * 1024);
    let r = net::send_any(req).await.map_err(ApiError::Net)?;
    if (200..300).contains(&r.status) {
        Ok(r)
    } else {
        Err(status_error(&r))
    }
}

#[derive(Deserialize)]
struct Me {
    id: String,
    #[serde(default)]
    display_name: Option<String>,
}

/// The account: `(id, display name)`. Only `id` and `display_name` are
/// read (`GET /v1/me`; Spotify no longer returns country / email /
/// product to Development Mode apps, and 2LogIt would not keep them).
pub async fn me(api: &BaseUrl, access: &str) -> Result<(String, Option<String>), ApiError> {
    let r = api_get(api, "/v1/me".into(), access).await?;
    let me: Me = r.json().map_err(ApiError::Net)?;
    Ok((me.id, me.display_name))
}

#[derive(Deserialize)]
struct Recent {
    #[serde(default)]
    items: Vec<RecentItem>,
}

#[derive(Deserialize)]
struct RecentItem {
    #[serde(default)]
    track: Option<RawTrack>,
    #[serde(default)]
    played_at: Option<String>,
}

#[derive(Deserialize)]
struct RawTrack {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    duration_ms: Option<i64>,
    #[serde(default)]
    artists: Vec<RawArtist>,
    #[serde(default)]
    album: Option<RawAlbum>,
}

#[derive(Deserialize)]
struct RawArtist {
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct RawAlbum {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    artists: Vec<RawArtist>,
}

/// One entry of the recently-played list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentPlay {
    /// `played_at`: when Spotify logged the play, i.e. its end.
    pub played_at_ms: UtcMillis,
    /// 22-character base62 track id, when present (not for local files).
    pub track_id: Option<String>,
    pub title: String,
    /// First artist.
    pub artist: String,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub duration_ms: i64,
}

/// Parse a `recently-played` answer (unknown fields are skipped).
pub fn parse_recent(body: &[u8]) -> Result<(Vec<RecentPlay>, u64), NetError> {
    let recent: Recent = serde_json::from_slice(body)
        .map_err(|_| NetError::Protocol("not the expected recently-played answer".into()))?;
    let mut out = Vec::with_capacity(recent.items.len());
    let mut invalid = 0;
    for item in recent.items {
        let (Some(track), Some(at)) = (item.track, item.played_at) else {
            invalid += 1;
            continue;
        };
        let Some(played_at_ms) = parse_utc(&at) else {
            invalid += 1;
            continue;
        };
        let title = track.name.unwrap_or_default();
        let duration = track.duration_ms.unwrap_or(0);
        if title.trim().is_empty() || !(1..=MAX_PLAY_MS).contains(&duration) {
            invalid += 1;
            continue;
        }
        let track_id = track
            .id
            .filter(|id| id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()));
        let (album, album_artist) = track.album.map_or((None, None), |album| {
            (
                album.name.filter(|name| !name.trim().is_empty()),
                album
                    .artists
                    .into_iter()
                    .find_map(|artist| artist.name.filter(|name| !name.trim().is_empty())),
            )
        });
        out.push(RecentPlay {
            played_at_ms,
            track_id,
            title,
            artist: track
                .artists
                .into_iter()
                .find_map(|a| a.name.filter(|n| !n.trim().is_empty()))
                .unwrap_or_default(),
            album,
            album_artist,
            duration_ms: duration,
        });
    }
    Ok((out, invalid))
}

/// `GET /v1/me/player/recently-played?limit=50[&after=<ms>]`.
pub async fn recently_played(
    api: &BaseUrl,
    access: &str,
    after: Option<UtcMillis>,
) -> Result<(Vec<RecentPlay>, u64), ApiError> {
    let mut path = format!("/v1/me/player/recently-played?limit={PAGE_LIMIT}");
    if let Some(a) = after {
        path.push_str(&format!("&after={a}"));
    }
    let r = api_get(api, path, access).await?;
    parse_recent(&r.body).map_err(ApiError::Net)
}

/// What [`to_plays`] skipped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Skipped {
    pub short: u64,
    pub invalid: u64,
}

/// External id of a Spotify live play.
pub fn external_id(p: &RecentPlay) -> String {
    match &p.track_id {
        Some(id) => format!("spl:{}:{id}", p.played_at_ms),
        None => {
            let digest = Sha256::digest(format!("{}\u{1f}{}", p.artist, p.title).as_bytes());
            let hex: String = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
            format!("spl:{}:h{hex}", p.played_at_ms)
        }
    }
}

/// Turn recently-played entries into plays: `played_at` is the end, the
/// start is `played_at - duration`, but never before the previous play's
/// end (`prev_end`: the newest play stored before), so a skipped track
/// counts only what was played. Plays under 30 s are skipped.
pub fn to_plays(
    mut list: Vec<RecentPlay>,
    mut prev_end: Option<UtcMillis>,
    tz_at: &dyn Fn(UtcMillis) -> TzOffsetMin,
) -> (Vec<ServicePlay>, Skipped) {
    list.sort_by_key(|p| p.played_at_ms);
    list.dedup_by(|a, b| a.played_at_ms == b.played_at_ms && a.track_id == b.track_id);
    let mut plays = Vec::with_capacity(list.len());
    let mut skipped = Skipped::default();
    for p in list {
        let end = p.played_at_ms;
        let mut start = end - p.duration_ms;
        if let Some(prev) = prev_end {
            if prev >= end {
                // Already stored (the cursor) or out of order.
                continue;
            }
            start = start.max(prev);
        }
        prev_end = Some(end);
        if end - start < MIN_PLAY_MS {
            skipped.short += 1;
            continue;
        }
        let Some(mut item) = classify::music_item(&p.title, &p.artist, None, None) else {
            skipped.invalid += 1;
            continue;
        };
        if let Some(album) = p.album.as_deref().map(classify::clean_text) {
            let _ = item.metadata.insert(MetaKey::Album, album);
            if let Some(artist) = p.album_artist.as_deref().map(classify::clean_text) {
                let _ = item.metadata.insert(MetaKey::AlbumArtist, artist);
            }
        }
        if let Some(id) = &p.track_id {
            let _ = item
                .metadata
                .insert(MetaKey::StoreId, format!("spotify:track:{id}"));
        }
        let _ = item
            .metadata
            .insert(MetaKey::MediaLengthMs, p.duration_ms as u64);
        plays.push(ServicePlay {
            external_id: external_id(&p),
            subject: item.subject,
            start_ms: start,
            end_ms: end,
            start_tz_offset_min: tz_at(start),
            end_tz_offset_min: tz_at(end),
            confidence: Confidence::High,
            metadata: Some(item.metadata),
        });
    }
    (plays, skipped)
}

/// A hash of the Spotify account id (stored instead of the id).
pub fn account_fingerprint(id: &str) -> String {
    let digest = Sha256::digest(format!("2logit-spotify-account\u{1f}{id}").as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------- loopback callback

/// What the browser brought back.
#[derive(Debug)]
pub enum CallbackOutcome {
    Code(SecretString),
    /// The user declined (`error=access_denied`) or Spotify reported an error.
    Denied(String),
}

/// Bind the one-shot listener on `127.0.0.1`.
pub fn bind_callback(port: u16) -> std::io::Result<(TcpListener, u16)> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{
        SO_EXCLUSIVEADDRUSE, SOCKET, SOCKET_ERROR, SOL_SOCKET, WSAGetLastError, setsockopt,
    };

    let socket = TcpSocket::new_v4()?;
    // RFC 8252 recommends exclusive address use for Windows OAuth callbacks.
    // SAFETY: the socket is live and the option value is a four-byte WinSock BOOL.
    let result = unsafe {
        setsockopt(
            SOCKET(socket.as_raw_socket() as usize),
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            Some(&1i32.to_ne_bytes()),
        )
    };
    if result == SOCKET_ERROR {
        // SAFETY: WinSock's last error is read on the thread that made the call.
        return Err(std::io::Error::from_raw_os_error(unsafe {
            WSAGetLastError().0
        }));
    }
    socket.bind(([127, 0, 0, 1], port).into())?;
    let listener = socket.listen(MAX_CONNECTIONS as u32)?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

fn page(status: &str, title: &str, text: &str) -> Vec<u8> {
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>2LogIt</title></head>\
         <body style=\"font-family:sans-serif;margin:3em\"><h1>{title}</h1><p>{text}</p></body></html>"
    );
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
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
    String::from_utf8(out).ok()
}

/// How one connection to the listener ended.
enum Handled {
    /// Not a valid answer (wrong path, state, method, ...): keep listening.
    Ignored,
    Done(CallbackOutcome),
}

async fn handle_connection(
    mut stream: TcpStream,
    port: u16,
    state: &str,
    finished: &AtomicBool,
    callback_path: &str,
) -> Handled {
    let mut buf = Vec::with_capacity(1024);
    let head_end = tokio::time::timeout(Duration::from_secs(3), async {
        let mut chunk = [0u8; 2048];
        loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                return Some(i + 4);
            }
            if buf.len() > MAX_HEAD {
                return None;
            }
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => return None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
    })
    .await
    .ok()
    .flatten();
    let reply =
        |status: &'static str, title: &'static str, text: &'static str| page(status, title, text);
    let (answer, handled) = match head_end {
        None => (
            reply(
                "400 Bad Request",
                "Bad request",
                "The request could not be read.",
            ),
            Handled::Ignored,
        ),
        Some(len) => decide(&buf[..len], port, state, finished, callback_path, &reply),
    };
    zero_bytes(&mut buf);
    let _ = stream.write_all(&answer).await;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
    handled
}

fn decide(
    head: &[u8],
    port: u16,
    state: &str,
    finished: &AtomicBool,
    callback_path: &str,
    reply: &dyn Fn(&'static str, &'static str, &'static str) -> Vec<u8>,
) -> (Vec<u8>, Handled) {
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut req = httparse::Request::new(&mut headers);
    let ignored = |status, title, text| (reply(status, title, text), Handled::Ignored);
    match req.parse(head) {
        Ok(httparse::Status::Complete(_)) => {}
        _ => {
            return ignored(
                "400 Bad Request",
                "Bad request",
                "The request could not be read.",
            );
        }
    }
    if req.method != Some("GET") {
        return ignored(
            "405 Method Not Allowed",
            "Not allowed",
            "Only GET is answered.",
        );
    }
    let host_ok = req.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case("host")
            && std::str::from_utf8(h.value).is_ok_and(|v| v.trim() == format!("127.0.0.1:{port}"))
    });
    if !host_ok {
        return ignored(
            "421 Misdirected Request",
            "Wrong address",
            "This address is not served.",
        );
    }
    let target = req.path.unwrap_or("");
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != callback_path {
        return ignored("404 Not Found", "Not found", "Nothing here.");
    }
    let mut got_state = None;
    let mut code = None;
    let mut error = None;
    for pair in query.split('&').take(16) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "state" => got_state = percent_decode(v),
            "code" => code = percent_decode(v).map(SecretString::new),
            "error" => error = percent_decode(v),
            _ => {}
        }
    }
    let state_ok = got_state
        .as_deref()
        .is_some_and(|s| same_secret(s.as_bytes(), state.as_bytes()));
    if !state_ok {
        return ignored(
            "400 Bad Request",
            "Not this sign-in",
            "This answer does not belong to the sign-in 2LogIt started. Start the sign-in again \
             in 2LogIt.",
        );
    }
    if let Some(e) = error {
        if finished.swap(true, Ordering::SeqCst) {
            return ignored(
                "409 Conflict",
                "Already done",
                "This sign-in has already finished.",
            );
        }
        let e: String = e
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
            .take(64)
            .collect();
        return (
            reply(
                "200 OK",
                "Sign-in cancelled",
                if callback_path == CALLBACK_PATH {
                    "Spotify did not grant access. You can close this tab."
                } else {
                    "The provider did not grant access. You can close this tab."
                },
            ),
            Handled::Done(CallbackOutcome::Denied(e)),
        );
    }
    let Some(code) = code.filter(|c| {
        (1..=2048).contains(&c.len())
            && c.expose()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
    }) else {
        return ignored(
            "400 Bad Request",
            "Bad request",
            "The answer has no valid code.",
        );
    };
    if finished.swap(true, Ordering::SeqCst) {
        return ignored(
            "409 Conflict",
            "Already done",
            "This sign-in has already finished.",
        );
    }
    (
        reply(
            "200 OK",
            "Signed in",
            if callback_path == CALLBACK_PATH {
                "2LogIt is connected to Spotify. You can close this tab."
            } else {
                "2LogIt received the sign-in response. Return to the app to check the result."
            },
        ),
        Handled::Done(CallbackOutcome::Code(code)),
    )
}

/// Serve the listener until one valid answer or `limit`; then it is closed
/// (dropped), so a second answer cannot connect. `None` = timed out.
pub async fn serve_callback(
    listener: TcpListener,
    port: u16,
    state: String,
    limit: Duration,
) -> Option<CallbackOutcome> {
    serve_callback_path(listener, port, state, limit, CALLBACK_PATH).await
}

pub(crate) async fn serve_callback_path(
    listener: TcpListener,
    port: u16,
    state: String,
    limit: Duration,
    callback_path: &'static str,
) -> Option<CallbackOutcome> {
    let deadline = tokio::time::Instant::now() + limit;
    let finished = Arc::new(AtomicBool::new(false));
    let state = Arc::new(state);
    let (tx, mut rx) = mpsc::channel::<CallbackOutcome>(1);
    let mut tasks = tokio::task::JoinSet::new();
    let outcome = loop {
        tokio::select! {
            () = tokio::time::sleep_until(deadline) => break None,
            got = rx.recv() => break got,
            accepted = listener.accept() => {
                let Ok((stream, peer)) = accepted else {
                    // e.g. out of handles: do not spin (review nit 4).
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                if !peer.ip().is_loopback() {
                    continue;
                }
                while tasks.try_join_next().is_some() {}
                if tasks.len() >= MAX_CONNECTIONS {
                    // Answer instead of resetting: the page tells the user to
                    // reload, so the real callback is never lost (review nit 5).
                    let _ = stream.try_write(&page(
                        "503 Service Unavailable",
                        "Busy",
                        "Too many connections at once. Reload this page.",
                    ));
                    continue;
                }
                let (finished, state, tx) = (finished.clone(), state.clone(), tx.clone());
                tasks.spawn(async move {
                    if let Handled::Done(o) = handle_connection(stream, port, &state, &finished, callback_path).await {
                        let _ = tx.send(o).await;
                    }
                });
            }
        }
    };
    drop(listener);
    tasks.abort_all();
    outcome
}
