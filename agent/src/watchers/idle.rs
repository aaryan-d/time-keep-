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
//!
//! Media suppression: while `aw-watcher-media` events are fresh (the 120 s
//! [`crate::extension::WEB_ACTIVE_WINDOW_MS`] stamp), NO idle transition is
//! emitted — podcast + no input is podcast time, not idle. The seed reflects the
//! same gate (a watcher started/resumed mid-playback opens not-idle directly),
//! and the adaptive wait is media-aware: instead of the one-shot-at-crossing
//! floor (which would spin at ~20 Hz while the user is idle past the threshold),
//! the loop waits until the stamp can go stale — capped at the idle cadence — so
//! the transition resumes within one cadence of staleness. Timestamps stay
//! last-input-based, so no time is lost either way.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::{Config, RuntimeFlags, shutdown_close_end_ms, suspended_close_end_ms};
use crate::db::RawEvent;
use crate::metrics;
use crate::relay::Sink;
use crate::win32;

const BUCKET_ID: &str = "aw-watcher-afk";
/// Window bucket — the other agent-owned bucket whose open segment §21.2 closes
/// so it never spans an off→on gap.
const BUCKET_WINDOW: &str = "aw-watcher-window";
/// Web bucket — extension-fed, but its open segment is closed by §21.2 too: a
/// browser left open at shutdown would otherwise span the whole off period as
/// "active" web time on the server.
const BUCKET_WEB: &str = "aw-watcher-web";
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
///
/// `media_active`: while media playback is fresh the seed is not-idle EVEN past
/// the threshold — the same suppression the loop applies, so a watcher seeded
/// (or resumed from pause/suspend) mid-playback never opens an idle segment that
/// the very next tick would immediately transition away from.
fn compute_seed(idle_ms: u64, threshold_ms: u64, now_ms: i64, prior: Option<(i64, i64)>, media_active: bool) -> (Status, i64) {
    let desired = if media_active || idle_ms < threshold_ms { Status::NotIdle } else { Status::Idle };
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
    compute_seed(idle_ms, threshold_ms, now, prior, crate::extension::media_active())
}

// ---------------------------------------------------------------------------
// §21.2 — off→on gap recorded as IDLE (shutdown / long absence)
// ---------------------------------------------------------------------------

/// The idle interval recorded for an off→on gap: `[start_ms, end_ms]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GapIdle {
    pub start_ms: i64,
    pub end_ms: i64,
}

/// Pure gap decision (unit-tested). `last_event_ts` is the end of the most
/// recent recorded activity, `now_ms` is startup time. When the gap
/// (`now − last_event_ts`) EXCEEDS the idle threshold, the machine was off/absent
/// for longer than the idle window → record the gap as IDLE:
/// `Some((gap_start, gap_end))` with gap_start = last_event_ts, gap_end = now_ms.
/// A gap at or below the threshold is continuous activity → `None`.
pub fn gap_idle_window(last_event_ts: i64, now_ms: i64, threshold_ms: i64) -> Option<(i64, i64)> {
    let gap_ms = now_ms.saturating_sub(last_event_ts);
    if gap_ms > threshold_ms {
        Some((last_event_ts, now_ms))
    } else {
        None
    }
}

/// Pure close decision (unit-tested). Duration to CLOSE an open (duration-0)
/// segment so it ends at `close_at` without spanning the off period:
/// `Some(dur)` when the segment is open and `close_at` is strictly after its
/// start; `None` when it is already closed (duration > 0) or `close_at` is not
/// after the start (an open segment that IS the most recent activity cannot gain
/// duration — it stays open and the gap-idle event covers from its start).
pub fn close_open_segment_duration(start_ms: i64, duration_ms: i64, close_at: i64) -> Option<i64> {
    if duration_ms == 0 && close_at > start_ms {
        Some(close_at - start_ms)
    } else {
        None
    }
}

