//! Jellyfin (Feature 7b, ADR 0006).
//!
//! * Sign-in: `POST /Users/AuthenticateByName` with the user name and the
//!   password typed once; only the returned access token (DPAPI-encrypted)
//!   and the user id are kept, the password is zeroed after the request.
//! * Live: `GET /Sessions` once, then the WebSocket `/socket` with
//!   `SessionsStart`: Jellyfin pushes the session list on every playback
//!   event (start, stop, pause, progress); we answer its `ForceKeepAlive`
//!   with `KeepAlive` messages. Only sessions of the signed-in user count.
//! * History: only with the "Playback Reporting" plugin, whose API requires
//!   an administrator account (`submit_custom_query` on its own
//!   `PlaybackActivity` table, read-only `SELECT` with the user id checked
//!   to be 32 hex digits). Without it, playback is recorded from now on.

use std::collections::HashMap;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use twologit_core::secret::SecretString;
use twologit_core::{ActivityKind, Confidence, TrackingMethod, TzOffsetMin, UtcMillis};
use twologit_storage::imports::MirrorItem;

use super::items::{self, ItemDesc, ItemKind, arr, b, n, s};
use super::net::{self, BaseUrl, NetError, Request};
use super::{ConnEnd, HistoryRead, Identity, Live};
use crate::media::RemoteSession;

/// Most sessions read from one message.
const MAX_SESSIONS: usize = 200;
/// Most history rows imported.
const MAX_HISTORY_ROWS: usize = 200_000;
/// Plays shorter than this are not imported (the live 30 s rule).
const MIN_PLAY_S: i64 = 30;

fn auth_header(client_id: &str, server_id: i64, token: Option<&SecretString>) -> String {
    let mut h = format!(
        "MediaBrowser Client=\"2LogIt\", Device=\"Windows PC\", DeviceId=\"2logit-{client_id}-{server_id}\", Version=\"{}\"",
        env!("CARGO_PKG_VERSION")
    );
    if let Some(t) = token {
        h.push_str(", Token=\"");
        h.push_str(t.expose());
        h.push('"');
    }
    h
}

fn with_auth<'a>(r: Request<'a>, live: &Live<'_>) -> Request<'a> {
    r.header("Accept", "application/json").header(
        "Authorization",
        auth_header(live.client_id, live.server_id, Some(live.token)),
    )
}

/// The token is accepted by the user id format we compare with.
pub fn normalise_id(id: &str) -> String {
    id.chars()
        .filter(|c| *c != '-' && *c != '{' && *c != '}')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Unauthenticated identity (`/System/Info/Public`).
pub async fn test(base: &BaseUrl) -> Result<Identity, NetError> {
    let r = net::send(
        Request::get(base, "/System/Info/Public")
            .header("Accept", "application/json")
            .cap(64 * 1024),
    )
    .await?;
    let v: Value = r.json()?;
    Ok(Identity {
        id: s(&v, "Id"),
        name: s(&v, "ServerName"),
        version: s(&v, "Version"),
    })
}

/// Result of a sign-in.
pub struct SignedIn {
    pub token: SecretString,
    pub user_id: String,
    pub user_name: String,
    pub server: Identity,
}

/// `AuthenticateByName`. The body (with the password) is zeroed after it
/// was sent ([`Request`] drop).
pub async fn sign_in(
    base: &BaseUrl,
    client_id: &str,
    server_id: i64,
    username: &str,
    password: &SecretString,
) -> Result<SignedIn, NetError> {
    // Serialised straight from borrowed strings: the only copy of the
    // password is this body, which the request zeroes when dropped.
    #[derive(serde::Serialize)]
    struct Credentials<'a> {
        #[serde(rename = "Username")]
        username: &'a str,
        #[serde(rename = "Pw")]
        pw: &'a str,
    }
    let body = serde_json::to_vec(&Credentials {
        username,
        pw: password.expose(),
    })
    .map_err(|_| NetError::Protocol("bad request".into()))?;
    let r = net::send(
        Request::post_json(base, "/Users/AuthenticateByName", body)
            .header("Accept", "application/json")
            .header("Authorization", auth_header(client_id, server_id, None))
            .cap(512 * 1024),
    )
    .await?;
    let mut v: Value = r.json()?;
    let token = match v.get_mut("AccessToken").map(Value::take) {
        Some(Value::String(t)) if (8..=512).contains(&t.len()) => SecretString::new(t),
        _ => return Err(NetError::Protocol("no access token in the answer".into())),
    };
    let user = v.get("User").cloned().unwrap_or_default();
    let user_id = s(&user, "Id")
        .map(|i| normalise_id(&i))
        .filter(|i| i.len() == 32 && i.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| NetError::Protocol("no user id in the answer".into()))?;
    let user_name = s(&user, "Name").unwrap_or_else(|| "Jellyfin user".into());
    let server = Identity {
        id: s(&v, "ServerId"),
        name: None,
        version: None,
    };
    Ok(SignedIn {
        token,
        user_id,
        user_name,
        server,
    })
}

