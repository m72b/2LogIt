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
//! * **Breaks.** Stretches of one item less than [`PLAY_GAP_MS`] apart are one
//!   play (ADR 0013); the break itself is never added to the time.
//!
//! Excluded spans, excluded items and items whose group is excluded are left
//! out; merged spans are ignored; open spans run until `now`. Entries the
//! user merged (ADR 0011) count under the entry they are merged into.
//!
//! [`list_media`] gives the same figures for all time, one row per group or
//! item, streaming the spans in order so only one group is held at a time.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use rusqlite::{Connection, params};
use twologit_core::query::{
    MAX_MEDIA_DAY_ROWS, MAX_SEARCH_LEN, MediaDaily, MediaDailyQuery, MediaDayRow, MediaLevel,
    MediaLibraryQuery, MediaLibraryRow, MediaSessionRecord, MediaSessionsQuery, MediaSort,
    MediaType, MediaViewDayRow, MediaViewsDaily, MediaViewsDailyQuery, Page, check_limit,
    service_of,
};
use twologit_core::{Confidence, EndReason, SubjectKind, UtcMillis, ValidationError};

use crate::error::{Error, Result};
use crate::game_queries::{MAX_DAILY_RANGE_DAYS, MAX_TIME_MS, civil_date, split_by_local_day};
use crate::queries::{length, offset_param, snapshot, union};

const DAY_MS: i64 = 86_400_000;

/// A break shorter than this does not end a play.
pub const PLAY_GAP_MS: i64 = 300_000;
/// Two recordings of one song overlap by more than this; songs played back
/// to back may overlap a little through rounding.
const SONG_OVERLAP_MS: i64 = 2_000;

/// The end of a play so far, and whether it ended with a pause.
#[derive(Clone, Copy)]
struct PlayEnd {
    end: i64,
    paused: bool,
}

impl PlayEnd {
    fn of(span: &MediaSpan) -> Self {
        Self {
            end: span.end,
            paused: span.end_reason.as_deref() == Some("paused"),
        }
    }

    /// Whether `span` (of the same item, starting no earlier) goes on with
    /// this play. A song that starts again is a new play, unless it was only
    /// paused.
    fn continued_by(&self, span: &MediaSpan) -> bool {
        if span.item_kind == SubjectKind::MusicTrack {
            return span.start + SONG_OVERLAP_MS < self.end
                || (self.paused && span.start >= self.end && span.start - self.end < PLAY_GAP_MS);
        }
        span.start - self.end < PLAY_GAP_MS
    }

    fn extend(&mut self, span: &MediaSpan) {
        if span.end >= self.end {
            *self = Self::of(span);
        }
    }
}

/// Sessions in merged, sorted intervals: short breaks do not end one, except
/// for music.
fn sessions_in(merged: &[(i64, i64)], kind: SubjectKind) -> u64 {
    if media_type_of(kind) == MediaType::Music {
        return merged.len() as u64;
    }
    let breaks = merged
        .windows(2)
        .filter(|w| w[1].0 - w[0].1 >= PLAY_GAP_MS)
        .count();
    breaks as u64 + u64::from(!merged.is_empty())
}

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

pub(crate) fn parse_kind(s: &str) -> Result<SubjectKind> {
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
    let mut out = Vec::new();
    for_each_media_span(conn, from, to, subject_id, SpanOrder::None, now, |span| {
        out.push(span);
        Ok(())
    })?;
    Ok(out)
}

/// Row order of [`for_each_media_span`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum SpanOrder {
    None,
    /// By group, then start.
    Group,
    /// By item, then start.
    Item,
}

