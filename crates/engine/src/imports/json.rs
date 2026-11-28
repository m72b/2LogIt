//! Streaming, typed, lenient JSON decoding of the history files.
//!
//! * The input goes through [`Guard`]: it counts bytes (progress), stops at
//!   a size cap, refuses any single JSON string longer than
//!   [`MAX_STRING_BYTES`] (so a hostile file cannot make serde_json's scratch
//!   buffer grow to the file size), refuses nesting deeper than
//!   [`MAX_DEPTH`] (serde_json skips ignored values iteratively, keeping one
//!   byte per open `[` / `{`, so 64 MiB of `[` would cost about 100 MiB) and
//!   answers a cancellation at the next read.
//! * [`sniff`] removes a UTF-8 BOM and refuses UTF-16 and HTML (Takeout's
//!   other format) with a clear message.
//! * The top-level array is visited element by element
//!   ([`for_each_element`]): no `serde_json::Value` tree, no `Vec` of all
//!   entries; each element is a typed struct whose fields are lenient
//!   ([`LStr`], [`LNum`], [`LBool`]): a field of an unexpected type becomes
//!   `None` instead of failing the file; unknown fields (IP address,
//!   country, platform, user agent, ...) are skipped by serde without being
//!   allocated. Nesting is limited by the guard ([`MAX_DEPTH`]); the real
//!   formats nest at most 3 levels.

use std::fmt;
use std::io::{self, Read};
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

/// Longest JSON string accepted (bytes as written, escapes included).
pub const MAX_STRING_BYTES: usize = 64 * 1024;
/// Deepest nesting of `[` / `{` accepted (the history formats use 3).
pub const MAX_DEPTH: u32 = 64;
/// Longest string value kept from a field (characters).
const MAX_KEPT_CHARS: usize = 1000;

/// Why the guard stopped the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardStop {
    Cancelled,
    TooLarge,
    StringTooLong,
    TooDeep,
}

impl fmt::Display for GuardStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GuardStop::Cancelled => "cancelled",
            GuardStop::TooLarge => "the file is larger than allowed",
            GuardStop::StringTooLong => "the file contains an implausibly long text value",
            GuardStop::TooDeep => "the file is nested implausibly deep",
        })
    }
}

impl std::error::Error for GuardStop {}

/// See the module docs.
pub struct Guard<R> {
    inner: R,
    limit: u64,
    read: u64,
    progress: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    in_string: bool,
    escape: bool,
    string_len: usize,
    depth: u32,
}

impl<R: Read> Guard<R> {
    pub fn new(inner: R, limit: u64, progress: Arc<AtomicU64>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            inner,
            limit,
            read: 0,
            progress,
            cancel,
            in_string: false,
            escape: false,
            string_len: 0,
            depth: 0,
        }
    }
}

fn stop(why: GuardStop) -> io::Error {
    io::Error::other(why)
}

impl<R: Read> Read for Guard<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(stop(GuardStop::Cancelled));
        }
        let n = self.inner.read(buf)?;
        self.read += n as u64;
        if self.read > self.limit {
            return Err(stop(GuardStop::TooLarge));
        }
        self.progress.fetch_add(n as u64, Ordering::Relaxed);
        for &b in &buf[..n] {
            if self.in_string {
                if self.escape {
                    self.escape = false;
                } else if b == b'\\' {
                    self.escape = true;
                } else if b == b'"' {
                    self.in_string = false;
                    continue;
                }
                self.string_len += 1;
                if self.string_len > MAX_STRING_BYTES {
                    return Err(stop(GuardStop::StringTooLong));
                }
            } else {
                match b {
                    b'"' => {
                        self.in_string = true;
                        self.string_len = 0;
                    }
                    b'[' | b'{' => {
                        self.depth += 1;
                        if self.depth > MAX_DEPTH {
                            return Err(stop(GuardStop::TooDeep));
                        }
                    }
                    b']' | b'}' => self.depth = self.depth.saturating_sub(1),
                    _ => {}
                }
            }
        }
        Ok(n)
    }
}

