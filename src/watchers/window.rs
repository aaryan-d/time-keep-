//! Window watcher: polls the foreground window every 1 s (AW cadence) and
//! emits `currentwindow` events to bucket `aw-watcher-window`.
//!
//! Local open-state tracking: while (app, title, exe) is unchanged we send a
//! heartbeat (same timestamp_ms, growing duration_ms → server-side heartbeat
//! merge extends one row). On change we start a new segment. Shell/taskbar
//! windows and hwnd==0 polls are treated as non-activity and close the open
//! segment without emitting anything.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::{interval, MissedTickBehavior};

use crate::config::Config;
use crate::db::{Db, RawEvent};
use crate::names;
use crate::win32;

const POLL_INTERVAL: Duration = Duration::from_secs(1);
const BUCKET_ID: &str = "aw-watcher-window";
const UWP_HOST_EXE: &str = "applicationframehost.exe";

/// The open activity segment being tracked locally.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CurrentState {
    app: String,
    title: String,
    exe: String,
    start_ms: i64,
}

pub fn spawn(db: Db, config: Arc<Config>) -> JoinHandle<()> {
    tokio::spawn(async move { run(db, config).await })
}

async fn run(db: Db, config: Arc<Config>) {
    let mut cache: HashMap<u32, String> = HashMap::new(); // pid → exe basename
    let mut current: Option<CurrentState> = None;
    let mut was_paused = false;
    let mut tick = interval(POLL_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tick.tick().await;

        // Paused → emit nothing. Reset the open segment so a pause gap is not
        // merged into the previous activity when tracking resumes.
        if config.paused() {
            if !was_paused {
                current = None;
                was_paused = true;
            }
            continue;
        }
        was_paused = false;

        // hwnd == 0 (UAC prompt, secure desktop, lock screen) → skip poll.
        let Some(hwnd) = win32::foreground_window() else {
            current = None; // non-activity: close the open segment
            continue;
        };

        // Shell/taskbar windows are not app activity.
        if win32::is_shell_window(hwnd) {
            current = None;
            continue;
        }

        let pid = win32::window_pid(hwnd);
        let mut title = win32::window_text(hwnd);

        // Resolve the exe basename (cached per pid to avoid OpenProcess spam).
        let mut exe_base = resolve_exe(pid, &mut cache).unwrap_or_else(|| "unknown".to_string());

        // UWP: ApplicationFrameHost hosts real apps in child windows. Prefer
        // the child's process/title; keep the host when that fails.
        if exe_base.eq_ignore_ascii_case(UWP_HOST_EXE) {
            if let Some(child) = win32::find_uwp_child_window(pid, hwnd) {
                let child_pid = win32::window_pid(child);
                if let Some(child_exe) = resolve_exe(child_pid, &mut cache) {
                    exe_base = child_exe;
                    let child_title = win32::window_text(child);
                    if !child_title.is_empty() {
                        title = child_title;
                    }
                }
            }
        }

        let app = names::app_from_exe(&exe_base);
        let now = win32::now_ms();

        match &current {
            Some(state) if state.app == app && state.title == title && state.exe == exe_base => {
                // Unchanged → heartbeat: same timestamp, extended duration.
                let duration_ms = (now - state.start_ms).max(0);
                send(&db, state.clone(), duration_ms);
            }
            _ => {
                // Changed (or first poll) → open a new segment; the old one's
                // last heartbeat already recorded its approximate end.
                let state = CurrentState { app, title, exe: exe_base, start_ms: now };
                send(&db, state.clone(), 0);
                current = Some(state);
            }
        }
    }
}

/// Resolve pid → exe basename with a cache; None when the process can't be
/// queried (elevated) and nothing is cached.
fn resolve_exe(pid: u32, cache: &mut HashMap<u32, String>) -> Option<String> {
    if pid == 0 {
        return None;
    }
    if let Some(name) = cache.get(&pid) {
        return Some(name.clone());
    }
    let path = win32::process_exe_path(pid)?;
    let base = basename(&path);
    cache.insert(pid, base.clone());
    Some(base)
}

fn basename(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

/// Fire-and-forget ingest (ordering is preserved by the single writer channel;
/// watchers don't need insert/merge counts back).
fn send(db: &Db, state: CurrentState, duration_ms: i64) {
    let data = json!({
        "app": state.app,
        "title": state.title,
        "exe": state.exe,
    });
    db.ingest_fire_forget(
        BUCKET_ID,
        RawEvent {
            timestamp_ms: state.start_ms,
            duration_ms,
            data: data.to_string(),
        },
    );
}