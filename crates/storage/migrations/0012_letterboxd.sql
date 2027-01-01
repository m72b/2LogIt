-- Movies to and from Letterboxd (ADR 0014). Only new tables. IF NOT EXISTS:
-- as 0011.

-- Movies the user said are on Letterboxd already, or imported from there, so
-- they are not in the next file.
CREATE TABLE IF NOT EXISTS letterboxd_sent (
    subject_id  INTEGER PRIMARY KEY REFERENCES subjects (id) ON DELETE CASCADE,
    sent_utc_ms INTEGER NOT NULL CHECK (sent_utc_ms >= 0)
) STRICT;

-- Which entry a movie of a Letterboxd export was imported into. title: lower
-- case, with "|year" when it is known. Two titles there are two movies, so an
-- entry that has one is never taken for another.
CREATE TABLE IF NOT EXISTS letterboxd_titles (
    title      TEXT PRIMARY KEY CHECK (length(title) > 0),
    subject_id INTEGER NOT NULL REFERENCES subjects (id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS letterboxd_titles_subject ON letterboxd_titles (subject_id);

-- Movies imported from a Letterboxd export. Every one has a row with an empty
-- watched_date, and one more per day it was watched. Letterboxd knows the day
-- only: watched_utc_ms is its local noon, and no time is added to a total.
CREATE TABLE IF NOT EXISTS letterboxd_watches (
    subject_id     INTEGER NOT NULL REFERENCES subjects (id) ON DELETE CASCADE,
    watched_date   TEXT NOT NULL
                   CHECK (watched_date = ''
                          OR watched_date GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]'),
    watched_utc_ms INTEGER,
    PRIMARY KEY (subject_id, watched_date),
    CHECK ((watched_date = '') = (watched_utc_ms IS NULL))
) STRICT, WITHOUT ROWID;
