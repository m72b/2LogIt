# ADR 0001: Technology stack

Status: accepted (Feature 1)

## Context

2LogIt runs permanently in the background of a Windows PC and records activity. The always-on part must cost almost nothing (idle CPU about 0%, RAM well under 40 MB), must be reliable for months without restarts, and must be able to call Win32/WinRT APIs directly (foreground window, process events, media sessions). Data is private and stays local.

## Decision

* **Engine: Rust**, a headless process with no UI toolkit, using the `windows` crate for Win32/WinRT.
* **Dashboard: Tauri 2**, a separate process with a plain HTML/CSS/JS frontend, started only when the user wants to look at data.
* **Storage: SQLite** (via `rusqlite`, bundled, WAL mode), opened only by the engine.
* **IPC: JSON over a per-user Windows named pipe**, length-prefixed frames, versioned handshake, DACL restricted to the current user.

## Reasons

* **Low RAM and CPU.** Rust has no runtime or garbage collector; a current-thread tokio runtime with no timers sleeps in the kernel when idle. The engine stays small because it contains no UI and no web view.
* **Direct Win32/WinRT.** The `windows` crate exposes the APIs the trackers need (WinEvent hooks, ETW/WMI process start, GlobalSystemMediaTransportControls) without P/Invoke layers.
* **Separate dashboard process.** The web view is the expensive part (a WebView2 process tree is far above the engine's budget). Keeping it in its own process means the engine's footprint is unaffected, the dashboard can crash or be closed without interrupting tracking, and tracking can start at logon without launching any UI.
* **SQLite.** Embedded, transactional, crash-safe in WAL mode, no service to run, one file to back up. Single writer (the engine) removes locking concerns.
* **Named pipe IPC.** Local-only by construction (remote clients rejected), no open TCP port, and access control through a security descriptor so only the same user can talk to the engine. A tiny versioned protocol keeps the two processes independently upgradable.

## Alternatives considered

**.NET (C# engine, WPF/WinUI/MAUI dashboard).** Excellent Windows API access and faster initial development, and WinRT projections are first-class. Rejected mainly on footprint: a .NET process idles at several times the memory of a comparable Rust binary (runtime, JIT/GC heaps; NativeAOT narrows the gap but constrains reflection and some libraries), and shipping a self-contained or framework-dependent runtime adds installation weight. A WPF/WinUI dashboard would also tie the UI to Windows, whereas an HTML frontend keeps the option of a different shell later. Rust costs more development time per feature, which is accepted for the always-on component.

**Electron dashboard.** Rejected: bundles a full Chromium per app; Tauri reuses the system WebView2.

**Single process (engine and UI together).** Rejected: the UI's memory would be paid all day, and a UI crash would stop tracking.

## Consequences

* Two executables must be built and shipped; they share the `twologit-ipc` crate to keep the protocol in sync.
* Windows-only code (named pipes, mutex, SID lookup) lives in the `ipc` and `engine` crates; cross-platform support is not a goal now.
* The IPC protocol is versioned from the start; any incompatible change bumps `PROTOCOL_VERSION`.
