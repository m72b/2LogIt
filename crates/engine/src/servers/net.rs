//! Network access for media servers (Feature 7b, ADR 0006): address policy,
//! a small HTTP/1.1 client and WebSocket connections.
//!
//! Rules enforced here, for every request:
//! * **Address policy**: `https` anywhere; `http` only to this PC or the
//!   local network: loopback, RFC 1918 (10/8, 172.16/12, 192.168/16),
//!   link-local (169.254/16, fe80::/10), IPv6 unique-local (fc00::/7),
//!   `localhost` and `*.local` names. A name is resolved first and *every*
//!   address it resolves to must be local, and the connection goes to that
//!   address (no second lookup, so a name cannot switch to a public address
//!   between check and connect).
//! * TLS is verified by Windows (rustls with the platform verifier, ring
//!   crypto). There is no "accept invalid certificates" switch.
//! * **No redirects**: a 3xx answer is an error (never followed).
//! * Timeouts on resolve, connect, TLS, writing and reading (one overall
//!   deadline per request) and caps on the response head and body.
//! * Error messages never contain the address, the path or a token.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;
use twologit_core::secret::zero_bytes;

/// Longest accepted base address.
pub const MAX_URL_LEN: usize = 512;
/// Largest response head (status line + headers).
const MAX_HEAD: usize = 32 * 1024;
/// Default overall deadline of a request.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
/// Default cap on a response body.
pub const DEFAULT_BODY_CAP: usize = 4 * 1024 * 1024;

/// Why a request failed. `Display` never contains an address or a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetError {
    /// The address is not allowed (http to a public address, ...).
    Policy(String),
    Resolve,
    Connect,
    Tls,
    Timeout,
    /// The server answered with this HTTP status (2xx expected).
    Status(u16),
    /// A redirect (never followed).
    Redirect,
    TooLarge,
    /// The answer is not what the protocol says.
    Protocol(String),
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetError::Policy(m) => write!(f, "address not allowed: {m}"),
            NetError::Resolve => f.write_str("the server name could not be resolved"),
            NetError::Connect => f.write_str("could not connect to the server"),
            NetError::Tls => f.write_str("the secure connection failed (certificate not trusted?)"),
            NetError::Timeout => f.write_str("the server did not answer in time"),
            NetError::Status(s) => write!(f, "the server answered with HTTP status {s}"),
            NetError::Redirect => f.write_str("the server answered with a redirect (not followed)"),
            NetError::TooLarge => f.write_str("the server's answer was too large"),
            NetError::Protocol(m) => write!(f, "unexpected answer from the server: {m}"),
        }
    }
}

/// A validated, normalised base address: `scheme://host[:port][/prefix]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUrl {
    pub tls: bool,
    /// Lowercase; IPv6 without brackets.
    pub host: String,
    pub port: u16,
    /// Path prefix without a trailing slash (`""` or `/jellyfin`).
    pub prefix: String,
}

