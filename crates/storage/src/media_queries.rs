//! Read-only media queries (Feature 7a): the daily view and the sessions of
//! one show / movie / video / artist.
//!
//! Storage keeps every `media_playback` span exactly (one span = one
//! stretch of actual playing; paused time is never recorded). The views
//! aggregate on read:
//!
//! * **Groups.** An episode counts for its show, a track for its artist and
//!   a podcast episode for its podcast (the subject's parent); movies,
//!   videos and audiobooks are their own group; an episode or track without
//!   a parent is its own group.
//! * **Views** (YouTube watch history, Feature 8a) have no duration and live
//!   in `media_views`; only [`media_views_daily`] reads them, so no time
//!   total can include them.
//! * **Union across sources and items.** Per group and local day the
//!   playing time is merged before it is summed, so the same playback seen
//!   by Windows' media controls and by a player's command line counts once.
//! * **Local days** use each span's stored start offset; spans crossing
//!   local midnight are split.
//!
//! Excluded spans, excluded items and items whose group is excluded are left
//! out; merged spans are ignored; open spans run until `now`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{Connection, params};
use twologit_core::query::{
    MAX_MEDIA_DAY_ROWS, MediaDaily, MediaDailyQuery, MediaDayRow, MediaSessionRecord,
    MediaSessionsQuery, MediaType, MediaViewDayRow, MediaViewsDaily, MediaViewsDailyQuery, Page,
    check_limit, service_of,
};
use twologit_core::{Confidence, EndReason, SubjectKind, UtcMillis, ValidationError};

use crate::error::{Error, Result};
use crate::game_queries::{MAX_DAILY_RANGE_DAYS, MAX_TIME_MS, civil_date, split_by_local_day};
use crate::queries::{length, offset_param, snapshot, union};

const DAY_MS: i64 = 86_400_000;

/// Effective end used for open spans.
const END: &str = "coalesce(e.end_utc_ms, max(?1, e.last_seen_utc_ms))";

/// The media type of an item or group subject kind.
pub fn media_type_of(kind: SubjectKind) -> MediaType {
    match kind {
        SubjectKind::TvShow | SubjectKind::TvEpisode => MediaType::Show,
        SubjectKind::Movie => MediaType::Movie,
        SubjectKind::MusicTrack | SubjectKind::MusicAlbum | SubjectKind::Artist => MediaType::Music,
        SubjectKind::Podcast | SubjectKind::PodcastEpisode => MediaType::Podcast,
        SubjectKind::Audiobook => MediaType::Audiobook,
        _ => MediaType::Video,
    }
}

/// One `media_playback` span with its item and group.
struct MediaSpan {
    span_id: i64,
    source: String,
    start: i64,
    end: i64,
    tz_min: i64,
    open: bool,
    item_id: i64,
    item_kind: SubjectKind,
    item_name: String,
    group_id: i64,
    group_kind: SubjectKind,
    group_name: String,
    app: Option<String>,
    device: Option<String>,
    meta: Option<String>,
    confidence: String,
    end_reason: Option<String>,
}

fn parse_kind(s: &str) -> Result<SubjectKind> {
    s.parse().map_err(|_| Error::BadStoredValue {
        column: "subjects.kind",
        value: s.to_owned(),
    })
}

