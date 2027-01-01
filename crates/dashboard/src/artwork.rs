use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;

use crate::pictures;

#[derive(PartialEq, Eq)]
enum ArtworkKey {
    Icon(String),
    Online {
        kind: String,
        name: String,
        artist: Option<String>,
        steam_id: Option<String>,
    },
}

static ARTWORK_CACHE: Mutex<VecDeque<(ArtworkKey, String)>> = Mutex::new(VecDeque::new());

fn cached_artwork(key: &ArtworkKey) -> Option<String> {
    let cache = ARTWORK_CACHE.lock().ok()?;
    cache
        .iter()
        .find_map(|(candidate, data)| (candidate == key).then(|| data.clone()))
}

const CACHE_MAX_ENTRIES: usize = 64;
const CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

/// Drop the oldest entries until one more of `incoming` bytes fits both bounds.
fn evict_for(cache: &mut VecDeque<(ArtworkKey, String)>, incoming: usize) {
    let mut total: usize = cache.iter().map(|(_, data)| data.len()).sum();
    while cache.len() >= CACHE_MAX_ENTRIES || total + incoming > CACHE_MAX_BYTES {
        let Some((_, old)) = cache.pop_front() else {
            break;
        };
        total -= old.len();
    }
}

fn cache_artwork(key: ArtworkKey, data: String) -> String {
    if data.len() <= CACHE_MAX_BYTES
        && let Ok(mut cache) = ARTWORK_CACHE.lock()
        && !cache.iter().any(|(candidate, _)| candidate == &key)
    {
        evict_for(&mut cache, data.len());
        cache.push_back((key, data.clone()));
    }
    data
}

#[tauri::command]
pub async fn running_app_icon(exe: String) -> Option<String> {
    let exe = exe.to_ascii_lowercase();
    if exe.len() > 260
        || !exe.ends_with(".exe")
        || exe.contains(['/', '\\', ':'])
        || exe.chars().any(char::is_control)
    {
        return None;
    }
    let key = ArtworkKey::Icon(exe.clone());
    if let Some(data) = cached_artwork(&key) {
        return Some(data);
    }
    let saved = pictures::load(pictures::Kind::Icon, &[&exe]).await;
    if let Some(saved) = saved.as_ref().filter(|saved| !saved.old) {
        return Some(cache_artwork(key, saved.data.clone()));
    }
    let program = exe.clone();
    let found = tauri::async_runtime::spawn_blocking(move || {
        let png = executable_icon(&running_executable_path(&program)?)?;
        Some(format!("data:image/png;base64,{}", STANDARD.encode(png)))
    })
    .await
    .ok()
    .flatten();
    if let Some(data) = &found {
        pictures::save(pictures::Kind::Icon, &[&exe], data, 0).await;
    }
    // A program that is not running keeps the icon it had.
    found
        .or(saved.map(|saved| saved.data))
        .map(|data| cache_artwork(key, data))
}

fn running_executable_path(exe: &str) -> Option<std::path::PathBuf> {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};
    use windows::{
        Win32::{
            Foundation::{CloseHandle, MAX_PATH},
            System::{
                Diagnostics::ToolHelp::{
                    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                    TH32CS_SNAPPROCESS,
                },
                Threading::{
                    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
                    QueryFullProcessImageNameW,
                },
            },
        },
        core::PWSTR,
    };

    // SAFETY: the initialized snapshot entry and path buffer outlive their calls.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut result = None;
        let mut current = Process32FirstW(snapshot, &mut entry).is_ok();
        while current {
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            if String::from_utf16_lossy(&entry.szExeFile[..end]).eq_ignore_ascii_case(exe)
                && let Ok(process) = OpenProcess(
                    PROCESS_QUERY_LIMITED_INFORMATION,
                    false,
                    entry.th32ProcessID,
                )
            {
                let mut path = [0; MAX_PATH as usize];
                let mut len = path.len() as u32;
                let queried = QueryFullProcessImageNameW(
                    process,
                    PROCESS_NAME_FORMAT(0),
                    PWSTR(path.as_mut_ptr()),
                    &mut len,
                );
                let _ = CloseHandle(process);
                if queried.is_ok() {
                    let path = std::path::PathBuf::from(OsString::from_wide(&path[..len as usize]));
                    if path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.eq_ignore_ascii_case(exe))
                    {
                        result = Some(path);
                        break;
                    }
                }
            }
            current = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
        result
    }
}

fn executable_icon(path: &std::path::Path) -> Option<Vec<u8>> {
    use std::{
        os::windows::{ffi::OsStrExt, fs::MetadataExt},
        ptr,
    };
    use windows::{
        Win32::{
            Graphics::Imaging::{
                CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA,
                IWICImagingFactory, WICBitmapEncoderNoCache,
            },
            Storage::FileSystem::{
                FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
                FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW,
            },
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
                CoUninitialize, STREAM_SEEK_END, STREAM_SEEK_SET,
            },
            UI::{
                Shell::{ExtractIconExW, SHCreateMemStream},
                WindowsAndMessaging::{DestroyIcon, HICON},
            },
        },
        core::PCWSTR,
    };
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let [drive, 58, 92, ..] = wide.as_slice() else {
        return None;
    };
    if !u8::try_from(*drive).is_ok_and(|drive| drive.is_ascii_alphabetic()) {
        return None;
    }
    let root = [*drive, 58, 92, 0];
    // SAFETY: NUL-terminated drive root. DRIVE_FIXED is 3.
    if unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } != 3 {
        return None;
    }
    // Check each component before following it, including cloud-file placeholders.
    let unsafe_attributes = FILE_ATTRIBUTE_REPARSE_POINT.0
        | FILE_ATTRIBUTE_OFFLINE.0
        | FILE_ATTRIBUTE_RECALL_ON_OPEN.0
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS.0;
    let mut component_path = std::path::PathBuf::from_iter(path.components().take(2));
    for component in path.components().skip(2) {
        component_path.push(component);
        let attributes = std::fs::symlink_metadata(&component_path)
            .ok()?
            .file_attributes();
        if attributes & unsafe_attributes != 0 {
            return None;
        }
    }

    // SAFETY: the path is NUL-terminated, icon and COM resources are released below.
    unsafe {
        let mut icon = HICON::default();
        if ExtractIconExW(PCWSTR(wide.as_ptr()), 0, Some(&mut icon), None, 1) != 1
            || icon.is_invalid()
        {
            return None;
        }
        let png = CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .ok()
            .and_then(|()| {
                let encoded = (|| {
                    let factory: IWICImagingFactory =
                        CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                            .ok()?;
                    let bitmap = factory.CreateBitmapFromHICON(icon).ok()?;
                    let stream = SHCreateMemStream(None)?;
                    let encoder = factory
                        .CreateEncoder(&GUID_ContainerFormatPng, ptr::null())
                        .ok()?;
                    encoder.Initialize(&stream, WICBitmapEncoderNoCache).ok()?;
                    let mut frame = None;
                    encoder.CreateNewFrame(&mut frame, ptr::null_mut()).ok()?;
                    let frame = frame?;
                    frame.Initialize(None).ok()?;
                    let mut format = GUID_WICPixelFormat32bppBGRA;
                    frame.SetPixelFormat(&mut format).ok()?;
                    frame.WriteSource(&bitmap, ptr::null()).ok()?;
                    frame.Commit().ok()?;
                    encoder.Commit().ok()?;
                    let mut len = 0;
                    stream.Seek(0, STREAM_SEEK_END, Some(&mut len)).ok()?;
                    if !(1..=256 * 1024).contains(&len) {
                        return None;
                    }
                    stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
                    let mut bytes = vec![0; len as usize];
                    let mut read = 0;
                    stream
                        .Read(bytes.as_mut_ptr().cast(), len as u32, Some(&mut read))
                        .ok()
                        .ok()?;
                    (read as u64 == len).then_some(bytes)
                })();
                CoUninitialize();
                encoded
            });
        let _ = DestroyIcon(icon);
        png
    }
}

#[tauri::command]
pub async fn game_lobby_cover(key: String) -> Option<String> {
    use std::{
        fs::{OpenOptions, symlink_metadata},
        io::Read,
        os::windows::fs::{MetadataExt, OpenOptionsExt},
    };
    use windows::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
    };

    if key.chars().count() > 256 {
        return None;
    }
    let files = twologit_ipc::Client::connect_current_user()
        .await
        .ok()?
        .gamelobby_cover_files(key)
        .await
        .ok()?;
    if files.is_empty() {
        return None;
    }
    tauri::async_runtime::spawn_blocking(move || {
        const MAX_BYTES: u64 = 5 * 1024 * 1024;
        let roaming = std::env::var_os("APPDATA").filter(|value| !value.is_empty())?;
        let root = std::path::PathBuf::from(roaming).join("app.gamelobby.desktop");
        let covers = root.join("covers");
        for dir in [&root, &covers] {
            let meta = symlink_metadata(dir).ok()?;
            if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
                return None;
            }
        }
        for name in files.into_iter().take(2) {
            if name.is_empty()
                || name == "."
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
                || name.contains("..")
            {
                continue;
            }
            let read = || -> Option<Vec<u8>> {
                let path = covers.join(name);
                if !symlink_metadata(&path).ok()?.is_file() {
                    return None;
                }
                let file = OpenOptions::new()
                    .read(true)
                    .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                    .open(path)
                    .ok()?;
                let meta = file.metadata().ok()?;
                if !meta.is_file()
                    || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
                    || meta.len() > MAX_BYTES
                {
                    return None;
                }
                let mut bytes = Vec::new();
                file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
                (bytes.len() as u64 <= MAX_BYTES).then_some(bytes)
            };
            let Some(bytes) = read() else {
                continue;
            };
            let mime = if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                "image/png"
            } else if bytes.starts_with(b"\xff\xd8\xff") {
                "image/jpeg"
            } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
                "image/webp"
            } else {
                continue;
            };
            return Some(format!("data:{mime};base64,{}", STANDARD.encode(bytes)));
        }
        None
    })
    .await
    .ok()
    .flatten()
}

