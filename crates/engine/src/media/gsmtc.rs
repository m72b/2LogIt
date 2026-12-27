//! Windows media controls (`Windows.Media.Control`,
//! `GlobalSystemMediaTransportControlsSessionManager`), event-driven.
//!
//! * `SessionsChanged` and `CurrentSessionChanged` on the manager (each
//!   followed by two extra looks, +1 s and +5 s, since Windows may list a
//!   new session a moment after announcing it), a bounded retry (1, 5,
//!   30 s) for a listed session that could not be subscribed, and
//!   `PlaybackInfoChanged` /
//!   `MediaPropertiesChanged` on every session only *wake* the media thread
//!   (the callbacks run on WinRT pool threads and touch nothing else); the
//!   thread then re-reads all sessions once (notifications come in bursts).
//!   No polling, no timeline subscription (position updates are frequent).
//! * Every session is tracked, not only the "current" one.
//! * Read: `SourceAppUserModelId`, playback status and type, title, artist,
//!   album title, album artist, track number, length. Never genres, never
//!   anything URL-like (the classifier drops those).
//! * Thumbnails only for song covers ([`super::covers`]): read once per
//!   counted music watch through [`SessionBackend::read_thumbnail`], the
//!   stream's size checked before anything is read, every wait bounded by
//!   the caller's timeout and cancelled at it; the bytes are not decoded.
//! * Must run on a thread with WinRT initialised (MTA).

use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::Foundation::{IClosable, TypedEventHandler};
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Media::MediaPlaybackType;
use windows::Storage::Streams::{DataReader, IInputStream};

use windows::core::{IUnknown, Interface, RuntimeType};
use windows_future::{AsyncOperationCompletedHandler, AsyncStatus, IAsyncOperation};

use super::classify::{ReportedType, SessionMedia};
use super::covers::ThumbRead;
use super::tracker::{PlayStatus, SessionInfo};
use super::{Backoff, SessionBackend, Wake, WakeReason};

/// How long a session may take to report its media properties.
const PROPERTIES_TIMEOUT: Duration = Duration::from_millis(1000);
/// How long Windows may take to hand out the session manager.
const MANAGER_TIMEOUT: Duration = Duration::from_secs(5);

/// Wait for an async operation with a timeout; on timeout it is cancelled
/// and `None` is returned (the media thread never blocks for long).
fn wait<T: RuntimeType + 'static>(op: IAsyncOperation<T>, timeout: Duration) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    let handler = AsyncOperationCompletedHandler::new(move |_, status| {
        let _ = tx.send(status);
        Ok(())
    });
    op.SetCompleted(&handler).ok()?;
    match rx.recv_timeout(timeout) {
        Ok(AsyncStatus::Completed) => op.GetResults().ok(),
        Ok(_) => None,
        Err(_) => {
            let _ = op.Cancel();
            tracing::debug!("a media-controls request timed out and was cancelled");
            None
        }
    }
}

struct Tracked {
    session: Session,
    /// COM identity of the session object.
    identity: usize,
    id: u64,
    tokens: (i64, i64),
}

#[derive(Default)]
pub struct GsmtcBackend {
    /// The manager and its `SessionsChanged` / `CurrentSessionChanged`
    /// tokens.
    manager: Option<(Manager, i64, i64)>,
    sessions: Vec<Tracked>,
    wake: Option<Wake>,
    next_id: u64,
    /// Listed sessions that could not be subscribed are looked at again
    /// (1, 5, 30 s), then not until the next notification.
    retry: Backoff,
}

fn identity(session: &Session) -> usize {
    session
        .cast::<IUnknown>()
        .map_or(0, |u| u.as_raw() as usize)
}

