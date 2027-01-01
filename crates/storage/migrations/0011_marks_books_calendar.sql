-- Statuses, ratings, books and next episodes (ADR 0012). Only new tables:
-- every existing table and view stays as it is. Same conventions as 0002:
-- STRICT tables, UTC epoch milliseconds, enum CHECK lists mirroring the
-- Rust enums. IF NOT EXISTS: a database whose version was set back (as the
-- 0010 repair test does) runs this again without harm.

-- The user's status and rating of a movie, show or game (the storage code
-- allows only those kinds). Either may be missing. A row with both missing
-- is kept on purpose: it is the target of a merge (ADR 0011) whose user
-- cleared the mark while an entry merged into it still has one; the
-- target's own row always wins.
CREATE TABLE IF NOT EXISTS subject_marks (
    subject_id     INTEGER PRIMARY KEY REFERENCES subjects (id) ON DELETE CASCADE,
    status         TEXT CHECK (status IS NULL
                               OR status IN ('planned', 'in_progress', 'finished', 'on_hold', 'dropped')),
    rating         INTEGER CHECK (rating IS NULL OR rating BETWEEN 1 AND 10),
    updated_utc_ms INTEGER NOT NULL CHECK (updated_utc_ms >= 0)
) STRICT;

-- Books the user entered. Not subjects, no spans: they never add time to
-- a total. Dates are local calendar dates as the user typed them.
CREATE TABLE IF NOT EXISTS books (
    id               INTEGER PRIMARY KEY,
    uuid             TEXT NOT NULL UNIQUE CHECK (length(uuid) = 36),
    title            TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 200),
    author           TEXT NOT NULL CHECK (length(author) <= 200),
    status           TEXT CHECK (status IS NULL
                                 OR status IN ('planned', 'in_progress', 'finished', 'on_hold', 'dropped')),
    rating           INTEGER CHECK (rating IS NULL OR rating BETWEEN 1 AND 10),
    pages            INTEGER CHECK (pages IS NULL OR pages BETWEEN 0 AND 100000),
    page             INTEGER CHECK (page IS NULL OR page BETWEEN 0 AND 100000),
    started_date     TEXT CHECK (started_date IS NULL
                                 OR started_date GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]'),
    finished_date    TEXT CHECK (finished_date IS NULL
                                 OR finished_date GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]'),
    open_library_key TEXT CHECK (open_library_key IS NULL
                                 OR (length(open_library_key) BETWEEN 10 AND 22
                                     AND open_library_key GLOB '/works/OL[0-9]*W'
                                     AND substr(open_library_key, 10, length(open_library_key) - 10)
                                         NOT GLOB '*[^0-9]*')),
    cover_id         INTEGER CHECK (cover_id IS NULL OR cover_id > 0),
    created_utc_ms   INTEGER NOT NULL,
    updated_utc_ms   INTEGER NOT NULL,
    CHECK (page IS NULL OR pages IS NULL OR page <= pages),
    CHECK (started_date IS NULL OR finished_date IS NULL OR finished_date >= started_date)
) STRICT;

CREATE INDEX IF NOT EXISTS books_updated ON books (updated_utc_ms);

-- The shows of the user's Stremio calendar, as Stremio sends them to the
-- local addon (only while `[stremio] calendar` is on; switching it off
-- deletes them). name: Cinemeta's name, NULL until it is known.
CREATE TABLE IF NOT EXISTS calendar_shows (
    imdb_id        TEXT PRIMARY KEY
                   CHECK (length(imdb_id) BETWEEN 3 AND 12
                          AND imdb_id GLOB 'tt[0-9]*'
                          AND substr(imdb_id, 3) NOT GLOB '*[^0-9]*'),
    name           TEXT CHECK (name IS NULL OR length(name) BETWEEN 1 AND 200),
    added_utc_ms   INTEGER NOT NULL,
    -- Last successful Cinemeta answer for this show; NULL: never.
    fetched_utc_ms INTEGER
) STRICT;

-- Their episodes with a release date (from Cinemeta; specials left out).
CREATE TABLE IF NOT EXISTS calendar_episodes (
    imdb_id         TEXT NOT NULL REFERENCES calendar_shows (imdb_id) ON DELETE CASCADE,
    season          INTEGER NOT NULL CHECK (season BETWEEN 1 AND 1000),
    episode         INTEGER NOT NULL CHECK (episode BETWEEN 0 AND 100000),
    title           TEXT CHECK (title IS NULL OR length(title) BETWEEN 1 AND 200),
    released_utc_ms INTEGER NOT NULL,
    PRIMARY KEY (imdb_id, season, episode)
) STRICT, WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS calendar_episodes_released ON calendar_episodes (released_utc_ms);
