//! Game tracking (Feature 6, ADR 0004), engine side: the tracker's hooks
//! (candidate persistence, toast), the GameLobbies importer and the IPC
//! command handlers. The detection itself lives in the application tracker
//! (`crate::apps`).

pub mod gamelobby;
pub mod toast;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::oneshot;
use twologit_core::query::{CandidateAnswer, GameLobbyStatus, GamesSettings};
use twologit_core::{GameSource, GamesConfig};
use twologit_ipc::{ErrorCode, QueryFuture, Response};
use twologit_storage::games::{self as store, LinkChange, NewCandidate};
use twologit_storage::{Clock, Error as StorageError, WriterClient, game_queries, queries};

use crate::apps::{AppsControl, CandidateInfo, GameHooks};
use gamelobby::GlControl;
use toast::Notifier;

/// How long `gamelobby_sync_now` / `accept_changes` wait for the sync
/// (inside the client's 5 s request timeout).
const SYNC_WAIT: Duration = Duration::from_secs(3);
/// `gamelobby_sync_now` starts at most one sync this often; more frequent
/// requests get the current status.
pub const SYNC_NOW_MIN_INTERVAL: Duration = Duration::from_secs(5);

/// The tracker's [`GameHooks`]: candidates are stored by a writer job (queued
/// before the provisional span, so the subject is excluded before any of its
/// time is stored), then announced with a toast.
pub struct EngineGameHooks {
    pub writer: WriterClient,
    pub clock: Arc<dyn Clock>,
    pub notifier: Option<Notifier>,
}