fn normalized(value: &str) -> String {
    value
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn title_words(value: &str) -> Vec<String> {
    value
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// True when every word is edition noise ("2015 Remaster", "Deluxe Edition")
/// and at least one word is a real edition marker. Words that change the
/// recording ("Live", "Karaoke", "Remix") are never in these lists.
fn edition_only(words: &[String]) -> bool {
    const ANCHORS: [&str; 11] = [
        "remaster",
        "remastered",
        "remastering",
        "deluxe",
        "edition",
        "expanded",
        "anniversary",
        "mono",
        "stereo",
        "version",
        "bonus",
    ];
    const FILLER: [&str; 12] = [
        "the", "original", "album", "single", "track", "digital", "explicit", "super", "special",
        "limited", "complete", "and",
    ];
    words.iter().any(|w| ANCHORS.contains(&w.as_str()))
        && words.iter().all(|w| {
            ANCHORS.contains(&w.as_str())
                || FILLER.contains(&w.as_str())
                || w.starts_with(|c: char| c.is_ascii_digit())
        })
}

fn is_feature_word(word: &str) -> bool {
    matches!(word, "feat" | "ft" | "featuring")
}

/// Normalized credited names (whole and per credited artist) used to tell
/// "(with Someone)" from "(With Me)".
fn credited_names(artists: &[&str]) -> Vec<String> {
    artists
        .iter()
        .flat_map(|artist| std::iter::once(normalized(artist)).chain(artist_parts(artist)))
        .filter(|name| !name.is_empty())
        .collect()
}

/// True when `rest` is one credited artist or a list made only of them.
fn names_credited(rest: &str, credited: &[String]) -> bool {
    let whole = normalized(rest);
    !whole.is_empty()
        && (credited.contains(&whole)
            || artist_parts(rest)
                .iter()
                .all(|part| credited.contains(part)))
}

fn removable_group(inner: &str, credited: &[String]) -> bool {
    let words = title_words(inner);
    match words.first().map(String::as_str) {
        Some(word) if is_feature_word(word) => true,
        Some("with") => {
            let rest = inner.trim_start();
            let rest = rest.get(4..).unwrap_or_default();
            names_credited(rest, credited)
        }
        _ => edition_only(&words),
    }
}

/// Remove credits and edition noise from a title, keeping words that identify
/// a different recording. `credited` (see `credited_names`) lets "(with X)" and
/// a bare "feat. X" go only when X really is a credited artist.
fn clean_title(value: &str, credited: &[String]) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut stripped = String::new();
    let mut i = 0;
    while i < chars.len() {
        let close = match chars[i] {
            '(' => Some(')'),
            '[' => Some(']'),
            _ => None,
        };
        if let Some(close) = close
            && let Some(len) = chars[i + 1..].iter().position(|&c| c == close)
        {
            let inner: String = chars[i + 1..i + 1 + len].iter().collect();
            if removable_group(&inner, credited) {
                i += len + 2;
                stripped.push(' ');
                continue;
            }
        }
        stripped.push(chars[i]);
        i += 1;
    }
    let text = stripped.replace(" – ", " - ").replace(" — ", " - ");
    let mut kept = Vec::new();
    for (index, segment) in text.split(" - ").enumerate() {
        let words = title_words(segment);
        if index > 0
            && (edition_only(&words)
                || words.first().is_some_and(|w| is_feature_word(w))
                || matches!(words.as_slice(), [w] if w == "single" || w == "ep"))
        {
            continue;
        }
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        let cut = tokens.iter().enumerate().position(|(position, word)| {
            position > 0
                && is_feature_word(&word.trim_end_matches('.').to_lowercase())
                && names_credited(&tokens[position + 1..].join(" "), credited)
        });
        let segment = tokens[..cut.unwrap_or(tokens.len())].join(" ");
        if !segment.is_empty() {
            kept.push(segment);
        }
    }
    kept.join(" - ")
}

/// Comparison key: letters and digits of the cleaned title. A title made only
/// of removed words falls back to its own letters, never to an empty key.
fn core_title(value: &str, credited: &[String]) -> String {
    let core = normalized(&clean_title(value, credited));
    if core.is_empty() {
        normalized(value)
    } else {
        core
    }
}

/// `Some(0)` for an exact match, `Some(1)` for one that differs only by credits
/// or edition words, `None` otherwise.
fn title_rank(candidate: &str, wanted: &str, credited: &[String]) -> Option<u8> {
    let (exact_candidate, exact_wanted) = (normalized(candidate), normalized(wanted));
    if exact_candidate.is_empty() || exact_wanted.is_empty() {
        return None;
    }
    if exact_candidate == exact_wanted {
        Some(0)
    } else {
        (core_title(candidate, credited) == core_title(wanted, credited)).then_some(1)
    }
}

fn split_names(value: &str, separators: &[&str]) -> Vec<String> {
    let mut text = value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    for separator in separators {
        text = text.replace(separator, "\u{1}");
    }
    text.split('\u{1}')
        .map(normalized)
        .filter(|part| !part.is_empty())
        .collect()
}

/// Explicit credit markers: the names around them are separate artists.
const CREDIT_MARKERS: [&str; 8] = [
    " feat. ",
    " feat ",
    " ft. ",
    " ft ",
    " featuring ",
    " with ",
    " x ",
    ";",
];

/// Every separator, including the ones that also occur inside a single name
/// ("Earth, Wind & Fire", "Tyler, The Creator").
fn artist_parts(value: &str) -> Vec<String> {
    let mut separators = vec![" & ", " and ", " × ", " + ", ",", "،", "、"];
    separators.extend(CREDIT_MARKERS);
    split_names(value, &separators)
}

/// Equal artists, or one side is a credit-marker list (feat./ft./with/x/;)
/// naming the other, or both are the same list of names. A fragment of a
/// name never matches: "Earth" is not "Earth, Wind & Fire". Structured
/// provider credits are compared one by one by the caller.
fn artist_matches(candidate: &str, wanted: &str) -> bool {
    let (full_candidate, full_wanted) = (normalized(candidate), normalized(wanted));
    if full_candidate.is_empty() || full_wanted.is_empty() {
        return false;
    }
    if full_candidate == full_wanted {
        return true;
    }
    let (marked_candidate, marked_wanted) = (
        split_names(candidate, &CREDIT_MARKERS),
        split_names(wanted, &CREDIT_MARKERS),
    );
    if (marked_candidate.len() > 1 && marked_candidate.contains(&full_wanted))
        || (marked_wanted.len() > 1 && marked_wanted.contains(&full_candidate))
    {
        return true;
    }
    let (mut candidates, mut wanteds) = (artist_parts(candidate), artist_parts(wanted));
    candidates.sort();
    candidates.dedup();
    wanteds.sort();
    wanteds.dedup();
    candidates.len() > 1 && candidates == wanteds
}

/// Artists looked up in one Wikipedia request (five page names each, and the
/// API takes at most 50).
const ARTISTS_PER_REQUEST: usize = 10;
/// Artists one export may ask for.
const MAX_ARTISTS: usize = 40;

/// The Wikipedia pages an artist may have, most specific first, so "Queen"
/// finds the band rather than the title.
fn artist_page_names(name: &str) -> [String; 5] {
    [
        format!("{name} (band)"),
        format!("{name} (musician)"),
        format!("{name} (singer)"),
        format!("{name} (rapper)"),
        name.to_owned(),
    ]
}

/// Whether a page's short description is about someone who makes music.
fn describes_a_musician(description: &str) -> bool {
    const WORDS: [&str; 18] = [
        "musician",
        "band",
        "singer",
        "rapper",
        "composer",
        "songwriter",
        "duo",
        "trio",
        "vocalist",
        "guitarist",
        "pianist",
        "drummer",
        "dj",
        "orchestra",
        "choir",
        "producer",
        "supergroup",
        "instrumentalist",
    ];
    let description = description.to_lowercase();
    if [
        "music project",
        "music group",
        "musical group",
        "musical project",
        "musical ensemble",
    ]
    .iter()
    .any(|act| description.contains(act))
    {
        return true;
    }
    let is_work = [
        "album",
        "song",
        "single",
        "film",
        "soundtrack",
        "discography",
    ]
    .iter()
    .any(|work| {
        description
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w == *work)
    });
    !is_work
        && description
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| {
                WORDS
                    .iter()
                    .any(|w| word == *w || word.strip_suffix('s') == Some(w))
            })
}

/// Pick each artist's photo address from one Wikipedia answer.
fn wikipedia_artist_images(response: &Value, names: &[&str]) -> Vec<(String, String)> {
    let query = &response["query"];
    let resolve = |title: &str| {
        let mut title = title.to_owned();
        for list in ["normalized", "redirects"] {
            for entry in query[list].as_array().into_iter().flatten() {
                if entry["from"].as_str() == Some(title.as_str())
                    && let Some(to) = entry["to"].as_str()
                {
                    title = to.to_owned();
                }
            }
        }
        title
    };
    let pages = query["pages"].as_array();
    names
        .iter()
        .filter_map(|name| {
            let page = artist_page_names(name).iter().find_map(|title| {
                let title = resolve(title);
                pages.into_iter().flatten().find(|page| {
                    page["title"].as_str() == Some(title.as_str())
                        && page["description"]
                            .as_str()
                            .is_some_and(describes_a_musician)
                })
            })?;
            let url = page["thumbnail"]["source"].as_str()?;
            is_wikimedia_image(url).then(|| ((*name).to_owned(), url.to_owned()))
        })
        .collect()
}

/// Photo addresses for up to [`ARTISTS_PER_REQUEST`] artists in one request.
/// `None` when Wikipedia did not answer (offline, or too many requests).
async fn wikipedia_artists(
    client: &reqwest::Client,
    names: &[&str],
) -> Option<Vec<(String, String)>> {
    let titles = names
        .iter()
        .flat_map(|name| artist_page_names(name))
        .collect::<Vec<_>>()
        .join("|");
    let response = artwork_json(client.get("https://en.wikipedia.org/w/api.php").query(&[
        ("action", "query"),
        ("format", "json"),
        ("formatversion", "2"),
        ("redirects", "1"),
        ("prop", "pageimages|description"),
        ("piprop", "thumbnail"),
        ("pithumbsize", "500"),
        ("pilimit", "50"),
        ("titles", titles.as_str()),
    ]))
    .await?;
    response["query"]
        .is_object()
        .then(|| wikipedia_artist_images(&response, names))
}

/// Characters Wikipedia page names cannot contain.
fn valid_artist_name(name: &str) -> bool {
    valid_artwork_name(name) && !name.contains(['|', '#', '<', '>', '[', ']', '{', '}'])
}

/// Artists asked from Deezer at the same time, well under its request limit.
const DEEZER_AT_ONCE: usize = 2;

/// A Deezer picture address, unless it is the blank placeholder.
fn deezer_picture(value: &Value) -> Option<String> {
    const BLANK: &str = "d41d8cd98f00b204e9800998ecf8427e";
    value
        .as_str()
        .filter(|url| !url.contains("/artist//") && !url.contains("/cover//"))
        .filter(|url| !url.contains(BLANK) && approved_image_url(url).is_some())
        .map(str::to_owned)
}

/// The photo of the artist with exactly this name. When several share it, the
/// one with the most fans wins; Deezer's blank placeholder is not a photo.
fn deezer_artist_image(response: &Value, name: &str) -> Option<String> {
    let artist = response["data"]
        .as_array()?
        .iter()
        .filter(|artist| {
            artist["name"]
                .as_str()
                .is_some_and(|found| same_artwork_name(found, name))
        })
        .max_by_key(|artist| artist["nb_fan"].as_u64().unwrap_or(0))?;
    deezer_picture(&artist["picture_big"])
}

/// An artist's photo from Deezer as a data URI. The outer `None` means Deezer
/// did not answer, the inner one that it has no photo for this name.
async fn deezer_artist_photo(client: &reqwest::Client, name: &str) -> Option<Option<String>> {
    let response = artwork_json(
        client
            .get("https://api.deezer.com/search/artist")
            .query(&[("q", name), ("limit", "10")]),
    )
    .await?;
    // Errors such as a reached request limit also arrive with status 200.
    response["data"].as_array()?;
    match deezer_artist_image(&response, name) {
        Some(url) => fetch_online_image(client, &url).await.map(Some),
        None => Some(None),
    }
}

