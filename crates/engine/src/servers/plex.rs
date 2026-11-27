//! Plex (Feature 7b, ADR 0006).
//!
//! * Sign-in: "Sign in with Plex" (a PIN created at plex.tv, the user
//!   confirms it on `app.plex.tv` in the browser, the engine polls the PIN)
//!   or a pasted token. The account (id, user name) is read from plex.tv
//!   during that sign-in. This is the only contact with plex.tv; afterwards
//!   only the user's own server is contacted.
//! * Live: the server's WebSocket `/:/websockets/notifications`; a
//!   `PlaySessionStateNotification` whose state changed (or a new session)
//!   makes us read `/status/sessions` (debounced). Only sessions of the
//!   signed-in account count (its plex.tv id, or `1` = the server owner,
//!   the only account that may read `/status/sessions`).
//! * History: `/status/sessions/history/all` (paged), with the items'
//!   lengths from `/library/metadata/<ids>` (a play is
//!   `[viewedAt - length, viewedAt]`, confidence `estimated`).

use std::collections::HashMap;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;
use twologit_core::secret::SecretString;
use twologit_core::{ActivityKind, Confidence, TrackingMethod, TzOffsetMin, UtcMillis};
use twologit_storage::imports::MirrorItem;

use super::items::{self, ItemDesc, ItemKind, arr, n, s};
use super::net::{self, BaseUrl, NetError, Request};
use super::{ConnEnd, HistoryRead, Identity, Live};
use crate::media::RemoteSession;

const MAX_SESSIONS: usize = 200;
/// History page size and page limit (100 000 plays).
const PAGE: usize = 500;
const MAX_PAGES: usize = 200;
/// The server owner's local account id.
const OWNER_ID: &str = "1";

fn headers<'a>(r: Request<'a>, client_id: &str) -> Request<'a> {
    r.header("Accept", "application/json")
        .header("X-Plex-Product", "2LogIt")
        .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
        .header("X-Plex-Client-Identifier", format!("2logit-{client_id}"))
        .header("X-Plex-Device", "Windows PC")
        .header("X-Plex-Platform", "Windows")
}

fn authed<'a>(r: Request<'a>, live: &Live<'_>) -> Request<'a> {
    headers(r, live.client_id).header("X-Plex-Token", live.token.expose())
}

/// A token as Plex issues them (letters, digits, `-`, `_`; 8..=256).
pub fn check_token(token: &str) -> bool {
    (8..=256).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Unauthenticated identity (`/identity`).
pub async fn test(base: &BaseUrl, client_id: &str) -> Result<Identity, NetError> {
    let r = net::send(headers(Request::get(base, "/identity"), client_id).cap(64 * 1024)).await?;
    let v: Value = r.json()?;
    let c = v.get("MediaContainer").cloned().unwrap_or_default();
    Ok(Identity {
        id: s(&c, "machineIdentifier"),
        name: Some("Plex Media Server".into()),
        version: s(&c, "version"),
    })
}

/// A PIN created at plex.tv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    pub id: i64,
    pub code: String,
    pub expires_in_s: i64,
}

/// `POST /api/v2/pins?strong=true` at plex.tv.
pub async fn create_pin(plex_tv: &BaseUrl, client_id: &str) -> Result<Pin, NetError> {
    let mut req =
        headers(Request::get(plex_tv, "/api/v2/pins?strong=true"), client_id).cap(64 << 10);
    req.method = "POST";
    req.body = Some(Vec::new());
    let v: Value = net::send(req).await?.json()?;
    let id = n(&v, "id").filter(|i| *i > 0);
    let code = s(&v, "code")
        .filter(|c| (4..=64).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_alphanumeric()));
    match (id, code) {
        (Some(id), Some(code)) => Ok(Pin {
            id,
            code,
            expires_in_s: n(&v, "expiresIn").unwrap_or(900).clamp(60, 1800),
        }),
        _ => Err(NetError::Protocol("plex.tv returned no PIN".into())),
    }
}

/// The browser page where the user confirms the PIN.
pub fn auth_url(app_base: &str, client_id: &str, code: &str) -> String {
    format!(
        "{app_base}clientID={}&code={}&context%5Bdevice%5D%5Bproduct%5D=2LogIt",
        net::encode_query(&format!("2logit-{client_id}")),
        net::encode_query(code)
    )
}