/// The item a Jellyfin `BaseItemDto` describes.
pub fn item_desc(item: &Value) -> ItemDesc {
    let kind = match s(item, "Type").as_deref() {
        Some("Episode") => Some(ItemKind::Episode),
        Some("Movie") => Some(ItemKind::Movie),
        Some("Audio") => Some(ItemKind::Track),
        _ => Some(ItemKind::Video),
    };
    let artist = arr(item, "Artists", 1)
        .next()
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| s(item, "AlbumArtist"));
    ItemDesc {
        kind,
        title: s(item, "Name"),
        show: s(item, "SeriesName"),
        season: n(item, "ParentIndexNumber"),
        episode: n(item, "IndexNumber"),
        episode_end: n(item, "IndexNumberEnd"),
        year: n(item, "ProductionYear"),
        // 100 ns ticks.
        length_ms: n(item, "RunTimeTicks").map(|t| t / 10_000),
        artist,
        track: n(item, "IndexNumber").filter(|_| kind == Some(ItemKind::Track)),
    }
}

/// The signed-in user's sessions in a `/Sessions` list.
pub fn sessions_of(list: &Value, user_id: &str) -> Vec<RemoteSession> {
    let me = normalise_id(user_id);
    let mut out = Vec::new();
    let Some(list) = list.as_array() else {
        return out;
    };
    for sess in list.iter().take(MAX_SESSIONS) {
        if s(sess, "UserId").map(|u| normalise_id(&u)) != Some(me.clone()) {
            continue;
        }
        let Some(item) = sess.get("NowPlayingItem").filter(|v| v.is_object()) else {
            continue;
        };
        let Some(media) = items::media_item(&item_desc(item)) else {
            continue;
        };
        let Some(key) = s(sess, "Id").filter(|k| !k.is_empty() && k.len() <= 128) else {
            continue;
        };
        let paused = sess
            .get("PlayState")
            .and_then(|p| b(p, "IsPaused"))
            .unwrap_or(false);
        out.push(RemoteSession {
            key,
            item: media,
            playing: !paused,
            device: items::device_label(
                s(sess, "DeviceName").as_deref(),
                s(sess, "Client").as_deref(),
            ),
        });
    }
    out
}

