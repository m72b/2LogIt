# ADR 0003: Windows application tracking

Status: accepted (Feature 3)

## Context

Feature 3 records which applications run and which one the user works in, on Windows, with ~0% idle CPU, no elevation and no personal content (no paths, window titles or command lines). It produces two activity kinds of the Feature 2 model: `app_running` and `app_foreground`; background runtime stays derived.

## Decision

### Architecture

* Provider `windows.apps` (`crates/engine/src/apps/`), registered in the engine's provider registry and emitting through the writer's `EventSink` (never blocks the writer).
* One thread (`2logit-apps`) owns the WinEvent hooks and the tracker state. It sleeps in `MsgWaitForMultipleObjectsEx` with the tracker's next timer as timeout, `INFINITE` when none is needed. Other threads send inputs over a channel and wake it with `PostThreadMessageW`.
* Logic (`tracker.rs`) is separated from Win32 (`os_win.rs`) by the `AppOs` trait and unit-tested against a fake OS.
* Power and session notifications arrive at the engine's existing hidden top-level window (`session_end.rs`), which now also handles `WM_POWERBROADCAST` and `WM_WTSSESSION_CHANGE` (`WTSRegisterSessionNotification`, this session) and forwards them to a handler the engine installs while it runs.

### Detection

* **Foreground**: `SetWinEventHook(WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS)` for `EVENT_SYSTEM_FOREGROUND`, `EVENT_SYSTEM_MINIMIZESTART..MINIMIZEEND` and `EVENT_SYSTEM_DESKTOPSWITCH`, as three separate ranges (the range between them contains high-volume events). Minimize start ends the foreground span of that window (Windows may keep a minimised window as the foreground, or report it as not yet minimised during the animation); minimize end and desktop switches re-read `GetForegroundWindow` (on the secure desktop it is NULL -> no app). Bursts of foreground events in one wake-up are coalesced to the last.
* A window counts only if it is top-level, visible, not minimised and not cloaked (DWM). A window that is **not visible yet or cloaked** is re-checked every 250 ms for up to 3 s: many apps are activated before they are shown and no further foreground event follows (found with Character Map in the real test). If that pending window belongs to the app already in front (same executable), its foreground span continues instead of being split.
* HWND -> `GetWindowThreadProcessId` -> `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE)` -> `GetProcessTimes` + `QueryFullProcessImageNameW` (1,024-character buffer, retried with 32,768 characters on `ERROR_INSUFFICIENT_BUFFER` for long paths). Only processes of the engine's session (`ProcessIdToSessionId`).
* **UWP**: if the foreground process is `ApplicationFrameHost.exe`, the app is the process of a child window from another process (`EnumChildWindows`), preferring the child of class `Windows.UI.Core.CoreWindow` and otherwise the first foreign child; identity is its AppUserModelID (`GetApplicationUserModelId`). If the child is not attached yet, the same short re-check applies.
* **Hidden starts**: a `CreateToolhelp32Snapshot` of processes every 60 s, only while some known executable has no tracked process, matching on the file name it already provides and opening only matches. Chosen over `NtQuerySystemInformation` because it is documented and is built on the same kernel call. The start is the process creation time (exact even if found late).
* **Exits**: `RegisterWaitForSingleObject(WT_EXECUTEONLYONCE)` per watched process (thread-pool wait packets; no thread per process). The callback reads the exact exit time from `GetProcessTimes` and posts it. The context is freed only after a blocking `UnregisterWaitEx(INVALID_HANDLE_VALUE)` on the tracker thread; if that call fails, the context and the process handle are deliberately leaked (logged) because the thread pool may still use them. Wake-ups are posted under a lock that the tracker thread clears (after unregistering every wait) before it exits, so no message can reach a later thread that reused its id. Exit codes are not recorded (no metadata key exists for them).
* All processes of one executable share one `app_running` span (reference count, at most 64 watched per app). When the last watched process exits, a targeted snapshot looks for unwatched processes of the same executable (children started later) before the span ends; recently exited processes are remembered so a process being torn down is not adopted again. If none of the processes found can be watched, the open span still ends (`exited`); the app entry is only dropped when it has no open span. Apps none of whose processes can be watched are looked up again at most every 60 s (not on every foreground change).

### Which processes are applications (hybrid)

