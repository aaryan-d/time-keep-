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
//! Media playback events (`aw-watcher-media`) stamp [`LAST_MEDIA_EVENT_MS`]
//! with the SAME freshness window — unlike the web stamp, this one DOES gate
//! something: the idle watcher suppresses idle transitions while the stamp is
//! fresh (podcast + no input = podcast time, not idle). See
//! [`crate::watchers::idle`].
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

/// Wall-clock ms of the most recent successful `aw-watcher-media` ingest.
/// 0 = never. Mirrors [`LAST_WEB_EVENT_MS`].
pub static LAST_MEDIA_EVENT_MS: AtomicU64 = AtomicU64::new(0);

/// Called by the API on every successful `aw-watcher-media` ingest batch.
/// Unlike the web stamp, this one GATES behavior: the idle watcher suppresses
/// idle transitions while the stamp is fresh (podcast + no input = podcast
/// time, not idle). See [`crate::watchers::idle`].
pub fn note_media_event() {
    let now = win32::now_ms().max(0) as u64;
    LAST_MEDIA_EVENT_MS.store(now, Ordering::Relaxed);
}

/// True when media events arrived within [`WEB_ACTIVE_WINDOW_MS`] — the idle
/// watcher's suppression gate: while media plays, no idle transition is emitted.
pub fn media_active() -> bool {
    active_at(LAST_MEDIA_EVENT_MS.load(Ordering::Relaxed), win32::now_ms())
}

/// Ms until the media stamp goes stale (0 = never stamped or already stale).
/// The idle watcher's media-aware wait uses this so the loop wakes around the
/// moment suppression can end instead of spinning on the one-shot floor;
/// heartbeats keep refreshing the stamp while playback continues.
pub fn media_stale_in_ms() -> i64 {
    let stamp = LAST_MEDIA_EVENT_MS.load(Ordering::Relaxed);
    if stamp == 0 {
        return 0;
    }
    (stamp as i64)
        .saturating_add(WEB_ACTIVE_WINDOW_MS)
        .saturating_sub(win32::now_ms())
        .max(0)
}

/// Pure decision function (testable without touching the global stamp):
/// active iff a stamp exists and is no older than the window.
pub fn active_at(last_ms: u64, now_ms: i64) -> bool {
    if last_ms == 0 {
        return false;
    }
    now_ms.saturating_sub(last_ms as i64) <= WEB_ACTIVE_WINDOW_MS
}

/// Test-only serialization lock for [`LAST_MEDIA_EVENT_MS`]: the stamp is
/// process-global, so the idle-watcher suppression tests and the media-ingest
/// tests must not trample each other. Every test that stamps or overrides the
/// media stamp holds this lock for the duration of its observation window.
#[cfg(test)]
pub static MEDIA_STAMP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Test hook: set the media stamp directly (e.g. backdate it to simulate
/// "media went stale" without waiting out the 120 s window). Production code
/// never calls this.
#[cfg(test)]
pub fn set_last_media_event_ms_for_test(ms: u64) {
    LAST_MEDIA_EVENT_MS.store(ms, Ordering::Relaxed);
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

    #[test]
    fn note_media_event_stamps_now_and_gates_active() {
        let _guard = MEDIA_STAMP_TEST_LOCK.lock().unwrap();
        let before = win32::now_ms();
        note_media_event();
        let after = win32::now_ms();
        let stamp = LAST_MEDIA_EVENT_MS.load(Ordering::Relaxed) as i64;
        assert!(stamp >= before && stamp <= after);
        assert!(media_active());
        assert!(media_stale_in_ms() > 0, "fresh stamp still has window left");
    }

    #[test]
    fn media_stale_in_ms_counts_down_to_zero() {
        let _guard = MEDIA_STAMP_TEST_LOCK.lock().unwrap();
        let now = win32::now_ms();
        // Never stamped → 0 (no staleness to wait for).
        set_last_media_event_ms_for_test(0);
        assert_eq!(media_stale_in_ms(), 0);
        // Stamped WEB_ACTIVE_WINDOW_MS ago → stale now (window exhausted).
        set_last_media_event_ms_for_test((now - WEB_ACTIVE_WINDOW_MS - 1_000).max(0) as u64);
        assert_eq!(media_stale_in_ms(), 0);
        assert!(!media_active());
        // Stamped 1 s ago → ~one window left.
        set_last_media_event_ms_for_test((now - 1_000).max(0) as u64);
        let remaining = media_stale_in_ms();
        assert!(
            (WEB_ACTIVE_WINDOW_MS - 2_000..=WEB_ACTIVE_WINDOW_MS).contains(&remaining),
            "remaining ≈ window − 1 s, got {remaining}"
        );
        assert!(media_active());
    }
}