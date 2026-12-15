//! Idle (AFK) watcher (plan §16.3 E2): GetLastInputInfo + GetTickCount64 with
//! **adaptive cadence** and **state-change-only emission**, emitting `afkstatus`
//! transition events to bucket `aw-watcher-afk`.
//!
//! Cadence (pure, unit-tested via `next_wait`):
//! - Active (`idle_ms < threshold`): ~2 s polls (`idle_poll_active_secs`).
//! - Approaching the threshold: one-shot deadline exactly at
//!   `(threshold − elapsed)` so the idle transition is emitted without lag.
//! - Stably idle: stretch to `idle_poll_idle_secs` (~30 s). Accuracy is
//!   unaffected — idle timestamps use `last_input_time`, so detection lag only
//!   delays *emission*, never the recorded time.
//! - Paused or session-suspended (lock/sleep via WM_POWERBROADCAST / WTS):
//!   timers suspend, nothing is emitted, and the open segment is closed with its
//!   exact duration at onset — lock/sleep time is never misattributed as active.
//!   Suspend closes AT the recorded onset timestamp (A3), so detection lag never
//!   credits sleep to the last segment. An already-closed segment is NEVER
//!   re-closed on exit (A2 `open` flag) — that would merge a longer duration and
//!   credit the pause/sleep gap to the last app.
//!
//! Emission: on transition, close the previous segment with its exact duration
//! (same ts + same data → pinned heartbeat-merge extends it) and open the new one
//! at the last-input time (v1 semantics, clamped ordered). While a status persists
//! we emit NOTHING — no per-tick heartbeats; the read side (`api.rs`) derives
//! elapsed time for the latest open segment.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::{Config, RuntimeFlags, suspended_close_end_ms};
use crate::db::RawEvent;
use crate::metrics;
use crate::relay::Sink;
use crate::win32;

const BUCKET_ID: &str = "aw-watcher-afk";
/// Floor for the one-shot deadline so a zero/negative remainder can't spin.
const MIN_WAIT: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Idle,
    NotIdle,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Idle => "idle",
            Status::NotIdle => "not-idle",
        }
    }
}

/// Spawn the idle watcher. `stop_rx` wakes it immediately on graceful shutdown
/// (the adaptive wait can be up to ~30 s, so a flag check alone is too slow).
pub fn spawn(
    sink: Sink,
    runtime: Arc<RuntimeFlags>,
    config: Arc<Config>,
    shutdown: Arc<AtomicBool>,
    stop_rx: mpsc::Receiver<()>,
) -> JoinHandle<()> {
    tokio::spawn(async move { run(sink, runtime, config, shutdown, stop_rx).await })
}

/// Compute the seed (status, timestamp) for a fresh observation boundary.
///
/// Idle events start at the last-input time; not-idle starts "now" (v1). When
/// prior afk events exist in the cache, the seed timestamp is clamped to be
/// AFTER the prior event's end: backdated seeds otherwise carry ms-level jitter
/// across restarts/resumes, which would break heartbeat-merge equality (row
/// spam) and overlap prior intervals (summary double-counting). Pure — tested.
fn compute_seed(idle_ms: u64, threshold_ms: u64, now_ms: i64, prior: Option<(i64, i64)>) -> (Status, i64) {
    let desired = if idle_ms >= threshold_ms { Status::Idle } else { Status::NotIdle };
    let desired_ts = if desired == Status::Idle { now_ms.saturating_sub(idle_ms as i64) } else { now_ms };
    let ts = match prior {
        Some((prior_ts, prior_dur)) => desired_ts.max(prior_ts.saturating_add(prior_dur)),
        None => desired_ts,
    };
    (desired, ts)
}

/// Read the current idle state + last cached afk event and compute the seed.
fn seed_state(sink: &Sink, config: &Config) -> (Status, i64) {
    let idle_ms = win32::idle_ms();
    let threshold_ms = config.idle_threshold_secs() * 1000;
    let now = win32::now_ms();
    let prior = sink
        .last_event(BUCKET_ID)
        .ok()
        .flatten()
        .map(|e| (e.timestamp_ms, e.duration_ms));
    compute_seed(idle_ms, threshold_ms, now, prior)
}