* An executable becomes a *known application* once one of its processes owned a qualifying foreground window. Known applications are the `application` subjects in the database (loaded at start-up through the writer), so later runs track them for `app_running` even when they start hidden (tray). Unknown windowless processes are ignored.
* Built-in ignore list (shell and system hosts): `applicationframehost.exe` (unresolved UWP frame), `startmenuexperiencehost.exe`, `shellexperiencehost.exe`, `searchhost.exe`, `searchapp.exe`, `searchui.exe`, `shellhost.exe`, `textinputhost.exe`, `ctfmon.exe`, `dwm.exe`, `csrss.exe`, `winlogon.exe`, `sihost.exe`, `svchost.exe`, `taskhostw.exe`, `runtimebroker.exe`, `backgroundtaskhost.exe`, `dllhost.exe`, `rundll32.exe`, `consent.exe`, `credentialuibroker.exe`, `pickerhost.exe`, `openwith.exe`, `smartscreen.exe`, `2logit-engine.exe`. The lock screen (`lockapp.exe`, `logonui.exe`) ends foreground time with reason `lock`.
* `explorer.exe` counts only for file windows (`CabinetWClass`, `ExploreWClass`); its desktop, taskbar, Alt+Tab, task view and dialogs are the shell ("no app in front").
* The **2LogIt dashboard is tracked like any app**: it is a real application the user spends time in, and the user can exclude it.

**Amended in 0.7.0:** what the tracker finds passes a gate (`apps/gate.rs`) before it is stored, because known names also matched hidden helpers and scripts and filled the database. Stored are: `app_foreground` / `web_active` of at least 5 s; `app_running` only once the application was in front that long during this run, from the process start if it came to the front within 60 s of it, otherwise from that moment; no `app_running` for consoles, script hosts, runtimes and Explorer. Once used, an application counts as running again right after a pause or sleep, until it exits (0.8.0). An end dated back by the idle check can still leave a span under 5 s; that is accepted. A subject is created only with its first stored span. Time of switches under 5 s is no longer part of the totals. Game sessions and player detection are unaffected.

### Identity and names

* Canonical key: lowercase executable file name (`discord.exe`) via `SubjectRef::application`; UWP apps: lowercase AUMID (`microsoft.windowscalculator_8wekyb3d8bbwe!app`). Display name: version resource FileDescription, else ProductName, else the file stem (`GetFileVersionInfoW` / `VerQueryValueW`, cached per image path in memory, at most 512 entries). Allow-listed metadata: `publisher` (CompanyName), `product_version`, and for UWP `app_id` and `exe_name`. Paths are used in memory only; titles and command lines are never read.

### Spans and end reasons

* `app_running`: earliest creation time of the app's processes -> exit of its last process (`exited`). A start is clamped to no earlier than the end of the app's latest local `app_running` span (loaded at start-up, so an engine restart never double counts) and the last resume, **also when that lies after "now"** (the wall clock went backwards): up to 30 s ahead the span starts at that floor (the writer accepts up to 60 s); further ahead it is postponed, the processes stay watched and every snapshot retries until the clock has caught up. Never an overlap.
* `app_foreground`: while the app is in front, the session is unlocked and connected, the machine is awake and the user is not idle. Switching to another app or a minimise ends it with `superseded` at once; exit while in front `exited`. When the shell, the secure desktop (no foreground window) or an invisible window of another app takes the front, the end (at that moment) is **held for 2 s**: if `WTS_SESSION_LOCK` arrives meanwhile the reason becomes `lock` (the switch to the lock/secure desktop often precedes the notification); a disconnect makes it `user_switch`; otherwise it is emitted as `superseded`. A held end is always emitted before any new foreground start, and on suspend, exclusion and provider stop. The lock screen itself (`LockApp.exe`) in front ends foreground time with `lock` directly.
* Span keys are stable per (application, kind) within an engine run; `app_foreground` names the open `app_running` span as its parent.
* Time zone offsets are the current offset, also for backdated starts (a DST change between process creation and detection is off by the DST delta).

### Idle

