-- Repair: test builds made while Feature 8b was being written ran an earlier
-- draft of 0006 without this table and stayed at that version. Databases that
-- have it are not changed. The definition is the one of 0006.
CREATE TABLE IF NOT EXISTS music_replaced (
    span_id        INTEGER PRIMARY KEY REFERENCES activity_spans (id) ON DELETE CASCADE,
    hidden_utc_ms  INTEGER NOT NULL
) STRICT;
