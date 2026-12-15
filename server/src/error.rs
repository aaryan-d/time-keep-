//! JSON error contract (plan §5): every error response is
//! `{"error":{"code","message"}}` with 400/401/403/404/409/429 (or 500).

use axum::extract::rejection::{ExtensionRejection, JsonRejection, PathRejection, QueryRejection};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

/// Application error with an HTTP status + machine-readable code.
#[derive(Debug)]
pub enum AppError {
    BadRequest(String),
    Unauthorized(String),
    Forbidden(String),
    NotFound(String),
    Conflict(String),
    TooManyRequests(String),
    Internal(String),
}

impl AppError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::BadRequest(msg.into())
    }
    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self::Unauthorized(msg.into())
    }
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::Forbidden(msg.into())
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::NotFound(msg.into())
    }
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::Conflict(msg.into())
    }
    pub fn too_many_requests(msg: impl Into<String>) -> Self {
        Self::TooManyRequests(msg.into())
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::Internal(msg.into())
    }

    /// Map a rusqlite error to an AppError, translating UNIQUE violations into
    /// 409 Conflict (used for duplicate usernames / API key collisions).
    pub fn from_sqlite(err: rusqlite::Error) -> Self {
        let msg = err.to_string();
        if msg.contains("UNIQUE constraint failed") {
            Self::Conflict(msg)
        } else {
            Self::Internal(format!("database error: {msg}"))
        }
    }
}

/// Display: just the message (used in logs; HTTP shape comes from IntoResponse).
impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AppError::BadRequest(m)
            | AppError::Unauthorized(m)
            | AppError::Forbidden(m)
            | AppError::NotFound(m)
            | AppError::Conflict(m)
            | AppError::TooManyRequests(m)
            | AppError::Internal(m) => f.write_str(m),
        }
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            AppError::BadRequest(m) => (StatusCode::BAD_REQUEST, "bad_request", m),
            AppError::Unauthorized(m) => (StatusCode::UNAUTHORIZED, "unauthorized", m),
            AppError::Forbidden(m) => (StatusCode::FORBIDDEN, "forbidden", m),
            AppError::NotFound(m) => (StatusCode::NOT_FOUND, "not_found", m),
            AppError::Conflict(m) => (StatusCode::CONFLICT, "conflict", m),
            AppError::TooManyRequests(m) => (StatusCode::TOO_MANY_REQUESTS, "rate_limited", m),
            AppError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, "internal", m),
        };
        let body = Json(json!({ "error": { "code": code, "message": message } }));
        (status, body).into_response()
    }
}

/// Translate axum extractor rejections into the JSON error contract.
impl From<JsonRejection> for AppError {
    fn from(rej: JsonRejection) -> Self {
        // We parse bodies manually (see api::read_json), so this is a safety net.
        AppError::BadRequest(format!("invalid JSON body: {}", rej.body_text()))
    }
}

impl From<QueryRejection> for AppError {
    fn from(_rej: QueryRejection) -> Self {
        AppError::bad_request("invalid query string")
    }
}

impl From<PathRejection> for AppError {
    fn from(_rej: PathRejection) -> Self {
        AppError::bad_request("invalid path parameter")
    }
}

/// Safety net: a protected route that somehow ran without the auth middleware
/// must fail closed with 401, never serve unauthenticated data.
impl From<ExtensionRejection> for AppError {
    fn from(_rej: ExtensionRejection) -> Self {
        AppError::unauthorized("missing authentication context")
    }
}