//! Song covers from Windows' media controls (thumbnails an app hands to
//! Windows for the track it plays). Shared limits and the image-type check;
//! nothing here decodes an image.

/// Largest cover accepted (bytes). Larger thumbnails are skipped.
pub const MAX_COVER_BYTES: usize = 512 * 1024;
/// Smallest plausible image (anything shorter is not a usable cover).
pub const MIN_COVER_BYTES: usize = 16;

/// The image types a cover may have, recognised by their magic bytes only
/// (whatever type the app claims is ignored).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CoverMime {
    Png,
    Jpeg,
    Webp,
}

impl CoverMime {
    pub const ALL: [CoverMime; 3] = [CoverMime::Png, CoverMime::Jpeg, CoverMime::Webp];

    pub fn as_str(self) -> &'static str {
        match self {
            CoverMime::Png => "image/png",
            CoverMime::Jpeg => "image/jpeg",
            CoverMime::Webp => "image/webp",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }

    /// The type of `bytes` by magic number, or `None` (unknown type, too
    /// short, too long).
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        if !(MIN_COVER_BYTES..=MAX_COVER_BYTES).contains(&bytes.len()) {
            return None;
        }
        if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
            Some(CoverMime::Png)
        } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(CoverMime::Jpeg)
        } else if bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
            Some(CoverMime::Webp)
        } else {
            None
        }
    }
}

/// The release a cover was captured under: the album as the app reported it
/// (cleaned), the album artist if the app reported one, and the track's
/// artist (both normalised lowercase).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct CoverRelease {
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub artist: Option<String>,
}

/// Where a credit's featured artists start (lowercase, padded with spaces
/// where they are words).
const FEATURING: &[&str] = &[
    " feat. ",
    " feat ",
    " ft. ",
    " ft ",
    " featuring ",
    " with ",
    " x ",
    "(feat.",
    "(feat ",
    "(ft.",
    "(ft ",
    "(featuring ",
    "(with ",
    ",",
    ";",
];

/// The primary artist of a credit: the part before "feat." / "ft." /
/// "featuring" / "with" / "," / ";" / " x ", normalised (lowercase, single
/// spaces). `Band feat. Guest`, `Band, Guest` and `Band x Guest` give `band`.
pub fn primary_artist(credit: &str) -> String {
    let lower = format!(
        " {} ",
        credit
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    );
    let cut = FEATURING
        .iter()
        .filter_map(|sep| lower.find(sep))
        .min()
        .unwrap_or(lower.len());
    lower[..cut].trim().to_owned()
}

fn norm(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

impl CoverRelease {
    /// The album, normalised (for counting distinct albums).
    pub fn album_key(&self) -> Option<String> {
        self.album.as_deref().map(norm).filter(|a| !a.is_empty())
    }

    /// The artist this release belongs to: its album artist, else the
    /// primary artist of the track's credit.
    pub fn primary(&self) -> Option<String> {
        let p = match &self.album_artist {
            Some(a) if !a.trim().is_empty() => norm(a),
            _ => primary_artist(self.artist.as_deref()?),
        };
        (!p.is_empty()).then_some(p)
    }

    /// Two different tracks may legitimately share one image only when both
    /// name the same non-empty album and it belongs to the same artist:
    /// when both report an album artist, those must match exactly;
    /// otherwise the primary artists must (the album artist of a side that
    /// has one, else the credit before "feat." etc.), so "Band" and
    /// "Band feat. Guest" on one album share, "Greatest Hits" by two
    /// artists does not. Anything else (no album, a compilation without an
    /// album artist, a generic placeholder an app hands out for everything)
    /// is refused: an image already kept for another track is most likely
    /// that track's art still shown after the title changed.
    pub fn may_share_image(&self, other: &CoverRelease) -> bool {
        let album = match (&self.album, &other.album) {
            (Some(a), Some(b)) => !a.trim().is_empty() && norm(a) == norm(b),
            _ => false,
        };
        if !album {
            return false;
        }
        match (&self.album_artist, &other.album_artist) {
            (Some(a), Some(b)) if !a.trim().is_empty() && !b.trim().is_empty() => {
                norm(a) == norm(b)
            }
            _ => match (self.primary(), other.primary()) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            },
        }
    }
}

/// Whether a PNG declares transparency in its header chunks: colour type 4
/// or 6 (an alpha channel) in IHDR, or a `tRNS` chunk before the image
/// data. Reads chunk headers only (no decoding). Chrome encodes artwork it
/// hands to Windows as an opaque PNG (colour type 2) and its placeholder
/// logo with an alpha channel (observed 2026-12-27); album art is opaque.
pub fn png_declares_alpha(bytes: &[u8]) -> bool {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 33 || bytes[..8] != SIG || &bytes[12..16] != b"IHDR" {
        return false;
    }
    if matches!(bytes[25], 4 | 6) {
        return true;
    }
    // Walk the chunks up to the image data, bounded by the buffer.
    let mut at = 8usize;
    while at + 8 <= bytes.len() {
        let len =
            u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
        let kind = &bytes[at + 4..at + 8];
        if kind == b"tRNS" {
            return true;
        }
        if kind == b"IDAT" || kind == b"IEND" {
            return false;
        }
        at = match at.checked_add(12).and_then(|a| a.checked_add(len)) {
            Some(next) => next,
            None => return false,
        };
    }
    false
}