fn host_ok(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

impl BaseUrl {
    /// Parse what the user typed (`192.168.1.5:8096`, `https://media.example.org/jellyfin/`).
    /// A missing scheme means `http`. Never accepts user info, a query or a
    /// fragment.
    pub fn parse(input: &str) -> Result<Self, NetError> {
        let bad = |m: &str| NetError::Policy(m.to_owned());
        let s = input.trim();
        if s.is_empty() || s.len() > MAX_URL_LEN {
            return Err(bad("enter the server's address (at most 512 characters)"));
        }
        if s.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(bad("the address contains spaces or control characters"));
        }
        let (tls, rest) = match s.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => (true, rest),
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => (false, rest),
            Some(_) => return Err(bad("only http and https addresses are supported")),
            None => (false, s),
        };
        if rest.contains(['?', '#', '@', '\\']) {
            return Err(bad(
                "the address must not contain a query, a fragment or a user name",
            ));
        }
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or_else(|| bad("bad IPv6 address"))?;
            let port = match after {
                "" => None,
                p => Some(p.strip_prefix(':').ok_or_else(|| bad("bad port"))?),
            };
            h.parse::<std::net::Ipv6Addr>()
                .map_err(|_| bad("bad IPv6 address"))?;
            (h.to_ascii_lowercase(), port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_ascii_lowercase(), Some(p)),
                None => (authority.to_ascii_lowercase(), None),
            }
        };
        if host.parse::<IpAddr>().is_err() && !host_ok(&host) {
            return Err(bad("bad server name"));
        }
        let port = match port {
            Some(p) => p
                .parse::<u16>()
                .ok()
                .filter(|p| *p > 0)
                .ok_or_else(|| bad("bad port"))?,
            None if tls => 443,
            None => 80,
        };
        let prefix = path.trim_end_matches('/');
        if !prefix.is_empty()
            && (!prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._~/".contains(&b))
                || prefix.split('/').any(|seg| seg == "." || seg == "..")
                || prefix.contains("//"))
        {
            return Err(bad(
                "the address path may only contain letters, digits and - . _ ~ /",
            ));
        }
        let url = Self {
            tls,
            host,
            port,
            prefix: prefix.to_owned(),
        };
        url.check_policy()?;
        Ok(url)
    }

    /// `http` only to local addresses (see the module docs). Literal
    /// addresses are checked here; names again after resolving.
    pub fn check_policy(&self) -> Result<(), NetError> {
        if self.tls {
            return Ok(());
        }
        let ok = match self.host.parse::<IpAddr>() {
            Ok(ip) => is_local_ip(ip),
            Err(_) => is_local_name(&self.host),
        };
        if ok {
            Ok(())
        } else {
            Err(NetError::Policy(
                "plain http is only allowed on this PC or the local network; use https".into(),
            ))
        }
    }

    fn default_port(&self) -> bool {
        self.port == if self.tls { 443 } else { 80 }
    }

    /// `host[:port]` as sent in `Host`.
    pub fn authority(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.default_port() {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    /// The normalised address (stored in `media_servers.base_url`).
    pub fn as_string(&self) -> String {
        format!(
            "{}://{}{}",
            if self.tls { "https" } else { "http" },
            self.authority(),
            self.prefix
        )
    }

    /// The request target for `path` (which starts with `/`).
    pub fn target(&self, path: &str) -> String {
        format!("{}{path}", self.prefix)
    }
}

/// Loopback, RFC 1918, link-local, IPv6 unique-local (and IPv4-mapped
/// forms of those).
pub fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_local_ip(IpAddr::V4(v4));
            }
            let seg = v6.segments()[0];
            v6.is_loopback() || (seg & 0xffc0) == 0xfe80 || (seg & 0xfe00) == 0xfc00
        }
    }
}

/// `localhost` and multicast-DNS names (`*.local`).
pub fn is_local_name(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local")
}

/// Percent-encode a query value (RFC 3986 unreserved characters kept).
pub fn encode_query(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Resolve `url` and apply the address policy to every address.
pub async fn resolve(url: &BaseUrl) -> Result<SocketAddr, NetError> {
    if let Ok(ip) = url.host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, url.port));
    }
    let addrs: Vec<SocketAddr> = timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((url.host.as_str(), url.port)),
    )
    .await
    .map_err(|_| NetError::Timeout)?
    .map_err(|_| NetError::Resolve)?
    .collect();
    if addrs.is_empty() {
        return Err(NetError::Resolve);
    }
    if !url.tls && !addrs.iter().all(|a| is_local_ip(a.ip())) {
        return Err(NetError::Policy(
            "this name resolves to an address outside the local network; use https".into(),
        ));
    }
    // Prefer IPv4 (home servers often listen on IPv4 only).
    Ok(addrs
        .iter()
        .find(|a| a.is_ipv4())
        .copied()
        .unwrap_or(addrs[0]))
}

/// A byte stream (plain TCP or TLS).
pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

