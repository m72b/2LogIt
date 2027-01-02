use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use std::path::PathBuf;

use tokio::sync::{oneshot, watch};
use twologit_core::config::{MediaConfig, StremioConfig, WebConfig};
use twologit_core::query::{HistoryEdit, HistoryResult, MediaSettings, Settings, StremioSettings};
use twologit_core::query::{WebBrowser, WebSettings, WebStatus};
use twologit_core::{
    AppPaths, Config, EndReason, GameSource, GamesConfig, ProviderContext, ProviderRegistry,
    SharedSink, SubjectKind, SubjectRef, TrackingConfig, UtcMillis,
};
use twologit_ipc::{
    Command, DataQuery, EngineApi, EngineStatus, ErrorCode, IpcError, IpcListener, IpcServer,
    MAX_PAUSE_MINUTES, QueryFuture, Response, ServerTimeouts,
};
use twologit_storage::history;
use twologit_storage::{
    Clock, Database, Error as StorageError, WriterClient, WriterConfig, WriterHandle, WriterStats,
    edits, file_imports, games as store, merges, meta, queries,
};

use crate::apps::{AppsControl, AppsInit, AppsProvider, GamesInit, SessionChange};
use crate::cleanup::Cleanup;
use crate::clock::SystemClock;
use crate::error::{EngineError, Result};
use crate::games::gamelobby::{self, GlConfig, GlControl, GlImporter};
use crate::games::toast::Notifier;
use crate::games::{EngineGameHooks, GamesService};
use crate::imports::{Imports, Limits as ImportLimits};
use crate::media::covers::{CoverCache, CoverStore, MediaCovers};
use crate::media::{MediaBackend, MediaControl, MediaInit, MediaProvider};
use crate::music::{Music, MusicConfig, MusicControl};
use crate::reader::Reader;
use crate::servers::{Servers, ServersConfig, ServersControl};
use crate::session_end::{SystemEvent, SystemEventHandler};

/// How long a suspend notification waits for the writer to close spans.
/// With the tracker's 800 ms ack this stays inside the ~2 s Windows allows
/// for `PBT_APMSUSPEND`.
const SUSPEND_CLOSE_TIMEOUT: Duration = Duration::from_millis(800);

/// Browsers listed in the website tracking status.
const MAX_BROWSERS: usize = 16;

pub struct EngineOptions {
    pub paths: AppPaths,
    /// Full pipe name, normally `twologit_ipc::pipe_name_for_current_user()`.
    pub pipe_name: String,
    pub settings: EngineSettings,
}

/// What the engine runs with besides its paths.
#[derive(Debug, Clone)]
pub struct EngineSettings {
    /// Start the Windows application tracker (`windows.apps`). Tests that
    /// must not record the machine's real activity turn it off.
    pub app_tracking: bool,
    /// `[tracking]` from `config.toml`.
    pub tracking: TrackingConfig,
    /// `[games]` from `config.toml`.
    pub games: GamesConfig,
    /// Which GameLobbies database the `gamelobby` import reads.
    pub gamelobby_db: GameLobbyDb,
    /// Show "new game detected" toasts (registers the per-user toast
    /// identity and the `2logit:` URI on the first one).
    pub notifications: bool,
    /// `[media]` from `config.toml`.
    pub media: MediaConfig,
    /// Where media-controls sessions come from; `None`: no media provider
    /// (tests that must not record the machine's real media).
    pub media_backend: Option<MediaBackend>,
    /// Media servers (Jellyfin, Plex) and the Stremio addon (`[stremio]`
    /// in `servers.stremio`); `None`: none at all (tests).
    pub servers: Option<ServersConfig>,
    /// Live music services (Spotify, Last.fm; Feature 8b); `None`: none
    /// (tests).
    pub music: Option<MusicConfig>,
    /// `[web]` from `config.toml`.
    pub web: WebConfig,
    /// Caps of file imports (Feature 8a; tests use small ones).
    pub import_limits: ImportLimits,
}

/// The GameLobbies database of the import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GameLobbyDb {
    /// `%APPDATA%\app.gamelobby.desktop\library.sqlite`.
    Default,
    /// Another file (tests).
    Path(PathBuf),
    /// No importer at all (tests that must not read the real file).
    Disabled,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            app_tracking: true,
            tracking: TrackingConfig::default(),
            games: GamesConfig::default(),
            gamelobby_db: GameLobbyDb::Default,
            notifications: true,
            media: MediaConfig::default(),
            media_backend: Some(MediaBackend::System),
            servers: Some(ServersConfig::default()),
            music: Some(MusicConfig::default()),
            web: WebConfig::default(),
            import_limits: ImportLimits::default(),
        }
    }
}

impl EngineSettings {
    /// No providers, no GameLobbies import, no toasts, no media (for
    /// tests); default tracking settings.
    pub fn without_tracking() -> Self {
        Self {
            app_tracking: false,
            tracking: TrackingConfig::default(),
            games: GamesConfig::default(),
            gamelobby_db: GameLobbyDb::Disabled,
            notifications: false,
            media: MediaConfig::default(),
            media_backend: None,
            servers: None,
            music: None,
            web: WebConfig::default(),
            import_limits: ImportLimits::default(),
        }
    }
}

/// What the IPC server asks the engine. Status facts are immutable after
/// start-up (no locks, no database); data queries go to the reader thread;
/// writes go to the writer thread.
struct EngineService {
    started: Instant,
    db_schema_version: i64,
    provider_count: usize,
    reader: Arc<Reader>,
    writer: WriterClient,
    clock: Arc<dyn Clock>,
    apps: Option<AppsControl>,
    /// Current tracking settings (short lock; never held during file I/O).
    tracking: Arc<Mutex<TrackingConfig>>,
    settings_writer: SettingsWriter,
    games: GamesService,
    media: Option<MediaControl>,
    media_config: Arc<Mutex<MediaConfig>>,
    servers: Option<ServersControl>,
    stremio_config: Arc<Mutex<StremioConfig>>,
    web_config: Arc<Mutex<WebConfig>>,
    /// When each browser's extension last reported.
    web_browsers: Mutex<HashMap<String, UtcMillis>>,
    imports: Imports,
    music: Option<MusicControl>,
    /// Song covers (exclusions forget them).
    covers: CoverStore,
    /// Holds the user's pause.
    system: Arc<SystemEvents>,
    /// "Clean up old entries".
    cleanup: Cleanup,
}

impl EngineApi for EngineService {
    fn status(&self) -> EngineStatus {
        EngineStatus {
            engine_version: self.version(),
            uptime_secs: self.started.elapsed().as_secs(),
            pid: std::process::id(),
            db_schema_version: self.db_schema_version,
            provider_count: self.provider_count,
            paused_until_ms: self.system.paused_until(),
        }
    }

    fn version(&self) -> String {
        env!("CARGO_PKG_VERSION").to_owned()
    }

    fn query(&self, query: DataQuery) -> QueryFuture {
        self.reader.query(query)
    }

