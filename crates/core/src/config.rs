//! Application configuration (`config.toml`).
//!
//! * Every field has a default, so partial files are fine.
//! * Unknown keys produce a notice, never an error.
//! * An invalid file is renamed to `config.toml.invalid-<unix-millis>[-n]`
//!   (never overwriting an earlier backup) and replaced by defaults; an
//!   unreadable file is left alone. Either way the defaults are used, and
//!   failing to back up or rewrite the file is only reported, so a bad edit
//!   never prevents start-up.
//! * Writes are atomic (uniquely named temp file in the same directory +
//!   rename).

use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::level_filters::LevelFilter;

use crate::error::{Error, Result};
use crate::paths::{AppPaths, redact_user_profile};

pub const MIN_LOG_FILES: u32 = 1;
pub const MAX_LOG_FILES: u32 = 365;

/// Valid values of `tracking.idle_threshold_secs` (1 minute ..= 1 hour).
pub const IDLE_THRESHOLD_RANGE_SECS: std::ops::RangeInclusive<u32> = 60..=3600;
pub const DEFAULT_IDLE_THRESHOLD_SECS: u32 = 300;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub logging: LoggingConfig,
    pub tracking: TrackingConfig,
    pub games: GamesConfig,
    pub media: MediaConfig,
    pub stremio: StremioConfig,
    pub web: WebConfig,
}

/// `[web]`: website tracking through the browser extension (Feature 5).
/// Changes apply live.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WebConfig {
    /// Record which site is in front in a browser with the extension. Off
    /// until the user turns it on.
    pub enabled: bool,
    /// Sites never recorded, with their subdomains (`bank.example`).
    pub never: Vec<String>,
}

impl WebConfig {
    /// Site names in their stored form, sorted, without duplicates. What is
    /// not a site name is kept as it is, for `validate` to refuse.
    pub fn normalized(mut self) -> Self {
        for site in &mut self.never {
            if let Some(stored) = crate::web::site_of_host(site) {
                *site = stored;
            }
        }
        self.never.sort();
        self.never.dedup();
        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.never.len() > crate::web::MAX_NEVER {
            return Err(Error::InvalidConfig(format!(
                "web.never has more than {} entries",
                crate::web::MAX_NEVER
            )));
        }
        for site in &self.never {
            if crate::web::site_of_host(site).as_deref() != Some(site) {
                return Err(Error::InvalidConfig(
                    "web.never entries must be site names such as bank.example".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Default port of the Stremio addon listener (127.0.0.1 only).
pub const DEFAULT_STREMIO_PORT: u16 = 47710;

/// `[stremio]`: the local Stremio addon (Feature 7b). Changes apply live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StremioConfig {
    /// Run the addon listener on `127.0.0.1:<port>` while the engine runs.
    /// Off until the user turns it on.
    pub enabled: bool,
    /// 1024..=65535.
    pub port: u16,
    /// Look titles up through Stremio's Cinemeta service (sends only the
    /// IMDb id). Off until the user turns it on.
    pub cinemeta: bool,
    /// "Next episodes" (ADR 0012): keep the shows of the user's Stremio
    /// calendar that Stremio sends to the addon, and ask Cinemeta for their
    /// episode dates (sends only the IMDb ids). Off until the user turns it
    /// on; turning it off deletes the kept shows and dates.
    pub calendar: bool,
}

impl Default for StremioConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_STREMIO_PORT,
            cinemeta: false,
            calendar: false,
        }
    }
}

impl StremioConfig {
    pub fn validate(&self) -> Result<()> {
        if !MPC_WEB_PORT_RANGE.contains(&self.port) {
            return Err(Error::InvalidConfig(format!(
                "stremio.port must be between {} and {}, got {}",
                MPC_WEB_PORT_RANGE.start(),
                MPC_WEB_PORT_RANGE.end(),
                self.port
            )));
        }
        Ok(())
    }
}

/// Default port of MPC-HC's / MPC-BE's local web interface.
pub const DEFAULT_MPC_WEB_PORT: u16 = 13579;
/// Accepted `media.mpc_web_port` values (no privileged ports).
pub const MPC_WEB_PORT_RANGE: std::ops::RangeInclusive<u16> = 1024..=65535;

/// `[media]`: Windows media tracking (Feature 7a). Changes apply live.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaConfig {
    /// Record what apps report to Windows' media controls (browsers,
    /// Spotify, the Media Player app, players with media-controls support).
    pub media_controls: bool,
    /// Record video files opened in known local players (MPC-HC, VLC,
    /// PotPlayer, mpv, ...), identified from the file the player was
    /// started with. Only the parsed show / episode / movie is stored.
    pub local_players: bool,
    /// Ask MPC-HC's / MPC-BE's own web interface (127.0.0.1 only) which
    /// file plays and whether it is paused. Off by default; the interface
    /// must be switched on in the player.
    pub mpc_web: bool,
    pub mpc_web_port: u16,
    /// Keep the cover a music app hands to Windows' media controls for a
    /// track that counted (on by default). Covers from the Spotify app are
    /// only kept in memory. Switching it off deletes every kept cover.
    pub song_covers: bool,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            media_controls: true,
            local_players: true,
            mpc_web: false,
            mpc_web_port: DEFAULT_MPC_WEB_PORT,
            song_covers: true,
        }
    }
}