/// One live connection: until it ends.
pub async fn connect_once(live: &Live<'_>) -> ConnEnd {
    // The current sessions first (the WebSocket only sends changes).
    let first = net::send(with_auth(Request::get(live.base, "/Sessions"), live).cap(4 << 20)).await;
    match first {
        Ok(r) => match r.json::<Value>() {
            Ok(v) => (live.on_sessions)(sessions_of(&v, live.user_id)),
            Err(e) => return ConnEnd::Failed(e),
        },
        Err(NetError::Status(401 | 403)) => return ConnEnd::Auth,
        Err(e) => return ConnEnd::Failed(e),
    }
    // The token goes in the Authorization header (Jellyfin authenticates the
    // WebSocket upgrade like any request). Only if a server refuses that is
    // the documented `?api_key=` query tried once (older servers).
    let header = || {
        vec![(
            "Authorization",
            auth_header(live.client_id, live.server_id, Some(live.token)),
        )]
    };
    let query_path = || {
        format!(
            "/socket?api_key={}&deviceId={}",
            net::encode_query(live.token.expose()),
            net::encode_query(&format!("2logit-{}-{}", live.client_id, live.server_id))
        )
    };
    let mut result = Err(NetError::Status(401));
    for (attempt, query) in super::ws_order(live).into_iter().enumerate() {
        result = if query {
            net::websocket(live.base, query_path(), header()).await
        } else {
            net::websocket(live.base, "/socket".into(), header()).await
        };
        if !super::ws_try_other(&result, attempt, query, live) {
            break;
        }
    }
    let mut ws = match result {
        Ok(ws) => ws,
        Err(NetError::Status(401 | 403)) => return ConnEnd::Auth,
        Err(e) => return ConnEnd::Failed(e),
    };
    let start = json!({"MessageType": "SessionsStart", "Data": "0,1500"}).to_string();
    if ws.send(Message::text(start)).await.is_err() {
        return ConnEnd::Failed(NetError::Connect);
    }
    (live.on_connected)();
    let mut keepalive = Duration::from_secs(30);
    let mut last_rx = tokio::time::Instant::now();
    loop {
        let next = tokio::time::timeout(keepalive, ws.next()).await;
        match next {
            Err(_) => {
                if last_rx.elapsed() > keepalive * 4 {
                    return ConnEnd::Failed(NetError::Timeout);
                }
                let ka = json!({"MessageType": "KeepAlive"}).to_string();
                if ws.send(Message::text(ka)).await.is_err() {
                    return ConnEnd::Failed(NetError::Connect);
                }
            }
            Ok(None) => return ConnEnd::Closed,
            Ok(Some(Err(_))) => return ConnEnd::Failed(NetError::Connect),
            Ok(Some(Ok(msg))) => {
                last_rx = tokio::time::Instant::now();
                let Message::Text(text) = msg else {
                    if matches!(msg, Message::Close(_)) {
                        return ConnEnd::Closed;
                    }
                    continue;
                };
                let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                match s(&v, "MessageType").as_deref() {
                    Some("Sessions") => {
                        if let Some(data) = v.get("Data") {
                            (live.on_sessions)(sessions_of(data, live.user_id));
                        }
                    }
                    Some("ForceKeepAlive") => {
                        let secs = n(&v, "Data").unwrap_or(60).clamp(10, 600) as u64;
                        keepalive = Duration::from_secs(secs / 2);
                    }
                    _ => {}
                }
            }
        }
    }
}

// ---------------------------------------------------------------- history

/// Rows per page of the history query (newest first) and a page's body cap.
const PAGE_ROWS: usize = 2000;
const PAGE_CAP: usize = 4 << 20;

