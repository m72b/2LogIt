//! Privacy-restricted provider metadata.
//!
//! Providers may attach a few facts to a span, but only from a fixed
//! allow-list of keys, each with a fixed value type and size limit. There is
//! deliberately no free-form key and no key for window titles, URLs or file
//! paths, and text values are rejected if they look like a URL or a path.
//! The same validation runs when metadata is parsed from JSON, so nothing
//! can reach the database without passing it.

use std::collections::BTreeMap;
use std::fmt;

use serde_json::Value;

use crate::activity::{ValidationError, check_text, is_host_name};

/// Maximum size of serialized metadata (bytes of JSON).
pub const MAX_METADATA_JSON: usize = 4096;

/// The value type a [`MetaKey`] accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaType {
    /// Plain text, max characters.
    Text(usize),
    /// A host name.
    Host,
    /// A non-negative integer.
    Count,
    Bool,
}

macro_rules! meta_keys {
    ( $( $(#[$m:meta])* $variant:ident => $text:literal : $ty:expr ),+ $(,)? ) => {
        /// The allow-listed metadata keys.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum MetaKey {
            $( $(#[$m])* $variant ),+
        }

        impl MetaKey {
            pub const ALL: &'static [MetaKey] = &[ $( MetaKey::$variant ),+ ];

            pub const fn as_str(self) -> &'static str {
                match self { $( MetaKey::$variant => $text ),+ }
            }

            fn value_type(self) -> MetaType {
                match self { $( MetaKey::$variant => $ty ),+ }
            }

            pub fn parse(s: &str) -> Option<MetaKey> {
                match s { $( $text => Some(MetaKey::$variant), )+ _ => None }
            }
        }
    };
}

meta_keys! {
    /// Executable file name (`code.exe`), never a path.
    ExeName => "exe_name": MetaType::Text(260),
    /// Packaged app user model id / package family name.
    AppId => "app_id": MetaType::Text(256),
    /// Publisher / company name from the version resource.
    Publisher => "publisher": MetaType::Text(128),
    ProductVersion => "product_version": MetaType::Text(64),
    /// Host name only, never a URL.
    Domain => "domain": MetaType::Host,
    /// Browser that showed a website (`msedge.exe`, `firefox`).
    Browser => "browser": MetaType::Text(64),
    /// Game platform (`steam`, `epic`, ...).
    Platform => "platform": MetaType::Text(32),
    /// Id of the item in its platform/store (Steam app id, Spotify id, ...).
    StoreId => "store_id": MetaType::Text(128),
    /// App that played media (session source app id).
    MediaApp => "media_app": MetaType::Text(256),
    /// Length of the media item.
    MediaLengthMs => "media_length_ms": MetaType::Count,
    TrackNumber => "track_number": MetaType::Count,
    SeasonNumber => "season_number": MetaType::Count,
    EpisodeNumber => "episode_number": MetaType::Count,
    /// Last episode of a multi-episode file (`S01E01-E02` -> 2).
    EpisodeEndNumber => "episode_end_number": MetaType::Count,
    ReleaseYear => "release_year": MetaType::Count,
    /// Device that played media on a media server (Jellyfin / Plex client
    /// name, e.g. "Living Room TV (Jellyfin Android TV)"); a label, never an
    /// address.
    MediaDevice => "media_device": MetaType::Text(100),
    /// Album of a music track (Feature 8a: Spotify history import).
    Album => "album": MetaType::Text(200),
    /// Artist credited on the album, which may differ from the track artist.
    AlbumArtist => "album_artist": MetaType::Text(200),
    /// Chapter of an audiobook (the audiobook is the subject).
    ChapterTitle => "chapter_title": MetaType::Text(200),
    /// Whether the window/app ran elevated.
    Elevated => "elevated": MetaType::Bool,
}

impl fmt::Display for MetaKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A metadata value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MetaValue {
    Text(String),
    Count(u64),
    Bool(bool),
}

impl From<&str> for MetaValue {
    fn from(s: &str) -> Self {
        MetaValue::Text(s.to_owned())
    }
}
impl From<String> for MetaValue {
    fn from(s: String) -> Self {
        MetaValue::Text(s)
    }
}
impl From<u64> for MetaValue {
    fn from(n: u64) -> Self {
        MetaValue::Count(n)
    }
}
impl From<bool> for MetaValue {
    fn from(b: bool) -> Self {
        MetaValue::Bool(b)
    }
}

/// Validated provider metadata (see the module docs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderMetadata {
    entries: BTreeMap<MetaKey, MetaValue>,
}

impl ProviderMetadata {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add or replace one entry after checking its type and content.
    pub fn insert(
        &mut self,
        key: MetaKey,
        value: impl Into<MetaValue>,
    ) -> Result<&mut Self, ValidationError> {
        let value = value.into();
        check_value(key, &value)?;
        let previous = self.entries.insert(key, value);
        if self.to_json_string().len() > MAX_METADATA_JSON {
            match previous {
                Some(p) => self.entries.insert(key, p),
                None => self.entries.remove(&key),
            };
            return Err(ValidationError::new(
                "provider metadata",
                format!("larger than {MAX_METADATA_JSON} bytes"),
            ));
        }
        Ok(self)
    }

    /// Builder form of [`ProviderMetadata::insert`].
    pub fn with(
        mut self,
        key: MetaKey,
        value: impl Into<MetaValue>,
    ) -> Result<Self, ValidationError> {
        self.insert(key, value)?;
        Ok(self)
    }

    pub fn get(&self, key: MetaKey) -> Option<&MetaValue> {
        self.entries.get(&key)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn to_json(&self) -> Value {
        let map = self
            .entries
            .iter()
            .map(|(k, v)| {
                let v = match v {
                    MetaValue::Text(s) => Value::String(s.clone()),
                    MetaValue::Count(n) => Value::from(*n),
                    MetaValue::Bool(b) => Value::Bool(*b),
                };
                (k.as_str().to_owned(), v)
            })
            .collect();
        Value::Object(map)
    }

    pub fn to_json_string(&self) -> String {
        self.to_json().to_string()
    }

    /// Parse and validate. Unknown keys, wrong value types, URLs, paths and
    /// oversized input are all rejected.
    pub fn from_json(value: &Value) -> Result<Self, ValidationError> {
        let Value::Object(map) = value else {
            return Err(ValidationError::new(
                "provider metadata",
                "must be a JSON object",
            ));
        };
        let mut meta = ProviderMetadata::new();
        for (k, v) in map {
            let key = MetaKey::parse(k).ok_or_else(|| {
                ValidationError::new(
                    "provider metadata",
                    format!(
                        "key '{}' is not allowed",
                        k.chars().take(64).collect::<String>()
                    ),
                )
            })?;
            let value = match v {
                Value::String(s) => MetaValue::Text(s.clone()),
                Value::Bool(b) => MetaValue::Bool(*b),
                Value::Number(n) => match n.as_u64() {
                    Some(n) => MetaValue::Count(n),
                    None => {
                        return Err(ValidationError::new(
                            "provider metadata",
                            format!("'{key}' must be a non-negative integer"),
                        ));
                    }
                },
                _ => {
                    return Err(ValidationError::new(
                        "provider metadata",
                        format!("'{key}' has an unsupported value type"),
                    ));
                }
            };
            meta.insert(key, value)?;
        }
        Ok(meta)
    }

    pub fn from_json_str(s: &str) -> Result<Self, ValidationError> {
        if s.len() > MAX_METADATA_JSON {
            return Err(ValidationError::new(
                "provider metadata",
                format!("larger than {MAX_METADATA_JSON} bytes"),
            ));
        }
        let value: Value = serde_json::from_str(s)
            .map_err(|_| ValidationError::new("provider metadata", "not valid JSON"))?;
        Self::from_json(&value)
    }
}

fn check_value(key: MetaKey, value: &MetaValue) -> Result<(), ValidationError> {
    let wrong_type = |expected: &str| {
        ValidationError::new("provider metadata", format!("'{key}' must be {expected}"))
    };
    match (key.value_type(), value) {
        (MetaType::Text(max), MetaValue::Text(s)) => {
            check_text("provider metadata value", s, max, false)?;
            if key == MetaKey::ExeName && s.contains(['\\', '/', ':']) {
                return Err(ValidationError::new(
                    "provider metadata",
                    "'exe_name' is a file name, not a path",
                ));
            }
            Ok(())
        }
        (MetaType::Text(_), _) => Err(wrong_type("text")),
        (MetaType::Host, MetaValue::Text(s)) if is_host_name(s) => Ok(()),
        (MetaType::Host, _) => Err(wrong_type("a lowercase host name")),
        (MetaType::Count, MetaValue::Count(n)) if *n <= i64::MAX as u64 => Ok(()),
        (MetaType::Count, _) => Err(wrong_type("a non-negative integer")),
        (MetaType::Bool, MetaValue::Bool(_)) => Ok(()),
        (MetaType::Bool, _) => Err(wrong_type("true or false")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn allowed_entries_roundtrip() {
        let meta = ProviderMetadata::new()
            .with(MetaKey::ExeName, "code.exe")
            .unwrap()
            .with(MetaKey::Domain, "www.example.com")
            .unwrap()
            .with(MetaKey::TrackNumber, 3u64)
            .unwrap()
            .with(MetaKey::Elevated, false)
            .unwrap();
        let json = meta.to_json_string();
        assert_eq!(ProviderMetadata::from_json_str(&json).unwrap(), meta);
        assert_eq!(meta.len(), 4);
    }

    #[test]
    fn disallowed_keys_and_types_are_rejected() {
        for bad in [
            json!({"window_title": "Secret.docx - Word"}),
            json!({"url": "https://example.com/private?q=1"}),
            json!({"path": "C:\\Users\\me\\x.txt"}),
            json!({"exe_name": 5}),
            json!({"track_number": -1}),
            json!({"track_number": 1.5}),
            json!({"track_number": "3"}),
            json!({"elevated": "yes"}),
            json!({"publisher": {"nested": true}}),
            json!({"publisher": ["a"]}),
            json!({"publisher": null}),
            json!(["exe_name", "x"]),
        ] {
            assert!(ProviderMetadata::from_json(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn paths_and_urls_are_rejected_in_text_values() {
        let mut m = ProviderMetadata::new();
        assert!(
            m.insert(MetaKey::ExeName, r"C:\Windows\notepad.exe")
                .is_err()
        );
        assert!(m.insert(MetaKey::ExeName, "bin/notepad").is_err());
        assert!(m.insert(MetaKey::Domain, "https://example.com").is_err());
        assert!(m.insert(MetaKey::Domain, "example.com/path").is_err());
        assert!(m.insert(MetaKey::Publisher, "see http://x.y").is_err());
        assert!(m.insert(MetaKey::StoreId, r"D:\games\x").is_err());
        assert!(m.insert(MetaKey::Publisher, "").is_err());
        assert!(m.insert(MetaKey::Publisher, "x".repeat(129)).is_err());
        assert!(m.insert(MetaKey::Elevated, 1u64).is_err());
        assert!(m.is_empty(), "failed inserts leave nothing behind");
    }

    #[test]
    fn size_cap() {
        assert!(ProviderMetadata::from_json_str(&"x".repeat(MAX_METADATA_JSON + 1)).is_err());
        assert!(ProviderMetadata::from_json_str("not json").is_err());
    }
}
