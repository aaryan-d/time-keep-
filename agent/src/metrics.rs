//! Self-measurement for `/health` (plan §16.6 E4).
//!
//! Two pieces:
//! 1. **Wakeup-proxy counters** — one bump per scheduled work unit (idle check,
//!    window safety poll / fallback poll tick, DB commit, relay POST, pause GET).
//!    Windows has no cheap per-process wakeup counter usable from user mode, so
//!    this instrumented sum is the documented proxy for "wakeups_last_min"
//!    (the battery-relevant metric in §16.1). Exact Cswitch counts would need a
//!    WPR/WPA trace — see `research/agent-efficiency-research.md` §5.
//! 2. **60 s sampler task** — deltas of `GetProcessTimes` (user+kernel) and of
//!    the wakeup counters over each completed minute, published for `/health`
//!    as `cpu_ms_last_min` / `wakeups_last_min`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::win32;

// ---------------------------------------------------------------------------
// Wakeup-proxy counters
// ---------------------------------------------------------------------------

static IDLE_TICKS: AtomicU64 = AtomicU64::new(0); // idle-watcher GetLastInputInfo checks
static WINDOW_SAFETY_TICKS: AtomicU64 = AtomicU64::new(0); // window missed-event backstop polls
static WINDOW_POLL_TICKS: AtomicU64 = AtomicU64::new(0); // window fallback 1 s polling (only when hooks failed)
static DB_COMMITS: AtomicU64 = AtomicU64::new(0); // writer-thread transaction commits
static RELAY_POSTS: AtomicU64 = AtomicU64::new(0); // ingest POST attempts to the server
static PAUSE_REQUESTS: AtomicU64 = AtomicU64::new(0); // pause-poller GETs

pub fn bump_idle_tick() {
    IDLE_TICKS.fetch_add(1, Ordering::Relaxed);
}
pub fn bump_window_safety_tick() {
    WINDOW_SAFETY_TICKS.fetch_add(1, Ordering::Relaxed);
}
pub fn bump_window_poll_tick() {
    WINDOW_POLL_TICKS.fetch_add(1, Ordering::Relaxed);
}
pub fn bump_db_commit() {
    DB_COMMITS.fetch_add(1, Ordering::Relaxed);
}
pub fn bump_relay_post() {
    RELAY_POSTS.fetch_add(1, Ordering::Relaxed);
}
pub fn bump_pause_request() {
    PAUSE_REQUESTS.fetch_add(1, Ordering::Relaxed);
}

/// Sum of all wakeup-proxy counters (monotonic since process start).
pub fn total_wakeups() -> u64 {
    IDLE_TICKS.load(Ordering::Relaxed)
        + WINDOW_SAFETY_TICKS.load(Ordering::Relaxed)
        + WINDOW_POLL_TICKS.load(Ordering::Relaxed)
        + DB_COMMITS.load(Ordering::Relaxed)
        + RELAY_POSTS.load(Ordering::Relaxed)
        + PAUSE_REQUESTS.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Last completed minute (written by the sampler task, read by /health)
// ---------------------------------------------------------------------------

static LAST_CPU_MS: AtomicU64 = AtomicU64::new(0);
static LAST_WAKEUPS: AtomicU64 = AtomicU64::new(0);

pub fn last_cpu_ms() -> u64 {
    LAST_CPU_MS.load(Ordering::Relaxed)
}
pub fn last_wakeups() -> u64 {
    LAST_WAKEUPS.load(Ordering::Relaxed)
}

/// Spawned once by `main`: samples CPU time + wakeup counters every 60 s and
/// publishes the per-minute deltas. The first value lands ~60 s after start.
pub async fn sampler_loop() {
    let mut prev_cpu = win32::process_cpu_total_100ns();
    let mut prev_wakeups = total_wakeups();
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let cpu = win32::process_cpu_total_100ns();
        if let (Some(now), Some(prev)) = (cpu, prev_cpu) {
            // 100 ns units → ms.
            LAST_CPU_MS.store(now.saturating_sub(prev) / 10_000, Ordering::Relaxed);
        }
        let wakeups = total_wakeups();
        LAST_WAKEUPS.store(wakeups.wrapping_sub(prev_wakeups), Ordering::Relaxed);
        prev_cpu = cpu;
        prev_wakeups = wakeups;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_accumulate() {
        let before = total_wakeups();
        bump_idle_tick();
        bump_db_commit();
        bump_relay_post();
        assert_eq!(total_wakeups(), before + 3);
    }

    #[test]
    fn cpu_sample_is_available() {
        assert!(win32::process_cpu_total_100ns().is_some());
    }
}