impl MediaConfig {
    pub fn validate(&self) -> Result<()> {
        if !MPC_WEB_PORT_RANGE.contains(&self.mpc_web_port) {
            return Err(Error::InvalidConfig(format!(
                "media.mpc_web_port must be between {} and {}, got {}",
                MPC_WEB_PORT_RANGE.start(),
                MPC_WEB_PORT_RANGE.end(),
                self.mpc_web_port
            )));
        }
        Ok(())
    }
}

/// Who records game sessions (`[games] source`). Exactly one source is
/// active; data recorded earlier by the other one is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameSource {
    /// 2LogIt's own detection (running game processes) records sessions;
    /// the GameLobbies import is off.
    #[default]
    Engine,
    /// Sessions are imported from GameLobbies; 2LogIt's own game-session
    /// detection is off (application tracking continues).
    Gamelobby,
}

impl GameSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            GameSource::Engine => "engine",
            GameSource::Gamelobby => "gamelobby",
        }
    }
}

/// Most extra game folders accepted in `[games] extra_game_folders`.
pub const MAX_EXTRA_GAME_FOLDERS: usize = 32;

/// `[games]`: game tracking (Feature 6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GamesConfig {
    pub source: GameSource,
    /// Folders (besides the built-in store library folders) whose
    /// executables count as "probably a game" and are asked about, e.g.
    /// `D:\Games\`. Matched case-insensitively against the executable's
    /// path in memory only; paths are never stored in the database.
    pub extra_game_folders: Vec<String>,
}

impl GamesConfig {
    pub fn validate(&self) -> Result<()> {
        if self.extra_game_folders.len() > MAX_EXTRA_GAME_FOLDERS {
            return Err(Error::InvalidConfig(format!(
                "games.extra_game_folders has more than {MAX_EXTRA_GAME_FOLDERS} entries"
            )));
        }
        for folder in &self.extra_game_folders {
            let trimmed = folder.trim();
            if trimmed.len() < 3
                || folder.chars().count() > 260
                || folder.chars().any(char::is_control)
            {
                return Err(Error::InvalidConfig(
                    "games.extra_game_folders entries must be folder paths of 3-260 characters"
                        .into(),
                ));
            }
        }
        Ok(())
    }
}

/// `[tracking]`: application tracking (Feature 3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TrackingConfig {
    /// Without keyboard or mouse input for this long the user counts as
    /// idle and foreground time stops (backdated to the last input).
    /// 60..=3600, default 300.
    pub idle_threshold_secs: u32,
}