/// §21.2: reconcile an off→on gap at agent startup.
///
/// When the gap between the last recorded activity and now exceeds the idle
/// threshold, the machine was off/absent for that span. This function:
///  1. closes any OPEN segment in the window / afk / web buckets so it ends at
///     the gap start (it never spans the off period), and
///  2. emits a closed IDLE event covering `[gap_start, gap_end]` so the in-between
///     time is recorded as idle on the server (not active, not a mystery gap).
///
/// `main.rs` calls this BEFORE spawning the watchers, so the idle watcher seeds
/// from the cached events afterwards: its `prior` clamp lands exactly at the
/// gap-idle event's end and the gap is never double-counted.
///
/// Returns `Some(GapIdle)` when a gap was recorded; `None` when the cache is
/// empty (first run) or the gap is at/below the threshold (continuous activity).
pub async fn reconcile_startup_gap(sink: &Sink, config: &Config) -> Option<GapIdle> {
    let now_ms = win32::now_ms();
    let last_event_ts = sink.last_activity_end_ms().ok().flatten()?;
    let threshold_ms = (config.idle_threshold_secs() * 1000) as i64;
    let (gap_start, gap_end) = gap_idle_window(last_event_ts, now_ms, threshold_ms)?;

    // 1. Close open segments in every bucket so none spans the off period
    //    (window + afk are agent-owned; web is extension-fed but its open
    //    segment must not span the gap either).
    for bucket in [BUCKET_WINDOW, BUCKET_ID, BUCKET_WEB] {
        if let Ok(Some(last)) = sink.last_event(bucket) {
            if let Some(dur) = close_open_segment_duration(last.timestamp_ms, last.duration_ms, gap_start) {
                let close = RawEvent {
                    timestamp_ms: last.timestamp_ms,
                    duration_ms: dur,
                    // Same ts + canonically-equal data as the open row → the
                    // heartbeat merge EXTENDS it to `dur` instead of inserting.
                    data: last.data.to_string(),
                };
                let _ = sink.emit_batch(bucket, vec![close]).await;
            }
        }
    }

    // 2. Emit the gap-idle event covering [gap_start, gap_end].
    let gap_idle = RawEvent {
        timestamp_ms: gap_start,
        duration_ms: gap_end - gap_start,
        data: json!({ "status": Status::Idle.as_str() }).to_string(),
    };
    let _ = sink.emit_batch(BUCKET_ID, vec![gap_idle]).await;

    Some(GapIdle { start_ms: gap_start, end_ms: gap_end })
}

