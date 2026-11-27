//! Windows media controls (`Windows.Media.Control`,
//! `GlobalSystemMediaTransportControlsSessionManager`), event-driven.
//!
//! * `SessionsChanged` on the manager and `PlaybackInfoChanged` /
//!   `MediaPropertiesChanged` on every session only *wake* the media thread
//!   (the callbacks run on WinRT pool threads and touch nothing else); the
//!   thread then re-reads all sessions once (notifications come in bursts).
//!   No polling, no timeline subscription (position updates are frequent).
//! * Every session is tracked, not only the "current" one.
//! * Read: `SourceAppUserModelId`, playback status and type, title, artist,
//!   album title, album artist, track number, length. Never thumbnails,
//!   never genres, never anything URL-like (the classifier drops those).
//! * Must run on a thread with WinRT initialised (MTA).

use std::sync::mpsc;
use std::time::Duration;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession as Session,
    GlobalSystemMediaTransportControlsSessionManager as Manager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
};
use windows::Media::MediaPlaybackType;

use windows::core::{IUnknown, Interface, RuntimeType};
use windows_future::{AsyncOperationCompletedHandler, AsyncStatus, IAsyncOperation};

use super::classify::{ReportedType, SessionMedia};
use super::tracker::{PlayStatus, SessionInfo};
use super::{SessionBackend, Wake};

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
    manager: Option<(Manager, i64)>,
    sessions: Vec<Tracked>,
    wake: Option<Wake>,
    next_id: u64,
}

fn identity(session: &Session) -> usize {
    session
        .cast::<IUnknown>()
        .map_or(0, |u| u.as_raw() as usize)
}

impl GsmtcBackend {
    /// Subscribe to new sessions, drop the ones that are gone.
    fn sync_sessions(&mut self) {
        let Some((manager, _)) = &self.manager else {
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
        for (session, identity) in current.into_iter().zip(ids) {
            if identity == 0 || self.sessions.iter().any(|t| t.identity == identity) {
                continue;
            }
            let (Some(w1), Some(w2)) = (self.wake.clone(), self.wake.clone()) else {
                return;
            };
            let playback = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
                w1();
                Ok(())
            }));
            let props = session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| {
                w2();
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
                    tracing::debug!("could not subscribe to a media session");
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
        .and_then(|op| wait(op, PROPERTIES_TIMEOUT))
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
                w();
                Ok(())
            }))
            .map_err(|e| format!("could not listen to Windows media controls: {e}"))?;
        self.manager = Some((manager, token));
        self.wake = Some(wake);
        self.sync_sessions();
        Ok(())
    }

    fn sessions(&mut self) -> Vec<SessionInfo> {
        self.sync_sessions();
        self.sessions.iter().filter_map(read).collect()
    }

    fn stop(&mut self) {
        for t in self.sessions.drain(..) {
            let _ = t.session.RemovePlaybackInfoChanged(t.tokens.0);
            let _ = t.session.RemoveMediaPropertiesChanged(t.tokens.1);
        }
        if let Some((manager, token)) = self.manager.take() {
            let _ = manager.RemoveSessionsChanged(token);
        }
        self.wake = None;
    }
}

impl Drop for GsmtcBackend {
    fn drop(&mut self) {
        self.stop();
    }
}
