//! File imports (Feature 8a, ADR 0007): Spotify streaming history (plays ->
//! `media_playback` spans under [`SPOTIFY_SOURCE`]) and YouTube watch history
//! (views -> `media_views` under [`YOUTUBE_SOURCE`]; views have no duration
//! and are never part of a time total).
//!
//! * The engine writes an import in batches ([`apply_play_batch`],
//!   [`apply_view_batch`]), one IMMEDIATE transaction each, so live tracking
//!   is never held up for long; then [`finish_import`] runs the mirror step.
//! * **Membership.** A play belongs to every import whose file contained it
//!   (`file_import_spans` / `file_import_views`). Re-importing an export
//!   inserts nothing new and only adds memberships; [`remove_import`] deletes
//!   the plays no other import contains and shows again what it hid.
//! * **Identity.** External ids are hashes computed by the engine with a
//!   format prefix (`sx:` extended, `sa:` account data, `yt:` YouTube). The
//!   same play in the other Spotify format is recognised by overlap (same
//!   subject, overlapping by at least half of the shorter play) and counts as
//!   already present: the first stored version wins.
//! * **Live wins.** A play overlapping a span of the same item recorded live
//!   on this PC (a `local_observer` source, i.e. Windows media controls) by
//!   at least half of the shorter one is not imported.
//! * **Mirror.** Only an import that is the newest of its kind (its window
//!   ends no earlier than every finished import of that kind) hides earlier
//!   plays of the same format that start inside its window but are missing
//!   from its file (`import_hidden` + `file_import_hides`; user corrections
//!   kept), and only it shows hidden ones again. Guard as in ADR 0004/0006:
//!   more than [`GUARD_MIN_HIDDEN`] and more than [`GUARD_MAX_PERCENT`] % of
//!   the shown plays in the window -> held (`guard`) until
//!   [`accept_changes`].

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::query::{ImportCounts, ImportKind, ImportRecord, ImportState};
use twologit_core::{
    ActivityKind, Confidence, DeviceHint, ImportedSpan, ProviderMetadata, SourceId, SourceKind,
    SubjectKind, SubjectRef, TrackingMethod, TzOffsetMin, UtcMillis, ValidationError,
};

use crate::edits;
use crate::error::{Error, Result};
use crate::spans;

/// Source of imported Spotify plays.
pub const SPOTIFY_SOURCE: &str = "spotify.import";
/// Source of imported YouTube views.
pub const YOUTUBE_SOURCE: &str = "youtube.import";
/// A finish would hide more than this share (percent) of the shown plays in
/// the file's window ...
pub const GUARD_MAX_PERCENT: u64 = 30;
/// ... and more than this many: held back for the user.
pub const GUARD_MIN_HIDDEN: u64 = 3;
/// Most imports listed.
pub const MAX_LISTED: i64 = 200;
/// How far before a play the overlap searches start (longest plausible
/// play / live span).
const OVERLAP_LOOKBACK_MS: i64 = 2 * 86_400_000;

/// External-id prefix of a kind.
pub fn id_prefix(kind: ImportKind) -> &'static str {
    match kind {
        ImportKind::SpotifyExtended => "sx:",
        ImportKind::SpotifyAccount => "sa:",
        ImportKind::Youtube => "yt:",
    }
}

fn source_of(kind: ImportKind) -> &'static str {
    match kind {
        ImportKind::Youtube => YOUTUBE_SOURCE,
        _ => SPOTIFY_SOURCE,
    }
}

fn same_service(a: ImportKind, b: ImportKind) -> bool {
    source_of(a) == source_of(b)
}

/// One Spotify play to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayItem {
    pub external_id: String,
    pub subject: SubjectRef,
    pub start_ms: UtcMillis,
    pub end_ms: UtcMillis,
    pub start_tz_offset_min: TzOffsetMin,
    pub end_tz_offset_min: TzOffsetMin,
    pub tracking: TrackingMethod,
    pub confidence: Confidence,
    pub metadata: Option<ProviderMetadata>,
}

/// One YouTube view to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewItem {
    pub external_id: String,
    pub subject: SubjectRef,
    pub viewed_ms: UtcMillis,
    pub tz_offset_min: TzOffsetMin,
    pub channel: Option<String>,
}

/// Subject ids resolved by earlier batches of the same import (kept by the
/// caller between batches; cleared beyond [`MAX_CACHED_SUBJECTS`]).
pub type SubjectCache = HashMap<(SubjectKind, String), i64>;
/// Bound of a [`SubjectCache`].
pub const MAX_CACHED_SUBJECTS: usize = 50_000;

fn cached_subject(
    tx: &Connection,
    cache: &mut SubjectCache,
    subject: &SubjectRef,
    now: UtcMillis,
) -> Result<i64> {
    let key = (subject.kind, subject.canonical_key.clone());
    if let Some(id) = cache.get(&key) {
        return Ok(*id);
    }
    let id = spans::resolve_subject(tx, subject, now)?;
    if cache.len() >= MAX_CACHED_SUBJECTS {
        cache.clear();
    }
    cache.insert(key, id);
    Ok(id)
}

