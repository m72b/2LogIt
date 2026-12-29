# 2LogIt

See what you play, listen to and watch on your Windows PC, and how long you spend on it.

![2LogIt website settings](docs/images/websites.png)

## What it does

* **Games:** records when you play and for how long, and can import from Game Lobby.
* **Music, movies and shows:** records what plays on your PC. You can also connect services such as Spotify, Last.fm, Trakt, Jellyfin and Plex.
* **Apps and websites:** shows how long you used them. Websites are off until you turn them on.
* **Year in review:** your games, music, shows and movies of a year as pictures you can edit and save.
* **Pause:** stop recording for 15 minutes, 1 hour or 4 hours from the tray icon.

Your history is stored in a database on your PC. There is no 2LogIt account and no 2LogIt server. The app goes online only for services you connect, for pictures you ask it to look up, and to check for updates if you want that. The [privacy policy](PRIVACY.md) covers the browser extension, pictures and updates.

## Install

The first release is not out yet. When it is:

1. Download `2LogIt_<version>_x64-setup.exe` from the [releases page](https://github.com/m72b/2LogIt/releases).
2. Run it. It installs for your Windows user only and needs no administrator rights.
3. Open 2LogIt. It keeps recording in the background, with an icon in the tray.

2LogIt needs Windows 10 or 11, 64-bit. The installer is not code-signed yet, so Windows may show "Windows protected your PC". If you trust the download, choose **More info**, then **Run anyway**.

### Updates

2LogIt asks once whether it may check GitHub for a new version every day. You can change that, or check yourself, under **Settings > General > Updates**. An update is only installed when you choose **Install and restart**, after its signature was checked and a copy of your history was saved.

## Guides

* [Connect Spotify](docs/guides/spotify-setup.md)
* [Connect Last.fm](docs/guides/lastfm-setup.md)
* [Connect Trakt](docs/guides/trakt-setup.md)
* [Record the sites you use](docs/guides/website-tracking.md)

## License

2LogIt is licensed under the [GNU General Public License v3.0](LICENSE) (GPL-3.0-only). You may use, change and share it under that license; if you share a changed version, you must share its source code under the same license. The open-source parts it contains keep their own licenses, which are installed with the app.

## Contact

Open an [issue](https://github.com/m72b/2LogIt/issues). Please do not post your history or account details there.
