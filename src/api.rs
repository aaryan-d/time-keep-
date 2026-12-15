//! REST API per plan.md §3.3 (pinned contract) + embedded static UI.
//!
//! All timestamps are epoch milliseconds. Buckets are auto-created on first
//! event. Heartbeat merge happens in the DB write path (see db.rs).

use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::{Path, Query, Request, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tower_http::cors::CorsLayer;

use crate::config::Config;
use crate::db::{Db, EventRow, RawEvent};
use crate::names;
use crate::win32;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const BUCKET_WINDOW: &str = "aw-watcher-window";
const BUCKET_AFK: &str = "aw-watcher-afk";
const BUCKET_WEB: &str = "aw-watcher-web";

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub config: Arc<Config>,
    pub port: u16,
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/health", get(health))
        .route("/current", get(current))
        .route("/buckets", get(list_buckets))
        .route("/buckets/:id/events", post(ingest_events).get(get_bucket_events).delete(delete_bucket_events))
        .route("/summary", get(summary))
        .route("/info", get(info))
        .route("/config", put(update_config))
        // Permissive CORS on /api/v1/* — extensions get random moz-extension://
        // and chrome-extension:// origins; safe because we bind 127.0.0.1 only.
        .layer(CorsLayer::permissive())
        .with_state(state);

    Router::new()
        .nest("/api/v1", api)
        .fallback(ui_fallback)
}

// ---------------------------------------------------------------------------
// Simple endpoints
// ---------------------------------------------------------------------------

async fn health() -> Json<Value> {
    Json(json!({ "ok": true }))
}

async fn info(State(state): State<AppState>) -> Response {
    match build_info(&state).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err500(&e),
    }
}

async fn build_info(state: &AppState) -> Result<Value, String> {
    let buckets = state.db.list_buckets()?;
    Ok(json!({
        "version": VERSION,
        "port": state.port,
        "retention_days": state.config.retention_days(),
        "idle_threshold_secs": state.config.idle_threshold_secs(),
        "paused": state.config.paused(),
        "buckets": buckets,
    }))
}

// ---------------------------------------------------------------------------
// /current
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
// /buckets
// ---------------------------------------------------------------------------

async fn list_buckets(State(state): State<AppState>) -> Response {
    match state.db.list_buckets() {
        Ok(buckets) => Json(Value::Array(
            buckets
                .into_iter()
                .map(|b| json!({ "id": b.id, "name": b.name, "type": b.r#type }))
                .collect(),
        ))
        .into_response(),
        Err(e) => err500(&e),
    }
}

// ---------------------------------------------------------------------------
// /buckets/:id/events — POST (ingest), GET (read), DELETE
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
    if body.events.is_empty() {
        return Json(json!({ "error": "events array is empty" })).into_response();
    }

    let mut raw_events = Vec::with_capacity(body.events.len());
    for ev in &body.events {
        if ev.duration_ms < 0 {
            // Pinned: reject negative durations with 400.
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({ "error": "negative duration_ms" })),
            )
                .into_response();
        }
        let mut data = match &ev.data {
            Some(Value::Object(map)) => map.clone(),
            Some(_) | None => Map::new(),
        };
        // Server-side enrichment for browser events: add domain/site from url.
        if id == BUCKET_WEB {
            enrich_web_event(&mut data);
        }
        raw_events.push(RawEvent {
            timestamp_ms: ev.timestamp_ms,
            duration_ms: ev.duration_ms,
            data: Value::Object(data).to_string(),
        });
    }

    match state.db.ingest(&id, raw_events).await {
        Ok((inserted, merged)) => Json(json!({ "inserted": inserted, "merged": merged })).into_response(),
        Err(e) => err500(&e),
    }
}

/// Add `domain`/`site` to a web event's data when a `url` is present and the
/// fields are missing. Mutates in place; deterministic output keeps heartbeat
/// merge equality stable.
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

#[derive(Debug, Deserialize)]
struct EventsQuery {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    limit: Option<i64>,
}

