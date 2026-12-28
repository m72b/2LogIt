//! Tracker logic against a fake OS.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::Receiver;

use twologit_core::{
    ActivityKind, ChannelSink, EndReason, MetaKey, MetaValue, ProviderEvent, SpanKey, UtcMillis,
};

use super::*;

#[derive(Default)]
struct State {
    now: UtcMillis,
    mono: u64,
    foreground: Hwnd,
    windows: HashMap<Hwnd, WindowInfo>,
    hosted: HashMap<Hwnd, u32>,
    procs: HashMap<u32, ProcInfo>,
    aumids: HashMap<u32, String>,
    watches: HashMap<WatchId, ProcId>,
    next_watch: WatchId,
    unwatched: Vec<WatchId>,
    /// Time of the last input; `None` = the user is active right now.
    last_input: Option<UtcMillis>,
    fullscreen: Fullscreen,
    find_calls: usize,
    /// Processes whose exit cannot be watched (watch_exit returns None).
    unwatchable: HashSet<u32>,
}

#[derive(Clone, Default)]
struct FakeOs(Rc<RefCell<State>>);

impl AppOs for FakeOs {
    fn now_ms(&self) -> UtcMillis {
        self.0.borrow().now
    }
    fn tz_offset_min(&self) -> TzOffsetMin {
        60
    }
    fn mono_ms(&self) -> u64 {
        self.0.borrow().mono
    }
    fn foreground_window(&self) -> Hwnd {
        self.0.borrow().foreground
    }
    fn window_info(&self, hwnd: Hwnd) -> Option<WindowInfo> {
        self.0.borrow().windows.get(&hwnd).cloned()
    }
    fn hosted_app_pid(&self, frame: Hwnd, _host_pid: u32) -> Option<u32> {
        self.0.borrow().hosted.get(&frame).copied()
    }
    fn process_info(&mut self, pid: u32) -> Option<ProcInfo> {
        self.0.borrow().procs.get(&pid).cloned()
    }
    fn app_user_model_id(&self, pid: u32) -> Option<String> {
        self.0.borrow().aumids.get(&pid).cloned()
    }
    fn find_processes(&mut self, exe_names: &HashSet<String>) -> Vec<ProcInfo> {
        let mut s = self.0.borrow_mut();
        s.find_calls += 1;
        let mut found: Vec<ProcInfo> = s
            .procs
            .values()
            .filter(|p| exe_names.contains(&p.exe_name.to_lowercase()))
            .cloned()
            .collect();
        found.sort_by_key(|p| p.id.pid);
        found
    }
    fn watch_exit(&mut self, proc: ProcId) -> Option<WatchId> {
        let mut s = self.0.borrow_mut();
        if s.unwatchable.contains(&proc.pid) || s.procs.get(&proc.pid).map(|p| p.id) != Some(proc) {
            return None;
        }
        s.next_watch += 1;
        let id = s.next_watch;
        s.watches.insert(id, proc);
        Some(id)
    }
    fn unwatch(&mut self, watch: WatchId) {
        let mut s = self.0.borrow_mut();
        if s.watches.remove(&watch).is_some() {
            s.unwatched.push(watch);
        }
    }
    fn idle_ms(&self) -> u64 {
        let s = self.0.borrow();
        s.last_input.map_or(0, |t| (s.now - t).max(0) as u64)
    }
    fn fullscreen(&self) -> Fullscreen {
        self.0.borrow().fullscreen
    }
}

/// A readable span event: (verb, kind, app key, time, reason).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Ev(
    &'static str,
    ActivityKind,
    String,
    UtcMillis,
    Option<EndReason>,
);

fn start(kind: ActivityKind, key: &str, at: UtcMillis) -> Ev {
    Ev("start", kind, key.into(), at, None)
}
fn end(kind: ActivityKind, key: &str, at: UtcMillis, reason: EndReason) -> Ev {
    Ev("end", kind, key.into(), at, Some(reason))
}
use ActivityKind::{AppForeground as FG, AppRunning as RUN};

struct Harness {
    os: FakeOs,
    tracker: Tracker<FakeOs>,
    rx: Receiver<ProviderEvent>,
    keys: HashMap<SpanKey, (ActivityKind, String)>,
    /// Every start event, for metadata/subject checks.
    starts: Vec<SpanStart>,
}

impl Harness {
    fn new(init: AppsInit) -> Self {
        let os = FakeOs::default();
        os.0.borrow_mut().now = 1_000;
        os.0.borrow_mut().mono = 1_000_000;
        let (sink, rx) = ChannelSink::new();
        let tracker = Tracker::new(
            os.clone(),
            Arc::new(sink),
            AppsInit {
                idle_threshold_secs: if init.idle_threshold_secs == 0 {
                    300
                } else {
                    init.idle_threshold_secs
                },
                record_all: true,
                ..init
            },
        );
        Self {
            os,
            tracker,
            rx,
            keys: HashMap::new(),
            starts: Vec::new(),
        }
    }

    /// As the engine runs it: only what the user really used is reported.
    fn gated(init: AppsInit) -> Self {
        let mut h = Self::new(init);
        h.tracker.out.set_pass_all(false);
        h
    }

    fn known(keys: &[&str]) -> Self {
        Self::new(AppsInit {
            known: keys.iter().map(|k| k.to_string()).collect(),
            ..AppsInit::default()
        })
    }

    fn spawn(&self, pid: u32, exe: &str, name: Option<&str>, created: UtcMillis) {
        self.os.0.borrow_mut().procs.insert(
            pid,
            ProcInfo {
                id: ProcId {
                    pid,
                    created_ms: created,
                },
                exe_name: exe.into(),
                product_name: name.map(Into::into),
                publisher: Some("Contoso".into()),
                product_version: Some("1.2.3".into()),
                game_dir: Default::default(),
            },
        );
    }

    fn window(&self, hwnd: Hwnd, pid: u32, class: &str) {
        self.os.0.borrow_mut().windows.insert(
            hwnd,
            WindowInfo {
                pid,
                class: class.into(),
                visible: true,
                top_level: true,
                minimized: false,
                cloaked: false,
            },
        );
    }

    fn set_now(&self, now: UtcMillis) {
        let mut s = self.os.0.borrow_mut();
        let delta = (now - s.now).max(0) as u64;
        s.now = now;
        s.mono += delta;
    }

    /// Move time forward, firing timers as they come due.
    fn advance_to(&mut self, now: UtcMillis) {
        loop {
            let current = self.os.0.borrow().now;
            match self.tracker.next_wake_in_ms() {
                Some(wait) if current + wait as UtcMillis <= now => {
                    self.set_now(current + wait as UtcMillis);
                    self.tracker.on_timer();
                }
                _ => break,
            }
        }
        self.set_now(now);
    }

    fn focus(&mut self, hwnd: Hwnd, at: UtcMillis) {
        self.advance_to(at);
        self.os.0.borrow_mut().foreground = hwnd;
        self.tracker.handle(Input::WinEvent {
            kind: WinEventKind::Foreground,
            hwnd,
        });
    }

    fn exit(&mut self, pid: u32, at: UtcMillis) {
        self.advance_to(at);
        let watch = {
            let mut s = self.os.0.borrow_mut();
            let proc = s.procs.remove(&pid).expect("live process").id;
            s.watches.iter().find(|(_, p)| **p == proc).map(|(w, _)| *w)
        };
        if let Some(watch) = watch {
            self.tracker
                .handle(Input::ProcessExited { watch, exit_ms: at });
        }
    }

    fn input(&mut self, input: Input) {
        self.tracker.handle(input);
    }

