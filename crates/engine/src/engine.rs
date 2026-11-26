use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;
use twologit_core::query::Settings;
use twologit_core::{
    AppPaths, Config, EndReason, ProviderContext, ProviderRegistry, SharedSink, SubjectKind,
    TrackingConfig,
};
use twologit_ipc::{
    Command, DataQuery, EngineApi, EngineStatus, ErrorCode, IpcError, IpcListener, IpcServer,
    QueryFuture, Response, ServerTimeouts,
};
use twologit_storage::{
    Clock, Database, Error as StorageError, WriterClient, WriterConfig, WriterHandle, WriterStats,
    edits, queries,
};

use crate::apps::{AppsControl, AppsInit, AppsProvider, SessionChange};
use crate::clock::SystemClock;
use crate::error::{EngineError, Result};
use crate::reader::Reader;
use crate::session_end::{SystemEvent, SystemEventHandler};

/// How long a suspend notification waits for the writer to close spans.
/// With the tracker's 800 ms ack this stays inside the ~2 s Windows allows
/// for `PBT_APMSUSPEND`.
const SUSPEND_CLOSE_TIMEOUT: Duration = Duration::from_millis(800);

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
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            app_tracking: true,
            tracking: TrackingConfig::default(),
        }
    }
}

impl EngineSettings {
    /// No providers (for tests); default tracking settings.
    pub fn without_tracking() -> Self {
        Self {
            app_tracking: false,
            tracking: TrackingConfig::default(),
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
}

impl EngineApi for EngineService {
    fn status(&self) -> EngineStatus {
        EngineStatus {
            engine_version: self.version(),
            uptime_secs: self.started.elapsed().as_secs(),
            pid: std::process::id(),
            db_schema_version: self.db_schema_version,
            provider_count: self.provider_count,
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
            Command::GetSettings => {
                let settings = self.settings();
                Box::pin(async move { Response::Settings(settings) })
            }
            Command::SetSettings {
                idle_threshold_secs,
            } => self.set_settings(idle_threshold_secs),
        }
    }
}

impl EngineService {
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
        let queued = self.writer.exec(move |conn| {
            let result = edits::set_subject_excluded(conn, subject_id, excluded, now)
                .and_then(|()| queries::get_subject(conn, subject_id));
            if let (Ok(Some(subject)), Some(apps)) = (&result, &apps) {
                if subject.kind == SubjectKind::Application {
                    apps.set_excluded(subject.canonical_key.clone(), subject.excluded);
                }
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

    /// Validate, then hand the change to the settings writer (persist to
    /// config.toml atomically, then apply live).
    fn set_settings(&self, idle_threshold_secs: u32) -> QueryFuture {
        if let Err(e) = twologit_core::config::check_idle_threshold(idle_threshold_secs) {
            let message = e.to_string();
            return Box::pin(async move { Response::error(ErrorCode::BadRequest, message) });
        }
        let (tx, rx) = oneshot::channel();
        let queued = self.settings_writer.submit(idle_threshold_secs, tx);
        Box::pin(async move {
            if !queued {
                return unavailable();
            }
            rx.await.unwrap_or_else(|_| unavailable())
        })
    }
}

type SettingsJob = (u32, oneshot::Sender<Response>);

/// One thread, started on the first settings change, that writes
/// config.toml for every change in turn (so writes are serialised and never
/// run on the IPC thread). The in-memory settings are updated under a short
/// lock after the file was written; readers never wait for file I/O. The
/// thread blocks in `recv()` between changes and ends with the engine.
struct SettingsWriter {
    tx: Mutex<Option<mpsc::Sender<SettingsJob>>>,
    paths: AppPaths,
    tracking: Arc<Mutex<TrackingConfig>>,
    apps: Option<AppsControl>,
}

impl SettingsWriter {
    fn submit(&self, idle_threshold_secs: u32, reply: oneshot::Sender<Response>) -> bool {
        let mut tx = self.tx.lock().unwrap_or_else(PoisonError::into_inner);
        if tx.is_none() {
            let (job_tx, job_rx) = mpsc::channel::<SettingsJob>();
            let (paths, tracking, apps) =
                (self.paths.clone(), self.tracking.clone(), self.apps.clone());
            let spawned = std::thread::Builder::new()
                .name("2logit-settings".into())
                .spawn(move || {
                    for (secs, reply) in job_rx {
                        let _ = reply.send(apply_settings(&paths, &tracking, apps.as_ref(), secs));
                    }
                });
            if spawned.is_err() {
                return false;
            }
            *tx = Some(job_tx);
        }
        match tx.as_ref() {
            Some(sender) if sender.send((idle_threshold_secs, reply)).is_ok() => true,
            _ => {
                *tx = None;
                false
            }
        }
    }
}

fn apply_settings(
    paths: &AppPaths,
    tracking: &Mutex<TrackingConfig>,
    apps: Option<&AppsControl>,
    idle_threshold_secs: u32,
) -> Response {
    let result = Config::update_file(paths, |c| {
        c.tracking.idle_threshold_secs = idle_threshold_secs;
    });
    match result {
        Ok(config) => {
            *tracking.lock().unwrap_or_else(PoisonError::into_inner) = config.tracking.clone();
            if let Some(apps) = apps {
                apps.set_idle_threshold(config.tracking.idle_threshold_secs);
            }
            tracing::info!(idle_threshold_secs, "settings changed");
            Response::Settings(Settings::from_config(&config))
        }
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
    writer: WriterClient,
    clock: Arc<dyn Clock>,
    /// Suspend and resume each run once per sleep, although Windows may
    /// report them twice (WM_POWERBROADCAST plus the suspend/resume
    /// registration, RESUMEAUTOMATIC plus RESUMESUSPEND).
    suspended: AtomicBool,
}

impl SystemEventHandler for SystemEvents {
    fn on_system_event(&self, event: SystemEvent) {
        let now = self.clock.now_ms();
        match event {
            SystemEvent::Suspend => {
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
                if !self.suspended.swap(false, Ordering::SeqCst) {
                    tracing::debug!("resume notification without a suspend ignored");
                    return;
                }
                tracing::info!("system resumed");
                if let Some(apps) = &self.apps {
                    apps.resume(now);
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
        let reader = Reader::start(db_path, clock.clone()).map_err(EngineError::Thread)?;

        let mut providers = ProviderRegistry::new();
        let mut apps = None;
        if settings.app_tracking {
            let init = load_apps_init(&writer, &settings.tracking)?;
            tracing::info!(
                known = init.known.len(),
                excluded = init.excluded.len(),
                "application tracking enabled"
            );
            let provider = AppsProvider::new(init);
            apps = Some(provider.control());
            providers.register(Box::new(provider))?;
        }

        let tracking = Arc::new(Mutex::new(settings.tracking.clone()));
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
                paths: paths.clone(),
                tracking,
                apps: apps.clone(),
            },
        });
        let server = IpcServer::serve(listener, api, ServerTimeouts::default());

        let ctx = ProviderContext {
            sink: writer.sink(),
            paths,
        };
        let running = providers.start_all(&ctx);
        tracing::info!(registered = providers.len(), running, "providers started");

        let system_events = Arc::new(SystemEvents {
            apps,
            writer: writer.client(),
            clock,
            suspended: AtomicBool::new(false),
        });
        Ok(Self {
            server,
            providers,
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
            writer,
            reader,
            system_events,
        } = self;
        drop(system_events);
        providers.stop_all();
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

/// Known and excluded applications, read on the writer connection (crash
/// recovery has already run, so every span is closed).
fn load_apps_init(writer: &WriterHandle, tracking: &TrackingConfig) -> Result<AppsInit> {
    let subjects = writer.exec_blocking(|conn| queries::application_subjects(conn))?;
    let mut init = AppsInit {
        idle_threshold_secs: tracking.idle_threshold_secs,
        last_running_end: HashMap::new(),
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

/// Claim the engine pipe, logging clearly if another process owns it.
fn bind_pipe(pipe_name: &str) -> Result<IpcListener> {
    IpcListener::bind(pipe_name).map_err(|e| {
        if matches!(e, IpcError::PipeInUse) {
            tracing::error!("another process already owns the engine pipe; not starting");
        }
        e.into()
    })
}
