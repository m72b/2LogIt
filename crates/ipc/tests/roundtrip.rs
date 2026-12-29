use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::windows::named_pipe::ClientOptions;
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use twologit_ipc::frame::{read_message, write_message};
use twologit_ipc::{
    Client, EngineApi, EngineStatus, ErrorCode, IpcError, IpcListener, IpcServer, MAX_FRAME_LEN,
    PROTOCOL_VERSION, Request, Response, ServerTimeouts,
};

struct FakeEngine;

impl EngineApi for FakeEngine {
    fn status(&self) -> EngineStatus {
        EngineStatus {
            engine_version: "9.9.9-test".into(),
            uptime_secs: 42,
            pid: std::process::id(),
            db_schema_version: 8,
            provider_count: 3,
            paused_until_ms: None,
        }
    }
    fn version(&self) -> String {
        "9.9.9-test".into()
    }
}

fn unique_pipe() -> String {
    static N: AtomicU32 = AtomicU32::new(0);
    format!(
        r"\\.\pipe\2LogIt.test.{}.{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    )
}

fn start(name: &str) -> IpcServer {
    IpcServer::start(name, Arc::new(FakeEngine)).expect("server starts")
}

#[tokio::test]
async fn ping_status_shutdown_roundtrip() {
    let name = unique_pipe();
    let server = start(&name);

    let mut client = Client::connect(&name).await.unwrap();
    assert_eq!(client.engine_version(), "9.9.9-test");
    client.ping().await.unwrap();

    let status = client.status().await.unwrap();
    assert_eq!(status.uptime_secs, 42);
    assert_eq!(status.pid, std::process::id());
    assert_eq!(status.db_schema_version, 8);
    assert_eq!(status.provider_count, 3);

    client.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), server.shutdown_requested())
        .await
        .expect("server reports the shutdown request");

    drop(client);
    server.stop().await;
    assert!(matches!(
        Client::connect(&name).await,
        Err(IpcError::EngineNotRunning)
    ));
}

#[tokio::test]
async fn several_clients_at_once() {
    let name = unique_pipe();
    let server = start(&name);
    let mut a = Client::connect(&name).await.unwrap();
    let mut b = Client::connect(&name).await.unwrap();
    let mut c = Client::connect(&name).await.unwrap();
    a.ping().await.unwrap();
    b.status().await.unwrap();
    c.ping().await.unwrap();
    a.ping().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn second_server_on_same_name_is_refused() {
    let name = unique_pipe();
    let first = start(&name);
    match IpcServer::start(&name, Arc::new(FakeEngine)) {
        Err(IpcError::PipeInUse) => {}
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("name squatting must be refused"),
    }
    first.stop().await;
}

#[tokio::test]
async fn engine_not_running_is_a_clear_error() {
    let err = Client::connect(&unique_pipe()).await.err().unwrap();
    assert!(matches!(err, IpcError::EngineNotRunning));
    assert_eq!(err.to_string(), "the 2LogIt engine is not running");
}

#[tokio::test]
async fn request_before_hello_is_rejected() {
    let name = unique_pipe();
    let server = start(&name);
    let mut raw = ClientOptions::new().open(&name).unwrap();
    write_message(&mut raw, &Request::GetStatus).await.unwrap();
    let reply: Response = read_message(&mut raw).await.unwrap().unwrap();
    assert!(matches!(
        reply,
        Response::Error {
            code: ErrorCode::HandshakeRequired,
            ..
        }
    ));
    server.stop().await;
}

#[tokio::test]
async fn protocol_version_mismatch_is_rejected() {
    let name = unique_pipe();
    let server = start(&name);
    let mut raw = ClientOptions::new().open(&name).unwrap();
    let hello = Request::Hello {
        protocol_version: PROTOCOL_VERSION + 1,
        client: "future".into(),
    };
    write_message(&mut raw, &hello).await.unwrap();
    let reply: Response = read_message(&mut raw).await.unwrap().unwrap();
    assert!(matches!(
        reply,
        Response::Error {
            code: ErrorCode::ProtocolMismatch,
            supported_version: Some(PROTOCOL_VERSION),
            ..
        }
    ));
    server.stop().await;
}

/// A pipe instance for a hand-rolled server in this process (so it passes the
/// identity check).
///
/// The pipe gets an explicit owner (the current user). With default security
/// an elevated process (e.g. a CI runner) creates pipes owned by
/// BUILTIN\Administrators, which the client's owner check rightly refuses.
fn owned_pipe(name: &str, first: bool) -> NamedPipeServer {
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows::core::HSTRING;

    let sid = twologit_ipc::current_user_sid_string().unwrap();
    let sddl = format!("O:{sid}D:P(A;;GA;;;{sid})");
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: valid NUL-terminated SDDL; the descriptor is freed below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(sddl),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
        .unwrap();
    }
    let mut attributes = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    // SAFETY: `attributes` and its descriptor outlive the create call.
    let created = unsafe {
        ServerOptions::new()
            .first_pipe_instance(first)
            .create_with_security_attributes_raw(name, (&raw mut attributes).cast())
    };
    // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
    unsafe {
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
    }
    created.unwrap()
}