    /// Span events since the last call (RegisterSource is checked and
    /// skipped).
    fn events(&mut self) -> Vec<Ev> {
        let mut out = Vec::new();
        for event in self.rx.try_iter() {
            match event {
                ProviderEvent::RegisterSource { id, .. } => assert_eq!(id.as_str(), SOURCE_ID),
                ProviderEvent::SpanStarted(s) => {
                    assert_eq!(s.key.source.as_str(), SOURCE_ID);
                    assert_eq!(s.tz_offset_min, 60);
                    let key = s.subject.canonical_key.clone();
                    assert!(
                        self.keys
                            .insert(s.key.clone(), (s.kind, key.clone()))
                            .is_none_or(|(k, old)| k == s.kind
                                && (old == key || k == ActivityKind::WebActive)),
                        "span keys are stable per (app, kind)"
                    );
                    out.push(start(s.kind, &key, s.at_ms));
                    self.starts.push(s);
                }
                ProviderEvent::SpanEnded {
                    key, at_ms, reason, ..
                } => {
                    let (kind, app) = self.keys.get(&key).expect("ended a started span").clone();
                    out.push(end(kind, &app, at_ms, reason));
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        out
    }
}

#[test]
fn switch_a_b_a() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "A.exe", Some("App A"), 500);
    h.spawn(20, "b.exe", Some("App B"), 600);
    h.window(1, 10, "AWindow");
    h.window(2, 20, "BWindow");
    h.tracker.start();
    assert_eq!(h.events(), []);

    h.focus(1, 1_000);
    assert_eq!(
        h.events(),
        [start(RUN, "a.exe", 500), start(FG, "a.exe", 1_000)]
    );
    assert_eq!(h.starts[0].subject.detected_name, "App A");
    assert_eq!(h.starts[0].subject.canonical_key, "a.exe");
    let meta = h.starts[0].metadata.as_ref().unwrap();
    assert_eq!(
        meta.get(MetaKey::Publisher),
        Some(&MetaValue::Text("Contoso".into()))
    );
    assert_eq!(h.starts[1].parent, Some(h.starts[0].key.clone()));

    h.focus(2, 2_000);
    assert_eq!(
        h.events(),
        [
            start(RUN, "b.exe", 600),
            end(FG, "a.exe", 2_000, EndReason::Superseded),
            start(FG, "b.exe", 2_000)
        ]
    );
    h.focus(1, 3_000);
    assert_eq!(
        h.events(),
        [
            end(FG, "b.exe", 3_000, EndReason::Superseded),
            start(FG, "a.exe", 3_000)
        ]
    );
    // Another window of the same app: no new span.
    h.window(3, 10, "AWindow2");
    h.focus(3, 3_500);
    assert_eq!(h.events(), []);
}

#[test]
fn processes_of_one_app_share_one_running_span_until_the_last_exits() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "multi.exe", Some("Multi"), 100);
    h.spawn(11, "multi.exe", Some("Multi"), 200);
    h.spawn(12, "multi.exe", Some("Multi"), 300);
    h.window(1, 11, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    assert_eq!(
        h.events(),
        [start(RUN, "multi.exe", 100), start(FG, "multi.exe", 1_000)]
    );
    h.focus(0, 1_500); // desktop
    h.advance_to(1_500 + LOCK_GRACE_MS as i64);
    assert_eq!(
        h.events(),
        [end(FG, "multi.exe", 1_500, EndReason::Superseded)],
        "a shell end is held for the lock grace period, then emitted with its time"
    );
    h.exit(10, 2_000);
    h.exit(12, 3_000);
    assert_eq!(h.events(), [], "other processes are still running");
    h.exit(11, 4_000);
    assert_eq!(
        h.events(),
        [end(RUN, "multi.exe", 4_000, EndReason::Exited)]
    );
    assert_eq!(h.os.0.borrow().watches.len(), 0, "all watches released");
}

#[test]
fn unwatched_process_found_on_last_exit_keeps_the_span_open() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "browser.exe", Some("Browser"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    // A child process started after we looked.
    h.spawn(11, "browser.exe", Some("Browser"), 1_500);
    h.exit(10, 2_000);
    assert_eq!(h.events(), [], "the running span continues with the child");
    h.exit(11, 3_000);
    assert_eq!(
        h.events(),
        [
            end(FG, "browser.exe", 3_000, EndReason::Exited),
            end(RUN, "browser.exe", 3_000, EndReason::Exited)
        ]
    );
}

#[test]
fn crash_while_in_front_ends_both_spans_at_the_exit_time() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "crashy.exe", None, 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    assert_eq!(
        h.starts[0].subject.detected_name, "crashy",
        "falls back to the stem"
    );
    // The exit is reported late; the recorded end is the exit time.
    h.exit(10, 5_000);
    assert_eq!(
        h.events(),
        [
            end(FG, "crashy.exe", 5_000, EndReason::Exited),
            end(RUN, "crashy.exe", 5_000, EndReason::Exited)
        ]
    );
    // Focus moving away afterwards changes nothing.
    h.focus(0, 6_000);
    assert_eq!(h.events(), []);
}

#[test]
fn known_app_started_hidden_is_found_by_the_snapshot_with_its_creation_time() {
    let mut h = Harness::new(AppsInit {
        known: vec!["tray.exe".into(), "sync.exe".into(), "late.exe".into()],
        last_running_end: HashMap::from([("late.exe".to_owned(), 700)]),
        ..AppsInit::default()
    });
    h.spawn(30, "Tray.exe", Some("Tray"), 400);
    h.spawn(31, "late.exe", Some("Late"), 500);
    h.tracker.start();
    let mut events = h.events();
    events.sort_by_key(|e| e.2.clone());
    assert_eq!(
        events,
        [
            // Never before the end of the previous run's span.
            start(RUN, "late.exe", 700),
            start(RUN, "tray.exe", 400),
        ]
    );
    // A known app started later, without a window: found within 60 s,
    // backdated to its creation time.
    h.spawn(40, "sync.exe", Some("Sync"), 20_000);
    h.advance_to(20_000 + 61_000);
    assert_eq!(h.events(), [start(RUN, "sync.exe", 20_000)]);
    // Nothing left to look for: no snapshot timer.
    assert_eq!(h.tracker.next_wake_in_ms(), None);
    h.exit(40, 90_000);
    assert_eq!(
        h.events(),
        [end(RUN, "sync.exe", 90_000, EndReason::Exited)]
    );
    assert!(
        h.tracker.next_wake_in_ms().is_some(),
        "looking for sync.exe again"
    );
}

#[test]
fn unknown_windowless_processes_are_ignored() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(50, "worker.exe", Some("Worker"), 100);
    h.tracker.start();
    h.advance_to(500_000);
    assert_eq!(h.events(), []);
    assert_eq!(h.tracker.next_wake_in_ms(), None, "no timers at all");
    assert_eq!(h.os.0.borrow().find_calls, 0);
}

#[test]
fn uwp_apps_resolve_through_their_frame_host() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(
        40,
        "ApplicationFrameHost.exe",
        Some("Application Frame Host"),
        10,
    );
    h.spawn(41, "CalculatorApp.exe", Some("Calculator"), 900);
    h.os.0
        .borrow_mut()
        .aumids
        .insert(41, "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into());
    h.window(4, 40, "ApplicationFrameWindow");
    h.tracker.start();

    // The app window is not attached yet: nothing, and a retry is scheduled.
    h.focus(4, 1_000);
    assert_eq!(h.events(), []);
    assert_eq!(h.tracker.next_wake_in_ms(), Some(PENDING_RETRY_MS));
    h.advance_to(1_400);
    h.os.0.borrow_mut().hosted.insert(4, 41);
    h.advance_to(2_000);
    let key = "microsoft.windowscalculator_8wekyb3d8bbwe!app";
    assert_eq!(h.events(), [start(RUN, key, 900), start(FG, key, 1_500)]);
    let s = &h.starts[0];
    assert_eq!(s.subject.detected_name, "Calculator");
    let meta = s.metadata.as_ref().unwrap();
    assert_eq!(
        meta.get(MetaKey::AppId),
        Some(&MetaValue::Text(
            "Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into()
        ))
    );
    assert_eq!(
        meta.get(MetaKey::ExeName),
        Some(&MetaValue::Text("calculatorapp.exe".into()))
    );
    // The frame host itself never becomes an app; the exit of the real
    // process ends the spans.
    h.exit(41, 3_000);
    assert_eq!(
        h.events(),
        [
            end(FG, key, 3_000, EndReason::Exited),
            end(RUN, key, 3_000, EndReason::Exited)
        ]
    );
}

#[test]
fn idle_ends_foreground_at_the_last_input_and_resumes_on_input() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    assert_eq!(h.tracker.next_wake_in_ms(), Some(ACTIVE_IDLE_CHECK_MS));

    // Last input at 50_000. Checks run every 30 s (31_000, 61_000, ...);
    // at 331_000 the user has been idle 281 s, at 361_000 311 s >= 300 s.
    h.advance_to(50_000);
    h.os.0.borrow_mut().last_input = Some(50_000);
    h.advance_to(360_000);
    assert_eq!(h.events(), [], "not idle long enough yet");
    h.advance_to(361_000);
    // Backdated to the last input.
    assert_eq!(h.events(), [end(FG, "a.exe", 50_000, EndReason::Idle)]);
    assert_eq!(h.tracker.next_wake_in_ms(), Some(IDLE_RESUME_CHECK_MS));
    // Still idle: cheap 5 s checks, nothing recorded.
    h.advance_to(402_000);
    assert_eq!(h.events(), []);
    // Input at 402_000; noticed at the next 5 s check (406_000), the new
    // span starts at the input.
    h.os.0.borrow_mut().last_input = Some(402_000);
    h.advance_to(406_000);
    assert_eq!(h.events(), [start(FG, "a.exe", 402_000)]);
    assert_eq!(h.tracker.next_wake_in_ms(), Some(ACTIVE_IDLE_CHECK_MS));
}

