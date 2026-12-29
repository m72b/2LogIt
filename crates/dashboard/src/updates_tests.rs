//! Updates against a release server of our own on this PC. The signed file is
//! the release scripts' fixture (`.github/scripts/fixtures`): signed for
//! version 1.2.3 with a key that was thrown away.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

use tauri::test::{MockRuntime, mock_builder, mock_context, noop_assets};

use super::*;

const KEY: &str = include_str!("../../../.github/scripts/fixtures/payload.pub");
const SIGNATURE: &str = include_str!("../../../.github/scripts/fixtures/payload.txt.sig");
const INSTALLER: &[u8] = include_bytes!("../../../.github/scripts/fixtures/payload.txt");

type Pages = Arc<Mutex<HashMap<String, (u16, String, Vec<u8>)>>>;

/// A web server that answers with fixed pages (status, `Location`, body).
struct Server {
    root: &'static str,
    pages: Pages,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap()).leak();
        let (pages, asked) = (Pages::default(), Arc::<Mutex<Vec<String>>>::default());
        let (p, a) = (pages.clone(), asked.clone());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let head = String::from_utf8_lossy(&head).into_owned();
                let path = head.split(' ').nth(1).unwrap_or("").to_owned();
                a.lock().unwrap().push(head);
                let (status, location, body) = p.lock().unwrap().get(&path).cloned().unwrap_or((
                    404,
                    String::new(),
                    Vec::new(),
                ));
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nLocation: {location}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(&body);
            }
        });
        Self { root, pages, asked }
    }

    fn page(&self, path: &str, status: u16, location: &str, body: &[u8]) {
        self.pages
            .lock()
            .unwrap()
            .insert(path.into(), (status, location.into(), body.into()));
    }

    /// Announce `version` with its installer at `url`.
    fn announce(&self, version: &str, url: &str) {
        let manifest = serde_json::json!({
            "version": version,
            "notes": "Fixes\u{202E}\r\n<b>one</b>",
            "platforms": {"windows-x86_64": {"url": url, "signature": SIGNATURE.trim()}},
        });
        self.page("/latest.json", 200, "", manifest.to_string().as_bytes());
    }

    fn file(&self, version: &str) -> String {
        format!("{}/files/v{version}/setup.exe", self.root)
    }

    fn source(&self) -> Source {
        Source {
            latest: format!("{}/latest.json", self.root).leak(),
            files: format!("{}/files/", self.root),
            may_redirect_to: |url| url.host_str() == Some("127.0.0.1"),
        }
    }
}

fn app(version: &str) -> tauri::App<MockRuntime> {
    let mut context = mock_context(noop_assets());
    context.package_info_mut().version = version.parse().unwrap();
    context.config_mut().plugins.0.insert(
        "updater".into(),
        serde_json::json!({"pubkey": KEY.trim(), "requireSignedVersion": true}),
    );
    mock_builder()
        .plugin(tauri_plugin_updater::Builder::new().build())
        .build(context)
        .unwrap()
}

fn wait<F: Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(f)
}

/// Check and download as version 1.0.0.
fn fetch(server: &Server) -> Result<Vec<u8>, Failure> {
    let app = app("1.0.0");
    wait(async {
        let update = check(app.handle(), &server.source())
            .await?
            .expect("an update");
        download(&update, MAX_INSTALLER_BYTES, |_, _| {}).await
    })
}

#[test]
fn a_signed_newer_release_is_found_and_downloaded() {
    let s = Server::start();
    s.announce("1.2.3", &s.file("1.2.3"));
    // Through a redirect, as on GitHub.
    s.page("/files/v1.2.3/setup.exe", 302, "/stored/abc", b"");
    s.page("/stored/abc", 200, "", INSTALLER);
    let app = app("1.0.0");
    let mut seen = Vec::new();
    let bytes = wait(async {
        let update = check(app.handle(), &s.source()).await.unwrap().unwrap();
        assert_eq!(
            Found::of(&update),
            Found {
                version: "1.2.3".into(),
                notes: Some("Fixes\n<b>one</b>".into()),
            }
        );
        download(&update, MAX_INSTALLER_BYTES, |n, total| {
            seen.push((n, total));
        })
        .await
        .unwrap()
    });
    assert_eq!(bytes, INSTALLER);
    let size = INSTALLER.len() as u64;
    assert_eq!(seen.last(), Some(&(size, Some(size))));
    // Neither our version nor anything about this PC is sent.
    for head in s.asked.lock().unwrap().iter() {
        assert!(!head.contains("1.0.0") && !head.contains('?'), "{head}");
        assert!(!head.to_lowercase().contains("cookie"), "{head}");
    }
}

#[test]
fn only_the_version_the_user_saw_is_installed() {
    let s = Server::start();
    s.announce("1.2.3", &s.file("1.2.3"));
    let app = app("1.0.0");
    let found = wait(check(app.handle(), &s.source())).unwrap();
    assert!(chosen(found.clone(), "1.2.3").is_ok());
    assert!(matches!(chosen(found, "1.2.2"), Err(Failure::NothingFound)));
    assert!(matches!(chosen(None, "1.2.3"), Err(Failure::NothingFound)));
}

