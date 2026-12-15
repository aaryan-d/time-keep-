//! Shared application state (Clone — cheap handles only).

use crate::auth::RateLimiter;
use crate::db::Db;

#[derive(Clone)]
pub struct AppState {
    pub db: Db,
    pub version: String,
    /// Bound port (for /info).
    pub port: u16,
    pub limiter: RateLimiter,
    /// Trust X-Forwarded-For for rate-limit client IPs (set when running behind
    /// a configured reverse proxy; §20.1 S2 — false by default).
    pub trust_proxy: bool,
}

impl AppState {
    pub fn new(db: Db, port: u16, trust_proxy: bool) -> Self {
        Self {
            db,
            version: crate::VERSION.to_string(),
            port,
            limiter: RateLimiter::new(),
            trust_proxy,
        }
    }
}