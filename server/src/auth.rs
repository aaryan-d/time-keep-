//! Auth: argon2 password hashing, random session tokens / API keys (hashed at
//! rest), per-IP login rate limiting, and the bearer/X-API-Key middleware.
//!
//! Session token = 32-byte random hex, stored as SHA-256 hash, 7-day expiry (§5.1).
//! API key = `atk_<32-byte-hex>`, shown ONCE at creation, stored hashed (§5.3).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Request, State};
use axum::http::HeaderMap;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::error::AppError;
use crate::state::AppState;
use crate::timeutil;

// ---------------------------------------------------------------------------
// Password hashing (argon2id, OWASP defaults from rust-argon2)
// ---------------------------------------------------------------------------

/// Hash a password with a fresh random salt (argon2id encoded PHC string).
pub fn hash_password(password: &str) -> Result<String, AppError> {
    let mut salt = [0u8; 16];
    getrandom::getrandom(&mut salt).map_err(|e| AppError::internal(format!("OS randomness unavailable: {e}")))?;
    argon2::hash_encoded(password.as_bytes(), &salt, &argon2::Config::default())
        .map_err(|e| AppError::internal(format!("password hashing failed: {e}")))
}

/// Verify a password against an encoded hash. Never panics; false on any error.
pub fn verify_password(password: &str, encoded: &str) -> bool {
    argon2::verify_encoded(encoded, password.as_bytes()).unwrap_or(false)
}

// ---------------------------------------------------------------------------
// Random tokens + hashing at rest
// ---------------------------------------------------------------------------

/// `byte_len` random bytes as lowercase hex.
pub fn random_hex(byte_len: usize) -> String {
    let mut buf = vec![0u8; byte_len];
    getrandom::getrandom(&mut buf).expect("OS randomness unavailable");
    hex_encode(&buf)
}

/// New session token (32-byte random hex, §5.1).
pub fn new_session_token() -> String {
    random_hex(32)
}

/// New API key: `atk_` + 32-byte random hex (§5.3).
pub fn new_api_key() -> String {
    format!("atk_{}", random_hex(32))
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// SHA-256 hex digest — how tokens/keys are stored at rest (never plaintext).
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(data);
    let digest = hasher.finalize();
    hex_encode(&digest)
}

// ---------------------------------------------------------------------------
// Login rate limiting (hand-rolled fixed window; 5/min/IP on /auth/login)
// ---------------------------------------------------------------------------

/// Per-key fixed-window counter. MUST be cheap-cloneable with SHARED state
/// (Arc): axum clones `AppState` for every request, so a snapshot-per-clone
/// limiter would never accumulate counts.
#[derive(Debug, Clone, Default)]
pub struct RateLimiter {
    inner: Arc<Mutex<HashMap<String, Window>>>,
}

