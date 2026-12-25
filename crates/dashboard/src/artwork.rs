use std::{collections::VecDeque, sync::Mutex, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;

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

fn cache_artwork(key: ArtworkKey, data: String) -> String {
    if let Ok(mut cache) = ARTWORK_CACHE.lock()
        && !cache.iter().any(|(candidate, _)| candidate == &key)
    {
        if cache.len() == 12 {
            cache.pop_front();
        }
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
    tauri::async_runtime::spawn_blocking(move || {
        let path = running_executable_path(&exe)?;
        let png = executable_icon(&path)?;
        let data = format!("data:image/png;base64,{}", STANDARD.encode(png));
        Some(cache_artwork(key, data))
    })
    .await
    .ok()
    .flatten()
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
            if url.starts_with("https://upload.wikimedia.org/") {
                return Some(url.to_owned());
            }
        }
    }
    None
}

#[tauri::command]
pub async fn find_artwork(
    kind: String,
    name: String,
    artist: Option<String>,
    steam_id: Option<String>,
) -> Option<String> {
    let name = name.trim();
    if !valid_artwork_name(name) {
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
    let client = artwork_client()?;
    let data = tokio::time::timeout(Duration::from_secs(10), async {
        match kind.as_str() {
            "music" => {
                let url = apple_artwork(client, "song", name, Some(artist?), None).await?;
                fetch_online_image(client, &url).await
            }
            "game" if steam_id.is_some() => {
                fetch_online_image(client, &steam_header_url(steam_id?)).await
            }
            "game" | "movie" | "show" => {
                let (title, year) = title_and_year(name)?;
                if let Some(url) = wikidata_artwork(client, &kind, title, Some(year)).await
                    && let Some(data) = fetch_online_image(client, &url).await
                {
                    return Some(data);
                }
                let entity = match kind.as_str() {
                    "movie" => "movie",
                    "show" => "tvSeason",
                    _ => return None,
                };
                let url = apple_artwork(client, entity, title, None, Some(year)).await?;
                fetch_online_image(client, &url).await
            }
            "app" | "website" | "artist" => {
                let url = wikidata_artwork(client, &kind, name, None).await?;
                fetch_online_image(client, &url).await
            }
            _ => None,
        }
    })
    .await
    .ok()??;
    Some(cache_artwork(key, data))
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

fn artwork_client() -> Option<&'static reqwest::Client> {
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

fn apple_artwork_matches(
    item: &Value,
    entity: &str,
    title: &str,
    artist: Option<&str>,
    year: Option<&str>,
) -> bool {
    let title_key = if entity == "tvSeason" {
        "collectionName"
    } else {
        "trackName"
    };
    item[title_key]
        .as_str()
        .is_some_and(|name| same_artwork_name(name, title))
        && match (entity, artist, year) {
            ("song", Some(artist), _) => item["artistName"]
                .as_str()
                .is_some_and(|name| same_artwork_name(name, artist)),
            ("movie" | "tvSeason", _, Some(year)) => item["releaseDate"]
                .as_str()
                .and_then(|date| date.split_once('-'))
                .is_some_and(|(release_year, _)| release_year == year),
            _ => false,
        }
}

async fn apple_artwork(
    client: &reqwest::Client,
    entity: &str,
    title: &str,
    artist: Option<&str>,
    year: Option<&str>,
) -> Option<String> {
    let terms = artist.map_or_else(|| title.to_owned(), |artist| format!("{artist} {title}"));
    let response = artwork_json(client.get("https://itunes.apple.com/search").query(&[
        ("term", terms.as_str()),
        ("entity", entity),
        ("limit", "20"),
    ]))
    .await?;
    let item = response["results"]
        .as_array()?
        .iter()
        .find(|item| apple_artwork_matches(item, entity, title, artist, year))?;
    Some(
        item["artworkUrl100"]
            .as_str()?
            .replace("100x100bb", "600x600bb"),
    )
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
        "upload.wikimedia.org" | "shared.akamai.steamstatic.com" | "images.metahub.space"
    ) || host.starts_with("is") && host.ends_with(".mzstatic.com"))
    .then_some(url)
}