/// Whether shown plays of another Spotify format than `prefix` exist.
fn other_format_exists(tx: &Connection, prefix: &str) -> Result<bool> {
    let mut found = false;
    for other in [ImportKind::SpotifyExtended, ImportKind::SpotifyAccount] {
        let p = id_prefix(other);
        if p == prefix {
            continue;
        }
        let (lo, hi) = prefix_range(p);
        found |= tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM activity_spans
                            WHERE source_id = ?1 AND external_id >= ?2 AND external_id < ?3)",
            params![SPOTIFY_SOURCE, lo, hi],
            |r| r.get::<_, bool>(0),
        )?;
    }
    Ok(found)
}

/// What one batch did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchCounts {
    pub inserted: u64,
    pub already_present: u64,
    pub skipped_live: u64,
    pub skipped_invalid: u64,
    pub unhidden: u64,
    /// Last.fm plays hidden because this import has the same play (8b).
    pub replaced_lastfm: u64,
}

// ---------------------------------------------------------------- import rows

/// Start an import (state `running`). The engine runs at most one import
/// at a time and calls this only when none is live, so any row still
/// `running` is stale (an earlier engine stopped during it, and marking it
/// at start-up failed): it becomes `failed` here ([`fail_interrupted`]).
pub fn create_import(conn: &Connection, now: UtcMillis) -> Result<i64> {
    fail_interrupted(conn, now)?;
    Ok(conn.query_row(
        "INSERT INTO file_imports (state, started_utc_ms) VALUES ('running', ?1) RETURNING id",
        [now],
        |r| r.get(0),
    )?)
}

/// Record what the file is, the time it covers and whether it is a complete
/// export (after the check pass). Only a complete export (`mirror`: a ZIP
/// with every history file of its kind) may hide earlier plays; a single
/// JSON file is one part of an export and only adds.
pub fn set_kind_and_window(
    conn: &Connection,
    id: i64,
    kind: ImportKind,
    window: (UtcMillis, UtcMillis),
    mirror: bool,
) -> Result<()> {
    let (from, to) = window;
    if to < from || from < 0 {
        return Err(ValidationError::new("import window", "invalid time span").into());
    }
    conn.execute(
        "UPDATE file_imports SET kind = ?1, window_from_utc_ms = ?2, window_to_utc_ms = ?3,
                                 mirror = ?5
         WHERE id = ?4 AND state = 'running'",
        params![kind.as_str(), from, to, id, mirror],
    )?;
    Ok(())
}

fn counts_json(counts: &ImportCounts) -> String {
    serde_json::to_string(counts).unwrap_or_else(|_| "{}".into())
}

fn clip(message: &str) -> String {
    message.chars().take(1000).collect()
}

/// End a running import as `failed` or `cancelled`.
pub fn end_import(
    conn: &Connection,
    id: i64,
    state: ImportState,
    message: &str,
    counts: &ImportCounts,
    now: UtcMillis,
) -> Result<()> {
    if !matches!(state, ImportState::Failed | ImportState::Cancelled) {
        return Err(ValidationError::new("import state", "must be failed or cancelled").into());
    }
    conn.execute(
        "UPDATE file_imports SET state = ?1, message = ?2, counts_json = ?3, finished_utc_ms = ?4
         WHERE id = ?5 AND state = 'running'",
        params![state.as_str(), clip(message), counts_json(counts), now, id],
    )?;
    Ok(())
}

/// At engine start: imports still `running` were cut off by a crash or a
/// forced stop. They become `failed`; their written plays stay (removable).
pub fn fail_interrupted(conn: &Connection, now: UtcMillis) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE file_imports SET state = 'failed', finished_utc_ms = ?1,
             message = 'The engine stopped during this import. Plays written so far were kept; \
                        import the file again to complete it, or remove this import.'
         WHERE state = 'running'",
        [now],
    )?)
}

const COLUMNS: &str = "id, kind, state, started_utc_ms, finished_utc_ms, window_from_utc_ms,
     window_to_utc_ms, counts_json, message, mirror";

fn record(r: &rusqlite::Row<'_>) -> rusqlite::Result<(ImportRecord, Option<String>, String)> {
    let counts: Option<String> = r.get(7)?;
    let counts = counts
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default();
    Ok((
        ImportRecord {
            id: r.get(0)?,
            kind: None,
            state: ImportState::Failed,
            started_utc_ms: r.get(3)?,
            finished_utc_ms: r.get(4)?,
            window_from_utc_ms: r.get(5)?,
            window_to_utc_ms: r.get(6)?,
            counts,
            message: r.get(8)?,
            mirror: r.get(9)?,
            progress: None,
        },
        r.get(1)?,
        r.get(2)?,
    ))
}

fn finish_record(row: (ImportRecord, Option<String>, String)) -> Result<ImportRecord> {
    let (mut rec, kind, state) = row;
    rec.kind = match kind {
        Some(k) => Some(ImportKind::parse(&k).ok_or(Error::BadStoredValue {
            column: "file_imports.kind",
            value: k,
        })?),
        None => None,
    };
    rec.state = ImportState::parse(&state).ok_or(Error::BadStoredValue {
        column: "file_imports.state",
        value: state,
    })?;
    Ok(rec)
}

pub fn get_import(conn: &Connection, id: i64) -> Result<Option<ImportRecord>> {
    let row = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM file_imports WHERE id = ?1"),
            [id],
            record,
        )
        .optional()?;
    row.map(finish_record).transpose()
}

fn require(conn: &Connection, id: i64) -> Result<ImportRecord> {
    get_import(conn, id)?.ok_or_else(|| Error::NotFound(format!("import {id} does not exist")))
}

