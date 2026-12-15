//! HTTP API (plan §5): router assembly + shared handler helpers.
//!
//! Routing policy: everything under `/api/v2/*` requires auth (401 JSON
//! otherwise) EXCEPT `GET /api/v2/health` and `POST /api/v2/auth/login`.
//! `logout`/`me` live under `/auth/*` but are protected — they operate on the
//! presented credential, so they need it resolved. CORS is permissive on the
//! whole app (spec requires it on `/api/v2/*`; same-origin UI is unaffected).
//!
//! The web UI (repo-root `ui/`) is embedded via rust-embed and served at
//! `/`, `/styles.css` and `/app.js` — API routes are unchanged.

use axum::extract::{DefaultBodyLimit, Request};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use axum::Router;
use rust_embed::RustEmbed;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tower_http::cors::CorsLayer;

use crate::auth::{self, Principal};
use crate::error::AppError;
use crate::state::AppState;
use crate::timeutil;

pub mod admin;
pub mod analytics;
pub mod auth_routes;
pub mod crud;
pub mod ingest;
pub mod keys;

/// Embedded web UI — repo-root `ui/`, one level above this crate.
#[derive(RustEmbed)]
#[folder = "../ui"]
struct UiAssets;

/// Build the full application router (API + embedded UI + fallback), state applied.
pub fn build_app(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/styles.css", get(styles_css))
        .route("/app.js", get(app_js))
        .fallback(fallback)
        .merge(build_api(state.clone()))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

/// Build the `/api/v2/*` router: public routes + auth-protected routes.
fn build_api(state: AppState) -> Router<AppState> {
    let public = Router::new()
        .route("/api/v2/health", get(health))
        .route("/api/v2/auth/login", post(auth_routes::login));

    let protected = Router::new()
        // Auth (§5.1) — logout/me need the presented credential resolved.
        .route("/api/v2/auth/logout", post(auth_routes::logout))
        .route("/api/v2/auth/me", get(auth_routes::me))
        // Admin user management (§5.2, role-gated inside handlers).
        .route("/api/v2/admin/users", get(admin::list_users).post(admin::create_user))
        .route("/api/v2/admin/users/:id", axum::routing::put(admin::update_user).delete(admin::delete_user))
        // API keys (§5.3).
        .route("/api/v2/keys", get(keys::list_keys).post(keys::create_key))
        .route("/api/v2/keys/:id", axum::routing::delete(keys::delete_key))
        // Ingest relay (§5.4).
        .route("/api/v2/ingest", post(ingest::ingest))
        // Data & analytics (§5.5) — all user-scoped in SQL.
        .route("/api/v2/current", get(analytics::current))
        .route("/api/v2/summary", get(analytics::summary))
        .route("/api/v2/timeline", get(analytics::timeline))
        .route("/api/v2/analytics/daily", get(analytics::daily))
        .route("/api/v2/analytics/heatmap", get(analytics::heatmap))
        .route("/api/v2/analytics/sunburst", get(analytics::sunburst))
        .route("/api/v2/analytics/trends", get(analytics::trends))
        .route("/api/v2/devices", get(analytics::devices))
        .route("/api/v2/devices/:id/enabled", axum::routing::put(crud::set_device_enabled))
        .route("/api/v2/export", get(analytics::export))
        .route("/api/v2/insights/weekly", get(analytics::insights_weekly))
        .route("/api/v2/info", get(analytics::info))
        // Categories / tags / goals / pause / settings (§5.6).
        .route("/api/v2/categories", get(crud::get_categories).put(crud::put_categories))
        .route("/api/v2/tags", get(crud::list_tags).post(crud::create_tag))
        .route("/api/v2/tags/:id", axum::routing::delete(crud::delete_tag))
        .route("/api/v2/events/:id/tags", post(crud::attach_tag))
        .route("/api/v2/goals", get(crud::list_goals).post(crud::create_goal))
        .route("/api/v2/goals/progress", get(crud::goals_progress))
        .route("/api/v2/goals/:id", axum::routing::put(crud::update_goal).delete(crud::delete_goal))
        .route("/api/v2/pause", get(crud::get_pause).put(crud::put_pause))
        .route("/api/v2/settings", get(crud::get_settings).put(crud::put_settings))
        .layer(middleware::from_fn_with_state(state.clone(), auth::require_auth));

    public.merge(protected)
}

// ---------------------------------------------------------------------------
// Public routes
// ---------------------------------------------------------------------------

/// GET /api/v2/health — public (§5.5).
pub async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({ "ok": true, "version": state.version }))
}

