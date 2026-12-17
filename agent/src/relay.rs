//! Forwarding to the main server (plan §3.2): buffer local events → flush every
//! ~10 s or when ≥50 rows are pending → POST /api/v2/ingest with the agent's
//! API key. Failures keep the rows in the persisted `forward_queue` table and
//! retry with exponential backoff (1 s → 60 s cap); the queue is retried on
//! startup (first tick fires immediately) and periodically thereafter. A 200
//! response carrying `device_disabled:true` OR `paused:true` (§5.6) also HOLDS
//! the queue — an ignored batch is never deleted, so buffered events survive
//! until re-enable/resume; the disabled hold backs off (A11) instead of
//! re-POSTing every cadence forever.
//!
//! Also hosts: the pause poller (GET /api/v2/pause every ~30 s), the pure
//! backoff/merge helpers (unit-tested), and the `Sink` emit path shared by the
//! watchers and the local ingest endpoint.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

use crate::config::{RuntimeFlags, SharedConfig};
use crate::db::{Db, QueuedEvent, RawEvent};
use crate::http_client;
use crate::metrics;
use crate::win32;

/// Flush cadence when the server is reachable and activity is recent.
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(10);
/// §16.4 idle-aware relaxation: once the queue has been quiet for >2 min,
/// stretch the flush interval (fewer radio/WiFi wakeups — the real battery cost).
pub const QUIET_AFTER_MS: i64 = 120_000;
pub const QUIET_FLUSH_INTERVAL: Duration = Duration::from_secs(30);
/// Flush as soon as this many events are pending since the last flush attempt.
pub const FLUSH_ROW_TRIGGER: usize = 50;
/// Max queue rows taken per relay POST (client-side merged first).
pub const MAX_BATCH_ROWS: i64 = 500;
/// Pause state poll cadence.
pub const PAUSE_POLL_INTERVAL: Duration = Duration::from_secs(30);

const INGEST_TIMEOUT: Duration = Duration::from_secs(10);
const PAUSE_TIMEOUT: Duration = Duration::from_secs(5);

/// §16.4: relaxed flush interval when quiet, normal cadence otherwise. Pure — tested.
pub fn flush_cadence(quiet_ms: i64) -> Duration {
    if quiet_ms >= QUIET_AFTER_MS {
        QUIET_FLUSH_INTERVAL
    } else {
        FLUSH_INTERVAL
    }
}

// ---------------------------------------------------------------------------
// Sink — the emit path used by watchers and the local ingest endpoint
// ---------------------------------------------------------------------------

/// Emits events into the local cache + forward queue, and pings the relay task
/// once ≥ FLUSH_ROW_TRIGGER rows are pending since the last flush attempt.
/// Also tracks the time of the last emit so the relay can relax its cadence
/// while everything is quiet (§16.4). Failed writes (DB writer gone) are noted
/// on the runtime flags so `/health` + the tray can surface them (A13).
#[derive(Clone)]
pub struct Sink {
    db: Db,
    pending: Arc<AtomicUsize>,
    last_emit_ms: Arc<AtomicU64>,
    notify: mpsc::Sender<()>,
    runtime: Arc<RuntimeFlags>,
}

impl Sink {
    pub fn new(db: Db, notify: mpsc::Sender<()>, runtime: Arc<RuntimeFlags>) -> Self {
        Self {
            db,
            pending: Arc::new(AtomicUsize::new(0)),
            // "Quiet since agent start" — the first 2 min keep the normal cadence.
            last_emit_ms: Arc::new(AtomicU64::new(win32::now_ms() as u64)),
            notify,
            runtime,
        }
    }

    /// Fire-and-forget emit (watchers): cache-merge + queue append. A send
    /// failure (writer thread gone) is counted on the runtime flags — it used
    /// to be dropped silently (A13).
    pub fn emit(&self, bucket: &str, event: RawEvent) {
        if !self.db.record_fire_forget(bucket, event) {
            self.runtime.note_db_write_failure();
        }
        self.last_emit_ms.store(win32::now_ms() as u64, Ordering::Relaxed);
        self.note_pending(1);
    }

