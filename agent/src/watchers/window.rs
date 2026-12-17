//! Window watcher (plan §16.2 E1): **event-driven** foreground capture replacing
//! the v1 1 s poll. A dedicated thread installs WinEvent hooks (see
//! `watchers/eventwin.rs`); this task consumes debounced tokens and emits
//! `currentwindow` events to bucket `aw-watcher-window`.
//!
//! Emission model — **state-change-only, no per-second heartbeats**:
//! - On a real change: close the open segment with its EXACT duration (same
//!   timestamp + same data → the pinned heartbeat-merge extends the existing row
//!   instead of inserting) and open the new one at `duration_ms = 0`.
//! - While unchanged: emit nothing. The read side (`api.rs`) derives elapsed time
//!   for the latest open segment, so `/current` and `/summary` stay as fresh as
//!   v1's heartbeats kept them — without any timer wakeups.
//! - Shell/taskbar/lock-screen windows and NULL foreground (UAC/secure desktop)
//!   close the open segment silently.
//! - Browser foreground (a known browser exe) closes the open segment and emits
//!   NOTHING — unconditionally, regardless of the extension's state: browser
//!   time comes SOLELY from the extension's `aw-watcher-web` events (§18).
//! - Windows shell/system hosts (§21.1 — StartMenuExperienceHost, SearchHost,
//!   Conhost, LockApp, LogonUI, …) are NON-activity: they close the open
//!   segment and emit NOTHING, so boot/lock/Start-menu chrome never becomes a
//!   bogus multi-hour app row.
//! - While paused or session-suspended: emit nothing; the open segment is closed
//!   with its exact duration at onset so pause/lock gaps are never merged into
//!   prior activity nor counted as active time. Suspend closes AT the recorded
//!   onset timestamp (A3) — detection lag never credits sleep to the last app.
//!
//! A slow safety poll (default 20 s, `safety_poll_secs`) re-syncs state as a
//! missed-event backstop. If hook registration fails — OR the hook thread dies
//! unexpectedly mid-run (A10) — the v1-style 1 s polling loop runs instead
//! (same emission semantics), so window capture never stops silently.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

use crate::config::{Config, RuntimeFlags, shutdown_close_end_ms, suspended_close_end_ms};
use crate::db::RawEvent;
use crate::metrics;
use crate::names;
use crate::relay::Sink;
use crate::watchers::eventwin::{self, HookController, HookSignal};
use crate::win32;

/// Fallback polling cadence when WinEventHook registration fails (v1 behavior).
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Debounce for event bursts (splash screens / title churn): settle ~400 ms
/// before evaluating, so a launch flash doesn't become its own app session.
const DEBOUNCE: Duration = Duration::from_millis(400);
const BUCKET_ID: &str = "aw-watcher-window";
const UWP_HOST_EXE: &str = "applicationframehost.exe";
/// Bound on the pid→exe cache (plan §16.5): FIFO-evict oldest on overflow.
const EXE_CACHE_MAX: usize = 256;

/// The open activity segment being tracked locally. `data` is the serialized
/// event payload built once at open time — the closing heartbeat reuses it
/// verbatim so merge equality holds exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CurrentState {
    app: String,
    title: String,
    exe: String,
    start_ms: i64,
    data: String,
}

/// Enriched foreground state read off the async executor (spawn_blocking).
#[derive(Debug, Clone)]
struct WindowSnapshot {
    app: String,
    title: String,
    exe: String,
}

/// Result of one foreground read.
enum ForegroundRead {
    /// NULL foreground (UAC/secure desktop) or shell/taskbar chrome → not activity.
    NoActivity,
    State(WindowSnapshot),
}

/// Spawn the watcher. Returns the task handle + a hook controller: call
/// `request_shutdown()` during graceful shutdown so the hook thread exits and
/// the task finishes promptly (channel close). The controller is harmless if
/// the worker fell back to polling (no thread owns the event then).
///
/// `sys_shutdown_tx` is forwarded to the WinEvent hook thread (§21): it sends on
/// the receiver when the OS delivers WM_ENDSESSION, waking main's graceful
/// shutdown so the open segment closes + flushes before the process is killed.
pub fn spawn(
    sink: Sink,
    runtime: Arc<RuntimeFlags>,
    config: Arc<Config>,
    shutdown: Arc<AtomicBool>,
    sys_shutdown_tx: mpsc::Sender<()>,
) -> (JoinHandle<()>, HookController) {
    let (hook, rx) = eventwin::start(runtime.clone(), sys_shutdown_tx);
    let handle = tokio::spawn(async move {
        run(sink, runtime, config, shutdown, rx).await;
    });
    (handle, hook)
}