    fn command(&self, command: Command) -> QueryFuture {
        match command {
            Command::SetSubjectExcluded {
                subject_id,
                excluded,
            } => self.set_subject_excluded(subject_id, excluded),
            Command::EditHistory(edit) => self.edit_history(edit),
            Command::GetSettings => {
                let settings = self.settings();
                Box::pin(async move { Response::Settings(settings) })
            }
            Command::SetSettings {
                idle_threshold_secs,
            } => self.set_settings(SettingsChange::IdleThreshold(idle_threshold_secs)),
            Command::AnswerGameCandidate {
                candidate_id,
                answer,
            } => self.games.answer(candidate_id, answer),
            Command::MarkAsGame { subject_id, name } => self.games.mark(subject_id, name),
            Command::UnmarkGame { subject_id } => self.games.unmark(subject_id),
            Command::GetGamesSettings => {
                let settings = self.games.settings();
                Box::pin(async move { Response::GamesSettings(settings) })
            }
            Command::SetGamesSettings { source } => {
                self.set_settings(SettingsChange::GameSource(source))
            }
            Command::GamelobbyStatus => {
                let status = self.games.gamelobby_status();
                Box::pin(async move { Response::GameLobbyStatus(status) })
            }
            Command::GamelobbySyncNow => self.games.gamelobby_sync(false),
            Command::GamelobbyAcceptChanges => self.games.gamelobby_sync(true),
            Command::GamelobbyCoverFiles { key } => self.games.gamelobby_cover_files(key),
            Command::GetMediaSettings => {
                let config = *self
                    .media_config
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Box::pin(
                    async move { Response::MediaSettings(MediaSettings::from_config(&config)) },
                )
            }
            Command::SetMediaSettings(settings) => {
                // An absent `song_covers` (an older page) keeps the current
                // value.
                let current = *self
                    .media_config
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let config = settings.apply_to(&current);
                if let Err(e) = config.validate() {
                    let message = e.to_string();
                    return Box::pin(
                        async move { Response::error(ErrorCode::BadRequest, message) },
                    );
                }
                self.set_settings(SettingsChange::Media(config))
            }
            Command::MediaStatus => {
                let mut status = self
                    .media
                    .as_ref()
                    .map(MediaControl::status)
                    .unwrap_or_default();
                // Last.fm's "now playing" (Feature 8b; shown, never stored).
                if let Some(music) = &self.music {
                    status.now_playing.extend(music.now_playing());
                }
                Box::pin(async move { Response::MediaStatus(status) })
            }
            Command::MediaServer(command) => match &self.servers {
                Some(servers) => servers.request(command),
                None => Box::pin(async {
                    Response::error(ErrorCode::Unavailable, "media servers are not available")
                }),
            },
            Command::GetStremioSettings => {
                let config = *self
                    .stremio_config
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                Box::pin(
                    async move { Response::StremioSettings(StremioSettings::from_config(&config)) },
                )
            }
            Command::SetStremioSettings(settings) => {
                let config = settings.to_config();
                if let Err(e) = config.validate() {
                    let message = e.to_string();
                    return Box::pin(
                        async move { Response::error(ErrorCode::BadRequest, message) },
                    );
                }
                self.set_settings(SettingsChange::Stremio(config))
            }
            Command::GetWebSettings => {
                let settings = WebSettings::from_config(&self.web_config());
                Box::pin(async move { Response::WebSettings(settings) })
            }
            Command::SetWebSettings(settings) => {
                let config = settings.to_config();
                if let Err(e) = config.validate() {
                    let message = e.to_string();
                    return Box::pin(
                        async move { Response::error(ErrorCode::BadRequest, message) },
                    );
                }
                self.set_settings(SettingsChange::Web(config))
            }
            Command::WebStatus => {
                let status = self.web_status();
                Box::pin(async move { Response::WebStatus(status) })
            }
            Command::SetPause { minutes } => self.set_pause(minutes),
            Command::ReportSite {
                browser,
                helper,
                host,
            } => {
                let response = self.report_site(browser, helper, host);
                Box::pin(async move { response })
            }
            Command::Import(command) => self.imports.request(command),
            Command::Music(command) => match &self.music {
                Some(music) => music.request(command),
                None => Box::pin(async {
                    Response::error(ErrorCode::Unavailable, "music services are not available")
                }),
            },
            Command::CleanupRun => self.cleanup.run(),
            Command::SetMark {
                subject_id,
                status,
                rating,
            } => self.write(
                move |conn, now| {
                    twologit_storage::marks::set_mark(conn, subject_id, status, rating, now)
                        .map(Response::Mark)
                },
                "could not save a mark",
            ),
            Command::SaveBook { id, book } => self.write(
                move |conn, now| {
                    twologit_storage::books::save_book(conn, id, &book, now).map(Response::Book)
                },
                "could not save a book",
            ),
            Command::DeleteBook { id } => self.write(
                move |conn, _| {
                    twologit_storage::books::delete_book(conn, id)
                        .map(|()| Response::BookDeleted { id })
                },
                "could not delete a book",
            ),
            Command::SetLetterboxdSent { subject_ids, sent } => self.write(
                move |conn, now| {
                    twologit_storage::letterboxd::set_sent(conn, &subject_ids, sent, now)
                        .map(|count| Response::LetterboxdSent { count })
                },
                "could not save which movies are on Letterboxd",
            ),
            Command::ReadLetterboxdFile { path, offset } => Box::pin(async move {
                let read = tokio::task::spawn_blocking(move || {
                    crate::imports::letterboxd::read_page(path.expose(), offset)
                });
                match read.await {
                    Ok(Ok(page)) => Response::LetterboxdFile(page),
                    Ok(Err((code, message))) => Response::error(code, message),
                    Err(_) => Response::error(ErrorCode::Internal, "the file could not be read"),
                }
            }),
            Command::ImportLetterboxd { movies } => self.write(
                move |conn, now| {
                    let movies =
                        crate::imports::letterboxd::to_import(movies, crate::clock::tz_offset_at)?;
                    twologit_storage::letterboxd::import_movies(conn, &movies, now)
                        .map(Response::LetterboxdImported)
                },
                "could not import movies from Letterboxd",
            ),
            Command::ReadListFile {
                source,
                path,
                offset,
            } => {
                let times = self.times();
                Box::pin(async move {
                    let read = tokio::task::spawn_blocking(move || {
                        crate::imports::lists::read_page(source, path.expose(), offset, times)
                    });
                    match read.await {
                        Ok(Ok(page)) => Response::ListFile(page),
                        Ok(Err((code, message))) => Response::error(code, message),
                        Err(_) => {
                            Response::error(ErrorCode::Internal, "the file could not be read")
                        }
                    }
                })
            }
            Command::ImportList { source, path, keys } => {
                let (times, now) = (self.times(), self.clock.now_ms());
                let writer = self.writer.clone();
                Box::pin(async move {
                    // Read before the writer is asked: recording goes on.
                    let read = tokio::task::spawn_blocking(move || {
                        crate::imports::lists::read_items(source, path.expose(), &keys, times)
                    });
                    let items = match read.await {
                        Ok(Ok(items)) => items,
                        Ok(Err((code, message))) => return Response::error(code, message),
                        Err(_) => {
                            return Response::error(
                                ErrorCode::Internal,
                                "the file could not be read",
                            );
                        }
                    };
                    let import = move |conn: &mut rusqlite::Connection, now| {
                        twologit_storage::lists::import(conn, source, &items, now)
                            .map(Response::ListImported)
                    };
                    write_with(&writer, now, import, "could not import a list").await
                })
            }
        }
    }
}

/// See [`EngineService::write`].
fn write_with(
    writer: &WriterClient,
    now: i64,
    f: impl FnOnce(&mut rusqlite::Connection, i64) -> twologit_storage::Result<Response>
    + Send
    + 'static,
    what: &'static str,
) -> QueryFuture {
    let (tx, rx) = oneshot::channel();
    let queued = writer.exec(move |conn| {
        let _ = tx.send(f(conn, now));
    });
    Box::pin(async move {
        if queued.is_err() {
            return unavailable();
        }
        match rx.await {
            Ok(Ok(response)) => response,
            Ok(Err(StorageError::NotFound(m))) => Response::error(ErrorCode::NotFound, m),
            Ok(Err(StorageError::Conflict(m))) => Response::error(ErrorCode::Conflict, m),
            Ok(Err(StorageError::Invalid(v))) => {
                Response::error(ErrorCode::BadRequest, v.to_string())
            }
            Ok(Err(e)) => {
                tracing::error!(error = %e, "{what}");
                Response::error(ErrorCode::Internal, "the change failed; see the engine log")
            }
            Err(_) => unavailable(),
        }
    })
}