    /// Awaited batch emit (extension ingest): returns exact (inserted, merged).
    pub async fn emit_batch(&self, bucket: &str, events: Vec<RawEvent>) -> Result<(usize, usize), String> {
        let n = events.len();
        let counts = match self.db.record(bucket, events).await {
            Ok(c) => c,
            Err(e) => {
                self.runtime.note_db_write_failure(); // A13: surface the failure
                return Err(e);
            }
        };
        self.last_emit_ms.store(win32::now_ms() as u64, Ordering::Relaxed);
        self.note_pending(n);
        Ok(counts)
    }

    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }

    /// Milliseconds since the last emit (any watcher or extension activity).
    pub fn quiet_ms(&self) -> i64 {
        win32::now_ms().saturating_sub(self.last_emit_ms.load(Ordering::Relaxed) as i64)
    }

    /// Latest cached event of a bucket (used by the idle watcher to clamp its
    /// seed timestamp against previously recorded events).
    pub fn last_event(&self, bucket: &str) -> Result<Option<crate::db::EventRow>, String> {
        self.db.last_event(bucket)
    }

    /// §21.2: end timestamp of the most recent event across every bucket — the
    /// "last recorded activity" point used at startup to detect an off→on gap.
    pub fn last_activity_end_ms(&self) -> Result<Option<i64>, String> {
        self.db.last_activity_end_ms()
    }

    fn note_pending(&self, n: usize) {
        let total = self.pending.fetch_add(n, Ordering::Relaxed) + n;
        if total >= FLUSH_ROW_TRIGGER && !self.notify.is_closed() {
            let _ = self.notify.try_send(()); // capacity 1: one scheduled flush suffices
        }
    }

    fn reset_pending(&self) {
        self.pending.store(0, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------------------

/// Exponential backoff after `failures` consecutive relay failures:
/// 1 s, 2 s, 4 s, 8 s, 16 s, 32 s, then capped at 60 s.
pub fn backoff_delay(failures: u32) -> Duration {
    let exp = failures.saturating_sub(1).min(6); // 0..=6 → 1..=64 s before cap
    Duration::from_secs((1u64 << exp).min(60))
}

/// One event ready for the relay payload (data re-parsed as a JSON value).
#[derive(Debug, Clone)]
pub struct MergedEvent {
    pub bucket: String,
    pub timestamp_ms: i64,
    pub duration_ms: i64,
    pub data: Value,
}

/// Collapse duplicate heartbeats within a queue batch:
///
/// 1. Exact duplicates — same (bucket, timestamp_ms) with CANONICALLY equal
///    data (parsed + re-serialized with sorted keys — `db::canonical_data`, so
///    a re-emit whose JSON keys arrive in a different order still collapses) →
///    keep first-seen position with `max(duration_ms)`.
/// 2. Late-detail duplicates — same (bucket, timestamp_ms) where one payload is
///    the other plus enrichment-only keys (`db::DETAIL_LIKE_KEYS`, every shared
///    key equal — the queue-side mirror of the cache's late-detail merge in
///    `db::record_events`): the queue holds BOTH the pre-detail snapshot and
///    the detail-bearing re-emit of the SAME cached event, so they collapse
///    into ONE event carrying the RICHER payload — detail/detail_kind/browser
///    win over the pre-detail snapshot, whichever row queued first — at
///    `max(duration_ms)`, first-seen position. The detail-bearing version is
///    never dropped on the way to the server.
///
/// CONCURRENT TABS: rows of DIFFERENT tabs (different url/title/detail at the
/// same ts) carry different canonical data, so they land under different
/// collapse keys and ship as separate events — collapse happens ONLY for the
/// same (bucket, ts, data) or a same-tab late-detail pair; two tabs' rows are
/// never merged into one.
///
/// Genuinely different payloads at the same (bucket, ts) (changed values, other
/// extra keys) stay SEPARATE — the cache keeps them as separate rows too, so
/// the relay must not drop either. The server re-merges on its side; this only
/// keeps payloads small after long offline periods. Pure function — unit-tested.
pub fn merge_batch(rows: &[QueuedEvent]) -> Vec<MergedEvent> {
    use std::collections::HashMap;

    let mut index: HashMap<(String, i64, String), usize> = HashMap::new();
    let mut out: Vec<MergedEvent> = Vec::with_capacity(rows.len());

    for row in rows {
        let key = (row.bucket.clone(), row.timestamp_ms, crate::db::canonical_data(&row.data));
        if let Some(&pos) = index.get(&key) {
            out[pos].duration_ms = out[pos].duration_ms.max(row.duration_ms);
            continue;
        }
        let data = parse_data(&row.data);
        // Late-detail duplicate of an already-queued event: merge into it —
        // the richer (detail-bearing) payload wins regardless of queue order.
        if let Some(pos) = out.iter().position(|e| {
            e.bucket == row.bucket
                && e.timestamp_ms == row.timestamp_ms
                && detail_extension_pair(&e.data, &data)
        }) {
            if crate::db::is_detail_extension(&out[pos].data, &data) {
                out[pos].data = data; // the detail-bearing version ships, not the snapshot
            }
            out[pos].duration_ms = out[pos].duration_ms.max(row.duration_ms);
            // Keep the canonical index valid for the merged entry so a later
            // exact repeat of either payload collapses here instead of
            // re-opening a duplicate.
            index.insert(key, pos);
            continue;
        }
        index.insert(key, out.len());
        out.push(MergedEvent {
            bucket: row.bucket.clone(),
            timestamp_ms: row.timestamp_ms,
            duration_ms: row.duration_ms,
            data,
        });
    }
    out
}

/// True when two payloads are the SAME event with a late-detail difference:
/// either one is the other plus enrichment-only keys (`db::DETAIL_LIKE_KEYS`,
/// shared keys equal). Checked in BOTH directions — the queue may hold the
/// detail-bearing re-emit before or after the pre-detail snapshot; the richer
/// one wins either way.
fn detail_extension_pair(a: &Value, b: &Value) -> bool {
    crate::db::is_detail_extension(a, b) || crate::db::is_detail_extension(b, a)
}

/// Parse stored data JSON; non-object payloads become an empty object (the
/// server treats them the same way).
fn parse_data(data: &str) -> Value {
    match serde_json::from_str::<Value>(data) {
        Ok(v @ Value::Object(_)) => v,
        _ => Value::Object(Map::new()),
    }
}

// ---------------------------------------------------------------------------
// Relay task
// ---------------------------------------------------------------------------

/// Spawn the relay loop. Exits when `notify_rx`/`shutdown_rx` drop or after a
/// shutdown signal (which triggers one final best-effort flush). Holds a
/// [`SharedConfig`] so the setup page (§17.2) can swap in the saved server/key
/// in-process — every cycle snapshots the current config.
#[allow(clippy::too_many_arguments)]
pub fn spawn_relay(
    db: Db,
    shared_cfg: SharedConfig,
    device_id: String,
    hostname: String,
    os: String,
    tz_offset_min: i32,
    tz_name: String,
    runtime: Arc<RuntimeFlags>,
    sink: Sink,
    notify_rx: mpsc::Receiver<()>,
    shutdown_rx: mpsc::Receiver<()>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        run_relay(db, shared_cfg, device_id, hostname, os, tz_offset_min, tz_name, runtime, sink, notify_rx, shutdown_rx)
            .await
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_relay(
    db: Db,
    shared_cfg: SharedConfig,
    device_id: String,
    hostname: String,
    os: String,
    tz_offset_min: i32,
    tz_name: String,
    runtime: Arc<RuntimeFlags>,
    sink: Sink,
    mut notify_rx: mpsc::Receiver<()>,
    mut shutdown_rx: mpsc::Receiver<()>,
) {
    let mut failures: u32 = 0;
    let mut backoff_until = Instant::now(); // first attempt is immediate (startup retry)
    let mut shutting_down = false;
    let mut next_flush = Instant::now(); // first cycle fires immediately (startup retry)
    // A11: consecutive device-disabled holds — the hold backs off like any other
    // retry instead of re-POSTing the held batch every cadence forever.
    let mut disabled_holds: u32 = 0;

    loop {
        // §16.4 cadence: relax to ~30 s once everything has been quiet for >2 min;
        // 10 s otherwise. Empty queues skip the POST entirely (checked below).
        let cadence = flush_cadence(sink.quiet_ms());
        let wait = next_flush.saturating_duration_since(Instant::now());

        // Wait for a flush trigger: cadence deadline, ≥50-row ping, or shutdown.
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            maybe = notify_rx.recv() => match maybe {
                Some(_) => {}
                None => return, // relay channel dropped → exit
            },
            maybe = shutdown_rx.recv() => {
                let _ = maybe;
                shutting_down = true;
            }
        }
        // Schedule the next cycle regardless of what woke us (no busy-loop on
        // the paused/backoff `continue` paths below).
        next_flush = Instant::now() + cadence;

        // Collapse notification bursts into a single flush.
        while notify_rx.try_recv().is_ok() {}

        // Fresh snapshot each cycle: the setup page (§17.2) may have swapped in
        // a new server host/port/API key since the last iteration — the relay
        // starts forwarding as soon as the saved config lands, no restart.
        let cfg = shared_cfg.get();

        if shutting_down && runtime.paused() {
            break; // server would ignore ingest anyway
        }
        if !shutting_down && (runtime.paused() || cfg.api_key.is_empty()) {
            continue; // hold the queue; watchers emit nothing while paused
        }
        if cfg.api_key.is_empty() {
            break; // no key configured and shutting down: nothing we can do
        }
        if !shutting_down && Instant::now() < backoff_until {
            continue; // backing off after failures
        }

        // Drain the queue in batches (bounded per cycle; shutdown = one attempt).
        let mut batches = 0usize;
        loop {
            batches += 1;
            // Force the writer to commit buffered ops first, so the peek sees
            // every queued row and each flush drains the queue fully.
            if let Err(e) = db.sync().await {
                eprintln!("[relay] sync failed: {e}");
                break;
            }
            let rows = match db.peek_queue(MAX_BATCH_ROWS) {
                Ok(rows) => rows,
                Err(e) => {
                    eprintln!("[relay] queue read failed: {e}");
                    break;
                }
            };
            if rows.is_empty() {
                // §16.4: skip the POST entirely when the queue is empty — no
                // network/radio wakeup for a quiet agent.
                sink.reset_pending();
                break;
            }
            // A full batch means a real backlog — keep chasing it within this
            // cycle. A short batch means the whole queue fit in one POST: stop
            // after it so the queue drains cleanly instead of self-feeding on
            // freshly committed heartbeats.
            let backlog = rows.len() as i64 >= MAX_BATCH_ROWS;

            let merged = merge_batch(&rows);
            sink.reset_pending();
            let body = build_ingest_body(&device_id, &hostname, &os, tz_offset_min, &tz_name, &merged);
            // The shutdown flush gets a slightly shorter leash than steady-state
            // (bounded Ctrl+C exit); rows that don't confirm stay persisted and
            // retry on next startup.
            let timeout = if shutting_down { Duration::from_secs(6) } else { INGEST_TIMEOUT };
            metrics::bump_relay_post(); // E4 wakeup-proxy counter (HTTP POST attempt)
            let attempt = http_client::request(
                "POST",
                &cfg.server_host,
                cfg.server_port,
                "/api/v2/ingest",
                Some(cfg.api_key.as_str()),
                Some(body.as_str()),
                timeout,
            )
            .await;

            match attempt {
                Ok(resp) if resp.status == 200 => {
                    // §5.6 paused ingest: while the server is paused it inserts
                    // NOTHING and answers `paused:true` — the batch was ignored,
                    // so HOLD the queue exactly like the disabled-device path (no
                    // queue_delete) instead of dropping rows silently (A1).
                    let mut server_paused = false;
                    let mut device_disabled = false;
                    if let Ok(v) = serde_json::from_str::<Value>(&resp.body) {
                        server_paused = v.get("paused").and_then(Value::as_bool) == Some(true);
                        // §5.6: a disabled device's batch is ignored entirely
                        // (inserted 0, merged 0). HOLD the queue — skip
                        // queue_delete so buffered events survive until the
                        // device is re-enabled instead of being dropped silently
                        // (audit finding 11).
                        device_disabled = v.get("device_disabled").and_then(Value::as_bool) == Some(true);
                    }
                    runtime.set_server_reachable(true);

                    if server_paused || device_disabled {
                        // A5: compare against the SERVER-only flag — a local tray
                        // pause must not mask the server's pause from being recorded.
                        if server_paused && !runtime.server_paused() {
                            runtime.set_paused(true);
                            println!("[relay] server reports paused — capture suspended");
                        }
                        if device_disabled {
                            // A11: back the hold off like any other retry (1 s → 60 s
                            // cap) — re-POSTing the held batch every 10 s cadence
                            // forever wastes wakeups/radio while disabled.
                            disabled_holds += 1;
                            failures = 0; // the server answered fine — only the DEVICE is disabled
                            backoff_until = Instant::now() + backoff_delay(disabled_holds);
                            println!(
                                "[relay] server reports device disabled — queue held, buffered events retained (retry in {}s)",
                                backoff_delay(disabled_holds).as_secs()
                            );
                        } else {
                            println!("[relay] server paused — queue held until resume");
                        }
                        break; // hold the queue: stop draining this cycle (rows stay queued)
                    }

                    disabled_holds = 0; // batch accepted → clear any disabled-hold backoff
                    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
                    if let Err(e) = db.queue_delete(ids).await {
                        eprintln!("[relay] queue delete failed: {e}");
                    }
                    if failures > 0 {
                        println!("[relay] server reachable again — relay recovered");
                    }
                    failures = 0;
                }
                Ok(resp) => {
                    // HTTP answer → server reachable, but our request was refused.
                    runtime.set_server_reachable(true);
                    failures += 1;
                    backoff_until = Instant::now() + backoff_delay(failures);
                    if failures == 1 || failures.is_power_of_two() {
                        eprintln!("[relay] ingest rejected (HTTP {}): {}", resp.status, truncate(&resp.body, 200));
                    }
                    break;
                }
                Err(e) => {
                    runtime.set_server_reachable(false);
                    failures += 1;
                    backoff_until = Instant::now() + backoff_delay(failures);
                    if failures == 1 || failures.is_power_of_two() {
                        eprintln!("[relay] ingest failed: {e} (retry in {}s)", backoff_delay(failures).as_secs());
                    }
                    break;
                }
            }

            if shutting_down || batches >= 4 || !backlog {
                break; // bounded work per cycle; short batch = queue drained
            }
        }

        if shutting_down {
            println!("[relay] shutdown: final flush attempt done");
            break;
        }
    }
}

/// Build the §5.4 ingest payload exactly as server/src/api/ingest.rs expects.
/// Each event's `data` ships VERBATIM from the merged row — after
/// `merge_batch`'s detail collapse that is the RICHER (detail-bearing) payload,
/// so the server stores detail/detail_kind/browser instead of the pre-detail
/// snapshot. The device block carries the machine's LOCAL clock info
/// (`tz_offset_min`, `tz_name`) so the server can bucket days by the device's
/// timezone — epoch timestamps stay absolute; the offset is what makes
/// day-bounds correct.
fn build_ingest_body(
    device_id: &str,
    hostname: &str,
    os: &str,
    tz_offset_min: i32,
    tz_name: &str,
    events: &[MergedEvent],
) -> String {
    let event_json: Vec<Value> = events
        .iter()
        .map(|e| {
            json!({
                "bucket": e.bucket,
                "timestamp_ms": e.timestamp_ms,
                "duration_ms": e.duration_ms,
                "data": e.data,
            })
        })
        .collect();
    json!({
        "device": {
            "id": device_id,
            "hostname": hostname,
            "os": os,
            "tz_offset_min": tz_offset_min,
            "tz_name": tz_name,
        },
        "events": event_json,
    })
    .to_string()
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

// ---------------------------------------------------------------------------
// Pause poller — GET /api/v2/pause every ~30 s (also a reachability heartbeat)
// ---------------------------------------------------------------------------

pub fn spawn_pause_poller(shared_cfg: SharedConfig, runtime: Arc<RuntimeFlags>) -> JoinHandle<()> {
    tokio::spawn(async move { pause_poll_loop(shared_cfg, runtime).await })
}

async fn pause_poll_loop(shared_cfg: SharedConfig, runtime: Arc<RuntimeFlags>) {
    let mut tick = interval(PAUSE_POLL_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut auth_warned_at: Option<Instant> = None;
    let mut down_logged = 0u32;

    loop {
        tick.tick().await;
        // Setup mode (§17.2): no key yet — skip silently until the setup page
        // saves one (the shared-config swap makes it visible on a later tick).
        let cfg = shared_cfg.get();
        if cfg.api_key.is_empty() {
            continue;
        }
        metrics::bump_pause_request(); // E4 wakeup-proxy counter (HTTP GET)
        let attempt = http_client::request(
            "GET",
            &cfg.server_host,
            cfg.server_port,
            "/api/v2/pause",
            Some(cfg.api_key.as_str()),
            None,
            PAUSE_TIMEOUT,
        )
        .await;

        match attempt {
            Ok(resp) if resp.status == 200 => {
                runtime.set_server_reachable(true);
                auth_warned_at = None;
                down_logged = 0;
                if let Ok(v) = serde_json::from_str::<Value>(&resp.body) {
                    if let Some(paused) = v.get("paused").and_then(Value::as_bool) {
                        // A5: compare against the SERVER-only flag — a local tray
                        // pause must not prevent recording the server's state (and
                        // vice versa); the effective pause OR-combines both.
                        if paused != runtime.server_paused() {
                            runtime.set_paused(paused);
                            if paused {
                                println!("[pause] server says PAUSED — watchers emit nothing, relay holds");
                            } else {
                                println!("[pause] server says RESUMED — tracking continues");
                            }
                        }
                    }
                }
            }
            Ok(resp) => {
                // Any HTTP answer means the server is reachable; 401 = bad key.
                runtime.set_server_reachable(true);
                if resp.status == 401 {
                    let now = Instant::now();
                    let should_warn = match auth_warned_at {
                        None => true,
                        Some(t) => now.duration_since(t) >= Duration::from_secs(60),
                    };
                    if should_warn {
                        auth_warned_at = Some(now);
                        eprintln!("[pause] server rejected the api key (401) — check agent.toml");
                    }
                }
            }
            Err(e) => {
                runtime.set_server_reachable(false);
                down_logged += 1;
                if down_logged == 1 || down_logged % 10 == 0 {
                    eprintln!("[pause] server unreachable: {e}");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Tests: backoff schedule + batch merge + payload shape
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn qrow(id: i64, bucket: &str, ts: i64, dur: i64, data: &str) -> QueuedEvent {
        QueuedEvent { id, bucket: bucket.to_string(), timestamp_ms: ts, duration_ms: dur, data: data.to_string() }
    }

    #[test]
    fn backoff_grows_1s_to_60s_cap() {
        assert_eq!(backoff_delay(1), Duration::from_secs(1));
        assert_eq!(backoff_delay(2), Duration::from_secs(2));
        assert_eq!(backoff_delay(3), Duration::from_secs(4));
        assert_eq!(backoff_delay(4), Duration::from_secs(8));
        assert_eq!(backoff_delay(5), Duration::from_secs(16));
        assert_eq!(backoff_delay(6), Duration::from_secs(32));
        assert_eq!(backoff_delay(7), Duration::from_secs(60)); // 64 capped to 60
        assert_eq!(backoff_delay(100), Duration::from_secs(60));
    }

    #[test]
    fn flush_cadence_relaxes_when_quiet() {
        // §16.4: normal 10 s cadence while activity is recent …
        assert_eq!(flush_cadence(0), Duration::from_secs(10));
        assert_eq!(flush_cadence(QUIET_AFTER_MS - 1), Duration::from_secs(10));
        // … relaxed to 30 s once quiet for >2 min (fewer radio wakeups).
        assert_eq!(flush_cadence(QUIET_AFTER_MS), QUIET_FLUSH_INTERVAL);
        assert_eq!(flush_cadence(10 * QUIET_AFTER_MS), QUIET_FLUSH_INTERVAL);
    }

    #[test]
    fn merge_batch_collapses_duplicate_heartbeats() {
        let rows = vec![
            qrow(1, "aw-watcher-window", 1000, 500, r#"{"app":"Chrome"}"#),
            qrow(2, "aw-watcher-web", 2000, 100, r#"{"url":"https://a.com"}"#),
            // Duplicate heartbeat of row 1 with longer duration → merged.
            qrow(3, "aw-watcher-window", 1000, 2500, r#"{"app":"Chrome"}"#),
            // Same ts, different data → separate event.
            qrow(4, "aw-watcher-window", 1000, 300, r#"{"app":"Firefox"}"#),
        ];
        let merged = merge_batch(&rows);
        assert_eq!(merged.len(), 3);
        // First-seen order preserved.
        assert_eq!((merged[0].bucket.as_str(), merged[0].timestamp_ms), ("aw-watcher-window", 1000));
        assert_eq!(merged[0].duration_ms, 2500); // max(500, 2500)
        assert_eq!(merged[0].data.get("app").and_then(Value::as_str), Some("Chrome"));
        assert_eq!(merged[1].bucket, "aw-watcher-web");
        assert_eq!(merged[2].data.get("app").and_then(Value::as_str), Some("Firefox"));
    }

    #[test]
    fn merge_batch_keeps_shorter_duration_max_semantics() {
        let rows = vec![
            qrow(1, "b", 10, 5000, "{}"),
            qrow(2, "b", 10, 100, "{}"), // shorter → duration stays 5000
        ];
        let merged = merge_batch(&rows);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].duration_ms, 5000);
    }

    #[test]
    fn non_object_data_becomes_empty_object() {
        let rows = vec![qrow(1, "b", 10, 5, "not-json"), qrow(2, "b", 11, 5, r#""str"#)];
        let merged = merge_batch(&rows);
        assert_eq!(merged[0].data, Value::Object(Map::new()));
        assert_eq!(merged[1].data, Value::Object(Map::new()));
    }

    #[test]
    fn ingest_body_matches_server_contract() {
        let merged = vec![MergedEvent {
            bucket: "aw-watcher-web".into(),
            timestamp_ms: 1000,
            duration_ms: 500,
            data: json!({ "url": "https://github.com/x", "domain": "github.com", "site": "GitHub" }),
        }];
        let body: Value =
            serde_json::from_str(&build_ingest_body("dev1", "pc", "windows-x86_64", 330, "India Standard Time", &merged))
                .unwrap();

        // device block exactly as server/src/api/ingest.rs DeviceBody expects.
        assert_eq!(body["device"]["id"].as_str(), Some("dev1"));
        assert_eq!(body["device"]["hostname"].as_str(), Some("pc"));
        assert_eq!(body["device"]["os"].as_str(), Some("windows-x86_64"));
        // Local-clock info ships on EVERY batch (user requirement).
        assert_eq!(body["device"]["tz_offset_min"].as_i64(), Some(330));
        assert_eq!(body["device"]["tz_name"].as_str(), Some("India Standard Time"));

        let events = body["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["bucket"].as_str(), Some("aw-watcher-web"));
        // Epoch ms stay absolute — the offset is what makes day-bounds correct.
        assert_eq!(events[0]["timestamp_ms"].as_i64(), Some(1000));
        assert_eq!(events[0]["duration_ms"].as_i64(), Some(500));
        assert_eq!(events[0]["data"]["site"].as_str(), Some("GitHub"));
    }

    #[test]
    fn truncate_respects_char_boundaries() {
        assert_eq!(truncate("abc", 10), "abc");
        let long = "a".repeat(300);
        let t = truncate(&long, 200);
        assert_eq!(t.chars().count(), 201); // 200 chars + ellipsis
    }

    /// Detail-path trace (relay leg): merge_batch keys on the CANONICAL data
    /// (sorted-key JSON) and passes it through verbatim — the extension's
    /// detail/detail_kind/browser must survive into the §5.4 payload the server
    /// re-merges on its side (heartbeat repeats collapse; the detail rides along
    /// intact).
    #[test]
    fn ingest_body_preserves_web_detail_and_browser() {
        const DATA: &str = r#"{"browser":"Librewolf","detail":"LTT","detail_kind":"channel","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;
        let rows = vec![
            qrow(1, "aw-watcher-web", 1000, 500, DATA),
            qrow(2, "aw-watcher-web", 1000, 900, DATA), // identical heartbeat → merged
        ];
        let merged = merge_batch(&rows);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].duration_ms, 900); // max duration kept
        let body: Value =
            serde_json::from_str(&build_ingest_body("dev1", "pc", "windows-x86_64", 0, "UTC", &merged)).unwrap();
        let data = &body["events"][0]["data"];
        assert_eq!(data["detail"].as_str(), Some("LTT"));
        assert_eq!(data["detail_kind"].as_str(), Some("channel"));
        assert_eq!(data["browser"].as_str(), Some("Librewolf"));
        assert_eq!(data["site"].as_str(), Some("YouTube"));
        assert_eq!(data["domain"].as_str(), Some("youtube.com"));
    }

    /// Key-order hardening: two queue rows holding the SAME payload with keys
    /// in different JSON order collapse into ONE event (canonical key), with
    /// the max duration — the wire payload never carries a near-duplicate.
    #[test]
    fn merge_batch_collapses_reordered_key_duplicates() {
        let rows = vec![
            qrow(1, "aw-watcher-web", 1000, 500, r#"{"url":"https://youtube.com/watch?v=x","detail":"LTT","browser":"Librewolf"}"#),
            qrow(2, "aw-watcher-web", 1000, 900, r#"{"browser":"Librewolf","detail":"LTT","url":"https://youtube.com/watch?v=x"}"#),
        ];
        let merged = merge_batch(&rows);
        assert_eq!(merged.len(), 1, "reordered identical payload must collapse");
        assert_eq!(merged[0].duration_ms, 900);
        assert_eq!(merged[0].data.get("detail").and_then(Value::as_str), Some("LTT"));
    }

    /// Late-detail collapse (the wire fix): the queue holds the pre-detail
    /// snapshot FIRST and the detail-bearing re-emit after it — the cache
    /// merged them into ONE richer row (`db::record_events` late-detail merge),
    /// and the relay must ship the RICHER payload, not the detail-less
    /// snapshot: same ts → ONE event carrying detail/detail_kind, and
    /// `build_ingest_body` ships that data verbatim into the §5.4 payload.
    #[test]
    fn merge_batch_late_detail_pair_ships_richer_row() {
        const BASE: &str = r#"{"browser":"Librewolf","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;
        const RICH: &str = r#"{"browser":"Librewolf","detail":"LTT","detail_kind":"channel","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;
        let rows = vec![
            qrow(1, "aw-watcher-web", 1000, 500, BASE), // pre-detail snapshot queued first
            qrow(2, "aw-watcher-web", 1000, 900, RICH), // late detail-bearing re-emit
        ];
        let merged = merge_batch(&rows);
        assert_eq!(merged.len(), 1, "same-ts detail pair must collapse to ONE event");
        assert_eq!(merged[0].duration_ms, 900); // max(500, 900)
        assert_eq!(merged[0].data.get("detail").and_then(Value::as_str), Some("LTT"));
        assert_eq!(merged[0].data.get("detail_kind").and_then(Value::as_str), Some("channel"));

        let body: Value =
            serde_json::from_str(&build_ingest_body("dev1", "pc", "windows-x86_64", 0, "UTC", &merged)).unwrap();
        let data = &body["events"][0]["data"];
        assert_eq!(data["detail"].as_str(), Some("LTT"));
        assert_eq!(data["detail_kind"].as_str(), Some("channel"));
        assert_eq!(data["browser"].as_str(), Some("Librewolf"));
        assert_eq!(data["site"].as_str(), Some("YouTube"));
    }

    /// Order independence + enrichment chain: the detail-bearing payload wins
    /// no matter where it sits in the queue. A multi-step chain (base →
    /// +browser → +detail/detail_kind) collapses to the single richest payload
    /// in BOTH queue orders, at max duration.
    #[test]
    fn merge_batch_detail_collapse_keeps_richer_regardless_of_order() {
        const BASE: &str = r#"{"site":"YouTube","url":"https://youtube.com/watch?v=x"}"#;
        const BROWSER: &str = r#"{"browser":"Librewolf","site":"YouTube","url":"https://youtube.com/watch?v=x"}"#;
        const RICH: &str = r#"{"browser":"Librewolf","detail":"LTT","detail_kind":"channel","site":"YouTube","url":"https://youtube.com/watch?v=x"}"#;

        // Chain in arrival order (base first) …
        let rows = vec![
            qrow(1, "aw-watcher-web", 1000, 500, BASE),
            qrow(2, "aw-watcher-web", 1000, 700, BROWSER),
            qrow(3, "aw-watcher-web", 1000, 900, RICH),
        ];
        let merged = merge_batch(&rows);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].duration_ms, 900);
        assert_eq!(merged[0].data.get("detail").and_then(Value::as_str), Some("LTT"));
        assert_eq!(merged[0].data.get("browser").and_then(Value::as_str), Some("Librewolf"));

        // … and in REVERSE queue order: the same single richest event.
        let reversed: Vec<QueuedEvent> = rows.iter().rev().cloned().collect();
        let merged_rev = merge_batch(&reversed);
        assert_eq!(merged_rev.len(), 1);
        assert_eq!(merged_rev[0].duration_ms, 900);
        assert_eq!(merged_rev[0].data.get("detail").and_then(Value::as_str), Some("LTT"));
        assert_eq!(merged_rev[0].data.get("browser").and_then(Value::as_str), Some("Librewolf"));

        // Richer-first pair: the detail-bearing row still wins over the later
        // pre-detail snapshot (duration max across both).
        let pair = vec![
            qrow(1, "aw-watcher-web", 2000, 300, RICH),
            qrow(2, "aw-watcher-web", 2000, 800, BASE),
        ];
        let merged_pair = merge_batch(&pair);
        assert_eq!(merged_pair.len(), 1);
        assert_eq!(merged_pair[0].duration_ms, 800);
        assert_eq!(merged_pair[0].data.get("detail").and_then(Value::as_str), Some("LTT"));
    }

    /// Guard: payloads that are NOT a late-detail pair stay separate even at
    /// the same ts — a changed detail value (a different event) and extra keys
    /// outside DETAIL_LIKE_KEYS must not collapse; the cache keeps both rows,
    /// so the relay must ship both.
    #[test]
    fn merge_batch_keeps_non_detail_same_ts_payloads_separate() {
        let rows = vec![
            qrow(1, "aw-watcher-web", 1000, 500, r#"{"detail":"OldChan","detail_kind":"channel","site":"YouTube","url":"https://youtube.com/watch?v=x"}"#),
            qrow(2, "aw-watcher-web", 1000, 900, r#"{"detail":"NewChan","detail_kind":"channel","site":"YouTube","url":"https://youtube.com/watch?v=x"}"#),
        ];
        let merged = merge_batch(&rows);
        assert_eq!(merged.len(), 2, "changed detail value = different event, must not collapse");

        let rows2 = vec![
            qrow(1, "aw-watcher-web", 2000, 500, r#"{"url":"https://youtube.com/watch?v=x"}"#),
            qrow(2, "aw-watcher-web", 2000, 900, r#"{"note":"x","url":"https://youtube.com/watch?v=x"}"#),
        ];
        let merged2 = merge_batch(&rows2);
        assert_eq!(merged2.len(), 2, "non-detail extra key must not collapse");
    }

    /// CONCURRENT MULTI-TAB web events: rows of two different tabs (different
    /// url/title at the SAME ts) ship as separate events — only a same-tab
    /// heartbeat repeat collapses into its own row (canonical key), never a
    /// different tab's row.
    #[test]
    fn merge_batch_keeps_concurrent_tab_rows_separate_and_collapses_same_tab_heartbeats() {
        const TAB_A: &str = r#"{"browser":"Librewolf","domain":"twitter.com","site":"X","title":"Home","url":"https://twitter.com/home"}"#;
        const TAB_B: &str = r#"{"browser":"Librewolf","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;
        let rows = vec![
            qrow(1, "aw-watcher-web", 1_000, 500, TAB_A),
            qrow(2, "aw-watcher-web", 1_000, 500, TAB_B),
            // Same-tab heartbeat of row 1, keys reordered → collapses into it.
            qrow(3, "aw-watcher-web", 1_000, 900, r#"{"url":"https://twitter.com/home","title":"Home","site":"X","domain":"twitter.com","browser":"Librewolf"}"#),
        ];
        let merged = merge_batch(&rows);
        assert_eq!(merged.len(), 2, "two concurrent tabs ship as two events");
        assert_eq!(merged[0].duration_ms, 900, "same-tab heartbeat collapsed at max duration");
        assert_eq!(merged[0].data.get("url").and_then(Value::as_str), Some("https://twitter.com/home"));
        assert_eq!(merged[1].data.get("url").and_then(Value::as_str), Some("https://www.youtube.com/watch?v=x"), "tab B row untouched");
    }

    /// Guard: rows of DIFFERENT tabs at the same ts never collapse — even on
    /// the same site where one payload happens to carry detail keys the other
    /// lacks (different url → NOT a late-detail pair).
    #[test]
    fn merge_batch_never_collapses_rows_of_different_tabs() {
        let rows = vec![
            qrow(1, "aw-watcher-web", 1_000, 500, r#"{"domain":"youtube.com","site":"YouTube","url":"https://www.youtube.com/watch?v=a"}"#),
            qrow(2, "aw-watcher-web", 1_000, 800, r#"{"detail":"LTT","detail_kind":"channel","domain":"youtube.com","site":"YouTube","url":"https://www.youtube.com/watch?v=b"}"#),
        ];
        let merged = merge_batch(&rows);
        assert_eq!(merged.len(), 2, "different-tab rows must not collapse");
        assert_eq!(merged[0].duration_ms, 500);
        assert_eq!(merged[1].duration_ms, 800);
        assert_eq!(merged[1].data.get("detail").and_then(Value::as_str), Some("LTT"));
    }

    /// Minimal canned server: every POST /api/v2/ingest answers 200 with the
    /// given JSON payload. Counts received ingest requests AND captures each
    /// request body (so tests can assert what the relay actually shipped).
    fn spawn_ingest_server(payload: &'static str) -> (String, u16, Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Read, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let bodies: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let hits_thread = hits.clone();
        let bodies_thread = bodies.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().take(8) {
                if let Ok(mut stream) = conn {
                    let hits = hits_thread.clone();
                    let bodies = bodies_thread.clone();
                    std::thread::spawn(move || {
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut content_length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            if let Some((name, value)) = line.split_once(':') {
                                if name.trim().to_ascii_lowercase() == "content-length" {
                                    content_length = value.trim().parse().unwrap_or(0);
                                }
                            }
                            if line == "\r\n" {
                                break;
                            }
                        }
                        let mut body = vec![0u8; content_length];
                        if content_length > 0 {
                            let _ = reader.read_exact(&mut body);
                        }
                        hits.fetch_add(1, Ordering::Relaxed);
                        bodies.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                            payload.len()
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        let _ = stream.flush();
                    });
                }
            }
        });
        ("127.0.0.1".to_string(), port, hits, bodies)
    }

    /// Open a uniquely-named temp DB for relay tests (mirrors db.rs's test_db).
    fn relay_test_db(name: &str) -> (Db, std::thread::JoinHandle<()>, std::path::PathBuf) {
        use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-relay-test-{}-{}-{}.db",
            name,
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        (db, handle, path)
    }

    fn cleanup_db_files(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    const DEVICE_DISABLED_PAYLOAD: &str =
        r#"{"paused":false,"inserted":0,"merged":0,"rejected":0,"device_disabled":true}"#;
    /// §5.6 paused-ingest shape: the server inserted NOTHING (it honors pause).
    const PAUSED_PAYLOAD: &str = r#"{"paused":true,"inserted":0,"merged":0,"rejected":0}"#;
    /// Accepted-batch shape: the server stored the rows (queue rows may delete).
    const INGEST_OK_PAYLOAD: &str =
        r#"{"paused":false,"inserted":1,"merged":0,"rejected":0,"device_disabled":false}"#;

    /// Seed one queued row, wire a relay task against the canned server config,
    /// and return (task, shutdown sender) so tests can end it gracefully.
    fn spawn_test_relay(db: &Db, host: String, port: u16, runtime: Arc<RuntimeFlags>) -> (tokio::task::JoinHandle<()>, mpsc::Sender<()>) {
        let mut cfg = crate::config::unit_test_config();
        cfg.server_host = host;
        cfg.server_port = port;
        cfg.api_key = "atk-test".to_string();
        let shared_cfg = SharedConfig::new(cfg);
        let (notify_tx, notify_rx) = mpsc::channel(1);
        let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
        let sink = Sink::new(db.clone(), notify_tx, runtime.clone());
        let task = tokio::spawn(run_relay(
            db.clone(),
            shared_cfg,
            "dev-test".to_string(),
            "TEST-PC".to_string(),
            "windows-x86_64".to_string(),
            0,
            "UTC".to_string(),
            runtime.clone(),
            sink,
            notify_rx,
            shutdown_rx,
        ));
        (task, shutdown_tx)
    }

    /// Wait (bounded ~5 s) for the canned server to receive ≥1 ingest POST.
    async fn wait_for_first_post(hits: &AtomicUsize) {
        let mut waited = 0u32;
        while hits.load(Ordering::Relaxed) == 0 && waited < 100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            waited += 1;
        }
        assert!(hits.load(Ordering::Relaxed) >= 1, "relay never posted to the server");
    }

    #[tokio::test]
    async fn device_disabled_holds_queue_rows() {
        // Audit finding 11: a 200 with device_disabled:true must NOT delete queue
        // rows — the server ignored the batch entirely (inserted 0), so deleting
        // them would silently drop buffered events. The queue is held for retry.
        let (host, port, hits, _bodies) = spawn_ingest_server(DEVICE_DISABLED_PAYLOAD);
        let (db, handle, path) = relay_test_db("disabled");
        db.record(
            "aw-watcher-window",
            vec![RawEvent {
                timestamp_ms: 1_000,
                duration_ms: 500,
                data: r#"{"app":"Chrome","title":"t"}"#.to_string(),
            }],
        )
        .await
        .unwrap();
        assert_eq!(db.queue_count(), 1);

        let runtime = Arc::new(RuntimeFlags::new());
        let (task, shutdown_tx) = spawn_test_relay(&db, host, port, runtime.clone());

        wait_for_first_post(&hits).await;

        // The queue is HELD: the ignored batch's rows are still queued …
        assert_eq!(db.queue_count(), 1);
        assert!(runtime.server_reachable());

        shutdown_tx.send(()).await.unwrap();
        let _ = task.await;

        // … and stay held even after the shutdown flush attempt (also disabled).
        assert_eq!(db.queue_count(), 1);

        drop(db);
        let _ = handle.join();
        cleanup_db_files(&path);
    }

    #[tokio::test]
    async fn paused_response_holds_queue_rows() {
        // A1 (mirror of the device_disabled hold): while the server is paused it
        // inserts NOTHING and answers `paused:true` — deleting queue rows would
        // silently drop buffered events. The queue is held until resume, and the
        // server-driven pause flag is recorded via the SERVER-only comparison (A5).
        let (host, port, hits, _bodies) = spawn_ingest_server(PAUSED_PAYLOAD);
        let (db, handle, path) = relay_test_db("paused");
        db.record(
            "aw-watcher-window",
            vec![RawEvent {
                timestamp_ms: 1_000,
                duration_ms: 500,
                data: r#"{"app":"Chrome","title":"t"}"#.to_string(),
            }],
        )
        .await
        .unwrap();
        assert_eq!(db.queue_count(), 1);

        let runtime = Arc::new(RuntimeFlags::new());
        let (task, shutdown_tx) = spawn_test_relay(&db, host, port, runtime.clone());

        wait_for_first_post(&hits).await;

        // The queue is HELD: the ignored batch's rows are still queued …
        assert_eq!(db.queue_count(), 1);
        assert!(runtime.server_reachable());
        // … and the server pause flag is recorded (server-only getter, A5).
        assert!(runtime.server_paused());
        assert!(runtime.paused());

        shutdown_tx.send(()).await.unwrap();
        let _ = task.await;

        // … still held after shutdown: a paused relay skips the final flush
        // (the server would ignore it), so rows survive for the next startup.
        assert_eq!(db.queue_count(), 1);

        drop(db);
        let _ = handle.join();
        cleanup_db_files(&path);
    }

    /// Detail-path trace (relay leg, LIVE): seed a cached YouTube /watch event
    /// carrying the extension's channel detail, run the REAL relay task against
    /// the capturing canned server, and assert the POSTed §5.4 body carries
    /// detail/detail_kind/browser/site exactly as cached — nothing is dropped
    /// between the local cache and the wire.
    #[tokio::test]
    async fn relay_posts_queued_web_event_with_detail_intact() {
        let (host, port, hits, bodies) = spawn_ingest_server(INGEST_OK_PAYLOAD);
        let (db, handle, path) = relay_test_db("detailrelay");
        db.record(
            "aw-watcher-web",
            vec![RawEvent {
                timestamp_ms: 1_000,
                duration_ms: 500,
                data: r#"{"browser":"Librewolf","detail":"LTT","detail_kind":"channel","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#.to_string(),
            }],
        )
        .await
        .unwrap();

        let runtime = Arc::new(RuntimeFlags::new());
        let (task, shutdown_tx) = spawn_test_relay(&db, host, port, runtime.clone());

        wait_for_first_post(&hits).await;
        // The body capture lands a hair after the hit counter — poll briefly.
        let mut waited = 0u32;
        let body = loop {
            if let Some(b) = bodies.lock().unwrap().first().cloned() {
                break b;
            }
            waited += 1;
            assert!(waited < 100, "relay never captured a request body");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        let parsed: Value = serde_json::from_str(&body).unwrap();
        let ev = &parsed["events"][0];
        assert_eq!(ev["bucket"].as_str(), Some("aw-watcher-web"));
        assert_eq!(ev["data"]["detail"].as_str(), Some("LTT"));
        assert_eq!(ev["data"]["detail_kind"].as_str(), Some("channel"));
        assert_eq!(ev["data"]["browser"].as_str(), Some("Librewolf"));
        assert_eq!(ev["data"]["site"].as_str(), Some("YouTube"));
        assert_eq!(ev["data"]["domain"].as_str(), Some("youtube.com"));

        shutdown_tx.send(()).await.unwrap();
        let _ = task.await;

        drop(db);
        let _ = handle.join();
        cleanup_db_files(&path);
    }

    /// Detail-path trace (relay leg, LIVE, late-detail): the cache first stores
    /// the detail-less base event, then the detail-bearing re-emit MERGES into
    /// it (richer data wins — the agent popup shows the channel). The queue
    /// holds BOTH raw rows; the relay must ship the RICHER one: the captured
    /// POST body carries ONE web event with detail/detail_kind at max
    /// duration — never the pre-detail snapshot.
    #[tokio::test]
    async fn relay_posts_late_detail_web_event_with_detail_intact() {
        let (host, port, hits, bodies) = spawn_ingest_server(INGEST_OK_PAYLOAD);
        let (db, handle, path) = relay_test_db("latedetailrelay");
        let base = r#"{"browser":"Librewolf","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;
        let rich = r#"{"browser":"Librewolf","detail":"LTT","detail_kind":"channel","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#;
        db.record(
            "aw-watcher-web",
            vec![RawEvent { timestamp_ms: 1_000, duration_ms: 500, data: base.to_string() }],
        )
        .await
        .unwrap();
        // Late-detail arrival: SAME ts, richer data → cache merges into ONE
        // richer row; the queue keeps both raw rows.
        let (ins, mer) = db
            .record(
                "aw-watcher-web",
                vec![RawEvent { timestamp_ms: 1_000, duration_ms: 900, data: rich.to_string() }],
            )
            .await
            .unwrap();
        assert_eq!((ins, mer), (0, 1));
        assert_eq!(db.queue_count(), 2);
        // The queue carries the detail-bearing row (not just the snapshot).
        let peeked = db.peek_queue(10).unwrap();
        assert!(
            peeked.iter().any(|r| r.data.contains("\"detail\":\"LTT\"")),
            "queue must carry the detail-bearing re-emit"
        );

        let runtime = Arc::new(RuntimeFlags::new());
        let (task, shutdown_tx) = spawn_test_relay(&db, host, port, runtime.clone());

        wait_for_first_post(&hits).await;
        // The body capture lands a hair after the hit counter — poll briefly.
        let mut waited = 0u32;
        let body = loop {
            if let Some(b) = bodies.lock().unwrap().first().cloned() {
                break b;
            }
            waited += 1;
            assert!(waited < 100, "relay never captured a request body");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        let parsed: Value = serde_json::from_str(&body).unwrap();
        let events = parsed["events"].as_array().unwrap();
        assert_eq!(events.len(), 1, "pre-detail snapshot + detail re-emit must ship as ONE richer event");
        let ev = &events[0];
        assert_eq!(ev["bucket"].as_str(), Some("aw-watcher-web"));
        assert_eq!(ev["timestamp_ms"].as_i64(), Some(1_000));
        assert_eq!(ev["duration_ms"].as_i64(), Some(900)); // max(500, 900)
        assert_eq!(ev["data"]["detail"].as_str(), Some("LTT"));
        assert_eq!(ev["data"]["detail_kind"].as_str(), Some("channel"));
        assert_eq!(ev["data"]["browser"].as_str(), Some("Librewolf"));
        assert_eq!(ev["data"]["site"].as_str(), Some("YouTube"));
        assert_eq!(ev["data"]["domain"].as_str(), Some("youtube.com"));

        shutdown_tx.send(()).await.unwrap();
        let _ = task.await;

        drop(db);
        let _ = handle.join();
        cleanup_db_files(&path);
    }

    /// §18 combined relay leg: the window watcher emits NON-browser app rows
    /// only and the extension feeds web rows — the relay must ship BOTH buckets
    /// together in one §5.4 payload, verbatim. No browser-app window row can
    /// exist (the watcher never emits one), so the combined payload is app +
    /// web only.
    #[tokio::test]
    async fn relay_ships_combined_app_and_web_rows() {
        let (host, port, hits, bodies) = spawn_ingest_server(INGEST_OK_PAYLOAD);
        let (db, handle, path) = relay_test_db("combined");
        db.record(
            "aw-watcher-window",
            vec![RawEvent {
                timestamp_ms: 1_000,
                duration_ms: 500,
                data: r#"{"app":"Word","title":"doc","exe":"winword.exe"}"#.to_string(),
            }],
        )
        .await
        .unwrap();
        db.record(
            "aw-watcher-web",
            vec![RawEvent {
                timestamp_ms: 2_000,
                duration_ms: 300,
                data: r#"{"browser":"Librewolf","domain":"youtube.com","site":"YouTube","title":"vid","url":"https://www.youtube.com/watch?v=x"}"#.to_string(),
            }],
        )
        .await
        .unwrap();

        let runtime = Arc::new(RuntimeFlags::new());
        let (task, shutdown_tx) = spawn_test_relay(&db, host, port, runtime.clone());

        wait_for_first_post(&hits).await;
        // The body capture lands a hair after the hit counter — poll briefly.
        let mut waited = 0u32;
        let body = loop {
            if let Some(b) = bodies.lock().unwrap().first().cloned() {
                break b;
            }
            waited += 1;
            assert!(waited < 100, "relay never captured a request body");
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        let parsed: Value = serde_json::from_str(&body).unwrap();
        let events = parsed["events"].as_array().unwrap();
        assert_eq!(events.len(), 2, "both buckets ship together");

        let win = events.iter().find(|e| e["bucket"].as_str() == Some("aw-watcher-window")).expect("app row ships");
        assert_eq!(win["data"]["app"].as_str(), Some("Word"));
        assert_eq!(win["duration_ms"].as_i64(), Some(500));

        let web = events.iter().find(|e| e["bucket"].as_str() == Some("aw-watcher-web")).expect("web row ships");
        assert_eq!(web["data"]["site"].as_str(), Some("YouTube"));
        assert_eq!(web["data"]["detail_kind"].as_str(), None);
        assert_eq!(web["duration_ms"].as_i64(), Some(300));

        // No browser-app window row ever ships (the watcher never emits one).
        assert!(!events.iter().any(|e| {
            e["bucket"].as_str() == Some("aw-watcher-window")
                && matches!(e["data"]["exe"].as_str(), Some("chrome.exe") | Some("firefox.exe") | Some("librewolf.exe"))
        }));

        shutdown_tx.send(()).await.unwrap();
        let _ = task.await;

        drop(db);
        let _ = handle.join();
        cleanup_db_files(&path);
    }
}