/// `GET /api/v2/pins/<id>`: the token once the user confirmed it.
pub async fn check_pin(
    plex_tv: &BaseUrl,
    client_id: &str,
    pin: &Pin,
) -> Result<Option<SecretString>, NetError> {
    let path = format!(
        "/api/v2/pins/{}?code={}",
        pin.id,
        net::encode_query(&pin.code)
    );
    let mut v: Value = net::send(
        headers(Request::get(plex_tv, path), client_id)
            .cap(64 << 10)
            .deadline(SIGN_IN_STEP),
    )
    .await?
    .json()?;
    match v.get_mut("authToken").map(Value::take) {
        Some(Value::String(t)) if check_token(&t) => Ok(Some(SecretString::new(t))),
        Some(Value::String(mut t)) => {
            twologit_core::secret::zero_string(&mut t);
            Err(NetError::Protocol(
                "plex.tv returned an unexpected token".into(),
            ))
        }
        _ => Ok(None),
    }
}

/// The plex.tv account of a token: (id, user name).
pub async fn account(
    plex_tv: &BaseUrl,
    client_id: &str,
    token: &SecretString,
) -> Result<(String, String), NetError> {
    let v: Value = net::send(
        headers(Request::get(plex_tv, "/api/v2/user"), client_id)
            .header("X-Plex-Token", token.expose())
            .cap(256 << 10)
            .deadline(SIGN_IN_STEP),
    )
    .await?
    .json()?;
    let id = n(&v, "id")
        .filter(|i| *i > 0)
        .ok_or_else(|| NetError::Protocol("plex.tv returned no account".into()))?;
    let name = s(&v, "username")
        .or_else(|| s(&v, "title"))
        .unwrap_or_else(|| "Plex user".into());
    Ok((id.to_string(), name))
}

/// Each network step of a sign-in gets this long, so a PIN poll (PIN,
/// account, owner check) answers within the IPC timeout.
const SIGN_IN_STEP: Duration = Duration::from_secs(8);

/// A sign-in must be the server owner's: only the owner may read
/// `/status/sessions` (and the history). 401/403 means another account.
pub async fn owner_check(
    base: &BaseUrl,
    client_id: &str,
    token: &SecretString,
) -> Result<(), NetError> {
    net::send(
        headers(Request::get(base, "/status/sessions"), client_id)
            .header("X-Plex-Token", token.expose())
            .cap(4 << 20)
            .deadline(SIGN_IN_STEP),
    )
    .await
    .map(|_| ())
}

/// The item a Plex `Metadata` element describes.
pub fn item_desc(m: &Value) -> ItemDesc {
    let kind = match s(m, "type").as_deref() {
        Some("episode") => Some(ItemKind::Episode),
        Some("movie") => Some(ItemKind::Movie),
        Some("track") => Some(ItemKind::Track),
        _ => Some(ItemKind::Video),
    };
    let year = n(m, "year").or_else(|| {
        s(m, "originallyAvailableAt").and_then(|d| d.get(..4).and_then(|y| y.parse().ok()))
    });
    ItemDesc {
        kind,
        title: s(m, "title"),
        show: s(m, "grandparentTitle"),
        season: n(m, "parentIndex"),
        episode: n(m, "index"),
        episode_end: None,
        year: year.filter(|_| kind != Some(ItemKind::Episode)),
        length_ms: n(m, "duration"),
        artist: s(m, "grandparentTitle").or_else(|| s(m, "originalTitle")),
        track: n(m, "index").filter(|_| kind == Some(ItemKind::Track)),
    }
}

fn mine(id: Option<String>, account_id: &str) -> bool {
    matches!(id.as_deref(), Some(i) if i == account_id || i == OWNER_ID)
}

/// The signed-in account's sessions in `/status/sessions`.
pub fn sessions_of(v: &Value, account_id: &str) -> Vec<RemoteSession> {
    let c = v.get("MediaContainer").cloned().unwrap_or_default();
    let mut out = Vec::new();
    for m in arr(&c, "Metadata", MAX_SESSIONS) {
        let user = m.get("User").cloned().unwrap_or_default();
        if !mine(s(&user, "id"), account_id) {
            continue;
        }
        let Some(key) = s(m, "sessionKey").filter(|k| !k.is_empty() && k.len() <= 128) else {
            continue;
        };
        let Some(item) = items::media_item(&item_desc(m)) else {
            continue;
        };
        let player = m.get("Player").cloned().unwrap_or_default();
        let state = s(&player, "state").unwrap_or_default();
        out.push(RemoteSession {
            key,
            item,
            playing: state != "paused" && state != "stopped",
            device: items::device_label(
                s(&player, "title").as_deref(),
                s(&player, "product").as_deref(),
            ),
        });
    }
    out
}

