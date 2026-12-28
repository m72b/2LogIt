//! Browser helper mode of the engine executable (Feature 5, ADR 0009).
//!
//! The browser starts `2logit-engine.exe` for our extension (native
//! messaging) and talks to it over stdin: a 4-byte little-endian length, then
//! that much JSON, `{"host": "example.com"}` or `{"host": null}`. The helper
//! passes the host name on to the running engine through the engine's pipe
//! and does nothing else: no log, no file, no start of the engine, nothing
//! sent back to the browser. It ends when the browser closes stdin, on a
//! malformed message, when the engine cannot be reached and when it says
//! website tracking is off. The browser runs a copy of the executable (see
//! the dashboard's `browser.rs`), so it never locks the installed engine.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::process::ExitCode;

use serde::Deserialize;
use twologit_core::web::{CHROME_EXTENSION_IDS, FIREFOX_EXTENSION_ID, site_of_host};
use twologit_ipc::Client;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

/// A host name has at most 253 characters.
const MAX_MESSAGE: usize = 1024;
/// Programs a browser may put between itself and the helper.
const WRAPPERS: &[&str] = &["cmd.exe", "conhost.exe"];

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message {
    host: Option<String>,
}

/// Whether a browser started this process for our extension. Chrome and Edge
/// pass the extension's origin first; Firefox passes the path of the host
/// manifest, then the extension's id.
pub fn is_browser_launch(args: &[OsString]) -> bool {
    let chrome = |a: &OsString| {
        CHROME_EXTENSION_IDS
            .iter()
            .any(|id| *a == *format!("chrome-extension://{id}/"))
    };
    args.first().is_some_and(chrome) || (args.len() == 2 && args[1] == *FIREFOX_EXTENSION_ID)
}

/// Relay until the browser closes the connection.
pub fn run() -> ExitCode {
    let (Some(browser), Ok(pipe)) = (parent_browser(), twologit_ipc::pipe_name_for_current_user())
    else {
        return ExitCode::FAILURE;
    };
    if relay(&mut std::io::stdin().lock(), &browser, &pipe) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Pass messages from `input` on to the engine at `pipe`. False after a
/// malformed message.
pub fn relay(input: &mut impl Read, browser: &str, pipe: &str) -> bool {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return false;
    };
    let report = |host: Option<String>| {
        runtime.block_on(async {
            let mut client = Client::connect(pipe).await.ok()?;
            client
                .report_site(browser.to_owned(), std::process::id(), host)
                .await
                .ok()
        })
    };
    let clean = loop {
        match read_message(input) {
            Ok(Some(message)) => {
                let site = message.host.as_deref().and_then(site_of_host);
                // Not running, or another version after an update: end, so
                // that the extension starts the current helper later.
                if report(site) != Some(true) {
                    return true;
                }
            }
            Ok(None) => break true,
            Err(_) => break false,
        }
    };
    report(None);
    clean
}

/// The next message, or `None` when the browser closed the connection.
fn read_message(input: &mut impl Read) -> std::io::Result<Option<Message>> {
    let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_MESSAGE {
        return Err(invalid());
    }
    let mut body = vec![0u8; len];
    input.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|_| invalid())
}

/// Executable name of the browser that started this process: the key under
/// which the application tracker knows it.
fn parent_browser() -> Option<String> {
    first_browser(&processes(), std::process::id())
}

fn first_browser(processes: &HashMap<u32, (u32, String)>, own_pid: u32) -> Option<String> {
    let mut pid = own_pid;
    for _ in 0..4 {
        pid = processes.get(&pid)?.0;
        let name = &processes.get(&pid)?.1;
        if !WRAPPERS.contains(&name.as_str()) {
            return Some(name.clone());
        }
    }
    None
}

/// Every process: id -> (parent id, lowercase executable name).
fn processes() -> HashMap<u32, (u32, String)> {
    let mut found = HashMap::new();
    // SAFETY: plain snapshot; the handle is closed below.
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return found;
    };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: valid snapshot handle and entry with its size set.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while more {
        let end = entry.szExeFile.iter().position(|&c| c == 0);
        let name = &entry.szExeFile[..end.unwrap_or(entry.szExeFile.len())];
        found.insert(
            entry.th32ProcessID,
            (
                entry.th32ParentProcessID,
                String::from_utf16_lossy(name).to_lowercase(),
            ),
        );
        // SAFETY: as above.
        more = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }
    // SAFETY: the handle opened above, closed once.
    let _ = unsafe { CloseHandle(snapshot) };
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(body: &str) -> Vec<u8> {
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(body.as_bytes());
        out
    }

    #[test]
    fn only_our_extension_starts_the_helper() {
        let args = |list: &[&str]| -> Vec<OsString> { list.iter().map(OsString::from).collect() };
        for id in CHROME_EXTENSION_IDS {
            // 32 letters from a to p, or Chrome rejects the registration.
            assert!(id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b)));
            let ours = format!("chrome-extension://{id}/");
            assert!(is_browser_launch(&args(&[&ours])));
            assert!(is_browser_launch(&args(&[&ours, "--parent-window=0"])));
        }
        assert!(is_browser_launch(&args(&[
            r"C:\x\native-firefox.json",
            FIREFOX_EXTENSION_ID
        ])));
        for other in [
            &[][..],
            &["--autostart"],
            &["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/"],
            &[r"C:\x\native-firefox.json", "other@example.org"],
        ] {
            assert!(!is_browser_launch(&args(other)), "{other:?}");
        }
    }

    #[test]
    fn messages_are_strict() {
        let mut two = frame(r#"{"host":"example.com"}"#);
        two.extend(frame(r#"{"host":null}"#));
        let mut input = two.as_slice();
        let host = |h: Option<&str>| {
            Some(Message {
                host: h.map(Into::into),
            })
        };
        assert_eq!(read_message(&mut input).unwrap(), host(Some("example.com")));
        assert_eq!(read_message(&mut input).unwrap(), host(None));
        assert_eq!(read_message(&mut input).unwrap(), None);

        let long = format!(r#"{{"host":"{}"}}"#, "a".repeat(MAX_MESSAGE));
        for bad in [
            frame(""),
            frame("x"),
            frame(r#"{"host":"a.example","url":"https://a.example/secret"}"#),
            frame(&long),
            vec![0xff, 0xff, 0xff, 0xff],
            frame(r#"{"host":null}"#)[..8].to_vec(),
        ] {
            assert!(read_message(&mut bad.as_slice()).is_err());
        }
    }

    #[test]
    fn the_browser_is_found_behind_a_command_shell() {
        let table = HashMap::from([
            (5, (4, "2logit-engine.exe".to_owned())),
            (4, (3, "cmd.exe".to_owned())),
            (3, (1, "chrome.exe".to_owned())),
        ]);
        assert_eq!(first_browser(&table, 5).as_deref(), Some("chrome.exe"));
        assert_eq!(first_browser(&table, 3), None);
        assert!(parent_browser().is_some());
    }
}
