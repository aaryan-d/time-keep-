//! First-run setup website + post-setup status page (plan §17).
//!
//! When the agent finds NO `agent.toml` AND no resolved API key (§17.1), it
//! serves a tiny loopback-only setup page instead of dead-ending with "relay
//! disabled". The form is validated against the REAL server contract (§5):
//! health → login → me → API key (auto-created via `POST /api/v2/keys` when
//! the field is left empty; the shown-once secret is captured here and NEVER
//! echoed back to the browser). On success the agent writes a standard
//! `agent.toml` next to the executable, records `setup_done` in agent.db meta,
//! and swaps the config in-process (§17.2) so the relay starts immediately.
//!
//! After setup, `/` and `/status` serve one minimal status page (NOT a
//! dashboard — §17.4) that polls the agent's own `/health` every ~5 s.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::config::{Config, SharedConfig};
use crate::http_client;

/// POST /setup rate limit (§17.2 security): 10 attempts per minute.
pub const SETUP_RATE_LIMIT: usize = 10;
pub const SETUP_RATE_WINDOW: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Setup state (shared with the API handlers)
// ---------------------------------------------------------------------------

/// Everything the `/setup` + `/status` routes need, cloned into `AppState`.
#[derive(Clone)]
pub struct SetupState {
    /// Hot-swappable config: relay/pause poller snapshot it each cycle; the
    /// setup handler swaps in the saved config (§17.2 in-process apply).
    pub shared_cfg: SharedConfig,
    /// True once configured (config file present at startup, or a successful
    /// POST /setup this run). Gates `/` and `/status` vs redirect-to-setup.
    pub done: Arc<AtomicBool>,
    /// Machine hostname — used for the auto-created key name `agent-<hostname>`.
    pub hostname: String,
    /// Per-run CSRF nonce (§20.2 A6): embedded as a hidden field in the setup
    /// form; POST /setup (first-run AND re-setup alike) rejects anything that
    /// cannot echo it back. Unique per process — see [`generate_nonce`].
    pub nonce: String,
    /// Sliding-window limiter on POST /setup (loopback-only, but cheap insurance).
    pub limiter: RateLimiter,
    /// Where agent.toml is written on save: next to the executable (§17.2 —
    /// `find_config_file()`'s exe-dir candidate matches on every later run).
    /// Injectable so tests never touch the real exe dir.
    pub config_path: PathBuf,
    /// Pings the relay once so a freshly saved key flushes immediately
    /// ("Setup saved — tracking started", §17.2). None in unit tests.
    pub notify: Option<mpsc::Sender<()>>,
    /// Register HKCU Run autostart on save (§17.5). False in unit tests so they
    /// never touch the real registry; true in the running agent.
    pub autostart: bool,
}

impl SetupState {
    pub fn new(shared_cfg: SharedConfig, done: bool, hostname: String, config_path: PathBuf) -> Self {
        Self {
            shared_cfg,
            done: Arc::new(AtomicBool::new(done)),
            hostname,
            nonce: generate_nonce(),
            limiter: RateLimiter::new(SETUP_RATE_LIMIT, SETUP_RATE_WINDOW),
            config_path,
            notify: None,
            autostart: false,
        }
    }
}

