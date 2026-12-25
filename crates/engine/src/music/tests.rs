use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// ---------------------------------------------------------------- PKCE / URLs

#[test]
fn pkce_follows_rfc_7636() {
    // RFC 7636, appendix B.
    assert_eq!(
        spotify::challenge_of("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
    assert_eq!(spotify::base64url(b"f"), "Zg");
    assert_eq!(spotify::base64url(b"fo"), "Zm8");
    assert_eq!(spotify::base64url(b"foo"), "Zm9v");
    assert_eq!(spotify::base64url(&[0xfb, 0xff]), "-_8");
    let a = spotify::new_pkce().unwrap();
    let b = spotify::new_pkce().unwrap();
    assert_eq!(a.verifier.len(), 64, "43..=128 characters");
    assert!(
        a.verifier
            .expose()
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_')
    );
    assert_ne!(a.verifier.expose(), b.verifier.expose());
    assert_eq!(a.challenge, spotify::challenge_of(a.verifier.expose()));
    assert!(!format!("{:?}", a.verifier).contains(a.verifier.expose()));
    let s = spotify::new_state().unwrap();
    assert_eq!(s.len(), 32);
    assert_ne!(s, spotify::new_state().unwrap());
}

#[test]
fn authorize_url_has_exactly_what_spotify_needs() {
    let url = spotify::authorize_url(
        "https://accounts.spotify.com",
        "0123456789abcdef0123456789abcdef",
        &spotify::redirect_uri(50123),
        "chal-_",
        "st_1",
    );
    assert!(url.starts_with("https://accounts.spotify.com/authorize?client_id=0123456789abcdef"));
    for part in [
        "response_type=code",
        "redirect_uri=http%3A%2F%2F127.0.0.1%3A50123%2F2logit%2Fspotify%2Fcallback",
        "code_challenge_method=S256",
        "code_challenge=chal-_",
        "state=st_1",
        "scope=user-read-recently-played",
    ] {
        assert!(url.contains(part), "{part} in {url}");
    }
    assert_eq!(
        spotify::REGISTER_URI,
        spotify::redirect_uri(MusicConfig::default().spotify_callback_port)
    );
    assert!(spotify::same_secret(b"abc", b"abc"));
    assert!(!spotify::same_secret(b"abc", b"abd"));
    assert!(!spotify::same_secret(b"abc", b"abcd"));
}

#[test]
fn tokens_never_print_and_round_trip() {
    let t = spotify::Tokens {
        refresh: "refresh-secret".into(),
        access: "access-secret".into(),
        expires_ms: 5_000_000,
    };
    assert!(!format!("{t:?}").contains("secret"));
    let s = t.to_secret();
    let back = spotify::Tokens::from_secret(&s).unwrap();
    assert_eq!(
        (back.refresh.as_str(), back.access.as_str()),
        ("refresh-secret", "access-secret")
    );
    assert!(back.fresh(5_000_000 - 120_000));
    assert!(!back.fresh(5_000_000 - 30_000), "refreshed a minute early");
    assert!(spotify::Tokens::from_secret(&SecretString::new("{}".into())).is_none());
    assert!(spotify::Tokens::from_secret(&SecretString::new("garbage".into())).is_none());
}

#[test]
fn refusals_are_forgotten_only_after_three_over_half_an_hour() {
    let t0 = Instant::now();
    // Many refusals within minutes (an outage): kept.
    let mut r = Refusals::default();
    for i in 0..6 {
        assert!(!auth_refused(&mut r, t0 + AUTH_RETRY * i), "refusal {i}");
    }
    // ... until half an hour has passed since the first.
    assert!(auth_refused(&mut r, t0 + FORGET_AFTER));
    // Two refusals half an hour apart: still kept.
    let mut r = Refusals::default();
    assert!(!auth_refused(&mut r, t0));
    assert!(!auth_refused(&mut r, t0 + FORGET_AFTER));
    // The third, at least 30 minutes after the first: forgotten.
    assert!(auth_refused(&mut r, t0 + FORGET_AFTER + AUTH_RETRY));
}

#[test]
fn cache_validators_apply_only_when_committed() {
    let cache = lastfm::HttpCache::default();
    let pending = lastfm::PendingCache::default();
    pending.record_for_test("/2.0/?a", Some("\"v1\""));
    assert_eq!(cache.entry_count(), 0, "nothing before the pass is stored");
    // A failed pass drops its validators with its PendingCache.
    drop(pending);
    assert_eq!(cache.entry_count(), 0);
    let pending = lastfm::PendingCache::default();
    pending.record_for_test("/2.0/?a", Some("\"v1\""));
    cache.commit(&pending);
    assert_eq!(cache.entry_count(), 1);
    // A later answer without validators removes the entry.
    let pending = lastfm::PendingCache::default();
    pending.record_for_test("/2.0/?a", None);
    cache.commit(&pending);
    assert_eq!(cache.entry_count(), 0);
}

// ---------------------------------------------------------------- recently played

fn tz(_: UtcMillis) -> TzOffsetMin {
    60
}

const RECENT: &str = r#"{"items":[
 {"track":{"id":"4uLU6hMCjMI75M1A2tKUQC","name":"Song B","duration_ms":200000,
   "artists":[{"name":"Band"},{"name":"Guest"}],"album":{"name":"Album","artists":[{"name":"Various Artists"}]},"popularity":5,
   "available_markets":["SE"],"external_urls":{"spotify":"https://open.spotify.com/x"}},
  "played_at":"2026-11-28T10:10:00.000Z","context":{"uri":"spotify:playlist:x"}},
 {"track":{"id":"1uLU6hMCjMI75M1A2tKUQC","name":"Song A","duration_ms":180000,
   "artists":[{"name":"Band"}],"album":{"name":""}},
  "played_at":"2026-11-28T10:05:00Z"},
 {"track":{"id":null,"name":"Local file","duration_ms":100000,"artists":[{"name":"Me"}]},
  "played_at":"2026-11-28T10:12:00Z"},
 {"track":null,"played_at":"2026-11-28T10:00:00Z"},
 {"track":{"id":"2uLU6hMCjMI75M1A2tKUQC","name":"Skipped","duration_ms":240000,"artists":[{"name":"X"}]},
  "played_at":"2026-11-28T10:12:20Z"}
],"next":null,"cursors":{"after":"1","before":"2"},"limit":50}"#;