/// The album cover of the best matching song: exact titles before others.
fn deezer_song_image(response: &Value, title: &str, artist: &str) -> Option<String> {
    response["data"]
        .as_array()?
        .iter()
        .filter_map(|song| {
            let name = song["artist"]["name"].as_str()?;
            if !artist_matches(name, artist) {
                return None;
            }
            let rank = title_rank(
                song["title"].as_str()?,
                title,
                &credited_names(&[name, artist]),
            )?;
            Some((rank, deezer_picture(&song["album"]["cover_big"])?))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, url)| url)
}

async fn deezer_song_cover(client: &reqwest::Client, title: &str, artist: &str) -> Option<String> {
    let quoted = |text: &str| text.replace('"', " ");
    let query = format!("artist:\"{}\" track:\"{}\"", quoted(artist), quoted(title));
    let response = artwork_json(
        client
            .get("https://api.deezer.com/search/track")
            .query(&[("q", query.as_str()), ("limit", "10")]),
    )
    .await?;
    fetch_online_image(client, &deezer_song_image(&response, title, artist)?).await
}

/// Images offered for one artist: photos first, then album covers.
const MAX_ARTIST_PHOTOS: usize = 3;
const MAX_ARTIST_ALBUMS: usize = 8;

#[derive(Debug, PartialEq, serde::Serialize)]
pub struct ArtistImage {
    /// What the picture is, e.g. "Photo · Deezer".
    label: String,
    /// Data URI.
    image: String,
}

/// Artists with exactly this name that have a photo, most fans first, as
/// (Deezer id, photo address).
fn deezer_same_name(response: &Value, name: &str) -> Vec<(u64, String)> {
    let mut artists: Vec<&Value> = response["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|artist| {
            artist["name"]
                .as_str()
                .is_some_and(|found| same_artwork_name(found, name))
        })
        .collect();
    artists.sort_by_key(|artist| std::cmp::Reverse(artist["nb_fan"].as_u64().unwrap_or(0)));
    artists
        .into_iter()
        .filter_map(|artist| {
            Some((
                artist["id"].as_u64()?,
                deezer_picture(&artist["picture_big"])?,
            ))
        })
        .collect()
}

/// Different albums from a Deezer list, as (title, cover address).
fn deezer_albums(response: &Value) -> Vec<(String, String)> {
    let mut albums: Vec<(String, String)> = Vec::new();
    for album in response["data"].as_array().into_iter().flatten() {
        let (Some(title), Some(cover)) =
            (album["title"].as_str(), deezer_picture(&album["cover_big"]))
        else {
            continue;
        };
        if !albums
            .iter()
            .any(|(known, url)| same_artwork_name(known, title) || *url == cover)
        {
            albums.push((title.to_owned(), cover));
        }
    }
    albums
}

/// Pictures the user can choose from for one artist: photos of every Deezer
/// artist with this name, the Wikipedia photo, and covers of the best known
/// one's albums.
#[tauri::command]
pub async fn calendar_artist_choices(name: String) -> Vec<ArtistImage> {
    let name = name.trim();
    let mut choices = Vec::new();
    let Some(client) = artwork_client().filter(|_| valid_artwork_name(name)) else {
        return choices;
    };
    let mut wanted: Vec<(String, String)> = Vec::new();
    let search = artwork_json(
        client
            .get("https://api.deezer.com/search/artist")
            .query(&[("q", name), ("limit", "10")]),
    )
    .await
    .unwrap_or_default();
    let artists = deezer_same_name(&search, name);
    for (_, url) in artists.iter().take(MAX_ARTIST_PHOTOS) {
        wanted.push(("Photo · Deezer".to_owned(), url.clone()));
    }
    if valid_artist_name(name)
        && let Some((_, url)) = wikipedia_artists(client, &[name])
            .await
            .unwrap_or_default()
            .pop()
    {
        wanted.push(("Photo · Wikipedia".to_owned(), url));
    }
    if let Some((id, _)) = artists.first() {
        let albums = artwork_json(
            client
                .get(format!("https://api.deezer.com/artist/{id}/albums"))
                .query(&[("limit", "50")]),
        )
        .await
        .unwrap_or_default();
        for (title, url) in deezer_albums(&albums).into_iter().take(MAX_ARTIST_ALBUMS) {
            wanted.push((format!("{title} · Deezer"), url));
        }
    }
    for (label, url) in wanted {
        if let Some(image) = fetch_online_image(client, &url).await {
            choices.push(ArtistImage { label, image });
        }
    }
    choices
}

/// The poster id of the film or show with exactly this name (and year, when
/// known) in Cinemeta, Stremio's public catalogue. Its best known match is first.
fn cinemeta_id(response: &Value, title: &str, year: Option<&str>) -> Option<String> {
    response["metas"]
        .as_array()?
        .iter()
        .find(|item| {
            item["name"]
                .as_str()
                .is_some_and(|name| same_artwork_name(name, title))
                && year.is_none_or(|year| {
                    item["releaseInfo"]
                        .as_str()
                        .is_some_and(|released| released.starts_with(year))
                })
        })
        .and_then(|item| item["imdb_id"].as_str().or_else(|| item["id"].as_str()))
        .filter(|id| id.strip_prefix("tt").is_some_and(valid_numeric_id))
        .map(str::to_owned)
}

/// A film's or show's picture from MetaHub: `poster/small` or `background/medium`.
async fn cinemeta_picture(
    client: &reqwest::Client,
    kind: &str,
    name: &str,
    picture: &str,
) -> Option<String> {
    let (title, year) = match title_and_year(name) {
        Some((title, year)) => (title.trim(), Some(year)),
        None => (name, None),
    };
    let mut url = reqwest::Url::parse("https://v3-cinemeta.strem.io/catalog").ok()?;
    url.path_segments_mut().ok()?.extend([
        if kind == "movie" { "movie" } else { "series" },
        "top",
        &format!("search={title}.json"),
    ]);
    let id = cinemeta_id(&artwork_json(client.get(url)).await?, title, year)?;
    fetch_online_image(
        client,
        &format!("https://images.metahub.space/{picture}/{id}/img"),
    )
    .await
}

fn artist_photo_key(name: &str) -> ArtworkKey {
    ArtworkKey::Online {
        kind: "artist".into(),
        name: name.to_owned(),
        artist: None,
        steam_id: None,
    }
}

#[derive(serde::Serialize)]
pub struct ArtistPhotos {
    /// Artist name as asked, and its photo as a data URI.
    photos: std::collections::HashMap<String, String>,
    /// A service did not answer for some artists: worth trying again later.
    busy: bool,
}

/// Photos for the artists of an export: Deezer first, then Wikipedia for the
/// rest. Wikipedia is asked for ten artists per request, because it refuses
/// clients that ask for them one by one.
#[tauri::command]
pub async fn calendar_artist_photos(names: Vec<String>) -> ArtistPhotos {
    let mut result = ArtistPhotos {
        photos: std::collections::HashMap::new(),
        busy: false,
    };
    let mut wanted: Vec<&str> = Vec::new();
    let mut unanswered: Vec<String> = Vec::new();
    for name in names.iter().take(MAX_ARTISTS) {
        let trimmed = name.trim();
        if let Some(data) = cached_artwork(&artist_photo_key(trimmed)) {
            result.photos.insert(trimmed.to_owned(), data);
        } else if valid_artwork_name(trimmed) && !wanted.contains(&trimmed) {
            wanted.push(trimmed);
        }
    }
    let Some(client) = artwork_client() else {
        return result;
    };
    for group in wanted.chunks(DEEZER_AT_ONCE) {
        let mut lookups = tokio::task::JoinSet::new();
        for name in group {
            let name = (*name).to_owned();
            lookups.spawn(async move {
                let photo = deezer_artist_photo(client, &name).await;
                (name, photo)
            });
        }
        while let Some(lookup) = lookups.join_next().await {
            match lookup {
                Ok((name, Some(Some(data)))) => {
                    let data = cache_artwork(artist_photo_key(&name), data);
                    result.photos.insert(name, data);
                }
                Ok((_, Some(None))) => {}
                Ok((name, None)) => unanswered.push(name),
                Err(_) => {}
            }
        }
    }
    wanted.retain(|name| !result.photos.contains_key(*name) && valid_artist_name(name));
    for group in wanted.chunks(ARTISTS_PER_REQUEST) {
        let Some(found) = wikipedia_artists(client, group).await else {
            result.busy = true;
            break;
        };
        for (name, url) in found {
            if let Some(data) = fetch_online_image(client, &url).await {
                let data = cache_artwork(artist_photo_key(&name), data);
                result.photos.insert(name, data);
            }
        }
    }
    result.busy |= unanswered
        .iter()
        .any(|name| !result.photos.contains_key(name));
    result
}

async fn wikidata_artwork(
    client: &reqwest::Client,
    kind: &str,
    query: &str,
    year: Option<&str>,
) -> Option<String> {
    let search = artwork_json(client.get("https://www.wikidata.org/w/api.php").query(&[
        ("action", "wbsearchentities"),
        ("search", query),
        ("language", "en"),
        ("format", "json"),
        ("limit", "10"),
    ]))
    .await?;
    let terms: &[&str] = match kind {
        "game" => &["video game", "videogame"],
        "movie" => &["film", "movie"],
        "show" => &["television", "tv series"],
        "artist" => &[
            "musician",
            "band",
            "singer",
            "musical group",
            "rapper",
            "composer",
            "singer-songwriter",
            "music duo",
        ],
        "app" => &["software", "application", "web browser"],
        "website" => &["website", "web service"],
        _ => return None,
    };
    let mut candidates = search.get("search")?.as_array()?.iter().filter(|item| {
        let label = item["label"].as_str().unwrap_or("");
        let description = item["description"].as_str().unwrap_or("").to_lowercase();
        same_artwork_name(label, query)
            && terms.iter().any(|term| description.contains(term))
            && year.is_none_or(|y| {
                description
                    .split(|c: char| !c.is_ascii_digit())
                    .any(|part| part == y)
            })
    });
    let id = candidates.next()?["id"].as_str()?;
    if candidates.next().is_some() || !id.strip_prefix('Q').is_some_and(valid_numeric_id) {
        return None;
    }
    let entity = artwork_json(client.get("https://www.wikidata.org/w/api.php").query(&[
        ("action", "wbgetentities"),
        ("ids", id),
        ("props", "claims"),
        ("format", "json"),
    ]))
    .await?;
    let claims = &entity["entities"][id]["claims"];
    if kind == "movie" {
        let imdb = claims["P345"]
            .as_array()?
            .iter()
            .filter(|claim| claim["rank"] != "deprecated")
            .filter_map(|claim| claim["mainsnak"]["datavalue"]["value"].as_str())
            .find(|id| {
                id.strip_prefix("tt").is_some_and(|digits| {
                    !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit())
                })
            })?;
        return Some(format!(
            "https://images.metahub.space/poster/small/{imdb}/img"
        ));
    }
    let properties = if matches!(kind, "app" | "website") {
        ["P154", "P18"]
    } else {
        ["P18", "P154"]
    };
    for property in properties {
        if kind == "artist" && property != "P18" {
            continue;
        }
        let Some(filename) = claims[property].as_array().and_then(|values| {
            values
                .iter()
                .find_map(|v| v["mainsnak"]["datavalue"]["value"].as_str())
        }) else {
            continue;
        };
        let title = format!("File:{filename}");
        let response = artwork_json(client.get("https://commons.wikimedia.org/w/api.php").query(
            &[
                ("action", "query"),
                ("titles", title.as_str()),
                ("prop", "imageinfo"),
                ("iiprop", "url"),
                ("iiurlwidth", "600"),
                ("format", "json"),
            ],
        ))
        .await?;
        let pages = response["query"]["pages"].as_object()?;
        if let Some(url) = pages.values().find_map(|page| {
            page["imageinfo"][0]["thumburl"]
                .as_str()
                .or_else(|| page["imageinfo"][0]["url"].as_str())
        }) {
            if is_wikimedia_image(url) {
                return Some(url.to_owned());
            }
        }
    }
    None
}

