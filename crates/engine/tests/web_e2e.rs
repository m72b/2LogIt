//! Website tracking through a real engine on a temporary profile and its own
//! pipe: settings, the browser helper's relay and the status.

use twologit_core::AppPaths;
use twologit_core::query::WebSettings;
use twologit_engine::{Engine, EngineOptions, EngineSettings, browser_host};
use twologit_ipc::Client;

fn frame(body: &str) -> Vec<u8> {
    let mut out = (body.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(body.as_bytes());
    out
}

#[tokio::test]
async fn settings_and_relay() {
    let tmp = tempfile::tempdir().unwrap();
    let pipe = format!(r"\\.\pipe\2LogIt.test.web.{}", std::process::id());
    let engine = Engine::start(EngineOptions {
        paths: AppPaths::under_root(tmp.path()),
        pipe_name: pipe.clone(),
        settings: EngineSettings::without_tracking(),
    })
    .expect("engine starts");
    let mut client = Client::connect(&pipe).await.unwrap();

    // Off until the user turns it on; a report then says so.
    assert_eq!(client.web_settings().await.unwrap(), WebSettings::default());
    let report = client
        .report_site("firefox.exe".into(), 1, Some("a.example".into()))
        .await;
    assert!(!report.unwrap());
    assert!(client.web_status().await.unwrap().browsers.is_empty());

    let bad = WebSettings {
        enabled: true,
        never: vec!["https://bank.example/login".into()],
    };
    assert!(client.set_web_settings(bad).await.is_err());
    let saved = client
        .set_web_settings(WebSettings {
            enabled: true,
            never: vec!["www.Bank.example".into(), "bank.example".into()],
        })
        .await
        .unwrap();
    assert!(saved.enabled);
    assert_eq!(saved.never, ["bank.example"]);
    let stored = std::fs::read_to_string(tmp.path().join("config").join("config.toml")).unwrap();
    assert!(stored.contains("bank.example"));

    // The relay has its own runtime, so it runs on its own thread.
    let relay = |input: Vec<u8>| {
        let pipe = pipe.clone();
        tokio::task::spawn_blocking(move || {
            browser_host::relay(&mut input.as_slice(), "firefox.exe", &pipe)
        })
    };
    let mut input = frame(r#"{"host":"a.example"}"#);
    input.extend(frame(r#"{"host":null}"#));
    assert!(relay(input).await.unwrap());
    assert!(
        !relay(frame(r#"{"url":"https://a.example/x"}"#))
            .await
            .unwrap()
    );
    let status = client.web_status().await.unwrap();
    assert!(status.enabled);
    assert_eq!(status.browsers.len(), 1);
    assert_eq!(status.browsers[0].browser, "firefox.exe");

    assert!(
        client
            .report_site(r"C:\x\firefox.exe".into(), 1, None)
            .await
            .is_err()
    );
    drop(client);
    engine.shutdown().await;

    // Sites are never written to the log.
    for entry in std::fs::read_dir(tmp.path().join("data").join("logs"))
        .into_iter()
        .flatten()
    {
        let log = std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
        assert!(!log.contains("a.example"));
    }
}
