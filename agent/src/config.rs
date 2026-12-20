//! Agent configuration: `agent.toml` (gitignored) + CLI flag overrides, plus
//! the small shared runtime state (paused / server-reachable flags).
//!
//! Precedence: CLI flag > agent.toml > built-in default. The config file is
//! searched in the CWD, then next to the executable, then two levels up from
//! it (so a binary at `agent/target/release/` finds `agent/agent.toml`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

pub const DEFAULT_SERVER_HOST: &str = "127.0.0.1";
pub const DEFAULT_SERVER_PORT: u16 = 5600;
pub const DEFAULT_LOCAL_PORT: u16 = 5600;
pub const DEFAULT_IDLE_THRESHOLD_SECS: u64 = 180;
pub const IDLE_THRESHOLD_MIN_SECS: u64 = 60;
pub const IDLE_THRESHOLD_MAX_SECS: u64 = 600;

// §16.3 adaptive idle cadence + §16.2 window safety poll (plan defaults).
pub const DEFAULT_IDLE_POLL_ACTIVE_SECS: u64 = 2;
pub const DEFAULT_IDLE_POLL_IDLE_SECS: u64 = 30;
pub const DEFAULT_SAFETY_POLL_SECS: u64 = 20;

/// Clamp helper shared by CLI parsing and config loading.
pub fn clamp_idle_threshold(secs: u64) -> u64 {
    secs.clamp(IDLE_THRESHOLD_MIN_SECS, IDLE_THRESHOLD_MAX_SECS)
}

/// Clamp the poll-cadence keys to sane ranges (bad values can't wedge the loops).
pub fn clamp_poll_active_secs(secs: u64) -> u64 {
    secs.clamp(1, 60)
}
pub fn clamp_poll_idle_secs(secs: u64) -> u64 {
    secs.clamp(5, 300)
}
pub fn clamp_safety_poll_secs(secs: u64) -> u64 {
    secs.clamp(5, 120)
}

// ---------------------------------------------------------------------------
// agent.toml
// ---------------------------------------------------------------------------

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct FileConfig {
    pub server_host: Option<String>,
    pub server_port: Option<u16>,
    pub api_key: Option<String>,
    /// "auto" (default) or an explicit stable device id.
    pub device_id: Option<String>,
    pub local_port: Option<u16>,
    pub idle_threshold_secs: Option<u64>,
    /// §16.3 adaptive idle cadence + §16.2 window safety poll.
    pub idle_poll_active_secs: Option<u64>,
    pub idle_poll_idle_secs: Option<u64>,
    pub safety_poll_secs: Option<u64>,
}

/// Fully resolved configuration (CLI flags already applied).
#[derive(Debug)]
pub struct Config {
    pub server_host: String,
    pub server_port: u16,
    pub api_key: String,
    /// None = auto-generate + persist in agent.db.
    pub device_id: Option<String>,
    pub local_port: u16,
    /// Idle threshold in seconds. The AtomicU64 mirrors v1's runtime-writable config
    /// (PUT /api/v1/config) — but the agent has NO such route (§13 gap, §20.2 A16):
    /// nothing stores into this after construction, so it is effectively fixed at
    /// startup. A setup save swaps the whole Config for relay/poller consumers; the
    /// watchers keep their startup Arc. Kept as-is for a future hot-reload writer.
    pub idle_threshold_secs: AtomicU64,
    /// Poll cadences (seconds) — read once at watcher spawn; not hot-reloaded.
    pub idle_poll_active_secs: u64,
    pub idle_poll_idle_secs: u64,
    pub safety_poll_secs: u64,
}

impl Clone for Config {
    fn clone(&self) -> Self {
        Self {
            server_host: self.server_host.clone(),
            server_port: self.server_port,
            api_key: self.api_key.clone(),
            device_id: self.device_id.clone(),
            local_port: self.local_port,
            idle_threshold_secs: AtomicU64::new(self.idle_threshold_secs.load(Ordering::Relaxed)),
            idle_poll_active_secs: self.idle_poll_active_secs,
            idle_poll_idle_secs: self.idle_poll_idle_secs,
            safety_poll_secs: self.safety_poll_secs,
        }
    }
}

impl Config {
    pub fn idle_threshold_secs(&self) -> u64 {
        self.idle_threshold_secs.load(Ordering::Relaxed)
    }

    /// Base URL of the main server (no trailing slash).
    pub fn server_base(&self) -> String {
        format!("http://{}:{}", self.server_host, self.server_port)
    }
}

// ---------------------------------------------------------------------------
// Hot-swappable config (plan §17.2 — setup page applies its result in-process)
// ---------------------------------------------------------------------------

