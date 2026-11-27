//! Unit tests of the service helpers (the full flows run against fake
//! servers in `tests/servers_e2e.rs`).

use super::*;

#[test]
fn backoff_jitter_stays_within_20_percent() {
    for _ in 0..50 {
        let d = jitter(Duration::from_secs(10));
        assert!(
            d >= Duration::from_secs(8) && d <= Duration::from_secs(12),
            "{d:?}"
        );
    }
}

#[test]
fn civil_days() {
    assert_eq!(days_from_civil(1970, 1, 1), 0);
    assert_eq!(days_from_civil(2026, 11, 27), 20_784);
    assert_eq!(days_from_civil(2000, 3, 1), 11_017);
}

#[test]
fn records_never_say_connected_without_a_token() {
    let row = ServerRow {
        id: 3,
        kind: MediaServerKind::Plex,
        display_name: "P".into(),
        base_url: "http://10.0.0.2:32400".into(),
        user_id: Some("1".into()),
        user_name: Some("me".into()),
        enabled: true,
        status: "auth_failed".into(),
        server_identity: None,
        history: HistoryAvailability::Unknown,
        history_message: None,
        has_secret: false,
    };
    let live = LiveState {
        connection: ServerConnection::Connected,
        ..LiveState::default()
    };
    let r = to_record(&row, None, &live);
    assert_eq!(r.connection, ServerConnection::AuthFailed);
    assert_eq!(r.live_source_id, "plex.3");
    assert_eq!(r.history_source_id, "plex.3.history");
    assert_eq!(r.sync_status, "never");
    let off = to_record(
        &ServerRow {
            enabled: false,
            ..row
        },
        None,
        &live,
    );
    assert_eq!(off.connection, ServerConnection::Off);
}

#[test]
fn a_refused_token_is_forgotten_only_after_a_second_refusal_minutes_later() {
    let t0 = Instant::now();
    let mut first = None;
    assert!(!auth_refused(&mut first, t0), "first refusal: keep");
    assert!(
        !auth_refused(&mut first, t0 + Duration::from_secs(60)),
        "soon after: keep"
    );
    assert!(
        auth_refused(&mut first, t0 + AUTH_FORGET_AFTER),
        "again 5 min later: forget"
    );
}

#[test]
fn the_websocket_token_form_that_worked_is_tried_first() {
    let base = BaseUrl::parse("http://127.0.0.1:1").unwrap();
    let token = SecretString::new("t".into());
    let (s, c) = (|_: Vec<RemoteSession>| {}, || {});
    let flag = AtomicBool::new(false);
    let live = Live {
        server_id: 1,
        base: &base,
        token: &token,
        user_id: "u",
        client_id: "c",
        on_sessions: &s,
        on_connected: &c,
        ws_query_form: &flag,
    };
    assert_eq!(ws_order(&live), [false, true], "header form first");
    let refused: Result<(), NetError> = Err(NetError::Status(401));
    assert!(
        ws_try_other(&refused, 0, false, &live),
        "header refused: try the query"
    );
    assert!(
        !ws_try_other(&refused, 1, true, &live),
        "both refused: stop"
    );
    assert!(!ws_try_other(&Ok(()), 1, true, &live));
    assert_eq!(ws_order(&live), [true, false], "query form remembered");
    let down: Result<(), NetError> = Err(NetError::Connect);
    assert!(
        !ws_try_other(&down, 0, true, &live),
        "no second try when unreachable"
    );
}