impl EngineService {
    fn web_config(&self) -> WebConfig {
        self.web_config
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn web_status(&self) -> WebStatus {
        let mut browsers: Vec<WebBrowser> = self
            .web_browsers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(browser, at)| WebBrowser {
                browser: browser.clone(),
                last_report_utc_ms: *at,
            })
            .collect();
        browsers.sort_by(|a, b| a.browser.cmp(&b.browser));
        WebStatus {
            enabled: self.web_config().enabled,
            browsers,
        }
    }

    /// The browser helper's report. Host names are never logged.
    fn report_site(&self, browser: String, helper: u32, host: Option<String>) -> Response {
        if !self.web_config().enabled {
            return Response::SiteReported { recording: false };
        }
        let browser = browser.trim().to_lowercase();
        if SubjectRef::application(&browser, &browser).is_err() {
            return Response::error(ErrorCode::BadRequest, "not a browser name");
        }
        {
            let mut seen = self
                .web_browsers
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if seen.len() < MAX_BROWSERS || seen.contains_key(&browser) {
                seen.insert(browser.clone(), self.clock.now_ms());
            }
        }
        if let Some(apps) = &self.apps {
            let site = host.as_deref().and_then(twologit_core::web::site_of_host);
            apps.site(helper, browser, site);
        }
        Response::SiteReported { recording: true }
    }

    fn set_pause(&self, minutes: Option<u32>) -> QueryFuture {
        if minutes.is_some_and(|m| !(1..=MAX_PAUSE_MINUTES).contains(&m)) {
            return Box::pin(async {
                Response::error(
                    ErrorCode::BadRequest,
                    format!("a pause lasts 1 to {MAX_PAUSE_MINUTES} minutes"),
                )
            });
        }
        let system = self.system.clone();
        let mut status = self.status();
        Box::pin(async move {
            // May wait for a sleep notification that is being handled.
            let done = tokio::task::spawn_blocking(move || {
                system.set_pause(minutes);
                system.paused_until()
            });
            match done.await {
                Ok(until) => {
                    status.paused_until_ms = until;
                    Response::Status(status)
                }
                Err(_) => unavailable(),
            }
        })
    }

    fn settings(&self) -> Settings {
        let tracking = self
            .tracking
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Settings::from_config(&Config {
            tracking,
            ..Config::default()
        })
    }

    /// Runs on the writer connection. The tracker is told inside the job,
    /// right after the commit, so the database and the tracker agree even
    /// if the IPC caller gives up waiting.
    fn set_subject_excluded(&self, subject_id: i64, excluded: bool) -> QueryFuture {
        let (tx, rx) = oneshot::channel();
        let now = self.clock.now_ms();
        let apps = self.apps.clone();
        let media = self.media.clone();
        let covers = self.covers.cache.clone();
        let queued = self.writer.exec(move |conn| {
            // Entries merged with it are hidden with it (ADR 0011).
            let mut group = merges::group(conn, subject_id).unwrap_or_default();
            if !group.contains(&subject_id) {
                group.push(subject_id);
            }
            let before = merges::tracked_exclusions(conn, &group).unwrap_or_default();
            let result = edits::set_subject_excluded(conn, subject_id, excluded, now)
                .and_then(|()| queries::get_subject(conn, subject_id));
            if excluded && result.is_ok() {
                // Stored covers went with the edit; memory ones go now.
                covers.after_exclusion(conn);
            }
            if let Ok(Some(_)) = &result {
                // Excluded apps are not recorded at all, media included. The
                // trackers get the effective state: an entry merged into an
                // excluded one stays excluded even when it is included itself.
                push_exclusion_changes(conn, &group, &before, &apps, &media, Some(subject_id));
            }
            let _ = tx.send(result);
        });
        Box::pin(async move {
            if queued.is_err() {
                return unavailable();
            }
            match rx.await {
                Ok(Ok(Some(subject))) => {
                    tracing::info!(subject_id, excluded, "subject exclusion changed");
                    Response::Subject(subject)
                }
                Ok(Ok(None)) | Ok(Err(StorageError::NotFound(_))) => Response::error(
                    ErrorCode::NotFound,
                    format!("subject {subject_id} does not exist"),
                ),
                Ok(Err(StorageError::Invalid(v))) => {
                    Response::error(ErrorCode::BadRequest, v.to_string())
                }
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "could not change a subject's exclusion");
                    Response::error(ErrorCode::Internal, "the change failed; see the engine log")
                }
                Err(_) => unavailable(),
            }
        })
    }

    /// Runs on the writer connection, one transaction per edit. A merge or
    /// separation can change what the trackers must not record: they are
    /// told right after the commit, as for `set_subject_excluded`.
    fn edit_history(&self, edit: HistoryEdit) -> QueryFuture {
        let (tx, rx) = oneshot::channel();
        let now = self.clock.now_ms();
        let apps = self.apps.clone();
        let media = self.media.clone();
        let covers = self.covers.cache.clone();
        let queued = self.writer.exec(move |conn| {
            let touched: Vec<i64> = match &edit {
                HistoryEdit::Merge {
                    subject_id,
                    into_subject_id,
                } => [*subject_id, *into_subject_id]
                    .iter()
                    .flat_map(|id| merges::group(conn, *id).unwrap_or_default())
                    .collect(),
                HistoryEdit::Separate { subject_id } => {
                    merges::group(conn, *subject_id).unwrap_or_default()
                }
                _ => Vec::new(),
            };
            let before = merges::tracked_exclusions(conn, &touched).unwrap_or_default();
            let result = history::apply(conn, &edit, now, crate::clock::tz_offset_at);
            if result.is_ok() && !touched.is_empty() {
                covers.after_exclusion(conn);
                push_exclusion_changes(conn, &touched, &before, &apps, &media, None);
            }
            let _ = tx.send(result);
        });
        Box::pin(async move {
            if queued.is_err() {
                return unavailable();
            }
            match rx.await {
                Ok(Ok(HistoryResult::Span(detail))) => Response::Span(detail),
                Ok(Ok(HistoryResult::Subject(subject))) => Response::Subject(*subject),
                Ok(Ok(HistoryResult::Categories(items))) => Response::Categories { items },
                Ok(Err(StorageError::NotFound(m))) => Response::error(ErrorCode::NotFound, m),
                Ok(Err(StorageError::Conflict(m))) => Response::error(ErrorCode::Conflict, m),
                Ok(Err(StorageError::Invalid(v))) => {
                    Response::error(ErrorCode::BadRequest, v.to_string())
                }
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "could not apply a history edit");
                    Response::error(ErrorCode::Internal, "the change failed; see the engine log")
                }
                Err(_) => unavailable(),
            }
        })
    }

    /// Run a plain edit (marks, books) on the writer connection; storage
    /// errors map to their IPC codes.
    fn write(
        &self,
        f: impl FnOnce(&mut rusqlite::Connection, i64) -> twologit_storage::Result<Response>
        + Send
        + 'static,
        what: &'static str,
    ) -> QueryFuture {
        write_with(&self.writer, self.clock.now_ms(), f, what)
    }

    fn times(&self) -> crate::imports::lists::Times {
        crate::imports::lists::Times {
            now: self.clock.now_ms(),
            tz_at: crate::clock::tz_offset_at,
        }
    }

    /// Validate, then hand the change to the settings writer (persist to
    /// config.toml atomically, then apply live).
    fn set_settings(&self, change: SettingsChange) -> QueryFuture {
        if let SettingsChange::IdleThreshold(secs) = change {
            if let Err(e) = twologit_core::config::check_idle_threshold(secs) {
                let message = e.to_string();
                return Box::pin(async move { Response::error(ErrorCode::BadRequest, message) });
            }
        }
        let (tx, rx) = oneshot::channel();
        let queued = self.settings_writer.submit(change, tx);
        Box::pin(async move {
            if !queued {
                return unavailable();
            }
            rx.await.unwrap_or_else(|_| unavailable())
        })
    }
}

