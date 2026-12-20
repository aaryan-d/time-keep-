//! §5.4 Ingest relay (agents → server).
//!
//! POST /api/v2/ingest {device:{id,hostname,os}, events:[{bucket,timestamp_ms,
//! duration_ms,data}]} → {inserted, merged, rejected}.
//! - Batches come from the local agent's relay (§3.2) OR — in the extension's
//!   DIRECT server mode (plan §19.1) — straight from a browser extension: the
//!   SAME shape with `bucket:"aw-watcher-web"` events and a stable extension
//!   device id. Device-id alignment matters here: when the agent also runs on
//!   that machine it must report the SAME device id (§19.1/§19.2), else its
//!   browser-app rows and the extension's web rows land under two devices and
//!   the per-device cancel-out can't dedupe them (browser time double-counts).
//! - Auto-creates device + buckets on first sight.
//! - Heartbeat merge per pinned v1 semantics (§13) — idempotent retries.
//! - Browser + media events enriched (domain/site from url; known-site detail).
//! - Negative durations → 400 (pinned). HONOR PAUSE: while the user is paused,
//!   nothing is inserted and the response carries `paused:true`.
//! - PER-DEVICE TOGGLE: a device disabled via PUT /api/v2/devices/:id/enabled
//!   has its batches IGNORED — nothing inserted/merged/registered/extended,
//!   the device row is kept, and the response carries `device_disabled:true`
//!   (agents can use that flag to stop forwarding for that device).
//! - TRUE REJECTED COUNT (§20.1 S15): `inserted + merged + rejected` ALWAYS
//!   equals the batch size — rejected counts every event the server did not
//!   accept (validation rejects, paused batches, disabled-device batches).
//! - CLOCK-SKEW CAP (§20.1 S15): events timestamped more than
//!   FUTURE_TS_GRACE_MS ahead of the server clock are rejected (counted), not
//!   stored — a device clock running ahead would otherwise pollute every
//!   future-dated chart forever.
//! - TZ VALIDATION (§20.1 S9): device `tz_offset_min` outside -720..=840 is
//!   dropped (treated as unset → NULL / previously-known value kept), never
//!   stored — day boundaries stay sane.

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
use crate::{BUCKET_MEDIA, BUCKET_WEB};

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
    /// Device's local UTC offset in minutes (positive = east of UTC) + timezone
    /// name — shipped by the agent on EVERY batch so day-bounds follow the
    /// device's clock. Optional for compatibility with older agents.
    #[serde(default)]
    pub tz_offset_min: Option<i32>,
    #[serde(default)]
    pub tz_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct EventBody {
    pub bucket: String,
    pub timestamp_ms: i64,
    pub duration_ms: i64,
    #[serde(default)]
    pub data: Option<Value>,
}

/// Clock-skew cap (§20.1 S15): events timestamped further than this into the
/// future are rejected (counted), not stored.
const FUTURE_TS_GRACE_MS: i64 = 300_000; // 5 minutes

/// §20.1 S9: device `tz_offset_min` range validation. Out-of-range values are
/// DROPPED (treated as unset → NULL, and COALESCE keeps any previously-known
/// value) rather than 400-ing the whole batch — data-safety over strictness.
/// Range mirrors the settings contract (-720..=840 minutes).
pub fn normalize_tz_offset(tz: Option<i32>) -> Option<i32> {
    tz.filter(|m| (-720..=840).contains(m))
}