impl Default for TrackingConfig {
    fn default() -> Self {
        Self {
            idle_threshold_secs: DEFAULT_IDLE_THRESHOLD_SECS,
        }
    }
}

impl TrackingConfig {
    pub fn validate(&self) -> Result<()> {
        check_idle_threshold(self.idle_threshold_secs)
    }
}

/// Check a `tracking.idle_threshold_secs` value.
pub fn check_idle_threshold(secs: u32) -> Result<()> {
    if IDLE_THRESHOLD_RANGE_SECS.contains(&secs) {
        Ok(())
    } else {
        Err(Error::InvalidConfig(format!(
            "tracking.idle_threshold_secs must be between {} and {}, got {secs}",
            IDLE_THRESHOLD_RANGE_SECS.start(),
            IDLE_THRESHOLD_RANGE_SECS.end()
        )))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    /// One of: off, error, warn, info, debug, trace.
    pub level: String,
    /// Number of daily log files to keep.
    pub max_files: u32,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_owned(),
            max_files: 14,
        }
    }
}

impl LoggingConfig {
    pub fn level_filter(&self) -> Result<LevelFilter> {
        LevelFilter::from_str(self.level.trim()).map_err(|_| {
            Error::InvalidConfig(format!(
                "logging.level '{}' is not one of off, error, warn, info, debug, trace",
                self.level
            ))
        })
    }
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        self.logging.level_filter()?;
        if !(MIN_LOG_FILES..=MAX_LOG_FILES).contains(&self.logging.max_files) {
            return Err(Error::InvalidConfig(format!(
                "logging.max_files must be between {MIN_LOG_FILES} and {MAX_LOG_FILES}, got {}",
                self.logging.max_files
            )));
        }
        self.tracking.validate()?;
        self.games.validate()?;
        self.media.validate()?;
        self.stremio.validate()?;
        self.web.validate()?;
        Ok(())
    }

    /// Parse and validate TOML text. Returns the config and the unknown keys
    /// found (dotted paths such as `logging.colour`).
    pub fn parse(text: &str) -> Result<(Config, Vec<String>)> {
        let table: toml::Table = toml::from_str(text)?;
        let defaults = toml::Value::try_from(Config::default())?;
        let mut unknown = Vec::new();
        collect_unknown(
            "",
            &toml::Value::Table(table.clone()),
            &defaults,
            &mut unknown,
        );
        let mut config: Config = toml::Value::Table(table).try_into()?;
        config.web = config.web.normalized();
        config.validate()?;
        Ok((config, unknown))
    }

    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string_pretty(self)?)
    }

    /// Load the config, creating or repairing the file as needed.
    ///
    /// Only fails when the config directory cannot be created. Every problem
    /// with the *file* (unreadable, invalid, cannot be backed up or rewritten)
    /// is reported through the returned notices and the defaults are used, so
    /// a bad config never prevents start-up.
    pub fn load_or_init(paths: &AppPaths) -> Result<(Config, Vec<ConfigNotice>)> {
        Self::load_or_init_with(paths, write_atomic)
    }

    fn load_or_init_with(
        paths: &AppPaths,
        write: impl Fn(&Path, &str) -> Result<()>,
    ) -> Result<(Config, Vec<ConfigNotice>)> {
        paths.ensure_dirs()?;
        let path = paths.config_path();
        let mut notices = Vec::new();
        let write_defaults = |notices: &mut Vec<ConfigNotice>| {
            let written = Config::default()
                .to_toml()
                .and_then(|text| write(&path, &text));
            match written {
                Ok(()) => true,
                Err(e) => {
                    notices.push(ConfigNotice::DefaultsNotWritten {
                        path: path.clone(),
                        error: e.to_string(),
                    });
                    false
                }
            }
        };

        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if write_defaults(&mut notices) {
                    notices.push(ConfigNotice::Created(path.clone()));
                }
                return Ok((Config::default(), notices));
            }
            Err(e) => {
                // Cannot read it (permissions, locked, not valid UTF-8, ...).
                // Do not overwrite it: just run with defaults this time.
                notices.push(ConfigNotice::Unreadable {
                    path,
                    error: e.to_string(),
                });
                return Ok((Config::default(), notices));
            }
        };

        match Config::parse(&text) {
            Ok((config, unknown)) => {
                notices.extend(unknown.into_iter().map(ConfigNotice::UnknownKey));
                Ok((config, notices))
            }
            Err(e) => {
                let backup = backup_name(&path);
                let backup = match std::fs::rename(&path, &backup) {
                    Ok(()) => {
                        write_defaults(&mut notices);
                        Ok(backup)
                    }
                    // Never overwrite the only copy of the user's file.
                    Err(e) => Err(e.to_string()),
                };
                notices.insert(
                    0,
                    ConfigNotice::InvalidFile {
                        error: e.to_string(),
                        backup,
                    },
                );
                Ok((Config::default(), notices))
            }
        }
    }

    /// Atomically write this config to the standard location.
    pub fn save(&self, paths: &AppPaths) -> Result<()> {
        self.validate()?;
        paths.ensure_dirs()?;
        write_atomic(&paths.config_path(), &self.to_toml()?)
    }

    /// Change settings in `config.toml`: read the file (defaults if it does
    /// not exist), apply `change`, validate, and write it back atomically.
    /// Keys this version does not know are kept (comments are not). If the
    /// file exists but is invalid or unreadable nothing is written and the
    /// error is returned, so a user's broken edit is never overwritten.
    /// Returns the config as written.
    pub fn update_file(paths: &AppPaths, change: impl FnOnce(&mut Config)) -> Result<Config> {
        paths.ensure_dirs()?;
        let path = paths.config_path();
        let (mut table, mut config) = match std::fs::read_to_string(&path) {
            Ok(text) => {
                let (config, _unknown) = Config::parse(&text)?;
                (toml::from_str::<toml::Table>(&text)?, config)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                (toml::Table::new(), Config::default())
            }
            Err(e) => return Err(Error::io("reading the config file", &path)(e)),
        };
        change(&mut config);
        config.validate()?;
        let toml::Value::Table(known) = toml::Value::try_from(&config)? else {
            return Err(Error::InvalidConfig("config is not a table".into()));
        };
        merge_tables(&mut table, known);
        write_atomic(&path, &toml::to_string_pretty(&table)?)?;
        Ok(config)
    }
}