async fn run(
    sink: Sink,
    runtime: Arc<RuntimeFlags>,
    config: Arc<Config>,
    shutdown: Arc<AtomicBool>,
    mut rx: tokio::sync::mpsc::Receiver<HookSignal>,
) {
    match rx.recv().await {
        Some(HookSignal::Installed) => {
            println!(
                "[window] event-driven capture active (WinEventHook + {}s safety poll)",
                config.safety_poll_secs
            );
            // A10: an UNEXPECTED hook-thread death mid-run falls back to the 1 s
            // polling loop instead of stopping window capture entirely.
            if event_loop(&sink, runtime.clone(), &config, &shutdown, &mut rx).await {
                polling_loop(sink, runtime, shutdown).await;
            }
        }
        other => {
            // Hook registration failed (or the thread died before reporting):
            // fall back to the v1-style polling loop.
            match other {
                Some(HookSignal::Failed(reason)) => {
                    eprintln!("[window] WinEventHook unavailable ({reason}) — falling back to 1 s polling");
                }
                _ => eprintln!("[window] hook thread gone before reporting — falling back to 1 s polling"),
            }
            polling_loop(sink, runtime, shutdown).await;
        }
    }
}

/// Event-driven path: debounced tokens + slow safety-poll backstop. Returns
/// `true` when the hook stream died UNEXPECTEDLY and the caller must fall back
/// to polling (A10); `false` on graceful shutdown (the open segment is closed).
async fn event_loop(
    sink: &Sink,
    runtime: Arc<RuntimeFlags>,
    config: &Config,
    shutdown: &AtomicBool,
    rx: &mut tokio::sync::mpsc::Receiver<HookSignal>,
) -> bool {
    let cache = Arc::new(Mutex::new(ExeCache::new()));
    let mut current: Option<CurrentState> = None;
    let mut was_paused = false;
    let mut was_suspended = false;

    // Missed-event backstop: re-sync state every safety_poll_secs (default 20 s)
    // even if the hook stream ever stalls — bounded correctness at ~1/30th the
    // wakeup cost of v1's 1 s poll.
    let mut safety = interval(Duration::from_secs(config.safety_poll_secs));
    safety.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            maybe = rx.recv() => match maybe {
                Some(_) => {}
                None => {
                    if shutdown.load(Ordering::Relaxed) {
                        break; // graceful shutdown — expected (main pokes request_shutdown)
                    }
                    // A10: unexpected hook-thread death → close the dangling open
                    // segment and fall back to polling so capture keeps running
                    // instead of stopping silently.
                    eprintln!("[window] hook thread exited unexpectedly — falling back to 1 s polling");
                    if let Some(state) = current.take() {
                        close_segment(&sink, &state);
                    }
                    return true;
                }
            },
            _ = safety.tick() => {
                metrics::bump_window_safety_tick();
                evaluate(sink, &cache, &mut current, &runtime, &mut was_paused, &mut was_suspended).await;
                continue;
            }
        }

        // Debounce: absorb splash/title churn, then evaluate the settled state once.
        tokio::time::sleep(DEBOUNCE).await;
        while rx.try_recv().is_ok() {}
        evaluate(sink, &cache, &mut current, &runtime, &mut was_paused, &mut was_suspended).await;
    }

    // Graceful exit: close the open segment (exact duration; AT the shutdown
    // onset on a system shutdown — §21).
    close_open_on_exit(&sink, &runtime, &mut current);
    false
}

