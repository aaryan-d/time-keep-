//! End-to-end API tests (plan §5 contract) driving the real router in-process.
//! Covers: auth + rate limiting, admin user management + privacy rule, API keys,
//! ingest with heartbeat merge + pause honoring, per-user scoping isolation,
//! category rules at query time (+ default presets), per-device enable/disable
//! gating, analytics shapes, export, goals/settings/tags.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering as AtomicOrdering};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::Service;

use activity_timer_server::api;
use activity_timer_server::auth;
use activity_timer_server::db::Db;
use activity_timer_server::state::AppState;
use activity_timer_server::timeutil;

static COUNTER: AtomicU32 = AtomicU32::new(0);

struct Resp {
    status: StatusCode,
    body: Value,
    /// Raw body as text (CSV exports aren't JSON — tests read this).
    text: String,
    content_type: String,
}

/// Build a fresh app (own DB file, own rate limiter) seeded with an admin user.
async fn test_app_seeded(name: &str, admin_user: &str, admin_pass: &str) -> (axum::Router, PathBuf) {
    let path = std::env::temp_dir().join(format!(
        "activity-timer-e2e-{}-{}-{}.db",
        name,
        std::process::id(),
        COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
    ));
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    let db = Db::open(&path).expect("open test db");
    let hash = auth::hash_password(admin_pass).unwrap();
    db.create_user(admin_user, &hash, "admin").await.unwrap();
    let state = AppState::new(db, 5600, false);
    (api::build_app(state), path)
}

async fn send(app: &mut axum::Router, req: Request<Body>) -> Resp {
    let resp = app.call(req).await.expect("router call failed");
    let status = resp.status();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).to_string();
    let parsed: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Resp { status, body: parsed, text, content_type }
}

