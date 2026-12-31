//! Which running executables may be games (Feature 6, engine mode).
//!
//! 2LogIt does not scan store libraries. It works from the processes the
//! application tracker already sees, and asks the user about an executable
//! only on a strong signal:
//!
//! * it ran in exclusive (Direct3D) full screen while it was in front
//!   (`SHQueryUserNotificationState` = `QUNS_RUNNING_D3D_FULL_SCREEN`), or
//! * its executable lives under a typical game library folder
//!   ([`BUILTIN_GAME_FOLDERS`] plus `[games] extra_game_folders`).
//!
//! Launchers and store clients ([`LAUNCHER_EXECUTABLES`]), helpers
//! (crash reporters, installers, anti-cheat: [`HELPER_PARTS`]), media
//! players and browsers are never asked about. The path is only looked at
//! in memory by the OS layer; the tracker gets a flag and, for the name
//! suggestion, the game's folder name.

/// Library folders whose sub-folders are games. Matched case-insensitively
/// as a path segment sequence. `\Battle.net\` is deliberately missing: it
/// holds the Battle.net launcher, while Blizzard games live in their own
/// folders (found by the full-screen signal instead).
pub const BUILTIN_GAME_FOLDERS: &[&str] = &[
    r"\steamapps\common\",
    r"\Epic Games\",
    r"\GOG Games\",
    r"\GOG Galaxy\Games\",
    r"\XboxGames\",
    r"\Ubisoft Game Launcher\games\",
    r"\EA Games\",
    r"\Riot Games\",
    r"\itch\apps\",
    r"\Amazon Games\Library\",
];

/// Sub-folders of a library folder that hold launchers or shared runtimes,
/// not games (lowercase).
const NON_GAME_FOLDERS: &[&str] = &[
    "launcher",
    "riot client",
    "steamworks shared",
    "steamvr",
    "directx",
    "_commonredist",
    "commonredist",
    "redist",
    "epic online services",
    "gog galaxy",
];

/// Launchers, store clients and other front-ends: being open is not play,
/// so they are never asked about (lowercase file names).
pub const LAUNCHER_EXECUTABLES: &[&str] = &[
    "steam.exe",
    "steamwebhelper.exe",
    "steamservice.exe",
    "gameoverlayui.exe",
    "epicgameslauncher.exe",
    "epicwebhelper.exe",
    "galaxyclient.exe",
    "galaxyclient helper.exe",
    "gogalaxy.exe",
    "battle.net.exe",
    "blizzard battle.net.exe",
    "agent.exe",
    "eadesktop.exe",
    "eabackgroundservice.exe",
    "origin.exe",
    "upc.exe",
    "uplay.exe",
    "ubisoftconnect.exe",
    "ubisoftgamelauncher.exe",
    "ubisoftgamelauncher64.exe",
    "riotclientservices.exe",
    "riotclientux.exe",
    "riotclientuxrender.exe",
    "leagueclient.exe",
    "leagueclientux.exe",
    "leagueclientuxrender.exe",
    "xboxpcapp.exe",
    "xboxapp.exe",
    "gamingservices.exe",
    "gamebar.exe",
    "gamebarftserver.exe",
    "amazongames.exe",
    "itch.exe",
    "playnite.desktopapp.exe",
    "playnite.fullscreenapp.exe",
    "launchbox.exe",
    "bigbox.exe",
    // GameLobbies (the user's own launcher).
    "gamelobbies.exe",
    "game-lobby.exe",
    // Windows' own file manager / shell.
    "explorer.exe",
    // 2LogIt itself.
    "2logit-dashboard.exe",
    "2logit-engine.exe",
    // Media players and browsers can go full screen too.
    "vlc.exe",
    "mpc-hc.exe",
    "mpc-hc64.exe",
    "mpc-be.exe",
    "mpc-be64.exe",
    "mpv.exe",
    "potplayer.exe",
    "potplayermini.exe",
    "potplayermini64.exe",
    "kodi.exe",
    "plex.exe",
    "wmplayer.exe",
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
];

