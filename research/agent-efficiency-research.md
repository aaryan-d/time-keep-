# Agent Efficiency Research — Rust Windows Activity Collector

Goal: the local agent (foreground app + idle tracking → relay to server) should be
near-zero CPU/RAM when idle and minimal battery drain on a laptop. Research date:
2026-12-15. Source: Win32 docs, Microsoft power guidance, ActivityWatch/ecosystem
implementations (aw-watcher-afk/window, komutracker, tauri-idlemonitor), Rust crates
(windows-sys, wineventhook), StackOverflow/DeepWiki comparisons.

Current state in repo (for context only, no changes made): `agent/src/watchers/window.rs`
polls `GetForegroundWindow` every 1 s; `idle.rs` polls `GetLastInputInfo` every 5 s;
`db.rs` already batches writes (row limit + flush interval). `windows-sys 0.59` is
enabled WITHOUT the `Win32_UI_Accessibility` feature — adding `SetWinEventHook` requires
adding that feature flag.

## 1. Event-driven vs polling for foreground tracking

| | 1 s polling | SetWinEventHook(EVENT_SYSTEM_FOREGROUND) |
|---|---|---|
| CPU when idle | Constant ~0.1–0.5%/s wakeups (timer + syscall + title/proc query) | ~0% — thread blocks in `GetMessage` until an event fires |
| Latency | Up to 1 s | Sub-ms (queued, out-of-context, ordered) |
| Completeness | Misses transient windows shorter than interval | Captures every focus change |
| Complexity | Trivial loop | Needs a dedicated thread pumping messages; callbacks must be fast |

- **Recommendation: event-driven primary, polling fallback.** Register
  `SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, None, cb, 0, 0,
  WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS)`. Out-of-context = no DLL injection,
  callbacks delivered asynchronously via the installing thread's message queue.
- The installing thread MUST run a `GetMessage`/`DispatchMessage` loop; `UnhookWinEvent`
  must happen on that same thread (see `wineventhook` crate pattern).
- Callback discipline: filter to `OBJID_WINDOW`/`CHILDID_SELF`, then **only** `try_send`
  the HWND into a bounded channel and return. All enrichment (title, PID, exe name)
  happens on the worker thread, never in the callback. Slow callbacks can cause Windows
  to silently drop/unhook.
- Debounce churn (~300–500 ms window timer): splash screens / launchers fire rapid
  foreground bursts; settling avoids one "app session" per flash. (SteamlessController
  uses 400 ms; komutracker/aw use 10 s polling instead — debounce is the event-driven
  equivalent of a longer poll.)
- Keep a 1 s polling fallback active in parallel only if hook registration fails
  (`SetWinEventHook` returns NULL); otherwise it's redundant wakeups.
- Battery math: at a human-scale focus-change rate (~1–5 events/min) event-driven costs
  ~0.5 ms per event → <0.01% CPU. A 1 s poll loop wakes the CPU ~1×/s forever — the
  single biggest wakeup source in a background collector.

## 2. Idle detection cadence

- `GetLastInputInfo` + `GetTickCount64` is a cheap in-process syscall (µs); it is the
  standard approach (Teams, ActivityWatch, tauri-idlemonitor). `dwTime` wraps ~49.7 days —
  use `GetTickCount64`/unsigned arithmetic for wrap safety.
- Cadence: **5 s while active** is safe and matches ActivityWatch default (aw-watcher-afk
  `poll_time = 5`). Avoid 100 ms timers (CodeProject-style) — pointless wakeups.
- **Adaptive when idle:** once idle is detected, don't keep polling at 5 s. Poll at
  `min(idle_threshold_secs − elapsed_since_last_input, cap)` or simply stretch to
  threshold/2, snapping back to 5 s on reactivation. Better still: arm a one-shot
  `SetTimer`/tokio deadline for `threshold − elapsed` and re-check only then — zero
  wakeups between checks. (Microsoft timer pattern: restart timer with the remaining
  timeout instead of polling.)
- **Do NOT use low-level hooks** (`WH_KEYBOARD_LL`/`WH_MOUSE_LL`): global hooks are
  heavier, inject into every keystroke, and can be dropped under load. `SetWindowsHookEx`
  global hooks are the wrong tool; `GetLastInputInfo` is the sanctioned API.
- Also handle `WM_POWERBROADCAST` (suspend/resume) and session lock/unlock
  (`WTSRegisterSessionNotificationEx`) via the same message loop — event-driven, zero
  cost, and stops tracking during lock/sleep so idle time isn't misattributed.

## 3. Laptop battery-efficiency techniques (background collector)

Microsoft's power guidance for background apps: don't wake the CPU via timers, don't hold
resources in background. Applied here:

1. **Minimize wakeups** — event-driven focus tracking (blocked in `GetMessage`), one
   adaptive idle timer, no sub-second loops.
2. **Batch writes** — flush local SQLite on interval (30–60 s) or row-count (e.g. 50 ops)
   inside one transaction; never per-event writes. Already partly implemented in `db.rs`.
3. **Batch network** — relay events in batches with heartbeat-style merging (identical
   app/title merges into one segment, like aw `pulsetime`); replay offline queue
   oldest-first when connected. komutracker checkpoints its journal every ~5 min and only
   writes on transitions/clean shutdown — a good model for low write volume.
4. **Adaptive intervals** — stretch polling/deadlines while idle; suspend timers on
   lock/sleep; resume on wake.
5. **State-change-only emission** — write an event only when app/idle state changes, not
   every poll tick.
