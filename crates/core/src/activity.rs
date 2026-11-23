//! The activity data model shared by providers, storage and IPC.
//!
//! * A **subject** is the tracked thing (an application, a website, a game, a
//!   track, ...), identified by `(SubjectKind, canonical_key)`.
//! * An **activity span** is one continuous stretch of exactly one
//!   [`ActivityKind`] on one subject, on one device, from one source.
//! * Totals are only ever summed within one kind. Background runtime of an
//!   application is *derived* (`app_running` minus `app_foreground`), never
//!   stored.
//!
//! All timestamps are UTC epoch milliseconds ([`UtcMillis`]); local time is
//! reconstructed from the stored UTC offset in minutes ([`TzOffsetMin`]).
//!
//! Every enum here maps to a fixed lowercase string, which is what the
//! database stores (guarded by `CHECK` constraints) and what goes over IPC.

use std::fmt;
use std::str::FromStr;

/// UTC epoch milliseconds.
pub type UtcMillis = i64;

/// Local time minus UTC, in minutes (e.g. `+60` for CET, `-300` for EST).
pub type TzOffsetMin = i16;

/// Valid UTC offsets: UTC-14:00 ..= UTC+14:00.
pub const TZ_OFFSET_RANGE: std::ops::RangeInclusive<TzOffsetMin> = -840..=840;

/// Upper bound for subject keys and names (characters).
pub const MAX_SUBJECT_TEXT: usize = 256;
/// Upper bound for a source id (bytes, ASCII).
pub const MAX_SOURCE_ID: usize = 64;
/// Upper bound for an external (import) id (characters).
pub const MAX_EXTERNAL_ID: usize = 256;

/// A string value that is not one of an enum's variants.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("'{value}' is not a valid {type_name}")]
pub struct UnknownVariant {
    pub type_name: &'static str,
    pub value: String,
}