/// Media spans overlapping `[from, to)`, optionally of one group or item.
fn media_spans(
    conn: &Connection,
    from: i64,
    to: i64,
    subject_id: Option<i64>,
    now: UtcMillis,
) -> Result<Vec<MediaSpan>> {
    // The group is the item's parent when the item is an episode or track
    // whose parent is a show / artist / album; otherwise the item itself.
    let sql = format!(
        "SELECT e.id, e.source_id, e.start_utc_ms, {END}, e.start_tz_offset_min,
                e.status = 'open',
                s.id, s.kind, coalesce(s.user_name, s.detected_name),
                p.id, p.kind, coalesce(p.user_name, p.detected_name),
                json_extract(a.provider_metadata, '$.media_app'),
                a.provider_metadata, e.confidence, e.end_reason,
                json_extract(a.provider_metadata, '$.media_device')
         FROM activity_effective AS e
         JOIN activity_spans AS a ON a.id = e.id
         JOIN subjects AS s ON s.id = e.subject_id
         LEFT JOIN subjects AS p ON p.id = s.parent_subject_id
              AND s.kind IN ('tv_episode', 'music_track', 'podcast_episode')
              AND p.kind IN ('tv_show', 'artist', 'music_album', 'podcast')
         WHERE e.kind = 'media_playback' AND e.excluded = 0 AND e.status <> 'merged'
           AND coalesce(p.excluded, 0) = 0
           AND e.start_utc_ms < ?3 AND {END} > ?2
           AND (?4 IS NULL OR s.id = ?4 OR p.id = ?4)"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![now, from, to, subject_id], |r| {
        Ok((
            (
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, bool>(5)?,
            ),
            (
                r.get::<_, i64>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, Option<String>>(11)?,
            ),
            (
                r.get::<_, Option<String>>(12)?,
                r.get::<_, Option<String>>(13)?,
                r.get::<_, String>(14)?,
                r.get::<_, Option<String>>(15)?,
                r.get::<_, Option<String>>(16)?,
            ),
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (
            (span_id, source, start, end, tz_min, open),
            (item_id, item_kind, item_name, group_id, group_kind, group_name),
            (app, meta, confidence, end_reason, device),
        ) = row?;
        if end <= start {
            continue;
        }
        let item_kind = parse_kind(&item_kind)?;
        let (group_id, group_kind, group_name) = match (group_id, group_kind, group_name) {
            (Some(id), Some(kind), Some(name)) => (id, parse_kind(&kind)?, name),
            _ => (item_id, item_kind, item_name.clone()),
        };
        out.push(MediaSpan {
            span_id,
            source,
            start,
            end,
            tz_min,
            open,
            item_id,
            item_kind,
            item_name,
            group_id,
            group_kind,
            group_name,
            app,
            device,
            meta,
            confidence,
            end_reason,
        });
    }
    Ok(out)
}

/// Common checks of a `[from, to)` range: ordered, 1970..3000, at most
/// [`MAX_DAILY_RANGE_DAYS`] days (`checked_sub`, so extreme values cannot
/// overflow).
fn check_range(from: i64, to: i64) -> Result<()> {
    if to < from {
        return Err(ValidationError::new("time range", "to_ms is before from_ms").into());
    }
    let plausible = |t: i64| (0..=MAX_TIME_MS).contains(&t);
    if !plausible(from) || !plausible(to) {
        return Err(
            ValidationError::new("time range", "times must be between 1970 and 3000").into(),
        );
    }
    if to
        .checked_sub(from)
        .is_none_or(|len| len > MAX_DAILY_RANGE_DAYS * DAY_MS)
    {
        return Err(ValidationError::new(
            "time range",
            format!("at most {MAX_DAILY_RANGE_DAYS} days"),
        )
        .into());
    }
    Ok(())
}

/// One row per media group per local day for days overlapping `[from, to)`.
pub fn media_daily(conn: &Connection, q: &MediaDailyQuery, now: UtcMillis) -> Result<MediaDaily> {
    snapshot(conn, |c| media_daily_in(c, q, now))
}

#[derive(Default)]
struct Cell {
    pieces: Vec<(i64, i64)>,
    items: BTreeSet<i64>,
    sources: BTreeSet<String>,
    apps: BTreeSet<String>,
    devices: BTreeSet<String>,
}

fn media_daily_in(conn: &Connection, q: &MediaDailyQuery, now: UtcMillis) -> Result<MediaDaily> {
    check_range(q.from_ms, q.to_ms)?;
    if q.media_types.len() > MediaType::ALL.len() {
        return Err(ValidationError::new(
            "media_types",
            format!("at most {} entries", MediaType::ALL.len()),
        )
        .into());
    }
    let types: BTreeSet<MediaType> = q.media_types.iter().copied().collect();
    let wanted = |t: MediaType| types.is_empty() || types.contains(&t);
    let mut cells: BTreeMap<(i64, i64), Cell> = BTreeMap::new();
    let mut groups: HashMap<i64, (SubjectKind, String)> = HashMap::new();
    for span in media_spans(conn, q.from_ms, q.to_ms, q.subject_id, now)? {
        if !wanted(media_type_of(span.group_kind))
            || q.service
                .as_deref()
                .is_some_and(|service| service != service_of(&span.source))
        {
            continue;
        }
        let (s, e) = (span.start.max(q.from_ms), span.end.min(q.to_ms));
        if e <= s {
            continue;
        }
        groups
            .entry(span.group_id)
            .or_insert_with(|| (span.group_kind, span.group_name.clone()));
        for (day, piece) in split_by_local_day(s, e, span.tz_min) {
            let cell = cells.entry((day, span.group_id)).or_default();
            cell.pieces.push(piece);
            cell.items.insert(span.item_id);
            cell.sources.insert(span.source.clone());
            if let Some(app) = &span.app {
                cell.apps.insert(app.clone());
            }
            if let Some(device) = &span.device {
                cell.devices.insert(device.clone());
            }
        }
    }
    let mut rows = Vec::with_capacity(cells.len());
    for ((day, group_id), cell) in cells {
        let merged = union(cell.pieces);
        let (kind, name) = groups[&group_id].clone();
        rows.push(MediaDayRow {
            local_date: civil_date(day),
            media_type: media_type_of(kind),
            subject_id: group_id,
            subject_kind: kind,
            name,
            total_ms: length(&merged),
            session_count: merged.len() as u64,
            item_count: cell.items.len() as u64,
            services: cell
                .sources
                .iter()
                .map(|s| service_of(s).to_owned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
            sources: cell.sources.into_iter().collect(),
            apps: cell.apps.into_iter().collect(),
            devices: cell.devices.into_iter().collect(),
        });
    }
    rows.sort_by(|a, b| {
        b.local_date
            .cmp(&a.local_date)
            .then(b.total_ms.cmp(&a.total_ms))
            .then(a.subject_id.cmp(&b.subject_id))
    });
    let truncated = rows.len() > MAX_MEDIA_DAY_ROWS;
    rows.truncate(MAX_MEDIA_DAY_ROWS);
    Ok(MediaDaily {
        from_ms: q.from_ms,
        to_ms: q.to_ms,
        rows,
        truncated,
    })
}

/// The playback spans of one group or item overlapping `[from, to)`,
/// newest first.
pub fn media_sessions(
    conn: &Connection,
    q: &MediaSessionsQuery,
    now: UtcMillis,
) -> Result<Page<MediaSessionRecord>> {
    snapshot(conn, |c| media_sessions_in(c, q, now))
}

fn media_sessions_in(
    conn: &Connection,
    q: &MediaSessionsQuery,
    now: UtcMillis,
) -> Result<Page<MediaSessionRecord>> {
    check_limit(q.limit)?;
    check_range(q.from_ms, q.to_ms)?;
    let offset = usize::try_from(offset_param(q.offset)?).unwrap_or(usize::MAX);
    let mut spans = media_spans(conn, q.from_ms, q.to_ms, Some(q.subject_id), now)?;
    if let Some(service) = q.service.as_deref() {
        spans.retain(|span| service_of(&span.source) == service);
    }
    spans.sort_by(|a, b| b.start.cmp(&a.start).then(b.span_id.cmp(&a.span_id)));
    let total = spans.len() as u64;
    let items = spans
        .into_iter()
        .skip(offset)
        .take(q.limit as usize)
        .map(|s| {
            let meta: Option<serde_json::Value> =
                s.meta.as_deref().and_then(|m| serde_json::from_str(m).ok());
            let num = |key: &str| meta.as_ref().and_then(|m| m.get(key)?.as_u64());
            let text = |key: &str| {
                meta.as_ref()
                    .and_then(|m| m.get(key)?.as_str().map(str::to_owned))
            };
            Ok(MediaSessionRecord {
                span_id: s.span_id,
                source_id: s.source.clone(),
                item_subject_id: s.item_id,
                item_kind: s.item_kind,
                item_name: s.item_name,
                group_subject_id: s.group_id,
                group_name: s.group_name,
                media_type: media_type_of(s.group_kind),
                season: num("season_number"),
                episode: num("episode_number"),
                episode_end: num("episode_end_number"),
                year: num("release_year"),
                track_number: num("track_number"),
                album: text("album"),
                chapter: text("chapter_title"),
                media_app: s.app,
                service: service_of(&s.source).to_owned(),
                device: s.device,
                start_utc_ms: s.start,
                end_utc_ms: (!s.open).then_some(s.end),
                start_tz_offset_min: i16::try_from(s.tz_min).map_err(|_| {
                    Error::BadStoredValue {
                        column: "activity_spans.start_tz_offset_min",
                        value: s.tz_min.to_string(),
                    }
                })?,
                duration_ms: s.end.saturating_sub(s.start),
                open: s.open,
                confidence: s.confidence.parse::<Confidence>().map_err(|_| {
                    Error::BadStoredValue {
                        column: "activity_spans.confidence",
                        value: s.confidence.clone(),
                    }
                })?,
                end_reason: s
                    .end_reason
                    .as_deref()
                    .map(|r| {
                        r.parse::<EndReason>().map_err(|_| Error::BadStoredValue {
                            column: "activity_spans.end_reason",
                            value: r.to_owned(),
                        })
                    })
                    .transpose()?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Page {
        items,
        total,
        limit: q.limit,
        offset: q.offset,
    })
}

// ---------------------------------------------------------------- views (protocol 7)

#[derive(Default)]
struct ViewCell {
    views: u64,
    items: BTreeSet<i64>,
    services: BTreeSet<String>,
    channels: BTreeSet<String>,
}

/// Views (YouTube watch history, no duration) per group and local day for
/// views in `[from, to)`. Groups as in [`media_daily`] (a YouTube Music
/// track counts for its artist). Hidden views (mirror) and excluded items /
/// groups are left out. Views never enter any time total.
pub fn media_views_daily(conn: &Connection, q: &MediaViewsDailyQuery) -> Result<MediaViewsDaily> {
    snapshot(conn, |c| media_views_daily_in(c, q))
}

fn media_views_daily_in(conn: &Connection, q: &MediaViewsDailyQuery) -> Result<MediaViewsDaily> {
    check_range(q.from_ms, q.to_ms)?;
    if q.media_types.len() > MediaType::ALL.len() {
        return Err(ValidationError::new(
            "media_types",
            format!("at most {} entries", MediaType::ALL.len()),
        )
        .into());
    }
    let types: BTreeSet<MediaType> = q.media_types.iter().copied().collect();
    let mut stmt = conn.prepare(
        "SELECT v.viewed_utc_ms, v.tz_offset_min, v.channel, v.source_id,
                s.id, s.kind, coalesce(s.user_name, s.detected_name),
                p.id, p.kind, coalesce(p.user_name, p.detected_name)
         FROM media_views AS v
         JOIN subjects AS s ON s.id = v.subject_id
         LEFT JOIN subjects AS p ON p.id = s.parent_subject_id
              AND s.kind IN ('tv_episode', 'music_track', 'podcast_episode')
              AND p.kind IN ('tv_show', 'artist', 'music_album', 'podcast')
         WHERE v.hidden_by_import IS NULL AND s.excluded = 0 AND coalesce(p.excluded, 0) = 0
           AND v.viewed_utc_ms >= ?1 AND v.viewed_utc_ms < ?2
           AND (?3 IS NULL OR s.id = ?3 OR p.id = ?3)",
    )?;
    let rows = stmt.query_map(params![q.from_ms, q.to_ms, q.subject_id], |r| {
        Ok((
            (
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
            ),
            (
                r.get::<_, i64>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
            ),
            (
                r.get::<_, Option<i64>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, Option<String>>(9)?,
            ),
        ))
    })?;
    let mut cells: BTreeMap<(i64, i64), ViewCell> = BTreeMap::new();
    let mut groups: HashMap<i64, (SubjectKind, String)> = HashMap::new();
    for row in rows {
        let ((at, tz, channel, source), (item_id, item_kind, item_name), parent) = row?;
        let item_kind = parse_kind(&item_kind)?;
        let (group_id, group_kind, group_name) = match parent {
            (Some(id), Some(kind), Some(name)) => (id, parse_kind(&kind)?, name),
            _ => (item_id, item_kind, item_name),
        };
        if !types.is_empty() && !types.contains(&media_type_of(group_kind)) {
            continue;
        }
        groups
            .entry(group_id)
            .or_insert_with(|| (group_kind, group_name));
        let day = (at + tz * 60_000).div_euclid(DAY_MS);
        let cell = cells.entry((day, group_id)).or_default();
        cell.views += 1;
        cell.items.insert(item_id);
        cell.services.insert(service_of(&source).to_owned());
        if let Some(channel) = channel {
            cell.channels.insert(channel);
        }
    }
    let mut rows: Vec<MediaViewDayRow> = cells
        .into_iter()
        .map(|((day, group_id), cell)| {
            let (kind, name) = groups[&group_id].clone();
            MediaViewDayRow {
                local_date: civil_date(day),
                media_type: media_type_of(kind),
                subject_id: group_id,
                subject_kind: kind,
                name,
                view_count: cell.views,
                item_count: cell.items.len() as u64,
                services: cell.services.into_iter().collect(),
                channels: cell.channels.into_iter().take(10).collect(),
            }
        })
        .collect();
    rows.sort_by(|a, b| {
        b.local_date
            .cmp(&a.local_date)
            .then(b.view_count.cmp(&a.view_count))
            .then(a.subject_id.cmp(&b.subject_id))
    });
    let truncated = rows.len() > MAX_MEDIA_DAY_ROWS;
    rows.truncate(MAX_MEDIA_DAY_ROWS);
    Ok(MediaViewsDaily {
        from_ms: q.from_ms,
        to_ms: q.to_ms,
        rows,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_checked_without_overflow() {
        for (from, to) in [
            (i64::MIN, i64::MAX),
            (0, i64::MAX),
            (-5, 10),
            (10, 5),
            (0, 401 * DAY_MS),
        ] {
            assert!(check_range(from, to).is_err(), "{from} {to}");
        }
        assert!(check_range(0, 400 * DAY_MS).is_ok());
    }

    #[test]
    fn media_types() {
        assert_eq!(media_type_of(SubjectKind::TvEpisode), MediaType::Show);
        assert_eq!(media_type_of(SubjectKind::Artist), MediaType::Music);
        assert_eq!(media_type_of(SubjectKind::Video), MediaType::Video);
        assert_eq!(media_type_of(SubjectKind::Movie), MediaType::Movie);
    }
}
