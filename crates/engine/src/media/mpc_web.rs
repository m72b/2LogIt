//! MPC-HC / MPC-BE web interface (opt-in): `GET /variables.html` on
//! `127.0.0.1:<port>` only (never another host), with short timeouts and a
//! size cap. Only `file`, `filepath` (split into file name and parent
//! folder names in memory), `state` and `duration` are read; the response is
//! dropped right after parsing and never logged.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use super::classify::{OpenedFile, opened_file_from_path};
use super::tracker::{WebState, WebStatus};

const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const IO_TIMEOUT: Duration = Duration::from_millis(1000);
/// The whole request (connect, write, every read) ends within this.
const TOTAL_DEADLINE: Duration = Duration::from_millis(1500);
const MAX_RESPONSE: usize = 256 * 1024;

/// Ask the web interface on 127.0.0.1:`port`; `None` if it does not answer
/// like MPC.
pub fn query(port: u16) -> Option<WebStatus> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    query_at(addr, TOTAL_DEADLINE)
}

/// The request with one overall deadline: a server that answers slowly
/// (or drips bytes) is cut off after `total`, so the media thread (and the
/// engine's shutdown, which joins it) never waits longer.
fn query_at(addr: SocketAddr, total: Duration) -> Option<WebStatus> {
    let deadline = Instant::now() + total;
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
    };
    let mut stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT.min(remaining()?)).ok()?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT.min(remaining()?)))
        .ok()?;
    stream
        .write_all(b"GET /variables.html HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .ok()?;
    let mut body: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        stream.set_read_timeout(Some(remaining()?)).ok()?;
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if body.len() + n > MAX_RESPONSE {
                    return None;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let text = String::from_utf8_lossy(&body);
    let mut status = text.lines().next()?.split_whitespace();
    let version_ok = status.next().is_some_and(|v| v.starts_with("HTTP/1."));
    if !version_ok || status.next() != Some("200") {
        return None;
    }
    parse_variables(&text)
}

/// The text of `<p id="ID">...</p>`, entities decoded.
fn field(html: &str, id: &str) -> Option<String> {
    let open = format!("id=\"{id}\">");
    let start = html.find(&open)? + open.len();
    let len = html[start..].find("</")?;
    Some(decode(&html[start..start + len]))
}

fn decode(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#039;", "'")
        .replace("&amp;", "&")
        .trim()
        .to_owned()
}

/// Parse MPC's `variables.html`.
pub fn parse_variables(html: &str) -> Option<WebStatus> {
    let state = match field(html, "state")?.trim().parse::<i32>().ok()? {
        2 => WebState::Playing,
        1 => WebState::Paused,
        0 => WebState::Stopped,
        _ => WebState::Idle,
    };
    // A network stream's "path" is a URL: never split it into parents (URL
    // segments and hosts must not become names), and never keep a URL as a name.
    let file: Option<OpenedFile> = field(html, "filepath")
        .filter(|p| !p.is_empty() && !p.contains("://"))
        .and_then(|p| opened_file_from_path(&p))
        .or_else(|| {
            field(html, "file")
                .filter(|f| !f.is_empty() && !f.contains("://") && !f.contains('/'))
                .map(|file_name| OpenedFile {
                    file_name,
                    parents: Vec::new(),
                })
        });
    let length_ms = field(html, "duration")
        .and_then(|d| d.parse::<u64>().ok())
        .filter(|d| *d > 0);
    Some(WebStatus {
        state,
        file: if state == WebState::Idle { None } else { file },
        length_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<html><body>
<p id="file">Show.S01E02.mkv</p>
<p id="filepatharg">D:%5cTV%5cShow%5cShow.S01E02.mkv</p>
<p id="filepath">D:\TV\Show &amp; Co\Season 1\Show.S01E02.mkv</p>
<p id="filedir">D:\TV\Show &amp; Co\Season 1</p>
<p id="state">2</p>
<p id="statestring">Playing</p>
<p id="position">12000</p>
<p id="duration">2640000</p>
</body></html>"#;

    #[test]
    fn variables_page_is_parsed() {
        let s = parse_variables(PAGE).unwrap();
        assert_eq!(s.state, WebState::Playing);
        let f = s.file.unwrap();
        assert_eq!(f.file_name, "Show.S01E02.mkv");
        assert_eq!(f.parents, ["Season 1", "Show & Co"]);
        assert_eq!(s.length_ms, Some(2_640_000));
        let paused = PAGE.replace(r#"id="state">2"#, r#"id="state">1"#);
        assert_eq!(parse_variables(&paused).unwrap().state, WebState::Paused);
        let idle = PAGE.replace(r#"id="state">2"#, r#"id="state">-1"#);
        let s = parse_variables(&idle).unwrap();
        assert_eq!((s.state, s.file), (WebState::Idle, None));
        assert!(parse_variables("<html>not mpc</html>").is_none());
    }

    #[test]
    fn stream_urls_never_become_names_or_parents() {
        let url = PAGE.replace(
            r#"D:\TV\Show &amp; Co\Season 1\Show.S01E02.mkv"#,
            "https://cdn.example/u/john/S01E02.mp4",
        );
        // The URL path is ignored; only the bare file name is kept, with no parents.
        let f = parse_variables(&url).unwrap().file.unwrap();
        assert_eq!(f.file_name, "Show.S01E02.mkv");
        assert!(f.parents.is_empty());
        // A URL in the name field as well leaves nothing to record.
        let both = url.replace(
            r#"id="file">Show.S01E02.mkv"#,
            r#"id="file">https://cdn.example/u/john/S01E02.mp4"#,
        );
        assert_eq!(parse_variables(&both).unwrap().file, None);
    }

    #[test]
    fn talks_http_to_localhost_only() {
        use std::net::TcpListener;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut conn, peer) = listener.accept().unwrap();
            assert!(peer.ip().is_loopback());
            let mut req = [0u8; 512];
            let n = conn.read(&mut req).unwrap();
            let req = String::from_utf8_lossy(&req[..n]).to_string();
            let body = PAGE;
            let _ = write!(
                conn,
                "HTTP/1.0 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            req
        });
        let s = query(port).expect("answer");
        assert_eq!(s.state, WebState::Playing);
        let req = server.join().unwrap();
        assert!(req.starts_with("GET /variables.html HTTP/1.0\r\n"), "{req}");
        // Wrong status codes are refused, also "404" with "200" in the text.
        for status_line in ["HTTP/1.1 404 200", "HTTP/1.0 500 OK", "HTTX/1.0 200 OK"] {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (mut conn, _) = listener.accept().unwrap();
                let mut req = [0u8; 512];
                let _ = conn.read(&mut req);
                let _ = write!(conn, "{status_line}\r\n\r\n{PAGE}");
            });
            assert!(query(port).is_none(), "{status_line}");
            server.join().unwrap();
        }
        // Nothing listening: no answer (fast).
        drop(s);
        let free = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let unused = free.local_addr().unwrap().port();
        drop(free);
        assert!(query(unused).is_none());
    }

    #[test]
    fn a_dripping_server_is_cut_off_at_the_deadline() {
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = stop.clone();
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = conn.read(&mut req);
            let _ = conn.write_all(b"HTTP/1.0 200 OK\r\n\r\n");
            // One byte every 100 ms, forever (each read would succeed
            // within a per-read timeout).
            while !stop2.load(Ordering::SeqCst) {
                if conn.write_all(b"x").is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let started = Instant::now();
        assert!(query_at(addr, TOTAL_DEADLINE).is_none());
        let took = started.elapsed();
        stop.store(true, Ordering::SeqCst);
        server.join().unwrap();
        assert!(took < Duration::from_millis(2500), "took {took:?}");
    }
}
