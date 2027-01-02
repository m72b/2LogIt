// Thin wrappers over the Tauri commands. window.__TAURI__ is provided by
// Tauri (app.withGlobalTauri), so no bundler or npm package is needed.
const invoke = window.__TAURI__.core.invoke;

export const api = {
  // savedOnly: null unless the picture is already on this PC.
  artwork: (kind, name, artist = null, steamId = null, savedOnly = false) => invoke("find_artwork", { kind, name, artist, steamId, savedOnly }),
  forgetPictures: () => invoke("forget_pictures"),
  calendarAlbumCover: (album, artist, track = null, releaseId = null) => invoke("calendar_album_cover", { album, artist, track, releaseId }),
  calendarMusicBrainzReleases: (title, artist) => invoke("calendar_musicbrainz_releases", { title, artist }),
  // {photos: {name: data URI}, busy}: all artists of an export in one go.
  calendarArtistPhotos: (names) => invoke("calendar_artist_photos", { names }),
  // [{label, image}]: pictures the user can choose from for one artist.
  calendarArtistChoices: (name) => invoke("calendar_artist_choices", { name }),
  calendarHighlightArt: (kind, name) => invoke("calendar_highlight_art", { kind, name }),
  saveCalendarPng: (fileName, png) => invoke("save_calendar_png", { fileName, png }),
  gameLobbyCover: (key) => invoke("game_lobby_cover", { key }),
  runningAppIcon: (exe) => invoke("running_app_icon", { exe }),
  status: () => invoke("engine_status"),
  // Pause tracking for `minutes` from now, or end the pause (null).
  // Resolves to the engine status (paused_until_ms).
  setPause: (minutes) => invoke("set_pause", { minutes }),
  dbInfo: () => invoke("db_info"),
  // "Clean up old entries" (protocol 15). cleanupPreview resolves to
  // {entries: {app_foreground, web_active, app_running, total}, db_file_bytes};
  // cleanupRun copies the database, deletes those entries and resolves to
  // {deleted: {...same counts}, backup_path} (backup_path null: nothing found).
  cleanupPreview: () => invoke("cleanup_preview"),
  cleanupRun: () => invoke("cleanup_run"),
  devices: () => invoke("list_devices"),
  sources: () => invoke("list_sources"),
  categories: () => invoke("list_categories"),
  subjects: (query) => invoke("list_subjects", { query }),
  spans: (query) => invoke("list_spans", { query }),
  span: (id) => invoke("get_span", { id }),
  totals: (query) => invoke("get_totals", { query }),
  reportTotals: (query) => invoke("report_totals", { query }),
  activityDaily: (query) => invoke("activity_daily", { query }),
  setSubjectExcluded: (subjectId, excluded) => invoke("set_subject_excluded", { subjectId, excluded }),
  // The user's changes to the history (protocol 11), e.g. {action: "set_hidden",
  // span_id, hidden}. Resolves to the changed entry, item or category list.
  editHistory: (edit) => invoke("edit_history", { edit }),
  getSettings: () => invoke("get_settings"),
  setSettings: (idleThresholdSecs) => invoke("set_settings", { idleThresholdSecs }),
  initialView: () => invoke("initial_view"),
  autostartStatus: () => invoke("autostart_status"),
  setAutostart: (enabled) => invoke("set_autostart", { enabled }),
  fixAutostartPath: () => invoke("fix_autostart_path"),
  startEngine: () => invoke("start_engine"),
  // Updates of the app (updates.rs). updateStatus: {version, available,
  // daily: null (not asked) | bool, found: null | {version, notes}}.
  // updateCheck and updateCheckDaily resolve to found; the daily one only
  // goes online when the user agreed and a day has passed. updateInstall
  // ends the program when it succeeds; meanwhile poll updateProgress:
  // {phase: "idle" | "downloading" | "copying" | "installing", downloaded, total}.
  updateStatus: () => invoke("update_status"),
  setUpdateCheck: (daily) => invoke("set_update_check", { daily }),
  updateCheck: () => invoke("update_check"),
  updateCheckDaily: () => invoke("update_check_daily"),
  updateProgress: () => invoke("update_progress"),
  updateInstall: (version) => invoke("update_install", { version }),
  stopEngine: () => invoke("stop_engine"),
  gameCandidates: () => invoke("list_game_candidates"),
  answerGameCandidate: (candidateId, answer) => invoke("answer_game_candidate", { candidateId, answer }),
  markAsGame: (subjectId, name) => invoke("mark_as_game", { subjectId, name: name || null }),
  unmarkGame: (subjectId) => invoke("unmark_game", { subjectId }),
  games: (query) => invoke("list_games", { query }),
  gamesDaily: (query) => invoke("games_daily", { query }),
  gamesSettings: () => invoke("get_games_settings"),
  setGamesSource: (source) => invoke("set_games_settings", { settings: { source } }),
  gamelobbyStatus: () => invoke("gamelobby_status"),
  gamelobbySyncNow: () => invoke("gamelobby_sync_now"),
  gamelobbyAcceptChanges: () => invoke("gamelobby_accept_changes"),
  // media (protocol 5)
  mediaDaily: (query) => invoke("media_daily", { query }),
  mediaSessions: (query) => invoke("media_sessions", { query }),
  mediaSettings: () => invoke("get_media_settings"),
  setMediaSettings: (settings) => invoke("set_media_settings", { settings }),
  mediaStatus: () => invoke("media_status"),
  // Song cover of one music_track subject (protocol 10): null, or
  // {mime, data_uri, source: "windows" | "spotify", exportable}. Use
  // data_uri as an <img> src. exportable is false for Spotify covers:
  // show them, never put them in an export or a saved file.
  songCover: (subjectId) => invoke("song_cover", { subjectId }),
  // media servers (protocol 6). Records never contain tokens or passwords.
  mediaServers: () => invoke("list_media_servers"),
  addMediaServer: (kind, baseUrl, displayName) =>
    invoke("add_media_server", { kind, baseUrl, displayName: displayName || null }),
  removeMediaServer: (serverId) => invoke("remove_media_server", { serverId }),
  setMediaServerEnabled: (serverId, enabled) => invoke("set_media_server_enabled", { serverId, enabled }),
  testMediaServer: (serverId) => invoke("test_media_server", { serverId }),
  // Clear the password field right after calling this; it is sent once.
  jellyfinSignIn: (serverId, username, password) => invoke("jellyfin_sign_in", { serverId, username, password }),
  // Creates a PIN and opens plex.tv's confirmation page in the browser; then
  // poll plexPinPoll every 2 s until state is not "waiting".
  plexPinStart: (serverId) => invoke("plex_pin_start", { serverId }),
  plexPinPoll: (serverId, pinId) => invoke("plex_pin_poll", { serverId, pinId }),
  plexSetToken: (serverId, token) => invoke("plex_set_token", { serverId, token }),
  mediaServerSyncNow: (serverId) => invoke("media_server_sync_now", { serverId }),
  mediaServerAcceptChanges: (serverId) => invoke("media_server_accept_changes", { serverId }),
  mediaServerStatus: (serverId) => invoke("media_server_status", { serverId }),
  stremioSettings: () => invoke("get_stremio_settings"),
  setStremioSettings: (settings) => invoke("set_stremio_settings", { settings }),
  stremioStatus: () => invoke("stremio_status"),
  // website tracking (protocol 12)
  webSettings: () => invoke("get_web_settings"),
  setWebSettings: (settings) => invoke("set_web_settings", { settings }),
  webStatus: () => invoke("web_status"),
  webSetupInfo: () => invoke("web_setup_info"),
  // Firefox opens and asks whether to add the signed extension.
  addToFirefox: () => invoke("add_to_firefox"),
  // browser: "chrome" | "edge" | "brave" (webSetupInfo().store_browsers).
  openExtensionStore: (browser) => invoke("open_extension_store", { browser }),
  // file imports (protocol 7). importPickFile opens the Windows file dialog
  // (kind "auto" | "spotify" | "youtube") and starts the import; it resolves
  // to the ImportRecord (state "running"), or null if the dialog was closed.
  // The page never sees the file's path. Then poll importStatus(id) every
  // ~500 ms while state is "running" (progress.phase / bytes_done /
  // bytes_total).
  importPickFile: (kind) => invoke("import_pick_file", { kind: kind || "auto" }),
  importStatus: (id) => invoke("import_status", { id }),
  imports: () => invoke("list_imports"),
  cancelImport: (id) => invoke("cancel_import", { id }),
  // Deletes that import's plays (those no other import contains): confirm first.
  removeImport: (id) => invoke("remove_import", { id }),
  importAcceptChanges: (id) => invoke("import_accept_changes", { id }),
  // YouTube views per day (no durations; never part of time totals).
  mediaViewsDaily: (query) => invoke("media_views_daily", { query }),
  // media library (protocol 13): lifetime figures per group, or per item
  // of one group (group_subject_id); paged.
  listMedia: (query) => invoke("list_media", { query }),
  // music services (protocol 8). Spotify: addMusicService("spotify",
  // {clientId}); Last.fm: addMusicService("lastfm", {username, apiKey}).
  musicServices: () => invoke("list_music_services"),
  addMusicService: (kind, { displayName, clientId, username, apiKey } = {}) =>
    invoke("add_music_service", {
      kind,
      displayName: displayName || null,
      clientId: clientId || null,
      username: username || null,
      apiKey: apiKey || null,
    }),
  removeMusicService: (serviceId) => invoke("remove_music_service", { serviceId }),
  setMusicServiceEnabled: (serviceId, enabled) =>
    invoke("set_music_service_enabled", { serviceId, enabled }),
  configureMusicService: (serviceId, { displayName, clientId, apiKey } = {}) =>
    invoke("configure_music_service", {
      serviceId,
      displayName: displayName || null,
      clientId: clientId || null,
      apiKey: apiKey || null,
    }),
  // Opens Spotify's authorization page in the browser; then poll
  // spotifySignInPoll every 1-2 s until state is not "waiting".
  spotifySignInStart: (serviceId) => invoke("spotify_sign_in_start", { serviceId }),
  spotifySignInPoll: (serviceId, signInId) =>
    invoke("spotify_sign_in_poll", { serviceId, signInId }),
  testMusicService: (serviceId) => invoke("test_music_service", { serviceId }),
  musicServiceSyncNow: (serviceId) => invoke("music_service_sync_now", { serviceId }),
  musicServiceStatus: (serviceId) => invoke("music_service_status", { serviceId }),
  traktStatus: () => invoke("trakt_status"),
  traktSignInStart: (clientId) => invoke("trakt_sign_in_start", { clientId }),
  traktSignInPoll: (signInId) => invoke("trakt_sign_in_poll", { signInId }),
  traktSyncNow: () => invoke("trakt_sync_now"),
  traktDisconnect: () => invoke("trakt_disconnect"),
  // statuses and ratings (protocol 16). status: "planned" | "in_progress" |
  // "finished" | "on_hold" | "dropped" | null; rating: 1 to 10 | null. Both are
  // replaced. Resolves to {subject_id, status, rating, updated_utc_ms}.
  setMark: (subjectId, status, rating) => invoke("set_mark", { subjectId, status, rating }),
  // books: BookQuery {status, search, sort, limit, offset} -> {items, total, offset}.
  listBooks: (query) => invoke("list_books", { query }),
  getBook: (id) => invoke("get_book", { id }),
  // id null adds a book, otherwise replaces that one. Resolves to the Book.
  saveBook: (id, book) => invoke("save_book", { id, book }),
  deleteBook: (id) => invoke("delete_book", { id }),
  // Next episodes of the Stremio calendar: {items, show_count, received_utc_ms, fetched_utc_ms}.
  nextEpisodes: (query) => invoke("list_next_episodes", { query }),
  // Finished movies for Letterboxd (protocol 17): {sent, limit, offset} ->
  // {items: [{subject_id, duplicate_ids, title, year, imdb_id, rating, last_watched_utc_ms, watched_utc_ms: [every time], sent_utc_ms}], total}; limit at most 200.
  letterboxdMovies: (query) => invoke("list_letterboxd", { query }),
  setLetterboxdSent: (subjectIds, sent) => invoke("set_letterboxd_sent", { subjectIds, sent }),
  // Asks where to save, then opens Letterboxd's import page. false: the dialog was closed.
  // movies: [{title, year, imdb_id, rating, watched_date: "YYYY-MM-DD" | null}].
  saveLetterboxdFile: (fileName, movies) => invoke("save_letterboxd_file", { fileName, movies }),
  // Asks for a Letterboxd export and lists its movies; null: the dialog was closed. Nothing is written.
  // [{title, year, rating, dates: ["YYYY-MM-DD"], watched: false on the watchlist only}].
  readLetterboxdFile: () => invoke("read_letterboxd_file"),
  // At most 200 of those movies -> {added, updated, unchanged}.
  importLetterboxd: (movies) => invoke("import_letterboxd", { movies }),
  // Lists from "imdb", "tvtime", "myanimelist" or "goodreads" (protocol 18). Asks for the file;
  // null: the dialog was closed. Nothing is written. {items: [{key, kind: "movie"|"show"|"book",
  // title, year, author, status, rating, dates: ["YYYY-MM-DD"], episodes, total}], skipped}
  readListFile: (source) => invoke("read_list_file", { source }),
  // At most 200 keys of the file read last -> {added, updated, unchanged}
  importListFile: (source, keys) => invoke("import_list_file", { source, keys }),
  // {progress: [{source, watched, total}], episodes: [{season, episode, watched_utc_ms}]}
  importedTitle: (subjectId) => invoke("imported_title", { subjectId }),
  // Opens Stremio's own install window for the local add-on. Takes nothing from the page.
  addToStremio: () => invoke("add_to_stremio"),
  // Goes to openlibrary.org with the text, so call it only when the user presses Search.
  searchBooks: (query) => invoke("search_books", { query }),
  // The saved cover, or (when picked: the user just chose it; online: covers are turned on) a fresh one. null: none.
  bookCover: (coverId, picked, online) => invoke("book_cover", { coverId, picked, online }),
};

