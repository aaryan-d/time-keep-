//! Local HTTP server for extensions + health (plan §6): the v1-shaped endpoints
//! on 127.0.0.1 so existing extensions keep working without changes.
//!
//! - POST /api/v1/buckets/:id/events — batch ingest → {inserted, merged}
//!   (cached locally with heartbeat merge + queued for server relay).
//! - GET  /api/v1/current            — from the local cache (no round-trip).
//! - GET  /api/v1/summary            — from the local cache (default: last 24 h).
//! - GET  /health                    — tiny agent status.
//! - GET  /api/v1/health             — v1 alias {ok:true} for old popup code.
//!
//! CORS is permissive on everything (safe: loopback-bound, no UI served).

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tower_http::cors::CorsLayer;

use crate::config::RuntimeFlags;
use crate::db::{Db, EventRow, RawEvent};
use crate::names;
use crate::relay::Sink;
use crate::win32;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const AGENT_NAME: &str = "activity-timer-agent";

const BUCKET_WINDOW: &str = "aw-watcher-window";
const BUCKET_AFK: &str = "aw-watcher-afk";
const BUCKET_WEB: &str = "aw-watcher-web";
const DAY_MS: i64 = 86_400_000;

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub sink: Sink,
    pub runtime: Arc<RuntimeFlags>,
    pub device_id: String,
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/current", get(current))
        .route("/summary", get(summary))
        .route("/buckets/:id/events", post(ingest_events))
        .route("/health", get(v1_health_alias));

    Router::new()
        .route("/health", get(health))
        .nest("/api/v1", api)
        // Permissive CORS — extensions get random moz-extension:// and
        // chrome-extension:// origins; safe because we bind 127.0.0.1 only.
        .layer(CorsLayer::permissive())
        .fallback(not_found)
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------

/// GET /health — tiny agent status (plan §6).
async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "agent": AGENT_NAME,
        "version": VERSION,
        "server_reachable": state.runtime.server_reachable(),
        "queued_events": state.db.queue_count(),
        "paused": state.runtime.paused(),
        "device_id": state.device_id,
    }))
}

/// GET /api/v1/health — v1 alias kept for old popup code.
async fn v1_health_alias() -> Json<Value> {
    Json(json!({ "ok": true }))
}

// ---------------------------------------------------------------------------
// POST /api/v1/buckets/:id/events — batch ingest (extension shape)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct IngestBody {
    events: Vec<IngestEvent>,
}

#[derive(Debug, Deserialize)]
struct IngestEvent {
    timestamp_ms: i64,
    duration_ms: i64,
    #[serde(default)]
    data: Option<Value>,
}

async fn ingest_events(State(state): State<AppState>, Path(id): Path<String>, Json(body): Json<IngestBody>) -> Response {
    // Paused → refuse so extensions keep their own buffer and retry later
    // (nothing is captured or forwarded while paused).
    if state.runtime.paused() {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "tracking is paused" })),
        )
            .into_response();
    }

    if body.events.is_empty() {
        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "error": "events array is empty" }))).into_response();
    }

    let mut raw_events = Vec::with_capacity(body.events.len());
    for ev in &body.events {
        if ev.duration_ms < 0 {
            // Pinned (§13): reject negative durations with 400.
            return (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "error": "negative duration_ms" }))).into_response();
        }
        let mut data = match &ev.data {
            Some(Value::Object(map)) => map.clone(),
            Some(_) | None => Map::new(),
        };
        // Local enrichment for browser events: add domain/site from url (the
        // server re-enriches on relay; deterministic output keeps merge stable).
        if id == BUCKET_WEB {
            enrich_web_event(&mut data);
        }
        raw_events.push(RawEvent {
            timestamp_ms: ev.timestamp_ms,
            duration_ms: ev.duration_ms,
            data: Value::Object(data).to_string(),
        });
    }

    match state.sink.emit_batch(&id, raw_events).await {
        Ok((inserted, merged)) => Json(json!({ "inserted": inserted, "merged": merged })).into_response(),
        Err(e) => err500(&e),
    }
}