/// GET / — the embedded Activity Timer UI.
async fn index() -> Response {
    serve_asset("index.html")
}

/// GET /styles.css — embedded UI stylesheet.
async fn styles_css() -> Response {
    serve_asset("styles.css")
}

/// GET /app.js — embedded UI script.
async fn app_js() -> Response {
    serve_asset("app.js")
}

/// Serve one file from the embedded `ui/` folder with a sensible content type.
fn serve_asset(path: &str) -> Response {
    match UiAssets::get(path) {
        Some(file) => {
            let mime = if path.ends_with(".html") {
                "text/html; charset=utf-8"
            } else if path.ends_with(".css") {
                "text/css; charset=utf-8"
            } else if path.ends_with(".js") {
                "text/javascript; charset=utf-8"
            } else {
                "application/octet-stream"
            };
            (
                StatusCode::OK,
                [("content-type", mime), ("cache-control", "no-cache")],
                file.data.into_owned(),
            )
                .into_response()
        }
        None => AppError::not_found("asset not found").into_response(),
    }
}

/// Fallback: JSON 404 for unknown /api/* paths, plain 404 otherwise.
async fn fallback(req: Request) -> Response {
    if req.uri().path().starts_with("/api/") {
        return AppError::not_found("no such endpoint").into_response();
    }
    (StatusCode::NOT_FOUND, "Not found — open / for the Activity Timer UI").into_response()
}

// ---------------------------------------------------------------------------
// Shared handler helpers
// ---------------------------------------------------------------------------

use axum::extract::State;

/// Parse a JSON request body with full control over the 400 error shape.
pub async fn read_json<B: DeserializeOwned>(req: Request) -> Result<B, AppError> {
    use http_body_util::BodyExt;
    let collected = req
        .into_body()
        .collect()
        .await
        .map_err(|e| AppError::bad_request(format!("failed to read request body: {e}")))?;
    let bytes = collected.to_bytes();
    if bytes.is_empty() {
        return Err(AppError::bad_request("request body is empty"));
    }
    serde_json::from_slice(&bytes).map_err(|e| AppError::bad_request(format!("invalid JSON body: {e}")))
}

/// Admin-only gate (§5.2): 403 for non-admin callers.
pub fn require_admin(principal: &Principal) -> Result<(), AppError> {
    if principal.is_admin() {
        Ok(())
    } else {
        Err(AppError::forbidden("admin role required"))
    }
}

/// Resolve a [start_ms, end_ms] range; default = today (local day boundary via
/// the user's `day_start_hour`) → now (§5.5). `offset_ms` is the UTC offset the
/// day boundary follows — resolved per request from the device filter / user
/// setting / single-device fallback (see `Db::resolve_offset_ms`), so "today"
/// means the DEVICE's today, not just the server's.
pub fn resolve_range(
    start_ms: Option<i64>,
    end_ms: Option<i64>,
    day_start_hour: u32,
    offset_ms: i64,
) -> Result<(i64, i64), AppError> {
    let now = timeutil::now_ms();
    let start = start_ms.unwrap_or_else(|| timeutil::day_start_ms(now, offset_ms, day_start_hour));
    let end = end_ms.unwrap_or(now);
    if end < start {
        return Err(AppError::bad_request("end_ms before start_ms"));
    }
    Ok((start, end))
}

/// Client IP for rate limiting (§20.1 S2): the socket address injected by
/// `into_make_service_with_connect_info` — X-Forwarded-For is trusted ONLY when
/// the server runs behind a configured proxy (`--trust-proxy` /
/// `ACTIVITY_TRUST_PROXY`), because the header is client-forgeable otherwise
/// (a brute-forcer could rotate it to dodge the per-IP limit).
pub fn client_ip(req: &Request, headers: &HeaderMap, trust_proxy: bool) -> String {
    if trust_proxy {
        if let Some(v) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if let Some(first) = v.split(',').next() {
                let s = first.trim();
                if !s.is_empty() {
                    return s.to_string();
                }
            }
        }
    }
    if let Some(ci) = req.extensions().get::<axum::extract::connect_info::ConnectInfo<std::net::SocketAddr>>() {
        return ci.0.ip().to_string();
    }
    if let Some(addr) = req.extensions().get::<std::net::SocketAddr>() {
        return addr.ip().to_string();
    }
    "unknown".to_string()
}