//! Tiny command-line client for the running engine.
//!
//!     cargo run -p twologit-ipc --example engine_ctl -- status|ping|shutdown

use twologit_ipc::{Client, IpcError};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let command = std::env::args().nth(1).unwrap_or_else(|| "status".into());
    if let Err(e) = run(&command).await {
        eprintln!("error: {e}");
        std::process::exit(match e {
            IpcError::EngineNotRunning => 2,
            _ => 1,
        });
    }
}

async fn run(command: &str) -> Result<(), IpcError> {
    let mut client = Client::connect_current_user().await?;
    match command {
        "ping" => {
            client.ping().await?;
            println!("pong (engine {})", client.engine_version());
        }
        "status" => println!("{:#?}", client.status().await?),
        "shutdown" => {
            client.shutdown().await?;
            println!("engine acknowledged shutdown");
        }
        other => {
            eprintln!("unknown command '{other}' (use status, ping or shutdown)");
            std::process::exit(64);
        }
    }
    Ok(())
}