#[test]
fn recently_played_becomes_plays_without_overlap() {
    let (list, invalid) = spotify::parse_recent(RECENT.as_bytes()).unwrap();
    assert_eq!((list.len(), invalid), (4, 1));
    let b = &list[0];
    assert_eq!(b.artist, "Band", "first artist only");
    assert_eq!(b.album.as_deref(), Some("Album"));
    assert_eq!(b.album_artist.as_deref(), Some("Various Artists"));
    assert_eq!(list[1].album, None, "an empty album name is no album");
    assert_eq!(list[2].track_id, None);
    let t = |h: i64, m: i64, s: i64| {
        crate::imports::parse::parse_utc(&format!("2026-11-28T{h:02}:{m:02}:{s:02}Z")).unwrap()
    };
    let (plays, skipped) = spotify::to_plays(list, None, &tz);
    // Song A 10:02-10:05, Song B 10:06:40-10:10 (its own length), the local
    // file 10:10:20-10:12; "Skipped" would start at 10:08:20 but starts no
    // earlier than the local file's end: 20 s, too short.
    assert_eq!(skipped.short, 1);
    assert_eq!(plays.len(), 3);
    assert_eq!(
        (plays[0].start_ms, plays[0].end_ms),
        (t(10, 2, 0), t(10, 5, 0))
    );
    assert_eq!(
        (plays[1].start_ms, plays[1].end_ms),
        (t(10, 6, 40), t(10, 10, 0))
    );
    assert_eq!(
        (plays[2].start_ms, plays[2].end_ms),
        (t(10, 10, 20), t(10, 12, 0))
    );
    assert_eq!(plays[0].subject.canonical_key, "band|song a");
    assert_eq!(plays[0].confidence, Confidence::High);
    assert!(plays[1].external_id.starts_with("spl:"));
    assert!(plays[1].external_id.ends_with(":4uLU6hMCjMI75M1A2tKUQC"));
    assert!(plays[2].external_id.contains(":h"), "no id: a hash");
    let meta = plays[1].metadata.as_ref().unwrap().to_json_string();
    assert!(
        meta.contains("spotify:track:4uLU6hMCjMI75M1A2tKUQC") && meta.contains("Album"),
        "{meta}"
    );
    assert!(!meta.contains("open.spotify.com") && !meta.contains("playlist"));
    // With the cursor at 10:11 only the newer plays remain, and the first of
    // them starts no earlier than the cursor.
    let (list, _) = spotify::parse_recent(RECENT.as_bytes()).unwrap();
    let (plays, _) = spotify::to_plays(list, Some(t(10, 11, 0)), &tz);
    assert_eq!(plays.len(), 1);
    assert_eq!(
        (plays[0].start_ms, plays[0].end_ms),
        (t(10, 11, 0), t(10, 12, 0))
    );
    assert!(spotify::parse_recent(b"<html>").is_err());
}

