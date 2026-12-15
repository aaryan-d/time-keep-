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
}

impl AppState {
    pub fn new(db: Db, port: u16) -> Self {
        Self {
            db,
            version: crate::VERSION.to_string(),
            port,
            limiter: RateLimiter::new(),
        }
    }
}