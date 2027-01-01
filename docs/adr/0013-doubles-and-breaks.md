# ADR 0013: Doubles and short breaks

Status: accepted (1.12.1, requested by the owner 2027-01-01)

## Decisions

1. **Stremio counts once.** While the Stremio add-on reports an item playing, media-controls sessions of the Stremio app (`stremio*`) are ignored. So is a media-controls session of any app that reports the same title as an item a server or the add-on is playing (titles compared without the year). The app still counts as playing video, so idle does not cut off its time in front. The Stremio app never counts as music: Windows sometimes reports its videos as songs.
2. **Past Stremio doubles are hidden.** At each engine start, media-controls spans of the Stremio app are hidden if the add-on recorded for at least half of their time.
3. **A GameLobbies game is not also an application.** After each GameLobbies sync, the program that started and ended with a session (3 minutes of tolerance, sessions from 6 minutes) and was in front the longest is hidden for that run. Launchers, helpers, players and browsers are never chosen. Each session hides at most this one program: once it was hidden or shown again, no other takes its place. Until GameLobbies saves the session, the program is still listed as an application.
4. Hiding uses the span's correction, as when the user hides an entry. Nothing is deleted, and "Show again" in History undoes it. A span that was ever corrected is never touched, so it stays shown.
5. **Breaks under 5 minutes do not end a play.** Stretches of the same item less than 5 minutes apart are one play in the session lists and in the counts. Only playing time is added up, not the break. A song played again is a new play; only a pause is joined. "Sessions" of a show or artist are counted for the whole group, so episodes watched in a row are one session; "plays" are counted per item. For music, the sessions of a day are not joined. Every stretch stays stored as it was, so this is a rule of the views and also applies to older history.
6. **No minimum for movies and episodes from a server or the Stremio add-on.** They name the item exactly, so a play counts from 1 second. Everything else still needs 30 seconds, or every skipped song and clip would be listed.

## Not covered

* Stremio's website in a browser, when the page title is not the title of the movie.
* A game whose program starts or ends more than 3 minutes apart from its session, or that was never in front.