/// One settings change requested over IPC.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SettingsChange {
    IdleThreshold(u32),
    GameSource(GameSource),
    Media(MediaConfig),
    Stremio(StremioConfig),
    Web(WebConfig),
}

type SettingsJob = (SettingsChange, oneshot::Sender<Response>);

/// One thread, started on the first settings change, that writes
/// config.toml for every change in turn (so writes are serialised and never
/// run on the IPC thread). The in-memory settings are updated under a short
/// lock after the file was written; readers never wait for file I/O. The
/// thread blocks in `recv()` between changes and ends with the engine.
#[derive(Clone)]
struct LiveSettings {
    paths: AppPaths,
    tracking: Arc<Mutex<TrackingConfig>>,
    games: Arc<Mutex<GamesConfig>>,
    apps: Option<AppsControl>,
    gamelobby: Option<GlControl>,
    media: Arc<Mutex<MediaConfig>>,
    media_control: Option<MediaControl>,
    stremio: Arc<Mutex<StremioConfig>>,
    servers: Option<ServersControl>,
    covers: CoverStore,
    web: Arc<Mutex<WebConfig>>,
}

struct SettingsWriter {
    tx: Mutex<Option<mpsc::Sender<SettingsJob>>>,
    live: LiveSettings,
}

impl SettingsWriter {
    fn submit(&self, change: SettingsChange, reply: oneshot::Sender<Response>) -> bool {
        let mut tx = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
        if tx.is_none() {
            let (job_tx, job_rx) = mpsc::channel::<SettingsJob>();
            let live = self.live.clone();
            let spawned = std::thread::Builder::new()
                .name("2logit-settings".into())
                .spawn(move || {
                    for (change, reply) in job_rx {
                        let _ = reply.send(apply_settings(&live, change));
                    }
                });
            if spawned.is_err() {
                return false;
            }
            *tx = Some(job_tx);
        }
        match tx.as_ref() {
            Some(sender) if sender.send((change, reply)).is_ok() => true,
            _ => {
                *tx = None;
                false
            }
        }
    }
}

fn apply_settings(live: &LiveSettings, change: SettingsChange) -> Response {
    let result = Config::update_file(&live.paths, |c| match change.clone() {
        SettingsChange::IdleThreshold(secs) => c.tracking.idle_threshold_secs = secs,
        SettingsChange::GameSource(source) => c.games.source = source,
        SettingsChange::Media(media) => c.media = media,
        SettingsChange::Stremio(stremio) => c.stremio = stremio,
        SettingsChange::Web(web) => c.web = web,
    });
    match result {
        Ok(config) => match change {
            SettingsChange::IdleThreshold(secs) => {
                *live.tracking.lock().unwrap_or_else(PoisonError::into_inner) =
                    config.tracking.clone();
                if let Some(apps) = &live.apps {
                    apps.set_idle_threshold(config.tracking.idle_threshold_secs);
                }
                if let Some(media) = &live.media_control {
                    media.set_idle_threshold(config.tracking.idle_threshold_secs);
                }
                tracing::info!(idle_threshold_secs = secs, "settings changed");
                Response::Settings(Settings::from_config(&config))
            }
            SettingsChange::GameSource(source) => {
                GamesService::apply_source(
                    &live.games,
                    live.apps.as_ref(),
                    live.gamelobby.as_ref(),
                    source,
                );
                tracing::info!(source = source.as_str(), "game source changed");
                Response::GamesSettings(twologit_core::query::GamesSettings { source })
            }
            SettingsChange::Media(_) => {
                *live.media.lock().unwrap_or_else(PoisonError::into_inner) = config.media;
                // Before the media thread hears of it: a cover read under
                // the old setting is dropped (new generation), and switching
                // off deletes every kept cover.
                live.covers.set_enabled(config.media.song_covers);
                if let Some(media) = &live.media_control {
                    media.set_settings(config.media);
                }
                tracing::info!(
                    media_controls = config.media.media_controls,
                    local_players = config.media.local_players,
                    mpc_web = config.media.mpc_web,
                    song_covers = config.media.song_covers,
                    "media settings changed"
                );
                Response::MediaSettings(MediaSettings::from_config(&config.media))
            }
            SettingsChange::Stremio(_) => {
                *live.stremio.lock().unwrap_or_else(PoisonError::into_inner) = config.stremio;
                if let Some(servers) = &live.servers {
                    servers.set_stremio(config.stremio);
                }
                tracing::info!(
                    enabled = config.stremio.enabled,
                    port = config.stremio.port,
                    cinemeta = config.stremio.cinemeta,
                    calendar = config.stremio.calendar,
                    "Stremio settings changed"
                );
                Response::StremioSettings(StremioSettings::from_config(&config.stremio))
            }
            SettingsChange::Web(_) => {
                *live.web.lock().unwrap_or_else(PoisonError::into_inner) = config.web.clone();
                if let Some(apps) = &live.apps {
                    apps.set_web(config.web.clone());
                }
                tracing::info!(
                    enabled = config.web.enabled,
                    never = config.web.never.len(),
                    "website tracking settings changed"
                );
                Response::WebSettings(WebSettings::from_config(&config.web))
            }
        },
        Err(e) => {
            tracing::error!(error = %e, "could not save the settings");
            Response::error(
                ErrorCode::Internal,
                format!("the settings could not be saved: {e}"),
            )
        }
    }
}

fn unavailable() -> Response {
    Response::error(
        ErrorCode::Unavailable,
        "the engine is not accepting changes right now",
    )
}

/// Power and session events from the hidden window (see `session_end`).
struct SystemEvents {
    apps: Option<AppsControl>,
    media: Option<MediaControl>,
    servers: Option<ServersControl>,
    music: Option<MusicControl>,
    writer: WriterClient,
    clock: Arc<dyn Clock>,
    /// Suspend and resume each run once per sleep, although Windows may
    /// report them twice (WM_POWERBROADCAST plus the suspend/resume
    /// registration, RESUMEAUTOMATIC plus RESUMESUSPEND).
    suspended: AtomicBool,
    /// A sleep Windows did report since the last [`Self::check_sleep`].
    reported_sleep: AtomicBool,
    /// Wall clock and total sleep time at the last [`Self::check_sleep`].
    last_check: Mutex<(UtcMillis, u64)>,
    /// When the user's pause ends. The trackers record only while there is
    /// neither a pause nor a sleep.
    paused: watch::Sender<Option<UtcMillis>>,
    /// Held while the trackers are told about a pause or a sleep, so that
    /// one ending never resumes them during the other.
    switching: Mutex<()>,
}

/// How often the engine looks for a sleep Windows did not report.
const SLEEP_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Shorter gaps are not worth interrupting spans for.
const MIN_MISSED_SLEEP_MS: u64 = 60_000;

