# Changelog

## v2 — client–server rebuild (latest: v2.2.3)

Local-first activity tracker: a Windows agent and browser extensions feed a Dockerized
server with auth, analytics, and a colorful-dark responsive dashboard.

### Server
- **Auth** — argon2 login, session logout, `/auth/me`; bootstrapped admin on first run.
- **Admin** — user management (list / create / set password / delete with cascade).
- **API keys** — per-user `atk_...` keys; secret returned once, revocable; never in listings.
- **Ingest** — `POST /api/v2/ingest`: batched per-device relay with heartbeat merge-on-ingest.
- **Analytics** — current / summary / timeline, daily stacked bars, calendar heatmap,
  category→app→site sunburst, day/week/month trends, weekly insights, JSON/CSV export.
- **Idle clip** — AFK gaps clipped out of tracked durations.
- **Categories** — priority-ordered rule set + manual tags + goals with progress evaluation.
- **Device toggle** — per-device enable/disable; disabled devices' events are ignored.
- **Timezone** — per-device timezone offset drives day boundaries; merged default in settings.
- **Pause** — effective pause state with optional expiry (`until_ms`).
- **Media playback tracking** — `aw-watcher-media` bucket records playback sessions
  (title / site / platform / media_type). Analytics add `media_ms` + `by_media`,
  `type:"media"` timeline segments, an additive `/current` now-playing field, weekly
  `top_media`, and export title/site columns. Web rows on a media tab are flagged
  `data.media` and excluded from site/total time, so playback counts exactly once even
  while the user browses elsewhere. A 45 s stale window keeps the now-playing chip lit
  between heartbeats without inflating stored durations.

### Local agent (`activity-timer-agent.exe`)
- Single Windows .exe (~2 MB), loopback-only HTTP, SQLite WAL local cache, near-idle CPU.
- **GUI subsystem** — `windows_subsystem = "windows"`: double-click/autostart opens no
  console window; stdio silenced to NUL when launched without a console (terminal
  launches keep normal output). The tray icon is the only UI.
- **Setup site** — first run opens `/setup`: server validation → login → auto-created API key
  → `agent.toml` beside the exe; post-setup status page at `/` (`/status`).
- **Tray** — system-tray icon via raw Shell_NotifyIcon FFI (hidden message-only window,
  zero idle cost): *Open status page*, *Pause/Resume tracking* (sticky local pause),
  *Quit* (graceful shutdown).
- **Autostart** — idempotent HKCU Run-key registration (value `ActivityTimerAgent`):
  automatic on successful setup save; `--register-autostart` / `--remove-autostart`
  manage it from the CLI.
- **Browser cancel-out** — while the extension is actively posting web events (within
  ~120 s), the window watcher suppresses the generic browser app row so browser time
  goes to the extension's website entries; extension quiet → browsers tracked normally.
- **Media idle suppression** — while media events arrive (within ~120 s), the idle
  watcher suppresses idle transitions, so podcast/video playback counts as media time,
  not idle. The local summary gains a media arm and subtracts per-device media intervals
  from the idle union (mirrors the server). Media events pass through verbatim.
- **Name fix** — `taskmgr.exe` maps to "Task Manager" (case-insensitive exe→app map).
- **Efficiency** — `/health` exposes `rss_kb`, `cpu_ms_last_min`, `wakeups_last_min`
  (60 s sampler; wakeups = instrumented counter proxy); idle detection with
  configurable threshold.
- Relays batches to the server (~10 s or ≥50 rows) under the setup user's key; buffers when down.

### Browser extensions
- **Librewolf + Zen** (Gecko/Firefox build) and **Opera** (Chromium build) — one shared
  codebase, two manifests, no dependencies.
- **Browser brand** — every event carries `data.browser` (Librewolf / Opera / Firefox / Edge /
  Chrome / Browser) so browser-directed site time is labeled per brand. Librewolf UA
  detection is case-insensitive (`LibreWolf` official builds vs `librewolf` in some
  distro builds); check order matters — Opera/Zen UAs also contain "Firefox"/"Chrome".
- Heartbeat merge (same timestamp+data folds into one growing event), event buffering with
  exponential backoff when the agent is down, configurable agent port via `storage.local`
  `agent_port` (default 5600, live retarget on change; non-default ports need matching
  manifest `host_permissions`).
- **Media detection** — audible-tab discovery plus YouTube rich metadata (video title,
  play/pause/ended) emit `aw-watcher-media` playback sessions; web rows on a media tab
  are flagged `data.media` (excluded from site totals). Sessions stay open while the
  browser window loses focus, so a podcast keeps counting while the user works elsewhere.
  No new permissions; YouTube `v=` identity survives seek-induced `&t=` churn.
- Dark popup widget: current activity + today's totals from the agent.

### Deployment
- Docker image `doomboom/activitytimer:latest` — entrypoint self-fixes `/data` ownership to
  app user 10001:10001 and drops privileges (postgres-style); no manual chown needed.
- `docker-compose.yml` — one data volume, no env vars, bootstrap `admin/admin`.

### UI
- Colorful-dark dashboard: vivid 16-hue palette for apps/sites/categories, idle muted gray.
- Responsive layout with breakpoints down to phone widths; lazy chart rendering.
- Device list with per-device toggle and timezone display; category chips, goals, settings.