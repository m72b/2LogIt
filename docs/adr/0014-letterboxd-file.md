# ADR 0014: Movies to and from Letterboxd by file

Status: accepted (owner's decisions, 2027-01-01). IPC protocol 17, migration 0012.

## Context

The owner asked for finished movies to be logged on Letterboxd automatically, like GameLobbies does for Backloggd by filling in the site's form in a hidden window. Letterboxd does not give API access to personal projects, its terms forbid automated tools without permission, and it refuses automated page reads. Its own import page accepts a CSV file, and its settings let users download an export of their data.

2LogIt never signs in to Letterboxd, reads it or sends it anything. Both directions use files.

## Export

* 2LogIt writes the CSV file, where the user says, and opens `https://letterboxd.com/import/` in the browser.
* **List.** Movies with the status `finished` that were not marked as sent, last watched first. Rating a movie sets `finished` (ADR 0012); movies rated before that, with no status, are listed too. The user can leave movies out, change the date, or clear it, in which case Letterboxd adds no diary entry.
* **Time.** The user can choose a period (the last 7 or 30 days, this or last month or year, or any dates). Only movies watched in it are shown, selected and exported, with the last day they were watched in it, also when they were watched again later. A movie without a day is in no period.
* **File.** UTF-8, columns `imdbID,Title,Year,Rating10,WatchedDate`. Ratings are 1 to 10 as stored. The date is the local day on which the last sitting began, so a movie that runs past midnight keeps its evening; breaks under three hours belong to the same sitting. Titles are written as they are, also when they start with `=`: changing them would change the title Letterboxd reads. The IMDb id is given only when it is certain: the key of a movie from Stremio, or the only title looked up for Stremio with exactly this name and year.
* **Duplicates.** Entries of the same movie that the user has not merged are one line with the days of all: the same title and year, without regard to case, punctuation and `&` / `and`. An entry without a year belongs to the movie of that title when there is only one. A different year is a different movie, also when it is only one apart.
* **Sent.** Table `letterboxd_sent`. The user marks movies as sent after the import, because 2LogIt cannot know whether it worked. They can be put back. A movie watched again after it was sent is not offered again by itself. Merged entries count as one movie, which is sent when any of them is; marking marks every entry, so separating them later does not offer the movie again.

## Import

* **File.** The ZIP of Letterboxd's "Export your data", or one of its CSV files (`diary`, `ratings`, `watched`, `reviews`, `watchlist`). Columns are found by their header. Only title, year, rating and days watched are read; reviews, tags, lists, links and the profile are dropped. `deleted`, `orphaned`, `likes` and `lists` are ignored. The engine reads the file with the strict path and ZIP rules of ADR 0007; the page never learns the path.
* **Choice first.** Reading writes nothing. A title that looks like a web address or a path cannot be stored and is left out of the list. The page lists the movies, with the same choice of a period, and sends back only the chosen ones.
* **Matching.** The same title and year by the rules for duplicates above, whatever the key (movies from Stremio have their IMDb id as key). Otherwise a new movie. Letterboxd has each movie once, so two titles of an export are two movies even when these rules would take them for one ("Mother!" and "Mother", both 2017): `letterboxd_titles` keeps which entry a title was imported into, and no other title is matched to that entry. Two entries the user finds to be one can be merged.
* **Only what is missing.** A rating or status set in 2LogIt stays. A watched movie with no status, or `planned`, becomes `finished`. A watchlist movie becomes `planned` only if it has no mark and was never recorded. Importing the same file again changes nothing.
* **Days.** Table `letterboxd_watches`: one row per imported movie and one per day it was watched. Letterboxd knows no time, so a day is stored as its local noon and adds nothing to any total. A movie that was never recorded here shows its days as views. A recorded movie keeps its own figures; only the Letterboxd page uses the later of the two days.
* Imported watched movies count as sent.
* There is no "remove this import". Movies are chosen before anything is written, and an entry can be hidden.

## Not verified

How Letterboxd handles a movie that is already in the diary, and any size limit of its import, were not found in its documentation. Try it with one or two movies first. The columns of its export come from public descriptions, not from a real export.
