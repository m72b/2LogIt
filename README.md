# 2LogIt

See what you play, listen to and watch on your Windows PC, and how long you spend on it.

![2LogIt website settings](docs/images/websites.png)

There is no installer to download yet. For now you can [build 2LogIt from source](#build-from-source).

## What it does

* **Games:** records when you play and for how long, and can import from Game Lobby.
* **Music, movies and shows:** records what plays on your PC. You can also connect services such as Spotify, Last.fm, Trakt, Jellyfin and Plex.
* **Apps and websites:** shows how long you used them. Websites are off until you turn them on.
* **Pause:** stop recording for 15 minutes, 1 hour or 4 hours from the tray icon.

Your history is stored in a database on your PC. There is no 2LogIt account and no 2LogIt server. The app goes online only for services you connect and for pictures you ask it to look up. The [privacy policy](PRIVACY.md) covers the browser extension.

## Guides

* [Connect Spotify](docs/guides/spotify-setup.md)
* [Connect Last.fm](docs/guides/lastfm-setup.md)
* [Connect Trakt](docs/guides/trakt-setup.md)
* [Record the sites you use](docs/guides/website-tracking.md)

## Build from source

You need:

* Windows 10 or 11, 64-bit, with the WebView2 runtime (preinstalled on Windows 11)
* Rust stable with the MSVC toolchain, and the Visual Studio Build Tools workload "Desktop development with C++"

```powershell
cargo build --release --workspace --locked
```

Then open `target\release\2logit-dashboard.exe` and start the engine from there. Keep `2logit-engine.exe` in the same folder.

Run the checks with `cargo test --workspace`.

## How it is built

A small background engine records activity in a local SQLite database. A separate dashboard shows it.

| Folder | Purpose |
| --- | --- |
| `crates/core` | App paths, config, logging, shared types |
| `crates/storage` | SQLite access and schema migrations |
| `crates/ipc` | Engine and dashboard protocol over a per-user named pipe |
| `crates/engine` | `2logit-engine`: the background process |
| `crates/dashboard` | `2logit-dashboard`: Tauri 2 window with a plain HTML and JavaScript UI |
| `extension` | Browser extension for Firefox and Chrome |

The [development log](docs/PROGRESS.md) and the [design decisions](docs/adr) have the details.

## Contact

Open an [issue](https://github.com/m72b/2LogIt/issues). Please do not post your history or account details there.