/// The plugin's own way of opening the app again would pass on our command
/// line, which a `2logit:` link controls.
#[test]
fn our_command_line_never_reaches_the_installer() {
    let code = include_str!("updates.rs").replace("\r\n", "\n");
    assert_eq!(code.matches(".updater_builder()").count(), 1);
    assert!(code.contains(".restart_after_install(false)\n        .installer_arg(\"/R\")"));
}

#[test]
fn old_installers_are_removed_and_nothing_else() {
    let temp = std::env::temp_dir().join(format!("2logit-old-installers-{}", std::process::id()));
    let old = temp.join("2LogIt-0.9.1-updater-abc");
    let others = [
        temp.join("2LogIt-notes"),
        temp.join("Other-0.9.1-updater-abc"),
    ];
    for dir in others.iter().chain([&old]) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("setup.exe"), "x").unwrap();
    }
    remove_old_installers(&temp);
    assert!(!old.exists() && others.iter().all(|d| d.exists()));
    std::fs::remove_dir_all(&temp).unwrap();
}

#[test]
fn older_and_equal_releases_are_no_updates() {
    let s = Server::start();
    s.announce("1.2.3", &s.file("1.2.3"));
    for version in ["1.2.3", "1.2.4", "2.0.0", "1.2.3+build.5"] {
        let app = app(version);
        let found = wait(check(app.handle(), &s.source())).unwrap();
        assert!(found.is_none(), "{version}");
    }
}

#[test]
fn a_signature_for_another_version_or_file_is_refused() {
    let s = Server::start();
    // The genuine 1.2.3 dressed up as something newer.
    s.announce("9.0.0", &s.file("9.0.0"));
    s.page("/files/v9.0.0/setup.exe", 200, "", INSTALLER);
    assert_eq!(fetch(&s), Err(Failure::BadSignature));
    // Another file under the right version.
    s.announce("1.2.3", &s.file("1.2.3"));
    s.page("/files/v1.2.3/setup.exe", 200, "", b"something else");
    assert_eq!(fetch(&s), Err(Failure::BadSignature));
}

#[test]
fn a_build_with_another_or_no_key_accepts_nothing() {
    let s = Server::start();
    s.announce("1.2.3", &s.file("1.2.3"));
    s.page("/files/v1.2.3/setup.exe", 200, "", INSTALLER);
    // GameLobbies' key is a valid one, but not the one that signed.
    let other = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAzN0M2RDRFQzk4ODVGMDQKUldRRVg0akpUbTE4QTQ2a2FrM0F2eisyQkFnTXkzYXc5S1g4aEZ5R25tTUwxa2FoU25Ja1M5ci8K";
    for key in [other, ""] {
        let app = app("1.0.0");
        let result = wait(async {
            let update = app
                .updater_builder()
                .pubkey(key)
                .endpoints(vec![Url::parse(s.source().latest).unwrap()])
                .unwrap()
                .build()
                .unwrap()
                .check()
                .await
                .unwrap()
                .unwrap();
            download(&update, MAX_INSTALLER_BYTES, |_, _| {}).await
        });
        assert_eq!(result, Err(Failure::BadSignature), "{key:?}");
    }
}

#[test]
fn an_installer_from_elsewhere_is_never_downloaded() {
    let s = Server::start();
    for url in [
        "http://127.0.0.2:9/files/v1.2.3/setup.exe".to_owned(),
        // Another release, another folder, a way out, a query.
        s.file("1.2.2"),
        format!("{}/other/v1.2.3/setup.exe", s.root),
        format!("{}/files/v1.2.3/../../other/setup.exe", s.root),
        format!("{}/files/v1.2.3/%2e%2e/setup.exe", s.root),
        format!("{}/files/v1.2.3/setup.exe?x=1", s.root),
    ] {
        s.announce("1.2.3", &url);
        assert_eq!(fetch(&s), Err(Failure::Untrusted), "{url}");
    }
    // The address is right but leads away.
    s.announce("1.2.3", &s.file("1.2.3"));
    s.page(
        "/files/v1.2.3/setup.exe",
        302,
        "http://localhost:9/setup.exe",
        b"",
    );
    assert_eq!(fetch(&s), Err(Failure::Untrusted));
    assert!(s.asked.lock().unwrap().iter().all(|h| !h.contains("other")));
}

#[test]
fn failures_of_the_server_are_told_apart() {
    let s = Server::start();
    assert_eq!(fetch(&s), Err(Failure::NoRelease));
    s.page("/latest.json", 200, "", b"<html>");
    assert_eq!(fetch(&s), Err(Failure::BadAnswer));
    s.page("/latest.json", 200, "", b"{\"version\":\"1.2.3\"}");
    assert_eq!(fetch(&s), Err(Failure::BadAnswer));
    s.announce("1.2.3", &s.file("1.2.3"));
    assert_eq!(fetch(&s), Err(Failure::Download));

    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let gone = Source {
        latest: format!("http://127.0.0.1:{port}/latest.json").leak(),
        ..s.source()
    };
    let app = app("1.0.0");
    let result = wait(check(app.handle(), &gone)).map(|u| u.is_some());
    assert_eq!(result, Err(Failure::Offline));
}

