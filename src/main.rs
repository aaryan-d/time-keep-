//! time-tracker — local-first activity tracker (Phase A core backend).
//!
//! Single binary: Win32 watchers (window + idle) → SQLite (WAL, batched) →
//! axum REST API on 127.0.0.1:5600 + embedded dashboard UI.

use std::path::PathBuf;
use std::sync::Arc;

use crate::api::{router, AppState};
use crate::config::{KEY_IDLE_THRESHOLD_SECS, KEY_RETENTION_DAYS};
use crate::db::Db;

mod api;
mod config;
mod db;
mod names;
mod retention;
mod watchers;
mod win32;

struct Args {
    port: u16,
    data_dir: PathBuf,
    retention_days: Option<u64>,
    idle_threshold_secs: Option<u64>,
}

const USAGE: &str = "\
time-tracker — local activity tracker

Usage: time-tracker [OPTIONS]

Options:
  --port <PORT>              HTTP port to bind on 127.0.0.1 (default 5600)
  --data-dir <DIR>           Directory for events.db (default ./data)
  --retention-days <N>       Auto-purge events older than N days (default 90, min 1)
  --idle-threshold <SECS>    Idle (AFK) threshold in seconds, 60-600 (default 180)
  -h, --help                 Print this help
";

fn main() {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };

    // Single-worker tokio runtime (local service; keeps footprint small).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("failed to build tokio runtime");

    rt.block_on(async move {
        if let Err(e) = run(args).await {
            eprintln!("fatal: {e}");
            std::process::exit(1);
        }
    });
}

async fn run(args: Args) -> Result<(), String> {
    // --- Storage ---------------------------------------------------------
    let db_path = args.data_dir.join("events.db");
    let (db, writer_handle) = Db::open(&db_path).map_err(|e| format!("open {}: {e}", db_path.display()))?;
    eprintln!("[main] storage: {}", db_path.display());

    // --- Config (DB-persisted, CLI overrides) -----------------------------
    let config = db.load_config()?;
    if let Some(days) = args.retention_days {
        if days < 1 {
            return Err("--retention-days must be >= 1".into());
        }
        config.set_retention_days(days);
        db.set_config_value(KEY_RETENTION_DAYS, &days.to_string()).await?;
    }
    if let Some(secs) = args.idle_threshold_secs {
        if !(config::IDLE_THRESHOLD_MIN_SECS..=config::IDLE_THRESHOLD_MAX_SECS).contains(&secs) {
            return Err("--idle-threshold must be between 60 and 600 seconds".into());
        }
        config.set_idle_threshold_secs(secs);
        db.set_config_value(KEY_IDLE_THRESHOLD_SECS, &secs.to_string()).await?;
    }
    let config = Arc::new(config);
    eprintln!(
        "[main] config: retention_days={} idle_threshold_secs={} paused={}",
        config.retention_days(),
        config.idle_threshold_secs(),
        config.paused()
    );

    // --- Watchers + retention job -----------------------------------------
    let window_handle = watchers::window::spawn(db.clone(), config.clone());
    let idle_handle = watchers::idle::spawn(db.clone(), config.clone());
    let retention_handle = retention::spawn(db.clone(), config.clone());

    // --- HTTP server -------------------------------------------------------
    let addr = format!("127.0.0.1:{}", args.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("bind {addr}: {e} (is another instance running?)"))?;
    eprintln!("[main] listening on http://{addr}");

    // Keep `db` in scope so it can be dropped last during shutdown.
    let state = AppState { db: db.clone(), config, port: args.port };
    let server = axum::serve(listener, router(state));

    // Run until Ctrl+C (graceful) or a server error. select! drops the losing
    // future, so on Ctrl+C the listener + in-flight requests are torn down here.
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            eprintln!("[main] could not listen for Ctrl+C: {e}");
        }
    };

    let result = tokio::select! {
        res = server => res.map_err(|e| format!("server error: {e}")),
        _ = ctrl_c => {
            eprintln!("[main] Ctrl+C received — shutting down gracefully");
            Ok(())
        }
    };

    // Stop the background tasks; awaiting them guarantees their `Db` clones drop.
    window_handle.abort();
    idle_handle.abort();
    retention_handle.abort();
    let _ = tokio::join!(window_handle, idle_handle, retention_handle);

    // Drop our own handle → writer channel disconnects → the writer flushes any
    // buffered batch in one transaction and exits. Join it so SQLite closes cleanly.
    drop(db);
    let _ = tokio::task::spawn_blocking(move || writer_handle.join()).await;
    eprintln!("[main] storage flushed — shut down cleanly");

    result
}

/// Manual CLI parsing (no clap — keep deps minimal).
fn parse_args<I: Iterator<Item = String>>(mut args: I) -> Result<Args, String> {
    let mut port: u16 = 5600;
    let mut data_dir = PathBuf::from("./data");
    let mut retention_days: Option<u64> = None;
    let mut idle_threshold_secs: Option<u64> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0);
            }
            "--port" => {
                port = next_value(&mut args, "--port")?.parse().map_err(|_| "invalid --port value")?;
            }
            "--data-dir" => {
                data_dir = PathBuf::from(next_value(&mut args, "--data-dir")?);
            }
            "--retention-days" => {
                retention_days = Some(
                    next_value(&mut args, "--retention-days")?.parse().map_err(|_| "invalid --retention-days value")?,
                );
            }
            "--idle-threshold" => {
                idle_threshold_secs = Some(
                    next_value(&mut args, "--idle-threshold")?.parse().map_err(|_| "invalid --idle-threshold value")?,
                );
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }

    Ok(Args { port, data_dir, retention_days, idle_threshold_secs })
}

fn next_value<I: Iterator<Item = String>>(args: &mut I, name: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{name} requires a value"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args, String> {
        parse_args(list.iter().map(|s| s.to_string()))
    }

    #[test]
    fn defaults() {
        let a = args(&[]).unwrap();
        assert_eq!(a.port, 5600);
        assert_eq!(a.data_dir, PathBuf::from("./data"));
        assert_eq!(a.retention_days, None);
        assert_eq!(a.idle_threshold_secs, None);
    }

    #[test]
    fn parses_all_flags() {
        let a = args(&["--port", "6000", "--data-dir", "C:\\tmp\\tt", "--retention-days", "30", "--idle-threshold", "120"]).unwrap();
        assert_eq!(a.port, 6000);
        assert_eq!(a.data_dir, PathBuf::from("C:\\tmp\\tt"));
        assert_eq!(a.retention_days, Some(30));
        assert_eq!(a.idle_threshold_secs, Some(120));
    }

    #[test]
    fn rejects_unknown_and_bad_values() {
        assert!(args(&["--nope"]).is_err());
        assert!(args(&["--port", "abc"]).is_err());
        assert!(args(&["--port"]).is_err()); // missing value
    }
}