/// Holder for a hot-swappable [`Config`]. Long-running tasks (relay, pause
/// poller) hold a `SharedConfig` and take a cheap snapshot (`get`) each cycle;
/// the setup handler replaces the whole config with `swap()` after saving
/// agent.toml — no restart needed ("Arc swap" in §17.2). Poison-tolerant: the
/// critical sections are trivial assignments, so a poisoned lock still yields
/// the last good value instead of panicking.
#[derive(Clone)]
pub struct SharedConfig {
    inner: Arc<std::sync::RwLock<Arc<Config>>>,
}

impl SharedConfig {
    pub fn new(cfg: Config) -> Self {
        Self { inner: Arc::new(std::sync::RwLock::new(Arc::new(cfg))) }
    }

    /// Snapshot of the current config — what the relay, pause poller and the
    /// status page see. One read-lock + Arc clone; never blocks meaningfully.
    pub fn get(&self) -> Arc<Config> {
        let guard = match self.inner.read() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        guard.clone()
    }

    /// Replace the config in-process (setup save). Tasks pick it up on their
    /// next cycle; watcher cadence keys stay as spawned (restart = safe default
    /// for those, §17.2).
    pub fn swap(&self, cfg: Config) {
        let mut guard = match self.inner.write() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        *guard = Arc::new(cfg);
    }
}

/// Build a config with the plan defaults — used by tests and by the setup
/// handler when nothing has been configured yet.
#[cfg(test)]
pub(crate) fn unit_test_config() -> Config {
    Config {
        server_host: DEFAULT_SERVER_HOST.to_string(),
        server_port: DEFAULT_SERVER_PORT,
        api_key: String::new(),
        device_id: None,
        local_port: DEFAULT_LOCAL_PORT,
        idle_threshold_secs: AtomicU64::new(DEFAULT_IDLE_THRESHOLD_SECS),
        idle_poll_active_secs: DEFAULT_IDLE_POLL_ACTIVE_SECS,
        idle_poll_idle_secs: DEFAULT_IDLE_POLL_IDLE_SECS,
        safety_poll_secs: DEFAULT_SAFETY_POLL_SECS,
    }
}

// ---------------------------------------------------------------------------
// CLI arguments
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct Args {
    pub server_host: Option<String>,
    pub server_port: Option<u16>,
    pub api_key: Option<String>,
    pub local_port: Option<u16>,
    pub data_dir: Option<PathBuf>,
    pub idle_threshold: Option<u64>,
    /// Register HKCU Run autostart and exit (§17.5).
    pub register_autostart: bool,
    /// Remove the HKCU Run autostart entry and exit (§17.5).
    pub remove_autostart: bool,
}

pub fn usage() -> &'static str {
    "activity-timer-agent [options]\n\
     --server-host <host>       main server host (default 127.0.0.1)\n\
     --server-port <port>       main server port (default 5600)\n\
     --api-key <key>            per-user API key from the server UI\n\
     --local-port <port>        local agent HTTP port (default 5600)\n\
     --data-dir <dir>           SQLite data directory (default <config dir>/db → agent.db)\n\
     --idle-threshold <secs>    idle threshold in seconds, 60-600 (default 180)\n\
     --register-autostart       register this exe to start at login (HKCU Run), then exit\n\
     --remove-autostart         remove the login autostart entry, then exit\n\
     -h, --help                 show this help\n\
     \n\
     Config file: agent.toml is searched in the CWD, next to the executable,\n\
     and two levels up from it. CLI flags override file values."
}

