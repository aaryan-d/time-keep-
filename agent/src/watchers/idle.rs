//! Idle (AFK) watcher: polls GetLastInputInfo + GetTickCount64 every 5 s (AW
//! cadence) and emits `afkstatus` state-transition events to bucket
//! `aw-watcher-afk`. Ported from v1, with the pause gap fixed: while paused we
//! emit nothing (v1's idle watcher ignored pause).
//!
//! idle_ms uses mod-2³² wrap arithmetic with an input-ahead guard. While a status
//! persists we heartbeat (same timestamp, growing duration → merge). On transition
//! we emit a new event whose timestamp is the last-input time (when idle began /
//! when activity resumed), clamped to stay ordered.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

use crate::config::{Config, RuntimeFlags};
use crate::db::RawEvent;
use crate::relay::Sink;
use crate::win32;

const POLL_INTERVAL: Duration = Duration::from_secs(5);
const BUCKET_ID: &str = "aw-watcher-afk";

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

pub fn spawn(sink: Sink, runtime: Arc<RuntimeFlags>, config: Arc<Config>, shutdown: Arc<AtomicBool>) -> JoinHandle<()> {
    tokio::spawn(async move { run(sink, runtime, config, shutdown).await })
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

async fn run(sink: Sink, runtime: Arc<RuntimeFlags>, config: Arc<Config>, shutdown: Arc<AtomicBool>) {
    let mut tick = interval(POLL_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    // Seed state from the current idle reading (clamped against cached events).
    let (mut status, mut status_start) = seed_state(&sink, &config);
    let mut was_paused = runtime.paused();
    if !was_paused {
        send(&sink, status, status_start, 0);
    }

    loop {
        tick.tick().await;

        // Shutdown → exit promptly so main can close the DB.
        if shutdown.load(Ordering::Relaxed) {
            break;
        }

        // Paused → emit nothing (v2 pause is honored here; v1 gap fixed). When
        // the pause lifts we re-seed from the current reading so a long idle
        // gap isn't back-dated onto the pre-pause segment.
        if runtime.paused() {
            was_paused = true;
            continue;
        }
        if was_paused {
            was_paused = false;
            (status, status_start) = seed_state(&sink, &config);
            send(&sink, status, status_start, 0);
            continue;
        }

        let idle_ms = win32::idle_ms();
        // Threshold is read dynamically so config changes apply live.
        let threshold_ms = config.idle_threshold_secs() * 1000;
        let now = win32::now_ms();
        let desired = if idle_ms >= threshold_ms { Status::Idle } else { Status::NotIdle };

        if desired == status {
            // Same status → heartbeat extends the open event.
            let duration_ms = (now - status_start).max(0);
            send(&sink, status, status_start, duration_ms);
        } else {
            // Transition: timestamp = last-input time (idle began / activity
            // resumed), clamped to stay after the previous event's start.
            let transition_ts = now.saturating_sub(idle_ms as i64).max(status_start + 1);
            status = desired;
            status_start = transition_ts;
            send(&sink, status, transition_ts, 0);
        }
    }
}

fn send(sink: &Sink, status: Status, timestamp_ms: i64, duration_ms: i64) {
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
        let (status, ts) = compute_seed(200_000, 180_000, 1_000_000, Some((400_000, 100_000)));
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
}