//! Runtime configuration, persisted in the `key_value` table.
//!
//! At startup the values are loaded from the DB (defaults: 90 retention days,
//! 180 s idle threshold, not paused). CLI flags override and persist. The PUT
//! /api/v1/config endpoint updates both the DB and the in-memory atomics so the
//! watchers pick changes up at runtime without a restart.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const DEFAULT_RETENTION_DAYS: u64 = 90;
pub const DEFAULT_IDLE_THRESHOLD_SECS: u64 = 180;
pub const IDLE_THRESHOLD_MIN_SECS: u64 = 60;
pub const IDLE_THRESHOLD_MAX_SECS: u64 = 600;

/// Keys used in the `key_value` table.
pub const KEY_RETENTION_DAYS: &str = "retention_days";
pub const KEY_IDLE_THRESHOLD_SECS: &str = "idle_threshold_secs";
pub const KEY_PAUSED: &str = "paused";

/// Clamp helper shared by CLI parsing and the config endpoint.
pub fn clamp_idle_threshold(secs: u64) -> u64 {
    secs.clamp(IDLE_THRESHOLD_MIN_SECS, IDLE_THRESHOLD_MAX_SECS)
}

/// Shared runtime config. Atomics so watcher polls can read without locking.
#[derive(Debug)]
pub struct Config {
    pub retention_days: AtomicU64,
    pub idle_threshold_secs: AtomicU64,
    pub paused: AtomicBool,
}

impl Config {
    pub fn new(retention_days: u64, idle_threshold_secs: u64, paused: bool) -> Self {
        Self {
            retention_days: AtomicU64::new(retention_days),
            idle_threshold_secs: AtomicU64::new(clamp_idle_threshold(idle_threshold_secs)),
            paused: AtomicBool::new(paused),
        }
    }

    pub fn retention_days(&self) -> u64 {
        self.retention_days.load(Ordering::Relaxed)
    }

    pub fn idle_threshold_secs(&self) -> u64 {
        self.idle_threshold_secs.load(Ordering::Relaxed)
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_retention_days(&self, days: u64) {
        self.retention_days.store(days.max(1), Ordering::Relaxed);
    }

    pub fn set_idle_threshold_secs(&self, secs: u64) {
        self.idle_threshold_secs
            .store(clamp_idle_threshold(secs), Ordering::Relaxed);
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }
}

/// Parse a boolean-ish config value ("true"/"false", case-insensitive).
pub fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_works() {
        assert_eq!(clamp_idle_threshold(10), 60);
        assert_eq!(clamp_idle_threshold(180), 180);
        assert_eq!(clamp_idle_threshold(5000), 600);
    }

    #[test]
    fn config_roundtrip() {
        let cfg = Config::new(90, 180, false);
        assert_eq!(cfg.retention_days(), 90);
        assert!(!cfg.paused());
        cfg.set_paused(true);
        assert!(cfg.paused());
        cfg.set_idle_threshold_secs(30); // clamped to 60
        assert_eq!(cfg.idle_threshold_secs(), 60);
    }

    #[test]
    fn parse_bool_values() {
        assert_eq!(parse_bool("true"), Some(true));
        assert_eq!(parse_bool("FALSE"), Some(false));
        assert_eq!(parse_bool("maybe"), None);
    }
}