/// The newest [`MAX_LISTED`] imports, newest first.
pub fn list_imports(conn: &Connection) -> Result<Vec<ImportRecord>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {COLUMNS} FROM file_imports ORDER BY id DESC LIMIT {MAX_LISTED}"
    ))?;
    let rows = stmt
        .query_map([], record)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter().map(finish_record).collect()
}

/// Whether import `id` (of `kind`, window ending at `to`) is the newest of
/// its kind: no finished import of the same kind covers a later time.
pub fn is_newest(conn: &Connection, id: i64, kind: ImportKind, to: UtcMillis) -> Result<bool> {
    let later: i64 = conn.query_row(
        "SELECT count(*) FROM file_imports
         WHERE id <> ?1 AND kind = ?2 AND state IN ('done', 'guard') AND mirror = 1
           AND window_to_utc_ms > ?3",
        params![id, kind.as_str(), to],
        |r| r.get(0),
    )?;
    Ok(later == 0)
}

// ---------------------------------------------------------------- batches

fn ensure_sources(conn: &Connection) -> Result<()> {
    spans::ensure_source(
        conn,
        &SourceId::new(SPOTIFY_SOURCE)?,
        SourceKind::ExternalImport,
        "Spotify (imported history)",
    )?;
    spans::ensure_source(
        conn,
        &SourceId::new(YOUTUBE_SOURCE)?,
        SourceKind::ExternalImport,
        "YouTube (imported history)",
    )
}

fn local_device(conn: &Connection) -> Result<String> {
    Ok(
        conn.query_row("SELECT id FROM devices WHERE is_local = 1", [], |r| {
            r.get(0)
        })?,
    )
}

/// Overlap of `[a0, a1)` and `[b0, b1)` is at least half of the shorter one
/// (and not empty).
pub fn mostly_overlaps(a0: i64, a1: i64, b0: i64, b1: i64) -> bool {
    let overlap = a1.min(b1) - a0.max(b0);
    let shorter = (a1 - a0).min(b1 - b0).max(1);
    overlap > 0 && overlap * 2 >= shorter
}

/// Live media spans near `[from, to)`: (kind, key) -> intervals, plus music
/// tracks by title -> (artist key, interval) for the relaxed match.
#[derive(Default)]
pub(crate) struct LiveSpans {
    exact: HashMap<(String, String), Vec<(i64, i64)>>,
    by_title: HashMap<String, Vec<(String, i64, i64)>>,
}

pub(crate) fn live_spans(
    conn: &Connection,
    from: i64,
    to: i64,
    now: UtcMillis,
) -> Result<LiveSpans> {
    let mut stmt = conn.prepare_cached(
        "SELECT s.kind, s.canonical_key, a.start_utc_ms,
                coalesce(a.end_utc_ms, max(?3, a.last_seen_utc_ms))
         FROM activity_spans AS a
         JOIN sources AS src ON src.id = a.source_id
         JOIN subjects AS s ON s.id = a.subject_id
         WHERE a.kind = 'media_playback' AND src.kind = 'local_observer'
           AND a.start_utc_ms < ?2 AND a.start_utc_ms > ?1 - ?4",
    )?;
    let rows = stmt.query_map(params![from, to, now, OVERLAP_LOOKBACK_MS], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })?;
    let mut out = LiveSpans::default();
    for row in rows {
        let (kind, key, s, e) = row?;
        if e <= from {
            continue;
        }
        if kind == SubjectKind::MusicTrack.as_str() {
            if let Some((artist, title)) = key.split_once('|') {
                out.by_title
                    .entry(title.to_owned())
                    .or_default()
                    .push((artist.to_owned(), s, e));
            }
        }
        out.exact.entry((kind, key)).or_default().push((s, e));
    }
    Ok(out)
}

impl LiveSpans {
    /// Whether a play of `subject` in `[s, e)` was recorded live. Besides the
    /// same item, Windows' media controls report Spotify podcasts as music
    /// (`<show>|<episode>` tracks) and several artists as one string
    /// ("A, B" where the export names "A").
    pub(crate) fn covers(&self, subject: &SubjectRef, s: i64, e: i64) -> bool {
        let hit = |list: Option<&Vec<(i64, i64)>>| {
            list.is_some_and(|l| l.iter().any(|(a, b)| mostly_overlaps(s, e, *a, *b)))
        };
        let key = &subject.canonical_key;
        if hit(self
            .exact
            .get(&(subject.kind.as_str().to_owned(), key.clone())))
        {
            return true;
        }
        match subject.kind {
            SubjectKind::PodcastEpisode | SubjectKind::Video => hit(self
                .exact
                .get(&(SubjectKind::MusicTrack.as_str().to_owned(), key.clone()))),
            SubjectKind::MusicTrack => {
                let Some((artist, title)) = key.split_once('|') else {
                    return false;
                };
                self.by_title.get(title).is_some_and(|l| {
                    l.iter().any(|(live_artist, a, b)| {
                        !artist.is_empty()
                            && live_artist.starts_with(artist)
                            && mostly_overlaps(s, e, *a, *b)
                    })
                })
            }
            _ => false,
        }
    }
}