/// Overwrite `into` with every value of `from`, recursing into tables so
/// keys only present in `into` survive.
fn merge_tables(into: &mut toml::Table, from: toml::Table) {
    for (key, value) in from {
        match (into.get_mut(&key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(new)) => {
                merge_tables(existing, new);
            }
            (_, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// Something worth telling the user about after loading the config. Returned
/// instead of logged directly because logging is configured *from* the config.
/// Paths are shown with the user profile redacted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigNotice {
    Created(PathBuf),
    UnknownKey(String),
    /// The file did not parse or validate; defaults are in use.
    InvalidFile {
        error: String,
        /// Where the original was moved, or why it could not be moved (it is
        /// then left in place untouched).
        backup: std::result::Result<PathBuf, String>,
    },
    Unreadable {
        path: PathBuf,
        error: String,
    },
    /// The default config could not be written; defaults are still in use.
    DefaultsNotWritten {
        path: PathBuf,
        error: String,
    },
}

impl ConfigNotice {
    /// True when the situation lost or ignored user-provided settings.
    pub fn is_problem(&self) -> bool {
        !matches!(self, ConfigNotice::Created(_))
    }
}

impl fmt::Display for ConfigNotice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigNotice::Created(p) => {
                write!(f, "created default config at {}", redact_user_profile(p))
            }
            ConfigNotice::UnknownKey(k) => write!(f, "ignoring unknown config key '{k}'"),
            ConfigNotice::InvalidFile { error, backup } => {
                write!(f, "config file is invalid ({error}); using defaults")?;
                match backup {
                    Ok(b) => write!(f, ", original kept as {}", redact_user_profile(b)),
                    Err(e) => write!(
                        f,
                        ", and it could not be renamed ({e}) so it was left in place"
                    ),
                }
            }
            ConfigNotice::Unreadable { path, error } => write!(
                f,
                "could not read config file {} ({error}); using defaults",
                redact_user_profile(path)
            ),
            ConfigNotice::DefaultsNotWritten { path, error } => write!(
                f,
                "could not write the default config to {} ({error}); using defaults",
                redact_user_profile(path)
            ),
        }
    }
}