/// Add `domain`/`site` to a web event's data when a `url` is present and the
/// fields are missing. Mutates in place; deterministic output keeps heartbeat
/// merge equality stable. (Ported from v1.)
fn enrich_web_event(data: &mut Map<String, Value>) {
    let url = match data.get("url").and_then(Value::as_str) {
        Some(u) => u.to_string(),
        None => return,
    };
    if !data.contains_key("domain") {
        if let Some(domain) = names::domain_from_url(&url) {
            data.insert("domain".into(), json!(domain));
        }
    }
    if !data.contains_key("site") {
        let domain = data.get("domain").and_then(Value::as_str).unwrap_or("").to_string();
        if !domain.is_empty() {
            data.insert("site".into(), json!(names::site_from_domain(&domain)));
        }
    }
}

// ---------------------------------------------------------------------------
// GET /api/v1/current — from the local cache (fast, no server round-trip)
// ---------------------------------------------------------------------------

async fn current(State(state): State<AppState>) -> Response {
    let window = match state.db.last_event(BUCKET_WINDOW) {
        Ok(e) => e,
        Err(e) => return err500(&e),
    };
    let web = match state.db.last_event(BUCKET_WEB) {
        Ok(e) => e,
        Err(e) => return err500(&e),
    };
    let afk = match state.db.last_event(BUCKET_AFK) {
        Ok(e) => e,
        Err(e) => return err500(&e),
    };

    // An ongoing idle event that is the most recent activity → type "idle".
    let afk_is_idle_ongoing = afk.as_ref().is_some_and(|a| {
        a.data.get("status").and_then(Value::as_str) == Some("idle")
            && window.as_ref().is_none_or(|w| a.timestamp_ms >= w.timestamp_ms)
            && web.as_ref().is_none_or(|w| a.timestamp_ms >= w.timestamp_ms)
    });

    let mut out = json!({
        "type": Value::Null,
        "app": Value::Null,
        "title": Value::Null,
        "exe": Value::Null,
        "url": Value::Null,
        "domain": Value::Null,
        "site": Value::Null,
        "since_ms": Value::Null,
        "duration_ms": Value::Null,
    });

    if afk_is_idle_ongoing {
        let a = afk.unwrap();
        out["type"] = json!("idle");
        out["since_ms"] = json!(a.timestamp_ms);
        out["duration_ms"] = json!(a.duration_ms);
        return Json(out).into_response();
    }

    let prefer_window = match (&window, &web) {
        (Some(w), Some(b)) => w.timestamp_ms >= b.timestamp_ms,
        (Some(_), None) => true,
        _ => false,
    };

    if prefer_window {
        if let Some(w) = window {
            out["type"] = json!("app");
            fill_data_fields(&mut out, &w.data, &["app", "title", "exe"]);
            out["since_ms"] = json!(w.timestamp_ms);
            out["duration_ms"] = json!(w.duration_ms);
        }
    } else if let Some(b) = web {
        out["type"] = json!("browser");
        fill_data_fields(&mut out, &b.data, &["url", "domain", "site", "title"]);
        out["since_ms"] = json!(b.timestamp_ms);
        out["duration_ms"] = json!(b.duration_ms);
    }

    Json(out).into_response()
}

fn fill_data_fields(out: &mut Value, data: &Value, keys: &[&str]) {
    for key in keys {
        if let Some(v) = data.get(*key) {
            out[*key] = v.clone();
        }
    }
}

// ---------------------------------------------------------------------------
// GET /api/v1/summary — from the local cache (default: last 24 h, plan §6)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct SummaryQuery {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
}

async fn summary(State(state): State<AppState>, Query(q): Query<SummaryQuery>) -> Response {
    let now = win32::now_ms();
    // Default range: rolling 24 h (plan §6 — answers instantly from cache).
    let start = q.start_ms.unwrap_or_else(|| now.saturating_sub(DAY_MS));
    let end = q.end_ms.unwrap_or(now);
    if end < start {
        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "error": "end_ms before start_ms" }))).into_response();
    }

    let events = match state.db.all_events_in_range(start, end) {
        Ok(e) => e,
        Err(e) => return err500(&e),
    };

    Json(summarize(&events, start, end)).into_response()
}

