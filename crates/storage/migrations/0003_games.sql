-- Feature 6: game tracking state.
--
-- Same conventions as 0002: STRICT tables, UTC epoch milliseconds, enum
-- CHECK lists mirroring the Rust enums. Game sessions themselves are
-- ordinary activity_spans of kind 'game_session' on 'game' subjects.

-- Executables that belong to a game subject (aliases: a game may have
-- several executables). exe_key is the lowercase executable file name (or
-- a packaged app's AppUserModelID), exactly the canonical key of its
-- 'application' subject; never a path.
CREATE TABLE game_executables (
    exe_key         TEXT PRIMARY KEY
                    CHECK (length(exe_key) BETWEEN 1 AND 256
                           AND exe_key NOT GLOB '*[\/:]*'
                           AND exe_key = lower(exe_key)),
    game_subject_id INTEGER NOT NULL REFERENCES subjects (id) ON DELETE CASCADE,
    -- How the link was made: a confirmed candidate, "same as" another game,
    -- or the user marking an application as a game.
    origin          TEXT NOT NULL CHECK (origin IN ('candidate', 'same_as', 'manual')),
    created_utc_ms  INTEGER NOT NULL
) STRICT;

CREATE INDEX game_executables_game ON game_executables (game_subject_id);

-- Executables the engine's own detection asked (or will ask) the user
-- about. One row per executable ever: it is asked at most once. Sessions of
-- a pending candidate are recorded under its provisional 'game' subject
-- (subject_id, kept excluded so they are hidden from totals until answered).
CREATE TABLE game_candidates (
    id              INTEGER PRIMARY KEY,
    exe_key         TEXT NOT NULL UNIQUE
                    CHECK (length(exe_key) BETWEEN 1 AND 256
                           AND exe_key NOT GLOB '*[\/:]*'
                           AND exe_key = lower(exe_key)),
    -- File name as on disk, for display only.
    exe_name        TEXT NOT NULL
                    CHECK (length(exe_name) BETWEEN 1 AND 260 AND exe_name NOT GLOB '*[\/:]*'),
    suggested_name  TEXT CHECK (suggested_name IS NULL OR length(suggested_name) BETWEEN 1 AND 256),
    signal          TEXT NOT NULL CHECK (signal IN ('fullscreen', 'game_folder', 'manual')),
    status          TEXT NOT NULL CHECK (status IN ('pending', 'confirmed', 'rejected')),
    subject_id      INTEGER REFERENCES subjects (id) ON DELETE SET NULL,
    -- The game it became (confirmed); for 'same as' another game's subject.
    game_subject_id INTEGER REFERENCES subjects (id) ON DELETE SET NULL,
    first_seen_utc_ms INTEGER NOT NULL,
    answered_utc_ms INTEGER,
    CHECK ((status = 'pending') = (answered_utc_ms IS NULL)),
    CHECK (status <> 'confirmed' OR game_subject_id IS NOT NULL)
) STRICT;

CREATE INDEX game_candidates_status ON game_candidates (status);

-- Imported spans a mirror import hid because their item disappeared from
-- the external data set. Kept apart from span_corrections so the user's own
-- corrections (exclusion, note, subject) are never read or overwritten as
-- mirror state. excluded_by_import = 1: the import set the correction's
-- excluded flag (and clears it again when the item comes back); 0: the span
-- was already excluded by the user.
CREATE TABLE import_hidden (
    span_id            INTEGER PRIMARY KEY REFERENCES activity_spans (id) ON DELETE CASCADE,
    source_id          TEXT NOT NULL REFERENCES sources (id),
    excluded_by_import INTEGER NOT NULL CHECK (excluded_by_import IN (0, 1)),
    hidden_utc_ms      INTEGER NOT NULL
) STRICT;

CREATE INDEX import_hidden_source ON import_hidden (source_id);

-- Sync state of importers (generic: one row per source, reused by later
-- importers such as Feature 8). counters_json holds source-specific figures.
CREATE TABLE sync_state (
    source_id           TEXT PRIMARY KEY
                        CHECK (length(source_id) BETWEEN 1 AND 64
                               AND source_id GLOB '[a-z]*'
                               AND source_id NOT GLOB '*[^a-z0-9._-]*'),
    status              TEXT NOT NULL CHECK (status IN ('never', 'ok', 'error', 'disabled', 'guard')),
    last_attempt_utc_ms INTEGER,
    last_success_utc_ms INTEGER,
    last_error          TEXT CHECK (last_error IS NULL OR length(last_error) <= 1000),
    -- Identity of the external data set (detects a replaced database).
    fingerprint         TEXT CHECK (fingerprint IS NULL OR length(fingerprint) <= 256),
    -- Set while a sync is held back by the mass-change guard.
    guard_warning       TEXT CHECK (guard_warning IS NULL OR length(guard_warning) <= 1000),
    counters_json       TEXT CHECK (counters_json IS NULL
                                    OR (json_valid(counters_json) AND length(counters_json) <= 4096)),
    updated_utc_ms      INTEGER NOT NULL,
    CHECK ((status = 'guard') = (guard_warning IS NOT NULL))
) STRICT;
