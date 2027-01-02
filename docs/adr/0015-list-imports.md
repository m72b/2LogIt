# 0015: Lists from IMDb, TV Time, MyAnimeList and Goodreads

Status: accepted (requested by the owner 2027-01-02)

## Decision

One import for the file each site gives its users. 2LogIt never signs in to these sites and sends them nothing. Reading a file writes nothing: the page lists the entries, the user picks, and only the keys go back. The engine reads the file again for the import, so no page or message has to carry thousands of episodes. The path stays in the dashboard's memory and the engine's request; it is never stored, logged or shown to the page. Files follow the rules of ADR 0007.

| Site | File | Becomes |
| --- | --- | --- |
| IMDb | Ratings or watchlist (`.csv`) | Rated movies `finished`, with the rating. Rated shows: only the rating. Without a rating: `planned`. Single episodes, games and podcasts are left out |
| TV Time | The ZIP of the data request, or one of its tracking files | Shows with every episode and day; movies with their days; ratings of shows |
| MyAnimeList | Anime or manga list (`.xml`, `.xml.gz`) | Anime: shows (type Movie: movies) with status, score and the number of episodes. Manga: books |
| Goodreads | Library export (`.csv`) | Books with shelf, rating, pages and the day read |

Columns are found by their header. Reviews, notes, tags, links and account data are dropped.

## Rules

* **Same entry.** `list_items` keeps which entry each item was imported into, by the site's own id. The first time it is matched by key (`imdb:tt…`, as Stremio's titles), then by title and year as in ADR 0014. Books: title and author, without "(Series, #1)" unless two volumes share the title. A book without an author is only matched when the user entered it: manga have none, and are not the novel of that name. Two items of a site never share an entry.
* **What is set here stays.** A status or rating follows the list only while it still is what the list said last. `planned` here and watched according to the list becomes what the list says, once. A `planned` item that was rated or seen here, or seen according to another list, gets no status. Author, pages and dates of a book are filled in the first time and when the list has a new status.
* **Days.** `list_watches`. No time is added to a total. An episode marked together with others, or with a placeholder date, is kept without a day. IMDb's dates say when something was rated, so they only serve to choose a period.
* **TV Time's statuses.** Followed with episodes: `in_progress`; set aside or archived with episodes: `on_hold`; followed or for later without episodes: `planned`. TV Time does not say that a show is finished, so neither does 2LogIt. Its times are read as UTC.
* **Letterboxd.** Movies finished through a list are offered in the Letterboxd export (ADR 0014), with TV Time's and MyAnimeList's days.
* There is no "remove this import", as in ADR 0014.

## Not verified

No real export of any of the four sites was available. The formats come from public descriptions and from the source of other tools; the sites do not document them. A custom list from IMDb has the same columns as the watchlist, so its unrated titles become `planned`. Movie ratings of TV Time are codes nobody documents and are left out. Several developers report that TV Time closed on 15 July 2026; the import then only helps people who saved their export.
