-- Feature 2: core activity data model.
--
-- Conventions: timestamps are UTC epoch milliseconds (INTEGER, *_utc_ms),
-- UTC offsets are minutes (local - UTC). Booleans are INTEGER 0/1. JSON is
-- TEXT checked with json_valid(). Enum columns carry CHECK lists that must
-- match the Rust enums in twologit_core::activity (a test inserts every
-- variant). All tables are STRICT. Adding an enum value later needs a table
-- rebuild (SQLite cannot alter a CHECK); see ADR 0002 for why CHECKs were
-- chosen over lookup tables.

CREATE TABLE devices (
    id                TEXT PRIMARY KEY CHECK (length(id) = 36),
    name              TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 128),
    kind              TEXT NOT NULL CHECK (kind IN (
                          'pc', 'phone', 'tablet', 'speaker', 'tv', 'console', 'car', 'web',
                          'unknown')),
    is_local          INTEGER NOT NULL DEFAULT 0 CHECK (is_local IN (0, 1)),
    first_seen_utc_ms INTEGER NOT NULL
) STRICT;

-- At most one device is "this PC".
CREATE UNIQUE INDEX devices_one_local ON devices (is_local) WHERE is_local = 1;

CREATE TABLE sources (
    id           TEXT PRIMARY KEY
                 CHECK (length(id) BETWEEN 1 AND 64
                        AND id GLOB '[a-z]*' AND id NOT GLOB '*[^a-z0-9._-]*'),
    kind         TEXT NOT NULL CHECK (kind IN ('local_observer', 'external_import', 'manual')),
    display_name TEXT NOT NULL CHECK (length(display_name) BETWEEN 1 AND 128)
) STRICT;

INSERT INTO sources (id, kind, display_name) VALUES ('manual', 'manual', 'Manual entry');

CREATE TABLE categories (
    id        INTEGER PRIMARY KEY,
    -- Stable key of a built-in category; NULL for user-created ones.
    key       TEXT UNIQUE CHECK (key IS NULL OR length(key) BETWEEN 1 AND 64),
    name      TEXT NOT NULL CHECK (length(name) BETWEEN 1 AND 64),
    parent_id INTEGER REFERENCES categories (id) ON DELETE SET NULL,
    builtin   INTEGER NOT NULL DEFAULT 0 CHECK (builtin IN (0, 1))
) STRICT;

INSERT INTO categories (key, name, builtin) VALUES
    ('productivity',  'Productivity',  1),
    ('communication', 'Communication', 1),
    ('browsing',      'Browsing',      1),
    ('games',         'Games',         1),
    ('music',         'Music',         1),
    ('video',         'Video',         1),
    ('system',        'System',        1),
    ('other',         'Other',         1);

CREATE TABLE subjects (
    id                INTEGER PRIMARY KEY,
    uuid              TEXT NOT NULL UNIQUE CHECK (length(uuid) = 36),
    kind              TEXT NOT NULL CHECK (kind IN (
                          'application', 'website', 'game', 'music_track', 'music_album',
                          'artist', 'movie', 'tv_show', 'tv_episode', 'podcast',
                          'podcast_episode', 'audiobook', 'video', 'custom')),
    canonical_key     TEXT NOT NULL CHECK (length(canonical_key) BETWEEN 1 AND 256),
    detected_name     TEXT NOT NULL CHECK (length(detected_name) <= 256),
    user_name         TEXT CHECK (user_name IS NULL OR length(user_name) BETWEEN 1 AND 256),
    category_id       INTEGER REFERENCES categories (id) ON DELETE SET NULL,
    parent_subject_id INTEGER REFERENCES subjects (id) ON DELETE SET NULL
                      CHECK (parent_subject_id IS NULL OR parent_subject_id <> id),
    excluded          INTEGER NOT NULL DEFAULT 0 CHECK (excluded IN (0, 1)),
    user_metadata     TEXT CHECK (user_metadata IS NULL
                                  OR (json_valid(user_metadata) AND length(user_metadata) <= 16384)),
    created_utc_ms    INTEGER NOT NULL,
    updated_utc_ms    INTEGER NOT NULL,
    UNIQUE (kind, canonical_key)
) STRICT;

CREATE INDEX subjects_category ON subjects (category_id) WHERE category_id IS NOT NULL;
CREATE INDEX subjects_parent ON subjects (parent_subject_id) WHERE parent_subject_id IS NOT NULL;