/// Online covers were turned off: drop the pictures that came from there.
#[tauri::command]
pub async fn forget_pictures() {
    if let Ok(mut cache) = ARTWORK_CACHE.lock() {
        cache.retain(|(key, _)| matches!(key, ArtworkKey::Icon(_)));
    }
    pictures::forget_online().await;
}

/// A cover: from memory, then from this PC, then online. `saved_only` stops
/// before the last step.
#[tauri::command]
pub async fn find_artwork(
    kind: String,
    name: String,
    artist: Option<String>,
    steam_id: Option<String>,
    saved_only: Option<bool>,
) -> Option<String> {
    let name = name.trim();
    if !valid_artwork_name(name)
        || !matches!(
            kind.as_str(),
            "music"
                | "game"
                | "movie"
                | "show"
                | "movie_banner"
                | "show_banner"
                | "app"
                | "website"
                | "artist"
        )
    {
        return None;
    }
    let artist = artist
        .as_deref()
        .map(str::trim)
        .filter(|value| valid_artwork_name(value));
    let steam_id = steam_id.as_deref().filter(|id| valid_numeric_id(id));
    let key = ArtworkKey::Online {
        kind: kind.clone(),
        name: name.to_owned(),
        artist: artist.map(str::to_owned),
        steam_id: steam_id.map(str::to_owned),
    };
    if let Some(data) = cached_artwork(&key) {
        return Some(data);
    }
    let file = [
        kind.as_str(),
        name,
        artist.unwrap_or_default(),
        steam_id.unwrap_or_default(),
    ];
    if let Some(saved) = pictures::load(pictures::Kind::Online, &file).await {
        if saved.old {
            let file = file.map(str::to_owned);
            tauri::async_runtime::spawn(async move {
                // One at a time: nobody is waiting for these.
                static ONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
                let _one = ONE.lock().await;
                fetch_artwork([&file[0], &file[1], &file[2], &file[3]]).await;
            });
        }
        return Some(cache_artwork(key, saved.data));
    }
    if saved_only == Some(true) {
        return None;
    }
    Some(cache_artwork(key, fetch_artwork(file).await?))
}

/// Look a cover up online and keep it on this PC. An empty artist or Steam id
/// means there is none.
async fn fetch_artwork(file: [&str; 4]) -> Option<String> {
    let [kind, name, artist, steam_id] = file;
    let artist = Some(artist).filter(|value| !value.is_empty());
    let steam_id = Some(steam_id).filter(|value| !value.is_empty());
    let since = pictures::forgotten();
    let client = artwork_client()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    let data = tokio::time::timeout(Duration::from_secs(10), async {
        match kind {
            "movie_banner" => cinemeta_picture(client, "movie", name, "background/medium").await,
            "show_banner" => cinemeta_picture(client, "show", name, "background/medium").await,
            "music" => {
                if let Some(data) = deezer_song_cover(client, name, artist?).await {
                    return Some(data);
                }
                let url =
                    apple_artwork(client, "song", name, Some(artist?), None, deadline).await?;
                fetch_online_image(client, &url).await
            }
            "game" if steam_id.is_some() => steam_cover(client, steam_id?).await,
            "game" | "movie" | "show" => {
                // Most recorded names have no year, so the catalogues that
                // find a title by its exact name come first.
                if kind == "game" {
                    if let Some(id) = steam_game_id(client, name).await
                        && let Some(data) = steam_cover(client, &id).await
                    {
                        return Some(data);
                    }
                } else if let Some(data) =
                    cinemeta_picture(client, kind, name, "poster/small").await
                {
                    return Some(data);
                }
                let (title, year) = title_and_year(name)?;
                if let Some(url) = wikidata_artwork(client, kind, title, Some(year)).await
                    && let Some(data) = fetch_online_image(client, &url).await
                {
                    return Some(data);
                }
                let entity = match kind {
                    "movie" => "movie",
                    "show" => "tvSeason",
                    _ => return None,
                };
                let url = apple_artwork(client, entity, title, None, Some(year), deadline).await?;
                fetch_online_image(client, &url).await
            }
            "app" | "website" | "artist" => {
                if kind == "artist"
                    && let Some(Some(data)) = deezer_artist_photo(client, name).await
                {
                    return Some(data);
                }
                if kind == "artist"
                    && valid_artist_name(name)
                    && let Some((_, url)) = wikipedia_artists(client, &[name])
                        .await
                        .unwrap_or_default()
                        .pop()
                    && let Some(data) = fetch_online_image(client, &url).await
                {
                    return Some(data);
                }
                let url = wikidata_artwork(client, kind, name, None).await?;
                fetch_online_image(client, &url).await
            }
            _ => None,
        }
    })
    .await
    .ok()??;
    pictures::save(pictures::Kind::Online, &file, &data, since).await;
    Some(data)
}

fn valid_artwork_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= 200 && !name.chars().any(char::is_control)
}

fn same_artwork_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

fn valid_numeric_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16 && value.bytes().all(|byte| byte.is_ascii_digit())
}

fn title_and_year(name: &str) -> Option<(&str, &str)> {
    name.strip_suffix(')')?
        .rsplit_once(" (")
        .filter(|(title, year)| {
            valid_artwork_name(title.trim()) && year.len() == 4 && valid_numeric_id(year)
        })
}

pub(crate) fn artwork_client() -> Option<&'static reqwest::Client> {
    static CLIENT: std::sync::OnceLock<Option<reqwest::Client>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .https_only(true)
                .user_agent("2LogIt/0.1 (https://github.com/m72b/2LogIt)")
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .ok()
        })
        .as_ref()
}

async fn artwork_json(request: reqwest::RequestBuilder) -> Option<Value> {
    let bytes = artwork_response_bytes(request.send().await.ok()?).await?;
    serde_json::from_slice(&bytes).ok()
}

/// How well an Apple result matches: `Some(0)` exact, `Some(1)` relaxed.
/// Songs and albums use relaxed titles and credited-artist lists; films and
/// shows keep their strict matching.
fn apple_match_rank(
    item: &Value,
    entity: &str,
    title: &str,
    artist: Option<&str>,
    year: Option<&str>,
) -> Option<u8> {
    match entity {
        "song" | "album" => {
            let key = if entity == "album" {
                "collectionName"
            } else {
                "trackName"
            };
            let artist = artist?;
            let name = item["artistName"].as_str()?;
            let rank = title_rank(item[key].as_str()?, title, &credited_names(&[name, artist]))?;
            artist_matches(name, artist).then_some(rank)
        }
        _ => {
            let title_key = if entity == "tvSeason" {
                "collectionName"
            } else {
                "trackName"
            };
            (item[title_key]
                .as_str()
                .is_some_and(|name| same_artwork_name(name, title))
                && matches!(entity, "movie" | "tvSeason")
                && year.is_some_and(|year| {
                    item["releaseDate"]
                        .as_str()
                        .and_then(|date| date.split_once('-'))
                        .is_some_and(|(release_year, _)| release_year == year)
                }))
            .then_some(0)
        }
    }
}

#[cfg(test)]
fn apple_artwork_matches(
    item: &Value,
    entity: &str,
    title: &str,
    artist: Option<&str>,
    year: Option<&str>,
) -> bool {
    apple_match_rank(item, entity, title, artist, year).is_some()
}

/// Pick the best result (exact before relaxed, then Apple's order) and return
/// its 600 px artwork address.
fn select_apple_artwork(
    response: &Value,
    entity: &str,
    title: &str,
    artist: Option<&str>,
    year: Option<&str>,
) -> Option<String> {
    let item = response["results"]
        .as_array()?
        .iter()
        .filter_map(|item| Some((apple_match_rank(item, entity, title, artist, year)?, item)))
        .min_by_key(|(rank, _)| *rank)?
        .1;
    Some(
        item["artworkUrl100"]
            .as_str()?
            .replace("100x100bb", "600x600bb"),
    )
}

const APPLE_BURST: usize = 5;
const APPLE_WINDOW: Duration = Duration::from_secs(15);
const APPLE_MAX_WAIT: Duration = Duration::from_secs(12);

/// How long a new request must wait so that at most `burst` requests start in
/// any `window` (5 per 15 s is Apple's roughly 20 per minute).
fn throttle_delay(
    history: &VecDeque<Instant>,
    now: Instant,
    burst: usize,
    window: Duration,
) -> Duration {
    if history.len() < burst {
        return Duration::ZERO;
    }
    (history[history.len() - burst] + window).saturating_duration_since(now)
}

/// Time the caller still needs after its wait: the request itself and the image.
const APPLE_REQUEST_ALLOWANCE: Duration = Duration::from_secs(3);

static APPLE_HISTORY: Mutex<VecDeque<Instant>> = Mutex::new(VecDeque::new());

/// A reserved slot that is given back if the caller is cancelled while waiting.
struct AppleSlot {
    at: Instant,
    used: bool,
}

impl Drop for AppleSlot {
    fn drop(&mut self) {
        if !self.used
            && let Ok(mut history) = APPLE_HISTORY.lock()
            && let Some(index) = history.iter().position(|start| *start == self.at)
        {
            history.remove(index);
        }
    }
}

/// Whether a wait fits in the time the caller has left.
fn wait_fits(wait: Duration, remaining: Duration) -> bool {
    wait <= APPLE_MAX_WAIT && wait + APPLE_REQUEST_ALLOWANCE <= remaining
}

/// Reserve a slot in the shared Apple budget and wait for it. False, without
/// reserving anything, when the wait would not leave the caller enough time.
async fn apple_throttle(deadline: Instant) -> bool {
    let now = Instant::now();
    let (wait, mut slot) = {
        let Ok(mut history) = APPLE_HISTORY.lock() else {
            return false;
        };
        while history
            .front()
            .is_some_and(|start| now.saturating_duration_since(*start) > APPLE_WINDOW)
        {
            history.pop_front();
        }
        let wait = throttle_delay(&history, now, APPLE_BURST, APPLE_WINDOW);
        if !wait_fits(wait, deadline.saturating_duration_since(now)) {
            return false;
        }
        history.push_back(now + wait);
        // Stale ones are pruned above; keep only what the burst check reads.
        while history.len() > APPLE_BURST + 8 {
            history.pop_front();
        }
        (
            wait,
            AppleSlot {
                at: now + wait,
                used: false,
            },
        )
    };
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
    slot.used = true;
    true
}

async fn apple_search(
    client: &reqwest::Client,
    entity: &str,
    search: &str,
    title: &str,
    artist: Option<&str>,
    year: Option<&str>,
    deadline: Instant,
) -> Option<String> {
    let terms = artist.map_or_else(|| search.to_owned(), |artist| format!("{artist} {search}"));
    if !apple_throttle(deadline).await {
        return None;
    }
    let response = artwork_json(client.get("https://itunes.apple.com/search").query(&[
        ("term", terms.as_str()),
        ("entity", entity),
        ("limit", "20"),
    ]))
    .await?;
    select_apple_artwork(&response, entity, title, artist, year)
}