/// `yyyy-MM-dd HH:mm:ss[.fffffff]` (also with `T`) as milliseconds of a
/// naive local time.
pub fn parse_local(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.len() < 19 || !text.is_ascii() {
        return None;
    }
    let num = |r: std::ops::Range<usize>| text.get(r)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1970..=2999).contains(&y)
        || !(1..=12).contains(&mo)
        || !(1..=31).contains(&d)
        || h > 23
        || mi > 59
        || sec > 60
    {
        return None;
    }
    let ms = match text.get(19..20) {
        Some(".") => {
            let frac: String = text[20..]
                .chars()
                .take_while(char::is_ascii_digit)
                .take(3)
                .collect();
            format!("{frac:0<3}").parse::<i64>().ok()?
        }
        _ => 0,
    };
    let days = crate::servers::days_from_civil(y, mo as u32, d as u32);
    Some(((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + ms)
}

/// A naive local time to UTC with this PC's (historic) time-zone rules
/// (fallback when the server's own offset is unknown).
pub fn local_to_utc(local_ms: i64, tz_at: &dyn Fn(UtcMillis) -> TzOffsetMin) -> UtcMillis {
    let guess = local_ms - i64::from(tz_at(local_ms)) * 60_000;
    local_ms - i64::from(tz_at(guess)) * 60_000
}

/// The server's UTC offset (minutes) from its local and UTC clock readings,
/// rounded to 15 minutes; `None` if implausible.
pub fn offset_from(local: &str, utc: &str) -> Option<i64> {
    let diff = parse_local(local)? - parse_local(utc)?;
    let minutes = ((diff as f64) / 60_000.0 / 15.0).round() as i64 * 15;
    (-14 * 60..=14 * 60).contains(&minutes).then_some(minutes)
}

/// `Series - s01e02 - Title` -> (series, season, episode).
pub fn parse_episode_name(name: &str) -> Option<(String, i64, i64)> {
    let mut best = None;
    let mut from = 0;
    while let Some(i) = name[from..].find(" - s") {
        let at = from + i;
        let rest = &name[at + 4..];
        let season: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let after = &rest[season.len()..];
        if !season.is_empty() {
            if let Some(after) = after.strip_prefix('e') {
                let episode: String = after.chars().take_while(char::is_ascii_digit).collect();
                let tail = &after[episode.len()..];
                if !episode.is_empty() && (tail.is_empty() || tail.starts_with(" - ")) {
                    best = Some((
                        name[..at].trim().to_owned(),
                        season.parse().ok()?,
                        episode.parse().ok()?,
                    ));
                }
            }
        }
        from = at + 4;
    }
    best.filter(|(show, _, _)| !show.is_empty())
}

/// The history query for one page (newest first, before row `before`).
fn history_query(user_id: &str, before: Option<i64>) -> Option<String> {
    let id = normalise_id(user_id);
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then(|| {
        let cursor = before.map_or(String::new(), |b| format!(" AND ROWID < {b}"));
        format!(
            "SELECT ROWID, DateCreated, datetime(DateCreated, 'utc') AS DateUtc, ItemId, ItemType, \
             ItemName, DeviceName, ClientName, PlayDuration FROM PlaybackActivity WHERE UserId = '{id}'{cursor} \
             ORDER BY ROWID DESC LIMIT {PAGE_ROWS}"
        )
    })
}

/// How a row's local `DateCreated` becomes UTC when the server did not
/// convert it (`DateUtc` missing or unreadable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalFallback {
    /// The server is in this PC's zone (same current offset, or unknown):
    /// this PC's historic rules.
    PcRules,
    /// Another zone: its current offset (minutes) for every row.
    Fixed(i64),
}

impl LocalFallback {
    /// From the server's current offset and this PC's current offset.
    pub fn choose(server_offset: Option<i64>, pc_offset: i64) -> Self {
        match server_offset {
            Some(o) if o != pc_offset => LocalFallback::Fixed(o),
            _ => LocalFallback::PcRules,
        }
    }
}

/// A row's start in UTC: the server's own conversion
/// (`datetime(DateCreated, 'utc')`, its historic time-zone rules) when
/// present, else the local time with `fallback`. Returns (start, fell back).
pub fn row_start_utc(
    utc: Option<&str>,
    local: &str,
    fallback: LocalFallback,
    tz_at: &dyn Fn(UtcMillis) -> TzOffsetMin,
) -> Option<(i64, bool)> {
    if let Some(t) = utc.and_then(parse_local) {
        return Some((t, false));
    }
    let local = parse_local(local)?;
    Some((
        match fallback {
            LocalFallback::PcRules => local_to_utc(local, tz_at),
            LocalFallback::Fixed(o) => local - o * 60_000,
        },
        true,
    ))
}

/// One cell of the plugin's answer: a string (numbers accepted), or null.
struct Cell(Option<String>);

impl<'de> Deserialize<'de> for Cell {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Cell;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a string, a number or null")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Cell, E> {
                Ok(Cell(Some(v.chars().take(512).collect())))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Cell, E> {
                Ok(Cell(Some(v.to_string())))
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Cell, E> {
                Ok(Cell(Some(v.to_string())))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Cell, E> {
                Ok(Cell(Some(v.to_string())))
            }
            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Cell, E> {
                Ok(Cell(None))
            }
            fn visit_unit<E: serde::de::Error>(self) -> Result<Cell, E> {
                Ok(Cell(None))
            }
            fn visit_none<E: serde::de::Error>(self) -> Result<Cell, E> {
                Ok(Cell(None))
            }
        }
        d.deserialize_any(V)
    }
}

/// The plugin's answer (`colums` is its spelling).
#[derive(Deserialize)]
struct QueryAnswer {
    #[serde(default)]
    colums: Vec<String>,
    #[serde(default)]
    results: Vec<Vec<Cell>>,
}