/// Aggregate cached events into the pinned v1 summary shape. Pure function
/// (testable). Ported from v1.
fn summarize(events: &[EventRow], start_ms: i64, end_ms: i64) -> Value {
    let mut idle_ms: i64 = 0;
    let mut total_ms: i64 = 0; // active time (window + web buckets)
    let mut by_app: HashMap<String, i64> = HashMap::new();
    let mut by_site: HashMap<String, (String, i64)> = HashMap::new(); // site → (domain, ms)
    let mut timeline_raw: Vec<(i64, i64, String, String)> = vec![]; // (start, end, type, name)

    for ev in events {
        // Clip to the requested range.
        let ts = ev.timestamp_ms.max(start_ms);
        let end = (ev.timestamp_ms + ev.duration_ms).min(end_ms);
        if end <= ts {
            continue;
        }
        let dur = end - ts;

        match ev.bucket_id.as_str() {
            BUCKET_AFK => {
                if ev.data.get("status").and_then(Value::as_str) == Some("idle") {
                    idle_ms += dur;
                    timeline_raw.push((ts, end, "idle".into(), "idle".into()));
                }
            }
            BUCKET_WEB => {
                total_ms += dur;
                let site = ev.data.get("site").and_then(Value::as_str).unwrap_or("");
                let domain = ev.data.get("domain").and_then(Value::as_str).unwrap_or("");
                let name = if !site.is_empty() {
                    site.to_string()
                } else if !domain.is_empty() {
                    domain.to_string()
                } else {
                    "unknown".to_string()
                };
                by_site.entry(name.clone()).or_insert((domain.to_string(), 0)).1 += dur;
                timeline_raw.push((ts, end, "browser".into(), name));
            }
            _ => {
                // Window bucket (and anything else) counts as app activity.
                total_ms += dur;
                let name = ev.data.get("app").and_then(Value::as_str).unwrap_or("unknown").to_string();
                *by_app.entry(name.clone()).or_insert(0) += dur;
                timeline_raw.push((ts, end, "app".into(), name));
            }
        }
    }

    let mut by_app_vec: Vec<(String, i64)> = by_app.into_iter().collect();
    by_app_vec.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut by_site_vec: Vec<(String, (String, i64))> = by_site.into_iter().collect();
    by_site_vec.sort_by(|a, b| b.1 .1.cmp(&a.1 .1).then(a.0.cmp(&b.0)));

    let timeline = merge_intervals(timeline_raw);

    json!({
        "start_ms": start_ms,
        "end_ms": end_ms,
        "total_ms": total_ms,
        "idle_ms": idle_ms,
        "by_app": by_app_vec.into_iter().map(|(name, ms)| json!({ "name": name, "ms": ms })).collect::<Vec<_>>(),
        "by_site": by_site_vec.into_iter().map(|(name, (domain, ms))| json!({ "name": name, "domain": domain, "ms": ms })).collect::<Vec<_>>(),
        "timeline": timeline.into_iter().map(|(s, e, t, n)| json!({ "start_ms": s, "end_ms": e, "type": t, "name": n })).collect::<Vec<_>>(),
    })
}