async fn apple_artwork(
    client: &reqwest::Client,
    entity: &str,
    title: &str,
    artist: Option<&str>,
    year: Option<&str>,
    deadline: Instant,
) -> Option<String> {
    if let Some(url) = apple_search(client, entity, title, title, artist, year, deadline).await {
        return Some(url);
    }
    if matches!(entity, "song" | "album") {
        let cleaned = clean_title(title, &credited_names(artist.as_slice()));
        if !cleaned.is_empty() && !same_artwork_name(&cleaned, title) {
            return apple_search(client, entity, &cleaned, title, artist, year, deadline).await;
        }
    }
    None
}

/// Wikimedia serves originals from `upload` and resized pictures from `thumb`.
fn is_wikimedia_image(url: &str) -> bool {
    [
        "https://upload.wikimedia.org/",
        "https://thumb.wikimedia.org/",
    ]
    .iter()
    .any(|host| url.starts_with(host))
}

fn approved_image_url(url: &str) -> Option<reqwest::Url> {
    let url = reqwest::Url::parse(url).ok()?;
    let host = url.host_str()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    (matches!(
        host,
        "upload.wikimedia.org"
            | "thumb.wikimedia.org"
            | "shared.akamai.steamstatic.com"
            | "images.metahub.space"
            | "live.metahub.space"
    ) || host.starts_with("is") && host.ends_with(".mzstatic.com")
        || host.ends_with(".dzcdn.net"))
    .then_some(url)
}

async fn fetch_online_image(client: &reqwest::Client, url: &str) -> Option<String> {
    let url = approved_image_url(url)?;
    let mut response = client.get(url.clone()).send().await.ok()?;
    // The client follows no redirects. MetaHub sends some pictures on to its
    // second server: one step, and only to an approved address.
    if response.status().is_redirection() {
        let next = redirect_target(&url, response.headers().get("location")?.to_str().ok()?)?;
        response = client.get(next).send().await.ok()?;
    }
    pictures::data_uri(&artwork_response_bytes(response).await?)
}

fn redirect_target(from: &reqwest::Url, location: &str) -> Option<reqwest::Url> {
    approved_image_url(from.join(location).ok()?.as_str())
}

/// The Steam id of the only game with exactly this name.
async fn steam_game_id(client: &reqwest::Client, query: &str) -> Option<String> {
    let response = artwork_json(
        client
            .get("https://store.steampowered.com/api/storesearch/")
            .query(&[("term", query), ("l", "english"), ("cc", "US")]),
    )
    .await?;
    let mut items = response["items"].as_array()?.iter().filter(|item| {
        item["name"]
            .as_str()
            .is_some_and(|name| same_artwork_name(name, query))
    });
    let id = items.next()?["id"].as_u64()?;
    items.next().is_none().then(|| id.to_string())
}

/// Steam's upright cover, or the wide header of games without one.
async fn steam_cover(client: &reqwest::Client, id: &str) -> Option<String> {
    let upright = format!(
        "https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{id}/library_600x900.jpg"
    );
    if let Some(data) = fetch_online_image(client, &upright).await {
        return Some(data);
    }
    fetch_online_image(client, &steam_header_url(id)).await
}

fn steam_header_url(id: &str) -> String {
    format!("https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/{id}/header.jpg")
}

/// Fetch a cover for an explicitly requested album grid. Return image bytes
/// to keep the export canvas independent of cross-origin image loading.
#[tauri::command]
pub async fn calendar_album_cover(
    album: Option<String>,
    artist: String,
    track: Option<String>,
    release_id: Option<String>,
) -> Option<String> {
    let client = musicbrainz_client()?;
    if let Some(id) = release_id {
        let key = cover_key("calendar-release", id.trim(), None);
        if let Some(data) = cached_artwork(&key) {
            return Some(data);
        }
        let data = musicbrainz_cover(&client, "release", &id).await?;
        return Some(cache_artwork(key, data));
    }
    let is_album = album.is_some();
    let title = album.as_deref().or(track.as_deref())?.trim();
    let artist = artist.trim();
    if title.is_empty() || artist.is_empty() || !valid_musicbrainz_terms(title, artist) {
        return None;
    }
    let key = cover_key(
        if is_album {
            "calendar-album"
        } else {
            "calendar-track"
        },
        title,
        Some(artist),
    );
    if let Some(data) = cached_artwork(&key) {
        return Some(data);
    }
    let found = tokio::time::timeout(
        MUSICBRAINZ_BUDGET,
        musicbrainz_lookup(&client, is_album, title, artist),
    )
    .await
    .ok()
    .flatten();
    let data = match found {
        Some(data) => data,
        None => {
            let apple = artwork_client()?;
            let deadline = Instant::now() + Duration::from_secs(10);
            tokio::time::timeout(Duration::from_secs(10), async {
                let entity = if is_album { "album" } else { "song" };
                let url = apple_artwork(apple, entity, title, Some(artist), None, deadline).await?;
                fetch_online_image(apple, &url).await
            })
            .await
            .ok()??
        }
    };
    Some(cache_artwork(key, data))
}

fn cover_key(kind: &str, name: &str, artist: Option<&str>) -> ArtworkKey {
    ArtworkKey::Online {
        kind: kind.to_owned(),
        name: name.to_owned(),
        artist: artist.map(str::to_owned),
        steam_id: None,
    }
}

/// MusicBrainz entries whose title and credited artist match, exact titles first.
fn musicbrainz_matches<'a>(
    response: &'a Value,
    response_key: &str,
    title: &str,
    artist: &str,
) -> Vec<&'a Value> {
    let mut ranked: Vec<(u8, &Value)> = response[response_key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let mut names = vec![artist];
            names.extend(
                entry["artist-credit"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|credit| credit["name"].as_str()),
            );
            let rank = title_rank(entry["title"].as_str()?, title, &credited_names(&names))?;
            credits_match(entry, artist).then_some((rank, entry))
        })
        .collect();
    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, entry)| entry).collect()
}

fn credits_match(entry: &Value, wanted: &str) -> bool {
    let Some(credits) = entry["artist-credit"].as_array() else {
        return false;
    };
    let joined: String = credits
        .iter()
        .map(|credit| {
            format!(
                "{}{}",
                credit["name"]
                    .as_str()
                    .or(credit["artist"]["name"].as_str())
                    .unwrap_or_default(),
                credit["joinphrase"].as_str().unwrap_or_default()
            )
        })
        .collect();
    artist_matches(&joined, wanted)
        || credits.iter().any(|credit| {
            [credit["name"].as_str(), credit["artist"]["name"].as_str()]
                .into_iter()
                .flatten()
                .any(|name| artist_matches(name, wanted))
        })
}

async fn musicbrainz_lookup(
    client: &reqwest::Client,
    is_album: bool,
    title: &str,
    artist: &str,
) -> Option<String> {
    let (field, response_key, url) = if is_album {
        (
            "releasegroup",
            "release-groups",
            "https://musicbrainz.org/ws/2/release-group/",
        )
    } else {
        (
            "recording",
            "recordings",
            "https://musicbrainz.org/ws/2/recording/",
        )
    };
    let cleaned = clean_title(title, &credited_names(&[artist]));
    let mut searches = vec![title];
    if !cleaned.is_empty() && !same_artwork_name(&cleaned, title) {
        searches.push(&cleaned);
    }
    for search in searches {
        if !valid_musicbrainz_terms(search, artist) {
            continue;
        }
        let query = format!(
            "{field}:\"{}\" AND artistname:\"{}\"",
            musicbrainz_term(search),
            musicbrainz_term(artist)
        );
        let response = musicbrainz_search(client, url, &query, "10").await?;
        let entries = musicbrainz_matches(&response, response_key, title, artist);
        if entries.is_empty() {
            continue;
        }
        for group in entries.into_iter().take(2) {
            let releases = group["releases"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|release| release["id"].as_str().map(|id| ("release", id)))
                .take(2);
            let group_id = if is_album { group["id"].as_str() } else { None };
            for (kind, id) in group_id
                .map(|id| ("release-group", id))
                .into_iter()
                .chain(releases)
            {
                if let Some(data) = musicbrainz_cover(client, kind, id).await {
                    return Some(data);
                }
            }
        }
        return None;
    }
    None
}

#[derive(serde::Serialize)]
pub struct MusicBrainzRelease {
    id: String,
    title: String,
    artist: String,
    edition: String,
}

#[tauri::command]
pub async fn calendar_musicbrainz_releases(
    title: String,
    artist: String,
) -> Option<Vec<MusicBrainzRelease>> {
    let (title, artist) = (title.trim(), artist.trim());
    if (title.is_empty() && artist.is_empty()) || !valid_musicbrainz_terms(title, artist) {
        return None;
    }
    let query = release_search_query(title, artist);
    let client = musicbrainz_client()?;
    let response = tokio::time::timeout(
        MUSICBRAINZ_BUDGET,
        musicbrainz_search(
            &client,
            "https://musicbrainz.org/ws/2/release/",
            &query,
            "25",
        ),
    )
    .await
    .ok()??;
    Some(release_choices(&response))
}

fn release_search_query(title: &str, artist: &str) -> String {
    let id = title
        .strip_prefix("https://musicbrainz.org/release/")
        .map(|path| path.split(['/', '?', '#']).next().unwrap_or_default())
        .unwrap_or(title);
    if valid_musicbrainz_id(id) {
        return format!("reid:{id}");
    }
    let title = (!title.is_empty()).then(|| format!("release:\"{}\"", musicbrainz_term(title)));
    let artist = (!artist.is_empty()).then(|| {
        let artist = musicbrainz_term(artist);
        format!("(artist:\"{artist}\" OR artistname:\"{artist}\")")
    });
    title
        .into_iter()
        .chain(artist)
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn release_choices(response: &Value) -> Vec<MusicBrainzRelease> {
    response["releases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|release| {
            let id = release["id"]
                .as_str()
                .filter(|id| valid_musicbrainz_id(id))?;
            let artist = release["artist-credit"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|credit| {
                    format!(
                        "{}{}",
                        credit["name"].as_str().unwrap_or_default(),
                        credit["joinphrase"].as_str().unwrap_or_default(),
                    )
                })
                .collect::<String>();
            let formats = release["media"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|medium| medium["format"].as_str())
                .collect::<Vec<_>>()
                .join(" + ");
            let edition = ["disambiguation", "date", "country", "barcode"]
                .into_iter()
                .filter_map(|key| release[key].as_str())
                .chain(std::iter::once(formats.as_str()))
                .filter(|value| !value.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            Some(MusicBrainzRelease {
                id: id.to_owned(),
                title: release["title"].as_str()?.to_owned(),
                artist,
                edition,
            })
        })
        .collect()
}

fn valid_musicbrainz_terms(title: &str, artist: &str) -> bool {
    [title, artist]
        .iter()
        .all(|value| value.chars().count() <= 200 && !value.chars().any(char::is_control))
}

fn musicbrainz_term(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn valid_musicbrainz_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

async fn musicbrainz_cover(client: &reqwest::Client, kind: &str, id: &str) -> Option<String> {
    if !valid_musicbrainz_id(id) {
        return None;
    }
    export_image_data(
        client,
        &format!("https://coverartarchive.org/{kind}/{id}/front-500"),
    )
    .await
}

fn musicbrainz_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(8))
        .user_agent("2LogIt/0.1 (https://github.com/m72b/2LogIt)")
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() < 4
                && url.scheme() == "https"
                && url.host_str().is_some_and(|host| {
                    matches!(
                        host,
                        "musicbrainz.org" | "coverartarchive.org" | "archive.org"
                    ) || host.ends_with(".archive.org")
                })
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .ok()
}