/// Whole words of an executable's name (split at `-`, `_`, `.`, spaces and
/// digits) that mark helpers rather than the game: crash reporters,
/// installers, anti-cheat, updaters, a game's own launcher. Whole words, so
/// `crashbandicoot.exe` stays a game.
pub const HELPER_WORDS: &[&str] = &[
    "crash",
    "crashhandler",
    "crashreporter",
    "crashreport",
    "crashpad",
    "crashsender",
    "unins",
    "uninstall",
    "uninstaller",
    "setup",
    "install",
    "installer",
    "redist",
    "vcredist",
    "prereq",
    "prerequisites",
    "anticheat",
    "easyanticheat",
    "battleye",
    "updater",
    "update",
    "patcher",
    "launcher",
    "bugreport",
    "bugreporter",
    "helper",
    "service",
    "overlay",
    "dotnetfx",
];

/// Known helper executables whose names are one word (lowercase stems).
pub const HELPER_EXECUTABLES: &[&str] = &[
    "unitycrashhandler",
    "crashreportclient",
    "beservice",
    "dxsetup",
    "dxwebsetup",
    "ue4prereqsetup",
    "ueprereqsetup",
    "cefsharp.browsersubprocess",
];

fn is_helper(stem: &str) -> bool {
    // Known one-word helpers, also as a part (`ue4prereqsetup_x64`,
    // `unitycrashhandler64`).
    let known = stem
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '.')
        .chain([stem])
        .map(|part| part.trim_end_matches(|c: char| c.is_ascii_digit()))
        .any(|part| HELPER_EXECUTABLES.contains(&part));
    if known {
        return true;
    }
    // unins000, unins001, ...
    if stem.starts_with("unins") && stem[5..].chars().all(|c| c.is_ascii_digit()) {
        return true;
    }
    stem.split(|c: char| !c.is_ascii_alphabetic())
        .filter(|w| !w.is_empty())
        .any(|w| HELPER_WORDS.contains(&w))
}

/// Whether `exe_key` (lowercase file name or AUMID) may be asked about at all.
pub fn may_ask(exe_key: &str) -> bool {
    if exe_key.is_empty() || super::tracker::is_ignored(exe_key) {
        return false;
    }
    if LAUNCHER_EXECUTABLES.contains(&exe_key) {
        return false;
    }
    let is_aumid = exe_key.contains('!');
    if !is_aumid && !exe_key.ends_with(".exe") {
        return false;
    }
    let stem = exe_key.strip_suffix(".exe").unwrap_or(exe_key);
    !is_helper(stem)
}
/// Where a process's executable lives, as far as game detection cares.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GameDir {
    /// Under a game library folder.
    pub in_game_folder: bool,
    /// The game's folder right below the library folder (`ELDEN RING`), for
    /// the name suggestion. `None` if the executable sits directly in it.
    pub folder_name: Option<String>,
}

/// Case-insensitive game-folder matcher (built-in folders plus the user's).
#[derive(Debug, Clone)]
pub struct GameFolders {
    /// Lowercase, backslash-separated, ending in `\`.
    markers: Vec<String>,
}

impl Default for GameFolders {
    fn default() -> Self {
        Self::new(&[])
    }
}

fn normalize_marker(raw: &str) -> Option<String> {
    let mut m = raw.trim().replace('/', "\\").to_lowercase();
    if m.is_empty() {
        return None;
    }
    if !m.ends_with('\\') {
        m.push('\\');
    }
    // A bare segment ("Games") must match a whole path segment.
    if !m.starts_with('\\') && !m.contains(':') {
        m.insert(0, '\\');
    }
    (m.len() >= 3).then_some(m)
}

impl GameFolders {
    pub fn new(extra: &[String]) -> Self {
        let mut markers: Vec<String> = BUILTIN_GAME_FOLDERS
            .iter()
            .copied()
            .chain(extra.iter().map(String::as_str))
            .filter_map(normalize_marker)
            .collect();
        markers.sort();
        markers.dedup();
        Self { markers }
    }