/// The span of `(source, external_id)`, and whether the mirror hid it
/// (`Some(excluded_by_import)`).
fn existing_span(
    conn: &Connection,
    source: &str,
    external_id: &str,
) -> Result<Option<(i64, Option<bool>)>> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.id, h.excluded_by_import
         FROM activity_spans AS a LEFT JOIN import_hidden AS h ON h.span_id = a.id
         WHERE a.source_id = ?1 AND a.external_id = ?2",
    )?;
    Ok(stmt
        .query_row(params![source, external_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

/// A shown span of the other Spotify format that is the same play.
fn other_format_span(
    conn: &Connection,
    subject_id: i64,
    prefix: &str,
    s: i64,
    e: i64,
) -> Result<Option<i64>> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.id, a.start_utc_ms, a.end_utc_ms
         FROM activity_spans AS a
         WHERE a.subject_id = ?1 AND a.source_id = ?2
           AND a.start_utc_ms < ?4 AND a.start_utc_ms > ?3 - ?6
           AND a.external_id IS NOT NULL AND substr(a.external_id, 1, 3) <> ?5
           AND NOT EXISTS (SELECT 1 FROM import_hidden AS h WHERE h.span_id = a.id)",
    )?;
    let rows = stmt.query_map(
        params![
            subject_id,
            SPOTIFY_SOURCE,
            s,
            e,
            prefix,
            OVERLAP_LOOKBACK_MS
        ],
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        },
    )?;
    for row in rows {
        let (id, a, b) = row?;
        if let Some(b) = b {
            if mostly_overlaps(s, e, a, b) {
                return Ok(Some(id));
            }
        }
    }
    Ok(None)
}

