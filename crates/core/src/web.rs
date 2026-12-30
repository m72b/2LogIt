//! Website tracking (Feature 5, ADR 0009): the names the browser extension,
//! the engine and the dashboard agree on, and what counts as a site.

/// Native messaging host name the extension connects to.
pub const NATIVE_HOST: &str = "app.twologit.browser";
/// Ids of the extension for Chrome, Edge and Brave: loaded from the folder
/// 2LogIt writes (fixed by `key` in its manifest), and from the Chrome Web
/// Store (given by Google).
pub const CHROME_EXTENSION_IDS: [&str; 2] = [
    "kfbogfoagkjpciadfdcjfhpllajlpohi",
    CHROME_STORE_EXTENSION_ID,
];
/// The published extension in the Chrome Web Store.
pub const CHROME_STORE_EXTENSION_ID: &str = "cgbpjfgepggnbalcbbniahmjpkadolma";
/// Id of the Firefox extension (`gecko.id` in its manifest).
pub const FIREFOX_EXTENSION_ID: &str = "website-tracking@2logit.app";

/// Most entries of the "never record" list.
pub const MAX_NEVER: usize = 500;

/// The site a host name stands for: lowercase, without a trailing dot and
/// without a leading `www.`. `None` for anything that is not a host name on
/// the web: addresses with a path or port, IP addresses, `localhost` and
/// other names without a dot.
pub fn site_of_host(raw: &str) -> Option<String> {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    let site = match host.strip_prefix("www.") {
        Some(rest) if rest.contains('.') => rest,
        _ => &host,
    };
    let last = site.rsplit_once('.')?.1;
    let is_ip = last.bytes().all(|b| b.is_ascii_digit());
    (!is_ip && crate::activity::is_host_name(site)).then(|| site.to_owned())
}

/// Whether `site` is `rule` or one of its subdomains.
pub fn site_matches(site: &str, rule: &str) -> bool {
    site.strip_suffix(rule)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_host_names_become_sites() {
        for (raw, site) in [
            ("www.YouTube.com", "youtube.com"),
            ("music.youtube.com.", "music.youtube.com"),
            ("www.com", "www.com"),
            ("xn--bcher-kva.example", "xn--bcher-kva.example"),
        ] {
            assert_eq!(site_of_host(raw).as_deref(), Some(site), "{raw}");
        }
        for bad in [
            "",
            ".",
            "localhost",
            "192.168.1.5",
            "[::1]",
            "example.com/path",
            "example.com:8080",
            "https://example.com",
            "user@example.com",
            "a b.com",
            "exa_mple.com",
            "b\u{fc}cher.example",
        ] {
            assert_eq!(site_of_host(bad), None, "{bad}");
        }
    }

    #[test]
    fn rules_cover_subdomains_only() {
        assert!(site_matches("bank.example", "bank.example"));
        assert!(site_matches("login.bank.example", "bank.example"));
        assert!(!site_matches("mybank.example", "bank.example"));
        assert!(!site_matches("bank.example.org", "bank.example"));
    }
}
