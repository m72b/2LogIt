use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Environment variable that relocates all app directories under one root.
/// Used by tests and for portable/dev setups.
pub const HOME_ENV: &str = "TWOLOGIT_HOME";

const APP_DIR: &str = "2LogIt";

/// Locations of the app's on-disk state.
///
/// * data dir: `%LOCALAPPDATA%\2LogIt` (database, logs)
/// * config dir: `%APPDATA%\2LogIt` (config.toml)
///
/// With `TWOLOGIT_HOME=<root>` the data dir is `<root>\data` and the config
/// dir is `<root>\config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    data_dir: PathBuf,
    config_dir: PathBuf,
}

impl AppPaths {
    /// Resolve paths from the environment.
    pub fn resolve() -> Result<Self> {
        if let Some(home) = non_empty_env(HOME_ENV) {
            return Ok(Self::under_root(PathBuf::from(home)));
        }
        let local = non_empty_env("LOCALAPPDATA").ok_or(Error::MissingEnv("LOCALAPPDATA"))?;
        let roaming = non_empty_env("APPDATA").ok_or(Error::MissingEnv("APPDATA"))?;
        Ok(Self {
            data_dir: PathBuf::from(local).join(APP_DIR),
            config_dir: PathBuf::from(roaming).join(APP_DIR),
        })
    }

    /// Place everything under a single root (`<root>/data`, `<root>/config`).
    pub fn under_root(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref();
        Self {
            data_dir: root.join("data"),
            config_dir: root.join("config"),
        }
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn log_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn database_path(&self) -> PathBuf {
        self.data_dir.join("2logit.db")
    }

    pub fn config_path(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Create the data and config directories if missing.
    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [&self.data_dir, &self.config_dir] {
            std::fs::create_dir_all(dir).map_err(Error::io("creating directory", dir))?;
        }
        Ok(())
    }
}

fn non_empty_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|v| !v.is_empty())
}

/// Display form of `path` for logs and error messages, with the user profile
/// directory (which contains the account name) replaced by `%USERPROFILE%`.
pub fn redact_user_profile(path: &Path) -> String {
    let shown = path.display().to_string();
    match non_empty_env("USERPROFILE") {
        Some(profile) => redact_prefix(&shown, &profile.to_string_lossy()),
        None => shown,
    }
}

/// Replace a leading `profile` directory (ASCII case-insensitive, whole path
/// components only) in `path` with `%USERPROFILE%`.
fn redact_prefix(path: &str, profile: &str) -> String {
    let is_sep = |c: char| c == '\\' || c == '/';
    let profile = profile.trim_end_matches(is_sep);
    if profile.is_empty() {
        return path.to_owned();
    }
    // Also match the verbatim form (`\\?\C:\Users\...`) of the same path.
    let (prefix, rest) = match path.strip_prefix(r"\\?\") {
        Some(rest) if !profile.starts_with(r"\\?\") => (r"\\?\", rest),
        _ => ("", path),
    };
    let n = profile.len();
    let matches = rest.len() >= n
        && rest.is_char_boundary(n)
        && rest[..n].eq_ignore_ascii_case(profile)
        && rest[n..].chars().next().is_none_or(is_sep);
    if matches {
        format!("{prefix}%USERPROFILE%{}", &rest[n..])
    } else {
        path.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn under_root_layout() {
        let p = AppPaths::under_root("C:/x");
        assert!(p.data_dir().ends_with("data"));
        assert!(p.config_dir().ends_with("config"));
        assert!(p.database_path().ends_with("2logit.db"));
        assert!(p.config_path().ends_with("config.toml"));
        assert!(p.log_dir().ends_with("logs"));
    }

    #[test]
    fn profile_prefix_is_redacted() {
        let p = r"C:\Users\Alice";
        assert_eq!(
            redact_prefix(r"C:\Users\Alice\AppData\Roaming\2LogIt\config.toml", p),
            r"%USERPROFILE%\AppData\Roaming\2LogIt\config.toml"
        );
        assert_eq!(redact_prefix(r"c:\users\ALICE\x", p), r"%USERPROFILE%\x");
        assert_eq!(redact_prefix(r"C:\Users\Alice", p), "%USERPROFILE%");
        assert_eq!(
            redact_prefix(r"C:\Users\Alice\x", r"C:\Users\Alice\"),
            r"%USERPROFILE%\x"
        );
        assert_eq!(
            redact_prefix(r"\\?\C:\Users\Alice\x", p),
            r"\\?\%USERPROFILE%\x"
        );
        // Only whole components, and only as a prefix.
        assert_eq!(redact_prefix(r"C:\Users\Alicia\x", p), r"C:\Users\Alicia\x");
        assert_eq!(
            redact_prefix(r"D:\C:\Users\Alice\x", p),
            r"D:\C:\Users\Alice\x"
        );
        assert_eq!(redact_prefix(r"C:\temp\x", p), r"C:\temp\x");
        assert_eq!(redact_prefix(r"C:\temp\x", ""), r"C:\temp\x");
    }

    #[test]
    fn redact_uses_the_real_profile() {
        let Some(profile) = non_empty_env("USERPROFILE") else {
            return;
        };
        let inside = PathBuf::from(&profile).join("AppData").join("x.log");
        let shown = redact_user_profile(&inside);
        assert!(shown.starts_with("%USERPROFILE%"), "{shown}");
        assert!(!shown.contains(&*profile.to_string_lossy()));
    }

    #[test]
    fn ensure_dirs_creates() {
        let tmp = tempfile::tempdir().unwrap();
        let p = AppPaths::under_root(tmp.path());
        p.ensure_dirs().unwrap();
        assert!(p.data_dir().is_dir());
        assert!(p.config_dir().is_dir());
    }
}
