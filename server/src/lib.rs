//! Activity Timer — main server library (plan.md v2, §3.1/§4/§5).
//!
//! Multi-user activity tracking server: argon2 auth + session tokens + per-user
//! API keys, batched ingest relay with heartbeat merge (pinned v1 semantics,
//! §13), SQL-side analytics, category rule engine, goals/pause/settings, and an
//! embedded colorful-dark web UI (rust-embed). All user data is scoped by
//! `user_id` in SQL — no endpoint ever reads another user's personal data
//! (hard privacy rule, §5.2).

pub mod api;
pub mod auth;
pub mod categories;
pub mod db;
pub mod error;
/// Idle-aware active-time accounting (mirrored in `agent/src/idle_clip.rs`).
pub mod idle_clip;
pub mod names;
pub mod state;
pub mod timeutil;

/// Server version (matches Cargo package version).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Session token lifetime: 7 days (plan §5.1).
pub const SESSION_TTL_MS: i64 = 7 * 86_400_000;

/// Default per-user retention window in days (plan §3.1/§4).
pub const DEFAULT_RETENTION_DAYS: i64 = 90;

/// Default idle threshold (seconds) — informational setting only server-side.
pub const DEFAULT_IDLE_THRESHOLD_SECS: i64 = 180;

/// Bucket ids pinned by the v1 contract (§13); auto-created on first ingest.
pub const BUCKET_WINDOW: &str = "aw-watcher-window";
pub const BUCKET_AFK: &str = "aw-watcher-afk";
pub const BUCKET_WEB: &str = "aw-watcher-web";
/// Media playback sessions (video/podcast/music in browser tabs) — emitted by
/// the extension's media watcher; heartbeats merge like web events.
pub const BUCKET_MEDIA: &str = "aw-watcher-media";

/// Default bucket name/type for auto-created buckets (pinned v1 mapping).
pub fn bucket_defaults(bucket_id: &str) -> (&'static str, &'static str) {
    match bucket_id {
        BUCKET_WINDOW => ("Window watcher", "currentwindow"),
        BUCKET_AFK => ("AFK watcher", "afkstatus"),
        BUCKET_WEB => ("Web watcher", "web.tab.current"),
        BUCKET_MEDIA => ("Media watcher", "media.session"),
        _ => ("Custom watcher", "unknown"),
    }
}