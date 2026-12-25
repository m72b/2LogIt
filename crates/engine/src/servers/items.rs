//! What media servers report, mapped to 2LogIt's media items (the same
//! subjects and keys as Windows media tracking, so the same episode or movie
//! seen through Plex and through Windows' media controls is one subject):
//! episodes `<show>|s01e02` under their `tv_show`, movies `<title>|<year>`,
//! tracks `<artist>|<title>` under their `artist`, other videos by title.
//!
//! Everything from a server is untrusted input: numbers are range-checked,
//! names cleaned and checked by the privacy rules (`SubjectRef::validate`,
//! metadata allow-list); anything that fails is dropped.

use serde_json::Value;
use twologit_core::{MetaKey, ProviderMetadata};

use crate::media::classify::{self, MediaItem};

/// Longest device label kept.
const MAX_DEVICE: usize = 100;
/// Longest item length accepted (7 days).
const MAX_LENGTH_MS: u64 = 7 * 86_400_000;

/// What kind of item a server reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    Episode,
    Movie,
    Track,
    Video,
}

/// A server's description of one item (all optional; validated here).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ItemDesc {
    pub kind: Option<ItemKind>,
    pub title: Option<String>,
    pub show: Option<String>,
    pub season: Option<i64>,
    pub episode: Option<i64>,
    pub episode_end: Option<i64>,
    pub year: Option<i64>,
    pub length_ms: Option<i64>,
    pub artist: Option<String>,
    pub track: Option<i64>,
}

fn small(n: Option<i64>, max: i64) -> Option<u32> {
    n.filter(|n| (0..=max).contains(n)).map(|n| n as u32)
}

/// Map a description to a media item (`None` if nothing usable).
pub fn media_item(d: &ItemDesc) -> Option<MediaItem> {
    let title = d.title.as_deref().map(str::trim).unwrap_or("");
    let year = d
        .year
        .filter(|y| (1870..=2999).contains(y))
        .map(|y| y as u16);
    let length = d
        .length_ms
        .filter(|l| *l > 0 && (*l as u64) <= MAX_LENGTH_MS)
        .map(|l| l as u64);
    let item = match d.kind {
        Some(ItemKind::Episode) => {
            let show = d.show.as_deref().map(str::trim).unwrap_or("");
            match (small(d.episode, 100_000), show.is_empty()) {
                (Some(ep), false) => classify::episode_item(
                    show,
                    small(d.season, 1000),
                    ep,
                    small(d.episode_end, 100_000),
                    year,
                    length,
                ),
                _ => None,
            }
        }
        Some(ItemKind::Movie) => classify::movie_item(title, year, length),
        Some(ItemKind::Track) => classify::music_item(
            title,
            d.artist.as_deref().unwrap_or(""),
            small(d.track, 100_000),
            length,
        ),
        _ => None,
    };
    item.or_else(|| classify::video_item(title, length))
}