fn tls_config() -> Result<Arc<rustls::ClientConfig>, NetError> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            use rustls_platform_verifier::BuilderVerifierExt;
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| e.to_string())?
                .with_platform_verifier()
                .map_err(|e| e.to_string())
                .map(|b| Arc::new(b.with_no_client_auth()))
        })
        .clone()
        .map_err(|e| {
            tracing::error!(error = %e, "TLS is not available");
            NetError::Tls
        })
}

/// Open a connection to `url` (policy checked, resolved once).
pub async fn connect(url: &BaseUrl) -> Result<Box<dyn Io>, NetError> {
    url.check_policy()?;
    let addr = resolve(url).await?;
    let tcp = timeout(Duration::from_secs(8), TcpStream::connect(addr))
        .await
        .map_err(|_| NetError::Timeout)?
        .map_err(|_| NetError::Connect)?;
    let _ = tcp.set_nodelay(true);
    if !url.tls {
        return Ok(Box::new(tcp));
    }
    let name = match url.host.parse::<IpAddr>() {
        Ok(ip) => ServerName::IpAddress(ip.into()),
        Err(_) => ServerName::try_from(url.host.clone()).map_err(|_| NetError::Tls)?,
    };
    let connector = TlsConnector::from(tls_config()?);
    let tls = timeout(Duration::from_secs(10), connector.connect(name, tcp))
        .await
        .map_err(|_| NetError::Timeout)?
        .map_err(|e| {
            tracing::debug!(error = %e, "TLS handshake failed");
            NetError::Tls
        })?;
    Ok(Box::new(tls))
}

/// One HTTP request.
pub struct Request<'a> {
    pub method: &'static str,
    /// Path and query relative to the base address (starts with `/`). May
    /// contain a token: never logged.
    pub path: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Option<Vec<u8>>,
    pub body_cap: usize,
    pub timeout: Duration,
    pub base: &'a BaseUrl,
}

impl<'a> Request<'a> {
    pub fn get(base: &'a BaseUrl, path: impl Into<String>) -> Self {
        Self {
            method: "GET",
            path: path.into(),
            headers: Vec::new(),
            body: None,
            body_cap: DEFAULT_BODY_CAP,
            timeout: REQUEST_TIMEOUT,
            base,
        }
    }

    pub fn post_json(base: &'a BaseUrl, path: impl Into<String>, body: Vec<u8>) -> Self {
        let mut r = Self::get(base, path);
        r.method = "POST";
        r.headers.push(("Content-Type", "application/json".into()));
        r.body = Some(body);
        r
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub fn cap(mut self, bytes: usize) -> Self {
        self.body_cap = bytes;
        self
    }

    pub fn deadline(mut self, d: Duration) -> Self {
        self.timeout = d;
        self
    }
}

impl Drop for Request<'_> {
    fn drop(&mut self) {
        // Paths, headers and bodies may hold tokens or a password.
        twologit_core::secret::zero_string(&mut self.path);
        for (_, v) in &mut self.headers {
            twologit_core::secret::zero_string(v);
        }
        if let Some(b) = &mut self.body {
            zero_bytes(b);
        }
    }
}

/// A 2xx answer. Bodies may hold tokens (sign-in answers): `Debug` never
/// prints the body, and it is zeroed when the response is dropped.
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
    /// The few response headers the clients use (lowercase names; see
    /// [`KEPT_HEADERS`]).
    pub headers: Vec<(&'static str, String)>,
}

/// Response headers kept on a [`Response`] (rate limits and HTTP caching).
pub const KEPT_HEADERS: &[&str] = &[
    "retry-after",
    "cache-control",
    "expires",
    "etag",
    "last-modified",
    "date",
    "age",
    "x-pagination-page-count",
];