/// Fallback path (hook registration failed): v1-style 1 s polling, same
/// state-change-only emission semantics.
async fn polling_loop(sink: Sink, runtime: Arc<RuntimeFlags>, shutdown: Arc<AtomicBool>) {
    let mut cache = ExeCache::new();
    let mut current: Option<CurrentState> = None;
    let mut was_paused = false;
    let mut was_suspended = false;
    let mut tick = interval(POLL_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tick.tick().await;
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        metrics::bump_window_poll_tick();

        if !gate(&sink, &runtime, &mut current, &mut was_paused, &mut was_suspended) {
            continue;
        }
        // The fallback path keeps v1's inline reads (degraded mode only).
        let read = read_foreground(&mut cache);
        apply_read(&sink, read, &mut current);
    }

    // §21: close the open segment on exit — AT the shutdown onset on a system
    // shutdown (exact duration), now on a plain Ctrl+C / tray-quit exit.
    close_open_on_exit(&sink, &runtime, &mut current);
}

/// Pause/suspend gating shared by both paths. Returns false when the caller must
/// skip this cycle (silent while paused/suspended; open segment closed at onset).
fn gate(
    sink: &Sink,
    runtime: &RuntimeFlags,
    current: &mut Option<CurrentState>,
    was_paused: &mut bool,
    was_suspended: &mut bool,
) -> bool {
    let paused = runtime.paused();
    let suspended = runtime.session_suspended();

    if paused || suspended {
        // Silent while paused/suspended. Close the open segment with its exact
        // duration so pre-pause/pre-lock activity ends precisely and the gap is
        // never counted as active time (read-side open-segment derivation).
        // A3: while suspended, close AT the recorded onset — the safety poll can
        // notice up to `safety_poll_secs` late, and closing at `now` would credit
        // the sleep/lock gap to the last app.
        if let Some(state) = current.take() {
            let end = suspended_close_end_ms(suspended, runtime.suspend_onset_ms(), win32::now_ms());
            close_segment_at(sink, &state, end);
        }
        *was_paused = paused;
        *was_suspended = suspended;
        return false;
    }

    if *was_paused || *was_suspended {
        // Resume: drop the stale segment so the pause/lock gap is not merged into
        // prior activity when tracking resumes.
        *current = None;
        *was_paused = false;
        *was_suspended = false;
    }
    true
}

/// Event-path evaluate: gating + off-executor Win32 enrichment + emit decision.
async fn evaluate(
    sink: &Sink,
    cache: &Arc<Mutex<ExeCache>>,
    current: &mut Option<CurrentState>,
    runtime: &RuntimeFlags,
    was_paused: &mut bool,
    was_suspended: &mut bool,
) {
    if !gate(sink, runtime, current, was_paused, was_suspended) {
        return;
    }

    // All enrichment (pid→exe, titles, UWP child resolution) runs off the async
    // executor via spawn_blocking (research §6).
    let cache_for_task = cache.clone();
    let read = tokio::task::spawn_blocking(move || {
        let mut guard = cache_for_task.lock().unwrap_or_else(|p| p.into_inner());
        read_foreground(&mut guard)
    })
    .await;

    match read {
        Ok(read) => apply_read(sink, read, current),
        Err(_) => {} // runtime shutting down — nothing to do
    }
}

/// Emit decision for one foreground read: unchanged → emit nothing (the open
/// segment's elapsed time is derived read-side); changed → close the old segment
/// with its exact duration and open the new one.
///
/// BROWSER EXES ARE ALWAYS CANCELLED OUT (§18): when the foreground app is a
/// known browser, the open segment closes with its exact duration and NOTHING
/// is emitted — unconditionally, regardless of the extension's state (no
/// freshness-stamp or `extension_seen` gate feeds this decision). Browser time
/// belongs SOLELY to the extension's `aw-watcher-web` events; a generic
/// "Chrome"/"Librewolf" app row is never produced. Non-browser exes are tracked
/// normally.
fn apply_read(sink: &Sink, read: ForegroundRead, current: &mut Option<CurrentState>) {
    let snapshot = match read {
        ForegroundRead::NoActivity => {
            if let Some(state) = current.take() {
                close_segment(sink, &state);
            }
            return;
        }
        ForegroundRead::State(s) => s,
    };

    if names::is_browser_exe(&snapshot.exe) {
        if let Some(prev) = current.take() {
            close_segment(sink, &prev);
        }
        return; // browser time comes solely from the extension's web events
    }

    // §21.1: Windows shell/system hosts (StartMenuExperienceHost, SearchHost,
    // Conhost, LockApp, LogonUI, …) are NON-activity — close the open segment
    // and emit NOTHING, so boot/lock/Start-menu chrome never becomes a bogus
    // multi-hour app row.
    if names::is_shell_system_exe(&snapshot.exe) {
        if let Some(prev) = current.take() {
            close_segment(sink, &prev);
        }
        return;
    }

    let now = win32::now_ms();
    match current.as_ref() {
        Some(prev) if prev.app == snapshot.app && prev.title == snapshot.title && prev.exe == snapshot.exe => {
            // Unchanged → emit nothing (state-change-only emission).
        }
        _ => {
            if let Some(prev) = current.take() {
                close_segment(sink, &prev);
            }
            let data = json!({
                "app": snapshot.app,
                "title": snapshot.title,
                "exe": snapshot.exe,
            })
            .to_string();
            let state = CurrentState {
                app: snapshot.app,
                title: snapshot.title,
                exe: snapshot.exe,
                start_ms: now,
                data,
            };
            send_open(sink, &state);
            *current = Some(state);
        }
    }
}

