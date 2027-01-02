use std::os::windows::io::AsRawHandle;
use std::time::Duration;

use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient};
use tokio::time::{sleep, timeout};
use twologit_core::GameSource;
use twologit_core::query::{ActivityDailyQuery, ReportTotals};
use twologit_core::query::{Book, BookInput, BookQuery, Mark, MarkStatus};
use twologit_core::query::{
    CandidateAnswer, CategoryRecord, DbInfo, DeviceRecord, GameCandidateRecord, GameLobbyStatus,
    GameQuery, GameSummary, GamesDaily, GamesDailyQuery, GamesSettings, MediaDaily,
    MediaDailyQuery, MediaSessionRecord, MediaSessionsQuery, MediaSettings, MediaStatus, Page,
    Settings, SourceRecord, SpanDetail, SpanQuery, SpanRecord, SubjectQuery, SubjectRecord, Totals,
    TotalsQuery,
};
use twologit_core::query::{CleanupPreview, CleanupResult};
use twologit_core::query::{HistoryEdit, HistoryResult, SongCovers, SongCoversQuery};
use twologit_core::query::{ImportHint, ImportRecord, MediaViewsDaily, MediaViewsDailyQuery};
use twologit_core::query::{
    ImportedTitle, LetterboxdFileMovie, LetterboxdImported, LetterboxdMovie, LetterboxdQuery,
    ListFile, ListSource,
};
use twologit_core::query::{MediaLibraryQuery, MediaLibraryRow};
use twologit_core::query::{
    MediaServerKind, MediaServerRecord, MediaServerTest, PlexPin, PlexPinStatus, StremioSettings,
    StremioStatus,
};
use twologit_core::query::{
    MusicServiceKind, MusicServiceRecord, MusicServiceTest, SpotifySignIn, SpotifySignInStatus,
};
use twologit_core::query::{NextEpisodes, NextEpisodesQuery};
use twologit_core::query::{TraktSignIn, TraktSignInStatus, TraktStatus};
use twologit_core::secret::SecretString;
use windows::Win32::Foundation::HANDLE;

use crate::error::{IpcError, Result};
use crate::frame::{read_message, write_message};
use crate::protocol::{EngineStatus, ErrorCode, PROTOCOL_VERSION, Request, Response};
use crate::security::{pipe_name_for_current_user, verify_pipe_server};
use twologit_core::query::{WebSettings, WebStatus};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const BUSY_RETRIES: u32 = 20;
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(50);
// Win32 error codes surfaced by opening a named pipe.
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;

/// Client connection to the engine (one request in flight at a time).
pub struct Client {
    pipe: NamedPipeClient,
    engine_version: String,
}

impl Client {
    /// Connect to the current user's engine pipe and perform the handshake.
    pub async fn connect_current_user() -> Result<Self> {
        Self::connect(&pipe_name_for_current_user()?).await
    }

    /// Connect to `pipe_name`, verify that the pipe belongs to the current
    /// user at Medium integrity or above (otherwise
    /// [`IpcError::UntrustedServer`], before anything is sent), then perform
    /// the handshake.
    pub async fn connect(pipe_name: &str) -> Result<Self> {
        let mut pipe = open_pipe(pipe_name).await?;
        verify_pipe_server(HANDLE(pipe.as_raw_handle()))?;

        let hello = Request::Hello {
            protocol_version: PROTOCOL_VERSION,
            client: format!("2logit-client/{}", env!("CARGO_PKG_VERSION")),
        };
        match roundtrip(&mut pipe, &hello).await? {
            Response::Hello {
                protocol_version,
                engine_version,
            } if protocol_version == PROTOCOL_VERSION => Ok(Self {
                pipe,
                engine_version,
            }),
            Response::Hello {
                protocol_version, ..
            } => Err(IpcError::ProtocolMismatch {
                ours: PROTOCOL_VERSION,
                engine: Some(protocol_version),
            }),
            other => Err(unexpected(other)),
        }
    }

    pub fn engine_version(&self) -> &str {
        &self.engine_version
    }