impl SystemEvents {
    /// Windows does not always announce a sleep (critical battery, some
    /// standby transitions). `slept_ms` is the total time this PC has slept
    /// since it started; if it grew without a notification, end the open
    /// spans where the engine was last awake and start again now, so sleep
    /// never counts as activity.
    fn check_sleep(&self, slept_ms: u64) {
        let now = self.clock.now_ms();
        let (awake_until, slept_before) = {
            let mut last = self.last_check.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *last, (now, slept_ms))
        };
        // `suspended` first: a resume sets `reported_sleep` before it clears
        // `suspended`, so a resume at this very moment is always noticed.
        let suspended = self.suspended.load(Ordering::SeqCst);
        let reported = self.reported_sleep.swap(false, Ordering::SeqCst);
        if slept_ms.saturating_sub(slept_before) < MIN_MISSED_SLEEP_MS {
            return;
        }
        if suspended {
            // Awake again, but the resume was not announced (yet).
            self.handle(SystemEvent::Resume, now);
        } else if !reported {
            tracing::warn!("the PC slept without a notification; ending spans before the sleep");
            self.handle(SystemEvent::Suspend, awake_until.min(now));
            self.handle(SystemEvent::Resume, now);
        }
    }
}

impl SystemEvents {
    fn resume_trackers(&self, now: UtcMillis) {
        if let Some(apps) = &self.apps {
            apps.resume(now);
        }
        if let Some(media) = &self.media {
            media.resume(now);
        }
    }

    /// Set the pause and remember it for the next start of the engine.
    fn store_pause(&self, until: Option<UtcMillis>) {
        self.paused.send_replace(until);
        let queued = self.writer.exec(move |conn| {
            if let Err(e) = meta::set_paused_until(conn, until) {
                tracing::warn!(error = %e, "could not save the pause; a restart would end it");
            }
        });
        if queued.is_err() {
            tracing::warn!("could not save the pause; a restart would end it");
        }
    }

    /// End the pause if it is over (looked at every
    /// [`SLEEP_CHECK_INTERVAL`] and after a sleep).
    fn check_pause(&self) {
        let _switching = self.switching.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.clock.now_ms();
        if self.end_due_pause(now) && !self.suspended.load(Ordering::SeqCst) {
            self.resume_trackers(now);
        }
    }

    /// Call with `switching` held. True if a pause ended.
    fn end_due_pause(&self, now: UtcMillis) -> bool {
        let until = *self.paused.borrow();
        if until.is_none_or(|until| pause_lasts(until, now)) {
            return false;
        }
        tracing::info!("the pause is over; tracking goes on");
        self.store_pause(None);
        true
    }
}

/// Whether a pause until `until` is still on. One further ahead than any
/// pause can be (the clock was set back) is not.
fn pause_lasts(until: UtcMillis, now: UtcMillis) -> bool {
    until > now && until - now <= i64::from(MAX_PAUSE_MINUTES) * 60_000
}

/// Run [`SystemEvents::check_sleep`] and [`SystemEvents::check_pause`]
/// until the engine is gone.
fn watch_for_missed_sleep(events: &Arc<SystemEvents>) {
    let events = Arc::downgrade(events);
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(SLEEP_CHECK_INTERVAL);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            timer.tick().await;
            let Some(events) = events.upgrade() else {
                return;
            };
            // Ending spans waits for the writer: not on a runtime thread.
            let _ = tokio::task::spawn_blocking(move || {
                events.check_sleep(crate::clock::slept_ms());
                events.check_pause();
            })
            .await;
        }
    });
}

impl SystemEventHandler for SystemEvents {
    fn on_system_event(&self, event: SystemEvent) {
        self.handle(event, self.clock.now_ms());
    }

    fn paused_until(&self) -> Option<UtcMillis> {
        *self.paused.borrow()
    }

    fn set_pause(&self, minutes: Option<u32>) {
        let _switching = self.switching.lock().unwrap_or_else(|e| e.into_inner());
        let now = self.clock.now_ms();
        let was_paused = self.paused.borrow().is_some();
        let asleep = self.suspended.load(Ordering::SeqCst);
        match minutes {
            Some(minutes) => {
                if !was_paused && !asleep {
                    if let Some(apps) = &self.apps {
                        apps.pause(now);
                    }
                    if let Some(media) = &self.media {
                        media.pause(now);
                    }
                }
                tracing::info!(minutes, "tracking is paused");
                self.store_pause(Some(now + i64::from(minutes) * 60_000));
            }
            None if was_paused => {
                tracing::info!("the pause was ended; tracking goes on");
                self.store_pause(None);
                if !asleep {
                    self.resume_trackers(now);
                }
            }
            None => {}
        }
    }
}

impl SystemEvents {
    fn handle(&self, event: SystemEvent, now: UtcMillis) {
        match event {
            SystemEvent::Suspend => {
                let switching = self.switching.lock().unwrap_or_else(|e| e.into_inner());
                if self.suspended.swap(true, Ordering::SeqCst) {
                    tracing::debug!("duplicate suspend notification ignored");
                    return;
                }
                tracing::info!("system is suspending; closing open spans");
                // The tracker ends its spans (reason `sleep`) and pauses ...
                if let Some(apps) = &self.apps {
                    if !apps.suspend(now) {
                        tracing::warn!("the application tracker did not confirm the suspend");
                    }
                }
                if let Some(media) = &self.media {
                    if !media.suspend(now) {
                        tracing::warn!("media tracking did not confirm the suspend");
                    }
                }
                drop(switching);
                // ... then the writer commits and closes anything still open.
                let (tx, rx) = mpsc::channel();
                self.writer.close_all_open(
                    now,
                    self.clock.tz_offset_min(),
                    EndReason::Sleep,
                    move |r| {
                        let _ = tx.send(r);
                    },
                );
                match rx.recv_timeout(SUSPEND_CLOSE_TIMEOUT) {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => tracing::error!(error = %e, "could not close spans on suspend"),
                    Err(_) => tracing::warn!("closing spans on suspend took too long"),
                }
            }
            SystemEvent::Resume => {
                let _switching = self.switching.lock().unwrap_or_else(|e| e.into_inner());
                if self.suspended.load(Ordering::SeqCst) {
                    self.reported_sleep.store(true, Ordering::SeqCst);
                }
                if !self.suspended.swap(false, Ordering::SeqCst) {
                    tracing::debug!("resume notification without a suspend ignored");
                    return;
                }
                tracing::info!("system resumed");
                self.end_due_pause(now);
                if self.paused.borrow().is_none() {
                    self.resume_trackers(now);
                }
                if let Some(servers) = &self.servers {
                    servers.resume();
                }
                if let Some(music) = &self.music {
                    music.resume();
                }
            }
            other => {
                let change = match other {
                    SystemEvent::Lock => SessionChange::Lock,
                    SystemEvent::Unlock => SessionChange::Unlock,
                    SystemEvent::Disconnect => SessionChange::Disconnect,
                    _ => SessionChange::Connect,
                };
                tracing::debug!(?change, "session change");
                if let Some(apps) = &self.apps {
                    apps.session(change);
                }
            }
        }
    }
}

/// A started engine. Create inside a tokio runtime.
pub struct Engine {
    server: IpcServer,
    providers: ProviderRegistry,
    /// The GameLobbies importer (stopped after the providers).
    gamelobby: Option<GlImporter>,
    /// Media servers (stopped first: they feed the media provider).
    servers: Option<Servers>,
    /// Music services (stopped with the media servers).
    music: Option<Music>,
    /// File imports (stopped before everything else that writes).
    imports: Imports,
    /// Single database writer; owns the read-write connection.
    writer: WriterHandle,
    /// Read-only connection for IPC queries.
    reader: Arc<Reader>,
    system_events: Arc<SystemEvents>,
}

impl Engine {
    /// Claim the pipe, then open the database and start serving. Create
    /// inside a tokio runtime.
    pub fn start(options: EngineOptions) -> Result<Self> {
        let listener = bind_pipe(&options.pipe_name)?;
        Self::start_with_listener(options.paths, listener, options.settings)
    }