#[test]
fn a_huge_download_is_cut_off() {
    let s = Server::start();
    s.announce("1.2.3", &s.file("1.2.3"));
    s.page("/files/v1.2.3/setup.exe", 200, "", &vec![0; 300_000]);
    let app = app("1.0.0");
    let result = wait(async {
        let update = check(app.handle(), &s.source()).await.unwrap().unwrap();
        download(&update, 100_000, |n, _| assert!(n <= 100_000)).await
    });
    assert_eq!(result, Err(Failure::TooLarge));
}

#[test]
fn only_this_apps_releases_on_github_are_accepted() {
    let github = Source::github();
    let has = |url: &str, version| github.has(&Url::parse(url).unwrap(), version);
    let good = "https://github.com/m72b/2LogIt/releases/download/v0.9.1/2LogIt_0.9.1_x64-setup.exe";
    assert!(has(good, "0.9.1"));
    assert!(!has(good, "0.9.2"));
    for bad in [
        "http://github.com/m72b/2LogIt/releases/download/v0.9.1/a.exe",
        "https://github.com.evil.example/m72b/2LogIt/releases/download/v0.9.1/a.exe",
        "https://user@github.com/m72b/2LogIt/releases/download/v0.9.1/a.exe",
        "https://github.com:444/m72b/2LogIt/releases/download/v0.9.1/a.exe",
        "https://github.com/m72b/GameLobbies/releases/download/v0.9.1/a.exe",
        "https://github.com/m72b/2LogIt/releases/download/v0.9.1/",
        "https://github.com/m72b/2LogIt/releases/download/v0.9.1/x/a.exe",
    ] {
        assert!(!has(bad, "0.9.1"), "{bad}");
    }
    for (url, ok) in [
        ("https://release-assets.githubusercontent.com/x?sig=1", true),
        ("https://github.com/m72b/2LogIt", true),
        ("http://release-assets.githubusercontent.com/x", false),
        ("https://githubusercontent.com.evil.example/x", false),
        ("https://evilgithubusercontent.com/x", false),
        ("https://objects.githubusercontent.com:8443/x", false),
    ] {
        assert_eq!(is_github(&Url::parse(url).unwrap()), ok, "{url}");
    }
}

/// The settings the release workflow and this code rely on.
#[test]
fn the_configuration_is_strict() {
    let config: serde_json::Value =
        serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
    let updater = &config["plugins"]["updater"];
    assert_eq!(updater["requireSignedVersion"], true);
    assert_eq!(updater["windows"]["installMode"], "passive");
    assert_eq!(updater["endpoints"][0], Source::github().latest);
    let text = updater.to_string();
    assert!(!text.contains("dangerous") && !text.contains("allowDowngrades"));
    // The page cannot reach the plugin, only the commands in this file.
    assert!(!include_str!("../capabilities/default.json").contains("updater:"));
}

#[test]
fn the_daily_check_needs_consent_and_a_day() {
    let now = 1_800_000_000;
    assert!(check_is_due(Some(true), None, now));
    assert!(check_is_due(Some(true), Some(now - DAY_SECS), now));
    assert!(
        check_is_due(Some(true), Some(now + 5), now),
        "clock set back"
    );
    assert!(!check_is_due(Some(true), Some(now - DAY_SECS + 1), now));
    assert!(!check_is_due(Some(false), None, now));
    assert!(!check_is_due(None, None, now), "not asked yet");
}

#[test]
fn the_choice_is_remembered() {
    let p = Preferences {
        key: format!(r"Software\2LogIt-test-updates-{}", std::process::id()),
    };
    assert_eq!((p.daily(), p.last_check()), (None, None));
    assert!(p.set_daily(true).is_ok());
    p.set_last_check(1_800_000_000);
    assert_eq!(
        (p.daily(), p.last_check()),
        (Some(true), Some(1_800_000_000))
    );
    assert!(p.set_daily(false).is_ok());
    assert_eq!(p.daily(), Some(false));
    crate::autostart::delete_tree(&p.key);
}

#[test]
fn notes_become_short_plain_text() {
    assert_eq!(plain_notes(" \r\n\u{7} "), None);
    assert_eq!(
        plain_notes("a\u{1b}[31mb\r\nc").as_deref(),
        Some("a[31mb\nc")
    );
    let long = plain_notes(&"\u{e9}".repeat(9000)).unwrap();
    assert_eq!(long.chars().count(), MAX_NOTES_CHARS + 1);
}

#[test]
fn a_failed_copy_stops_the_update() {
    let system = Path::new(r"C:\Windows\System32");
    let limit = Duration::from_secs(20);
    // Does not know the flag: ends with an error.
    assert_eq!(
        copy_database(&system.join("where.exe"), limit),
        Err(Failure::Copy)
    );
    assert_eq!(
        copy_database(Path::new(r"C:\missing\2logit-engine.exe"), limit),
        Err(Failure::Copy)
    );
}
