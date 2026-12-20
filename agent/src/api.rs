//! Local HTTP server for extensions + health (plan §6): the v1-shaped endpoints
//! on 127.0.0.1 so existing extensions keep working without changes.
//!
//! - POST /api/v1/buckets/:id/events — batch ingest → {inserted, merged}
//!   (cached locally with heartbeat merge + queued for server relay).
//! - GET  /api/v1/current            — from the local cache (no round-trip); web
//!   entries pass through detail/detail_kind/browser (additive; §5.5 parity with the
//!   server's /api/v2/current so the popup shows "YouTube — <channel>" in agent mode).
//!   When the current web row lacks detail but a SAME-DOMAIN row inside its
//!   interval has one, that detail is reported too (display-level fallback;
//!   stored data is never altered).
//! - GET  /api/v1/summary            — from the local cache (default: last 24 h); by_site
//!   carries detail/detail_kind/browsers like the server's top sites (§5.5 parity).
//! - GET  /api/v1/web-events         — inspection (additive, read-only): the most
//!   recent aw-watcher-web cache rows with their detail fields, so a user can
//!   verify ON THEIR MACHINE what detail is stored per row (diagnose whether
//!   detail lands on rows — intermittent YouTube channel loss).
//! - GET  /health                    — tiny agent status.
//! - GET  /api/v1/health             — v1 alias {ok:true} for old popup code.
//! - GET  /setup + POST /setup       — first-run setup website (plan §17).
//! - GET  / and /status              — minimal status page after setup (§17.4).
//!
//! CORS is permissive on everything (safe: loopback-bound, no UI served).
//!
//! §13 contract coverage + documented deviations (§20.2 A16/A17):
//! - IMPLEMENTED v1 routes: POST /api/v1/buckets/:id/events, GET /api/v1/current,
//!   GET /api/v1/summary, GET /api/v1/health — everything the shipped extensions use.
//!   Plus ADDITIVE diagnostic routes (no §13 counterpart, old consumers ignore
//!   them): GET /api/v1/web-events (detail-storage inspection).
//! - MISSING vs §13 (answered 404): GET /api/v1/buckets, GET + DELETE
//!   /api/v1/buckets/:id/events, GET /api/v1/info, PUT /api/v1/config. The agent is
//!   a cache-only relay: no bucket registry, no event read/delete API, and no runtime
//!   config writer (see `config.rs` — `idle_threshold_secs` has no live writer).
//! - 503-while-paused DEVIATION (A16): v1 ACCEPTED ingest while paused; the agent
//!   refuses it with 503 so extensions keep their own buffer and retry after resume.
//!   (Server v2 differs again: 200 + `paused:true`, batch ignored.) Intentional — §16
//!   captures nothing while paused — documented here because §13 doesn't pin pause behavior.
//! - Idle-overlap DIVERGENCE (A17): `/current`'s idle-wins check derives EFFECTIVE ends
//!   for open (duration-0) segments on both sides — an open idle segment counts up to
//!   now, and so does an open activity segment — while the server compares raw stored
//!   `endtime_ms`. For OPEN segments the two can therefore disagree; the agent's
//!   derivation is the §16.2 read-side model (more accurate), and aligning the server
//!   is a server-side concern. The agent additionally ORs the overlap check across BOTH
//!   latest window/web rows (the server checks only its selected active row).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use axum::extract::{Form, Path, Query, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use tower_http::cors::CorsLayer;

use crate::config::{Config, RuntimeFlags};
use crate::db::{Db, EventRow, RawEvent};
use crate::extension;
use crate::idle_clip::{build_idle_intervals, clip_to_active, subtract_intervals};
use crate::metrics;
use crate::names;
use crate::relay::Sink;
use crate::setup;
use crate::win32;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const AGENT_NAME: &str = "activity-timer-agent";

const BUCKET_WINDOW: &str = "aw-watcher-window";
const BUCKET_AFK: &str = "aw-watcher-afk";
const BUCKET_WEB: &str = "aw-watcher-web";
/// Media playback sessions (video/podcast/music in browser tabs) — emitted by
/// the extension's media watcher; heartbeats merge like web events. Passthrough
/// to the local cache + relay queue needs no plumbing (Sink::emit_batch /
/// db.record are bucket-agnostic) — only the freshness stamp + summary arm.
const BUCKET_MEDIA: &str = "aw-watcher-media";
const DAY_MS: i64 = 86_400_000;

/// Agent-owned buckets: the watchers open segments at duration_ms = 0 and close
/// them with the exact duration on change (§16.2 emission model). Extension-fed
/// buckets (web) carry real durations from their own heartbeats — untouched.
fn is_agent_bucket(bucket_id: &str) -> bool {
    bucket_id == BUCKET_WINDOW || bucket_id == BUCKET_AFK
}

/// Derive elapsed time for an OPEN segment: the latest row of an agent bucket
/// still reading duration 0 is ongoing — its activity continues until `now_ms`.
/// v1's per-second heartbeats used to keep this fresh; the read side derives it
/// now, so no timer wakeups are needed. Closed rows (duration > 0) pass through.
fn effective_duration(row: &EventRow, now_ms: i64) -> i64 {
    if row.duration_ms == 0 && is_agent_bucket(&row.bucket_id) {
        return (now_ms - row.timestamp_ms).max(0);
    }
    row.duration_ms
}

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub sink: Sink,
    pub runtime: Arc<RuntimeFlags>,
    pub device_id: String,
    /// Machine hostname + OS label — exposed on /health for the status page (§17.4).
    pub hostname: String,
    pub os: String,
    /// Local HTTP port this agent serves — the status page tells users what to
    /// set as their extension's `agent_port` (§18).
    pub local_port: u16,
    /// Machine's local UTC offset in minutes + timezone name — exposed on
    /// /health for verification that the device clock ships to the server.
    pub tz_offset_min: i32,
    pub tz_name: String,
    /// First-run setup state (§17): hot-swappable config, done flag, limiter.
    pub setup: setup::SetupState,
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