pub fn parse_args() -> Result<Args, String> {
    let mut args = Args::default();
    let raw: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < raw.len() {
        match raw[i].as_str() {
            "--server-host" => args.server_host = Some(next_value(&raw, &mut i, "--server-host")?),
            "--server-port" => {
                let v = next_value(&raw, &mut i, "--server-port")?;
                args.server_port = Some(parse_port("--server-port", &v)?);
            }
            "--api-key" => args.api_key = Some(next_value(&raw, &mut i, "--api-key")?),
            "--local-port" => {
                let v = next_value(&raw, &mut i, "--local-port")?;
                args.local_port = Some(parse_port("--local-port", &v)?);
            }
            "--data-dir" => args.data_dir = Some(PathBuf::from(next_value(&raw, &mut i, "--data-dir")?)),
            "--idle-threshold" => {
                let v = next_value(&raw, &mut i, "--idle-threshold")?;
                args.idle_threshold = Some(v.parse::<u64>().map_err(|_| format!("--idle-threshold must be a number, got '{v}'"))?);
            }
            "--register-autostart" => args.register_autostart = true,
            "--remove-autostart" => args.remove_autostart = true,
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

/// Parse a port flag value: must be a number in 1..=65535. Port 0 is rejected —
/// it would silently bind an ephemeral local port (extensions can't find the
/// agent) or target an invalid server port. Pure — unit-tested.
fn parse_port(flag: &str, value: &str) -> Result<u16, String> {
    let p: u16 = value.parse().map_err(|_| format!("{flag} must be a number, got '{value}'"))?;
    if p == 0 {
        return Err(format!("{flag} must be between 1 and 65535, got 0"));
    }
    Ok(p)
}

// ---------------------------------------------------------------------------
// Config file discovery + resolution
// ---------------------------------------------------------------------------

/// Locate agent.toml: CWD → exe dir → exe dir two levels up (dev layout
/// `agent/target/release/` finds `agent/agent.toml`). Returns (path, dir).
pub fn find_config_file() -> Option<(PathBuf, PathBuf)> {
    let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.to_path_buf()));
    let mut candidates: Vec<PathBuf> = vec![PathBuf::from("agent.toml")];
    if let Some(dir) = &exe_dir {
        candidates.push(dir.join("agent.toml"));
        if let Some(up2) = dir.parent().and_then(Path::parent) {
            candidates.push(up2.join("agent.toml"));
        }
    }
    for path in candidates {
        if path.is_file() {
            let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
            return Some((path, dir));
        }
    }
    None
}

pub fn load_file_config(path: &Path) -> Result<FileConfig, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

/// Resolve the effective config: file values, then CLI overrides, then defaults.
pub fn resolve(args: &Args) -> (Config, Option<PathBuf>) {
    let found = find_config_file();
    let file = match &found {
        Some((path, _)) => match load_file_config(path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("[config] {e} — falling back to defaults/CLI");
                FileConfig::default()
            }
        },
        None => FileConfig::default(),
    };

    // Resolve the device id BEFORE moving any `file` fields into the config.
    let device_id = resolve_device_id(&file);
    let cfg = Config {
        server_host: args
            .server_host
            .clone()
            .or(file.server_host)
            .unwrap_or_else(|| DEFAULT_SERVER_HOST.to_string()),
        server_port: args.server_port.or(file.server_port).unwrap_or(DEFAULT_SERVER_PORT),
        api_key: args.api_key.clone().or(file.api_key).unwrap_or_default(),
        device_id,
        local_port: args.local_port.or(file.local_port).unwrap_or(DEFAULT_LOCAL_PORT),
        idle_threshold_secs: AtomicU64::new(clamp_idle_threshold(
            args.idle_threshold.or(file.idle_threshold_secs).unwrap_or(DEFAULT_IDLE_THRESHOLD_SECS),
        )),
        idle_poll_active_secs: clamp_poll_active_secs(
            file.idle_poll_active_secs.unwrap_or(DEFAULT_IDLE_POLL_ACTIVE_SECS),
        ),
        idle_poll_idle_secs: clamp_poll_idle_secs(
            file.idle_poll_idle_secs.unwrap_or(DEFAULT_IDLE_POLL_IDLE_SECS),
        ),
        safety_poll_secs: clamp_safety_poll_secs(file.safety_poll_secs.unwrap_or(DEFAULT_SAFETY_POLL_SECS)),
    };
    let config_dir = found.map(|(_, dir)| dir);
    (cfg, config_dir)
}

fn resolve_device_id(file: &FileConfig) -> Option<String> {
    // CLI has no device-id flag per the plan; file value decides. "auto" or
    // absent → None (generate + persist in agent.db).
    let raw = file.device_id.as_deref().map(str::trim);
    match raw {
        None | Some("") | Some("auto") => None,
        Some(id) => Some(id.to_string()),
    }
}

/// Default data directory: `<config dir>/db` when a config file was found,
/// else `<exe dir>/db`. The `--data-dir` flag overrides (applied by caller).
pub fn default_data_dir(config_dir: Option<&Path>) -> PathBuf {
    if let Some(dir) = config_dir {
        return dir.join("db");
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("db")))
        .unwrap_or_else(|| PathBuf::from("db"))
}

// ---------------------------------------------------------------------------
// §21.7 — writable data-dir resolution (unwritable-install hardening)
// ---------------------------------------------------------------------------

/// Probe file used to verify a data dir is actually writable. The name carries
/// the pid so two agents starting simultaneously can't delete each other's
/// probe (a shared name would race: A writes, B writes, A deletes, B's delete
/// fails → B wrongly concludes the dir is unwritable).
fn write_probe_path(dir: &Path) -> PathBuf {
    dir.join(format!(".agent-write-probe-{}", std::process::id()))
}

