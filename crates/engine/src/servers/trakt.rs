//! Read-only Trakt watch history. Direct playback providers still supply
//! measured sessions; Trakt supplies estimates for imported watches.

use serde_json::Value;
use twologit_core::secret::SecretString;
use twologit_core::{ActivityKind, Confidence, TrackingMethod, TzOffsetMin, UtcMillis};
use twologit_storage::imports::MirrorItem;

use crate::imports::parse::parse_utc;

use super::items::{self, Interner, ItemDesc, ItemKind};
use super::net::{self, BaseUrl, NetError, Request};

const API_URL: &str = "https://api.trakt.tv";
const PAGE_SIZE: usize = 50;
const DAY_MS: i64 = 86_400_000;

pub struct HistoryPage {
    pub items: Vec<MirrorItem>,
    pub invalid: usize,
    pub next_page: Option<u32>,
}

/// Trakt client IDs are opaque. Accept visible ASCII for the HTTP header,
/// and percent-encode the same value when used in an authorization URL.
pub(super) fn valid_client_id(client_id: &str) -> bool {
    (1..=256).contains(&client_id.len()) && client_id.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Fetch one bounded page. The caller owns sync scheduling and persistence.
pub async fn watch_history(
    client_id: &str,
    access_token: &SecretString,
    page: u32,
    now: UtcMillis,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
) -> Result<HistoryPage, NetError> {
    let token = access_token.expose();
    if page == 0
        || !valid_client_id(client_id)
        || token.is_empty()
        || token.len() > 8192
        || !token.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(NetError::Policy("invalid Trakt history request".into()));
    }

    let api = BaseUrl::parse(API_URL)?;
    let path = format!("/sync/history?extended=full&page={page}&limit={PAGE_SIZE}");
    let request = Request::get(&api, path)
        .header("User-Agent", concat!("2LogIt/", env!("CARGO_PKG_VERSION")))
        .header("Content-Type", "application/json")
        .header("trakt-api-version", "2")
        .header("trakt-api-key", client_id)
        .header("Authorization", format!("Bearer {token}"))
        .cap(4 * 1024 * 1024);
    let response = net::send(request).await?;
    let total_pages = response
        .header("x-pagination-page-count")
        .and_then(|value| value.parse::<u32>().ok());
    parse_history_page(response.json()?, page, total_pages, now, tz_at)
}

fn parse_history_page(
    rows: Vec<Value>,
    page: u32,
    total_pages: Option<u32>,
    now: UtcMillis,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
) -> Result<HistoryPage, NetError> {
    if rows.len() > PAGE_SIZE {
        return Err(NetError::Protocol("oversized Trakt history page".into()));
    }
    let more = !rows.is_empty() && total_pages.map_or(rows.len() == PAGE_SIZE, |last| page < last);
    let mut result = HistoryPage {
        items: Vec::with_capacity(rows.len()),
        invalid: 0,
        next_page: more.then(|| page.checked_add(1)).flatten(),
    };
    let mut shared = Interner::default();
    for row in &rows {
        if let Some(item) = history_item(row, now, tz_at, &mut shared) {
            result.items.push(item);
        } else {
            result.invalid += 1;
        }
    }
    Ok(result)
}

fn history_item(
    row: &Value,
    now: UtcMillis,
    tz_at: fn(UtcMillis) -> TzOffsetMin,
    shared: &mut Interner,
) -> Option<MirrorItem> {
    let id = row.get("id")?.as_u64().filter(|&id| id > 0)?;
    let end_ms = parse_utc(row.get("watched_at")?.as_str()?)?;
    let (media, mut description) = match row.get("type")?.as_str()? {
        "movie" => {
            let movie = row.get("movie")?;
            (
                movie,
                ItemDesc {
                    kind: Some(ItemKind::Movie),
                    title: items::s(movie, "title"),
                    year: items::n(movie, "year"),
                    ..ItemDesc::default()
                },
            )
        }
        "episode" => {
            let episode = row.get("episode")?;
            let show = row.get("show")?;
            let season = episode
                .get("season")?
                .as_i64()
                .filter(|season| (0..=1000).contains(season))?;
            let number = episode
                .get("number")?
                .as_i64()
                .filter(|number| (0..=100_000).contains(number))?;
            (
                episode,
                ItemDesc {
                    kind: Some(ItemKind::Episode),
                    show: items::s(show, "title"),
                    season: Some(season),
                    episode: Some(number),
                    ..ItemDesc::default()
                },
            )
        }
        _ => return None,
    };

    let runtime = media.get("runtime")?.as_i64()?;
    if !(1..=1440).contains(&runtime) {
        return None;
    }
    let length_ms = runtime * 60_000;
    let start_ms = end_ms.checked_sub(length_ms)?;
    if start_ms < 0 || end_ms > now.saturating_add(DAY_MS) {
        return None;
    }
    description.length_ms = Some(length_ms);
    let (subject, metadata) = shared.share(items::media_item(&description)?, None);
    Some(MirrorItem {
        external_id: format!("trakt:{id}"),
        subject,
        kind: ActivityKind::MediaPlayback,
        start_ms,
        end_ms,
        start_tz_offset_min: tz_at(start_ms),
        end_tz_offset_min: tz_at(end_ms),
        tracking: TrackingMethod::ImportedEstimated,
        confidence: Confidence::Estimated,
        metadata,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use twologit_core::SubjectKind;

    #[test]
    fn history_keeps_repeat_watches_and_uses_episode_runtime() {
        let movie = |id| {
            json!({
                "id": id, "type": "movie", "watched_at": "2026-06-11T22:00:00.000Z",
                "movie": { "title": "Example Film", "year": 2025, "runtime": 108 }
            })
        };
        let episode = json!({
            "id": 43, "type": "episode", "watched_at": "2026-06-11T20:00:00.000Z",
            "episode": { "season": 1, "number": 2, "runtime": 25 },
            "show": { "title": "Example Series", "runtime": 55 }
        });
        let now = parse_utc("2026-06-12T00:00:00Z").unwrap();
        let result =
            parse_history_page(vec![movie(41), movie(42), episode], 1, Some(2), now, |_| 0)
                .unwrap();
        assert_eq!(result.invalid, 0);
        assert_eq!(result.next_page, Some(2));
        assert_eq!(result.items[0].subject.kind, SubjectKind::Movie);
        assert_eq!(result.items[2].subject.kind, SubjectKind::TvEpisode);
        assert_eq!(result.items[0].external_id, "trakt:41");
        assert_eq!(result.items[1].external_id, "trakt:42");
        assert_eq!(
            result.items[2].end_ms - result.items[2].start_ms,
            25 * 60_000
        );
        assert_eq!(result.items[2].confidence, Confidence::Estimated);
    }

    #[test]
    fn missing_lengths_and_malformed_items_are_counted_without_stopping_pagination() {
        let rows = vec![
            json!({"id": 1, "type": "movie", "watched_at": "2026-06-11T22:00:00Z",
                "movie": {"title": "Unknown Runtime", "runtime": null}}),
            json!({"id": 2, "type": "episode", "watched_at": "bad time"}),
        ];
        let result = parse_history_page(rows, 2, Some(3), i64::MAX, |_| 0).unwrap();
        assert!(result.items.is_empty());
        assert_eq!(result.invalid, 2);
        assert_eq!(result.next_page, Some(3));
        let empty = parse_history_page(vec![], 3, Some(5), i64::MAX, |_| 0).unwrap();
        assert_eq!(empty.next_page, None);
    }
}
