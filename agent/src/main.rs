//! Activity Timer — local agent binary (plan.md v2 §3.2/§6).
//!
//! Ports the v1 watchers (window + idle), keeps a small local SQLite cache so
//! `/current` and `/summary` answer instantly, queues every event for relay to
//! the main server (offline-safe, exponential backoff), serves the v1-shaped
//! endpoints extensions already speak on 127.0.0.1, and honors server-side pause.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use activity_timer_agent::api;
use activity_timer_agent::config::{self, RuntimeFlags};
use activity_timer_agent::db::Db;
use activity_timer_agent::relay::{self, Sink};
use activity_timer_agent::watchers;
use activity_timer_agent::win32;

/// Local cache ring length (plan §3.2: recent events only).
const CACHE_RING_DAYS: i64 = 7;
const DAY_MS: i64 = 86_400_000;

#[tokio::main(worker_threads = 2)]
async fn main() {
    let args = match config::parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    let (cfg, config_dir) = config::resolve(&args);
    let cfg = Arc::new(cfg);

    // Data dir: --data-dir flag → <config dir>/db → <exe dir>/db.
    let data_dir = match args.data_dir {
        Some(dir) => dir,
        None => config::default_data_dir(config_dir.as_deref()),
    };
    let db_path = data_dir.join("agent.db");

    let (db, writer_handle) = match Db::open(&db_path) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("failed to open database {}: {e}", db_path.display());
            std::process::exit(1);
        }
    };

    // device_id: explicit from config, or auto-generated once + persisted.
    let device_id = match cfg.device_id.clone() {
        Some(id) => id,
        None => match resolve_auto_device_id(&db).await {
            Ok(id) => id,
            Err(e) => {
                eprintln!("device_id resolution failed: {e}");
                std::process::exit(1);
            }
        },
    };
    let hostname = win32::computer_name();
    let os = win32::os_label();

    let runtime = Arc::new(RuntimeFlags::new());

    // Emit path shared by watchers + local ingest endpoint; pings the relay.
    let (notify_tx, notify_rx) = mpsc::channel(1);
    let sink = Sink::new(db.clone(), notify_tx);

    // Watchers (window 1 s, idle 5 s) — silent while paused; exit promptly on
    // shutdown so main can close the DB.
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let window_handle = watchers::window::spawn(sink.clone(), runtime.clone(), shutdown_flag.clone());
    let idle_handle = watchers::idle::spawn(sink.clone(), runtime.clone(), cfg.clone(), shutdown_flag.clone());

    // Relay + pause poller + retention purge of the local ring.
    let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
    let relay_handle: JoinHandle<()> = relay::spawn_relay(
        db.clone(),
        cfg.clone(),
        device_id.clone(),
        hostname.clone(),
        os.clone(),
        runtime.clone(),
        sink.clone(),
        notify_rx,
        shutdown_rx,
    );
    let _pause_handle = relay::spawn_pause_poller(cfg.clone(), runtime.clone());
    let retention_handle = tokio::spawn(retention_loop(db.clone(), shutdown_flag.clone()));

    // Local HTTP server for extensions + health (loopback only).
    let state = api::AppState { db: db.clone(), sink, runtime: runtime.clone(), device_id: device_id.clone() };
    let app = api::router(state);

    // Loopback-bound only (plan §3.2): never expose the agent externally.
    let addr = SocketAddr::from(([127, 0, 0, 1], cfg.local_port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind 127.0.0.1:{}: {e}", cfg.local_port);
            std::process::exit(1);
        }
    };

    println!("Activity Timer agent v{} listening on http://{addr}", api::VERSION);
    println!("  data dir  : {}", db_path.display());
    if cfg.api_key.is_empty() {
        println!("  server    : {} — NO api_key configured (local cache only, relay disabled)", cfg.server_base());
    } else {
        println!("  server    : {} (relay enabled)", cfg.server_base());
    }
    println!("  device    : {device_id} ({hostname}, {os})");

    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
    {
        eprintln!("agent server error: {e}");
        std::process::exit(1);
    }

    // Graceful shutdown: stop watchers, one final best-effort relay flush, then
    // close the DB (writer thread drains its buffer and exits).
    println!("shutting down…");
    shutdown_flag.store(true, Ordering::Relaxed);
    let _ = shutdown_tx.send(()).await;
    let _ = tokio::time::timeout(Duration::from_secs(15), relay_handle).await;
    // Watchers exit within one tick of the flag (≤ ~5 s worst case); retention
    // wakes within 5 s. Awaiting them drops their Sink/Db clones so the writer
    // channel disconnects and the thread can drain + exit.
    let _ = tokio::time::timeout(
        Duration::from_secs(8),
        async {
            let _ = window_handle.await;
            let _ = idle_handle.await;
            let _ = retention_handle.await;
        },
    )
    .await;
    drop(db); // last writer-channel sender gone → writer drains remaining ops and exits
    // Safety net: bound the join so a stuck thread can never hang exit. Uncommitted
    // buffer (≤ ~2 s of watcher heartbeats) is lost only in that pathological case.
    let _ = tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || writer_handle.join()),
    )
    .await;
    println!("agent stopped");
}