/// Validation result: accepted raw events + rejected count (§20.1 S15 true
/// accounting: accepted + rejected == batch size). Pure function — unit-tested.
pub fn validate_ingest(body: &IngestBody, now_ms: i64) -> Result<(Vec<RawEvent>, usize), AppError> {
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
        if bucket.is_empty() || ev.timestamp_ms <= 0 || ev.timestamp_ms > now_ms + FUTURE_TS_GRACE_MS {
            // Unusable row (no bucket / bad timestamp / future clock skew) —
            // counted as rejected, not fatal.
            rejected += 1;
            continue;
        }

        let mut data = match &ev.data {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        // Server-side enrichment for browser + media events (§5.4): domain/site
        // from url. Media events carry the SAME url shape as web events, so the
        // deterministic enrichment (domain/site, known-site detail) applies
        // verbatim; title/platform/media_type/detail shipped by the extension
        // are passed through untouched (enrichment only ever FILLS missing keys).
        if bucket == BUCKET_WEB || bucket == BUCKET_MEDIA {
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

    // HONOR PAUSE (§5.6): while paused, insert nothing. TRUE rejected count
    // (§20.1 S15): every batch event counts as rejected (not accepted).
    let settings = state.db.get_settings(principal.user_id)?;
    if settings.is_paused_at(timeutil::now_ms()) {
        return Ok(Json(json!({
            "paused": true,
            "inserted": 0,
            "merged": 0,
            "rejected": body.events.len(),
        })));
    }

    let (events, rejected) = validate_ingest(&body, timeutil::now_ms())?;
    if events.is_empty() {
        return Ok(Json(json!({ "paused": false, "inserted": 0, "merged": 0, "rejected": rejected })));
    }
    let accepted = events.len();

    let device = DeviceSpec {
        id: body.device.id.trim().to_string(),
        hostname: body.device.hostname.clone(),
        os: body.device.os.clone(),
        // §20.1 S9: out-of-range offsets are dropped (NULL / keep-known).
        tz_offset_min: normalize_tz_offset(body.device.tz_offset_min),
        tz_name: body.device.tz_name.clone(),
    };
    let (inserted, merged, device_disabled) = state.db.ingest(principal.user_id, device, events).await?;

    // Disabled device → batch ignored entirely (no register/extend/insert).
    // TRUE rejected count (§20.1 S15): the accepted events count as rejected.
    if device_disabled {
        return Ok(Json(json!({
            "paused": false,
            "inserted": 0,
            "merged": 0,
            "rejected": accepted,
            "device_disabled": true,
        })));
    }

    Ok(Json(json!({
        "paused": false,
        "inserted": inserted,
        "merged": merged,
        "rejected": rejected,
        "device_disabled": false,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000_000;

    fn body(events: Vec<EventBody>) -> IngestBody {
        IngestBody {
            device: DeviceBody {
                id: "dev1".to_string(),
                hostname: Some("pc".into()),
                os: Some("win".into()),
                tz_offset_min: None,
                tz_name: None,
            },
            events,
        }
    }

    fn ev(bucket: &str, ts: i64, dur: i64, data: Option<Value>) -> EventBody {
        EventBody { bucket: bucket.to_string(), timestamp_ms: ts, duration_ms: dur, data }
    }

    #[test]
    fn negative_duration_is_400() {
        let err = validate_ingest(&body(vec![ev("aw-watcher-window", 1000, -5, None)]), NOW).unwrap_err();
        assert!(matches!(err, AppError::BadRequest(_)));
    }

    #[test]
    fn empty_device_id_is_400() {
        let mut b = body(vec![]);
        b.device.id = "  ".into();
        assert!(validate_ingest(&b, NOW).is_err());
    }

    #[test]
    fn bad_rows_are_rejected_not_fatal() {
        let (events, rejected) = validate_ingest(&body(vec![
            ev("aw-watcher-window", 1000, 500, Some(json!({"app": "Chrome"}))),
            ev("", 2000, 500, None),          // no bucket → rejected
            ev("aw-watcher-window", 0, 500, None), // bad timestamp → rejected
        ]), NOW)
        .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(rejected, 2);
    }

    /// §20.1 S15: future-timestamped events (clock skew beyond the grace) are
    /// rejected and COUNTED — accepted + rejected == batch size.
    #[test]
    fn future_timestamps_are_capped_and_counted() {
        let (events, rejected) = validate_ingest(
            &body(vec![
                ev("aw-watcher-window", NOW - 1_000, 500, Some(json!({"app": "Chrome"}))),
                ev("aw-watcher-window", NOW + FUTURE_TS_GRACE_MS + 1, 500, None), // too far future → rejected
                ev("aw-watcher-window", NOW + FUTURE_TS_GRACE_MS, 500, Some(json!({"app": "Later"}))), // at the cap → accepted
            ]),
            NOW,
        )
        .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(rejected, 1);
        assert_eq!(events.len() + rejected, 3, "true rejected-count invariant");
    }

    /// §20.1 S9: out-of-range tz offsets are dropped (NULL); in-range kept.
    #[test]
    fn tz_offset_range_validation() {
        assert_eq!(normalize_tz_offset(Some(330)), Some(330));
        assert_eq!(normalize_tz_offset(Some(-720)), Some(-720));
        assert_eq!(normalize_tz_offset(Some(840)), Some(840));
        assert_eq!(normalize_tz_offset(Some(5000)), None);
        assert_eq!(normalize_tz_offset(Some(-1000)), None);
        assert_eq!(normalize_tz_offset(None), None);
    }

    #[test]
    fn web_events_get_enriched() {
        let (events, _) = validate_ingest(&body(vec![ev(
            "aw-watcher-web",
            1000,
            500,
            Some(json!({"url": "https://github.com/aaryan-d/time-keep-", "title": "repo"})),
        )]), NOW)
            .unwrap();
        let v: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(v["domain"].as_str(), Some("github.com"));
        assert_eq!(v["site"].as_str(), Some("GitHub"));
    }

    #[test]
    fn web_events_get_detail_and_browser_passthrough() {
        // data.browser from the extension is stored as-is; known-site URLs gain
        // detail/detail_kind at ingest.
        let (events, _) = validate_ingest(&body(vec![ev(
            "aw-watcher-web",
            1000,
            500,
            Some(json!({"url": "https://youtube.com/@LTT", "title": "LTT", "browser": "Librewolf"})),
        )]), NOW)
            .unwrap();
        let v: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(v["site"].as_str(), Some("YouTube"));
        assert_eq!(v["detail"].as_str(), Some("LTT"));
        assert_eq!(v["detail_kind"].as_str(), Some("channel"));
        assert_eq!(v["browser"].as_str(), Some("Librewolf"));

        let (events, _) = validate_ingest(&body(vec![ev(
            "aw-watcher-web",
            1000,
            500,
            Some(json!({"url": "https://reddit.com/r/rust", "browser": "Firefox"})),
        )]), NOW)
            .unwrap();
        let v: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(v["site"].as_str(), Some("Reddit"));
        assert_eq!(v["detail"].as_str(), Some("rust"));
        assert_eq!(v["detail_kind"].as_str(), Some("subreddit"));
        assert_eq!(v["browser"].as_str(), Some("Firefox"));

        // /watch stays site-only (no detail keys), browser still stored.
        let (events, _) = validate_ingest(&body(vec![ev(
            "aw-watcher-web",
            1000,
            500,
            Some(json!({"url": "https://youtube.com/watch?v=abc", "browser": "Opera"})),
        )]), NOW)
            .unwrap();
        let v: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(v["site"].as_str(), Some("YouTube"));
        assert!(v.get("detail").is_none());
        assert_eq!(v["browser"].as_str(), Some("Opera"));
    }

    #[test]
    fn watch_supplied_detail_survives_validation() {
        // Detail-path trace (ingest leg): the extension's YouTube /watch event
        // CARRIES the content-script channel detail — validation/enrichment must
        // preserve detail/detail_kind/browser verbatim while filling domain/site
        // (youtube.com → "YouTube", never "You Tube").
        let (events, _) = validate_ingest(&body(vec![ev(
            "aw-watcher-web",
            1000,
            500,
            Some(json!({
                "url": "https://www.youtube.com/watch?v=abc",
                "title": "vid",
                "browser": "Librewolf",
                "detail": "vlogbrothers",
                "detail_kind": "channel"
            })),
        )]), NOW)
            .unwrap();
        let v: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(v["domain"].as_str(), Some("youtube.com"));
        assert_eq!(v["site"].as_str(), Some("YouTube"));
        assert_eq!(v["detail"].as_str(), Some("vlogbrothers")); // supplied detail preserved
        assert_eq!(v["detail_kind"].as_str(), Some("channel"));
        assert_eq!(v["browser"].as_str(), Some("Librewolf"));
    }

    /// Hero-sub contract (ingest leg): the extension/agent `title` rides through
    /// ingest + enrichment VERBATIM — /current ships it so the hero shows the
    /// video title, not the raw url. Enrichment only ever fills domain/site/
    /// detail; it must never touch the title.
    #[test]
    fn web_event_title_is_stored_verbatim() {
        let (events, _) = validate_ingest(&body(vec![ev(
            "aw-watcher-web",
            1000,
            500,
            Some(json!({
                "url": "https://www.youtube.com/watch?v=abc",
                "title": "Some Video - YouTube",
                "browser": "Librewolf"
            })),
        )]), NOW)
            .unwrap();
        let v: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(v["title"].as_str(), Some("Some Video - YouTube"));
        // Enrichment still fills the rest around it.
        assert_eq!(v["domain"].as_str(), Some("youtube.com"));
        assert_eq!(v["site"].as_str(), Some("YouTube"));
    }

    #[test]
    fn non_object_data_becomes_empty_map() {
        let (events, _) = validate_ingest(&body(vec![ev("aw-watcher-window", 1000, 500, Some(json!("nope")))]), NOW)
            .unwrap();
        assert_eq!(events[0].data, "{}");
    }

    /// Media events carry the SAME url shape as web events: enrichment fills
    /// domain/site (and known-site detail) while title/platform/media_type/
    /// detail/browser/tab_id/playing ride through VERBATIM (enrichment only
    /// ever FILLS missing keys — it never touches shipped media metadata).
    #[test]
    fn media_events_get_enriched() {
        let (events, _) = validate_ingest(&body(vec![ev(
            "aw-watcher-media",
            1000,
            500,
            Some(json!({
                "title": "Never Gonna Give You Up - Rick Astley",
                "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "platform": "youtube",
                "media_type": "video",
                "detail": "Rick Astley",
                "detail_kind": "channel",
                "browser": "Librewolf",
                "tab_id": "tab-1",
                "playing": true
            })),
        )]), NOW)
            .unwrap();
        let v: Value = serde_json::from_str(&events[0].data).unwrap();
        // Enrichment fills the url-derived fields...
        assert_eq!(v["domain"].as_str(), Some("youtube.com"));
        assert_eq!(v["site"].as_str(), Some("YouTube"));
        // ...and never overwrites shipped media metadata.
        assert_eq!(v["title"].as_str(), Some("Never Gonna Give You Up - Rick Astley"));
        assert_eq!(v["platform"].as_str(), Some("youtube"));
        assert_eq!(v["media_type"].as_str(), Some("video"));
        assert_eq!(v["detail"].as_str(), Some("Rick Astley"));
        assert_eq!(v["detail_kind"].as_str(), Some("channel"));
        assert_eq!(v["browser"].as_str(), Some("Librewolf"));
        assert_eq!(v["tab_id"].as_str(), Some("tab-1"));
        assert_eq!(v["playing"], json!(true));
    }

    /// Media events without a url still validate (no enrichment, data stored as-is).
    #[test]
    fn media_events_without_url_pass_through() {
        let (events, _) = validate_ingest(&body(vec![ev(
            "aw-watcher-media",
            1000,
            500,
            Some(json!({"title": "podcast ep", "platform": "spotify", "media_type": "podcast"})),
        )]), NOW)
            .unwrap();
        let v: Value = serde_json::from_str(&events[0].data).unwrap();
        assert_eq!(v["title"].as_str(), Some("podcast ep"));
        assert!(v.get("domain").is_none());
        assert!(v.get("site").is_none());
    }

    #[test]
    fn device_block_accepts_local_clock_fields() {
        // The agent ships tz_offset_min/tz_name on every batch (§5.4 extension).
        let parsed: IngestBody = serde_json::from_value(json!({
            "device": {
                "id": "dev-ist",
                "hostname": "laptop",
                "os": "windows-x86_64",
                "tz_offset_min": -330,
                "tz_name": "India Standard Time",
            },
            "events": [{ "bucket": "aw-watcher-window", "timestamp_ms": 1000, "duration_ms": 500, "data": { "app": "A" } }],
        }))
        .unwrap();
        assert_eq!(parsed.device.tz_offset_min, Some(-330));
        assert_eq!(parsed.device.tz_name.as_deref(), Some("India Standard Time"));

        // Older agents omit them → None (compat).
        let parsed2: IngestBody = serde_json::from_value(json!({
            "device": { "id": "old", "hostname": null, "os": null },
            "events": [],
        }))
        .unwrap();
        assert_eq!(parsed2.device.tz_offset_min, None);
        assert_eq!(parsed2.device.tz_name, None);
    }
}