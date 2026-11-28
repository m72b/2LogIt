//! From one decoded history entry to a play / view (pure functions).
//!
//! Only these facts are kept: title (track / episode / chapter / video),
//! artist / show / audiobook / channel name, album, the time and the played
//! milliseconds, and the Spotify catalogue id of a track. Everything else in
//! the files (IP address, country, platform, user agent, offline timestamp,
//! user name, URLs, ...) is not even decoded (see [`RawEntry`]). YouTube
//! URLs are read only to find the video id, which is hashed into the
//! external id and dropped.

use sha2::{Digest, Sha256};
use twologit_core::query::ImportKind;
use twologit_core::{Confidence, MetaKey, TrackingMethod, UtcMillis};

use super::json::{LBool, LList, LNum, LStr};
use crate::media::classify::{self, MediaItem};

/// Plays shorter than this are not imported (same rule as live tracking).
pub const MIN_PLAY_MS: i64 = 30_000;
/// Plays longer than this are implausible (skipped).
const MAX_PLAY_MS: i64 = 24 * 3_600_000;
/// Account-data end times are whole minutes: the play is placed in the
/// middle of that minute.
const MINUTE_CENTER_MS: i64 = 30_000;

/// The fields read from any of the three formats. Fields not listed are
/// skipped by the decoder without being stored.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct RawEntry {
    // Spotify extended streaming history.
    pub ts: LStr,
    pub ms_played: LNum,
    pub master_metadata_track_name: LStr,
    pub master_metadata_album_artist_name: LStr,
    pub master_metadata_album_album_name: LStr,
    pub spotify_track_uri: LStr,
    pub episode_name: LStr,
    pub episode_show_name: LStr,
    pub spotify_episode_uri: LStr,
    pub audiobook_title: LStr,
    pub audiobook_uri: LStr,
    pub audiobook_chapter_title: LStr,
    pub audiobook_chapter_uri: LStr,
    pub incognito_mode: LBool,
    // Spotify account data.
    #[serde(rename = "endTime")]
    pub end_time: LStr,
    #[serde(rename = "msPlayed")]
    pub ms_played_short: LNum,
    #[serde(rename = "artistName")]
    pub artist_name: LStr,
    #[serde(rename = "trackName")]
    pub track_name: LStr,
    #[serde(rename = "podcastName")]
    pub podcast_name: LStr,
    #[serde(rename = "episodeName")]
    pub episode_name_short: LStr,
    // Google Takeout watch history.
    pub header: LStr,
    pub title: LStr,
    #[serde(rename = "titleUrl")]
    pub title_url: LStr,
    pub subtitles: LList<Named>,
    pub time: LStr,
    pub details: LList<Named>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
pub struct Named {
    pub name: LStr,
}

/// Which format an entry is in.
pub fn entry_kind(e: &RawEntry) -> Option<ImportKind> {
    if e.ts.0.is_some() {
        Some(ImportKind::SpotifyExtended)
    } else if e.end_time.0.is_some() {
        Some(ImportKind::SpotifyAccount)
    } else if e.time.0.is_some() || e.header.0.is_some() || e.title_url.0.is_some() {
        Some(ImportKind::Youtube)
    } else {
        None
    }
}

/// Why an entry was not imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    Short,
    Private,
    Ads,
    Removed,
    Other,
}

/// A play (Spotify).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Play {
    pub external_id: String,
    pub item: MediaItem,
    pub start_ms: UtcMillis,
    pub end_ms: UtcMillis,
    pub tracking: TrackingMethod,
    pub confidence: Confidence,
}

/// A view (YouTube).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct View {
    pub external_id: String,
    pub item: MediaItem,
    pub viewed_ms: UtcMillis,
    pub channel: Option<String>,
}

