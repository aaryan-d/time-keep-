//! Forwarding to the main server (plan §3.2): buffer local events → flush every
//! ~10 s or when ≥50 rows are pending → POST /api/v2/ingest with the agent's
//! API key. Failures keep the rows in the persisted `forward_queue` table and
//! retry with exponential backoff (1 s → 60 s cap); the queue is retried on
//! startup (first tick fires immediately) and periodically thereafter.
//!
//! Also hosts: the pause poller (GET /api/v2/pause every ~30 s), the pure
//! backoff/merge helpers (unit-tested), and the `Sink` emit path shared by the
//! watchers and the local ingest endpoint.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

use crate::config::{Config, RuntimeFlags};
use crate::db::{Db, QueuedEvent, RawEvent};
use crate::http_client;

/// Flush cadence when the server is reachable.
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(10);
/// Flush as soon as this many events are pending since the last flush attempt.
pub const FLUSH_ROW_TRIGGER: usize = 50;
/// Max queue rows taken per relay POST (client-side merged first).
pub const MAX_BATCH_ROWS: i64 = 500;
/// Pause state poll cadence.
pub const PAUSE_POLL_INTERVAL: Duration = Duration::from_secs(30);

const INGEST_TIMEOUT: Duration = Duration::from_secs(10);
const PAUSE_TIMEOUT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------
// Sink — the emit path used by watchers and the local ingest endpoint
// ---------------------------------------------------------------------------

/// Emits events into the local cache + forward queue, and pings the relay task
/// once ≥ FLUSH_ROW_TRIGGER rows are pending since the last flush attempt.
#[derive(Clone)]
pub struct Sink {
    db: Db,
    pending: Arc<AtomicUsize>,
    notify: mpsc::Sender<()>,
}

impl Sink {
    pub fn new(db: Db, notify: mpsc::Sender<()>) -> Self {
        Self { db, pending: Arc::new(AtomicUsize::new(0)), notify }
    }

    /// Fire-and-forget emit (watchers): cache-merge + queue append.
    pub fn emit(&self, bucket: &str, event: RawEvent) {
        self.db.record_fire_forget(bucket, event);
        self.note_pending(1);
    }

    /// Awaited batch emit (extension ingest): returns exact (inserted, merged).
    pub async fn emit_batch(&self, bucket: &str, events: Vec<RawEvent>) -> Result<(usize, usize), String> {
        let n = events.len();
        let counts = self.db.record(bucket, events).await?;
        self.note_pending(n);
        Ok(counts)
    }

    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }

    /// Latest cached event of a bucket (used by the idle watcher to clamp its
    /// seed timestamp against previously recorded events).
    pub fn last_event(&self, bucket: &str) -> Result<Option<crate::db::EventRow>, String> {
        self.db.last_event(bucket)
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

/// Collapse duplicate heartbeats within a queue batch: same (bucket,
/// timestamp_ms, data) → keep first-seen order with `max(duration_ms)`. The
/// server re-merges on its side; this only keeps payloads small after long
/// offline periods. Pure function — unit-tested.
pub fn merge_batch(rows: &[QueuedEvent]) -> Vec<MergedEvent> {
    use std::collections::HashMap;

    let mut index: HashMap<(String, i64, String), usize> = HashMap::new();
    let mut out: Vec<MergedEvent> = Vec::with_capacity(rows.len());

    for row in rows {
        let key = (row.bucket.clone(), row.timestamp_ms, row.data.clone());
        match index.get(&key) {
            Some(&pos) => {
                out[pos].duration_ms = out[pos].duration_ms.max(row.duration_ms);
            }
            None => {
                index.insert(key, out.len());
                out.push(MergedEvent {
                    bucket: row.bucket.clone(),
                    timestamp_ms: row.timestamp_ms,
                    duration_ms: row.duration_ms,
                    data: parse_data(&row.data),
                });
            }
        }
    }
    out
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
/// shutdown signal (which triggers one final best-effort flush).
pub fn spawn_relay(
    db: Db,
    cfg: Arc<Config>,
    device_id: String,
    hostname: String,
    os: String,
    runtime: Arc<RuntimeFlags>,
    sink: Sink,
    notify_rx: mpsc::Receiver<()>,
    shutdown_rx: mpsc::Receiver<()>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        run_relay(db, cfg, device_id, hostname, os, runtime, sink, notify_rx, shutdown_rx).await
    })
}

