//! Turning what the OS reports into media subjects (pure functions).
//!
//! * App identity: Windows media controls name the app by its
//!   `SourceAppUserModelId`: an executable file name (`Spotify.exe`), a
//!   packaged AUMID (`family!app`) or a browser's own id (`Chrome`,
//!   `MSEdge`, Firefox's `308046B0AF4A39CB`). It is mapped to the
//!   application subject key of Feature 3 (lowercase exe name or lowercase
//!   AUMID); anything path-like is reduced to its last component.
//! * Media type: `PlaybackType` when the app is not a browser (browsers
//!   report `Music` even for videos, observed with Chrome); otherwise
//!   heuristics (album -> music; known music apps -> music; else video).
//! * Names: video titles are parsed with [`twologit_core::media_name`]
//!   (offline): episodes become `tv_episode` subjects with their `tv_show`
//!   parent; movies (local players only) `movie`; everything else `video`.
//!   Music is `music_track` with its `artist` as parent.
//! * Keys are normalised names (lowercase, single spaces), never URLs or
//!   paths: every subject passes [`SubjectRef::validate`] or is dropped.

use twologit_core::media_name::{self, ParsedMedia};
use twologit_core::query::MediaType;
use twologit_core::{MetaKey, ProviderMetadata, SubjectKind, SubjectRef};

/// Longest name / key part kept (characters).
const MAX_NAME: usize = 200;

/// Local video players whose processes are watched for the file they were
/// opened with (lowercase executable names).
pub const LOCAL_PLAYERS: &[&str] = &[
    "mpc-hc.exe",
    "mpc-hc64.exe",
    "mpc-be.exe",
    "mpc-be64.exe",
    "vlc.exe",
    "potplayer.exe",
    "potplayer64.exe",
    "potplayermini.exe",
    "potplayermini64.exe",
    "mpv.exe",
    "mpvnet.exe",
    "smplayer.exe",
    "mpc-qt.exe",
    "wmplayer.exe",
    "kmplayer.exe",
    "kmplayer64x.exe",
    "gom.exe",
    "gomplayer.exe",
];

/// Players that have the MPC web interface (`variables.html`).
pub const MPC_PLAYERS: &[&str] = &["mpc-hc.exe", "mpc-hc64.exe", "mpc-be.exe", "mpc-be64.exe"];

/// Browsers (by application key). Their `PlaybackType` is not trusted.
pub const BROWSERS: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "arc.exe",
    "librewolf.exe",
    "waterfox.exe",
    "chromium.exe",
];

/// Apps that only play audio (by application key prefix or exact key).
const MUSIC_APPS: &[&str] = &[
    "spotify.exe",
    "spotifyab.spotifymusic_",
    "itunes.exe",
    "applemusic",
    "appleinc.applemusic",
    "foobar2000.exe",
    "musicbee.exe",
    "aimp.exe",
    "winamp.exe",
    "tidal.exe",
    "deezer",
    "amazon music.exe",
    "amazonmusic.exe",
];

/// Media-controls ids that are not executable names.
const KNOWN_IDS: &[(&str, &str)] = &[
    ("chrome", "chrome.exe"),
    ("msedge", "msedge.exe"),
    ("308046b0af4a39cb", "firefox.exe"),
    ("6f193ccc56814779", "firefox.exe"),
    ("brave", "brave.exe"),
    ("opera", "opera.exe"),
    ("vivaldi", "vivaldi.exe"),
    ("chromium", "chromium.exe"),
];

pub fn is_local_player(app_key: &str) -> bool {
    LOCAL_PLAYERS.contains(&app_key)
}

pub fn is_mpc(app_key: &str) -> bool {
    MPC_PLAYERS.contains(&app_key)
}

pub fn is_browser(app_key: &str) -> bool {
    BROWSERS.contains(&app_key)
}

/// The Spotify app (installer, Microsoft Store package or anything else
/// whose application key names Spotify; fail-closed). Its artwork is never
/// written to disk (Spotify's terms). Spotify's web player in a browser
/// cannot be told apart from other music sites.
pub fn is_spotify(app_key: &str) -> bool {
    app_key.to_lowercase().contains("spotify")
}