// ---------------------------------------------------------------- Last.fm

const PAGE: &str = r##"{"recenttracks":{"track":[
 {"artist":{"mbid":"","#text":"Band"},"streamable":"0","image":[{"size":"small","#text":"https://x/y.png"}],
  "mbid":"","album":{"mbid":"","#text":"Album"},"name":"Now","@attr":{"nowplaying":"true"},"url":"https://www.last.fm/x"},
 {"artist":{"#text":"Band"},"album":{"#text":"Album"},"name":"Song 2","date":{"uts":"1764324000","#text":"28 Nov 2026, 10:00"}},
 {"artist":{"#text":"Band"},"album":{"#text":""},"name":"Song 1","date":{"uts":1764323700}},
 {"artist":{"#text":""},"name":"No artist","date":{"uts":"1764323000"}},
 {"artist":{"#text":"Band"},"name":"Bad date","date":{"uts":"12"}}
],"@attr":{"user":"someone","totalPages":"3","page":"1","perPage":"200","total":"412"}}}"##;

#[test]
fn recent_tracks_pages_are_parsed() {
    let p = lastfm::parse_page(PAGE.as_bytes()).unwrap();
    assert_eq!((p.page, p.total_pages, p.total), (1, 3, 412));
    assert_eq!(
        p.now_playing,
        Some(("Band".into(), "Now".into(), Some("Album".into())))
    );
    assert_eq!(p.scrobbles.len(), 2);
    assert_eq!(p.invalid, 2);
    assert_eq!(p.scrobbles[0].uts, 1_764_324_000);
    assert_eq!(p.scrobbles[1].album, None);
    // One track: an object instead of an array.
    let one = r##"{"recenttracks":{"track":{"artist":{"#text":"A"},"name":"T","date":{"uts":"1764324000"}},"@attr":{"page":"1","totalPages":"1","total":"1"}}}"##;
    let p = lastfm::parse_page(one.as_bytes()).unwrap();
    assert_eq!(p.scrobbles.len(), 1);
    let empty =
        r#"{"recenttracks":{"track":[],"@attr":{"page":"1","totalPages":"0","total":"0"}}}"#;
    assert_eq!(lastfm::parse_page(empty.as_bytes()).unwrap().total_pages, 0);
    assert!(lastfm::parse_page(b"{}").is_err());
    assert!(lastfm::parse_page(br#"{"recenttracks":{"track":[]}}"#).is_err());
    assert!(lastfm::parse_page(br#"{"recenttracks":{"track":[],"@attr":{"page":"2"}}}"#).is_err());
    assert_eq!(lastfm::max_age("public, max-age=120"), Some(120));
    assert_eq!(lastfm::max_age("no-cache, max-age=120"), None);
    assert_eq!(lastfm::max_age("max-age=999999"), Some(3600));
    assert!(lastfm::external_id(5, "band|song").starts_with("lfm:5:"));
}

fn scrobble(uts: i64, title: &str) -> lastfm::Scrobble {
    lastfm::Scrobble {
        uts,
        artist: "Band".into(),
        title: title.into(),
        album: None,
    }
}

#[test]
fn scrobble_durations_use_the_length_or_the_gap() {
    const T: i64 = 1_764_324_000;
    // Newest first: d (just now), c, b, a.
    let page = [
        scrobble(T + 1000, "d"),
        scrobble(T + 600, "c"),
        scrobble(T + 590, "b"),
        scrobble(T, "a"),
    ];
    let mut lengths = HashMap::new();
    lengths.insert("band|a".to_owned(), Some(200_000));
    lengths.insert("band|c".to_owned(), None);
    let now = (T + 1000) * 1000 + 90_000;
    let (plays, short, invalid, oldest) = scrobble_plays(&page, &lengths, None, now, tz);
    assert_eq!((short, invalid), (1, 0), "b lasted 10 s: too short");
    assert_eq!(oldest, Some(T * 1000));
    let by: HashMap<&str, (i64, i64)> = plays
        .iter()
        .map(|p| {
            (
                p.subject.canonical_key.as_str(),
                (p.start_ms / 1000 - T, p.end_ms - p.start_ms),
            )
        })
        .collect();
    assert_eq!(by["band|d"], (1000, 90_000), "newest: until now");
    assert_eq!(by["band|c"], (600, 400_000), "unknown length: the gap");
    assert_eq!(
        by["band|a"],
        (0, 200_000),
        "known length, shorter than the gap"
    );
    assert!(plays.iter().all(|p| p.confidence == Confidence::Estimated));
    // A long gap without a length is capped at 10 minutes; a known length is
    // capped by the next scrobble.
    let page = [scrobble(T + 3600, "x"), scrobble(T, "c")];
    let (plays, ..) = scrobble_plays(&page, &lengths, Some((T + 7200) * 1000), now, tz);
    assert_eq!(plays[1].end_ms - plays[1].start_ms, MAX_GAP_MS);
    lengths.insert("band|x".to_owned(), Some(3_600_000));
    let (plays, ..) = scrobble_plays(&page, &lengths, Some((T + 3700) * 1000), now, tz);
    assert_eq!(plays[0].end_ms - plays[0].start_ms, 100_000);
}

// ---------------------------------------------------------------- loopback callback

async fn get(port: u16, target: &str, host: &str) -> std::io::Result<String> {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
    s.write_all(format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
        .await?;
    let mut out = String::new();
    s.read_to_string(&mut out).await?;
    Ok(out)
}

#[tokio::test(flavor = "current_thread")]
async fn the_callback_accepts_one_valid_answer_then_closes() {
    let (listener, port) = spotify::bind_callback(0).unwrap();
    assert!(listener.local_addr().unwrap().ip().is_loopback());
    let server = tokio::spawn(spotify::serve_callback(
        listener,
        port,
        "the-state".into(),
        Duration::from_secs(20),
    ));
    let host = format!("127.0.0.1:{port}");
    let cb = spotify::CALLBACK_PATH;
    // Wrong path, wrong host (DNS rebinding), wrong state, no code: refused,
    // and the listener keeps waiting.
    let r = get(port, "/favicon.ico", &host).await.unwrap();
    assert!(r.starts_with("HTTP/1.1 404"), "{r}");
    let r = get(
        port,
        &format!("{cb}?code=abc&state=the-state"),
        "evil.example:80",
    )
    .await
    .unwrap();
    assert!(r.starts_with("HTTP/1.1 421"), "{r}");
    let r = get(port, &format!("{cb}?code=abc&state=other"), &host)
        .await
        .unwrap();
    assert!(r.starts_with("HTTP/1.1 400"), "{r}");
    let r = get(port, &format!("{cb}?state=the-state"), &host)
        .await
        .unwrap();
    assert!(r.starts_with("HTTP/1.1 400"), "{r}");
    let r = get(port, &format!("{cb}?code=a%20b&state=the-state"), &host)
        .await
        .unwrap();
    assert!(r.starts_with("HTTP/1.1 400"), "codes are URL-safe: {r}");
    {
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        s.write_all(format!("POST {cb}?code=abc&state=the-state HTTP/1.1\r\nHost: {host}\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        assert!(out.starts_with("HTTP/1.1 405"), "{out}");
    }
    // An idle connection (a browser's spare one) does not block the answer.
    let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    assert!(!server.is_finished());
    let r = get(
        port,
        &format!("{cb}?code=Good-Code_1&state=the-state"),
        &host,
    )
    .await
    .unwrap();
    assert!(
        r.starts_with("HTTP/1.1 200") && r.contains("close this tab"),
        "{r}"
    );
    assert!(r.contains("Content-Security-Policy") && r.contains("no-store"));
    let outcome = server.await.unwrap();
    match outcome {
        Some(spotify::CallbackOutcome::Code(c)) => assert_eq!(c.expose(), "Good-Code_1"),
        other => panic!("{other:?}"),
    }
    // A second answer cannot even connect: the listener is closed.
    assert!(
        get(port, &format!("{cb}?code=x&state=the-state"), &host)
            .await
            .is_err()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn the_callback_reports_a_refusal_and_times_out() {
    let (listener, port) = spotify::bind_callback(0).unwrap();
    let server = tokio::spawn(spotify::serve_callback(
        listener,
        port,
        "s".into(),
        Duration::from_secs(20),
    ));
    let r = get(
        port,
        &format!("{}?error=access_denied&state=s", spotify::CALLBACK_PATH),
        &format!("127.0.0.1:{port}"),
    )
    .await
    .unwrap();
    assert!(r.starts_with("HTTP/1.1 200"), "{r}");
    assert!(matches!(
        server.await.unwrap(),
        Some(spotify::CallbackOutcome::Denied(e)) if e == "access_denied"
    ));
    let (listener, port) = spotify::bind_callback(0).unwrap();
    let outcome =
        spotify::serve_callback(listener, port, "s".into(), Duration::from_millis(100)).await;
    assert!(outcome.is_none(), "timed out");
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err(),
        "closed after the timeout"
    );
}