async fn run_relay(
    db: Db,
    cfg: Arc<Config>,
    device_id: String,
    hostname: String,
    os: String,
    runtime: Arc<RuntimeFlags>,
    sink: Sink,
    mut notify_rx: mpsc::Receiver<()>,
    mut shutdown_rx: mpsc::Receiver<()>,
) {
    let mut tick = interval(FLUSH_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut failures: u32 = 0;
    let mut backoff_until = Instant::now(); // first attempt is immediate (startup retry)
    let mut shutting_down = false;

    loop {
        // Wait for a flush trigger: cadence tick, ≥50-row ping, or shutdown.
        tokio::select! {
            _ = tick.tick() => {}
            maybe = notify_rx.recv() => match maybe {
                Some(_) => {}
                None => return, // relay channel dropped → exit
            },
            maybe = shutdown_rx.recv() => {
                let _ = maybe;
                shutting_down = true;
            }
        }
        // Collapse notification bursts into a single flush.
        while notify_rx.try_recv().is_ok() {}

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
            let body = build_ingest_body(&device_id, &hostname, &os, &merged);
            // The shutdown flush gets a slightly shorter leash than steady-state
            // (bounded Ctrl+C exit); rows that don't confirm stay persisted and
            // retry on next startup.
            let timeout = if shutting_down { Duration::from_secs(6) } else { INGEST_TIMEOUT };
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
                    // Honor the pause flag the server may return (§5.4).
                    if let Ok(v) = serde_json::from_str::<Value>(&resp.body) {
                        if v.get("paused").and_then(Value::as_bool) == Some(true) && !runtime.paused() {
                            runtime.set_paused(true);
                            println!("[relay] server reports paused — capture suspended");
                        }
                    }
                    let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
                    if let Err(e) = db.queue_delete(ids).await {
                        eprintln!("[relay] queue delete failed: {e}");
                    }
                    if failures > 0 {
                        println!("[relay] server reachable again — relay recovered");
                    }
                    failures = 0;
                    runtime.set_server_reachable(true);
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
fn build_ingest_body(device_id: &str, hostname: &str, os: &str, events: &[MergedEvent]) -> String {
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
        "device": { "id": device_id, "hostname": hostname, "os": os },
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

pub fn spawn_pause_poller(cfg: Arc<Config>, runtime: Arc<RuntimeFlags>) -> JoinHandle<()> {
    tokio::spawn(async move { pause_poll_loop(cfg, runtime).await })
}

async fn pause_poll_loop(cfg: Arc<Config>, runtime: Arc<RuntimeFlags>) {
    if cfg.api_key.is_empty() {
        eprintln!("[pause] no api_key configured — pause polling disabled (agent stays unpaused)");
        return;
    }

    let mut tick = interval(PAUSE_POLL_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut auth_warned_at: Option<Instant> = None;
    let mut down_logged = 0u32;

    loop {
        tick.tick().await;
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
                        if paused != runtime.paused() {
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
        let body: Value = serde_json::from_str(&build_ingest_body("dev1", "pc", "windows-x86_64", &merged)).unwrap();

        // device block exactly as server/src/api/ingest.rs DeviceBody expects.
        assert_eq!(body["device"]["id"].as_str(), Some("dev1"));
        assert_eq!(body["device"]["hostname"].as_str(), Some("pc"));
        assert_eq!(body["device"]["os"].as_str(), Some("windows-x86_64"));

        let events = body["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["bucket"].as_str(), Some("aw-watcher-web"));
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
}