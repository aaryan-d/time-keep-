//! End-to-end API tests (plan §5 contract) driving the real router in-process.
//! Covers: auth + rate limiting, admin user management + privacy rule, API keys,
//! ingest with heartbeat merge + pause honoring, per-user scoping isolation,
//! category rules at query time, analytics shapes, export, goals/settings/tags.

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
    let state = AppState::new(db, 5600);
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
    let parsed: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    Resp { status, body: parsed, content_type }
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
    // merged window 45s + web 20s + dev-beta 5s.
    assert_eq!(r.body["total_ms"].as_i64().unwrap(), 45_000 + 20_000 + 5_000);
    let by_app = r.body["by_app"].as_array().unwrap();
    assert_eq!(by_app[0]["name"], json!("Chrome"));
    assert_eq!(by_app[0]["ms"], json!(45_000));
    let by_site = r.body["by_site"].as_array().unwrap();
    assert_eq!(by_site[0]["name"], json!("GitHub")); // enriched from url at ingest
    assert_eq!(by_site[0]["domain"], json!("github.com"));
    assert!(!r.body["timeline"].as_array().unwrap().is_empty());
    let devices = r.body["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2);

    // Same data via API key on /summary (the AI-agent path).
    let r = call_xapikey(&mut app, Method::GET, &summary_uri, &api_key, None).await;
    assert_eq!(r.status, StatusCode::OK);
    assert_eq!(r.body["total_ms"], json!(45_000 + 20_000 + 5_000));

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
    assert_eq!(progress[0]["current_ms"].as_i64().unwrap(), 45_000); // Chrome window time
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