/// Show a span the mirror hid (inside the caller's transaction).
fn unhide_span(tx: &Connection, span_id: i64, by_import: bool, now: UtcMillis) -> Result<()> {
    tx.execute("DELETE FROM import_hidden WHERE span_id = ?1", [span_id])?;
    tx.execute(
        "DELETE FROM file_import_hides WHERE span_id = ?1",
        [span_id],
    )?;
    if by_import {
        edits::set_span_excluded_on(tx, span_id, false, None, None, now)?;
    }
    let play: Option<(i64, i64, i64)> = tx
        .query_row(
            "SELECT unmerged_subject_id, start_utc_ms, end_utc_ms FROM activity_effective
             WHERE id = ?1 AND excluded = 0 AND end_utc_ms IS NOT NULL",
            [span_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    if let Some((subject, start, end)) = play {
        let copies =
            crate::music_services::service_overlaps(tx, subject, SPOTIFY_SOURCE, start, end)?;
        for copy in copies.live.into_iter().chain(copies.lastfm) {
            crate::music_services::hide_replaced(tx, copy, now)?;
        }
    }
    Ok(())
}

fn check_import(tx: &Connection, import_id: i64, kind: ImportKind) -> Result<()> {
    let rec = require(tx, import_id)?;
    if rec.state != ImportState::Running {
        return Err(Error::Conflict(format!(
            "import {import_id} is not running"
        )));
    }
    if rec.kind != Some(kind) {
        return Err(ValidationError::new("import", "kind does not match").into());
    }
    Ok(())
}

/// Write one batch of Spotify plays of import `import_id` (one IMMEDIATE
/// transaction). `newest` ([`is_newest`]): hidden plays found again are
/// shown. Idempotent.
pub fn apply_play_batch(
    conn: &mut Connection,
    import_id: i64,
    kind: ImportKind,
    newest: bool,
    items: &[PlayItem],
    cache: &mut SubjectCache,
    now: UtcMillis,
) -> Result<BatchCounts> {
    if kind == ImportKind::Youtube {
        return Err(ValidationError::new("import", "YouTube views are not plays").into());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_import(&tx, import_id, kind)?;
    ensure_sources(&tx)?;
    let device = local_device(&tx)?;
    let source = SourceId::new(SPOTIFY_SOURCE)?;
    let prefix = id_prefix(kind);
    let mut counts = BatchCounts::default();
    let (from, to) = items.iter().fold((i64::MAX, i64::MIN), |(f, t), i| {
        (f.min(i.start_ms), t.max(i.end_ms))
    });
    let live = if items.is_empty() {
        LiveSpans::default()
    } else {
        live_spans(&tx, from, to, now)?
    };
    let other_format = other_format_exists(&tx, prefix)?;
    let mut member = tx.prepare_cached(
        "INSERT INTO file_import_spans (import_id, span_id) VALUES (?1, ?2)
         ON CONFLICT DO NOTHING",
    )?;
    for item in items {
        if !item.external_id.starts_with(prefix) || item.end_ms < item.start_ms {
            counts.skipped_invalid += 1;
            continue;
        }
        if let Some((span_id, hidden)) = existing_span(&tx, SPOTIFY_SOURCE, &item.external_id)? {
            if let (Some(by_import), true) = (hidden, newest) {
                unhide_span(&tx, span_id, by_import, now)?;
                counts.unhidden += 1;
            }
            member.execute(params![import_id, span_id])?;
            counts.already_present += 1;
            continue;
        }
        if live.covers(&item.subject, item.start_ms, item.end_ms) {
            counts.skipped_live += 1;
            continue;
        }
        let subject_id = match cached_subject(&tx, cache, &item.subject, now) {
            Ok(id) => id,
            Err(Error::Invalid(_)) => {
                counts.skipped_invalid += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        let other = if other_format {
            other_format_span(&tx, subject_id, prefix, item.start_ms, item.end_ms)?
        } else {
            None
        };
        if let Some(span_id) = other {
            member.execute(params![import_id, span_id])?;
            counts.already_present += 1;
            continue;
        }
        // Music services (Feature 8b, ADR 0008): the same play recorded by
        // Spotify live is already present (first stored wins, as between the
        // two export formats); Last.fm's estimated copies give way to the
        // export (Spotify wins over Last.fm) and are shown again when this
        // import is removed.
        let services = crate::music_services::service_overlaps(
            &tx,
            subject_id,
            SPOTIFY_SOURCE,
            item.start_ms,
            item.end_ms,
        )?;
        if services.spotify().is_some() {
            counts.already_present += 1;
            continue;
        }
        let span = ImportedSpan {
            source: source.clone(),
            external_id: item.external_id.clone(),
            subject: item.subject.clone(),
            kind: ActivityKind::MediaPlayback,
            start_ms: item.start_ms,
            end_ms: item.end_ms,
            start_tz_offset_min: item.start_tz_offset_min,
            end_tz_offset_min: item.end_tz_offset_min,
            tracking: item.tracking,
            confidence: item.confidence,
            device: DeviceHint::Local,
            metadata: item.metadata.clone(),
        };
        let span_id = match spans::insert_imported_span(&tx, &span, subject_id, &device, now) {
            Ok(true) => tx.last_insert_rowid(),
            // Cannot happen (looked up above); count it as present.
            Ok(false) => {
                counts.already_present += 1;
                continue;
            }
            Err(Error::Invalid(_)) => {
                counts.skipped_invalid += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        if member.execute(params![import_id, span_id])? > 0 {
            counts.inserted += 1;
        } else {
            counts.already_present += 1;
        }
        // Marked as replaced (not as this import's hide): removing an
        // import shows them again only if no other Spotify copy is left.
        for hidden in services.lastfm {
            if crate::music_services::hide_replaced(&tx, hidden, now)? {
                counts.replaced_lastfm += 1;
            }
        }
    }
    drop(member);
    tx.commit()?;
    Ok(counts)
}

/// Write one batch of YouTube views (one IMMEDIATE transaction).
pub fn apply_view_batch(
    conn: &mut Connection,
    import_id: i64,
    newest: bool,
    items: &[ViewItem],
    cache: &mut SubjectCache,
    now: UtcMillis,
) -> Result<BatchCounts> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    check_import(&tx, import_id, ImportKind::Youtube)?;
    ensure_sources(&tx)?;
    let prefix = id_prefix(ImportKind::Youtube);
    let mut counts = BatchCounts::default();
    let mut find = tx.prepare_cached(
        "SELECT id, hidden_by_import IS NOT NULL FROM media_views
         WHERE source_id = ?1 AND external_id = ?2",
    )?;
    let mut insert = tx.prepare_cached(
        "INSERT INTO media_views (subject_id, source_id, external_id, viewed_utc_ms,
                                  tz_offset_min, channel, created_utc_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) RETURNING id",
    )?;
    let mut member = tx.prepare_cached(
        "INSERT INTO file_import_views (import_id, view_id) VALUES (?1, ?2)
         ON CONFLICT DO NOTHING",
    )?;
    for item in items {
        let id = &item.external_id;
        let channel_ok = item.channel.as_deref().is_none_or(|c| {
            (1..=100).contains(&c.chars().count())
                && !c.chars().any(char::is_control)
                && !twologit_core::activity::looks_like_url_or_path(c)
        });
        if !id.starts_with(prefix)
            || id.len() > 256
            || item.viewed_ms < 0
            || twologit_core::activity::check_tz(item.tz_offset_min).is_err()
            || !channel_ok
        {
            counts.skipped_invalid += 1;
            continue;
        }
        let found: Option<(i64, bool)> = find
            .query_row(params![YOUTUBE_SOURCE, id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if let Some((view_id, hidden)) = found {
            if hidden && newest {
                tx.execute(
                    "UPDATE media_views SET hidden_by_import = NULL WHERE id = ?1",
                    [view_id],
                )?;
                counts.unhidden += 1;
            }
            member.execute(params![import_id, view_id])?;
            counts.already_present += 1;
            continue;
        }
        let subject_id = match cached_subject(&tx, cache, &item.subject, now) {
            Ok(sid) => sid,
            Err(Error::Invalid(_)) => {
                counts.skipped_invalid += 1;
                continue;
            }
            Err(e) => return Err(e),
        };
        let view_id: i64 = insert.query_row(
            params![
                subject_id,
                YOUTUBE_SOURCE,
                id,
                item.viewed_ms,
                item.tz_offset_min,
                item.channel,
                now
            ],
            |r| r.get(0),
        )?;
        member.execute(params![import_id, view_id])?;
        counts.inserted += 1;
    }
    drop((find, insert, member));
    tx.commit()?;
    Ok(counts)
}

// ---------------------------------------------------------------- mirror step

/// `[prefix, prefix with its last byte + 1)`: an index range over external ids.
fn prefix_range(prefix: &str) -> (String, String) {
    let mut end = prefix.as_bytes().to_vec();
    if let Some(last) = end.last_mut() {
        *last += 1;
    }
    (
        prefix.to_owned(),
        String::from_utf8(end).unwrap_or_default(),
    )
}

/// The mirror's plan: (shown plays of the format in the window, plays to
/// hide in total, the first `limit` of them; `limit` < 0 = all).
fn hide_plan(
    tx: &Connection,
    rec: &ImportRecord,
    kind: ImportKind,
    limit: i64,
) -> Result<(u64, u64, Vec<i64>)> {
    let (Some(from), Some(to)) = (rec.window_from_utc_ms, rec.window_to_utc_ms) else {
        return Ok((0, 0, Vec::new()));
    };
    let (lo, hi) = prefix_range(id_prefix(kind));
    let (source, visible_sql, missing_sql) = if kind == ImportKind::Youtube {
        (
            YOUTUBE_SOURCE,
            "SELECT count(*) FROM media_views AS v
             WHERE v.source_id = ?1 AND v.external_id >= ?2 AND v.external_id < ?3
               AND v.viewed_utc_ms BETWEEN ?4 AND ?5 AND v.hidden_by_import IS NULL",
            "FROM media_views AS v
             WHERE v.source_id = ?1 AND v.external_id >= ?2 AND v.external_id < ?3
               AND v.viewed_utc_ms BETWEEN ?4 AND ?5 AND v.hidden_by_import IS NULL
               AND NOT EXISTS (SELECT 1 FROM file_import_views AS f
                               WHERE f.import_id = ?6 AND f.view_id = v.id)",
        )
    } else {
        (
            SPOTIFY_SOURCE,
            "SELECT count(*) FROM activity_spans AS v
             WHERE v.source_id = ?1 AND v.external_id >= ?2 AND v.external_id < ?3
               AND v.start_utc_ms BETWEEN ?4 AND ?5
               AND NOT EXISTS (SELECT 1 FROM import_hidden AS h WHERE h.span_id = v.id)",
            "FROM activity_spans AS v
             WHERE v.source_id = ?1 AND v.external_id >= ?2 AND v.external_id < ?3
               AND v.start_utc_ms BETWEEN ?4 AND ?5
               AND NOT EXISTS (SELECT 1 FROM import_hidden AS h WHERE h.span_id = v.id)
               AND NOT EXISTS (SELECT 1 FROM file_import_spans AS f
                               WHERE f.import_id = ?6 AND f.span_id = v.id)",
        )
    };
    let visible: i64 =
        tx.query_row(visible_sql, params![source, lo, hi, from, to], |r| r.get(0))?;
    let total: i64 = tx.query_row(
        &format!("SELECT count(*) {missing_sql}"),
        params![source, lo, hi, from, to, rec.id],
        |r| r.get(0),
    )?;
    let mut stmt = tx.prepare(&format!("SELECT v.id {missing_sql} ORDER BY v.id LIMIT ?7"))?;
    let ids = stmt
        .query_map(params![source, lo, hi, from, to, rec.id, limit], |r| {
            r.get(0)
        })?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    Ok((visible as u64, total as u64, ids))
}

fn apply_hides(
    tx: &Connection,
    import_id: i64,
    kind: ImportKind,
    ids: &[i64],
    now: UtcMillis,
) -> Result<u64> {
    if kind == ImportKind::Youtube {
        let mut stmt = tx.prepare_cached(
            "UPDATE media_views SET hidden_by_import = ?1 WHERE id = ?2 AND hidden_by_import IS NULL",
        )?;
        let mut n = 0;
        for id in ids {
            n += stmt.execute(params![import_id, id])? as u64;
        }
        return Ok(n);
    }
    let mut n = 0;
    let mut affected_range: Option<(i64, i64)> = None;
    for &id in ids {
        let (start, end): (i64, i64) = tx.query_row(
            "SELECT start_utc_ms, coalesce(end_utc_ms, start_utc_ms) FROM activity_spans WHERE id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        affected_range =
            Some(affected_range.map_or((start, end), |(from, to)| (from.min(start), to.max(end))));
        let already_excluded = edits::span_correction(tx, id)?.excluded;
        if !already_excluded {
            edits::set_span_excluded_on(tx, id, true, None, None, now)?;
        }
        tx.execute(
            "INSERT INTO import_hidden (span_id, source_id, excluded_by_import, hidden_utc_ms)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (span_id) DO NOTHING",
            params![id, SPOTIFY_SOURCE, !already_excluded, now],
        )?;
        tx.execute(
            "INSERT INTO file_import_hides (span_id, import_id) VALUES (?1, ?2)
             ON CONFLICT (span_id) DO NOTHING",
            params![id, import_id],
        )?;
        n += 1;
    }
    if let Some((from, to)) = affected_range {
        crate::music_services::recheck_replaced(tx, from, to, now)?;
    }
    Ok(n)
}

/// Mirror step and end of a running import (one IMMEDIATE transaction):
/// `counts` are the engine's figures so far; hidden / pending are added
/// here. Returns the finished record (`done` or `guard`).
pub fn finish_import(
    conn: &mut Connection,
    import_id: i64,
    mut counts: ImportCounts,
    now: UtcMillis,
) -> Result<ImportRecord> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rec = require(&tx, import_id)?;
    if rec.state != ImportState::Running {
        return Err(Error::Conflict(format!(
            "import {import_id} is not running"
        )));
    }
    let kind = rec
        .kind
        .ok_or_else(|| ValidationError::new("import", "the file was not recognised"))?;
    let newest = is_newest(&tx, import_id, kind, rec.window_to_utc_ms.unwrap_or(0))?;
    let (state, message) = if !rec.mirror {
        (
            ImportState::Done,
            Some(
                "A single history file is only a part of an export: its plays were added and \
                 nothing was hidden. Import the whole ZIP to mirror deletions."
                    .to_owned(),
            ),
        )
    } else if newest {
        let (visible, h, ids) = hide_plan(&tx, &rec, kind, i64::from(MIRROR_HIDE_LIMIT) + 1)?;
        if (h > GUARD_MIN_HIDDEN && h * 100 > visible * GUARD_MAX_PERCENT)
            || h > u64::from(MIRROR_HIDE_LIMIT)
        {
            // Held for the user (or too many for one transaction: then
            // `accept_changes` applies it in steps).
            counts.pending_hide = h;
            (ImportState::Guard, Some(guard_message(h, visible)))
        } else {
            counts.hidden += apply_hides(&tx, import_id, kind, &ids, now)?;
            (ImportState::Done, None)
        }
    } else {
        (
            ImportState::Done,
            Some(
                "A newer export of this kind was imported before; this one only added \
                 what was missing and hid nothing."
                    .to_owned(),
            ),
        )
    };
    tx.execute(
        "UPDATE file_imports SET state = ?1, message = ?2, counts_json = ?3, finished_utc_ms = ?4
         WHERE id = ?5",
        params![
            state.as_str(),
            message.as_deref().map(clip),
            counts_json(&counts),
            now,
            import_id
        ],
    )?;
    let rec = require(&tx, import_id)?;
    tx.commit()?;
    Ok(rec)
}

fn guard_message(hide: u64, visible: u64) -> String {
    format!(
        "This file no longer contains {hide} of the {visible} plays imported earlier for the \
         time it covers. Nothing was hidden; accept the changes to hide them."
    )
}

/// One step of applying the hiding the guard held back (state `guard`; one
/// short IMMEDIATE transaction): hides up to `limit` plays. Returns the
/// record and whether more remain (the record stays `guard` with a smaller
/// `pending_hide` until the last step makes it `done`).
pub fn accept_changes_chunk(
    conn: &mut Connection,
    import_id: i64,
    limit: u32,
    now: UtcMillis,
) -> Result<(ImportRecord, bool)> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rec = require(&tx, import_id)?;
    if rec.state != ImportState::Guard || !rec.mirror {
        return Err(Error::Conflict(format!(
            "import {import_id} has no changes waiting"
        )));
    }
    let kind = rec
        .kind
        .ok_or_else(|| ValidationError::new("import", "the file was not recognised"))?;
    if !is_newest(&tx, import_id, kind, rec.window_to_utc_ms.unwrap_or(0))? {
        return Err(Error::Conflict(
            "a newer export of this kind was imported since; its changes apply instead".into(),
        ));
    }
    let (_, total, ids) = hide_plan(&tx, &rec, kind, i64::from(limit.max(1)))?;
    let mut counts = rec.counts;
    let hidden = apply_hides(&tx, import_id, kind, &ids, now)?;
    counts.hidden += hidden;
    counts.pending_hide = total.saturating_sub(ids.len() as u64);
    let more = counts.pending_hide > 0;
    if more {
        tx.execute(
            "UPDATE file_imports SET counts_json = ?1 WHERE id = ?2",
            params![counts_json(&counts), import_id],
        )?;
    } else {
        tx.execute(
            "UPDATE file_imports SET state = 'done', message = NULL, counts_json = ?1
             WHERE id = ?2",
            params![counts_json(&counts), import_id],
        )?;
    }
    let rec = require(&tx, import_id)?;
    tx.commit()?;
    Ok((rec, more))
}

/// Apply all the hiding the guard held back, step by step (tests and
/// small imports; the engine calls [`accept_changes_chunk`] itself).
pub fn accept_changes(
    conn: &mut Connection,
    import_id: i64,
    now: UtcMillis,
) -> Result<ImportRecord> {
    loop {
        let (rec, more) = accept_changes_chunk(conn, import_id, MIRROR_HIDE_LIMIT, now)?;
        if !more {
            return Ok(rec);
        }
    }
}

/// Most plays hidden in one transaction by the mirror (more are held as
/// `guard` and hidden in steps by [`accept_changes_chunk`]).
pub const MIRROR_HIDE_LIMIT: u32 = 5000;

/// What [`remove_import`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Removed {
    /// Plays / views deleted (no other import contained them).
    pub deleted: u64,
    /// Plays / views this import had hidden, shown again.
    pub shown_again: u64,
}

/// One step of removing a large import (one short IMMEDIATE transaction):
/// first show again up to `limit` plays it hid, then delete up to `limit`
/// of its plays / views that no other import contains. Returns (deleted,
/// whether more remain). The caller repeats it, then calls
/// [`remove_import`], so the writer is never held for long.
pub fn remove_import_chunk(
    conn: &mut Connection,
    import_id: i64,
    limit: u32,
    now: UtcMillis,
) -> Result<(u64, bool)> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rec = require(&tx, import_id)?;
    if rec.state == ImportState::Running {
        return Err(Error::Conflict(
            "the import is still running; cancel it first".into(),
        ));
    }
    let hidden: Vec<(i64, Option<bool>)> = {
        let mut stmt = tx.prepare(
            "SELECT f.span_id, h.excluded_by_import FROM file_import_hides AS f
             LEFT JOIN import_hidden AS h ON h.span_id = f.span_id
             WHERE f.import_id = ?1 LIMIT ?2",
        )?;
        stmt.query_map(params![import_id, limit], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    if !hidden.is_empty() {
        let n = hidden.len() as u64;
        for (span_id, by_import) in hidden {
            unhide_span(&tx, span_id, by_import == Some(true), now)?;
        }
        tx.commit()?;
        // Deletions (and possibly more of these) follow in the next steps.
        let _ = n;
        return Ok((0, true));
    }
    let spans = tx.execute(
        "DELETE FROM activity_spans WHERE source_id = ?3 AND id IN (
             SELECT f.span_id FROM file_import_spans AS f
             WHERE f.import_id = ?1
               AND NOT EXISTS (SELECT 1 FROM file_import_spans AS g
                               WHERE g.span_id = f.span_id AND g.import_id <> ?1)
             LIMIT ?2)",
        params![import_id, limit, SPOTIFY_SOURCE],
    )? as u64;
    let views = if spans < u64::from(limit) {
        tx.execute(
            "DELETE FROM media_views WHERE id IN (
                 SELECT f.view_id FROM file_import_views AS f
                 WHERE f.import_id = ?1
                   AND NOT EXISTS (SELECT 1 FROM file_import_views AS g
                                   WHERE g.view_id = f.view_id AND g.import_id <> ?1)
                 LIMIT ?2)",
            params![import_id, i64::from(limit) - spans as i64],
        )? as u64
    } else {
        0
    };
    tx.commit()?;
    let deleted = spans + views;
    Ok((deleted, deleted >= u64::from(limit)))
}

/// Remove an import (one IMMEDIATE transaction): show again what it hid,
/// delete its plays / views that no other import contains (with their
/// corrections and tags), delete the row. A running import cannot be
/// removed (cancel it first): [`Error::Conflict`].
pub fn remove_import(conn: &mut Connection, import_id: i64, now: UtcMillis) -> Result<Removed> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let rec = require(&tx, import_id)?;
    if rec.state == ImportState::Running {
        return Err(Error::Conflict(
            "the import is still running; cancel it first".into(),
        ));
    }
    let mut removed = Removed::default();
    let hidden: Vec<(i64, Option<bool>)> = {
        let mut stmt = tx.prepare(
            "SELECT f.span_id, h.excluded_by_import FROM file_import_hides AS f
             LEFT JOIN import_hidden AS h ON h.span_id = f.span_id
             WHERE f.import_id = ?1",
        )?;
        stmt.query_map([import_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    for (span_id, by_import) in hidden {
        unhide_span(&tx, span_id, by_import == Some(true), now)?;
        removed.shown_again += 1;
    }
    removed.shown_again += tx.execute(
        "UPDATE media_views SET hidden_by_import = NULL WHERE hidden_by_import = ?1",
        [import_id],
    )? as u64;
    removed.deleted += tx.execute(
        "DELETE FROM activity_spans
         WHERE id IN (SELECT span_id FROM file_import_spans WHERE import_id = ?1)
           AND source_id = ?2
           AND NOT EXISTS (SELECT 1 FROM file_import_spans AS f
                           WHERE f.span_id = activity_spans.id AND f.import_id <> ?1)",
        params![import_id, SPOTIFY_SOURCE],
    )? as u64;
    removed.deleted += tx.execute(
        "DELETE FROM media_views
         WHERE id IN (SELECT view_id FROM file_import_views WHERE import_id = ?1)
           AND NOT EXISTS (SELECT 1 FROM file_import_views AS f
                           WHERE f.view_id = media_views.id AND f.import_id <> ?1)",
        [import_id],
    )? as u64;
    // Music-service plays this import's plays replaced (Last.fm copies,
    // Spotify live plays seen after the import): shown again only now that
    // the plays are gone, and only where no other Spotify copy (another
    // import containing the play, Spotify live) is left.
    if let (Some(from), Some(to)) = (rec.window_from_utc_ms, rec.window_to_utc_ms) {
        removed.shown_again += crate::music_services::recheck_replaced(&tx, from, to, now)?;
    }
    tx.execute("DELETE FROM file_imports WHERE id = ?1", [import_id])?;
    tx.commit()?;
    Ok(removed)
}

/// Whether a kind of the same service was already imported (for messages).
pub fn has_other_format(conn: &Connection, kind: ImportKind) -> Result<bool> {
    let mut stmt =
        conn.prepare("SELECT DISTINCT kind FROM file_imports WHERE state IN ('done', 'guard')")?;
    let kinds = stmt
        .query_map([], |r| r.get::<_, Option<String>>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(kinds
        .into_iter()
        .flatten()
        .filter_map(|k| ImportKind::parse(&k))
        .any(|k| k != kind && same_service(k, kind)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlap_rule() {
        assert!(mostly_overlaps(0, 100, 0, 100));
        assert!(mostly_overlaps(0, 100, 40, 200), "60 of the shorter 100");
        assert!(!mostly_overlaps(0, 100, 60, 200), "40 of 100");
        assert!(!mostly_overlaps(0, 100, 100, 200), "touching");
        assert!(
            mostly_overlaps(0, 1000, 10, 20),
            "a short live stretch inside"
        );
    }

    #[test]
    fn prefixes_are_index_ranges() {
        assert_eq!(prefix_range("sx:"), ("sx:".into(), "sx;".into()));
        for k in ImportKind::ALL {
            assert_eq!(id_prefix(*k).len(), 3);
        }
        assert!(same_service(
            ImportKind::SpotifyAccount,
            ImportKind::SpotifyExtended
        ));
        assert!(!same_service(
            ImportKind::Youtube,
            ImportKind::SpotifyExtended
        ));
    }
}
