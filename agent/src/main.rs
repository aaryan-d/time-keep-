//! Activity Timer — local agent binary (plan.md v2 §3.2/§6).
//!
//! Ports the v1 watchers (window + idle), keeps a small local SQLite cache so
//! `/current` and `/summary` answer instantly, queues every event for relay to
//! the main server (offline-safe, exponential backoff), serves the v1-shaped
//! endpoints extensions already speak on 127.0.0.1, and honors server-side pause.

// §17.5: GUI subsystem — double-clicking / autostarting the exe must NOT open a
// console window; it runs hidden in the background (tray icon is the UI).
#![windows_subsystem = "windows"]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use activity_timer_agent::api;
use activity_timer_agent::autostart;
use activity_timer_agent::config::{self, RuntimeFlags, SharedConfig};
use activity_timer_agent::db::Db;
use activity_timer_agent::extension;
use activity_timer_agent::metrics;
use activity_timer_agent::relay::{self, Sink};
use activity_timer_agent::setup;
use activity_timer_agent::tray;
use activity_timer_agent::watchers;
use activity_timer_agent::win32;

/// Local cache ring length (plan §3.2: recent events only).
const CACHE_RING_DAYS: i64 = 7;
const DAY_MS: i64 = 86_400_000;

/// Fatal startup error (§20.2 A12): in GUI launches (windows subsystem, no
/// console) stderr is silenced to NUL, so `eprintln!` alone would hide the
/// failure — show it in a MessageBox instead (a double-clicked agent that can't
/// start otherwise looks like "nothing happened"). Terminal launches keep normal
/// stderr output and skip the dialog. Never returns.
fn fatal_startup_error(msg: &str) -> ! {
    eprintln!("{msg}");
    unsafe {
        use windows_sys::Win32::System::Console::GetConsoleWindow;
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        if GetConsoleWindow() == std::ptr::null_mut() {
            let text = wide(msg);
            let caption = wide("Activity Timer");
            MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONERROR);
        }
    }
    std::process::exit(1);
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// GUI subsystem (§17.5): when launched WITHOUT a console (double-click /
/// autostart), the stdio handles are invalid and `println!`/`eprintln!` would
/// panic on write failure. Point both at NUL so logging becomes a silent no-op.
/// When launched from a terminal, the console is inherited — output stays visible.
fn silence_stdio_without_console() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING};
    use windows_sys::Win32::System::Console::{GetConsoleWindow, SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};

    unsafe {
        if GetConsoleWindow() != std::ptr::null_mut() {
            return; // console attached (terminal launch) — keep normal output
        }
        let name: Vec<u16> = "NUL\0".encode_utf16().collect();
        const GENERIC_WRITE: u32 = 0x4000_0000;
        let nul = CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, std::ptr::null(), OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, std::ptr::null_mut());
        if nul == INVALID_HANDLE_VALUE {
            return; // best-effort: headless logging stays broken but the agent runs
        }
        SetStdHandle(STD_OUTPUT_HANDLE, nul);
        SetStdHandle(STD_ERROR_HANDLE, nul);
        // SetStdHandle stores the RAW handle — it does NOT duplicate it (verified:
        // GetStdHandle returns the very same value afterwards). So the NUL handle
        // must stay open for the process lifetime; closing it here would leave
        // invalid handles in the std table and every print would fail. One leaked
        // handle per run is trivial — the OS reclaims it at exit.
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    silence_stdio_without_console();

    let args = match config::parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    // §17.5 autostart management: idempotent HKCU Run registration / removal,
    // then exit (no agent run). Also invoked automatically on a successful
    // setup-page save (api.rs → SetupState.autostart).
    if args.register_autostart {
        match autostart::register() {
            Ok(()) => {
                println!("autostart registered: HKCU\\{} → {}", autostart::RUN_SUBKEY, autostart::VALUE_NAME);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("autostart registration failed: {e}");
                std::process::exit(1);
            }
        }
    }
    if args.remove_autostart {
        match autostart::remove() {
            Ok(true) => println!("autostart removed (HKCU\\{} → {})", autostart::RUN_SUBKEY, autostart::VALUE_NAME),
            Ok(false) => println!("autostart was not registered — nothing to remove"),
            Err(e) => {
                eprintln!("autostart removal failed: {e}");
                std::process::exit(1);
            }
        }
        std::process::exit(0);
    }

    let (cfg, config_dir) = config::resolve(&args);

    // §17.1 setup-mode trigger: NO agent.toml anywhere AND no resolved API key.
    // CLI > file > defaults precedence is untouched — a config file or an
    // --api-key flag keeps the agent running exactly as before; setup mode only
    // replaces the old "NO api_key configured — relay disabled" dead-end.
    let setup_mode = config::find_config_file().is_none() && cfg.api_key.is_empty();

    // Hot-swappable config (§17.2): the relay + pause poller snapshot it each
    // cycle; the setup page swaps in the saved config without a restart. The
    // watchers keep the startup Arc (cadence keys are read once at spawn).
    let shared_cfg = SharedConfig::new(cfg.clone());
    let cfg = Arc::new(cfg);

    // Data dir: --data-dir flag → <config dir>/db → <exe dir>/db. §21.7: an
    // unwritable location (e.g. a Program Files install running unelevated —
    // the "broken after reboot" failure, where the DB writer could not commit
    // and every event was silently dropped while /health still looked alive)
    // falls back to the per-user %LOCALAPPDATA%\ActivityTimer\db so events are
    // NEVER lost. If neither location is writable, fail loudly (a MessageBox in
    // GUI mode) instead of running blind.
    let requested_data_dir = match args.data_dir {
        Some(dir) => dir,
        None => config::default_data_dir(config_dir.as_deref()),
    };
    let fallback_data_dir = config::fallback_data_dir();
    let data_dir = match config::resolve_writable_data_dir(&requested_data_dir, fallback_data_dir.as_deref()) {
        Some(dir) => dir,
        None => fatal_startup_error(&format!(
            "no writable data directory: {} is not writable{} — move the agent (exe + config) to a writable folder such as per-user AppData",
            requested_data_dir.display(),
            fallback_data_dir
                .as_ref()
                .map(|f| format!(" and fallback {} is not writable", f.display()))
                .unwrap_or_default()
        )),
    };
    let fell_back = data_dir != requested_data_dir;
    if fell_back {
        println!(
            "[data-dir] {} is not writable — using {} instead (events are preserved there)",
            requested_data_dir.display(),
            data_dir.display()
        );
    }
    let db_path = data_dir.join("agent.db");

    let (db, writer_handle) = match Db::open(&db_path) {
        Ok(pair) => pair,
        Err(e) => fatal_startup_error(&format!("failed to open database {}: {e}", db_path.display())),
    };

    // §21.7: the data dir fell back → import the legacy DB (meta/device_id,
    // forward queue, cache ring) from the unwritable location so nothing is
    // lost and the startup gap reconciliation below sees the imported history.
    // Best-effort: a failure here just means starting with a fresh database.
    if fell_back {
        let legacy_db = requested_data_dir.join("agent.db");
        match db.import_legacy_data(&legacy_db).await {
            Ok(stats) => println!(
                "[data-dir] imported legacy data from {}: {} meta / {} queued / {} cached events",
                legacy_db.display(),
                stats.meta,
                stats.queued,
                stats.events
            ),
            Err(e) => eprintln!("[data-dir] legacy import skipped ({e}) — starting with a fresh database"),
        }
    }

    // device_id: explicit from config, or auto-generated once + persisted.
    let device_id = match cfg.device_id.clone() {
        Some(id) => id,
        None => match resolve_auto_device_id(&db).await {
            Ok(id) => id,
            Err(e) => fatal_startup_error(&format!("device_id resolution failed: {e}")),
        },
    };
    let hostname = win32::computer_name();
    let os = win32::os_label();
    // Local clock info: shipped with every ingest batch so the server buckets
    // days by THIS machine's timezone (user requirement — device's own clock).
    let (tz_offset_min, tz_name) = win32::local_tz();

    let runtime = Arc::new(RuntimeFlags::new());

    // §18 reporting flag: restore extension_seen from db meta so /health keeps
    // reporting it across restarts once the extension has EVER posted a web
    // event (browser-app suppression in the window watcher is unconditional —
    // this flag gates nothing). The meta is already persisted — flipping the
    // in-memory value here never re-writes it.
    if db.get_meta(extension::SEEN_META_KEY).ok().flatten().as_deref() == Some("1") {
        runtime.note_extension_seen();
    }

    // Emit path shared by watchers + local ingest endpoint; pings the relay.
    // The setup handler keeps a clone so saving a key wakes the relay at once.
    let (notify_tx, notify_rx) = mpsc::channel(1);
    let setup_notify_tx = notify_tx.clone();
    let sink = Sink::new(db.clone(), notify_tx, runtime.clone());

    // §21.2: reconcile an off→on gap BEFORE the watchers start. If the PC was off
    // (or absent) longer than the idle threshold since the last recorded event,
    // close any open segment at the gap start (it never spans the off period) and
    // record the gap as IDLE, so the server never shows a stale multi-hour app or
    // an unaccounted gap. The idle watcher seeds from these cached events right
    // after (its `prior` clamp lands at the gap-idle end → no double-count).
    if let Some(gap) = watchers::idle::reconcile_startup_gap(&sink, &cfg).await {
        println!(
            "[startup] off→on gap of {}s recorded as idle",
            (gap.end_ms - gap.start_ms) / 1000
        );
    }

    // Watchers (§16 rework): event-driven window capture (WinEventHook thread +
    // debounced worker + slow safety poll; 1 s polling fallback if hooks fail) and
    // adaptive-cadence idle detection. Both silent while paused or session-suspended;
    // both exit promptly on shutdown so main can close the DB.
    let shutdown_flag = Arc::new(AtomicBool::new(false));
    // §21: system-shutdown signal. The WinEvent hook thread sends on it when the OS
    // delivers WM_ENDSESSION (shutdown / logoff / power-off), waking this select so
    // the graceful-shutdown path below closes the open segments (exact durations)
    // and flushes the queue BEFORE the process is terminated. A keepalive sender is
    // held for the agent's lifetime so the receiver never spuriously closes — a dead
    // hook thread must NOT trigger a shutdown (that path falls back to polling, A10).
    let (sys_shutdown_tx, mut sys_shutdown_rx) = mpsc::channel(1);
    let _sys_shutdown_keepalive = sys_shutdown_tx.clone();
    let (window_handle, window_hook) = watchers::window::spawn(sink.clone(), runtime.clone(), cfg.clone(), shutdown_flag.clone(), sys_shutdown_tx);
    let (idle_stop_tx, idle_stop_rx) = mpsc::channel(1);
    let idle_handle = watchers::idle::spawn(sink.clone(), runtime.clone(), cfg.clone(), shutdown_flag.clone(), idle_stop_rx);

    // E4 self-measurement sampler: 60 s deltas of GetProcessTimes + wakeup-proxy
    // counters → /health cpu_ms_last_min / wakeups_last_min.
    let _stats_handle = tokio::spawn(metrics::sampler_loop());

    // Relay + pause poller + retention purge of the local ring. Both hold the
    // SharedConfig so a setup save (§17.2) applies in-process — no restart.
    let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
    let relay_handle: JoinHandle<()> = relay::spawn_relay(
        db.clone(),
        shared_cfg.clone(),
        device_id.clone(),
        hostname.clone(),
        os.clone(),
        tz_offset_min,
        tz_name.clone(),
        runtime.clone(),
        sink.clone(),
        notify_rx,
        shutdown_rx,
    );
    let _pause_handle = relay::spawn_pause_poller(shared_cfg.clone(), runtime.clone());
    let retention_handle = tokio::spawn(retention_loop(db.clone(), shutdown_flag.clone()));

    // First-run setup state (§17): agent.toml goes next to the exe; the notify
    // ping makes a freshly saved key start relaying immediately.
    let setup_state = setup::SetupState {
        shared_cfg: shared_cfg.clone(),
        done: Arc::new(AtomicBool::new(!setup_mode)),
        hostname: hostname.clone(),
        nonce: setup::generate_nonce(), // per-run CSRF nonce (§20.2 A6)
        limiter: setup::RateLimiter::new(setup::SETUP_RATE_LIMIT, setup::SETUP_RATE_WINDOW),
        config_path: setup::agent_toml_path(),
        notify: Some(setup_notify_tx),
        autostart: true, // real agent: register HKCU Run on a successful save (§17.5)
    };

    // Local HTTP server for extensions + health (loopback only).
    let state = api::AppState {
        db: db.clone(),
        sink,
        runtime: runtime.clone(),
        device_id: device_id.clone(),
        hostname: hostname.clone(),
        os: os.clone(),
        local_port: cfg.local_port,
        tz_offset_min,
        tz_name: tz_name.clone(),
        setup: setup_state,
    };
    let app = api::router(state);

    // Loopback-bound only (plan §3.2): never expose the agent externally.
    // A12: bind BEFORE spawning the tray — a failed bind must not leave a ghost
    // tray icon behind (the process exits without removing it).
    let addr = SocketAddr::from(([127, 0, 0, 1], cfg.local_port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => fatal_startup_error(&format!("failed to bind 127.0.0.1:{}: {e}", cfg.local_port)),
    };

    // System tray (§17): hidden message window on its own thread (zero idle
    // cost — it blocks in GetMessageW). Quit feeds the same graceful-shutdown
    // path as Ctrl+C; Pause/Resume toggles the sticky local pause flag.
    let (quit_tx, mut quit_rx) = mpsc::channel(1);
    let tray_handle = tray::spawn(cfg.local_port, runtime.clone(), quit_tx);

    println!("Activity Timer agent v{} listening on http://{addr}", api::VERSION);
    println!("  data dir  : {}", db_path.display());
    if setup_mode {
        // §17.5 double-click experience: print the URL AND open the browser.
        let setup_url = format!("http://127.0.0.1:{}/setup", cfg.local_port);
        println!("  SETUP MODE  : no agent.toml found and no API key — open {setup_url}");
        println!("               to connect this PC (agent.toml + db/ will live next to the exe)");
        setup::open_browser(&setup_url);
    } else if cfg.api_key.is_empty() {
        println!("  server    : {} — NO api_key configured (local cache only, relay disabled)", cfg.server_base());
        println!(
            "               open http://127.0.0.1:{}/setup to connect this PC",
            cfg.local_port
        );
    } else {
        println!("  server    : {} (relay enabled)", cfg.server_base());
    }
    println!("  device    : {device_id} ({hostname}, {os}, {} — {tz_name})", win32::tz_offset_label(tz_offset_min));

    if let Err(e) = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            // Ctrl+C (terminal launch), the tray's Quit item (hidden launch), OR a
            // system shutdown/logoff/power-off (§21: the hook thread signals
            // WM_ENDSESSION on this channel). Any of them runs the graceful-shutdown
            // path below — closing open segments + flushing before the DB closes.
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = quit_rx.recv() => {}
                _ = sys_shutdown_rx.recv() => {}
            }
        })
        .await
    {
        fatal_startup_error(&format!("agent server error: {e}")); // A12: visible in GUI mode too
    }

    // Graceful shutdown: stop watchers, one final best-effort relay flush, then
    // close the DB (writer thread drains its buffer and exits).
    println!("shutting down…");
    // Remove the tray icon (no-op if Quit already ended the tray thread).
    if let Some(handle) = &tray_handle {
        handle.stop();
    }
    shutdown_flag.store(true, Ordering::Relaxed);
    // Wake the hook thread so it unhooks + exits; that drops the channel sender
    // and the window task finishes promptly (event-driven mode has no tick to check).
    window_hook.request_shutdown();
    // Wake the idle watcher immediately (its adaptive wait can be up to ~30 s).
    let _ = idle_stop_tx.send(()).await;
    let _ = shutdown_tx.send(()).await;
    let _ = tokio::time::timeout(Duration::from_secs(15), relay_handle).await;
    // Watchers exit within one debounce slice / stop signal (≤ ~1 s); retention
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
    // buffer (≤ ~2 s of watcher emits) is lost only in that pathological case.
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