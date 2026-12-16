//! Browser-extension activity tracking (plan §18) — the SOLE source of browser
//! time.
//!
//! The browser extension posts web events to
//! `POST /api/v1/buckets/aw-watcher-web/events`. Every successful ingest stamps
//! [`LAST_WEB_EVENT_MS`] (the ~120 s freshness window) and flips the permanent
//! `extension_seen` flag (db meta [`SEEN_META_KEY`] +
//! [`crate::config::RuntimeFlags`]). Both are REPORTED on `/health` for live
//! verification only — neither gates anything anymore.
//!
//! The window watcher IGNORES browser foreground UNCONDITIONALLY (see
//! `watchers/window.rs`): a known browser exe never produces a window app row,
//! regardless of the extension's state. Browser time comes solely from these
//! web events; non-browser apps are tracked normally by the window watcher.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::win32;

/// Millis since the last ingested web event after which the extension counts
/// as INACTIVE (the extension heartbeats far more often than this).
pub const WEB_ACTIVE_WINDOW_MS: i64 = 120_000;

/// db meta key holding the permanent extension-seen flag ("1" once any web
/// ingest has ever succeeded on this install). Seeded at startup so the
/// `/health` reporting value survives agent restarts.
pub const SEEN_META_KEY: &str = "extension_seen";

/// Wall-clock ms of the most recent successful web-bucket ingest. 0 = never.
pub static LAST_WEB_EVENT_MS: AtomicU64 = AtomicU64::new(0);

/// Called by the API on every successful `aw-watcher-web` ingest batch.
pub fn note_web_event() {
    let now = win32::now_ms().max(0) as u64;
    LAST_WEB_EVENT_MS.store(now, Ordering::Relaxed);
}

/// True when web events arrived within [`WEB_ACTIVE_WINDOW_MS`]. Reported on
/// `/health` only — the window watcher's browser suppression is unconditional
/// and does not consult this value.
pub fn extension_active() -> bool {
    active_at(LAST_WEB_EVENT_MS.load(Ordering::Relaxed), win32::now_ms())
}

/// Pure decision function (testable without touching the global stamp):
/// active iff a stamp exists and is no older than the window.
pub fn active_at(last_ms: u64, now_ms: i64) -> bool {
    if last_ms == 0 {
        return false;
    }
    now_ms.saturating_sub(last_ms as i64) <= WEB_ACTIVE_WINDOW_MS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_stamped_is_inactive() {
        assert!(!active_at(0, 1_000_000));
    }

    #[test]
    fn recent_stamp_is_active() {
        let now = 1_000_000;
        assert!(active_at(now as u64 - 1_000, now)); // 1 s ago
        assert!(active_at((now - WEB_ACTIVE_WINDOW_MS) as u64, now)); // exactly at the edge
    }

    #[test]
    fn stale_stamp_is_inactive() {
        let now = 1_000_000;
        assert!(!active_at((now - WEB_ACTIVE_WINDOW_MS - 1) as u64, now)); // 1 ms past the window
        assert!(!active_at(1_000, now)); // very old
    }

    #[test]
    fn note_web_event_stamps_now() {
        let before = win32::now_ms();
        note_web_event();
        let after = win32::now_ms();
        let stamp = LAST_WEB_EVENT_MS.load(Ordering::Relaxed) as i64;
        assert!(stamp >= before && stamp <= after);
        assert!(extension_active());
    }
}