6. Small footprint keeps the process out of power-plan "high activity" attribution and
   avoids paging.

Ecosystem reference points: ActivityWatch watchers are "a few MB RAM, barely any CPU";
aw-watcher-afk polls 5 s; aw-watcher-window polls ~1 s (polling is the accepted low-cost
baseline); komutracker polls 10 s + 5-min checkpoints. Event-driven foreground tracking
beats all of these on wakeups.

## 4. Memory efficiency

- **Target: ≤ ~20–30 MB working set.** Release build with `opt-level="s"`, `lto`,
  `panic="abort"` (already set in agent/Cargo.toml) helps binary size; RAM is dominated
  by runtime + SQLite cache.
- Fixed-size caches: HWND→(pid, exe-name) map with a small bounded LRU (e.g. 16 entries);
  prepared statements reused per query type in rusqlite (no per-call SQL parsing).
- Bounded ring buffer for pending/unsent events (e.g. 5k events ≈ <1 MB); drop-oldest
  on overflow, never unbounded queues.
- Modest SQLite: `cache_size` ~2–8 MB (default is 2 MB — fine), `journal_mode=WAL`,
  `synchronous=NORMAL` (batched), no ORM, hand-written SQL, single connection.
- tokio: prefer `rt-multi-thread` with 2 workers (or single-thread runtime +
  `spawn_blocking` for Win32 syscalls); don't spawn per-event tasks.

## 5. Measurement plan (Windows)

- **CPU (cheap, in-app):** `GetProcessTimes` (kernel+user, 100 ns units) sampled every
  ~10 s → %CPU over wall time; log it. Also usable from Task Manager (Details tab).
- **RAM:** `GetProcessMemoryInfo` → `WorkingSetSize` / `PeakWorkingSetSize`, logged
  alongside CPU. Task Manager also shows this.
- **Wakeups (the battery-relevant metric):** Windows Performance Recorder + Analyzer:
  `wpr -start power -filemode`, idle 5 min, `wpr -stop trace.etl`, open in WPA,
  Computation → CPU Usage (Precise), filter the agent process, count **Cswitch** (context
  switches/wakes). Target: near-zero Cswitch/sec while idle. "New Thread Stack" reveals
  what woke the thread.
- **Energy attribution:** `powercfg /srumutil` dumps per-app energy (mJ) from the
  Windows Energy Estimation Engine (battery devices only) — A/B the agent on vs off.
- **Battery drain A/B:** run 60–120 min on battery with agent running vs stopped; compare
  discharge rate via WMI `root/wmi BatteryStatus` (or `powercfg /batteryreport`). Note:
  drain differences will be small vs screen/radio; treat CPU% + Cswitch as the primary
  signal, drain as confirmation. Intel Battery Life Diagnostic Tool can flag "excessive
  idle wakes" per process.

## 6. Rust specifics

- `windows-sys` features needed: `Win32_UI_Accessibility` (SetWinEventHook/HWINEVENTHOOK —
  currently missing from agent/Cargo.toml), `Win32_UI_WindowsAndMessaging` (message pump,
  EVENT_SYSTEM_FOREGROUND, WINEVENT_* flags), `Win32_UI_Input_KeyboardAndMouse`
  (GetLastInputInfo), `Win32_System_Threading` (OpenProcess, QueryFullProcessImageNameW),
  `Win32_System_SystemInformation` (GetTickCount64). Callback signature:
  `unsafe extern "system" fn(HWINEVENTHOOK, u32, HWND, i32, i32, u32, u32)`.
- Hook/channel wiring: store the sender in a `thread_local!`/`OnceCell` set at hook
  install (callback has no closure capture); use `try_send` on a bounded channel, drop on
  full (rapid alt-tab bursts shouldn't queue stale work).
- One dedicated OS thread owns hook + message loop; a tokio task consumes the channel and
  does enrichment/writes. Use `spawn_blocking` for `OpenProcess`/`QueryFullProcessImageNameW`
  (they're quick but blocking). `MsgWaitForMultipleObjectsEx` can merge the message wait
  with shutdown signals to avoid extra threads.
- Never busy-loop: tokio `interval` with `MissedTickBehavior::Skip`; adaptive deadlines via
  `sleep_until`/one-shot timers.

## Recommended configuration (summary)

| Aspect | Recommendation |
|---|---|
| Foreground tracking | SetWinEventHook(EVENT_SYSTEM_FOREGROUND, OUTOFCONTEXT\|SKIPOWNPROCESS) on a dedicated message-pump thread; minimal callback → bounded channel; 300–500 ms debounce; 1 s polling fallback only if hook fails |
| Idle detection | GetLastInputInfo, 5 s while active; adaptive deadline (threshold − elapsed) when idle; no LL hooks; lock/suspend events via same message loop |
| Writes | Batch: flush every 30–60 s or N ops in one transaction; state-change-only events; heartbeat merge before relay |
| Network | Batched relay + offline ring-buffer queue replayed oldest-first |
| Memory | ≤30 MB target; bounded LRU + bounded event ring buffer; prepared statements; SQLite cache 2–8 MB, WAL |
| tokio | 2 workers max; spawn_blocking for Win32 process queries; no per-event tasks |
| Verify | GetProcessTimes/GetProcessMemoryInfo logging; WPA `wpr -start power` Cswitch count; powercfg /srumutil A/B; battery discharge A/B |

Expected result: ~0% CPU and near-zero wakeups while idle, ~0.1% CPU during active use,
a few MB RAM, and write volume proportional to state changes rather than poll ticks.