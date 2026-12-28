//! Song covers (migration 0008): one image per `music_track` subject,
//! captured from a music app's thumbnail in Windows' media controls.
//!
//! * Only PNG / JPEG / WebP by magic bytes, at most
//!   [`twologit_core::cover::MAX_COVER_BYTES`]; the table holds at most
//!   [`TOTAL_CAP_BYTES`] in total, oldest captures deleted first.
//! * Each cover keeps the release it was captured under (album as reported,
//!   album artist if reported, track artist) and its SHA-256 digest. An image already kept for another
//!   track is refused unless both tracks name the same album of the same
//!   artist ([`CoverRelease::may_share_image`]): it is most likely the
//!   previous track's art still shown after the title changed.
//! * A track keeps its first cover; playing it later under another album
//!   does not replace it (the dashboard uses a cover for an album only when
//!   the album names match).
//! * Never a cover from the Spotify app (the table's CHECK refuses any app
//!   key naming Spotify); the engine keeps those in memory only.
//! * Privacy: a cover is never returned for an excluded track, a track of an
//!   excluded artist or one captured from an excluded application, and
//!   excluding any of them deletes the stored covers
//!   ([`forget_excluded`], called by [`crate::edits::set_subject_excluded`]).
//!   Deletions run with `secure_delete` on, and switching covers off also
//!   truncates the WAL, so the bytes do not linger in the files.
//!
//! All writes run on the writer's connection.

use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use twologit_core::UtcMillis;
use twologit_core::cover::{COVER_DIGEST_LEN, CoverMime, CoverRelease};

use crate::error::{Error, Result};

/// Total size of all stored covers.
pub const TOTAL_CAP_BYTES: i64 = 64 * 1024 * 1024;
/// Longest the WAL truncation after [`delete_all`] may wait for readers.
const CHECKPOINT_WAIT: Duration = Duration::from_millis(200);

/// A cover read back from the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredCover {
    pub mime: CoverMime,
    pub data: Vec<u8>,
    /// The album as reported when it was captured.
    pub album: Option<String>,
}

/// A cover to store.
#[derive(Debug, Clone, Copy)]
pub struct NewCover<'a> {
    /// `music_track` key.
    pub key: &'a str,
    pub app_key: &'a str,
    pub data: &'a [u8],
    /// SHA-256 of `data`.
    pub digest: &'a [u8],
    pub release: &'a CoverRelease,
}

/// One stored cover as the engine's index knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    pub key: String,
    pub digest: Vec<u8>,
    pub release: CoverRelease,
}

/// What [`save`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveOutcome {
    /// Stored; `evicted` are the track keys whose covers were deleted to
    /// stay under the cap.
    Saved {
        subject_id: i64,
        evicted: Vec<String>,
    },
    /// The track already has a cover (kept as it is).
    AlreadyStored,
    /// No such track, or it, its artist or the app is excluded.
    NotEligible,
    /// The same image is kept for another track of another release.
    ImageOfAnotherTrack,
    /// The image is known to be generic (an app's placeholder).
    GenericImage,
}

/// Generic images remembered (oldest dropped beyond).
pub const MAX_GENERIC: i64 = 256;
/// A generic mark expires after 30 days (a wrong mark never blocks for good).
pub const GENERIC_TTL_MS: i64 = 30 * 86_400_000;

/// Visible: the subject is a `music_track`, not excluded, its artist (if
/// any) is not excluded and the application `?2` (if not NULL) is not an
/// excluded application. Excluded includes "merged into an excluded entry"
/// (ADR 0011).
const ELIGIBLE: &str = "
    t.kind = 'music_track'
    AND NOT EXISTS (SELECT 1 FROM subject_effective AS te WHERE te.id = t.id AND te.excluded = 1)
    AND NOT EXISTS (SELECT 1 FROM subject_effective AS p
                    WHERE p.id = t.parent_subject_id AND p.excluded = 1)
    AND NOT EXISTS (SELECT 1 FROM subject_merges AS m
                    JOIN subjects AS tt ON tt.id = m.into_subject_id
                    JOIN subject_effective AS tp ON tp.id = tt.parent_subject_id
                    WHERE m.subject_id = t.id AND tp.excluded = 1)
    AND NOT EXISTS (SELECT 1 FROM subjects AS a JOIN subject_effective AS ae ON ae.id = a.id
                    WHERE a.kind = 'application' AND a.canonical_key = ?2 AND ae.excluded = 1)";