/// The release a music item plays under: the album as reported (cleaned),
/// the album artist only if the app reported one, and the track's artist
/// (both lowercase).
pub fn release_of(item: &MediaItem) -> twologit_core::cover::CoverRelease {
    let text = |k: MetaKey| match item.metadata.get(k) {
        Some(twologit_core::MetaValue::Text(t)) if !t.trim().is_empty() => Some(t.clone()),
        _ => None,
    };
    twologit_core::cover::CoverRelease {
        album: text(MetaKey::Album),
        album_artist: text(MetaKey::AlbumArtist).map(|a| a.to_lowercase()),
        artist: item
            .subject
            .parent
            .as_ref()
            .map(|p| p.canonical_key.clone()),
    }
}

/// The Stremio app (`stremio.exe`, `stremio-shell-ng.exe`, ...).
pub fn is_stremio(app_key: &str) -> bool {
    app_key.starts_with("stremio")
}

/// Two videos have the same title; a year at the end is ignored (only some
/// sources know it). Never true for music.
pub fn same_title(a: &MediaItem, b: &MediaItem) -> bool {
    fn title(item: &MediaItem) -> Option<&str> {
        let key = item.subject.canonical_key.as_str();
        let key = match item.subject.kind {
            SubjectKind::Movie => key.rsplit_once('|').map_or(key, |(title, _)| title),
            SubjectKind::Video | SubjectKind::TvEpisode => key,
            _ => return None,
        };
        let bare = key
            .strip_suffix(')')
            .and_then(|k| k.rsplit_once(" ("))
            .filter(|(_, year)| year.len() == 4 && year.bytes().all(|b| b.is_ascii_digit()))
            .map_or(key, |(title, _)| title);
        Some(bare)
    }
    title(a).is_some_and(|t| title(b) == Some(t))
}

fn is_music_app(app_key: &str) -> bool {
    MUSIC_APPS.iter().any(|m| app_key.starts_with(m))
}

/// The application key for a media-controls `SourceAppUserModelId`, or
/// `None` if nothing usable is left.
pub fn app_key(raw: &str) -> Option<String> {
    let raw = raw.trim().trim_matches('\0');
    if raw.is_empty() {
        return None;
    }
    let key = if raw.contains('!') && !raw.contains(['\\', '/']) {
        // A packaged app's AUMID, as Feature 3 keys UWP apps.
        raw.to_lowercase()
    } else {
        let last = raw.rsplit(['\\', '/']).next().unwrap_or(raw).to_lowercase();
        match KNOWN_IDS.iter().find(|(id, _)| *id == last) {
            Some((_, exe)) => (*exe).to_owned(),
            None => last,
        }
    };
    let ok = !key.is_empty()
        && key.chars().count() <= 256
        && !key.contains(['\\', '/', ':'])
        && SubjectRef::new(SubjectKind::Application, &key, &key)
            .validate()
            .is_ok();
    ok.then_some(key)
}

/// The kind of media a media-controls session reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReportedType {
    #[default]
    Unknown,
    Music,
    Video,
    Image,
}

/// What Windows' media controls report about one session's item (in memory).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionMedia {
    pub title: String,
    pub artist: String,
    pub album_title: String,
    pub album_artist: String,
    pub reported: ReportedType,
    pub track_number: Option<u32>,
    pub length_ms: Option<u64>,
}

/// A file a player plays (in memory only; never stored or logged).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedFile {
    /// Bare file name with extension.
    pub file_name: String,
    /// Up to two parent folder names, nearest first.
    pub parents: Vec<String>,
}

/// A classified media item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaItem {
    pub subject: SubjectRef,
    pub media_type: MediaType,
    /// Season / episode / year / track number / length (no app yet).
    pub metadata: ProviderMetadata,
}

impl MediaItem {
    /// Identity of the item (kind + key).
    pub fn id(&self) -> (SubjectKind, &str) {
        (self.subject.kind, self.subject.canonical_key.as_str())
    }

    pub fn display_name(&self) -> &str {
        &self.subject.detected_name
    }
}