#[test]
fn fullscreen_apps_never_go_idle() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "player.exe", Some("Player"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    {
        let mut s = h.os.0.borrow_mut();
        s.last_input = Some(5_000);
        s.fullscreen = Fullscreen::Exclusive;
    }
    h.advance_to(2_000_000);
    assert_eq!(h.events(), []);
    h.os.0.borrow_mut().fullscreen = Fullscreen::No;
    h.advance_to(2_031_000);
    // Ends at the last check that still saw full screen (review fix:
    // previously backdated to the last input, losing the full-screen time).
    assert_eq!(
        h.events(),
        [end(FG, "player.exe", 1_981_000, EndReason::Idle)]
    );
}

#[test]
fn already_idle_user_gets_no_span_when_a_window_pops_up() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.os.0.borrow_mut().last_input = Some(100_000);
    h.focus(1, 700_000);
    assert_eq!(h.events(), [start(RUN, "a.exe", 100)]);
    assert_eq!(h.tracker.next_wake_in_ms(), Some(IDLE_RESUME_CHECK_MS));
    h.os.0.borrow_mut().last_input = Some(704_900);
    h.advance_to(705_000);
    assert_eq!(h.events(), [start(FG, "a.exe", 704_900)]);
}

#[test]
fn lock_and_unlock() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.spawn(60, "LockApp.exe", Some("Lock"), 50);
    h.window(1, 10, "W");
    h.window(6, 60, "Windows.UI.Core.CoreWindow");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    // The lock screen takes the foreground first, then WTS reports the lock.
    h.focus(6, 2_000);
    h.input(Input::Session(SessionChange::Lock));
    assert_eq!(h.events(), [end(FG, "a.exe", 2_000, EndReason::Lock)]);
    assert_eq!(h.tracker.next_wake_in_ms(), None, "no timers while locked");
    h.advance_to(100_000);
    // Unlock: the app is in front again.
    h.os.0.borrow_mut().foreground = 1;
    h.input(Input::Session(SessionChange::Unlock));
    assert_eq!(h.events(), [start(FG, "a.exe", 100_000)]);

    // Lock reported without a lock-screen foreground change.
    h.advance_to(110_000);
    h.input(Input::Session(SessionChange::Lock));
    h.focus(1, 120_000); // foreground events while locked are ignored
    assert_eq!(h.events(), [end(FG, "a.exe", 110_000, EndReason::Lock)]);
    h.advance_to(130_000);
    h.input(Input::Session(SessionChange::Disconnect));
    h.input(Input::Session(SessionChange::Unlock));
    assert_eq!(h.events(), [], "still disconnected");
    h.input(Input::Session(SessionChange::Connect));
    assert_eq!(h.events(), [start(FG, "a.exe", 130_000)]);
    h.advance_to(140_000);
    h.input(Input::Session(SessionChange::Disconnect));
    assert_eq!(
        h.events(),
        [end(FG, "a.exe", 140_000, EndReason::UserSwitch)]
    );
}

#[test]
fn sleep_closes_everything_and_resume_restarts_at_resume_time() {
    let mut h = Harness::known(&["bg.exe"]);
    h.spawn(10, "a.exe", Some("A"), 100);
    h.spawn(11, "bg.exe", Some("Bg"), 200);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    let (tx, rx) = std::sync::mpsc::channel();
    h.advance_to(5_000);
    h.input(Input::Suspend {
        at_ms: 5_000,
        done: Some(tx),
    });
    rx.try_recv().expect("suspend acknowledged");
    let mut events = h.events();
    events.sort_by_key(|e| (e.2.clone(), e.1));
    assert_eq!(
        events,
        [
            end(RUN, "a.exe", 5_000, EndReason::Sleep),
            end(FG, "a.exe", 5_000, EndReason::Sleep),
            end(RUN, "bg.exe", 5_000, EndReason::Sleep),
        ]
    );
    assert_eq!(h.tracker.next_wake_in_ms(), None, "no timers while asleep");
    // Events while asleep are ignored.
    h.focus(1, 6_000);
    assert_eq!(h.events(), []);

    h.set_now(9_000);
    h.input(Input::Resume { at_ms: 9_000 });
    let mut events = h.events();
    events.sort_by_key(|e| (e.2.clone(), e.1));
    assert_eq!(
        events,
        [
            start(RUN, "a.exe", 9_000),
            start(FG, "a.exe", 9_000),
            start(RUN, "bg.exe", 9_000),
        ]
    );
    // A second resume notification is a no-op.
    h.input(Input::Resume { at_ms: 9_100 });
    assert_eq!(h.events(), []);
}

#[test]
fn a_pause_records_nothing_until_it_ends() {
    let mut h = Harness::known(&["bg.exe"]);
    h.spawn(10, "a.exe", Some("A"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    h.advance_to(5_000);
    h.input(Input::Pause { at_ms: 5_000 });
    let mut events = h.events();
    events.sort_by_key(|e| (e.2.clone(), e.1));
    assert_eq!(
        events,
        [
            end(RUN, "a.exe", 5_000, EndReason::Paused),
            end(FG, "a.exe", 5_000, EndReason::Paused),
        ]
    );
    // New programs, switching, locking and unlocking: nothing is recorded.
    h.spawn(11, "bg.exe", Some("Bg"), 6_000);
    h.spawn(12, "c.exe", Some("C"), 6_000);
    h.window(2, 12, "W");
    h.focus(2, 7_000);
    h.input(Input::Session(SessionChange::Lock));
    h.input(Input::Session(SessionChange::Unlock));
    h.input(Input::GameMode { enabled: true });
    h.input(Input::SetExcluded {
        key: "z.exe".into(),
        excluded: false,
    });
    h.advance_to(500_000);
    assert_eq!(h.events(), []);
    // What still runs then starts at the end of the pause, not before.
    h.set_now(600_000);
    h.input(Input::Resume { at_ms: 600_000 });
    let mut events = h.events();
    events.sort_by_key(|e| (e.2.clone(), e.1));
    assert!(!events.is_empty());
    for e in &events {
        assert!(
            *e == start(RUN, "a.exe", 600_000)
                || *e == start(RUN, "bg.exe", 600_000)
                || *e == start(RUN, "c.exe", 600_000)
                || *e == start(FG, "c.exe", 600_000),
            "{e:?}"
        );
    }
}

#[test]
fn a_pause_goes_on_after_a_restart() {
    let mut h = Harness::new(AppsInit {
        known: vec!["a.exe".into()],
        paused: true,
        ..AppsInit::default()
    });
    h.spawn(10, "a.exe", Some("A"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.advance_to(200_000);
    assert_eq!(h.events(), []);
    h.set_now(300_000);
    h.input(Input::Resume { at_ms: 300_000 });
    assert_eq!(
        h.events(),
        [start(RUN, "a.exe", 300_000), start(FG, "a.exe", 300_000)]
    );
}

#[test]
fn exclusion_applies_live() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    h.advance_to(2_000);
    h.input(Input::SetExcluded {
        key: "A.exe".into(),
        excluded: true,
    });
    assert_eq!(
        h.events(),
        [
            end(FG, "a.exe", 2_000, EndReason::UserEdit),
            end(RUN, "a.exe", 2_000, EndReason::UserEdit)
        ]
    );
    assert_eq!(h.os.0.borrow().watches.len(), 0, "watch released");
    h.focus(0, 2_500);
    h.focus(1, 3_000);
    h.advance_to(200_000);
    assert_eq!(h.events(), [], "excluded: nothing new");

    h.input(Input::SetExcluded {
        key: "a.exe".into(),
        excluded: false,
    });
    // Starts again from now, not from the process creation time.
    assert_eq!(
        h.events(),
        [start(RUN, "a.exe", 200_000), start(FG, "a.exe", 200_000)]
    );
}

#[test]
fn excluded_at_start_is_never_tracked() {
    let mut h = Harness::new(AppsInit {
        known: vec![],
        excluded: vec!["secret.exe".into()],
        ..AppsInit::default()
    });
    h.spawn(10, "secret.exe", Some("Secret"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.advance_to(500_000);
    assert_eq!(h.events(), []);
}

#[test]
fn shell_windows_and_ignored_hosts_are_not_apps() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.spawn(20, "explorer.exe", Some("Windows Explorer"), 50);
    h.spawn(30, "SearchHost.exe", Some("Search"), 60);
    h.spawn(31, "StartMenuExperienceHost.exe", Some("Start"), 60);
    h.window(1, 10, "W");
    h.window(2, 20, "Shell_TrayWnd");
    h.window(3, 20, "Progman");
    h.window(4, 30, "Windows.UI.Core.CoreWindow");
    h.window(5, 31, "Windows.UI.Core.CoreWindow");
    h.window(7, 20, "CabinetWClass");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    for (hwnd, at) in [(2, 2_000), (1, 3_000), (3, 4_000), (4, 5_000), (5, 6_000)] {
        h.focus(hwnd, at);
    }
    assert_eq!(
        h.events(),
        [
            end(FG, "a.exe", 2_000, EndReason::Superseded),
            start(FG, "a.exe", 3_000),
            end(FG, "a.exe", 4_000, EndReason::Superseded),
        ]
    );
    // An explorer file window is an app.
    h.focus(7, 7_000);
    assert_eq!(
        h.events(),
        [
            start(RUN, "explorer.exe", 50),
            start(FG, "explorer.exe", 7_000)
        ]
    );
    for exe in [
        "searchhost.exe",
        "startmenuexperiencehost.exe",
        "lockapp.exe",
    ] {
        assert!(is_ignored(exe), "{exe}");
    }
    assert!(!is_ignored("explorer.exe"));
    assert!(
        !is_ignored("2logit-dashboard.exe"),
        "the dashboard is an app"
    );
}

#[test]
fn minimised_and_invisible_windows_are_not_in_front() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    h.advance_to(2_000);
    h.input(Input::WinEvent {
        kind: WinEventKind::MinimizeStart,
        hwnd: 1,
    });
    assert_eq!(h.events(), [end(FG, "a.exe", 2_000, EndReason::Superseded)]);
    // Windows keeps the minimised window as the foreground: still nothing.
    h.os.0.borrow_mut().windows.get_mut(&1).unwrap().minimized = true;
    h.focus(1, 2_500);
    assert_eq!(h.events(), []);
    // Restored.
    h.os.0.borrow_mut().windows.get_mut(&1).unwrap().minimized = false;
    h.advance_to(3_000);
    h.input(Input::WinEvent {
        kind: WinEventKind::MinimizeEnd,
        hwnd: 1,
    });
    assert_eq!(h.events(), [start(FG, "a.exe", 3_000)]);
    // A cloaked window of the same app does not split its span ...
    h.window(2, 10, "W2");
    h.os.0.borrow_mut().windows.get_mut(&2).unwrap().cloaked = true;
    h.focus(2, 3_500);
    h.advance_to(3_900);
    assert_eq!(h.events(), []);
    // ... a cloaked window of another app (other virtual desktop) ends it.
    h.spawn(20, "b.exe", Some("B"), 100);
    h.window(3, 20, "W3");
    h.os.0.borrow_mut().windows.get_mut(&3).unwrap().cloaked = true;
    h.focus(3, 4_000);
    h.advance_to(8_000);
    assert_eq!(h.events(), [end(FG, "a.exe", 4_000, EndReason::Superseded)]);
}

#[test]
fn idle_threshold_changes_apply_immediately() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    h.advance_to(80_000);
    h.os.0.borrow_mut().last_input = Some(80_000);
    h.advance_to(200_000);
    assert_eq!(h.events(), []);
    h.input(Input::SetIdleThreshold { secs: 60 });
    h.advance_to(200_000);
    h.tracker.on_timer();
    assert_eq!(
        h.events(),
        [end(FG, "a.exe", 80_000, EndReason::Idle)],
        "backdated to the last input"
    );
}

#[test]
fn window_activated_before_it_is_shown_is_picked_up_by_the_recheck() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "charmap.exe", Some("Character Map"), 900);
    h.window(1, 10, "#32770");
    h.os.0.borrow_mut().windows.get_mut(&1).unwrap().visible = false;
    h.tracker.start();
    h.focus(1, 1_000);
    assert_eq!(h.events(), []);
    h.advance_to(1_600);
    h.os.0.borrow_mut().windows.get_mut(&1).unwrap().visible = true;
    h.advance_to(5_000);
    assert_eq!(
        h.events(),
        [
            start(RUN, "charmap.exe", 900),
            start(FG, "charmap.exe", 1_750)
        ]
    );
    // A hidden window of the same app keeps the span; one of another app
    // that never shows up ends it, and the re-checks stop after 3 s.
    h.window(3, 10, "Hidden");
    h.os.0.borrow_mut().windows.get_mut(&3).unwrap().visible = false;
    h.focus(3, 5_500);
    assert_eq!(h.events(), []);
    h.spawn(20, "other.exe", Some("Other"), 100);
    h.window(2, 20, "Hidden");
    h.os.0.borrow_mut().windows.get_mut(&2).unwrap().visible = false;
    h.focus(2, 6_000);
    h.advance_to(6_000 + PENDING_RETRY_MS as i64 * u64::from(PENDING_MAX_RETRIES + 2) as i64);
    assert_eq!(
        h.events(),
        [end(FG, "charmap.exe", 6_000, EndReason::Superseded)]
    );
    // No foreground span and nothing pending: no timers.
    assert_eq!(h.tracker.next_wake_in_ms(), None);
}