/// `(sessionKey, state)` pairs of a notification.
pub fn notification_states(v: &Value) -> Vec<(String, String)> {
    let Some(c) = v.get("NotificationContainer") else {
        return Vec::new();
    };
    if s(c, "type").as_deref() != Some("playing") {
        return Vec::new();
    }
    arr(c, "PlaySessionStateNotification", MAX_SESSIONS)
        .filter_map(|p| Some((s(p, "sessionKey")?, s(p, "state").unwrap_or_default())))
        .collect()
}

async fn fetch_sessions(live: &Live<'_>) -> Result<Vec<RemoteSession>, NetError> {
    let r =
        net::send(authed(Request::get(live.base, "/status/sessions"), live).cap(4 << 20)).await?;
    Ok(sessions_of(&r.json()?, live.user_id))
}

/// One live connection: until it ends.
pub async fn connect_once(live: &Live<'_>) -> ConnEnd {
    match fetch_sessions(live).await {
        Ok(list) => (live.on_sessions)(list),
        Err(NetError::Status(401 | 403)) => return ConnEnd::Auth,
        Err(e) => return ConnEnd::Failed(e),
    }
    // The token goes in the `X-Plex-Token` header; only if the server
    // refuses that is the query form (what Plex's web app uses) tried once.
    let header = || vec![("X-Plex-Token", live.token.expose().to_owned())];
    let path = "/:/websockets/notifications";
    let mut result = Err(NetError::Status(401));
    for (attempt, query) in super::ws_order(live).into_iter().enumerate() {
        result = if query {
            let with_token = format!(
                "{path}?X-Plex-Token={}",
                net::encode_query(live.token.expose())
            );
            net::websocket(live.base, with_token, Vec::new()).await
        } else {
            net::websocket(live.base, path.into(), header()).await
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
    (live.on_connected)();
    let mut states: HashMap<String, String> = HashMap::new();
    let ping_every = Duration::from_secs(45);
    let mut last_rx = tokio::time::Instant::now();
    let mut refresh_at: Option<tokio::time::Instant> = None;
    loop {
        let wait = match refresh_at {
            Some(at) => at.saturating_duration_since(tokio::time::Instant::now()),
            None => ping_every,
        };
        match tokio::time::timeout(wait, ws.next()).await {
            Err(_) => {
                if refresh_at.is_some_and(|at| at <= tokio::time::Instant::now()) {
                    refresh_at = None;
                    match fetch_sessions(live).await {
                        Ok(list) => (live.on_sessions)(list),
                        Err(NetError::Status(401 | 403)) => return ConnEnd::Auth,
                        Err(e) => return ConnEnd::Failed(e),
                    }
                    continue;
                }
                if last_rx.elapsed() > ping_every * 3 {
                    return ConnEnd::Failed(NetError::Timeout);
                }
                if ws.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return ConnEnd::Failed(NetError::Connect);
                }
            }
            Ok(None) => return ConnEnd::Closed,
            Ok(Some(Err(_))) => return ConnEnd::Failed(NetError::Connect),
            Ok(Some(Ok(msg))) => {
                last_rx = tokio::time::Instant::now();
                let text = match msg {
                    Message::Text(t) => t,
                    Message::Close(_) => return ConnEnd::Closed,
                    _ => continue,
                };
                let Ok(v) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                let mut changed = false;
                for (key, state) in notification_states(&v) {
                    if states.len() > 1000 {
                        states.clear();
                    }
                    if state == "stopped" {
                        states.remove(&key);
                        changed = true;
                    } else if states.get(&key) != Some(&state) {
                        states.insert(key, state);
                        changed = true;
                    }
                }
                if changed && refresh_at.is_none() {
                    refresh_at = Some(tokio::time::Instant::now() + Duration::from_millis(400));
                }
            }
        }
    }
}

// ---------------------------------------------------------------- history

/// A string or a number (Plex mixes them), as text.
fn lenient<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    struct V;
    impl<'de> serde::de::Visitor<'de> for V {
        type Value = Option<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a string, a number or null")
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(Some(v.chars().take(512).collect()))
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
            Ok(Some(v.to_string()))
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
            Ok(Some((v as i64).to_string()))
        }
        fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }
        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_any(V)
        }
    }
    d.deserialize_any(V)
}