/// Trim, drop control characters, collapse whitespace, cap the length.
fn clean(s: &str) -> String {
    let mut out = String::new();
    for word in s.split(|c: char| c.is_whitespace() || c.is_control()) {
        if word.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out.chars().take(MAX_NAME).collect()
}

fn norm(s: &str) -> String {
    clean(s).to_lowercase()
}

fn valid(subject: SubjectRef) -> Option<SubjectRef> {
    subject.validate().ok().map(|()| subject)
}

fn put(meta: &mut ProviderMetadata, key: MetaKey, value: Option<u64>) {
    if let Some(v) = value {
        let _ = meta.insert(key, v);
    }
}

pub(crate) fn video_item(title: &str, length_ms: Option<u64>) -> Option<MediaItem> {
    let name = clean(title);
    if name.is_empty() {
        return None;
    }
    let subject =
        valid(SubjectRef::new(SubjectKind::Video, norm(&name), name).with_category_hint("video"))?;
    let mut metadata = ProviderMetadata::new();
    put(&mut metadata, MetaKey::MediaLengthMs, length_ms);
    Some(MediaItem {
        subject,
        media_type: MediaType::Video,
        metadata,
    })
}

pub(crate) fn episode_item(
    show: &str,
    season: Option<u32>,
    episode: u32,
    episode_end: Option<u32>,
    year: Option<u16>,
    length_ms: Option<u64>,
) -> Option<MediaItem> {
    let show_name = clean(show);
    if show_name.is_empty() {
        return None;
    }
    let show_key = norm(&show_name);
    let code = match season {
        Some(s) => format!("S{s:02}E{episode:02}"),
        None => format!("E{episode:02}"),
    };
    let code = match episode_end.filter(|e| *e > episode) {
        Some(end) => format!("{code}-E{end:02}"),
        None => code,
    };
    let parent = SubjectRef::new(SubjectKind::TvShow, show_key.clone(), show_name.clone())
        .with_category_hint("video");
    let subject = valid(
        SubjectRef::new(
            SubjectKind::TvEpisode,
            format!("{show_key}|{}", code.to_lowercase()),
            format!("{show_name} {code}"),
        )
        .with_category_hint("video")
        .with_parent(parent),
    )?;
    let mut metadata = ProviderMetadata::new();
    put(&mut metadata, MetaKey::SeasonNumber, season.map(u64::from));
    put(
        &mut metadata,
        MetaKey::EpisodeNumber,
        Some(u64::from(episode)),
    );
    put(
        &mut metadata,
        MetaKey::EpisodeEndNumber,
        episode_end.filter(|e| *e > episode).map(u64::from),
    );
    put(&mut metadata, MetaKey::ReleaseYear, year.map(u64::from));
    put(&mut metadata, MetaKey::MediaLengthMs, length_ms);
    Some(MediaItem {
        subject,
        media_type: MediaType::Show,
        metadata,
    })
}

pub(crate) fn movie_item(
    title: &str,
    year: Option<u16>,
    length_ms: Option<u64>,
) -> Option<MediaItem> {
    let title = clean(title);
    if title.is_empty() {
        return None;
    }
    let (key, name) = match year {
        Some(y) => (format!("{}|{y}", norm(&title)), format!("{title} ({y})")),
        None => (norm(&title), title),
    };
    let subject =
        valid(SubjectRef::new(SubjectKind::Movie, key, name).with_category_hint("video"))?;
    let mut metadata = ProviderMetadata::new();
    put(&mut metadata, MetaKey::ReleaseYear, year.map(u64::from));
    put(&mut metadata, MetaKey::MediaLengthMs, length_ms);
    Some(MediaItem {
        subject,
        media_type: MediaType::Movie,
        metadata,
    })
}

pub(crate) fn music_item(
    title: &str,
    artist: &str,
    track_number: Option<u32>,
    length_ms: Option<u64>,
) -> Option<MediaItem> {
    let title = clean(title);
    if title.is_empty() {
        return None;
    }
    let artist = clean(artist);
    let mut subject = SubjectRef::new(
        SubjectKind::MusicTrack,
        format!("{}|{}", norm(&artist), norm(&title)),
        if artist.is_empty() {
            title.clone()
        } else {
            format!("{artist} - {title}")
        },
    )
    .with_category_hint("music");
    if !artist.is_empty() {
        subject = subject.with_parent(
            SubjectRef::new(SubjectKind::Artist, norm(&artist), artist.clone())
                .with_category_hint("music"),
        );
    }
    let subject = valid(subject)?;
    let mut metadata = ProviderMetadata::new();
    put(
        &mut metadata,
        MetaKey::TrackNumber,
        track_number.filter(|n| *n > 0).map(u64::from),
    );
    put(&mut metadata, MetaKey::MediaLengthMs, length_ms);
    Some(MediaItem {
        subject,
        media_type: MediaType::Music,
        metadata,
    })
}

/// A podcast episode (Feature 8a): `podcast_episode` `<show>|<episode>`
/// under its `podcast` `<show>`. The key equals the `music_track` key Windows'
/// media controls give the same episode playing in Spotify (artist = show),
/// so the import can recognise a live recording of it.
pub(crate) fn podcast_episode_item(show: &str, episode: &str) -> Option<MediaItem> {
    let episode = clean(episode);
    if episode.is_empty() {
        return None;
    }
    let show = clean(show);
    let mut subject = SubjectRef::new(
        SubjectKind::PodcastEpisode,
        format!("{}|{}", norm(&show), norm(&episode)),
        episode.clone(),
    )
    .with_category_hint("music");
    if !show.is_empty() {
        subject = subject.with_parent(
            SubjectRef::new(SubjectKind::Podcast, norm(&show), show.clone())
                .with_category_hint("music"),
        );
    }
    Some(MediaItem {
        subject: valid(subject)?,
        media_type: MediaType::Podcast,
        metadata: ProviderMetadata::new(),
    })
}

/// An audiobook (Feature 8a), keyed by its normalised title; the chapter
/// goes into the span's `chapter_title` metadata.
pub(crate) fn audiobook_item(title: &str, chapter: Option<&str>) -> Option<MediaItem> {
    let title = clean(title);
    if title.is_empty() {
        return None;
    }
    let subject = valid(
        SubjectRef::new(SubjectKind::Audiobook, norm(&title), title).with_category_hint("music"),
    )?;
    let mut metadata = ProviderMetadata::new();
    if let Some(chapter) = chapter.map(clean).filter(|c| !c.is_empty()) {
        let _ = metadata.insert(MetaKey::ChapterTitle, chapter);
    }
    Some(MediaItem {
        subject,
        media_type: MediaType::Audiobook,
        metadata,
    })
}

/// Trimmed, whitespace-collapsed, at most 200 characters (for metadata
/// values such as an album name).
pub(crate) fn clean_text(s: &str) -> String {
    clean(s)
}

/// A parsed video name; `allow_movie` = the name is a file name (local
/// players), where "title + year" really means a movie.
fn from_parsed(
    parsed: ParsedMedia,
    raw_title: &str,
    allow_movie: bool,
    length_ms: Option<u64>,
) -> Option<MediaItem> {
    match parsed {
        ParsedMedia::Episode {
            show,
            season,
            episode,
            episode_end,
            year,
        } => episode_item(&show, season, episode, episode_end, year, length_ms)
            .or_else(|| video_item(raw_title, length_ms)),
        ParsedMedia::Movie { title, year } if allow_movie => {
            movie_item(&title, year, length_ms).or_else(|| video_item(raw_title, length_ms))
        }
        ParsedMedia::Unknown { title } if allow_movie && !title.trim().is_empty() => {
            video_item(&title, length_ms)
        }
        _ => video_item(raw_title, length_ms),
    }
}

/// Classify what a media-controls session plays. `app` is its application
/// key. `None` when there is nothing usable (no title, an image, a name
/// that fails the privacy checks).
pub fn classify_session(media: &SessionMedia, app: Option<&str>) -> Option<MediaItem> {
    let title = clean(&media.title);
    if title.is_empty() || media.reported == ReportedType::Image {
        return None;
    }
    let browser = app.is_some_and(is_browser);
    let local_player = app.is_some_and(is_local_player);
    let artist = if clean(&media.artist).is_empty() {
        &media.album_artist
    } else {
        &media.artist
    };
    let music = match media.reported {
        _ if app.is_some_and(is_music_app) => true,
        // Only plays videos, but Windows is sometimes told otherwise.
        _ if app.is_some_and(is_stremio) => false,
        ReportedType::Music if !browser && !local_player => true,
        ReportedType::Video => false,
        // Browsers (and players / apps that do not say): music only with an
        // album (a music site); everything else is video.
        _ => !clean(&media.album_title).is_empty() && !clean(artist).is_empty(),
    };
    if music {
        let mut item = music_item(&title, artist, media.track_number, media.length_ms)?;
        let album = clean(&media.album_title);
        if !album.is_empty() {
            let _ = item.metadata.insert(MetaKey::Album, album);
            let album_artist = clean(&media.album_artist);
            if !album_artist.is_empty() {
                let _ = item.metadata.insert(MetaKey::AlbumArtist, album_artist);
            }
        }
        return Some(item);
    }
    // A title that is a video file name (a browser playing a local file, a
    // player reporting its file) is parsed like a file.
    if media_name::is_video_file(&title) && !title.contains(['\\', '/']) {
        let file = OpenedFile {
            file_name: title.clone(),
            parents: Vec::new(),
        };
        if let Some(mut item) = classify_file(&file) {
            if let Some(len) = media.length_ms {
                let _ = item.metadata.insert(MetaKey::MediaLengthMs, len);
            }
            return Some(item);
        }
    }
    let parsed = media_name::parse(&title, &[]);
    from_parsed(parsed, &title, local_player, media.length_ms)
}

/// Classify a file opened in a local player.
pub fn classify_file(file: &OpenedFile) -> Option<MediaItem> {
    if !media_name::is_video_file(&file.file_name) {
        return None;
    }
    let parents: Vec<&str> = file.parents.iter().map(String::as_str).take(2).collect();
    let parsed = media_name::parse(&file.file_name, &parents);
    // Fallback name: the file name without its extension.
    let stem = file
        .file_name
        .rsplit_once('.')
        .map_or(file.file_name.as_str(), |(s, _)| s);
    from_parsed(parsed, &stem.replace(['.', '_'], " "), true, None)
}

/// Split a path (in memory) into its file name and up to two parent folder
/// names, which the name parser may use as a show name. Folder names that
/// identify the user or a machine are never passed on (see
/// [`opened_file_from_path_with`]); the private names are this user's
/// `%USERNAME%` and the last component of `%USERPROFILE%`.
pub fn opened_file_from_path(path: &str) -> Option<OpenedFile> {
    let mut private: Vec<String> = Vec::new();
    if let Ok(user) = std::env::var("USERNAME") {
        private.push(user);
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        if let Some(last) = profile.rsplit(['\\', '/']).find(|p| !p.is_empty()) {
            private.push(last.to_owned());
        }
    }
    opened_file_from_path_with(path, &private)
}

/// [`opened_file_from_path`] with explicit private names. Parents are the
/// nearest folders, walking up and **stopping** at the first one that is:
/// a drive (`C:`), `Users` / `Documents and Settings` or the folder right
/// after it (a profile name), a name equal to one of `private`
/// (case-insensitive), or the host or share of a UNC path (`\\host\share`,
/// `\\?\UNC\host\share`). So a profile or NAS name never becomes a show.
pub fn opened_file_from_path_with(path: &str, private: &[String]) -> Option<OpenedFile> {
    let lower = path.to_ascii_lowercase();
    let (rest, unc) = if let Some(r) = lower.strip_prefix(r"\\?\unc\") {
        (&path[path.len() - r.len()..], true)
    } else if let Some(r) = lower.strip_prefix(r"\\?\").or(lower.strip_prefix(r"\\.\")) {
        (&path[path.len() - r.len()..], false)
    } else if lower.starts_with(r"\\") || lower.starts_with("//") {
        (&path[2..], true)
    } else {
        (path, false)
    };
    let mut parts: Vec<&str> = rest
        .split(['\\', '/'])
        .filter(|p| !p.is_empty() && *p != "." && *p != "..")
        .collect();
    let file_name = parts.pop()?;
    // Index of the first folder that may be a parent.
    let mut first = if unc { 2.min(parts.len()) } else { 0 };
    for (i, d) in parts.iter().enumerate() {
        let profile_root =
            d.eq_ignore_ascii_case("users") || d.eq_ignore_ascii_case("documents and settings");
        let is_private = private
            .iter()
            .any(|p| !p.trim().is_empty() && d.to_lowercase() == p.trim().to_lowercase());
        let drive = d.len() == 2 && d.ends_with(':');
        if profile_root {
            first = first.max(i + 2);
        } else if is_private || drive {
            first = first.max(i + 1);
        }
    }
    let parents = parts
        .get(first.min(parts.len())..)
        .unwrap_or_default()
        .iter()
        .rev()
        .take(2)
        .map(|d| (*d).to_owned())
        .collect();
    Some(OpenedFile {
        file_name: file_name.to_owned(),
        parents,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(title: &str, artist: &str, album: &str, reported: ReportedType) -> SessionMedia {
        SessionMedia {
            title: title.into(),
            artist: artist.into(),
            album_title: album.into(),
            reported,
            ..SessionMedia::default()
        }
    }

    #[test]
    fn app_ids_map_to_application_keys() {
        assert_eq!(app_key("Chrome").as_deref(), Some("chrome.exe"));
        assert_eq!(app_key("MSEdge").as_deref(), Some("msedge.exe"));
        assert_eq!(app_key("308046B0AF4A39CB").as_deref(), Some("firefox.exe"));
        assert_eq!(app_key("Spotify.exe").as_deref(), Some("spotify.exe"));
        assert_eq!(
            app_key("Microsoft.ZuneMusic_8wekyb3d8bbwe!Microsoft.ZuneMusic").as_deref(),
            Some("microsoft.zunemusic_8wekyb3d8bbwe!microsoft.zunemusic")
        );
        // A path is reduced to its file name, never kept.
        assert_eq!(
            app_key(r"C:\Program Files\VideoLAN\VLC\vlc.exe").as_deref(),
            Some("vlc.exe")
        );
        assert_eq!(app_key(""), None);
        assert_eq!(app_key("  "), None);
    }

    #[test]
    fn browsers_report_music_for_videos() {
        // Observed: Chrome reports PlaybackType Music for a local video file
        // and its file name as the title: parsed like a file.
        let item = classify_session(
            &session("Some.Movie.2019.1080p.mp4", "", "", ReportedType::Music),
            Some("chrome.exe"),
        )
        .unwrap();
        assert_eq!(item.media_type, MediaType::Movie);
        assert_eq!(item.subject.canonical_key, "some movie|2019");
        // An ordinary title with a year is not a movie in a browser.
        let item = classify_session(
            &session("Best Of 2019", "Channel", "", ReportedType::Video),
            Some("chrome.exe"),
        )
        .unwrap();
        assert_eq!(
            item.media_type,
            MediaType::Video,
            "no movies from browser titles"
        );
        // A music site sets an album.
        let item = classify_session(
            &session("Song", "Band", "Album", ReportedType::Music),
            Some("chrome.exe"),
        )
        .unwrap();
        assert_eq!(item.media_type, MediaType::Music);
        assert_eq!(item.subject.canonical_key, "band|song");
        assert_eq!(
            item.subject.parent.as_ref().unwrap().kind,
            SubjectKind::Artist
        );
        // A YouTube-like video: title + channel, no album -> video.
        let item = classify_session(
            &session("My Trip   Vlog", "Channel", "", ReportedType::Music),
            Some("firefox.exe"),
        )
        .unwrap();
        assert_eq!(item.media_type, MediaType::Video);
        assert_eq!(item.subject.detected_name, "My Trip Vlog");
        assert_eq!(item.subject.canonical_key, "my trip vlog");
    }

    #[test]
    fn episodes_from_titles_and_music_apps() {
        let item = classify_session(
            &session("The Show S02E05 1080p", "", "", ReportedType::Video),
            Some("microsoft.zunevideo_8wekyb3d8bbwe!microsoft.zunevideo"),
        )
        .unwrap();
        assert_eq!(item.media_type, MediaType::Show);
        assert_eq!(item.subject.kind, SubjectKind::TvEpisode);
        let show = item.subject.parent.as_ref().unwrap();
        assert_eq!(show.kind, SubjectKind::TvShow);
        assert_eq!(item.metadata.get(MetaKey::SeasonNumber), Some(&2u64.into()));
        assert_eq!(
            item.metadata.get(MetaKey::EpisodeNumber),
            Some(&5u64.into())
        );
        // Spotify is music whatever it reports.
        let item = classify_session(
            &session("Track", "Artist", "", ReportedType::Unknown),
            Some("spotify.exe"),
        )
        .unwrap();
        assert_eq!(item.media_type, MediaType::Music);
        // Nothing to record.
        assert!(classify_session(&session("", "x", "", ReportedType::Music), None).is_none());
        assert!(classify_session(&session("Pic", "", "", ReportedType::Image), None).is_none());
        // Privacy: a URL title is dropped, never stored.
        assert!(
            classify_session(
                &session("https://example.com/watch?v=1", "", "", ReportedType::Video),
                Some("chrome.exe")
            )
            .is_none()
        );
    }

    #[test]
    fn files_from_local_players() {
        let f =
            opened_file_from_path(r"D:\TV\Test Show\Season 1\Test.Show.S01E02.720p.mkv").unwrap();
        assert_eq!(f.file_name, "Test.Show.S01E02.720p.mkv");
        assert_eq!(f.parents, ["Season 1", "Test Show"]);
        let item = classify_file(&f).unwrap();
        assert_eq!(item.media_type, MediaType::Show);
        assert_eq!(
            item.subject.parent.as_ref().unwrap().canonical_key,
            "test show"
        );
        let f = opened_file_from_path(r"C:\Movies\Some.Movie.2019.1080p.mp4").unwrap();
        assert_eq!(f.parents, ["Movies"], "drive letters are not parents");
        let item = classify_file(&f).unwrap();
        assert_eq!(item.media_type, MediaType::Movie);
        assert_eq!(item.subject.canonical_key, "some movie|2019");
        assert_eq!(item.subject.detected_name, "Some Movie (2019)");
        // Not a video file.
        assert!(classify_file(&opened_file_from_path(r"C:\x\notes.txt").unwrap()).is_none());
        assert!(opened_file_from_path("").is_none());
    }

    #[test]
    fn profile_and_host_names_never_become_parents_or_shows() {
        let none: Vec<String> = Vec::new();
        let parents =
            |p: &str, private: &[String]| opened_file_from_path_with(p, private).unwrap().parents;
        // Users\<profile> and the folder right after Users are cut off.
        assert_eq!(
            parents(r"C:\Users\John\Videos\05 - Intro.mkv", &none),
            ["Videos"]
        );
        assert_eq!(
            parents(r"C:\Users\John\Downloads\05 - Intro.mkv", &none),
            ["Downloads"]
        );
        assert!(parents(r"C:\Users\John\Episode 3.mp4", &none).is_empty());
        assert!(parents(r"C:\Documents and Settings\John\x.S01E02.mkv", &none).is_empty());
        // The user's own name anywhere stops the walk.
        let me = vec!["John".to_owned()];
        assert_eq!(parents(r"D:\john\Videos\05 - Intro.mkv", &me), ["Videos"]);
        assert!(parents(r"D:\Media\JOHN\S01E02.mkv", &me).is_empty());
        // UNC host and share are dropped (also the \\?\UNC\ form).
        assert!(parents(r"\\NAS-JOHN\Media\S01E02.mkv", &none).is_empty());
        assert!(parents(r"\\?\UNC\NAS-JOHN\Media\S01E02.mkv", &none).is_empty());
        assert_eq!(
            parents(r"\\NAS-JOHN\Media\Show\Season 1\S01E02.mkv", &none),
            ["Season 1", "Show"]
        );
        assert_eq!(parents(r"\\?\D:\TV\Show\S01E02.mkv", &none), ["Show", "TV"]);
        // The parser then has no private folder to take a show name from.
        for (path, private) in [
            (r"C:\Users\John\Videos\05 - Intro.mkv", &none),
            (r"C:\Users\John\Downloads\05 - Intro.mkv", &none),
            (r"C:\Users\John\Episode 3.mp4", &none),
            (r"D:\John\Videos\05 - Intro.mkv", &me),
            (r"\\NAS-JOHN\Media\S01E02.mkv", &none),
        ] {
            let f = opened_file_from_path_with(path, private).unwrap();
            if let Some(item) = classify_file(&f) {
                let text = format!("{:?}", item.subject);
                assert!(!text.to_lowercase().contains("john"), "{path}: {text}");
            }
        }
    }

    #[test]
    fn player_lists() {
        assert!(is_local_player("vlc.exe"));
        assert!(is_local_player("mpc-hc64.exe"));
        assert!(!is_local_player("mediainfo.exe"));
        assert!(!is_local_player("chrome.exe"));
        assert!(is_mpc("mpc-be64.exe"));
        assert!(!is_mpc("vlc.exe"));
    }
}