/// The first bytes of a file, put back in front of the rest.
pub struct Sniffed<R> {
    head: Vec<u8>,
    pos: usize,
    inner: R,
}

impl<R: Read> Read for Sniffed<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.head.len() {
            let n = buf.len().min(self.head.len() - self.pos);
            buf[..n].copy_from_slice(&self.head[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

/// What the start of a file says.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SniffError {
    #[error(
        "this is the HTML version of the history; in Google Takeout choose the JSON format for \
         the YouTube history and export again"
    )]
    Html,
    #[error("the file is UTF-16 text; history files are UTF-8 JSON")]
    Utf16,
    #[error("the file is empty")]
    Empty,
    #[error("the file is not a history list (JSON list expected)")]
    NotAList,
    #[error("could not read the file")]
    Io,
    /// The guard stopped the input while sniffing (too deep, cancelled, ...).
    #[error("{0}")]
    Stopped(GuardStop),
}

/// Look at the start of `inner` (BOM, `<`, `[`), keep the bytes.
pub fn sniff<R: Read>(mut inner: R) -> Result<Sniffed<R>, SniffError> {
    let mut head = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    // Read until a non-whitespace byte appears (at most 64 KiB of blanks).
    let first = loop {
        let n = inner.read(&mut chunk).map_err(|e| {
            match e.get_ref().and_then(|r| r.downcast_ref::<GuardStop>()) {
                Some(g) => SniffError::Stopped(*g),
                None => SniffError::Io,
            }
        })?;
        if n == 0 {
            return Err(SniffError::Empty);
        }
        head.extend_from_slice(&chunk[..n]);
        if head.starts_with(&[0xFF, 0xFE]) || head.starts_with(&[0xFE, 0xFF]) {
            return Err(SniffError::Utf16);
        }
        let body = head.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&head);
        if let Some(&b) = body.iter().find(|b| !b.is_ascii_whitespace()) {
            break b;
        }
        if head.len() > 64 * 1024 {
            return Err(SniffError::Empty);
        }
    };
    match first {
        b'[' => {}
        b'<' => return Err(SniffError::Html),
        0 => return Err(SniffError::Utf16),
        _ => return Err(SniffError::NotAList),
    }
    let pos = if head.starts_with(&[0xEF, 0xBB, 0xBF]) {
        3
    } else {
        0
    };
    Ok(Sniffed { head, pos, inner })
}

// ---------------------------------------------------------------- lenient fields

/// A string field; any other JSON type is `None`. At most 1000 characters
/// are kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LStr(pub Option<String>);

/// An integer field: an integer, a float (truncated) or a numeric string.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LNum(pub Option<i64>);

/// A boolean field (`true` / `false`, also `"true"` / `"false"`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LBool(pub Option<bool>);

macro_rules! skip_containers {
    () => {
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            Ok(Default::default())
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
            Ok(Default::default())
        }
        fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Default::default())
        }
        fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
            Ok(Default::default())
        }
    };
}