/// Blocking Win32 read + enrichment (runs inside spawn_blocking / fallback loop).
fn read_foreground(cache: &mut ExeCache) -> ForegroundRead {
    // hwnd == 0 (UAC prompt, secure desktop, lock screen) → non-activity.
    let Some(hwnd) = win32::foreground_window() else {
        return ForegroundRead::NoActivity;
    };

    // Shell/taskbar windows are not app activity.
    if win32::is_shell_window(hwnd) {
        return ForegroundRead::NoActivity;
    }

    let pid = win32::window_pid(hwnd);
    let mut title = win32::window_text(hwnd);

    // Resolve the exe basename (cached per pid to avoid OpenProcess spam).
    let mut exe_base = resolve_exe(pid, cache).unwrap_or_else(|| "unknown".to_string());

    // UWP: ApplicationFrameHost hosts real apps in child windows. Prefer
    // the child's process/title; keep the host when that fails.
    if exe_base.eq_ignore_ascii_case(UWP_HOST_EXE) {
        if let Some(child) = win32::find_uwp_child_window(pid, hwnd) {
            let child_pid = win32::window_pid(child);
            if let Some(child_exe) = resolve_exe(child_pid, cache) {
                exe_base = child_exe;
                let child_title = win32::window_text(child);
                if !child_title.is_empty() {
                    title = child_title;
                }
            }
        }
    }

    ForegroundRead::State(WindowSnapshot {
        app: names::app_from_exe(&exe_base),
        title,
        exe: exe_base,
    })
}

/// Open a new segment (duration 0 — the read side derives elapsed time).
fn send_open(sink: &Sink, state: &CurrentState) {
    sink.emit(
        BUCKET_ID,
        RawEvent {
            timestamp_ms: state.start_ms,
            duration_ms: 0,
            data: state.data.clone(),
        },
    );
}

/// Close the open segment with its EXACT duration (ends now). Same timestamp +
/// same data as the open row → the pinned heartbeat-merge extends it instead of
/// inserting.
fn close_segment(sink: &Sink, state: &CurrentState) {
    close_segment_at(sink, state, win32::now_ms());
}

/// Close the open segment ending at `end_ms` — used for suspend onset (A3), where
/// the end is the recorded onset timestamp rather than the detection-time `now`.
fn close_segment_at(sink: &Sink, state: &CurrentState, end_ms: i64) {
    let duration_ms = (end_ms - state.start_ms).max(0);
    sink.emit(
        BUCKET_ID,
        RawEvent {
            timestamp_ms: state.start_ms,
            duration_ms,
            data: state.data.clone(),
        },
    );
}

/// §21: close the open segment on a graceful exit. On a SYSTEM SHUTDOWN the
/// segment ends AT the recorded shutdown onset (exact duration, never spanning the
/// off period); a plain Ctrl+C / tray-quit exit ends it now. Takes the open state
/// by value (leaves `current` empty) so both the event loop and the polling
/// fallback share one exit path. Pure w.r.t. the runtime flags — unit-tested.
fn close_open_on_exit(sink: &Sink, runtime: &RuntimeFlags, current: &mut Option<CurrentState>) {
    if let Some(state) = current.take() {
        let end = shutdown_close_end_ms(runtime.system_shutdown(), runtime.shutdown_onset_ms(), win32::now_ms());
        close_segment_at(sink, &state, end);
    }
}