    /// Classify an executable's full path (never stored).
    pub fn classify(&self, path: &str) -> GameDir {
        let lower = path.replace('/', "\\").to_lowercase();
        for marker in &self.markers {
            let Some(at) = lower.find(marker.as_str()) else {
                continue;
            };
            let rest_start = at + marker.len();
            // Same byte offsets in the original (lowercasing ASCII-only
            // markers keeps offsets for the common case; fall back to the
            // lowercase text otherwise).
            let original = if path.len() == lower.len() && path.is_char_boundary(rest_start) {
                &path[rest_start..]
            } else {
                &lower[rest_start..]
            };
            let rest = original.replace('/', "\\");
            let mut parts = rest.split('\\').filter(|p| !p.is_empty());
            let first = parts.next();
            let has_more = parts.next().is_some();
            let folder = first.filter(|_| has_more).map(str::trim).map(str::to_owned);
            if folder
                .as_deref()
                .is_some_and(|f| NON_GAME_FOLDERS.contains(&f.to_lowercase().as_str()))
            {
                continue;
            }
            return GameDir {
                in_game_folder: true,
                folder_name: folder.filter(|f| !f.is_empty()),
            };
        }
        GameDir::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchers_and_helpers_are_never_asked() {
        for no in [
            "steam.exe",
            "steamwebhelper.exe",
            "epicgameslauncher.exe",
            "galaxyclient.exe",
            "battle.net.exe",
            "eadesktop.exe",
            "upc.exe",
            "riotclientservices.exe",
            "gamelobbies.exe",
            "unitycrashhandler64.exe",
            "unins000.exe",
            "easyanticheat_launcher.exe",
            "vc_redist.x64.exe",
            "explorer.exe",
            "dwm.exe",
            "notanexe",
            "",
        ] {
            assert!(!may_ask(no), "{no}");
        }
        for no in [
            "crashpad_handler.exe",
            "unins001.exe",
            "ue4prereqsetup_x64.exe",
            "game_launcher.exe",
            "beservice_x64.exe",
            "dxsetup.exe",
        ] {
            assert!(!may_ask(no), "{no}");
        }
        for yes in [
            "eldenring.exe",
            "hades.exe",
            "celeste.exe",
            "pkg_x!app",
            "crashbandicoot.exe",
            "installation07.exe",
            "servicedrone.exe",
        ] {
            assert!(may_ask(yes), "{yes}");
        }
    }

    #[test]
    fn game_folders() {
        let f = GameFolders::new(&[r"D:\My Games".to_owned(), "Retro".to_owned()]);
        let d = f.classify(
            r"C:\Program Files (x86)\Steam\steamapps\common\ELDEN RING\Game\eldenring.exe",
        );
        assert!(d.in_game_folder);
        assert_eq!(d.folder_name.as_deref(), Some("ELDEN RING"));
        let d = f.classify(r"C:\Program Files\Epic Games\Hades\x64\Hades.exe");
        assert_eq!(d.folder_name.as_deref(), Some("Hades"));
        // Launcher folders are not game folders.
        assert!(!f.classify(r"C:\Program Files (x86)\Epic Games\Launcher\Portal\Binaries\Win64\EpicGamesLauncher.exe").in_game_folder);
        assert!(
            !f.classify(r"C:\Riot Games\Riot Client\RiotClientServices.exe")
                .in_game_folder
        );
        assert_eq!(
            f.classify(r"C:\Riot Games\VALORANT\live\VALORANT.exe")
                .folder_name
                .as_deref(),
            Some("VALORANT")
        );
        // Battle.net is not a library folder.
        assert!(
            !f.classify(r"C:\Program Files (x86)\Battle.net\Battle.net.exe")
                .in_game_folder
        );
        assert!(
            !f.classify(r"C:\Windows\System32\notepad.exe")
                .in_game_folder
        );
        // Extra folders, case-insensitive; a bare name matches a segment.
        let d = f.classify(r"d:\my games\Celeste\Celeste.exe");
        assert_eq!(d.folder_name.as_deref(), Some("Celeste"));
        let d = f.classify(r"E:\Retro\x.exe");
        assert!(d.in_game_folder);
        assert_eq!(d.folder_name, None, "directly in the folder");
        assert!(!f.classify(r"E:\RetroArchive\x\y.exe").in_game_folder);
        assert!(
            f.classify(r"C:\XboxGames\Forza\Content\forza.exe")
                .in_game_folder
        );
    }
}
