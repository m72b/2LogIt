# ADR 0012: Statuses, ratings, books and next episodes

Status: accepted (2026-12-31). IPC protocol 16, migration 0011.

Rule for all of it: 2LogIt shows only what the user chose. No status is guessed, nothing is suggested, and only shows of the user's own Stremio calendar appear under "Next episodes".

## Statuses and ratings

* Subjects of the kinds `movie`, `tv_show` and `game` can have a mark: a status (`planned`, `in_progress`, `finished`, `on_hold`, `dropped`) and a rating (1 to 10, shown as five stars with halves). Either may be missing.
* New table `subject_marks` (`subject_id` primary key referencing `subjects` with `ON DELETE CASCADE`, `status`, `rating`, `updated_utc_ms`, CHECKs, STRICT). Existing tables and views do not change.
* Rating a movie in the dashboard also sets it to `finished` (owner's decision, 2027-01-01), whatever it was before except `dropped`. Clearing the rating keeps the status. Shows and games are often rated before the end, so their status is left alone.
* Merged entries (ADR 0011): a mark is written to the subject the entry is merged into. When reading, the target's own row wins, even when it is empty; without one, the newest row of the entries merged into it counts. Clearing a mark while a merged entry has one stores an empty row, otherwise it deletes the row. Separating entries gives each its own mark back. A marked movie merged into a video shows no mark while it is merged.
* Cleaning old history must not delete a subject that has a mark.

IPC:

* `{"type":"set_mark","subject_id":12,"status":"finished"|null,"rating":9|null}` -> `{"type":"mark","subject_id":12,"status":..,"rating":..,"updated_utc_ms":..}`. Replaces both values. `subject_id` in the answer is the resolved subject. `not_found`; `bad_request` for other kinds or values.
* `MediaSummary` (`list_media`) and `GameSummary` (`list_games`) gain `status` and `rating` (null for other kinds and items).
* `MediaLibraryQuery` and `GameQuery` gain `status` (optional filter; with it `total` counts the matches).

## Books

* Books are entered by the user. They are not subjects and have no spans, so they never add time to a total.
* New table `books`: `id`, `uuid`, `title` (1 to 200 characters), `author` (up to 200, may be empty), `status`, `rating`, `pages` and `page` (0 to 100,000, `page <= pages` when both are known), `started_date` and `finished_date` (`YYYY-MM-DD`, valid dates, finished not before started), `open_library_key` (`/works/OL<digits>W`), `cover_id` (positive integer), `created_utc_ms`, `updated_utc_ms`. At most 20,000 books.

IPC (`Book` has all columns except `uuid`; `BookInput` has all except `id`, `uuid` and the two times):

* `{"type":"list_books","status":null,"search":null,"sort":"updated"|"title"|"author"|"rating","limit":50,"offset":0}` -> `{"type":"books", ...Page<Book>}`. Search looks in title and author. `updated` is the default (newest first); `rating` highest first, unrated last.
* `{"type":"get_book","id":3}` -> `{"type":"book", ...Book}`; `not_found`.
* `{"type":"save_book","id":null|3,"book":{...BookInput}}` -> `{"type":"book", ...Book}`: adds or replaces.
* `{"type":"delete_book","id":3}` -> `{"type":"book_deleted","id":3}`.

Looking a book up is done by the dashboard and only when the user presses Search: the typed text goes to `openlibrary.org`. The cover of the chosen result comes from Open Library too.

## Next episodes

Stremio builds its calendar by asking every installed add-on that declares a catalog with the extra `calendarVideosIds`, and sends the IMDb ids of the shows in the user's library (at most 100, most recent first). It does the same with `lastVideosIds` when it starts, at most every six hours. The local add-on therefore learns the user's calendar without a Stremio sign-in.

* The manifest (version `1.1.0`) keeps `player` and adds the resource `{"name":"catalog","types":["series"],"idPrefixes":["tt"]}` and two catalogs of type `series`, `calendar-videos` and `last-videos`, whose only extra is required (`isRequired`, `optionsLimit` 100, plus `extraRequired` / `extraSupported`), so that they never appear in Stremio's own lists. The description says what the add-on receives.
* `GET /catalog/series/calendar-videos/calendarVideosIds=tt1,tt2.json` and `/catalog/series/last-videos/lastVideosIds=....json` (also percent-encoded) answer `{"metasDetailed":[]}` with 200. 2LogIt adds nothing to Stremio. The same checks as for player events apply (host, origin, IMDb ids only, at most 100, bounded length; the longer limit only for these routes).
* A calendar request replaces the stored shows. A last-videos request only adds shows, because it leaves out shows whose notifications are off. An empty library sends no request, so the last show stays until the feature is switched off.
* Switch: `[stremio] calendar = false`, `StremioSettings.calendar`. Off by default. While it is off the ids are dropped at once. Turning it off deletes the stored shows and episodes.
* Episode dates come from Cinemeta's own calendar catalog (`v3-cinemeta.strem.io/catalog/series/calendar-videos/calendarVideosIds=....json`), which is what Stremio itself uses. Only the ids are sent. Asked when the set of shows changes and once a day while there are shows; failures back off and keep the old dates. Specials (season 0) are left out; dates from 7 days ago to 400 days ahead are kept.
* New tables `calendar_shows` (`imdb_id` primary key, `name`, `added_utc_ms`, `fetched_utc_ms`) and `calendar_episodes` (`imdb_id`, `season`, `episode`, `title`, `released_utc_ms`; primary key of the first three; cascade).

IPC:

* `{"type":"list_next_episodes","from_ms":..,"to_ms":..,"first_per_show":false,"limit":50}` -> `{"type":"next_episodes","items":[{"imdb_id","show_name","show_subject_id"|null,"season","episode","title"|null,"released_utc_ms"}],"show_count":12,"received_utc_ms":..|null,"fetched_utc_ms":..|null}`, oldest first, at most 400 days (`bad_request`). With `first_per_show` only the first episode of each show in the range counts, so frequent shows do not push others out. `show_subject_id` is the resolved recorded show with the same `imdb:` key or the same name key; shows the user hid are left out.
* `StremioSettings` gains `calendar` (missing = false). `StremioStatus` gains `calendar`, `calendar_received_utc_ms`, `calendar_shows` and `manifest_read_utc_ms` (when Stremio last read the manifest since the engine started).

## Adding the add-on

The dashboard opens `stremio:///addons?addon=<percent-encoded address>`. The usual form `stremio://127.0.0.1:47710/manifest.json` cannot be used: Stremio turns it into an `https` address, and the local listener speaks plain `http`. Stremio then shows its own install window, and the user confirms there. Installing again from the same address replaces the old manifest, so an add-on from an earlier version need not be removed first.

The address is built from the engine's own status and must be `http://127.0.0.1:<port>/manifest.json`; the page cannot pass one.

## Not confirmed

The catalog requests were read from Stremio's source code (stremio-core, stremio-web, shell 5). They have not been seen from the real application.