impl GsmtcBackend {
    /// Subscribe to new sessions, drop the ones that are gone.
    fn sync_sessions(&mut self) {
        let Some((manager, _, _)) = &self.manager else {
            return;
        };
        let current: Vec<Session> = match manager.GetSessions() {
            Ok(list) => list.into_iter().collect(),
            Err(e) => {
                tracing::debug!(error = %e, "could not list media sessions");
                return;
            }
        };
        let ids: Vec<usize> = current.iter().map(identity).collect();
        self.sessions.retain(|t| {
            let keep = ids.contains(&t.identity);
            if !keep {
                let _ = t.session.RemovePlaybackInfoChanged(t.tokens.0);
                let _ = t.session.RemoveMediaPropertiesChanged(t.tokens.1);
            }
            keep
        });
        let listed = current.len();
        let mut skipped = 0usize;
        for (session, identity) in current.into_iter().zip(ids) {
            if identity == 0 {
                skipped += 1;
                continue;
            }
            if self.sessions.iter().any(|t| t.identity == identity) {
                continue;
            }
            let (Some(w1), Some(w2)) = (self.wake.clone(), self.wake.clone()) else {
                return;
            };
            let playback = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                w1(WakeReason::Properties);
                Ok(())
            }));
            let props = session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                w2(WakeReason::Properties);
                Ok(())
            }));
            let tokens = match (playback, props) {
                (Ok(a), Ok(b)) => (a, b),
                (a, b) => {
                    if let Ok(a) = a {
                        let _ = session.RemovePlaybackInfoChanged(a);
                    }
                    if let Ok(b) = b {
                        let _ = session.RemoveMediaPropertiesChanged(b);
                    }
                    skipped += 1;
                    continue;
                }
            };
            self.next_id += 1;
            self.sessions.push(Tracked {
                session,
                identity,
                id: self.next_id,
                tokens,
            });
        }
        if skipped > 0 {
            self.retry.failed(Instant::now());
            tracing::debug!(
                listed,
                skipped,
                retry = self.retry.next().is_some(),
                "media sessions could not be subscribed; looking again"
            );
        } else {
            self.retry.succeeded();
        }
    }
}

fn status(s: Status) -> PlayStatus {
    match s {
        Status::Playing => PlayStatus::Playing,
        Status::Paused => PlayStatus::Paused,
        Status::Stopped => PlayStatus::Stopped,
        Status::Changing => PlayStatus::Changing,
        Status::Opened => PlayStatus::Opened,
        _ => PlayStatus::Closed,
    }
}

fn read(t: &Tracked) -> Option<SessionInfo> {
    read_with(t, PROPERTIES_TIMEOUT)
}

fn left(deadline: Instant) -> Option<Duration> {
    let d = deadline.saturating_duration_since(Instant::now());
    (!d.is_zero()).then_some(d)
}

/// The session's thumbnail bytes (`max` at most), every wait bounded by
/// `deadline`.
fn thumbnail(t: &Tracked, max: usize, deadline: Instant) -> ThumbRead {
    let s = &t.session;
    let Some(props) = s
        .TryGetMediaPropertiesAsync()
        .ok()
        .and_then(|op| wait(op, left(deadline)?))
    else {
        return if left(deadline).is_none() {
            ThumbRead::TimedOut
        } else {
            ThumbRead::Unavailable
        };
    };
    // A null reference (no thumbnail) is an error here.
    let Ok(reference) = props.Thumbnail() else {
        return ThumbRead::Unavailable;
    };
    let Some(timeout) = left(deadline) else {
        return ThumbRead::TimedOut;
    };
    let Some(stream) = reference
        .OpenReadAsync()
        .ok()
        .and_then(|op| wait(op, timeout))
    else {
        return if left(deadline).is_none() {
            ThumbRead::TimedOut
        } else {
            ThumbRead::Unavailable
        };
    };
    let result = (|| {
        let size = stream.Size().ok()?;
        if size == 0 {
            return Some(ThumbRead::Unavailable);
        }
        if size > max as u64 {
            return Some(ThumbRead::TooLarge);
        }
        let input: IInputStream = stream.cast().ok()?;
        let reader = DataReader::CreateDataReader(&input).ok()?;
        let Some(timeout) = left(deadline) else {
            return Some(ThumbRead::TimedOut);
        };
        let Some(loaded) = reader
            .LoadAsync(size as u32)
            .ok()
            .and_then(|op| wait(op, timeout))
        else {
            return Some(ThumbRead::TimedOut);
        };
        if u64::from(loaded) != size {
            return Some(ThumbRead::Unavailable);
        }
        let mut bytes = vec![0u8; loaded as usize];
        reader.ReadBytes(&mut bytes).ok()?;
        let _ = reader.DetachStream();
        Some(ThumbRead::Bytes(bytes))
    })();
    if let Ok(closable) = stream.cast::<IClosable>() {
        let _ = closable.Close();
    }
    result.unwrap_or(ThumbRead::Unavailable)
}