/// Per-run CSRF nonce (§20.2 A6): 32 hex chars of OS randomness, unique per
/// process. The setup form embeds it as a hidden field; POST /setup rejects
/// anything that cannot echo it back — a foreign page cannot read it (same-origin
/// policy) or forge it.
pub fn generate_nonce() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        // Extremely unlikely fallback: time + pid entropy.
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        bytes[..8].copy_from_slice(&nanos.to_le_bytes());
        bytes[8..12].copy_from_slice(&std::process::id().to_le_bytes());
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Validate a POST /setup request (§20.2 A6 CSRF gate — applies to first-run AND
/// re-setup alike, so reconfiguration can't be driven from a foreign page):
/// 1. the per-run nonce must match exactly;
/// 2. when an Origin/Referer header IS present, its host must be loopback —
///    anything else is a cross-site POST attempt. Headerless clients (curl) pass
///    on the nonce alone. Pure — unit-tested.
pub fn check_setup_csrf(form_nonce: Option<&str>, expected: &str, origin: Option<&str>, referer: Option<&str>) -> Result<(), String> {
    match form_nonce.map(str::trim) {
        Some(n) if n == expected => {}
        _ => return Err("setup request rejected — reload /setup and submit again".to_string()),
    }
    for header in [origin, referer].into_iter().flatten() {
        if !is_loopback_origin(header) {
            return Err(format!("setup request rejected — cross-site origin '{header}'"));
        }
    }
    Ok(())
}

/// True when an Origin/Referer URL points at a loopback host (127.0.0.1, ::1,
/// localhost) — the only origins allowed to POST /setup (§20.2 A6). Pure — tested.
pub fn is_loopback_origin(value: &str) -> bool {
    let v = value.trim();
    // Strip the scheme when present ("http://host[:port]/path").
    let rest = match v.find("://") {
        Some(i) => &v[i + 3..],
        None => v,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority.rsplit('@').next().unwrap_or(authority); // strip userinfo
    let host = match host_port.rfind(':') {
        Some(i) => &host_port[..i],
        None => host_port,
    };
    matches!(host.to_ascii_lowercase().as_str(), "127.0.0.1" | "[::1]" | "::1" | "localhost")
}

/// Sliding-window attempt limiter (pure std; critical section is trivial).
#[derive(Clone)]
pub struct RateLimiter {
    hits: Arc<Mutex<Vec<Instant>>>,
    max: usize,
    window: Duration,
}

impl RateLimiter {
    pub fn new(max: usize, window: Duration) -> Self {
        Self { hits: Arc::new(Mutex::new(Vec::new())), max, window }
    }

    /// Record an attempt; true when allowed, false when the window is full.
    pub fn allow(&self) -> bool {
        let mut hits = match self.hits.lock() {
            Ok(g) => g,
            Err(e) => e.into_inner(),
        };
        let cutoff = Instant::now() - self.window;
        hits.retain(|t| *t > cutoff);
        if hits.len() >= self.max {
            return false;
        }
        hits.push(Instant::now());
        true
    }
}

// ---------------------------------------------------------------------------
// Validation against the real server contract (§5) — plan §17.2 sequence
// ---------------------------------------------------------------------------

/// What the setup form submitted (all fields as strings from the browser).
pub struct SetupInput {
    pub server_host: String,
    pub server_port: u16,
    /// Optional pasted `atk_...` key; empty → auto-create via the login session.
    pub api_key: String,
    pub username: String,
    pub password: String,
}

/// Validation result. Carries the resolved API key — persisted to agent.toml
/// only; NEVER rendered back into a page (§17.2 security).
#[derive(Debug)]
pub struct SetupOutcome {
    pub api_key: String,
    /// Logged-in username owning the data (§17.3 attribution).
    pub username: String,
    /// True when the agent auto-created the key this run.
    pub key_created: bool,
}

/// A user-facing failure message (safe to render: never contains secrets).
#[derive(Debug)]
pub struct SetupFailure {
    pub message: String,
}

const HEALTH_TIMEOUT: Duration = Duration::from_secs(5);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
const ME_TIMEOUT: Duration = Duration::from_secs(5);
const KEYS_TIMEOUT: Duration = Duration::from_secs(10);

fn fail(msg: impl Into<String>) -> SetupFailure {
    SetupFailure { message: msg.into() }
}

/// Run the §17.2 validation sequence against the entered host:port:
/// 1. GET /api/v2/health — server reachable?
/// 2. POST /api/v2/auth/login — credentials → session token + username.
/// 3. GET /api/v2/auth/me (Bearer token) — confirm identity.
/// 4. API key: verify a pasted key via /auth/me, or auto-create one with the
///    login session (POST /api/v2/keys) and capture the shown-once secret.
pub async fn validate_setup(input: &SetupInput, hostname: &str) -> Result<SetupOutcome, SetupFailure> {
    let host = input.server_host.trim();
    if host.is_empty() {
        return Err(fail("server host is required"));
    }
    let port = input.server_port;

    // 1. Reachability (public health endpoint).
    let health = http_client::request("GET", host, port, "/api/v2/health", None, None, HEALTH_TIMEOUT)
        .await
        .map_err(|e| fail(format!("server not reachable at {host}:{port} — {e}")))?;
    if health.status != 200 {
        return Err(fail(format!(
            "server not reachable at {host}:{port} (HTTP {} on /api/v2/health)",
            health.status
        )));
    }

    // 2. Login with the entered credentials.
    let login_body = json!({ "username": input.username.trim(), "password": input.password }).to_string();
    let login = http_client::request("POST", host, port, "/api/v2/auth/login", None, Some(&login_body), LOGIN_TIMEOUT)
        .await
        .map_err(|e| fail(format!("login request to {host}:{port} failed — {e}")))?;
    if login.status == 401 || login.status == 403 {
        return Err(fail("bad credentials — check the username and password"));
    }
    if login.status != 200 {
        return Err(fail(format!("login failed (HTTP {})", login.status)));
    }
    let login_json: Value = serde_json::from_str(&login.body)
        .map_err(|_| fail("server returned an unreadable login response"))?;
    let token = login_json
        .get("token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| fail("server login response is missing the session token"))?;

    // 3. Confirm identity via /auth/me (also gives the display username).
    let me = http_client::request("GET", host, port, "/api/v2/auth/me", Some(token), None, ME_TIMEOUT)
        .await
        .map_err(|e| fail(format!("session check failed — {e}")))?;
    if me.status != 200 {
        return Err(fail(format!("session check failed (HTTP {})", me.status)));
    }
    let me_json: Value = serde_json::from_str(&me.body)
        .map_err(|_| fail("server returned an unreadable /auth/me response"))?;
    let username = me_json
        .get("user")
        .and_then(|u| u.get("username"))
        .and_then(Value::as_str)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| fail("server /auth/me response is missing the username"))?
        .to_string();

    // 4. API key: pasted → verify; empty → auto-create with the login session.
    let pasted = input.api_key.trim();
    if !pasted.is_empty() {
        let check = http_client::request("GET", host, port, "/api/v2/auth/me", Some(pasted), None, ME_TIMEOUT)
            .await
            .map_err(|e| fail(format!("API key check failed — {e}")))?;
        if check.status != 200 {
            return Err(fail(format!(
                "API key rejected (HTTP {}) — copy it again from the server UI (Settings → API keys)",
                check.status
            )));
        }
        return Ok(SetupOutcome { api_key: pasted.to_string(), username, key_created: false });
    }

    // Auto-create: shown ONCE by the server; captured here and persisted to
    // agent.toml only — never echoed back to the browser (§17.2).
    // A7: char-safe truncate — String::truncate panics mid-char (fatal under
    // panic=abort) and a multi-byte hostname can land on a boundary; the server
    // caps names at 64 BYTES, so cut on a char boundary within 64 bytes.
    let name = truncate_bytes(&format!("agent-{hostname}"), 64);
    let create_body = json!({ "name": name }).to_string();
    let created = http_client::request("POST", host, port, "/api/v2/keys", Some(token), Some(&create_body), KEYS_TIMEOUT)
        .await
        .map_err(|e| fail(format!("API key creation failed — {e}")))?;
    if created.status != 200 && created.status != 201 {
        return Err(fail(format!("could not create an API key (HTTP {})", created.status)));
    }
    let created_json: Value = serde_json::from_str(&created.body)
        .map_err(|_| fail("server returned an unreadable key-creation response"))?;
    let key = created_json
        .get("key")
        .and_then(Value::as_str)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| fail("server key-creation response is missing the new API key"))?;
    Ok(SetupOutcome { api_key: key.to_string(), username, key_created: true })
}

// ---------------------------------------------------------------------------
// agent.toml writer (§17.2 "Saving") — standard schema, next to the exe
// ---------------------------------------------------------------------------

/// Where the setup page writes agent.toml: next to the executable (matches
/// `find_config_file()`'s exe-dir candidate; `default_data_dir` then resolves
/// to `<exe dir>/db`). Falls back to CWD if the exe path is unavailable.
pub fn agent_toml_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("agent.toml")))
        .unwrap_or_else(|| PathBuf::from("agent.toml"))
}

