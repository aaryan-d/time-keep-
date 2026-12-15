//! §5.3 API keys — the AI-agent integration path. Keys are scoped to the
//! owning user's data; the full secret is shown ONCE at creation and stored
//! hashed (SHA-256) at rest.

use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::read_json;
use crate::auth::{self, Principal};
use crate::error::AppError;
use crate::state::AppState;

#[derive(Debug, Deserialize)]
pub struct CreateKeyBody {
    pub name: String,
}

/// GET /api/v2/keys — list own keys (prefix only, never the secret).
pub async fn list_keys(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, AppError> {
    let rows = state.db.list_api_keys(principal.user_id)?;
    let keys: Vec<Value> = rows
        .into_iter()
        .map(|(id, name, prefix, created_ms, last_used_ms)| {
            json!({ "id": id, "name": name, "prefix": prefix, "created_ms": created_ms, "last_used_ms": last_used_ms })
        })
        .collect();
    Ok(Json(json!({ "keys": keys })))
}

/// POST /api/v2/keys — create a key; the full `atk_...` secret is returned ONCE.
pub async fn create_key(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let body: CreateKeyBody = read_json(req).await?;
    let name = body.name.trim().to_string();
    if name.is_empty() || name.len() > 64 {
        return Err(AppError::bad_request("key name must be 1-64 characters"));
    }

    let key = auth::new_api_key(); // atk_<32-byte-hex> — shown once, never again
    let prefix: String = key.chars().take(12).collect(); // "atk_" + 8 hex chars
    let hash = auth::sha256_hex(key.as_bytes());
    let id = state.db.create_api_key(principal.user_id, &name, &hash, &prefix).await?;

    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": id, "name": name, "prefix": prefix, "key": key })),
    ))
}

/// DELETE /api/v2/keys/:id — revoke own key (404 when not yours).
pub async fn delete_key(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let deleted = state.db.delete_api_key(principal.user_id, id).await?;
    if !deleted {
        return Err(AppError::not_found("key not found"));
    }
    Ok(Json(json!({ "deleted": true })))
}