impl GameHooks for EngineGameHooks {
    fn candidate_detected(&mut self, c: CandidateInfo) {
        let notifier = self.notifier.clone();
        let signal = c.signal;
        let new = NewCandidate {
            exe_key: c.exe_key,
            exe_name: c.exe_name,
            suggested_name: c.suggested_name,
            signal: c.signal,
            game: c.game,
            first_seen_utc_ms: c.at_ms,
        };
        let queued = self
            .writer
            .exec(move |conn| match store::create_candidate(conn, &new) {
                Ok(Some(id)) => {
                    tracing::info!(
                        candidate_id = id,
                        signal = signal.as_str(),
                        "new game candidate"
                    );
                    if let Some(notifier) = &notifier {
                        notifier.new_candidate(id, &new.exe_name);
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::error!(error = %e, "could not store a game candidate"),
            });
        if queued.is_err() {
            tracing::debug!("game candidate not stored: the writer has stopped");
        }
    }

    fn reconcile(&mut self, exe_key: &str) {
        let exe = exe_key.to_owned();
        let now = self.clock.now_ms();
        let _ = self.writer.exec(move |conn| {
            if let Err(e) = store::reconcile_candidate(conn, &exe, now) {
                tracing::error!(error = %e, "could not update a game candidate's sessions");
            }
        });
    }
}

/// Map a storage error of a write request to a response.
fn storage_error(e: StorageError, what: &str) -> Response {
    match e {
        StorageError::NotFound(m) => Response::error(ErrorCode::NotFound, m),
        StorageError::Conflict(m) => Response::error(ErrorCode::Conflict, m),
        StorageError::Invalid(v) => Response::error(ErrorCode::BadRequest, v.to_string()),
        other => {
            tracing::error!(error = %other, "{what} failed");
            Response::error(ErrorCode::Internal, "the change failed; see the engine log")
        }
    }
}

fn unavailable() -> Response {
    Response::error(
        ErrorCode::Unavailable,
        "the engine is not accepting changes right now",
    )
}

/// The game commands of the IPC API.
pub struct GamesService {
    pub writer: WriterClient,
    pub clock: Arc<dyn Clock>,
    pub apps: Option<AppsControl>,
    pub gamelobby: Option<GlControl>,
    pub config: Arc<Mutex<GamesConfig>>,
    /// When `gamelobby_sync_now` last started a sync.
    pub last_sync_now: Mutex<Option<std::time::Instant>>,
}

impl GamesService {
    fn notify_tracker(apps: Option<&AppsControl>, changes: Vec<LinkChange>) {
        if let Some(apps) = apps {
            for c in changes {
                apps.game_link(c.exe_key, c.link);
            }
        }
    }

    /// Run `job` on the writer; it answers with a response.
    fn on_writer(
        &self,
        job: impl FnOnce(&mut rusqlite::Connection) -> Response + Send + 'static,
    ) -> QueryFuture {
        let (tx, rx) = oneshot::channel();
        let queued = self.writer.exec(move |conn| {
            let _ = tx.send(job(conn));
        });
        Box::pin(async move {
            if queued.is_err() {
                return unavailable();
            }
            rx.await.unwrap_or_else(|_| unavailable())
        })
    }

    /// The tracker is told inside the writer job, right after the commit,
    /// so the database and the tracker agree even if the caller times out.
    pub fn answer(&self, candidate_id: i64, answer: CandidateAnswer) -> QueryFuture {
        let (apps, now) = (self.apps.clone(), self.clock.now_ms());
        self.on_writer(move |conn| {
            match store::answer_candidate(conn, candidate_id, &answer, now) {
                Ok(change) => {
                    tracing::info!(
                        candidate_id,
                        linked = change.link.is_some(),
                        "game candidate answered"
                    );
                    Self::notify_tracker(apps.as_ref(), vec![change]);
                    match game_queries::get_candidate(conn, candidate_id, now) {
                        Ok(Some(c)) => Response::GameCandidate(c),
                        Ok(None) => Response::error(ErrorCode::NotFound, "the candidate is gone"),
                        Err(e) => storage_error(e, "reading the candidate"),
                    }
                }
                Err(e) => storage_error(e, "answering a game candidate"),
            }
        })
    }

    pub fn mark(&self, subject_id: i64, name: Option<String>) -> QueryFuture {
        let (apps, now) = (self.apps.clone(), self.clock.now_ms());
        self.on_writer(move |conn| {
            match store::mark_as_game(conn, subject_id, name.as_deref(), now) {
                Ok((change, game_id)) => {
                    tracing::info!(subject_id, game_id, "application marked as a game");
                    Self::notify_tracker(apps.as_ref(), vec![change]);
                    match queries::get_subject(conn, game_id) {
                        Ok(Some(s)) => Response::Subject(s),
                        Ok(None) => Response::error(ErrorCode::NotFound, "the game is gone"),
                        Err(e) => storage_error(e, "reading the game"),
                    }
                }
                Err(e) => storage_error(e, "marking a game"),
            }
        })
    }

    pub fn unmark(&self, subject_id: i64) -> QueryFuture {
        let (apps, now) = (self.apps.clone(), self.clock.now_ms());
        self.on_writer(
            move |conn| match store::unmark_game(conn, subject_id, now) {
                Ok(changes) => {
                    tracing::info!(subject_id, executables = changes.len(), "game unmarked");
                    Self::notify_tracker(apps.as_ref(), changes);
                    match queries::get_subject(conn, subject_id) {
                        Ok(Some(s)) => Response::Subject(s),
                        Ok(None) => Response::error(ErrorCode::NotFound, "the subject is gone"),
                        Err(e) => storage_error(e, "reading the subject"),
                    }
                }
                Err(e) => storage_error(e, "unmarking a game"),
            },
        )
    }

    pub fn settings(&self) -> GamesSettings {
        GamesSettings {
            source: self
                .config
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .source,
        }
    }

    /// Apply a new game source live (after it was written to the config).
    pub fn apply_source(
        config: &Mutex<GamesConfig>,
        apps: Option<&AppsControl>,
        gamelobby: Option<&GlControl>,
        source: GameSource,
    ) {
        config.lock().unwrap_or_else(PoisonError::into_inner).source = source;
        if let Some(apps) = apps {
            apps.set_games_enabled(source == GameSource::Engine);
        }
        if let Some(gl) = gamelobby {
            gl.set_active(source == GameSource::Gamelobby);
        }
    }

    pub fn gamelobby_status(&self) -> GameLobbyStatus {
        let mut status = self
            .gamelobby
            .as_ref()
            .map(GlControl::status)
            .unwrap_or_default();
        status.mode_active = self.settings().source == GameSource::Gamelobby;
        status
    }

    pub fn gamelobby_sync(&self, accept: bool) -> QueryFuture {
        let gl = self.gamelobby.clone();
        let active = self.settings().source == GameSource::Gamelobby;
        let start = accept || {
            let mut last = self
                .last_sync_now
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let now = std::time::Instant::now();
            let due = last.is_none_or(|t| now.duration_since(t) >= SYNC_NOW_MIN_INTERVAL);
            if due {
                *last = Some(now);
            }
            due
        };
        Box::pin(async move {
            let Some(gl) = gl else {
                return Response::GameLobbyStatus(GameLobbyStatus::default());
            };
            if let Some(done) = start.then(|| gl.sync_now(accept)).flatten() {
                let _ = tokio::time::timeout(SYNC_WAIT, done).await;
            }
            let mut status = gl.status();
            status.mode_active = active;
            Response::GameLobbyStatus(status)
        })
    }

    pub fn gamelobby_cover_files(&self, key: String) -> QueryFuture {
        let pending = self.gamelobby.as_ref().and_then(|gl| gl.cover_files(key));
        Box::pin(async move {
            let files = match pending {
                Some(pending) => tokio::time::timeout(SYNC_WAIT, pending)
                    .await
                    .ok()
                    .and_then(Result::ok)
                    .unwrap_or_default(),
                None => Vec::new(),
            };
            Response::GameLobbyCoverFiles { files }
        })
    }
}