/// Adaptive wait before the next idle check. Pure — unit-tested.
///
/// - `silent` (paused or session-suspended): stretched idle cadence; nothing is
///   emitted meanwhile, so there is no accuracy reason to poll faster.
/// - NotIdle: ~active cadence, but a one-shot exactly at the threshold crossing
///   once within one active tick of it (`threshold − elapsed`) — emission never lags.
/// - Idle (stable): idle cadence (~30 s); on return the transition is caught
///   within that window and timestamped at the last-input time regardless.
fn next_wait(
    idle_ms: u64,
    threshold_ms: u64,
    status: Status,
    silent: bool,
    active_cadence: Duration,
    idle_cadence: Duration,
) -> Duration {
    if silent {
        return idle_cadence;
    }
    match status {
        Status::NotIdle => {
            let remaining = Duration::from_millis(threshold_ms.saturating_sub(idle_ms));
            active_cadence.min(remaining.max(MIN_WAIT))
        }
        Status::Idle => idle_cadence,
    }
}

async fn run(
    sink: Sink,
    runtime: Arc<RuntimeFlags>,
    config: Arc<Config>,
    shutdown: Arc<AtomicBool>,
    mut stop_rx: mpsc::Receiver<()>,
) {
    let active_cadence = Duration::from_secs(config.idle_poll_active_secs);
    let idle_cadence = Duration::from_secs(config.idle_poll_idle_secs);

    // Seed state from the current idle reading (clamped against cached events).
    let (mut status, mut status_start) = seed_state(&sink, &config);
    let mut was_paused = runtime.paused();
    // Mirror BOTH gates at startup: launching while paused/suspended (e.g. a
    // locked session) must not open a segment that would then sit un-closed for
    // up to one idle cadence (~30 s) before the loop notices. The resume paths
    // below re-seed + open when either gate clears.
    let mut was_suspended = runtime.session_suspended();
    // A2: whether a local OPEN segment exists. Pause/suspend onset closes it;
    // the graceful exit must NOT re-close an already-closed one (the pinned
    // heartbeat-merge would extend it by the whole gap).
    let mut open = !was_paused && !was_suspended;
    if open {
        send_open(&sink, status, status_start);
    }

    loop {
        // Adaptive wait: 2 s active → one-shot at the crossing → 30 s stably idle;
        // stretched while paused/suspended.
        let silent = runtime.paused() || runtime.session_suspended();
        let idle_ms = win32::idle_ms();
        let threshold_ms = config.idle_threshold_secs() * 1000;
        let wait = next_wait(idle_ms, threshold_ms, status, silent, active_cadence, idle_cadence);

        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            maybe = stop_rx.recv() => {
                let _ = maybe;
                break; // graceful shutdown — exit promptly so main can close the DB
            }
        }
        metrics::bump_idle_tick();

        if shutdown.load(Ordering::Relaxed) {
            break;
        }

        // Paused → emit nothing. Close the open segment at pause onset (exact end)
        // and re-seed on resume so a long gap isn't back-dated onto prior segments.
        if runtime.paused() {
            if !was_paused {
                if open {
                    close_segment(&sink, status, status_start, win32::now_ms());
                    open = false; // A2: never re-close on exit
                }
                was_paused = true;
            }
            continue;
        }
        if was_paused {
            was_paused = false;
            (status, status_start) = seed_state(&sink, &config);
            send_open(&sink, status, status_start);
            open = true;
            continue;
        }

        // Session locked / system suspended (WM_POWERBROADCAST / WTS via the
        // eventwin message loop) → suspend timers; lock/sleep time is never
        // misattributed as active or idle-observed. Re-seed on resume.
        if runtime.session_suspended() {
            if !was_suspended {
                // A3: close AT the suspend ONSET, not at detection time — the
                // watcher polls (up to one cadence late), and closing at `now`
                // would credit the sleep/lock gap to the last segment.
                let end = suspended_close_end_ms(true, runtime.suspend_onset_ms(), win32::now_ms());
                if open {
                    close_segment(&sink, status, status_start, end);
                    open = false; // A2: never re-close on exit
                }
                was_suspended = true;
            }
            continue;
        }
        if was_suspended {
            was_suspended = false;
            (status, status_start) = seed_state(&sink, &config);
            send_open(&sink, status, status_start);
            open = true;
            continue;
        }

        let idle_ms = win32::idle_ms();
        // Read through the atomic each tick — note (A16): no runtime writer exists
        // today (no PUT /config route), so it is effectively fixed at startup.
        let threshold_ms = config.idle_threshold_secs() * 1000;
        let now = win32::now_ms();
        let desired = if idle_ms >= threshold_ms { Status::Idle } else { Status::NotIdle };

        if desired == status {
            // Stable → emit nothing (state-change-only emission; the read side
            // derives elapsed time for the latest open segment).
        } else {
            // Transition: close the previous segment with its exact duration
            // (it ended at the last-input time — when input stopped, or when the
            // user returned), then open the new one at the last-input time
            // (v1 semantics), clamped to stay ordered.
            let last_input = now.saturating_sub(idle_ms as i64);
            close_segment(&sink, status, status_start, last_input.max(status_start));
            let transition_ts = last_input.max(status_start + 1);
            status = desired;
            status_start = transition_ts;
            send_open(&sink, status, status_start);
        }
    }

    // Graceful exit: close the open segment with its exact duration — but NOT one
    // already closed at pause/suspend onset (A2): re-closing would merge a longer
    // duration and credit the whole gap to the last segment.
    if open {
        close_segment(&sink, status, status_start, win32::now_ms());
    }
}