fn read_with(t: &Tracked, properties_timeout: Duration) -> Option<SessionInfo> {
    let s = &t.session;
    let app_id = s.SourceAppUserModelId().ok()?.to_string_lossy();
    let info = s.GetPlaybackInfo().ok()?;
    let play = info.PlaybackStatus().map(status).unwrap_or_default();
    let reported = info
        .PlaybackType()
        .ok()
        .and_then(|r| r.Value().ok())
        .map_or(ReportedType::Unknown, |t| match t {
            MediaPlaybackType::Music => ReportedType::Music,
            MediaPlaybackType::Video => ReportedType::Video,
            MediaPlaybackType::Image => ReportedType::Image,
            _ => ReportedType::Unknown,
        });
    let mut media = SessionMedia {
        reported,
        ..SessionMedia::default()
    };
    // Waits for the session's answer (normally a few milliseconds; a hung
    // app is cancelled after PROPERTIES_TIMEOUT).
    if let Some(props) = s
        .TryGetMediaPropertiesAsync()
        .ok()
        .and_then(|op| wait(op, properties_timeout))
    {
        let text = |r: windows::core::Result<windows::core::HSTRING>| {
            r.map(|h| h.to_string_lossy()).unwrap_or_default()
        };
        media.title = text(props.Title());
        media.artist = text(props.Artist());
        media.album_title = text(props.AlbumTitle());
        media.album_artist = text(props.AlbumArtist());
        media.track_number = props.TrackNumber().ok().and_then(|n| u32::try_from(n).ok());
        // The properties' own type wins when the playback info has none.
        if media.reported == ReportedType::Unknown {
            if let Some(t) = props.PlaybackType().ok().and_then(|r| r.Value().ok()) {
                media.reported = match t {
                    MediaPlaybackType::Music => ReportedType::Music,
                    MediaPlaybackType::Video => ReportedType::Video,
                    MediaPlaybackType::Image => ReportedType::Image,
                    _ => ReportedType::Unknown,
                };
            }
        }
    }
    if let Ok(timeline) = s.GetTimelineProperties() {
        // App-set values: no overflow, nothing negative or absurd (> 7 days).
        let start = timeline.StartTime().map_or(0, |t| t.Duration);
        let end = timeline.EndTime().map_or(0, |t| t.Duration);
        if let Some(len_ms) = end
            .checked_sub(start)
            .map(|d| d / 10_000)
            .filter(|ms| (1..=7 * 86_400_000).contains(ms))
        {
            media.length_ms = Some(len_ms as u64);
        }
    }
    Some(SessionInfo {
        id: t.id,
        app_id,
        status: play,
        media,
    })
}

impl SessionBackend for GsmtcBackend {
    fn start(&mut self, wake: Wake) -> Result<(), String> {
        if self.manager.is_some() {
            return Ok(());
        }
        let manager = Manager::RequestAsync()
            .map_err(|e| format!("Windows media controls are not available: {e}"))
            .and_then(|op| {
                wait(op, MANAGER_TIMEOUT)
                    .ok_or_else(|| "Windows media controls did not answer".to_owned())
            })?;
        let w = wake.clone();
        let token = manager
            .SessionsChanged(&TypedEventHandler::new(move |_, _| {
                w(WakeReason::Sessions);
                Ok(())
            }))
            .map_err(|e| format!("could not listen to Windows media controls: {e}"))?;
        // Also when the "current" session changes: some apps are announced
        // that way first.
        let w = wake.clone();
        let current = manager
            .CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
                w(WakeReason::Sessions);
                Ok(())
            }))
            .unwrap_or_else(|e| {
                tracing::debug!(error = %e, "could not listen to current-session changes");
                0
            });
        self.manager = Some((manager, token, current));
        self.wake = Some(wake);
        self.sync_sessions();
        Ok(())
    }

    fn sessions(&mut self) -> Vec<SessionInfo> {
        self.sync_sessions();
        self.sessions.iter().filter_map(read).collect()
    }

    fn retry_at(&self) -> Option<Instant> {
        self.retry.next()
    }

    fn session_now(&mut self, session: u64, timeout: Duration) -> Option<SessionInfo> {
        let t = self.sessions.iter().find(|t| t.id == session)?;
        read_with(t, timeout)
    }

    fn read_thumbnail(&mut self, session: u64, max: usize, timeout: Duration) -> ThumbRead {
        let deadline = Instant::now() + timeout;
        match self.sessions.iter().find(|t| t.id == session) {
            Some(t) => thumbnail(t, max, deadline),
            None => ThumbRead::Unavailable,
        }
    }

    fn stop(&mut self) {
        for t in self.sessions.drain(..) {
            let _ = t.session.RemovePlaybackInfoChanged(t.tokens.0);
            let _ = t.session.RemoveMediaPropertiesChanged(t.tokens.1);
        }
        if let Some((manager, token, current)) = self.manager.take() {
            let _ = manager.RemoveSessionsChanged(token);
            if current != 0 {
                let _ = manager.RemoveCurrentSessionChanged(current);
            }
        }
        self.wake = None;
        self.retry = Backoff::default();
    }
}

impl Drop for GsmtcBackend {
    fn drop(&mut self) {
        self.stop();
    }
}
