//! Retention: purge events older than `retention_days` (default 90).
//! ActivityWatch has no retention at all — this is a first-class addition.
//! Runs once at startup, then every 24 h.

use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

use crate::config::Config;
use crate::db::Db;
use crate::win32;

const PURGE_INTERVAL: Duration = Duration::from_secs(24 * 3600);
const DAY_MS: i64 = 86_400_000;

pub fn spawn(db: Db, config: Arc<Config>) -> JoinHandle<()> {
    tokio::spawn(async move {
        // Startup purge.
        purge_once(&db, &config).await;

        let mut tick = interval(PURGE_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        tick.tick().await; // consume the immediate first tick (startup already purged)

        loop {
            tick.tick().await;
            purge_once(&db, &config).await;
        }
    })
}

async fn purge_once(db: &Db, config: &Config) {
    let days = config.retention_days();
    let cutoff_ms = win32::now_ms() - (days as i64) * DAY_MS;
    match db.purge(cutoff_ms).await {
        Ok(0) => {}
        Ok(n) => eprintln!("[retention] purged {n} event(s) older than {days} day(s)"),
        Err(e) => eprintln!("[retention] purge failed: {e}"),
    }
}