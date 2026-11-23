//! Command-line flags of the engine. There are very few, and unknown ones must
//! never keep the engine from running (the Run entry or a future installer may
//! pass flags an older engine does not know).

use std::ffi::OsString;

/// The flag the Run registry entry passes at Windows sign-in.
pub const AUTOSTART_FLAG: &str = "--autostart";

/// Longest unknown argument echoed into the log.
const MAX_LOGGED_ARG_CHARS: usize = 64;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Args {
    /// Started by Windows at sign-in (informational only).
    pub autostart: bool,
    /// Unknown arguments, lossily converted and truncated for logging.
    pub unknown: Vec<String>,
}

/// Parse the arguments after the program name. Never fails.
pub fn parse_args<I>(args: I) -> Args
where
    I: IntoIterator<Item = OsString>,
{
    let mut parsed = Args::default();
    for arg in args {
        if arg == AUTOSTART_FLAG {
            parsed.autostart = true;
        } else {
            let text: String = arg
                .to_string_lossy()
                .chars()
                .take(MAX_LOGGED_ARG_CHARS)
                .collect();
            parsed.unknown.push(text);
        }
    }
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Args {
        parse_args(args.iter().map(OsString::from))
    }

    #[test]
    fn no_arguments() {
        assert_eq!(parse(&[]), Args::default());
    }

    #[test]
    fn autostart_flag_is_recognised() {
        let a = parse(&["--autostart"]);
        assert!(a.autostart);
        assert!(a.unknown.is_empty());
    }

    #[test]
    fn unknown_flags_are_collected_not_fatal() {
        let a = parse(&["--bogus", "--autostart", "-x"]);
        assert!(a.autostart);
        assert_eq!(a.unknown, ["--bogus", "-x"]);
    }

    #[test]
    fn long_unknown_arguments_are_truncated() {
        let long = "a".repeat(500);
        let a = parse(&[long.as_str()]);
        assert_eq!(a.unknown[0].chars().count(), MAX_LOGGED_ARG_CHARS);
    }

    #[test]
    fn non_unicode_arguments_do_not_panic() {
        use std::os::windows::ffi::OsStringExt;
        let bad = OsString::from_wide(&[0x61, 0xD800, 0x62]);
        let a = parse_args([bad]);
        assert_eq!(a.unknown.len(), 1);
    }
}