impl Response {
    /// A kept header's value.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

impl std::fmt::Debug for Response {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Response")
            .field("status", &self.status)
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl Drop for Response {
    fn drop(&mut self) {
        zero_bytes(&mut self.body);
    }
}

impl Response {
    pub fn json<T: serde::de::DeserializeOwned>(&self) -> Result<T, NetError> {
        serde_json::from_slice(&self.body).map_err(|e| {
            NetError::Protocol(format!("not the expected JSON ({})", e.classify_name()))
        })
    }
}

trait ClassifyName {
    fn classify_name(&self) -> &'static str;
}

impl ClassifyName for serde_json::Error {
    fn classify_name(&self) -> &'static str {
        match self.classify() {
            serde_json::error::Category::Io => "io",
            serde_json::error::Category::Syntax => "syntax",
            serde_json::error::Category::Data => "data",
            serde_json::error::Category::Eof => "truncated",
        }
    }
}

/// Send `req`; a 2xx answer is returned, anything else is an error
/// (`Status`, `Redirect`).
pub async fn send(req: Request<'_>) -> Result<Response, NetError> {
    let response = send_any(req).await?;
    match response.status {
        200..=299 => Ok(response),
        s => Err(NetError::Status(s)),
    }
}

/// Send `req` and return the answer whatever its status (the caller reads
/// error bodies, e.g. a rate-limit reason), except a redirect, which is
/// still an error (never followed).
pub async fn send_any(req: Request<'_>) -> Result<Response, NetError> {
    let deadline = req.timeout;
    let response = timeout(deadline, send_inner(&req))
        .await
        .map_err(|_| NetError::Timeout)??;
    match response.status {
        // 304 Not Modified answers a conditional request; it is no redirect.
        304 => Ok(response),
        300..=399 => Err(NetError::Redirect),
        _ => Ok(response),
    }
}

/// `application/x-www-form-urlencoded` body of `pairs` (values may be
/// secrets: the caller's `Request` zeroes the body after sending).
pub fn form_body(pairs: &[(&str, &str)]) -> Vec<u8> {
    // Sized for the worst case up front (no reallocation leaves a copy of
    // a secret behind), and every temporary is zeroed.
    let capacity = pairs.iter().map(|(k, v)| 3 * (k.len() + v.len()) + 2).sum();
    let mut out = String::with_capacity(capacity);
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        let mut key = encode_query(k);
        out.push_str(&key);
        twologit_core::secret::zero_string(&mut key);
        out.push('=');
        let mut value = encode_query(v);
        out.push_str(&value);
        twologit_core::secret::zero_string(&mut value);
    }
    out.into_bytes()
}

async fn send_inner(req: &Request<'_>) -> Result<Response, NetError> {
    let mut io = connect(req.base).await?;
    // The target may hold a secret (the Last.fm API key): zeroed after use.
    let mut target = req.base.target(&req.path);
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nUser-Agent: 2LogIt/{}\r\n",
        req.method,
        target,
        req.base.authority(),
        env!("CARGO_PKG_VERSION")
    );
    twologit_core::secret::zero_string(&mut target);
    for (k, v) in &req.headers {
        if v.contains(['\r', '\n']) {
            twologit_core::secret::zero_string(&mut head);
            return Err(NetError::Protocol("bad header value".into()));
        }
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if let Some(body) = &req.body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    let mut out = head.into_bytes();
    if let Some(body) = &req.body {
        out.extend_from_slice(body);
    }
    let written = io.write_all(&out).await;
    zero_bytes(&mut out);
    written.map_err(|_| NetError::Connect)?;
    let _ = io.flush().await;
    read_response(&mut io, req.body_cap).await
}