/// `Name (Client)` (or either alone), cleaned, at most 100 characters, and
/// only if it passes the metadata rules (no address, no path).
pub fn device_label(name: Option<&str>, client: Option<&str>) -> Option<String> {
    let clean = |s: Option<&str>| {
        s.map(|s| {
            s.split(|c: char| c.is_whitespace() || c.is_control())
                .filter(|w| !w.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
        })
        .filter(|s| !s.is_empty())
    };
    let label = match (clean(name), clean(client)) {
        (Some(n), Some(c)) if !n.eq_ignore_ascii_case(&c) => format!("{n} ({c})"),
        (Some(n), _) => n,
        (None, Some(c)) => c,
        (None, None) => return None,
    };
    let label: String = label.chars().take(MAX_DEVICE).collect();
    ProviderMetadata::new()
        .with(MetaKey::MediaDevice, label.as_str())
        .ok()
        .map(|_| label)
}

// ---------------------------------------------------------------- JSON helpers

/// A string field (numbers are accepted and rendered), at most 512 chars.
pub fn s(v: &Value, key: &str) -> Option<String> {
    match v.get(key)? {
        Value::String(s) => Some(s.chars().take(512).collect()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// An integer field (a number or a numeric string).
pub fn n(v: &Value, key: &str) -> Option<i64> {
    match v.get(key)? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

pub fn b(v: &Value, key: &str) -> Option<bool> {
    v.get(key)?.as_bool()
}

/// An array field (empty if missing), at most `max` entries.
pub fn arr<'a>(v: &'a Value, key: &str, max: usize) -> impl Iterator<Item = &'a Value> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or(&[])
        .iter()
        .take(max)
}

/// Shares the subject and metadata of repeated items in a large history
/// (tens of thousands of plays of a few thousand items).
#[derive(Default)]
pub struct Interner {
    subjects: std::collections::HashMap<
        (twologit_core::SubjectKind, String),
        std::sync::Arc<twologit_core::SubjectRef>,
    >,
    metadata: std::collections::HashMap<String, std::sync::Arc<ProviderMetadata>>,
}

impl Interner {
    /// The shared subject of `item`, and its metadata plus `device` (if any).
    pub fn share(
        &mut self,
        item: MediaItem,
        device: Option<String>,
    ) -> (
        std::sync::Arc<twologit_core::SubjectRef>,
        Option<std::sync::Arc<ProviderMetadata>>,
    ) {
        let MediaItem {
            subject, metadata, ..
        } = item;
        let key = (subject.kind, subject.canonical_key.clone());
        let subject = self
            .subjects
            .entry(key)
            .or_insert_with(|| std::sync::Arc::new(subject))
            .clone();
        let mut metadata = metadata;
        if let Some(device) = device {
            let _ = metadata.insert(MetaKey::MediaDevice, device);
        }
        if metadata.is_empty() {
            return (subject, None);
        }
        let json = metadata.to_json_string();
        let shared = self
            .metadata
            .entry(json)
            .or_insert_with(|| std::sync::Arc::new(metadata))
            .clone();
        (subject, Some(shared))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use twologit_core::SubjectKind;

    #[test]
    fn server_items_use_the_windows_media_keys() {
        let ep = media_item(&ItemDesc {
            kind: Some(ItemKind::Episode),
            title: Some("Pilot".into()),
            show: Some("The  Show".into()),
            season: Some(1),
            episode: Some(2),
            length_ms: Some(1_300_000),
            ..ItemDesc::default()
        })
        .unwrap();
        assert_eq!(ep.id(), (SubjectKind::TvEpisode, "the show|s01e02"));
        assert_eq!(ep.display_name(), "The Show S01E02");
        let parent = ep.subject.parent.as_ref().unwrap();
        assert_eq!(parent.canonical_key, "the show");
        let movie = media_item(&ItemDesc {
            kind: Some(ItemKind::Movie),
            title: Some("Some Movie".into()),
            year: Some(2019),
            ..ItemDesc::default()
        })
        .unwrap();
        assert_eq!(movie.id(), (SubjectKind::Movie, "some movie|2019"));
        let track = media_item(&ItemDesc {
            kind: Some(ItemKind::Track),
            title: Some("Song".into()),
            artist: Some("Band".into()),
            ..ItemDesc::default()
        })
        .unwrap();
        assert_eq!(track.id(), (SubjectKind::MusicTrack, "band|song"));
        // An episode without its number falls back to a video by title.
        let v = media_item(&ItemDesc {
            kind: Some(ItemKind::Episode),
            title: Some("Special".into()),
            show: Some("Show".into()),
            ..ItemDesc::default()
        })
        .unwrap();
        assert_eq!(v.id(), (SubjectKind::Video, "special"));
        // Garbage is dropped, numbers out of range ignored.
        assert!(
            media_item(&ItemDesc {
                kind: Some(ItemKind::Movie),
                title: Some("https://evil.example/x?y=1".into()),
                ..ItemDesc::default()
            })
            .is_none()
        );
        let m = media_item(&ItemDesc {
            kind: Some(ItemKind::Movie),
            title: Some("Old".into()),
            year: Some(99_999),
            length_ms: Some(-5),
            ..ItemDesc::default()
        })
        .unwrap();
        assert_eq!(m.id(), (SubjectKind::Movie, "old"));
        assert!(m.metadata.is_empty());
    }

    #[test]
    fn device_labels_are_clean_and_bounded() {
        assert_eq!(
            device_label(Some("Living Room"), Some("Jellyfin Android TV")).as_deref(),
            Some("Living Room (Jellyfin Android TV)")
        );
        assert_eq!(
            device_label(Some("Web"), Some("web")).as_deref(),
            Some("Web")
        );
        assert_eq!(
            device_label(None, Some(" Plex  Web ")).as_deref(),
            Some("Plex Web")
        );
        assert_eq!(device_label(None, None), None);
        assert_eq!(device_label(Some("http://10.0.0.5/x"), None), None);
        assert_eq!(
            device_label(Some(&"x".repeat(300)), None).unwrap().len(),
            100
        );
    }
}
