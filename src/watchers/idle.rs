//! Idle (AFK) watcher: polls GetLastInputInfo + GetTickCount64 every 5 s
//! (AW cadence) and emits `afkstatus` state-transition events to bucket
//! `aw-watcher-afk`.
//!
//! idle_ms uses mod-2³² wrap arithmetic with an input-ahead guard. While a
//! status persists we heartbeat (same timestamp, growing duration → server-side
//! merge). On transition we emit a new event whose timestamp is the last-input
//! time (when idle began / when activity resumed), clamped to stay ordered.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

use crate::config::Config;
use crate::db::{Db, RawEvent};
use crate::win32;

const POLL_INTERVAL: Duration = Duration::from_secs(5);
const BUCKET_ID: &str = "aw-watcher-afk";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Idle,
    NotIdle,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Status::Idle => "idle",
            Status::NotIdle => "not-idle",
        }
    }
}

pub fn spawn(db: Db, config: Arc<Config>) -> JoinHandle<()> {
    tokio::spawn(async move { run(db, config).await })
}

async fn run(db: Db, config: Arc<Config>) {
    let mut tick = interval(POLL_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    // Seed state from the current idle reading.
    let idle_now = win32::idle_ms();
    let threshold_ms = config.idle_threshold_secs() * 1000;
    let now = win32::now_ms();
    let mut status = if idle_now >= threshold_ms { Status::Idle } else { Status::NotIdle };
    // Idle events start at the last-input time; not-idle starts "now".
    let mut status_start = if status == Status::Idle {
        now.saturating_sub(idle_now as i64)
    } else {
        now
    };
    send(&db, status, status_start, 0);

    loop {
        tick.tick().await;

        let idle_ms = win32::idle_ms();
        // Threshold is read dynamically so PUT /api/v1/config applies live.
        let threshold_ms = config.idle_threshold_secs() * 1000;
        let now = win32::now_ms();
        let desired = if idle_ms >= threshold_ms { Status::Idle } else { Status::NotIdle };

        if desired == status {
            // Same status → heartbeat extends the open event.
            let duration_ms = (now - status_start).max(0);
            send(&db, status, status_start, duration_ms);
        } else {
            // Transition: timestamp = last-input time (idle began / activity
            // resumed), clamped to stay after the previous event's start.
            let transition_ts = now.saturating_sub(idle_ms as i64).max(status_start + 1);
            status = desired;
            status_start = transition_ts;
            send(&db, status, transition_ts, 0);
        }
    }
}

fn send(db: &Db, status: Status, timestamp_ms: i64, duration_ms: i64) {
    let data = json!({ "status": status.as_str() });
    db.ingest_fire_forget(
        BUCKET_ID,
        RawEvent { timestamp_ms, duration_ms, data: data.to_string() },
    );
}