/** Human-readable explanation for a command error `{code, message}`. */
export function describeError(err) {
  const code = err && err.code;
  const message = err && err.message ? err.message : String(err);
  switch (code) {
    case "engine_not_running":
      return {
        title: "The engine is not running",
        text:
          "The dashboard only shows data the 2LogIt engine serves. Start the engine " +
          "with the button below (it runs 2logit-engine.exe from the same folder as this app).",
      };
    case "engine_not_found":
      return {
        title: "Engine program not found",
        text: "2logit-engine.exe must be in the same folder as the dashboard. " + message,
      };
    case "engine_start_failed":
      return { title: "The engine could not be started", text: message };
    case "engine_start_timeout":
      return { title: "The engine did not answer", text: message };
    case "autostart_error":
      return { title: "Could not change the start-up setting", text: message };
    case "untrusted_engine":
      return {
        title: "Refusing to talk to this engine",
        text: "The process on the engine pipe is not running as your user. " + message,
      };
    case "protocol_mismatch":
      return {
        title: "Dashboard and engine versions differ",
        text: "Update or restart both so they speak the same protocol. " + message,
      };
    case "unavailable":
      return { title: "Engine busy", text: "The data store is not ready yet; try again shortly. " + message };
    case "response_too_large":
      return { title: "Result too large", text: "Narrow the filters and try again. " + message };
    case "not_found":
      return { title: "Not found", text: message };
    case "conflict":
      return { title: "Not changed", text: message };
    case "dialog_error":
      return { title: "Could not open the file dialog", text: message };
    case "bad_request":
      return { title: "Not accepted", text: message };
    case "timeout":
      return { title: "Engine did not answer", text: message };
    case "stremio_error":
      return { title: "Stremio", text: message };
    case "books_error":
      return { title: "Book search", text: message };
    case "update_error":
      return { title: "Update", text: message };
    case "browser_error":
      return { title: "Could not open the browser", text: message };
    default:
      return { title: "Request failed", text: message };
  }
}