CREATE TABLE subject_links (
    subject_id         INTEGER NOT NULL REFERENCES subjects (id) ON DELETE CASCADE,
    related_subject_id INTEGER NOT NULL REFERENCES subjects (id) ON DELETE CASCADE,
    -- e.g. 'performed_by'; lowercase identifier.
    relation           TEXT NOT NULL
                       CHECK (length(relation) BETWEEN 1 AND 32
                              AND relation GLOB '[a-z]*' AND relation NOT GLOB '*[^a-z_]*'),
    PRIMARY KEY (subject_id, related_subject_id, relation),
    CHECK (subject_id <> related_subject_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX subject_links_related ON subject_links (related_subject_id);

CREATE TABLE activity_spans (
    id                  INTEGER PRIMARY KEY,
    uuid                TEXT NOT NULL UNIQUE CHECK (length(uuid) = 36),
    subject_id          INTEGER NOT NULL REFERENCES subjects (id),
    kind                TEXT NOT NULL CHECK (kind IN (
                            'app_running', 'app_foreground', 'media_playback', 'game_session',
                            'web_active', 'web_open', 'custom')),
    device_id           TEXT NOT NULL REFERENCES devices (id),
    source_id           TEXT NOT NULL REFERENCES sources (id),
    start_utc_ms        INTEGER NOT NULL CHECK (start_utc_ms >= 0),
    end_utc_ms          INTEGER CHECK (end_utc_ms IS NULL OR end_utc_ms >= start_utc_ms),
    last_seen_utc_ms    INTEGER NOT NULL CHECK (last_seen_utc_ms >= start_utc_ms),
    start_tz_offset_min INTEGER NOT NULL CHECK (start_tz_offset_min BETWEEN -840 AND 840),
    end_tz_offset_min   INTEGER CHECK (end_tz_offset_min IS NULL
                                       OR end_tz_offset_min BETWEEN -840 AND 840),
    tracking_method     TEXT NOT NULL CHECK (tracking_method IN (
                            'observed', 'imported_exact', 'imported_estimated', 'manual')),
    confidence          TEXT NOT NULL CHECK (confidence IN ('exact', 'high', 'estimated')),
    status              TEXT NOT NULL CHECK (status IN ('open', 'closed', 'recovered', 'merged')),
    end_reason          TEXT CHECK (end_reason IS NULL OR end_reason IN (
                            'exited', 'crash_recovered', 'sleep', 'shutdown', 'idle',
                            'user_edit', 'superseded', 'imported', 'paused', 'stopped',
                            'lock', 'logoff', 'user_switch')),
    external_id         TEXT CHECK (external_id IS NULL OR length(external_id) BETWEEN 1 AND 256),
    parent_span_id      INTEGER REFERENCES activity_spans (id) ON DELETE SET NULL
                        CHECK (parent_span_id IS NULL OR parent_span_id <> id),
    -- Privacy-restricted: only allow-listed keys (twologit_core::metadata).
    provider_metadata   TEXT CHECK (provider_metadata IS NULL
                                    OR (json_valid(provider_metadata)
                                        AND json_type(provider_metadata) = 'object'
                                        AND length(provider_metadata) <= 4096)),
    user_metadata       TEXT CHECK (user_metadata IS NULL
                                    OR (json_valid(user_metadata) AND length(user_metadata) <= 16384)),
    created_utc_ms      INTEGER NOT NULL,
    updated_utc_ms      INTEGER NOT NULL,
    -- An open span has no end, no end offset and no end reason; a finished
    -- one has all three.
    CHECK ((status = 'open') = (end_utc_ms IS NULL)),
    CHECK ((end_utc_ms IS NULL) = (end_tz_offset_min IS NULL)),
    CHECK ((end_utc_ms IS NULL) = (end_reason IS NULL))
) STRICT;

-- One open span per (subject, kind, device, source).
CREATE UNIQUE INDEX activity_spans_one_open
    ON activity_spans (subject_id, kind, device_id, source_id) WHERE status = 'open';
-- Imports are idempotent.
CREATE UNIQUE INDEX activity_spans_external
    ON activity_spans (source_id, external_id) WHERE external_id IS NOT NULL;
CREATE INDEX activity_spans_kind_start ON activity_spans (kind, start_utc_ms);
CREATE INDEX activity_spans_subject_start ON activity_spans (subject_id, start_utc_ms);
CREATE INDEX activity_spans_start ON activity_spans (start_utc_ms);
CREATE INDEX activity_spans_parent ON activity_spans (parent_span_id)
    WHERE parent_span_id IS NOT NULL;

-- Observed columns never change once written; only the end of an open span
-- may be filled in once. Corrections live in span_corrections.
CREATE TRIGGER activity_spans_immutable_origin
BEFORE UPDATE OF uuid, subject_id, kind, device_id, source_id, start_utc_ms,
                 start_tz_offset_min, tracking_method, external_id
ON activity_spans
BEGIN
    SELECT RAISE(ABORT, 'observed span columns are immutable; store a correction instead');
END;

CREATE TRIGGER activity_spans_end_written_once
BEFORE UPDATE OF end_utc_ms, end_tz_offset_min ON activity_spans
WHEN OLD.end_utc_ms IS NOT NULL
     AND (NEW.end_utc_ms IS NOT OLD.end_utc_ms
          OR NEW.end_tz_offset_min IS NOT OLD.end_tz_offset_min)
BEGIN
    SELECT RAISE(ABORT, 'the end of a finished span is immutable; store a correction instead');
END;

-- The user's correction of a span, beside the original (at most one row per
-- span; its changes are logged in correction_history).
CREATE TABLE span_corrections (
    span_id                INTEGER PRIMARY KEY REFERENCES activity_spans (id) ON DELETE CASCADE,
    corrected_start_utc_ms INTEGER CHECK (corrected_start_utc_ms IS NULL OR corrected_start_utc_ms >= 0),
    corrected_end_utc_ms   INTEGER,
    corrected_subject_id   INTEGER REFERENCES subjects (id) ON DELETE SET NULL,
    excluded               INTEGER NOT NULL DEFAULT 0 CHECK (excluded IN (0, 1)),
    note                   TEXT CHECK (note IS NULL OR length(note) <= 2000),
    updated_utc_ms         INTEGER NOT NULL,
    CHECK (corrected_start_utc_ms IS NULL OR corrected_end_utc_ms IS NULL
           OR corrected_end_utc_ms >= corrected_start_utc_ms)
) STRICT;

CREATE TABLE correction_history (
    id             INTEGER PRIMARY KEY,
    span_id        INTEGER NOT NULL REFERENCES activity_spans (id) ON DELETE CASCADE,
    changed_utc_ms INTEGER NOT NULL,
    before_json    TEXT NOT NULL CHECK (json_valid(before_json)),
    after_json     TEXT NOT NULL CHECK (json_valid(after_json))
) STRICT;

CREATE INDEX correction_history_span ON correction_history (span_id, changed_utc_ms);

CREATE TABLE tags (
    id             INTEGER PRIMARY KEY,
    name           TEXT NOT NULL UNIQUE COLLATE NOCASE CHECK (length(name) BETWEEN 1 AND 64),
    created_utc_ms INTEGER NOT NULL
) STRICT;

CREATE TABLE subject_tags (
    subject_id INTEGER NOT NULL REFERENCES subjects (id) ON DELETE CASCADE,
    tag_id     INTEGER NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
    PRIMARY KEY (subject_id, tag_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX subject_tags_tag ON subject_tags (tag_id);

CREATE TABLE span_tags (
    span_id INTEGER NOT NULL REFERENCES activity_spans (id) ON DELETE CASCADE,
    tag_id  INTEGER NOT NULL REFERENCES tags (id) ON DELETE CASCADE,
    PRIMARY KEY (span_id, tag_id)
) STRICT, WITHOUT ROWID;

CREATE INDEX span_tags_tag ON span_tags (tag_id);

-- Spans with corrections applied. Original columns keep their names with an
-- original_ prefix; subject_id/start/end are the effective values. A span is
-- excluded if its correction says so or its effective subject is excluded.
CREATE VIEW activity_effective AS
SELECT
    s.id,
    s.uuid,
    s.kind,
    s.device_id,
    s.source_id,
    s.subject_id                                          AS original_subject_id,
    s.start_utc_ms                                        AS original_start_utc_ms,
    s.end_utc_ms                                          AS original_end_utc_ms,
    coalesce(c.corrected_subject_id, s.subject_id)        AS subject_id,
    coalesce(c.corrected_start_utc_ms, s.start_utc_ms)    AS start_utc_ms,
    coalesce(c.corrected_end_utc_ms, s.end_utc_ms)        AS end_utc_ms,
    s.last_seen_utc_ms,
    s.start_tz_offset_min,
    s.end_tz_offset_min,
    s.tracking_method,
    s.confidence,
    s.status,
    s.end_reason,
    s.external_id,
    s.parent_span_id,
    s.created_utc_ms,
    s.updated_utc_ms,
    (c.span_id IS NOT NULL)                               AS corrected,
    coalesce(c.excluded, 0)                               AS span_excluded,
    subj.excluded                                         AS subject_excluded,
    (coalesce(c.excluded, 0) = 1 OR subj.excluded = 1)    AS excluded
FROM activity_spans AS s
LEFT JOIN span_corrections AS c ON c.span_id = s.id
JOIN subjects AS subj ON subj.id = coalesce(c.corrected_subject_id, s.subject_id);