/// Adaptive wait before the next idle check. Pure — unit-tested.
///
/// - `silent` (paused or session-suspended): stretched idle cadence; nothing is
///   emitted meanwhile, so there is no accuracy reason to poll faster.
/// - `media` (playback stamp fresh): idle transitions are SUPPRESSED, so the
///   one-shot-at-crossing branch below would floor to [`MIN_WAIT`] (~20 Hz
///   busy-spin) while the user is idle past the threshold. Instead the loop
///   waits until the stamp can go stale — capped at the idle cadence — and the
///   transition resumes within one cadence of staleness (timestamps stay
///   last-input-based, so no time is lost). `media_remaining` is
///   [`crate::extension::media_stale_in_ms`] as a duration.
/// - NotIdle: ~active cadence, but a one-shot exactly at the threshold crossing
///   once within one active tick of it (`threshold − elapsed`) — emission never lags.
/// - Idle (stable): idle cadence (~30 s); on return the transition is caught
///   within that window and timestamped at the last-input time regardless.
fn next_wait(
    idle_ms: u64,
    threshold_ms: u64,
    status: Status,
    silent: bool,
    media: bool,
    media_remaining: Duration,
    active_cadence: Duration,
    idle_cadence: Duration,
) -> Duration {
    if silent {
        return idle_cadence;
    }
    if media {
        // Media-aware branch: never the MIN_WAIT one-shot floor while playback
        // is fresh — that would spin at ~20 Hz once the user is idle past the
        // threshold. Wake at staleness (or the idle cadence, whichever comes
        // first); heartbeats keep refreshing the stamp mid-playback.
        return media_remaining.min(idle_cadence).max(MIN_WAIT);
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
        // stretched while paused/suspended; media-aware while playback is fresh
        // (no MIN_WAIT spin — see next_wait).
        let silent = runtime.paused() || runtime.session_suspended();
        let idle_ms = win32::idle_ms();
        let threshold_ms = config.idle_threshold_secs() * 1000;
        let media = crate::extension::media_active();
        let media_remaining = Duration::from_millis(crate::extension::media_stale_in_ms() as u64);
        let wait = next_wait(idle_ms, threshold_ms, status, silent, media, media_remaining, active_cadence, idle_cadence);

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
        // Media suppression (re-read after the wait — playback may have started
        // or gone stale during it): while the stamp is fresh, force not-idle.
        // The idle watcher must NOT emit idle transitions while media plays
        // (podcast + no input = podcast time, not idle). When media goes stale
        // and input has been absent past the threshold, the normal idle
        // transition fires on this tick — timestamps stay last-input-based
        // (`last_input` below), so no time is lost while suppression held.
        let desired = if crate::extension::media_active() || idle_ms < threshold_ms {
            Status::NotIdle
        } else {
            Status::Idle
        };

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
    // duration and credit the whole gap to the last segment. On a system shutdown
    // (§21) the segment ends AT the recorded shutdown onset (exact duration, never
    // spanning the off period); a plain Ctrl+C / tray-quit exit ends it now.
    if open {
        let end = shutdown_close_end_ms(runtime.system_shutdown(), runtime.shutdown_onset_ms(), win32::now_ms());
        close_segment(&sink, status, status_start, end);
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
        let (status, ts) = compute_seed(600_000, 180_000, 1_000_000, None, false);
        assert_eq!(status, Status::Idle);
        assert_eq!(ts, 400_000); // now - idle_ms (v1 fresh-start semantics)
    }

    #[test]
    fn seed_not_idle_starts_now_on_fresh_bucket() {
        let (status, ts) = compute_seed(1_000, 180_000, 1_000_000, None, false);
        assert_eq!(status, Status::NotIdle);
        assert_eq!(ts, 1_000_000);
    }

    #[test]
    fn seed_media_active_forces_not_idle_even_past_threshold() {
        // Media playback suppresses idle: even idle 10 min past a 3 min
        // threshold, a fresh media stamp seeds not-idle (starts "now", like the
        // natural not-idle seed).
        let (status, ts) = compute_seed(600_000, 180_000, 1_000_000, None, true);
        assert_eq!(status, Status::NotIdle);
        assert_eq!(ts, 1_000_000);
        // Prior clamp still applies with media active.
        let (status, ts) = compute_seed(600_000, 180_000, 1_000_000, Some((400_000, 900_000)), true);
        assert_eq!(status, Status::NotIdle);
        assert_eq!(ts, 1_300_000); // prior end wins
    }

    #[test]
    fn seed_clamps_to_prior_event_end_no_overlap() {
        // Prior idle event [400_000 .. 900_000]; restart at 1_000_000 still idle
        // with desired_ts = 400_000 (same last input) → clamp to prior end 900_000.
        let (status, ts) = compute_seed(600_000, 180_000, 1_000_000, Some((400_000, 500_000)), false);
        assert_eq!(status, Status::Idle);
        assert_eq!(ts, 900_000); // prior_ts + prior_dur — strictly after prior, no overlap
    }

    #[test]
    fn seed_keeps_desired_ts_when_after_prior_end() {
        // Prior event ended at 500_000; desired_ts 800_000 > that → use desired.
        let (status, ts) = compute_seed(200_000, 180_000, 1_000_000, Some((500_000, 100_000)), false);
        assert_eq!(status, Status::Idle);
        assert_eq!(ts, 800_000);
    }

    #[test]
    fn seed_status_change_with_prior_never_overlaps() {
        // Prior idle [400_000..900_000]; now active → not-idle at now=1_000_000.
        let (status, ts) = compute_seed(1_000, 180_000, 1_000_000, Some((400_000, 500_000)), false);
        assert_eq!(status, Status::NotIdle);
        assert_eq!(ts, 1_000_000); // now > prior end → no clamp needed
    }

    #[test]
    fn seed_clamps_even_when_prior_end_is_in_the_future_by_ms() {
        // Heartbeat overshoot: prior end slightly beyond desired_ts.
        let (status, ts) = compute_seed(600_000, 180_000, 1_000_000, Some((400_000, 600_500)), false);
        assert_eq!(status, Status::Idle);
        assert_eq!(ts, 1_000_500); // prior end wins (strictly increasing ts)
    }

    // -----------------------------------------------------------------------
    // §21.2 — off→on gap recorded as IDLE (pure decision functions)
    // -----------------------------------------------------------------------

    #[test]
    fn gap_idle_only_when_gap_exceeds_threshold() {
        const THRESHOLD: i64 = 180_000; // 3 min
        // Gap well over the threshold → idle window [last_event_ts, now].
        assert_eq!(gap_idle_window(1_000_000, 1_000_000 + 10 * THRESHOLD, THRESHOLD), Some((1_000_000, 1_000_000 + 10 * THRESHOLD)));
        // Gap exactly at the threshold → continuous activity (no idle).
        assert_eq!(gap_idle_window(1_000_000, 1_000_000 + THRESHOLD, THRESHOLD), None);
        // Gap just over the threshold → idle.
        assert_eq!(gap_idle_window(1_000_000, 1_000_000 + THRESHOLD + 1, THRESHOLD), Some((1_000_000, 1_000_000 + THRESHOLD + 1)));
        // Tiny gap (quick restart) → no idle.
        assert_eq!(gap_idle_window(1_000_000, 1_005_000, THRESHOLD), None);
    }

    #[test]
    fn close_open_segment_only_closes_open_segments_with_positive_gain() {
        // Open segment (duration 0) closed later → positive duration.
        assert_eq!(close_open_segment_duration(1_000, 0, 5_000), Some(4_000));
        // Already-closed segment → never re-closed.
        assert_eq!(close_open_segment_duration(1_000, 900, 5_000), None);
        // Close point at or before the start → no gain (segment stays open; the
        // gap-idle event covers from its start).
        assert_eq!(close_open_segment_duration(5_000, 0, 5_000), None);
        assert_eq!(close_open_segment_duration(5_000, 0, 1_000), None);
    }

    #[tokio::test]
    async fn startup_gap_records_idle_and_closes_open_segments() {
        // §21.2 end-to-end: an open window segment from before a long off period
        // is CLOSED at the gap start (never spanning the gap), and the gap itself
        // is recorded as an IDLE event covering [gap_start, now].
        use crate::db::Db;
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-idle-gap-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());
        let config = crate::config::unit_test_config(); // idle threshold 180 s

        const HOUR: i64 = 3_600_000;
        let t0 = win32::now_ms();
        // Last app before shutdown: an OPEN window segment 10 h ago (duration 0).
        db.record(
            BUCKET_WINDOW,
            vec![RawEvent {
                timestamp_ms: t0 - 10 * HOUR,
                duration_ms: 0,
                data: r#"{"app":"Word","title":"doc","exe":"winword.exe"}"#.to_string(),
            }],
        )
        .await
        .unwrap();
        // A later closed afk event pins last_event_ts at t0 - 4 h.
        db.record(
            BUCKET_ID,
            vec![RawEvent {
                timestamp_ms: t0 - 5 * HOUR,
                duration_ms: HOUR,
                data: r#"{"status":"not-idle"}"#.to_string(),
            }],
        )
        .await
        .unwrap();

        let gap = reconcile_startup_gap(&sink, &config).await.expect("a gap should be recorded");

        // The gap-idle covers [t0-4h, ~t0]: ~4 h of idle, status "idle".
        assert!(gap.end_ms - gap.start_ms >= 4 * HOUR - 5_000, "gap span ≈ 4 h");
        db.sync().await.unwrap();
        let afk_last = db.last_event(BUCKET_ID).unwrap().unwrap();
        assert_eq!(afk_last.data.get("status").and_then(|v| v.as_str()), Some("idle"));
        assert!(afk_last.duration_ms >= 4 * HOUR - 5_000, "gap-idle duration ≈ 4 h, got {}", afk_last.duration_ms);

        // The open window segment is CLOSED at the gap start (~6 h) — it no
        // longer spans the off period.
        let win_last = db.last_event(BUCKET_WINDOW).unwrap().unwrap();
        assert!(win_last.duration_ms > 0, "open window segment must be closed");
        assert!(
            (6 * HOUR - 5_000..=6 * HOUR + 5_000).contains(&win_last.duration_ms),
            "window segment closed at gap start (~6 h), got {}",
            win_last.duration_ms
        );

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[tokio::test]
    async fn startup_gap_closes_open_web_segment_too() {
        // §21.2: an OPEN web segment (browser left open at shutdown) must not
        // span the off period either — it is closed at the gap start exactly
        // like the window/afk segments.
        use crate::db::Db;
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-idle-webgap-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());
        let config = crate::config::unit_test_config(); // idle threshold 180 s

        const HOUR: i64 = 3_600_000;
        let t0 = win32::now_ms();
        // Last recorded activity: an afk not-idle segment ending 4 h ago (closed).
        db.record(
            BUCKET_ID,
            vec![RawEvent {
                timestamp_ms: t0 - 5 * HOUR,
                duration_ms: HOUR,
                data: r#"{"status":"not-idle"}"#.to_string(),
            }],
        )
        .await
        .unwrap();
        // An OPEN web segment from 6 h ago (browser still open at shutdown).
        db.record(
            BUCKET_WEB,
            vec![RawEvent {
                timestamp_ms: t0 - 6 * HOUR,
                duration_ms: 0,
                data: r#"{"url":"https://youtube.com/watch","domain":"youtube.com"}"#.to_string(),
            }],
        )
        .await
        .unwrap();

        let gap = reconcile_startup_gap(&sink, &config).await.expect("a gap should be recorded");
        // gap_start = last activity end = t0 - 4 h.
        assert!((gap.start_ms - (t0 - 4 * HOUR)).abs() < 5_000, "gap starts at last activity end");

        db.sync().await.unwrap();
        let web_last = db.last_event(BUCKET_WEB).unwrap().expect("web row present");
        assert!(web_last.duration_ms > 0, "open web segment must be closed, not left duration-0");
        // Closed at gap start (t0 - 4 h): duration ≈ 2 h (from t0 - 6 h).
        assert!(
            (2 * HOUR - 5_000..=2 * HOUR + 5_000).contains(&web_last.duration_ms),
            "web segment closed at gap start (~2 h), got {}",
            web_last.duration_ms
        );

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[tokio::test]
    async fn startup_gap_survives_cache_purge_via_forward_queue() {
        // §21.2 robustness: the events ring is purged after the retention
        // window, but the forward queue is NEVER purged. When the ring is gone
        // (agent offline longer than the retention window) the gap detection
        // must still see the last recorded activity via the queue and record
        // the gap as idle.
        use crate::db::Db;
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-idle-queuegap-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());
        let config = crate::config::unit_test_config();

        const HOUR: i64 = 3_600_000;
        let t0 = win32::now_ms();
        // A closed afk event 4 h ago (lands in BOTH the ring and the queue).
        db.record(
            BUCKET_ID,
            vec![RawEvent {
                timestamp_ms: t0 - 5 * HOUR,
                duration_ms: HOUR,
                data: r#"{"status":"not-idle"}"#.to_string(),
            }],
        )
        .await
        .unwrap();
        // Simulate the retention purge wiping the ring (queue untouched).
        let purged = db.purge(t0).await.unwrap();
        assert_eq!(purged, 1, "the ring row should be purged");
        assert_eq!(db.queue_count(), 1, "the queue must survive the purge");
        assert!(db.last_event(BUCKET_ID).unwrap().is_none(), "ring is empty");

        // Gap detection must still find the last activity via the queue.
        let gap = reconcile_startup_gap(&sink, &config).await.expect("gap detected via forward queue");
        assert!((gap.start_ms - (t0 - 4 * HOUR)).abs() < 5_000, "gap starts at queued last-activity end");

        db.sync().await.unwrap();
        let afk_last = db.last_event(BUCKET_ID).unwrap().expect("gap-idle recorded");
        assert_eq!(afk_last.data.get("status").and_then(|v| v.as_str()), Some("idle"));
        assert!(afk_last.duration_ms >= 4 * HOUR - 5_000, "gap-idle spans ~4 h, got {}", afk_last.duration_ms);

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn gap_idle_merges_with_ongoing_idle_without_double_count() {
        // §21.4: after the gap-idle is recorded, the idle watcher seeds from it
        // (its `prior` clamp). Two cases must both avoid overlap / double-count:
        const THRESHOLD: i64 = 180_000; // 3 min
        let gap_start = 1_000_000;
        let gap_dur = 10 * THRESHOLD;
        let gap_end = gap_start + gap_dur;
        let prior = Some((gap_start, gap_dur)); // the gap-idle event (ts, dur)

        // (a) User STILL idle after the gap → the ongoing idle segment starts at
        // the gap-idle end (idle time is continuous, never backdated into the gap).
        let now = gap_end + 1_000;
        let (status, ts) = compute_seed(500_000, THRESHOLD as u64, now, prior, false);
        assert_eq!(status, Status::Idle);
        assert!(ts >= gap_end, "ongoing idle must start at/after the gap-idle end, got {ts}");

        // (b) User is ACTIVE after the gap → not-idle starts at `now` (after the
        // gap-idle), so the gap stays idle and the active time is not merged in.
        let (status, ts) = compute_seed(1_000, THRESHOLD as u64, now, prior, false);
        assert_eq!(status, Status::NotIdle);
        assert!(ts >= gap_end, "not-idle must start at/after the gap-idle end, got {ts}");
    }

    #[tokio::test]
    async fn no_gap_action_for_small_gaps_or_empty_cache() {
        // §21.2: a quick restart (gap ≤ threshold) and an empty cache (first run)
        // must NOT emit a gap-idle event.
        use crate::db::Db;
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-idle-nogap-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());
        let config = crate::config::unit_test_config();

        // Empty cache → no reconciliation.
        assert!(reconcile_startup_gap(&sink, &config).await.is_none());

        // Recent activity (gap ~0) → no reconciliation.
        let now = win32::now_ms();
        db.record(
            BUCKET_WINDOW,
            vec![RawEvent { timestamp_ms: now, duration_ms: 0, data: r#"{"app":"Word"}"#.to_string() }],
        )
        .await
        .unwrap();
        assert!(reconcile_startup_gap(&sink, &config).await.is_none());
        db.sync().await.unwrap();
        // Only the seeded row exists — no gap-idle was emitted.
        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1);

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    // -----------------------------------------------------------------------
    // E2: adaptive cadence (pure state machine — no live timers needed)
    // -----------------------------------------------------------------------

    #[test]
    fn next_wait_active_far_from_threshold_uses_active_cadence() {
        let wait = next_wait(10_000, 180_000, Status::NotIdle, false, false, Duration::ZERO, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, Duration::from_secs(2));
    }

    #[test]
    fn next_wait_active_near_threshold_oneshots_at_crossing() {
        // 179.5 s idle, threshold 180 s → wake exactly at the crossing (500 ms),
        // not a full 2 s tick later — the idle emission never lags.
        let wait = next_wait(179_500, 180_000, Status::NotIdle, false, false, Duration::ZERO, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, Duration::from_millis(500));
    }

    #[test]
    fn next_wait_at_or_past_threshold_floors_to_min_wait() {
        // Remainder ≤ 0 (transition pending) → small floor, never zero-spin.
        let wait = next_wait(200_000, 180_000, Status::NotIdle, false, false, Duration::ZERO, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, MIN_WAIT);
    }

    #[test]
    fn next_wait_stable_idle_stretches_to_idle_cadence() {
        let wait = next_wait(600_000, 180_000, Status::Idle, false, false, Duration::ZERO, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, Duration::from_secs(30));
    }

    #[test]
    fn next_wait_silent_stretches_even_when_active() {
        // Paused/suspended: timers suspend → idle cadence regardless of status.
        let wait = next_wait(1_000, 180_000, Status::NotIdle, true, false, Duration::ZERO, Duration::from_secs(2), Duration::from_secs(30));
        assert_eq!(wait, Duration::from_secs(30));
    }

    #[test]
    fn next_wait_media_fresh_never_floors_to_min_wait_spin() {
        // The busy-spin guard: user idle 10 min past a 3 min threshold WITH a
        // fresh media stamp → the natural NotIdle branch would floor to MIN_WAIT
        // (~20 Hz). The media branch waits for staleness instead (capped at the
        // idle cadence) — never the spin floor.
        let wait = next_wait(
            600_000,
            180_000,
            Status::NotIdle,
            false,
            true,
            Duration::from_secs(60),
            Duration::from_secs(2),
            Duration::from_secs(30),
        );
        assert_eq!(wait, Duration::from_secs(30), "capped at the idle cadence, not MIN_WAIT");
        assert!(wait > MIN_WAIT);
    }

    #[test]
    fn next_wait_media_fresh_wakes_at_staleness_when_sooner_than_cadence() {
        // Stamp about to go stale (5 s) and the idle cadence is 30 s → wake at
        // staleness, so the transition resumes within seconds, not a full cadence.
        let wait = next_wait(
            600_000,
            180_000,
            Status::NotIdle,
            false,
            true,
            Duration::from_secs(5),
            Duration::from_secs(2),
            Duration::from_secs(30),
        );
        assert_eq!(wait, Duration::from_secs(5));
    }

    #[test]
    fn next_wait_media_fresh_exhausted_remainder_floors_to_min_wait() {
        // Boundary: media_active() still true but the window is exactly spent →
        // one MIN_WAIT tick to re-evaluate, then the stale path takes over.
        let wait = next_wait(
            600_000,
            180_000,
            Status::NotIdle,
            false,
            true,
            Duration::ZERO,
            Duration::from_secs(2),
            Duration::from_secs(30),
        );
        assert_eq!(wait, MIN_WAIT);
    }

    #[test]
    fn next_wait_silent_wins_over_media() {
        // Paused/suspended suspend the timers regardless of media freshness.
        let wait = next_wait(
            600_000,
            180_000,
            Status::NotIdle,
            true,
            true,
            Duration::from_secs(60),
            Duration::from_secs(2),
            Duration::from_secs(30),
        );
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

    // -----------------------------------------------------------------------
    // Media suppression: no idle transition while the aw-watcher-media stamp is
    // fresh; the transition resumes (last-input timestamps) once it goes stale.
    // LAST_MEDIA_EVENT_MS is process-global → both tests hold the test-only
    // serialization lock and drive the stamp via the stale-stamp hook (the 120 s
    // window can't be waited out in tests).
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn idle_watcher_emits_no_idle_transition_while_media_fresh() {
        use crate::db::Db;
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let _guard = crate::extension::MEDIA_STAMP_TEST_LOCK.lock().unwrap();
        // Fresh stamp: media is playing right now.
        crate::extension::set_last_media_event_ms_for_test(win32::now_ms().max(0) as u64);

        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-idle-mediafresh-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = mpsc::channel(1);
        drop(notify_rx); // relay not running; Sink pings are no-ops
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        // Threshold 0: EVERY tick is "idle past threshold" — without media
        // suppression the watcher would flip to idle immediately. 1 s cadences
        // keep the observation window short.
        let mut cfg = crate::config::unit_test_config();
        cfg.idle_threshold_secs = std::sync::atomic::AtomicU64::new(0);
        cfg.idle_poll_active_secs = 1;
        cfg.idle_poll_idle_secs = 1;
        let config = Arc::new(cfg);

        let shutdown = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = mpsc::channel(1);
        let task = tokio::spawn(run(sink.clone(), runtime.clone(), config, shutdown, stop_rx));

        // The media-aware seed opens NOT-IDLE directly (never an idle segment
        // the next tick would have to transition away from).
        let mut waited_ms = 0u32;
        loop {
            db.sync().await.unwrap();
            if db.last_event(BUCKET_ID).unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited_ms += 50;
            assert!(waited_ms < 5_000, "open segment never emitted");
        }
        db.sync().await.unwrap();
        let first = db.last_event(BUCKET_ID).unwrap().expect("open segment present");
        assert_eq!(
            first.data.get("status").and_then(|v| v.as_str()),
            Some("not-idle"),
            "seed must open not-idle while media plays, not idle"
        );

        // Let several ticks pass (1 s cadence → ~3 more): still NO idle
        // transition — podcast + no input is podcast time, not idle.
        tokio::time::sleep(Duration::from_millis(3_500)).await;
        db.sync().await.unwrap();
        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 1, "no idle transition may emit while media is fresh, got {} rows", rows.len());
        assert_eq!(rows[0].data.get("status").and_then(|v| v.as_str()), Some("not-idle"));

        let _ = stop_tx.send(()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await.expect("watcher exited promptly");

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[tokio::test]
    async fn idle_transition_resumes_when_media_goes_stale() {
        use crate::db::Db;
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let _guard = crate::extension::MEDIA_STAMP_TEST_LOCK.lock().unwrap();
        // Fresh stamp: suppression is active at spawn.
        crate::extension::set_last_media_event_ms_for_test(win32::now_ms().max(0) as u64);

        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-idle-mediastale-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = mpsc::channel(1);
        drop(notify_rx);
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        // Threshold 0 + 1 s cadences (as in the suppression test).
        let mut cfg = crate::config::unit_test_config();
        cfg.idle_threshold_secs = std::sync::atomic::AtomicU64::new(0);
        cfg.idle_poll_active_secs = 1;
        cfg.idle_poll_idle_secs = 1;
        let config = Arc::new(cfg);

        let shutdown = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = mpsc::channel(1);
        let task = tokio::spawn(run(sink.clone(), runtime.clone(), config, shutdown, stop_rx));

        // Wait for the seeded not-idle open segment.
        let mut waited_ms = 0u32;
        let open_ts = loop {
            db.sync().await.unwrap();
            if let Some(e) = db.last_event(BUCKET_ID).unwrap() {
                if e.duration_ms == 0 {
                    break e.timestamp_ms;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited_ms += 50;
            assert!(waited_ms < 5_000, "open segment never emitted");
        };

        // Backdate the stamp past the freshness window → media is stale NOW
        // (the test hook — the 120 s window can't be waited out).
        crate::extension::set_last_media_event_ms_for_test(
            (win32::now_ms() - crate::extension::WEB_ACTIVE_WINDOW_MS - 1_000).max(0) as u64,
        );

        // The normal idle transition must resume on the next poll (≤ ~2 s at
        // 1 s cadence), timestamped at the last-input time — no time lost while
        // suppression held.
        let mut idle_row = None;
        waited_ms = 0;
        while idle_row.is_none() && waited_ms < 10_000 {
            db.sync().await.unwrap();
            if let Some(e) = db.last_event(BUCKET_ID).unwrap() {
                if e.data.get("status").and_then(|v| v.as_str()) == Some("idle") {
                    idle_row = Some(e);
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited_ms += 50;
        }
        let idle_row = idle_row.expect("idle transition must resume once media is stale");

        // Timestamps stay last-input-based: ordered after the not-idle segment
        // (clamped) and never in the future.
        let now = win32::now_ms();
        assert!(idle_row.timestamp_ms >= open_ts, "idle segment ordered after the not-idle segment");
        assert!(idle_row.timestamp_ms <= now + 1_000, "last-input timestamp cannot be in the future");

        // Exactly TWO rows: the not-idle segment closed via the pinned
        // heartbeat-merge (same ts + data → extended, not duplicated) and the
        // new idle open segment — no row spam from the transition.
        let rows = db.all_events_in_range(0, i64::MAX).unwrap();
        assert_eq!(rows.len(), 2, "transition must merge-close + open, got {} rows", rows.len());
        assert_eq!(rows[0].data.get("status").and_then(|v| v.as_str()), Some("not-idle"));
        assert_eq!(rows[0].timestamp_ms, open_ts);
        assert_eq!(rows[1].data.get("status").and_then(|v| v.as_str()), Some("idle"));

        let _ = stop_tx.send(()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await.expect("watcher exited promptly");

        drop(sink);
        drop(db);
        let _ = handle.join();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    // -----------------------------------------------------------------------
    // §21 shutdown: a simulated WM_ENDSESSION makes the idle watcher close its
    // open segment AT the recorded shutdown onset (exact duration) + flush.
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn shutdown_closes_open_idle_segment_at_onset_and_flushes() {
        // §21 end-to-end: WM_ENDSESSION sets the system-shutdown flag + onset and
        // wakes main, which stops the watcher. The idle watcher's open segment must
        // close AT the recorded onset (exact duration, never spanning the off
        // period) and the row must land in the forward queue (flushed). A stale
        // duration-0 open row must NOT survive the shutdown.
        use crate::db::Db;
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);

        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-idle-shutdown-{}-{}.db",
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = mpsc::channel(1);
        drop(notify_rx); // relay not running; Sink pings are no-ops
        let runtime = Arc::new(RuntimeFlags::new());
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

        // High idle threshold + slow cadences: the watcher must NOT tick during the
        // test window (an idle/not-idle transition would move the open segment).
        let mut cfg = crate::config::unit_test_config();
        cfg.idle_threshold_secs = std::sync::atomic::AtomicU64::new(600);
        cfg.idle_poll_active_secs = 1;
        cfg.idle_poll_idle_secs = 5;
        let config = Arc::new(cfg);

        let shutdown = Arc::new(AtomicBool::new(false));
        let (stop_tx, stop_rx) = mpsc::channel(1);
        let task = tokio::spawn(run(sink.clone(), runtime.clone(), config, shutdown.clone(), stop_rx));

        // Wait for the open segment (duration 0) and capture its start timestamp.
        let mut waited_ms = 0u32;
        let open_ts = loop {
            db.sync().await.unwrap();
            if let Some(e) = db.last_event(BUCKET_ID).unwrap() {
                if e.duration_ms == 0 {
                    break e.timestamp_ms;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited_ms += 50;
            assert!(waited_ms < 5_000, "open segment never emitted");
        };

        // Let a little time pass so the onset we record is strictly in the past,
        // then simulate WM_ENDSESSION: mark shutdown + backdate the onset to just
        // after the segment opened, and stop the watcher (as main's graceful
        // shutdown does).
        tokio::time::sleep(Duration::from_millis(300)).await;
        runtime.set_system_shutdown();
        runtime.set_shutdown_onset_ms_for_test(open_ts + 100);
        shutdown.store(true, Ordering::Relaxed);
        let _ = stop_tx.send(()).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), task).await.expect("watcher exited promptly");

        // The open segment closed AT the onset (~100 ms), NOT at exit time (~300 ms).
        db.sync().await.unwrap();
        let last = db.last_event(BUCKET_ID).unwrap().expect("segment closed on shutdown");
        assert!(last.duration_ms > 0, "open segment must be closed, not left duration-0");
        assert!(
            (60..=160).contains(&last.duration_ms),
            "segment should close at shutdown onset (~100 ms), got {} ms",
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
}