#[derive(Debug, Clone, Copy)]
struct Window {
    start_ms: i64,
    count: u32,
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fixed-window counter. Ok(()) when allowed; Err(retry_after_ms) when the
    /// limit for `key` is exhausted within the window.
    pub fn check(&self, key: &str, now_ms: i64, limit: u32, window_ms: i64) -> Result<(), i64> {
        let mut map = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 512 {
            // Prune stale entries so the map can't grow without bound.
            map.retain(|_, w| now_ms - w.start_ms < window_ms * 2);
        }
        let entry = map.entry(key.to_string()).or_insert(Window { start_ms: now_ms, count: 0 });
        if now_ms - entry.start_ms >= window_ms {
            entry.start_ms = now_ms;
            entry.count = 0;
        }
        if entry.count >= limit {
            let retry = window_ms - (now_ms - entry.start_ms);
            return Err(retry.max(1));
        }
        entry.count += 1;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Principal + middleware
// ---------------------------------------------------------------------------

/// The authenticated caller, resolved from a session token or API key. Inserted
/// into request extensions by [`require_auth`]; every data handler scopes SQL by
/// `user_id` from here — client-supplied user ids are never trusted (§3.1).
#[derive(Debug, Clone)]
pub struct Principal {
    pub user_id: i64,
    pub username: String,
    pub role: String,
    /// True when authenticated via API key (vs session token).
    pub via_api_key: bool,
    /// The raw credential presented (needed by logout to delete the session).
    pub auth_token: String,
}

impl Principal {
    pub fn is_admin(&self) -> bool {
        self.role == "admin"
    }
}

/// Credential from headers: `X-API-Key` wins, else `Authorization: Bearer <tok>`.
pub fn extract_credential(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("X-API-Key") {
        if let Ok(s) = v.to_str() {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    if let Some(v) = headers.get("Authorization") {
        if let Ok(s) = v.to_str() {
            if let Some(rest) = s.strip_prefix("Bearer ") {
                let rest = rest.trim();
                if !rest.is_empty() {
                    return Some(rest.to_string());
                }
            }
        }
    }
    None
}

/// Resolve a presented token to a Principal. `atk_`-prefixed tokens (or anything
/// from X-API-Key) go through the API-key table; everything else is a session.
pub fn resolve_principal(state: &AppState, token: &str) -> Result<Principal, AppError> {
    let now = timeutil::now_ms();
    let hash = sha256_hex(token.as_bytes());

    if token.starts_with("atk_") {
        if let Some((key_id, user_id, username, role)) = state.db.resolve_api_key(&hash)? {
            state.db.touch_api_key(key_id, now); // fire-and-forget last_used update
            return Ok(Principal {
                user_id,
                username,
                role,
                via_api_key: true,
                auth_token: token.to_string(),
            });
        }
        return Err(AppError::unauthorized("invalid API key"));
    }

    match state.db.resolve_session(&hash)? {
        Some((user_id, username, role)) => Ok(Principal {
            user_id,
            username,
            role,
            via_api_key: false,
            auth_token: token.to_string(),
        }),
        None => Err(AppError::unauthorized("invalid or expired session token")),
    }
}

/// Middleware applied to every protected `/api/v2/*` route: 401 JSON when no
/// valid credential is presented, otherwise injects the Principal.
pub async fn require_auth(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let token = match extract_credential(req.headers()) {
        Some(t) => t,
        None => {
            return AppError::unauthorized("missing credentials: provide Authorization: Bearer <token> or X-API-Key")
                .into_response();
        }
    };
    match resolve_principal(&state, &token) {
        Ok(principal) => {
            req.extensions_mut().insert(principal);
            next.run(req).await
        }
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argon2_hash_and_verify() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password("correct horse battery staple", &hash));
        assert!(!verify_password("wrong password", &hash));
        assert!(!verify_password("", &hash));
    }

    #[test]
    fn argon2_hashes_are_salted() {
        let a = hash_password("same").unwrap();
        let b = hash_password("same").unwrap();
        assert_ne!(a, b, "random salt must make hashes differ");
        assert!(verify_password("same", &a) && verify_password("same", &b));
    }

    #[test]
    fn tokens_are_random_hex_of_right_length() {
        let t = new_session_token();
        assert_eq!(t.len(), 64);
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(t, new_session_token());

        let k = new_api_key();
        assert!(k.starts_with("atk_"));
        assert_eq!(k.len(), 4 + 64);
    }

    #[test]
    fn sha256_hex_known_vector() {
        // SHA-256("") is a well-known constant.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn rate_limit_allows_burst_then_blocks_then_resets() {
        let rl = RateLimiter::new();
        let window = 60_000;
        // 5 allowed within the first minute.
        for i in 0..5 {
            assert!(rl.check("1.2.3.4", 1_000 + i64::from(i), 5, window).is_ok(), "attempt {i} blocked early");
        }
        // 6th within the same window → rejected with retry hint.
        let err = rl.check("1.2.3.4", 30_000, 5, window).unwrap_err();
        assert!(err > 0 && err <= window);
        // Different IP unaffected.
        assert!(rl.check("5.6.7.8", 30_000, 5, window).is_ok());
        // After the window rolls over, allowed again.
        assert!(rl.check("1.2.3.4", 61_001, 5, window).is_ok());
    }

    #[test]
    fn extract_credential_prefers_api_key_header() {
        let mut headers = HeaderMap::new();
        headers.insert("Authorization", "Bearer sess123".parse().unwrap());
        headers.insert("X-API-Key", "atk_abc".parse().unwrap());
        assert_eq!(extract_credential(&headers).as_deref(), Some("atk_abc"));

        let mut headers2 = HeaderMap::new();
        headers2.insert("Authorization", "Bearer   sess456  ".parse().unwrap());
        assert_eq!(extract_credential(&headers2).as_deref(), Some("sess456"));

        let headers3 = HeaderMap::new();
        assert!(extract_credential(&headers3).is_none());
    }
}