struct StrVisitor;
impl<'de> Visitor<'de> for StrVisitor {
    type Value = LStr;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<LStr, E> {
        Ok(LStr(Some(v.chars().take(MAX_KEPT_CHARS).collect())))
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<LStr, E> {
        Ok(LStr(None))
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<LStr, E> {
        Ok(LStr(None))
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<LStr, E> {
        Ok(LStr(None))
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<LStr, E> {
        Ok(LStr(None))
    }
    skip_containers!();
}

impl<'de> Deserialize<'de> for LStr {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(StrVisitor)
    }
}

struct NumVisitor;
impl<'de> Visitor<'de> for NumVisitor {
    type Value = LNum;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<LNum, E> {
        Ok(LNum(v.trim().parse().ok()))
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<LNum, E> {
        Ok(LNum(None))
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<LNum, E> {
        Ok(LNum(Some(v)))
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<LNum, E> {
        Ok(LNum(i64::try_from(v).ok()))
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<LNum, E> {
        Ok(LNum(
            (v.is_finite() && v.abs() < 9.0e15).then_some(v.trunc() as i64),
        ))
    }
    skip_containers!();
}

impl<'de> Deserialize<'de> for LNum {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(NumVisitor)
    }
}

struct BoolVisitor;
impl<'de> Visitor<'de> for BoolVisitor {
    type Value = LBool;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<LBool, E> {
        Ok(LBool(Some(v)))
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<LBool, E> {
        Ok(LBool(match v.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        }))
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<LBool, E> {
        Ok(LBool(None))
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<LBool, E> {
        Ok(LBool(None))
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<LBool, E> {
        Ok(LBool(None))
    }
    skip_containers!();
}

impl<'de> Deserialize<'de> for LBool {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(BoolVisitor)
    }
}

/// An object decoded as `T`; any other JSON value is `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LObj<T>(pub Option<T>);

impl<T> Default for LObj<T> {
    fn default() -> Self {
        Self(None)
    }
}

struct ObjVisitor<T>(PhantomData<T>);
impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjVisitor<T> {
    type Value = LObj<T>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<LObj<T>, A::Error> {
        T::deserialize(de::value::MapAccessDeserializer::new(map)).map(|t| LObj(Some(t)))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<LObj<T>, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(LObj(None))
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<LObj<T>, E> {
        Ok(LObj(None))
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<LObj<T>, E> {
        Ok(LObj(None))
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<LObj<T>, E> {
        Ok(LObj(None))
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<LObj<T>, E> {
        Ok(LObj(None))
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<LObj<T>, E> {
        Ok(LObj(None))
    }
    fn visit_unit<E: de::Error>(self) -> Result<LObj<T>, E> {
        Ok(LObj(None))
    }
    fn visit_none<E: de::Error>(self) -> Result<LObj<T>, E> {
        Ok(LObj(None))
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for LObj<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(ObjVisitor(PhantomData))
    }
}

/// A list of objects decoded as `T` (at most 8 kept; other values skipped);
/// anything that is not a list is empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LList<T>(pub Vec<T>);

impl<T> Default for LList<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

struct ListVisitor<T>(PhantomData<T>);
impl<'de, T: Deserialize<'de>> Visitor<'de> for ListVisitor<T> {
    type Value = LList<T>;
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any value")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<LList<T>, A::Error> {
        let mut out = Vec::new();
        while let Some(LObj(item)) = seq.next_element::<LObj<T>>()? {
            if let (Some(item), true) = (item, out.len() < 8) {
                out.push(item);
            }
        }
        Ok(LList(out))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<LList<T>, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(LList::default())
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<LList<T>, E> {
        Ok(LList::default())
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<LList<T>, E> {
        Ok(LList::default())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<LList<T>, E> {
        Ok(LList::default())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<LList<T>, E> {
        Ok(LList::default())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<LList<T>, E> {
        Ok(LList::default())
    }
    fn visit_unit<E: de::Error>(self) -> Result<LList<T>, E> {
        Ok(LList::default())
    }
    fn visit_none<E: de::Error>(self) -> Result<LList<T>, E> {
        Ok(LList::default())
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for LList<T> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(ListVisitor(PhantomData))
    }
}

// ---------------------------------------------------------------- the array

/// Why decoding stopped.
#[derive(Debug)]
pub enum JsonStop {
    /// The guard stopped the input (cancel, size, long string).
    Guard(GuardStop),
    /// The callback asked to stop (its message).
    Callback(String),
    /// Not valid JSON (or not UTF-8), with the position.
    Syntax {
        line: usize,
        column: usize,
    },
    Io,
}

impl fmt::Display for JsonStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            JsonStop::Guard(g) => write!(f, "{g}"),
            JsonStop::Callback(m) => f.write_str(m),
            JsonStop::Syntax { line, column } => write!(
                f,
                "the file is not valid UTF-8 JSON (line {line}, column {column})"
            ),
            JsonStop::Io => f.write_str("could not read the file"),
        }
    }
}

struct ElementsSeed<'f, T, F> {
    f: &'f mut F,
    _t: PhantomData<T>,
}

const CALLBACK_STOP: &str = "\u{0}2logit-callback-stop";

impl<'de, T, F> Visitor<'de> for ElementsSeed<'_, T, F>
where
    T: Deserialize<'de>,
    F: FnMut(Option<T>) -> Result<(), String>,
{
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON list")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        while let Some(LObj(item)) = seq.next_element::<LObj<T>>()? {
            (self.f)(item).map_err(|m| de::Error::custom(format!("{CALLBACK_STOP}{m}")))?;
        }
        Ok(())
    }
}

impl<'de, T, F> DeserializeSeed<'de> for ElementsSeed<'_, T, F>
where
    T: Deserialize<'de>,
    F: FnMut(Option<T>) -> Result<(), String>,
{
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_seq(self)
    }
}

/// Decode the top-level JSON array of `reader`, calling `f` with each
/// element (`None` for an element that is not an object). Returns the
/// number of elements.
pub fn for_each_element<R, T, F>(reader: R, mut f: F) -> Result<u64, JsonStop>
where
    R: Read,
    T: for<'de> Deserialize<'de>,
    F: FnMut(Option<T>) -> Result<(), String>,
{
    let mut count = 0u64;
    let mut counting = |item: Option<T>| {
        count += 1;
        f(item)
    };
    let mut de = serde_json::Deserializer::from_reader(reader);
    let result = ElementsSeed {
        f: &mut counting,
        _t: PhantomData,
    }
    .deserialize(&mut de)
    .and_then(|()| de.end());
    match result {
        Ok(()) => Ok(count),
        Err(e) => Err(classify(e)),
    }
}

fn classify(e: serde_json::Error) -> JsonStop {
    let text = e.to_string();
    if let Some(i) = text.find(CALLBACK_STOP) {
        let rest = &text[i + CALLBACK_STOP.len()..];
        // serde_json appends " at line L column C".
        let msg = rest.rsplit_once(" at line ").map_or(rest, |(m, _)| m);
        return JsonStop::Callback(msg.to_owned());
    }
    if e.is_io() {
        let io: io::Error = e.into();
        if let Some(g) = io.get_ref().and_then(|r| r.downcast_ref::<GuardStop>()) {
            return JsonStop::Guard(*g);
        }
        return JsonStop::Io;
    }
    JsonStop::Syntax {
        line: e.line(),
        column: e.column(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default, Deserialize, PartialEq)]
    #[serde(default)]
    struct E {
        a: LStr,
        n: LNum,
        b: LBool,
        l: LList<Sub>,
    }

    #[derive(Debug, Default, Deserialize, PartialEq)]
    #[serde(default)]
    struct Sub {
        name: LStr,
    }

    fn guard(bytes: &[u8]) -> Guard<&[u8]> {
        Guard::new(
            bytes,
            1 << 30,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    fn decode(json: &str) -> Result<Vec<Option<E>>, JsonStop> {
        let mut out = Vec::new();
        for_each_element(guard(json.as_bytes()), |e: Option<E>| {
            out.push(e);
            Ok(())
        })?;
        Ok(out)
    }

    #[test]
    fn fields_are_lenient_and_unknown_fields_ignored() {
        let v = decode(
            r#"[{"a":"x","n":5,"b":true,"ip_addr":"1.2.3.4","l":[{"name":"c","url":"u"},3]},
                {"a":7,"n":"12","b":"false","l":"no"},
                {"a":null,"n":1.9,"b":1,"nested":{"deep":[1,[2,{"x":3}]]}},
                5, "str", null, [1,2]]"#,
        )
        .unwrap();
        assert_eq!(v.len(), 7);
        let e0 = v[0].as_ref().unwrap();
        assert_eq!(e0.a.0.as_deref(), Some("x"));
        assert_eq!(e0.n.0, Some(5));
        assert_eq!(e0.b.0, Some(true));
        assert_eq!(e0.l.0.len(), 1);
        assert_eq!(e0.l.0[0].name.0.as_deref(), Some("c"));
        let e1 = v[1].as_ref().unwrap();
        assert_eq!(
            (e1.a.0.clone(), e1.n.0, e1.b.0),
            (None, Some(12), Some(false))
        );
        let e2 = v[2].as_ref().unwrap();
        assert_eq!((e2.n.0, e2.b.0), (Some(1), None));
        assert!(v[3..].iter().all(Option::is_none));
    }

    #[test]
    fn hostile_input_stops_cleanly() {
        // Not JSON / truncated / trailing garbage.
        for bad in ["[{\"a\":", "[1,2", "[] x", "{\"a\":1}", "[\"\\ud800\"]"] {
            assert!(decode(bad).is_err(), "{bad}");
        }
        // Invalid UTF-8 inside a string.
        let mut bytes = b"[{\"a\":\"".to_vec();
        bytes.extend_from_slice(&[0xC3, 0x28]);
        bytes.extend_from_slice(b"\"}]");
        let r = for_each_element(guard(&bytes), |_: Option<E>| Ok(()));
        assert!(matches!(r, Err(JsonStop::Syntax { .. })), "{r:?}");
        // A huge string is refused by the guard before it is buffered.
        let huge = format!("[{{\"a\":\"{}\"}}]", "x".repeat(MAX_STRING_BYTES + 10));
        assert!(matches!(
            decode(&huge),
            Err(JsonStop::Guard(GuardStop::StringTooLong))
        ));
        // Nesting beyond MAX_DEPTH is refused by the guard (brackets inside
        // strings do not count); the formats' own depth is fine.
        let deep = format!("[{}{}]", "[".repeat(100_000), "]".repeat(100_000));
        assert!(matches!(
            decode(&deep),
            Err(JsonStop::Guard(GuardStop::TooDeep))
        ));
        let ok = format!(
            "[{{\"x\":{}{}}}, {{\"a\":\"{}\"}}]",
            "[".repeat(60),
            "]".repeat(60),
            "[".repeat(1000)
        );
        assert_eq!(decode(&ok).unwrap().len(), 2);
        // Size cap and cancellation.
        let big = format!("[{}]", vec!["1"; 10_000].join(","));
        let g = Guard::new(
            big.as_bytes(),
            100,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        assert!(matches!(
            for_each_element(g, |_: Option<E>| Ok(())),
            Err(JsonStop::Guard(GuardStop::TooLarge))
        ));
        let cancel = Arc::new(AtomicBool::new(true));
        let g = Guard::new(big.as_bytes(), 1 << 20, Arc::new(AtomicU64::new(0)), cancel);
        assert!(matches!(
            for_each_element(g, |_: Option<E>| Ok(())),
            Err(JsonStop::Guard(GuardStop::Cancelled))
        ));
        // A callback error stops with its message.
        let r = for_each_element(guard(b"[{},{}]"), |_: Option<E>| Err("enough".to_owned()));
        assert!(
            matches!(r, Err(JsonStop::Callback(ref m)) if m == "enough"),
            "{r:?}"
        );
    }

    #[test]
    fn sniffing() {
        let ok = sniff(&b"\xEF\xBB\xBF  [1]"[..]).unwrap();
        let mut s = String::new();
        let mut ok = ok;
        ok.read_to_string(&mut s).unwrap();
        assert_eq!(s, "  [1]");
        assert_eq!(
            sniff(&b"<!DOCTYPE html><html>"[..]).err(),
            Some(SniffError::Html)
        );
        assert_eq!(sniff(&b"\xFF\xFE[\x00"[..]).err(), Some(SniffError::Utf16));
        assert_eq!(sniff(&b"   "[..]).err(), Some(SniffError::Empty));
        assert_eq!(sniff(&b"{\"a\":1}"[..]).err(), Some(SniffError::NotAList));
        assert_eq!(sniff(&b"\x00[\x00"[..]).err(), Some(SniffError::Utf16));
    }
}
