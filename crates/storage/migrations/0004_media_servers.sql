-- Feature 7b: media servers (Jellyfin, Plex) and the Stremio addon.
--
-- Same conventions as 0002 / 0003: STRICT tables, UTC epoch milliseconds,
-- enum CHECK lists mirroring the Rust enums. Playback itself is stored as
-- ordinary media_playback spans: live spans under the source
-- '<kind>.<id>', imported history under '<kind>.<id>.history' (mirror state
-- in import_hidden, sync state in sync_state, both from 0003).

-- One row per server the user added. base_url is the address the user
-- entered, normalised (scheme, host, port, path prefix; never a query or
-- user info) - the only URL 2LogIt stores. AUTOINCREMENT: ids are never
-- reused, so a new server never inherits a removed one's sources.
-- 'stremio' is reserved for a future per-profile row; the Stremio addon's
-- settings live in config.toml today.
CREATE TABLE media_servers (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    kind           TEXT NOT NULL CHECK (kind IN ('jellyfin', 'plex', 'stremio')),
    display_name   TEXT NOT NULL CHECK (length(display_name) BETWEEN 1 AND 100),
    base_url       TEXT CHECK (base_url IS NULL
                               OR (length(base_url) BETWEEN 10 AND 512
                                   AND (base_url GLOB 'http://?*' OR base_url GLOB 'https://?*')
                                   AND base_url NOT GLOB '*[?#@ ]*')),
    -- The signed-in account on that server (Jellyfin user id, Plex account
    -- id) and its name. Never a token.
    user_id        TEXT CHECK (user_id IS NULL OR length(user_id) BETWEEN 1 AND 128),
    user_name      TEXT CHECK (user_name IS NULL OR length(user_name) BETWEEN 1 AND 128),
    enabled        INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    -- Last known state (the live state is kept in memory).
    status         TEXT NOT NULL CHECK (status IN ('signed_out', 'signed_in', 'auth_failed')),
    -- Identity of the server (Jellyfin server id, Plex machine identifier):
    -- a different one means another server answers at that address.
    server_identity TEXT CHECK (server_identity IS NULL OR length(server_identity) BETWEEN 1 AND 128),
    history        TEXT NOT NULL CHECK (history IN ('unknown', 'available', 'unavailable')),
    history_message TEXT CHECK (history_message IS NULL OR length(history_message) <= 300),
    created_utc_ms INTEGER NOT NULL,
    updated_utc_ms INTEGER NOT NULL,
    CHECK ((kind = 'stremio') = (base_url IS NULL))
) STRICT;

-- The access token of a server, encrypted with Windows DPAPI for the current
-- Windows user (CryptProtectData with an app-specific entropy). Never
-- returned over IPC, never logged.
CREATE TABLE media_server_secrets (
    server_id      INTEGER PRIMARY KEY REFERENCES media_servers (id) ON DELETE CASCADE,
    protected      BLOB NOT NULL CHECK (length(protected) BETWEEN 16 AND 8192),
    created_utc_ms INTEGER NOT NULL
) STRICT;

-- Titles looked up on Stremio's Cinemeta service (opt-in), by IMDb id.
-- name NULL: not found (asked again after a while).
CREATE TABLE media_title_cache (
    imdb_id        TEXT PRIMARY KEY
                   CHECK (length(imdb_id) BETWEEN 3 AND 12
                          AND imdb_id GLOB 'tt[0-9]*'
                          AND substr(imdb_id, 3) NOT GLOB '*[^0-9]*'),
    kind           TEXT NOT NULL CHECK (kind IN ('movie', 'series')),
    name           TEXT CHECK (name IS NULL OR length(name) BETWEEN 1 AND 200),
    year           INTEGER CHECK (year IS NULL OR year BETWEEN 1870 AND 2999),
    fetched_utc_ms INTEGER NOT NULL
) STRICT;