async fn musicbrainz_search(
    client: &reqwest::Client,
    url: &str,
    query: &str,
    limit: &str,
) -> Option<Value> {
    use tokio::{sync::Mutex, time::Instant};
    static NEXT_SEARCH: Mutex<Option<Instant>> = Mutex::const_new(None);

    let started = Instant::now();
    let mut retries = 0;
    loop {
        let mut next = NEXT_SEARCH.lock().await;
        if let Some(when) = *next {
            tokio::time::sleep_until(when).await;
        }
        // Set before sending so a cancelled caller cannot shorten the gap.
        *next = Some(Instant::now() + MUSICBRAINZ_MIN_GAP);
        let result = client
            .get(url)
            .query(&[("query", query), ("fmt", "json"), ("limit", limit)])
            .send()
            .await;
        *next = Some(Instant::now() + MUSICBRAINZ_MIN_GAP);
        let response = result.ok()?;
        if !response.status().is_success() {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok());
            let delay = retry_delay(
                retries,
                response.status().as_u16(),
                retry_after,
                started.elapsed(),
            )?;
            // Back every search off, not only this one, through the same gate.
            *next = Some(Instant::now() + delay.max(MUSICBRAINZ_MIN_GAP));
            retries += 1;
            continue;
        }
        drop(next);
        let bytes = artwork_response_bytes(response).await?;
        return serde_json::from_slice(&bytes).ok();
    }
}

const MUSICBRAINZ_MIN_GAP: Duration = Duration::from_secs(1);
const MUSICBRAINZ_BUDGET: Duration = Duration::from_secs(15);
const MUSICBRAINZ_MAX_RETRIES: usize = 2;
const MUSICBRAINZ_MAX_RETRY_AFTER: Duration = Duration::from_secs(5);

/// `Retry-After` in whole seconds, capped. Dates and junk are ignored.
fn parse_retry_after(value: Option<&str>) -> Option<Duration> {
    let seconds: u64 = value?.trim().parse().ok()?;
    Some(Duration::from_secs(seconds).min(MUSICBRAINZ_MAX_RETRY_AFTER))
}

/// How long to wait before retrying, or `None` to give up. Only a busy server
/// (503) or rate limit (429) is retried, at most twice, within the budget.
fn retry_delay(
    retries_done: usize,
    status: u16,
    retry_after: Option<&str>,
    elapsed: Duration,
) -> Option<Duration> {
    if !matches!(status, 429 | 503) || retries_done >= MUSICBRAINZ_MAX_RETRIES {
        return None;
    }
    let delay = parse_retry_after(retry_after).unwrap_or(if retries_done == 0 {
        Duration::from_millis(1500)
    } else {
        Duration::from_secs(3)
    });
    (elapsed + delay + MUSICBRAINZ_MIN_GAP <= MUSICBRAINZ_BUDGET).then_some(delay)
}

#[tauri::command]
pub async fn calendar_highlight_art(kind: String, name: String) -> Option<String> {
    let name = name.trim();
    if !valid_artwork_name(name) || !matches!(kind.as_str(), "artist" | "game" | "movie" | "show") {
        return None;
    }
    let client = artwork_client()?;
    tokio::time::timeout(Duration::from_secs(10), async {
        if matches!(kind.as_str(), "movie" | "show") {
            return cinemeta_picture(client, &kind, name, "poster/small").await;
        }
        if kind == "game"
            && let Some(id) = steam_game_id(client, name).await
            && let Some(image) = fetch_online_image(client, &steam_header_url(&id)).await
        {
            return Some(image);
        }
        let url = wikidata_artwork(client, &kind, name, None).await?;
        fetch_online_image(client, &url).await
    })
    .await
    .ok()?
}

pub(crate) async fn artwork_response_bytes(mut response: reqwest::Response) -> Option<Vec<u8>> {
    const MAX_BYTES: usize = 1024 * 1024;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|size| size > MAX_BYTES as u64)
    {
        return None;
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > MAX_BYTES - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    Some(bytes)
}

async fn export_image_data(client: &reqwest::Client, url: &str) -> Option<String> {
    let bytes = artwork_response_bytes(client.get(url).send().await.ok()?).await?;
    pictures::data_uri(&bytes)
}

#[cfg(test)]
mod artwork_tests {
    use super::*;

    #[test]
    fn artist_choices_keep_same_names_and_different_albums() {
        let url = |id: &str| format!("https://cdn-images.dzcdn.net/images/x/{id}/500x500.jpg");
        let response = serde_json::json!({ "data": [
            { "id": 1, "name": "Queen", "nb_fan": 10, "picture_big": url("one") },
            { "id": 2, "name": "queen", "nb_fan": 99, "picture_big": url("two") },
            { "id": 3, "name": "Queen B", "nb_fan": 999, "picture_big": url("three") },
        ]});
        assert_eq!(
            deezer_same_name(&response, "Queen"),
            [(2, url("two")), (1, url("one"))]
        );
        let albums = serde_json::json!({ "data": [
            { "title": "Jazz", "cover_big": url("jazz") },
            { "title": "JAZZ", "cover_big": url("jazz2") },
            { "title": "Jazz (Deluxe)", "cover_big": url("jazz") },
            { "title": "Bad host", "cover_big": "https://example.com/a.jpg" },
            { "title": "Hot Space", "cover_big": url("hot") },
        ]});
        assert_eq!(
            deezer_albums(&albums),
            [
                ("Jazz".to_owned(), url("jazz")),
                ("Hot Space".to_owned(), url("hot"))
            ]
        );
        assert!(deezer_albums(&serde_json::json!({ "error": {} })).is_empty());
    }

    #[test]
    fn posters_need_the_exact_title_and_year() {
        let response = serde_json::json!({ "metas": [
            { "id": "tt9", "name": "The Office Party", "releaseInfo": "2005" },
            { "imdb_id": "tt0386676", "name": "The Office", "releaseInfo": "2005–2013" },
            { "imdb_id": "tt0290978", "name": "The Office", "releaseInfo": "2001–2003" },
            { "id": "../evil", "name": "Bad", "releaseInfo": "2020" },
        ]});
        let id = |title, year| cinemeta_id(&response, title, year);
        assert_eq!(id("the office", None).as_deref(), Some("tt0386676"));
        assert_eq!(id("The Office", Some("2001")).as_deref(), Some("tt0290978"));
        assert_eq!(id("The Office", Some("1999")), None);
        assert_eq!(id("Office", None), None);
        assert_eq!(id("Bad", None), None);
    }

    #[test]
    fn deezer_song_cover_needs_the_right_artist_and_title() {
        let url = |id: &str| format!("https://cdn-images.dzcdn.net/images/cover/{id}/500x500.jpg");
        let song = |title: &str, artist: &str, cover: String| serde_json::json!({ "title": title, "artist": { "name": artist }, "album": { "cover_big": cover } });
        let response = serde_json::json!({ "data": [
            song("505", "Another Band", url("other")),
            song("505 (Remastered)", "Arctic Monkeys", url("remaster")),
            song("505", "Arctic Monkeys", url("exact")),
            song("Elsewhere", "Arctic Monkeys", "https://example.com/a.jpg".into()),
        ]});
        let find = |title: &str, artist: &str| deezer_song_image(&response, title, artist);
        assert_eq!(find("505", "Arctic Monkeys"), Some(url("exact")));
        for (title, artist) in [
            ("506", "Arctic Monkeys"),
            ("505", "Nobody"),
            ("Elsewhere", "Arctic Monkeys"),
        ] {
            assert_eq!(find(title, artist), None, "{title} / {artist}");
        }
        let limit = serde_json::json!({ "error": { "code": 4 } });
        assert_eq!(deezer_song_image(&limit, "505", "Arctic Monkeys"), None);
    }