pub fn router(state: AppState) -> Router {
    let api = Router::new()
        .route("/current", get(current))
        .route("/summary", get(summary))
        .route("/web-events", get(web_events))
        .route("/buckets/:id/events", post(ingest_events))
        .route("/health", get(v1_health_alias));

    Router::new()
        .route("/", get(root))
        .route("/setup", get(setup_form).post(setup_submit))
        .route("/status", get(status_route))
        .route("/health", get(health))
        .nest("/api/v1", api)
        // Permissive CORS — extensions get random moz-extension:// and
        // chrome-extension:// origins; safe because we bind 127.0.0.1 only.
        .layer(CorsLayer::permissive())
        .fallback(not_found)
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Setup + status pages (plan §17)
// ---------------------------------------------------------------------------

/// GET / — the status page once configured; redirect to /setup while
/// unconfigured (§17.2: "While unconfigured, `/` redirects to `/setup`").
async fn root(State(state): State<AppState>) -> Response {
    status_or_setup_redirect(&state)
}

/// GET /status — same gating as `/` (§17.4).
async fn status_route(State(state): State<AppState>) -> Response {
    status_or_setup_redirect(&state)
}

fn status_or_setup_redirect(state: &AppState) -> Response {
    if state.setup.done.load(Ordering::Relaxed) {
        Html(setup::STATUS_PAGE).into_response()
    } else {
        Redirect::to("/setup").into_response()
    }
}

/// GET /setup — the one-page form (§17.2). Host/port are pre-filled from the
/// current config (handy for re-running setup); credentials never are. The
/// per-run CSRF nonce rides as a hidden field (§20.2 A6).
async fn setup_form(State(state): State<AppState>) -> Html<String> {
    let cfg = state.setup.shared_cfg.get();
    Html(setup::setup_page(None, &cfg.server_host, &cfg.server_port.to_string(), &state.setup.nonce))
}

/// POST /setup — validate against the REAL server contract (health → login →
/// me → API key, auto-created when the field is empty), then save agent.toml
/// next to the exe + a setup_done marker in agent.db meta, and apply the
/// config in-process (§17.2). The API key is never echoed back to the page.
/// CSRF-gated (§20.2 A6): per-run nonce + loopback Origin/Referer check — this
/// gates FIRST-RUN and RE-SETUP alike, so a foreign page can't re-point the
/// agent at an attacker-controlled server.
async fn setup_submit(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Response {
    // Loopback-only + rate-limited (§17.2 security): 10 attempts/minute.
    if !state.setup.limiter.allow() {
        return (
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            Html(setup::message_page("Too many setup attempts — wait a minute, then reload /setup.")),
        )
            .into_response();
    }

    // §20.2 A6 CSRF gate: nonce match + loopback Origin/Referer (when present).
    let origin = headers.get("origin").and_then(|v| v.to_str().ok());
    let referer = headers.get("referer").and_then(|v| v.to_str().ok());
    if let Err(msg) = setup::check_setup_csrf(form.get("csrf").map(|s| s.as_str()), &state.setup.nonce, origin, referer) {
        return (axum::http::StatusCode::FORBIDDEN, Html(setup::message_page(&msg))).into_response();
    }

    let host = form.get("server_host").map(|s| s.trim()).unwrap_or("").to_string();
    let port_raw = form.get("server_port").map(|s| s.trim()).unwrap_or("").to_string();
    let username = form.get("username").map(|s| s.trim()).unwrap_or("").to_string();
    let password = form.get("password").cloned().unwrap_or_default(); // used verbatim — never trimmed
    let api_key_field = form.get("api_key").map(|s| s.trim()).unwrap_or("").to_string();

    let port: u16 = match port_raw.parse() {
        Ok(p) if p > 0 => p,
        _ => return setup_error(&state.setup.nonce, &host, &port_raw, "server port must be a number between 1 and 65535"),
    };
    if host.is_empty() {
        return setup_error(&state.setup.nonce, "", &port_raw, "server host is required");
    }
    if username.is_empty() || password.is_empty() {
        return setup_error(
            &state.setup.nonce,
            &host,
            &port.to_string(),
            "username and password are required — the agent logs in so you can see who owns the data",
        );
    }

    let input = setup::SetupInput {
        server_host: host.clone(),
        server_port: port,
        api_key: api_key_field,
        username,
        password,
    };

    match setup::validate_setup(&input, &state.setup.hostname).await {
        Err(f) => setup_error(&state.setup.nonce, &input.server_host, &input.server_port.to_string(), &f.message),
        Ok(outcome) => {
            // Build the resolved config: server/key from the form; device id,
            // local port and cadence keys carry over from the running config.
            let cur = state.setup.shared_cfg.get();
            let new_cfg = Config {
                server_host: input.server_host.clone(),
                server_port: input.server_port,
                api_key: outcome.api_key.clone(),
                device_id: cur.device_id.clone(),
                local_port: cur.local_port,
                idle_threshold_secs: AtomicU64::new(cur.idle_threshold_secs()),
                idle_poll_active_secs: cur.idle_poll_active_secs,
                idle_poll_idle_secs: cur.idle_poll_idle_secs,
                safety_poll_secs: cur.safety_poll_secs,
            };

            // Persist (§17.2 "Saving"): agent.toml next to the exe + the
            // redundant setup_done marker in agent.db meta.
            if let Err(e) = setup::write_agent_toml(&state.setup.config_path, &new_cfg) {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Html(setup::message_page(&format!(
                        "could not save agent.toml: {e} — keep the exe in a writable folder and retry"
                    ))),
                )
                    .into_response();
            }
            if let Err(e) = state.db.set_meta("setup_done", "1").await {
                eprintln!("[setup] could not record setup_done meta: {e}"); // redundant marker — non-fatal
            }
            let _ = state.db.set_meta("setup_ts_ms", &win32::now_ms().to_string()).await;

            // Autostart at boot (§17.5): idempotent HKCU Run-key registration
            // pointing at this exe (hidden start — windows subsystem). Non-fatal;
            // disabled in unit tests so they never touch the real registry.
            if state.setup.autostart {
                match crate::autostart::register() {
                    Ok(()) => println!("[setup] autostart registered (HKCU Run: {})", crate::autostart::VALUE_NAME),
                    Err(e) => eprintln!("[setup] autostart registration failed (non-fatal): {e}"),
                }
            }

            // In-process apply (§17.2 "Arc swap") + wake the relay so the saved
            // key starts forwarding immediately ("tracking started").
            state.setup.shared_cfg.swap(new_cfg);
            state.setup.done.store(true, Ordering::Relaxed);
            if let Some(tx) = &state.setup.notify {
                let _ = tx.try_send(());
            }

            println!(
                "[setup] saved — tracking as '{}' → {}:{}",
                outcome.username, input.server_host, input.server_port
            );
            // The API key is NEVER echoed back (§17.2 security).
            Html(setup::saved_page(&outcome.username, outcome.key_created, &input.server_host, input.server_port))
                .into_response()
        }
    }
}

/// Re-render the setup form with an error banner (host/port re-populated;
/// password/API key never are). The CSRF nonce rides along so a retry keeps it.
fn setup_error(nonce: &str, host: &str, port: &str, message: &str) -> Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        Html(setup::setup_page(Some(message), host, port, nonce)),
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Health
// ---------------------------------------------------------------------------

/// GET /health — tiny agent status (plan §6) + E4 self-measurement stats
/// (§16.6): rss_kb via GetProcessMemoryInfo, cpu_ms_last_min via GetProcessTimes
/// deltas, wakeups_last_min via the instrumented wakeup-proxy counters. Also
/// carries the fields the §17.4 status page renders (device identity, agent
/// port, where this agent points) — additive; extension consumers unaffected.
async fn health(State(state): State<AppState>) -> Json<Value> {
    let cfg = state.setup.shared_cfg.get();
    Json(json!({
        "ok": true,
        "agent": AGENT_NAME,
        "version": VERSION,
        "server_reachable": state.runtime.server_reachable(),
        "queued_events": state.db.queue_count(),
        "paused": state.runtime.paused(),
        "device_id": state.device_id,
        // Status page (§17.4): device identity + agent port + server target.
        "hostname": state.hostname,
        "os": state.os,
        "local_port": state.local_port,
        "server_host": cfg.server_host,
        "server_port": cfg.server_port,
        // Local-clock info shipped with every ingest batch (verification).
        "tz_offset_min": state.tz_offset_min,
        "tz_name": state.tz_name,
        // E4 budgets (plan §16.1): RAM < ~20 MB; near-idle CPU; few wakeups/min.
        "rss_kb": win32::working_set_kb(),
        "cpu_ms_last_min": metrics::last_cpu_ms(),
        "wakeups_last_min": metrics::last_wakeups(),
        // §18: browser extension currently posting web events (informational —
        // live verification only; the window watcher ignores browser foreground
        // UNCONDITIONALLY, so this value no longer drives any suppression).
        "extension_active": extension::extension_active(),
        // §18: informational — true once any web ingest has ever succeeded on
        // this install (persisted in db meta, seeded at startup). Reported for
        // the status page / verification only; suppression is unconditional.
        "extension_seen": state.runtime.extension_seen(),
        // A13: local-cache write failures (DB writer gone) — non-zero means
        // events are being dropped; the tray menu flags it too.
        "db_write_failures": state.runtime.db_write_failures(),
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
        // Local enrichment for browser events ONLY: add domain/site from url
        // (the server re-enriches on relay; deterministic output keeps merge
        // stable). Media events are NEVER enriched here — the extension ships
        // domain/site (and title/platform/media_type/detail) on media events,
        // and they arrive with their fields intact.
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
        Ok((inserted, merged)) => {
            // §18: a successful web-bucket ingest stamps the extension ACTIVE
            // and flips the permanent extension_seen flag (RuntimeFlags + db
            // meta) — both are REPORTED on /health only. Browser-app
            // suppression is UNCONDITIONAL in the window watcher (see
            // watchers/window.rs): browser time comes solely from the
            // extension's web events.
            if id == BUCKET_WEB {
                extension::note_web_event();
                if state.runtime.note_extension_seen() {
                    if let Err(e) = state.db.set_meta(extension::SEEN_META_KEY, "1").await {
                        eprintln!("[api] could not persist extension_seen meta: {e}");
                    }
                }
            } else if id == BUCKET_MEDIA {
                // Media playback stamp: the idle watcher suppresses idle
                // transitions while it is fresh (podcast + no input = podcast
                // time, not idle). Events pass through to the local cache +
                // relay queue exactly like web events — no other plumbing.
                extension::note_media_event();
            }
            Json(json!({ "inserted": inserted, "merged": merged })).into_response()
        }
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

    // Idle wins when the latest afk event is "idle" AND its interval overlaps
    // the latest window/web activity (or there is no activity) — an app segment
    // overlapping idle is reported as idle, not active. A newer "not-idle" afk
    // event means the user is back, even if an older idle row exists.
    // Open (duration-0) agent segments count up to now (§16.2 read-side derivation).
    let now = win32::now_ms();
    let afk_is_idle = afk.as_ref().is_some_and(|a| a.data.get("status").and_then(Value::as_str) == Some("idle"));
    let active_events: Vec<&EventRow> = [window.as_ref(), web.as_ref()].into_iter().flatten().collect();
    let idle_wins = afk_is_idle && match afk.as_ref() {
        Some(a) => {
            let a_start = a.timestamp_ms;
            let a_end = a.timestamp_ms + effective_duration(a, now);
            active_events.is_empty()
                || active_events
                    .iter()
                    .any(|w| a_start <= w.timestamp_ms + effective_duration(w, now) && a_end >= w.timestamp_ms)
        }
        None => false,
    };

    let mut out = json!({
        "type": Value::Null,
        "app": Value::Null,
        "title": Value::Null,
        "exe": Value::Null,
        "url": Value::Null,
        "domain": Value::Null,
        "site": Value::Null,
        // Website detail (channel/subreddit/account) + browser dimension — additive v1
        // fields (null unless the current entry is a web event carrying them), so the
        // popup can show "YouTube — <channel>" in agent mode. Same shape as the server's
        // /api/v2/current (§5.5 parity).
        "detail": Value::Null,
        "detail_kind": Value::Null,
        "browser": Value::Null,
        "since_ms": Value::Null,
        "duration_ms": Value::Null,
    });

    if idle_wins {
        let a = afk.unwrap();
        out["type"] = json!("idle");
        out["since_ms"] = json!(a.timestamp_ms);
        out["duration_ms"] = json!(effective_duration(&a, now));
        return Json(out).into_response();
    }

    // §19/A4 mirror of the server's /current selection: recent_events orders by
    // `starttime_ms DESC, id DESC`, so the LATEST-STARTED active row wins first —
    // then the browser-overlap supersede applies on top (audit finding 1): a
    // browser-app window row is SUPERSEDED by an overlapping web row even when it
    // started LATER. A non-browser app row that started EARLIER than a newer web
    // row therefore loses to the web entry, exactly like the server. Tie-break on
    // equal timestamps: larger id (inserted later) wins — same ordering as the
    // server's single events table.
    let prefer_window = match (&window, &web) {
        (Some(w), Some(b)) => {
            let window_first = w.timestamp_ms > b.timestamp_ms || (w.timestamp_ms == b.timestamp_ms && w.id > b.id);
            window_first && !web_supersedes_window(w, b, now)
        }
        (Some(_), None) => true,
        _ => false,
    };

    if prefer_window {
        if let Some(w) = window {
            out["type"] = json!("app");
            fill_data_fields(&mut out, &w.data, &["app", "title", "exe"]);
            out["since_ms"] = json!(w.timestamp_ms);
            out["duration_ms"] = json!(effective_duration(&w, now));
        }
    } else if let Some(b) = web {
        out["type"] = json!("browser");
        // Pass through the cached web event's detail fields (the extension stamps
        // data.detail/data.detail_kind from its YouTube content script; data.browser
        // rides on every event). Absent keys stay null — additive, backward-compatible.
        fill_data_fields(&mut out, &b.data, &["url", "domain", "site", "title", "detail", "detail_kind", "browser"]);
        // Query-time site normalization: a KNOWN domain always beats the stored
        // label — odd stored values ("You Tube", "chatGPT") display as the mapped
        // brand ("YouTube", "ChatGPT") without a DB backfill; unknown domains keep
        // the stored site. Same rule as the server's /api/v2/current.
        if let Some(domain) = b.data.get("domain").and_then(Value::as_str) {
            if let Some(site) = names::known_site(domain) {
                out["site"] = json!(site);
            }
        }
        // Display-level detail fallback (intermittent YouTube channel loss): the
        // current row lacks detail, but a SAME-DOMAIN row inside its interval HAS
        // one → report that detail (+ kind) instead of null. Stored data is NEVER
        // altered — this only shapes the response.
        if b.data.get("detail").and_then(Value::as_str).unwrap_or("").is_empty() {
            if let Some((detail, kind)) = web_detail_fallback(&state.db, &b, now) {
                out["detail"] = json!(detail);
                if !kind.is_empty() {
                    out["detail_kind"] = json!(kind);
                }
            }
        }
        out["since_ms"] = json!(b.timestamp_ms);
        out["duration_ms"] = json!(b.duration_ms); // extension-owned: stored duration stands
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

/// §19 mirror of the server's `preferred_active` (server/src/api/analytics.rs):
/// when the latest window row is a browser app (`names::is_browser_exe`) and the
/// latest web row's effective interval overlaps it, the WEB entry supersedes the
/// generic browser-app row — the extension's website entry is authoritative for
/// what the user does in the browser. Non-browser apps and non-overlapping rows
/// are untouched (timestamp order decides). The local cache is single-device, so
/// no device check is needed; open window segments count up to `now_ms` via
/// `effective_duration`, exactly like the idle-overlap check above.
fn web_supersedes_window(w: &EventRow, b: &EventRow, now_ms: i64) -> bool {
    let exe = w.data.get("exe").and_then(Value::as_str).unwrap_or("");
    if !names::is_browser_exe(exe) {
        return false; // non-browser app: web events never supersede it
    }
    let w_end = w.timestamp_ms + effective_duration(w, now_ms);
    let b_end = b.timestamp_ms + effective_duration(b, now_ms);
    w.timestamp_ms <= b_end && b.timestamp_ms <= w_end // interval overlap
}

/// Domain of a web row for same-domain matching: the stored `domain`, else
/// derived from `url` (same lowercase normalization as ingest enrichment).
/// None when neither yields anything usable.
fn web_row_domain(row: &EventRow) -> Option<String> {
    if let Some(d) = row.data.get("domain").and_then(Value::as_str) {
        let d = d.trim().to_ascii_lowercase();
        if !d.is_empty() {
            return Some(d);
        }
    }
    let url = row.data.get("url").and_then(Value::as_str)?;
    names::domain_from_url(url)
}

/// Display-level detail fallback for `/current` (intermittent YouTube channel
/// loss): when the selected web row carries NO `detail`, look for a SAME-DOMAIN
/// web row that genuinely overlaps the current row's interval AND carries a
/// `detail`, and report that detail (+ its kind) instead of null. The LATEST
/// matching row wins (cache order: timestamp, then id). Stored data is NEVER
/// altered — this only shapes the response.
///
/// Overlap is STRICT (positive-length): the extension tiles web segments
/// end-to-end (an old segment closes exactly where the next opens), so an
/// adjacent previous page must NOT leak its detail into the current one.
/// An open (duration-0) current row counts up to `now_ms` (§16.2 read-side
/// derivation); an open CANDIDATE must have started within the current
/// interval — a duration-0 row that predates it is crash residue, not a live
/// segment, and its detail must not surface either.
fn web_detail_fallback(db: &Db, current: &EventRow, now_ms: i64) -> Option<(String, String)> {
    let domain = web_row_domain(current)?;
    // Current interval: [ts, ts+duration]; an open (duration-0) row runs to now.
    let cur_end = if current.duration_ms == 0 {
        now_ms.max(current.timestamp_ms)
    } else {
        current.timestamp_ms + current.duration_ms
    };
    let rows = db.all_events_in_range(current.timestamp_ms, cur_end).ok()?;
    rows.into_iter()
        .filter(|r| r.bucket_id == BUCKET_WEB && r.id != current.id)
        .filter(|r| web_row_domain(r).as_deref() == Some(domain.as_str()))
        .filter(|r| {
            // Open candidates count up to now; closed ones use their stored end.
            let cand_end = if r.duration_ms == 0 { now_ms } else { r.timestamp_ms + r.duration_ms };
            // STRICT overlap: excludes single-point adjacency (segment tiling).
            let overlaps = r.timestamp_ms < cur_end && cand_end > current.timestamp_ms;
            // An open candidate must start within the current interval —
            // earlier duration-0 rows are unclosed residue, not live segments.
            let open_is_fresh = r.duration_ms != 0 || r.timestamp_ms >= current.timestamp_ms;
            overlaps && open_is_fresh
        })
        .filter(|r| !r.data.get("detail").and_then(Value::as_str).unwrap_or("").is_empty())
        .max_by_key(|r| (r.timestamp_ms, r.id))
        .map(|r| (
            r.data.get("detail").and_then(Value::as_str).unwrap_or("").to_string(),
            r.data.get("detail_kind").and_then(Value::as_str).unwrap_or("").to_string(),
        ))
}

// ---------------------------------------------------------------------------
// GET /api/v1/web-events — inspection: what detail is stored per web row
// ---------------------------------------------------------------------------

/// Default row count for /api/v1/web-events when ?limit is absent.
const WEB_EVENTS_DEFAULT_LIMIT: i64 = 50;
/// Hard cap on /api/v1/web-events rows (out-of-range limits clamp into 1..=cap).
const WEB_EVENTS_MAX_LIMIT: i64 = 1_000;

#[derive(Debug, Deserialize)]
struct WebEventsQuery {
    limit: Option<i64>,
}

/// GET /api/v1/web-events?limit=N — ADDITIVE read-only inspection endpoint for
/// diagnosing the intermittent YouTube channel detail loss: the most recent
/// `aw-watcher-web` cache rows, NEWEST FIRST, each shaped
/// `{timestamp_ms, duration_ms, data:{url, site, domain, detail, detail_kind,
/// browser}}`. Keys the row doesn't carry answer null, so a row WITHOUT detail
/// is visibly distinct from one that carries it — verify ON YOUR MACHINE what
/// detail lands per row (cache + merge behavior, not the server).
async fn web_events(State(state): State<AppState>, Query(q): Query<WebEventsQuery>) -> Response {
    let limit = q.limit.unwrap_or(WEB_EVENTS_DEFAULT_LIMIT).clamp(1, WEB_EVENTS_MAX_LIMIT);
    match state.db.recent_events(BUCKET_WEB, limit) {
        Ok(rows) => Json(json!({
            "limit": limit,
            "events": rows.iter().map(|r| json!({
                "timestamp_ms": r.timestamp_ms,
                "duration_ms": r.duration_ms,
                "data": {
                    "url": r.data.get("url").cloned().unwrap_or(Value::Null),
                    "site": r.data.get("site").cloned().unwrap_or(Value::Null),
                    "domain": r.data.get("domain").cloned().unwrap_or(Value::Null),
                    "detail": r.data.get("detail").cloned().unwrap_or(Value::Null),
                    "detail_kind": r.data.get("detail_kind").cloned().unwrap_or(Value::Null),
                    "browser": r.data.get("browser").cloned().unwrap_or(Value::Null),
                },
            })).collect::<Vec<_>>(),
        }))
        .into_response(),
        Err(e) => err500(&e),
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
/// (testable). Ported from v1, now IDLE-AWARE: window/web durations are clipped
/// against the merged idle intervals so unattended time never counts as active.
/// MEDIA-AWARE (mirror of the server): media playback is subtracted from the
/// idle union before clipping (attended time is never idle), media rows get
/// their own "media" dimension (never the app "unknown" arm), and the summary
/// carries the additive media_ms / by_media keys.
fn summarize(events: &[EventRow], start_ms: i64, end_ms: i64) -> Value {
    // Latest row id per bucket (events arrive ordered by timestamp, id). An OPEN
    // (duration-0) latest agent segment counts as ongoing until the queried range
    // end — §16.2 read-side derivation replaces v1's per-second heartbeats.
    let mut latest_id: HashMap<&str, i64> = HashMap::new();
    for ev in events {
        latest_id.insert(ev.bucket_id.as_str(), ev.id);
    }
    let row_end = |ev: &EventRow| -> i64 {
        if ev.duration_ms == 0 && is_agent_bucket(&ev.bucket_id) && latest_id.get(ev.bucket_id.as_str()) == Some(&ev.id) {
            end_ms // ongoing segment → counts up to the range end (default query end = now)
        } else {
            ev.timestamp_ms + ev.duration_ms
        }
    };

    // Pass 1: merged idle intervals from afk "idle" events (clipped to range).
    // build_idle_intervals takes pinned-shape (timestamp_ms, duration_ms) pairs.
    let mut idle_raw: Vec<(i64, i64)> = vec![];
    for ev in events {
        if ev.bucket_id == BUCKET_AFK && ev.data.get("status").and_then(Value::as_str) == Some("idle") {
            let ts = ev.timestamp_ms.max(start_ms);
            let end = row_end(ev).min(end_ms);
            if end > ts {
                idle_raw.push((ts, end - ts));
            }
        }
    }
    let idle = build_idle_intervals(&idle_raw);

    // Media playback intervals (merged, range-clipped) — the local-cache mirror
    // of the server's per-device media intervals (the agent's cache is
    // single-device). Playback is ATTENDED time: subtract it from the idle
    // union BEFORE clipping, so podcast time never counts as idle and never
    // clips itself. No media rows → the union is untouched (existing behavior).
    let mut media_raw: Vec<(i64, i64)> = vec![];
    for ev in events {
        if ev.bucket_id == BUCKET_MEDIA {
            let ts = ev.timestamp_ms.max(start_ms);
            let end = row_end(ev).min(end_ms);
            if end > ts {
                media_raw.push((ts, end - ts));
            }
        }
    }
    let media = build_idle_intervals(&media_raw);
    let idle = subtract_intervals(&idle, &media);

    let mut total_ms: i64 = 0; // ACTIVE time (window + web + media, idle excluded)
    let mut media_ms: i64 = 0; // MEDIA playback ms (subset of total_ms, like the server)
    let mut by_app: HashMap<String, i64> = HashMap::new();
    // (site name, domain, detail) → (ms, detail_kind, per-browser ms). Grouped per
    // DETAIL so the agent-side summary matches the server's top-sites shape (§5.5
    // parity): one row per channel/subreddit/account, additive {detail, detail_kind,
    // browsers} fields; sites without detail keep a single row (detail null).
    let mut by_site: HashMap<(String, String, String), (i64, String, HashMap<String, i64>)> = HashMap::new();
    // (title, site, platform, media_type) → ms — the media playback breakdown
    // (mirror of the server's by_media grouping).
    let mut by_media: HashMap<(String, String, String, String), i64> = HashMap::new();
    let mut timeline_raw: Vec<(i64, i64, String, String)> = vec![]; // (start, end, type, name)

    // Pass 2: active events clipped against idle; idle segments for the timeline.
    for ev in events {
        // Clip to the requested range.
        let ts = ev.timestamp_ms.max(start_ms);
        let end = row_end(ev).min(end_ms);
        if end <= ts {
            continue;
        }

        match ev.bucket_id.as_str() {
            BUCKET_AFK => {
                if ev.data.get("status").and_then(Value::as_str) == Some("idle") {
                    // Idle segments render MEDIA-REDUCED: playback is attended,
                    // so idle shrinks by media time (consistent with idle_ms).
                    // Without media rows clip_to_active yields the full segment
                    // — existing behavior unchanged.
                    for (s, e) in clip_to_active(ts, end, &media) {
                        timeline_raw.push((s, e, "idle".into(), "idle".into()));
                    }
                }
            }
            BUCKET_WEB => {
                let domain = ev.data.get("domain").and_then(Value::as_str).unwrap_or("");
                // Query-time site normalization: a KNOWN domain wins over the
                // stored label ("You Tube" → "YouTube", "chatGPT" → "ChatGPT")
                // without a DB backfill; unknown domains keep the stored site,
                // then the domain, then "unknown". Grouping stays per (site,
                // detail) — the normalized name folds same-domain rows together.
                let name = names::display_site(&ev.data, "unknown");
                // Website detail (channel/subreddit/account) + browser — passthrough
                // from the cached web event's data (§5.5 parity with the server).
                let detail = ev.data.get("detail").and_then(Value::as_str).unwrap_or("").to_string();
                let kind = ev.data.get("detail_kind").and_then(Value::as_str).unwrap_or("");
                let browser = ev.data.get("browser").and_then(Value::as_str).unwrap_or("");
                for (s, e) in clip_to_active(ts, end, &idle) {
                    let dur = e - s;
                    total_ms += dur;
                    let entry = by_site
                        .entry((name.clone(), domain.to_string(), detail.clone()))
                        .or_insert_with(|| (0, String::new(), HashMap::new()));
                    entry.0 += dur;
                    if entry.1.is_empty() && !kind.is_empty() {
                        entry.1 = kind.to_string(); // first non-empty kind wins
                    }
                    if !browser.is_empty() {
                        *entry.2.entry(browser.to_string()).or_insert(0) += dur;
                    }
                    timeline_raw.push((s, e, "browser".into(), name.clone()));
                }
            }
            BUCKET_MEDIA => {
                // Media playback session — its OWN dimension, never the app
                // "unknown" arm. Playback counts as active (the idle union is
                // already media-subtracted, so playback never clips itself);
                // grouped by (title, site, platform, media_type) — mirror of
                // the server's by_media.
                let name = media_name(&ev.data);
                let site = names::display_site(&ev.data, "unknown");
                let platform = ev.data.get("platform").and_then(Value::as_str).unwrap_or("").to_string();
                let media_type = ev.data.get("media_type").and_then(Value::as_str).unwrap_or("").to_string();
                for (s, e) in clip_to_active(ts, end, &idle) {
                    let dur = e - s;
                    total_ms += dur;
                    media_ms += dur;
                    *by_media.entry((name.clone(), site.clone(), platform.clone(), media_type.clone())).or_insert(0) += dur;
                    timeline_raw.push((s, e, "media".into(), name.clone()));
                }
            }
            _ => {
                // Window bucket (and anything else) counts as app activity.
                let name = ev.data.get("app").and_then(Value::as_str).unwrap_or("unknown").to_string();
                for (s, e) in clip_to_active(ts, end, &idle) {
                    let dur = e - s;
                    total_ms += dur;
                    *by_app.entry(name.clone()).or_insert(0) += dur;
                    timeline_raw.push((s, e, "app".into(), name.clone()));
                }
            }
        }
    }

    // idle_ms = union of the (media-subtracted) idle intervals clipped to the
    // range (no double count). Playback time is excluded here too — it is
    // attended, reported via media_ms instead.
    let idle_ms: i64 = idle.iter().map(|(s, e)| e - s).sum();

    let mut by_app_vec: Vec<(String, i64)> = by_app.into_iter().collect();
    by_app_vec.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut by_site_vec: Vec<((String, String, String), (i64, String, HashMap<String, i64>))> = by_site.into_iter().collect();
    // ms desc, then name, then detail — same ordering as the server's top-sites (§5.5).
    by_site_vec.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0 .0.cmp(&b.0 .0)).then(a.0 .2.cmp(&b.0 .2)));

    let mut by_media_vec: Vec<((String, String, String, String), i64)> = by_media.into_iter().collect();
    // ms desc, then title, then site — same ordering as the server's by_media.
    by_media_vec.sort_by(|a, b| b.1.cmp(&a.1).then(a.0 .0.cmp(&b.0 .0)).then(a.0 .1.cmp(&b.0 .1)));

    let timeline = merge_intervals(timeline_raw);

    json!({
        "start_ms": start_ms,
        "end_ms": end_ms,
        "total_ms": total_ms,
        "idle_ms": idle_ms,
        // Additive media keys (mirror of the server's summary): media_ms is the
        // playback total (subset of total_ms); by_media groups by (title, site,
        // platform, media_type). Consumers that ignore them keep working.
        "media_ms": media_ms,
        "by_media": by_media_vec.into_iter().map(|((title, site, platform, media_type), ms)| json!({
            "title": title,
            "site": site,
            "platform": platform,
            "media_type": media_type,
            "ms": ms,
        })).collect::<Vec<_>>(),
        "by_app": by_app_vec.into_iter().map(|(name, ms)| json!({ "name": name, "ms": ms })).collect::<Vec<_>>(),
        // Sites carry the optional detail (channel/subreddit/account) + per-browser split;
        // additive fields — consumers that ignore them keep working (§5.5 parity).
        "by_site": by_site_vec.into_iter().map(|((name, domain, detail), (ms, kind, browsers))| {
            let mut browsers: Vec<(String, i64)> = browsers.into_iter().collect();
            browsers.sort_by(|a, b| b.1 .cmp(&a.1).then(a.0.cmp(&b.0))); // ms desc, like the server
            json!({
                "name": name,
                "domain": domain,
                "detail": if detail.is_empty() { Value::Null } else { Value::String(detail) },
                "detail_kind": if kind.is_empty() { Value::Null } else { Value::String(kind) },
                "ms": ms,
                "browsers": browsers.into_iter().map(|(b, ms)| json!({ "browser": b, "ms": ms })).collect::<Vec<_>>(),
            })
        }).collect::<Vec<_>>(),
        "timeline": timeline.into_iter().map(|(s, e, t, n)| json!({ "start_ms": s, "end_ms": e, "type": t, "name": n })).collect::<Vec<_>>(),
    })
}

/// Display name for a MEDIA row: the stored `title` wins (verbatim, as ingested);
/// fallback `"<site> — <detail>"`; fallback the (normalized) site. Media rows
/// must NEVER land in the App(data.app) arm — they are their own dimension
/// (mirror of the server's `media_name`).
fn media_name(data: &Value) -> String {
    let title = data.get("title").and_then(Value::as_str).unwrap_or("").trim();
    if !title.is_empty() {
        return title.to_string();
    }
    let site = names::display_site(data, "unknown");
    let detail = data.get("detail").and_then(Value::as_str).unwrap_or("");
    if !detail.is_empty() {
        format!("{site} — {detail}")
    } else {
        site
    }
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
        let (tz_offset_min, tz_name) = win32::local_tz();
        // Setup state (§17): unconfigured by default; agent.toml goes to a temp
        // path so tests never write next to the real executable.
        let config_path = std::env::temp_dir().join(format!(
            "activity-timer-agent-api-setup-{}-{}-{}.toml",
            name,
            std::process::id(),
            COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = std::fs::remove_file(&config_path);
        let setup = setup::SetupState::new(
            crate::config::SharedConfig::new(crate::config::unit_test_config()),
            false,
            "test-host".to_string(),
            config_path,
        );
        let state = AppState {
            db: db.clone(),
            sink: Sink::new(db, notify_tx, runtime.clone()),
            runtime,
            device_id: "test-device".to_string(),
            hostname: "TEST-PC".to_string(),
            os: "windows-x86_64".to_string(),
            local_port: 5600,
            tz_offset_min,
            tz_name,
            setup,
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

    async fn body_text(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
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

    /// A urlencoded POST /setup like the browser form sends (test values are
    /// plain ASCII — no percent-encoding needed). Carries the per-run CSRF
    /// nonce (§20.2 A6); `origin` optionally simulates a browser Origin header.
    fn post_setup_req(host: &str, port: u16, username: &str, password: &str, api_key: &str, nonce: &str, origin: Option<&str>) -> axum::http::Request<Body> {
        let body = format!(
            "server_host={host}&server_port={port}&api_key={api_key}&username={username}&password={password}&csrf={nonce}"
        );
        let mut builder = axum::http::Request::builder()
            .method("POST")
            .uri("/setup")
            .header("content-type", "application/x-www-form-urlencoded");
        if let Some(origin) = origin {
            builder = builder.header("origin", origin);
        }
        builder.body(Body::from(body)).unwrap()
    }

    /// Bind + drop a listener to grab a definitely-closed port.
    fn closed_port() -> u16 {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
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
    async fn summary_clips_idle_overlap_from_local_cache() {
        let (state, handle, path) = test_state("idleclip");
        let app = router(state.clone());

        // Fixed past timestamps → deterministic regardless of wall clock.
        // Window [10_000..70_000] Chrome; idle [30_000..50_000] inside it.
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 60_000, "data": { "app": "Chrome", "title": "docs" } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        let req = post_events_req(
            BUCKET_AFK,
            json!({ "events": [{ "timestamp_ms": 30_000, "duration_ms": 20_000, "data": { "status": "idle" } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        // /summary over the seeded window: active = 60s - 20s idle overlap.
        let resp = app
            .clone()
            .oneshot(get_req("/api/v1/summary?start_ms=0&end_ms=100000"))
            .await
            .unwrap();
        let s = body_json(resp).await;
        assert_eq!(s["total_ms"].as_i64(), Some(40_000));
        assert_eq!(s["idle_ms"].as_i64(), Some(20_000));
        assert_eq!(s["by_app"][0]["name"].as_str(), Some("Chrome"));
        assert_eq!(s["by_app"][0]["ms"].as_i64(), Some(40_000));

        // Timeline shows the idle gap as its own segment.
        let timeline = s["timeline"].as_array().unwrap();
        let idle = timeline.iter().find(|t| t["type"].as_str() == Some("idle")).expect("idle gap in timeline");
        assert_eq!((idle["start_ms"].as_i64(), idle["end_ms"].as_i64()), (Some(30_000), Some(50_000)));

        drop(app); // router holds a Db clone — drop before joining the writer
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn current_reports_idle_when_app_segment_overlaps_idle() {
        let (state, handle, path) = test_state("currentidle");
        let app = router(state.clone());

        // Window event started BEFORE the idle spell but still overlaps it →
        // /current must report idle, not the app.
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 60_000, "data": { "app": "Chrome" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let req = post_events_req(
            BUCKET_AFK,
            json!({ "events": [{ "timestamp_ms": 20_000, "duration_ms": 40_000, "data": { "status": "idle" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("idle"));

        // A newer "not-idle" afk event flips it back to the app.
        let req = post_events_req(
            BUCKET_AFK,
            json!({ "events": [{ "timestamp_ms": 70_000, "duration_ms": 5_000, "data": { "status": "not-idle" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("app"));
        assert_eq!(cur["app"].as_str(), Some("Chrome"));

        drop(app); // router holds a Db clone — drop before joining the writer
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
    async fn current_passes_through_web_detail_fields() {
        // The extension stamps data.detail/data.detail_kind on YouTube /watch events
        // (content-script channel extraction) and ships data.browser on every event.
        // /current must pass them through so the popup shows "YouTube — <channel>" in
        // agent mode (§5.5 parity with the server's /api/v2/current).
        let (state, handle, path) = test_state("detailpass");
        let app = router(state.clone());
        let now = win32::now_ms();

        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now, "duration_ms": 0, "data": {
                "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ", "title": "vid",
                "detail": "LTT", "detail_kind": "channel", "browser": "Librewolf"
            } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["site"].as_str(), Some("YouTube")); // enriched from the URL
        assert_eq!(cur["detail"].as_str(), Some("LTT"));
        assert_eq!(cur["detail_kind"].as_str(), Some("channel"));
        assert_eq!(cur["browser"].as_str(), Some("Librewolf"));

        // Backward compat: a web event WITHOUT detail still answers with the additive
        // keys present but null — old consumers see no shape change.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now + 1, "duration_ms": 0, "data": { "url": "https://example.com/", "title": "x" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert!(cur.get("detail").is_some() && cur["detail"].is_null());
        assert!(cur.get("detail_kind").is_some() && cur["detail_kind"].is_null());
        assert!(cur.get("browser").is_some() && cur["browser"].is_null());

        drop(app); // router holds a Db clone — drop before joining the writer
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn watch_channel_detail_survives_agent_current_and_summary() {
        // Seeded detail-path trace (agent side): the extension's YouTube /watch
        // payload {url,title,browser,detail,detail_kind} → agent ingest (local
        // enrichment adds domain/site; detail passes through untouched) → cache
        // + forward queue → /current and /summary by_site must ALL carry the
        // channel, grouped per detail with the browser split.
        let (state, handle, path) = test_state("watchdetail");
        let app = router(state.clone());
        let now = win32::now_ms();

        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now - 5_000, "duration_ms": 5_000, "data": {
                "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "title": "Some Video - YouTube",
                "browser": "Librewolf",
                "detail": "vlogbrothers",
                "detail_kind": "channel"
            } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        // The cached row keeps the supplied detail/browser AND gained the local
        // enrichment (domain + site — youtube.com → "YouTube", never "You Tube").
        let cached = state.db.last_event(BUCKET_WEB).unwrap().unwrap();
        assert_eq!(cached.data.get("detail").and_then(Value::as_str), Some("vlogbrothers"));
        assert_eq!(cached.data.get("detail_kind").and_then(Value::as_str), Some("channel"));
        assert_eq!(cached.data.get("browser").and_then(Value::as_str), Some("Librewolf"));
        assert_eq!(cached.data.get("domain").and_then(Value::as_str), Some("youtube.com"));
        assert_eq!(cached.data.get("site").and_then(Value::as_str), Some("YouTube"));

        // The forward queue (the relay payload source) carries the same enriched
        // data — nothing is dropped between cache and queue.
        let queued = state.db.peek_queue(10).unwrap();
        assert_eq!(queued.len(), 1);
        let qv: Value = serde_json::from_str(&queued[0].data).unwrap();
        assert_eq!(qv["detail"].as_str(), Some("vlogbrothers"));
        assert_eq!(qv["detail_kind"].as_str(), Some("channel"));
        assert_eq!(qv["browser"].as_str(), Some("Librewolf"));
        assert_eq!(qv["site"].as_str(), Some("YouTube"));

        // /current carries the channel (popup shows "YouTube — vlogbrothers").
        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["site"].as_str(), Some("YouTube"));
        assert_eq!(cur["detail"].as_str(), Some("vlogbrothers"));
        assert_eq!(cur["detail_kind"].as_str(), Some("channel"));
        assert_eq!(cur["browser"].as_str(), Some("Librewolf"));

        // /summary by_site groups per detail with the browser split.
        let s = body_json(app.clone().oneshot(get_req("/api/v1/summary")).await.unwrap()).await;
        let by_site = s["by_site"].as_array().unwrap();
        assert_eq!(by_site.len(), 1);
        assert_eq!(by_site[0]["name"].as_str(), Some("YouTube"));
        assert_eq!(by_site[0]["domain"].as_str(), Some("youtube.com"));
        assert_eq!(by_site[0]["detail"].as_str(), Some("vlogbrothers"));
        assert_eq!(by_site[0]["detail_kind"].as_str(), Some("channel"));
        assert_eq!(by_site[0]["ms"].as_i64(), Some(5_000));
        let browsers = by_site[0]["browsers"].as_array().unwrap();
        assert_eq!(browsers.len(), 1);
        assert_eq!(browsers[0]["browser"].as_str(), Some("Librewolf"));
        assert_eq!(browsers[0]["ms"].as_i64(), Some(5_000));

        drop(app); // router holds a Db clone — drop before joining the writer
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn watch_late_detail_reemit_merges_on_agent_side() {
        // Extension detail-hold timeout: the base event (no detail) is emitted
        // first, then the content-script channel arrives and the open event is
        // RE-EMITTED with detail at the SAME timestamp. The agent cache must
        // merge into ONE row (richer data wins, duration max) — mirroring the
        // server's late-detail merge — so /current shows the channel and
        // /summary doesn't double-count the interval.
        let (state, handle, path) = test_state("watchlatedetail");
        let app = router(state.clone());
        let ts = win32::now_ms() - 10_000;

        // Base event first (detail-hold timed out — URL-only).
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": ts, "duration_ms": 5_000, "data": {
                "url": "https://www.youtube.com/watch?v=abc",
                "title": "vid",
                "browser": "Librewolf"
            } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(body_json(resp).await["inserted"].as_u64(), Some(1));

        // Late detail re-emit: same ts, richer data → MERGE (not a duplicate).
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": ts, "duration_ms": 9_000, "data": {
                "url": "https://www.youtube.com/watch?v=abc",
                "title": "vid",
                "browser": "Librewolf",
                "detail": "LTT",
                "detail_kind": "channel"
            } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let v = body_json(resp).await;
        assert_eq!(v["inserted"].as_u64(), Some(0), "late detail must not insert a duplicate row");
        assert_eq!(v["merged"].as_u64(), Some(1));

        // ONE cached row carrying the channel; duration extended to max.
        let cached = state.db.last_event(BUCKET_WEB).unwrap().unwrap();
        assert_eq!(cached.duration_ms, 9_000);
        assert_eq!(cached.data.get("detail").and_then(Value::as_str), Some("LTT"));
        let all = state.db.all_events_in_range(0, ts + 60_000).unwrap();
        assert_eq!(all.len(), 1, "late detail merges, not duplicates");

        // /current shows the channel; /summary counts the interval ONCE.
        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["detail"].as_str(), Some("LTT"));

        let s = body_json(app.clone().oneshot(get_req("/api/v1/summary")).await.unwrap()).await;
        let by_site = s["by_site"].as_array().unwrap();
        assert_eq!(by_site.len(), 1);
        assert_eq!(by_site[0]["name"].as_str(), Some("YouTube"));
        assert_eq!(by_site[0]["detail"].as_str(), Some("LTT"));
        assert_eq!(by_site[0]["ms"].as_i64(), Some(9_000), "merged row keeps max duration — no double-count");

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    /// CONCURRENT MULTI-TAB web events: the extension emits web events for
    /// multiple concurrently-active tabs (focused + audible/playing), each with
    /// its own url/title/detail. The agent cache keeps per-tab rows (no
    /// cross-tab collapse), /summary by_site SUMS the concurrent tabs' time per
    /// site (X + YouTube both counted; the two X tabs summed), a same-tab
    /// heartbeat re-emit merges into ONE row (no double-count), and /current
    /// reports the most-recently-started tab.
    #[tokio::test]
    async fn concurrent_tabs_sum_in_summary_by_site_without_double_counting() {
        let (state, handle, path) = test_state("concurrenttabs-api");
        let app = router(state.clone());
        let base = win32::now_ms() - 600_000; // 10 min ago — fully past

        // Three concurrent tabs on the agent:
        //   Tab A (focused): X home      [base, base+30s]
        //   Tab B (audible): YouTube vid [base+10s, base+40s]
        //   Tab C:           X explore   [base+5s, base+25s]
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [
                { "timestamp_ms": base, "duration_ms": 30_000,
                  "data": { "url": "https://twitter.com/home", "title": "Home", "browser": "Librewolf" } },
                { "timestamp_ms": base + 10_000, "duration_ms": 30_000,
                  "data": { "url": "https://www.youtube.com/watch?v=x", "title": "vid", "browser": "Librewolf" } },
                { "timestamp_ms": base + 5_000, "duration_ms": 20_000,
                  "data": { "url": "https://twitter.com/explore", "title": "Explore", "browser": "Librewolf" } },
            ] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let v = body_json(resp).await;
        assert_eq!(v["inserted"].as_u64(), Some(3), "three concurrent tabs = three cache rows");
        assert_eq!(v["merged"].as_u64(), Some(0));

        // Same-tab heartbeat re-emit (tab A: same ts + same data, longer
        // duration) → merges into tab A's ONE row: no duplicate, no
        // double-count — even though another tab's row shares the timestamp.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [
                { "timestamp_ms": base, "duration_ms": 45_000,
                  "data": { "url": "https://twitter.com/home", "title": "Home", "browser": "Librewolf" } },
            ] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        let v = body_json(resp).await;
        assert_eq!(v["inserted"].as_u64(), Some(0), "same-tab heartbeat must not insert a duplicate row");
        assert_eq!(v["merged"].as_u64(), Some(1));

        // Cache: exactly three rows — one per tab, no cross-tab collapse.
        let cached = state.db.all_events_in_range(base - 60_000, base + 60_000).unwrap();
        assert_eq!(cached.len(), 3, "per-tab rows, no cross-tab collapse");

        // /summary: by_site SUMS the two X tabs (45 s + 20 s = 65 s) and keeps
        // YouTube (30 s) as its own row; total counts every concurrent tab.
        let s = body_json(
            app.clone()
                .oneshot(get_req(&format!("/api/v1/summary?start_ms={}&end_ms={}", base - 60_000, win32::now_ms())))
                .await
                .unwrap(),
        ).await;
        assert_eq!(s["total_ms"].as_i64(), Some(95_000), "concurrent tabs all count (45+30+20)");
        let by_site = s["by_site"].as_array().unwrap();
        assert_eq!(by_site.len(), 2, "one row per site (X + YouTube)");
        let x = by_site.iter().find(|e| e["name"].as_str() == Some("X")).expect("X site row");
        assert_eq!(x["ms"].as_i64(), Some(65_000), "two concurrent X tabs summed per site");
        let yt = by_site.iter().find(|e| e["name"].as_str() == Some("YouTube")).expect("YouTube site row");
        assert_eq!(yt["ms"].as_i64(), Some(30_000));

        // /current: the MOST-RECENTLY-STARTED active web row wins — tab B
        // (base+10 s) started later than tab C (base+5 s) and tab A (base).
        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["url"].as_str(), Some("https://www.youtube.com/watch?v=x"));
        assert_eq!(cur["since_ms"].as_i64(), Some(base + 10_000));

        drop(app); // router holds a Db clone — drop before joining the writer
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn web_events_endpoint_inspects_detail_storage() {
        // Diagnostic endpoint: the most recent aw-watcher-web cache rows, NEWEST
        // FIRST, with the detail-relevant fields. Rows without detail answer
        // null — a user can SEE on their machine whether detail lands per row.
        let (state, handle, path) = test_state("webevents");
        let app = router(state.clone());

        // Older row WITH channel detail + browser.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 5_000, "data": {
                "url": "https://www.youtube.com/watch?v=x", "title": "vid",
                "detail": "LTT", "detail_kind": "channel", "browser": "Librewolf"
            } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        // Newer row WITHOUT detail (the latest — wins /current).
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 20_000, "duration_ms": 3_000, "data": {
                "url": "https://www.youtube.com/", "title": "home"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let resp = app.clone().oneshot(get_req("/api/v1/web-events?limit=10")).await.unwrap();
        assert_eq!(resp.status(), 200);
        let v = body_json(resp).await;
        let events = v["events"].as_array().unwrap();
        assert_eq!(events.len(), 2);

        // Newest first; the detail-less row shows null detail fields (additive
        // keys present, null — shape never changes for old consumers).
        assert_eq!(events[0]["timestamp_ms"].as_i64(), Some(20_000));
        assert_eq!(events[0]["duration_ms"].as_i64(), Some(3_000));
        assert_eq!(events[0]["data"]["url"].as_str(), Some("https://www.youtube.com/"));
        assert_eq!(events[0]["data"]["site"].as_str(), Some("YouTube"));
        assert_eq!(events[0]["data"]["domain"].as_str(), Some("youtube.com"));
        assert!(events[0]["data"]["detail"].is_null());
        assert!(events[0]["data"]["detail_kind"].is_null());
        assert!(events[0]["data"]["browser"].is_null());

        // The older row carries the stored detail end-to-end.
        assert_eq!(events[1]["timestamp_ms"].as_i64(), Some(10_000));
        assert_eq!(events[1]["data"]["detail"].as_str(), Some("LTT"));
        assert_eq!(events[1]["data"]["detail_kind"].as_str(), Some("channel"));
        assert_eq!(events[1]["data"]["browser"].as_str(), Some("Librewolf"));

        // ?limit clamps to the newest N rows.
        let resp = app.clone().oneshot(get_req("/api/v1/web-events?limit=1")).await.unwrap();
        let v = body_json(resp).await;
        let events = v["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["timestamp_ms"].as_i64(), Some(20_000));

        // Absent ?limit → default (all rows here; ≤ default cap).
        let resp = app.clone().oneshot(get_req("/api/v1/web-events")).await.unwrap();
        let v = body_json(resp).await;
        assert_eq!(v["events"].as_array().unwrap().len(), 2);

        // Out-of-range limits clamp (0 → 1) instead of erroring.
        let resp = app.clone().oneshot(get_req("/api/v1/web-events?limit=0")).await.unwrap();
        assert_eq!(resp.status(), 200);
        let v = body_json(resp).await;
        assert_eq!(v["events"].as_array().unwrap().len(), 1);

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn current_falls_back_to_same_domain_detail_within_interval() {
        // Intermittent channel-loss mitigation: the LATEST web row (what
        // /current selects) has no detail, but a SAME-DOMAIN row overlapping its
        // interval HAS one → /current reports that detail (display-level only;
        // stored data is never altered).
        let (state, handle, path) = test_state("detailfallback");
        let app = router(state.clone());

        // Older same-domain row WITH channel detail: [10_000..30_000].
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 20_000, "data": {
                "url": "https://www.youtube.com/watch?v=a", "title": "vid-a",
                "detail": "LTT", "detail_kind": "channel", "browser": "Librewolf"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // Latest row WITHOUT detail, overlapping the older one: [20_000..40_000]
        // → wins /current.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 20_000, "duration_ms": 20_000, "data": {
                "url": "https://www.youtube.com/", "title": "home"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["since_ms"].as_i64(), Some(20_000)); // current row's own fields
        assert_eq!(cur["duration_ms"].as_i64(), Some(20_000));
        // Fallback detail from the overlapping same-domain row.
        assert_eq!(cur["detail"].as_str(), Some("LTT"));
        assert_eq!(cur["detail_kind"].as_str(), Some("channel"));

        // DISPLAY-LEVEL ONLY: the stored current row is unchanged (no detail key).
        let cached = state.db.last_event(BUCKET_WEB).unwrap().unwrap();
        assert_eq!(cached.timestamp_ms, 20_000);
        assert!(cached.data.get("detail").is_none());

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn current_detail_fallback_respects_interval_and_domain() {
        // Negative guards for the fallback: out-of-interval / different-domain
        // rows never leak detail, and a current row WITH its own detail is never
        // overridden.
        let (state, handle, path) = test_state("detailfallback-neg");
        let app = router(state.clone());

        // Row A: same domain but ENDED before the current interval started.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 1_000, "duration_ms": 4_000, "data": {
                "url": "https://www.youtube.com/watch?v=a", "detail": "OldChan", "detail_kind": "channel"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // Row B: latest, no detail, [10_000..20_000] → wins /current; A does not
        // overlap it → detail stays null.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 10_000, "data": {
                "url": "https://www.youtube.com/"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert!(cur["detail"].is_null(), "out-of-interval detail must not leak in");

        // Row C: OVERLAPS B but a DIFFERENT domain → still no fallback.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 11_000, "duration_ms": 9_000, "data": {
                "url": "https://github.com/x", "detail": "gh-user", "detail_kind": "account"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // Row D: latest (ts 12_000), youtube.com, no detail → wins /current.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 12_000, "duration_ms": 8_000, "data": {
                "url": "https://www.youtube.com/"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["since_ms"].as_i64(), Some(12_000));
        assert!(cur["detail"].is_null(), "different-domain detail must not leak in");

        // Row E: latest WITH its own detail → the fallback never overrides it.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 25_000, "duration_ms": 5_000, "data": {
                "url": "https://www.youtube.com/watch?v=b", "detail": "Mine", "detail_kind": "channel"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["detail"].as_str(), Some("Mine"), "the row's own detail always wins");

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn current_detail_fallback_excludes_adjacent_previous_page() {
        // The extension tiles web segments end-to-end: the previous page's
        // segment closes EXACTLY where the current one opens. Adjacent ≠
        // overlapping — the previous page's detail must NOT leak into the
        // current (detail-less) page. Only genuine (positive-length) overlap
        // qualifies for the fallback.
        let (state, handle, path) = test_state("detailfallback-tile");
        let app = router(state.clone());

        // Previous page WITH detail: [10_000..20_000].
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 10_000, "data": {
                "url": "https://www.youtube.com/watch?v=a", "detail": "TileChan", "detail_kind": "channel"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // Current page WITHOUT detail, opening EXACTLY where the previous one
        // closed: [20_000..30_000] → latest, wins /current.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 20_000, "duration_ms": 10_000, "data": {
                "url": "https://www.youtube.com/"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["since_ms"].as_i64(), Some(20_000));
        assert!(cur["detail"].is_null(), "an adjacent previous page's detail must not leak");

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn current_detail_fallback_works_for_open_current_row() {
        // The live case: the current row is an OPEN web segment (duration 0,
        // the extension's model) without detail; a same-domain CLOSED row that
        // genuinely overlaps [ts, now] carries the detail → reported.
        let (state, handle, path) = test_state("detailfallback-open");
        let app = router(state.clone());
        let now = win32::now_ms();

        // Closed same-domain row WITH detail overlapping the open segment:
        // [now-3_000 .. now-500] vs the open row's interval [now-1_000, now].
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now - 3_000, "duration_ms": 2_500, "data": {
                "url": "https://www.youtube.com/watch?v=c", "detail": "OpenChan", "detail_kind": "channel"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // Open current row (duration 0), no detail, started at now-1_000 → latest.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now - 1_000, "duration_ms": 0, "data": {
                "url": "https://www.youtube.com/"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["duration_ms"].as_i64(), Some(0), "open web row: stored duration stands");
        assert_eq!(cur["detail"].as_str(), Some("OpenChan"));
        assert_eq!(cur["detail_kind"].as_str(), Some("channel"));

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn web_ingest_persists_extension_seen_flag() {
        // §18 reporting flag: the FIRST successful web ingest flips the
        // permanent flag AND persists it to db meta (the startup seed restores
        // it across restarts); later ingests don't rewrite it, window ingests
        // never touch it, and /health exposes it. The flag is informational —
        // the window watcher's browser suppression is unconditional.
        let (state, handle, path) = test_state("extseen");
        let app = router(state.clone());

        assert!(!state.runtime.extension_seen());
        assert!(state.db.get_meta(extension::SEEN_META_KEY).unwrap().is_none());

        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": win32::now_ms(), "duration_ms": 0, "data": { "url": "https://example.com/", "title": "x" } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        // Flipped + persisted exactly once.
        assert!(state.runtime.extension_seen());
        assert_eq!(state.db.get_meta(extension::SEEN_META_KEY).unwrap().as_deref(), Some("1"));

        // A second web ingest keeps the flag (no rewrite — value still "1").
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": win32::now_ms() + 1, "duration_ms": 0, "data": { "url": "https://example.com/2", "title": "y" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();
        assert!(state.runtime.extension_seen());
        assert_eq!(state.db.get_meta(extension::SEEN_META_KEY).unwrap().as_deref(), Some("1"));

        // Window-bucket ingests do NOT touch the gate.
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": win32::now_ms(), "duration_ms": 0, "data": { "app": "Word", "exe": "winword.exe" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();
        assert!(state.runtime.extension_seen());

        // /health exposes the permanent flag alongside the freshness stamp.
        let h = body_json(app.clone().oneshot(get_req("/health")).await.unwrap()).await;
        assert_eq!(h["extension_seen"].as_bool(), Some(true));

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn current_supersedes_browser_window_row_with_overlapping_web_row() {
        // §19 mirror of the server's preferred_active (audit finding 1): a Chrome
        // window row that started LATER than an overlapping web segment must NOT
        // win on raw timestamp — the web entry is authoritative for browser time.
        // The window row is OPEN (duration 0), so its effective end derives to now.
        let (state, handle, path) = test_state("supersede");
        let app = router(state.clone());

        // Web segment [10_000..70_000] on YouTube …
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 60_000, "data": { "url": "https://www.youtube.com/watch?v=x", "title": "vid" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // … overlapped by an OPEN Chrome window row that started at 30_000 (later
        // than the web row's ts — the old timestamp comparison would prefer it).
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": 30_000, "duration_ms": 0, "data": { "app": "Chrome", "title": "vid", "exe": "chrome.exe" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["site"].as_str(), Some("YouTube"));
        assert_eq!(cur["since_ms"].as_i64(), Some(10_000));

        drop(app); // router holds a Db clone — drop before joining the writer
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn current_keeps_window_row_when_web_does_not_overlap() {
        // Web segment ended BEFORE the browser window row started → no overlap →
        // timestamp order decides (window wins, unchanged behavior).
        let (state, handle, path) = test_state("supersede-nolap");
        let app = router(state.clone());

        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 1_000, "duration_ms": 5_000, "data": { "url": "https://youtube.com/watch?v=x" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 20_000, "data": { "app": "Chrome", "exe": "chrome.exe" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("app"));
        assert_eq!(cur["app"].as_str(), Some("Chrome"));

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn current_never_supersedes_non_browser_window_row() {
        // Overlap + newer ts, but a NON-browser exe → the app row stands even when
        // a web row covers the same interval.
        let (state, handle, path) = test_state("supersede-nonbrowser");
        let app = router(state.clone());

        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 60_000, "data": { "url": "https://youtube.com/watch?v=x" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": 30_000, "duration_ms": 50_000, "data": { "app": "Visual Studio Code", "exe": "code.exe" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("app"));
        assert_eq!(cur["app"].as_str(), Some("Visual Studio Code"));

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn current_prefers_latest_started_web_row_over_older_app_window_row() {
        // A4 mirror of the server's recent_events ordering (`starttime DESC, id
        // DESC`): the LATEST-STARTED active row wins first. A web row that started
        // LATER than an older non-browser app window row therefore wins — the old
        // "always prefer window unless browser-overlap" rule diverged from the
        // server here (audit finding: /current latest-start-first).
        let (state, handle, path) = test_state("lateststart");
        let app = router(state.clone());

        // Older Word window segment [10_000..20_000] …
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 10_000, "data": { "app": "Word", "exe": "winword.exe" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // … newer web segment [15_000..20_000] that started LATER.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 15_000, "duration_ms": 5_000, "data": { "url": "https://youtube.com/watch?v=x" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["since_ms"].as_i64(), Some(15_000));

        // Tie-break: equal timestamps → larger id (inserted later) wins, matching
        // the server's `starttime DESC, id DESC` ordering on its single events table.
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": 50_000, "duration_ms": 1_000, "data": { "app": "Word", "exe": "winword.exe" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 50_000, "duration_ms": 1_000, "data": { "url": "https://example.com/" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"), "equal ts → the later-inserted (web) row wins");

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn web_ingest_marks_extension_active_and_health_reports_it() {
        let (state, handle, path) = test_state("extactive");
        // NOTE: LAST_WEB_EVENT_MS is process-global and other tests may ingest
        // web events concurrently — we only assert the POSITIVE outcome here
        // (our own POST stamps "now", which no concurrent test can undo).
        let app = router(state.clone());
        let now = win32::now_ms();
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now, "duration_ms": 0, "data": { "url": "https://example.com/", "title": "x" } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        // The successful web ingest stamped the extension ACTIVE (§18 health
        // reporting — the freshness stamp no longer gates window emission).
        assert!(crate::extension::extension_active());

        // /health exposes it (status page + live verification hook).
        let h = body_json(app.clone().oneshot(get_req("/health")).await.unwrap()).await;
        assert_eq!(h["extension_active"].as_bool(), Some(true));

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn media_ingest_passthrough_stamps_and_queues() {
        // Media events (aw-watcher-media) pass through to the local cache +
        // relay queue exactly like web events — NO local enrichment (the
        // extension ships domain/site/title/platform/media_type itself; local
        // enrichment is WEB-only and must NOT corrupt them) — and a successful
        // ingest stamps the media freshness gate the idle watcher consults.
        let _guard = crate::extension::MEDIA_STAMP_TEST_LOCK.lock().unwrap();
        let (state, handle, path) = test_state("mediapass");
        let app = router(state.clone());
        let ts = win32::now_ms() - 10_000;

        // NOTE: deliberately NO domain/site keys — local enrichment must not
        // add them to media events.
        let media_data = json!({
            "title": "Some Podcast Episode",
            "url": "https://open.spotify.com/episode/abc",
            "platform": "spotify",
            "media_type": "podcast",
            "browser": "Librewolf",
            "playing": true
        });
        let req = post_events_req(
            BUCKET_MEDIA,
            json!({ "events": [{ "timestamp_ms": ts, "duration_ms": 5_000, "data": media_data }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let v = body_json(resp).await;
        assert_eq!(v["inserted"].as_u64(), Some(1));

        // The cached row is VERBATIM: extension fields intact, no enrichment
        // keys added.
        let cached = state.db.last_event(BUCKET_MEDIA).unwrap().expect("media row cached");
        assert_eq!(cached.duration_ms, 5_000);
        assert_eq!(cached.data.get("title").and_then(Value::as_str), Some("Some Podcast Episode"));
        assert_eq!(cached.data.get("platform").and_then(Value::as_str), Some("spotify"));
        assert_eq!(cached.data.get("media_type").and_then(Value::as_str), Some("podcast"));
        assert!(cached.data.get("domain").is_none(), "local enrichment must not touch media events");
        assert!(cached.data.get("site").is_none(), "local enrichment must not touch media events");

        // Relay passthrough: the forward queue carries the row with data intact.
        let queued = state.db.peek_queue(10).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].bucket, BUCKET_MEDIA);
        let qv: Value = serde_json::from_str(&queued[0].data).unwrap();
        assert_eq!(qv["title"].as_str(), Some("Some Podcast Episode"));
        assert_eq!(qv["platform"].as_str(), Some("spotify"));
        assert_eq!(qv["media_type"].as_str(), Some("podcast"));

        // Heartbeat re-emit (same ts + same data, longer duration) merges —
        // media heartbeats fold into ONE growing row like web events.
        let req = post_events_req(
            BUCKET_MEDIA,
            json!({ "events": [{ "timestamp_ms": ts, "duration_ms": 9_000, "data": media_data }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        let v = body_json(resp).await;
        assert_eq!(v["inserted"].as_u64(), Some(0));
        assert_eq!(v["merged"].as_u64(), Some(1));
        let cached = state.db.last_event(BUCKET_MEDIA).unwrap().unwrap();
        assert_eq!(cached.duration_ms, 9_000);

        // The successful ingest stamped the media gate (idle suppression).
        assert!(crate::extension::media_active());

        drop(app);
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
        // Local-clock info (shipped on every ingest batch) is verifiable here.
        assert!(h["tz_offset_min"].as_i64().is_some());
        assert!(h["tz_name"].as_str().is_some());

        // E4 self-measurement stats (plan §16.6): rss_kb must be a sane working set;
        // cpu/wakeup minute counters exist (0 until the first 60 s sample lands).
        let rss = h["rss_kb"].as_u64().expect("rss_kb present");
        assert!(rss > 1_024, "rss_kb looks bogus: {rss}");
        assert!(h.get("cpu_ms_last_min").is_some());
        // A13: DB-writer health field (0 = healthy in a fresh test state).
        assert_eq!(h["db_write_failures"].as_u64(), Some(0));
        assert!(h.get("wakeups_last_min").is_some());

        // §17.4 status-page fields (additive; extension consumers unaffected).
        assert_eq!(h["hostname"].as_str(), Some("TEST-PC"));
        assert_eq!(h["os"].as_str(), Some("windows-x86_64"));
        assert_eq!(h["local_port"].as_u64(), Some(5600));
        assert_eq!(h["server_host"].as_str(), Some("127.0.0.1"));
        assert_eq!(h["server_port"].as_u64(), Some(5600));

        let resp = app.oneshot(get_req("/api/v1/health")).await.unwrap();
        let v = body_json(resp).await;
        assert_eq!(v, json!({ "ok": true }));

        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    // -----------------------------------------------------------------------
    // §17 setup website + status page (router level)
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn unconfigured_root_and_status_redirect_to_setup() {
        let (state, handle, path) = test_state("setupredirect");
        let app = router(state.clone());
        assert!(!state.setup.done.load(Ordering::Relaxed));

        // `/` and `/status` redirect to /setup while unconfigured (§17.2).
        for uri in ["/", "/status"] {
            let resp = app.clone().oneshot(get_req(uri)).await.unwrap();
            assert_eq!(resp.status(), 303, "{uri} should redirect");
            assert_eq!(
                resp.headers().get("location").and_then(|v| v.to_str().ok()),
                Some("/setup"),
            );
        }

        // The setup form renders with all five fields (§17.2).
        let resp = app.clone().oneshot(get_req("/setup")).await.unwrap();
        assert_eq!(resp.status(), 200);
        let html = body_text(resp).await;
        for field in ["server_host", "server_port", "api_key", "username", "password"] {
            assert!(html.contains(&format!("name=\"{field}\"")), "setup form missing field {field}");
        }

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn configured_root_and_status_serve_the_status_page() {
        let (state, handle, path) = test_state("setupdone");
        state.setup.done.store(true, Ordering::Relaxed);
        let app = router(state.clone());

        for uri in ["/", "/status"] {
            let resp = app.clone().oneshot(get_req(uri)).await.unwrap();
            assert_eq!(resp.status(), 200, "{uri} should serve the status page");
            let html = body_text(resp).await;
            // §17.4: polls the agent's own /health every ~5 s; no charts.
            assert!(html.contains("/health"));
            assert!(html.contains("setInterval(poll, 5000)"));
        }

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn setup_submit_renders_error_when_server_unreachable() {
        let (state, handle, path) = test_state("setuperr");
        let app = router(state.clone());

        let resp = app
            .clone()
            .oneshot(post_setup_req("127.0.0.1", closed_port(), "admin", "admin", "", &state.setup.nonce, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);
        let html = body_text(resp).await;
        assert!(html.contains("not reachable"), "error page should say the server is unreachable");

        // Nothing was saved: no config file, done flag still false.
        assert!(!state.setup.config_path.exists());
        assert!(!state.setup.done.load(Ordering::Relaxed));

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn setup_submit_rejects_foreign_csrf_requests() {
        // §20.2 A6: POST /setup (first-run AND re-setup alike) is CSRF-gated —
        // a foreign page cannot drive reconfiguration of the agent.
        let (state, handle, path) = test_state("setupcsrf");
        let app = router(state.clone());

        // No nonce (a foreign page's form POST can't read it) → 403.
        let req = post_setup_req("127.0.0.1", closed_port(), "admin", "admin", "", "wrong-nonce", None);
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 403);

        // Correct nonce but a cross-site Origin → 403 (defense in depth).
        let req = post_setup_req("127.0.0.1", closed_port(), "admin", "admin", "", &state.setup.nonce, Some("http://evil.example"));
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 403);

        // Nothing was saved in either case: no config file, done flag still false.
        assert!(!state.setup.config_path.exists());
        assert!(!state.setup.done.load(Ordering::Relaxed));

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[tokio::test]
    async fn setup_submit_success_saves_config_and_never_echoes_key() {
        let (host, port) = crate::setup::fake_server::spawn();
        let (state, handle, path) = test_state("setupok");
        let config_path = state.setup.config_path.clone();
        let app = router(state.clone());

        // Empty API key field → the agent auto-creates one via the login session.
        let resp = app
            .clone()
            .oneshot(post_setup_req(&host, port, "admin", "admin", "", &state.setup.nonce, Some(&format!("http://127.0.0.1:{port}"))))
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let html = body_text(resp).await;
        assert!(html.contains("Setup saved"));
        assert!(html.contains("admin"), "page shows who owns the data (§17.3)");
        // §17.2 security: the shown-once key is NEVER echoed back to the page.
        assert!(!html.contains(crate::setup::fake_server::AUTO_KEY));

        // agent.toml written with the exact FileConfig schema (§17.2 "Saving").
        let toml_text = std::fs::read_to_string(&config_path).expect("agent.toml must be written");
        let parsed: crate::config::FileConfig = toml::from_str(&toml_text).expect("schema-valid TOML");
        assert_eq!(parsed.server_host.as_deref(), Some(host.as_str()));
        assert_eq!(parsed.server_port, Some(port as u16));
        assert_eq!(parsed.api_key.as_deref(), Some(crate::setup::fake_server::AUTO_KEY));

        // setup_done marker in agent.db meta (§17.2 redundant marker).
        assert_eq!(state.db.get_meta("setup_done").unwrap().as_deref(), Some("1"));

        // In-process config apply (§17.2 "Arc swap"): relay/pause poller now see
        // the new server + key; `/` serves the status page instead of redirecting.
        let cfg = state.setup.shared_cfg.get();
        assert_eq!(cfg.api_key, crate::setup::fake_server::AUTO_KEY);
        assert_eq!(cfg.server_port, port as u16);
        assert!(state.setup.done.load(Ordering::Relaxed));
        let resp = app.clone().oneshot(get_req("/")).await.unwrap();
        assert_eq!(resp.status(), 200);

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
        let _ = std::fs::remove_file(config_path);
    }

    #[tokio::test]
    async fn open_segment_counts_as_ongoing_in_current_and_summary() {
        // §16.2 emission model: the watcher opens segments at duration 0 and only
        // extends them on close. The read side must derive elapsed time for the
        // latest open segment so /current and /summary stay fresh without heartbeats.
        let (state, handle, path) = test_state("ongoing");
        let app = router(state.clone());
        let now = win32::now_ms();

        // Open window segment started 5 s ago, never closed (duration 0).
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": now - 5_000, "duration_ms": 0, "data": { "app": "Chrome", "title": "docs" } }] }),
        );
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);

        // /current reports the derived elapsed time (≥ 5 s, timing slack allowed).
        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("app"));
        assert_eq!(cur["app"].as_str(), Some("Chrome"));
        let dur = cur["duration_ms"].as_i64().expect("duration present");
        assert!(dur >= 4_000, "open segment should report elapsed time, got {dur} ms");

        // /summary counts the open segment up to the query end (fixed past range).
        let resp = app
            .clone()
            .oneshot(get_req(&format!("/api/v1/summary?start_ms={}&end_ms={}", now - 10_000, now)))
            .await
            .unwrap();
        let s = body_json(resp).await;
        let total = s["total_ms"].as_i64().expect("total present");
        assert!(total >= 5_000, "open segment should count as active time, got {total} ms");

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[test]
    fn summarize_treats_only_latest_zero_duration_row_as_ongoing() {
        // Older duration-0 rows (e.g. left open by a crash) count as instantaneous;
        // only the LATEST agent-bucket row at duration 0 is ongoing.
        let events = vec![
            EventRow {
                id: 1, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 1_000, duration_ms: 0,
                data: json!({"app": "Old"}),
            },
            EventRow {
                id: 2, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 2_000, duration_ms: 3_000,
                data: json!({"app": "Closed"}),
            },
            EventRow {
                id: 3, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 6_000, duration_ms: 0,
                data: json!({"app": "Open"}),
            },
        ];
        let v = summarize(&events, 0, 10_000);
        // Old (instantaneous) + Closed (3 s) + Open ([6_000..10_000] = 4 s) = 7 s.
        assert_eq!(v["total_ms"].as_i64(), Some(7_000));

        let by_app = v["by_app"].as_array().unwrap();
        let open = by_app.iter().find(|a| a["name"].as_str() == Some("Open")).unwrap();
        assert_eq!(open["ms"].as_i64(), Some(4_000)); // up to range end, not beyond
    }

    #[tokio::test]
    async fn summary_combines_non_browser_app_and_web_rows_only() {
        // §18: the combined view is app rows (NON-browser — the window watcher
        // never emits browser rows) + web rows (the extension's). Seed both and
        // check the summary carries EXACTLY them: by_app has the app, by_site
        // has the site, total = app + web, and no browser-app row anywhere.
        let (state, handle, path) = test_state("combined");
        let app = router(state.clone());

        // Non-browser app segment [10_000..20_000] — Word.
        let req = post_events_req(
            BUCKET_WINDOW,
            json!({ "events": [{ "timestamp_ms": 10_000, "duration_ms": 10_000, "data": { "app": "Word", "title": "doc", "exe": "winword.exe" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // Web segment [20_000..25_000] — YouTube (extension-fed).
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": 20_000, "duration_ms": 5_000, "data": { "url": "https://www.youtube.com/watch?v=x", "title": "vid", "browser": "Librewolf" } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // /summary: web + app only — no browser-app entries.
        let resp = app
            .clone()
            .oneshot(get_req("/api/v1/summary?start_ms=0&end_ms=30000"))
            .await
            .unwrap();
        let s = body_json(resp).await;
        assert_eq!(s["total_ms"].as_i64(), Some(15_000), "app (10 s) + web (5 s)");
        let by_app = s["by_app"].as_array().unwrap();
        assert_eq!(by_app.len(), 1, "only the non-browser app is tracked as an app row");
        assert_eq!(by_app[0]["name"].as_str(), Some("Word"));
        assert_eq!(by_app[0]["ms"].as_i64(), Some(10_000));
        let by_site = s["by_site"].as_array().unwrap();
        assert_eq!(by_site.len(), 1);
        assert_eq!(by_site[0]["name"].as_str(), Some("YouTube"));
        assert_eq!(by_site[0]["ms"].as_i64(), Some(5_000));

        // /current combines the same way: the latest-started row across both
        // buckets wins (the web segment started after the Word segment).
        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["site"].as_str(), Some("YouTube"));

        drop(app);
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
        // Idle [400,500] overlaps the second Chrome event [300,500]: its active
        // part is only [300,400]. Total = 200 + 100 + 100 + 300 = 700.
        assert_eq!(v["total_ms"].as_i64(), Some(700));
        assert_eq!(v["idle_ms"].as_i64(), Some(100));

        let by_app = v["by_app"].as_array().unwrap();
        assert_eq!(by_app[0]["name"].as_str(), Some("Chrome"));
        assert_eq!(by_app[0]["ms"].as_i64(), Some(300)); // 200 + 100 (idle overlap excluded)

        let by_site = v["by_site"].as_array().unwrap();
        assert_eq!(by_site[0]["name"].as_str(), Some("GitHub"));
        assert_eq!(by_site[0]["domain"].as_str(), Some("github.com"));

        // Timeline: Chrome's two active pieces [100,300] + [300,400] merge into
        // [100,400]; the idle gap [400,500] stays visible as its own segment.
        let timeline = v["timeline"].as_array().unwrap();
        let chrome = timeline.iter().find(|t| t["name"].as_str() == Some("Chrome")).unwrap();
        assert_eq!(chrome["start_ms"].as_i64(), Some(100));
        assert_eq!(chrome["end_ms"].as_i64(), Some(400));
        let idle = timeline.iter().find(|t| t["type"].as_str() == Some("idle")).unwrap();
        assert_eq!((idle["start_ms"].as_i64(), idle["end_ms"].as_i64()), (Some(400), Some(500)));
    }

    #[test]
    fn summary_by_site_carries_detail_and_browsers() {
        // by_site mirrors the server's top-sites shape (§5.5): one row per
        // (site, domain, detail) with additive detail/detail_kind/browsers fields.
        let events = vec![
            EventRow {
                id: 1, bucket_id: BUCKET_WEB.into(), timestamp_ms: 100, duration_ms: 300,
                data: json!({"site": "YouTube", "domain": "youtube.com", "detail": "LTT", "detail_kind": "channel", "browser": "Librewolf"}),
            },
            // Same site + same detail → aggregated into the SAME row.
            EventRow {
                id: 2, bucket_id: BUCKET_WEB.into(), timestamp_ms: 500, duration_ms: 200,
                data: json!({"site": "YouTube", "domain": "youtube.com", "detail": "LTT", "detail_kind": "channel", "browser": "Librewolf"}),
            },
            // Same site, DIFFERENT detail → its own row (server parity).
            EventRow {
                id: 3, bucket_id: BUCKET_WEB.into(), timestamp_ms: 800, duration_ms: 100,
                data: json!({"site": "YouTube", "domain": "youtube.com", "detail": "vlogbrothers", "detail_kind": "channel", "browser": "Opera"}),
            },
            // No detail at all → additive keys present, null; browsers empty.
            EventRow {
                id: 4, bucket_id: BUCKET_WEB.into(), timestamp_ms: 1000, duration_ms: 50,
                data: json!({"site": "GitHub", "domain": "github.com"}),
            },
        ];

        let v = summarize(&events, 0, 2000);
        assert_eq!(v["total_ms"].as_i64(), Some(650)); // 300 + 200 + 100 + 50

        let by_site = v["by_site"].as_array().unwrap();
        assert_eq!(by_site.len(), 3); // YouTube/LTT, YouTube/vlogbrothers, GitHub

        // Sorted ms desc: LTT (500) first.
        let ltt = &by_site[0];
        assert_eq!(ltt["name"].as_str(), Some("YouTube"));
        assert_eq!(ltt["domain"].as_str(), Some("youtube.com"));
        assert_eq!(ltt["detail"].as_str(), Some("LTT"));
        assert_eq!(ltt["detail_kind"].as_str(), Some("channel"));
        assert_eq!(ltt["ms"].as_i64(), Some(500)); // 300 + 200 folded into one row
        let browsers = ltt["browsers"].as_array().unwrap();
        assert_eq!(browsers.len(), 1);
        assert_eq!(browsers[0]["browser"].as_str(), Some("Librewolf"));
        assert_eq!(browsers[0]["ms"].as_i64(), Some(500));

        let vlog = &by_site[1];
        assert_eq!(vlog["detail"].as_str(), Some("vlogbrothers"));
        assert_eq!(vlog["ms"].as_i64(), Some(100));

        // GitHub: additive keys present but null (backward-compatible shape).
        let gh = &by_site[2];
        assert_eq!(gh["name"].as_str(), Some("GitHub"));
        assert!(gh.get("detail").is_some() && gh["detail"].is_null());
        assert!(gh.get("detail_kind").is_some() && gh["detail_kind"].is_null());
        assert_eq!(gh["browsers"].as_array().unwrap().len(), 0);
    }

    #[tokio::test]
    async fn agent_current_and_summary_normalize_odd_site_labels() {
        // Query-time site normalization: rows stored with odd labels (an odd
        // client-supplied `site` rides through enrichment untouched) must
        // DISPLAY as the mapped brand on /current and /summary by_site —
        // "You Tube" → "YouTube" (youtube.com), "chatGPT" → "ChatGPT" — with
        // no DB backfill. Grouping stays per (site, detail): the correctly
        // labeled repeat folds into the SAME row.
        let (state, handle, path) = test_state("sitenorm");
        let app = router(state.clone());
        let now = win32::now_ms();

        // Odd-labeled YouTube /watch row (latest — wins /current).
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now - 5_000, "duration_ms": 5_000, "data": {
                "url": "https://youtube.com/watch?v=a",
                "domain": "youtube.com",
                "site": "You Tube",
                "title": "vid",
                "browser": "Librewolf",
                "detail": "LTT",
                "detail_kind": "channel"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // Odd-labeled ChatGPT row.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now - 20_000, "duration_ms": 4_000, "data": {
                "url": "https://chatgpt.com/",
                "domain": "chatgpt.com",
                "site": "chatGPT",
                "title": "chat"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // Correctly labeled YouTube repeat (same detail) — must fold into the
        // normalized "YouTube"/LTT row, proving grouping survived normalization.
        let req = post_events_req(
            BUCKET_WEB,
            json!({ "events": [{ "timestamp_ms": now - 30_000, "duration_ms": 3_000, "data": {
                "url": "https://youtube.com/watch?v=b",
                "domain": "youtube.com",
                "site": "YouTube",
                "title": "vid2",
                "browser": "Librewolf",
                "detail": "LTT",
                "detail_kind": "channel"
            } }] }),
        );
        app.clone().oneshot(req).await.unwrap();

        // /current: the latest row is the "You Tube"-labeled one → site is
        // normalized to "YouTube"; detail/browser still ride through.
        let cur = body_json(app.clone().oneshot(get_req("/api/v1/current")).await.unwrap()).await;
        assert_eq!(cur["type"].as_str(), Some("browser"));
        assert_eq!(cur["site"].as_str(), Some("YouTube"), "odd stored label must normalize at query time");
        assert_eq!(cur["detail"].as_str(), Some("LTT"));
        assert_eq!(cur["detail_kind"].as_str(), Some("channel"));
        assert_eq!(cur["browser"].as_str(), Some("Librewolf"));

        // /summary by_site: ONE "YouTube" row (odd + correct labels folded),
        // detail preserved, browser split intact; ChatGPT normalized too.
        let s = body_json(app.clone().oneshot(get_req("/api/v1/summary")).await.unwrap()).await;
        let by_site = s["by_site"].as_array().unwrap();
        assert_eq!(by_site.len(), 2, "normalized names fold same-domain rows — no 'You Tube' split");
        let yt = by_site.iter().find(|r| r["name"].as_str() == Some("YouTube")).expect("YouTube row");
        assert_eq!(yt["detail"].as_str(), Some("LTT"));
        assert_eq!(yt["ms"].as_i64(), Some(8_000), "5s odd-labeled + 3s correctly-labeled, same (site, detail)");
        assert_eq!(yt["browsers"][0]["browser"].as_str(), Some("Librewolf"));
        let gpt = by_site.iter().find(|r| r["name"].as_str() == Some("ChatGPT")).expect("ChatGPT row");
        assert_eq!(gpt["ms"].as_i64(), Some(4_000));
        assert!(
            !by_site.iter().any(|r| r["name"].as_str() == Some("You Tube") || r["name"].as_str() == Some("chatGPT")),
            "odd labels must never surface in by_site"
        );

        drop(app);
        drop(state);
        let _ = handle.join();
        cleanup(&path);
    }

    #[test]
    fn summarize_normalizes_odd_site_labels() {
        // Pure-function pin of the display rule: known domain beats the stored
        // label; unknown domains keep the stored site (not the title-case
        // fallback); missing site falls back to the domain, then "unknown".
        let events = vec![
            EventRow {
                id: 1, bucket_id: BUCKET_WEB.into(), timestamp_ms: 100, duration_ms: 300,
                data: json!({"site": "You Tube", "domain": "youtube.com"}),
            },
            EventRow {
                id: 2, bucket_id: BUCKET_WEB.into(), timestamp_ms: 500, duration_ms: 200,
                data: json!({"site": "chatGPT", "domain": "chatgpt.com"}),
            },
            EventRow {
                id: 3, bucket_id: BUCKET_WEB.into(), timestamp_ms: 800, duration_ms: 100,
                data: json!({"site": "My Blog", "domain": "myblog.io"}), // unknown domain → stored site
            },
            EventRow {
                id: 4, bucket_id: BUCKET_WEB.into(), timestamp_ms: 1000, duration_ms: 50,
                data: json!({"domain": "myblog.io"}), // no site → domain string
            },
        ];

        let v = summarize(&events, 0, 2000);
        let by_site = v["by_site"].as_array().unwrap();
        // 4 distinct display names: YouTube, ChatGPT, "My Blog" (stored site,
        // unknown domain), "myblog.io" (domain fallback — no stored site).
        assert_eq!(by_site.len(), 4);
        assert_eq!(by_site[0]["name"].as_str(), Some("YouTube"));
        assert_eq!(by_site[0]["ms"].as_i64(), Some(300));
        let gpt = by_site.iter().find(|r| r["name"].as_str() == Some("ChatGPT")).unwrap();
        assert_eq!(gpt["ms"].as_i64(), Some(200));
        let blog = by_site.iter().find(|r| r["name"].as_str() == Some("My Blog")).unwrap();
        assert_eq!(blog["ms"].as_i64(), Some(100), "unknown domain keeps the stored site label");
        let dom = by_site.iter().find(|r| r["name"].as_str() == Some("myblog.io")).unwrap();
        assert_eq!(dom["ms"].as_i64(), Some(50), "no stored site → the domain string");
        assert!(
            !by_site.iter().any(|r| r["name"].as_str() == Some("You Tube") || r["name"].as_str() == Some("chatGPT")),
            "odd labels must never surface"
        );
    }

    #[test]
    fn summarize_clips_window_overlapping_idle() {
        // One window event [100,400] fully containing an idle spell [200,300]:
        // only 200 ms count as active; the idle gap splits it in the timeline.
        let events = vec![
            EventRow {
                id: 1, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 100, duration_ms: 300,
                data: json!({"app": "Chrome"}),
            },
            EventRow {
                id: 2, bucket_id: BUCKET_AFK.into(), timestamp_ms: 200, duration_ms: 100,
                data: json!({"status": "idle"}),
            },
        ];
        let v = summarize(&events, 0, 1000);
        assert_eq!(v["total_ms"].as_i64(), Some(200)); // 300 - 100 idle overlap
        assert_eq!(v["idle_ms"].as_i64(), Some(100));
        assert_eq!(v["by_app"][0]["ms"].as_i64(), Some(200));

        let timeline = v["timeline"].as_array().unwrap();
        let chrome_parts: Vec<&Value> = timeline.iter().filter(|t| t["name"].as_str() == Some("Chrome")).collect();
        assert_eq!(chrome_parts.len(), 2); // [100,200] and [300,400] — split by the idle gap
    }

    #[test]
    fn summarize_media_arm_and_idle_exclusion() {
        // Media playback is its OWN dimension and is subtracted from the idle
        // union before clipping (mirror of the server's IdleBook):
        //   window Chrome [10_000..70_000], idle [30_000..50_000],
        //   media A "vid" [35_000..45_000], media B (no title → "<site> —
        //   <detail>" fallback) [55_000..60_000].
        //   idle union [30,50] − media [35,45] → [30,35] ∪ [45,50] (idle 10 s)
        //   window clipped against the REDUCED union → [10,30] ∪ [35,45] ∪
        //   [50,70] (50 s — the media gap no longer clips the window row,
        //   exactly like the server's excl_for)
        //   media rows are never idle-clipped (playback left the union) → 15 s
        let events = vec![
            EventRow {
                id: 1, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 10_000, duration_ms: 60_000,
                data: json!({"app": "Chrome"}),
            },
            EventRow {
                id: 2, bucket_id: BUCKET_AFK.into(), timestamp_ms: 30_000, duration_ms: 20_000,
                data: json!({"status": "idle"}),
            },
            EventRow {
                id: 3, bucket_id: BUCKET_MEDIA.into(), timestamp_ms: 35_000, duration_ms: 10_000,
                data: json!({"title": "vid", "domain": "youtube.com", "site": "YouTube", "platform": "youtube", "media_type": "video"}),
            },
            EventRow {
                id: 4, bucket_id: BUCKET_MEDIA.into(), timestamp_ms: 55_000, duration_ms: 5_000,
                data: json!({"domain": "spotify.com", "site": "Spotify", "detail": "Show", "detail_kind": "show", "platform": "spotify", "media_type": "podcast"}),
            },
        ];

        let v = summarize(&events, 0, 100_000);
        assert_eq!(v["total_ms"].as_i64(), Some(65_000)); // window 50 s + media 15 s
        assert_eq!(v["idle_ms"].as_i64(), Some(10_000)); // media-subtracted union
        assert_eq!(v["media_ms"].as_i64(), Some(15_000));

        // Media rows are NEVER the app "unknown" arm — Chrome is the only app.
        let by_app = v["by_app"].as_array().unwrap();
        assert_eq!(by_app.len(), 1);
        assert_eq!(by_app[0]["name"].as_str(), Some("Chrome"));
        assert_eq!(by_app[0]["ms"].as_i64(), Some(50_000));

        // by_media: grouped by (title, site, platform, media_type), ms desc;
        // the title-less row falls back to "<site> — <detail>".
        let by_media = v["by_media"].as_array().unwrap();
        assert_eq!(by_media.len(), 2);
        assert_eq!(by_media[0]["title"].as_str(), Some("vid"));
        assert_eq!(by_media[0]["site"].as_str(), Some("YouTube"));
        assert_eq!(by_media[0]["platform"].as_str(), Some("youtube"));
        assert_eq!(by_media[0]["media_type"].as_str(), Some("video"));
        assert_eq!(by_media[0]["ms"].as_i64(), Some(10_000));
        assert_eq!(by_media[1]["title"].as_str(), Some("Spotify — Show"));
        assert_eq!(by_media[1]["site"].as_str(), Some("Spotify"));
        assert_eq!(by_media[1]["media_type"].as_str(), Some("podcast"));
        assert_eq!(by_media[1]["ms"].as_i64(), Some(5_000));

        // Timeline: the idle gap is CARVED INTO TWO PIECES by the media row;
        // the window row is split into THREE pieces by the media-reduced union;
        // media segments render their full extent (never idle-clipped) and stay
        // separate from the overlapping Chrome piece (cross-identity, like the
        // server's timeline).
        let timeline = v["timeline"].as_array().unwrap();
        let idles: Vec<&Value> = timeline.iter().filter(|t| t["type"].as_str() == Some("idle")).collect();
        assert_eq!(idles.len(), 2, "idle [30,50] minus media [35,45] splits into two");
        assert_eq!((idles[0]["start_ms"].as_i64(), idles[0]["end_ms"].as_i64()), (Some(30_000), Some(35_000)));
        assert_eq!((idles[1]["start_ms"].as_i64(), idles[1]["end_ms"].as_i64()), (Some(45_000), Some(50_000)));
        let chrome_parts: Vec<&Value> = timeline
            .iter()
            .filter(|t| t["type"].as_str() == Some("app") && t["name"].as_str() == Some("Chrome"))
            .collect();
        assert_eq!(chrome_parts.len(), 3, "window split by the media-reduced idle union");
        assert_eq!((chrome_parts[0]["start_ms"].as_i64(), chrome_parts[0]["end_ms"].as_i64()), (Some(10_000), Some(30_000)));
        assert_eq!((chrome_parts[1]["start_ms"].as_i64(), chrome_parts[1]["end_ms"].as_i64()), (Some(35_000), Some(45_000)));
        assert_eq!((chrome_parts[2]["start_ms"].as_i64(), chrome_parts[2]["end_ms"].as_i64()), (Some(50_000), Some(70_000)));
        let media_segs: Vec<&Value> = timeline.iter().filter(|t| t["type"].as_str() == Some("media")).collect();
        assert_eq!(media_segs.len(), 2);
        assert_eq!(
            (media_segs[0]["name"].as_str(), media_segs[0]["start_ms"].as_i64(), media_segs[0]["end_ms"].as_i64()),
            (Some("vid"), Some(35_000), Some(45_000))
        );
        assert_eq!(
            (media_segs[1]["name"].as_str(), media_segs[1]["start_ms"].as_i64(), media_segs[1]["end_ms"].as_i64()),
            (Some("Spotify — Show"), Some(55_000), Some(60_000))
        );
    }

    #[test]
    fn summarize_without_media_rows_is_unchanged() {
        // Regression guard: with NO media rows, the idle union / idle timeline
        // segments are exactly the pre-media behavior (subtract by ∅ = identity).
        let events = vec![
            EventRow {
                id: 1, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 10_000, duration_ms: 60_000,
                data: json!({"app": "Chrome"}),
            },
            EventRow {
                id: 2, bucket_id: BUCKET_AFK.into(), timestamp_ms: 30_000, duration_ms: 20_000,
                data: json!({"status": "idle"}),
            },
        ];
        let v = summarize(&events, 0, 100_000);
        assert_eq!(v["total_ms"].as_i64(), Some(40_000));
        assert_eq!(v["idle_ms"].as_i64(), Some(20_000));
        assert_eq!(v["media_ms"].as_i64(), Some(0));
        assert_eq!(v["by_media"].as_array().unwrap().len(), 0);
        let timeline = v["timeline"].as_array().unwrap();
        let idle = timeline.iter().find(|t| t["type"].as_str() == Some("idle")).unwrap();
        assert_eq!((idle["start_ms"].as_i64(), idle["end_ms"].as_i64()), (Some(30_000), Some(50_000)));
    }

    #[test]
    fn summarize_idle_outside_range_is_ignored() {
        // Idle entirely before the queried range → nothing clipped.
        let events = vec![
            EventRow {
                id: 1, bucket_id: BUCKET_WINDOW.into(), timestamp_ms: 500, duration_ms: 100,
                data: json!({"app": "Chrome"}),
            },
            EventRow {
                id: 2, bucket_id: BUCKET_AFK.into(), timestamp_ms: 100, duration_ms: 100,
                data: json!({"status": "idle"}),
            },
        ];
        let v = summarize(&events, 400, 700);
        assert_eq!(v["total_ms"].as_i64(), Some(100));
        assert_eq!(v["idle_ms"].as_i64(), Some(0));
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