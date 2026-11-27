//! Offline parser that turns a downloaded video's file name (plus up to two
//! parent folder names) into a show/season/episode or a movie title/year.
//!
//! The parser is hand-written (no regex), operates on `char`s, never panics and
//! caps the amount of input it looks at.
//!
//! Decisions worth knowing about:
//! - Dated daily shows (`Show.2024.03.15`, `Show.2024-03-15`) cannot be an
//!   [`ParsedMedia::Episode`] (an episode number is required), so they yield
//!   `Unknown { title: "Show" }`: the text before the date, so a caller can
//!   still try to match the show.
//! - An episode marker with no show name in the file name and no usable parent
//!   folder (e.g. `S02E05.mkv` with no parents) yields `Unknown` carrying the
//!   cleaned file name rather than a made-up show.
//! - Separators become plain spaces, so `S.H.I.E.L.D.` becomes `S H I E L D`.
//! - A name with quality tokens but no year and no episode marker is `Unknown`
//!   (title cut at the first quality token), as specified.
//! - Bracketed groups are dropped, except `(2010)` / `[2010]` which are kept as
//!   an authoritative year.

/// Result of parsing a video file name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParsedMedia {
    Episode {
        show: String,
        season: Option<u32>,
        episode: u32,
        episode_end: Option<u32>,
        year: Option<u16>,
    },
    Movie {
        title: String,
        year: Option<u16>,
    },
    Unknown {
        title: String,
    },
}

/// Longest input (in chars) that is looked at.
const MAX_CHARS: usize = 512;

const VIDEO_EXTS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "wmv", "m4v", "webm", "ts", "m2ts", "mts", "flv", "mpg", "mpeg",
    "ogv", "3gp", "divx", "vob", "rmvb", "asf",
];

/// Extensions stripped from the name before parsing (video plus sidecar files).
const STRIP_EXTS: &[&str] = &["srt", "ass", "ssa", "sub", "idx", "nfo"];

/// True for common video extensions (case-insensitive).
pub fn is_video_file(file_name: &str) -> bool {
    let base = base_name(file_name);
    match base.rsplit_once('.') {
        Some((_, ext)) => {
            let ext = ext.to_ascii_lowercase();
            VIDEO_EXTS.contains(&ext.as_str())
        }
        None => false,
    }
}

/// Parse a file name. `parent_dirs` are up to two parent folder names, nearest
/// first; they are only consulted when the file name has no show name.
pub fn parse(file_name: &str, parent_dirs: &[&str]) -> ParsedMedia {
    let stem = capped(strip_ext(base_name(file_name)));
    let toks = tokenize(&stem);
    let parents = scan_parents(parent_dirs);

    match find_marker(&toks, parents.show.is_some()) {
        Some(marker) => from_marker(&toks, &stem, &marker, &parents),
        None => movie_or_unknown(&toks, &stem),
    }
}

// ---------------------------------------------------------------------------
// Tokens

#[derive(Debug, Clone)]
struct Tok {
    text: String,
    /// A `(2010)` / `[2010]` group that was kept as a year.
    bracket_year: bool,
}

fn base_name(s: &str) -> &str {
    s.rsplit(['/', '\\']).next().unwrap_or(s)
}

fn strip_ext(name: &str) -> &str {
    if let Some((stem, ext)) = name.rsplit_once('.') {
        let lower = ext.to_ascii_lowercase();
        if VIDEO_EXTS.contains(&lower.as_str()) || STRIP_EXTS.contains(&lower.as_str()) {
            return stem;
        }
    }
    name
}

fn capped(s: &str) -> String {
    s.chars().take(MAX_CHARS).collect()
}

fn closer(c: char) -> Option<char> {
    match c {
        '[' => Some(']'),
        '(' => Some(')'),
        '{' => Some('}'),
        '\u{3010}' => Some('\u{3011}'),
        _ => None,
    }
}

fn flush(cur: &mut String, out: &mut Vec<Tok>) {
    if !cur.is_empty() {
        out.push(Tok {
            text: std::mem::take(cur),
            bracket_year: false,
        });
    }
}

fn tokenize(s: &str) -> Vec<Tok> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if let Some(close) = closer(c) {
            flush(&mut cur, &mut out);
            if let Some(rel) = chars[i + 1..].iter().position(|&x| x == close) {
                let inner: String = chars[i + 1..i + 1 + rel].iter().collect();
                let inner = inner.trim();
                if (c == '(' || c == '[') && year_of(inner).is_some() {
                    out.push(Tok {
                        text: inner.to_string(),
                        bracket_year: true,
                    });
                }
                i += rel + 2;
            } else {
                // Unmatched opener: just a separator.
                i += 1;
            }
            continue;
        }
        if c == '.' || c == '_' || c.is_whitespace() || matches!(c, ']' | ')' | '}' | '\u{3011}') {
            flush(&mut cur, &mut out);
        } else {
            cur.push(c);
        }
        i += 1;
    }
    flush(&mut cur, &mut out);
    out
}

