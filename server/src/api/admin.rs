//! §5.2 Admin user management — role=admin only (403 otherwise).
//! HARD PRIVACY RULE: these endpoints return user METADATA only; there is no
//! endpoint anywhere that reads another user's events/summaries/devices/
//! categories/goals/exports.

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{read_json, require_admin};
use crate::auth::{self, Principal};
use crate::error::AppError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct CreateUserBody {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub role: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateUserBody {
    pub password: String,
}

/// GET /api/v2/admin/users — metadata only (id, username, role, created_ms,
/// device_count, last_seen_ms). Never personal data.
pub async fn list_users(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, AppError> {
    require_admin(&principal)?;
    let users = state.db.list_users()?;
    Ok(Json(json!({ "users": users })))
}

/// POST /api/v2/admin/users — create a user (409 on duplicate username).
pub async fn create_user(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Result<(StatusCode, Json<Value>), AppError> {
    require_admin(&principal)?;
    let body: CreateUserBody = read_json(req).await?;

    let username = body.username.trim().to_string();
    validate_username(&username)?;
    if body.password.len() < 6 {
        return Err(AppError::bad_request("password must be at least 6 characters"));
    }
    let role = body.role.as_deref().unwrap_or("user");
    if role != "admin" && role != "user" {
        return Err(AppError::bad_request("role must be 'admin' or 'user'"));
    }

    // §20.1 S10: argon2 hash on a blocking thread (never on the executor).
    let password = body.password;
    let hash = tokio::task::spawn_blocking(move || auth::hash_password(&password))
        .await
        .map_err(|e| AppError::internal(format!("password hashing failed: {e}")))?
        ?;
    let id = state.db.create_user(&username, &hash, role).await?;
    Ok((StatusCode::CREATED, Json(json!({ "user": { "id": id, "username": username, "role": role } }))))
}

/// PUT /api/v2/admin/users/:id — set a user's password. The DB layer also
/// invalidates that user's sessions on password change (§20.1 S3).
pub async fn update_user(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    req: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    require_admin(&principal)?;
    let body: UpdateUserBody = read_json(req).await?;
    if body.password.len() < 6 {
        return Err(AppError::bad_request("password must be at least 6 characters"));
    }
    let existing = state.db.user_by_id(id)?;
    if existing.is_none() {
        return Err(AppError::not_found("user not found"));
    }
    let password = body.password;
    let hash = tokio::task::spawn_blocking(move || auth::hash_password(&password))
        .await
        .map_err(|e| AppError::internal(format!("password hashing failed: {e}")))?
        ?;
    let updated = state.db.set_user_password(id, &hash).await?;
    if !updated {
        return Err(AppError::not_found("user not found"));
    }
    let u = existing.unwrap();
    Ok(Json(json!({ "user": { "id": u.id, "username": u.username, "role": u.role } })))
}

/// DELETE /api/v2/admin/users/:id — cascade-deletes the user's events,
/// sessions, keys, devices, categories, tags, goals, settings. An admin cannot
/// delete their own account (would lock everyone out of admin).
pub async fn delete_user(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, AppError> {
    require_admin(&principal)?;
    if id == principal.user_id {
        return Err(AppError::bad_request("admins cannot delete their own account"));
    }
    let deleted = state.db.delete_user(id).await?;
    if !deleted {
        return Err(AppError::not_found("user not found"));
    }
    Ok(Json(json!({ "deleted": true })))
}

fn validate_username(username: &str) -> Result<(), AppError> {
    if username.is_empty() || username.len() > 64 {
        return Err(AppError::bad_request("username must be 1-64 characters"));
    }
    if !username
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        return Err(AppError::bad_request(
            "username may contain letters, digits, '.', '_', '-' only",
        ));
    }
    Ok(())
}