/// A hand-rolled server that answers the client's Hello with `reply`.
async fn fake_server_replying(name: &str, reply: Response) -> tokio::task::JoinHandle<()> {
    let mut server = owned_pipe(name, true);
    tokio::spawn(async move {
        server.connect().await.unwrap();
        let _: Option<Request> = read_message(&mut server).await.unwrap();
        write_message(&mut server, &reply).await.unwrap();
        // Keep the pipe open until the client hangs up.
        let mut buf = [0u8; 1];
        let _ = server.read(&mut buf).await;
    })
}

#[tokio::test]
async fn client_checks_the_engine_hello_version() {
    let name = unique_pipe();
    let task = fake_server_replying(
        &name,
        Response::Hello {
            protocol_version: PROTOCOL_VERSION + 1,
            engine_version: "future".into(),
        },
    )
    .await;
    match Client::connect(&name).await {
        Err(IpcError::ProtocolMismatch { ours, engine }) => {
            assert_eq!(ours, PROTOCOL_VERSION);
            assert_eq!(engine, Some(PROTOCOL_VERSION + 1));
        }
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("a mismatching engine must be refused"),
    }
    task.await.unwrap();
}

#[tokio::test]
async fn client_reports_structured_protocol_mismatch() {
    let name = unique_pipe();
    let task = fake_server_replying(
        &name,
        Response::Error {
            code: ErrorCode::ProtocolMismatch,
            message: "engine speaks protocol version 99".into(),
            supported_version: Some(99),
        },
    )
    .await;
    match Client::connect(&name).await {
        Err(IpcError::ProtocolMismatch { engine, .. }) => assert_eq!(engine, Some(99)),
        Err(other) => panic!("wrong error: {other}"),
        Ok(_) => panic!("a mismatching engine must be refused"),
    }
    task.await.unwrap();
}

fn start_with_timeouts(name: &str, idle: Duration, frame: Duration) -> IpcServer {
    let listener = IpcListener::bind(name).expect("bind");
    IpcServer::serve(
        listener,
        Arc::new(FakeEngine),
        ServerTimeouts {
            handshake: Duration::from_secs(5),
            idle,
            frame,
        },
    )
}

async fn greeted_raw_client(name: &str) -> tokio::net::windows::named_pipe::NamedPipeClient {
    let mut raw = ClientOptions::new().open(name).unwrap();
    let hello = Request::Hello {
        protocol_version: PROTOCOL_VERSION,
        client: "raw".into(),
    };
    write_message(&mut raw, &hello).await.unwrap();
    let _: Response = read_message(&mut raw).await.unwrap().unwrap();
    raw
}

async fn assert_closed_within(
    raw: &mut tokio::net::windows::named_pipe::NamedPipeClient,
    d: Duration,
) {
    let mut buf = [0u8; 1];
    let closed = tokio::time::timeout(d, raw.read(&mut buf))
        .await
        .expect("server closes the connection");
    assert!(matches!(closed, Ok(0) | Err(_)), "{closed:?}");
}

#[tokio::test]
async fn idle_connection_is_closed() {
    let name = unique_pipe();
    let server = start_with_timeouts(&name, Duration::from_millis(300), Duration::from_secs(30));

    // Activity keeps the connection open past the idle timeout...
    let mut busy = Client::connect(&name).await.unwrap();
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        busy.ping().await.unwrap();
    }

    // ...silence gets it closed.
    let mut raw = greeted_raw_client(&name).await;
    let started = std::time::Instant::now();
    assert_closed_within(&mut raw, Duration::from_secs(3)).await;
    assert!(started.elapsed() >= Duration::from_millis(250));
    server.stop().await;
}

#[tokio::test]
async fn stalled_frame_is_closed() {
    let name = unique_pipe();
    let server = start_with_timeouts(&name, Duration::from_secs(30), Duration::from_millis(300));
    let mut raw = greeted_raw_client(&name).await;
    // Half a header, then nothing.
    raw.write_all(&[5, 0]).await.unwrap();
    assert_closed_within(&mut raw, Duration::from_secs(3)).await;

    // The server keeps serving others.
    Client::connect(&name).await.unwrap().ping().await.unwrap();
    server.stop().await;
}

/// Keep sending requests without ever reading a response. Returns how long
/// it took until the server hung up (a write failed).
async fn flood_without_reading(
    mut raw: tokio::net::windows::named_pipe::NamedPipeClient,
) -> Duration {
    let request = twologit_ipc::frame::encode(&Request::GetStatus).unwrap();
    let started = std::time::Instant::now();
    // Once the server stops reading, a write here stays pending until the
    // server disconnects us, which then fails it.
    while raw.write_all(&request).await.is_ok() {}
    started.elapsed()
}