    #[test]
    fn deezer_photo_is_the_best_known_exact_name() {
        let photo =
            |id: &str| format!("https://cdn-images.dzcdn.net/images/artist/{id}/500x500.jpg");
        let artist = |name: &str, fans: u64, picture: String| serde_json::json!({ "name": name, "nb_fan": fans, "picture_big": picture });
        let response = serde_json::json!({ "data": [
            artist("Queen", 487, photo("small")),
            artist("Queen Tribute", 99_000_000, photo("tribute")),
            artist("QUEEN", 12_930_876, photo("queen")),
            artist("Blank", 5, photo("")),
            artist("Placeholder", 5, photo("d41d8cd98f00b204e9800998ecf8427e")),
            artist("Elsewhere", 5, "https://dzcdn.net.example.com/x.jpg".into()),
        ]});
        assert_eq!(
            deezer_artist_image(&response, "Queen"),
            Some(photo("queen"))
        );
        for name in ["Que", "Blank", "Placeholder", "Elsewhere"] {
            assert_eq!(deezer_artist_image(&response, name), None, "{name}");
        }
        let limit = serde_json::json!({ "error": { "code": 4 } });
        assert_eq!(deezer_artist_image(&limit, "Queen"), None);
        for bad in [
            "http://cdn-images.dzcdn.net/a.jpg",
            "https://evildzcdn.net/a.jpg",
            "https://cdn-images.dzcdn.net@example.com/a.jpg",
        ] {
            assert!(approved_image_url(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn artist_photos_come_from_the_musicians_page() {
        let image = |name: &str| serde_json::json!({ "source": format!("https://thumb.wikimedia.org/{name}.jpg") });
        let response = serde_json::json!({ "query": {
            "normalized": [{ "from": "yOASOBI", "to": "YOASOBI" }],
            "redirects": [
                { "from": "YOASOBI", "to": "Yoasobi" },
                { "from": "عمرو دياب", "to": "Amr Diab" },
            ],
            "pages": [
                { "title": "Queen", "description": "Title of a female monarch", "thumbnail": image("crown") },
                { "title": "Queen (band)", "description": "British rock band", "thumbnail": image("queen") },
                { "title": "Yoasobi", "description": "Japanese musical duo", "thumbnail": image("yoasobi") },
                { "title": "Amr Diab", "description": "Egyptian singer and actor (born 1961)", "thumbnail": image("amr") },
                { "title": "Earth", "description": "Third planet from the Sun", "thumbnail": image("planet") },
                { "title": "Ado", "description": "Japanese singer (born 2002)" },
                { "title": "Tame Impala", "description": "Australian psychedelic music project", "thumbnail": image("tame") },
                { "title": "Elsewhere", "description": "British band", "thumbnail": { "source": "https://example.com/x.jpg" } },
                { "title": "Nobody (band)", "missing": true },
            ],
        }});
        let names = [
            "Queen",
            "yOASOBI",
            "عمرو دياب",
            "Earth",
            "Ado",
            "Tame Impala",
            "Elsewhere",
            "Nobody",
        ];
        let found = wikipedia_artist_images(&response, &names);
        let url = |name: &str| format!("https://thumb.wikimedia.org/{name}.jpg");
        assert_eq!(
            found,
            [
                ("Queen".to_owned(), url("queen")),
                ("yOASOBI".to_owned(), url("yoasobi")),
                ("عمرو دياب".to_owned(), url("amr")),
                ("Tame Impala".to_owned(), url("tame")),
            ]
        );
        assert!(wikipedia_artist_images(&serde_json::json!({}), &names).is_empty());
    }

    #[test]
    fn works_and_places_are_not_musicians() {
        for yes in [
            "American singer-songwriter",
            "Kuwaiti musical group",
            "French electronic music duo",
            "Norwegian DJ and record producer",
            "American rock bands",
        ] {
            assert!(describes_a_musician(yes), "{yes}");
        }
        for no in [
            "2001 studio album by a band",
            "Song by the singer Drake",
            "Third planet from the Sun",
            "1978 stage musical",
            "Male duck",
            "Bandung district",
            "",
        ] {
            assert!(!describes_a_musician(no), "{no}");
        }
        assert!(
            !valid_artist_name("A|B")
                && !valid_artist_name(" ".trim())
                && valid_artist_name("AC/DC")
        );
        assert!(artist_page_names("x").len() * ARTISTS_PER_REQUEST <= 50);
    }

    #[test]
    fn music_artwork_needs_the_track_and_artist() {
        let result = serde_json::json!({
            "artistName": "Estelle",
            "trackName": "Second Wind",
            "collectionName": "Demo Band",
        });
        assert!(!apple_artwork_matches(
            &result,
            "song",
            "Second Wind",
            Some("Demo Band"),
            None
        ));
        assert!(!apple_artwork_matches(
            &result,
            "song",
            "Second Wind",
            None,
            None
        ));
        assert!(!apple_artwork_matches(
            &result,
            "song",
            "Second",
            Some("Estelle"),
            None
        ));
        assert!(apple_artwork_matches(
            &result,
            "song",
            "second wind",
            Some("Estelle"),
            None
        ));
    }

    #[test]
    fn movie_artwork_needs_the_release_year() {
        let result =
            serde_json::json!({"trackName": "Dune", "releaseDate": "1984-12-14T08:00:00Z"});
        assert_eq!(title_and_year("Dune (2021)"), Some(("Dune", "2021")));
        assert_eq!(title_and_year("Dune"), None);
        assert!(!apple_artwork_matches(&result, "movie", "Dune", None, None));
        assert!(!apple_artwork_matches(
            &result,
            "movie",
            "Dune",
            None,
            Some("2021")
        ));
        assert!(apple_artwork_matches(
            &result,
            "movie",
            "Dune",
            None,
            Some("1984")
        ));
    }

    #[test]
    fn provider_image_urls_use_the_expected_https_hosts() {
        assert!(approved_image_url("https://is1-ssl.mzstatic.com/image").is_some());
        assert!(approved_image_url("https://upload.wikimedia.org/image").is_some());
        for (url, allowed) in [
            (
                "https://thumb.wikimedia.org/wikipedia/a.jpg?utm_source=x",
                true,
            ),
            ("http://thumb.wikimedia.org/a.jpg", false),
            ("https://thumb.wikimedia.org.example.com/a.jpg", false),
            ("https://thumb.wikimedia.org@example.com/a.jpg", false),
            ("https://other.wikimedia.org/a.jpg", false),
        ] {
            assert_eq!(approved_image_url(url).is_some(), allowed, "{url}");
            assert_eq!(is_wikimedia_image(url), allowed, "{url}");
        }
        assert!(approved_image_url("https://is1.mzstatic.com.example/image").is_none());
        assert!(approved_image_url("https://upload.wikimedia.org@example.com/image").is_none());
        assert!(approved_image_url("http://images.metahub.space/image").is_none());
        assert!(approved_image_url("https://images.metahub.space:1234/image").is_none());
    }

    #[test]
    fn a_running_local_executable_icon_encodes_as_png_and_is_cached() {
        let exe = std::env::current_exe().expect("test executable");
        let name = exe
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .to_ascii_lowercase();
        let data = tauri::async_runtime::block_on(running_app_icon(name.clone()))
            .expect("dashboard test executable has an embedded icon");
        assert_eq!(cached_artwork(&ArtworkKey::Icon(name)), Some(data.clone()));
        let png = STANDARD
            .decode(data.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}

#[cfg(test)]
mod cover_lookup_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_picture_may_only_be_passed_on_to_an_approved_address() {
        let from =
            reqwest::Url::parse("https://images.metahub.space/poster/small/tt1/img").unwrap();
        let to = |location: &str| redirect_target(&from, location).map(String::from);
        let live = "https://live.metahub.space/poster/small/tt1/img";
        assert_eq!(to(live).as_deref(), Some(live));
        for bad in [
            "http://live.metahub.space/a",
            "https://live.metahub.space.example.com/a",
            "https://example.com/a",
            "https://127.0.0.1/a",
            "https://live.metahub.space:8443/a",
            "https://user@live.metahub.space/a",
            "file:///C:/a",
            "//example.com/a",
        ] {
            assert_eq!(to(bad), None, "{bad}");
        }
    }

    /// Goes online: MetaHub passes this poster on to its second server.
    #[test]
    #[ignore]
    fn a_poster_behind_a_redirect_is_found() {
        let client = artwork_client().unwrap();
        for name in ["A Minecraft Movie (2025)", "A Minecraft Movie"] {
            let picture = cinemeta_picture(client, "movie", name, "poster/small");
            assert!(tauri::async_runtime::block_on(picture).is_some(), "{name}");
        }
    }

    /// Goes online. Run manually with `TWOLOGIT_HOME` pointing at a temp dir
    /// that has a `data` folder.
    #[test]
    #[ignore]
    fn a_found_cover_is_kept_on_this_pc_until_it_is_forgotten() {
        assert!(std::env::var_os("TWOLOGIT_HOME").is_some());
        let find = |saved_only: bool| {
            tauri::async_runtime::block_on(find_artwork(
                "movie".into(),
                "Dune (2021)".into(),
                None,
                None,
                Some(saved_only),
            ))
        };
        tauri::async_runtime::block_on(forget_pictures());
        assert_eq!(find(true), None);
        let found = find(false).expect("a poster");
        ARTWORK_CACHE.lock().unwrap().clear(); // as after a restart
        assert_eq!(find(true), Some(found));
        tauri::async_runtime::block_on(forget_pictures());
        assert_eq!(find(true), None);
    }

    fn rank(candidate: &str, wanted: &str) -> Option<u8> {
        title_rank(candidate, wanted, &[])
    }

    fn rank_with(candidate: &str, wanted: &str, artists: &[&str]) -> Option<u8> {
        title_rank(candidate, wanted, &credited_names(artists))
    }

    #[test]
    fn with_and_bare_feat_only_go_when_a_credited_artist_follows() {
        let artists = ["Singer", "Someone"];
        assert!(rank_with("Song (with Someone)", "Song", &artists).is_some());
        assert!(rank_with("Song feat. Someone", "Song", &artists).is_some());
        assert!(rank_with("Song (with Someone) [Live]", "Song [Live]", &artists).is_some());
        assert_eq!(rank_with("Dance (With Me)", "Dance", &artists), None);
        assert_eq!(rank_with("Stay (With Me)", "Stay", &["Singer"]), None);
        assert_eq!(
            rank_with("Dance (With Me)", "Dance (With Me)", &artists),
            Some(0)
        );
        assert_eq!(rank_with("Song (with X)", "Song", &["Singer"]), None);
        assert_eq!(rank("The Ft. Worth Song", "The"), None);
        assert_eq!(clean_title("The Ft. Worth Song", &[]), "The Ft. Worth Song");
        assert_eq!(
            clean_title("Song Feat. Someone", &credited_names(&["Someone"])),
            "Song"
        );
        assert_eq!(
            clean_title("The Ft. Worth Song", &credited_names(&["Singer"])),
            "The Ft. Worth Song"
        );
    }

    #[test]
    fn credits_and_edition_words_do_not_block_a_title_match() {
        for candidate in [
            "Song (feat. Someone)",
            "Song [ft. Someone]",
            "Song - 2015 Remaster",
            "Song - Remastered 2011",
            "Song (Remastered)",
            "Song (2013 Remaster)",
            "Song (Deluxe Edition)",
            "Song (feat. A) - 2015 Remaster",
            "SONG",
        ] {
            assert!(rank(candidate, "Song").is_some(), "{candidate}");
            assert!(rank("Song", candidate).is_some(), "{candidate}");
        }
        assert_eq!(rank("Song", "song"), Some(0));
        assert_eq!(rank("Song (Remastered)", "Song"), Some(1));
    }

    #[test]
    fn arabic_and_japanese_titles_survive_cleaning() {
        assert_eq!(rank("تملي معاك", "تملي معاك"), Some(0));
        assert_eq!(rank("تملي معاك (Remastered)", "تملي معاك"), Some(1));
        assert_eq!(rank("うっせぇわ", "うっせぇわ"), Some(0));
        assert_eq!(rank("うっせぇわ - 2020 Remaster", "うっせぇわ"), Some(1));
        assert_eq!(rank("うっせぇわ", "うっせぇ"), None);
        assert!(!core_title("تملي معاك", &[]).is_empty());
    }

    #[test]
    fn identity_words_are_never_dropped() {
        for variant in [
            "Song (Live)",
            "Song - Live",
            "Song (Acoustic)",
            "Song (Remix)",
            "Song (Instrumental)",
            "Song (Cover)",
            "Song (Karaoke Version)",
            "Song (Sped Up)",
            "Song - Live at Wembley",
        ] {
            assert_eq!(rank(variant, "Song"), None, "{variant}");
            assert_eq!(rank("Song", variant), None, "{variant}");
            assert!(rank(variant, variant).is_some(), "{variant}");
        }
        assert!(rank("Song (Live) (Remastered)", "Song (Live)").is_some());
    }

    #[test]
    fn a_title_of_only_removed_words_matches_nothing_else() {
        assert_eq!(rank("(Remastered)", "Song"), None);
        assert_eq!(rank("(Deluxe Edition)", "(Remastered)"), None);
        assert_eq!(rank("(feat. A)", "Song"), None);
        assert_eq!(rank("Song", ""), None);
        assert_eq!(rank("!!!", "???"), None);
        assert!(!core_title("(Remastered)", &[]).is_empty());
    }

    #[test]
    fn artists_match_whole_names_or_one_credited_name() {
        assert!(artist_matches("Bruno Mars", "bruno mars"));
        assert!(artist_matches(
            "Mark Ronson feat. Bruno Mars",
            "Mark Ronson"
        ));
        assert!(artist_matches("Mark Ronson feat. Bruno Mars", "Bruno Mars"));
        assert!(artist_matches("A ft. B", "B"));
        assert!(artist_matches("A feat. B", "A"));
        assert!(artist_matches("A with B", "A"));
        assert!(artist_matches("A x B", "B"));
        assert!(artist_matches("A; B", "A"));
        assert!(artist_matches(
            "Mark Ronson & Bruno Mars",
            "Bruno Mars, Mark Ronson"
        ));
        assert!(artist_matches("Simon & Garfunkel", "Simon & Garfunkel"));
        assert!(artist_matches("AC/DC", "ac/dc"));
        assert!(artist_matches("أصالة; آخر", "أصالة"));
        assert!(!artist_matches("Abu Bakr", "Abu"));
        assert!(!artist_matches("Abu", "Abu Bakr"));
        assert!(!artist_matches("", ""));
        assert!(!artist_matches("A, B", "A, C"));
        // A fragment of a name is never the artist, in either direction.
        for (full, fragment) in [
            ("Earth, Wind & Fire", "Earth"),
            ("Tyler, The Creator", "Tyler"),
            ("Florence and the Machine", "Florence"),
            ("Simon & Garfunkel", "Simon"),
            ("Mark Ronson & Bruno Mars", "Mark Ronson"),
            ("Mark Ronson & Bruno Mars", "Bruno Mars"),
            ("Mark Ronson & Bruno Mars", "Bruno"),
            ("A, B", "B"),
            ("Prince + The Revolution", "Prince"),
        ] {
            assert!(!artist_matches(full, fragment), "{full} / {fragment}");
            assert!(!artist_matches(fragment, full), "{fragment} / {full}");
        }
    }

    #[test]
    fn strict_matching_for_other_names_is_unchanged() {
        assert!(same_artwork_name(" Dune ", "dune"));
        assert!(!same_artwork_name("Dune (feat. X)", "Dune"));
        let movie =
            json!({"trackName": "Dune (Remastered)", "releaseDate": "1984-12-14T08:00:00Z"});
        assert!(!apple_artwork_matches(
            &movie,
            "movie",
            "Dune",
            None,
            Some("1984")
        ));
    }

    #[test]
    fn busy_responses_are_retried_twice_within_the_budget() {
        let start = Duration::ZERO;
        assert_eq!(
            retry_delay(0, 503, None, start),
            Some(Duration::from_millis(1500))
        );
        assert_eq!(
            retry_delay(1, 503, None, start),
            Some(Duration::from_secs(3))
        );
        assert_eq!(retry_delay(2, 503, None, start), None);
        assert_eq!(
            retry_delay(0, 429, Some("2"), start),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            retry_delay(0, 429, Some("120"), start),
            Some(Duration::from_secs(5))
        );
        assert_eq!(retry_delay(0, 404, None, start), None);
        assert_eq!(retry_delay(0, 500, None, start), None);
        assert_eq!(retry_delay(0, 200, None, start), None);
        assert_eq!(retry_delay(1, 503, None, Duration::from_secs(12)), None);
        assert!(retry_delay(1, 503, None, Duration::from_secs(10)).is_some());
    }

    #[test]
    fn retry_after_accepts_seconds_only() {
        assert_eq!(parse_retry_after(Some(" 3 ")), Some(Duration::from_secs(3)));
        assert_eq!(parse_retry_after(Some("0")), Some(Duration::ZERO));
        assert_eq!(parse_retry_after(Some("99")), Some(Duration::from_secs(5)));
        assert_eq!(
            parse_retry_after(Some("Wed, 21 Oct 2026 07:28:00 GMT")),
            None
        );
        assert_eq!(parse_retry_after(Some("-1")), None);
        assert_eq!(parse_retry_after(None), None);
    }

    #[test]
    fn apple_requests_are_spread_out_under_load() {
        let base = Instant::now();
        let window = Duration::from_secs(15);
        let mut history = VecDeque::new();
        assert_eq!(throttle_delay(&history, base, 5, window), Duration::ZERO);
        for _ in 0..4 {
            history.push_back(base);
        }
        assert_eq!(throttle_delay(&history, base, 5, window), Duration::ZERO);
        history.push_back(base);
        assert_eq!(throttle_delay(&history, base, 5, window), window);
        assert_eq!(
            throttle_delay(&history, base + Duration::from_secs(10), 5, window),
            Duration::from_secs(5)
        );
        assert_eq!(
            throttle_delay(&history, base + Duration::from_secs(20), 5, window),
            Duration::ZERO
        );
    }

    #[test]
    fn the_cover_cache_is_bounded_by_count_and_bytes() {
        let key = |n: usize| ArtworkKey::Icon(n.to_string());
        let mut cache = VecDeque::new();
        for n in 0..CACHE_MAX_ENTRIES {
            evict_for(&mut cache, 10);
            cache.push_back((key(n), "x".repeat(10)));
        }
        evict_for(&mut cache, 10);
        assert_eq!(cache.len(), CACHE_MAX_ENTRIES - 1);
        assert!(cache.iter().all(|(k, _)| k != &key(0)));

        let mut cache = VecDeque::new();
        cache.push_back((key(1), "x".repeat(CACHE_MAX_BYTES - 5)));
        cache.push_back((key(2), "x".repeat(3)));
        evict_for(&mut cache, 10);
        assert_eq!(cache.len(), 1);
        assert!(cache.iter().all(|(k, _)| k == &key(2)));
    }

    fn apple_song_fixture() -> Value {
        json!({"results": [
            {"trackName": "Song (Karaoke Version)", "artistName": "Karaoke Hits",
             "artworkUrl100": "https://is1-ssl.mzstatic.com/karaoke/100x100bb.jpg"},
            {"trackName": "Song (Live)", "artistName": "Singer",
             "artworkUrl100": "https://is1-ssl.mzstatic.com/live/100x100bb.jpg"},
            {"trackName": "Song - 2015 Remaster", "artistName": "Other feat. Singer",
             "artworkUrl100": "https://is1-ssl.mzstatic.com/relaxed/100x100bb.jpg"},
            {"trackName": "Song", "artistName": "Singer feat. Guest",
             "artworkUrl100": "https://is1-ssl.mzstatic.com/exact/100x100bb.jpg"},
            {"trackName": "Song", "artistName": "Singer Junior",
             "artworkUrl100": "https://is1-ssl.mzstatic.com/wrong/100x100bb.jpg"},
        ]})
    }

    #[test]
    fn apple_songs_prefer_exact_titles_and_reject_other_recordings() {
        let response = apple_song_fixture();
        assert_eq!(
            select_apple_artwork(&response, "song", "Song", Some("Singer"), None).as_deref(),
            Some("https://is1-ssl.mzstatic.com/exact/600x600bb.jpg")
        );
        let relaxed = json!({"results": [response["results"][0], response["results"][2]]});
        assert_eq!(
            select_apple_artwork(&relaxed, "song", "Song (feat. X)", Some("Singer"), None)
                .as_deref(),
            Some("https://is1-ssl.mzstatic.com/relaxed/600x600bb.jpg")
        );
        let only_variants = json!({"results": [response["results"][0], response["results"][1]]});
        assert_eq!(
            select_apple_artwork(&only_variants, "song", "Song", Some("Singer"), None),
            None
        );
        assert_eq!(
            select_apple_artwork(&response, "song", "Song", None, None),
            None
        );
    }

    #[test]
    fn apple_albums_match_on_the_collection_name() {
        let response = json!({"results": [
            {"collectionName": "Other Album", "artistName": "Singer",
             "artworkUrl100": "https://is1-ssl.mzstatic.com/other/100x100bb.jpg"},
            {"collectionName": "Album (Deluxe Edition)", "artistName": "Singer",
             "artworkUrl100": "https://is1-ssl.mzstatic.com/deluxe/100x100bb.jpg"},
        ]});
        assert_eq!(
            select_apple_artwork(&response, "album", "Album", Some("Singer"), None).as_deref(),
            Some("https://is1-ssl.mzstatic.com/deluxe/600x600bb.jpg")
        );
        assert_eq!(
            select_apple_artwork(&response, "album", "Album", Some("Nobody"), None),
            None
        );
        assert_eq!(
            select_apple_artwork(&response, "song", "Album", Some("Singer"), None),
            None
        );
    }

    #[test]
    fn musicbrainz_entries_match_credit_lists_and_exact_titles_come_first() {
        let response = json!({"recordings": [
            {"id": "relaxed", "title": "Song (2015 Remaster)", "artist-credit": [
                {"name": "Singer", "joinphrase": " & ", "artist": {"name": "Singer"}},
                {"name": "Guest", "artist": {"name": "Guest"}}]},
            {"id": "karaoke", "title": "Song (Karaoke)", "artist-credit": [
                {"name": "Singer", "artist": {"name": "Singer"}}]},
            {"id": "wrong", "title": "Song", "artist-credit": [
                {"name": "Singer Junior", "artist": {"name": "Singer Junior"}}]},
            {"id": "exact", "title": "Song", "artist-credit": [
                {"name": "Guest", "joinphrase": ", ", "artist": {"name": "Guest"}},
                {"artist": {"name": "Singer"}}]},
        ]});
        let ids: Vec<_> = musicbrainz_matches(&response, "recordings", "Song", "Singer")
            .into_iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["exact", "relaxed"]);
    }

    #[test]
    fn cleaned_titles_drop_credits_but_keep_identity() {
        assert_eq!(clean_title("Song (feat. X) - 2015 Remaster", &[]), "Song");
        assert_eq!(clean_title("Song - Live", &[]), "Song - Live");
        assert_eq!(clean_title("(Remastered)", &[]), "");
    }

    #[test]
    fn apple_waits_must_fit_the_callers_remaining_time() {
        let s = Duration::from_secs;
        assert!(wait_fits(Duration::ZERO, s(3)));
        assert!(!wait_fits(Duration::ZERO, s(2)));
        assert!(wait_fits(s(5), s(8)));
        assert!(!wait_fits(s(5), s(7)));
        assert!(!wait_fits(s(13), s(60)));
    }

    #[test]
    fn a_dropped_apple_slot_is_given_back_and_a_used_one_is_kept() {
        let at = Instant::now() + Duration::from_secs(3600);
        APPLE_HISTORY.lock().unwrap().push_back(at);
        drop(AppleSlot { at, used: false });
        assert!(!APPLE_HISTORY.lock().unwrap().contains(&at));
        APPLE_HISTORY.lock().unwrap().push_back(at);
        drop(AppleSlot { at, used: true });
        let mut history = APPLE_HISTORY.lock().unwrap();
        assert!(history.contains(&at));
        history.retain(|start| *start != at);
    }

    #[test]
    fn unknown_kinds_are_rejected_before_any_cache_lookup() {
        let result = tauri::async_runtime::block_on(find_artwork(
            "bogus".into(),
            "Name".into(),
            None,
            None,
            None,
        ));
        assert_eq!(result, None);
    }
}

#[cfg(test)]
mod musicbrainz_tests {
    use super::*;

    #[test]
    fn release_search_accepts_a_link_and_quotes_typed_text() {
        let mbid = "e32a3f0b-1c19-3170-bb1c-650893774744";
        let link = format!("https://musicbrainz.org/release/{mbid}?view=cover");
        assert_eq!(
            release_search_query(&link, "Other artist"),
            format!("reid:{mbid}")
        );
        assert_eq!(
            release_search_query(r#"Title" OR *:*\test"#, "Miami Band"),
            r#"release:"Title\" OR *:*\\test" AND (artist:"Miami Band" OR artistname:"Miami Band")"#
        );
        assert!(!valid_musicbrainz_id(
            "e32-a3f0b1c19-3170-bb1c-650893774744"
        ));
    }
}
