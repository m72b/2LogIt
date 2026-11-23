# 2LogIt

2LogIt is a Windows-first, local-first digital activity tracker. A tiny background engine records what you do on your PC (apps, sites, games, media, ...) into a local SQLite database, and a separate dashboard app lets you look at it. Everything stays on your machine: there is no network code in the foundation, no account, and no telemetry. The engine is built for near-zero idle CPU and a very small memory footprint.

Status: Feature 1 (project foundation and architecture) is in place. No tracking happens yet; see [docs/PROGRESS.md](docs/PROGRESS.md) for the roadmap and [docs/adr/0001-stack.md](docs/adr/0001-stack.md) for the stack decision.

## Layout

| Crate | Purpose |
| --- | --- |
| `crates/core` | App paths, config, logging, provider trait and registry |
| `crates/storage` | SQLite (WAL) access and schema migrations |
| `crates/ipc` | Engine/dashboard protocol over a per-user named pipe (server and client) |
| `crates/engine` | `2logit-engine`: single-instance background process |
| `crates/dashboard` | `2logit-dashboard`: Tauri 2 window with a plain HTML/JS UI |

## Requirements

* Windows 10/11 (WebView2 runtime, preinstalled on Windows 11)
* Rust stable (edition 2024) with the MSVC toolchain and the Visual Studio Build Tools "Desktop development with C++" workload
* Node is only needed to regenerate the placeholder icon (`node crates/dashboard/scripts/gen-icons.mjs`); the build itself needs no Node and no Tauri CLI

## Build, run, test

```powershell
cargo build --workspace              # debug build of everything
cargo build --release -p twologit-engine

cargo run -p twologit-engine         # start the engine (Ctrl+C to stop)
cargo run -p twologit-dashboard      # open the dashboard (start the engine first)

# Query or stop a running engine from the command line
cargo run -p twologit-ipc --example engine_ctl -- status
cargo run -p twologit-ipc --example engine_ctl -- shutdown

cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Data lives in `%LOCALAPPDATA%\2LogIt` (database, logs) and `%APPDATA%\2LogIt` (`config.toml`). Set `TWOLOGIT_HOME=<dir>` to put everything under one directory instead (used by the tests; handy for trying things without touching your real data).
