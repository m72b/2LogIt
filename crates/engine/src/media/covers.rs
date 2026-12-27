//! Song covers from Windows' media controls (ADR 0005, protocol 10).
//!
//! * **When**: once per watch, when a music item of a media-controls
//!   session has counted (the 30 s rule) and still plays
//!   ([`super::tracker::CoverRequest`]); never for video, never by polling.
//!   Nothing is read when a usable cover is already known for the track
//!   ([`CoverCache::has`]).
//! * **Race** (apps update the title before the thumbnail): the session's
//!   item is re-read before and after the thumbnail and both must still be
//!   the requested item and playing. A thumbnail whose SHA-256 digest is
//!   already kept (stored, in memory, or last accepted on that session) for
//!   another track is refused unless both name the same album of the same
//!   album artist / artist (`CoverRelease::may_share_image`): it is the
//!   previous track's art still shown after the title changed (or a generic
//!   placeholder). A changed, paused or ended item is skipped.
//! * **One cover per track**, with the album it was captured under; a track
//!   later played under another album keeps its first cover (the dashboard
//!   uses a cover for an album only when the names match).
//! * **Bounds**: one overall [`CAPTURE_BUDGET`] for the three reads (each
//!   WinRT wait is cancelled at the deadline, like every media-controls
//!   read), at most [`MAX_COVER_BYTES`], only PNG / JPEG / WebP by magic
//!   bytes; nothing is decoded.
//! * **Where**: the writer thread stores it ([`CoverStore`]): covers of the
//!   Spotify app only in memory ([`CoverCache`], at most [`MEMORY_ENTRIES`]
//!   and [`MEMORY_MAX_BYTES`] for [`MEMORY_TTL`], gone when the engine
//!   stops; Spotify's terms forbid persistent copies), all others in
//!   `song_covers` (64 MiB cap, oldest first). Excluded tracks, artists and
//!   apps keep nothing.
//! * No titles, keys, URLs or paths are logged.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rusqlite::Connection;
use sha2::{Digest as _, Sha256};
use twologit_core::cover::{CoverMime, CoverRelease, ImageWitnesses, MAX_COVER_BYTES};
use twologit_core::query::{
    MAX_SONG_COVER_IDS, SONG_COVERS_RESPONSE_BUDGET, SongCover, SongCoverEntry, SongCoverSource,
    SongCovers, SongCoversQuery,
};
use twologit_core::{UtcMillis, ValidationError};
use twologit_storage::song_covers::{self, IndexEntry, NewCover, SaveOutcome};
use twologit_storage::{Clock, Error as StorageError, WriterClient};

use super::SessionBackend;
use super::classify;
use super::tracker::{CoverRequest, PlayStatus, SessionInfo};

/// All reads of one capture (item, thumbnail, item again) share this.
pub const CAPTURE_BUDGET: Duration = Duration::from_millis(1000);
/// Spotify covers held in memory.
pub const MEMORY_ENTRIES: usize = 24;
/// Total size of the Spotify covers in memory (the engine's RAM budget is
/// 40 MB; Spotify's thumbnails are normally a few dozen KB each).
pub const MEMORY_MAX_BYTES: usize = 4 * 1024 * 1024;
/// How long a Spotify cover stays in memory.
pub const MEMORY_TTL: Duration = Duration::from_secs(24 * 3600);
/// Track keys remembered as having a stored cover (beyond it the index is
/// dropped; the store still refuses a second cover per track).
const MAX_INDEX: usize = 20_000;
/// Tracks remembered as refused (beyond it the memory starts over).
const MAX_REFUSED: usize = 256;
/// Generic images held in memory (the database keeps the newest 256).
const MAX_GENERIC: usize = 512;
/// Images whose albums are counted (same artist, different albums).
const MAX_WITNESSES: usize = 64;

/// What reading a session's thumbnail gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThumbRead {
    Bytes(Vec<u8>),
    /// The stream is larger than allowed (not read).
    TooLarge,
    /// No thumbnail, the session is gone, or a read failed.
    Unavailable,
    /// The deadline passed (the request was cancelled).
    TimedOut,
}