/// Auto device id: reuse the persisted one, else generate + persist.
async fn resolve_auto_device_id(db: &Db) -> Result<String, String> {
    if let Some(existing) = db.get_meta("device_id")? {
        if !existing.trim().is_empty() {
            return Ok(existing);
        }
    }
    let id = generate_device_id();
    db.set_meta("device_id", &id).await?;
    Ok(id)
}

/// Random stable device id: `dev-<32 hex chars>`.
fn generate_device_id() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        // Extremely unlikely fallback: time + pid entropy.
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        bytes[..8].copy_from_slice(&nanos.to_le_bytes());
        bytes[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    }
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("dev-{hex}")
}

/// Hourly purge of the local cache ring (7 days). First pass runs immediately,
/// so startup also catches up. The forward queue is NEVER purged — offline
/// events must survive until relayed. Sleeps in 5 s slices so the shutdown flag
/// is noticed quickly (the task holds a Db clone; it must exit for the writer
/// thread to disconnect during graceful shutdown).
async fn retention_loop(db: Db, shutdown: Arc<AtomicBool>) {
    const SLICE: Duration = Duration::from_secs(5);
    const HOUR: Duration = Duration::from_secs(3600);

    loop {
        // Purge now (first iteration = startup catch-up).
        let cutoff = win32::now_ms() - CACHE_RING_DAYS * DAY_MS;
        db.purge_fire_forget(cutoff);

        // Sleep one hour in slices, waking early on shutdown.
        let mut slept = Duration::ZERO;
        while slept < HOUR {
            if shutdown.load(Ordering::Relaxed) {
                return;
            }
            tokio::time::sleep(SLICE).await;
            slept += SLICE;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn device_id_persists_across_reopen() {
        let path = std::env::temp_dir().join(format!(
            "activity-timer-agent-main-test-{}-{}.db",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
        ));
        let _ = std::fs::remove_file(&path);

        // First "run": generate + persist.
        let (db1, handle1) = Db::open(&path).expect("open db 1");
        let id1 = resolve_auto_device_id(&db1).await.unwrap();
        assert!(id1.starts_with("dev-"));
        drop(db1);
        let _ = handle1.join();

        // Second "run" on the same file: the persisted id is reused, not regenerated.
        let (db2, handle2) = Db::open(&path).expect("open db 2");
        let id2 = resolve_auto_device_id(&db2).await.unwrap();
        assert_eq!(id1, id2);
        drop(db2);
        let _ = handle2.join();

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(format!("{}-wal", path.display()));
        let _ = std::fs::remove_file(format!("{}-shm", path.display()));
    }

    #[test]
    fn device_id_format_and_uniqueness() {
        let a = generate_device_id();
        let b = generate_device_id();
        assert!(a.starts_with("dev-"));
        assert_eq!(a.len(), 4 + 32);
        assert_ne!(a, b);
        assert!(a.chars().skip(4).all(|c| c.is_ascii_hexdigit()));
    }
}