/// Sort by start and merge adjacent intervals with the same (type, name).
fn merge_intervals(mut items: Vec<(i64, i64, String, String)>) -> Vec<(i64, i64, String, String)> {
    items.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut out: Vec<(i64, i64, String, String)> = Vec::with_capacity(items.len());
    for (start, end, kind, name) in items {
        match out.last_mut() {
            Some(last) if last.2 == kind && last.3 == name && start <= last.1 => {
                last.1 = last.1.max(end);
            }
            _ => out.push((start, end, kind, name)),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Fallback + helpers
// ---------------------------------------------------------------------------

async fn not_found() -> Response {
    (axum::http::StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response()
}

fn err500(msg: &str) -> Response {
    (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": msg }))).into_response()
}

// ---------------------------------------------------------------------------
// Tests: enrichment + summary aggregation + endpoint behavior via the router
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};
    use tower::ServiceExt; // oneshot

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    fn test_state(name: &str) -> (AppState, std::thread::JoinHandle<()>, PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-api-test-{}-{}-{}.db",
            name,
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        let (db, handle) = Db::open(&path).expect("open test db");
        let (notify_tx, notify_rx) = tokio::sync::mpsc::channel(1);
        drop(notify_rx); // relay not running in unit tests; Sink pings are no-ops
        let runtime = Arc::new(RuntimeFlags::new());
        let state = AppState {
            db: db.clone(),
            sink: Sink::new(db, notify_tx),
            runtime,
            device_id: "test-device".to_string(),
        };
        (state, handle, path)
    }

    fn cleanup(path: &PathBuf) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    async fn body_json(resp: Response) -> Value {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn get_req(uri: &str) -> axum::http::Request<Body> {
        axum::http::Request::builder().uri(uri).body(Body::empty()).unwrap()
    }

    fn post_events_req(bucket: &str, body: Value) -> axum::http::Request<Body> {
        axum::http::Request::builder()
            .method("POST")
            .uri(format!("/api/v1/buckets/{bucket}/events"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn ingest_current_summary_from_cache() {
        let (state, handle, path) = test_state("current");
        let app = router(state.clone());
        let now = win32::now_ms();

        // Window event via the extension-shaped endpoint. The event sits
        // entirely in the past ([now-10s, now-1s]) so summary clipping is
        // deterministic regardless of how long the test takes.
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": now - 10_000, "duration_ms": 5_000, "data": { "app": "Chrome", "title": "repo", "exe": "chrome.exe" } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let v = body_json(resp).await;
        assert_eq!(v["inserted"].as_u64(), Some(1));
        assert_eq!(v["merged"].as_u64(), Some(0));

        // Heartbeat with same ts+data → merged, duration extended.
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": now - 10_000, "duration_ms": 9_000, "data": { "app": "Chrome", "title": "repo", "exe": "chrome.exe" } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        let v = body_json(resp).await;
        assert_eq!(v["merged"].as_u64(), Some(1));

        // /current answers from the cache (no server involved).
        let resp = app.clone().oneshot(get_req("/api/v1/current")).await.unwrap();
        assert_eq!(resp.status(), 200);
        let cur = body_json(resp).await;
        assert_eq!(cur["type"].as_str(), Some("app"));
        assert_eq!(cur["app"].as_str(), Some("Chrome"));
        assert_eq!(cur["duration_ms"].as_i64(), Some(9_000));

        // /summary (default last 24 h) includes the tracked time: exactly 9 s.
        let resp = app.clone().oneshot(get_req("/api/v1/summary")).await.unwrap();
        let s = body_json(resp).await;
        assert_eq!(s["total_ms"].as_i64(), Some(9_000));
        assert_eq!(s["by_app"][0]["name"].as_str(), Some("Chrome"));

        // Drop the router FIRST: it holds a Db clone (writer-channel sender);
        // joining the writer thread before that would deadlock.
        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn web_ingest_is_enriched_locally() {
        let (state, handle, path) = test_state("enrich");
        let app = router(state.clone());
        let now = win32::now_ms();

        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now, "duration_ms": 0, "data": { "url": "https://github.com/aaryan-d/time-keep-", "title": "repo" } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["domain"].as_str(), Some("github.com"));
        assert_eq!(cur["site"].as_str(), Some("GitHub"));

        drop(app); // router holds a Db clone — drop before joining the writer
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn health_endpoints_shapes() {
        let (state, handle, path) = test_state("health");
        let app = router(state.clone());

        let resp = app.clone().oneshot(get_req("/health")).await.unwrap();
        assert_eq!(resp.status(), 200);
        let h = body_json(resp).await;
        assert_eq!(h["ok"].as_bool(), Some(true));
        assert_eq!(h["agent"].as_str(), Some("activity-timer-agent"));
        assert_eq!(h["device_id"].as_str(), Some("test-device"));
        assert_eq!(h["queued_events"].as_u64(), Some(0));
        assert_eq!(h["paused"].as_bool(), Some(false));
        assert!(h.get("server_reachable").is_some());
        assert!(h.get("version").is_some());

        let resp = app.oneshot(get_req("/api/v1/health")).await.unwrap();
        let v = body_json(resp).await;
        assert_eq!(v, json!({ "ok": true }));

        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn paused_agent_refuses_ingest_with_503() {
        let (state, handle, path) = test_state("paused");
        state.runtime.set_paused(true);
        let app = router(state.clone());

        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": win32::now_ms(), "duration_ms": 0, "data": { "app": "X" } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 503);

        // /health marks paused.
        let h = body_json(app.clone().oneshot(get_req("/health")).await.unwrap()).await;
        assert_eq!(h["paused"].as_bool(), Some(true));

        drop(app); // router holds a Db clone — drop before joining the writer
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn negative_duration_is_400_and_empty_batch_is_400() {
        let (state, handle, path) = test_state("validation");
        let app = router(state.clone());

        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": 1000, "duration_ms": -5, "data": {} }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 400);

        let req = post_events_req(BUCKET_WINDOW, json!({ "events": [] }));
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 400);

        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[test]
    fn enrichment_adds_domain_and_site() {
        let mut data = Map::new();
        data.insert("url".into(), json!("https://github.com/org/repo"));
        data.insert("title".into(), json!("repo"));
        enrich_web_event(&mut data);
        assert_eq!(data.get("domain").and_then(Value::as_str), Some("github.com"));
        assert_eq!(data.get("site").and_then(Value::as_str), Some("GitHub"));
    }

    #[test]
    fn enrichment_respects_existing_fields() {
        let mut data = Map::new();
        data.insert("url".into(), json!("https://example.com/x"));
        data.insert("site".into(), json!("My Site"));
        enrich_web_event(&mut data);
        assert_eq!(data.get("domain").and_then(Value::as_str), Some("example.com"));
        assert_eq!(data.get("site").and_then(Value::as_str), Some("My Site")); // not overwritten
    }

    #[test]
    fn summary_aggregates_and_merges() {
        let events = vec![
            EventRow {
                id: 1, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 100, duration_ms: 200,
                data: json!({"app": "Chrome", "title": "a"}),
            },
            // Adjacent same-app interval → merged in timeline.
            EventRow {
                id: 2, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 300, duration_ms: 200,
                data: json!({"app": "Chrome", "title": "b"}),
            },
            EventRow {
                id: 3, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 500, duration_ms: 100,
                data: json!({"app": "Firefox", "title": "c"}),
            },
            EventRow {
                id: 4, bucket_id: BUCKET_WEB.into(), timestamp_ms: 700, duration_ms: 300,
                data: json!({"site": "GitHub", "domain": "github.com"}),
            },
            EventRow {
                id: 5, bucket_id: BUCKET_AFK.into(), timestamp_ms: 400, duration_ms: 100,
                data: json!({"status": "idle"}),
            },
        ];

        let v = summarize(&events, 0, 2000);
        assert_eq!(v["total_ms"].as_i64(), Some(800)); // 200+200+100+300 (idle excluded)
        assert_eq!(v["idle_ms"].as_i64(), Some(100));

        let by_app = v["by_app"].as_array().unwrap();
        assert_eq!(by_app[0]["name"].as_str(), Some("Chrome"));
        assert_eq!(by_app[0]["ms"].as_i64(), Some(400));

        let by_site = v["by_site"].as_array().unwrap();
        assert_eq!(by_site[0]["name"].as_str(), Some("GitHub"));
        assert_eq!(by_site[0]["domain"].as_str(), Some("github.com"));

        // Timeline: Chrome merged into one interval [100, 500].
        let timeline = v["timeline"].as_array().unwrap();
        let chrome = timeline.iter().find(|t| t["name"].as_str() == Some("Chrome")).unwrap();
        assert_eq!(chrome["start_ms"].as_i64(), Some(100));
        assert_eq!(chrome["end_ms"].as_i64(), Some(500));
    }

    #[test]
    fn summary_clips_to_range() {
        let events = vec![EventRow {
            id: 1, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: -50, duration_ms: 200,
            data: json!({"app": "Chrome"}),
        }];
        let v = summarize(&events, 0, 100);
        assert_eq!(v["total_ms"].as_i64(), Some(100)); // clipped from -50..150 to 0..100
    }

    #[test]
    fn merge_intervals_is_order_insensitive() {
        let items = vec![
            (300i64, 400i64, "app".to_string(), "A".to_string()),
            (100i64, 200i64, "app".to_string(), "A".to_string()),
            (200i64, 300i64, "app".to_string(), "B".to_string()),
        ];
        let merged = merge_intervals(items);
        assert_eq!(merged.len(), 3); // A, B, A — not adjacent same-name
        assert_eq!(merged[0].0, 100);

        let touching = vec![
            (100i64, 200i64, "app".to_string(), "A".to_string()),
            (200i64, 300i64, "app".to_string(), "A".to_string()),
        ];
        let merged = merge_intervals(touching);
        assert_eq!(merged.len(), 1);
        assert_eq!((merged[0].0, merged[0].1), (100, 300));
    }
}