/// True when `dir` can serve as the agent's data dir (§21.7):
///  1. it exists or can be created (a path whose parent is a file fails here),
///  2. a probe file can be written there and deleted again,
///  3. any existing `agent.db` / `agent.db-wal` / `agent.db-shm` is openable
///     for writing — WAL-mode SQLite needs write access to those to record
///     anything, even when the directory itself is writable.
///
/// This catches the Program-Files install case (db/ created by an elevated
/// process; standard users get read-only access) BEFORE the DB opens: without
/// the probe the agent runs with a dead DB writer and silently loses every
/// event (the "broken after reboot" failure — observed in the field: the
/// writer thread could not commit to a read-only `db/`, `/health` counted the
/// dropped writes, and GUI-mode stderr hid the error).
pub fn dir_is_writable(dir: &Path) -> bool {
    // 1. The dir must exist or be creatable.
    if !dir.is_dir() && std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    // 2. Probe file: create + write + delete.
    let probe = write_probe_path(dir);
    if std::fs::write(&probe, b"probe").is_err() || std::fs::remove_file(&probe).is_err() {
        return false;
    }
    // 3. Existing DB files must be openable read-write (no bytes are written —
    //    this only checks the access permission).
    for name in ["agent.db", "agent.db-wal", "agent.db-shm"] {
        let file = dir.join(name);
        if file.is_file() && std::fs::OpenOptions::new().write(true).open(&file).is_err() {
            return false;
        }
    }
    true
}

/// Fallback data dir: `%LOCALAPPDATA%\ActivityTimer\db` — the standard
/// per-user location, writable for the interactive user even when the exe
/// lives in a read-only folder (Program Files). None when LOCALAPPDATA is not
/// set (then there is nothing to fall back to and the caller must fail loudly).
pub fn fallback_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|v| PathBuf::from(v).join("ActivityTimer").join("db"))
}

/// Resolve a WRITABLE data dir (§21.7): `requested` when it is writable, else
/// `fallback` when that is writable, else `None` — the caller must then fail
/// LOUDLY (a fatal, visible error), never run with a data dir that silently
/// drops writes.
pub fn resolve_writable_data_dir(requested: &Path, fallback: Option<&Path>) -> Option<PathBuf> {
    if dir_is_writable(requested) {
        return Some(requested.to_path_buf());
    }
    let fb = fallback?;
    if dir_is_writable(fb) {
        return Some(fb.to_path_buf());
    }
    None
}

// ---------------------------------------------------------------------------
// Runtime flags (shared with handlers + background loops)
// ---------------------------------------------------------------------------

/// Mutable runtime state read by HTTP handlers and written by the pause poller
/// and the relay. Atomics so reads never lock.
#[derive(Debug, Default)]
pub struct RuntimeFlags {
    paused: AtomicBool,
    server_reachable: AtomicBool,
    /// E2: session locked or system suspended (set by the WinEvent message-loop
    /// thread on WM_POWERBROADCAST / WTS lock). Watchers suspend their timers
    /// and emit nothing while set, so lock/sleep time is never misattributed.
    session_suspended: AtomicBool,
    /// A3: epoch-ms timestamp of the CURRENT suspend/lock onset (0 = none).
    /// Recorded when `session_suspended` flips false→true; watchers close their
    /// open segments AT this instant so sleep/lock time is never credited to
    /// the last app. Cleared on resume.
    suspend_onset_ms: AtomicI64,
    /// §21: the system is shutting down / logging off / powering off (set by the
    /// WinEvent message-loop thread on WM_ENDSESSION). Watchers close their open
    /// segments AT the recorded shutdown onset (exact duration) and the queue is
    /// flushed, so a stale duration-0 open row never survives the shutdown (the
    /// startup reconciliation can only ESTIMATE that row's end afterwards).
    system_shutdown: AtomicBool,
    /// §21: epoch-ms timestamp of the shutdown onset (0 = none). Recorded when
    /// `system_shutdown` flips false→true; the open segments close AT this
    /// instant, not at watcher-exit time.
    shutdown_onset_ms: AtomicI64,
    /// Sticky LOCAL pause toggled from the system tray (§17): survives the
    /// server pause poller until the user resumes here. A server-side pause
    /// still wins over a local resume (the poller re-asserts it).
    user_paused: AtomicBool,
    /// A13: count of local-cache writes that failed to reach the DB writer
    /// thread (writer gone / DB error). Non-zero = events are being dropped;
    /// surfaced on `/health` and in the tray menu.
    db_write_failures: AtomicU64,
    /// §18 reporting flag: has ANY `aw-watcher-web` ingest EVER succeeded on
    /// this install? Persisted in agent.db meta (`extension_seen`) and seeded
    /// at startup; surfaced on `/health` ONLY. Browser-app suppression in the
    /// window watcher is UNCONDITIONAL — this flag no longer gates anything.
    extension_seen: AtomicBool,
}

