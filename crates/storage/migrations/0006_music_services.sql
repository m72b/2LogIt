-- Feature 8b: live music services (Spotify, Last.fm). See ADR 0008.
--
-- Same conventions as 0002-0005: STRICT tables, UTC epoch milliseconds, enum
-- CHECK lists mirroring the Rust enums (twologit_core::query::MusicServiceKind).
-- Plays are ordinary media_playback spans under the sources
-- 'spotify.live.<id>' and 'lastfm.<id>' (external_import, tracked as
-- imported_estimated). The media_servers table (7b) was not reused: its rows
-- need a server address, and its kind CHECK cannot be widened without
-- rebuilding the table.

-- One row per connected account. AUTOINCREMENT: ids (and their sources) are
-- never reused. client_id (Spotify) is the Client ID of the user's own
-- Spotify app (public, not a secret); username (Last.fm) is the public
-- profile name. Tokens and the Last.fm API key live encrypted in
-- music_service_secrets. account_id is a hash of the signed-in Spotify
-- account's id (detects a different account; the id itself is not stored).
CREATE TABLE music_services (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    kind                TEXT NOT NULL CHECK (kind IN ('spotify', 'lastfm')),
    display_name        TEXT NOT NULL CHECK (length(display_name) BETWEEN 1 AND 100),
    client_id           TEXT CHECK (client_id IS NULL
                                    OR (length(client_id) = 32
                                        AND client_id NOT GLOB '*[^0-9a-f]*')),
    username            TEXT CHECK (username IS NULL
                                    OR (length(username) BETWEEN 2 AND 64
                                        AND username NOT GLOB '*[^A-Za-z0-9_.-]*')),
    account_id          TEXT CHECK (account_id IS NULL OR length(account_id) BETWEEN 1 AND 128),
    account_name        TEXT CHECK (account_name IS NULL OR length(account_name) BETWEEN 1 AND 128),
    enabled             INTEGER NOT NULL CHECK (enabled IN (0, 1)),
    status              TEXT NOT NULL CHECK (status IN ('signed_out', 'signed_in', 'auth_failed')),
    -- Newest play stored (Spotify: played_at; Last.fm: scrobble time), ms.
    cursor_utc_ms       INTEGER,
    -- Last.fm full-history backfill: fixed upper bound (UNIX seconds), next
    -- page to read (1-based), pages Last.fm reported, start of the oldest
    -- scrobble read so far (the "next scrobble" of the following page), done.
    backfill_to_s       INTEGER,
    backfill_page       INTEGER NOT NULL DEFAULT 1 CHECK (backfill_page >= 1),
    backfill_pages      INTEGER CHECK (backfill_pages IS NULL OR backfill_pages >= 0),
    backfill_next_ms    INTEGER,
    backfill_done       INTEGER NOT NULL DEFAULT 0 CHECK (backfill_done IN (0, 1)),
    last_attempt_utc_ms INTEGER,
    last_success_utc_ms INTEGER,
    last_error          TEXT CHECK (last_error IS NULL OR length(last_error) <= 1000),
    counts_json         TEXT CHECK (counts_json IS NULL
                                    OR (json_valid(counts_json) AND length(counts_json) <= 4096)),
    created_utc_ms      INTEGER NOT NULL,
    updated_utc_ms      INTEGER NOT NULL,
    CHECK ((kind = 'spotify') = (client_id IS NOT NULL)),
    CHECK ((kind = 'lastfm') = (username IS NOT NULL))
) STRICT;

-- Spotify: the refresh / access tokens; Last.fm: the API key. Encrypted with
-- Windows DPAPI for the current Windows user. Never returned over IPC, never
-- logged.
CREATE TABLE music_service_secrets (
    service_id     INTEGER PRIMARY KEY REFERENCES music_services (id) ON DELETE CASCADE,
    protected      BLOB NOT NULL CHECK (length(protected) BETWEEN 16 AND 8192),
    created_utc_ms INTEGER NOT NULL
) STRICT;

-- Plays hidden because a better copy of the same play exists (Spotify over
-- Last.fm; an imported Spotify export over a Spotify live play). The hide
-- itself is the usual import_hidden row (+ exclusion correction); this table
-- marks it as a replacement, which is checked again whenever a better copy
-- may have gone (an import removed): the play is shown again only if no
-- better copy is left.
CREATE TABLE music_replaced (
    span_id        INTEGER PRIMARY KEY REFERENCES activity_spans (id) ON DELETE CASCADE,
    hidden_utc_ms  INTEGER NOT NULL
) STRICT;

-- Track lengths looked up once on Last.fm (track.getInfo), by the music
-- track's canonical key ('<artist>|<title>', 7a's normalisation).
-- length_ms NULL: Last.fm does not know it (the gap to the next scrobble is
-- used instead).
CREATE TABLE music_track_lengths (
    canonical_key  TEXT PRIMARY KEY CHECK (length(canonical_key) BETWEEN 1 AND 512),
    length_ms      INTEGER CHECK (length_ms IS NULL OR length_ms BETWEEN 1 AND 86400000),
    fetched_utc_ms INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
