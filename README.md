# Time Usage Tracker

A local-first activity tracker (ActivityWatch-style) rebuilt in **Rust**: one small
binary tracks your desktop apps and websites, stores everything locally in SQLite,
and serves a modern **dark-mode** web dashboard at `http://127.0.0.1:5600`.
Browser extensions for **Librewolf** (Firefox/Gecko) and **Opera** (Chromium) feed
website activity into the same server. Nothing ever leaves your PC — the server
binds to loopback only.

## Local agent — `activity-timer-agent.exe` (download & run)

The client–server tracker ships a small Windows agent you simply **download and
double-click** (ActivityWatch-style). It tracks desktop apps + idle time, caches
everything locally in SQLite, and relays batches to your main server under your own
account. No installer, no dependencies — one exe (~2 MB), loopback-only HTTP,
< ~20 MB RAM, near-idle CPU (§16 budgets). Built with the **GUI subsystem**
(`windows_subsystem = "windows"`): double-click or autostart opens **no console
window** — the system-tray icon is the only UI.

### Get it

- **Download:** grab `activity-timer-agent.exe` from the repo's Releases page
  (`aaryan-d/time-keep-`). `.github/workflows/release.yml` builds it on every `v*`
  tag and attaches the exe to the release. Keep it in a stable folder, e.g.
  `%LOCALAPPDATA%\ActivityTimer\`.
- **Build from source:** `cargo build --release` inside `agent\` →
  `agent\target\release\activity-timer-agent.exe` (Windows x86_64 only — Win32 watchers).

### First run — the setup page

Run the exe with no saved config (`agent.toml` nowhere and no `--api-key`). It prints
the URL **and opens your browser** at `http://127.0.0.1:5600/setup` — a one-page form:

| Field | Meaning |
|---|---|
| Server host / port | Your Activity Timer server (validated live: health → login) |
| API key | Optional — **leave empty and the agent creates one automatically** for this device |
| Username / password | Your server account — after login the page shows who owns the data |

On submit the agent validates against the real server contract (health → login →
me → API key), writes `agent.toml` **next to the exe**, records `setup_done` in its
local DB, applies the config in-process, and starts relaying immediately — no
restart. The API key is never shown again. Events land under the logged-in user:
the relay carries `Bearer atk_...` and the server scopes ingest to that key's owner.

CLI precedence is unchanged (`--server-host/--server-port/--api-key/...` still
override the file); passing `--api-key` (or having any `agent.toml`) skips setup mode.

### Status page

After setup, `http://127.0.0.1:5600/` (or `/status`) shows one minimal page — server
reachable + host:port, queued events, paused, device id/hostname/OS/tz, efficiency
metrics from `/health` (`rss_kb`, `cpu_ms_last_min`, `wakeups_last_min`), agent port +
version. It polls the agent's own `/health` every 5 s; no charts, no dashboard
(analytics live on the main server). The displayed **agent port** is what you set as
`agent_port` in the browser extensions.

### Tray icon

The agent lives in the system tray (raw `Shell_NotifyIcon` FFI — a hidden message-only
window on its own thread; zero CPU/wakeups while idle). Right-click menu:

| Item | Action |
|---|---|
| **Open status page** | opens `http://127.0.0.1:<port>/status` in your browser |
| **Pause tracking / Resume tracking** | sticky local pause — the server pause poller won't override it until you resume here (server-side pause still wins over resume) |
| **Quit** | graceful shutdown (same path as Ctrl+C); the icon is removed cleanly |

### Autostart & upgrades

On a successful setup save the agent registers itself under
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (value `ActivityTimerAgent`,
pointing at its own exe) so it starts hidden at every logon — per-user, no admin
rights. Manage it from the CLI (registers/removes, then exits):

```powershell
.\activity-timer-agent.exe --register-autostart
.\activity-timer-agent.exe --remove-autostart
```