fn has_alnum(s: &str) -> bool {
    s.chars().any(char::is_alphanumeric)
}

/// Join tokens with spaces, trimming edge tokens that carry no letters/digits
/// (stray `-` and the like). `skip` removes one token by index.
fn join(toks: &[Tok], skip: Option<usize>) -> String {
    let v: Vec<&str> = toks
        .iter()
        .enumerate()
        .filter(|(i, _)| Some(*i) != skip)
        .map(|(_, t)| t.text.as_str())
        .collect();
    let start = v.iter().position(|s| has_alnum(s));
    let end = v.iter().rposition(|s| has_alnum(s));
    match (start, end) {
        (Some(a), Some(b)) => v[a..=b].join(" "),
        _ => String::new(),
    }
}

/// Never-empty title: the trimmed title, else every token, else the raw name
/// with separators turned into spaces, else "Unknown video".
fn finish_title(title: String, toks: &[Tok], raw: &str) -> String {
    if !title.trim().is_empty() {
        return title;
    }
    let all = toks
        .iter()
        .map(|t| t.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if !all.trim().is_empty() {
        return all;
    }
    let raw: String = raw
        .chars()
        .map(|c| if c == '.' || c == '_' { ' ' } else { c })
        .collect();
    let raw = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if raw.is_empty() {
        "Unknown video".to_string()
    } else {
        raw
    }
}

// ---------------------------------------------------------------------------
// Numbers

fn year_of(s: &str) -> Option<u16> {
    if s.chars().count() != 4 || !s.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let y: u16 = s.parse().ok()?;
    (1900..=2099).contains(&y).then_some(y)
}

/// Reads 1..=`max` ASCII digits starting at `i`.
fn read_num(c: &[char], i: usize, max: usize) -> Option<(u32, usize)> {
    let mut j = i;
    let mut v: u32 = 0;
    while j < c.len() && c[j].is_ascii_digit() {
        if j - i >= max {
            return None;
        }
        v = v * 10 + c[j].to_digit(10)?;
        j += 1;
    }
    if j == i { None } else { Some((v, j)) }
}

/// 1..=4 digits and nothing else.
fn num_tok(s: &str) -> Option<u32> {
    let c: Vec<char> = s.chars().collect();
    match read_num(&c, 0, 4) {
        Some((n, j)) if j == c.len() => Some(n),
        _ => None,
    }
}

/// Episode number with an optional `v2` revision suffix (`12`, `12v2`).
fn num_v(s: &str) -> Option<u32> {
    let c: Vec<char> = s.chars().collect();
    let (n, j) = read_num(&c, 0, 4)?;
    if j == c.len() {
        return Some(n);
    }
    if matches!(c[j], 'v' | 'V') {
        let (_, k) = read_num(&c, j + 1, 2)?;
        if k == c.len() {
            return Some(n);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Episode markers

/// `S01E02`, `s1e2`, `S01E02E03`, `S01E02-E03`, `S01E02-03`.
fn parse_sxe(t: &str) -> Option<(u32, u32, Option<u32>)> {
    let c: Vec<char> = t.chars().collect();
    if !matches!(c.first(), Some('s' | 'S')) {
        return None;
    }
    let (season, i) = read_num(&c, 1, 4)?;
    if !matches!(c.get(i), Some('e' | 'E')) {
        return None;
    }
    let (ep, mut i) = read_num(&c, i + 1, 4)?;
    let mut end = None;
    loop {
        match c.get(i).copied() {
            None => break,
            Some('e' | 'E') => {
                let (n, j) = read_num(&c, i + 1, 4)?;
                end = Some(n);
                i = j;
            }
            Some('-') => {
                let mut j = i + 1;
                if matches!(c.get(j), Some('e' | 'E')) {
                    j += 1;
                }
                match read_num(&c, j, 3) {
                    Some((n, k)) if !c.get(k).is_some_and(|x| x.is_alphanumeric()) => {
                        end = Some(n);
                        i = k;
                    }
                    _ => break,
                }
            }
            Some('v' | 'V') => {
                let (_, j) = read_num(&c, i + 1, 2)?;
                i = j;
            }
            _ => return None,
        }
    }
    Some((season, ep, end.filter(|&n| n > ep)))
}

/// `1x02`, `01x02`, `1x02-03`. A season of more than two digits is rejected so
/// resolutions like `1920x1080` do not match.
fn parse_nxm(t: &str) -> Option<(u32, u32, Option<u32>)> {
    let c: Vec<char> = t.chars().collect();
    let (season, i) = read_num(&c, 0, 2)?;
    if !matches!(c.get(i), Some('x' | 'X')) {
        return None;
    }
    let (ep, i) = read_num(&c, i + 1, 3)?;
    if i == c.len() {
        return Some((season, ep, None));
    }
    if c[i] == '-' {
        if let Some((n, k)) = read_num(&c, i + 1, 3) {
            if k == c.len() {
                return Some((season, ep, Some(n).filter(|&n| n > ep)));
            }
        }
        // `1x02-GRP`
        if !c.get(i + 1).is_some_and(|x| x.is_ascii_digit()) {
            return Some((season, ep, None));
        }
    }
    None
}

/// `s01`, `S1`, `season1`, `series2`.
fn parse_season_token(t: &str) -> Option<u32> {
    let lower = t.to_lowercase();
    for prefix in ["season", "series", "s"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if rest.chars().count() <= 3 {
                if let Some(n) = num_tok(rest) {
                    return Some(n);
                }
            }
        }
    }
    None
}

/// `E02`, `Ep02`, `Episode02` (optionally `v2`).
fn parse_ep_token(t: &str) -> Option<u32> {
    let lower = t.to_lowercase();
    for prefix in ["episode", "ep", "e"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            if let Some(n) = num_v(rest) {
                return Some(n);
            }
        }
    }
    None
}

fn lower_eq(t: &Tok, words: &[&str]) -> bool {
    let l = t.text.to_lowercase();
    words.contains(&l.as_str())
}

/// Season marker at `i`: `S01` or `Season 1`. Returns (season, tokens used).
fn season_at(toks: &[Tok], i: usize) -> Option<(u32, usize)> {
    let t = toks.get(i)?;
    if t.bracket_year {
        return None;
    }
    if let Some(n) = parse_season_token(&t.text) {
        return Some((n, 1));
    }
    if lower_eq(t, &["season", "series"]) {
        let n = num_tok(&toks.get(i + 1)?.text)?;
        return Some((n, 2));
    }
    None
}

/// Episode marker at `i`: `E02` or `Ep 02`. Returns (episode, tokens used).
fn episode_at(toks: &[Tok], i: usize) -> Option<(u32, usize)> {
    let t = toks.get(i)?;
    if t.bracket_year {
        return None;
    }
    if let Some(n) = parse_ep_token(&t.text) {
        return Some((n, 1));
    }
    if lower_eq(t, &["ep", "episode"]) {
        let n = num_v(&toks.get(i + 1)?.text)?;
        return Some((n, 2));
    }
    None
}

enum Kind {
    Episode {
        season: Option<u32>,
        episode: u32,
        end: Option<u32>,
    },
    Dated,
}

struct Marker {
    start: usize,
    kind: Kind,
}

fn episode_marker(start: usize, season: Option<u32>, episode: u32, end: Option<u32>) -> Marker {
    Marker {
        start,
        kind: Kind::Episode {
            season,
            episode,
            end,
        },
    }
}

fn is_date_part(s: &str, max: u32) -> bool {
    s.chars().count() <= 2 && num_tok(s).is_some_and(|n| (1..=max).contains(&n))
}

/// `2024.03.15` as three tokens or `2024-03-15` as one.
fn is_date_at(toks: &[Tok], i: usize) -> bool {
    let t = &toks[i];
    if t.bracket_year {
        return false;
    }
    if year_of(&t.text).is_some() {
        return match (toks.get(i + 1), toks.get(i + 2)) {
            (Some(m), Some(d)) => is_date_part(&m.text, 12) && is_date_part(&d.text, 31),
            _ => false,
        };
    }
    let parts: Vec<&str> = t.text.split('-').collect();
    parts.len() == 3
        && year_of(parts[0]).is_some()
        && is_date_part(parts[1], 12)
        && is_date_part(parts[2], 31)
}

fn find_marker(toks: &[Tok], has_parent_show: bool) -> Option<Marker> {
    for i in 0..toks.len() {
        let t = &toks[i];
        if t.bracket_year {
            continue;
        }
        let s = t.text.as_str();

        if let Some((se, ep, end)) = parse_sxe(s) {
            return Some(episode_marker(i, Some(se), ep, end));
        }
        if let Some((se, used)) = season_at(toks, i) {
            if let Some((ep, _)) = episode_at(toks, i + used) {
                return Some(episode_marker(i, Some(se), ep, None));
            }
        }
        if let Some((se, ep, end)) = parse_nxm(s) {
            return Some(episode_marker(i, Some(se), ep, end));
        }
        if let Some((ep, _)) = episode_at(toks, i) {
            return Some(episode_marker(i, None, ep, None));
        }
        if i > 0 && is_date_at(toks, i) {
            return Some(Marker {
                start: i,
                kind: Kind::Dated,
            });
        }
        // Anime style `Show Name - 12` / `Show Name - 12v2`.
        if i > 0 && (s == "-" || s == "\u{2013}") {
            if let Some(next) = toks.get(i + 1) {
                if !next.bracket_year {
                    if let Some(ep) = num_v(&next.text) {
                        let year_like = year_of(&next.text).is_some();
                        if !year_like {
                            return Some(episode_marker(i, None, ep, None));
                        }
                    }
                }
            }
        }
        // `05 - Title` only when a parent folder can supply the show.
        if i == 0 && has_parent_show && s.chars().count() <= 3 {
            if let (Some(ep), Some(next)) = (num_tok(s), toks.get(1)) {
                if (next.text == "-" || next.text == "\u{2013}") && toks.len() > 2 {
                    return Some(episode_marker(0, None, ep, None));
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Quality tokens

fn is_quality_at(toks: &[Tok], i: usize) -> bool {
    let Some(t) = toks.get(i) else {
        return false;
    };
    if t.bracket_year {
        return false;
    }
    let lower = t.text.to_lowercase();
    if matches!(lower.as_str(), "web-dl" | "webdl" | "webrip" | "web-rip") {
        return true;
    }
    let head = lower.split('-').next().unwrap_or("");
    if head.is_empty() {
        return false;
    }
    // Resolutions: 480p, 720p, 1080p, 2160p, 1080i.
    if let Some(rest) = head.strip_suffix('p').or_else(|| head.strip_suffix('i')) {
        if (3..=4).contains(&rest.len()) && rest.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    if head.starts_with("ddp")
        || head.starts_with("dd5")
        || head.starts_with("dd2")
        || head.starts_with("aac")
        || head.starts_with("ac3")
        || head.starts_with("eac3")
        || head.starts_with("dts")
        || head.starts_with("hdr10")
    {
        return true;
    }
    match head {
        "4k" | "8k" | "uhd" | "hdr" | "dv" | "hlg" | "bluray" | "bdrip" | "brrip" | "bdremux"
        | "remux" | "webdl" | "webrip" | "hdtv" | "pdtv" | "dvdrip" | "dvdscr" | "hdrip"
        | "x264" | "x265" | "h264" | "h265" | "hevc" | "avc" | "av1" | "xvid" | "divx"
        | "truehd" | "atmos" | "flac" | "proper" | "repack" | "extended" | "unrated" | "uncut"
        | "multi" | "dual" | "subbed" | "dubbed" | "10bit" | "8bit" | "imax" | "remastered" => true,
        "directors" | "director's" => toks.get(i + 1).is_some_and(|n| lower_eq(n, &["cut"])),
        "web" => match toks.get(i + 1) {
            None => true,
            Some(n) => lower_eq(n, &["dl", "rip"]) || is_quality_at(toks, i + 1),
        },
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Years inside show / title text

/// Finds a year to pull out of show-name tokens: a bracketed year anywhere, or
/// a plain year as the last word (never the first word, so `1883` stays).
fn extract_year(toks: &[Tok]) -> (Option<usize>, Option<u16>) {
    let bracketed = toks
        .iter()
        .rposition(|t| t.bracket_year)
        .filter(|_| toks.len() > 1);
    if let Some(b) = bracketed {
        return (Some(b), year_of(&toks[b].text));
    }
    toks.iter()
        .rposition(|t| has_alnum(&t.text))
        .filter(|&l| l >= 1 && !toks[l].bracket_year)
        .and_then(|l| year_of(&toks[l].text).map(|y| (Some(l), Some(y))))
        .unwrap_or((None, None))
}

// ---------------------------------------------------------------------------
// Parent folders

#[derive(Default)]
struct Parents {
    show: Option<(String, Option<u16>)>,
    season: Option<u32>,
}

fn season_folder(toks: &[Tok]) -> Option<u32> {
    match toks.len() {
        1 => parse_season_token(&toks[0].text),
        2 if lower_eq(&toks[0], &["season", "series", "saison", "staffel"]) => {
            num_tok(&toks[1].text)
        }
        _ => None,
    }
}

fn is_skip_folder(toks: &[Tok]) -> bool {
    const WORDS: &[&str] = &[
        "specials",
        "special",
        "extras",
        "extra",
        "featurettes",
        "sample",
        "samples",
        "subs",
        "subtitles",
        "trailers",
        "bonus",
        "downloads",
        "download",
        "videos",
        "video",
        "movies",
        "tv",
        "shows",
        "media",
        "anime",
    ];
    const DISCS: &[&str] = &["disc", "disk", "cd", "dvd", "bd"];
    match toks.len() {
        1 => {
            let l = toks[0].text.to_lowercase();
            if WORDS.contains(&l.as_str()) {
                return true;
            }
            DISCS.iter().any(|d| {
                l.strip_prefix(d)
                    .is_some_and(|rest| num_tok(rest).is_some())
            })
        }
        2 => {
            let first = toks[0].text.to_lowercase();
            let second = toks[1].text.to_lowercase();
            (DISCS.contains(&first.as_str()) && num_tok(&second).is_some())
                || (first == "tv" && matches!(second.as_str(), "shows" | "series"))
        }
        _ => false,
    }
}

/// Show name from a folder name such as `Breaking.Bad.S01.1080p.BluRay`.
fn clean_show_dir(toks: &[Tok]) -> Option<(String, Option<u16>)> {
    let cut = (1..toks.len())
        .find(|&i| {
            is_quality_at(toks, i)
                || season_at(toks, i).is_some()
                || parse_sxe(&toks[i].text).is_some()
        })
        .unwrap_or(toks.len());
    let part = &toks[..cut];
    let (skip, year) = extract_year(part);
    let name = join(part, skip);
    if name.is_empty() {
        None
    } else {
        Some((name, year))
    }
}

fn scan_parents(dirs: &[&str]) -> Parents {
    let mut out = Parents::default();
    for dir in dirs.iter().take(2) {
        let toks = tokenize(&capped(dir));
        if toks.is_empty() {
            continue;
        }
        if let Some(n) = season_folder(&toks) {
            if out.season.is_none() {
                out.season = Some(n);
            }
            continue;
        }
        if is_skip_folder(&toks) {
            continue;
        }
        if let Some(show) = clean_show_dir(&toks) {
            out.show = Some(show);
            break;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Assembling the result

fn from_marker(toks: &[Tok], raw: &str, marker: &Marker, parents: &Parents) -> ParsedMedia {
    let before = &toks[..marker.start];
    let (skip, year) = extract_year(before);
    let name = join(before, skip);

    let (season, episode, end) = match marker.kind {
        Kind::Dated => {
            return ParsedMedia::Unknown {
                title: finish_title(name, toks, raw),
            };
        }
        Kind::Episode {
            season,
            episode,
            end,
        } => (season, episode, end),
    };

    let (show, show_year) = if name.is_empty() {
        match &parents.show {
            Some((n, y)) => (n.clone(), *y),
            None => {
                return ParsedMedia::Unknown {
                    title: finish_title(String::new(), toks, raw),
                };
            }
        }
    } else {
        (name, year)
    };

    ParsedMedia::Episode {
        show,
        season: season.or(parents.season),
        episode,
        episode_end: end,
        year: show_year,
    }
}

fn movie_or_unknown(toks: &[Tok], raw: &str) -> ParsedMedia {
    let quality = (1..toks.len())
        .find(|&i| is_quality_at(toks, i))
        .unwrap_or(toks.len());

    // A bracketed year wins; otherwise the last plain year before the first
    // quality token. Position 0 is never a year, so `1917.2019` keeps "1917".
    let year_idx = (1..toks.len())
        .rev()
        .find(|&i| toks[i].bracket_year)
        .or_else(|| {
            (1..quality)
                .rev()
                .find(|&i| year_of(&toks[i].text).is_some())
        });

    match year_idx {
        Some(y) => {
            let cut = y.min(quality);
            ParsedMedia::Movie {
                title: finish_title(join(&toks[..cut], None), toks, raw),
                year: year_of(&toks[y].text),
            }
        }
        None => ParsedMedia::Unknown {
            title: finish_title(join(&toks[..quality], None), toks, raw),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(show: &str, season: Option<u32>, episode: u32) -> ParsedMedia {
        ParsedMedia::Episode {
            show: show.to_string(),
            season,
            episode,
            episode_end: None,
            year: None,
        }
    }

    fn ep_full(
        show: &str,
        season: Option<u32>,
        episode: u32,
        end: Option<u32>,
        year: Option<u16>,
    ) -> ParsedMedia {
        ParsedMedia::Episode {
            show: show.to_string(),
            season,
            episode,
            episode_end: end,
            year,
        }
    }

    fn movie(title: &str, year: Option<u16>) -> ParsedMedia {
        ParsedMedia::Movie {
            title: title.to_string(),
            year,
        }
    }

    fn unknown(title: &str) -> ParsedMedia {
        ParsedMedia::Unknown {
            title: title.to_string(),
        }
    }

    fn p(name: &str) -> ParsedMedia {
        parse(name, &[])
    }

    #[test]
    fn standard_sxxexx() {
        assert_eq!(p("Show.Name.S01E02.mkv"), ep("Show Name", Some(1), 2));
    }

    #[test]
    fn lowercase_short_form() {
        assert_eq!(p("show name s1e2.mkv"), ep("show name", Some(1), 2));
    }

    #[test]
    fn multi_episode_e_form() {
        assert_eq!(
            p("Show.Name.S01E02E03.mkv"),
            ep_full("Show Name", Some(1), 2, Some(3), None)
        );
    }

    #[test]
    fn multi_episode_dash_e() {
        assert_eq!(
            p("Show.Name.S01E02-E03.mkv"),
            ep_full("Show Name", Some(1), 2, Some(3), None)
        );
    }

    #[test]
    fn multi_episode_dash_number() {
        assert_eq!(
            p("Show.Name.S01E02-03.mkv"),
            ep_full("Show Name", Some(1), 2, Some(3), None)
        );
    }

    #[test]
    fn multi_episode_three() {
        assert_eq!(
            p("Show.Name.S01E01E02E03.mkv"),
            ep_full("Show Name", Some(1), 1, Some(3), None)
        );
    }

    #[test]
    fn nxm_form() {
        assert_eq!(p("Show Name 1x02.avi"), ep("Show Name", Some(1), 2));
    }

    #[test]
    fn spaced_season_episode() {
        assert_eq!(p("Show Name S01 E02.mkv"), ep("Show Name", Some(1), 2));
    }

    #[test]
    fn long_form_words() {
        assert_eq!(
            p("Show Name Season 1 Episode 2.mkv"),
            ep("Show Name", Some(1), 2)
        );
        assert_eq!(
            p("Show Name - Season 12 Episode 10 - Title.mkv"),
            ep("Show Name", Some(12), 10)
        );
    }

    #[test]
    fn ep_without_season() {
        assert_eq!(p("Show Name Ep 02.mkv"), ep("Show Name", None, 2));
        assert_eq!(p("Show.Name.E02.mkv"), ep("Show Name", None, 2));
        assert_eq!(p("Show Name Episode 7.mkv"), ep("Show Name", None, 7));
    }

    #[test]
    fn anime_dash_number() {
        assert_eq!(p("Some Anime - 12.mkv"), ep("Some Anime", None, 12));
    }

    #[test]
    fn anime_revision_suffix() {
        assert_eq!(p("Some Anime - 12v2.mkv"), ep("Some Anime", None, 12));
    }

    #[test]
    fn anime_with_trailing_title() {
        assert_eq!(
            p("Some Anime - 03 - The Title.mkv"),
            ep("Some Anime", None, 3)
        );
    }

    #[test]
    fn dated_daily_show_is_unknown_with_show_title() {
        assert_eq!(p("Daily.Show.2024.03.15.mkv"), unknown("Daily Show"));
        assert_eq!(p("Daily Show 2024-03-15.mkv"), unknown("Daily Show"));
    }

    #[test]
    fn show_year_is_extracted() {
        assert_eq!(
            p("Doctor.Who.2005.S01E01.mkv"),
            ep_full("Doctor Who", Some(1), 1, None, Some(2005))
        );
    }

    #[test]
    fn show_year_in_parens() {
        assert_eq!(
            p("Show Name (2019) S02E03.mkv"),
            ep_full("Show Name", Some(2), 3, None, Some(2019))
        );
    }

    #[test]
    fn the_office_us() {
        assert_eq!(p("The.Office.US.S02E01"), ep("The Office US", Some(2), 1));
    }

    #[test]
    fn dotted_acronym_show() {
        assert_eq!(
            p("Marvels.Agents.of.S.H.I.E.L.D.S01E01"),
            ep("Marvels Agents of S H I E L D", Some(1), 1)
        );
    }

    #[test]
    fn numeric_show_with_dashes() {
        assert_eq!(p("9-1-1.S03E04"), ep("9-1-1", Some(3), 4));
    }

    #[test]
    fn numeric_show_name_stays() {
        assert_eq!(p("1883.S01E01.mkv"), ep("1883", Some(1), 1));
    }

    #[test]
    fn release_tags_after_episode() {
        assert_eq!(
            p("Show.Name.S01E01.720p.HDTV.x264-GRP.mkv"),
            ep("Show Name", Some(1), 1)
        );
    }

    #[test]
    fn anime_release_group_and_crc() {
        assert_eq!(
            p("[Erai-raws] Some Anime - 05 [1080p][ABCDEF12].mkv"),
            ep("Some Anime", None, 5)
        );
        assert_eq!(
            p("[SubsPlease] Show Name - 07 (1080p) [ABCD1234].mkv"),
            ep("Show Name", None, 7)
        );
    }

    #[test]
    fn episode_title_after_marker_is_ignored() {
        assert_eq!(
            p("Show Name S01E02 The Episode Title.mkv"),
            ep("Show Name", Some(1), 2)
        );
    }

    #[test]
    fn season_and_show_from_parents() {
        assert_eq!(
            parse("S02E05.mkv", &["Season 2", "Breaking Bad"]),
            ep("Breaking Bad", Some(2), 5)
        );
    }

    #[test]
    fn episode_word_with_parents() {
        assert_eq!(
            parse("Episode 5.mkv", &["Season 2", "Some Show"]),
            ep("Some Show", Some(2), 5)
        );
    }

    #[test]
    fn number_dash_title_with_parents() {
        assert_eq!(
            parse("05 - Title.mkv", &["Season 1", "Some Show"]),
            ep("Some Show", Some(1), 5)
        );
    }

    #[test]
    fn number_dash_title_without_parents_is_not_an_episode() {
        assert_eq!(p("05 - Title.mkv"), unknown("05 - Title"));
    }

    #[test]
    fn skip_folders() {
        assert_eq!(
            parse("S00E01.mkv", &["Specials", "Some Show"]),
            ep("Some Show", Some(0), 1)
        );
        assert_eq!(
            parse("Ep 03.mkv", &["Disc 1", "Some Show"]),
            ep("Some Show", None, 3)
        );
        assert_eq!(
            parse("Ep 03.mkv", &["S04", "Some Show"]),
            ep("Some Show", Some(4), 3)
        );
    }

    #[test]
    fn parent_show_year_and_cleanup() {
        assert_eq!(
            parse("S02E05.mkv", &["Show Name (2008)"]),
            ep_full("Show Name", Some(2), 5, None, Some(2008))
        );
        assert_eq!(
            parse("E03.mkv", &["Show.Name.S01.1080p.BluRay.x264-GRP"]),
            ep("Show Name", None, 3)
        );
    }

    #[test]
    fn season_from_parent_when_file_lacks_it() {
        assert_eq!(
            parse("Some Show - 04.mkv", &["Season 3"]),
            ep("Some Show", Some(3), 4)
        );
    }

    #[test]
    fn file_season_beats_parent_season() {
        assert_eq!(
            parse("Some Show S05E01.mkv", &["Season 3"]),
            ep("Some Show", Some(5), 1)
        );
    }

    #[test]
    fn marker_without_any_show_is_unknown() {
        assert_eq!(p("S02E05.mkv"), unknown("S02E05"));
        assert_eq!(parse("S02E05.mkv", &["Season 2"]), unknown("S02E05"));
        assert_eq!(parse("S02E05.mkv", &["Downloads"]), unknown("S02E05"));
    }

    #[test]
    fn movie_scene_name() {
        assert_eq!(
            p("Movie.Title.2010.1080p.BluRay.x264-GROUP.mkv"),
            movie("Movie Title", Some(2010))
        );
    }

    #[test]
    fn movie_year_in_parens() {
        assert_eq!(
            p("Movie Title (2010).mkv"),
            movie("Movie Title", Some(2010))
        );
    }

    #[test]
    fn movie_with_year_like_title_number() {
        assert_eq!(
            p("Blade Runner 2049 (2017).mkv"),
            movie("Blade Runner 2049", Some(2017))
        );
        assert_eq!(
            p("Blade.Runner.2049.2017.1080p.mkv"),
            movie("Blade Runner 2049", Some(2017))
        );
    }

    #[test]
    fn short_movie_title() {
        assert_eq!(p("Up.2009.mkv"), movie("Up", Some(2009)));
    }

    #[test]
    fn title_that_is_a_year() {
        assert_eq!(p("1917.2019.1080p.mkv"), movie("1917", Some(2019)));
    }

    #[test]
    fn title_starting_with_year() {
        assert_eq!(
            p("2001.A.Space.Odyssey.1968.mkv"),
            movie("2001 A Space Odyssey", Some(1968))
        );
    }

    #[test]
    fn year_range_limits() {
        assert_eq!(p("Some.Movie.1899.mkv"), unknown("Some Movie 1899"));
        assert_eq!(p("Some.Movie.2100.mkv"), unknown("Some Movie 2100"));
        assert_eq!(p("Some.Movie.1900.mkv"), movie("Some Movie", Some(1900)));
        assert_eq!(p("Some.Movie.2099.mkv"), movie("Some Movie", Some(2099)));
    }

    #[test]
    fn directors_cut_after_year() {
        assert_eq!(
            p("Movie.Title.2010.Directors.Cut.2160p.UHD.HDR.mkv"),
            movie("Movie Title", Some(2010))
        );
    }

    #[test]
    fn web_in_a_title_is_not_a_quality_tag() {
        assert_eq!(
            p("Charlottes.Web.2006.1080p.WEB-DL.DDP5.1.H.264.mkv"),
            movie("Charlottes Web", Some(2006))
        );
        assert_eq!(
            p("Charlottes Web 2006.mkv"),
            movie("Charlottes Web", Some(2006))
        );
    }

    #[test]
    fn resolution_in_name_is_not_an_episode() {
        assert_eq!(
            p("Movie.Title.2010.1920x1080.mkv"),
            movie("Movie Title", Some(2010))
        );
    }

    #[test]
    fn no_year_no_marker_is_unknown() {
        assert_eq!(p("Some Random Video.mp4"), unknown("Some Random Video"));
    }

    #[test]
    fn quality_without_year_cuts_the_title() {
        assert_eq!(
            p("Some.Movie.1080p.BluRay.x264-GRP.mkv"),
            unknown("Some Movie")
        );
    }

    #[test]
    fn works_without_extension_and_with_odd_case() {
        assert_eq!(p("Show.Name.S01E02"), ep("Show Name", Some(1), 2));
        assert_eq!(p("SHOW.NAME.S01E02.MKV"), ep("SHOW NAME", Some(1), 2));
    }

    #[test]
    fn non_video_dotted_suffix_is_kept() {
        assert_eq!(p("Mr. Robot S01E01"), ep("Mr Robot", Some(1), 1));
    }

    #[test]
    fn empty_and_degenerate_names() {
        assert_eq!(p(""), unknown("Unknown video"));
        assert_eq!(p(".mkv"), unknown("Unknown video"));
        assert_eq!(p("   "), unknown("Unknown video"));
        assert_eq!(p("[1080p].mkv"), unknown("[1080p]"));
        assert_eq!(p("-.mkv"), unknown("-"));
    }

    #[test]
    fn non_ascii_titles() {
        assert_eq!(
            p("\u{9032}\u{6483}\u{306E}\u{5DE8}\u{4EBA} - 12.mkv"),
            ep("\u{9032}\u{6483}\u{306E}\u{5DE8}\u{4EBA}", None, 12)
        );
        assert_eq!(
            p("Am\u{E9}lie (2001).mkv"),
            movie("Am\u{E9}lie", Some(2001))
        );
        assert_eq!(
            p("\u{30BF}\u{30A4}\u{30C8}\u{30EB}.2010.1080p.mkv"),
            movie("\u{30BF}\u{30A4}\u{30C8}\u{30EB}", Some(2010))
        );
    }

    #[test]
    fn emoji_only_name() {
        assert_eq!(p("\u{1F3AC}\u{1F3AC}.mkv"), unknown("\u{1F3AC}\u{1F3AC}"));
    }

    #[test]
    fn path_separators_are_ignored() {
        assert_eq!(
            p("C:\\videos\\Show.Name.S01E02.mkv"),
            ep("Show Name", Some(1), 2)
        );
    }

    #[test]
    fn huge_inputs_do_not_panic() {
        let long = "a".repeat(100_000);
        let _ = parse(&long, &[&long, &long, &long]);
        let many = "[x".repeat(50_000);
        let _ = parse(&many, &[]);
        let dots = "a.".repeat(50_000) + "S01E02.mkv";
        let _ = parse(&dots, &[]);
        let marker_late = "a ".repeat(400) + "S01E02";
        // Input past the cap is ignored, so the marker is never seen.
        assert!(matches!(
            parse(&marker_late, &[]),
            ParsedMedia::Unknown { .. }
        ));
    }

    #[test]
    fn hostile_strings_do_not_panic() {
        let inputs = [
            "S",
            "S0",
            "S01E",
            "S01E02-",
            "S01E02-E",
            "S99999E1",
            "1x",
            "x1",
            "((((",
            "))))",
            "[[[]",
            "]]][[[",
            "-",
            " - ",
            " - - - ",
            "Season",
            "Season 99999 Episode",
            "Ep",
            "Episode 99999999999",
            "S01E99999999999",
            "\0\0",
            "\u{FFFF}",
            "\u{3010}\u{3010}",
            "2024-",
            "2024-03-",
            "-03-15",
            "e",
            "E1E",
            "v2",
            "12v",
            "12v999",
            "...",
            "___",
            "\t\n",
        ];
        for s in inputs {
            let _ = parse(s, &[s, s]);
            let _ = is_video_file(s);
        }
    }

    #[test]
    fn extra_parents_are_ignored() {
        assert_eq!(
            parse("S01E01.mkv", &["Season 1", "First Show", "Second Show"]),
            ep("First Show", Some(1), 1)
        );
        assert_eq!(
            parse("S01E01.mkv", &["Season 1", "Specials", "Late Show"]),
            unknown("S01E01")
        );
    }

    #[test]
    fn title_is_never_empty() {
        for name in ["()", "[x]", "(1080p)", "...mkv", "S01E02", "- - -", "x264"] {
            let title = match parse(name, &[]) {
                ParsedMedia::Episode { show, .. } => show,
                ParsedMedia::Movie { title, .. } | ParsedMedia::Unknown { title } => title,
            };
            assert!(!title.trim().is_empty(), "empty title for {name:?}");
        }
    }

    #[test]
    fn video_extensions() {
        for name in [
            "a.mkv",
            "a.MP4",
            "a.avi",
            "a.mov",
            "a.wmv",
            "a.m4v",
            "a.webm",
            "a.ts",
            "a.m2ts",
            "a.flv",
            "a.mpg",
            "a.mpeg",
            "a.ogv",
            "a.3gp",
            "dir/a.MkV",
        ] {
            assert!(is_video_file(name), "{name}");
        }
        for name in [
            "a.txt",
            "a",
            "a.srt",
            "mkv",
            "a.mkv.part",
            "",
            "a.",
            "a.jpg",
        ] {
            assert!(!is_video_file(name), "{name}");
        }
    }
}