#[test]
fn rescan_finding_an_unwatchable_process_still_ends_the_running_span() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    // A second process the re-scan will find but cannot watch.
    h.spawn(11, "a.exe", Some("A"), 1_500);
    h.os.0.borrow_mut().unwatchable.insert(11);
    h.exit(10, 2_000);
    assert_eq!(
        h.events(),
        [
            end(FG, "a.exe", 2_000, EndReason::Exited),
            end(RUN, "a.exe", 2_000, EndReason::Exited)
        ],
        "the open span must be ended, not left open in the database"
    );
    // Its window in front: no span (cannot be watched), and the process
    // lookup is rate-limited instead of running on every focus change.
    h.window(2, 11, "W");
    let finds = h.os.0.borrow().find_calls;
    for i in 0..10 {
        h.focus(0, 3_000 + i * 1_000);
        h.focus(2, 3_500 + i * 1_000);
    }
    assert_eq!(h.os.0.borrow().find_calls, finds, "no lookups within 60 s");
    assert!(
        h.events().iter().all(|e| e.1 == FG && e.2 == "a.exe"),
        "no running span without a watch"
    );
    // A new process of it that can be watched is picked up after the limit.
    h.spawn(12, "a.exe", Some("A"), 70_000);
    h.window(3, 12, "W");
    h.focus(3, 75_000);
    assert!(h.events().contains(&start(RUN, "a.exe", 70_000)));
}

#[test]
fn busy_fullscreen_suppresses_idle_only_up_to_twice_the_threshold() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "browser.exe", Some("Browser"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    {
        let mut s = h.os.0.borrow_mut();
        s.last_input = Some(5_000);
        s.fullscreen = Fullscreen::Busy;
    }
    // 300 s .. 600 s without input: still counted (e.g. reading full screen).
    h.advance_to(5_000 + 599_000);
    assert_eq!(h.events(), []);
    // After 2x the threshold: idle, backdated to the last input as usual.
    h.advance_to(5_000 + 640_000);
    assert_eq!(h.events(), [end(FG, "browser.exe", 5_000, EndReason::Idle)]);
}

#[test]
fn a_clock_behind_the_previous_end_never_creates_an_overlap() {
    let mut h = Harness::new(AppsInit {
        known: vec!["a.exe".into(), "b.exe".into()],
        last_running_end: HashMap::from([
            ("a.exe".to_owned(), 101_000),
            ("b.exe".to_owned(), 11_000),
        ]),
        ..AppsInit::default()
    });
    h.spawn(10, "a.exe", Some("A"), 100);
    h.spawn(20, "b.exe", Some("B"), 100);
    h.tracker.start();
    // b: the floor is 10 s ahead of now: started at the floor.
    assert_eq!(h.events(), [start(RUN, "b.exe", 11_000)]);
    // a: 100 s ahead: postponed, retried by the snapshot until the clock
    // is within range, then started at the floor (never earlier).
    h.advance_to(80_000);
    assert_eq!(h.events(), []);
    h.advance_to(130_000);
    assert_eq!(h.events(), [start(RUN, "a.exe", 101_000)]);
}

#[test]
fn shell_end_just_before_a_lock_becomes_a_lock() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    // Secure desktop / shell first (no foreground window), WTS lock 1 s later.
    h.focus(0, 2_000);
    h.advance_to(3_000);
    assert_eq!(h.events(), []);
    h.input(Input::Session(SessionChange::Lock));
    assert_eq!(h.events(), [end(FG, "a.exe", 2_000, EndReason::Lock)]);
    h.os.0.borrow_mut().foreground = 1;
    h.input(Input::Session(SessionChange::Unlock));
    h.events();
    // A lock long after the switch: the switch stays a switch.
    h.focus(0, 10_000);
    h.advance_to(13_000);
    h.input(Input::Session(SessionChange::Lock));
    assert_eq!(
        h.events(),
        [end(FG, "a.exe", 10_000, EndReason::Superseded)]
    );
}

#[test]
fn returning_from_idle_and_switching_at_once_credits_the_old_app() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 100);
    h.spawn(20, "b.exe", Some("B"), 100);
    h.window(1, 10, "W");
    h.window(2, 20, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.os.0.borrow_mut().last_input = Some(2_000);
    h.advance_to(400_000);
    let events = h.events();
    assert!(
        events.contains(&end(FG, "a.exe", 2_000, EndReason::Idle)),
        "{events:?}"
    );
    // Input at 401_000, switch to b at 403_000, before the next 5 s check.
    h.advance_to(401_000);
    h.os.0.borrow_mut().last_input = Some(401_000);
    h.focus(2, 403_000);
    assert_eq!(
        h.events(),
        [
            start(FG, "a.exe", 401_000),
            start(RUN, "b.exe", 100),
            end(FG, "a.exe", 403_000, EndReason::Superseded),
            start(FG, "b.exe", 403_000)
        ]
    );
}