    /// Start on a pipe that has already been claimed with
    /// [`IpcListener::bind`]. The binary claims the pipe before it reads the
    /// config, so a second engine stops before touching any shared state.
    pub fn start_with_listener(
        paths: AppPaths,
        listener: IpcListener,
        settings: EngineSettings,
    ) -> Result<Self> {
        let started = Instant::now();

        let database = Database::open_default(&paths)?;
        let db_schema_version = database.schema_version();
        let db_path = database.path().to_path_buf();
        tracing::info!(schema_version = db_schema_version, "database ready");

        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        // Runs crash recovery before the writer thread starts.
        let writer = WriterHandle::start(database, clock.clone(), WriterConfig::default())?;
        // Song covers: the index of stored ones, or (switched off, perhaps
        // in config.toml while the engine was stopped) none at all.
        let covers = Arc::new(CoverCache::new(settings.media.song_covers));
        if settings.media.song_covers {
            let now_ms = clock.now_ms();
            match writer.exec_blocking(move |conn| {
                twologit_storage::song_covers::generic_digests(conn, now_ms)
            }) {
                Ok(digests) => covers.set_generic(digests),
                Err(e) => tracing::warn!(error = %e, "could not read the generic pictures"),
            }
            match writer.exec_blocking(|conn| twologit_storage::song_covers::stored_index(conn)) {
                Ok(entries) => covers.set_stored(entries),
                Err(e) => tracing::warn!(error = %e, "could not read the song cover index"),
            }
        } else {
            match writer.exec_blocking(|conn| twologit_storage::song_covers::delete_all(conn)) {
                Ok(0) => {}
                Ok(n) => tracing::info!(covers = n, "song covers are off; deleted"),
                Err(e) => tracing::warn!(error = %e, "could not delete the song covers"),
            }
        }
        let cover_store = CoverStore {
            writer: writer.client(),
            cache: covers.clone(),
            clock: clock.clone(),
            cap_bytes: twologit_storage::song_covers::TOTAL_CAP_BYTES,
        };
        let reader = Reader::start_with_covers(db_path.clone(), clock.clone(), covers.clone())
            .map_err(EngineError::Thread)?;

        // Game candidates answered while their session was still open (and
        // closed by crash recovery since) get their corrections now.
        let now = clock.now_ms();
        match writer.exec_blocking(move |conn| store::reconcile_all(conn, now)) {
            Ok(0) => {}
            Ok(n) => tracing::info!(spans = n, "updated sessions of answered game candidates"),
            Err(e) => tracing::warn!(error = %e, "could not update answered game candidates"),
        }

        // What Windows recorded of Stremio while its add-on did too (ADR 0013).
        match writer.exec_blocking(move |conn| {
            twologit_storage::duplicates::hide_stremio_doubles(conn, now)
        }) {
            Ok(0) => {}
            Ok(n) => tracing::info!(spans = n, "hid plays recorded twice"),
            Err(e) => tracing::warn!(error = %e, "could not look for plays recorded twice"),
        }

        // A pause that was on when the engine stopped goes on.
        let stored = writer.exec_blocking(|conn| meta::paused_until(conn))?;
        let paused = stored.filter(|until| pause_lasts(*until, now));
        if stored.is_some() && paused.is_none() {
            // Over: it must not come back if the clock is ever set back.
            writer.exec_blocking(|conn| meta::set_paused_until(conn, None))?;
        }
        if paused.is_some() {
            tracing::info!("tracking is still paused");
        }

        let source = settings.games.source;
        let scratch = paths.data_dir().join("tmp").join("gamelobby");
        let gamelobby = start_gamelobby(&settings.gamelobby_db, source, &writer, &clock, &scratch);
        let gamelobby_control = gamelobby.as_ref().map(GlImporter::control);

        let mut providers = ProviderRegistry::new();
        let mut apps = None;
        // Media tracking: created first so the application tracker can
        // report player processes to it; registered after it (stopped
        // before it).
        let mut media_provider = match settings.media_backend.clone() {
            Some(backend) => {
                let excluded_apps = writer
                    .exec_blocking(|conn| queries::application_subjects(conn))?
                    .into_iter()
                    .filter(|s| s.excluded)
                    .map(|s| s.canonical_key)
                    .collect();
                Some(
                    MediaProvider::new(settings.media, backend)
                        .with_init(MediaInit {
                            paused: paused.is_some(),
                            excluded_apps,
                            idle_threshold_secs: settings.tracking.idle_threshold_secs,
                        })
                        .with_covers(MediaCovers::new(
                            covers.clone(),
                            Box::new(cover_store.clone()),
                        )),
                )
            }
            None => None,
        };
        let media = media_provider.as_ref().map(MediaProvider::control);
        if settings.app_tracking {
            let mut init = load_apps_init(&writer, &settings.tracking, &settings.games)?;
            init.web = settings.web.clone();
            init.paused = paused.is_some();
            init.excluded_sites = writer.exec_blocking(|conn| queries::excluded_websites(conn))?;
            tracing::info!(
                known = init.known.len(),
                excluded = init.excluded.len(),
                games = init.games.links.len(),
                pending_candidates = init.games.pending.len(),
                game_source = source.as_str(),
                "application tracking enabled"
            );
            let notifier = settings
                .notifications
                .then(|| Notifier::new(Notifier::dashboard_next_to_engine()));
            let hooks = EngineGameHooks {
                writer: writer.client(),
                clock: clock.clone(),
                notifier,
            };
            let mut provider = AppsProvider::new(init).with_game_hooks(Box::new(hooks));
            if let Some(media) = &media {
                provider = provider.with_player_hooks(media.player_hooks());
            }
            let control = provider.control();
            apps = Some(control.clone());
            providers.register(Box::new(provider))?;
            media_provider = media_provider
                .map(|m| m.with_video_hook(Box::new(move |keys| control.set_media_playing(keys))));
        }
        if let Some(media_provider) = media_provider {
            tracing::info!(
                media_controls = settings.media.media_controls,
                local_players = settings.media.local_players,
                mpc_web = settings.media.mpc_web,
                "media tracking enabled"
            );
            providers.register(Box::new(media_provider))?;
        }
        let media_config = Arc::new(Mutex::new(settings.media));
        let stremio_config = Arc::new(Mutex::new(
            settings
                .servers
                .as_ref()
                .map(|s| s.stremio)
                .unwrap_or_default(),
        ));
        let web_config = Arc::new(Mutex::new(settings.web.clone()));
        let servers = match settings.servers.clone() {
            Some(config) => {
                let client_id = writer
                    .exec_blocking(|conn| twologit_storage::media_servers::client_id(conn))?;
                match Servers::start(
                    config,
                    writer.client(),
                    media.clone(),
                    clock.clone(),
                    client_id,
                ) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        tracing::error!(error = %e, "could not start the media servers");
                        None
                    }
                }
            }
            None => None,
        };
        let servers_control = servers.as_ref().map(Servers::control);
        let music = match settings.music.clone() {
            Some(config) => match Music::start(config, writer.client(), clock.clone()) {
                Ok(m) => Some(m),
                Err(e) => {
                    tracing::error!(error = %e, "could not start the music services");
                    None
                }
            },
            None => None,
        };
        let music_control = music.as_ref().map(Music::control);

        // File imports: an import cut off by a crash is marked failed.
        let now = clock.now_ms();
        match writer.exec_blocking(move |conn| file_imports::fail_interrupted(conn, now)) {
            Ok(0) => {}
            Ok(n) => tracing::warn!(imports = n, "imports interrupted by an earlier stop"),
            Err(e) => tracing::warn!(error = %e, "could not check interrupted imports"),
        }
        let imports = Imports::new(
            writer.client(),
            clock.clone(),
            crate::clock::tz_offset_at,
            settings.import_limits,
        );

        let tracking = Arc::new(Mutex::new(settings.tracking.clone()));
        let games_config = Arc::new(Mutex::new(settings.games.clone()));
        let system_events = Arc::new(SystemEvents {
            apps: apps.clone(),
            media: media.clone(),
            servers: servers_control.clone(),
            music: music_control.clone(),
            writer: writer.client(),
            clock: clock.clone(),
            suspended: AtomicBool::new(false),
            reported_sleep: AtomicBool::new(false),
            last_check: Mutex::new((clock.now_ms(), crate::clock::slept_ms())),
            paused: watch::Sender::new(paused),
            switching: Mutex::new(()),
        });
        let api = Arc::new(EngineService {
            started,
            db_schema_version,
            provider_count: providers.len(),
            reader: reader.clone(),
            writer: writer.client(),
            clock: clock.clone(),
            apps: apps.clone(),
            tracking: tracking.clone(),
            settings_writer: SettingsWriter {
                tx: Mutex::new(None),
                live: LiveSettings {
                    paths: paths.clone(),
                    tracking,
                    games: games_config.clone(),
                    apps: apps.clone(),
                    gamelobby: gamelobby_control.clone(),
                    media: media_config.clone(),
                    media_control: media.clone(),
                    stremio: stremio_config.clone(),
                    servers: servers_control.clone(),
                    covers: cover_store.clone(),
                    web: web_config.clone(),
                },
            },
            games: GamesService {
                writer: writer.client(),
                clock: clock.clone(),
                apps: apps.clone(),
                gamelobby: gamelobby_control,
                config: games_config,
                last_sync_now: Mutex::new(None),
            },
            media: media.clone(),
            media_config,
            servers: servers_control.clone(),
            stremio_config,
            web_config,
            web_browsers: Mutex::new(HashMap::new()),
            imports: imports.clone(),
            music: music_control.clone(),
            covers: cover_store,
            system: system_events.clone(),
            cleanup: Cleanup {
                writer: writer.client(),
                clock: clock.clone(),
                db_path,
                running: Arc::new(AtomicBool::new(false)),
            },
        });
        let server = IpcServer::serve(listener, api, ServerTimeouts::default());

        let ctx = ProviderContext {
            sink: writer.sink(),
            paths,
        };
        let running = providers.start_all(&ctx);
        tracing::info!(registered = providers.len(), running, "providers started");

        watch_for_missed_sleep(&system_events);
        Ok(Self {
            server,
            providers,
            gamelobby,
            servers,
            music,
            imports,
            writer,
            reader,
            system_events,
        })
    }

    /// The sink providers emit activity events into (also for tests and
    /// importers started outside the registry).
    pub fn event_sink(&self) -> SharedSink {
        self.writer.sink()
    }

    /// The database writer, e.g. to flush or to close all open spans.
    pub fn writer(&self) -> &WriterHandle {
        &self.writer
    }

    /// Receiver for power and session events; install it on the
    /// [`crate::session_end::SessionEndWatcher`] while the engine runs.
    pub fn system_event_handler(&self) -> Arc<dyn SystemEventHandler> {
        self.system_events.clone()
    }

    /// When the user's pause ends, now and on every change.
    pub fn pause_state(&self) -> watch::Receiver<Option<UtcMillis>> {
        self.system_events.paused.subscribe()
    }

    /// Resolves when a client asks the engine to shut down over IPC.
    pub async fn shutdown_requested(&self) {
        self.server.shutdown_requested().await;
    }

    /// Stop providers, close the database, then release the pipe. The pipe is
    /// the real single-instance lock, so it must be held until every piece of
    /// shared state (database, WAL checkpoint) has been released; otherwise a
    /// newly starting engine could open the database while we still close it.
    ///
    /// Order: providers stop (no new events) -> the reader closes its
    /// connection (IPC data queries now answer `unavailable`) -> the writer
    /// applies every queued event, closes open spans with end reason
    /// `shutdown`, commits and closes the database (last connection, so the
    /// WAL is checkpointed) -> the pipe is released. The writer step blocks
    /// this thread briefly (normally milliseconds).
    pub async fn shutdown(self) -> WriterStats {
        let Engine {
            server,
            mut providers,
            gamelobby,
            servers,
            music,
            imports,
            writer,
            reader,
            system_events,
        } = self;
        drop(system_events);
        // A running import stops at its next read or batch (it writes its
        // end through the writer, which is still running).
        imports.stop();
        if let Some(mut servers) = servers {
            servers.stop();
        }
        if let Some(mut music) = music {
            music.stop();
        }
        providers.stop_all();
        if let Some(mut gamelobby) = gamelobby {
            gamelobby.stop();
        }
        reader.stop();
        let stats = writer.shutdown();
        tracing::info!(
            events = stats.events_applied,
            rejected = stats.events_rejected,
            dropped = stats.events_dropped,
            closed_spans = stats.closed_at_shutdown,
            "database writer stopped"
        );
        server.stop().await;
        tracing::info!("engine stopped");
        stats
    }
}

