//! "Add to Stremio": opens Stremio's own install window for the local add-on.
//!
//! The page passes nothing. The address comes from the engine's own status and
//! must be exactly `http://127.0.0.1:<port>/manifest.json`. Stremio is opened
//! with `stremio:///addons?addon=<address>`: the usual `stremio://127.0.0.1...`
//! form would make Stremio use `https`, and the local listener speaks `http`.

use std::time::Duration;

use twologit_ipc::Client;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, KEY_READ, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};
use windows::core::HSTRING;

use crate::{CmdResult, CommandError, open_in_browser};

const ADDRESS_START: &str = "http://127.0.0.1:";
const ADDRESS_END: &str = "/manifest.json";
/// How long to wait for the listener after the add-on was switched on.
const LISTENER_WAIT: Duration = Duration::from_millis(300);
const LISTENER_TRIES: u32 = 10;

fn failure(message: &str) -> CommandError {
    CommandError {
        code: "stremio_error",
        message: message.to_owned(),
    }
}

/// The link that opens Stremio's install window for `addon_url`, which must be
/// exactly `http://127.0.0.1:<port>/manifest.json` with a port from 1024 up.
pub fn install_link(addon_url: &str) -> Option<String> {
    let port = addon_url
        .strip_prefix(ADDRESS_START)?
        .strip_suffix(ADDRESS_END)?;
    let number: u16 = port.parse().ok()?;
    // No signs, spaces or leading zeros: the text is the number as written.
    if number < 1024 || number.to_string() != port {
        return None;
    }
    let mut link = String::from("stremio:///addons?addon=");
    for byte in addon_url.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            link.push(char::from(byte));
        } else {
            link.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(link)
}

/// Whether Windows has a handler for `<scheme>:` links (the key under
/// `HKEY_CLASSES_ROOT` that has a `URL Protocol` value).
fn scheme_registered(scheme: &str) -> bool {
    let mut key = HKEY::default();
    // SAFETY: valid NUL-terminated string and out pointer.
    let opened = unsafe {
        RegOpenKeyExW(
            HKEY_CLASSES_ROOT,
            &HSTRING::from(scheme),
            None,
            KEY_READ,
            &mut key,
        )
    };
    if opened != ERROR_SUCCESS {
        return false;
    }
    // SAFETY: the key is open; only the existence of the value is asked.
    let found =
        unsafe { RegQueryValueExW(key, &HSTRING::from("URL Protocol"), None, None, None, None) }
            == ERROR_SUCCESS;
    // SAFETY: opened above and closed exactly once.
    unsafe {
        let _ = RegCloseKey(key);
    }
    found
}

/// Opens Stremio's window that asks whether to install the local add-on.
#[tauri::command]
pub async fn add_to_stremio() -> CmdResult<()> {
    let mut client = Client::connect_current_user().await?;
    let mut status = client.stremio_status().await?;
    for _ in 0..LISTENER_TRIES {
        if !status.enabled || status.listening {
            break;
        }
        tokio::time::sleep(LISTENER_WAIT).await;
        status = client.stremio_status().await?;
    }
    if !status.enabled {
        return Err(failure("The add-on is off. Turn it on first."));
    }
    if !status.listening {
        return Err(failure(&match status.error {
            Some(error) => format!("The add-on could not start: {error}"),
            None => "The add-on is not listening yet. Try again in a moment.".to_owned(),
        }));
    }
    let link = status
        .addon_url
        .as_deref()
        .and_then(install_link)
        .ok_or_else(|| failure("The add-on has no usable address."))?;
    if !scheme_registered("stremio") {
        return Err(failure(
            "Stremio does not seem to be installed on this PC. Install it, or add the address by hand.",
        ));
    }
    if !open_in_browser(&link) {
        return Err(failure("Stremio could not be opened."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_link_holds_the_encoded_address_and_nothing_else() {
        assert_eq!(
            install_link("http://127.0.0.1:47710/manifest.json").as_deref(),
            Some("stremio:///addons?addon=http%3A%2F%2F127.0.0.1%3A47710%2Fmanifest.json")
        );
        assert!(install_link("http://127.0.0.1:1024/manifest.json").is_some());
        assert!(install_link("http://127.0.0.1:65535/manifest.json").is_some());
    }

    #[test]
    fn only_the_exact_local_address_is_accepted() {
        for bad in [
            "",
            "http://127.0.0.1:1023/manifest.json",
            "http://127.0.0.1:65536/manifest.json",
            "http://127.0.0.1:047710/manifest.json",
            "http://127.0.0.1:+47710/manifest.json",
            "http://127.0.0.1:/manifest.json",
            "http://127.0.0.1:47710/manifest.json?x=1",
            "http://127.0.0.1:47710/manifest.json/",
            "http://127.0.0.1:47710/other.json",
            "http://127.0.0.1:47710",
            "https://127.0.0.1:47710/manifest.json",
            "http://localhost:47710/manifest.json",
            "http://127.0.0.2:47710/manifest.json",
            "http://user@127.0.0.1:47710/manifest.json",
            "http://127.0.0.1:47710@evil.example/manifest.json",
            "http://127.0.0.1:47710/x/../manifest.json",
            "http://127.0.0.1:47710/manifest.json ",
            " http://127.0.0.1:47710/manifest.json",
            "HTTP://127.0.0.1:47710/manifest.json",
            "stremio://127.0.0.1:47710/manifest.json",
            "http://127.0.0.1:4771a/manifest.json",
        ] {
            assert_eq!(install_link(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_unknown_scheme_is_not_registered() {
        assert!(!scheme_registered("twologit-no-such-scheme-for-tests"));
    }
}
