# Getting Started — Activity Timer

A local-first activity tracker: a small Windows **agent** tracks desktop apps and idle
time, browser **extensions** track websites, and everything is stored locally and
relayed to your own **server** (Docker). Nothing leaves your PC except the batches you
send to your server.

**Order of setup:** server (Docker) → agent → browser extensions. The agent is the
hub: extensions post to it, it caches locally, and relays to the server.

---

## 1. Agent — download & run (`activity-timer-agent.exe`)

- **Download:** grab `activity-timer-agent.exe` from the Releases page —
  <https://github.com/aaryan-d/time-keep-/releases>. Keep it in a stable folder, e.g.
  `%LOCALAPPDATA%\ActivityTimer\`.
- **Run:** double-click it. It's built with the **GUI subsystem** — no console window
  ever opens; the browser opens automatically at the setup page. (Build from source:
  `cargo build --release` inside `agent\`.)

### First run — the `/setup` page

One form, four fields:

| Field | Meaning |
|---|---|
| Server host / port | Your Activity Timer server (e.g. `127.0.0.1:18445` for a local Docker deploy). Validated live: health → login |
| API key | Optional — **leave empty and the agent creates one automatically** for this device |
| Username / password | Your server account — after login the page shows who owns the data |

On submit the agent writes `agent.toml` **next to the exe**, records setup done, and
starts relaying immediately — no restart. Events land under the logged-in user.

### Status page & tray icon

- After setup, `http://127.0.0.1:5600/` (`/status`) shows server reachability, queued
  events, paused state, device id/hostname/OS/tz, efficiency metrics (`rss_kb`,
  `cpu_ms_last_min`, `wakeups_last_min`), and the **agent port** — that's the port you
  set as `agent_port` in the browser extensions.
- The agent lives in the **system tray**. Right-click menu:
  - **Open status page** — opens `/status` in your browser
  - **Pause tracking / Resume tracking** — sticky local pause (server-side pause still
    wins over resume)
  - **Quit** — graceful shutdown; the icon is removed cleanly

### Autostart

On a successful setup save the agent registers itself under
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (value `ActivityTimerAgent`) so
it starts hidden at every logon — per-user, no admin rights. Manage it from the CLI
(registers/removes, then exits):

```powershell
.\activity-timer-agent.exe --register-autostart
.\activity-timer-agent.exe --remove-autostart
```

Manual equivalent: `reg delete "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v ActivityTimerAgent /f`.
A Startup-folder shortcut helper also exists: `scripts\autostart.ps1` (add `-Remove` to uninstall).

### Upgrades preserve setup

`agent.toml` + `db\` live next to the exe — replacing the exe in the same folder keeps
your configuration and local cache. Re-open `/setup` any time to change server/account.

---

## 2. Browser extensions (Librewolf, Zen, Opera)

One shared codebase, two builds. Extensions talk **only to the local agent** — never
directly to the server.

**Step 0 — build (always):**

```powershell
powershell -ExecutionPolicy Bypass -File extension\build-extension.ps1
```

Creates `extension\firefox\` (Librewolf **and Zen** — Zen is Gecko-based, same build)
and `extension\chrome\` (Opera).

**Prerequisite:** agent set up and running — `http://127.0.0.1:5600/health` returns
`"ok": true` (use your configured port / the status page).

### Librewolf + Zen (Gecko)

1. Open `about:debugging#/runtime/this-firefox` → **Load Temporary Add-on…** →
   select `extension\firefox\manifest.json`.
2. Pin the toolbar icon if needed (puzzle-piece → Manage extension).
3. **Restart caveat:** temporary add-ons are **removed when the browser restarts** —
   re-load after every restart. (Permanent install later = zip the folder, submit to
   AMO for signing.)

### Opera (Chromium)

1. Open `opera://extensions` → enable **Developer mode** → **Load unpacked** →
   select the `extension\chrome\` folder. Unpacked loads persist across restarts; after
   code changes just refresh the extension.
2. **Local-network-access note:** recent Chromium builds gate requests to local
   addresses. Extensions with explicit localhost `host_permissions` are normally exempt —
   if data isn't arriving, verify this setting for the extension.

### Agent port (optional)

Default is **5600**. If the agent's port differs, set it in the extension's debug
console: `browser.storage.local.set({ agent_port: <port> })` (Opera:
`chrome.storage.local`). Live changes take effect immediately. **Caveat:** the manifests
declare `host_permissions` for port 5600 only — a non-default port must be added to the
manifests and the build script re-run, or the browser blocks the requests.

### Verify (every browser)

1. Agent `GET /health` → `"ok": true`, `"server_reachable": true`.
2. Open a website → the toolbar **popup** shows it + today's totals (instant).
3. **Server-side:** the event appears in the server UI under your setup user within
   ~10 s (relay flush), with domain/site enrichment.

---

## 3. Server — Docker deploy

```bash
docker compose up -d
curl http://localhost:18445/api/v2/health     # {"ok":true,…}
```

- Image `doomboom/activitytimer:latest`, port **18445** (host) → 5600 (container).
- **One volume only:** host dir mounted at `/data`; SQLite lives in `/data/server.db`.
  Restarting/recreating never resets it.
- **Ownership self-fixes** (postgres-style): the entrypoint starts as root, chowns
  `/data` to app user `10001:10001`, then drops privileges — no manual `chown` needed,
  even on a root-owned bind mount.
- No env vars or API-key variables: the server **bootstraps `admin/admin`** on first
  run — open `http://<your-server>:18445`, log in, **change the password immediately**.
  API keys are created inside the web UI (or auto-created by the agent's setup page).

---

## 4. Troubleshooting

- **Relay not arriving:** check the agent's `/health` — `server_reachable` and
  `queued_events`. If the agent's own endpoints work but events never appear
  server-side, the relay is the suspect: verify `agent.toml` host/port/key. Events are
  never lost — the agent queues them locally (forwarded when the server comes back) and
  the extension buffers them when the agent is down (retried with backoff).
- **No browser app row while browsing (cancel-out):** expected behavior. While the
  extension is actively posting web events (last ingest within ~120 s), the agent
  suppresses the generic "Chrome"/"Firefox" app row — browser time is attributed to the
  extension's website entries, never double-counted. When the extension goes quiet,
  browsers are tracked normally again.
- **Browser-brand labeling:** every web event carries `data.browser` (Librewolf /
  Opera / Firefox / Edge / Chrome), so site time is labeled per brand
  ("Librewolf · YouTube"). Librewolf detection is case-insensitive (official builds
  emit `LibreWolf`, some distro builds `librewolf`), so both are recognized.
- **Local-network-access / privacy blocking:** if tab events don't arrive, check the
  browser's network/content-blocking settings. Opera: verify the local-network-access
  setting for the extension. Librewolf/Zen: hardened policy files can block extension
  network access — allowlist the extension id `time-usage-tracker@local.dev`. The
  extension's explicit `http://127.0.0.1:5600/*` / `http://localhost:5600/*`
  `host_permissions` are the exemption path.