/// Tells the trackers about every application or website of `ids` whose
/// effective exclusion (own, or of the entry it is merged into) differs from
/// `before`; `always` is told even when it did not change.
fn push_exclusion_changes(
    conn: &rusqlite::Connection,
    ids: &[i64],
    before: &[merges::TrackedExclusion],
    apps: &Option<AppsControl>,
    media: &Option<MediaControl>,
    always: Option<i64>,
) {
    let always_key = always.and_then(|id| {
        merges::tracked_exclusions(conn, &[id])
            .ok()
            .and_then(|v| v.into_iter().next())
    });
    let after = match merges::tracked_exclusions(conn, ids) {
        Ok(after) => after,
        Err(e) => {
            tracing::warn!(error = %e, "could not read exclusions after a merge");
            return;
        }
    };
    for entry in after {
        let unchanged = before.iter().any(|b| {
            b.kind == entry.kind
                && b.canonical_key == entry.canonical_key
                && b.excluded == entry.excluded
        });
        let forced = always_key
            .as_ref()
            .is_some_and(|s| s.kind == entry.kind && s.canonical_key == entry.canonical_key);
        if unchanged && !forced {
            continue;
        }
        match entry.kind {
            SubjectKind::Website => {
                if let Some(apps) = apps {
                    apps.set_site_excluded(entry.canonical_key.clone(), entry.excluded);
                }
            }
            SubjectKind::Application => {
                if let Some(apps) = apps {
                    apps.set_excluded(entry.canonical_key.clone(), entry.excluded);
                }
                if let Some(media) = media {
                    media.set_app_excluded(entry.canonical_key.clone(), entry.excluded);
                }
            }
            _ => {}
        }
    }
}

/// Known and excluded applications, read on the writer connection (crash
/// recovery has already run, so every span is closed).
fn load_apps_init(
    writer: &WriterHandle,
    tracking: &TrackingConfig,
    games: &GamesConfig,
) -> Result<AppsInit> {
    let subjects = writer.exec_blocking(|conn| queries::application_subjects(conn))?;
    let state = writer.exec_blocking(|conn| store::games_state(conn))?;
    let mut init = AppsInit {
        idle_threshold_secs: tracking.idle_threshold_secs,
        last_running_end: HashMap::new(),
        games: GamesInit {
            enabled: games.source == GameSource::Engine,
            links: state.links,
            pending: state.pending,
            asked: state.asked,
        },
        extra_game_folders: games.extra_game_folders.clone(),
        ..AppsInit::default()
    };
    for subject in subjects {
        if let Some(end) = subject.last_running_end_utc_ms {
            init.last_running_end
                .insert(subject.canonical_key.clone(), end);
        }
        if subject.excluded {
            init.excluded.push(subject.canonical_key);
        } else {
            init.known.push(subject.canonical_key);
        }
    }
    Ok(init)
}