fn lenient_num<'de, D: Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    Ok(lenient(d)?.and_then(|s| s.trim().parse().ok()))
}

/// The fields of a Plex `Metadata` element the history needs (typed:
/// everything else is skipped without being kept).
#[derive(Deserialize, Default)]
#[serde(default)]
struct PlexItem {
    #[serde(rename = "historyKey", deserialize_with = "lenient")]
    history_key: Option<String>,
    #[serde(rename = "ratingKey", deserialize_with = "lenient")]
    rating_key: Option<String>,
    #[serde(rename = "type", deserialize_with = "lenient")]
    kind: Option<String>,
    #[serde(deserialize_with = "lenient")]
    title: Option<String>,
    #[serde(rename = "grandparentTitle", deserialize_with = "lenient")]
    grandparent_title: Option<String>,
    #[serde(rename = "originalTitle", deserialize_with = "lenient")]
    original_title: Option<String>,
    #[serde(rename = "parentIndex", deserialize_with = "lenient_num")]
    parent_index: Option<i64>,
    #[serde(deserialize_with = "lenient_num")]
    index: Option<i64>,
    #[serde(deserialize_with = "lenient_num")]
    year: Option<i64>,
    #[serde(rename = "originallyAvailableAt", deserialize_with = "lenient")]
    originally_available_at: Option<String>,
    #[serde(deserialize_with = "lenient_num")]
    duration: Option<i64>,
    #[serde(rename = "viewedAt", deserialize_with = "lenient_num")]
    viewed_at: Option<i64>,
    #[serde(rename = "accountID", deserialize_with = "lenient")]
    account_id: Option<String>,
}