/// Render the standard agent.toml (exact `FileConfig` schema — every key is a
/// known field, so `deny_unknown_fields` parsing succeeds on later runs).
pub fn config_toml(cfg: &Config) -> String {
    let device_id = cfg.device_id.as_deref().unwrap_or("auto");
    format!(
        "# Activity Timer — agent configuration (written by the localhost setup page).\n\
         # Keeping this file + db/ next to the executable means upgrades preserve setup.\n\
         server_host = \"{}\"\n\
         server_port = {}\n\
         api_key = \"{}\"\n\
         device_id = \"{}\"\n\
         local_port = {}\n\
         idle_threshold_secs = {}\n\
         idle_poll_active_secs = {}\n\
         idle_poll_idle_secs = {}\n\
         safety_poll_secs = {}\n",
        toml_escape(&cfg.server_host),
        cfg.server_port,
        toml_escape(&cfg.api_key),
        toml_escape(device_id),
        cfg.local_port,
        cfg.idle_threshold_secs(),
        cfg.idle_poll_active_secs,
        cfg.idle_poll_idle_secs,
        cfg.safety_poll_secs,
    )
}

/// Write agent.toml at `path`. Caller maps failures to a visible error page.
pub fn write_agent_toml(path: &Path, cfg: &Config) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
    }
    std::fs::write(path, config_toml(cfg)).map_err(|e| format!("write {}: {e}", path.display()))
}

