//! Decides which application and website spans are worth storing.
//!
//! The tracker notices every program it ever saw in front, including hidden
//! processes of the same name, and every switch between windows. Between it
//! and the database this gate keeps only what the user did:
//! * `app_foreground` / `web_active`: held until the window or site was in
//!   front for [`MIN_FRONT_MS`]; anything shorter is dropped.
//! * `app_running`: held until the application was in front that long during
//!   this run. A program that only runs in the background is never stored.
//!   One that was hidden for a while starts when it came to the front. Once
//!   used, it counts again right after a pause or sleep, until it exits.
//! * [`HOST_EXECUTABLES`] get no `app_running` at all.
//!
//! Everything else (game sessions) passes unchanged.

use std::collections::{HashMap, HashSet};

use twologit_core::{ActivityKind, ProviderEvent, SharedSink, SpanKey, SpanStart, UtcMillis};

/// Shortest time in front that is stored.
pub const MIN_FRONT_MS: u64 = 5_000;
/// A program that came to the front within this time of its start counts as
/// running from its start; otherwise from the moment it came to the front.
pub const LAUNCH_MS: UtcMillis = 60_000;

/// Programs that mostly run hidden on behalf of others (consoles, script
/// hosts, runtimes) or always run (the shell). Only their time in front
/// means something.
pub const HOST_EXECUTABLES: &[&str] = &[
    "explorer.exe",
    "cmd.exe",
    "conhost.exe",
    "openconsole.exe",
    "powershell.exe",
    "pwsh.exe",
    "wscript.exe",
    "cscript.exe",
    "mshta.exe",
    "bash.exe",
    "sh.exe",
    "wsl.exe",
    "git.exe",
    "node.exe",
    "python.exe",
    "pythonw.exe",
    "java.exe",
    "javaw.exe",
    "msiexec.exe",
    "msedgewebview2.exe",
];

struct Held {
    start: SpanStart,
    /// When it was in front long enough (monotonic).
    due: u64,
}

pub struct Gate {
    sink: SharedSink,
    /// Tests of the tracker look at everything it reports.
    pass_all: bool,
    /// Foreground and website spans not in front long enough yet, in order.
    held: Vec<Held>,
    /// Running spans of applications not used yet.
    unused: HashMap<SpanKey, SpanStart>,
    /// Running applications that were used and have not exited since.
    used: HashSet<SpanKey>,
}

impl Gate {
    pub fn new(sink: SharedSink, pass_all: bool) -> Self {
        Self {
            sink,
            pass_all,
            held: Vec::new(),
            unused: HashMap::new(),
            used: HashSet::new(),
        }
    }

    #[cfg(test)]
    pub fn set_pass_all(&mut self, pass_all: bool) {
        self.pass_all = pass_all;
    }

    /// `now` / `mono`: the current wall clock and monotonic time.
    pub fn emit(&mut self, event: ProviderEvent, now: UtcMillis, mono: u64) {
        if self.pass_all {
            self.sink.emit(event);
            return;
        }
        match event {
            ProviderEvent::SpanStarted(start) => match start.kind {
                ActivityKind::AppForeground | ActivityKind::WebActive => {
                    // A start can lie in the past (back from idle).
                    let already = u64::try_from(now - start.at_ms).unwrap_or(0);
                    let due = (mono + MIN_FRONT_MS).saturating_sub(already);
                    self.held.push(Held { start, due });
                }
                ActivityKind::AppRunning if !self.used.contains(&start.key) => {
                    self.unused.insert(start.key.clone(), start);
                }
                _ => self.sink.emit(ProviderEvent::SpanStarted(start)),
            },
            ProviderEvent::SpanEnded { ref key, at_ms, .. } => {
                if self.unused.remove(key).is_some() {
                    return;
                }
                if let Some(i) = self.held.iter().position(|h| h.start.key == *key) {
                    let held = self.held.remove(i);
                    if at_ms - held.start.at_ms < MIN_FRONT_MS as UtcMillis {
                        return;
                    }
                    self.store(held.start);
                }
                self.sink.emit(event);
            }
            other => self.sink.emit(other),
        }
    }

    /// The application with this running span ended or is no longer tracked
    /// (also during a pause, when it has no open span): a new run of it has
    /// to be used again.
    pub fn forget(&mut self, running: &SpanKey) {
        self.used.remove(running);
    }

    /// When the next held span is due.
    pub fn next_due(&self) -> Option<u64> {
        self.held.iter().map(|h| h.due).min()
    }

    /// Store what has been in front long enough by now.
    pub fn flush_due(&mut self, mono: u64) {
        while let Some(i) = self.held.iter().position(|h| h.due <= mono) {
            let held = self.held.remove(i);
            self.store(held.start);
        }
    }

    /// The span counts: its application was used, so that runs from now on.
    fn store(&mut self, mut start: SpanStart) {
        if start.kind == ActivityKind::AppForeground {
            let host = HOST_EXECUTABLES.contains(&start.subject.canonical_key.as_str());
            if host {
                start.parent = None;
            } else if let Some(mut run) = start.parent.as_ref().and_then(|p| self.unused.remove(p))
            {
                if start.at_ms - run.at_ms > LAUNCH_MS {
                    run.at_ms = start.at_ms;
                }
                self.used.insert(run.key.clone());
                self.sink.emit(ProviderEvent::SpanStarted(run));
            }
        }
        self.sink.emit(ProviderEvent::SpanStarted(start));
    }
}