// ---------------------------------------------------------------------------
// Bounded pid→exe cache (plan §16.5)
// ---------------------------------------------------------------------------

/// pid → exe basename with a hard cap; FIFO-evicts the oldest entry on overflow.
struct ExeCache {
    map: HashMap<u32, String>,
    order: VecDeque<u32>,
}

impl ExeCache {
    fn new() -> Self {
        Self { map: HashMap::new(), order: VecDeque::new() }
    }

    fn get(&self, pid: u32) -> Option<&String> {
        self.map.get(&pid)
    }

    fn insert(&mut self, pid: u32, name: String) {
        if self.map.contains_key(&pid) {
            return; // keep first-seen position (FIFO order unchanged)
        }
        if self.map.len() >= EXE_CACHE_MAX {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
        self.map.insert(pid, name);
        self.order.push_back(pid);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

/// Resolve pid → exe basename with a bounded cache; None when the process can't
/// be queried (elevated) and nothing is cached.
fn resolve_exe(pid: u32, cache: &mut ExeCache) -> Option<String> {
    if pid == 0 {
        return None;
    }
    if let Some(name) = cache.get(pid) {
        return Some(name.clone());
    }
    let path = win32::process_exe_path(pid)?;
    let base = basename(&path);
    cache.insert(pid, base.clone());
    Some(base)
}

fn basename(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use serde_json::Value;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    #[test]
    fn basename_extracts_last_segment() {
        assert_eq!(basename(r"C:\Program Files\App\app.exe"), "app.exe");
        assert_eq!(basename("/usr/bin/tool"), "tool");
        assert_eq!(basename("plain.exe"), "plain.exe");
    }

    #[test]
    fn resolve_exe_caches_and_handles_pid_zero() {
        let mut cache = ExeCache::new();
        // pid 0 is never resolvable.
        assert!(resolve_exe(0, &mut cache).is_none());
        // A real pid (our own) resolves to a non-empty basename when queryable.
        let pid = std::process::id();
        if let Some(name) = resolve_exe(pid, &mut cache) {
            assert!(!name.is_empty());
            // Second call hits the cache.
            assert_eq!(resolve_exe(pid, &mut cache).as_deref(), Some(name.as_str()));
        }
    }

    #[test]
    fn exe_cache_is_bounded_and_evicts_oldest() {
        let mut cache = ExeCache::new();
        let overflow = EXE_CACHE_MAX as u32 + 10;
        for pid in 1..=overflow {
            cache.insert(pid, format!("app{pid}.exe"));
        }
        assert_eq!(cache.len(), EXE_CACHE_MAX);
        // Oldest entries evicted; newest kept.
        assert!(cache.get(1).is_none());
        assert!(cache.get(10).is_none());
        assert_eq!(cache.get(overflow).map(String::as_str), Some(format!("app{overflow}.exe").as_str()));
        assert_eq!(cache.get(EXE_CACHE_MAX as u32).map(String::as_str), Some(format!("app{}.exe", EXE_CACHE_MAX).as_str()));
    }

    #[test]
    fn reinserting_same_pid_does_not_grow_cache() {
        let mut cache = ExeCache::new();
        cache.insert(7, "a.exe".into());
        cache.insert(7, "b.exe".into()); // ignored — first-seen wins
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(7).map(String::as_str), Some("a.exe"));
    }

    #[tokio::test]
    async fn apply_read_opens_then_closes_segments_with_exact_durations() {
        // Real DB + Sink: verify the close-merge semantics end to end.
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-window-test-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx); // relay not running; Sink pings are no-ops
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        let mut current: Option<CurrentState> = None;
        // Non-browser exes only — browser foregrounds never emit (§18).
        apply_read(&sink, snapshot("Word", "doc1", "winword.exe"), &mut current);
        db.sync().await.unwrap();
        let last = db.last_event(BUCKET_ID).unwrap().expect("open segment emitted");
        assert_eq!(last.duration_ms, 0); // open segment starts at duration 0
        assert_eq!(last.data.get("app").and_then(Value::as_str), Some("Word"));

        // Same state → nothing new emitted (state-change-only).
        tokio::time::sleep(Duration::from_millis(20)).await;
        apply_read(&sink, snapshot("Word", "doc1", "winword.exe"), &mut current);
        db.sync().await.unwrap();
        assert_eq!(db.all_events_in_range(0, i64::MAX).unwrap().len(), 1);

        // Different state → old segment closed with exact duration, new one open.
        tokio::time::sleep(Duration::from_millis(30)).await;
        apply_read(&sink, snapshot("Excel", "sheet", "excel.exe"), &mut current);
        db.sync().await.unwrap();

        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 2);
        let word = rows.iter().find(|r| r.data.get("app").and_then(Value::as_str) == Some("Word")).unwrap();
        assert!(word.duration_ms >= 20, "closed segment should carry its exact duration, got {}", word.duration_ms);
        let excel = rows.iter().find(|r| r.data.get("app").and_then(Value::as_str) == Some("Excel")).unwrap();
        assert_eq!(excel.duration_ms, 0);

        // Drop the Sink FIRST: it holds a Db clone (writer-channel sender);
        // joining the writer thread before that would block forever.
        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    fn snapshot(app: &str, title: &str, exe: &str) -> ForegroundRead {
        ForegroundRead::State(WindowSnapshot {
            app: app.to_string(),
            title: title.to_string(),
            exe: exe.to_string(),
        })
    }

    #[tokio::test]
    async fn suspend_gate_closes_segment_at_onset_not_detection_time() {
        // A3: while suspended, the open segment closes AT the recorded onset —
        // detection lag (the safety poll can notice up to safety_poll_secs late)
        // must not credit sleep/lock time to the last app. Onset backdated 5 s;
        // segment started 10 s ago → duration ≈ 5 s, NOT ≈ 10 s.
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-window-onset-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        // Simulate a suspend that began 5 s ago (test hook backdates the onset).
        runtime.set_session_suspended(true);
        runtime.set_suspend_onset_ms_for_test(win32::now_ms() - 5_000);

        let mut current = Some(CurrentState {
            app: "Word".into(),
            title: "t".into(),
            exe: "winword.exe".into(),
            start_ms: win32::now_ms() - 10_000,
            data: json!({ "app": "Word", "title": "t", "exe": "winword.exe" }).to_string(),
        });
        let mut was_paused = false;
        let mut was_suspended = false;

        // The gate must skip (silent while suspended) and close at the onset.
        assert!(!gate(&sink, &runtime, &mut current, &mut was_paused, &mut was_suspended));
        assert!(current.is_none());
        db.sync().await.unwrap();

        let last = db.last_event(BUCKET_ID).unwrap().expect("segment closed at onset");
        // start → ONSET ≈ 5 s; the 5 s between onset and detection is NOT counted.
        assert!(
            (4_000..=6_000).contains(&last.duration_ms),
            "segment should close at the onset (~5 s), got {} ms",
            last.duration_ms
        );

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    // -----------------------------------------------------------------------
    // §21 shutdown: a simulated WM_ENDSESSION closes the open segment AT the
    // recorded shutdown onset (exact duration) + flushes the queue — so a stale
    // duration-0 open row never survives the shutdown.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn shutdown_exit_closes_open_window_segment_at_onset_not_exit_time() {
        // §21: the system-shutdown flag + recorded onset (what WM_ENDSESSION sets)
        // make the graceful exit close the open window segment AT the onset — exact
        // duration, never spanning the off period. Onset backdated 5 s; the segment
        // opened 10 s ago → duration ≈ 5 s, NOT ≈ 10 s (exit-time would be 10 s).
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-window-shutdown-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        // Simulate a shutdown that began 5 s ago (WM_ENDSESSION effect).
        let now = win32::now_ms();
        runtime.set_system_shutdown();
        runtime.set_shutdown_onset_ms_for_test(now - 5_000);

        let state = CurrentState {
            app: "Word".into(),
            title: "t".into(),
            exe: "winword.exe".into(),
            start_ms: now - 10_000,
            data: json!({ "app": "Word", "title": "t", "exe": "winword.exe" }).to_string(),
        };
        send_open(&sink, &state); // the open row (duration 0)
        let mut current = Some(state);

        // The graceful-exit close must end AT the onset, not at exit time.
        close_open_on_exit(&sink, &runtime, &mut current);
        assert!(current.is_none());
        db.sync().await.unwrap();

        let last = db.last_event(BUCKET_ID).unwrap().expect("segment closed on shutdown");
        // start → ONSET ≈ 5 s; the 5 s between onset and exit are NOT counted.
        assert!(
            (4_000..=6_000).contains(&last.duration_ms),
            "segment should close at shutdown onset (~5 s), got {} ms",
            last.duration_ms
        );
        // The close row is queued for the relay (flushed), not just cached.
        assert!(db.queue_count() >= 1, "close row must be queued (flushed)");

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[tokio::test]
    async fn plain_exit_closes_open_window_segment_at_now() {
        // §21 guard: with NO system-shutdown flag (a plain Ctrl+C / tray-quit
        // graceful exit), the open segment still closes — at `now`, not 0. This
        // confirms shutdown_close_end_ms only special-cases the shutdown path.
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-window-plainexit-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());
        assert!(!runtime.system_shutdown(), "precondition: not a system shutdown");

        let now = win32::now_ms();
        let state = CurrentState {
            app: "Word".into(),
            title: "t".into(),
            exe: "winword.exe".into(),
            start_ms: now - 3_000,
            data: json!({ "app": "Word", "title": "t", "exe": "winword.exe" }).to_string(),
        };
        send_open(&sink, &state);
        let mut current = Some(state);

        close_open_on_exit(&sink, &runtime, &mut current);
        db.sync().await.unwrap();

        let last = db.last_event(BUCKET_ID).unwrap().expect("segment closed on plain exit");
        // Closed at `now` → duration ≈ 3 s (the segment's real age).
        assert!(
            (2_000..=6_000).contains(&last.duration_ms),
            "plain exit should close at now (~3 s), got {} ms",
            last.duration_ms
        );

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    // -----------------------------------------------------------------------
    // §18 browser cancel-out (UNCONDITIONAL — browser time comes solely from
    // the extension's web events; no freshness/seen gate feeds this decision)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn browser_foreground_never_emits_a_row_even_without_extension_seen() {
        // The new invariant: browser foreground emits NO window app row EVER —
        // no extension_seen flag, no 120 s freshness stamp, nothing. The open
        // segment (if any) closes precisely; browser time comes solely from the
        // extension's web events.
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-window-nocancel-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());
        assert!(!runtime.extension_seen(), "test precondition: extension never seen");

        let mut current: Option<CurrentState> = None;
        // Bare browser foreground, no extension state at all → no row, no open segment.
        apply_read(&sink, snapshot("Chrome", "GitHub", "chrome.exe"), &mut current);
        db.sync().await.unwrap();
        assert!(db.last_event(BUCKET_ID).unwrap().is_none(), "browser foreground must never emit");
        assert!(current.is_none());

        // Every known browser exe is suppressed — even a full path.
        for exe in ["msedge.exe", "librewolf.exe", "zen.exe", r"C:\Program Files\Mozilla Firefox\firefox.exe"] {
            apply_read(&sink, snapshot("B", "t", exe), &mut current);
        }
        db.sync().await.unwrap();
        assert!(db.last_event(BUCKET_ID).unwrap().is_none(), "no browser exe may emit a row");

        // App → browser: the app segment closes precisely and no browser row opens.
        apply_read(&sink, snapshot("Word", "doc", "winword.exe"), &mut current);
        tokio::time::sleep(Duration::from_millis(20)).await;
        apply_read(&sink, snapshot("Chrome", "GitHub", "chrome.exe"), &mut current);
        db.sync().await.unwrap();

        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1, "only the closed Word segment exists — no browser row");
        let word = &rows[0];
        assert_eq!(word.data.get("app").and_then(Value::as_str), Some("Word"));
        assert!(word.duration_ms >= 20, "Word segment closed with its exact duration");

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[tokio::test]
    async fn browser_foreground_never_emits_a_row_even_with_extension_seen() {
        // The leave/return scenario still holds (and the seen flag is now purely
        // informational — /health reporting): Word is tracked, the user RETURNS
        // to Librewolf → the Word segment closes and NO browser-app row opens,
        // even though the extension's freshness stamp is stale. Browser time
        // comes solely from the extension's web events.
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-window-seen-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        // First-ever web ingest flips the reporting flag (exactly as api.rs).
        assert!(runtime.note_extension_seen());

        let mut current: Option<CurrentState> = None;
        // User was in Word (non-browser) → normal app segment opens.
        apply_read(&sink, snapshot("Word", "doc", "winword.exe"), &mut current);
        db.sync().await.unwrap();
        assert!(db.last_event(BUCKET_ID).unwrap().is_some());

        // User RETURNS to Librewolf: suppressed unconditionally — no browser-app
        // row, Word closes.
        apply_read(&sink, snapshot("Librewolf", "YouTube", "librewolf.exe"), &mut current);
        db.sync().await.unwrap();

        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1, "no browser-app row on return — only the closed Word segment");
        assert_eq!(rows[0].data.get("app").and_then(Value::as_str), Some("Word"));
        assert!(current.is_none(), "no open browser segment either");

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[tokio::test]
    async fn non_browser_apps_are_tracked_normally_around_browser_time() {
        // Non-browser exes keep the normal open/close/unchanged semantics even
        // while browser foregrounds are ignored: Word opens, stays open across
        // a browser excursion (which emits nothing), then closes on switch.
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-window-cancelclose-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        let mut current: Option<CurrentState> = None;
        apply_read(&sink, snapshot("Word", "doc", "winword.exe"), &mut current);
        tokio::time::sleep(Duration::from_millis(20)).await;
        apply_read(&sink, snapshot("Chrome", "GitHub", "chrome.exe"), &mut current); // cancelled out
        db.sync().await.unwrap();

        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1, "only the Word segment exists — no browser row");
        let word = &rows[0];
        assert_eq!(word.data.get("app").and_then(Value::as_str), Some("Word"));
        assert!(word.duration_ms >= 20, "Word segment closed with its exact duration");

