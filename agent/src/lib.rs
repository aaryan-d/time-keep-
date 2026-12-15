//! Activity Timer — local agent library (plan.md v2 §3.2/§6).
//!
//! Ports the v1 watchers (window + idle), keeps a small local SQLite cache
//! (`events` ring + `forward_queue` + `meta`) so `/current` and `/summary`
//! answer instantly, relays batches to the main server with an API key
//! (offline-safe, exponential backoff), serves the v1-shaped endpoints the
//! extensions already speak on 127.0.0.1, and honors server-side pause.

pub mod api;
pub mod config;
pub mod db;
pub mod http_client;
pub mod names;
pub mod relay;
pub mod watchers;
pub mod win32;

/// Agent version (matches Cargo package version).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");