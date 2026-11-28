-- Feature 8a: file imports (Spotify streaming history, YouTube watch history).
--
-- Same conventions as 0002-0004: STRICT tables, UTC epoch milliseconds, enum
-- CHECK lists mirroring the Rust enums (twologit_core::query::ImportKind /
-- ImportState). Spotify plays are ordinary media_playback spans under the
-- source 'spotify.import'; YouTube views have no duration and live in their
-- own table (media_views), so no time query (totals, media_daily, games)
-- can ever count them. See ADR 0007.

-- One row per file the user imported. The file's path and name are never
-- stored. kind is NULL until the content was recognised.
CREATE TABLE file_imports (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    kind               TEXT CHECK (kind IS NULL
                                   OR kind IN ('spotify_extended', 'spotify_account', 'youtube')),
    state              TEXT NOT NULL
                       CHECK (state IN ('running', 'done', 'guard', 'failed', 'cancelled')),
    started_utc_ms     INTEGER NOT NULL,
    finished_utc_ms    INTEGER,
    -- Time span the file covers (first start .. last end of its entries).
    window_from_utc_ms INTEGER,
    window_to_utc_ms   INTEGER,
    counts_json        TEXT CHECK (counts_json IS NULL
                                   OR (json_valid(counts_json) AND length(counts_json) <= 4096)),
    message            TEXT CHECK (message IS NULL OR length(message) <= 1000),
    -- 1: a complete export (a ZIP with every history file of its kind), the
    -- only kind of import that may hide earlier plays (mirror); 0: a single
    -- file, which only adds.
    mirror             INTEGER NOT NULL DEFAULT 0 CHECK (mirror IN (0, 1)),
    CHECK ((state = 'running') = (finished_utc_ms IS NULL)),
    CHECK ((window_from_utc_ms IS NULL) = (window_to_utc_ms IS NULL)),
    CHECK (window_to_utc_ms IS NULL OR window_to_utc_ms >= window_from_utc_ms)
) STRICT;

-- Which imports contain which imported span. A span belongs to every import
-- whose file contained it (re-importing an export confirms its plays);
-- removing an import deletes the spans no other import contains.
CREATE TABLE file_import_spans (
    import_id INTEGER NOT NULL REFERENCES file_imports (id) ON DELETE CASCADE,
    span_id   INTEGER NOT NULL REFERENCES activity_spans (id) ON DELETE CASCADE,
    PRIMARY KEY (import_id, span_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX file_import_spans_span ON file_import_spans (span_id);

-- Spans an import hid through the mirror (they are also in import_hidden,
-- whose excluded_by_import says whether the correction must be cleared again).
-- Removing that import shows them again.
CREATE TABLE file_import_hides (
    span_id   INTEGER PRIMARY KEY REFERENCES activity_spans (id) ON DELETE CASCADE,
    import_id INTEGER NOT NULL REFERENCES file_imports (id) ON DELETE CASCADE
) STRICT;

CREATE INDEX file_import_hides_import ON file_import_hides (import_id);

-- Views without a duration (YouTube watch history). Never part of a time
-- total. external_id is a hash (never a URL or a raw video id); channel is a
-- channel name only.
CREATE TABLE media_views (
    id               INTEGER PRIMARY KEY,
    subject_id       INTEGER NOT NULL REFERENCES subjects (id),
    source_id        TEXT NOT NULL REFERENCES sources (id),
    external_id      TEXT NOT NULL CHECK (length(external_id) BETWEEN 1 AND 256),
    viewed_utc_ms    INTEGER NOT NULL CHECK (viewed_utc_ms >= 0),
    tz_offset_min    INTEGER NOT NULL CHECK (tz_offset_min BETWEEN -840 AND 840),
    channel          TEXT CHECK (channel IS NULL OR length(channel) BETWEEN 1 AND 100),
    -- Set while a newer import of the same kind no longer contains the view
    -- (the mirror); removing that import clears it.
    hidden_by_import INTEGER REFERENCES file_imports (id) ON DELETE SET NULL,
    created_utc_ms   INTEGER NOT NULL,
    UNIQUE (source_id, external_id)
) STRICT;

CREATE INDEX media_views_time ON media_views (viewed_utc_ms);
CREATE INDEX media_views_subject ON media_views (subject_id, viewed_utc_ms);

CREATE TABLE file_import_views (
    import_id INTEGER NOT NULL REFERENCES file_imports (id) ON DELETE CASCADE,
    view_id   INTEGER NOT NULL REFERENCES media_views (id) ON DELETE CASCADE,
    PRIMARY KEY (import_id, view_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX file_import_views_view ON file_import_views (view_id);