/// Truncate to at most `max` bytes WITHOUT splitting a UTF-8 char (A7 — the
/// release profile is panic=abort, so a mid-char `String::truncate` would kill
/// the whole agent during setup). Pure — tested.
pub fn truncate_bytes(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Minimal TOML string escaping (keys/values here are simple, but be safe).
fn toml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Browser launch (double-click first-run experience, §17.5)
// ---------------------------------------------------------------------------

/// Open the default browser at `url` — best-effort; the URL is always printed
/// too. Windows: `cmd /C start` with no console window so nothing flashes.
pub fn open_browser(url: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
}

// ---------------------------------------------------------------------------
// HTML pages (embedded as consts — single-file distribution, no extra deps)
// ---------------------------------------------------------------------------

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

const SETUP_TEMPLATE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Activity Timer — agent setup</title>
<style>
:root{color-scheme:dark}
*{box-sizing:border-box}
body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#0b0e14;color:#e6e9f0;font:15px/1.5 system-ui,"Segoe UI",sans-serif;padding:24px}
.card{width:100%;max-width:480px;background:#121623;border:1px solid #232a3d;border-radius:14px;padding:26px 30px;box-shadow:0 12px 40px rgba(0,0,0,.45)}
h1{margin:0;font-size:20px}
h1 span{color:#7c8aa5;font-weight:500;font-size:15px}
.sub{margin:6px 0 16px;color:#9aa7bd;font-size:13px}
.err{background:#2a1620;border:1px solid #7a2c3f;color:#ff9db1;border-radius:9px;padding:10px 12px;font-size:13px;margin-bottom:4px}
.sec{margin:18px 0 0;font-size:11px;text-transform:uppercase;letter-spacing:.08em;color:#77839a;font-weight:700}
label{display:block;margin:12px 0 0;font-size:13px;color:#c3ccdd;font-weight:600}
input{width:100%;margin-top:5px;padding:9px 11px;border-radius:8px;border:1px solid #2b3450;background:#0d1120;color:#e6e9f0;font-size:14px}
input:focus{outline:none;border-color:#5b8cff;box-shadow:0 0 0 3px rgba(91,140,255,.18)}
.hint{display:block;margin-top:3px;color:#77839a;font-size:12px;font-weight:400}
button{margin-top:20px;width:100%;padding:11px;border:0;border-radius:9px;background:linear-gradient(135deg,#4f7cff,#7a5cff);color:#fff;font-size:15px;font-weight:600;cursor:pointer}
button:hover{filter:brightness(1.12)}
.foot{margin-top:16px;color:#77839a;font-size:12px}
code{background:#0d1120;border:1px solid #232a3d;border-radius:4px;padding:1px 5px;font-size:12px}
</style>
</head>
<body>
<main class="card">
<h1>Activity Timer <span>· agent setup</span></h1>
<p class="sub">Connect this PC to your Activity Timer server. Everything is stored on YOUR server — under the account you log in with.</p>
__ERROR__
<form method="post" action="/setup">
<input type="hidden" name="csrf" value="__NONCE__">
<div class="sec">Server</div>
<label>Server host<input name="server_host" value="__HOST__" placeholder="127.0.0.1" required></label>
<label>Server port<input name="server_port" type="number" min="1" max="65535" value="__PORT__" required></label>
<label>API key<span class="hint">Optional — leave empty and the agent creates one automatically for this device.</span><input name="api_key" autocomplete="off" placeholder="atk_… (empty = auto-create)"></label>
<div class="sec">Account</div>
<label>Username<input name="username" autocomplete="off" required></label>
<label>Password<input name="password" type="password" required></label>
<button type="submit">Connect &amp; start tracking</button>
</form>
<p class="foot">The agent validates against your server (health → login → API key), saves <code>agent.toml</code> next to this executable and starts relaying window + idle activity. The API key is stored there and never shown again.</p>
</main>
</body>
</html>
"#;

const SAVED_TEMPLATE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Activity Timer — setup saved</title>
<style>
:root{color-scheme:dark}
*{box-sizing:border-box}
body{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#0b0e14;color:#e6e9f0;font:15px/1.5 system-ui,"Segoe UI",sans-serif;padding:24px}
.card{width:100%;max-width:480px;background:#121623;border:1px solid #232a3d;border-radius:14px;padding:26px 30px;box-shadow:0 12px 40px rgba(0,0,0,.45)}
h1{margin:0;font-size:20px;color:#4ade80}
p{margin:10px 0;font-size:14px;color:#c3ccdd}
.hint{color:#77839a;font-size:12px}
a{color:#5b8cff}
</style>
<meta http-equiv="refresh" content="2;url=/status">
</head>
<body>
<main class="card">
<h1>✓ Setup saved — tracking started</h1>
<p>Logged in as <strong>__USER__</strong> on __HOST__:__PORT__.</p>
__KEYNOTE__
<p class="hint">This PC now relays window + idle activity to your server under that account. Opening the status page…</p>
<p><a href="/status">Open the status page →</a></p>
</main>
</body>
</html>
"#;

/// The setup form page. `error` renders a failure banner; host/port are
/// re-populated after a failed submit (password/API key never are). The per-run
/// CSRF nonce rides as a hidden field (§20.2 A6).
pub fn setup_page(error: Option<&str>, host: &str, port: &str, nonce: &str) -> String {
    let error_block = match error {
        Some(msg) => format!(r#"<div class="err">{}</div>"#, html_escape(msg)),
        None => String::new(),
    };
    SETUP_TEMPLATE
        .replace("__ERROR__", &error_block)
        .replace("__HOST__", &html_escape(host))
        .replace("__PORT__", &html_escape(port))
        .replace("__NONCE__", &html_escape(nonce))
}

/// Post-save confirmation. Shows WHO owns the data + whether a key was
/// auto-created — never the key itself (§17.2 security).
pub fn saved_page(username: &str, key_created: bool, host: &str, port: u16) -> String {
    let keynote = if key_created {
        "A new API key was created for this device and stored in <code>agent.toml</code>. It is never shown again — manage or revoke it from the server UI (Settings → API keys)."
    } else {
        "Your existing API key was verified and stored in <code>agent.toml</code>."
    };
    SAVED_TEMPLATE
        .replace("__USER__", &html_escape(username))
        .replace("__HOST__", &html_escape(host))
        .replace("__PORT__", &port.to_string())
        .replace("__KEYNOTE__", keynote)
}

/// Minimal error/notice page (rate limit, write failure).
pub fn message_page(message: &str) -> String {
    format!(
        r#"<!doctype html>
<html lang="en">
<head><meta charset="utf-8"><title>Activity Timer — agent</title>
<style>
:root{{color-scheme:dark}}
body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#0b0e14;color:#e6e9f0;font:15px/1.5 system-ui,"Segoe UI",sans-serif;padding:24px}}
.card{{max-width:480px;background:#121623;border:1px solid #232a3d;border-radius:14px;padding:26px 30px}}
.err{{background:#2a1620;border:1px solid #7a2c3f;color:#ff9db1;border-radius:9px;padding:10px 12px;font-size:13px}}
a{{color:#5b8cff}}
</style></head>
<body><main class="card"><p class="err">{}</p><p><a href="/setup">Back to setup →</a></p></main></body>
</html>"#,
        html_escape(message)
    )
}

/// Post-setup status page (§17.4 — NOT a dashboard). Static shell; vanilla JS
/// polls the agent's own /health every ~5 s and fills the cards. No charts, no
/// new endpoints, no server round-trips from the browser.
pub const STATUS_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Activity Timer — agent status</title>
<style>
:root{color-scheme:dark}
*{box-sizing:border-box}
body{margin:0;min-height:100vh;background:#0b0e14;color:#e6e9f0;font:15px/1.5 system-ui,"Segoe UI",sans-serif;padding:28px}
main{max-width:860px;margin:0 auto}
h1{margin:0;font-size:20px}
h1 span{color:#7c8aa5;font-weight:500;font-size:15px}
.sub{margin:6px 0 20px;color:#9aa7bd;font-size:13px}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(240px,1fr));gap:12px}
.stat{background:#121623;border:1px solid #232a3d;border-radius:12px;padding:13px 15px}
.label{display:block;font-size:11px;text-transform:uppercase;letter-spacing:.07em;color:#77839a;margin-bottom:5px;font-weight:700}
.value{font-size:16px;font-weight:600}
.hint{display:block;margin-top:4px;color:#77839a;font-size:12px}
.ok{color:#4ade80}.bad{color:#f87171}
.foot{margin-top:18px;color:#77839a;font-size:12px}
a{color:#5b8cff}
</style>
</head>
<body>
<main>
<h1>Activity Timer <span>· agent status</span></h1>
<p class="sub">Local agent health — the full dashboard (analytics, history, categories) lives on your main server.</p>
<div class="grid">
<div class="stat"><span class="label">Server</span><span class="value" id="server">…</span><span class="hint" id="server-host"></span></div>
<div class="stat"><span class="label">Queued events</span><span class="value" id="queued">…</span><span class="hint">waiting to relay (offline-safe)</span></div>
<div class="stat"><span class="label">Paused</span><span class="value" id="paused">…</span><span class="hint">server-side pause toggle</span></div>
<div class="stat"><span class="label">Device</span><span class="value" id="device">…</span><span class="hint" id="device-meta"></span></div>
<div class="stat"><span class="label">Memory (RSS)</span><span class="value" id="rss">…</span><span class="hint">budget &lt; ~20 MB (§16.1)</span></div>
<div class="stat"><span class="label">CPU / wakeups — last min</span><span class="value" id="cpu">…</span><span class="hint">near-idle target: &lt; 1 ms CPU, &lt; 10 wakeups</span></div>
<div class="stat"><span class="label">Agent port</span><span class="value" id="port">…</span><span class="hint">set this as <code>agent_port</code> in your browser extension</span></div>
<div class="stat"><span class="label">Version</span><span class="value" id="version">…</span><span class="hint" id="updated"></span></div>
</div>
<p class="foot">This page polls the agent's own <code>/health</code> every 5 s — nothing else. <a href="/setup">Re-run setup →</a></p>
</main>
<script>
function $(id){return document.getElementById(id)}
async function poll(){
  try{
    const r = await fetch('/health',{cache:'no-store'});
    const h = await r.json();
    $('server').textContent = h.server_reachable ? 'reachable ✓' : 'unreachable ✗';
    $('server').className = 'value ' + (h.server_reachable ? 'ok' : 'bad');
    $('server-host').textContent = h.server_host ? h.server_host + ':' + h.server_port : '';
    $('queued').textContent = h.queued_events;
    $('paused').textContent = h.paused ? 'yes — tracking suspended' : 'no';
    $('device').textContent = h.device_id;
    $('device-meta').textContent = (h.hostname||'') + ' · ' + (h.os||'') + ' · ' + (h.tz_name||'');
    $('rss').textContent = h.rss_kb != null ? (h.rss_kb/1024).toFixed(1) + ' MB' : '…';
    $('cpu').textContent = h.cpu_ms_last_min + ' ms CPU · ' + h.wakeups_last_min + ' wakeups';
    $('port').textContent = h.local_port;
    $('version').textContent = h.version;
    $('updated').textContent = 'updated ' + new Date().toLocaleTimeString();
  }catch(e){
    $('server').textContent = 'agent unreachable ✗';
    $('server').className = 'value bad';
  }
}
poll();
setInterval(poll, 5000);
</script>
</body>
</html>
"#;

// ---------------------------------------------------------------------------
// Tests: rate limiter, TOML writer, validation sequences (fake server)
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod fake_server {
    //! A tiny canned HTTP server for the setup-validation tests: health 200,
    //! login (password "wrong" → 401), /auth/me (session token or atk-good*
    //! key → 200 admin), POST /api/v2/keys → 201 with a fixed secret.

    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;

    pub const AUTO_KEY: &str = "atk_auto_generated_secret_value";

    /// Spawn a fake server on an ephemeral loopback port. Handles up to 8
    /// connections then exits (tests use far fewer). Returns host + port.
    pub fn spawn() -> (String, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            for conn in listener.incoming().take(8) {
                if let Ok(stream) = conn {
                    let _ = thread::spawn(move || handle(stream)).join();
                }
            }
        });
        ("127.0.0.1".to_string(), port)
    }

    fn handle(mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());

        // Request head up to the blank line.
        let mut head = String::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            head.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }

        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();

        let mut auth = String::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                match name.trim().to_ascii_lowercase().as_str() {
                    "authorization" => auth = value.trim().to_string(),
                    "content-length" => content_length = value.trim().parse().unwrap_or(0),
                    _ => {}
                }
            }
        }

        let mut body = vec![0u8; content_length];
        if content_length > 0 {
            use std::io::Read;
            let _ = reader.read_exact(&mut body);
        }
        let body = String::from_utf8_lossy(&body).into_owned();

        let bearer = auth.strip_prefix("Bearer ").unwrap_or("").to_string();

        let (status, payload): (&str, String) = if path.starts_with("/api/v2/health") {
            ("200 OK", r#"{"ok":true,"version":"fake"}"#.to_string())
        } else if path == "/api/v2/auth/login" && method == "POST" {
            if body.contains(r#""password":"wrong""#) {
                ("401 Unauthorized", r#"{"error":{"message":"invalid username or password"}}"#.to_string())
            } else {
                (
                    "200 OK",
                    r#"{"token":"tok-test","expires_ms":0,"user":{"id":1,"username":"admin","role":"admin"}}"#
                        .to_string(),
                )
            }
        } else if path == "/api/v2/auth/me" {
            if bearer == "tok-test" || bearer.starts_with("atk-good") {
                ("200 OK", r#"{"user":{"id":1,"username":"admin","role":"admin"}}"#.to_string())
            } else {
                ("401 Unauthorized", r#"{"error":{"message":"unauthorized"}}"#.to_string())
            }
        } else if path == "/api/v2/keys" && method == "POST" {
            (
                "201 Created",
                format!(r#"{{"id":1,"name":"agent-fakehost","prefix":"atk_fake","key":"{AUTO_KEY}"}}"#),
            )
        } else {
            ("404 Not Found", r#"{"error":{"message":"not found"}}"#.to_string())
        };

        let resp = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        let _ = stream.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::FileConfig;

    fn input(host: &str, port: u16) -> SetupInput {
        SetupInput {
            server_host: host.to_string(),
            server_port: port,
            api_key: String::new(),
            username: "admin".to_string(),
            password: "admin".to_string(),
        }
    }

    #[test]
    fn rate_limiter_blocks_after_max_within_window() {
        let limiter = RateLimiter::new(3, Duration::from_secs(60));
        assert!(limiter.allow());
        assert!(limiter.allow());
        assert!(limiter.allow());
        assert!(!limiter.allow(), "4th attempt within the window must be blocked");
    }

    #[test]
    fn rate_limiter_window_expires() {
        let limiter = RateLimiter::new(2, Duration::from_millis(120));
        assert!(limiter.allow());
        assert!(limiter.allow());
        assert!(!limiter.allow());
        std::thread::sleep(Duration::from_millis(160));
        assert!(limiter.allow(), "attempts older than the window must not count");
    }

    #[test]
    fn config_toml_matches_the_file_config_schema() {
        let mut cfg = crate::config::unit_test_config();
        cfg.server_host = "my.server.example".to_string();
        cfg.server_port = 5699;
        cfg.api_key = "atk_abc123".to_string();
        cfg.device_id = Some("dev-xyz".to_string());
        cfg.local_port = 5701;

        let text = config_toml(&cfg);
        // deny_unknown_fields: parsing succeeding proves the exact schema.
        let parsed: FileConfig = toml::from_str(&text).expect("written TOML must parse as FileConfig");
        assert_eq!(parsed.server_host.as_deref(), Some("my.server.example"));
        assert_eq!(parsed.server_port, Some(5699));
        assert_eq!(parsed.api_key.as_deref(), Some("atk_abc123"));
        assert_eq!(parsed.device_id.as_deref(), Some("dev-xyz"));
        assert_eq!(parsed.local_port, Some(5701));
        assert_eq!(parsed.idle_threshold_secs, Some(180));
        assert_eq!(parsed.idle_poll_active_secs, Some(2));
        assert_eq!(parsed.idle_poll_idle_secs, Some(30));
        assert_eq!(parsed.safety_poll_secs, Some(20));
    }

    #[test]
    fn write_agent_toml_roundtrips_to_disk() {
        let dir = std::env::temp_dir().join(format!("activity-timer-agent-setup-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.toml");

        let mut cfg = crate::config::unit_test_config();
        cfg.api_key = "atk_roundtrip".to_string();
        write_agent_toml(&path, &cfg).expect("write agent.toml");

        let text = std::fs::read_to_string(&path).unwrap();
        let parsed: FileConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.api_key.as_deref(), Some("atk_roundtrip"));
        // device_id "auto" is written explicitly when unset.
        assert_eq!(parsed.device_id.as_deref(), Some("auto"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn agent_toml_path_points_next_to_the_exe() {
        let path = agent_toml_path();
        assert_eq!(path.file_name().and_then(|s| s.to_str()), Some("agent.toml"));
    }

    #[tokio::test]
    async fn validation_fails_when_server_unreachable() {
        // Bind + drop a listener to grab a definitely-closed port.
        let port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let err = validate_setup(&input("127.0.0.1", port), "testhost").await.unwrap_err();
        assert!(err.message.contains("not reachable"), "got: {}", err.message);
    }

    #[tokio::test]
    async fn validation_fails_on_bad_credentials() {
        let (host, port) = fake_server::spawn();
        let mut form = input(&host, port);
        form.password = "wrong".to_string();
        let err = validate_setup(&form, "testhost").await.unwrap_err();
        assert!(err.message.contains("credentials"), "got: {}", err.message);
    }

    #[tokio::test]
    async fn validation_auto_creates_key_when_field_empty() {
        let (host, port) = fake_server::spawn();
        let outcome = validate_setup(&input(&host, port), "testhost").await.expect("validation must succeed");
        assert_eq!(outcome.api_key, fake_server::AUTO_KEY);
        assert!(outcome.key_created);
        assert_eq!(outcome.username, "admin"); // shown so the user sees who owns the data
    }

    #[tokio::test]
    async fn validation_verifies_pasted_key() {
        let (host, port) = fake_server::spawn();
        let mut form = input(&host, port);
        form.api_key = "atk-good-key-123".to_string();
        let outcome = validate_setup(&form, "testhost").await.expect("validation must succeed");
        assert_eq!(outcome.api_key, "atk-good-key-123"); // pasted key kept as-is
        assert!(!outcome.key_created);
        assert_eq!(outcome.username, "admin");
    }

    #[tokio::test]
    async fn validation_fails_when_pasted_key_rejected() {
        let (host, port) = fake_server::spawn();
        let mut form = input(&host, port);
        form.api_key = "atk-bad".to_string(); // /auth/me with this bearer → 401 in the fake server
        let err = validate_setup(&form, "testhost").await.unwrap_err();
        assert!(err.message.contains("rejected"), "got: {}", err.message);
    }

    #[test]
    fn html_escaping_is_applied_to_user_visible_text() {
        let page = setup_page(Some("<script>alert(1)</script>"), "\"quoted\"", "5600", "nonce123");
        assert!(!page.contains("<script>alert(1)</script>"));
        assert!(page.contains("&lt;script&gt;"));
        assert!(page.contains("&quot;quoted&quot;"));
    }

    // -----------------------------------------------------------------------
    // §20.2 A6: setup CSRF gate + nonce
    // -----------------------------------------------------------------------

    #[test]
    fn nonce_is_32_hex_chars_and_unique_per_run() {
        let a = generate_nonce();
        let b = generate_nonce();
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn csrf_gate_accepts_matching_nonce_and_loopback_origins() {
        let nonce = generate_nonce();
        // Browser form POST from our own page (Origin present, loopback).
        assert!(check_setup_csrf(Some(&nonce), &nonce, Some("http://127.0.0.1:5600"), None).is_ok());
        assert!(check_setup_csrf(Some(&nonce), &nonce, None, Some("http://localhost:5600/setup")).is_ok());
        // Headerless client (curl): the nonce alone gates.
        assert!(check_setup_csrf(Some(&nonce), &nonce, None, None).is_ok());
    }

    #[test]
    fn csrf_gate_rejects_wrong_or_missing_nonce() {
        let nonce = generate_nonce();
        assert!(check_setup_csrf(None, &nonce, None, None).is_err(), "missing nonce must be rejected");
        assert!(check_setup_csrf(Some("forged"), &nonce, None, None).is_err());
    }

    #[test]
    fn csrf_gate_rejects_cross_site_origins() {
        let nonce = generate_nonce();
        assert!(check_setup_csrf(Some(&nonce), &nonce, Some("http://evil.example"), None).is_err());
        assert!(check_setup_csrf(Some(&nonce), &nonce, None, Some("http://localhost.evil.example/setup")).is_err());
    }

    #[test]
    fn loopback_origin_detection() {
        assert!(is_loopback_origin("http://127.0.0.1:5600"));
        assert!(is_loopback_origin("http://localhost:5600/setup"));
        assert!(is_loopback_origin("http://[::1]:5600"));
        assert!(!is_loopback_origin("http://evil.example"));
        assert!(!is_loopback_origin("http://localhost.evil.example"));
        assert!(!is_loopback_origin("http://127.0.0.1.evil.example"));
        assert!(!is_loopback_origin("null"), "sandboxed-iframe origin must not pass");
    }

    #[test]
    fn setup_form_embeds_the_csrf_nonce() {
        let page = setup_page(None, "127.0.0.1", "5600", "abc123");
        assert!(page.contains(r#"name="csrf" value="abc123""#));
    }

    // -----------------------------------------------------------------------
    // §20.2 A7: char-safe truncate (panic=abort safety)
    // -----------------------------------------------------------------------

    #[test]
    fn truncate_bytes_never_splits_a_char() {
        assert_eq!(truncate_bytes("abc", 64), "abc"); // under the cap → unchanged
        // 3-byte chars: byte 64 lands MID-char (boundaries at 6+3i → 63, 66 …).
        // String::truncate would panic here (fatal under panic=abort); the helper
        // must walk back to the last boundary (63) instead.
        let tricky = format!("agent-{}", "会".repeat(30)); // 6 + 90 bytes total
        let t = truncate_bytes(&tricky, 64);
        assert_eq!(t.len(), 63, "must cut at the last char boundary ≤ 64");
        assert!(std::str::from_utf8(t.as_bytes()).is_ok());
        // 2-byte chars: byte 64 happens to be a boundary — still valid output.
        let two_byte = format!("agent-{}", "é".repeat(40));
        let t2 = truncate_bytes(&two_byte, 64);
        assert!(t2.len() <= 64 && std::str::from_utf8(t2.as_bytes()).is_ok());
    }

    #[test]
    fn saved_page_never_contains_the_key() {
        let page = saved_page("admin", true, "127.0.0.1", 5699);
        assert!(page.contains("Setup saved"));
        assert!(page.contains("admin"));
        assert!(!page.contains("atk_"), "the API key must never be echoed back");
    }

    #[test]
    fn status_page_polls_health() {
        assert!(STATUS_PAGE.contains("/health"));
        assert!(STATUS_PAGE.contains("setInterval(poll, 5000)"));
        // §17.4 fields present in the shell.
        for id in ["server", "queued", "paused", "device", "rss", "cpu", "port", "version"] {
            assert!(STATUS_PAGE.contains(&format!("id=\"{id}\"")), "status page missing #{id}");
        }
    }
}