#[tokio::test]
async fn client_that_never_reads_is_disconnected_and_frees_its_slot() {
    // The server's connection cap; every slot is taken by a non-reading client.
    const SLOTS: usize = 16;
    let name = unique_pipe();
    // Long idle timeout: only the write deadline can end these connections.
    let server = start_with_timeouts(&name, Duration::from_secs(60), Duration::from_millis(300));

    let mut floods = tokio::task::JoinSet::new();
    for _ in 0..SLOTS {
        // Greet one at a time: a raw open does not retry while the server
        // is replacing its listening instance.
        let raw = greeted_raw_client(&name).await;
        floods.spawn(flood_without_reading(raw));
    }
    let all_disconnected = async {
        while let Some(elapsed) = floods.join_next().await {
            let elapsed = elapsed.unwrap();
            assert!(elapsed < Duration::from_secs(10), "{elapsed:?}");
        }
    };
    tokio::time::timeout(Duration::from_secs(15), all_disconnected)
        .await
        .expect("server disconnects clients whose responses are never read");

    // Their slots are free again.
    let mut ok = Client::connect(&name).await.unwrap();
    ok.ping().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn oversize_frame_closes_connection_and_server_survives() {
    let name = unique_pipe();
    let server = start(&name);

    let mut raw = ClientOptions::new().open(&name).unwrap();
    let hello = Request::Hello {
        protocol_version: PROTOCOL_VERSION,
        client: "raw".into(),
    };
    write_message(&mut raw, &hello).await.unwrap();
    let _: Response = read_message(&mut raw).await.unwrap().unwrap();

    // Announce a frame one byte over the limit; the server must hang up
    // without waiting for (or allocating) the payload.
    raw.write_all(&((MAX_FRAME_LEN as u32) + 1).to_le_bytes())
        .await
        .unwrap();
    let mut buf = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(2), raw.read(&mut buf))
        .await
        .expect("server closes promptly");
    assert!(matches!(closed, Ok(0) | Err(_)));

    // Other clients are unaffected.
    let mut ok = Client::connect(&name).await.unwrap();
    ok.ping().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn malformed_request_gets_error_and_connection_stays_usable() {
    let name = unique_pipe();
    let server = start(&name);
    let mut raw = ClientOptions::new().open(&name).unwrap();
    let hello = Request::Hello {
        protocol_version: PROTOCOL_VERSION,
        client: "raw".into(),
    };
    write_message(&mut raw, &hello).await.unwrap();
    let _: Response = read_message(&mut raw).await.unwrap().unwrap();

    let junk = br#"{"type":"format_c"}"#;
    raw.write_all(&(junk.len() as u32).to_le_bytes())
        .await
        .unwrap();
    raw.write_all(junk).await.unwrap();
    let reply: Response = read_message(&mut raw).await.unwrap().unwrap();
    assert!(matches!(
        reply,
        Response::Error {
            code: ErrorCode::BadRequest,
            ..
        }
    ));

    write_message(&mut raw, &Request::Ping).await.unwrap();
    let reply: Response = read_message(&mut raw).await.unwrap().unwrap();
    assert_eq!(reply, Response::Pong);
    server.stop().await;
}

/// The installer's shutdown: an engine of another version is asked again in
/// the version it speaks.
#[tokio::test]
async fn shutdown_works_with_an_older_engine() {
    let name = unique_pipe();
    let mut first = owned_pipe(&name, true);
    let mut second = owned_pipe(&name, false);
    let engine = tokio::spawn(async move {
        first.connect().await.unwrap();
        let hello: Request = read_message(&mut first).await.unwrap().unwrap();
        assert!(matches!(
            hello,
            Request::Hello {
                protocol_version: PROTOCOL_VERSION,
                ..
            }
        ));
        let refusal = Response::Error {
            code: ErrorCode::ProtocolMismatch,
            message: "old".into(),
            supported_version: Some(3),
        };
        write_message(&mut first, &refusal).await.unwrap();
        second.connect().await.unwrap();
        let hello: Request = read_message(&mut second).await.unwrap().unwrap();
        assert!(matches!(
            hello,
            Request::Hello {
                protocol_version: 3,
                ..
            }
        ));
        let answer = Response::Hello {
            protocol_version: 3,
            engine_version: "old".into(),
        };
        write_message(&mut second, &answer).await.unwrap();
        let request: Request = read_message(&mut second).await.unwrap().unwrap();
        assert!(matches!(request, Request::Shutdown));
        write_message(&mut second, &Response::ShuttingDown)
            .await
            .unwrap();
        // Keep the pipe until the client has read the answer.
        let _ = read_message::<_, Request>(&mut second).await;
    });
    let mut pids = Vec::new();
    let asked = twologit_ipc::shut_down_any_version(&name, |pid| {
        pids.push(pid);
        true
    })
    .await;
    assert!(asked.unwrap());
    assert_eq!(pids, [std::process::id(); 2]);
    engine.await.unwrap();
}

#[tokio::test]
async fn shutdown_leaves_a_refused_engine_alone() {
    let name = unique_pipe();
    let server = start(&name);
    let asked = twologit_ipc::shut_down_any_version(&name, |_| false).await;
    assert!(!asked.unwrap());
    let requested = server.shutdown_requested();
    assert!(
        tokio::time::timeout(Duration::from_millis(200), requested)
            .await
            .is_err()
    );
    server.stop().await;
}