/// Calls `f` for each media span overlapping `[from, to)` (optionally of one
/// group or item) without collecting them. Items and groups are those the
/// time counts under: merged entries resolve to their target, and the group
/// is that of the (resolved) item, itself resolved.
fn for_each_media_span(
    conn: &Connection,
    from: i64,
    to: i64,
    subject_id: Option<i64>,
    order: SpanOrder,
    now: UtcMillis,
    mut f: impl FnMut(MediaSpan) -> Result<()>,
) -> Result<()> {
    let order = match order {
        SpanOrder::None => "",
        SpanOrder::Group => "ORDER BY coalesce(p.id, s.id), e.start_utc_ms",
        SpanOrder::Item => "ORDER BY s.id, e.start_utc_ms",
    };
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
         {GROUP_JOIN}
         WHERE e.kind = 'media_playback' AND e.excluded = 0 AND e.status <> 'merged'
           AND {GROUP_EXCLUDED} = 0
           AND e.start_utc_ms < ?3 AND {END} > ?2
           AND (?4 IS NULL OR s.id = ?4 OR p.id = ?4)
         {order}"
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
        f(MediaSpan {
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
        })?;
    }
    Ok(())
}

/// The group of the media item `s`: `p0` its own show / artist / album /
/// podcast, `p` the one it counts under (where `p0` is merged into, else
/// `p0`). Groups only merge with their own kind.
const GROUP_JOIN: &str = "LEFT JOIN subjects AS p0 ON p0.id = s.parent_subject_id
              AND s.kind IN ('tv_episode', 'music_track', 'podcast_episode')
              AND p0.kind IN ('tv_show', 'artist', 'music_album', 'podcast')
         LEFT JOIN subject_merges AS pm ON pm.subject_id = p0.id
         LEFT JOIN subjects AS p ON p.id = coalesce(pm.into_subject_id, p0.id)";

/// The group of [`GROUP_JOIN`] is hidden (0 without a group).
const GROUP_EXCLUDED: &str = "coalesce(p0.excluded OR p.excluded, 0)";