Equivalent manual removal:
`reg delete "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v ActivityTimerAgent /f`.
Or use a Startup-folder shortcut instead:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1          # install
powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1 -Remove  # remove
```

The script resolves the exe at `-Exe` → `%LOCALAPPDATA%\ActivityTimer\` → repo build
path and creates a hidden-window Startup-folder shortcut. **Upgrades preserve setup:**
`agent.toml` + `db/` live next to the exe — replacing the exe in the same folder keeps
your configuration and local cache. Re-open `/setup` any time to change server/account.

## Features

- **Real app names** — Win32 foreground-window tracking reports "Adobe Photoshop",
  not a generic "browser" label (case-insensitive exe→app map + fallback;
  `taskmgr.exe` → **Task Manager**).
- **Meaningful site names** — browsing `github.com` shows **"GitHub"** via the
  browser extension (domain→brand map, server-side enrichment).
- **Browser cancel-out** — while the browser extension is actively posting web events
  (last ingest within ~120 s), the agent suppresses the generic browser app row:
  browser time is attributed to the extension's website entries, never double-counted
  as a "Chrome"/"Firefox" row. When the extension goes quiet, browsers are tracked
  normally again.
- **Idle detection** — AFK gaps after a configurable no-input threshold (default 180 s).
- **Auto-retention** — events older than N days are purged automatically at startup
  and daily (default 90). ActivityWatch has no retention; this is built in.
- **Dark dashboard** — live current-activity card with ticking timer, day summary
  bars (top apps/sites), 24 h timeline chart, 7-day week view, settings dialog,
  pause-tracking toggle. Vanilla JS, no dependencies, embedded in the binary.
- **Heartbeat merge** — repeated heartbeats for the same activity fold into one
  growing event instead of spamming rows (ActivityWatch semantics).
- **Single binary, low footprint** — UI assets embedded via rust-embed; SQLite WAL
  with batched writes on a dedicated writer thread.

## Build

Requires Rust (MSVC toolchain on Windows):

```powershell
cargo build --release
```

Produces `target\release\time-tracker.exe` (~1.8 MB, zero runtime dependencies).

## Run

```powershell
.\target\release\time-tracker.exe
```

| Flag | Default | Meaning |
|---|---|---|
| `--port <PORT>` | `5600` | HTTP port (binds to 127.0.0.1 only) |
| `--data-dir <DIR>` | `./data` | Directory for `events.db` |
| `--retention-days <N>` | `90` | Auto-purge events older than N days (min 1) |
| `--idle-threshold <SECS>` | `180` | Idle (AFK) threshold, 60–600 s |

Example: `.\target\release\time-tracker.exe --port 5600 --data-dir .\data --retention-days 90 --idle-threshold 180`

Settings persist in the DB — CLI flags override stored values on that run; the
dashboard's settings dialog (or `PUT /api/v1/config`) changes them permanently.
Press **Ctrl+C** for a graceful shutdown: buffered events are flushed and SQLite
is closed cleanly.

Open the dashboard: **http://127.0.0.1:5600**

## Deploy with Docker (server)

The server ships as `doomboom/activitytimer:latest` (Docker Hub). It binds
`0.0.0.0:5600` inside the container and keeps its SQLite DB in `/data`.

> **Runtime identity — no manual ownership commands needed.** The image
> self-fixes the data dir at startup, exactly like the official postgres/mysql/redis
> images: the entrypoint starts as root, creates `/data` and `chown -R`s it to the
> app user **10001:10001** (`activitytimer`), then drops privileges via `setpriv`
> before exec'ing the server. The server process runs as 10001:10001, so SQLite can
> create `server.db` (+ the `-wal`/`-shm` sidecars) even on a root-owned bind mount —
> no host-side `chown`/`setfacl` step. A clear error is printed only if `/data` is
> still unwritable after the automatic fix (read-only mount or NFS root_squash).

### docker-compose.yml

```yaml
services:
  activitytimer:
    image: doomboom/activitytimer:latest
    container_name: activitytimer
    restart: unless-stopped
    ports:
      - "18445:5600"
    volumes:
      - /mnt/apps/apps/activitytimer:/data   # ONE volume; DB lives in /data/server.db
```

```bash
docker compose up -d                         # nothing else — ownership self-fixes
curl http://localhost:18445/api/v2/health           # {"ok":true,…}
```

Open `http://<your-server>:18445` and log in with the bootstrapped `admin/admin`
(change it immediately). No environment/API-key variables are needed — API keys
are created inside the web UI per user. Restarting or recreating the container
never resets `/data`: the DB (and WAL sidecars) persist across restarts.

## API (v1)

