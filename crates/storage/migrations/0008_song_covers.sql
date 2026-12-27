-- One cover per music track, taken from the thumbnail a music app hands to
-- Windows' media controls. Kept: the image bytes, their type (by magic
-- bytes), their SHA-256 digest (to recognise one track's image shown for
-- another), the album the track played under, the album artist (only if the
-- app reported one) and the track's artist (both normalised), the application key it came
-- from and when it was captured. No URL, no title, no path. Covers from the
-- Spotify app are never stored (Spotify's terms forbid persistent copies of
-- its artwork); the CHECK on app_key refuses any key naming Spotify even if
-- the engine tried. The engine keeps the table under a total size cap,
-- deleting the oldest covers first.
CREATE TABLE song_covers (
    subject_id      INTEGER PRIMARY KEY REFERENCES subjects (id) ON DELETE CASCADE,
    mime            TEXT NOT NULL CHECK (mime IN ('image/png', 'image/jpeg', 'image/webp')),
    data            BLOB NOT NULL CHECK (typeof(data) = 'blob'
                                         AND length(data) BETWEEN 16 AND 524288),
    digest          BLOB NOT NULL CHECK (typeof(digest) = 'blob' AND length(digest) = 32),
    album           TEXT CHECK (album IS NULL OR length(album) BETWEEN 1 AND 200),
    album_artist    TEXT CHECK (album_artist IS NULL OR length(album_artist) BETWEEN 1 AND 256),
    artist          TEXT CHECK (artist IS NULL OR length(artist) BETWEEN 1 AND 256),
    app_key         TEXT NOT NULL CHECK (length(app_key) BETWEEN 1 AND 256
                                         AND instr(lower(app_key), 'spotify') = 0),
    captured_utc_ms INTEGER NOT NULL CHECK (captured_utc_ms >= 0)
) STRICT;

CREATE INDEX song_covers_age ON song_covers (captured_utc_ms, subject_id);
CREATE INDEX song_covers_app ON song_covers (app_key);
CREATE INDEX song_covers_digest ON song_covers (digest);

-- Images an app hands out for many different songs (a browser's placeholder
-- for a page without artwork, a site's icon): never a song's cover. Only the
-- SHA-256 digest is kept (no image), with the app it came from; the engine
-- keeps at most 256 rows, oldest first.
CREATE TABLE generic_cover_images (
    digest          BLOB PRIMARY KEY CHECK (typeof(digest) = 'blob' AND length(digest) = 32),
    app_key         TEXT NOT NULL CHECK (length(app_key) BETWEEN 1 AND 256),
    marked_utc_ms   INTEGER NOT NULL CHECK (marked_utc_ms >= 0)
) STRICT, WITHOUT ROWID;