/// Open a new status segment (duration 0 — the read side derives elapsed time).
fn send_open(sink: &Sink, status: Status, timestamp_ms: i64) {
    let data = json!({ "status": status.as_str() });
    sink.emit(BUCKET_ID, RawEvent { timestamp_ms, duration_ms: 0, data: data.to_string() });
}

/// Close the open segment with its exact duration. Same ts + same data as the
/// open row → the pinned heartbeat-merge extends it instead of inserting.
fn close_segment(sink: &Sink, status: Status, timestamp_ms: i64, end_ms: i64) {
    let duration_ms = (end_ms - timestamp_ms).max(0);
    let data = json!({ "status": status.as_str() });
    sink.emit(BUCKET_ID, RawEvent { timestamp_ms, duration_ms, data: data.to_string() });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_strings_are_pinned() {
        assert_eq!(Status::Idle.as_str(), "idle");
        assert_eq!(Status::NotIdle.as_str(), "not-idle");
    }

    #[test]
    fn seed_backdates_to_last_input_on_fresh_bucket() {
        // Idle for 10 min, threshold 3 min → idle event starts 10 min ago.
        let (status, ts) = compute_seed(600_000, 180_000, 1_000_000, None);
        assert_eq!(status, Status::Idle);
        assert_eq!(ts, 400_000); // now - idle_ms (v1 fresh-start semantics)
    }

    #[test]
    fn seed_not_idle_starts_now_on_fresh_bucket() {
        let (status, ts) = compute_seed(1_000, 180_000, 1_000_000, None);
        assert_eq!(status, Status::NotIdle);
        assert_eq!(ts, 1_000_000);
    }

    #[test]
    fn seed_clamps_to_prior_event_end_no_overlap() {
        // Prior idle event [400_000 .. 900_000]; restart at 1_000_000 still idle
        // with desired_ts = 400_000 (same last input) → clamp to prior end 900_000.
        let (status, ts) = compute_seed(600_000, 180_000, 1_000_000, Some((400_000, 500_000)));
        assert_eq!(status, Status::Idle);
        assert_eq!(ts, 900_000); // prior_ts + prior_dur — strictly after prior, no overlap
    }

    #[test]
    fn seed_keeps_desired_ts_when_after_prior_end() {
        // Prior event ended at 500_000; desired_ts 800_000 > that → use desired.
        let (status, ts) = compute_seed(200_000, 180_000, 1_000_000, Some((500_000, 100_000)));
        assert_eq!(status, Status::Idle);
        assert_eq!(ts, 800_000);
    }

    #[test]
    fn seed_status_change_with_prior_never_overlaps() {
        // Prior idle [400_000..900_000]; now active → not-idle at now=1_000_000.
        let (status, ts) = compute_seed(1_000, 180_000, 1_000_000, Some((400_000, 500_000)));
        assert_eq!(status, Status::NotIdle);
        assert_eq!(ts, 1_000_000); // now > prior end → no clamp needed
    }

    #[test]
    fn seed_clamps_even_when_prior_end_is_in_the_future_by_ms() {
        // Heartbeat overshoot: prior end slightly beyond desired_ts.
        let (status, ts) = compute_seed(600_000, 180_000, 1_000_000, Some((400_000, 600_500)));
        assert_eq!(status, Status::Idle);
        assert_eq!(ts, 1_000_500); // prior end wins (strictly increasing ts)
    }

    // -----------------------------------------------------------------------
    // E2: adaptive cadence (pure state machine — no live timers needed)
    // -----------------------------------------------------------------------

    #[test]
    fn next_wait_active_far_from_threshold_uses_active_cadence() {
        let wait = next_wait(10_000, 180_000, Status::NotIdle, false, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, Duration::from_secs(2));
    }

    #[test]
    fn next_wait_active_near_threshold_oneshots_at_crossing() {
        // 179.5 s idle, threshold 180 s → wake exactly at the crossing (500 ms),
        // not a full 2 s tick later — the idle emission never lags.
        let wait = next_wait(179_500, 180_000, Status::NotIdle, false, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, Duration::from_millis(500));
    }

    #[test]
    fn next_wait_at_or_past_threshold_floors_to_min_wait() {
        // Remainder ≤ 0 (transition pending) → small floor, never zero-spin.
        let wait = next_wait(200_000, 180_000, Status::NotIdle, false, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, MIN_WAIT);
    }

    #[test]
    fn next_wait_stable_idle_stretches_to_idle_cadence() {
        let wait = next_wait(600_000, 180_000, Status::Idle, false, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, Duration::from_secs(30));
    }

    #[test]
    fn next_wait_silent_stretches_even_when_active() {
        // Paused/suspended: timers suspend → idle cadence regardless of status.
        let wait = next_wait(1_000, 180_000, Status::NotIdle, true, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn exit_while_paused_does_not_re_extend_the_closed_segment() {
        // A2: pause onset closes the open segment with its exact duration; exiting
        // while STILL paused must not re-close it — the pinned heartbeat-merge
        // would extend the row by the whole pause gap (pause time credited to the
        // last status segment).
        use crate::db::Db;
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-idle-exit-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = mpsc::channel(1);
        drop(notify_rx); // relay not running; Sink pings are no-ops
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        // Fast cadences so the test notices pause onset quickly (clamps 1..60 / 5..300).
        let mut cfg = crate::config::unit_test_config();
        cfg.idle_poll_active_secs = 1;
        cfg.idle_poll_idle_secs = 5;
        let config = Arc::new(cfg);

        let shutdown = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = mpsc::channel(1);
        let task = tokio::spawn(run(sink.clone(), runtime.clone(), config, shutdown, stop_rx));

        // Wait for the open segment (duration 0); sync() flushes the writer
        // buffer so fire-forget emits are visible immediately.
        let mut waited_ms = 0u32;
        loop {
            db.sync().await.unwrap();
            if db.last_event(BUCKET_ID).unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            waited_ms += 100;
            assert!(waited_ms < 5_000, "open segment never emitted");
        }

        // Pause → the loop closes the open segment within one cadence.
        runtime.set_paused(true);
        let mut closed_dur: Option<i64> = None;
        waited_ms = 0;
        while closed_dur.is_none() && waited_ms < 12_000 {
            db.sync().await.unwrap();
            if let Some(e) = db.last_event(BUCKET_ID).unwrap() {
                if e.duration_ms > 0 {
                    closed_dur = Some(e.duration_ms);
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            waited_ms += 100;
        }
        let closed_dur = closed_dur.expect("pause onset must close the open segment");

        // Stay paused for a beat, then exit gracefully.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = stop_tx.send(()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await.expect("watcher exited promptly");

        // A2: NOT re-closed on exit — still exactly one row, duration unchanged.
        // (A buggy re-close would merge a longer duration onto the same ts+data.)
        db.sync().await.unwrap();
        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1, "exit-while-paused must not emit another close");
        assert_eq!(rows[0].duration_ms, closed_dur);

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }
}