/// Plausible times: 2000-01-01 ..= one day after `now`.
fn plausible(t: i64, now: UtcMillis) -> bool {
    (946_684_800_000..=now + 86_400_000).contains(&t)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn digits(s: &str) -> Option<i64> {
    (!s.is_empty() && s.len() <= 9 && s.bytes().all(|b| b.is_ascii_digit()))
        .then(|| s.parse().ok())
        .flatten()
}

/// `YYYY-MM-DDTHH:MM:SS[.fff][Z|+hh:mm|-hh:mm]` (RFC 3339) or
/// `YYYY-MM-DD HH:MM[:SS]` (UTC) -> UTC epoch milliseconds.
pub fn parse_utc(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.len() < 16 || !s.is_ascii() {
        return None;
    }
    let (date, rest) = (&s[..10], &s[10..]);
    let sep = rest.as_bytes()[0];
    if sep != b'T' && sep != b' ' && sep != b't' {
        return None;
    }
    let rest = &rest[1..];
    let b = date.as_bytes();
    if b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let (y, mo, d) = (
        digits(&date[..4])?,
        digits(&date[5..7])?,
        digits(&date[8..10])?,
    );
    // Time and zone.
    let zone_at = rest
        .find(['Z', 'z', '+'])
        .or_else(|| rest.get(1..).and_then(|r| r.find('-')).map(|i| i + 1));
    let (clock, zone) = match zone_at {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    let (hms, frac) = match clock.split_once('.') {
        Some((a, f)) => (a, Some(f)),
        None => (clock, None),
    };
    let mut parts = hms.split(':');
    let h = digits(parts.next()?)?;
    let mi = digits(parts.next()?)?;
    let sec = match parts.next() {
        Some(p) => digits(p)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    let ms = match frac {
        Some(f) if !f.is_empty() && f.len() <= 9 && f.bytes().all(|b| b.is_ascii_digit()) => {
            let f3: String = f.chars().chain("000".chars()).take(3).collect();
            f3.parse::<i64>().ok()?
        }
        Some(_) => return None,
        None => 0,
    };
    let offset_min = match zone {
        "" | "Z" | "z" => 0,
        z => {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let (zh, zm) = z[1..].split_once(':')?;
            let (zh, zm) = (digits(zh)?, digits(zm)?);
            if zh > 14 || zm > 59 {
                return None;
            }
            sign * (zh * 60 + zm)
        }
    };
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let month_days = match mo {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=12).contains(&mo) || !(1..=month_days).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    Some(((days * 86_400 + h * 3600 + mi * 60 + sec) - offset_min * 60) * 1000 + ms)
}

/// First 32 hex digits of SHA-256 over the parts.
fn hash_id(prefix: &str, parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    let digest = h.finalize();
    let mut out = String::with_capacity(prefix.len() + 32);
    out.push_str(prefix);
    for b in &digest[..16] {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn text(f: &LStr) -> Option<&str> {
    f.0.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// A Spotify catalogue id `spotify:<kind>:<22 base62>`, if well formed.
fn spotify_uri(f: &LStr, kind: &str) -> Option<String> {
    let s = text(f)?;
    let id = s
        .strip_prefix("spotify:")?
        .strip_prefix(kind)?
        .strip_prefix(':')?;
    (id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| s.to_owned())
}

fn with_meta(mut item: MediaItem, key: MetaKey, value: Option<String>) -> MediaItem {
    if let Some(v) = value.filter(|v| !v.is_empty()) {
        let _ = item.metadata.insert(key, v);
    }
    item
}

/// A Spotify extended-history entry. `video`: it came from a
/// `Streaming_History_Video_*` file.
pub fn spotify_extended(e: &RawEntry, video: bool, now: UtcMillis) -> Result<Play, Skip> {
    let ts = text(&e.ts).ok_or(Skip::Other)?;
    let end = parse_utc(ts)
        .filter(|t| plausible(*t, now))
        .ok_or(Skip::Other)?;
    if e.incognito_mode.0 == Some(true) {
        return Err(Skip::Private);
    }
    let ms = e.ms_played.0.ok_or(Skip::Other)?;
    if !(0..=MAX_PLAY_MS).contains(&ms) {
        return Err(Skip::Other);
    }
    if ms < MIN_PLAY_MS {
        return Err(Skip::Short);
    }
    let start = end - ms;
    let (item, identity) = if let Some(track) = text(&e.master_metadata_track_name) {
        let artist = text(&e.master_metadata_album_artist_name).unwrap_or("");
        let uri = spotify_uri(&e.spotify_track_uri, "track");
        let item = if video {
            classify::video_item(track, None)
        } else {
            classify::music_item(track, artist, None, None).map(|i| {
                let album = text(&e.master_metadata_album_album_name).map(classify::clean_text);
                let i = with_meta(i, MetaKey::Album, album);
                with_meta(i, MetaKey::StoreId, uri.clone())
            })
        };
        (
            item,
            uri.unwrap_or_else(|| format!("{artist}\u{1f}{track}")),
        )
    } else if let Some(episode) = text(&e.episode_name) {
        let show = text(&e.episode_show_name).unwrap_or("");
        let item = if video {
            classify::video_item(episode, None)
        } else {
            classify::podcast_episode_item(show, episode)
        };
        let uri = spotify_uri(&e.spotify_episode_uri, "episode");
        (
            item,
            uri.unwrap_or_else(|| format!("{show}\u{1f}{episode}")),
        )
    } else if let Some(book) = text(&e.audiobook_title) {
        let chapter = text(&e.audiobook_chapter_title);
        let uri = spotify_uri(&e.audiobook_chapter_uri, "chapter")
            .or_else(|| spotify_uri(&e.audiobook_uri, "audiobook"));
        (
            classify::audiobook_item(book, chapter),
            uri.unwrap_or_else(|| format!("{book}\u{1f}{}", chapter.unwrap_or(""))),
        )
    } else {
        return Err(Skip::Removed);
    };
    let item = item.ok_or(Skip::Other)?;
    Ok(Play {
        external_id: hash_id("sx:", &[&end.to_string(), &identity, &ms.to_string()]),
        item,
        start_ms: start,
        end_ms: end,
        tracking: TrackingMethod::ImportedExact,
        confidence: Confidence::High,
    })
}

/// A Spotify account-data entry (`endTime` is UTC, to the minute).
pub fn spotify_account(e: &RawEntry, now: UtcMillis) -> Result<Play, Skip> {
    let raw_end = text(&e.end_time).ok_or(Skip::Other)?;
    let end = parse_utc(raw_end)
        .filter(|t| plausible(*t, now))
        .ok_or(Skip::Other)?
        + MINUTE_CENTER_MS;
    let ms = e.ms_played_short.0.ok_or(Skip::Other)?;
    if !(0..=MAX_PLAY_MS).contains(&ms) {
        return Err(Skip::Other);
    }
    if ms < MIN_PLAY_MS {
        return Err(Skip::Short);
    }
    let (item, a, b) = if let Some(episode) = text(&e.episode_name_short) {
        let show = text(&e.podcast_name).unwrap_or("");
        (classify::podcast_episode_item(show, episode), show, episode)
    } else if let Some(track) = text(&e.track_name) {
        let artist = text(&e.artist_name).unwrap_or("");
        (
            classify::music_item(track, artist, None, None),
            artist,
            track,
        )
    } else {
        return Err(Skip::Removed);
    };
    let item = item.ok_or(Skip::Other)?;
    Ok(Play {
        external_id: hash_id("sa:", &[&end.to_string(), a, b, &ms.to_string()]),
        item,
        start_ms: end - ms,
        end_ms: end,
        tracking: TrackingMethod::ImportedEstimated,
        confidence: Confidence::Estimated,
    })
}

/// The 11-character video id of a YouTube watch URL (in memory only).
fn video_id(url: &str) -> Option<&str> {
    let lower_ok = url.starts_with("https://") || url.starts_with("http://");
    if !lower_ok {
        return None;
    }
    let host_end = url.get(8..)?.find('/').map(|i| i + 8)?;
    let host = &url[..host_end];
    let rest = &url[host_end..];
    let id = if host.ends_with("youtube.com") {
        let q = rest.strip_prefix("/watch?")?;
        q.split('&').find_map(|kv| kv.strip_prefix("v="))?
    } else if host.ends_with("youtu.be") {
        rest.strip_prefix('/')?
    } else {
        return None;
    };
    let id = id.get(..11)?;
    id.bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        .then_some(id)
}

const WATCHED: &str = "Watched ";
const TOPIC: &str = " - Topic";

/// A Takeout watch-history entry.
pub fn youtube(e: &RawEntry, now: UtcMillis) -> Result<View, Skip> {
    if e.details.0.iter().any(|d| {
        d.name
            .0
            .as_deref()
            .is_some_and(|n| n.contains("Google Ads"))
    }) {
        return Err(Skip::Ads);
    }
    let time = text(&e.time).ok_or(Skip::Other)?;
    let at = parse_utc(time)
        .filter(|t| plausible(*t, now))
        .ok_or(Skip::Other)?;
    let Some(title) = text(&e.title) else {
        return Err(Skip::Removed);
    };
    let Some(url) = text(&e.title_url) else {
        return Err(Skip::Removed);
    };
    let Some(id) = video_id(url) else {
        // Searches, visited pages, posts: not a watch.
        return Err(Skip::Other);
    };
    // English prefix; other languages keep the full title.
    let title = title.strip_prefix(WATCHED).unwrap_or(title).trim();
    if title.is_empty() || twologit_core::activity::looks_like_url_or_path(title) {
        // A removed / private video is listed with its URL as the title.
        return Err(Skip::Removed);
    }
    let channel = e
        .subtitles
        .0
        .first()
        .and_then(|s| text(&s.name))
        .map(classify::clean_text)
        .map(|c| c.chars().take(100).collect::<String>())
        .filter(|c| !c.is_empty() && !twologit_core::activity::looks_like_url_or_path(c));
    let music = text(&e.header) == Some("YouTube Music")
        && channel.as_deref().is_some_and(|c| c.ends_with(TOPIC));
    let item = if music {
        let artist = channel
            .as_deref()
            .and_then(|c| c.strip_suffix(TOPIC))
            .unwrap_or("");
        classify::music_item(title, artist, None, None)
    } else {
        classify::video_item(title, None)
    };
    let item = item.ok_or(Skip::Other)?;
    Ok(View {
        external_id: hash_id("yt:", &[id, &at.to_string()]),
        item,
        viewed_ms: at,
        channel,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use twologit_core::SubjectKind;

    fn s(v: &str) -> LStr {
        LStr(Some(v.into()))
    }

    const NOW: i64 = 1_800_000_000_000;

    #[test]
    fn timestamps() {
        assert_eq!(parse_utc("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc("2024-02-29T12:00:00Z"), Some(1_709_208_000_000));
        assert_eq!(
            parse_utc("2024-02-29T12:00:00.250Z"),
            Some(1_709_208_000_250)
        );
        assert_eq!(
            parse_utc("2024-02-29T13:00:00+01:00"),
            Some(1_709_208_000_000)
        );
        assert_eq!(
            parse_utc("2024-02-29T07:00:00-05:00"),
            Some(1_709_208_000_000)
        );
        assert_eq!(parse_utc("2024-02-29 12:00"), Some(1_709_208_000_000));
        assert_eq!(parse_utc("2024-02-29 12:00:05"), Some(1_709_208_005_000));
        for bad in [
            "",
            "2024-13-01T00:00:00Z",
            "2024-02-29T25:00:00Z",
            "yesterday",
            "2024-02-29T12:00:00.x",
            "2024-02-29T12:00:00+99:00",
            "2024-02-29\u{2013}12:00",
            "2024/02/29 12:00",
            "2023-02-29T12:00:00Z",
            "2024-02-31T12:00:00Z",
            "2024-04-31 10:00",
        ] {
            assert_eq!(parse_utc(bad), None, "{bad}");
        }
    }

    #[test]
    fn spotify_extended_entries() {
        let e = RawEntry {
            ts: s("2024-02-29T12:00:00Z"),
            ms_played: LNum(Some(200_000)),
            master_metadata_track_name: s("Song"),
            master_metadata_album_artist_name: s("Band"),
            master_metadata_album_album_name: s("Album"),
            spotify_track_uri: s("spotify:track:4uLU6hMCjMI75M1A2tKUQC"),
            ..RawEntry::default()
        };
        assert_eq!(entry_kind(&e), Some(ImportKind::SpotifyExtended));
        let p = spotify_extended(&e, false, NOW).unwrap();
        assert_eq!(p.item.subject.canonical_key, "band|song", "7a's music key");
        assert_eq!(
            p.item.subject.parent.as_ref().unwrap().kind,
            SubjectKind::Artist
        );
        assert_eq!(p.end_ms - p.start_ms, 200_000);
        assert!(p.external_id.starts_with("sx:") && p.external_id.len() == 35);
        assert_eq!(
            p.item.metadata.get(MetaKey::Album),
            Some(&"Album".to_owned().into())
        );
        assert_eq!(
            spotify_extended(&e, false, NOW).unwrap().external_id,
            p.external_id,
            "stable"
        );
        let short = RawEntry {
            ms_played: LNum(Some(29_999)),
            ..RawEntry {
                ts: s("2024-02-29T12:00:00Z"),
                master_metadata_track_name: s("Song"),
                ..RawEntry::default()
            }
        };
        assert_eq!(spotify_extended(&short, false, NOW), Err(Skip::Short));
        let private = RawEntry {
            incognito_mode: LBool(Some(true)),
            ms_played: LNum(Some(100_000)),
            ts: s("2024-02-29T12:00:00Z"),
            master_metadata_track_name: s("Song"),
            ..RawEntry::default()
        };
        assert_eq!(spotify_extended(&private, false, NOW), Err(Skip::Private));
        let podcast = RawEntry {
            ts: s("2024-02-29T12:00:00Z"),
            ms_played: LNum(Some(1_000_000)),
            episode_name: s("Ep 1"),
            episode_show_name: s("The Pod"),
            ..RawEntry::default()
        };
        let p = spotify_extended(&podcast, false, NOW).unwrap();
        assert_eq!(p.item.subject.kind, SubjectKind::PodcastEpisode);
        assert_eq!(p.item.subject.canonical_key, "the pod|ep 1");
        assert_eq!(
            p.item.subject.parent.as_ref().unwrap().kind,
            SubjectKind::Podcast
        );
        let p = spotify_extended(&podcast, true, NOW).unwrap();
        assert_eq!(p.item.subject.kind, SubjectKind::Video);
        let book = RawEntry {
            ts: s("2024-02-29T12:00:00Z"),
            ms_played: LNum(Some(1_000_000)),
            audiobook_title: s("A Book"),
            audiobook_chapter_title: s("Chapter 3"),
            ..RawEntry::default()
        };
        let p = spotify_extended(&book, false, NOW).unwrap();
        assert_eq!(p.item.subject.kind, SubjectKind::Audiobook);
        assert_eq!(
            p.item.metadata.get(MetaKey::ChapterTitle),
            Some(&"Chapter 3".to_owned().into())
        );
        // No title at all (an unavailable item); a future time; huge ms.
        let none = RawEntry {
            ts: s("2024-02-29T12:00:00Z"),
            ms_played: LNum(Some(100_000)),
            ..RawEntry::default()
        };
        assert_eq!(spotify_extended(&none, false, NOW), Err(Skip::Removed));
        let future = RawEntry {
            ts: s("2099-01-01T00:00:00Z"),
            ..book
        };
        assert_eq!(spotify_extended(&future, false, NOW), Err(Skip::Other));
        // A URL as a title never becomes a subject.
        let url = RawEntry {
            ts: s("2024-02-29T12:00:00Z"),
            ms_played: LNum(Some(100_000)),
            master_metadata_track_name: s("https://evil.example/x?y=1"),
            ..RawEntry::default()
        };
        assert_eq!(spotify_extended(&url, false, NOW), Err(Skip::Other));
    }

    #[test]
    fn spotify_account_entries() {
        let e = RawEntry {
            end_time: s("2024-02-29 12:00"),
            ms_played_short: LNum(Some(120_000)),
            artist_name: s("Band"),
            track_name: s("Song"),
            ..RawEntry::default()
        };
        assert_eq!(entry_kind(&e), Some(ImportKind::SpotifyAccount));
        let p = spotify_account(&e, NOW).unwrap();
        assert_eq!(p.end_ms, 1_709_208_030_000, "middle of the minute");
        assert_eq!(p.item.subject.canonical_key, "band|song");
        assert_eq!(p.confidence, Confidence::Estimated);
        assert!(p.external_id.starts_with("sa:"));
        let pod = RawEntry {
            end_time: s("2024-02-29 12:00"),
            ms_played_short: LNum(Some(120_000)),
            podcast_name: s("The Pod"),
            episode_name_short: s("Ep 1"),
            ..RawEntry::default()
        };
        assert_eq!(
            spotify_account(&pod, NOW).unwrap().item.subject.kind,
            SubjectKind::PodcastEpisode
        );
        let short = RawEntry {
            ms_played_short: LNum(Some(5)),
            ..e
        };
        assert_eq!(spotify_account(&short, NOW), Err(Skip::Short));
    }

    fn yt(title: &str, url: Option<&str>, header: &str, channel: Option<&str>) -> RawEntry {
        RawEntry {
            header: s(header),
            title: s(title),
            title_url: LStr(url.map(Into::into)),
            time: s("2024-02-29T12:00:00.123Z"),
            subtitles: LList(channel.map(|c| Named { name: s(c) }).into_iter().collect()),
            ..RawEntry::default()
        }
    }

    #[test]
    fn youtube_entries() {
        let e = yt(
            "Watched My Trip Vlog",
            Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            "YouTube",
            Some("Some Channel"),
        );
        assert_eq!(entry_kind(&e), Some(ImportKind::Youtube));
        let v = youtube(&e, NOW).unwrap();
        assert_eq!(
            v.item.subject.canonical_key, "my trip vlog",
            "7a's video key"
        );
        assert_eq!(v.channel.as_deref(), Some("Some Channel"));
        assert_eq!(v.viewed_ms, 1_709_208_000_123);
        assert!(v.external_id.starts_with("yt:"));
        assert!(!v.external_id.contains("dQw4w9WgXcQ"), "only a hash");
        // The id hashes the parsed time: another way of writing the same
        // instant gives the same id.
        let mut same = e;
        same.time = s("2024-02-29T13:00:00.123+01:00");
        assert_eq!(youtube(&same, NOW).unwrap().external_id, v.external_id);
        // YouTube Music "- Topic" channels are music.
        let m = youtube(
            &yt(
                "Watched Song",
                Some("https://music.youtube.com/watch?v=dQw4w9WgXcQ&list=x"),
                "YouTube Music",
                Some("Band - Topic"),
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(m.item.subject.kind, SubjectKind::MusicTrack);
        assert_eq!(m.item.subject.canonical_key, "band|song");
        // YouTube Music without a Topic channel stays a video.
        let m = youtube(
            &yt(
                "Watched Official Video",
                Some("https://music.youtube.com/watch?v=dQw4w9WgXcQ"),
                "YouTube Music",
                Some("BandVEVO"),
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(m.item.subject.kind, SubjectKind::Video);
        // Localised prefix: the full title is kept.
        let l = youtube(
            &yt(
                "Angesehen: Ein Video",
                Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
                "YouTube",
                None,
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(l.item.subject.detected_name, "Angesehen: Ein Video");
        // Removed videos, ads, searches.
        assert_eq!(
            youtube(
                &yt(
                    "Watched a video that has been removed",
                    None,
                    "YouTube",
                    None
                ),
                NOW
            ),
            Err(Skip::Removed)
        );
        assert_eq!(
            youtube(
                &yt(
                    "Watched https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                    Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
                    "YouTube",
                    None
                ),
                NOW
            ),
            Err(Skip::Removed)
        );
        let mut ad = yt(
            "Watched Buy This",
            Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            "YouTube",
            None,
        );
        ad.details = LList(vec![Named {
            name: s("From Google Ads"),
        }]);
        assert_eq!(youtube(&ad, NOW), Err(Skip::Ads));
        assert_eq!(
            youtube(
                &yt(
                    "Searched for cats",
                    Some("https://www.youtube.com/results?search_query=cats"),
                    "YouTube",
                    None
                ),
                NOW
            ),
            Err(Skip::Other)
        );
        // A channel name that looks like an address is dropped.
        let v = youtube(
            &yt(
                "Watched X",
                Some("https://youtu.be/dQw4w9WgXcQ"),
                "YouTube",
                Some("https://evil.example/c"),
            ),
            NOW,
        )
        .unwrap();
        assert_eq!(v.channel, None);
        assert_eq!(video_id("https://evil.example/watch?v=dQw4w9WgXcQ"), None);
        assert_eq!(video_id("https://www.youtube.com/watch?v=short"), None);
    }
}