fn collect_unknown(prefix: &str, actual: &toml::Value, known: &toml::Value, out: &mut Vec<String>) {
    let (Some(actual), Some(known)) = (actual.as_table(), known.as_table()) else {
        return;
    };
    for (key, value) in actual {
        let dotted = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match known.get(key) {
            None => out.push(dotted),
            Some(known_value) => collect_unknown(&dotted, value, known_value, out),
        }
    }
}

/// `config.toml.invalid-<unix millis>`, with `-<n>` appended if that name is
/// taken, so an earlier backup is never overwritten.
fn backup_name(path: &Path) -> PathBuf {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let base = path.file_name().unwrap_or_default().to_os_string();
    let mut n = 0u32;
    loop {
        let mut name = base.clone();
        if n == 0 {
            name.push(format!(".invalid-{ms}"));
        } else {
            name.push(format!(".invalid-{ms}-{n}"));
        }
        let candidate = path.with_file_name(name);
        if std::fs::symlink_metadata(&candidate).is_err() {
            return candidate;
        }
        n += 1;
    }
}

/// Write `contents` to `path` via a uniquely named temp file in the same
/// directory (`<name>.<pid>.<n>.tmp`, created exclusively), then rename over
/// the target (replaces atomically on NTFS).
pub fn write_atomic(path: &Path, contents: &str) -> Result<()> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(tmp_name);

    let mut created = false;
    let mut write = || -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        created = true;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    };
    write().map_err(|source| {
        if created {
            let _ = std::fs::remove_file(&tmp);
        }
        Error::Io {
            context: "writing file atomically",
            path: path.to_path_buf(),
            source,
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_list_accepts_hand_written_names() {
        let text = "[web]\nnever = [\"www.Bank.example\", \"bank.example.\"]\n";
        let (config, _) = Config::parse(text).unwrap();
        assert_eq!(config.web.never, ["bank.example"]);
        assert!(!config.web.enabled);
        assert!(Config::parse("[web]\nnever = [\"https://a.example/x\"]\n").is_err());
    }

    fn paths() -> (tempfile::TempDir, AppPaths) {
        let tmp = tempfile::tempdir().unwrap();
        let p = AppPaths::under_root(tmp.path());
        (tmp, p)
    }

    #[test]
    fn defaults() {
        let c = Config::default();
        assert_eq!(c.logging.level, "info");
        assert_eq!(c.logging.max_files, 14);
        c.validate().unwrap();
    }

    #[test]
    fn first_run_writes_defaults() {
        let (_t, p) = paths();
        let (c, notices) = Config::load_or_init(&p).unwrap();
        assert_eq!(c, Config::default());
        assert!(matches!(notices.as_slice(), [ConfigNotice::Created(_)]));
        assert!(p.config_path().is_file());
        assert_eq!(leftover_temp_files(&p), 0);
    }

    fn leftover_temp_files(p: &AppPaths) -> usize {
        std::fs::read_dir(p.config_dir())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".tmp")
            })
            .count()
    }

    fn backups(p: &AppPaths) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = std::fs::read_dir(p.config_dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("config.toml.invalid-")
            })
            .collect();
        v.sort();
        v
    }

    #[test]
    fn repeated_invalid_files_get_distinct_backups() {
        let (_t, p) = paths();
        p.ensure_dirs().unwrap();
        for i in 0..3 {
            std::fs::write(p.config_path(), format!("broken {i} [")).unwrap();
            let (c, _) = Config::load_or_init(&p).unwrap();
            assert_eq!(c, Config::default());
        }
        let found = backups(&p);
        assert_eq!(found.len(), 3, "{found:?}");
        let mut contents: Vec<String> = found
            .iter()
            .map(|b| std::fs::read_to_string(b).unwrap())
            .collect();
        contents.sort();
        assert_eq!(contents, ["broken 0 [", "broken 1 [", "broken 2 ["]);
    }

    #[test]
    fn failing_to_write_defaults_still_returns_defaults() {
        let fail = |_: &Path, _: &str| -> Result<()> { Err(Error::Logging("disk full".into())) };

        // Missing file.
        let (_t, p) = paths();
        let (c, notices) = Config::load_or_init_with(&p, fail).unwrap();
        assert_eq!(c, Config::default());
        assert!(
            matches!(
                notices.as_slice(),
                [ConfigNotice::DefaultsNotWritten { .. }]
            ),
            "{notices:?}"
        );
        assert!(notices[0].is_problem());

        // Invalid file: backed up, defaults not written, still defaults.
        let (_t, p) = paths();
        p.ensure_dirs().unwrap();
        std::fs::write(p.config_path(), "nope [").unwrap();
        let (c, notices) = Config::load_or_init_with(&p, fail).unwrap();
        assert_eq!(c, Config::default());
        assert!(
            matches!(
                notices.as_slice(),
                [
                    ConfigNotice::InvalidFile { backup: Ok(_), .. },
                    ConfigNotice::DefaultsNotWritten { .. }
                ]
            ),
            "{notices:?}"
        );
    }

    #[test]
    fn invalid_file_that_cannot_be_renamed_is_left_alone() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;

        let (_t, p) = paths();
        p.ensure_dirs().unwrap();
        std::fs::write(p.config_path(), "nope [").unwrap();
        // Holding the file open without FILE_SHARE_DELETE makes rename fail
        // while still allowing it to be read.
        let _lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(p.config_path())
            .unwrap();
        let (c, notices) = Config::load_or_init(&p).unwrap();
        assert_eq!(c, Config::default());
        assert!(
            matches!(
                notices.as_slice(),
                [ConfigNotice::InvalidFile { backup: Err(_), .. }]
            ),
            "{notices:?}"
        );
        assert!(notices[0].to_string().contains("left in place"));
        assert_eq!(std::fs::read_to_string(p.config_path()).unwrap(), "nope [");
        assert!(backups(&p).is_empty());
    }

    #[test]
    fn notices_redact_the_user_profile() {
        let Some(profile) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) else {
            return;
        };
        let path = PathBuf::from(&profile).join("AppData").join("config.toml");
        let shown = ConfigNotice::Created(path).to_string();
        assert!(shown.contains("%USERPROFILE%"), "{shown}");
        assert!(!shown.contains(&*profile.to_string_lossy()), "{shown}");
    }

    #[test]
    fn round_trip() {
        let (_t, p) = paths();
        let mut c = Config::default();
        c.logging.level = "debug".into();
        c.logging.max_files = 3;
        c.save(&p).unwrap();
        let (loaded, notices) = Config::load_or_init(&p).unwrap();
        assert_eq!(loaded, c);
        assert!(notices.is_empty());
    }

    #[test]
    fn partial_file_uses_defaults() {
        let (c, unknown) = Config::parse("[logging]\nlevel = \"warn\"\n").unwrap();
        assert_eq!(c.logging.level, "warn");
        assert_eq!(c.logging.max_files, 14);
        assert!(unknown.is_empty());
        let (c, _) = Config::parse("").unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn unknown_keys_warn_but_load() {
        let (_t, p) = paths();
        p.ensure_dirs().unwrap();
        std::fs::write(
            p.config_path(),
            "mystery = 1\n[logging]\nlevel = \"warn\"\ncolour = true\n[other]\nx = 1\n",
        )
        .unwrap();
        let (c, notices) = Config::load_or_init(&p).unwrap();
        assert_eq!(c.logging.level, "warn");
        let mut keys: Vec<_> = notices
            .iter()
            .filter_map(|n| match n {
                ConfigNotice::UnknownKey(k) => Some(k.as_str()),
                _ => None,
            })
            .collect();
        keys.sort();
        assert_eq!(keys, ["logging.colour", "mystery", "other"]);
        // file untouched
        assert!(
            std::fs::read_to_string(p.config_path())
                .unwrap()
                .contains("mystery")
        );
    }

    #[test]
    fn invalid_syntax_falls_back_and_keeps_bad_file() {
        let (_t, p) = paths();
        p.ensure_dirs().unwrap();
        std::fs::write(p.config_path(), "this is [not toml").unwrap();
        let (c, notices) = Config::load_or_init(&p).unwrap();
        assert_eq!(c, Config::default());
        let Some(ConfigNotice::InvalidFile { backup: Ok(b), .. }) = notices.first() else {
            panic!("expected InvalidFile notice, got {notices:?}");
        };
        assert_eq!(std::fs::read_to_string(b).unwrap(), "this is [not toml");
        assert!(
            b.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("config.toml.invalid-")
        );
        // a fresh valid default file replaced it
        let (again, notices) = Config::load_or_init(&p).unwrap();
        assert_eq!(again, Config::default());
        assert!(notices.is_empty());
    }

    #[test]
    fn invalid_values_fall_back() {
        for bad in [
            "[logging]\nlevel = \"loud\"\n",
            "[logging]\nmax_files = 0\n",
            "[logging]\nmax_files = 100000\n",
            "[logging]\nmax_files = \"many\"\n",
        ] {
            let (_t, p) = paths();
            p.ensure_dirs().unwrap();
            std::fs::write(p.config_path(), bad).unwrap();
            let (c, notices) = Config::load_or_init(&p).unwrap();
            assert_eq!(c, Config::default(), "input: {bad}");
            assert!(
                matches!(notices.first(), Some(ConfigNotice::InvalidFile { .. })),
                "input: {bad}"
            );
        }
    }

    #[test]
    fn tracking_idle_threshold_is_validated() {
        let (c, _) = Config::parse("[tracking]\nidle_threshold_secs = 600\n").unwrap();
        assert_eq!(c.tracking.idle_threshold_secs, 600);
        assert_eq!(
            Config::default().tracking.idle_threshold_secs,
            DEFAULT_IDLE_THRESHOLD_SECS
        );
        for bad in [0, 59, 3601] {
            let text = format!("[tracking]\nidle_threshold_secs = {bad}\n");
            assert!(Config::parse(&text).is_err(), "{bad}");
        }
        assert!(check_idle_threshold(60).is_ok());
        assert!(check_idle_threshold(3600).is_ok());
    }

    #[test]
    fn update_file_keeps_unknown_keys_and_validates() {
        let (_t, p) = paths();
        // No file yet: defaults plus the change.
        let c = Config::update_file(&p, |c| c.tracking.idle_threshold_secs = 120).unwrap();
        assert_eq!(c.tracking.idle_threshold_secs, 120);
        let (loaded, notices) = Config::load_or_init(&p).unwrap();
        assert_eq!(loaded, c);
        assert!(notices.is_empty(), "{notices:?}");

        std::fs::write(
            p.config_path(),
            "future = 1\n[logging]\nlevel = \"debug\"\nfuture_key = \"x\"\n",
        )
        .unwrap();
        let c = Config::update_file(&p, |c| c.tracking.idle_threshold_secs = 900).unwrap();
        assert_eq!(c.logging.level, "debug");
        let text = std::fs::read_to_string(p.config_path()).unwrap();
        assert!(text.contains("future = 1"), "{text}");
        assert!(text.contains("future_key"), "{text}");
        assert!(text.contains("idle_threshold_secs = 900"), "{text}");

        // Invalid change: nothing written.
        assert!(Config::update_file(&p, |c| c.tracking.idle_threshold_secs = 5).is_err());
        assert_eq!(std::fs::read_to_string(p.config_path()).unwrap(), text);

        // A broken file is never overwritten.
        std::fs::write(p.config_path(), "broken [").unwrap();
        assert!(Config::update_file(&p, |c| c.tracking.idle_threshold_secs = 600).is_err());
        assert_eq!(
            std::fs::read_to_string(p.config_path()).unwrap(),
            "broken ["
        );
        assert_eq!(leftover_temp_files(&p), 0);
    }

    #[test]
    fn games_section() {
        assert_eq!(Config::default().games.source, GameSource::Engine);
        let (c, unknown) = Config::parse(
            "[games]\nsource = \"gamelobby\"\nextra_game_folders = ['D:\\Games\\']\n",
        )
        .unwrap();
        assert!(unknown.is_empty(), "{unknown:?}");
        assert_eq!(c.games.source, GameSource::Gamelobby);
        assert_eq!(c.games.extra_game_folders, [r"D:\Games\"]);
        assert!(Config::parse("[games]\nsource = \"steam\"\n").is_err());
        assert!(Config::parse("[games]\nextra_game_folders = ['']\n").is_err());
        let (_t, p) = paths();
        let c = Config::update_file(&p, |c| c.games.source = GameSource::Gamelobby).unwrap();
        assert_eq!(c.games.source, GameSource::Gamelobby);
        let text = std::fs::read_to_string(p.config_path()).unwrap();
        assert!(text.contains("source = \"gamelobby\""), "{text}");
    }

    #[test]
    fn media_section() {
        let d = Config::default().media;
        assert!(d.media_controls && d.local_players && !d.mpc_web);
        assert_eq!(d.mpc_web_port, DEFAULT_MPC_WEB_PORT);
        let (c, unknown) =
            Config::parse("[media]\nmedia_controls = false\nmpc_web = true\nmpc_web_port = 8080\n")
                .unwrap();
        assert!(unknown.is_empty(), "{unknown:?}");
        assert!(!c.media.media_controls && c.media.local_players && c.media.mpc_web);
        assert_eq!(c.media.mpc_web_port, 8080);
        assert!(
            d.song_covers && c.media.song_covers,
            "song covers default on"
        );
        let (c, _) = Config::parse("[media]\nsong_covers = false\n").unwrap();
        assert!(!c.media.song_covers && c.media.media_controls);
        for bad in [
            "[media]\nmpc_web_port = 80\n",
            "[media]\nmpc_web_port = 70000\n",
        ] {
            assert!(Config::parse(bad).is_err(), "{bad}");
        }
        let (_t, p) = paths();
        let c = Config::update_file(&p, |c| c.media.mpc_web = true).unwrap();
        assert!(c.media.mpc_web);
        assert!(
            std::fs::read_to_string(p.config_path())
                .unwrap()
                .contains("mpc_web = true")
        );
    }

    #[test]
    fn atomic_write_replaces_existing() {
        let (_t, p) = paths();
        p.ensure_dirs().unwrap();
        write_atomic(&p.config_path(), "a = 1").unwrap();
        write_atomic(&p.config_path(), "a = 2").unwrap();
        assert_eq!(std::fs::read_to_string(p.config_path()).unwrap(), "a = 2");
        assert_eq!(leftover_temp_files(&p), 0);
    }
}