/// The releases one image was seen for, to decide whether it is generic
/// (an app's placeholder or a site's icon) rather than real art. Only fed
/// with images read at counted watches (at least 30 s after the song
/// changed, so the title-before-image race is over) and only with releases
/// that may not share art with each other.
///
/// Proof needs a pattern no real art shows, never a single pair (a stuck
/// player showing the previous artist's art for one next song):
/// * at least 3 different primary artists AND at least 2 different albums
///   (a compilation or soundtrack, many artists on one album, never is);
/// * or one artist on at least 3 different albums (a single, its album and
///   a deluxe edition may share art).
///
/// A missing album counts as its own album, an unknown artist as its own
/// artist. Bounded: at most [`ImageWitnesses::MAX`] releases are kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImageWitnesses {
    seen: Vec<(String, String)>,
}

impl ImageWitnesses {
    pub const MAX: usize = 16;

    pub fn add(&mut self, release: &CoverRelease) {
        let pair = (
            release.primary().unwrap_or_default(),
            release.album_key().unwrap_or_default(),
        );
        if !self.seen.contains(&pair) && self.seen.len() < Self::MAX {
            self.seen.push(pair);
        }
    }

    pub fn proves_generic(&self) -> bool {
        let mut artists: Vec<&str> = self.seen.iter().map(|(a, _)| a.as_str()).collect();
        artists.sort_unstable();
        artists.dedup();
        let mut albums: Vec<&str> = self.seen.iter().map(|(_, b)| b.as_str()).collect();
        albums.sort_unstable();
        albums.dedup();
        if artists.len() >= 3 && albums.len() >= 2 {
            return true;
        }
        artists.iter().any(|artist| {
            let mut own: Vec<&str> = self
                .seen
                .iter()
                .filter(|(a, _)| a == artist)
                .map(|(_, b)| b.as_str())
                .collect();
            own.sort_unstable();
            own.dedup();
            own.len() >= 3
        })
    }
}
/// Length of a cover digest (SHA-256 of the image bytes).
pub const COVER_DIGEST_LEN: usize = 32;

#[cfg(test)]
mod tests {
    use super::*;

    fn r(album: Option<&str>, album_artist: Option<&str>, artist: &str) -> CoverRelease {
        CoverRelease {
            album: album.map(str::to_owned),
            album_artist: album_artist.map(str::to_owned),
            artist: Some(artist.to_owned()),
        }
    }