async fn custom_query(live: &Live<'_>, sql: &str, cap: usize) -> Result<QueryAnswer, NetError> {
    #[derive(serde::Serialize)]
    struct Q<'a> {
        #[serde(rename = "CustomQueryString")]
        sql: &'a str,
        #[serde(rename = "ReplaceUserId")]
        replace: bool,
    }
    let body = serde_json::to_vec(&Q {
        sql,
        replace: false,
    })
    .map_err(|_| NetError::Protocol("bad request".into()))?;
    net::send(
        with_auth(
            Request::post_json(live.base, "/user_usage_stats/submit_custom_query", body),
            live,
        )
        .cap(cap)
        .deadline(Duration::from_secs(30)),
    )
    .await?
    .json()
}

/// The server's current UTC offset, read from its own SQLite clock through
/// the plugin (the plugin writes `DateCreated` in the server's local time).
pub async fn server_offset(live: &Live<'_>) -> Option<i64> {
    let a = custom_query(
        live,
        "SELECT datetime('now', 'localtime'), datetime('now')",
        64 << 10,
    )
    .await
    .ok()?;
    let row = a.results.first()?;
    match (row.first(), row.get(1)) {
        (Some(Cell(Some(local))), Some(Cell(Some(utc)))) => offset_from(local, utc),
        _ => None,
    }
}

/// A Jellyfin item as the history lookup needs it (typed: unknown fields
/// are skipped without being kept).
#[derive(Deserialize, Default)]
#[serde(rename_all = "PascalCase", default)]
struct JfItem {
    id: Option<String>,
    #[serde(rename = "Type")]
    kind: Option<String>,
    name: Option<String>,
    series_name: Option<String>,
    parent_index_number: Option<i64>,
    index_number: Option<i64>,
    index_number_end: Option<i64>,
    production_year: Option<i64>,
    run_time_ticks: Option<i64>,
    artists: Option<Vec<String>>,
    album_artist: Option<String>,
}

impl JfItem {
    fn desc(self) -> ItemDesc {
        let kind = match self.kind.as_deref() {
            Some("Episode") => Some(ItemKind::Episode),
            Some("Movie") => Some(ItemKind::Movie),
            Some("Audio") => Some(ItemKind::Track),
            _ => Some(ItemKind::Video),
        };
        ItemDesc {
            kind,
            title: self.name,
            show: self.series_name,
            season: self.parent_index_number,
            episode: self.index_number,
            episode_end: self.index_number_end,
            year: self.production_year,
            length_ms: self.run_time_ticks.map(|t| t / 10_000),
            artist: self
                .artists
                .and_then(|a| a.into_iter().next())
                .or(self.album_artist),
            track: self.index_number.filter(|_| kind == Some(ItemKind::Track)),
        }
    }
}

#[derive(Deserialize)]
struct ItemsAnswer {
    #[serde(rename = "Items", default)]
    items: Vec<JfItem>,
}

fn valid_id(id: &str) -> Option<String> {
    let id = normalise_id(id);
    (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id)
}