* `GetLastInputInfo` against `GetTickCount` (wrap-safe). Threshold `[tracking] idle_threshold_secs`, default 300, valid 60..=3600 (invalid -> config falls back to defaults, as for other keys).
* Only while a foreground span is open: check every 30 s; when idle, end it backdated to the last input with `idle`, then check every 5 s; on input a new span starts at the time of that input. A foreground change while idle starts nothing until input. If the user returns and switches apps before the next 5 s check, the switch first re-opens the old app's span from the latest input `GetLastInputInfo` reports (a lower bound: often the switching input itself) and ends it at the switch.
* Full screen (`SHQueryUserNotificationState`, product decision): `QUNS_RUNNING_D3D_FULL_SCREEN` (exclusive full-screen games) and `QUNS_PRESENTATION_MODE` suppress idle completely. `QUNS_BUSY` (any full-screen app, e.g. an F11 browser or a video player) suppresses it only until **2x the idle threshold** without input; after that the user is idle and the span ends, backdated as usual to the last input.
* No timers when no foreground span is open (locked, asleep, shell in front), except the 60 s snapshot while some known app is not running, and the transient 250 ms re-check.

### Sleep, lock, user switch

* Suspend/resume arrive as `WM_POWERBROADCAST` and, additionally, through `RegisterSuspendResumeNotification(DEVICE_NOTIFY_WINDOW_HANDLE)` on the hidden window, so Modern Standby entry/exit is reported where `WM_POWERBROADCAST` alone may not be. **Not verified on real Modern Standby hardware.** Notifications can arrive twice; the engine handles one suspend per sleep and one resume per suspend (an atomic flag), the tracker is idempotent as well.
* `PBT_APMSUSPEND`: the tracker ends every span with `sleep` at that moment and pauses (acknowledged within 800 ms), then the writer closes anything still open (`close_all_open(.., sleep)`, waited for up to 800 ms), inside the ~2 s Windows allows. Process watches stay. `PBT_APMRESUMEAUTOMATIC` / `PBT_APMRESUMESUSPEND` (idempotent): new `app_running` spans for still-running apps start at the resume time (not the creation time), then a snapshot and the current foreground.
* `WTS_SESSION_LOCK` ends foreground time with `lock`; unlock resumes it for the current foreground. Console/remote disconnect -> `user_switch`; connect resumes. Running spans continue. Logoff and shutdown keep the existing end-session path (`shutdown`).

### Exclusions

* `subjects.excluded = true` stops recording that application entirely: its open spans end immediately with **`user_edit`** (a user action, not a replacement by another span, so not `superseded`), its watches are released, it no longer becomes known, and the snapshot skips it. Re-including starts from the moment of the change (nothing is backfilled). History stays in the database and is hidden from totals by `activity_effective`.
* The tracker keeps the exclusion set in memory (loaded at start-up). `set_subject_excluded` runs on the writer and notifies the tracker inside the writer job, right after the update, so database and tracker agree even if the IPC caller times out.

### IPC protocol 3

* `set_subject_excluded{subject_id, excluded}` -> `subject` (the updated `SubjectRecord`), `not_found`.
* `get_settings` -> `settings{idle_threshold_secs, idle_threshold_min_secs, idle_threshold_max_secs}`.
* `set_settings{idle_threshold_secs}` -> `settings`; `bad_request` out of range; `internal` if `config.toml` cannot be written (e.g. the user left it invalid; it is never overwritten). Writes keep unknown keys (comments are lost) and go through the atomic config writer on one settings thread (started on the first change, then blocked in `recv()`), so they are serialised and never run on the IPC thread; the in-memory value is updated under a short lock after the file is written (readers never wait for file I/O), then applied live.
* `EngineApi::command` is the new server hook for write requests; requests and records stay in `twologit_ipc::protocol` / `twologit_core::query`.

## Alternatives considered

* **WMI `Win32_ProcessStartTrace` / ETW kernel process events**: event-driven starts, but both need elevation. Rejected; the foreground hook catches windowed starts immediately and the low-frequency snapshot catches hidden ones.
* **WMI `__InstanceCreationEvent` polling**: polls internally at a similar or higher cost and pulls in COM/WMI.
* **One wait thread with `WaitForMultipleObjects`**: limited to 64 handles; browsers alone exceed that.
* **`EVENT_OBJECT_SHOW` hook** for windows that become visible after activation: delivers every show event system-wide (menus, tooltips) to our process; the bounded 250 ms re-check is cheaper.
* **Exe-name keys for UWP apps**: consistent with the snapshot, but several Store apps share generic executable names; the AUMID is unambiguous. Consequence: UWP apps are only detected through the foreground, never by the snapshot.
* **Polling the foreground window**: wakes constantly; rejected.

## Consequences

* The engine has one more thread (blocked when idle) plus thread-pool waits per watched process.
* Exact start/exit times for processes; foreground time is accurate to the event, idle to the last input.
* Apps sharing an executable name share a subject (by design of the identity).