/// Why a capture was skipped (for tests and debug logs; no names).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    Disabled,
    Known,
    ItemChanged,
    NotPlaying,
    NoThumbnail,
    TooLarge,
    TimedOut,
    NotAnImage,
    StaleImage,
    /// Refused earlier in this run for the same image, which still belongs
    /// to another track: not read again.
    RefusedBefore,
    /// The app's generic picture (a placeholder shown for many songs).
    GenericImage,
}

impl Skip {
    fn as_str(self) -> &'static str {
        match self {
            Skip::Disabled => "covers off",
            Skip::Known => "already known",
            Skip::ItemChanged => "the item changed",
            Skip::NotPlaying => "not playing",
            Skip::NoThumbnail => "no thumbnail",
            Skip::TooLarge => "too large",
            Skip::TimedOut => "timed out",
            Skip::NotAnImage => "not a PNG, JPEG or WebP image",
            Skip::StaleImage => "the previous track's image",
            Skip::RefusedBefore => "refused before with the same image",
            Skip::GenericImage => "a generic image (placeholder)",
        }
    }
}

/// A cover taken from a session, on its way to the writer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedCover {
    pub key: String,
    pub app: String,
    pub mime: CoverMime,
    pub data: Vec<u8>,
    /// SHA-256 of `data`.
    pub digest: Digest,
    /// The album (and its owner) the track played under.
    pub release: CoverRelease,
    /// From the Spotify app: memory only.
    pub spotify: bool,
    /// [`CoverCache::generation`] when it was read: a cover read before the
    /// setting was switched off is dropped.
    pub generation: u64,
}

/// Receives captured covers (the engine stores them on the writer thread).
pub trait CoverSink: Send {
    fn captured(&self, cover: CapturedCover);
    /// The index says `key` has a stored cover: check it (and forget the
    /// entry if the cover is gone, so the next counted watch reads it).
    fn verify(&self, _key: &str) {}
    /// `digest` proved generic (seen from `app`): forget and refuse it.
    fn generic(&self, _digest: Digest, _app: &str, _generation: u64) {}
}

// ------------------------------------------------------------------ cache

/// SHA-256 of a cover's bytes.
pub type Digest = [u8; 32];

pub fn digest(bytes: &[u8]) -> Digest {
    Sha256::digest(bytes).into()
}