/// Read the user's history from the Playback Reporting plugin, newest
/// first, page by page; each page is turned into plays at once.
pub async fn read_history(
    live: &Live<'_>,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
    now: UtcMillis,
) -> Result<HistoryRead, NetError> {
    let Some(first_sql) = history_query(live.user_id, None) else {
        return Ok(HistoryRead::Unavailable("unexpected user id".into()));
    };
    let first = match custom_query(live, &first_sql, PAGE_CAP).await {
        Ok(a) => a,
        Err(NetError::Status(404)) => {
            return Ok(HistoryRead::Unavailable(
                "the Playback Reporting plugin is not installed on this server; playback is \
                 recorded from now on"
                    .into(),
            ));
        }
        Err(NetError::Status(401 | 403)) => {
            return Ok(HistoryRead::Unavailable(
                "importing history needs the Playback Reporting plugin and a Jellyfin \
                 administrator account; playback is recorded from now on"
                    .into(),
            ));
        }
        Err(e) => return Err(e),
    };
    // Rows carry the server's own UTC conversion; the current offset is
    // only the fallback for rows (or plugin versions) without it.
    let offset = server_offset(live).await;
    let fallback = LocalFallback::choose(offset, i64::from(tz_at(now)));
    let mut fell_back = false;
    let mut details: HashMap<String, Option<ItemDesc>> = HashMap::new();
    let mut shared = items::Interner::default();
    let mut items = Vec::new();
    let mut invalid = 0u64;
    let mut page = Some(first);
    while let Some(answer) = page.take() {
        let cols: Vec<String> = answer
            .colums
            .iter()
            .map(|c| c.to_ascii_lowercase())
            .collect();
        let col = |name: &str| cols.iter().position(|c| c == name);
        let (Some(c_row), Some(c_date), Some(c_item), Some(c_type), Some(c_name), Some(c_dur)) = (
            col("rowid"),
            col("datecreated"),
            col("itemid"),
            col("itemtype"),
            col("itemname"),
            col("playduration"),
        ) else {
            return Err(NetError::Protocol(
                "the Playback Reporting query failed or has unexpected columns".into(),
            ));
        };
        let (c_dev, c_client) = (col("devicename"), col("clientname"));
        let c_utc = col("dateutc");
        let cell = |row: &[Cell], i: usize| row.get(i).and_then(|c| c.0.clone());
        let count = answer.results.len();
        // Look up this page's new items (show / season / episode / year).
        let mut missing: Vec<String> = answer
            .results
            .iter()
            .filter_map(|r| cell(r, c_item).and_then(|i| valid_id(&i)))
            .filter(|i| !details.contains_key(i))
            .collect();
        missing.sort();
        missing.dedup();
        for chunk in missing.chunks(50) {
            let path = format!(
                "/Users/{}/Items?Ids={}&Fields=ProductionYear",
                normalise_id(live.user_id),
                chunk.join(",")
            );
            match net::send(with_auth(Request::get(live.base, path), live).cap(PAGE_CAP)).await {
                Ok(r) => {
                    if let Ok(a) = r.json::<ItemsAnswer>() {
                        for item in a.items {
                            if let Some(id) = item.id.as_deref().and_then(valid_id) {
                                details.insert(id, Some(item.desc()));
                            }
                        }
                    }
                }
                Err(e @ (NetError::Status(401 | 403) | NetError::Timeout | NetError::Connect)) => {
                    return Err(e);
                }
                Err(_) => {}
            }
            for id in chunk {
                // Deleted items: remembered as unknown, not asked again.
                details.entry(id.clone()).or_insert(None);
            }
        }
        let mut oldest = None;
        for row in &answer.results {
            let rowid = cell(row, c_row).and_then(|r| r.parse::<i64>().ok());
            if let Some(r) = rowid {
                oldest = Some(oldest.map_or(r, |o: i64| o.min(r)));
            }
            let parsed = (|| {
                let rowid = rowid?;
                let dur_s = cell(row, c_dur)?.parse::<i64>().ok()?;
                if !(MIN_PLAY_S..=86_400).contains(&dur_s) {
                    return None;
                }
                let (start, fallback_used) = row_start_utc(
                    c_utc.and_then(|i| cell(row, i)).as_deref(),
                    &cell(row, c_date)?,
                    fallback,
                    &tz_at,
                )?;
                fell_back |= fallback_used;
                let end = start + dur_s * 1000;
                if start < 946_684_800_000 || end > now + 86_400_000 {
                    return None;
                }
                let name = cell(row, c_name).unwrap_or_default();
                let kind = cell(row, c_type).unwrap_or_default();
                let known = cell(row, c_item)
                    .and_then(|i| valid_id(&i))
                    .and_then(|i| details.get(&i).cloned().flatten());
                let desc =
                    known.unwrap_or_else(|| match (kind.as_str(), parse_episode_name(&name)) {
                        ("Episode", Some((show, season, episode))) => ItemDesc {
                            kind: Some(ItemKind::Episode),
                            title: Some(name.clone()),
                            show: Some(show),
                            season: Some(season),
                            episode: Some(episode),
                            ..ItemDesc::default()
                        },
                        ("Movie", _) => ItemDesc {
                            kind: Some(ItemKind::Movie),
                            title: Some(name.clone()),
                            ..ItemDesc::default()
                        },
                        _ => ItemDesc {
                            kind: Some(ItemKind::Video),
                            title: Some(name.clone()),
                            ..ItemDesc::default()
                        },
                    });
                let item = items::media_item(&desc)?;
                let device = items::device_label(
                    c_dev.and_then(|i| cell(row, i)).as_deref(),
                    c_client.and_then(|i| cell(row, i)).as_deref(),
                );
                let (subject, metadata) = shared.share(item, device);
                Some(MirrorItem {
                    // The row id alone: stable across time-zone changes.
                    external_id: format!("jf:{rowid}"),
                    subject,
                    kind: ActivityKind::MediaPlayback,
                    start_ms: start,
                    end_ms: end,
                    start_tz_offset_min: tz_at(start),
                    end_tz_offset_min: tz_at(end),
                    tracking: TrackingMethod::ImportedEstimated,
                    confidence: Confidence::Estimated,
                    metadata,
                })
            })();
            match parsed {
                Some(i) => items.push(i),
                None => invalid += 1,
            }
        }
        drop(answer);
        if count >= PAGE_ROWS && items.len() + (invalid as usize) < MAX_HISTORY_ROWS {
            if let Some(sql) = history_query(live.user_id, oldest) {
                page = Some(custom_query(live, &sql, PAGE_CAP).await?);
            }
        }
    }
    let note = fell_back.then(|| match fallback {
        LocalFallback::PcRules if offset.is_none() => {
            "the server's time zone could not be read; some history times assume this PC's \
             time zone"
                .to_owned()
        }
        LocalFallback::PcRules => "the server did not convert some history times; this PC's \
                                   time-zone rules were used (same zone as the server)"
            .to_owned(),
        LocalFallback::Fixed(o) => format!(
            "the server did not convert some history times; its current UTC offset ({o:+} \
             min) was used, so plays from the other half of a daylight-saving year may be an \
             hour off"
        ),
    });
    Ok(HistoryRead::Items {
        items,
        invalid,
        note,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_are_filtered_to_the_user() {
        let list = json!([
            {"Id": "s1", "UserId": "0123456789ABCDEF0123456789abcdef", "DeviceName": "TV",
             "Client": "Jellyfin Android TV",
             "NowPlayingItem": {"Type": "Episode", "Name": "Pilot", "SeriesName": "Show",
                                "ParentIndexNumber": 1, "IndexNumber": 2,
                                "RunTimeTicks": 13_000_000_000i64},
             "PlayState": {"IsPaused": true}},
            {"Id": "s2", "UserId": "ffffffffffffffffffffffffffffffff",
             "NowPlayingItem": {"Type": "Movie", "Name": "Other", "ProductionYear": 2001}},
            {"Id": "s3", "UserId": "01234567-89ab-cdef-0123-456789abcdef"},
            {"Id": "s4", "UserId": "0123456789abcdef0123456789abcdef",
             "NowPlayingItem": {"Type": "Movie", "Name": "Film", "ProductionYear": 2019}},
            "garbage", 5
        ]);
        let got = sessions_of(&list, "01234567-89AB-CDEF-0123-456789ABCDEF");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].item.display_name(), "Show S01E02");
        assert!(!got[0].playing);
        assert_eq!(got[0].device.as_deref(), Some("TV (Jellyfin Android TV)"));
        assert_eq!(got[1].item.display_name(), "Film (2019)");
        assert!(got[1].playing);
        assert!(sessions_of(&json!({"x": 1}), "a").is_empty());
    }

    #[test]
    fn history_rows_parse() {
        assert_eq!(
            parse_episode_name("The Show - s01e02 - Pilot - Part 1"),
            Some(("The Show".into(), 1, 2))
        );
        assert_eq!(
            parse_episode_name("A - s - B - s10e100"),
            Some(("A - s - B".into(), 10, 100))
        );
        assert_eq!(parse_episode_name("Movie"), None);
        assert_eq!(parse_episode_name(" - s01e01 - x"), None);
        let t = parse_local("2024-05-01 20:15:03.1234567").unwrap();
        assert_eq!(t % 1000, 123);
        assert_eq!(parse_local("2024-05-01T20:15:03").unwrap(), t - 123);
        for bad in [
            "",
            "2024-13-01 00:00:00",
            "garbage garbage xx",
            "1969-01-01 00:00:00",
        ] {
            assert_eq!(parse_local(bad), None, "{bad}");
        }
        // Fixed +60 min zone: 20:00 local = 19:00 UTC.
        assert_eq!(local_to_utc(3_600_000 * 20, &|_| 60), 3_600_000 * 19);
        assert!(history_query("x' OR 1=1 --", None).is_none());
        let q = history_query("0123456789abcdef0123456789abcdef", Some(77)).unwrap();
        assert!(q.contains("UserId = '0123456789abcdef0123456789abcdef' AND ROWID < 77"));
        assert!(
            q.ends_with("ORDER BY ROWID DESC LIMIT 2000"),
            "newest first, paged"
        );
        assert!(q.contains("datetime(DateCreated, 'utc') AS DateUtc"));
    }

    #[test]
    fn rows_are_converted_with_the_servers_historic_rules() {
        // Europe/Berlin-like rules: +120 min in summer (Apr..Oct), +60 in winter.
        let berlin = |t: UtcMillis| -> TzOffsetMin {
            let days = t.div_euclid(86_400_000);
            let month = (days.rem_euclid(365) / 30) + 1;
            if (4..=10).contains(&month) { 120 } else { 60 }
        };
        let summer_utc = "2026-07-01 10:00:00";
        let winter_utc = "2026-01-15 10:00:00";
        // The server's own conversion wins over everything.
        for (utc, local) in [
            (summer_utc, "2026-07-01 12:00:00"),
            (winter_utc, "2026-01-15 11:00:00"),
        ] {
            let (t, fell_back) =
                row_start_utc(Some(utc), local, LocalFallback::Fixed(-300), &berlin).unwrap();
            assert_eq!(t, parse_local(utc).unwrap());
            assert!(!fell_back);
        }
        // Without it, same zone as the PC: the PC's historic rules (summer
        // and winter both right).
        let (s, fb) =
            row_start_utc(None, "2026-07-01 12:00:00", LocalFallback::PcRules, &berlin).unwrap();
        assert_eq!((s, fb), (parse_local(summer_utc).unwrap(), true));
        let (w, _) = row_start_utc(
            Some("garbage"),
            "2026-01-15 11:00:00",
            LocalFallback::PcRules,
            &berlin,
        )
        .unwrap();
        assert_eq!(w, parse_local(winter_utc).unwrap());
        // Another zone: its current offset.
        let (t, _) = row_start_utc(
            None,
            "2026-07-01 10:00:00",
            LocalFallback::Fixed(0),
            &berlin,
        )
        .unwrap();
        assert_eq!(t, parse_local(summer_utc).unwrap());
        assert_eq!(LocalFallback::choose(Some(60), 60), LocalFallback::PcRules);
        assert_eq!(LocalFallback::choose(None, 60), LocalFallback::PcRules);
        assert_eq!(LocalFallback::choose(Some(0), 60), LocalFallback::Fixed(0));
        assert!(row_start_utc(None, "nonsense", LocalFallback::PcRules, &berlin).is_none());
    }

    #[test]
    fn the_server_offset_comes_from_its_own_clock() {
        // A server in Docker (UTC) and one at UTC+3 / UTC-5:30.
        assert_eq!(
            offset_from("2026-11-28 10:00:01", "2026-11-28 10:00:00"),
            Some(0)
        );
        assert_eq!(
            offset_from("2026-11-28 13:00:00", "2026-11-28 10:00:00"),
            Some(180)
        );
        assert_eq!(
            offset_from("2026-11-28 04:30:00", "2026-11-28 10:00:00"),
            Some(-330)
        );
        assert_eq!(
            offset_from("2026-11-29 10:00:00", "2026-11-28 10:00:00"),
            None
        );
        assert_eq!(offset_from("garbage", "2026-11-28 10:00:00"), None);
        let a: QueryAnswer = serde_json::from_str(
            r#"{"colums":["a","b","c"],"results":[["x",5,null]],"message":""}"#,
        )
        .unwrap();
        let row = &a.results[0];
        assert_eq!(
            (
                row[0].0.as_deref(),
                row[1].0.as_deref(),
                row[2].0.as_deref()
            ),
            (Some("x"), Some("5"), None)
        );
    }
}