/// Views (`media_views`) resolved like spans: `s0` the item viewed, `s` the
/// item it counts under, `p` its group. Left out: hidden by an import, the
/// item or its target excluded, its group (or, when merged, its own group)
/// excluded.
fn views_sql(columns: &str, filter: &str) -> String {
    format!(
        "SELECT {columns}
         FROM media_views AS v
         JOIN subjects AS s0 ON s0.id = v.subject_id
         LEFT JOIN subject_merges AS vm ON vm.subject_id = s0.id
         JOIN subjects AS s ON s.id = coalesce(vm.into_subject_id, s0.id)
         {GROUP_JOIN}
         WHERE v.hidden_by_import IS NULL AND s0.excluded = 0 AND s.excluded = 0
           AND {GROUP_EXCLUDED} = 0
           AND (vm.subject_id IS NULL OR NOT EXISTS (
               SELECT 1 FROM subject_effective AS g
               WHERE g.id = s0.parent_subject_id AND g.excluded = 1))
           AND {filter}"
    )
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
            session_count: sessions_in(&merged, kind),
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

/// The plays of one group or item overlapping `[from, to)`, newest first.
/// Stretches with short breaks are one play; its duration is the time
/// played, without the breaks.
pub fn media_sessions(
    conn: &Connection,
    q: &MediaSessionsQuery,
    now: UtcMillis,
) -> Result<Page<MediaSessionRecord>> {
    snapshot(conn, |c| media_sessions_in(c, q, now))
}

/// Spans joined into plays (see [`PlayEnd`]), newest first, each with the
/// time played. A play is the first span with the last one's end; a server
/// or add-on names the source if one recorded it.
fn join_plays(mut spans: Vec<MediaSpan>) -> Vec<(MediaSpan, i64)> {
    spans.sort_by_key(|s| (s.start, s.span_id));
    type Play = (MediaSpan, PlayEnd, Vec<(i64, i64)>);
    let mut plays: Vec<Play> = Vec::new();
    let mut last: HashMap<i64, usize> = HashMap::new();
    for span in spans {
        let piece = (span.start, span.end);
        if let Some((play, end, pieces)) = last.get(&span.item_id).map(|i| &mut plays[*i]) {
            if end.continued_by(&span) {
                end.extend(&span);
                pieces.push(piece);
                play.open |= span.open;
                if span.end >= play.end {
                    play.end = span.end;
                    play.end_reason = span.end_reason;
                }
                if span.confidence == "estimated" {
                    play.confidence = span.confidence;
                }
                if service_of(&play.source) == "windows" && service_of(&span.source) != "windows" {
                    play.source = span.source;
                    play.app = span.app;
                    play.device = span.device;
                }
                continue;
            }
        }
        last.insert(span.item_id, plays.len());
        let end = PlayEnd::of(&span);
        plays.push((span, end, vec![piece]));
    }
    plays.sort_by(|(a, ..), (b, ..)| b.start.cmp(&a.start).then(b.span_id.cmp(&a.span_id)));
    plays
        .into_iter()
        .map(|(play, _, pieces)| (play, length(&union(pieces))))
        .collect()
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
    let plays = join_plays(spans);
    let total = plays.len() as u64;
    let items = plays
        .into_iter()
        .skip(offset)
        .take(q.limit as usize)
        .map(|(s, duration_ms)| {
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
                duration_ms,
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
    let mut stmt = conn.prepare(&views_sql(
        "v.viewed_utc_ms, v.tz_offset_min, v.channel, v.source_id,
                s.id, s.kind, coalesce(s.user_name, s.detected_name),
                p.id, p.kind, coalesce(p.user_name, p.detected_name)",
        "v.viewed_utc_ms >= ?1 AND v.viewed_utc_ms < ?2
           AND (?3 IS NULL OR s.id = ?3 OR p.id = ?3)",
    ))?;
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

// ---------------------------------------------------------------- library (protocol 13)

/// Lifetime figures of one group or item, built while its spans stream by.
struct LibraryAcc {
    row: MediaLibraryRow,
    /// The current run of overlapping playback (spans arrive by start).
    run: Option<(i64, i64)>,
    /// The latest play of each item.
    plays: HashMap<i64, PlayEnd>,
    items: BTreeSet<i64>,
    services: BTreeSet<String>,
}

impl LibraryAcc {
    fn new(
        id: i64,
        kind: SubjectKind,
        name: String,
        group: Option<(i64, SubjectKind, String)>,
    ) -> Self {
        let media_type = media_type_of(group.as_ref().map_or(kind, |g| g.1));
        let (group_subject_id, group_name) = match group {
            Some((gid, _, gname)) => (Some(gid), Some(gname)),
            None => (None, None),
        };
        Self {
            row: MediaLibraryRow {
                subject_id: id,
                subject_kind: kind,
                media_type,
                name,
                group_subject_id,
                group_name,
                total_ms: 0,
                session_count: 0,
                play_count: 0,
                view_count: 0,
                item_count: 0,
                first_played_utc_ms: None,
                last_played_utc_ms: None,
                playing_now: false,
                services: Vec::new(),
                merged_count: 0,
                status: None,
                rating: None,
            },
            run: None,
            plays: HashMap::new(),
            items: BTreeSet::new(),
            services: BTreeSet::new(),
        }
    }

    fn add_span(&mut self, span: &MediaSpan) {
        let r = &mut self.row;
        match self.plays.get_mut(&span.item_id) {
            Some(play) if play.continued_by(span) => play.extend(span),
            _ => {
                r.play_count += 1;
                self.plays.insert(span.item_id, PlayEnd::of(span));
            }
        }
        r.playing_now |= span.open;
        r.first_played_utc_ms = Some(
            r.first_played_utc_ms
                .map_or(span.start, |t| t.min(span.start)),
        );
        r.last_played_utc_ms = Some(r.last_played_utc_ms.map_or(span.end, |t| t.max(span.end)));
        self.items.insert(span.item_id);
        self.services.insert(service_of(&span.source).to_owned());
        // Same union as `queries::union`, one run at a time.
        self.run = match self.run {
            Some((s, e)) if span.start <= e => Some((s, e.max(span.end))),
            Some((s, e)) => {
                r.total_ms += e - s;
                if r.media_type == MediaType::Music || span.start - e >= PLAY_GAP_MS {
                    r.session_count += 1;
                }
                Some((span.start, span.end))
            }
            None => Some((span.start, span.end)),
        };
    }

    fn add_views(&mut self, views: ViewAcc) {
        let r = &mut self.row;
        r.view_count += views.count;
        r.first_played_utc_ms = Some(
            r.first_played_utc_ms
                .map_or(views.first, |t| t.min(views.first)),
        );
        r.last_played_utc_ms = Some(
            r.last_played_utc_ms
                .map_or(views.last, |t| t.max(views.last)),
        );
        self.items.extend(views.items);
        self.services.extend(views.services);
    }

    fn finish(mut self) -> MediaLibraryRow {
        if let Some((s, e)) = self.run {
            self.row.total_ms += e - s;
            self.row.session_count += 1;
        }
        self.row.item_count = self.items.len() as u64;
        self.row.services = self.services.into_iter().collect();
        self.row
    }
}

/// Views of one group or item.
struct ViewAcc {
    count: u64,
    first: i64,
    last: i64,
    items: BTreeSet<i64>,
    services: BTreeSet<String>,
    kind: SubjectKind,
    name: String,
    group: Option<(i64, SubjectKind, String)>,
}

/// Every show / movie / artist / ... (or episode / track / ...) with its
/// lifetime playing time, plays and views. Same rules as [`media_daily`]
/// (union across sources, exclusions, merges), for all time: the spans
/// stream ordered by group (or item) and start, so memory holds one group's
/// items plus the finished rows, never the spans.
pub fn list_media(
    conn: &Connection,
    q: &MediaLibraryQuery,
    now: UtcMillis,
) -> Result<Page<MediaLibraryRow>> {
    snapshot(conn, |c| list_media_in(c, q, now))
}

fn list_media_in(
    conn: &Connection,
    q: &MediaLibraryQuery,
    now: UtcMillis,
) -> Result<Page<MediaLibraryRow>> {
    check_limit(q.limit)?;
    let offset = usize::try_from(offset_param(q.offset)?).unwrap_or(usize::MAX);
    let rows = library_rows(conn, q, now)?;
    let total = rows.len() as u64;
    let mut items: Vec<MediaLibraryRow> = rows
        .into_iter()
        .skip(offset)
        .take(q.limit as usize)
        .collect();
    let mut count =
        conn.prepare_cached("SELECT count(*) FROM subject_merges WHERE into_subject_id = ?1")?;
    for row in &mut items {
        row.merged_count = count.query_row([row.subject_id], |r| r.get::<_, i64>(0))? as u64;
    }
    Ok(Page {
        items,
        total,
        limit: q.limit,
        offset: q.offset,
    })
}

/// Every row [`list_media`] pages through, sorted (`merged_count` not set).
pub(crate) fn library_rows(
    conn: &Connection,
    q: &MediaLibraryQuery,
    now: UtcMillis,
) -> Result<Vec<MediaLibraryRow>> {
    if q.media_types.len() > MediaType::ALL.len() {
        return Err(ValidationError::new(
            "media_types",
            format!("at most {} entries", MediaType::ALL.len()),
        )
        .into());
    }
    let search = match q.search.as_deref().map(str::trim) {
        Some(s) if s.chars().count() > MAX_SEARCH_LEN => {
            return Err(ValidationError::new(
                "search",
                format!("longer than {MAX_SEARCH_LEN} characters"),
            )
            .into());
        }
        Some("") | None => None,
        Some(s) => Some(s.to_lowercase()),
    };
    let types: BTreeSet<MediaType> = q.media_types.iter().copied().collect();
    let by_item = q.level == MediaLevel::Item || q.group_subject_id.is_some();
    // Item level keys by the item, group level by the group.
    let key_of = |item: i64, group: Option<i64>| if by_item { item } else { group.unwrap_or(item) };
    // Statuses and ratings (protocol 16). With a status filter only marked
    // entries can match, so everything else is skipped while streaming.
    let marks = crate::marks::effective_marks(conn)?;
    let wanted: Option<BTreeSet<i64>> = q.status.map(|status| {
        marks
            .iter()
            .filter(|(_, m)| m.status == Some(status))
            .map(|(id, _)| *id)
            .collect()
    });
    if wanted.as_ref().is_some_and(BTreeSet::is_empty) {
        return Ok(Vec::new());
    }
    let skip = |key: i64| wanted.as_ref().is_some_and(|w| !w.contains(&key));

    let mut views: HashMap<i64, ViewAcc> = HashMap::new();
    {
        let mut stmt = conn.prepare(&views_sql(
            "v.viewed_utc_ms, v.source_id, s.id, s.kind, coalesce(s.user_name, s.detected_name),
                p.id, p.kind, coalesce(p.user_name, p.detected_name)",
            "(?1 IS NULL OR s.id = ?1 OR p.id = ?1)",
        ))?;
        let rows = stmt.query_map([q.group_subject_id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })?;
        for row in rows {
            let (at, source, item, kind, name, gid, gkind, gname) = row?;
            let kind = parse_kind(&kind)?;
            let group = match (gid, gkind, gname) {
                (Some(id), Some(k), Some(n)) => Some((id, parse_kind(&k)?, n)),
                _ => None,
            };
            let key = key_of(item, group.as_ref().map(|g| g.0));
            if skip(key) {
                continue;
            }
            let acc = views.entry(key).or_insert_with(|| {
                let (kind, name, group) = match (&group, by_item) {
                    // Group level: the row is the group itself.
                    (Some((_, gk, gn)), false) => (*gk, gn.clone(), None),
                    _ => (kind, name.clone(), group.clone()),
                };
                ViewAcc {
                    count: 0,
                    first: at,
                    last: at,
                    items: BTreeSet::new(),
                    services: BTreeSet::new(),
                    kind,
                    name,
                    group,
                }
            });
            acc.count += 1;
            acc.first = acc.first.min(at);
            acc.last = acc.last.max(at);
            acc.items.insert(item);
            acc.services.insert(service_of(&source).to_owned());
        }
    }

    let mut rows: Vec<MediaLibraryRow> = Vec::new();
    let mut current: Option<(i64, LibraryAcc)> = None;
    let order = if by_item {
        SpanOrder::Item
    } else {
        SpanOrder::Group
    };
    for_each_media_span(
        conn,
        i64::MIN,
        i64::MAX,
        q.group_subject_id,
        order,
        now,
        |span| {
            let has_group = span.group_id != span.item_id;
            let key = key_of(span.item_id, has_group.then_some(span.group_id));
            if skip(key) {
                return Ok(());
            }
            if current.as_ref().is_none_or(|(k, _)| *k != key) {
                if let Some((k, acc)) = current.take() {
                    rows.push(finish_with_views(acc, views.remove(&k)));
                }
                let acc = if by_item {
                    let group = has_group
                        .then(|| (span.group_id, span.group_kind, span.group_name.clone()));
                    LibraryAcc::new(span.item_id, span.item_kind, span.item_name.clone(), group)
                } else {
                    LibraryAcc::new(
                        span.group_id,
                        span.group_kind,
                        span.group_name.clone(),
                        None,
                    )
                };
                current = Some((key, acc));
            }
            if let Some((_, acc)) = current.as_mut() {
                acc.add_span(&span);
            }
            Ok(())
        },
    )?;
    if let Some((k, acc)) = current.take() {
        rows.push(finish_with_views(acc, views.remove(&k)));
    }
    // Entries with views only (YouTube videos never played here).
    for (key, v) in views {
        let mut acc = LibraryAcc::new(key, v.kind, v.name.clone(), v.group.clone());
        acc.add_views(v);
        rows.push(acc.finish());
    }
    // Movies and shows imported from Letterboxd or a list and never recorded
    // here: the days or episodes watched count as views, as no watch time is
    // known. A show is a group, never an item.
    if q.group_subject_id.is_none() {
        let recorded: BTreeSet<i64> = rows.iter().map(|r| r.subject_id).collect();
        for m in crate::letterboxd::imported(conn)? {
            if skip(m.subject_id)
                || recorded.contains(&m.subject_id)
                || (by_item && m.kind == SubjectKind::TvShow)
            {
                continue;
            }
            let mut row = LibraryAcc::new(m.subject_id, m.kind, m.name, None).finish();
            row.view_count = m.days;
            row.item_count = if m.kind == SubjectKind::TvShow {
                m.days
            } else {
                1
            };
            row.first_played_utc_ms = m.first;
            row.last_played_utc_ms = m.last;
            row.services = m.sources;
            rows.push(row);
        }
    }

    for row in &mut rows {
        if matches!(row.subject_kind, SubjectKind::Movie | SubjectKind::TvShow) {
            if let Some(m) = marks.get(&row.subject_id) {
                row.status = m.status;
                row.rating = m.rating;
            }
        }
    }
    rows.retain(|r| {
        (types.is_empty() || types.contains(&r.media_type))
            && q.status.is_none_or(|s| r.status == Some(s))
            && search.as_deref().is_none_or(|needle| {
                r.name.to_lowercase().contains(needle)
                    || r.group_name
                        .as_deref()
                        .is_some_and(|g| g.to_lowercase().contains(needle))
            })
    });
    let by_name = |a: &MediaLibraryRow, b: &MediaLibraryRow| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.subject_id.cmp(&b.subject_id))
    };
    match q.sort {
        MediaSort::Time => rows.sort_by(|a, b| {
            b.total_ms
                .cmp(&a.total_ms)
                .then(b.view_count.cmp(&a.view_count))
                .then_with(|| by_name(a, b))
        }),
        MediaSort::LastPlayed => rows.sort_by(|a, b| {
            b.last_played_utc_ms
                .cmp(&a.last_played_utc_ms)
                .then_with(|| by_name(a, b))
        }),
        MediaSort::Name => rows.sort_by(by_name),
        MediaSort::Plays => rows.sort_by(|a, b| {
            (b.play_count + b.view_count)
                .cmp(&(a.play_count + a.view_count))
                .then_with(|| by_name(a, b))
        }),
    }
    Ok(rows)
}

/// A break shorter than this is still the same evening with a movie.
const SITTING_GAP_MS: i64 = 3 * 3_600_000;

/// When each sitting with each movie began, oldest first. A movie that runs
/// past midnight, or is paused for a while, was watched on the day it began.
pub(crate) fn movie_sittings(
    conn: &Connection,
    now: UtcMillis,
) -> Result<HashMap<i64, Vec<UtcMillis>>> {
    // With the end of the last one.
    let mut sittings: HashMap<i64, (Vec<i64>, i64)> = HashMap::new();
    let order = SpanOrder::Group;
    for_each_media_span(conn, i64::MIN, i64::MAX, None, order, now, |span| {
        if span.group_kind == SubjectKind::Movie {
            let (starts, end) = sittings.entry(span.group_id).or_default();
            if starts.is_empty() || span.start.saturating_sub(*end) >= SITTING_GAP_MS {
                starts.push(span.start);
            }
            *end = span.end.max(*end);
        }
        Ok(())
    })?;
    Ok(sittings.into_iter().map(|(id, (s, _))| (id, s)).collect())
}

fn finish_with_views(mut acc: LibraryAcc, views: Option<ViewAcc>) -> MediaLibraryRow {
    if let Some(v) = views {
        acc.add_views(v);
    }
    acc.finish()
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