/// The first 8 bytes of a digest in hex (logs: identifies a picture across
/// lines, reveals nothing about it).
fn short_digest(d: &Digest) -> String {
    d[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// A stored cover as the index knows it (no bytes).
#[derive(Debug, Clone)]
struct Indexed {
    digest: Digest,
    release: CoverRelease,
}

/// A Spotify cover held in memory.
#[derive(Debug, Clone)]
pub struct MemCover {
    pub subject_id: i64,
    pub key: String,
    pub app: String,
    pub mime: CoverMime,
    pub data: Arc<[u8]>,
    pub digest: Digest,
    pub release: CoverRelease,
    at: Instant,
}

#[derive(Default)]
struct CacheInner {
    enabled: bool,
    generation: u64,
    stored: HashMap<String, Indexed>,
    memory: VecDeque<MemCover>,
    /// Digests of generic images (an app's placeholder): never a cover.
    generic: HashMap<Digest, UtcMillis>,
}

/// Shared by the media thread (what is known), the writer (what is kept)
/// and the reader (what is shown). Short locks only, never held during I/O.
pub struct CoverCache {
    inner: Mutex<CacheInner>,
}

impl Default for CoverCache {
    fn default() -> Self {
        Self::new(true)
    }
}

impl CoverCache {
    pub fn new(enabled: bool) -> Self {
        Self {
            inner: Mutex::new(CacheInner {
                enabled,
                ..CacheInner::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CacheInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The current generation, or `None` while song covers are off.
    pub fn generation(&self) -> Option<u64> {
        let inner = self.lock();
        inner.enabled.then_some(inner.generation)
    }

    /// Switch on or off. Off forgets everything held in memory (the caller
    /// deletes the stored covers). Every change starts a new generation.
    pub fn set_enabled(&self, on: bool) {
        let mut inner = self.lock();
        if inner.enabled == on {
            return;
        }
        inner.enabled = on;
        inner.generation += 1;
        if !on {
            inner.memory.clear();
            inner.stored.clear();
            inner.generic.clear();
        }
    }

    pub fn enabled(&self) -> bool {
        self.lock().enabled
    }

    /// A usable cover is known for the track `key` (stored, or in memory
    /// and not expired).
    pub fn has(&self, key: &str) -> bool {
        self.has_at(key, Instant::now())
    }

    fn has_at(&self, key: &str, now: Instant) -> bool {
        let inner = self.lock();
        inner.stored.contains_key(key)
            || inner
                .memory
                .iter()
                .any(|m| m.key == key && now.saturating_duration_since(m.at) < MEMORY_TTL)
    }

    /// Replace the index of stored covers.
    pub fn set_stored(&self, entries: impl IntoIterator<Item = IndexEntry>) {
        let mut inner = self.lock();
        inner.stored = entries
            .into_iter()
            .filter_map(|e| {
                let digest = Digest::try_from(e.digest.as_slice()).ok()?;
                Some((
                    e.key,
                    Indexed {
                        digest,
                        release: e.release,
                    },
                ))
            })
            .take(MAX_INDEX)
            .collect();
    }

    /// Whether `digest` is kept (stored or in memory) for a track other
    /// than `key` whose release may not share an image with `release`.
    pub fn image_of_another_track(
        &self,
        key: &str,
        digest: &Digest,
        release: &CoverRelease,
    ) -> bool {
        self.holder(key, digest, release).is_some()
    }

    /// The release of a track other than `key` that keeps `digest` and may
    /// not share it with `release`.
    fn holder(&self, key: &str, digest: &Digest, release: &CoverRelease) -> Option<CoverRelease> {
        let inner = self.lock();
        let conflict = |k: &str, d: &Digest, r: &CoverRelease| {
            k != key && d == digest && !r.may_share_image(release)
        };
        inner
            .stored
            .iter()
            .find(|(k, i)| conflict(k, &i.digest, &i.release))
            .map(|(_, i)| i.release.clone())
            .or_else(|| {
                inner
                    .memory
                    .iter()
                    .find(|m| conflict(&m.key, &m.digest, &m.release))
                    .map(|m| m.release.clone())
            })
    }

    /// Replace the known generic images (digest, when it was marked).
    pub fn set_generic(&self, digests: impl IntoIterator<Item = (Vec<u8>, UtcMillis)>) {
        let mut inner = self.lock();
        inner.generic = digests
            .into_iter()
            .filter_map(|(d, at)| Some((Digest::try_from(d.as_slice()).ok()?, at)))
            .collect();
    }

    /// Whether `digest` is a generic image (marked less than
    /// [`song_covers::GENERIC_TTL_MS`] ago: a mark is never permanent).
    pub fn is_generic(&self, digest: &Digest) -> bool {
        self.is_generic_at(digest, twologit_storage::clock::system_now_ms())
    }

    fn is_generic_at(&self, digest: &Digest, now: UtcMillis) -> bool {
        let mut inner = self.lock();
        match inner.generic.get(digest) {
            Some(at) if now.saturating_sub(*at) < song_covers::GENERIC_TTL_MS => true,
            Some(_) => {
                inner.generic.remove(digest);
                false
            }
            None => false,
        }
    }

    /// How many tracks keep `digest` (stored or in memory). Two or more
    /// can only be one album's art legitimately shared.
    fn holders(&self, digest: &Digest) -> usize {
        let inner = self.lock();
        inner
            .stored
            .values()
            .filter(|i| i.digest == *digest)
            .count()
            + inner.memory.iter().filter(|m| m.digest == *digest).count()
    }

    /// `digest` is generic: forget every cover using it (memory and index;
    /// the caller deletes the stored ones).
    fn forget_generic(&self, digest: &Digest) {
        let mut inner = self.lock();
        if inner.generic.len() >= MAX_GENERIC {
            inner.generic.clear();
        }
        inner
            .generic
            .insert(*digest, twologit_storage::clock::system_now_ms());
        inner.stored.retain(|_, i| i.digest != *digest);
        inner.memory.retain(|m| m.digest != *digest);
    }

    /// After a save: `evicted` are gone (readable again at their next
    /// counted watch), `key` is stored unless it was evicted itself or the
    /// setting changed meanwhile.
    fn mark_stored(&self, generation: u64, cover: &CapturedCover, evicted: &[String]) {
        let key = cover.key.as_str();
        let mut inner = self.lock();
        for k in evicted {
            inner.stored.remove(k);
        }
        if !inner.enabled || inner.generation != generation || evicted.iter().any(|k| k == key) {
            return;
        }
        if inner.stored.len() >= MAX_INDEX {
            inner.stored.clear();
        }
        inner.stored.insert(
            key.to_owned(),
            Indexed {
                digest: cover.digest,
                release: cover.release.clone(),
            },
        );
    }

    /// Add one stored cover to the index (if `generation` is current).
    fn put_index(&self, generation: u64, entry: IndexEntry) {
        let mut inner = self.lock();
        if !inner.enabled || inner.generation != generation {
            return;
        }
        let Ok(digest) = Digest::try_from(entry.digest.as_slice()) else {
            return;
        };
        if inner.stored.len() >= MAX_INDEX {
            inner.stored.clear();
        }
        inner.stored.insert(
            entry.key,
            Indexed {
                digest,
                release: entry.release,
            },
        );
    }

    /// The index said `key` is stored; the database says it is not.
    fn forget_stored(&self, key: &str) {
        self.lock().stored.remove(key);
    }

    fn is_stored(&self, key: &str) -> bool {
        self.lock().stored.contains_key(key)
    }

    /// Hold a Spotify cover (only if `generation` is still current).
    fn put_memory(&self, generation: u64, cover: MemCover) -> bool {
        let mut inner = self.lock();
        if !inner.enabled || inner.generation != generation {
            return false;
        }
        let now = cover.at;
        inner.memory.retain(|m| {
            m.subject_id != cover.subject_id && now.saturating_duration_since(m.at) < MEMORY_TTL
        });
        inner.memory.push_back(cover);
        while inner.memory.len() > MEMORY_ENTRIES
            || inner.memory.iter().map(|m| m.data.len()).sum::<usize>() > MEMORY_MAX_BYTES
        {
            inner.memory.pop_front();
        }
        true
    }

    /// The Spotify cover of `subject_id` held in memory, if not expired.
    pub fn memory(&self, subject_id: i64) -> Option<MemCover> {
        self.memory_at(subject_id, Instant::now())
    }

    fn memory_at(&self, subject_id: i64, now: Instant) -> Option<MemCover> {
        let mut inner = self.lock();
        inner
            .memory
            .retain(|m| now.saturating_duration_since(m.at) < MEMORY_TTL);
        inner
            .memory
            .iter()
            .find(|m| m.subject_id == subject_id)
            .cloned()
    }

    /// Number of covers in memory (tests, diagnostics).
    pub fn memory_len(&self) -> usize {
        self.lock().memory.len()
    }

    /// Keep only the memory covers `keep` accepts.
    fn retain_memory(&self, mut keep: impl FnMut(&MemCover) -> bool) {
        let mut inner = self.lock();
        inner.memory.retain(|m| keep(m));
    }

    /// Keep only memory covers that may still be shown (runs on the writer
    /// connection after an exclusion) and reload the stored index.
    pub fn after_exclusion(&self, conn: &Connection) {
        let memory: Vec<(i64, String)> = self
            .lock()
            .memory
            .iter()
            .map(|m| (m.subject_id, m.app.clone()))
            .collect();
        let mut gone = HashSet::new();
        for (id, app) in memory {
            if !song_covers::eligible_subject(conn, id, Some(&app)).unwrap_or(false) {
                gone.insert(id);
            }
        }
        self.retain_memory(|m| !gone.contains(&m.subject_id));
        match song_covers::stored_index(conn) {
            Ok(entries) => self.set_stored(entries),
            Err(e) => tracing::warn!(error = %e, "could not reload the song cover index"),
        }
    }
}

// ------------------------------------------------------------------ capture

/// The `music_track` key, release and play state a session reports now.
fn identity(info: &SessionInfo) -> Option<(String, CoverRelease, bool)> {
    let app = classify::app_key(&info.app_id);
    let item = classify::classify_session(&info.media, app.as_deref())?;
    if item.subject.kind != twologit_core::SubjectKind::MusicTrack {
        return None;
    }
    let release = classify::release_of(&item);
    Some((
        item.subject.canonical_key,
        release,
        info.status == PlayStatus::Playing,
    ))
}

fn remaining(deadline: Instant) -> Option<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    (!left.is_zero()).then_some(left)
}

/// Check that `session` still reports the requested item and plays.
fn same_item(
    backend: &mut dyn SessionBackend,
    req: &CoverRequest,
    deadline: Instant,
) -> Result<(), Skip> {
    let left = remaining(deadline).ok_or(Skip::TimedOut)?;
    let info = backend
        .session_now(req.session, left)
        .ok_or(Skip::ItemChanged)?;
    let (key, release, playing) = identity(&info).ok_or(Skip::ItemChanged)?;
    if key != req.key || release != req.release {
        return Err(Skip::ItemChanged);
    }
    if !playing {
        return Err(Skip::NotPlaying);
    }
    Ok(())
}

/// Read one session's cover for `req`, bounded by `deadline`.
pub fn read_cover(
    backend: &mut dyn SessionBackend,
    req: &CoverRequest,
    deadline: Instant,
) -> Result<(CoverMime, Vec<u8>), Skip> {
    same_item(backend, req, deadline)?;
    let left = remaining(deadline).ok_or(Skip::TimedOut)?;
    let bytes = match backend.read_thumbnail(req.session, MAX_COVER_BYTES, left) {
        ThumbRead::Bytes(b) => b,
        ThumbRead::TooLarge => return Err(Skip::TooLarge),
        ThumbRead::Unavailable => return Err(Skip::NoThumbnail),
        ThumbRead::TimedOut => return Err(Skip::TimedOut),
    };
    if bytes.len() > MAX_COVER_BYTES {
        return Err(Skip::TooLarge);
    }
    // The item may have changed while the image was read.
    same_item(backend, req, deadline)?;
    let mime = CoverMime::sniff(&bytes).ok_or(Skip::NotAnImage)?;
    Ok((mime, bytes))
}

/// The last cover accepted on a session.
struct Last {
    digest: Digest,
    key: String,
    release: CoverRelease,
}

/// The media thread's side: reads covers for requests and hands them on.
pub struct MediaCovers {
    cache: Arc<CoverCache>,
    sink: Box<dyn CoverSink>,
    last: HashMap<u64, Last>,
    /// Tracks refused as `StaleImage` in this run, with the image they got.
    refused: HashMap<String, Digest>,
    /// Images refused for another track of the same artist: the distinct
    /// albums they were seen for (bounded).
    witnesses: HashMap<Digest, ImageWitnesses>,
}

impl MediaCovers {
    pub fn new(cache: Arc<CoverCache>, sink: Box<dyn CoverSink>) -> Self {
        Self {
            cache,
            sink,
            last: HashMap::new(),
            refused: HashMap::new(),
            witnesses: HashMap::new(),
        }
    }

    /// Song covers were switched off (or the media controls stopped).
    pub fn reset(&mut self) {
        self.last.clear();
        self.refused.clear();
        self.witnesses.clear();
    }

    /// Whether image `d` belongs to another track for `req` (kept in the
    /// store index or memory, or last accepted on this session).
    fn conflicts(&self, req: &CoverRequest, d: &Digest) -> bool {
        self.holder(req, d).is_some()
    }

    /// The release of the other track that has image `d`, if any.
    fn holder(&self, req: &CoverRequest, d: &Digest) -> Option<CoverRelease> {
        self.cache.holder(&req.key, d, &req.release).or_else(|| {
            self.last
                .get(&req.session)
                .filter(|last| {
                    last.digest == *d
                        && last.key != req.key
                        && !last.release.may_share_image(&req.release)
                })
                .map(|last| last.release.clone())
        })
    }

    /// Image `d` of `req` belongs to another track (`holder`): together with
    /// the releases it was already seen for, is that proof that the image
    /// is generic (see [`ImageWitnesses`])?
    fn proves_generic(&mut self, req: &CoverRequest, d: &Digest, holder: &CoverRelease) -> bool {
        if self.witnesses.len() >= MAX_WITNESSES && !self.witnesses.contains_key(d) {
            self.witnesses.clear();
        }
        let seen = self.witnesses.entry(*d).or_default();
        seen.add(holder);
        seen.add(&req.release);
        let proven = seen.proves_generic();
        // Art already shared by several songs of one album is real album
        // art: never thrown away because a stuck app shows it elsewhere.
        let generic = self.cache.holders(d) < 2 && proven;
        if generic {
            self.witnesses.remove(d);
        }
        generic
    }

    /// Forget sessions that are gone (`live` are the current ids).
    pub fn retain_sessions(&mut self, live: &[u64]) {
        self.last.retain(|id, _| live.contains(id));
    }

    /// Handle the tracker's requests (normally one).
    pub fn process(&mut self, backend: &mut dyn SessionBackend, requests: Vec<CoverRequest>) {
        for req in requests {
            if let Err(skip) = self.capture(backend, &req) {
                tracing::debug!(reason = skip.as_str(), app = %req.app, "song cover skipped");
            }
        }
    }

    /// Read, check and hand on one cover.
    pub fn capture(
        &mut self,
        backend: &mut dyn SessionBackend,
        req: &CoverRequest,
    ) -> Result<(), Skip> {
        let generation = self.cache.generation().ok_or(Skip::Disabled)?;
        if self.cache.has(&req.key) {
            if self.cache.is_stored(&req.key) {
                // Self-healing index: a cover that is gone is read again at
                // the next counted watch.
                self.sink.verify(&req.key);
            }
            return Err(Skip::Known);
        }
        // Refused before with an image that still belongs to another track:
        // reading again would only give the same refusal.
        if let Some(d) = self.refused.get(&req.key) {
            if self.cache.is_generic(d) || self.conflicts(req, d) {
                return Err(Skip::RefusedBefore);
            }
        }
        let deadline = Instant::now() + CAPTURE_BUDGET;
        let started = Instant::now();
        let (mime, data) = read_cover(backend, req, deadline)?;
        let read_ms = started.elapsed().as_millis() as u64;
        let d = digest(&data);
        let short = short_digest(&d);
        let refuse = |this: &mut Self| {
            if this.refused.len() >= MAX_REFUSED {
                this.refused.clear();
            }
            this.refused.insert(req.key.clone(), d);
        };
        // A browser's picture with transparency: its placeholder (Chrome's
        // logo), not artwork, which browsers hand on opaque. Recognised the
        // first time, from the PNG header alone.
        if classify::is_browser(&req.app)
            && mime == CoverMime::Png
            && twologit_core::cover::png_declares_alpha(&data)
        {
            refuse(self);
            tracing::debug!(app = %req.app, digest = %short, "song cover image is transparent (a placeholder)");
            return Err(Skip::GenericImage);
        }
        if self.cache.is_generic(&d) {
            refuse(self);
            tracing::debug!(app = %req.app, digest = %short, "song cover image is generic");
            return Err(Skip::GenericImage);
        }
        if let Some(holder) = self.holder(req, &d) {
            refuse(self);
            if self.proves_generic(req, &d, &holder) {
                // The same picture for songs that cannot share art, read at
                // a counted watch (>= 30 s after the change, so not the
                // title-before-image race): the app's placeholder.
                self.cache.forget_generic(&d);
                self.sink.generic(d, &req.app, generation);
                self.last.retain(|_, l| l.digest != d);
                tracing::debug!(app = %req.app, digest = %short, "song cover image proved generic");
                return Err(Skip::GenericImage);
            }
            tracing::debug!(app = %req.app, digest = %short, "song cover image belongs to another track");
            return Err(Skip::StaleImage);
        }
        self.refused.remove(&req.key);
        self.last.insert(
            req.session,
            Last {
                digest: d,
                key: req.key.clone(),
                release: req.release.clone(),
            },
        );
        let data_len = data.len();
        self.sink.captured(CapturedCover {
            key: req.key.clone(),
            app: req.app.clone(),
            mime,
            data,
            digest: d,
            release: req.release.clone(),
            spotify: classify::is_spotify(&req.app),
            generation,
        });
        tracing::debug!(
            app = %req.app,
            mime = mime.as_str(),
            bytes = data_len,
            digest = %short,
            read_ms,
            "song cover captured"
        );
        Ok(())
    }
}

// ------------------------------------------------------------------ store

/// Stores captured covers on the writer thread.
#[derive(Clone)]
pub struct CoverStore {
    pub writer: WriterClient,
    pub cache: Arc<CoverCache>,
    pub clock: Arc<dyn Clock>,
    /// Total size cap of stored covers (normally
    /// `song_covers::TOTAL_CAP_BYTES`).
    pub cap_bytes: i64,
}

impl CoverStore {
    /// Runs on the writer connection (after the queued span events, so the
    /// track's subject exists).
    pub fn save(&self, conn: &mut Connection, cover: CapturedCover) {
        if self.cache.generation() != Some(cover.generation) {
            return;
        }
        if self.cache.is_generic(&cover.digest)
            || self
                .cache
                .image_of_another_track(&cover.key, &cover.digest, &cover.release)
        {
            tracing::debug!("song cover not kept: generic or another track's image");
            return;
        }
        if cover.spotify {
            // Memory only: resolve the track (and check exclusions), never
            // write the bytes.
            let other = song_covers::image_of_another_track(
                conn,
                &cover.key,
                &cover.digest,
                &cover.release,
            );
            if !matches!(other, Ok(false)) {
                tracing::debug!("song cover not kept: the image belongs to another track");
                return;
            }
            match song_covers::eligible_track(conn, &cover.key, &cover.app) {
                Ok(Some(subject_id)) => {
                    let held = self.cache.put_memory(
                        cover.generation,
                        MemCover {
                            subject_id,
                            key: cover.key,
                            app: cover.app,
                            mime: cover.mime,
                            data: cover.data.into(),
                            digest: cover.digest,
                            release: cover.release,
                            at: Instant::now(),
                        },
                    );
                    if held {
                        tracing::debug!("song cover held in memory");
                    }
                }
                Ok(None) => tracing::debug!("song cover not kept: track missing or excluded"),
                Err(e) => tracing::warn!(error = %e, "could not check a song cover's track"),
            }
            return;
        }
        let now = self.clock.now_ms();
        let new = NewCover {
            key: &cover.key,
            app_key: &cover.app,
            data: &cover.data,
            digest: &cover.digest,
            release: &cover.release,
        };
        match song_covers::save(conn, new, now, self.cap_bytes) {
            Ok(SaveOutcome::Saved { evicted, .. }) => {
                self.cache.mark_stored(cover.generation, &cover, &evicted);
                tracing::debug!(evicted = evicted.len(), "song cover stored");
            }
            Ok(SaveOutcome::AlreadyStored) => {
                // The index learns the stored cover (its own digest, not
                // this capture's).
                if let Ok(Some(entry)) = song_covers::index_entry(conn, &cover.key) {
                    self.cache.put_index(cover.generation, entry);
                }
            }
            Ok(SaveOutcome::GenericImage) => {
                tracing::debug!("song cover not kept: a generic image");
            }
            Ok(SaveOutcome::ImageOfAnotherTrack) => {
                tracing::debug!("song cover not kept: the image belongs to another track");
            }
            Ok(SaveOutcome::NotEligible) => {
                tracing::debug!("song cover not kept: track missing or excluded");
            }
            Err(e) => tracing::warn!(error = %e, "could not store a song cover"),
        }
    }

    /// Song covers switched on or off (the config is already written). Off
    /// forgets memory at once and deletes every stored cover.
    pub fn set_enabled(&self, on: bool) {
        if on == self.cache.enabled() {
            return;
        }
        self.cache.set_enabled(on);
        if on {
            let cache = self.cache.clone();
            let _ = self.writer.exec(move |conn| {
                if let Ok(entries) = song_covers::stored_index(conn) {
                    cache.set_stored(entries);
                }
            });
            return;
        }
        let queued = self
            .writer
            .exec(|conn| match song_covers::delete_all(conn) {
                Ok(n) => tracing::info!(covers = n, "song covers switched off; deleted"),
                Err(e) => tracing::error!(error = %e, "could not delete the song covers"),
            });
        if queued.is_err() {
            tracing::warn!("song covers could not be deleted: the writer has stopped");
        }
    }
}

impl CoverSink for CoverStore {
    fn captured(&self, cover: CapturedCover) {
        let store = self.clone();
        if self
            .writer
            .exec(move |conn| store.save(conn, cover))
            .is_err()
        {
            tracing::debug!("song cover dropped: the writer has stopped");
        }
    }

    fn verify(&self, key: &str) {
        let cache = self.cache.clone();
        let key = key.to_owned();
        let _ = self
            .writer
            .exec(move |conn| match song_covers::has_key(conn, &key) {
                Ok(true) => {}
                Ok(false) => {
                    cache.forget_stored(&key);
                    tracing::debug!("song cover index entry was stale; forgotten");
                }
                Err(e) => tracing::warn!(error = %e, "could not check the song cover index"),
            });
    }

    fn generic(&self, digest: Digest, app: &str, generation: u64) {
        // The media thread already forgot it in memory and the index (the
        // reader stops showing it); the database follows in a writer job.
        if self.cache.generation() != Some(generation) {
            return;
        }
        let app = app.to_owned();
        let clock = self.clock.clone();
        let _ = self.writer.exec(move |conn| {
            match song_covers::mark_generic(conn, &digest, &app, clock.now_ms()) {
                Ok(keys) => tracing::info!(
                    deleted = keys.len(),
                    "a generic picture was recognised; covers using it deleted"
                ),
                Err(e) => tracing::warn!(error = %e, "could not remember a generic picture"),
            }
        });
    }
}

// ------------------------------------------------------------------ answer

fn data_uri(mime: CoverMime, data: &[u8]) -> String {
    let mut s = String::with_capacity(32 + data.len().div_ceil(3) * 4);
    s.push_str("data:");
    s.push_str(mime.as_str());
    s.push_str(";base64,");
    STANDARD.encode_string(data, &mut s);
    s
}

/// `get_song_covers` (reader thread): memory first (Spotify), then the
/// database; exclusions checked for both; the answer stays within
/// [`SONG_COVERS_RESPONSE_BUDGET`].
pub fn answer(
    conn: &Connection,
    query: &SongCoversQuery,
    cache: &CoverCache,
) -> twologit_storage::Result<SongCovers> {
    let ids = &query.subject_ids;
    if ids.is_empty() || ids.len() > MAX_SONG_COVER_IDS || ids.iter().any(|id| *id <= 0) {
        return Err(StorageError::Invalid(ValidationError::new(
            "subject_ids",
            format!("give 1 to {MAX_SONG_COVER_IDS} positive subject ids"),
        )));
    }
    let mut seen = HashSet::new();
    let mut out = SongCovers {
        items: Vec::new(),
        deferred: Vec::new(),
    };
    let mut used = 0usize;
    let mut any = false;
    for &id in ids.iter().filter(|id| seen.insert(**id)) {
        let cover = if !cache.enabled() {
            None
        } else if let Some(m) = cache
            .memory(id)
            .filter(|m| song_covers::eligible_subject(conn, id, Some(&m.app)).unwrap_or(false))
        {
            Some((
                m.mime,
                m.data.to_vec(),
                m.release.album.clone(),
                SongCoverSource::Spotify,
            ))
        } else {
            song_covers::cover(conn, id)?
                .map(|c| (c.mime, c.data, c.album, SongCoverSource::Windows))
        };
        let Some((mime, data, album, source)) = cover else {
            out.items.push(SongCoverEntry {
                subject_id: id,
                cover: None,
            });
            continue;
        };
        let uri = data_uri(mime, &data);
        if any && used + uri.len() > SONG_COVERS_RESPONSE_BUDGET {
            out.deferred.push(id);
            continue;
        }
        used += uri.len();
        any = true;
        out.items.push(SongCoverEntry {
            subject_id: id,
            cover: Some(SongCover {
                mime: mime.as_str().to_owned(),
                data_uri: uri,
                source,
                exportable: source != SongCoverSource::Spotify,
                album,
            }),
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
