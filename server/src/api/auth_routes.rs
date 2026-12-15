//! §5.1 Auth & sessions: login (rate-limited 5/min/IP), logout, me.

use axum::extract::{Extension, Request, State};
use axum::http::HeaderMap;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{client_ip, read_json};
use crate::auth::{self, Principal};
use crate::error::AppError;
use crate::state::AppState;
use crate::timeutil;
use crate::SESSION_TTL_MS;

/// Login rate limit: 5 attempts per minute per IP (§5.1).
const LOGIN_RATE_LIMIT: u32 = 5;
const LOGIN_RATE_WINDOW_MS: i64 = 60_000;

#[derive(Debug, Deserialize)]
pub struct LoginBody {
    pub username: String,
    pub password: String,
}

/// POST /api/v2/auth/login — argon2 verify; 401 on bad creds; 429 when the
/// per-IP rate limit is exhausted. Returns a fresh 7-day session token.
pub async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    req: Request,
) -> Result<Json<Value>, AppError> {
    let ip = client_ip(&req, &headers);
    if let Err(retry_ms) = state.limiter.check(&ip, timeutil::now_ms(), LOGIN_RATE_LIMIT, LOGIN_RATE_WINDOW_MS) {
        let secs = (retry_ms + 999) / 1000;
        return Err(AppError::too_many_requests(format!(
            "too many login attempts — retry in {secs}s"
        )));
    }

    let body: LoginBody = read_json(req).await?;
    if body.username.trim().is_empty() || body.password.is_empty() {
        return Err(AppError::unauthorized("invalid username or password"));
    }

    let user = state.db.user_by_username(body.username.trim())?;
    match user {
        None => Err(AppError::unauthorized("invalid username or password")),
        Some(u) => {
            if !auth::verify_password(&body.password, &u.password_hash) {
                return Err(AppError::unauthorized("invalid username or password"));
            }
            let now = timeutil::now_ms();
            let expires_ms = now + SESSION_TTL_MS;
            let token = auth::new_session_token();
            state.db
                .create_session(&auth::sha256_hex(token.as_bytes()), u.id, now, expires_ms)
                .await
                ?;
            Ok(Json(json!({
                "token": token,
                "expires_ms": expires_ms,
                "user": { "id": u.id, "username": u.username, "role": u.role },
            })))
        }
    }
}

/// POST /api/v2/auth/logout — deletes the presented session (API keys: no-op).
pub async fn logout(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, AppError> {
    if !principal.via_api_key {
        let hash = auth::sha256_hex(principal.auth_token.as_bytes());
        state.db.delete_session(&hash).await?;
    }
    Ok(Json(json!({ "ok": true })))
}

/// GET /api/v2/auth/me — the authenticated user.
pub async fn me(Extension(principal): Extension<Principal>) -> Result<Json<Value>, AppError> {
    Ok(Json(json!({
        "user": { "id": principal.user_id, "username": principal.username, "role": principal.role },
    })))
}