macro_rules! string_enum {
    (
        $(#[$meta:meta])*
        $name:ident {
            $( $(#[$vmeta:meta])* $variant:ident => $text:literal ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord,
                 serde::Serialize, serde::Deserialize)]
        pub enum $name {
            $( $(#[$vmeta])* #[serde(rename = $text)] $variant ),+
        }

        impl $name {
            /// Every variant, in declaration order.
            pub const ALL: &'static [$name] = &[ $( $name::$variant ),+ ];

            /// The stored / wire string.
            pub const fn as_str(self) -> &'static str {
                match self { $( $name::$variant => $text ),+ }
            }
        }

        impl FromStr for $name {
            type Err = UnknownVariant;
            fn from_str(s: &str) -> Result<Self, UnknownVariant> {
                match s {
                    $( $text => Ok($name::$variant), )+
                    other => Err(UnknownVariant {
                        type_name: stringify!($name),
                        value: other.chars().take(64).collect(),
                    }),
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

string_enum! {
    /// What kind of activity a span records. Totals never mix kinds.
    ActivityKind {
        /// A process of the application exists.
        AppRunning => "app_running",
        /// The application owns the foreground window.
        AppForeground => "app_foreground",
        MediaPlayback => "media_playback",
        GameSession => "game_session",
        /// A website is the active tab of the foreground browser window.
        WebActive => "web_active",
        /// A website is open in some tab.
        WebOpen => "web_open",
        Custom => "custom",
    }
}

string_enum! {
    /// What a subject is.
    SubjectKind {
        Application => "application",
        Website => "website",
        Game => "game",
        MusicTrack => "music_track",
        MusicAlbum => "music_album",
        Artist => "artist",
        Movie => "movie",
        TvShow => "tv_show",
        TvEpisode => "tv_episode",
        Podcast => "podcast",
        PodcastEpisode => "podcast_episode",
        Audiobook => "audiobook",
        /// A video that is not a movie or an episode (e.g. an online video).
        Video => "video",
        Custom => "custom",
    }
}

string_enum! {
    /// How a span was obtained.
    TrackingMethod {
        /// Observed live on this device.
        Observed => "observed",
        /// Imported from an external service with exact times.
        ImportedExact => "imported_exact",
        /// Imported with estimated times (e.g. only a play count and a length).
        ImportedEstimated => "imported_estimated",
        /// Entered by the user.
        Manual => "manual",
    }
}

string_enum! {
    /// How much the start/end times can be trusted.
    Confidence {
        Exact => "exact",
        High => "high",
        Estimated => "estimated",
    }
}

string_enum! {
    /// Lifecycle of a span.
    SpanStatus {
        /// Still running; `end` is not known yet.
        Open => "open",
        /// Ended normally.
        Closed => "closed",
        /// Was open when the engine died; closed at its last checkpoint.
        Recovered => "recovered",
        /// Folded into another span (Feature 10).
        Merged => "merged",
    }
}

string_enum! {
    /// Why a span ended.
    EndReason {
        Exited => "exited",
        CrashRecovered => "crash_recovered",
        Sleep => "sleep",
        Shutdown => "shutdown",
        Idle => "idle",
        UserEdit => "user_edit",
        Superseded => "superseded",
        Imported => "imported",
        /// Playback paused.
        Paused => "paused",
        /// Playback stopped.
        Stopped => "stopped",
        /// The workstation was locked.
        Lock => "lock",
        Logoff => "logoff",
        /// Fast user switching moved to another session.
        UserSwitch => "user_switch",
    }
}

string_enum! {
    DeviceKind {
        Pc => "pc",
        Phone => "phone",
        Tablet => "tablet",
        Speaker => "speaker",
        Tv => "tv",
        Console => "console",
        Car => "car",
        /// A web client (e.g. a service's web player).
        Web => "web",
        Unknown => "unknown",
    }
}

string_enum! {
    SourceKind {
        /// Observes this device live (window tracking, media sessions, ...).
        LocalObserver => "local_observer",
        /// Imports history from an external service.
        ExternalImport => "external_import",
        Manual => "manual",
    }
}

/// A validated source id such as `windows.apps`, `spotify` or `manual`:
/// 1..=64 bytes of `[a-z0-9._-]`, starting with a letter.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct SourceId(String);

impl SourceId {
    pub fn new(id: impl Into<String>) -> Result<Self, ValidationError> {
        let id = id.into();
        let valid = !id.is_empty()
            && id.len() <= MAX_SOURCE_ID
            && id.as_bytes()[0].is_ascii_lowercase()
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b));
        if valid {
            Ok(Self(id))
        } else {
            Err(ValidationError::new(
                "source id",
                "must be 1-64 chars of [a-z0-9._-] starting with a letter",
            ))
        }
    }

    /// The built-in source for manual entries.
    pub fn manual() -> Self {
        Self("manual".to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> serde::Deserialize<'de> for SourceId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        SourceId::new(s).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for SourceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Input that breaks a data-model rule (bad key, privacy rule, range, ...).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid {what}: {reason}")]
pub struct ValidationError {
    pub what: &'static str,
    pub reason: String,
}

impl ValidationError {
    pub fn new(what: &'static str, reason: impl Into<String>) -> Self {
        Self {
            what,
            reason: reason.into(),
        }
    }
}

/// How a provider refers to a subject: the stable identity
/// `(kind, canonical_key)` plus the name it detected. Storage creates the
/// subject on first sight and keeps `detected_name` up to date.
///
/// Privacy rules enforced by [`SubjectRef::validate`]:
/// * `application` keys are executable *names* (`code.exe`), never paths;
/// * `website` keys are host names only (`www.example.com`), never URLs;
/// * no key or name may look like a URL or a file path (see
///   [`looks_like_url_or_path`]), and none may contain control characters.
///
/// These checks are heuristics: storage cannot tell a window title from a
/// product name. Providers must pass product names (from the executable's
/// version resource, the store, the media session), never window titles,
/// and should build references with the typed constructors
/// [`SubjectRef::application`] and [`SubjectRef::website`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubjectRef {
    pub kind: SubjectKind,
    pub canonical_key: String,
    pub detected_name: String,
    /// Built-in category key (e.g. `"games"`) applied when the subject is
    /// first created. Ignored if that category was deleted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category_hint: Option<String>,
    /// Parent subject (episode -> show, track -> album), linked on creation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<Box<SubjectRef>>,
}

impl SubjectRef {
    pub fn new(
        kind: SubjectKind,
        canonical_key: impl Into<String>,
        detected_name: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            canonical_key: canonical_key.into(),
            detected_name: detected_name.into(),
            category_hint: None,
            parent: None,
        }
    }

    /// An application, identified by its executable *file name* (lowercased,
    /// e.g. `Code.exe` -> `code.exe`) and named by its *product name* (e.g.
    /// "Visual Studio Code"). Never pass a window title as the product name.
    pub fn application(exe_name: &str, product_name: &str) -> Result<Self, ValidationError> {
        let subject = Self::new(
            SubjectKind::Application,
            exe_name.trim().to_lowercase(),
            product_name.trim(),
        );
        subject.validate()?;
        Ok(subject)
    }

    /// A website, identified and named by its host name only (lowercased,
    /// trailing dot removed). Pass the host, never the URL.
    pub fn website(host: &str) -> Result<Self, ValidationError> {
        let host = host.trim().trim_end_matches('.').to_lowercase();
        let subject = Self::new(SubjectKind::Website, host.clone(), host);
        subject.validate()?;
        Ok(subject)
    }

    pub fn with_category_hint(mut self, key: impl Into<String>) -> Self {
        self.category_hint = Some(key.into());
        self
    }

    pub fn with_parent(mut self, parent: SubjectRef) -> Self {
        self.parent = Some(Box::new(parent));
        self
    }

    /// Check the privacy and size rules (see the type docs), recursively for
    /// the parent (at most 4 levels).
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.validate_depth(0)
    }

    fn validate_depth(&self, depth: usize) -> Result<(), ValidationError> {
        if depth > 3 {
            return Err(ValidationError::new("subject", "parent chain is too deep"));
        }
        check_text("subject key", &self.canonical_key, MAX_SUBJECT_TEXT, false)?;
        check_text("subject name", &self.detected_name, MAX_SUBJECT_TEXT, true)?;
        let key = &self.canonical_key;
        match self.kind {
            SubjectKind::Application if key.contains(['\\', '/', ':']) => {
                return Err(ValidationError::new(
                    "subject key",
                    "an application key is an executable name, not a path",
                ));
            }
            SubjectKind::Website if !is_host_name(key) => {
                return Err(ValidationError::new(
                    "subject key",
                    "a website key is a lowercase host name, not a URL",
                ));
            }
            _ => {}
        }
        if let Some(hint) = &self.category_hint {
            check_text("category hint", hint, 64, false)?;
        }
        if let Some(parent) = &self.parent {
            parent.validate_depth(depth + 1)?;
        }
        Ok(())
    }
}

/// Non-empty (unless `allow_empty`), at most `max` characters, no control
/// characters, and nothing that looks like a URL or a file path.
pub(crate) fn check_text(
    what: &'static str,
    text: &str,
    max: usize,
    allow_empty: bool,
) -> Result<(), ValidationError> {
    if text.is_empty() && !allow_empty {
        return Err(ValidationError::new(what, "must not be empty"));
    }
    if text.chars().count() > max {
        return Err(ValidationError::new(
            what,
            format!("longer than {max} characters"),
        ));
    }
    if text.chars().any(char::is_control) {
        return Err(ValidationError::new(what, "contains control characters"));
    }
    if looks_like_url_or_path(text) {
        return Err(ValidationError::new(
            what,
            "looks like a URL or a file path, which are never stored",
        ));
    }
    Ok(())
}

/// Heuristic privacy guard. True for text containing:
/// * a URL scheme (`scheme://`), `mailto:x` or `data:x`;
/// * a URL without a scheme (`example.com/path`);
/// * a query string (`?key=` or `&key=`);
/// * a drive path (`C:\`, `C:/`), a UNC path (`\\server`), an environment
///   variable path (`%APPDATA%\`), a home path (`~/`, `~\`) or an absolute
///   Unix-style path with more than one component (`/home/x`).
pub fn looks_like_url_or_path(text: &str) -> bool {
    if text.contains("://")
        || text.starts_with("\\\\")
        || text.contains("~/")
        || text.contains("~\\")
    {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    for scheme in ["mailto:", "data:"] {
        let mut from = 0;
        while let Some(found) = lower[from..].find(scheme) {
            let i = from + found;
            let after = &lower[i + scheme.len()..];
            // At a word start and followed directly by content ("data:image/png").
            let word_start = i == 0 || !lower.as_bytes()[i - 1].is_ascii_alphanumeric();
            if word_start && after.chars().next().is_some_and(|c| !c.is_whitespace()) {
                return true;
            }
            from = i + scheme.len();
        }
    }
    let b = text.as_bytes();
    // `X:\` or `X:/` anywhere (a path embedded in a title).
    if b.windows(3)
        .any(|w| w[0].is_ascii_alphabetic() && w[1] == b':' && (w[2] == b'\\' || w[2] == b'/'))
    {
        return true;
    }
    if has_query_string(b) || has_env_var_path(b) {
        return true;
    }
    if text
        .split(|c: char| c.is_whitespace() || c == '(' || c == '"' || c == '\'')
        .any(host_with_path)
    {
        return true;
    }
    text.starts_with('/') && text[1..].contains('/')
}

/// `?name=` or `&name=` (a URL query string).
fn has_query_string(b: &[u8]) -> bool {
    b.iter().enumerate().any(|(i, &c)| {
        if c != b'?' && c != b'&' {
            return false;
        }
        let name_len = b[i + 1..]
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_' || **c == b'-')
            .count();
        name_len > 0 && b.get(i + 1 + name_len) == Some(&b'=')
    })
}

/// `%NAME%\` or `%NAME%/`.
fn has_env_var_path(b: &[u8]) -> bool {
    b.iter().enumerate().any(|(i, &c)| {
        if c != b'%' {
            return false;
        }
        let name_len = b[i + 1..]
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || **c == b'_')
            .count();
        name_len > 0
            && b.get(i + 1 + name_len) == Some(&b'%')
            && matches!(b.get(i + 2 + name_len), Some(b'\\' | b'/'))
    })
}

/// A word like `example.com/path`: a dotted host whose last label is
/// alphabetic (a TLD), followed by `/`.
fn host_with_path(word: &str) -> bool {
    let Some((host, _)) = word.split_once('/') else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    let Some((_, tld)) = host.rsplit_once('.') else {
        return false;
    };
    tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_lowercase()) && is_host_name(&host)
}

/// `[a-z0-9-]` labels separated by dots, at most 253 characters.
pub fn is_host_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Validate a UTC offset in minutes.
pub fn check_tz(offset: TzOffsetMin) -> Result<(), ValidationError> {
    if TZ_OFFSET_RANGE.contains(&offset) {
        Ok(())
    } else {
        Err(ValidationError::new(
            "time zone offset",
            format!("{offset} min is outside UTC-14:00..UTC+14:00"),
        ))
    }
}

/// A provider's handle for one span: the provider's source id plus a number
/// the provider assigns (unique among the spans it has open in this engine
/// run, e.g. a counter). Providers never see database ids.
#[derive(
    Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct SpanKey {
    pub source: SourceId,
    pub local: u64,
}

impl SpanKey {
    pub fn new(source: SourceId, local: u64) -> Self {
        Self { source, local }
    }
}

impl fmt::Display for SpanKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}#{}", self.source, self.local)
    }
}

/// Which device an imported span happened on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DeviceHint {
    /// This PC.
    Local,
    /// Another device; created on first sight.
    Other {
        /// Stable UUID of that device (e.g. derived from the service's device id).
        id: String,
        name: String,
        kind: DeviceKind,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enums_roundtrip_through_strings_and_serde() {
        fn check<T>(all: &[T])
        where
            T: Copy + fmt::Debug + PartialEq + FromStr + fmt::Display + serde::Serialize,
            <T as FromStr>::Err: fmt::Debug,
        {
            for v in all {
                let s = v.to_string();
                assert_eq!(s.parse::<T>().unwrap(), *v);
                assert_eq!(serde_json::to_string(v).unwrap(), format!("\"{s}\""));
            }
        }
        check(ActivityKind::ALL);
        check(SubjectKind::ALL);
        check(TrackingMethod::ALL);
        check(Confidence::ALL);
        check(SpanStatus::ALL);
        check(EndReason::ALL);
        check(DeviceKind::ALL);
        check(SourceKind::ALL);
        assert!("APP_RUNNING".parse::<ActivityKind>().is_err());
        assert_eq!(ActivityKind::AppForeground.as_str(), "app_foreground");
    }

    #[test]
    fn source_ids() {
        assert!(SourceId::new("windows.apps").is_ok());
        assert!(SourceId::new("spotify").is_ok());
        for bad in ["", "Spotify", "1abc", "a b", "a/b", &"a".repeat(65)] {
            assert!(SourceId::new(bad).is_err(), "{bad}");
        }
        assert!(serde_json::from_str::<SourceId>("\"Bad Id\"").is_err());
    }

    #[test]
    fn subject_privacy_rules() {
        let app = |k: &str, n: &str| SubjectRef::new(SubjectKind::Application, k, n);
        let web = |k: &str| SubjectRef::new(SubjectKind::Website, k, k);
        assert!(app("code.exe", "Visual Studio Code").validate().is_ok());
        assert!(app(r"C:\Program Files\x.exe", "x").validate().is_err());
        assert!(
            app("x.exe", r"report.docx - C:\Users\me\secret")
                .validate()
                .is_err()
        );
        assert!(app("x.exe", "line\nbreak").validate().is_err());
        assert!(app("", "x").validate().is_err());
        assert!(app("x.exe", &"n".repeat(257)).validate().is_err());
        assert!(web("www.example.com").validate().is_ok());
        assert!(web("https://example.com/path").validate().is_err());
        assert!(web("example.com/path").validate().is_err());
        assert!(web("Example.com").validate().is_err());
        let track = SubjectRef::new(SubjectKind::MusicTrack, "isrc:XX", "AC/DC live")
            .with_parent(SubjectRef::new(SubjectKind::MusicAlbum, "a", "https://x"));
        assert!(track.validate().is_err(), "parent is validated too");
    }

    #[test]
    fn path_and_url_heuristic() {
        for bad in [
            "http://x",
            "file:///c:/x",
            r"C:\x",
            "d:/x",
            r"\\srv\share",
            "/home/me",
            "example.com/private",
            "see www.example.co.uk/a",
            "search?q=secret",
            "page&id=5",
            r"%APPDATA%\x",
            "%USERPROFILE%/docs",
            "~/notes.txt",
            r"~\notes.txt",
            "mailto:me@example.com",
            "Mail MAILTO:x",
            "data:image/png;base64,AAAA",
        ] {
            assert!(looks_like_url_or_path(bad), "{bad}");
        }
        for ok in [
            "AC/DC",
            "Notepad",
            "1:2",
            "/r",
            "Song: Part 2",
            "Tom & Jerry",
            "What?",
            "Big data: an intro",
            "Node.js",
            "1.5/2 stars",
            "100% / 50%",
            "Q&A",
        ] {
            assert!(!looks_like_url_or_path(ok), "{ok}");
        }
    }

    #[test]
    fn typed_constructors() {
        let app = SubjectRef::application("Code.EXE", " Visual Studio Code ").unwrap();
        assert_eq!(app.kind, SubjectKind::Application);
        assert_eq!(app.canonical_key, "code.exe");
        assert_eq!(app.detected_name, "Visual Studio Code");
        assert!(SubjectRef::application(r"C:\x\code.exe", "Code").is_err());
        assert!(SubjectRef::application("code.exe", r"notes.txt - C:\Users\me").is_err());
        let web = SubjectRef::website("Docs.RS.").unwrap();
        assert_eq!(web.canonical_key, "docs.rs");
        assert_eq!(web.detected_name, "docs.rs");
        assert!(SubjectRef::website("https://docs.rs/x").is_err());
        assert!(SubjectRef::website("docs.rs/x").is_err());
    }

    #[test]
    fn tz_range() {
        assert!(check_tz(0).is_ok());
        assert!(check_tz(840).is_ok());
        assert!(check_tz(-840).is_ok());
        assert!(check_tz(841).is_err());
    }
}