// ---------------------------------------------------------------- what is stored

#[test]
fn hidden_processes_of_known_programs_are_not_stored() {
    let mut h = Harness::gated(AppsInit {
        known: vec!["cmd.exe".into(), "tray.exe".into()],
        ..AppsInit::default()
    });
    h.spawn(10, "tray.exe", Some("Tray"), 100);
    h.tracker.start();
    // Scripts open hidden consoles all day; a tray program runs along.
    for i in 0..200_i64 {
        let (pid, at) = (100 + i as u32, 10_000 + i * 120_000);
        h.advance_to(at);
        h.spawn(pid, "cmd.exe", Some("Command"), at);
        h.exit(pid, at + 70_000);
    }
    h.exit(10, 200 * 120_000 + 20_000);
    assert_eq!(h.events(), []);
}

#[test]
fn a_program_runs_from_when_it_was_used() {
    let mut h = Harness::gated(AppsInit {
        known: vec!["tray.exe".into()],
        ..AppsInit::default()
    });
    h.spawn(10, "tray.exe", Some("Tray"), 1_000);
    h.spawn(20, "new.exe", Some("New"), 499_000);
    h.window(1, 10, "W");
    h.window(2, 20, "W");
    h.tracker.start();
    // Just launched: runs from its start.
    h.focus(2, 500_000);
    h.advance_to(504_999);
    assert_eq!(h.events(), [], "not used yet");
    h.advance_to(505_000);
    assert_eq!(
        h.events(),
        [
            start(RUN, "new.exe", 499_000),
            start(FG, "new.exe", 500_000)
        ]
    );
    assert_eq!(h.starts[1].parent, Some(h.starts[0].key.clone()));
    // Hidden for minutes: runs from the moment it was opened. It keeps
    // running in the background until it exits.
    h.focus(1, 600_000);
    h.focus(2, 610_000);
    h.advance_to(620_000);
    h.exit(10, 700_000);
    assert_eq!(
        h.events(),
        [
            end(FG, "new.exe", 600_000, EndReason::Superseded),
            start(RUN, "tray.exe", 600_000),
            start(FG, "tray.exe", 600_000),
            end(FG, "tray.exe", 610_000, EndReason::Superseded),
            start(FG, "new.exe", 610_000),
            end(RUN, "tray.exe", 700_000, EndReason::Exited),
        ]
    );
}

#[test]
fn switching_past_windows_is_not_stored() {
    let mut h = Harness::gated(AppsInit::default());
    for (pid, exe) in [(10, "a.exe"), (20, "b.exe"), (30, "c.exe")] {
        h.spawn(pid, exe, None, 100);
        h.window(pid as Hwnd, pid, "W");
    }
    h.tracker.start();
    h.focus(10, 1_000);
    h.focus(20, 10_000);
    h.focus(30, 11_000);
    // Left for the desktop just in time: its end is held for the lock, and
    // must not count as in front meanwhile.
    h.focus(0, 15_500);
    h.focus(10, 18_000);
    h.advance_to(30_000);
    h.exit(20, 31_000);
    assert_eq!(
        h.events(),
        [
            start(RUN, "a.exe", 100),
            start(FG, "a.exe", 1_000),
            end(FG, "a.exe", 10_000, EndReason::Superseded),
            start(FG, "a.exe", 18_000),
        ]
    );
}