All timestamps/durations are epoch **milliseconds**. Server binds to 127.0.0.1 only;
CORS is permissive on `/api/v1/*` so extensions can post from their random origins.

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/v1/current` | Live activity: `{type, app, title, exe, url, domain, site, since_ms, duration_ms}` |
| GET | `/api/v1/buckets` | List buckets `[{id, name, type}]` |
| POST | `/api/v1/buckets/:id/events` | Batch ingest `{"events":[{timestamp_ms, duration_ms, data}]}` → `{inserted, merged}`; auto-creates bucket; heartbeat-merges the bucket's last event when timestamp+data match |
| GET | `/api/v1/buckets/:id/events?start_ms=&end_ms=&limit=` | Read events (overlap semantics, clipped) |
| DELETE | `/api/v1/buckets/:id/events?start_ms=&end_ms=` | Delete events → `{deleted}` |
| GET | `/api/v1/summary?start_ms=&end_ms=` | Aggregates for a range (default: today): `total_ms`, `idle_ms`, `by_app[]`, `by_site[]`, `timeline[]` |
| GET | `/api/v1/info` | Version, port, retention, idle threshold, paused, buckets |
| PUT | `/api/v1/config` | Update `{retention_days, idle_threshold_secs, paused}` → updated info |
| GET | `/api/v1/health` | `{"ok":true}` |
| GET | `/` | Dashboard UI (embedded) |

Buckets (auto-created on first event): `aw-watcher-window` (apps), `aw-watcher-afk`
(idle), `aw-watcher-web` (websites — posted by the browser extensions). Browser
events are sent as `{url, title}`; the server enriches them with `domain` and `site`.

## Data location & retention

- Events live in `<data-dir>\events.db` (default `.\data\events.db`) — SQLite in
  **WAL mode** (`synchronous = NORMAL`, batched inserts every ~5 s or 100 rows,
  passive WAL checkpointing). You may also see `events.db-wal` / `events.db-shm`
  sidecar files; they are part of normal operation.
- **Retention**: at startup and every 24 h, events older than `retention_days`
  (default 90) are deleted automatically, so the DB never grows forever. Change it
  in the dashboard settings or with `--retention-days`.

## Browser extensions (Librewolf + Opera)

One shared codebase, two MV3 manifests — details in [`extension/README.md`](extension/README.md).

1. Build the loadable folders:
   ```powershell
   powershell -ExecutionPolicy Bypass -File extension\build-extension.ps1
   ```
2. **Librewolf**: open `about:debugging#/runtime/this-firefox` → *Load Temporary
   Add-on…* → pick `extension\firefox\manifest.json`. (Temporary add-ons unload on
   restart — re-load after restarts.)
3. **Opera**: open `opera://extensions` → enable *Developer mode* → *Load unpacked*
   → select `extension\chrome\`.

The extension posts website events to the **local agent** at
`http://127.0.0.1:<agent_port>/api/v1/buckets/aw-watcher-web/events`. Every event
carries `data.browser` (Librewolf / Opera / Firefox / Edge / Chrome) so browser-directed
website time is labeled per brand — Librewolf is detected case-insensitively (official
builds emit `LibreWolf`, some distro builds `librewolf`). The agent port is configurable
via the `storage.local` key `agent_port` (default 5600 — set it to the port shown on
the agent's status page; non-default ports must also be covered by the manifest's
`host_permissions`, see [`extension/README.md`](extension/README.md)). If the agent is
down it buffers events locally and retries with backoff. The toolbar popup shows
current activity + today's totals.

## Autostart at logon

**Option A — Startup-folder shortcut (simplest).** Use the helper script:

```powershell
# install (idempotent — re-run to refresh)
powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1

# remove
powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1 -Remove
```

It creates `Activity Timer Agent.lnk` in your Startup folder (`shell:startup`)
pointing at the agent exe — resolved as `-Exe` → `%LOCALAPPDATA%\ActivityTimer\` →
the repo build path — with a hidden window. No `--data-dir` is passed by default:
`agent.toml` + `db/` live next to the exe, so upgrades preserve setup (pass
`-DataDir <dir>` for dev builds if you want the DB elsewhere). Manual equivalent:
press `Win+R`, type `shell:startup`, and drop a shortcut to the exe there.

**Option B — Task Scheduler ("at logon" task).** Run in `cmd`:

```bat
schtasks /Create /TN "Time Tracker" /SC ONLOGON /F /TR "\"E:\projects\time usage tracker\target\release\time-tracker.exe\" --data-dir \"E:\projects\time usage tracker\data\""
```

Remove with:

```bat
schtasks /Delete /TN "Time Tracker" /F
```

## How it stores data

SQLite in WAL mode with a single dedicated writer thread (separate reader
connection, so queries never block ingests) and reused prepared statements. Events
are buffered and committed in one transaction every ~5 s or 100 rows — cheap writes,
non-blocking reads, crash-safe (`synchronous = NORMAL` + WAL).

## Performance notes

- One self-contained exe (~1.8 MB) — no Electron, no Python, no runtime installs.
- Single tokio worker thread; Win32 polling is a handful of syscalls per second.
- Designed for < 30 MB RAM and negligible CPU (typical footprint is far lower).

## Notes

- **Dark mode only** in v1 (`color-scheme: dark`); a light theme is a possible later addition.
- Known deviations from ActivityWatch: epoch-ms instead of ns; SQL-backed summary
  instead of a query language; `summary.total_ms` counts app + website time and may
  overlap (the UI labels it "tracked time").