impl PlexItem {
    fn desc(&self) -> ItemDesc {
        let kind = match self.kind.as_deref() {
            Some("episode") => Some(ItemKind::Episode),
            Some("movie") => Some(ItemKind::Movie),
            Some("track") => Some(ItemKind::Track),
            _ => Some(ItemKind::Video),
        };
        let year = self.year.or_else(|| {
            self.originally_available_at
                .as_deref()
                .and_then(|d| d.get(..4)?.parse().ok())
        });
        ItemDesc {
            kind,
            title: self.title.clone(),
            show: self.grandparent_title.clone(),
            season: self.parent_index,
            episode: self.index,
            episode_end: None,
            year: year.filter(|_| kind != Some(ItemKind::Episode)),
            length_ms: self.duration,
            artist: self
                .grandparent_title
                .clone()
                .or_else(|| self.original_title.clone()),
            track: self.index.filter(|_| kind == Some(ItemKind::Track)),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Container {
    #[serde(rename = "Metadata")]
    metadata: Vec<PlexItem>,
    #[serde(rename = "totalSize", deserialize_with = "lenient_num")]
    total_size: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Answer {
    #[serde(rename = "MediaContainer")]
    container: Container,
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit())
}

/// Read the account's play history, newest first, page by page; each page
/// is turned into plays at once (only a description per item is kept).
pub async fn read_history(
    live: &Live<'_>,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
    now: UtcMillis,
) -> Result<HistoryRead, NetError> {
    let mut library: HashMap<String, Option<ItemDesc>> = HashMap::new();
    let mut shared = items::Interner::default();
    let mut items = Vec::new();
    let mut invalid = 0u64;
    let mut seen = 0usize;
    for page in 0..MAX_PAGES {
        let path = format!(
            "/status/sessions/history/all?sort=viewedAt:desc&X-Plex-Container-Start={}&X-Plex-Container-Size={PAGE}",
            page * PAGE
        );
        let r = net::send(authed(Request::get(live.base, path), live).cap(8 << 20)).await;
        let answer: Answer = match r {
            Ok(r) => r.json()?,
            Err(NetError::Status(401 | 403)) if page == 0 => {
                return Ok(HistoryRead::Unavailable(
                    "this Plex account may not read the server's play history (only the \
                     server owner can); playback is recorded from now on"
                        .into(),
                ));
            }
            Err(e) => return Err(e),
        };
        let Container {
            metadata,
            total_size,
        } = answer.container;
        let count = metadata.len();
        seen += count;
        let rows: Vec<PlexItem> = metadata
            .into_iter()
            .take(PAGE)
            .filter(|m| mine(m.account_id.clone(), live.user_id))
            .collect();
        // Item lengths (and details) of this page's new items.
        let mut keys: Vec<String> = rows
            .iter()
            .filter_map(|m| m.rating_key.clone())
            .filter(|k| digits(k) && !library.contains_key(k))
            .collect();
        keys.sort();
        keys.dedup();
        for chunk in keys.chunks(50) {
            let path = format!("/library/metadata/{}", chunk.join(","));
            match net::send(authed(Request::get(live.base, path), live).cap(8 << 20)).await {
                Ok(r) => {
                    if let Ok(a) = r.json::<Answer>() {
                        for m in a.container.metadata.into_iter().take(100) {
                            if let Some(k) = m.rating_key.clone() {
                                library.insert(k, Some(m.desc()));
                            }
                        }
                    }
                }
                Err(e @ (NetError::Status(401 | 403) | NetError::Timeout | NetError::Connect)) => {
                    return Err(e);
                }
                // A deleted item (404): its plays have no known length.
                Err(_) => {}
            }
            for k in chunk {
                library.entry(k.clone()).or_insert(None);
            }
        }
        for m in &rows {
            let parsed = (|| {
                let history_id = m
                    .history_key
                    .as_deref()
                    .and_then(|k| k.rsplit('/').next())
                    .filter(|k| digits(k))?;
                let viewed = m.viewed_at?.checked_mul(1000)?;
                let lib = m
                    .rating_key
                    .as_ref()
                    .and_then(|k| library.get(k).cloned().flatten());
                let mut desc = lib.unwrap_or_else(|| m.desc());
                if desc.length_ms.is_none() {
                    desc.length_ms = m.duration;
                }
                let length = desc
                    .length_ms
                    .filter(|l| *l >= 30_000 && *l <= 86_400_000)?;
                let start = viewed - length;
                if start < 946_684_800_000 || viewed > now + 86_400_000 {
                    return None;
                }
                let (subject, metadata) = shared.share(items::media_item(&desc)?, None);
                Some(MirrorItem {
                    external_id: format!("plex:{history_id}:{viewed}"),
                    subject,
                    kind: ActivityKind::MediaPlayback,
                    start_ms: start,
                    end_ms: viewed,
                    start_tz_offset_min: tz_at(start),
                    end_tz_offset_min: tz_at(viewed),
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
        let total = total_size.unwrap_or(0).max(0) as usize;
        if count < PAGE || (total > 0 && seen >= total) {
            break;
        }
    }
    Ok(HistoryRead::Items {
        items,
        invalid,
        note: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sessions_are_filtered_to_the_account() {
        let v = json!({"MediaContainer": {"size": 3, "Metadata": [
            {"sessionKey": "7", "type": "episode", "title": "Pilot", "grandparentTitle": "Show",
             "parentIndex": 1, "index": 2, "duration": 1300000,
             "User": {"id": "1", "title": "owner"},
             "Player": {"title": "Living Room", "product": "Plex for Android (TV)", "state": "paused"}},
            {"sessionKey": "8", "type": "movie", "title": "Film", "year": 2019,
             "User": {"id": "555"}, "Player": {"state": "playing"}},
            {"sessionKey": "9", "type": "movie", "title": "Theirs", "year": 2019,
             "User": {"id": "999"}, "Player": {"state": "playing"}},
            {"type": "movie", "title": "No key", "User": {"id": "1"}}
        ]}});
        let got = sessions_of(&v, "555");
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].item.display_name(), "Show S01E02");
        assert!(!got[0].playing);
        assert_eq!(
            got[0].device.as_deref(),
            Some("Living Room (Plex for Android (TV))")
        );
        assert_eq!(got[1].item.display_name(), "Film (2019)");
        assert!(got[1].playing);
    }

    #[test]
    fn notifications_and_tokens() {
        let v = json!({"NotificationContainer": {"type": "playing", "size": 1,
            "PlaySessionStateNotification": [{"sessionKey": "7", "state": "playing", "viewOffset": 5}]}});
        assert_eq!(
            notification_states(&v),
            [("7".to_owned(), "playing".to_owned())]
        );
        let other = json!({"NotificationContainer": {"type": "timeline"}});
        assert!(notification_states(&other).is_empty());
        assert!(check_token("abcDEF123-_x"));
        assert!(!check_token("short"));
        assert!(!check_token("has space in it"));
        assert!(!check_token(&"a".repeat(300)));
        assert_eq!(
            auth_url("https://app.plex.tv/auth#?", "c1", "ABCD"),
            "https://app.plex.tv/auth#?clientID=2logit-c1&code=ABCD&context%5Bdevice%5D%5Bproduct%5D=2LogIt"
        );
    }
}