/// The id of the `music_track` with `key` if a cover captured from
/// `app_key` may be kept for it now.
pub fn eligible_track(conn: &Connection, key: &str, app_key: &str) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT t.id FROM subjects AS t
                 WHERE t.kind = 'music_track' AND t.canonical_key = ?1 AND {ELIGIBLE}"
            ),
            params![key, app_key],
            |r| r.get(0),
        )
        .optional()?)
}

/// Whether a cover of `subject_id` captured from `app_key` may be shown.
pub fn eligible_subject(conn: &Connection, subject_id: i64, app_key: Option<&str>) -> Result<bool> {
    Ok(conn
        .query_row(
            &format!("SELECT 1 FROM subjects AS t WHERE t.id = ?1 AND {ELIGIBLE}"),
            params![subject_id, app_key],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether `digest` is kept for a track other than `key` whose release may
/// not share an image with `release`.
pub fn image_of_another_track(
    conn: &Connection,
    key: &str,
    digest: &[u8],
    release: &CoverRelease,
) -> Result<bool> {
    let mut stmt = conn.prepare(
        "SELECT c.album, c.album_artist, c.artist FROM song_covers AS c
         JOIN subjects AS s ON s.id = c.subject_id
         WHERE c.digest = ?1 AND s.canonical_key <> ?2",
    )?;
    let others: Vec<CoverRelease> = stmt
        .query_map(params![digest, key], |r| {
            Ok(CoverRelease {
                album: r.get(0)?,
                album_artist: r.get(1)?,
                artist: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(others.iter().any(|o| !o.may_share_image(release)))
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Store the cover of the track `cover.key` unless it has one or the image
/// belongs to another track, then delete the oldest covers until the total
/// is at most `cap` bytes. One IMMEDIATE transaction.
pub fn save(
    conn: &mut Connection,
    cover: NewCover<'_>,
    now: UtcMillis,
    cap: i64,
) -> Result<SaveOutcome> {
    let Some(mime) = CoverMime::sniff(cover.data) else {
        return Err(Error::Invalid(twologit_core::ValidationError::new(
            "song cover",
            "not a PNG, JPEG or WebP image within the size limit",
        )));
    };
    if cover.digest.len() != COVER_DIGEST_LEN {
        return Err(Error::Invalid(twologit_core::ValidationError::new(
            "song cover digest",
            "must be 32 bytes",
        )));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(subject_id) = eligible_track(&tx, cover.key, cover.app_key)? else {
        return Ok(SaveOutcome::NotEligible);
    };
    let exists = tx
        .query_row(
            "SELECT 1 FROM song_covers WHERE subject_id = ?1",
            [subject_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if exists {
        return Ok(SaveOutcome::AlreadyStored);
    }
    if is_generic(&tx, cover.digest, now)? {
        return Ok(SaveOutcome::GenericImage);
    }
    if image_of_another_track(&tx, cover.key, cover.digest, cover.release)? {
        return Ok(SaveOutcome::ImageOfAnotherTrack);
    }
    tx.execute(
        "INSERT INTO song_covers (subject_id, mime, data, digest, album, album_artist, artist, app_key,
                                  captured_utc_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            subject_id,
            mime.as_str(),
            cover.data,
            cover.digest,
            non_empty(&cover.release.album),
            non_empty(&cover.release.album_artist),
            non_empty(&cover.release.artist),
            cover.app_key,
            now.max(0)
        ],
    )?;
    let evicted = evict(&tx, cap, subject_id)?;
    tx.commit()?;
    Ok(SaveOutcome::Saved {
        subject_id,
        evicted,
    })
}

/// Run `f` with `PRAGMA secure_delete = ON` (deleted cover bytes are
/// overwritten), restoring the previous setting afterwards.
fn securely<T>(conn: &Connection, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let before: i64 = conn.pragma_query_value(None, "secure_delete", |r| r.get(0))?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    let result = f();
    let restored = conn.pragma_update(None, "secure_delete", before);
    let value = result?;
    restored?;
    Ok(value)
}

/// Delete the oldest covers until the newest ones fit into `cap` bytes;
/// returns the deleted tracks' keys. The cover just stored (`keep`) always
/// counts as the newest, even if the clock went backwards.
fn evict(conn: &Connection, cap: i64, keep: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT c.subject_id, s.canonical_key
         FROM (SELECT subject_id,
                      sum(length(data)) OVER (ORDER BY subject_id = ?2 DESC,
                                                       captured_utc_ms DESC, subject_id DESC
                                              ROWS UNBOUNDED PRECEDING) AS running
               FROM song_covers) AS c
         JOIN subjects AS s ON s.id = c.subject_id
         WHERE c.running > ?1",
    )?;
    let doomed: Vec<(i64, String)> = stmt
        .query_map([cap, keep], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    if doomed.is_empty() {
        return Ok(Vec::new());
    }
    securely(conn, || {
        for (id, _) in &doomed {
            conn.execute("DELETE FROM song_covers WHERE subject_id = ?1", [id])?;
        }
        Ok(())
    })?;
    Ok(doomed.into_iter().map(|(_, key)| key).collect())
}

/// The stored cover of `subject_id`, if it may be shown.
pub fn cover(conn: &Connection, subject_id: i64) -> Result<Option<StoredCover>> {
    let row: Option<(String, Vec<u8>, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT c.mime, c.data, c.album FROM song_covers AS c
                 JOIN subjects AS t ON t.id = c.subject_id
                 WHERE c.subject_id = ?1 AND {}",
                // The application of this very cover.
                ELIGIBLE.replace("?2", "c.app_key")
            ),
            [subject_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((mime, data, album)) = row else {
        return Ok(None);
    };
    match CoverMime::parse(&mime) {
        // Re-checked: never hand out bytes that are not what they claim.
        Some(m) if CoverMime::sniff(&data) == Some(m) => Ok(Some(StoredCover {
            mime: m,
            data,
            album,
        })),
        _ => Err(Error::BadStoredValue {
            column: "song_covers.data",
            value: format!("{} bytes", data.len()),
        }),
    }
}

/// Every stored cover's track key, digest and release (the engine's index;
/// no image bytes).
pub fn stored_index(conn: &Connection) -> Result<Vec<IndexEntry>> {
    let mut stmt = conn.prepare(
        "SELECT s.canonical_key, c.digest, c.album, c.album_artist, c.artist
         FROM song_covers AS c JOIN subjects AS s ON s.id = c.subject_id",
    )?;
    let entries = stmt
        .query_map([], |r| {
            Ok(IndexEntry {
                key: r.get(0)?,
                digest: r.get(1)?,
                release: CoverRelease {
                    album: r.get(2)?,
                    album_artist: r.get(3)?,
                    artist: r.get(4)?,
                },
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(entries)
}

/// The index entry of the track `key`, if it has a stored cover.
pub fn index_entry(conn: &Connection, key: &str) -> Result<Option<IndexEntry>> {
    Ok(conn
        .query_row(
            "SELECT s.canonical_key, c.digest, c.album, c.album_artist, c.artist
             FROM song_covers AS c JOIN subjects AS s ON s.id = c.subject_id
             WHERE s.kind = 'music_track' AND s.canonical_key = ?1",
            [key],
            |r| {
                Ok(IndexEntry {
                    key: r.get(0)?,
                    digest: r.get(1)?,
                    release: CoverRelease {
                        album: r.get(2)?,
                        album_artist: r.get(3)?,
                        artist: r.get(4)?,
                    },
                })
            },
        )
        .optional()?)
}

/// Keys of all tracks that have a stored cover.
pub fn stored_keys(conn: &Connection) -> Result<Vec<String>> {
    Ok(stored_index(conn)?.into_iter().map(|e| e.key).collect())
}

/// Whether the track `key` has a stored cover (the engine checks its index
/// with this).
pub fn has_key(conn: &Connection, key: &str) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM song_covers AS c JOIN subjects AS s ON s.id = c.subject_id
             WHERE s.kind = 'music_track' AND s.canonical_key = ?1",
            [key],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether `digest` is a generic image marked less than
/// [`GENERIC_TTL_MS`] before `now`.
pub fn is_generic(conn: &Connection, digest: &[u8], now: UtcMillis) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM generic_cover_images WHERE digest = ?1 AND marked_utc_ms > ?2",
            params![digest, now.saturating_sub(GENERIC_TTL_MS)],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// The generic images not expired at `now`, with when they were marked.
pub fn generic_digests(conn: &Connection, now: UtcMillis) -> Result<Vec<(Vec<u8>, UtcMillis)>> {
    let mut stmt = conn.prepare(
        "SELECT digest, marked_utc_ms FROM generic_cover_images WHERE marked_utc_ms > ?1",
    )?;
    let rows = stmt
        .query_map([now.saturating_sub(GENERIC_TTL_MS)], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// Remember `digest` as generic (seen from `app_key`) and delete every
/// stored cover that uses it. Keeps at most [`MAX_GENERIC`] digests, oldest
/// first. One IMMEDIATE transaction; returns the tracks whose covers went.
pub fn mark_generic(
    conn: &mut Connection,
    digest: &[u8],
    app_key: &str,
    now: UtcMillis,
) -> Result<Vec<String>> {
    if digest.len() != COVER_DIGEST_LEN {
        return Err(Error::Invalid(twologit_core::ValidationError::new(
            "song cover digest",
            "must be 32 bytes",
        )));
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO generic_cover_images (digest, app_key, marked_utc_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT (digest) DO UPDATE SET marked_utc_ms = excluded.marked_utc_ms",
        params![digest, app_key, now.max(0)],
    )?;
    tx.execute(
        "DELETE FROM generic_cover_images WHERE marked_utc_ms <= ?1",
        [now.saturating_sub(GENERIC_TTL_MS)],
    )?;
    tx.execute(
        "DELETE FROM generic_cover_images WHERE digest IN (
             SELECT digest FROM generic_cover_images
             ORDER BY marked_utc_ms DESC, digest LIMIT -1 OFFSET ?1)",
        [MAX_GENERIC],
    )?;
    let mut stmt = tx.prepare(
        "SELECT s.canonical_key FROM song_covers AS c JOIN subjects AS s ON s.id = c.subject_id
         WHERE c.digest = ?1",
    )?;
    let keys: Vec<String> = stmt
        .query_map([digest], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(stmt);
    if !keys.is_empty() {
        securely(&tx, || {
            Ok(tx.execute("DELETE FROM song_covers WHERE digest = ?1", [digest])?)
        })?;
    }
    tx.commit()?;
    Ok(keys)
}

/// Number of stored covers and their total size in bytes.
pub fn usage(conn: &Connection) -> Result<(i64, i64)> {
    Ok(conn.query_row(
        "SELECT count(*), coalesce(sum(length(data)), 0) FROM song_covers",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// Delete every stored cover (the setting was switched off), overwriting
/// the freed pages, then truncate the WAL so no copy of the bytes is left
/// in it. The truncation waits at most [`CHECKPOINT_WAIT`] for readers;
/// if a reader holds an old snapshot it is retried by SQLite's normal
/// checkpoints later. Must run outside a transaction.
pub fn delete_all(conn: &Connection) -> Result<usize> {
    let n = securely(conn, || Ok(conn.execute("DELETE FROM song_covers", [])?))?;
    // Switching off forgets the generic marks too (they come back if the
    // pictures show up again).
    conn.execute("DELETE FROM generic_cover_images", [])?;
    if n > 0 && conn.is_autocommit() {
        conn.busy_timeout(CHECKPOINT_WAIT)?;
        let checkpoint = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
            r.get::<_, i64>(0)
        });
        conn.busy_timeout(crate::db::BUSY_TIMEOUT)?;
        match checkpoint {
            Ok(0) => {}
            Ok(_) => tracing::debug!("WAL truncation after deleting song covers was busy"),
            Err(e) => tracing::debug!(error = %e, "could not truncate the WAL"),
        }
    }
    Ok(n)
}

/// Delete every stored cover that may not be shown any more, after an
/// exclusion or a merge (a merge can hide tracks through the track, artist or
/// application they are merged into). Returns the number deleted.
pub fn forget_hidden(conn: &Connection) -> Result<usize> {
    let eligible = ELIGIBLE.replace("?2", "song_covers.app_key");
    securely(conn, || {
        Ok(conn.execute(
            &format!(
                "DELETE FROM song_covers WHERE NOT EXISTS (
                     SELECT 1 FROM subjects AS t
                     WHERE t.id = song_covers.subject_id AND {eligible})"
            ),
            [],
        )?)
    })
}

/// `subject_id` was excluded: delete the covers it hides. An application:
/// the covers captured from it; an artist: its tracks' covers; a track: its
/// own. Returns the number deleted.
pub fn forget_excluded(conn: &Connection, subject_id: i64) -> Result<usize> {
    let subject: Option<(String, String)> = conn
        .query_row(
            "SELECT kind, canonical_key FROM subjects WHERE id = ?1",
            [subject_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((kind, key)) = subject else {
        return Ok(0);
    };
    securely(conn, || {
        Ok(if kind == "application" {
            conn.execute("DELETE FROM song_covers WHERE app_key = ?1", [&key])?
        } else {
            conn.execute(
                "DELETE FROM song_covers
                 WHERE subject_id = ?1
                    OR subject_id IN (SELECT id FROM subjects WHERE parent_subject_id = ?1)",
                [subject_id],
            )?
        })
    })
}