/// Read one HTTP/1.1 response (Content-Length, chunked, or until close).
pub async fn read_response<S: AsyncRead + Unpin + ?Sized>(
    io: &mut S,
    cap: usize,
) -> Result<Response, NetError> {
    let mut buf: Vec<u8> = Vec::with_capacity(8192);
    loop {
        let (status, head_len, length, chunked, headers) = loop {
            if let Some(parsed) = parse_head(&buf)? {
                break parsed;
            }
            if buf.len() > MAX_HEAD {
                return Err(NetError::TooLarge);
            }
            let mut chunk = [0u8; 8192];
            let n = io.read(&mut chunk).await.map_err(|_| NetError::Connect)?;
            if n == 0 {
                return Err(NetError::Protocol("connection closed early".into()));
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        if (100..200).contains(&status) {
            buf.drain(..head_len);
            continue;
        }
        let mut rest = buf.split_off(head_len);
        let body = if chunked {
            read_chunked(io, &mut rest, cap).await?
        } else {
            read_body(io, rest, length, cap).await?
        };
        return Ok(Response {
            status,
            body,
            headers,
        });
    }
}

type Head = (u16, usize, Option<usize>, bool, Vec<(&'static str, String)>);

fn parse_head(buf: &[u8]) -> Result<Option<Head>, NetError> {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    match resp.parse(buf) {
        Ok(httparse::Status::Complete(len)) => {
            let status = resp.code.unwrap_or(0);
            let mut length = None;
            let mut chunked = false;
            let mut kept = Vec::new();
            for h in resp.headers.iter() {
                if let Some(name) = KEPT_HEADERS.iter().find(|k| h.name.eq_ignore_ascii_case(k)) {
                    if let Ok(v) = std::str::from_utf8(h.value) {
                        kept.push((*name, v.trim().chars().take(256).collect()));
                    }
                }
                if h.name.eq_ignore_ascii_case("content-length") {
                    let v = std::str::from_utf8(h.value)
                        .ok()
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .ok_or_else(|| NetError::Protocol("bad Content-Length".into()))?;
                    if length.is_some_and(|l| l != v) {
                        return Err(NetError::Protocol("conflicting Content-Length".into()));
                    }
                    length = Some(v);
                } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
                    chunked = String::from_utf8_lossy(h.value)
                        .to_ascii_lowercase()
                        .contains("chunked");
                }
            }
            Ok(Some((status, len, length, chunked, kept)))
        }
        Ok(httparse::Status::Partial) => Ok(None),
        Err(_) => Err(NetError::Protocol("not an HTTP response".into())),
    }
}

async fn read_body<S: AsyncRead + Unpin + ?Sized>(
    io: &mut S,
    mut body: Vec<u8>,
    length: Option<usize>,
    cap: usize,
) -> Result<Vec<u8>, NetError> {
    if length.is_some_and(|l| l > cap) {
        return Err(NetError::TooLarge);
    }
    let mut chunk = [0u8; 16384];
    if length.is_none() && body.len() > cap {
        zero_bytes(&mut body);
        return Err(NetError::TooLarge);
    }
    loop {
        if let Some(l) = length {
            if body.len() >= l {
                body.truncate(l);
                return Ok(body);
            }
        }
        let n = io.read(&mut chunk).await.map_err(|_| NetError::Connect)?;
        if n == 0 {
            return match length {
                Some(_) => Err(NetError::Protocol("connection closed early".into())),
                None => Ok(body),
            };
        }
        body.extend_from_slice(&chunk[..n]);
        // Bytes beyond a known length are dropped above; without one the
        // cap is exact.
        if length.is_none() && body.len() > cap {
            zero_bytes(&mut body);
            return Err(NetError::TooLarge);
        }
    }
}

async fn read_chunked<S: AsyncRead + Unpin + ?Sized>(
    io: &mut S,
    pending: &mut Vec<u8>,
    cap: usize,
) -> Result<Vec<u8>, NetError> {
    let mut body = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        // Need a full size line.
        let line_end = loop {
            if let Some(i) = pending.windows(2).position(|w| w == b"\r\n") {
                break i;
            }
            if pending.len() > 1024 {
                return Err(NetError::Protocol("bad chunk".into()));
            }
            let n = io.read(&mut chunk).await.map_err(|_| NetError::Connect)?;
            if n == 0 {
                return Err(NetError::Protocol("connection closed early".into()));
            }
            pending.extend_from_slice(&chunk[..n]);
        };
        let line = std::str::from_utf8(&pending[..line_end])
            .map_err(|_| NetError::Protocol("bad chunk".into()))?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| NetError::Protocol("bad chunk".into()))?;
        pending.drain(..line_end + 2);
        if size == 0 {
            return Ok(body);
        }
        if body.len().saturating_add(size) > cap {
            return Err(NetError::TooLarge);
        }
        while pending.len() < size + 2 {
            let n = io.read(&mut chunk).await.map_err(|_| NetError::Connect)?;
            if n == 0 {
                return Err(NetError::Protocol("connection closed early".into()));
            }
            pending.extend_from_slice(&chunk[..n]);
        }
        if &pending[size..size + 2] != b"\r\n" {
            return Err(NetError::Protocol("bad chunk".into()));
        }
        body.extend_from_slice(&pending[..size]);
        pending.drain(..size + 2);
    }
}

/// A WebSocket connection.
pub type WebSocket = tokio_tungstenite::WebSocketStream<Box<dyn Io>>;

/// Open a WebSocket to `path` (relative to the base address; may contain a
/// token, never logged). Messages are capped at 4 MiB. `path` and the
/// header values (which may hold a token) are zeroed afterwards; the copies
/// inside the WebSocket library's request cannot be.
pub async fn websocket(
    base: &BaseUrl,
    mut path: String,
    mut headers: Vec<(&'static str, String)>,
) -> Result<WebSocket, NetError> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;
    let result = async {
        let io = connect(base).await?;
        let mut url = format!(
            "{}://{}{}",
            if base.tls { "wss" } else { "ws" },
            base.authority(),
            base.target(&path)
        );
        let request = url.as_str().into_client_request();
        twologit_core::secret::zero_string(&mut url);
        let mut request =
            request.map_err(|_| NetError::Protocol("bad WebSocket address".into()))?;
        for (k, v) in &headers {
            let value =
                HeaderValue::from_str(v).map_err(|_| NetError::Protocol("bad header".into()))?;
            request.headers_mut().insert(*k, value);
        }
        let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
        config.max_message_size = Some(4 * 1024 * 1024);
        config.max_frame_size = Some(1024 * 1024);
        let (ws, _) = timeout(
            Duration::from_secs(10),
            tokio_tungstenite::client_async_with_config(request, io, Some(config)),
        )
        .await
        .map_err(|_| NetError::Timeout)?
        .map_err(|e| match e {
            tokio_tungstenite::tungstenite::Error::Http(r) => match r.status().as_u16() {
                300..=399 => NetError::Redirect,
                s => NetError::Status(s),
            },
            _ => NetError::Protocol("WebSocket handshake failed".into()),
        })?;
        Ok(ws)
    }
    .await;
    twologit_core::secret::zero_string(&mut path);
    for (_, v) in &mut headers {
        twologit_core::secret::zero_string(v);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_parsed_and_normalised() {
        let u = BaseUrl::parse("192.168.1.5:8096").unwrap();
        assert_eq!(u.as_string(), "http://192.168.1.5:8096");
        let u = BaseUrl::parse("HTTPS://Media.Example.org/jellyfin/").unwrap();
        assert_eq!(u.as_string(), "https://media.example.org/jellyfin");
        assert_eq!(u.port, 443);
        assert_eq!(u.target("/System/Info"), "/jellyfin/System/Info");
        let u = BaseUrl::parse("http://[fe80::1]:32400").unwrap();
        assert_eq!(u.authority(), "[fe80::1]:32400");
        assert_eq!(
            BaseUrl::parse("http://nas.local:8096").unwrap().as_string(),
            "http://nas.local:8096"
        );
        assert_eq!(
            BaseUrl::parse("http://localhost").unwrap().as_string(),
            "http://localhost"
        );
    }

    #[test]
    fn plain_http_only_on_the_local_network() {
        for ok in [
            "http://127.0.0.1:1",
            "http://10.0.0.2",
            "http://172.16.0.1",
            "http://172.31.255.255",
            "http://192.168.0.10:32400",
            "http://169.254.3.4",
            "http://[::1]:8096",
            "http://[fd12::5]",
            "http://[::ffff:192.168.1.2]",
            "https://8.8.8.8",
            "https://jellyfin.example.com",
        ] {
            assert!(BaseUrl::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "http://8.8.8.8",
            "http://172.32.0.1",
            "http://100.64.1.1",
            "http://jellyfin.example.com",
            "http://[2001:db8::1]",
            "http://[::ffff:8.8.8.8]",
            "ftp://192.168.1.1",
            "http://user:pw@192.168.1.1",
            "http://192.168.1.1/?x=1",
            "http://192.168.1.1/#a",
            "http://192.168.1.1/../x",
            "http://192.168.1.1:0",
            "http://192.168.1.1:99999",
            "http://bad_host",
            "http://192.168.1.1/a b",
            "",
        ] {
            assert!(BaseUrl::parse(bad).is_err(), "{bad}");
        }
        assert!(BaseUrl::parse(&format!("https://a.com/{}", "x".repeat(600))).is_err());
    }

    #[test]
    fn errors_never_contain_the_address() {
        let e = BaseUrl::parse("http://8.8.8.8/secret-token").unwrap_err();
        assert!(!e.to_string().contains("8.8.8.8"));
        assert!(!e.to_string().contains("secret"));
    }

    #[test]
    fn query_values_are_encoded() {
        assert_eq!(encode_query("a b&c=d/é"), "a%20b%26c%3Dd%2F%C3%A9");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn responses_are_parsed_with_caps() {
        let mut plain: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhelloEXTRA";
        let r = read_response(&mut plain, 100).await.unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, &b"hello"[..]));
        let mut chunked: &[u8] =
            b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n2;x\r\nde\r\n0\r\n\r\n";
        let r = read_response(&mut chunked, 100).await.unwrap();
        assert_eq!(r.body, b"abcde");
        let mut close: &[u8] = b"HTTP/1.0 404 Not Found\r\n\r\nnope";
        let r = read_response(&mut close, 100).await.unwrap();
        assert_eq!((r.status, r.body.as_slice()), (404, &b"nope"[..]));
        let mut big: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n";
        assert_eq!(
            read_response(&mut big, 100).await.unwrap_err(),
            NetError::TooLarge
        );
        let mut close_big: &[u8] = b"HTTP/1.1 200 OK\r\n\r\n0123456789ABC";
        assert_eq!(
            read_response(&mut close_big, 10).await.unwrap_err(),
            NetError::TooLarge,
            "the cap is exact without a length"
        );
        let mut bad_crlf: &[u8] =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabcXY0\r\n\r\n";
        assert!(read_response(&mut bad_crlf, 100).await.is_err());
        let mut two_lengths: &[u8] =
            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 5\r\n\r\nhello";
        assert!(read_response(&mut two_lengths, 100).await.is_err());
        let r = read_response(
            &mut &b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nsecret"[..],
            100,
        )
        .await
        .unwrap();
        assert!(
            !format!("{r:?}").contains("secret"),
            "Debug never prints the body"
        );
        let mut big_chunk: &[u8] = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nFFFF\r\n";
        assert_eq!(
            read_response(&mut big_chunk, 100).await.unwrap_err(),
            NetError::TooLarge
        );
        let mut garbage: &[u8] = b"\x00\x01 not http\r\n\r\n";
        assert!(read_response(&mut garbage, 100).await.is_err());
        let long_head = format!("HTTP/1.1 200 OK\r\nX: {}\r\n", "a".repeat(40_000));
        let mut long_head = long_head.as_bytes();
        assert!(read_response(&mut long_head, 100).await.is_err());
    }
}