async fn fetch_online_image(client: &reqwest::Client, url: &str) -> Option<String> {
    let url = approved_image_url(url)?;
    export_image_data(client, url.as_str()).await
}

async fn steam_game_cover(client: &reqwest::Client, query: &str) -> Option<String> {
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
    items
        .next()
        .is_none()
        .then(|| steam_header_url(&id.to_string()))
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
        return musicbrainz_cover(&client, "release", &id).await;
    }
    let (field, response_key, url, title) = if let Some(album) = album.as_deref() {
        (
            "releasegroup",
            "release-groups",
            "https://musicbrainz.org/ws/2/release-group/",
            album.trim(),
        )
    } else {
        (
            "recording",
            "recordings",
            "https://musicbrainz.org/ws/2/recording/",
            track.as_deref()?.trim(),
        )
    };
    let artist = artist.trim();
    if title.is_empty() || artist.is_empty() || !valid_musicbrainz_terms(title, artist) {
        return None;
    }
    let query = format!(
        "{field}:\"{}\" AND artistname:\"{}\"",
        musicbrainz_term(title),
        musicbrainz_term(artist)
    );
    let response = musicbrainz_search(&client, url, &query, "10").await?;
    let title_key = normalized(title);
    let artist_key = normalized(artist);
    let entry = response[response_key]
        .as_array()?
        .iter()
        .filter(|entry| {
            entry["title"]
                .as_str()
                .is_some_and(|title| normalized(title) == title_key)
                && entry["artist-credit"].as_array().is_some_and(|credits| {
                    credits.iter().any(|credit| {
                        [credit["name"].as_str(), credit["artist"]["name"].as_str()]
                            .into_iter()
                            .flatten()
                            .any(|name| normalized(name) == artist_key)
                    })
                })
        })
        .take(2);
    for group in entry {
        let releases = group["releases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|release| release["id"].as_str().map(|id| ("release", id)))
            .take(2);
        let group_id = if field == "releasegroup" {
            group["id"].as_str()
        } else {
            None
        };
        for (kind, id) in group_id
            .map(|id| ("release-group", id))
            .into_iter()
            .chain(releases)
        {
            if let Some(data) = musicbrainz_cover(&client, kind, id).await {
                return Some(data);
            }
        }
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
    let response = musicbrainz_search(
        &musicbrainz_client()?,
        "https://musicbrainz.org/ws/2/release/",
        &query,
        "25",
    )
    .await?;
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

    let mut next = NEXT_SEARCH.lock().await;
    if let Some(when) = *next {
        tokio::time::sleep_until(when).await;
    }
    let result = client
        .get(url)
        .query(&[("query", query), ("fmt", "json"), ("limit", limit)])
        .send()
        .await;
    *next = Some(Instant::now() + Duration::from_secs(1));
    drop(next);
    let bytes = artwork_response_bytes(result.ok()?).await?;
    serde_json::from_slice(&bytes).ok()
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

#[tauri::command]
pub async fn calendar_highlight_art(kind: String, name: String) -> Option<String> {
    let name = name.trim();
    if !valid_artwork_name(name) || !matches!(kind.as_str(), "artist" | "game") {
        return None;
    }
    let client = artwork_client()?;
    tokio::time::timeout(Duration::from_secs(10), async {
        if kind == "game"
            && let Some(url) = steam_game_cover(client, name).await
            && let Some(image) = fetch_online_image(client, &url).await
        {
            return Some(image);
        }
        let url = wikidata_artwork(client, &kind, name, None).await?;
        fetch_online_image(client, &url).await
    })
    .await
    .ok()?
}

async fn artwork_response_bytes(mut response: reqwest::Response) -> Option<Vec<u8>> {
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
    let mime = if bytes.starts_with(b"\xff\xd8\xff") {
        "image/jpeg"
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        "image/png"
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        "image/webp"
    } else {
        return None;
    };
    Some(format!("data:{mime};base64,{}", STANDARD.encode(bytes)))
}

#[cfg(test)]
mod artwork_tests {
    use super::*;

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