#[test]
fn consoles_count_only_in_front() {
    let mut h = Harness::gated(AppsInit::default());
    h.spawn(10, "cmd.exe", Some("Command"), 100);
    h.spawn(11, "cmd.exe", Some("Command"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.exit(10, 20_000);
    h.exit(11, 90_000);
    let events = h.events();
    assert_eq!(events[0], start(FG, "cmd.exe", 1_000));
    assert_eq!(h.starts[0].parent, None);
    assert!(events.iter().all(|e| e.1 == FG), "{events:?}");
    assert_eq!(events.len(), 2);
}

#[test]
fn a_used_program_keeps_running_after_a_pause_or_sleep() {
    let mut h = Harness::gated(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 500);
    h.spawn(20, "b.exe", Some("B"), 600);
    h.window(1, 10, "W");
    h.window(2, 20, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.focus(2, 10_000);
    h.advance_to(20_000);
    h.events();
    for (sleep, wake) in [(30_000, 100_000), (200_000, 300_000)] {
        h.advance_to(sleep);
        h.input(Input::Suspend {
            at_ms: sleep,
            done: None,
        });
        h.events();
        h.advance_to(wake);
        h.input(Input::Resume { at_ms: wake });
        // Not in front since, but it was used before.
        assert!(h.events().contains(&start(RUN, "a.exe", wake)));
    }
    // Started again after it exited, it has to be used again.
    h.exit(10, 400_000);
    assert!(
        h.events()
            .contains(&end(RUN, "a.exe", 400_000, EndReason::Exited))
    );
    h.input(Input::Suspend {
        at_ms: 410_000,
        done: None,
    });
    h.advance_to(420_000);
    h.input(Input::Resume { at_ms: 420_000 });
    h.advance_to(430_000);
    assert!(!h.events().iter().any(|e| e.2 == "a.exe"));
}

#[test]
fn a_program_that_ends_during_a_pause_has_to_be_used_again() {
    let mut h = Harness::gated(AppsInit::default());
    h.spawn(10, "a.exe", Some("A"), 500);
    h.spawn(20, "b.exe", Some("B"), 600);
    h.window(1, 10, "W");
    h.window(2, 20, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.focus(2, 10_000);
    h.advance_to(30_000);
    h.input(Input::Pause { at_ms: 30_000 });
    h.exit(10, 50_000);
    h.advance_to(100_000);
    h.input(Input::Resume { at_ms: 100_000 });
    h.events();
    h.spawn(11, "a.exe", Some("A"), 200_000);
    h.advance_to(400_000);
    assert!(!h.events().iter().any(|e| e.2 == "a.exe"));
}

#[test]
fn games_and_sites_pass_the_gate() {
    let mut h = Harness::gated(AppsInit {
        games: GamesInit {
            enabled: true,
            links: vec![("game.exe".into(), game("steam:1", "Game"))],
            ..GamesInit::default()
        },
        web: web_on(),
        ..AppsInit::default()
    });
    h.spawn(10, "game.exe", Some("Game"), 500);
    h.spawn(20, "firefox.exe", Some("Firefox"), 500);
    h.window(2, 20, "W");
    // A game counts from its process start, whatever is in front.
    h.tracker.start();
    assert_eq!(h.events(), [start(GAME, "steam:1", 500)]);
    h.focus(2, 1_000);
    let site = |h: &mut Harness, at, name: &str| {
        h.advance_to(at);
        h.input(Input::Site {
            helper: 1,
            browser: "firefox.exe".into(),
            site: Some(name.into()),
        });
    };
    site(&mut h, 2_000, "a.example");
    site(&mut h, 12_000, "b.example");
    site(&mut h, 13_000, "c.example");
    h.advance_to(20_000);
    use ActivityKind::WebActive as WEB;
    assert_eq!(
        h.events(),
        [
            start(RUN, "firefox.exe", 500),
            start(FG, "firefox.exe", 1_000),
            start(WEB, "a.example", 2_000),
            end(WEB, "a.example", 12_000, EndReason::Superseded),
            start(WEB, "c.example", 13_000),
        ]
    );
}

// ---------------------------------------------------------------- games (Feature 6)

use std::sync::Mutex;

use ActivityKind::GameSession as GAME;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Hook {
    Candidate(CandidateInfo),
    Reconcile(String),
}

#[derive(Clone, Default)]
struct FakeHooks(Arc<Mutex<Vec<Hook>>>);

impl GameHooks for FakeHooks {
    fn candidate_detected(&mut self, candidate: CandidateInfo) {
        self.0.lock().unwrap().push(Hook::Candidate(candidate));
    }
    fn reconcile(&mut self, exe_key: &str) {
        self.0
            .lock()
            .unwrap()
            .push(Hook::Reconcile(exe_key.to_owned()));
    }
}

impl FakeHooks {
    fn take(&self) -> Vec<Hook> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

fn game(key: &str, name: &str) -> GameRef {
    GameRef {
        canonical_key: key.into(),
        name: name.into(),
    }
}

/// A harness in engine game mode with `links` (exe -> game) known.
fn games_harness(links: &[(&str, GameRef)]) -> (Harness, FakeHooks) {
    let mut h = Harness::new(AppsInit {
        games: GamesInit {
            enabled: true,
            links: links
                .iter()
                .map(|(e, g)| (e.to_string(), g.clone()))
                .collect(),
            ..GamesInit::default()
        },
        ..AppsInit::default()
    });
    let hooks = FakeHooks::default();
    h.tracker.set_game_hooks(Box::new(hooks.clone()));
    (h, hooks)
}

fn in_game_folder(h: &Harness, pid: u32, folder: Option<&str>) {
    h.os.0.borrow_mut().procs.get_mut(&pid).unwrap().game_dir = GameDir {
        in_game_folder: true,
        folder_name: folder.map(Into::into),
    };
}

#[test]
fn known_game_records_a_session_for_its_process_lifetime() {
    let (mut h, hooks) = games_harness(&[("hades.exe", game("exe:hades.exe", "Hades"))]);
    h.spawn(10, "Hades.exe", Some("Hades"), 500);
    h.window(1, 10, "W");
    h.tracker.start();
    // Known game executables are found by the snapshot (hidden start).
    assert_eq!(
        h.events(),
        [
            start(RUN, "hades.exe", 500),
            start(GAME, "exe:hades.exe", 500)
        ]
    );
    let s = h.starts.last().unwrap();
    assert_eq!(s.subject.kind, twologit_core::SubjectKind::Game);
    assert_eq!(s.subject.detected_name, "Hades");
    assert_eq!(s.subject.category_hint.as_deref(), Some("games"));
    h.focus(1, 1_000);
    assert_eq!(h.events(), [start(FG, "hades.exe", 1_000)]);
    h.exit(10, 9_000);
    assert_eq!(
        h.events(),
        [
            end(FG, "hades.exe", 9_000, EndReason::Exited),
            end(RUN, "hades.exe", 9_000, EndReason::Exited),
            end(GAME, "exe:hades.exe", 9_000, EndReason::Exited),
        ]
    );
    assert_eq!(hooks.take(), [], "a known game is never asked about");
}

#[test]
fn all_executables_of_a_game_aggregate_into_one_session() {
    let g = game("steam:1", "Big Game");
    let (mut h, _) = games_harness(&[("launcher-free.exe", g.clone()), ("game-x64.exe", g)]);
    h.spawn(10, "launcher-free.exe", None, 100);
    h.tracker.start();
    assert_eq!(
        h.events(),
        [
            start(RUN, "launcher-free.exe", 100),
            start(GAME, "steam:1", 100)
        ]
    );
    h.spawn(11, "game-x64.exe", None, 2_000);
    h.advance_to(2_000 + SNAPSHOT_INTERVAL_MS as i64);
    assert_eq!(
        h.events(),
        [start(RUN, "game-x64.exe", 2_000)],
        "joins the open session"
    );
    h.exit(10, 70_000);
    assert_eq!(
        h.events(),
        [end(RUN, "launcher-free.exe", 70_000, EndReason::Exited)]
    );
    h.exit(11, 80_000);
    assert_eq!(
        h.events(),
        [
            end(RUN, "game-x64.exe", 80_000, EndReason::Exited),
            end(GAME, "steam:1", 80_000, EndReason::Exited)
        ]
    );
}

#[test]
fn sleep_ends_and_resume_restarts_game_sessions() {
    let (mut h, _) = games_harness(&[("hades.exe", game("exe:hades.exe", "Hades"))]);
    h.spawn(10, "hades.exe", None, 500);
    h.tracker.start();
    h.events();
    h.advance_to(5_000);
    h.input(Input::Suspend {
        at_ms: 5_000,
        done: None,
    });
    assert_eq!(
        h.events(),
        [
            end(RUN, "hades.exe", 5_000, EndReason::Sleep),
            end(GAME, "exe:hades.exe", 5_000, EndReason::Sleep)
        ]
    );
    h.advance_to(60_000);
    h.input(Input::Resume { at_ms: 60_000 });
    assert_eq!(
        h.events(),
        [
            start(RUN, "hades.exe", 60_000),
            start(GAME, "exe:hades.exe", 60_000)
        ]
    );
}

#[test]
fn idle_never_applies_while_a_game_is_in_front() {
    let (mut h, _) = games_harness(&[("hades.exe", game("exe:hades.exe", "Hades"))]);
    h.spawn(10, "hades.exe", None, 100);
    h.spawn(20, "notes.exe", None, 100);
    h.window(1, 10, "W");
    h.window(2, 20, "N");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    // Gamepad play: Windows sees no input for half an hour.
    h.os.0.borrow_mut().last_input = Some(1_000);
    h.advance_to(1_800_000);
    assert_eq!(h.events(), [], "no idle end while the game is in front");
    // Another app in front does go idle.
    h.focus(2, 1_800_000);
    assert_eq!(
        h.events(),
        [
            start(RUN, "notes.exe", 100),
            end(FG, "hades.exe", 1_800_000, EndReason::Superseded)
        ],
        "the switch starts no foreground span for an idle user"
    );
}

#[test]
fn exclusive_full_screen_makes_a_candidate_asked_once() {
    let (mut h, hooks) = games_harness(&[]);
    h.spawn(10, "Celeste.exe", Some("Celeste"), 300);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    assert_eq!(
        h.events(),
        [
            start(RUN, "celeste.exe", 300),
            start(FG, "celeste.exe", 1_000)
        ]
    );
    assert_eq!(hooks.take(), [], "not full screen yet");
    // The game switches to exclusive full screen; the next check notices.
    h.os.0.borrow_mut().fullscreen = Fullscreen::Exclusive;
    h.advance_to(1_000 + ACTIVE_IDLE_CHECK_MS as i64);
    assert_eq!(hooks.take(), [], "one sighting is not enough");
    h.advance_to(1_000 + (ACTIVE_IDLE_CHECK_MS + FULLSCREEN_CONFIRM_MS) as i64);
    let calls = hooks.take();
    let [Hook::Candidate(c)] = calls.as_slice() else {
        panic!("{calls:?}")
    };
    assert_eq!(c.exe_key, "celeste.exe");
    assert_eq!(c.exe_name, "Celeste.exe");
    assert_eq!(c.signal, GameSignal::Fullscreen);
    assert_eq!(c.suggested_name.as_deref(), Some("Celeste"));
    assert_eq!(c.game, game("exe:celeste.exe", "Celeste"));
    // Its provisional session starts at the process start.
    assert_eq!(h.events(), [start(GAME, "exe:celeste.exe", 300)]);
    // Never asked again, also after a restart of the game.
    h.advance_to(200_000);
    h.exit(10, 200_000);
    h.events();
    h.spawn(11, "Celeste.exe", Some("Celeste"), 250_000);
    h.focus(1, 250_000);
    h.window(1, 11, "W");
    h.focus(1, 251_000);
    h.advance_to(400_000);
    assert_eq!(hooks.take(), []);
}

#[test]
fn presentation_mode_is_not_a_game_signal() {
    let (mut h, hooks) = games_harness(&[]);
    h.spawn(10, "slides.exe", None, 300);
    h.window(1, 10, "W");
    h.os.0.borrow_mut().fullscreen = Fullscreen::Presentation;
    h.tracker.start();
    h.focus(1, 1_000);
    h.advance_to(200_000);
    assert_eq!(hooks.take(), []);
}

#[test]
fn game_folder_makes_a_candidate_with_the_folder_name() {
    let (mut h, hooks) = games_harness(&[]);
    h.spawn(10, "eldenring.exe", None, 300);
    in_game_folder(&h, 10, Some("ELDEN RING"));
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    let calls = hooks.take();
    let [Hook::Candidate(c)] = calls.as_slice() else {
        panic!("{calls:?}")
    };
    assert_eq!(c.signal, GameSignal::GameFolder);
    assert_eq!(c.suggested_name.as_deref(), Some("ELDEN RING"));
    assert_eq!(
        h.events(),
        [
            start(RUN, "eldenring.exe", 300),
            start(GAME, "exe:eldenring.exe", 300),
            start(FG, "eldenring.exe", 1_000)
        ]
    );
}

#[test]
fn launchers_and_rejected_executables_are_never_asked() {
    let mut h = Harness::new(AppsInit {
        games: GamesInit {
            enabled: true,
            asked: vec!["rejected.exe".into()],
            ..GamesInit::default()
        },
        ..AppsInit::default()
    });
    let hooks = FakeHooks::default();
    h.tracker.set_game_hooks(Box::new(hooks.clone()));
    h.spawn(10, "steam.exe", Some("Steam"), 100);
    in_game_folder(&h, 10, None);
    h.spawn(20, "rejected.exe", None, 100);
    in_game_folder(&h, 20, Some("Something"));
    h.spawn(30, "UnityCrashHandler64.exe", None, 100);
    in_game_folder(&h, 30, Some("Game"));
    h.window(1, 10, "W");
    h.window(2, 20, "W");
    h.window(3, 30, "W");
    h.os.0.borrow_mut().fullscreen = Fullscreen::Exclusive;
    h.tracker.start();
    for (i, hwnd) in [1, 2, 3].into_iter().enumerate() {
        h.focus(hwnd, 1_000 + i as i64 * 1_000);
    }
    h.advance_to(100_000);
    assert_eq!(hooks.take(), []);
    assert!(h.events().iter().all(|e| e.1 != GAME));
}

#[test]
fn gamelobby_mode_records_no_game_sessions_and_asks_nothing() {
    let mut h = Harness::new(AppsInit {
        games: GamesInit {
            enabled: false,
            links: vec![("hades.exe".into(), game("exe:hades.exe", "Hades"))],
            ..GamesInit::default()
        },
        ..AppsInit::default()
    });
    let hooks = FakeHooks::default();
    h.tracker.set_game_hooks(Box::new(hooks.clone()));
    h.spawn(10, "hades.exe", None, 100);
    h.spawn(20, "new.exe", None, 100);
    in_game_folder(&h, 20, Some("New"));
    h.window(2, 20, "W");
    h.tracker.start();
    h.focus(2, 1_000);
    assert_eq!(
        h.events(),
        [
            start(RUN, "hades.exe", 100),
            start(RUN, "new.exe", 100),
            start(FG, "new.exe", 1_000)
        ]
    );
    assert_eq!(hooks.take(), []);
    // Switching to engine mode live: running games start now, candidates
    // are looked for.
    h.advance_to(5_000);
    h.input(Input::GameMode { enabled: true });
    let events = h.events();
    assert!(
        events.contains(&start(GAME, "exe:hades.exe", 5_000)),
        "{events:?}"
    );
    assert!(
        events.contains(&start(GAME, "exe:new.exe", 100)),
        "{events:?}"
    );
    assert_eq!(hooks.take().len(), 1);
    // And back: open game sessions end.
    h.advance_to(9_000);
    h.input(Input::GameMode { enabled: false });
    let mut events = h.events();
    events.sort_by(|a, b| a.2.cmp(&b.2));
    assert_eq!(
        events,
        [
            end(GAME, "exe:hades.exe", 9_000, EndReason::UserEdit),
            end(GAME, "exe:new.exe", 9_000, EndReason::UserEdit)
        ]
    );
}

#[test]
fn answers_confirm_move_or_end_the_provisional_session() {
    // "Yes, a game": the provisional session simply continues.
    let (mut h, hooks) = games_harness(&[]);
    h.spawn(10, "a.exe", None, 100);
    in_game_folder(&h, 10, Some("A"));
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    hooks.take();
    h.advance_to(5_000);
    h.input(Input::GameLink {
        exe_key: "a.exe".into(),
        link: Some(game("exe:a.exe", "A")),
    });
    assert_eq!(h.events(), []);
    assert_eq!(hooks.take(), [], "nothing to reconcile");

    // "Not a game": the open session ends now, then its sessions are
    // reconciled (hidden); no new session.
    let (mut h, hooks) = games_harness(&[]);
    h.spawn(10, "b.exe", None, 100);
    in_game_folder(&h, 10, Some("B"));
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    hooks.take();
    h.advance_to(5_000);
    h.input(Input::GameLink {
        exe_key: "b.exe".into(),
        link: None,
    });
    assert_eq!(
        h.events(),
        [end(GAME, "exe:b.exe", 5_000, EndReason::UserEdit)]
    );
    assert_eq!(hooks.take(), [Hook::Reconcile("b.exe".into())]);
    // The user may be idle in it now: it is no longer a game.
    h.os.0.borrow_mut().last_input = Some(5_000);
    h.advance_to(400_000);
    assert_eq!(h.events(), [end(FG, "b.exe", 5_000, EndReason::Idle)]);

    // "Same as game Y": the session moves to Y.
    let (mut h, hooks) = games_harness(&[]);
    h.spawn(10, "c-dx12.exe", None, 100);
    in_game_folder(&h, 10, Some("C"));
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    hooks.take();
    h.advance_to(5_000);
    h.input(Input::GameLink {
        exe_key: "c-dx12.exe".into(),
        link: Some(game("steam:42", "C")),
    });
    assert_eq!(
        h.events(),
        [
            end(GAME, "exe:c-dx12.exe", 5_000, EndReason::UserEdit),
            start(GAME, "steam:42", 5_000)
        ]
    );
    assert_eq!(hooks.take(), [Hook::Reconcile("c-dx12.exe".into())]);
    h.exit(10, 8_000);
    let events = h.events();
    assert!(
        events.contains(&end(GAME, "steam:42", 8_000, EndReason::Exited)),
        "{events:?}"
    );
}

#[test]
fn marking_a_running_application_as_a_game_starts_its_session_now() {
    let (mut h, _) = games_harness(&[]);
    h.spawn(10, "tool.exe", None, 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    h.advance_to(7_000);
    h.input(Input::GameLink {
        exe_key: "tool.exe".into(),
        link: Some(game("exe:tool.exe", "Tool")),
    });
    assert_eq!(h.events(), [start(GAME, "exe:tool.exe", 7_000)]);
    h.input(Input::GameLink {
        exe_key: "tool.exe".into(),
        link: None,
    });
    assert_eq!(
        h.events(),
        [end(GAME, "exe:tool.exe", 7_000, EndReason::UserEdit)]
    );
}

#[test]
fn full_screen_right_after_alt_tab_does_not_blame_the_next_app() {
    let (mut h, hooks) = games_harness(&[]);
    h.spawn(10, "chat.exe", Some("Chat"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    // A full-screen game was just left: the system-wide state still says
    // exclusive full screen when the chat app comes to the front ...
    h.os.0.borrow_mut().fullscreen = Fullscreen::Exclusive;
    h.focus(1, 1_000);
    // ... and is back to normal a moment later.
    h.advance_to(1_500);
    h.os.0.borrow_mut().fullscreen = Fullscreen::No;
    h.advance_to(100_000);
    assert_eq!(hooks.take(), []);
    // A real full-screen app in front for longer is asked about.
    h.os.0.borrow_mut().fullscreen = Fullscreen::Exclusive;
    h.advance_to(100_000 + 2 * ACTIVE_IDLE_CHECK_MS as i64);
    assert_eq!(hooks.take().len(), 1);
}

// ---------------------------------------------------------------- media (Feature 7a)

/// Records what the tracker reports to media tracking.
#[derive(Clone, Default)]
struct FakePlayerHooks(Arc<std::sync::Mutex<Vec<String>>>);

impl PlayerHooks for FakePlayerHooks {
    fn wants(&self, exe_key: &str) -> bool {
        exe_key == "vlc.exe"
    }
    fn started(&mut self, exe_key: &str, proc: ProcId) {
        self.0
            .lock()
            .unwrap()
            .push(format!("start {exe_key} {} {}", proc.pid, proc.created_ms));
    }
    fn exited(&mut self, proc: ProcId, at_ms: UtcMillis) {
        self.0
            .lock()
            .unwrap()
            .push(format!("exit {} {at_ms}", proc.pid));
    }
}

#[test]
fn player_processes_are_reported_with_their_exact_exit() {
    let mut h = Harness::known(&["vlc.exe"]);
    let hooks = FakePlayerHooks::default();
    h.tracker.set_player_hooks(Box::new(hooks.clone()));
    h.spawn(10, "vlc.exe", Some("VLC"), 500);
    h.spawn(11, "vlc.exe", Some("VLC"), 600);
    h.spawn(20, "other.exe", Some("Other"), 700);
    h.window(2, 20, "W");
    h.tracker.start();
    h.focus(2, 1_000);
    h.exit(11, 2_000);
    h.exit(10, 3_000);
    h.exit(20, 4_000);
    assert_eq!(
        *hooks.0.lock().unwrap(),
        [
            "start vlc.exe 10 500",
            "start vlc.exe 11 600",
            "exit 11 2000",
            "exit 10 3000"
        ],
        "only wanted executables; exits at the exact exit time"
    );
    // Excluding a player while it runs reports it gone.
    h.spawn(12, "vlc.exe", Some("VLC"), 5_000);
    h.window(3, 12, "W");
    h.focus(3, 5_100);
    h.input(Input::SetExcluded {
        key: "vlc.exe".into(),
        excluded: true,
    });
    let log = hooks.0.lock().unwrap().clone();
    assert_eq!(&log[4..], ["start vlc.exe 12 5000", "exit 12 5100"]);
}

#[test]
fn idle_never_cuts_off_an_app_playing_video() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "chrome.exe", Some("Chrome"), 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    h.input(Input::MediaPlaying {
        keys: vec!["chrome.exe".into()],
    });
    h.os.0.borrow_mut().last_input = Some(1_000);
    h.advance_to(2_000_000);
    assert_eq!(h.events(), [], "video plays: never idle");
    // The video stops: the next check ends the span when the video stopped
    // (the time watched without input is kept), not at the last input.
    h.input(Input::MediaPlaying { keys: vec![] });
    h.advance_to(2_040_000);
    assert_eq!(
        h.events(),
        [end(FG, "chrome.exe", 2_000_000, EndReason::Idle)]
    );
    // Video starts again while idle: foreground resumes now, not backdated.
    h.input(Input::MediaPlaying {
        keys: vec!["Chrome.exe".into()],
    });
    assert_eq!(h.events(), [start(FG, "chrome.exe", 2_040_000)]);
}

#[test]
fn idle_after_a_game_is_unmarked_keeps_the_time_played() {
    let (mut h, _) = games_harness(&[("hades.exe", game("exe:hades.exe", "Hades"))]);
    h.spawn(10, "hades.exe", None, 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    h.os.0.borrow_mut().last_input = Some(1_000);
    h.advance_to(1_800_000);
    assert_eq!(h.events(), []);
    // Unmarked while in front: idle applies from now on, never backdated
    // to the last input before the unmark.
    h.input(Input::GameLink {
        exe_key: "hades.exe".into(),
        link: None,
    });
    h.events();
    h.advance_to(1_840_000);
    assert_eq!(
        h.events(),
        [end(FG, "hades.exe", 1_800_000, EndReason::Idle)]
    );
}

#[test]
fn idle_after_full_screen_ends_keeps_the_full_screen_time() {
    let mut h = Harness::new(AppsInit::default());
    h.spawn(10, "slides.exe", None, 100);
    h.window(1, 10, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    {
        let mut s = h.os.0.borrow_mut();
        s.fullscreen = Fullscreen::Presentation;
        s.last_input = Some(1_000);
    }
    h.advance_to(1_801_000);
    assert_eq!(h.events(), [], "presentation: never idle");
    // The presentation ends; the next check ends the span at the last check
    // that saw it (1_801_000), not at the last input (1_000).
    h.os.0.borrow_mut().fullscreen = Fullscreen::No;
    h.advance_to(1_832_000);
    assert_eq!(
        h.events(),
        [end(FG, "slides.exe", 1_801_000, EndReason::Idle)]
    );
}

// ---------------------------------------------------------------- websites

use ActivityKind::WebActive as WEB;

/// A browser in front since 1 000 with website tracking on.
fn browsing(web: WebConfig) -> Harness {
    let mut h = Harness::new(AppsInit {
        web,
        excluded_sites: vec!["hidden.example".into()],
        ..AppsInit::default()
    });
    h.spawn(10, "firefox.exe", Some("Firefox"), 500);
    h.spawn(20, "code.exe", Some("Code"), 600);
    h.window(1, 10, "MozillaWindowClass");
    h.window(2, 20, "W");
    h.tracker.start();
    h.focus(1, 1_000);
    h.events();
    h
}

fn web_on() -> WebConfig {
    WebConfig {
        enabled: true,
        never: vec!["bank.example".into()],
    }
}

impl Harness {
    fn site(&mut self, helper: u32, site: Option<&str>, at: UtcMillis) {
        self.advance_to(at);
        self.input(Input::Site {
            helper,
            browser: "firefox.exe".into(),
            site: site.map(Into::into),
        });
    }
}

#[test]
fn sites_follow_the_tab_and_the_browser_window() {
    let mut h = browsing(web_on());
    h.site(7, Some("a.example"), 2_000);
    h.site(7, Some("a.example"), 2_500);
    h.site(7, Some("b.example"), 3_000);
    assert_eq!(
        h.events(),
        [
            start(WEB, "a.example", 2_000),
            end(WEB, "a.example", 3_000, EndReason::Superseded),
            start(WEB, "b.example", 3_000),
        ]
    );
    let web = h.starts.last().unwrap();
    assert!(web.parent.is_some());
    assert_eq!(
        web.metadata.as_ref().unwrap().get(MetaKey::Browser),
        Some(&MetaValue::Text("firefox.exe".into()))
    );
    // Another program in front, then back to the same tab.
    h.focus(2, 4_000);
    h.focus(1, 5_000);
    let web: Vec<Ev> = h.events().into_iter().filter(|e| e.1 == WEB).collect();
    assert_eq!(
        web,
        [
            end(WEB, "b.example", 4_000, EndReason::Superseded),
            start(WEB, "b.example", 5_000),
        ]
    );
    h.site(7, None, 6_000);
    assert_eq!(
        h.events(),
        [end(WEB, "b.example", 6_000, EndReason::Superseded)]
    );
}

#[test]
fn sites_need_their_browser_in_front() {
    let mut h = browsing(web_on());
    h.focus(2, 2_000);
    h.events();
    h.site(7, Some("a.example"), 3_000);
    assert_eq!(h.events(), []);
    h.input(Input::Site {
        helper: 8,
        browser: "chrome.exe".into(),
        site: Some("c.example".into()),
    });
    h.focus(1, 4_000);
    assert!(h.events().contains(&start(WEB, "a.example", 4_000)));
}

#[test]
fn idle_lock_and_sleep_end_the_site() {
    let mut h = browsing(web_on());
    h.site(7, Some("a.example"), 2_000);
    h.events();
    h.advance_to(3_000);
    h.input(Input::Session(SessionChange::Lock));
    assert_eq!(
        h.events(),
        [
            end(WEB, "a.example", 3_000, EndReason::Lock),
            end(FG, "firefox.exe", 3_000, EndReason::Lock),
        ]
    );
    h.advance_to(4_000);
    h.input(Input::Session(SessionChange::Unlock));
    assert!(h.events().contains(&start(WEB, "a.example", 4_000)));
    h.input(Input::Suspend {
        at_ms: 5_000,
        done: None,
    });
    assert!(
        h.events()
            .contains(&end(WEB, "a.example", 5_000, EndReason::Sleep))
    );

    // Idle is backdated to the last input, for the site as for the browser.
    let mut h = browsing(web_on());
    h.site(7, Some("a.example"), 2_000);
    h.os.0.borrow_mut().last_input = Some(10_000);
    let mut at = 2_000;
    while at < 400_000 {
        at += 20_000;
        h.site(7, Some("a.example"), at);
    }
    let ended = h.events();
    assert!(ended.contains(&end(WEB, "a.example", 10_000, EndReason::Idle)));
    assert_eq!(ended.iter().filter(|e| e.1 == WEB).count(), 2);
}

#[test]
fn unwanted_sites_are_never_recorded() {
    let mut h = browsing(web_on());
    for (i, site) in ["bank.example", "login.bank.example", "hidden.example"]
        .into_iter()
        .enumerate()
    {
        h.site(7, Some(site), 2_000 + i as UtcMillis);
    }
    assert_eq!(h.events(), []);
    h.site(7, Some("a.example"), 3_000);
    h.events();
    h.advance_to(4_000);
    h.input(Input::SetSiteExcluded {
        site: "a.example".into(),
        excluded: true,
    });
    assert_eq!(
        h.events(),
        [end(WEB, "a.example", 4_000, EndReason::UserEdit)]
    );
    h.input(Input::SetSiteExcluded {
        site: "a.example".into(),
        excluded: false,
    });
    assert_eq!(h.events(), [start(WEB, "a.example", 4_000)]);
    // Switched off: ends now, and what was reported is forgotten.
    h.input(Input::Web(WebConfig::default()));
    assert_eq!(
        h.events(),
        [end(WEB, "a.example", 4_000, EndReason::UserEdit)]
    );
    h.site(7, Some("a.example"), 5_000);
    h.input(Input::Web(web_on()));
    assert_eq!(h.events(), []);
}

#[test]
fn a_silent_extension_loses_its_site() {
    let mut h = browsing(web_on());
    h.site(7, Some("a.example"), 2_000);
    h.site(7, Some("a.example"), 22_000);
    h.events();
    h.advance_to(200_000);
    assert_eq!(
        h.events(),
        [end(WEB, "a.example", 22_000, EndReason::Superseded)]
    );
}

#[test]
fn the_profile_whose_site_changed_last_is_in_front() {
    let mut h = browsing(web_on());
    h.site(7, Some("a.example"), 2_000);
    h.site(8, Some("b.example"), 3_000);
    h.site(7, Some("a.example"), 4_000);
    h.site(8, None, 5_000);
    assert_eq!(
        h.events(),
        [
            start(WEB, "a.example", 2_000),
            end(WEB, "a.example", 3_000, EndReason::Superseded),
            start(WEB, "b.example", 3_000),
            end(WEB, "b.example", 5_000, EndReason::Superseded),
            start(WEB, "a.example", 5_000),
        ]
    );
}

#[test]
fn a_page_that_changes_by_itself_while_idle_opens_nothing() {
    let mut h = browsing(web_on());
    h.site(7, Some("a.example"), 2_000);
    h.os.0.borrow_mut().last_input = Some(12_000);
    let mut at = 2_000;
    while at < 302_000 {
        at += 20_000;
        h.site(7, Some("a.example"), at);
    }
    h.site(7, Some("b.example"), 313_000);
    h.advance_to(350_000);
    let web: Vec<Ev> = h.events().into_iter().filter(|e| e.1 == WEB).collect();
    assert_eq!(
        web,
        [
            start(WEB, "a.example", 2_000),
            end(WEB, "a.example", 12_000, EndReason::Idle),
        ]
    );
}