impl RuntimeFlags {
    pub fn new() -> Self {
        Self::default()
    }

    /// Effective pause = server-driven pause OR the sticky local tray pause.
    pub fn paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed) || self.user_paused.load(Ordering::Relaxed)
    }

    /// Server-driven pause flag (written by the relay + pause poller).
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Relaxed);
    }

    /// A5: the SERVER-driven pause flag ONLY (ignores the sticky local tray
    /// pause). The relay and pause poller compare against this — not the
    /// effective `paused()` — so a local pause can't mask a server pause from
    /// being recorded, and vice versa.
    pub fn server_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    /// Local tray pause toggle (sticky across server polls until resumed here).
    pub fn user_paused(&self) -> bool {
        self.user_paused.load(Ordering::Relaxed)
    }

    pub fn set_user_paused(&self, paused: bool) {
        self.user_paused.store(paused, Ordering::Relaxed);
    }

    pub fn server_reachable(&self) -> bool {
        self.server_reachable.load(Ordering::Relaxed)
    }

    pub fn set_server_reachable(&self, reachable: bool) {
        self.server_reachable.store(reachable, Ordering::Relaxed);
    }

    pub fn session_suspended(&self) -> bool {
        self.session_suspended.load(Ordering::Relaxed)
    }

    /// A3: flip the suspend flag AND track the onset timestamp. false→true
    /// records `now` as the onset (watchers close open segments AT it, so
    /// sleep/lock time is never credited to the last app); true→false clears
    /// it. Only the hook thread calls this, so no cross-thread onset races.
    pub fn set_session_suspended(&self, suspended: bool) {
        if suspended && !self.session_suspended.load(Ordering::Relaxed) {
            self.suspend_onset_ms.store(crate::win32::now_ms(), Ordering::Relaxed);
        } else if !suspended {
            self.suspend_onset_ms.store(0, Ordering::Relaxed);
        }
        self.session_suspended.store(suspended, Ordering::Relaxed);
    }

    /// A3: epoch-ms of the current suspend/lock onset (0 = none recorded).
    pub fn suspend_onset_ms(&self) -> i64 {
        self.suspend_onset_ms.load(Ordering::Relaxed)
    }

    /// Test hook (A3): backdate the recorded onset to simulate a suspend that
    /// began before `now`. Production code never calls this.
    #[cfg(test)]
    pub fn set_suspend_onset_ms_for_test(&self, ms: i64) {
        self.suspend_onset_ms.store(ms, Ordering::Relaxed);
    }

    /// §21: mark the system as shutting down (WM_ENDSESSION). Idempotent — the
    /// onset is recorded on the FIRST false→true flip only, so a repeated
    /// WM_ENDSESSION can't move it. Only the hook thread calls this, so there is
    /// no cross-thread onset race. Watchers close their open segments AT this
    /// onset and the relay flushes, before the OS terminates the process.
    pub fn set_system_shutdown(&self) {
        if !self.system_shutdown.swap(true, Ordering::Relaxed) {
            self.shutdown_onset_ms.store(crate::win32::now_ms(), Ordering::Relaxed);
        }
    }

    /// §21: true once the system has signalled shutdown/logoff/power-off.
    pub fn system_shutdown(&self) -> bool {
        self.system_shutdown.load(Ordering::Relaxed)
    }

    /// §21: epoch-ms of the shutdown onset (0 = none recorded).
    pub fn shutdown_onset_ms(&self) -> i64 {
        self.shutdown_onset_ms.load(Ordering::Relaxed)
    }

    /// Test hook (§21): backdate the recorded shutdown onset to simulate a
    /// shutdown that began before `now`. Production code never calls this.
    #[cfg(test)]
    pub fn set_shutdown_onset_ms_for_test(&self, ms: i64) {
        self.shutdown_onset_ms.store(ms, Ordering::Relaxed);
    }

    /// A13: note one failed local-cache write (DB writer send/commit failure).
    pub fn note_db_write_failure(&self) {
        self.db_write_failures.fetch_add(1, Ordering::Relaxed);
    }

    /// A13: total failed local-cache writes since start (0 = healthy).
    pub fn db_write_failures(&self) -> u64 {
        self.db_write_failures.load(Ordering::Relaxed)
    }

    /// §18: true once ANY web-bucket ingest has EVER succeeded on this install
    /// (persisted flag — seeded from db meta at startup). Reported on `/health`
    /// for live verification only; the window watcher's browser suppression is
    /// UNCONDITIONAL and does not consult this flag.
    pub fn extension_seen(&self) -> bool {
        self.extension_seen.load(Ordering::Relaxed)
    }

    /// §18: flip the permanent extension-seen flag; returns true when THIS call
    /// flipped it false→true (the first ever) so the caller persists it to db
    /// meta exactly once. Reporting only — never gates emission.
    pub fn note_extension_seen(&self) -> bool {
        !self.extension_seen.swap(true, Ordering::Relaxed)
    }
}