        // Back to a non-browser app → new segment opens.
        apply_read(&sink, snapshot("Excel", "sheet", "excel.exe"), &mut current);
        db.sync().await.unwrap();
        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 2);

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    // -----------------------------------------------------------------------
    // §21.1 shell/system exe cancel-out (NON-activity: close open segment,
    // emit nothing — the bogus "StartMenuExperienceHost 9h" rows never appear)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn shell_system_exe_foreground_never_emits_a_row() {
        // Every shell/system host on the skip list must be treated as
        // non-activity: no window app row is EVER emitted for it.
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-window-shell-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        let mut current: Option<CurrentState> = None;
        for exe in [
            "StartMenuExperienceHost.exe",
            "ShellExperienceHost.exe",
            "SearchHost.exe",
            "StartMenuHost.exe",
            "ShellHost.exe",
            "RuntimeBroker.exe",
            "TextInputHost.exe",
            "SearchProtocolHost.exe",
            "SearchFilterHost.exe",
            "Conhost.exe",
            "LockApp.exe",
            "LogonUI.exe",
        ] {
            apply_read(&sink, snapshot("Shell", "t", exe), &mut current);
        }
        db.sync().await.unwrap();
        assert!(db.last_event(BUCKET_ID).unwrap().is_none(), "shell/system foreground must never emit");
        assert!(current.is_none());

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[tokio::test]
    async fn shell_system_exe_closes_open_segment_without_emitting() {
        // A real app segment is open; a shell/system host takes the foreground →
        // the app segment closes with its exact duration and NO shell row opens
        // (the off/lock/Start-menu gap is never credited to the last app).
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-window-shellclose-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        let mut current: Option<CurrentState> = None;
        apply_read(&sink, snapshot("Word", "doc", "winword.exe"), &mut current);
        tokio::time::sleep(Duration::from_millis(20)).await;
        // Lock screen / Start menu chrome takes over → Word closes, no shell row.
        apply_read(&sink, snapshot("LockApp", "Lock", "LockApp.exe"), &mut current);
        db.sync().await.unwrap();

        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1, "only the closed Word segment exists — no shell/system row");
        let word = &rows[0];
        assert_eq!(word.data.get("app").and_then(Value::as_str), Some("Word"));
        assert!(word.duration_ms >= 20, "Word segment closed with its exact duration");
        assert!(current.is_none(), "no open shell/system segment either");

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }
}