async fn call(app: &mut axum::Router, method: Method, uri: &str, token: Option<&str>, body: Option<Value>) -> Resp {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    let req = match body {
        Some(b) => builder.header("content-type", "application/json").body(Body::from(b.to_string())).unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    send(app, req).await
}

async fn call_xapikey(app: &mut axum::Router, method: Method, uri: &str, key: &str, body: Option<Value>) -> Resp {
    let builder = Request::builder().method(method).uri(uri).header("x-api-key", key);
    let req = match body {
        Some(b) => builder.header("content-type", "application/json").body(Body::from(b.to_string())).unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    send(app, req).await
}

/// Login from a specific ConnectInfo socket IP (rate-limit tests — §20.1 S2).
async fn login_from(app: &mut axum::Router, ip: &str, username: &str, password: &str, xff: Option<&str>) -> Resp {
    let addr: std::net::SocketAddr = format!("{ip}:9999").parse().expect("test ip");
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri("/api/v2/auth/login")
        .header("content-type", "application/json");
    if let Some(h) = xff {
        builder = builder.header("x-forwarded-for", h);
    }
    let mut req = builder.body(Body::from(json!({ "username": username, "password": password }).to_string())).unwrap();
    req.extensions_mut().insert(axum::extract::connect_info::ConnectInfo(addr));
    send(app, req).await
}

#[tokio::test]
async fn full_contract_flow() {
    let (mut app, _path) = test_app_seeded("flow", "admin", "admin-pass-1").await;

    // ---- public health + login page ------------------------------------
    let r = call(&mut app, Method::GET, "/api/v2/health", None, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["ok"], json!(true));
    assert!(r.body["version"].as_str().is_some());

    let r = call(&mut app, Method::GET, "/", None, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.content_type.contains("text/html"));

    // ---- auth required (401 + JSON error contract) -----------------------
    let r = call(&mut app, Method::GET, "/api/v2/summary", None, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    assert_eq!(r.body["error"]["code"], json!("unauthorized"));
    assert!(r.body["error"]["message"].as_str().is_some());

    // ---- login (argon2 verify) -------------------------------------------
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "wrong" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let admin_token = r.body["token"].as_str().unwrap().to_string();
    assert_eq!(r.body["user"]["username"], json!("admin"));
    assert_eq!(r.body["user"]["role"], json!("admin"));
    assert!(r.body["expires_ms"].as_i64().unwrap() > 0);

    let r = call(&mut app, Method::GET, "/api/v2/auth/me", Some(&admin_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["user"]["username"], json!("admin"));

    // ---- admin user management -------------------------------------------
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/admin/users",
        Some(&admin_token),
        Some(json!({ "username": "alice", "password": "alice-pass-1", "role": "user" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let alice_id = r.body["user"]["id"].as_i64().unwrap();

    // Duplicate username → 409.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/admin/users",
        Some(&admin_token),
        Some(json!({ "username": "alice", "password": "another-pass" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CONFLICT);

    // User list: metadata ONLY (hard privacy rule — no personal data fields).
    let r = call(&mut app, Method::GET, "/api/v2/admin/users", Some(&admin_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let users = r.body["users"].as_array().unwrap();
    assert!(users.len() >= 2);
    for u in users {
        let obj = u.as_object().unwrap();
        let mut keys: Vec<&str> = obj.keys().map(|k| k.as_str()).collect();
        keys.sort();
        assert_eq!(keys, vec!["created_ms", "device_count", "id", "last_seen_ms", "role", "username"]);
    }

    // ---- alice login + API key -------------------------------------------
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "alice", "password": "alice-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let alice_token = r.body["token"].as_str().unwrap().to_string();

    // Non-admin → 403 on admin routes.
    let r = call(&mut app, Method::GET, "/api/v2/admin/users", Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    assert_eq!(r.body["error"]["code"], json!("forbidden"));

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/keys",
        Some(&alice_token),
        Some(json!({ "name": "agent-key" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let api_key = r.body["key"].as_str().unwrap().to_string();
    let key_id = r.body["id"].as_i64().unwrap();
    let key_prefix = r.body["prefix"].as_str().unwrap().to_string();
    assert!(api_key.starts_with("atk_"));
    assert_eq!(api_key.len(), 4 + 64);

    // Key list: prefix only, never the secret.
    let r = call(&mut app, Method::GET, "/api/v2/keys", Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let keys = r.body["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 1);
    assert!(!keys[0].to_string().contains(&api_key), "list must never expose the full key");
    assert_eq!(keys[0]["prefix"], json!(key_prefix));

    // ---- ingest (two devices: window/app + browser/github) ----------------
    let now = timeutil::now_ms();
    let range_end = now + 60_000;
    let summary_uri = format!("/api/v2/summary?start_ms=0&end_ms={range_end}");

    // Device A ingest via API key (X-API-Key header path).
    let r = call_xapikey(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        &api_key,
        Some(json!({
            "device": { "id": "dev-alpha", "hostname": "alpha-pc", "os": "windows" },
            "events": [
                {
                    "bucket": "aw-watcher-window",
                    "timestamp_ms": now - 60_000,
                    "duration_ms": 30_000,
                    "data": { "app": "Chrome", "title": "docs - Google Chrome", "exe": "chrome.exe" },
                },
                {
                    "bucket": "aw-watcher-web",
                    "timestamp_ms": now - 30_000,
                    "duration_ms": 20_000,
                    "data": { "url": "https://github.com/aaryan-d/time-keep-", "title": "repo" },
                },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(2));
    assert_eq!(r.body["merged"], json!(0));
    assert_eq!(r.body["rejected"], json!(0));

    // Heartbeat merge: same bucket+timestamp+data, longer duration → merged.
    let r = call_xapikey(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        &api_key,
        Some(json!({
            "device": { "id": "dev-alpha", "hostname": "alpha-pc", "os": "windows" },
            "events": [{
                "bucket": "aw-watcher-window",
                "timestamp_ms": now - 60_000,
                "duration_ms": 45_000,
                "data": { "app": "Chrome", "title": "docs - Google Chrome", "exe": "chrome.exe" },
            }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(0));
    assert_eq!(r.body["merged"], json!(1));

    // Device B: second device, same user.
    let r = call_xapikey(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        &api_key,
        Some(json!({
            "device": { "id": "dev-beta", "hostname": "beta-laptop", "os": "linux" },
            "events": [{
                "bucket": "aw-watcher-window",
                "timestamp_ms": now - 10_000,
                "duration_ms": 5_000,
                "data": { "app": "Firefox", "title": "wiki" },
            }],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(1));

    // Negative duration → 400 (pinned §13).
    let r = call_xapikey(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        &api_key,
        Some(json!({
            "device": { "id": "dev-alpha" },
            "events": [{ "bucket": "aw-watcher-window", "timestamp_ms": now, "duration_ms": -5 }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // ---- summary (user-scoped) --------------------------------------------
    let r = call(&mut app, Method::GET, &summary_uri, Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    // Merged Chrome window 45 s — but its 15 s overlap with this device's GitHub
    // web row [now-30s, now-10s] is CANCELLED out (browser-exe double-count
    // guard) → 30 s; + web 20 s + dev-beta Firefox 5 s (no web rows on that
    // device → no cancellation) = 55 s.
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 30_000 + 20_000 + 5_000);
    let by_app = r.body["by_app"].as_array().unwrap();
    assert_eq!(by_app[0]["name"], json!("Chrome"));
    assert_eq!(by_app[0]["ms"], json!(30_000), "Chrome row cancelled against its own device's web overlap");
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site[0]["name"], json!("GitHub")); // enriched from url at ingest
    assert_eq!(by_site[0]["domain"], json!("github.com"));
    assert!(!r.body["timeline"].as_array().unwrap().is_empty());
    let devices = r.body["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2);

    // Same data via API key on /summary (the AI-agent path).
    let r = call_xapikey(&mut app, Method::GET, &summary_uri, &api_key, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"], json!(30_000 + 20_000 + 5_000));

    // ---- per-user scoping isolation ---------------------------------------
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/admin/users",
        Some(&admin_token),
        Some(json!({ "username": "bob", "password": "bob-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "bob", "password": "bob-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let bob_token = r.body["token"].as_str().unwrap().to_string();

    // bob sees none of alice's data.
    let r = call(&mut app, Method::GET, &summary_uri, Some(&bob_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"], json!(0));
    assert_eq!(r.body["by_app"].as_array().unwrap().len(), 0);
    assert_eq!(r.body["devices"].as_array().unwrap().len(), 0);

    // HARD PRIVACY RULE: admin's data endpoints see only ADMIN's own data —
    // alice's events are invisible to admin (no cross-user query exists).
    let r = call(&mut app, Method::GET, &summary_uri, Some(&admin_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"], json!(0));
    assert_eq!(r.body["by_app"].as_array().unwrap().len(), 0);

    // current endpoint reflects alice's latest activity.
    let r = call(&mut app, Method::GET, "/api/v2/current", Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let t = r.body["type"].as_str().unwrap_or("");
    assert!(t == "app" || t == "browser" || t == "idle");

    // ---- category rule engine at query time (retroactive) ------------------
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/categories",
        Some(&alice_token),
        Some(json!({
            "categories": [
                { "name": "Work", "color": "#22d3ee", "priority": 1, "match_field": "domain", "match_type": "exact", "pattern": "github.com", "productivity": "focus" },
                { "name": "Browsing", "color": "#f472b6", "priority": 5, "match_field": "app", "match_type": "contains", "pattern": "chrome" }
            ]
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let cats = r.body["categories"].as_array().unwrap();
    assert_eq!(cats.len(), 2);

    // Invalid regex → 400.
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/categories",
        Some(&alice_token),
        Some(json!({ "categories": [{ "name": "X", "match_field": "domain", "match_type": "regex", "pattern": "([" }] })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // by_category reflects the rules retroactively over already-stored events.
    let r = call(&mut app, Method::GET, &summary_uri, Some(&alice_token), None).await;
    let by_cat = r.body["by_category"].as_array().unwrap();
    let work = by_cat.iter().find(|c| c["name"] == json!("Work")).expect("Work category present");
    assert_eq!(work["ms"], json!(20_000)); // the github.com web event
    assert_eq!(work["color"], json!("#22d3ee"));

    // category filter narrows the summary.
    let r = call(&mut app, Method::GET, &format!("{summary_uri}&category=Work"), Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"], json!(20_000));

    // ---- pause honored by ingest -------------------------------------------
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/pause",
        Some(&alice_token),
        Some(json!({ "paused": true })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["paused"], json!(true));

    let r = call_xapikey(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        &api_key,
        Some(json!({
            "device": { "id": "dev-alpha" },
            "events": [{ "bucket": "aw-watcher-window", "timestamp_ms": now + 5_000, "duration_ms": 1_000, "data": { "app": "ShouldNotStore" } }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["paused"], json!(true));
    assert_eq!(r.body["inserted"], json!(0));

    // unpause → state reflects it.
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/pause",
        Some(&alice_token),
        Some(json!({ "paused": false })),
    )
    .await;
    assert_eq!(r.body["paused"], json!(false));

    // ---- goals + progress ----------------------------------------------------
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/goals",
        Some(&alice_token),
        Some(json!({ "name": "code daily", "direction": "more", "target_ms": 10_000, "target_kind": "app", "target_ref": "Chrome" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let goal_id = r.body["goal"]["id"].as_i64().unwrap();

    // Explicit range so the assertion is deterministic (no midnight edge).
    let progress_uri = format!("/api/v2/goals/progress?start_ms=0&end_ms={range_end}");
    let r = call(&mut app, Method::GET, &progress_uri, Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let progress = r.body["progress"].as_array().unwrap();
    assert_eq!(progress.len(), 1);
    // Goals use the same active math as the summary: Chrome's 15 s browser-exe
    // overlap with the web row is cancelled → 30 s, not the raw 45 s.
    assert_eq!(progress[0]["current_ms"].as_i64().unwrap(), 30_000); // Chrome window time (cancel-out applied)
    assert_eq!(progress[0]["hit"], json!(true));

    let r = call(
        &mut app,
        Method::PUT,
        &format!("/api/v2/goals/{goal_id}"),
        Some(&alice_token),
        Some(json!({ "target_ms": 999_999_999 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let r = call(&mut app, Method::GET, &progress_uri, Some(&alice_token), None).await;
    assert_eq!(r.body["progress"][0]["hit"], json!(false));

    // ---- settings -------------------------------------------------------------
    let r = call(&mut app, Method::GET, "/api/v2/settings", Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["retention_days"], json!(90));

    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/settings",
        Some(&alice_token),
        Some(json!({ "retention_days": 30, "day_start_hour": 4 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["retention_days"], json!(30));

    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/settings",
        Some(&alice_token),
        Some(json!({ "retention_days": 0 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // ---- analytics endpoints ----------------------------------------------------
    for path in [
        "/api/v2/timeline",
        "/api/v2/analytics/daily",
        "/api/v2/analytics/heatmap",
        "/api/v2/analytics/sunburst",
        "/api/v2/analytics/trends?granularity=day",
        "/api/v2/devices",
        "/api/v2/info",
        "/api/v2/insights/weekly",
    ] {
        let r = call(&mut app, Method::GET, path, Some(&alice_token), None).await;
        assert_eq!(r.status, StatusCode::OK, "path {path} failed: {}", r.body);
    }

    // devices list shows both ingested devices.
    let r = call(&mut app, Method::GET, "/api/v2/devices", Some(&alice_token), None).await;
    let devs = r.body["devices"].as_array().unwrap();
    assert_eq!(devs.len(), 2);

    // ---- export ------------------------------------------------------------------
    let export_uri = format!("/api/v2/export?start_ms=0&end_ms={range_end}&format=json");
    let r = call(&mut app, Method::GET, &export_uri, Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.content_type.contains("application/json"));
    assert!(!r.body["rows"].as_array().unwrap().is_empty());

    let csv_uri = format!("/api/v2/export?start_ms=0&end_ms={range_end}&format=csv");
    let r = call(&mut app, Method::GET, &csv_uri, Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.content_type.contains("text/csv"));

    let bad_uri = format!("/api/v2/export?start_ms=0&end_ms={range_end}&format=xlsx");
    let r = call(&mut app, Method::GET, &bad_uri, Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // ---- tags ----------------------------------------------------------------------
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/tags",
        Some(&alice_token),
        Some(json!({ "name": "important", "color": "#facc15" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::CREATED);
    let tag_id = r.body["tag"]["id"].as_i64().unwrap();

    let r = call(&mut app, Method::GET, "/api/v2/tags", Some(&alice_token), None).await;
    assert_eq!(r.body["tags"].as_array().unwrap().len(), 1);

    // attach to a non-owned event → 404 (privacy: no cross-user tagging).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/events/999999/tags",
        Some(&alice_token),
        Some(json!({ "tag_id": tag_id })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // ---- logout kills the session ----------------------------------------------------
    let r = call(&mut app, Method::POST, "/api/v2/auth/logout", Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let r = call(&mut app, Method::GET, "/api/v2/auth/me", Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // API key still works after the session died (independent credential).
    let r = call_xapikey(&mut app, Method::GET, &summary_uri, &api_key, None).await;
    assert_eq!(r.status, StatusCode::OK);

    // Delete the key using the key itself → then it is dead.
    let r = call_xapikey(
        &mut app,
        Method::DELETE,
        &format!("/api/v2/keys/{key_id}"),
        &api_key,
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["deleted"], json!(true));
    let r = call_xapikey(&mut app, Method::GET, &summary_uri, &api_key, None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);

    // ---- admin deletes alice (cascade) ----------------------------------------------
    let r = call(&mut app, Method::DELETE, &format!("/api/v2/admin/users/{alice_id}"), Some(&admin_token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["deleted"], json!(true));

    // admin cannot delete self.
    let r = call(&mut app, Method::DELETE, "/api/v2/admin/users/1", Some(&admin_token), None).await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

/// Idle-aware ACTIVE accounting: a window event overlapping an afk "idle"
/// interval must be reduced by the idle overlap in summary/timeline/analytics,
/// while raw events stay untouched (query-time clipping only).
#[tokio::test]
async fn idle_intervals_clip_active_time() {
    let (mut app, _path) = test_app_seeded("idleclip", "admin", "admin-pass-1").await;

    // Login → token.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let range_end = now + 60_000;

    // Window [now-60s, now] Chrome (60 s) + idle [now-40s, now-20s] (20 s) inside it.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-idle", "hostname": "idle-pc", "os": "windows" },
            "events": [
                {
                    "bucket": "aw-watcher-window",
                    "timestamp_ms": now - 60_000,
                    "duration_ms": 60_000,
                    "data": { "app": "Chrome", "title": "docs" },
                },
                {
                    "bucket": "aw-watcher-afk",
                    "timestamp_ms": now - 40_000,
                    "duration_ms": 20_000,
                    "data": { "status": "idle" },
                },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(2));

    let summary_uri = format!("/api/v2/summary?start_ms=0&end_ms={range_end}");

    // ---- summary: active excludes the 20 s idle overlap -------------------
    let r = call(&mut app, Method::GET, &summary_uri, Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 40_000); // 60 s - 20 s idle
    assert_eq!(r.body["idle_ms"].as_i64().unwrap(), 20_000);
    let by_app = r.body["by_app"].as_array().unwrap();
    assert_eq!(by_app[0]["name"], json!("Chrome"));
    assert_eq!(by_app[0]["ms"], json!(40_000)); // reduced by the idle overlap

    // Timeline: Chrome split into [now-60s, now-40s] + [now-20s, now], with the
    // idle gap rendered as its own muted segment.
    let timeline = r.body["timeline"].as_array().unwrap();
    let chrome_parts: Vec<&Value> = timeline.iter().filter(|t| t["name"] == json!("Chrome")).collect();
    assert_eq!(chrome_parts.len(), 2);
    let idle_seg = timeline.iter().find(|t| t["type"] == json!("idle")).expect("idle gap in timeline");
    assert_eq!(idle_seg["start_ms"].as_i64().unwrap(), now - 40_000);
    assert_eq!(idle_seg["end_ms"].as_i64().unwrap(), now - 20_000);

    // ---- analytics endpoints are clipped too (explicit range: deterministic)
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/analytics/sunburst?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let tree = r.body["tree"].as_array().unwrap();
    let chrome_total: i64 = tree
        .iter()
        .flat_map(|c| c["children"].as_array().unwrap())
        .filter(|ch| ch["name"] == json!("Chrome"))
        .map(|ch| ch["ms"].as_i64().unwrap())
        .sum();
    assert_eq!(chrome_total, 40_000);

    // ---- raw events untouched: export still shows the full 60 s row -------
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/export?start_ms=0&end_ms={range_end}&format=json"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let rows = r.body["rows"].as_array().unwrap();
    let window_row = rows.iter().find(|row| row["type"] == json!("app")).expect("window row in export");
    assert_eq!(window_row["duration_ms"].as_i64().unwrap(), 60_000); // raw, unclipped
    let idle_row = rows.iter().find(|row| row["type"] == json!("idle")).expect("idle row in export");
    assert_eq!(idle_row["duration_ms"].as_i64().unwrap(), 20_000);
}

#[tokio::test]
async fn login_rate_limit_429() {
    let (mut app, _path) = test_app_seeded("ratelimit", "admin", "admin-pass-1").await;

    // 5 attempts within the minute are allowed (all rejected creds → 401).
    for i in 0..5 {
        let r = call(
            &mut app,
            Method::POST,
            "/api/v2/auth/login",
            None,
            Some(json!({ "username": "admin", "password": "nope" })),
        )
        .await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "attempt {i} should be 401, not rate-limited");
    }
    // 6th within the same minute → 429 with the JSON error contract.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "nope" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r.body["error"]["code"], json!("rate_limited"));

    // Correct credentials are ALSO rate-limited (brute-force protection).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn unknown_api_paths_are_json_404() {
    let (mut app, _path) = test_app_seeded("404", "admin", "admin-pass-1").await;
    let r = call(&mut app, Method::GET, "/api/v2/nope", None, None).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);
    assert_eq!(r.body["error"]["code"], json!("not_found"));
}

/// Per-device toggle: a disabled device's ingest is ignored entirely
/// (`device_disabled:true`, nothing inserted/merged/registered), its existing
/// rows drop out of summaries, and re-enabling restores everything.
#[tokio::test]
async fn device_toggle_gates_ingest_and_summaries() {
    let (mut app, _path) = test_app_seeded("devtoggle", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let range_end = now + 60_000;
    let summary_uri = format!("/api/v2/summary?start_ms=0&end_ms={range_end}");

    // Register the device via ingest (enabled by default).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-toggle", "hostname": "toggle-pc", "os": "windows" },
            "events": [{
                "bucket": "aw-watcher-window",
                "timestamp_ms": now - 30_000,
                "duration_ms": 10_000,
                "data": { "app": "Chrome", "title": "docs" },
            }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));
    assert_eq!(r.body["device_disabled"], json!(false));

    // Devices list exposes the enabled flag.
    let r = call(&mut app, Method::GET, "/api/v2/devices", Some(&token), None).await;
    let devs = r.body["devices"].as_array().unwrap();
    assert_eq!(devs.len(), 1);
    assert_eq!(devs[0]["enabled"], json!(true));

    // Summary counts the device's time.
    let r = call(&mut app, Method::GET, &summary_uri, Some(&token), None).await;
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 10_000);

    // Disable it.
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/devices/dev-toggle/enabled",
        Some(&token),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["id"], json!("dev-toggle"));
    assert_eq!(r.body["enabled"], json!(false));

    // Re-ingest → IGNORED: inserted 0, merged 0, device_disabled true.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-toggle" },
            "events": [{
                "bucket": "aw-watcher-window",
                "timestamp_ms": now - 10_000,
                "duration_ms": 5_000,
                "data": { "app": "Firefox", "title": "wiki" },
            }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(0));
    assert_eq!(r.body["merged"], json!(0));
    assert_eq!(r.body["device_disabled"], json!(true));

    // Existing rows are excluded from summaries while disabled.
    let r = call(&mut app, Method::GET, &summary_uri, Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 0);
    assert!(r.body["by_app"].as_array().unwrap().is_empty());
    assert!(r.body["devices"].as_array().unwrap().is_empty());

    // Device row is kept (still listed, enabled=false).
    let r = call(&mut app, Method::GET, "/api/v2/devices", Some(&token), None).await;
    let devs = r.body["devices"].as_array().unwrap();
    assert_eq!(devs.len(), 1);
    assert_eq!(devs[0]["enabled"], json!(false));

    // Re-enable → ingest accepted again + old rows visible.
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/devices/dev-toggle/enabled",
        Some(&token),
        Some(json!({ "enabled": true })),
    )
    .await;
    assert_eq!(r.body["enabled"], json!(true));

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-toggle" },
            "events": [{
                "bucket": "aw-watcher-window",
                "timestamp_ms": now - 5_000,
                "duration_ms": 1_000,
                "data": { "app": "Firefox", "title": "wiki" },
            }],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(1));
    assert_eq!(r.body["device_disabled"], json!(false));

    let r = call(&mut app, Method::GET, &summary_uri, Some(&token), None).await;
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 11_000); // old row back + new one

    // Unknown device → 404.
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/devices/no-such-device/enabled",
        Some(&token),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND);

    // Non-bool body → 400.
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/devices/dev-toggle/enabled",
        Some(&token),
        Some(json!({ "enabled": "yes" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
}

/// Default category presets: seeded on a fresh DB, exposed via /categories with
/// distinct palette colors, and applied retroactively in by_category.
#[tokio::test]
async fn default_category_presets_present_and_classify() {
    let (mut app, _path) = test_app_seeded("presets", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    // Presets are present on a fresh DB (seeded with the bootstrap admin).
    let r = call(&mut app, Method::GET, "/api/v2/categories", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let cats = r.body["categories"].as_array().unwrap();
    assert_eq!(cats.len(), 5);
    let names: Vec<&str> = cats.iter().map(|c| c["name"].as_str().unwrap()).collect();
    for want in ["Work", "Dev", "Social", "Media", "Communication"] {
        assert!(names.contains(&want), "preset '{want}' missing");
    }
    let mut colors: Vec<&str> = cats.iter().map(|c| c["color"].as_str().unwrap()).collect();
    colors.sort();
    colors.dedup();
    assert_eq!(colors.len(), 5, "preset colors must be distinct");

    // Ingest events matching presets (exe rule + enriched domains).
    let now = timeutil::now_ms();
    let range_end = now + 60_000;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-presets" },
            "events": [
                {
                    "bucket": "aw-watcher-window",
                    "timestamp_ms": now - 60_000,
                    "duration_ms": 15_000,
                    "data": { "app": "Word", "title": "report", "exe": "WINWORD.EXE" },
                },
                {
                    "bucket": "aw-watcher-web",
                    "timestamp_ms": now - 40_000,
                    "duration_ms": 10_000,
                    "data": { "url": "https://github.com/aaryan-d/time-keep-", "title": "repo" },
                },
                {
                    "bucket": "aw-watcher-web",
                    "timestamp_ms": now - 25_000,
                    "duration_ms": 8_000,
                    "data": { "url": "https://www.reddit.com/r/rust/", "title": "rust" },
                },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(3));

    // by_category reflects the presets retroactively, with their palette colors.
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let by_cat = r.body["by_category"].as_array().unwrap();
    let work = by_cat.iter().find(|c| c["name"] == json!("Work")).expect("Work category present");
    assert_eq!(work["ms"], json!(15_000));
    assert_eq!(work["color"], json!("#38bdf8"));
    let dev = by_cat.iter().find(|c| c["name"] == json!("Dev")).expect("Dev category present");
    assert_eq!(dev["ms"], json!(10_000));
    assert_eq!(dev["color"], json!("#4ade80"));
    let social = by_cat.iter().find(|c| c["name"] == json!("Social")).expect("Social category present");
    assert_eq!(social["ms"], json!(8_000));

    // Totals are unaffected by categorization.
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 33_000);
}

/// Device-clock shipping: the agent sends tz_offset_min/tz_name on ingest; the
/// server stores them, /devices + /info expose them, day-bucketing follows the
/// selected device's clock, and the merged default uses settings.timezone_offset_min
/// (or falls back to the single-device tz when exactly one device has data).
#[tokio::test]
async fn device_timezone_drives_day_boundaries() {
    let (mut app, _path) = test_app_seeded("dev-tz", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let day = timeutil::DAY_MS;
    let offset_ms: i64 = -330 * 60_000; // the device's clock (task example)
    let now = timeutil::now_ms();
    // Local midnight of a day safely in the past (3 local days back at that offset).
    let base_day = timeutil::day_start_ms(now, offset_ms, 0) - 3 * day;

    // Event A: 1 h into `base_day`'s local day. Event B: 2 h before it → the
    // PREVIOUS local day at the device's offset (same UTC instants would group
    // differently under server-local bucketing).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": {
                "id": "dev-tz", "hostname": "tz-pc", "os": "windows-x86_64",
                "tz_offset_min": -330, "tz_name": "Example/Device-TZ",
            },
            "events": [
                { "bucket": "aw-watcher-window", "timestamp_ms": base_day + 3_600_000, "duration_ms": 1_800_000, "data": { "app": "Chrome" } },
                { "bucket": "aw-watcher-window", "timestamp_ms": base_day - 7_200_000, "duration_ms": 1_200_000, "data": { "app": "Firefox" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(2));

    // /devices exposes the device's local clock.
    let r = call(&mut app, Method::GET, "/api/v2/devices", Some(&token), None).await;
    let devs = r.body["devices"].as_array().unwrap();
    assert_eq!(devs.len(), 1);
    assert_eq!(devs[0]["tz_offset_min"], json!(-330));
    assert_eq!(devs[0]["tz_name"], json!("Example/Device-TZ"));

    // /info exposes it too.
    let r = call(&mut app, Method::GET, "/api/v2/info", Some(&token), None).await;
    let info_devs = r.body["devices"].as_array().unwrap();
    assert_eq!(info_devs[0]["tz_offset_min"], json!(-330));
    assert_eq!(info_devs[0]["tz_name"], json!("Example/Device-TZ"));

    // /daily with the device filter → grouped by THAT device's local day.
    let uri = format!("/api/v2/analytics/daily?start_ms={}&end_ms={}&device=dev-tz", base_day - 2 * day, now + 60_000);
    let r = call(&mut app, Method::GET, &uri, Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let days = r.body["days"].as_array().unwrap();
    // Every boundary sits on device-local midnight: (day_ms_date + offset) % DAY == 0.
    for d in days {
        let ms = d["day_ms_date"].as_i64().unwrap();
        assert_eq!((ms + offset_ms) % day, 0, "day boundary {ms} not on device-local midnight");
    }
    let day_total = |target: i64| {
        days.iter()
            .find(|d| d["day_ms_date"].as_i64() == Some(target))
            .and_then(|d| d["total_ms"].as_i64())
            .unwrap_or(0)
    };
    assert!(day_total(base_day) >= 1_800_000, "event A must land on the device's local day");
    assert!(day_total(base_day - day) >= 1_200_000, "event B must land on the previous local day");

    // Merged default (no device filter): exactly one device has data → same tz.
    let uri_merged = format!("/api/v2/analytics/daily?start_ms={}&end_ms={}", base_day - 2 * day, now + 60_000);
    let r = call(&mut app, Method::GET, &uri_merged, Some(&token), None).await;
    let days = r.body["days"].as_array().unwrap();
    for d in days {
        let ms = d["day_ms_date"].as_i64().unwrap();
        assert_eq!((ms + offset_ms) % day, 0, "merged default must follow the single device's tz");
    }

    // Settings offset changes the merged default (+60 min).
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/settings",
        Some(&token),
        Some(json!({ "timezone_offset_min": 60 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["timezone_offset_min"], json!(60));

    let r = call(&mut app, Method::GET, "/api/v2/settings", Some(&token), None).await;
    assert_eq!(r.body["timezone_offset_min"], json!(60));

    let r = call(&mut app, Method::GET, &uri_merged, Some(&token), None).await;
    let days = r.body["days"].as_array().unwrap();
    for d in days {
        let ms = d["day_ms_date"].as_i64().unwrap();
        assert_eq!((ms + 3_600_000) % day, 0, "merged default must follow settings offset +60");
    }

    // Out-of-range offsets are rejected (400).
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/settings",
        Some(&token),
        Some(json!({ "timezone_offset_min": 900 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);

    // Clearing (null) → back to the single-device fallback.
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/settings",
        Some(&token),
        Some(json!({ "timezone_offset_min": null })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["timezone_offset_min"], Value::Null);

    let r = call(&mut app, Method::GET, &uri_merged, Some(&token), None).await;
    let days = r.body["days"].as_array().unwrap();
    for d in days {
        let ms = d["day_ms_date"].as_i64().unwrap();
        assert_eq!((ms + offset_ms) % day, 0, "cleared setting must fall back to the device tz");
    }
}

#[tokio::test]
async fn website_detail_browser_dimension_and_cancel_out() {
    let (mut app, _path) = test_app_seeded("detail", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 300_000; // 5 min ago — everything lands inside [0, now+60s]
    let range_end = now + 60_000;

    // dev-detail timeline (base-relative):
    //   A web  [0s, 60s]   youtube.com/@LTT      browser=Librewolf → detail LTT/channel
    //   B win  [30s, 90s]  Firefox (firefox.exe) → overlaps A by 30 s → CANCELLED to 30 s
    //   E web  [100s, 120s] youtube.com/watch     browser=Librewolf → site-only (no detail)
    //   C web  [150s, 180s] reddit.com/r/rust     browser=Firefox   → detail rust/subreddit
    // dev-other (NO web events — cancel-out is per-device):
    //   D win  [30s, 90s]  Chrome (chrome.exe)    → NOT cancelled → full 60 s
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-detail", "hostname": "detail-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 60_000,
                  "data": { "url": "https://youtube.com/@LTT", "title": "LTT", "browser": "Librewolf" } },
                { "bucket": "aw-watcher-window", "timestamp_ms": base + 30_000, "duration_ms": 60_000,
                  "data": { "app": "Firefox", "exe": "firefox.exe", "title": "reddit" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 100_000, "duration_ms": 20_000,
                  "data": { "url": "https://youtube.com/watch?v=abc", "browser": "Librewolf" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 150_000, "duration_ms": 30_000,
                  "data": { "url": "https://reddit.com/r/rust", "browser": "Firefox" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(4));

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-other", "hostname": "other-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-window", "timestamp_ms": base + 30_000, "duration_ms": 60_000,
                  "data": { "app": "Chrome", "exe": "chrome.exe", "title": "docs" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));

    let summary_uri = format!("/api/v2/summary?start_ms=0&end_ms={range_end}");

    // ---- unfiltered summary: detail + browser dimension + cancel-out -------
    let r = call(&mut app, Method::GET, &summary_uri, Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    // total = A 60s + B-cancelled-to 30s + E 20s + C 30s + D 60s = 200 s.
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 200_000);
    assert_eq!(r.body["idle_ms"].as_i64().unwrap(), 0);

    // by_app: the browser-exe row overlapping web events is cancelled (Firefox
    // keeps only its 30 s outside A); Chrome on a device with no web events is
    // untouched (per-device cancel-out).
    let by_app = r.body["by_app"].as_array().unwrap();
    let app_ms = |name: &str| by_app.iter().find(|a| a["name"] == json!(name)).map(|a| a["ms"].as_i64().unwrap()).unwrap_or(-1);
    assert_eq!(app_ms("Firefox"), 30_000, "browser-exe row must be cancelled against same-device web intervals");
    assert_eq!(app_ms("Chrome"), 60_000, "other device's browser row must NOT be cancelled by another device's web events");

    // by_site: detail + per-browser breakdown.
    let by_site = r.body["by_site"].as_array().unwrap();
    let ltt = by_site.iter().find(|s| s["detail"] == json!("LTT")).expect("YouTube LTT site row");
    assert_eq!(ltt["name"], json!("YouTube"));
    assert_eq!(ltt["domain"], json!("youtube.com"));
    assert_eq!(ltt["detail_kind"], json!("channel"));
    assert_eq!(ltt["ms"], json!(60_000));
    assert_eq!(ltt["browsers"], json!([{"browser": "Librewolf", "ms": 60_000}]));

    let rust = by_site.iter().find(|s| s["detail"] == json!("rust")).expect("reddit r/rust site row");
    assert_eq!(rust["name"], json!("Reddit"));
    assert_eq!(rust["detail_kind"], json!("subreddit"));
    assert_eq!(rust["ms"], json!(30_000));
    assert_eq!(rust["browsers"], json!([{"browser": "Firefox", "ms": 30_000}]));

    // /watch stays site-only: detail is null, still grouped under YouTube.
    let watch = by_site.iter().find(|s| s["name"] == json!("YouTube") && s["detail"].is_null()).expect("site-only YouTube row");
    assert_eq!(watch["ms"], json!(20_000));

    // by_browser: per-browser totals from data.browser (sorted desc by ms).
    let by_browser = r.body["by_browser"].as_array().unwrap();
    let expected_browsers = vec![json!({"browser": "Librewolf", "ms": 80_000}), json!({"browser": "Firefox", "ms": 30_000})];
    assert_eq!(by_browser, &expected_browsers);

    // Timeline (device-filtered): Firefox on dev-detail is clipped to its 30 s
    // OUTSIDE the web overlap — without cancel-out it would span [30s,90s].
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/timeline?start_ms=0&end_ms={range_end}&device=dev-detail"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let intervals = r.body["intervals"].as_array().unwrap();
    let firefox = intervals.iter().find(|t| t["name"] == json!("Firefox")).expect("Firefox segment on dev-detail");
    assert_eq!(firefox["start_ms"].as_i64().unwrap(), base + 60_000, "the [30s,60s] web overlap must be cancelled out");
    assert_eq!(firefox["end_ms"].as_i64().unwrap(), base + 90_000);

    // ---- browser filter ----------------------------------------------------
    let r = call(&mut app, Method::GET, &format!("{summary_uri}&browser=Librewolf"), Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 80_000); // A + E only
    assert!(r.body["by_app"].as_array().unwrap().is_empty()); // window rows have no browser
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 2); // YouTube LTT + site-only YouTube
    assert_eq!(r.body["by_browser"], json!([{"browser": "Librewolf", "ms": 80_000}]));

    // ---- detail-kind filter -------------------------------------------------
    let r = call(&mut app, Method::GET, &format!("{summary_uri}&detail_kind=subreddit"), Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 30_000); // reddit r/rust only
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 1);
    assert_eq!(by_site[0]["detail"], json!("rust"));

    // Combined: Firefox + channel kind → nothing matches.
    let r = call(&mut app, Method::GET, &format!("{summary_uri}&browser=Firefox&detail_kind=channel"), Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 0);

    // Timeline endpoint honours the browser filter too: only Firefox's web row
    // (reddit r/rust) remains — window rows carry no browser and drop out.
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/timeline?start_ms=0&end_ms={range_end}&browser=Firefox"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let intervals = r.body["intervals"].as_array().unwrap();
    assert_eq!(intervals.len(), 1);
    assert_eq!(intervals[0]["name"], json!("Reddit"));
    assert_eq!(intervals[0]["start_ms"].as_i64().unwrap(), base + 150_000);
    assert_eq!(intervals[0]["end_ms"].as_i64().unwrap(), base + 180_000);

    // ---- /current exposes detail + browser ----------------------------------
    let r = call(&mut app, Method::GET, "/api/v2/current", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    // Latest active row = C (reddit r/rust, starts latest).
    assert_eq!(r.body["type"], json!("browser"));
    assert_eq!(r.body["site"], json!("Reddit"));
    assert_eq!(r.body["detail"], json!("rust"));
    assert_eq!(r.body["detail_kind"], json!("subreddit"));
    assert_eq!(r.body["browser"], json!("Firefox"));
}

/// Detail-path trace (server leg): the exact §5.4 payloads that carry a YouTube
/// /watch channel — the AGENT-RELAY shape (agent-enriched domain/site + the
/// extension-supplied detail/detail_kind/browser) and the raw DIRECT-mode shape
/// (no domain/site). Both must land with the channel intact and display site
/// "YouTube" (never "You Tube") on /current + by_site, grouped per detail.
#[tokio::test]
async fn watch_channel_detail_survives_server_current_and_by_site() {
    let (mut app, _path) = test_app_seeded("watchdetail", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 300_000; // 5 min ago — everything lands inside [0, range_end]
    let range_end = now + 60_000;

    // dev-agent-shape: the agent's relay payload — data already carries the
    // locally-enriched domain/site plus the extension's detail fields.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-agent-shape", "hostname": "agent-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 60_000,
                  "data": {
                      "url": "https://www.youtube.com/watch?v=aaa",
                      "title": "Some Video - YouTube",
                      "browser": "Librewolf",
                      "domain": "youtube.com",
                      "site": "YouTube",
                      "detail": "vlogbrothers",
                      "detail_kind": "channel"
                  } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));

    // dev-direct-shape: the raw extension payload (direct-to-server mode) —
    // NO domain/site; the server enriches them and must preserve the supplied
    // detail/detail_kind/browser (/watch URLs have no URL-derivable detail).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-direct-shape", "hostname": "direct-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 120_000, "duration_ms": 30_000,
                  "data": {
                      "url": "https://youtube.com/watch?v=bbb",
                      "title": "vid2",
                      "browser": "Firefox",
                      "detail": "LTT",
                      "detail_kind": "channel"
                  } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));

    // ---- by_site: both rows display "YouTube", grouped per detail ------------
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 90_000);
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 2);
    for row in by_site {
        assert_eq!(row["name"], json!("YouTube"), "site must be the mapped brand, never 'You Tube'");
        assert_eq!(row["domain"], json!("youtube.com"));
    }
    let vlogs = by_site.iter().find(|s| s["detail"] == json!("vlogbrothers")).expect("vlogbrothers row");
    assert_eq!(vlogs["detail_kind"], json!("channel"));
    assert_eq!(vlogs["ms"], json!(60_000));
    assert_eq!(vlogs["browsers"], json!([{"browser": "Librewolf", "ms": 60_000}]));
    let ltt = by_site.iter().find(|s| s["detail"] == json!("LTT")).expect("LTT row");
    assert_eq!(ltt["detail_kind"], json!("channel"));
    assert_eq!(ltt["ms"], json!(30_000));
    assert_eq!(ltt["browsers"], json!([{"browser": "Firefox", "ms": 30_000}]));

    // ---- /current: the latest web row (direct shape) carries the channel ----
    let r = call(&mut app, Method::GET, "/api/v2/current", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"));
    assert_eq!(r.body["site"], json!("YouTube"));
    assert_eq!(r.body["domain"], json!("youtube.com"));
    assert_eq!(r.body["detail"], json!("LTT"));
    assert_eq!(r.body["detail_kind"], json!("channel"));
    assert_eq!(r.body["browser"], json!("Firefox"));
}

/// Login helper for the detail/title e2e tests below (fresh app per test).
async fn login(app: &mut axum::Router) -> String {
    let r = call(
        app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    r.body["token"].as_str().unwrap().to_string()
}

/// DISPLAY-LEVEL detail fallback on /current (mirror of the agent's
/// `web_detail_fallback`): when the latest web row carries NO detail (the
/// intermittent YouTube channel loss), the detail (+kind) of a SAME-DOMAIN web
/// row that genuinely overlaps its interval is reported. DISPLAY-ONLY — the
/// stored detail-less row is untouched, so summary/by_site still shows it as
/// site-only. The row's OWN detail always wins over the fallback.
#[tokio::test]
async fn current_detail_fallback_from_overlapping_same_domain_row() {
    let (mut app, _path) = test_app_seeded("fb-pos", "admin", "admin-pass-1").await;
    let token = login(&mut app).await;

    let now = timeutil::now_ms();
    let base = now - 300_000;
    let range_end = now + 60_000;

    // dev-fb-pos (base-relative):
    //   A web [0s, 60s]    youtube.com/@LTT        → detail LTT/channel (URL-derived)
    //   B web [45s, 105s]  youtube.com/watch?v=abc → site-only (no detail), starts
    //     LATER → wins /current; genuinely overlaps A (45s..60s) → fallback fills
    //     A's detail for DISPLAY only.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-fb-pos", "hostname": "fb-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 60_000,
                  "data": { "url": "https://youtube.com/@LTT", "title": "LTT", "browser": "Librewolf" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 45_000, "duration_ms": 60_000,
                  "data": { "url": "https://youtube.com/watch?v=abc", "title": "vid", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(2));

    // ---- /current: B is selected (latest start) and carries the FALLBACK detail
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-fb-pos", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"));
    assert_eq!(r.body["since_ms"].as_i64().unwrap(), base + 45_000, "the row's OWN fields stand");
    assert_eq!(r.body["url"], json!("https://youtube.com/watch?v=abc"));
    assert_eq!(r.body["detail"], json!("LTT"), "overlapping same-domain detail fills the gap");
    assert_eq!(r.body["detail_kind"], json!("channel"));

    // ---- DISPLAY-ONLY: summary/by_site keeps the rows exactly as ingested ----
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}&device=dev-fb-pos"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 2, "the detail-less row stays its own by_site row (no backfill)");
    let ltt = by_site.iter().find(|s| s["detail"] == json!("LTT")).expect("LTT row");
    assert_eq!(ltt["ms"], json!(60_000));
    let site_only = by_site.iter().find(|s| s["name"] == json!("YouTube") && s["detail"].is_null()).expect("site-only row");
    assert_eq!(site_only["ms"], json!(60_000));

    // ---- the row's OWN detail always wins (fallback never overrides it) ----
    // dev-fb-own: J [0s, 40s] youtube.com/@Other (detail=Other) overlaps
    // I [10s, 50s] youtube.com/watch?v=c with its OWN detail=Mine → I is
    // selected (starts later) and keeps "Mine".
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-fb-own", "hostname": "fb-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 40_000,
                  "data": { "url": "https://youtube.com/@Other", "browser": "Librewolf" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 10_000, "duration_ms": 40_000,
                  "data": { "url": "https://youtube.com/watch?v=c", "title": "vid c", "browser": "Librewolf", "detail": "Mine", "detail_kind": "channel" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(2));
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-fb-own", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["detail"], json!("Mine"), "the row's own detail always wins");
}

/// Fallback negative guards (agent mirror): an ADJACENT previous tile (closes
/// exactly where the current opens), an OUT-OF-INTERVAL row and a
/// DIFFERENT-DOMAIN row never leak their detail into the detail-less current
/// row. Each scenario lives on its own device so /current stays deterministic.
#[tokio::test]
async fn current_detail_fallback_negatives_never_leak() {
    let (mut app, _path) = test_app_seeded("fb-neg", "admin", "admin-pass-1").await;
    let token = login(&mut app).await;

    let now = timeutil::now_ms();
    let base = now - 300_000;

    // dev-fb-adj: previous tile [0s, 60s] WITH detail closes EXACTLY where the
    // current tile [60s, 120s] opens — adjacent ≠ overlapping → no leak.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-fb-adj", "hostname": "fb-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 60_000,
                  "data": { "url": "https://youtube.com/watch?v=a", "browser": "Librewolf", "detail": "TileChan", "detail_kind": "channel" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 60_000, "duration_ms": 60_000,
                  "data": { "url": "https://youtube.com/watch?v=b", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(2));
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-fb-adj", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["since_ms"].as_i64().unwrap(), base + 60_000);
    assert!(r.body["detail"].is_null(), "an adjacent tile's detail must not leak");
    assert!(r.body["detail_kind"].is_null());

    // dev-fb-out: candidate [0s, 30s] ENDED before the current [60s, 120s]
    // started → out of interval → no leak.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-fb-out", "hostname": "fb-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 30_000,
                  "data": { "url": "https://youtube.com/watch?v=c", "browser": "Librewolf", "detail": "OldChan", "detail_kind": "channel" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 60_000, "duration_ms": 60_000,
                  "data": { "url": "https://youtube.com/watch?v=d", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(2));
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-fb-out", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body["detail"].is_null(), "out-of-interval detail must not leak");

    // dev-fb-diff: the candidate overlaps but is reddit.com (different domain)
    // → no leak into the youtube.com current row.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-fb-diff", "hostname": "fb-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 30_000, "duration_ms": 60_000,
                  "data": { "url": "https://reddit.com/r/rust", "browser": "Firefox" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 60_000, "duration_ms": 60_000,
                  "data": { "url": "https://youtube.com/watch?v=e", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(2));
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-fb-diff", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["site"], json!("YouTube"));
    assert!(r.body["detail"].is_null(), "different-domain detail must not leak");
}

/// Open-segment case (agent mirror): the current row is an OPEN (dur-0) web
/// segment without detail; its interval counts up to NOW, so a closed
/// same-domain row that genuinely overlaps [ts, now] carries the detail.
#[tokio::test]
async fn current_detail_fallback_open_row_counts_to_now() {
    let (mut app, _path) = test_app_seeded("fb-open", "admin", "admin-pass-1").await;
    let token = login(&mut app).await;

    let now = timeutil::now_ms();

    // dev-fb-open:
    //   K web [now-3s, now-0.5s] youtube.com/watch?v=f → detail OpenChan (closed)
    //   L web [now-1s, now-1s]   youtube.com/          → OPEN (dur 0), no detail,
    //     starts latest → wins /current; counts to now → overlaps K.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-fb-open", "hostname": "fb-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": now - 3_000, "duration_ms": 2_500,
                  "data": { "url": "https://youtube.com/watch?v=f", "browser": "Librewolf", "detail": "OpenChan", "detail_kind": "channel" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": now - 1_000, "duration_ms": 0,
                  "data": { "url": "https://youtube.com/", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(2));

    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-fb-open", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"));
    assert_eq!(r.body["since_ms"].as_i64().unwrap(), now - 1_000, "the open row's own fields stand");
    assert_eq!(r.body["duration_ms"].as_i64().unwrap(), 0, "open web row: stored duration stands");
    assert_eq!(r.body["detail"], json!("OpenChan"), "open current counts to now → overlapping detail fills");
    assert_eq!(r.body["detail_kind"], json!("channel"));
}

/// Hero-sub contract on /current: the stored video TITLE ships through when
/// present (the hero shows the title, not the raw url); a title-less row
/// answers title=null with url/domain carrying the display fallback. (Title
/// storage is pinned by the ingest unit test; this proves the full path.)
#[tokio::test]
async fn current_passes_title_through_when_present() {
    let (mut app, _path) = test_app_seeded("cur-title", "admin", "admin-pass-1").await;
    let token = login(&mut app).await;

    let now = timeutil::now_ms();
    let base = now - 300_000;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-title-a", "hostname": "title-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 30_000,
                  "data": { "url": "https://youtube.com/watch?v=t1", "title": "Some Video - YouTube", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(1));

    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-title-a", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"));
    assert_eq!(r.body["title"], json!("Some Video - YouTube"), "the title must ship, never be dropped");
    assert_eq!(r.body["url"], json!("https://youtube.com/watch?v=t1"));

    // Title-less row → title null (hero falls back to url/domain), url/domain ship.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-title-b", "hostname": "title-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 30_000,
                  "data": { "url": "https://reddit.com/r/rust", "browser": "Firefox" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(1));
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-title-b", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.body["title"].is_null(), "title absent → null, url/domain carry the display");
    assert_eq!(r.body["url"], json!("https://reddit.com/r/rust"));
    assert_eq!(r.body["domain"], json!("reddit.com"));
}

/// §5.4 ingest passthrough → /summary: a STORED web detail surfaces on the
/// by_site rows (detail + detail_kind) — both the extension-supplied /watch
/// detail and the URL-derived detail for known sites; a detail-less row stays
/// a single site-only row with detail null.
#[tokio::test]
async fn stored_web_detail_surfaces_in_summary_by_site() {
    let (mut app, _path) = test_app_seeded("bs-detail", "admin", "admin-pass-1").await;
    let token = login(&mut app).await;

    let now = timeutil::now_ms();
    let base = now - 300_000;
    let range_end = now + 60_000;

    // dev-bs (base-relative):
    //   P web [0s, 30s]    youtube.com/watch?v=p  + extension detail vlogbrothers/channel
    //   Q web [60s, 90s]   reddit.com/r/rust      → detail rust/subreddit (URL-derived)
    //   R web [120s, 150s] youtube.com/watch?v=r  → site-only (detail null)
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-bs", "hostname": "bs-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 30_000,
                  "data": { "url": "https://youtube.com/watch?v=p", "title": "vid p", "browser": "Librewolf", "detail": "vlogbrothers", "detail_kind": "channel" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 60_000, "duration_ms": 30_000,
                  "data": { "url": "https://reddit.com/r/rust", "browser": "Firefox" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 120_000, "duration_ms": 30_000,
                  "data": { "url": "https://youtube.com/watch?v=r", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(3));

    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}&device=dev-bs"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 90_000);
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 3, "one row per (site, detail) — detail-less stays separate");

    let vlogs = by_site.iter().find(|s| s["detail"] == json!("vlogbrothers")).expect("stored detail must surface");
    assert_eq!(vlogs["name"], json!("YouTube"));
    assert_eq!(vlogs["detail_kind"], json!("channel"));
    assert_eq!(vlogs["ms"], json!(30_000));

    let rust = by_site.iter().find(|s| s["detail"] == json!("rust")).expect("URL-derived detail must surface");
    assert_eq!(rust["name"], json!("Reddit"));
    assert_eq!(rust["detail_kind"], json!("subreddit"));
    assert_eq!(rust["ms"], json!(30_000));

    let site_only = by_site.iter().find(|s| s["name"] == json!("YouTube") && s["detail"].is_null()).expect("site-only row");
    assert!(site_only["detail_kind"].is_null());
    assert_eq!(site_only["ms"], json!(30_000));
}

/// Query-time site normalization: rows stored with odd labels (an odd
/// client-supplied `site` rides through enrichment untouched) must DISPLAY as
/// the mapped brand on /current + by_site — "You Tube" → "YouTube"
/// (youtube.com), "chatGPT" → "ChatGPT" (chatgpt.com) — without a DB backfill.
/// Grouping stays per (site, detail): the correctly-labeled repeat on the same
/// domain+detail folds into the SAME row, and the site filter matches the
/// normalized name.
#[tokio::test]
async fn odd_stored_site_labels_normalize_at_query_time() {
    let (mut app, _path) = test_app_seeded("sitenorm", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 300_000;
    let range_end = now + 60_000;

    // dev-norm (base-relative) — odd labels stored VERBATIM (enrichment only
    // fills missing fields, so these ride through untouched):
    //   A web [0s, 30s]   chatgpt.com        site="chatGPT"  browser=Firefox
    //   B web [60s, 90s]  youtube.com/watch  site="YouTube"  detail=LTT/channel  browser=Librewolf
    //   C web [120s,140s] youtube.com/watch  site="You Tube" detail=LTT/channel  browser=Librewolf
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-norm", "hostname": "norm-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 30_000,
                  "data": { "url": "https://chatgpt.com/", "domain": "chatgpt.com", "site": "chatGPT", "title": "chat", "browser": "Firefox" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 60_000, "duration_ms": 30_000,
                  "data": { "url": "https://youtube.com/watch?v=a", "domain": "youtube.com", "site": "YouTube", "title": "vid", "detail": "LTT", "detail_kind": "channel", "browser": "Librewolf" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 120_000, "duration_ms": 20_000,
                  "data": { "url": "https://youtube.com/watch?v=b", "domain": "youtube.com", "site": "You Tube", "title": "vid2", "detail": "LTT", "detail_kind": "channel", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(3));

    // ---- by_site: normalized names fold the odd + correct labels together ----
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 80_000);
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 2, "no 'You Tube'/'chatGPT' split — normalized names fold");
    let yt = by_site.iter().find(|s| s["name"] == json!("YouTube")).expect("YouTube row");
    assert_eq!(yt["domain"], json!("youtube.com"));
    assert_eq!(yt["detail"], json!("LTT"));
    assert_eq!(yt["detail_kind"], json!("channel"));
    assert_eq!(yt["ms"], json!(50_000), "30s correct-label + 20s odd-label, same (site, detail)");
    assert_eq!(yt["browsers"], json!([{"browser": "Librewolf", "ms": 50_000}]));
    let gpt = by_site.iter().find(|s| s["name"] == json!("ChatGPT")).expect("ChatGPT row");
    assert_eq!(gpt["ms"], json!(30_000));
    assert!(
        !by_site.iter().any(|s| s["name"] == json!("You Tube") || s["name"] == json!("chatGPT")),
        "odd labels must never surface in by_site"
    );

    // Timeline labels are normalized too (classify feeds it).
    let timeline = r.body["timeline"].as_array().unwrap();
    assert!(
        !timeline.iter().any(|t| t["name"] == json!("You Tube") || t["name"] == json!("chatGPT")),
        "odd labels must never surface in the timeline"
    );

    // ---- /current: the latest row is the odd-labeled one → normalized ------
    let r = call(&mut app, Method::GET, "/api/v2/current", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"));
    assert_eq!(r.body["site"], json!("YouTube"), "odd stored label must normalize at query time");
    assert_eq!(r.body["detail"], json!("LTT"));
    assert_eq!(r.body["detail_kind"], json!("channel"));
    assert_eq!(r.body["browser"], json!("Librewolf"));

    // ---- site filter matches the NORMALIZED name ----------------------------
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}&site=YouTube"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 50_000, "site=YouTube finds odd-labeled rows too");
    assert_eq!(r.body["by_site"].as_array().unwrap().len(), 1);
}

/// §19.2 AUTHORITATIVE DEDUPE: for a device+interval covered by web events, the
/// browser-app row is superseded EVERYWHERE — /current prefers the web entry
/// (even though the app row starts LATER), and summary/timeline/top-apps/export
/// contribute 0 ms for it. Browser time lands in exactly one source (web).
#[tokio::test]
async fn web_events_supersede_browser_app_row_everywhere() {
    let (mut app, _path) = test_app_seeded("dedupe", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 300_000; // 5 min ago — everything lands inside [0, range_end]
    let range_end = now + 60_000;

    // dev-dedupe (base-relative):
    //   A web [base, base+90s]     reddit.com/r/rust browser=Firefox → Reddit/subreddit
    //   B win [base+30s, base+60s] Firefox (firefox.exe) — FULLY covered by A
    //     → superseded everywhere: 0 ms in summary/timeline/export, /current shows A.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-dedupe", "hostname": "dedupe-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 90_000,
                  "data": { "url": "https://reddit.com/r/rust", "title": "rust", "browser": "Firefox" } },
                { "bucket": "aw-watcher-window", "timestamp_ms": base + 30_000, "duration_ms": 30_000,
                  "data": { "app": "Firefox", "exe": "firefox.exe", "title": "rust" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(2));

    // ---- summary: browser time counted ONCE (web only) -----------------------
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}&device=dev-dedupe"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 90_000, "browser time counted once (web only)");
    let by_app = r.body["by_app"].as_array().unwrap();
    assert!(
        !by_app.iter().any(|a| a["name"] == json!("Firefox")),
        "fully covered browser-app row must contribute 0 ms to by_app"
    );
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 1);
    assert_eq!(by_site[0]["name"], json!("Reddit"));
    assert_eq!(by_site[0]["ms"], json!(90_000));

    // ---- timeline: no browser-app segment; only the web interval --------------
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/timeline?start_ms=0&end_ms={range_end}&device=dev-dedupe"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let intervals = r.body["intervals"].as_array().unwrap();
    assert!(!intervals.iter().any(|t| t["name"] == json!("Firefox")), "browser-app row must not appear in the timeline");
    assert_eq!(intervals.len(), 1);
    assert_eq!(intervals[0]["name"], json!("Reddit"));
    assert_eq!(intervals[0]["start_ms"].as_i64().unwrap(), base);
    assert_eq!(intervals[0]["end_ms"].as_i64().unwrap(), base + 90_000);

    // ---- /current: the WEB entry wins even though the app row starts LATER ----
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-dedupe", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"), "/current must prefer the web entry over the browser-app row");
    assert_ne!(r.body["type"], json!("app"));
    assert_eq!(r.body["site"], json!("Reddit"));
    assert_eq!(r.body["detail"], json!("rust"));
    assert_eq!(r.body["browser"], json!("Firefox"));
    assert_eq!(r.body["since_ms"].as_i64().unwrap(), base);
    assert_eq!(r.body["duration_ms"].as_i64().unwrap(), 90_000);

    // ---- export: web-covered browser time contributes 0 ms (row drops out) ----
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/export?start_ms=0&end_ms={range_end}&device=dev-dedupe&format=json"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let rows = r.body["rows"].as_array().unwrap();
    assert!(
        !rows.iter().any(|row| row["type"] == json!("app") && row["name"] == json!("Firefox")),
        "fully covered browser-app row must not contribute ms to the export"
    );
    let web_row = rows.iter().find(|row| row["type"] == json!("browser")).expect("web row in export");
    assert_eq!(web_row["duration_ms"].as_i64().unwrap(), 90_000);
}

/// §19.2 item 3 DIRECT-MODE PARITY: in direct mode there is NO agent-side
/// cancel-out — the server's query-time cancel-out is the only guard, and it is
/// device-scoped. With the extension reporting under the SAME device id as the
/// agent (§19.1 alignment), exactly one source is counted per interval.
#[tokio::test]
async fn direct_mode_aligned_device_id_counts_browser_time_once() {
    let (mut app, _path) = test_app_seeded("align", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 300_000;
    let range_end = now + 60_000;

    // Batch 1 — the AGENT's relay shape (desktop watchers), device "dev-shared":
    //   win [base+15s, base+45s] Chrome (chrome.exe), 30 s.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-shared", "hostname": "shared-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-window", "timestamp_ms": base + 15_000, "duration_ms": 30_000,
                  "data": { "app": "Chrome", "exe": "chrome.exe", "title": "docs" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));

    // Batch 2 — the EXTENSION's direct server-mode shape (§5.4, same device id):
    //   web [base, base+60s] youtube.com browser=Librewolf — FULLY covers the app row.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-shared", "hostname": "shared-pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 60_000,
                  "data": { "url": "https://youtube.com/@LTT", "title": "LTT", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));

    // Exactly one source counted: the web interval only (app row fully covered).
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}&device=dev-shared"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 60_000, "exactly one source counted per interval");
    let by_app = r.body["by_app"].as_array().unwrap();
    assert!(!by_app.iter().any(|a| a["name"] == json!("Chrome")), "covered browser-app row contributes 0 ms");
    let devices = r.body["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1, "aligned sources land under ONE device");
    assert_eq!(devices[0]["id"], json!("dev-shared"));
    assert_eq!(devices[0]["ms"].as_i64().unwrap(), 60_000);

    // /current prefers the web entry (app row starts later but is superseded).
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-shared", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"));
    assert_eq!(r.body["site"], json!("YouTube"));
}

/// §19.1 THE CRITICAL TRAP (pinned as documented behavior): when the agent and
/// the extension report under DIFFERENT device ids, the per-device cancel-out
/// cannot align them — both sources count and browser time double-counts for the
/// overlap. This is exactly why direct mode MUST reuse the agent's device id
/// (the extension reads it from the agent's /health at startup; see README).
/// Per-device scoping itself stays intentional: genuinely separate machines must
/// not cancel each other (pinned by website_detail_browser_dimension_and_cancel_out).
#[tokio::test]
async fn mismatched_device_ids_double_count_is_documented_behavior() {
    let (mut app, _path) = test_app_seeded("mismatch", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 300_000;
    let range_end = now + 60_000;

    // Agent under "dev-agent-x": win [base, base+60s] Firefox (firefox.exe).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-agent-x", "hostname": "pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-window", "timestamp_ms": base, "duration_ms": 60_000,
                  "data": { "app": "Firefox", "exe": "firefox.exe", "title": "wiki" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(1));

    // Extension under a DIFFERENT id "ext-librewolf-…": web [base+15s, base+45s].
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "ext-librewolf-0a1b2c3d4e5f6789" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 15_000, "duration_ms": 30_000,
                  "data": { "url": "https://reddit.com/r/rust", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(1));

    // DOCUMENTED double-count: 60 s (agent device) + 30 s (extension device) = 90 s.
    // The fix is device-id alignment (§19.1), NOT cross-device cancel-out — two
    // real machines browsing concurrently must each keep their own time.
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 90_000, "mismatched device ids double-count the overlap (documented)");
    let devices = r.body["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2);
}

/// The extension's DIRECT server-mode payload shape (§19.1) is accepted by
/// /api/v2/ingest as-is: {device:{id, os, tz fields}, events:[{bucket, ...}]} —
/// no new endpoint, enrichment + device clock registration applied.
#[tokio::test]
async fn server_mode_extension_payload_shape_accepted() {
    let (mut app, _path) = test_app_seeded("shape", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    // Exactly what background.js posts in server mode (device id auto-generated or
    // agent-aligned; clock fields shipped so day boundaries follow the browser's TZ).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "ext-librewolf-0a1b2c3d4e5f6789", "os": "Win32", "tz_offset_min": 330, "tz_name": "India Standard Time" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": now - 10_000, "duration_ms": 5_000,
                  "data": { "url": "https://github.com/aaryan-d/time-usage-tracker", "title": "repo", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));
    assert_eq!(r.body["merged"], json!(0));
    assert_eq!(r.body["rejected"], json!(0));

    // Enrichment applied at ingest; device registered with its clock.
    let r = call(&mut app, Method::GET, "/api/v2/current?device=ext-librewolf-0a1b2c3d4e5f6789", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"));
    assert_eq!(r.body["site"], json!("GitHub"));
    assert_eq!(r.body["domain"], json!("github.com"));
    assert_eq!(r.body["browser"], json!("Librewolf"));

    let r = call(&mut app, Method::GET, "/api/v2/devices", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    let devs = r.body["devices"].as_array().unwrap();
    assert_eq!(devs.len(), 1);
    assert_eq!(devs[0]["tz_offset_min"], json!(330));
    assert_eq!(devs[0]["tz_name"], json!("India Standard Time"));

    // Heartbeat merge: the SAME timestamp+data re-sent with a grown duration merges.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "ext-librewolf-0a1b2c3d4e5f6789" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": now - 10_000, "duration_ms": 20_000,
                  "data": { "url": "https://github.com/aaryan-d/time-usage-tracker", "title": "repo", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(0));
    assert_eq!(r.body["merged"], json!(1));
}

/// CONCURRENT MULTI-TAB web events: the extension emits web events for
/// multiple concurrently-active tabs (focused tab + audible/playing tabs),
/// each with its own open/close segment and url/title/detail. Server side:
/// per-tab rows stay separate (no cross-tab collapse), a same-tab heartbeat
/// merges into ONE row (no double-count), /summary by_site SUMS the
/// concurrent tabs' time per site (X + YouTube both counted; the two X tabs
/// summed), the daily totals include every tab's time, the timeline band
/// folds overlapping same-site segments (no double-count), and /current
/// reports the most-recently-started active web row.
#[tokio::test]
async fn concurrent_tabs_sum_per_site_and_daily_without_double_counting() {
    let (mut app, _path) = test_app_seeded("concurrent-tabs", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 600_000; // 10 min ago — all segments in the recent past
    let range_end = now + 60_000;

    // Three concurrent tabs on ONE device:
    //   Tab A (focused): X home      [base, base+30s]
    //   Tab B (audible): YouTube vid [base+10s, base+40s]
    //   Tab C:           X explore   [base+5s, base+25s]
    // (twitter.com/x.com reserved paths stay site-only — no detail split.)
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-tabs", "hostname": "pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 30_000,
                  "data": { "url": "https://twitter.com/home", "title": "Home", "browser": "Librewolf" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 10_000, "duration_ms": 30_000,
                  "data": { "url": "https://www.youtube.com/watch?v=x", "title": "vid", "browser": "Librewolf" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 5_000, "duration_ms": 20_000,
                  "data": { "url": "https://twitter.com/explore", "title": "Explore", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(3), "three concurrent tabs = three rows");
    assert_eq!(r.body["merged"], json!(0));

    // Same-tab heartbeat re-emit (tab A: same ts + same data, longer duration)
    // → merges into tab A's ONE row: no duplicate, no double-count — even
    // though the other tabs' rows share/overlap its timestamp.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-tabs" },
            "events": [
                { "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 45_000,
                  "data": { "url": "https://twitter.com/home", "title": "Home", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(0), "same-tab heartbeat must not insert a duplicate row");
    assert_eq!(r.body["merged"], json!(1));

    // ---- /summary: by_site SUMS concurrent tabs per site ------------------
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    // X: tab A (extended to 45 s) + tab C (20 s) = 65 s; YouTube: 30 s;
    // total: every concurrent tab counts (95 s).
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 95_000, "concurrent tabs all count");
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 2, "one row per site (X + YouTube)");
    let x = by_site.iter().find(|s| s["name"] == json!("X")).expect("X site row");
    assert_eq!(x["ms"].as_i64().unwrap(), 65_000, "two concurrent X tabs summed per site");
    let yt = by_site.iter().find(|s| s["name"] == json!("YouTube")).expect("YouTube site row");
    assert_eq!(yt["ms"].as_i64().unwrap(), 30_000);

    // ---- daily totals: the day includes every concurrent tab ---------------
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/analytics/daily?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let days = r.body["days"].as_array().unwrap();
    let day_total: i64 = days.iter().map(|d| d["total_ms"].as_i64().unwrap()).sum();
    assert_eq!(day_total, 95_000, "daily totals sum concurrent tabs' time");

    // ---- timeline: overlapping same-site segments fold into ONE band
    // segment (no double-count); YouTube renders its own segment.
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/timeline?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let intervals = r.body["intervals"].as_array().unwrap();
    let x_segs: Vec<&Value> = intervals
        .iter()
        .filter(|i| i["type"] == json!("browser") && i["name"] == json!("X"))
        .collect();
    assert_eq!(x_segs.len(), 1, "concurrent same-site tabs render as ONE band segment");
    assert_eq!(x_segs[0]["start_ms"].as_i64().unwrap(), base);
    assert_eq!(x_segs[0]["end_ms"].as_i64().unwrap(), base + 45_000);
    let yt_segs: Vec<&Value> = intervals
        .iter()
        .filter(|i| i["type"] == json!("browser") && i["name"] == json!("YouTube"))
        .collect();
    assert_eq!(yt_segs.len(), 1);
    assert_eq!(yt_segs[0]["start_ms"].as_i64().unwrap(), base + 10_000);
    assert_eq!(yt_segs[0]["end_ms"].as_i64().unwrap(), base + 40_000);

    // ---- /current: the MOST-RECENTLY-STARTED active web row wins -----------
    // Tab B (base+10 s) started later than tab C (base+5 s) and tab A (base).
    let r = call(&mut app, Method::GET, "/api/v2/current", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"));
    assert_eq!(r.body["url"], json!("https://www.youtube.com/watch?v=x"));
    assert_eq!(r.body["since_ms"].as_i64().unwrap(), base + 10_000);
}

/// Audit finding 5: a late detail arrival (same ts, data = stored data PLUS
/// detail/detail_kind) must MERGE into the existing row — NOT insert an
/// overlapping duplicate (double-count + split by_site). The /watch URL stays
/// site-only at enrichment, so the first row lands without detail; the second
/// ingest ships the same fields plus detail/detail_kind for the same timestamp.
#[tokio::test]
async fn late_detail_arrival_merges_not_duplicates() {
    let (mut app, _path) = test_app_seeded("late-detail", "admin", "admin-pass-1").await;

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 300_000; // 5 min ago — lands inside [0, range_end]
    let range_end = now + 60_000;

    // First arrival: /watch URL — enrichment adds domain/site but NO detail
    // (site-only), so the stored row has no detail keys.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-late", "hostname": "late-pc", "os": "windows" },
            "events": [{
                "bucket": "aw-watcher-web",
                "timestamp_ms": base,
                "duration_ms": 60_000,
                "data": { "url": "https://youtube.com/watch?v=abc", "title": "vid", "browser": "Librewolf" },
            }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));
    assert_eq!(r.body["merged"], json!(0));

    // Late detail arrival: SAME ts, same base fields + detail/detail_kind →
    // merged into the ONE existing row (shorter duration → end keeps max).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-late", "hostname": "late-pc", "os": "windows" },
            "events": [{
                "bucket": "aw-watcher-web",
                "timestamp_ms": base,
                "duration_ms": 45_000,
                "data": {
                    "url": "https://youtube.com/watch?v=abc",
                    "title": "vid",
                    "browser": "Librewolf",
                    "detail": "abc",
                    "detail_kind": "clip",
                },
            }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(0), "late detail must not insert a duplicate row");
    assert_eq!(r.body["merged"], json!(1));

    // Summary: ONE YouTube row carrying the detail — no double-count, no split.
    let summary_uri = format!("/api/v2/summary?start_ms=0&end_ms={range_end}");
    let r = call(&mut app, Method::GET, &summary_uri, Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 60_000, "merged row keeps max end (60 s), not 105 s");
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 1, "detail must not split by_site into two rows");
    let yt = &by_site[0];
    assert_eq!(yt["name"], json!("YouTube"));
    assert_eq!(yt["detail"], json!("abc"));
    assert_eq!(yt["detail_kind"], json!("clip"));
    assert_eq!(yt["ms"], json!(60_000));

    // Export: exactly one raw web row, full 60 s (max end), no duplicate row.
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/export?start_ms=0&end_ms={range_end}&format=json"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let rows = r.body["rows"].as_array().unwrap();
    let web_rows: Vec<&Value> = rows.iter().filter(|row| row["type"] == json!("browser")).collect();
    assert_eq!(web_rows.len(), 1, "late detail must merge, not add a second export row");
    assert_eq!(web_rows[0]["duration_ms"].as_i64().unwrap(), 60_000);
}

/// §20.1 S1: OPEN (dur-0) segments count in ALL range analytics — summary
/// totals + the idle union, timeline segments, and /current's open flag —
/// capped by the requested range end (device last_seen ≈ now here).
#[tokio::test]
async fn open_segments_count_in_range_analytics() {
    let (mut app, _path) = test_app_seeded("open-seg", "admin", "admin-pass-1").await;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    // Open Chrome window segment at now-60s (dur 0) + OPEN idle afk at now-40s.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-open" },
            "events": [
                { "bucket": "aw-watcher-window", "timestamp_ms": now - 60_000, "duration_ms": 0,
                  "data": { "app": "Chrome", "title": "docs" } },
                { "bucket": "aw-watcher-afk", "timestamp_ms": now - 40_000, "duration_ms": 0,
                  "data": { "status": "idle" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(2));

    // Range ends 30 s after the window start (in the past) → deterministic caps.
    let end = now - 30_000;

    // ---- summary: open segment counted, idle union includes the open idle ---
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={end}&device=dev-open"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    // Chrome extended to `end`: [now-60s, now-30s] = 30 s raw; idle union
    // [now-40s, now-30s] = 10 s clips it → active 20 s.
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 20_000, "open segment must count (range-capped)");
    assert_eq!(r.body["idle_ms"].as_i64().unwrap(), 10_000, "open idle segment joins the idle union");
    let by_app = r.body["by_app"].as_array().unwrap();
    assert_eq!(by_app[0]["name"], json!("Chrome"));
    assert_eq!(by_app[0]["ms"], json!(20_000));

    // ---- timeline: Chrome split by the idle gap; idle segment rendered ------
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/timeline?start_ms=0&end_ms={end}&device=dev-open"),
        Some(&token),
        None,
    )
    .await;
    let intervals = r.body["intervals"].as_array().unwrap();
    let chrome = intervals.iter().find(|t| t["name"] == json!("Chrome")).expect("Chrome segment");
    assert_eq!(chrome["start_ms"].as_i64().unwrap(), now - 60_000);
    assert_eq!(chrome["end_ms"].as_i64().unwrap(), now - 40_000, "idle overlap clipped out");
    let idle = intervals.iter().find(|t| t["type"] == json!("idle")).expect("idle segment");
    assert_eq!(idle["start_ms"].as_i64().unwrap(), now - 40_000);
    assert_eq!(idle["end_ms"].as_i64().unwrap(), end);

    // ---- /current: open=true + continuous elapsed ---------------------------
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-open", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("app"));
    assert_eq!(r.body["app"], json!("Chrome"));
    assert_eq!(r.body["open"], json!(true), "dur-0 agent row is an OPEN segment");
    assert!(r.body["duration_ms"].as_i64().unwrap() >= 60_000);
}

/// §20.1 S2: X-Forwarded-For is NOT trusted by default — forged XFF headers
/// cannot create separate rate-limit buckets (ConnectInfo IPs are used). The
/// per-username limit stops distributed brute force against one account.
#[tokio::test]
async fn login_rate_limit_ignores_xff_and_limits_per_username() {
    let (mut app, _path) = test_app_seeded("xff", "admin", "admin-pass-1").await;

    // (a) 6 attempts, 6 DIFFERENT real IPs, 6 different usernames, all forging
    // the SAME XFF "1.2.3.4". If XFF were trusted they would all bucket under
    // one IP → 429 on the 6th. Ignored → every attempt stays under both limits.
    for i in 0..6 {
        let r = login_from(&mut app, &format!("10.0.0.{}", i + 1), &format!("ghost{i}"), "nope", Some("1.2.3.4")).await;
        assert_ne!(r.status, StatusCode::TOO_MANY_REQUESTS, "XFF must not bucket attempts together (attempt {i})");
        assert_eq!(r.status, StatusCode::UNAUTHORIZED);
    }

    // (b) 6 attempts from 6 DIFFERENT IPs against ONE username → per-username
    // limit trips on the 6th even though each IP only made one attempt.
    for i in 0..5 {
        let r = login_from(&mut app, &format!("10.1.0.{}", i + 1), "admin", "nope", None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "attempt {i} under the username limit");
    }
    let r = login_from(&mut app, "10.1.0.6", "admin", "nope", None).await;
    assert_eq!(r.status, StatusCode::TOO_MANY_REQUESTS, "per-username limit must trip");
    assert_eq!(r.body["error"]["code"], json!("rate_limited"));
}

/// §20.1 S3: an admin password reset invalidates that user's sessions — the
/// old token dies immediately; a fresh login still works.
#[tokio::test]
async fn password_reset_invalidates_sessions() {
    let (mut app, _path) = test_app_seeded("pwreset", "admin", "admin-pass-1").await;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    let admin_token = r.body["token"].as_str().unwrap().to_string();

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/admin/users",
        Some(&admin_token),
        Some(json!({ "username": "alice", "password": "alice-pass-1" })),
    )
    .await;
    let alice_id = r.body["user"]["id"].as_i64().unwrap();

    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "alice", "password": "alice-pass-1" })),
    )
    .await;
    let alice_token = r.body["token"].as_str().unwrap().to_string();
    let r = call(&mut app, Method::GET, "/api/v2/auth/me", Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::OK);

    // Admin resets alice's password.
    let r = call(
        &mut app,
        Method::PUT,
        &format!("/api/v2/admin/users/{alice_id}"),
        Some(&admin_token),
        Some(json!({ "password": "alice-pass-2" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    // The OLD session is dead.
    let r = call(&mut app, Method::GET, "/api/v2/auth/me", Some(&alice_token), None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "password reset must invalidate sessions");

    // Fresh login with the new password works.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "alice", "password": "alice-pass-2" })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
}

/// §20.1 S5: /analytics/daily and /analytics/trends HONOR the category param
/// (the UI sends it; it was previously ignored).
#[tokio::test]
async fn daily_and_trends_honor_category_param() {
    let (mut app, _path) = test_app_seeded("catparam", "admin", "admin-pass-1").await;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 2 * timeutil::DAY_MS; // safely in the past
    let range_end = now + 60_000;

    // Chrome window (Uncategorized — no preset matches) + github.com web (Dev).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-cat" },
            "events": [
                { "bucket": "aw-watcher-window", "timestamp_ms": base, "duration_ms": 30_000,
                  "data": { "app": "Chrome", "title": "docs" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": base + 3_600_000, "duration_ms": 20_000,
                  "data": { "url": "https://github.com/aaryan-d/time-keep-" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(2));

    // daily unfiltered: 30 s + 20 s.
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/analytics/daily?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let sum: i64 = r.body["days"].as_array().unwrap().iter().filter_map(|d| d["total_ms"].as_i64()).sum();
    assert_eq!(sum, 50_000);

    // daily category=Dev: only the github web time.
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/analytics/daily?start_ms=0&end_ms={range_end}&category=Dev"),
        Some(&token),
        None,
    )
    .await;
    let sum: i64 = r.body["days"].as_array().unwrap().iter().filter_map(|d| d["total_ms"].as_i64()).sum();
    assert_eq!(sum, 20_000);

    // trends (day granularity), unfiltered vs category=Dev.
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/analytics/trends?start_ms=0&end_ms={range_end}&granularity=day"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let sum: i64 = r.body["periods"].as_array().unwrap().iter().filter_map(|p| p["total_ms"].as_i64()).sum();
    assert_eq!(sum, 50_000);

    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/analytics/trends?start_ms=0&end_ms={range_end}&granularity=day&category=Dev"),
        Some(&token),
        None,
    )
    .await;
    let sum: i64 = r.body["periods"].as_array().unwrap().iter().filter_map(|p| p["total_ms"].as_i64()).sum();
    assert_eq!(sum, 20_000);
}

/// §20.1 S9: out-of-range ingest `tz_offset_min` is DROPPED (device stays
/// NULL); in-range values are stored.
#[tokio::test]
async fn ingest_tz_offset_out_of_range_dropped() {
    let (mut app, _path) = test_app_seeded("tzval", "admin", "admin-pass-1").await;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    // Out-of-range (5000) → dropped.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-tzbad", "tz_offset_min": 5000 },
            "events": [{ "bucket": "aw-watcher-window", "timestamp_ms": now - 10_000, "duration_ms": 1_000, "data": { "app": "A" } }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    // In-range (-330) → stored.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-tzok", "tz_offset_min": -330 },
            "events": [{ "bucket": "aw-watcher-window", "timestamp_ms": now - 10_000, "duration_ms": 1_000, "data": { "app": "A" } }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    let r = call(&mut app, Method::GET, "/api/v2/devices", Some(&token), None).await;
    let devs = r.body["devices"].as_array().unwrap();
    let bad = devs.iter().find(|d| d["id"] == json!("dev-tzbad")).unwrap();
    assert!(bad["tz_offset_min"].is_null(), "out-of-range tz must be dropped (NULL)");
    let ok = devs.iter().find(|d| d["id"] == json!("dev-tzok")).unwrap();
    assert_eq!(ok["tz_offset_min"], json!(-330));
}

/// §20.1 S11: a late `browser` arrival (enrichment-only extra key) MERGES into
/// the existing row — not a duplicate (browser dimension adopted).
#[tokio::test]
async fn late_browser_arrival_merges() {
    let (mut app, _path) = test_app_seeded("browser-late", "admin", "admin-pass-1").await;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 300_000;
    let range_end = now + 60_000;

    // First arrival WITHOUT browser (site-only /watch).
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-bl" },
            "events": [{ "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 60_000,
                         "data": { "url": "https://youtube.com/watch?v=abc" } }],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(1));

    // Late browser field at the SAME ts → merge.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-bl" },
            "events": [{ "bucket": "aw-watcher-web", "timestamp_ms": base, "duration_ms": 45_000,
                         "data": { "url": "https://youtube.com/watch?v=abc", "browser": "Librewolf" } }],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(0), "browser arrival must not duplicate");
    assert_eq!(r.body["merged"], json!(1));

    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}&device=dev-bl"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 60_000, "max end kept");
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 1);
    assert_eq!(by_site[0]["name"], json!("YouTube"));
    assert_eq!(r.body["by_browser"], json!([{"browser": "Librewolf", "ms": 60_000}]));
}

/// §20.1 S12: goal `schedule` is EVALUATED — days (weekday names) and hours
/// ([start,end) windows) filter which activity pieces count toward a goal.
/// Malformed schedules are rejected at write time (400).
#[tokio::test]
async fn goal_schedule_evaluated() {
    let (mut app, _path) = test_app_seeded("goalsched", "admin", "admin-pass-1").await;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    let token = r.body["token"].as_str().unwrap().to_string();

    // Deterministic day math: force the merged-view offset to UTC.
    let r = call(
        &mut app,
        Method::PUT,
        "/api/v2/settings",
        Some(&token),
        Some(json!({ "timezone_offset_min": 0 })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);

    // Most recent Monday + Tuesday at UTC offset 0 (both safely in the past).
    let now = timeutil::now_ms();
    let today_idx = timeutil::local_day_index(now, 0);
    let js_dow = (today_idx.rem_euclid(7) + 4) % 7; // Sun=0 .. Mon=1
    let days_since_mon = (js_dow + 6) % 7; // Mon→0, Tue→1, … Sun→6
    let monday = (today_idx - days_since_mon) * timeutil::DAY_MS;
    let last_mon = monday - timeutil::DAY_MS; // last week's Monday (always past)
    let last_tue = last_mon + timeutil::DAY_MS;

    // Chrome 1 h on last Monday at 10:00 + Chrome 1 h on last Tuesday at 22:00.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-goal" },
            "events": [
                { "bucket": "aw-watcher-window", "timestamp_ms": last_mon + 10 * timeutil::HOUR_MS,
                  "duration_ms": 3_600_000, "data": { "app": "Chrome" } },
                { "bucket": "aw-watcher-window", "timestamp_ms": last_tue + 22 * timeutil::HOUR_MS,
                  "duration_ms": 3_600_000, "data": { "app": "Chrome" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(2));

    // Goals: no-schedule baseline + day + hour windows.
    let mk_goal = |schedule: Option<Value>| {
        let mut body = json!({ "name": "g", "direction": "more", "target_ms": 3_600_000, "target_kind": "app", "target_ref": "Chrome" });
        if let Some(s) = schedule {
            body["schedule"] = s;
        }
        body
    };
    let mut ids = Vec::new();
    for sched in [
        None,
        Some(json!({ "days": ["mon"] })),
        Some(json!({ "hours": [[9, 17]] })),
        Some(json!({ "hours": [[0, 8]] })),
    ] {
        let body = mk_goal(sched.clone());
        let r = call(&mut app, Method::POST, "/api/v2/goals", Some(&token), Some(body)).await;
        assert_eq!(r.status, StatusCode::CREATED, "goal with schedule {:?}", sched);
        ids.push(r.body["goal"]["id"].as_i64().unwrap());
    }

    // Malformed schedules → 400.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/goals",
        Some(&token),
        Some(mk_goal(Some(json!({ "days": "mon" })))),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "days must be an array");
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/goals",
        Some(&token),
        Some(mk_goal(Some(json!({ "hours": [[17, 9]] })))),
    )
    .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST, "hours need start < end");

    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/goals/progress?start_ms=0&end_ms={}", now + 60_000),
        Some(&token),
        None,
    )
    .await;
    let progress = r.body["progress"].as_array().unwrap();
    let cur = |id: i64| progress.iter().find(|p| p["goal"]["id"].as_i64() == Some(id)).unwrap()["current_ms"].as_i64().unwrap();
    // No schedule → both days count (2 h).
    assert_eq!(cur(ids[0]), 7_200_000);
    // days=["mon"] → Monday only (1 h).
    assert_eq!(cur(ids[1]), 3_600_000);
    // hours=[[9,17]] → the 10:00 Monday piece only (1 h).
    assert_eq!(cur(ids[2]), 3_600_000);
    // hours=[[0,8]] → neither piece (0).
    assert_eq!(cur(ids[3]), 0);
}

/// §20.1 S14: custom-bucket events count as ACTIVE everywhere — summary AND
/// daily/heatmap-style analytics agree (previously daily excluded them).
#[tokio::test]
async fn custom_bucket_counts_as_active_everywhere() {
    let (mut app, _path) = test_app_seeded("custom-bucket", "admin", "admin-pass-1").await;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 60_000;
    let range_end = now + 60_000;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-custom" },
            "events": [{ "bucket": "my-watcher", "timestamp_ms": base, "duration_ms": 15_000,
                         "data": { "app": "Helper" } }],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));

    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 15_000);

    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/analytics/daily?start_ms=0&end_ms={range_end}"),
        Some(&token),
        None,
    )
    .await;
    let sum: i64 = r.body["days"].as_array().unwrap().iter().filter_map(|d| d["total_ms"].as_i64()).sum();
    assert_eq!(sum, 15_000, "custom-bucket rows must count in daily too");
}

/// §20.1 S15: future-timestamped events are rejected (clock-skew cap) and the
/// rejected count is TRUE — inserted+merged+rejected == batch size; paused
/// batches also count every event as rejected.
#[tokio::test]
async fn future_ts_rejected_and_rejected_counts_true() {
    let (mut app, _path) = test_app_seeded("future-ts", "admin", "admin-pass-1").await;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-fut" },
            "events": [
                { "bucket": "aw-watcher-window", "timestamp_ms": now - 10_000, "duration_ms": 500, "data": { "app": "A" } },
                { "bucket": "aw-watcher-window", "timestamp_ms": now + 10 * 60_000, "duration_ms": 500, "data": { "app": "Future" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(1));
    assert_eq!(r.body["rejected"], json!(1), "future ts must be rejected + counted");
    assert_eq!(
        r.body["inserted"].as_i64().unwrap() + r.body["merged"].as_i64().unwrap() + r.body["rejected"].as_i64().unwrap(),
        2,
        "true rejected-count invariant"
    );

    // Paused: the whole batch counts as rejected (nothing accepted).
    let r = call(&mut app, Method::PUT, "/api/v2/pause", Some(&token), Some(json!({ "paused": true }))).await;
    assert_eq!(r.body["paused"], json!(true));
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-fut" },
            "events": [
                { "bucket": "aw-watcher-window", "timestamp_ms": now - 5_000, "duration_ms": 500, "data": { "app": "A" } },
                { "bucket": "aw-watcher-window", "timestamp_ms": now - 4_000, "duration_ms": 500, "data": { "app": "B" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.body["paused"], json!(true));
    assert_eq!(r.body["inserted"], json!(0));
    assert_eq!(r.body["rejected"], json!(2), "paused batch: every event counts as rejected");

    let r = call(&mut app, Method::PUT, "/api/v2/pause", Some(&token), Some(json!({ "paused": false }))).await;
    assert_eq!(r.body["paused"], json!(false));
}

/// §20.1 S16: CSV exports neutralize spreadsheet formula injection; JSON
/// exports carry the truncation flag.
#[tokio::test]
async fn csv_export_neutralizes_formula_injection() {
    let (mut app, _path) = test_app_seeded("csv-inject", "admin", "admin-pass-1").await;
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/auth/login",
        None,
        Some(json!({ "username": "admin", "password": "admin-pass-1" })),
    )
    .await;
    let token = r.body["token"].as_str().unwrap().to_string();

    let now = timeutil::now_ms();
    let base = now - 60_000;
    let range_end = now + 60_000;
    // App name starting with '=' — a classic CSV formula-injection payload.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-csv" },
            "events": [{ "bucket": "aw-watcher-window", "timestamp_ms": base, "duration_ms": 10_000,
                         "data": { "app": "=SUM(1)" } }],
        })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(1));

    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/export?start_ms=0&end_ms={range_end}&format=csv"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert!(r.content_type.contains("text/csv"));
    assert!(r.text.contains("'=SUM(1)"), "formula prefix must be neutralized with a quote: {}", r.text);
    assert!(!r.text.contains(",=SUM(1),"), "raw formula must not appear unguarded");

    // JSON export carries the truncation flag (false for a small range).
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/export?start_ms=0&end_ms={range_end}&format=json"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.body["truncated"], json!(false));
}

/// Media playback tracking (aw-watcher-media) — full HTTP contract: ingest a
/// media session + a media-tab web row (data.media=true) + a genuine browsing
/// row, then verify /current (additive media field), summary (media_ms/by_media,
/// media-tab web row excluded from by_site/total), timeline (type:"media"
/// segments keep cross-identity overlaps) and export (type:"media" + title/site).
#[tokio::test]
async fn media_playback_full_flow() {
    let (mut app, _path) = test_app_seeded("media-flow", "admin", "admin-pass-1").await;
    let token = login(&mut app).await;

    let now = timeutil::now_ms();
    let start = now - 300_000;
    let range_end = now + 60_000;
    // Media session [now-220s, now-20s]: the last heartbeat was 20 s ago, so the
    // stored endtime is in the PAST of now — still RUNNING within the server's
    // 45 s media stale window (production cadence: the extension reports
    // endtime = beat time, which always lags now between beats).
    // Media-tab web row: same interval, flagged media:true (excluded from site stats).
    // Browsing row [now-50s, now-40s]: latest starttime → the /current browsing entry.
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({
            "device": { "id": "dev-media", "hostname": "pc", "os": "windows" },
            "events": [
                { "bucket": "aw-watcher-media", "timestamp_ms": now - 220_000, "duration_ms": 200_000,
                  "data": { "title": "Never Gonna Give You Up", "url": "https://www.youtube.com/watch?v=x",
                            "platform": "youtube", "media_type": "video", "browser": "Librewolf", "tab_id": "t1", "playing": true } },
                { "bucket": "aw-watcher-web", "timestamp_ms": now - 220_000, "duration_ms": 200_000,
                  "data": { "url": "https://www.youtube.com/watch?v=x", "media": true, "browser": "Librewolf" } },
                { "bucket": "aw-watcher-web", "timestamp_ms": now - 50_000, "duration_ms": 10_000,
                  "data": { "url": "https://reddit.com/r/rust", "browser": "Librewolf" } },
            ],
        })),
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["inserted"], json!(3));

    // ---- /current: browsing entry stands + ADDITIVE media field ----
    let r = call(&mut app, Method::GET, "/api/v2/current?device=dev-media", Some(&token), None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["type"], json!("browser"), "the browsing entry is NOT replaced by media");
    assert_eq!(r.body["site"], json!("Reddit"));
    let media = &r.body["media"];
    assert!(media.is_object(), "media field present for a running session (last beat 20 s ago — inside the stale window)");
    assert_eq!(media["title"], json!("Never Gonna Give You Up"));
    assert_eq!(media["site"], json!("YouTube"), "enrichment filled domain/site from the url");
    assert_eq!(media["platform"], json!("youtube"));
    assert_eq!(media["media_type"], json!("video"));
    // duration so far = min(endtime, handler_now) - start. The last heartbeat was
    // 20 s ago, so endtime < handler_now → duration is the STORED 200_000: the
    // stale window keeps the chip showing but never inflates the duration.
    let dur = media["duration_ms"].as_i64().unwrap();
    assert_eq!(dur, 200_000, "stored duration, not inflated by the stale window");

    // ---- summary: media_ms + by_media; media-tab web row excluded ----
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/summary?start_ms={start}&end_ms={range_end}&device=dev-media"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["media_ms"], json!(200_000));
    // total = media 200_000 + browsing 10_000 (media-tab web row excluded → exactly-once).
    assert_eq!(r.body["total_ms"], json!(210_000));
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site.len(), 1, "media-tab YouTube web row must not appear in by_site");
    assert_eq!(by_site[0]["name"], json!("Reddit"));
    assert_eq!(by_site[0]["ms"], json!(10_000));
    let by_media = r.body["by_media"].as_array().unwrap();
    assert_eq!(by_media.len(), 1);
    assert_eq!(by_media[0]["title"], json!("Never Gonna Give You Up"));
    assert_eq!(by_media[0]["site"], json!("YouTube"));
    assert_eq!(by_media[0]["platform"], json!("youtube"));
    assert_eq!(by_media[0]["media_type"], json!("video"));
    assert_eq!(by_media[0]["ms"], json!(200_000));

    // ---- timeline: type:"media" segment keeps its overlap with the browser row ----
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/timeline?start_ms={start}&end_ms={range_end}&device=dev-media"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let intervals = r.body["intervals"].as_array().unwrap();
    let media_seg = intervals.iter().find(|s| s["type"] == json!("media")).expect("media segment");
    assert_eq!(media_seg["name"], json!("Never Gonna Give You Up"));
    assert_eq!(media_seg["start_ms"], json!(now - 220_000));
    assert_eq!(media_seg["end_ms"], json!(now - 20_000));
    let browser_seg = intervals.iter().find(|s| s["type"] == json!("browser")).expect("browser segment");
    assert_eq!(browser_seg["name"], json!("Reddit"), "genuine browsing row still renders (media-tab web row skipped)");
    assert!(
        media_seg["start_ms"].as_i64().unwrap() < browser_seg["end_ms"].as_i64().unwrap()
            && browser_seg["start_ms"].as_i64().unwrap() < media_seg["end_ms"].as_i64().unwrap(),
        "cross-identity overlaps stay separate segments"
    );

    // ---- export: media rows as type:"media" with title/site columns ----
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/export?start_ms={start}&end_ms={range_end}&device=dev-media&format=json"),
        Some(&token),
        None,
    )
    .await;
    assert_eq!(r.status, StatusCode::OK);
    let rows = r.body["rows"].as_array().unwrap();
    let media_row = rows.iter().find(|row| row["type"] == json!("media")).expect("media export row");
    assert_eq!(media_row["name"], json!("Never Gonna Give You Up"));
    assert_eq!(media_row["title"], json!("Never Gonna Give You Up"));
    assert_eq!(media_row["site"], json!("YouTube"));
    assert!(rows.iter().any(|row| row["type"] == json!("browser")), "browsing row exported");
    assert!(
        !rows.iter().any(|row| row["type"] == json!("browser") && row["name"] == json!("YouTube")),
        "media-tab web row must not export as a browser row"
    );

    // ---- CSV export carries the title/site columns ----
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/export?start_ms={start}&end_ms={range_end}&device=dev-media&format=csv"),
        Some(&token),
        None,
    )
    .await;
    assert!(r.text.contains("date,type,name,title,site,domain,category,device,start_ms,end_ms,duration_ms"));
    assert!(r.text.contains("Never Gonna Give You Up"));
}

/// Media events heartbeat-merge over HTTP like web events: same ts + identical
/// data extends the session (endtime = max) instead of inserting a duplicate,
/// and a late title/detail arrival merges into the SAME row.
#[tokio::test]
async fn media_heartbeat_merge_over_http() {
    let (mut app, _path) = test_app_seeded("media-merge-http", "admin", "admin-pass-1").await;
    let token = login(&mut app).await;
    let now = timeutil::now_ms();
    let ts = now - 100_000;

    let media_ev = json!({
        "bucket": "aw-watcher-media", "timestamp_ms": ts, "duration_ms": 5_000,
        "data": { "url": "https://spotify.com/track/x", "platform": "spotify", "media_type": "music" }
    });
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({ "device": { "id": "dev-mh" }, "events": [media_ev] })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(1));

    // Same ts, same data, longer duration → MERGE (endtime extended), not insert.
    let mut retry = media_ev.clone();
    retry["duration_ms"] = json!(9_000);
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({ "device": { "id": "dev-mh" }, "events": [retry] })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(0));
    assert_eq!(r.body["merged"], json!(1));

    // Late title arrival (stored + detail-like `title`) → MERGE into the same row.
    let mut rich = media_ev.clone();
    rich["duration_ms"] = json!(12_000);
    rich["data"]["title"] = json!("Bohemian Rhapsody");
    let r = call(
        &mut app,
        Method::POST,
        "/api/v2/ingest",
        Some(&token),
        Some(json!({ "device": { "id": "dev-mh" }, "events": [rich] })),
    )
    .await;
    assert_eq!(r.body["inserted"], json!(0));
    assert_eq!(r.body["merged"], json!(1));

    // Exactly one row, endtime = max(5s, 9s, 12s) past ts, title adopted.
    let export_start = ts - 10_000;
    let export_end = now + 60_000;
    let r = call(
        &mut app,
        Method::GET,
        &format!("/api/v2/export?start_ms={export_start}&end_ms={export_end}&device=dev-mh&format=json"),
        Some(&token),
        None,
    )
    .await;
    let rows = r.body["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "media heartbeats + late title must not duplicate");
    assert_eq!(rows[0]["end_ms"], json!(ts + 12_000));
    assert_eq!(rows[0]["title"], json!("Bohemian Rhapsody"));
    // spotify.com is not in the domain map → the title-cased fallback label.
    assert_eq!(rows[0]["site"], json!("Spotify"));
}