/// End timestamp for closing an open segment while the session is suspended
/// (A3): the suspend ONSET — sleep/lock time is never credited to the last app.
/// Falls back to `now_ms` when no onset was recorded or the gate is a plain
/// pause. Pure — unit-tested.
pub fn suspended_close_end_ms(suspended: bool, onset_ms: i64, now_ms: i64) -> i64 {
    if suspended && onset_ms > 0 {
        onset_ms
    } else {
        now_ms
    }
}

/// §21: end timestamp for closing an open segment at SYSTEM SHUTDOWN: the
/// recorded shutdown onset (the instant the OS signalled shutdown), so the
/// segment's duration is exact and never spans the off period. Falls back to
/// `now_ms` when no onset was recorded or the system is not shutting down (a
/// plain Ctrl+C / tray-quit graceful exit). Pure — unit-tested.
pub fn shutdown_close_end_ms(system_shutdown: bool, onset_ms: i64, now_ms: i64) -> i64 {
    if system_shutdown && onset_ms > 0 {
        onset_ms
    } else {
        now_ms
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
    fn poll_cadence_clamps_work() {
        assert_eq!(clamp_poll_active_secs(0), 1);
        assert_eq!(clamp_poll_active_secs(2), 2);
        assert_eq!(clamp_poll_active_secs(9_999), 60);
        assert_eq!(clamp_poll_idle_secs(1), 5);
        assert_eq!(clamp_poll_idle_secs(30), 30);
        assert_eq!(clamp_poll_idle_secs(9_999), 300);
        assert_eq!(clamp_safety_poll_secs(0), 5);
        assert_eq!(clamp_safety_poll_secs(20), 20);
        assert_eq!(clamp_safety_poll_secs(9_999), 120);
    }

    #[test]
    fn port_flags_reject_zero_and_garbage() {
        // Valid ports pass through.
        assert_eq!(parse_port("--local-port", "5600").unwrap(), 5600);
        assert_eq!(parse_port("--server-port", "1").unwrap(), 1);
        assert_eq!(parse_port("--server-port", "65535").unwrap(), 65535);
        // Port 0 is rejected (would bind an ephemeral port / invalid target).
        assert!(parse_port("--local-port", "0").is_err());
        // Non-numeric and out-of-range values are rejected too.
        assert!(parse_port("--server-port", "abc").is_err());
        assert!(parse_port("--server-port", "-1").is_err());
        assert!(parse_port("--server-port", "70000").is_err());
    }

    #[test]
    fn file_config_parses_all_fields() {
        let text = r#"
            server_host = "my.server.example"
            server_port = 5700
            api_key = "atk_abc"
            device_id = "auto"
            local_port = 5601
            idle_threshold_secs = 120
            idle_poll_active_secs = 3
            idle_poll_idle_secs = 45
            safety_poll_secs = 25
        "#;
        let f: FileConfig = toml::from_str(text).unwrap();
        assert_eq!(f.server_host.as_deref(), Some("my.server.example"));
        assert_eq!(f.server_port, Some(5700));
        assert_eq!(f.api_key.as_deref(), Some("atk_abc"));
        assert_eq!(f.device_id.as_deref(), Some("auto"));
        assert_eq!(f.local_port, Some(5601));
        assert_eq!(f.idle_threshold_secs, Some(120));
        assert_eq!(f.idle_poll_active_secs, Some(3));
        assert_eq!(f.idle_poll_idle_secs, Some(45));
        assert_eq!(f.safety_poll_secs, Some(25));
    }

    #[test]
    fn file_config_without_new_keys_uses_defaults() {
        // The shipped agent.toml may predate the §16.3 keys — they stay None
        // and resolve() applies the plan defaults.
        let text = r#"
            server_host = "my.server.example"
            idle_threshold_secs = 120
        "#;
        let f: FileConfig = toml::from_str(text).unwrap();
        assert!(f.idle_poll_active_secs.is_none());
        assert!(f.idle_poll_idle_secs.is_none());
        assert!(f.safety_poll_secs.is_none());
    }

    #[test]
    fn unknown_field_is_rejected() {
        let f: Result<FileConfig, _> = toml::from_str("bogus_key = 1");
        assert!(f.is_err());
    }

    #[test]
    fn runtime_flags_roundtrip() {
        let rt = RuntimeFlags::new();
        assert!(!rt.paused());
        assert!(!rt.server_reachable());
        assert!(!rt.session_suspended());
        rt.set_paused(true);
        rt.set_server_reachable(true);
        rt.set_session_suspended(true);
        assert!(rt.paused());
        assert!(rt.server_reachable());
        assert!(rt.session_suspended());
    }

    #[test]
    fn server_paused_flag_is_independent_of_local_pause() {
        // A5: the server-driven flag and the sticky local pause are tracked
        // separately — `paused()` OR-combines them, `server_paused()` does not.
        let rt = RuntimeFlags::new();
        rt.set_user_paused(true);
        assert!(rt.paused()); // effective pause via the local toggle …
        assert!(!rt.server_paused()); // … but the server flag is still false
        rt.set_paused(true);
        assert!(rt.server_paused());
        rt.set_paused(false);
        assert!(!rt.server_paused());
        assert!(rt.paused()); // local pause still holds
    }

    #[test]
    fn suspend_onset_is_recorded_and_cleared() {
        // A3: onset timestamp rides with the suspend flag.
        let rt = RuntimeFlags::new();
        assert_eq!(rt.suspend_onset_ms(), 0);
        let before = crate::win32::now_ms();
        rt.set_session_suspended(true);
        let onset = rt.suspend_onset_ms();
        assert!(onset >= before && onset <= crate::win32::now_ms());
        // A repeat true while already suspended must NOT move the onset.
        rt.set_session_suspended(true);
        assert_eq!(rt.suspend_onset_ms(), onset);
        rt.set_session_suspended(false);
        assert_eq!(rt.suspend_onset_ms(), 0);
    }

    #[test]
    fn suspended_close_end_uses_onset_when_present() {
        // A3: while suspended with a recorded onset, segments close AT the
        // onset (sleep not credited to the last app); otherwise they close now.
        assert_eq!(suspended_close_end_ms(true, 5_000, 9_000), 5_000);
        assert_eq!(suspended_close_end_ms(true, 0, 9_000), 9_000); // no onset → now
        assert_eq!(suspended_close_end_ms(false, 5_000, 9_000), 9_000); // plain pause → now
    }

    #[test]
    fn system_shutdown_onset_is_recorded_once() {
        // §21: the first set_system_shutdown records the onset; a repeat keeps it.
        let rt = RuntimeFlags::new();
        assert!(!rt.system_shutdown());
        assert_eq!(rt.shutdown_onset_ms(), 0);
        let before = crate::win32::now_ms();
        rt.set_system_shutdown();
        let onset = rt.shutdown_onset_ms();
        assert!(rt.system_shutdown());
        assert!(onset >= before && onset <= crate::win32::now_ms());
        // A repeat must NOT move the onset (idempotent).
        rt.set_system_shutdown();
        assert_eq!(rt.shutdown_onset_ms(), onset);
    }

    #[test]
    fn shutdown_close_end_uses_onset_when_present() {
        // §21: at shutdown with a recorded onset, segments close AT the onset
        // (exact duration, never spanning the off period); otherwise now.
        assert_eq!(shutdown_close_end_ms(true, 5_000, 9_000), 5_000);
        assert_eq!(shutdown_close_end_ms(true, 0, 9_000), 9_000); // no onset → now
        assert_eq!(shutdown_close_end_ms(false, 5_000, 9_000), 9_000); // plain exit → now
    }

    #[test]
    fn db_write_failure_counter_accumulates() {
        let rt = RuntimeFlags::new();
        assert_eq!(rt.db_write_failures(), 0);
        rt.note_db_write_failure();
        rt.note_db_write_failure();
        assert_eq!(rt.db_write_failures(), 2);
    }

    #[test]
    fn extension_seen_flips_once_and_stays() {
        // §18 reporting flag: the FIRST note flips false→true (returns true,
        // the caller persists); every later note keeps it true (returns false).
        let rt = RuntimeFlags::new();
        assert!(!rt.extension_seen());
        assert!(rt.note_extension_seen(), "first ever flip");
        assert!(rt.extension_seen());
        assert!(!rt.note_extension_seen(), "repeat ingest does not re-flip");
        assert!(rt.extension_seen(), "permanent — never reverts");
    }

    #[test]
    fn user_pause_is_sticky_and_or_combined() {
        let rt = RuntimeFlags::new();
        // Local tray pause alone pauses capture.
        rt.set_user_paused(true);
        assert!(rt.user_paused());
        assert!(rt.paused());
        // Server says resumed — the local pause still holds (poller won't clear it).
        rt.set_paused(false);
        assert!(rt.paused());
        // Resuming locally hands control back to the server flag.
        rt.set_user_paused(false);
        assert!(!rt.paused());
        rt.set_paused(true);
        assert!(rt.paused());
    }

    #[test]
    fn device_id_auto_variants_map_to_none() {
        let file = FileConfig { device_id: Some("auto".into()), ..Default::default() };
        assert!(resolve_device_id(&file).is_none());
        let explicit = FileConfig { device_id: Some("  my-dev  ".into()), ..Default::default() };
        assert_eq!(resolve_device_id(&explicit).as_deref(), Some("my-dev"));
    }

    // -----------------------------------------------------------------------
    // §21.7 — writable data-dir resolution
    // -----------------------------------------------------------------------

    fn temp_base(name: &str) -> std::path::PathBuf {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        std::env::temp_dir().join(format!("activity-timer-agent-cfg-{}-{}-{}", name, std::process::id(), nanos))
    }

    #[test]
    fn writable_dir_is_accepted_and_probe_cleaned_up() {
        let dir = temp_base("writable");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(dir_is_writable(&dir), "a fresh temp dir must be writable");
        // The probe file must not linger.
        assert!(!write_probe_path(&dir).exists(), "probe file must be deleted");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unwritable_requested_dir_falls_back() {
        // A requested path whose PARENT is a file → create_dir_all fails.
        let base = temp_base("fallback");
        std::fs::create_dir_all(&base).unwrap();
        let blocker = base.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let requested = blocker.join("db");
        let fallback = base.join("fallback-db");
        let resolved = resolve_writable_data_dir(&requested, Some(&fallback));
        assert_eq!(resolved, Some(fallback.clone()), "must fall back to the writable location");
        assert!(fallback.is_dir(), "the fallback dir must be created");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn no_writable_location_returns_none() {
        let base = temp_base("none");
        std::fs::create_dir_all(&base).unwrap();
        let blocker = base.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        // No fallback offered …
        assert!(resolve_writable_data_dir(&blocker.join("db"), None).is_none());
        // … and a fallback that is itself unwritable.
        assert!(resolve_writable_data_dir(&blocker.join("db"), Some(&blocker.join("also-bad"))).is_none());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn writable_dir_with_read_only_db_file_is_rejected() {
        // The dir is writable, but an existing agent.db is read-only (e.g.
        // created by another user / an elevated process) → SQLite could not
        // record anything, so the dir must be rejected (§21.7 step 3).
        let dir = temp_base("rofile");
        std::fs::create_dir_all(&dir).unwrap();
        let db_file = dir.join("agent.db");
        std::fs::write(&db_file, b"SQLite format 3\0").unwrap();
        // Mark read-only (Windows FILE_ATTRIBUTE_READONLY → write-opens denied).
        let wide: Vec<u16> = db_file.to_string_lossy().encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_READONLY};
            assert_ne!(SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_READONLY), 0);
        }
        assert!(!dir_is_writable(&dir), "a read-only agent.db must make the dir unwritable");
        // Restore the attribute so cleanup can delete the file.
        unsafe {
            use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_NORMAL};
            let _ = SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_NORMAL);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn fallback_data_dir_is_under_localappdata() {
        // LOCALAPPDATA is set in every interactive Windows session; the shape
        // is what matters (per-user location, ActivityTimer subdir).
        if let Some(dir) = fallback_data_dir() {
            assert!(dir.ends_with("ActivityTimer/db") || dir.display().to_string().contains("ActivityTimer"), "unexpected fallback: {dir:?}");
        }
    }

    #[test]
    fn shared_config_get_reflects_swap() {
        let shared = SharedConfig::new(unit_test_config());
        // Snapshot sees the startup config …
        assert_eq!(shared.get().server_port, DEFAULT_SERVER_PORT);
        assert!(shared.get().api_key.is_empty());

        // … and the swapped one after an in-process apply (§17.2). Existing
        // snapshots keep their old values (Arc semantics) — tasks re-`get` each cycle.
        let mut new_cfg = unit_test_config();
        new_cfg.server_host = "10.0.0.8".to_string();
        new_cfg.server_port = 5699;
        new_cfg.api_key = "atk_swapped".to_string();
        shared.swap(new_cfg);

        let after = shared.get();
        assert_eq!(after.server_host, "10.0.0.8");
        assert_eq!(after.server_port, 5699);
        assert_eq!(after.api_key, "atk_swapped");
    }
}