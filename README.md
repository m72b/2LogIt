<p align="center">
  <img src="crates/dashboard/ui/icon.svg" alt="" width="112">
</p>

<h1 align="center">2LogIt</h1>

<p align="center">
  A private record of what you play, listen to and watch on your Windows PC.
</p>

<p align="center">
  <a href="https://github.com/m72b/2LogIt/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/m72b/2LogIt/ci.yml?branch=main&label=CI" alt="CI status"></a>
  <a href="https://github.com/m72b/2LogIt/releases"><img src="https://img.shields.io/github/v/release/m72b/2LogIt?include_prereleases&sort=semver&label=version&color=f5a623" alt="Newest version"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-f5a623" alt="License: GPL-3.0"></a>
  <a href="#install"><img src="https://img.shields.io/badge/platform-Windows%2010%20%7C%2011-0078d4" alt="Platform: Windows 10 and 11"></a>
  <a href="https://tauri.app"><img src="https://img.shields.io/badge/built%20with-Rust%20%2B%20Tauri-e14b42?logo=rust" alt="Built with Rust and Tauri"></a>
</p>

<p align="center">
  <a href="https://github.com/m72b/2LogIt/releases/latest"><b>Download</b></a> ·
  <a href="#guides">Guides</a> ·
  <a href="PRIVACY.md">Privacy</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

![The Home page: the show you watched last, this month's games, this week's music, and today at a glance](docs/images/home.png)

## Features

| | What you get |
| --- | --- |
| **Games** | When you played and for how long. Can also import from GameLobbies. |
| **Music** | What plays on your PC, plus your history from Spotify or Last.fm. |
| **Movies and shows** | What you watch in local players and browsers, or with Stremio, Trakt, Plex and Jellyfin. |
| **Apps and websites** | How long you used them. Websites are off until you turn them on. |
| **Statuses, ratings and books** | Mark what you want to watch or play, finished or dropped, rate it, and keep a list of your books. |
| **Letterboxd** | Import your movies, ratings and watchlist from your Letterboxd export, and save the movies you finished in any period as a file for its import page. |
| **Your other lists** | Import your IMDb ratings and watchlist, TV Time history, MyAnimeList anime and manga, and Goodreads library from the files those sites give you. |
| **Next episodes** | What airs next for the shows in your Stremio calendar, if you turn it on. |
| **History you control** | Search, correct, merge or hide any entry, or add your own activities. |
| **Imports** | Your past listening and watching, from the files Spotify and Google give you. |

### Every title, every day

Your shows, movies, games and music as walls of covers, with a page for each one, and a calendar of what you did each day.

| A show | The calendar |
| --- | --- |
| ![The page of a show: its seasons, episodes and the time spent](docs/images/show.png) | ![The Calendar page: a month with covers on each day, and everything from one day](docs/images/calendar.png) |

### Year in review

Your year as a set of pictures: top games, artists, songs, albums, shows and movies, and your records. Choose the order, change any cover, and save the pages you like.

![Three pages of a year in review: games, music and records](docs/images/year-review.png)

<sub>The names, numbers and covers in these pictures are made up.</sub>

## Private by default

* Your history is stored in a database on your PC. There is no 2LogIt account and no 2LogIt server.
* 2LogIt never takes screenshots or records what you type, and it does not store window titles, page addresses or file paths.
* It goes online only for services you connect, pictures you ask it to look up, and update checks if you allow them.
* You can pause recording from the tray icon for 15 minutes, 1 hour or 4 hours.

Details are in the [privacy policy](PRIVACY.md).

## Install

**Requirements:** Windows 10 or 11, 64-bit.

1. Download `2LogIt_<version>_x64-setup.exe` from the [latest release](https://github.com/m72b/2LogIt/releases/latest).
2. Run it. It installs for your Windows user only and needs no administrator rights.
3. Open 2LogIt. It keeps recording in the background, with an icon in the tray.

> [!NOTE]
> The installer does not have a paid Windows certificate yet, so Windows may show "Windows protected your PC". If you downloaded it from this page, choose **More info**, then **Run anyway**.

**Updates:** 2LogIt asks once whether it may check for new versions every day. It installs one only when you choose to, after checking its signature and saving a copy of your history.

## Guides

* [Connect Spotify](docs/guides/spotify-setup.md)
* [Connect Last.fm](docs/guides/lastfm-setup.md) (needs Last.fm Pro)
* [Connect Trakt](docs/guides/trakt-setup.md)
* [Record the sites you use](docs/guides/website-tracking.md), with the extension for [Chrome, Edge and Brave](https://chromewebstore.google.com/detail/2logit-website-tracking/cgbpjfgepggnbalcbbniahmjpkadolma) or Firefox

Plex, Jellyfin and Last.fm pass the automatic tests but have not been tried with real accounts yet. If something does not work, please [tell us](https://github.com/m72b/2LogIt/issues).

## Help and feedback

Open an [issue](https://github.com/m72b/2LogIt/issues). Issues are public, so please leave out your history and account details.

## License

[GPL-3.0-only](LICENSE). You may use, change and share 2LogIt; if you share a changed version, share its source code under the same license. The open-source parts it contains keep their own licenses, which are installed with the app.
