# Time Usage Tracker

A local-first activity tracker (ActivityWatch-style) rebuilt in **Rust**: one small
binary tracks your desktop apps and websites, stores everything locally in SQLite,
and serves a modern **dark-mode** web dashboard at `http://127.0.0.1:5600`.
Browser extensions for **Librewolf** (Firefox/Gecko) and **Opera** (Chromium) feed
website activity into the same server. Nothing ever leaves your PC — the server
binds to loopback only.

## Features

- **Real app names** — Win32 foreground-window tracking reports "Adobe Photoshop",
  not a generic "browser" label (friendly exe→app name map + fallback).
- **Meaningful site names** — browsing `github.com` shows **"GitHub"** via the
  browser extension (domain→brand map, server-side enrichment).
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

> **Runtime identity — read this first.** The container runs as a **non-root
> user with UID/GID 10001:10001** (`activitytimer`). The host directory you
> mount at `/data` **must be owned by (or writable for) `10001:10001`**, or
> SQLite cannot create `server.db` (+ the `-wal`/`-shm` sidecars) and the
> container exits with `unable to open database file`. A `chmod` **inside**
> the container cannot fix host-side ownership/ACLs — fix it on the host, once:

```bash
# TrueNAS / Linux — exact one-time fix (container UID/GID = 10001:10001):
chown -R 10001:10001 /mnt/apps/apps/activitytimer
# …or keep root ownership and grant the container user via ACL:
setfacl -R -m u:10001:rwx /mnt/apps/apps/activitytimer
```

The image's entrypoint pre-flight check verifies `/data` is writable before
starting and prints this exact hint when it isn't — you never see a raw
SQLite error.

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
chown -R 10001:10001 /mnt/apps/apps/activitytimer   # one-time, see above
docker compose up -d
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

The extension posts website events to the running server automatically; if the
server is down it buffers events locally and retries with backoff. The toolbar
popup shows current activity + today's totals.

## Autostart at logon

**Option A — Startup-folder shortcut (simplest).** Use the helper script:

```powershell
# install (idempotent — re-run to refresh)
powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1

# remove
powershell -ExecutionPolicy Bypass -File scripts\autostart.ps1 -Remove
```

It creates `Time Tracker.lnk` in your Startup folder (`shell:startup`) pointing at
the built exe, with an explicit `--data-dir` and a hidden window. Manual equivalent:
press `Win+R`, type `shell:startup`, and drop a shortcut to
`target\release\time-tracker.exe` there.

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
