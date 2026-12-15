//! §5.4 Ingest relay (agents → server).
//!
//! POST /api/v2/ingest {device:{id,hostname,os}, events:[{bucket,timestamp_ms,
//! duration_ms,data}]} → {inserted, merged, rejected}.
//! - Auto-creates device + buckets on first sight.
//! - Heartbeat merge per pinned v1 semantics (§13) — idempotent retries.
//! - Browser events enriched (domain/site from url).
//! - Negative durations → 400 (pinned). HONOR PAUSE: while the user is paused,
//!   nothing is inserted and the response carries `paused:true`.

use axum::extract::{Extension, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::api::read_json;
use crate::auth::Principal;
use crate::db::{DeviceSpec, RawEvent};
use crate::error::AppError;
use crate::names::enrich_web_event;
use crate::state::AppState;
use crate::timeutil;
use crate::BUCKET_WEB;

#[derive(Debug, Deserialize)]
pub struct IngestBody {
    pub device: DeviceBody,
    #[serde(default)]
    pub events: Vec<EventBody>,
}

#[derive(Debug, Deserialize)]
pub struct DeviceBody {
    pub id: String,
    pub hostname: Option<String>,
    pub os: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EventBody {
    pub bucket: String,
    pub timestamp_ms: i64,
    pub duration_ms: i64,
    #[serde(default)]
    pub data: Option<Value>,
}

/// Validation result: accepted raw events + rejected count.
/// Pure function — unit-tested.
pub fn validate_ingest(body: &IngestBody) -> Result<(Vec<RawEvent>, usize), AppError> {
    if body.device.id.trim().is_empty() {
        return Err(AppError::bad_request("device.id must not be empty"));
    }

    let mut events = Vec::with_capacity(body.events.len());
    let mut rejected = 0usize;

    for ev in &body.events {
        // Pinned (§13): negative durations are a hard 400 for the whole batch.
        if ev.duration_ms < 0 {
            return Err(AppError::bad_request("negative duration_ms"));
        }
        let bucket = ev.bucket.trim();
        if bucket.is_empty() || ev.timestamp_ms <= 0 {
            // Unusable row — counted as rejected, not fatal.
            rejected += 1;
            continue;
        }

        let mut data = match &ev.data {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        // Server-side enrichment for browser events (§5.4): domain/site from url.
        if bucket == BUCKET_WEB {
            enrich_web_event(&mut data);
        }

        events.push(RawEvent {
            bucket: bucket.to_string(),
            timestamp_ms: ev.timestamp_ms,
            duration_ms: ev.duration_ms,
            // serde_json maps serialize with sorted keys → deterministic strings
            // keep heartbeat-merge equality stable across retries.
            data: Value::Object(data).to_string(),
        });
    }

    Ok((events, rejected))
}

/// POST /api/v2/ingest — batched event relay for one user+device.
pub async fn ingest(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    let body: IngestBody = read_json(req).await?;

    // HONOR PAUSE (§5.6): while paused, insert nothing.
    let settings = state.db.get_settings(principal.user_id)?;
    if settings.is_paused_at(timeutil::now_ms()) {
        return Ok(Json(json!({ "paused": true, "inserted": 0, "merged": 0, "rejected": 0 })));
    }

    let (events, rejected) = validate_ingest(&body)?;
    if events.is_empty() {
        return Ok(Json(json!({ "paused": false, "inserted": 0, "merged": 0, "rejected": rejected })));
    }

    let device = DeviceSpec {
        id: body.device.id.trim().to_string(),
        hostname: body.device.hostname.clone(),
        os: body.device.os.clone(),
    };
    let (inserted, merged) = state.db.ingest(principal.user_id, device, events).await?;

    Ok(Json(json!({ "paused": false, "inserted": inserted, "merged": merged, "rejected": rejected })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn body(events: Vec<EventBody>) -> IngestBody {
        IngestBody {
            device: DeviceBody { id: "dev1".to_string(), hostname: Some("pc".into()), os: Some("win".into()) },
            events,
        }
    }

    fn ev(bucket: &str, ts: i64, dur: i64, data: Option<Value>) -> EventBody {
        EventBody { bucket: bucket.to_string(), timestamp_ms: ts, duration_ms: dur, data }
    }

    #[test]
    fn negative_duration_is_400() {
        let err = validate_ingest(&body(vec![ev("aw-watcher-window", 1000, -5, None)])).unwrap_err();
        assert!(matches!(err, AppError::BadRequest(_)));
    }

    #[test]
    fn empty_device_id_is_400() {
        let mut b = body(vec![]);
        b.device.id = "  ".into();
        assert!(validate_ingest(&b).is_err());
    }

    #[test]
    fn bad_rows_are_rejected_not_fatal() {
        let (events, rejected) = validate_ingest(&body(vec![
            ev("aw-watcher-window", 1000, 500, Some(json!({"app": "Chrome"}))),
            ev("", 2000, 500, None),          // no bucket → rejected
            ev("aw-watcher-window", 0, 500, None), // bad timestamp → rejected
        ]))
        .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(rejected, 2);
    }

    #[test]
    fn web_events_get_enriched() {
        let (events, _) = validate_ingest(&body(vec![ev(
            "aw-watcher-web",
            1000,
            500,
            Some(json!({"url": "https://github.com/aaryan-d/time-keep-", "title": "repo"})),
        )]))
        .unwrap();
        let v: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(v["domain"].as_str(), Some("github.com"));
        assert_eq!(v["site"].as_str(), Some("GitHub"));
    }

    #[test]
    fn non_object_data_becomes_empty_map() {
        let (events, _) = validate_ingest(&body(vec![ev("aw-watcher-window", 1000, 500, Some(json!("nope")))]))
            .unwrap();
        assert_eq!(events[0].data, "{}");
    }
}