    pub async fn ping(&mut self) -> Result<()> {
        match roundtrip(&mut self.pipe, &Request::Ping).await? {
            Response::Pong => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    pub async fn status(&mut self) -> Result<EngineStatus> {
        match roundtrip(&mut self.pipe, &Request::GetStatus).await? {
            Response::Status(status) => Ok(status),
            other => Err(unexpected(other)),
        }
    }

    /// Pause tracking for `minutes` from now; `None` ends the pause.
    pub async fn set_pause(&mut self, minutes: Option<u32>) -> Result<EngineStatus> {
        match roundtrip(&mut self.pipe, &Request::SetPause { minutes }).await? {
            Response::Status(status) => Ok(status),
            other => Err(unexpected(other)),
        }
    }

    /// What "Clean up old entries" would delete now (protocol 15).
    pub async fn cleanup_preview(&mut self) -> Result<CleanupPreview> {
        match roundtrip(&mut self.pipe, &Request::CleanupPreview).await? {
            Response::CleanupPreview(preview) => Ok(preview),
            other => Err(unexpected(other)),
        }
    }

    /// Copy the database, then delete what [`Client::cleanup_preview`]
    /// counts (protocol 15).
    pub async fn cleanup_run(&mut self) -> Result<CleanupResult> {
        match roundtrip(&mut self.pipe, &Request::CleanupRun).await? {
            Response::CleanupDone(result) => Ok(result),
            other => Err(unexpected(other)),
        }
    }

    /// Ask the engine to shut down. Returns once it has acknowledged.
    pub async fn shutdown(&mut self) -> Result<()> {
        match roundtrip(&mut self.pipe, &Request::Shutdown).await? {
            Response::ShuttingDown => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    // ---- read-only data inspection (protocol 2) ----
    // Engine-side failures arrive as `IpcError::Remote { code, .. }` with
    // `bad_request`, `not_found`, `unavailable`, `response_too_large` or
    // `internal`.

    /// Schema version, file sizes, row counts and device id.
    pub async fn db_info(&mut self) -> Result<DbInfo> {
        match roundtrip(&mut self.pipe, &Request::GetDbInfo).await? {
            Response::DbInfo(info) => Ok(info),
            other => Err(unexpected(other)),
        }
    }

    pub async fn devices(&mut self) -> Result<Vec<DeviceRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListDevices).await? {
            Response::Devices { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    pub async fn sources(&mut self) -> Result<Vec<SourceRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListSources).await? {
            Response::Sources { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    pub async fn categories(&mut self) -> Result<Vec<CategoryRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListCategories).await? {
            Response::Categories { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    pub async fn subjects(&mut self, query: &SubjectQuery) -> Result<Page<SubjectRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListSubjects(query.clone())).await? {
            Response::Subjects(page) => Ok(page),
            other => Err(unexpected(other)),
        }
    }

    pub async fn spans(&mut self, query: &SpanQuery) -> Result<Page<SpanRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListSpans(query.clone())).await? {
            Response::Spans(page) => Ok(page),
            other => Err(unexpected(other)),
        }
    }

    /// One span with corrections, history and tags.
    pub async fn span(&mut self, id: i64) -> Result<SpanDetail> {
        match roundtrip(&mut self.pipe, &Request::GetSpan { id }).await? {
            Response::Span(detail) => Ok(*detail),
            other => Err(unexpected(other)),
        }
    }

    pub async fn totals(&mut self, query: &TotalsQuery) -> Result<Totals> {
        match roundtrip(&mut self.pipe, &Request::GetTotals(query.clone())).await? {
            Response::Totals(totals) => Ok(totals),
            other => Err(unexpected(other)),
        }
    }

    pub async fn report_totals(&mut self, query: TotalsQuery) -> Result<ReportTotals> {
        match roundtrip(&mut self.pipe, &Request::ReportTotals(query)).await? {
            Response::ReportTotals(totals) => Ok(totals),
            other => Err(unexpected(other)),
        }
    }

    pub async fn activity_daily(&mut self, query: ActivityDailyQuery) -> Result<Vec<i64>> {
        match roundtrip(&mut self.pipe, &Request::ActivityDaily(query)).await? {
            Response::ActivityDaily { durations_ms } => Ok(durations_ms),
            other => Err(unexpected(other)),
        }
    }

    // ---- writes and settings (protocol 3) ----

    /// Exclude a subject from tracking and totals (or include it again).
    /// Returns the updated subject; `not_found` if it does not exist.
    pub async fn set_subject_excluded(
        &mut self,
        subject_id: i64,
        excluded: bool,
    ) -> Result<SubjectRecord> {
        let request = Request::SetSubjectExcluded {
            subject_id,
            excluded,
        };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::Subject(subject) => Ok(subject),
            other => Err(unexpected(other)),
        }
    }

    /// Apply one of the user's changes to the history (protocol 11).
    pub async fn edit_history(&mut self, edit: HistoryEdit) -> Result<HistoryResult> {
        match roundtrip(&mut self.pipe, &Request::EditHistory(edit)).await? {
            Response::Span(detail) => Ok(HistoryResult::Span(detail)),
            Response::Subject(subject) => Ok(HistoryResult::Subject(Box::new(subject))),
            Response::Categories { items } => Ok(HistoryResult::Categories(items)),
            other => Err(unexpected(other)),
        }
    }

    pub async fn settings(&mut self) -> Result<Settings> {
        match roundtrip(&mut self.pipe, &Request::GetSettings).await? {
            Response::Settings(settings) => Ok(settings),
            other => Err(unexpected(other)),
        }
    }

    /// Change the idle threshold; `bad_request` if out of range.
    pub async fn set_settings(&mut self, idle_threshold_secs: u32) -> Result<Settings> {
        let request = Request::SetSettings {
            idle_threshold_secs,
        };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::Settings(settings) => Ok(settings),
            other => Err(unexpected(other)),
        }
    }

    // ---- games (protocol 4) ----

    pub async fn game_candidates(&mut self) -> Result<Vec<GameCandidateRecord>> {
        match roundtrip(&mut self.pipe, &Request::ListGameCandidates).await? {
            Response::GameCandidates { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    pub async fn answer_game_candidate(
        &mut self,
        candidate_id: i64,
        answer: CandidateAnswer,
    ) -> Result<GameCandidateRecord> {
        let request = Request::AnswerGameCandidate {
            candidate_id,
            answer,
        };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::GameCandidate(c) => Ok(c),
            other => Err(unexpected(other)),
        }
    }

    pub async fn mark_as_game(
        &mut self,
        subject_id: i64,
        name: Option<String>,
    ) -> Result<SubjectRecord> {
        match roundtrip(&mut self.pipe, &Request::MarkAsGame { subject_id, name }).await? {
            Response::Subject(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn unmark_game(&mut self, subject_id: i64) -> Result<SubjectRecord> {
        match roundtrip(&mut self.pipe, &Request::UnmarkGame { subject_id }).await? {
            Response::Subject(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn games(&mut self, query: &GameQuery) -> Result<Page<GameSummary>> {
        match roundtrip(&mut self.pipe, &Request::ListGames(query.clone())).await? {
            Response::Games(page) => Ok(page),
            other => Err(unexpected(other)),
        }
    }

    pub async fn games_daily(&mut self, query: &GamesDailyQuery) -> Result<GamesDaily> {
        match roundtrip(&mut self.pipe, &Request::GamesDaily(query.clone())).await? {
            Response::GamesDaily(d) => Ok(d),
            other => Err(unexpected(other)),
        }
    }

    pub async fn games_settings(&mut self) -> Result<GamesSettings> {
        match roundtrip(&mut self.pipe, &Request::GetGamesSettings).await? {
            Response::GamesSettings(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn set_games_settings(&mut self, source: GameSource) -> Result<GamesSettings> {
        match roundtrip(&mut self.pipe, &Request::SetGamesSettings { source }).await? {
            Response::GamesSettings(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    async fn gamelobby(&mut self, request: Request) -> Result<GameLobbyStatus> {
        match roundtrip(&mut self.pipe, &request).await? {
            Response::GameLobbyStatus(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn gamelobby_status(&mut self) -> Result<GameLobbyStatus> {
        self.gamelobby(Request::GamelobbyStatus).await
    }

    pub async fn gamelobby_sync_now(&mut self) -> Result<GameLobbyStatus> {
        self.gamelobby(Request::GamelobbySyncNow).await
    }

    pub async fn gamelobby_accept_changes(&mut self) -> Result<GameLobbyStatus> {
        self.gamelobby(Request::GamelobbyAcceptChanges).await
    }

    pub async fn gamelobby_cover_files(&mut self, key: String) -> Result<Vec<String>> {
        match roundtrip(&mut self.pipe, &Request::GamelobbyCoverFiles { key }).await? {
            Response::GameLobbyCoverFiles { files } => Ok(files),
            other => Err(unexpected(other)),
        }
    }

    // ---- song covers (protocol 10) ----

    /// Covers of up to 8 `music_track` subjects (see `get_song_covers`).
    pub async fn song_covers(&mut self, subject_ids: Vec<i64>) -> Result<SongCovers> {
        let request = Request::GetSongCovers(SongCoversQuery { subject_ids });
        match roundtrip(&mut self.pipe, &request).await? {
            Response::SongCovers(c) => Ok(c),
            other => Err(unexpected(other)),
        }
    }

    // ---- media (protocol 5) ----

    pub async fn media_daily(&mut self, query: &MediaDailyQuery) -> Result<MediaDaily> {
        match roundtrip(&mut self.pipe, &Request::MediaDaily(query.clone())).await? {
            Response::MediaDaily(d) => Ok(d),
            other => Err(unexpected(other)),
        }
    }

    pub async fn media_sessions(
        &mut self,
        query: &MediaSessionsQuery,
    ) -> Result<Page<MediaSessionRecord>> {
        match roundtrip(&mut self.pipe, &Request::MediaSessions(query.clone())).await? {
            Response::MediaSessions(p) => Ok(p),
            other => Err(unexpected(other)),
        }
    }

    pub async fn media_settings(&mut self) -> Result<MediaSettings> {
        match roundtrip(&mut self.pipe, &Request::GetMediaSettings).await? {
            Response::MediaSettings(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    /// Change the media settings; `bad_request` for a port out of range.
    pub async fn set_media_settings(&mut self, settings: MediaSettings) -> Result<MediaSettings> {
        match roundtrip(&mut self.pipe, &Request::SetMediaSettings(settings)).await? {
            Response::MediaSettings(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn media_status(&mut self) -> Result<MediaStatus> {
        match roundtrip(&mut self.pipe, &Request::MediaStatus).await? {
            Response::MediaStatus(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    // ---- media servers (protocol 6) ----

    async fn server_record(&mut self, request: Request) -> Result<MediaServerRecord> {
        match roundtrip(&mut self.pipe, &request).await? {
            Response::MediaServer(r) => Ok(*r),
            other => Err(unexpected(other)),
        }
    }

    async fn server_list(&mut self, request: Request) -> Result<Vec<MediaServerRecord>> {
        match roundtrip(&mut self.pipe, &request).await? {
            Response::MediaServers { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    pub async fn media_servers(&mut self) -> Result<Vec<MediaServerRecord>> {
        self.server_list(Request::ListMediaServers).await
    }

    pub async fn add_media_server(
        &mut self,
        kind: MediaServerKind,
        base_url: String,
        display_name: Option<String>,
    ) -> Result<MediaServerRecord> {
        self.server_record(Request::AddMediaServer {
            kind,
            base_url,
            display_name,
        })
        .await
    }

    pub async fn remove_media_server(&mut self, server_id: i64) -> Result<Vec<MediaServerRecord>> {
        self.server_list(Request::RemoveMediaServer { server_id })
            .await
    }

    pub async fn set_media_server_enabled(
        &mut self,
        server_id: i64,
        enabled: bool,
    ) -> Result<MediaServerRecord> {
        self.server_record(Request::SetMediaServerEnabled { server_id, enabled })
            .await
    }

    pub async fn test_media_server(&mut self, server_id: i64) -> Result<MediaServerTest> {
        match roundtrip(&mut self.pipe, &Request::TestMediaServer { server_id }).await? {
            Response::MediaServerTest(t) => Ok(t),
            other => Err(unexpected(other)),
        }
    }

    /// The password is sent once; the engine never stores it.
    pub async fn jellyfin_sign_in(
        &mut self,
        server_id: i64,
        username: String,
        password: SecretString,
    ) -> Result<MediaServerRecord> {
        self.server_record(Request::JellyfinSignIn {
            server_id,
            username,
            password,
        })
        .await
    }

    pub async fn plex_pin_start(&mut self, server_id: i64) -> Result<PlexPin> {
        match roundtrip(&mut self.pipe, &Request::PlexPinStart { server_id }).await? {
            Response::PlexPin(p) => Ok(p),
            other => Err(unexpected(other)),
        }
    }

    pub async fn plex_pin_poll(&mut self, server_id: i64, pin_id: i64) -> Result<PlexPinStatus> {
        match roundtrip(&mut self.pipe, &Request::PlexPinPoll { server_id, pin_id }).await? {
            Response::PlexPinStatus(s) => Ok(*s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn plex_set_token(
        &mut self,
        server_id: i64,
        token: SecretString,
    ) -> Result<MediaServerRecord> {
        self.server_record(Request::PlexSetToken { server_id, token })
            .await
    }

    pub async fn media_server_sync_now(&mut self, server_id: i64) -> Result<MediaServerRecord> {
        self.server_record(Request::MediaServerSyncNow { server_id })
            .await
    }

    pub async fn media_server_accept_changes(
        &mut self,
        server_id: i64,
    ) -> Result<MediaServerRecord> {
        self.server_record(Request::MediaServerAcceptChanges { server_id })
            .await
    }

    pub async fn media_server_status(&mut self, server_id: i64) -> Result<MediaServerRecord> {
        self.server_record(Request::MediaServerStatus { server_id })
            .await
    }

    pub async fn stremio_settings(&mut self) -> Result<StremioSettings> {
        match roundtrip(&mut self.pipe, &Request::GetStremioSettings).await? {
            Response::StremioSettings(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    async fn trakt_record(&mut self, request: Request) -> Result<TraktStatus> {
        match roundtrip(&mut self.pipe, &request).await? {
            Response::TraktStatus(status) => Ok(status),
            other => Err(unexpected(other)),
        }
    }

    pub async fn trakt_status(&mut self) -> Result<TraktStatus> {
        self.trakt_record(Request::TraktStatus).await
    }

    pub async fn trakt_sync_now(&mut self) -> Result<TraktStatus> {
        self.trakt_record(Request::TraktSyncNow).await
    }

    pub async fn trakt_disconnect(&mut self) -> Result<TraktStatus> {
        self.trakt_record(Request::TraktDisconnect).await
    }

    pub async fn trakt_sign_in_start(&mut self, client_id: String) -> Result<TraktSignIn> {
        match roundtrip(&mut self.pipe, &Request::TraktSignInStart { client_id }).await? {
            Response::TraktSignIn(sign_in) => Ok(sign_in),
            other => Err(unexpected(other)),
        }
    }

    pub async fn trakt_sign_in_poll(&mut self, sign_in_id: i64) -> Result<TraktSignInStatus> {
        match roundtrip(&mut self.pipe, &Request::TraktSignInPoll { sign_in_id }).await? {
            Response::TraktSignInStatus(status) => Ok(status),
            other => Err(unexpected(other)),
        }
    }

    pub async fn set_stremio_settings(
        &mut self,
        settings: StremioSettings,
    ) -> Result<StremioSettings> {
        match roundtrip(&mut self.pipe, &Request::SetStremioSettings(settings)).await? {
            Response::StremioSettings(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn stremio_status(&mut self) -> Result<StremioStatus> {
        match roundtrip(&mut self.pipe, &Request::StremioStatus).await? {
            Response::StremioStatus(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    // ---- website tracking (protocol 12) ----

    pub async fn web_settings(&mut self) -> Result<WebSettings> {
        match roundtrip(&mut self.pipe, &Request::GetWebSettings).await? {
            Response::WebSettings(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn set_web_settings(&mut self, settings: WebSettings) -> Result<WebSettings> {
        match roundtrip(&mut self.pipe, &Request::SetWebSettings(settings)).await? {
            Response::WebSettings(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn web_status(&mut self) -> Result<WebStatus> {
        match roundtrip(&mut self.pipe, &Request::WebStatus).await? {
            Response::WebStatus(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    /// The browser helper's report. Returns whether websites are recorded.
    pub async fn report_site(
        &mut self,
        browser: String,
        helper: u32,
        host: Option<String>,
    ) -> Result<bool> {
        let request = Request::ReportSite {
            browser,
            helper,
            host,
        };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::SiteReported { recording } => Ok(recording),
            other => Err(unexpected(other)),
        }
    }

    // ---- file imports (protocol 7) ----

    async fn import_record(&mut self, request: Request) -> Result<ImportRecord> {
        match roundtrip(&mut self.pipe, &request).await? {
            Response::Import(r) => Ok(*r),
            other => Err(unexpected(other)),
        }
    }

    async fn import_list(&mut self, request: Request) -> Result<Vec<ImportRecord>> {
        match roundtrip(&mut self.pipe, &request).await? {
            Response::Imports { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    /// Start importing the file at `path` (read by the engine; never stored).
    pub async fn import_file(
        &mut self,
        path: SecretString,
        kind: ImportHint,
    ) -> Result<ImportRecord> {
        self.import_record(Request::ImportFile { path, kind }).await
    }

    pub async fn import_status(&mut self, id: i64) -> Result<ImportRecord> {
        self.import_record(Request::ImportStatus { id }).await
    }

    pub async fn list_imports(&mut self) -> Result<Vec<ImportRecord>> {
        self.import_list(Request::ListImports).await
    }

    pub async fn cancel_import(&mut self, id: i64) -> Result<ImportRecord> {
        self.import_record(Request::CancelImport { id }).await
    }

    /// Delete the import's plays (those no other import contains).
    pub async fn remove_import(&mut self, id: i64) -> Result<Vec<ImportRecord>> {
        self.import_list(Request::RemoveImport { id }).await
    }

    pub async fn import_accept_changes(&mut self, id: i64) -> Result<ImportRecord> {
        self.import_record(Request::ImportAcceptChanges { id })
            .await
    }

    // ---- music services (protocol 8) ----

    async fn music_record(&mut self, request: Request) -> Result<MusicServiceRecord> {
        match roundtrip(&mut self.pipe, &request).await? {
            Response::MusicService(r) => Ok(*r),
            other => Err(unexpected(other)),
        }
    }

    async fn music_list(&mut self, request: Request) -> Result<Vec<MusicServiceRecord>> {
        match roundtrip(&mut self.pipe, &request).await? {
            Response::MusicServices { items } => Ok(items),
            other => Err(unexpected(other)),
        }
    }

    pub async fn music_services(&mut self) -> Result<Vec<MusicServiceRecord>> {
        self.music_list(Request::ListMusicServices).await
    }

    /// Spotify: `client_id`; Last.fm: `username` and `api_key`.
    pub async fn add_music_service(
        &mut self,
        kind: MusicServiceKind,
        display_name: Option<String>,
        client_id: Option<String>,
        username: Option<String>,
        api_key: Option<SecretString>,
    ) -> Result<MusicServiceRecord> {
        self.music_record(Request::AddMusicService {
            kind,
            display_name,
            client_id,
            username,
            api_key,
        })
        .await
    }

    pub async fn remove_music_service(
        &mut self,
        service_id: i64,
    ) -> Result<Vec<MusicServiceRecord>> {
        self.music_list(Request::RemoveMusicService { service_id })
            .await
    }

    pub async fn set_music_service_enabled(
        &mut self,
        service_id: i64,
        enabled: bool,
    ) -> Result<MusicServiceRecord> {
        self.music_record(Request::SetMusicServiceEnabled {
            service_id,
            enabled,
        })
        .await
    }

    pub async fn configure_music_service(
        &mut self,
        service_id: i64,
        display_name: Option<String>,
        client_id: Option<String>,
        api_key: Option<SecretString>,
    ) -> Result<MusicServiceRecord> {
        self.music_record(Request::ConfigureMusicService {
            service_id,
            display_name,
            client_id,
            api_key,
        })
        .await
    }

    pub async fn spotify_sign_in_start(&mut self, service_id: i64) -> Result<SpotifySignIn> {
        match roundtrip(&mut self.pipe, &Request::SpotifySignInStart { service_id }).await? {
            Response::SpotifySignIn(s) => Ok(s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn spotify_sign_in_poll(
        &mut self,
        service_id: i64,
        sign_in_id: i64,
    ) -> Result<SpotifySignInStatus> {
        match roundtrip(
            &mut self.pipe,
            &Request::SpotifySignInPoll {
                service_id,
                sign_in_id,
            },
        )
        .await?
        {
            Response::SpotifySignInStatus(s) => Ok(*s),
            other => Err(unexpected(other)),
        }
    }

    pub async fn test_music_service(&mut self, service_id: i64) -> Result<MusicServiceTest> {
        match roundtrip(&mut self.pipe, &Request::TestMusicService { service_id }).await? {
            Response::MusicServiceTest(t) => Ok(t),
            other => Err(unexpected(other)),
        }
    }

    pub async fn music_service_sync_now(&mut self, service_id: i64) -> Result<MusicServiceRecord> {
        self.music_record(Request::MusicServiceSyncNow { service_id })
            .await
    }

    pub async fn music_service_status(&mut self, service_id: i64) -> Result<MusicServiceRecord> {
        self.music_record(Request::MusicServiceStatus { service_id })
            .await
    }

    pub async fn media_views_daily(
        &mut self,
        query: &MediaViewsDailyQuery,
    ) -> Result<MediaViewsDaily> {
        match roundtrip(&mut self.pipe, &Request::MediaViewsDaily(query.clone())).await? {
            Response::MediaViewsDaily(d) => Ok(d),
            other => Err(unexpected(other)),
        }
    }

    /// Lifetime figures per show / movie / artist / ... (protocol 13).
    pub async fn list_media(&mut self, query: &MediaLibraryQuery) -> Result<Page<MediaLibraryRow>> {
        match roundtrip(&mut self.pipe, &Request::ListMedia(query.clone())).await? {
            Response::MediaLibrary(p) => Ok(p),
            other => Err(unexpected(other)),
        }
    }

    // ---- statuses, books, next episodes (protocol 16) ----

    /// Replace the status and rating of a movie, show or game. The answer
    /// names the subject the mark was written to (the entry a merged entry
    /// counts under).
    pub async fn set_mark(
        &mut self,
        subject_id: i64,
        status: Option<MarkStatus>,
        rating: Option<u8>,
    ) -> Result<Mark> {
        let request = Request::SetMark {
            subject_id,
            status,
            rating,
        };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::Mark(m) => Ok(m),
            other => Err(unexpected(other)),
        }
    }

    pub async fn list_books(&mut self, query: BookQuery) -> Result<Page<Book>> {
        match roundtrip(&mut self.pipe, &Request::ListBooks(query)).await? {
            Response::Books(p) => Ok(p),
            other => Err(unexpected(other)),
        }
    }

    pub async fn get_book(&mut self, id: i64) -> Result<Book> {
        match roundtrip(&mut self.pipe, &Request::GetBook { id }).await? {
            Response::Book(b) => Ok(b),
            other => Err(unexpected(other)),
        }
    }

    /// Add (`id: None`) or replace a book.
    pub async fn save_book(&mut self, id: Option<i64>, book: BookInput) -> Result<Book> {
        match roundtrip(&mut self.pipe, &Request::SaveBook { id, book }).await? {
            Response::Book(b) => Ok(b),
            other => Err(unexpected(other)),
        }
    }

    pub async fn delete_book(&mut self, id: i64) -> Result<i64> {
        match roundtrip(&mut self.pipe, &Request::DeleteBook { id }).await? {
            Response::BookDeleted { id } => Ok(id),
            other => Err(unexpected(other)),
        }
    }

    /// Episodes of the shows of the user's Stremio calendar.
    pub async fn list_next_episodes(&mut self, query: NextEpisodesQuery) -> Result<NextEpisodes> {
        match roundtrip(&mut self.pipe, &Request::ListNextEpisodes(query)).await? {
            Response::NextEpisodes(n) => Ok(n),
            other => Err(unexpected(other)),
        }
    }

    // ---- Letterboxd file (protocol 17) ----

    /// Finished movies that are, or are not, on Letterboxd already.
    pub async fn list_letterboxd(
        &mut self,
        query: LetterboxdQuery,
    ) -> Result<Page<LetterboxdMovie>> {
        match roundtrip(&mut self.pipe, &Request::ListLetterboxd(query)).await? {
            Response::Letterboxd(p) => Ok(p),
            other => Err(unexpected(other)),
        }
    }

    /// Say that 1 to 500 movies are on Letterboxd, or are to be offered again.
    pub async fn set_letterboxd_sent(&mut self, subject_ids: Vec<i64>, sent: bool) -> Result<u64> {
        let request = Request::SetLetterboxdSent { subject_ids, sent };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::LetterboxdSent { count } => Ok(count),
            other => Err(unexpected(other)),
        }
    }

    /// One page of the movies in a Letterboxd export file.
    pub async fn read_letterboxd_file(
        &mut self,
        path: SecretString,
        offset: u64,
    ) -> Result<Page<LetterboxdFileMovie>> {
        let request = Request::ReadLetterboxdFile { path, offset };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::LetterboxdFile(p) => Ok(p),
            other => Err(unexpected(other)),
        }
    }

    /// Add 1 to 200 movies of a Letterboxd export.
    pub async fn import_letterboxd(
        &mut self,
        movies: Vec<LetterboxdFileMovie>,
    ) -> Result<LetterboxdImported> {
        match roundtrip(&mut self.pipe, &Request::ImportLetterboxd { movies }).await? {
            Response::LetterboxdImported(r) => Ok(r),
            other => Err(unexpected(other)),
        }
    }

    // ---- Lists from other sites (protocol 18) ----

    /// One page of a list file.
    pub async fn read_list_file(
        &mut self,
        source: ListSource,
        path: SecretString,
        offset: u64,
    ) -> Result<ListFile> {
        let request = Request::ReadListFile {
            source,
            path,
            offset,
        };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::ListFile(p) => Ok(p),
            other => Err(unexpected(other)),
        }
    }

    /// Add 1 to 200 entries of a list file, by their keys.
    pub async fn import_list_file(
        &mut self,
        source: ListSource,
        path: SecretString,
        keys: Vec<String>,
    ) -> Result<LetterboxdImported> {
        let request = Request::ImportList { source, path, keys };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::ListImported(r) => Ok(r),
            other => Err(unexpected(other)),
        }
    }

    /// What imported lists say about a movie or show.
    pub async fn imported_title(&mut self, subject_id: i64) -> Result<ImportedTitle> {
        let request = Request::GetImportedTitle { subject_id };
        match roundtrip(&mut self.pipe, &request).await? {
            Response::ImportedTitle(t) => Ok(t),
            other => Err(unexpected(other)),
        }
    }
}

async fn open_pipe(name: &str) -> Result<NamedPipeClient> {
    let mut attempts = 0;
    loop {
        // Identification level only, set explicitly rather than relying on
        // tokio's default: a rogue server must never be able to impersonate us.
        // 0x0001_0000 == SECURITY_IDENTIFICATION (SecurityIdentification << 16).
        match ClientOptions::new()
            .security_qos_flags(0x0001_0000)
            .open(name)
        {
            Ok(pipe) => return Ok(pipe),
            Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                return Err(IpcError::EngineNotRunning);
            }
            // All instances busy: the server is between accepts. Retry briefly.
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) && attempts < BUSY_RETRIES => {
                attempts += 1;
                sleep(BUSY_RETRY_DELAY).await;
            }
            Err(e) => return Err(IpcError::Io(e)),
        }
    }
}

async fn roundtrip(pipe: &mut NamedPipeClient, request: &Request) -> Result<Response> {
    let exchange = async {
        write_message(pipe, request).await?;
        read_message::<_, Response>(pipe)
            .await?
            .ok_or_else(|| IpcError::Unexpected("engine closed the connection".into()))
    };
    let limit = if request.is_network() {
        // A little longer than the engine's own limit, so its answer wins.
        crate::protocol::NETWORK_REQUEST_TIMEOUT + Duration::from_secs(3)
    } else {
        REQUEST_TIMEOUT
    };
    match timeout(limit, exchange).await {
        Ok(Ok(Response::Error {
            code: ErrorCode::ProtocolMismatch,
            supported_version,
            ..
        })) => Err(IpcError::ProtocolMismatch {
            ours: PROTOCOL_VERSION,
            engine: supported_version,
        }),
        Ok(Ok(Response::Error { code, message, .. })) => Err(IpcError::Remote { code, message }),
        Ok(result) => result,
        Err(_) => Err(IpcError::Timeout),
    }
}

/// Ask the engine serving `pipe_name` to shut down, whatever protocol version
/// it speaks: an installer replaces engines older (or newer) than itself.
/// `Hello` and `Shutdown` have had the same form since protocol 1 and must
/// keep it. `accept` gets the verified server's process id before anything is
/// sent; if it refuses, the engine is left alone and the result is false.
pub async fn shut_down_any_version(
    pipe_name: &str,
    mut accept: impl FnMut(u32) -> bool,
) -> Result<bool> {
    let mut version = PROTOCOL_VERSION;
    loop {
        let mut pipe = open_pipe(pipe_name).await?;
        let pid = verify_pipe_server(HANDLE(pipe.as_raw_handle()))?;
        if !accept(pid) {
            return Ok(false);
        }
        let hello = Request::Hello {
            protocol_version: version,
            client: format!("2logit-setup/{}", env!("CARGO_PKG_VERSION")),
        };
        match roundtrip(&mut pipe, &hello).await {
            Ok(Response::Hello { .. }) => {}
            Ok(other) => return Err(unexpected(other)),
            // Once more, in the version it says it speaks.
            Err(IpcError::ProtocolMismatch {
                engine: Some(theirs),
                ..
            }) if version == PROTOCOL_VERSION && theirs != version => {
                version = theirs;
                continue;
            }
            Err(e) => return Err(e),
        }
        return match roundtrip(&mut pipe, &Request::Shutdown).await? {
            Response::ShuttingDown => Ok(true),
            other => Err(unexpected(other)),
        };
    }
}

fn unexpected(response: Response) -> IpcError {
    let mut text = format!("{response:?}");
    if text.len() > 200 {
        let mut cut = 200;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("...");
    }
    IpcError::Unexpected(text)
}
