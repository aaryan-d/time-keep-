//! Local watchers (plan §16 rework): event-driven window capture (`window.rs` +
//! `eventwin.rs` hook thread) and adaptive-cadence idle detection (`idle.rs`).
//! Both emit through the agent's `Sink` (local cache merge + offline forward
//! queue), stay silent while the server says paused or the session is locked /
//! suspended, and emit only on real state changes — no per-second heartbeats.

pub mod eventwin;
pub mod idle;
pub mod window;