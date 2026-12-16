//! Browser-extension activity tracking (plan §18) — the "cancel-out" signal.
//!
//! The browser extension posts web events to
//! `POST /api/v1/buckets/aw-watcher-web/events`. Every successful ingest stamps
//! [`LAST_WEB_EVENT_MS`]; while the newest stamp is within ~120 s the extension
//! counts as ACTIVE, and the window watcher skips emitting a generic browser
//! app row for a foreground browser (`watchers/window.rs`) so browser time is
//! attributed to the extension's website entries instead.
//!
//! The 120 s window alone is NOT enough (the stamp goes stale while the user is
//! away from the browser, and a returning browser then re-emits an app row that
//! outranks the extension's web entry). The PERMANENT gate is `extension_seen`
//! (db meta [`SEEN_META_KEY`] + [`crate::config::RuntimeFlags`]): once ANY web
//! ingest has ever succeeded, browser-app rows are suppressed ALWAYS — browser
//! time comes solely from the extension's web events. When no web event has
//! EVER arrived (extension missing/offline), browsers are tracked normally.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::win32;

/// Millis since the last ingested web event after which the extension counts
/// as INACTIVE (the extension heartbeats far more often than this).
pub const WEB_ACTIVE_WINDOW_MS: i64 = 120_000;

/// db meta key holding the PERMANENT extension-seen flag ("1" once any web
/// ingest has ever succeeded on this install). Seeded at startup so the
/// window-watcher suppression survives agent restarts.
pub const SEEN_META_KEY: &str = "extension_seen";

/// Wall-clock ms of the most recent successful web-bucket ingest. 0 = never.
pub static LAST_WEB_EVENT_MS: AtomicU64 = AtomicU64::new(0);

/// Called by the API on every successful `aw-watcher-web` ingest batch.
pub fn note_web_event() {
    let now = win32::now_ms().max(0) as u64;
    LAST_WEB_EVENT_MS.store(now, Ordering::Relaxed);
}

/// True when web events arrived within [`WEB_ACTIVE_WINDOW_MS`].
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