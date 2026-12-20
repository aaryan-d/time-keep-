//! Activity Timer — local agent library (plan.md v2 §3.2/§6).
//!
//! Ports the v1 watchers (window + idle), keeps a small local SQLite cache
//! (`events` ring + `forward_queue` + `meta`) so `/current` and `/summary`
//! answer instantly, relays batches to the main server with an API key
//! (offline-safe, exponential backoff), serves the v1-shaped endpoints the
//! extensions already speak on 127.0.0.1, and honors server-side pause.

pub mod api;
/// HKCU Run-key autostart registration (§17.5) — idempotent, per-user.
pub mod autostart;
pub mod config;
pub mod db;
/// Browser-extension activity stamps — the sole source of browser time (§18);
/// the freshness/seen stamps are /health reporting only, while the MEDIA stamp
/// gates idle-transition suppression (podcast + no input = podcast time).
pub mod extension;
pub mod http_client;
/// Idle-aware active-time accounting (mirrored in `server/src/idle_clip.rs`).
pub mod idle_clip;
/// E4 self-measurement: wakeup-proxy counters + 60 s CPU sampler for /health.
pub mod metrics;
pub mod names;
pub mod relay;
/// First-run setup website + status page (plan §17).
pub mod setup;
/// System-tray icon via raw Shell_NotifyIcon FFI (§17).
pub mod tray;
pub mod watchers;
pub mod win32;

/// Agent version (matches Cargo package version).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");