    /// A minimal PNG header: IHDR with `colour`, then `chunks`, then IDAT.
    fn png(colour: u8, chunks: &[&[u8; 4]]) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut chunk = |kind: &[u8; 4], data: &[u8]| {
            v.extend((data.len() as u32).to_be_bytes());
            v.extend(kind);
            v.extend(data);
            v.extend([0; 4]);
        };
        chunk(b"IHDR", &[0, 0, 0, 150, 0, 0, 0, 150, 8, colour, 0, 0, 0]);
        for k in chunks {
            chunk(k, &[1, 2, 3]);
        }
        chunk(b"IDAT", &[0; 8]);
        v
    }

    #[test]
    fn png_alpha_is_read_from_the_header_only() {
        assert!(!png_declares_alpha(&png(2, &[])), "opaque RGB");
        assert!(png_declares_alpha(&png(6, &[])), "RGBA");
        assert!(png_declares_alpha(&png(4, &[])), "grey + alpha");
        assert!(png_declares_alpha(&png(2, &[b"sRGB", b"tRNS"])), "tRNS");
        assert!(
            !png_declares_alpha(&png(3, &[b"PLTE"])),
            "palette without tRNS"
        );
        assert!(
            !png_declares_alpha(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0]),
            "JPEG"
        );
        let mut cut = png(2, &[b"sRGB"]);
        cut[33..37].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(!png_declares_alpha(&cut), "absurd length does not overflow");
    }

    #[test]
    fn what_proves_an_image_generic() {
        let w = |rs: &[CoverRelease]| {
            let mut w = ImageWitnesses::default();
            for r in rs {
                w.add(r);
            }
            w.proves_generic()
        };
        let x = |artist: &str, album: Option<&str>| r(album, None, artist);
        // One pair is never proof: a stuck player showing the previous
        // artist's art for one next song.
        assert!(!w(&[x("A", Some("One")), x("B", Some("Two"))]));
        // A compilation: any number of artists on one album never is.
        assert!(!w(&[
            x("Artist1", Some("Now 50")),
            x("Artist2", Some("Now 50")),
            x("Artist3", Some("now 50 ")),
            x("Artist4", Some("Now 50")),
        ]));
        // Three artists on at least two albums (a missing album counts as
        // its own): generic.
        assert!(w(&[
            x("A", Some("One")),
            x("B", Some("One")),
            x("C", Some("Two"))
        ]));
        assert!(w(&[x("A", Some("One")), x("B", Some("One")), x("C", None)]));
        assert!(!w(&[x("A", Some("One")), x("B", Some("Two"))]));
        // One artist: from the third album (missing counts as its own).
        assert!(!w(&[x("Band", Some("One")), x("Band feat. Guest", None)]));
        assert!(w(&[
            x("Band", Some("One")),
            x("Band", Some("Two")),
            x("Band", None)
        ]));
        // Unknown artists count as one more artist.
        assert!(w(&[
            x("A", Some("One")),
            x("B", Some("Two")),
            CoverRelease::default()
        ]));
    }
    #[test]
    fn primary_artists() {
        for (credit, primary) in [
            ("Band", "band"),
            ("Band feat. Guest", "band"),
            ("Band ft. Guest", "band"),
            ("Band featuring Guest", "band"),
            ("Band (feat. Guest)", "band"),
            ("Band with Guest", "band"),
            ("Band, Guest", "band"),
            ("Band; Guest", "band"),
            ("Band x Guest", "band"),
            ("  Big   Band  ", "big band"),
            ("Simon & Garfunkel", "simon & garfunkel"),
            ("Xavier", "xavier"),
            ("Within Temptation", "within temptation"),
        ] {
            assert_eq!(primary_artist(credit), primary, "{credit}");
        }
    }

    #[test]
    fn the_same_album_of_the_same_artist_may_share_an_image() {
        let a = Some("Album");
        // No album artist (browsers never send one): primary artists.
        for credit in ["Band feat. Guest", "Band, Guest", "band", "Band x Guest"] {
            assert!(
                r(a, None, "Band").may_share_image(&r(Some("album "), None, credit)),
                "{credit}"
            );
        }
        // One side with an album artist: it is that side's primary artist.
        assert!(r(a, Some("band"), "Band feat. Guest").may_share_image(&r(a, None, "Band, Other")));
        assert!(!r(a, Some("other"), "Band").may_share_image(&r(a, None, "Band")));
        // Both with an album artist: exact.
        assert!(r(a, Some("band"), "A").may_share_image(&r(a, Some("Band"), "B")));
        assert!(!r(a, Some("band"), "Band").may_share_image(&r(a, Some("band & co"), "Band")));
        for (x, y) in [
            // "Greatest Hits" by two artists.
            (
                r(Some("Greatest Hits"), None, "Queen"),
                r(Some("Greatest Hits"), None, "ABBA"),
            ),
            (
                r(Some("Greatest Hits"), Some("queen"), "Queen"),
                r(Some("Greatest Hits"), Some("abba"), "ABBA"),
            ),
            // Another album, no album, an empty album.
            (r(a, None, "Band"), r(Some("Other"), None, "Band")),
            (r(None, None, "Band"), r(None, None, "Band")),
            (r(Some(""), None, "Band"), r(Some(" "), None, "Band")),
            // A compilation without an album artist.
            (
                r(Some("Hits 2024"), None, "Artist A"),
                r(Some("Hits 2024"), None, "Artist B"),
            ),
        ] {
            assert!(!x.may_share_image(&y), "{x:?} {y:?}");
        }
        let none = CoverRelease {
            album: Some("Album".into()),
            ..CoverRelease::default()
        };
        assert!(!none.may_share_image(&none.clone()), "no artist at all");
    }
    fn padded(head: &[u8]) -> Vec<u8> {
        let mut v = head.to_vec();
        v.resize(64, 0);
        v
    }

    #[test]
    fn only_png_jpeg_and_webp_by_magic_bytes() {
        let png = padded(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
        let jpeg = padded(&[0xFF, 0xD8, 0xFF, 0xE0]);
        let webp = padded(b"RIFF\x10\x00\x00\x00WEBPVP8 ");
        assert_eq!(CoverMime::sniff(&png), Some(CoverMime::Png));
        assert_eq!(CoverMime::sniff(&jpeg), Some(CoverMime::Jpeg));
        assert_eq!(CoverMime::sniff(&webp), Some(CoverMime::Webp));
        for bad in [
            padded(b"GIF89a"),
            padded(b"<svg xmlns"),
            padded(b"BM"),
            padded(b"RIFF\x10\x00\x00\x00WAVEfmt "),
            vec![0xFF, 0xD8, 0xFF],
            Vec::new(),
        ] {
            assert_eq!(CoverMime::sniff(&bad), None, "{bad:?}");
        }
        let mut big = jpeg.clone();
        big.resize(MAX_COVER_BYTES + 1, 0);
        assert_eq!(CoverMime::sniff(&big), None, "over the size cap");
        big.truncate(MAX_COVER_BYTES);
        assert_eq!(CoverMime::sniff(&big), Some(CoverMime::Jpeg));
        for m in CoverMime::ALL {
            assert_eq!(CoverMime::parse(m.as_str()), Some(m));
        }
        assert_eq!(CoverMime::parse("image/gif"), None);
    }
}