/// Start the GameLobbies importer (its thread blocks while the import is off).
/// A failure is logged; the engine runs without the import.
fn start_gamelobby(
    db: &GameLobbyDb,
    source: GameSource,
    writer: &WriterHandle,
    clock: &Arc<dyn Clock>,
    scratch_dir: &std::path::Path,
) -> Option<GlImporter> {
    let db_path = match db {
        GameLobbyDb::Disabled => return None,
        GameLobbyDb::Path(p) => p.clone(),
        GameLobbyDb::Default => gamelobby::default_db_path()?,
    };
    let initial = writer
        .exec_blocking(|conn| store::load_sync_state(conn, gamelobby::SOURCE_ID))
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "could not read the GameLobbies sync state");
            None
        });
    let config = GlConfig {
        db_path,
        active: source == GameSource::Gamelobby,
        writer: writer.client(),
        clock: clock.clone(),
        tz_at: crate::clock::tz_offset_at,
        initial,
        debounce: gamelobby::DEBOUNCE,
        scratch_dir: scratch_dir.to_path_buf(),
        gamelobby_running: gamelobby::gamelobby_process_running,
    };
    match GlImporter::start(config) {
        Ok(importer) => Some(importer),
        Err(e) => {
            tracing::error!(error = %e, "could not start the GameLobbies importer");
            None
        }
    }
}

/// Claim the engine pipe, logging clearly if another process owns it.
fn bind_pipe(pipe_name: &str) -> Result<IpcListener> {
    IpcListener::bind(pipe_name).map_err(|e| {
        if matches!(e, IpcError::PipeInUse) {
            tracing::error!("another process already owns the engine pipe; not starting");
        }
        e.into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::atomic::AtomicI64;

    struct TestClock(AtomicI64);
    impl Clock for TestClock {
        fn now_ms(&self) -> UtcMillis {
            self.0.load(Ordering::SeqCst)
        }
        fn tz_offset_min(&self) -> i16 {
            0
        }
    }
    const MIN: i64 = 60_000;

    /// The trackers go on only when neither a pause nor a sleep is left, and
    /// the pause is remembered until it ends.
    #[test]
    fn a_pause_and_a_sleep_do_not_end_each_other() {
        use crate::apps::Input;

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(&tmp.path().join("t.db")).unwrap();
        let clock = Arc::new(TestClock(AtomicI64::new(100 * MIN)));
        let writer = WriterHandle::start(db, clock.clone(), WriterConfig::default()).unwrap();
        let provider = AppsProvider::new(AppsInit::default());
        let events = SystemEvents {
            apps: Some(provider.control()),
            media: None,
            servers: None,
            music: None,
            writer: writer.client(),
            clock: clock.clone(),
            suspended: AtomicBool::new(false),
            reported_sleep: AtomicBool::new(false),
            last_check: Mutex::new((100 * MIN, 0)),
            paused: watch::Sender::new(None),
            switching: Mutex::new(()),
        };
        let at = |minute: i64| clock.0.store(minute * MIN, Ordering::SeqCst);
        let sent = || {
            provider
                .take_inputs()
                .iter()
                .map(|i| match i {
                    Input::Pause { at_ms } => ("pause", at_ms / MIN),
                    Input::Suspend { at_ms, .. } => ("sleep", at_ms / MIN),
                    Input::Resume { at_ms } => ("resume", at_ms / MIN),
                    _ => ("other", 0),
                })
                .collect::<Vec<_>>()
        };
        let stored = || writer.exec_blocking(|c| meta::paused_until(c)).unwrap();

        // The pause outlasts a sleep.
        events.set_pause(Some(60));
        assert_eq!(sent(), [("pause", 100)]);
        assert_eq!(stored(), Some(160 * MIN));
        events.on_system_event(SystemEvent::Suspend);
        at(120);
        events.on_system_event(SystemEvent::Resume);
        events.check_pause();
        assert_eq!(sent(), [("sleep", 100)], "still paused");
        // Longer or shorter: counted from now, the trackers stay paused.
        events.set_pause(Some(15));
        assert_eq!(events.paused_until(), Some(135 * MIN));
        assert_eq!(sent(), []);
        at(135);
        events.check_pause();
        events.check_pause();
        assert_eq!(sent(), [("resume", 135)]);
        assert_eq!((events.paused_until(), stored()), (None, None));

        // Ended during a sleep: goes on after waking up, once.
        events.set_pause(Some(15));
        events.on_system_event(SystemEvent::Suspend);
        sent();
        at(160);
        events.check_pause();
        assert_eq!(sent(), [], "asleep");
        events.on_system_event(SystemEvent::Resume);
        assert_eq!(sent(), [("resume", 160)]);

        // Ended by the user; ending it twice does nothing.
        events.set_pause(Some(15));
        events.set_pause(None);
        events.set_pause(None);
        assert_eq!(sent(), [("pause", 160), ("resume", 160)]);
        assert_eq!(stored(), None);

        // A clock set far back does not make the pause endless.
        assert!(pause_lasts(160 * MIN, 159 * MIN));
        assert!(!pause_lasts(10_000 * MIN, 160 * MIN));
        writer.shutdown();
    }

    /// A sleep Windows did not announce ends the open spans where the engine
    /// was last awake; an announced one is not handled twice.
    #[test]
    fn missed_sleep_is_not_counted() {
        use twologit_core::query::HistoryEdit;

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(&tmp.path().join("t.db")).unwrap();
        let clock = Arc::new(TestClock(AtomicI64::new(100 * MIN)));
        let writer = WriterHandle::start(db, clock.clone(), WriterConfig::default()).unwrap();
        let events = SystemEvents {
            apps: None,
            media: None,
            servers: None,
            music: None,
            writer: writer.client(),
            clock: clock.clone(),
            suspended: AtomicBool::new(false),
            reported_sleep: AtomicBool::new(false),
            last_check: Mutex::new((100 * MIN, 0)),
            paused: watch::Sender::new(None),
            switching: Mutex::new(()),
        };
        let start = |name: &str, at: i64| {
            let edit = HistoryEdit::StartTimer { name: name.into() };
            writer
                .exec_blocking(move |c| history::apply(c, &edit, at, |_| 0).map(|_| ()))
                .unwrap();
        };
        let ends = || {
            writer
                .exec_blocking(|c| {
                    let mut stmt =
                        c.prepare("SELECT end_utc_ms FROM activity_spans ORDER BY id")?;
                    let rows = stmt.query_map([], |r| r.get::<_, Option<i64>>(0))?;
                    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
                })
                .unwrap()
        };
        start("a", 100 * MIN);
        // Awake: a changed wall clock alone is no sleep.
        clock.0.store(130 * MIN, Ordering::SeqCst);
        events.check_sleep(0);
        assert_eq!(ends(), [None]);
        // Eight hours asleep, unannounced.
        clock.0.store(610 * MIN, Ordering::SeqCst);
        events.check_sleep(480 * 60_000);
        assert_eq!(ends(), [Some(130 * MIN)]);
        // An announced sleep: only the spans open at its start end, and the
        // one started after waking up goes on.
        start("b", 611 * MIN);
        clock.0.store(620 * MIN, Ordering::SeqCst);
        events.on_system_event(SystemEvent::Suspend);
        clock.0.store(700 * MIN, Ordering::SeqCst);
        events.on_system_event(SystemEvent::Resume);
        start("c", 700 * MIN);
        clock.0.store(701 * MIN, Ordering::SeqCst);
        events.check_sleep(560 * 60_000);
        assert_eq!(ends(), [Some(130 * MIN), Some(620 * MIN), None]);
        writer.shutdown();
    }
}