async fn get_bucket_events(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<EventsQuery>,
) -> Response {
    let now = win32::now_ms();
    let start = q.start_ms.unwrap_or(0);
    let end = q.end_ms.unwrap_or(now + 1);
    let limit = q.limit.unwrap_or(1000).clamp(1, 100_000);

    match state.db.get_events(&id, start, end, limit) {
        Ok(events) => Json(json!({
            "events": events.iter().map(event_to_json).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(e) => err500(&e),
    }
}

fn event_to_json(ev: &EventRow) -> Value {
    json!({
        "id": ev.id,
        "timestamp_ms": ev.timestamp_ms,
        "duration_ms": ev.duration_ms,
        "data": ev.data,
    })
}

async fn delete_bucket_events(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<EventsQuery>,
) -> Response {
    let now = win32::now_ms();
    let start = q.start_ms.unwrap_or(0);
    let end = q.end_ms.unwrap_or(now + 1);

    match state.db.delete_events(&id, start, end).await {
        Ok(deleted) => Json(json!({ "deleted": deleted })).into_response(),
        Err(e) => err500(&e),
    }
}

// ---------------------------------------------------------------------------
// /summary
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct SummaryQuery {
    start_ms: Option<i64>,
    end_ms: Option<i64>,
}

async fn summary(State(state): State<AppState>, Query(q): Query<SummaryQuery>) -> Response {
    let now = win32::now_ms();
    // Default range: today (local midnight) → now.
    let start = q.start_ms.unwrap_or_else(win32::local_midnight_ms);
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

/// Aggregate events into the pinned summary shape. Pure function (testable).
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
// /config (PUT)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct ConfigUpdate {
    retention_days: Option<u64>,
    idle_threshold_secs: Option<u64>,
    paused: Option<bool>,
}

async fn update_config(State(state): State<AppState>, Json(body): Json<ConfigUpdate>) -> Response {
    if let Some(days) = body.retention_days {
        if days < 1 {
            return (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "error": "retention_days must be >= 1" }))).into_response();
        }
        state.config.set_retention_days(days);
        if let Err(e) = state.db.set_config_value(crate::config::KEY_RETENTION_DAYS, &days.to_string()).await {
            return err500(&e);
        }
    }
    if let Some(secs) = body.idle_threshold_secs {
        if !(crate::config::IDLE_THRESHOLD_MIN_SECS..=crate::config::IDLE_THRESHOLD_MAX_SECS).contains(&secs) {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({ "error": "idle_threshold_secs must be between 60 and 600" })),
            )
                .into_response();
        }
        state.config.set_idle_threshold_secs(secs);
        if let Err(e) = state.db.set_config_value(crate::config::KEY_IDLE_THRESHOLD_SECS, &secs.to_string()).await {
            return err500(&e);
        }
    }
    if let Some(paused) = body.paused {
        state.config.set_paused(paused);
        if let Err(e) = state.db.set_config_value(crate::config::KEY_PAUSED, &paused.to_string()).await {
            return err500(&e);
        }
    }

    match build_info(&state).await {
        Ok(v) => Json(v).into_response(),
        Err(e) => err500(&e),
    }
}

// ---------------------------------------------------------------------------
// Embedded UI (rust-embed) — Phase B replaces ui/ with the real dashboard.
// ---------------------------------------------------------------------------

#[derive(rust_embed::RustEmbed)]
#[folder = "ui/"]
struct UiAssets;

async fn ui_fallback(req: Request) -> Response {
    let path = req.uri().path();

    // Unknown API paths → JSON 404, not the HTML page.
    if path.starts_with("/api/") {
        return (axum::http::StatusCode::NOT_FOUND, Json(json!({ "error": "not found" }))).into_response();
    }

    let rel = path.trim_start_matches('/');
    let rel = if rel.is_empty() { "index.html" } else { rel };

    match UiAssets::get(rel) {
        Some(file) => {
            let body: Vec<u8> = file.data.into_owned();
            Response::builder()
                .status(axum::http::StatusCode::OK)
                .header("Content-Type", content_type(rel))
                .body(axum::body::Body::from(body))
                .unwrap()
        }
        None => (axum::http::StatusCode::NOT_FOUND, "Not found").into_response(),
    }
}

fn content_type(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("");
    match ext {
        "html" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" => "text/javascript; charset=utf-8",
        "json" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn err500(msg: &str) -> Response {
    (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": msg }))).into_response()
}

// ---------------------------------------------------------------------------
// Tests: enrichment + summary aggregation + interval merging
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn web_event(ts: i64, dur: i64, data: Value) -> EventRow {
        EventRow { id: 0, bucket_id: BUCKET_WEB.into(), timestamp_ms: ts, duration_ms: dur, data }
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
    fn enrichment_without_url_is_noop() {
        let mut data = Map::new();
        data.insert("title".into(), json!("t"));
        enrich_web_event(&mut data);
        assert!(!data.contains_key("domain"));
        assert!(!data.contains_key("site"));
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
            web_event(700, 300, json!({"site": "GitHub", "domain": "github.com"})),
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
        assert_eq!(by_app[1]["name"].as_str(), Some("Firefox"));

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