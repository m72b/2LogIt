-- Lists imported from IMDb, TV Time, MyAnimeList and Goodreads (ADR 0015).
-- Only new tables. IF NOT EXISTS: as 0011.

-- Which entry an item of a list was imported into, by the site's own id, and
-- what the list said last: a status or rating that is still the imported one
-- follows the list, one the user changed here stays. An entry that has an
-- item of a source is never taken for another item of that source.
CREATE TABLE IF NOT EXISTS list_items (
    source     TEXT NOT NULL
               CHECK (source IN ('imdb', 'tvtime', 'myanimelist', 'goodreads')),
    key        TEXT NOT NULL CHECK (length(key) BETWEEN 1 AND 500),
    subject_id INTEGER REFERENCES subjects (id) ON DELETE CASCADE,
    book_id    INTEGER REFERENCES books (id) ON DELETE CASCADE,
    status     TEXT CHECK (status IS NULL
                           OR status IN ('planned', 'in_progress', 'finished', 'on_hold', 'dropped')),
    rating     INTEGER CHECK (rating IS NULL OR rating BETWEEN 1 AND 10),
    -- Episodes watched and episodes there are, for lists that only count them.
    watched    INTEGER CHECK (watched IS NULL OR watched >= 0),
    total      INTEGER CHECK (total IS NULL OR total >= 0),
    PRIMARY KEY (source, key),
    CHECK ((subject_id IS NULL) <> (book_id IS NULL))
) STRICT, WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS list_items_subject ON list_items (subject_id);
CREATE INDEX IF NOT EXISTS list_items_book ON list_items (book_id);

-- When something was watched according to a list. season and episode are -1
-- for a movie, or a show the list gives only one day for. An empty date: the
-- episode was watched, but not when. No time is added to a total.
CREATE TABLE IF NOT EXISTS list_watches (
    subject_id     INTEGER NOT NULL REFERENCES subjects (id) ON DELETE CASCADE,
    source         TEXT NOT NULL,
    season         INTEGER NOT NULL CHECK (season >= -1),
    episode        INTEGER NOT NULL CHECK (episode >= -1),
    watched_date   TEXT NOT NULL
                   CHECK (watched_date = ''
                          OR watched_date GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]'),
    watched_utc_ms INTEGER,
    PRIMARY KEY (subject_id, source, season, episode, watched_date),
    CHECK ((watched_date = '') = (watched_utc_ms IS NULL)),
    CHECK ((season = -1) = (episode = -1))
) STRICT, WITHOUT ROWID;
