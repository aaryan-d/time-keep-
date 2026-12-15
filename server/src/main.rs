//! Activity Timer — main server binary (plan.md v2 §3.1/§10 Phase 1).
//!
//! Binds 0.0.0.0:5600 by default; bootstraps the admin user on first run;
//! runs the nightly per-user retention purge; serves the embedded web UI at
//! `/` and the full §5 REST API under `/api/v2/*`.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use activity_timer_server::api;
use activity_timer_server::auth;
use activity_timer_server::db::Db;
use activity_timer_server::error::AppError;
use activity_timer_server::state::AppState;
use activity_timer_server::timeutil;
use activity_timer_server::VERSION;

struct Args {
    host: String,
    port: u16,
    data_dir: PathBuf,
    admin_user: Option<String>,
    admin_password: Option<String>,
}

fn usage() -> &'static str {
    "activity-timer-server [options]\n\
     --host <addr>            bind address (default 0.0.0.0)\n\
     --port <port>            bind port (default 5600)\n\
     --data-dir <dir>         SQLite data directory (default ./data → server.db)\n\
     --admin-user <name>      bootstrap admin username (or env ACTIVITY_ADMIN_USER)\n\
     --admin-password <pass>  bootstrap admin password (or env ACTIVITY_ADMIN_PASS)\n\
     -h, --help               show this help"
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        host: "0.0.0.0".to_string(),
        port: 5600,
        data_dir: PathBuf::from("data"),
        admin_user: None,
        admin_password: None,
    };

    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--host" => {
                args.host = next_value(&raw, &mut i, "--host")?;
            }
            "--port" => {
                let v = next_value(&raw, &mut i, "--port")?;
                args.port = v.parse::<u16>().map_err(|_| format!("--port must be a number, got '{v}'"))?;
            }
            "--data-dir" => {
                args.data_dir = PathBuf::from(next_value(&raw, &mut i, "--data-dir")?);
            }
            "--admin-user" => {
                args.admin_user = Some(next_value(&raw, &mut i, "--admin-user")?);
            }
            "--admin-password" => {
                args.admin_password = Some(next_value(&raw, &mut i, "--admin-password")?);
            }
            "-h" | "--help" => {
                println!("{}", usage());
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument '{other}'\n\n{}", usage())),
        }
        i += 1;
    }
    Ok(args)
}

fn next_value(raw: &[String], i: &mut usize, flag: &str) -> Result<String, String> {
    if *i + 1 >= raw.len() {
        return Err(format!("{flag} requires a value"));
    }
    *i += 1;
    Ok(raw[*i].clone())
}

/// Bootstrap the admin account on first run (§3.1). Priority: CLI flag → env →
/// default admin/admin (with a prominent warning when defaults are used).
async fn bootstrap_admin(db: &Db, args: &Args) -> Result<(), AppError> {
    if db.count_users()? > 0 {
        return Ok(());
    }

    let env_user = std::env::var("ACTIVITY_ADMIN_USER").ok().filter(|s| !s.trim().is_empty());
    let env_pass = std::env::var("ACTIVITY_ADMIN_PASS").ok().filter(|s| !s.is_empty());

    let username = args.admin_user.clone().or(env_user).unwrap_or_else(|| "admin".to_string());
    let password_used_default = args.admin_password.is_none() && env_pass.is_none();
    let password = args
        .admin_password
        .clone()
        .or(env_pass)
        .unwrap_or_else(|| "admin".to_string());

    let hash = auth::hash_password(&password)?;
    let id = db.create_user(&username, &hash, "admin").await?;

    println!("[bootstrap] admin user '{username}' created (id {id})");
    if password_used_default {
        eprintln!("============================================================");
        eprintln!("  WARNING: using DEFAULT credentials  {username} / admin");
        eprintln!("  Change the admin password immediately, or restart with");
        eprintln!("  --admin-user / --admin-password (or ACTIVITY_ADMIN_USER /");
        eprintln!("  ACTIVITY_ADMIN_PASS) and a fresh data directory.");
        eprintln!("============================================================");
    }
    Ok(())
}

/// Nightly retention purge: per-user `retention_days` (default 90), run at
/// startup (catch-up) and then every local night (§3.1).
async fn retention_loop(db: Db) {
    loop {
        match db.retention_list() {
            Ok(users) => {
                let now = timeutil::now_ms();
                for (user_id, days) in users {
                    let days = days.max(1);
                    let before = now - days * timeutil::DAY_MS;
                    match db.purge_user(user_id, before).await {
                        Ok(0) => {}
                        Ok(n) => println!("[retention] user {user_id}: purged {n} events older than {days} days"),
                        Err(e) => eprintln!("[retention] user {user_id}: purge failed: {e}"),
                    }
                }
            }
            Err(e) => eprintln!("[retention] could not list users: {e}"),
        }

        // Sleep until the next local midnight.
        let now = timeutil::now_ms();
        let offset = timeutil::local_offset_ms();
        let next_midnight = timeutil::day_start_ms(now, offset, 0) + timeutil::DAY_MS;
        let sleep_ms = (next_midnight - now).max(1_000);
        tokio::time::sleep(Duration::from_millis(sleep_ms as u64)).await;
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    let db_path = args.data_dir.join("server.db");
    let db = match Db::open(&db_path) {
        Ok(db) => db,
        Err(e) => {
            // `e` is an actionable message from db.rs (path + dir exists +
            // writable diagnostics), not a raw SQLite string.
            eprintln!("failed to open database {}:", db_path.display());
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    if let Err(e) = bootstrap_admin(&db, &args).await {
        eprintln!("admin bootstrap failed: {e}");
        std::process::exit(1);
    }

    // Out-of-the-box categorization catch-up: users created before default
    // presets existed get seeded once (gated per user — anyone who already has
    // rules, or was seeded before, is left untouched; user edits never clobbered).
    match db.list_users() {
        Ok(users) => {
            for u in &users {
                match db.seed_default_categories(u.id).await {
                    Ok(0) => {}
                    Ok(n) => println!("[presets] seeded {n} default category rules for user {}", u.id),
                    Err(e) => eprintln!("[presets] seeding failed for user {}: {e}", u.id),
                }
            }
        }
        Err(e) => eprintln!("[presets] could not list users for seeding: {e}"),
    }

    let state = AppState::new(db.clone(), args.port);
    tokio::spawn(retention_loop(db));

    let app = api::build_app(state);

    let addr: SocketAddr = match format!("{}:{}", args.host, args.port).parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("invalid bind address '{}:{}': {e}", args.host, args.port);
            std::process::exit(1);
        }
    };

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("failed to bind {addr}: {e}");
            std::process::exit(1);
        }
    };

    println!("Activity Timer server v{VERSION} listening on http://{addr}");
    println!("  data dir : {}", args.data_dir.display());
    println!("  API base : /api/v2   (health: /api/v2/health, web UI: /)");

    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
        println!("shutting down…");
    })
    .await
    {
        eprintln!("server error: {e}");
        std::process::exit(1);
    }
}