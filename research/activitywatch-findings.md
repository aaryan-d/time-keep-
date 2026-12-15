# ActivityWatch Source Research — Findings for the Rust Rewrite

Research date: 2026-12-15. Sources cloned shallowly under `research/activitywatch` (monorepo + submodules at commit `75a6024`), plus `research/aw-webui` and `research/aw-watcher-web` (separate repos). All paths below are relative to `research/activitywatch/` unless prefixed `research/`.

## 1. Architecture & components

The monorepo is a set of git submodules. Two server generations exist:

- **`aw-server`** (Python, legacy): Flask + flask-restx, uses `aw-datastore` (Peewee SQLite/memory). Deprecated in favor of the Rust server. Routes in `aw-server/aw_server/rest.py`, API logic in `api.py`.
- **`aw-server-rust`** (Rust, **current default**): a Cargo workspace — `aw-server` (Rocket web app), `aw-datastore` (rusqlite), `aw-models`, `aw-query`, `aw-transform`, `aw-sync` (multi-device sync), `aw-client-rust`, and nested submodule `aw-webui` (Vue UI). This is the closest reference for our rewrite.

Watchers (Python processes that POST to the server):
- `aw-watcher-window` — active window tracking (Windows/Linux/macOS).
- `aw-watcher-afk` — idle/AFK detection.
- `aw-watcher-input` — keyboard/mouse/gamepad input counts.
- `aw-watcher-web` (separate repo) — browser tab tracking via browser extension.

Support apps: `aw-qt` (tray/manager), `aw-tauri` (desktop shell), `aw-notify` (notifications), `aw-client` (Python client library used by watchers — note: **not** the UI; the UI is `aw-webui`).

Defaults: server binds `127.0.0.1:5600` (`aw-server-rust/aw-server/src/config.rs` `default_address`/`default_port`; testing mode uses 5666). DB lives in the user data dir (`.../activitywatch/aw-server-rust`).

## 2. REST API & data model (aw-server-rust)

Routes are mounted in `aw-server-rust/aw-server/src/endpoints/mod.rs` (`build_rocket`):

| Endpoint | Handler | Notes |
|---|---|---|
| `GET /api/0/info` | `server_info` | hostname, version, testing, profile, device_id |
| `GET /api/0/buckets/` | `buckets_get` | map id → Bucket |
| `GET/POST/DELETE /api/0/buckets/<id>` | `bucket_get/new/delete` | create body `{client,hostname,type}`; `hostname:"!local"` resolved server-side + injects device_id; delete takes `?force=1` |
| `GET /api/0/buckets/<id>/events?start&end&limit` | `bucket_events_get` | RFC3339 params, events clipped to range |
| `GET /api/0/buckets/<id>/events/<event_id>` | `bucket_events_get_single` | ranked below `/events/count` to avoid route collision |
| `GET /api/0/buckets/<id>/events/count?start&end` | `bucket_event_count` | |
| `POST /api/0/buckets/<id>/events` | `bucket_events_create` | bulk insert; rejects negative durations (400) |
| `POST /api/0/buckets/<id>/heartbeat?pulsetime=<f>` | `bucket_events_heartbeat` | merge-or-insert; rejects negative/non-finite pulsetime |
| `DELETE /api/0/buckets/<id>/events/<event_id>` | `bucket_events_delete_by_id` | |
| `POST /api/0/buckets/<id>/events/delete` | `bucket_events_delete_many` | body `{"ids":[...]}`, max 10 000 ids, returns count |
| `GET /api/0/buckets/<id>/export` (+ `_get_csv`) | export CSV/JSON | |
| `POST /api/0/query?cache=<bool>` | `query` | body `{timeperiods:[...], query:[...]}` |
| `POST /api/0/import` (JSON + form), `GET /api/0/export` | import/export | |
| `GET/POST/DELETE /api/0/settings` | settings | key-value store |
| `/` + `/css,/js,/fonts,/static,/dark.css,/logo.png,/manifest.json` | static | embedded web UI (RustEmbed, folder `$AW_WEBUI_DIR`) or `--webpath`; `custom_static` mounts `/pages/<name>` |

Middleware/fairings: `cors` (rocket_cors), `extension_cors` (see §7), `hostcheck` (DNS-rebinding protection — validates Host header against localhost/127.0.0.1/::1, mirrors Python `rest.py:host_header_check`), `apikey` (optional `Authorization: Bearer <api_key>`, all `/api/*` except `/info`). JSON error catchers for 400/404/422.

**Data model** (`aw-server-rust/aw-models/src/`):
- `Bucket` (`bucket.rs`): `id` (string, convention `<client>_<hostname>`, e.g. `aw-watcher-window_<hostname>`), `type` (e.g. `currentwindow`, `afkstatus`, `web.tab.current`), `client`, `hostname`, `created`, `data` (JSON map), `metadata.start/end` (bucket time span), `events` (only for import/export).
- `Event` (`event.rs`): `id: Option<i64>` (assigned by server; setting it on insert *replaces* that event), `timestamp` (RFC3339 UTC = event start), `duration` (f64 seconds, nanosecond precision, default 0), `data` (arbitrary JSON map). Endtime = timestamp + duration (`calculate_endtime`).
- Bucket types used by watchers: `currentwindow` with data `{app, title}`; `afkstatus` with data `{status: "afk"|"not-afk"}`; `web.tab.current` with `{url, title, audible, incognito, tabCount, ...}`.

**Heartbeat merge** (`aw-transform/src/heartbeat.rs::heartbeat`): merges only when (a) `data` is exactly equal, (b) `last.timestamp <= heartbeat.timestamp`, (c) `heartbeat.timestamp <= last.endtime + pulsetime`. Result spans min(start)..max(end); the server then **replaces the last event row** (`datastore.rs::replace_last_event`) and returns the merged event with the original id. Non-mergeable → insert as new event. This is how duplicate events are avoided: watchers re-send the same data every poll, and the server folds them into one growing event.

**Client-side queue** (`aw-client/aw_client/client.py::heartbeat`): watchers call `heartbeat(bucket, event, pulsetime, queued=True)`. The client pre-merges locally (`heartbeat_merge`), only commits a merged heartbeat once its duration reaches `commit_interval`, and retries failed requests via a request queue — so watchers survive server downtime.

**"Current activity"**: `GET /api/0/buckets/<id>/events/<last_id>` returns the latest event. The UI instead builds a full query — `aw-client/aw_client/queries.py::fullDesktopQuery` — over `timeperiods`: merges window events by `["app","title"]` and `["app"]`, category events by `$category`, `sum_durations`, and browser events via `split_url_events` → merge by `url`/`$domain`. Query language lives in `aw-server-rust/aw-query/src/` (lexer/parser/grammar/interpret/functions: `and/or/not`, `bucket`, `event_keyval`, `timeinterval`, `sort_by_duration`, `merge_events_by_keys`, `limit_events`, `sum_durations`, `split_url_events`, ...).

**Query cache** (`endpoints/query_cache.rs`, `endpoints/mod.rs`): results for periods ended >10 min ago are cached in memory; writes invalidate by event range; a separate read-only `reader` datastore + `flush_lock` keeps WAL reads fresh; `query_timeout_secs` default 300 (503 when exceeded).

## 3. SQLite storage (aw-datastore)

`aw-server-rust/aw-datastore/src/datastore.rs`:
- Tables (v0→v1): `buckets(id INTEGER PK AUTOINCREMENT, name TEXT UNIQUE, type, client, hostname, created, data TEXT)`; `events(id PK, bucketrow INTEGER FK→buckets.id, starttime INTEGER, endtime INTEGER, data TEXT)` — **times stored as nanoseconds since epoch** (chrono range 1677–2262 enforced via `event_nanos`/`filter_nanos`). v4 adds `key_value(key PK, value, last_modified)`.
- Migration versions tracked by `PRAGMA user_version` (`NEWEST_DB_VERSION = 6`); `_infer_db_version` recovers version for restored DBs. v5 replaces single-column indexes with composite `events(bucketrow, starttime DESC, endtime)`; v6 adds `events(bucketrow, endtime, starttime DESC)` for recent-interval reads. `events_source()` + `prefer_endtime_index()` pick the index by bucket time span selectivity.
- Event query SQL (`get_events_inner`): `WHERE bucketrow=? AND endtime>=? AND starttime<=? ORDER BY starttime DESC, endtime ASC, id ASC LIMIT ?` — overlap semantics, events clipped to the query range.
- Concurrency: all DB access goes through a **single worker thread** (`worker.rs`, `request_channel.rs`); `Datastore` is a cheap channel handle, so heartbeats never queue behind slow queries. `ServerState` holds `write_lock`/`flush_lock` mutexes (poison-tolerant via `lock_ignoring_poison`) to serialize read-modify-write sequences. `buckets_cache` + `buckets_signature` detect external bucket changes cheaply. `recovery.rs` handles corrupted DBs.

## 4. Windows window tracking (aw-watcher-window)

`aw-watcher-window/aw_watcher_window/windows.py` (pywin32 + wmi):
- `get_active_window_handle()` → **`GetForegroundWindow`** (win32gui).
- `get_app_path(hwnd)` → **`GetWindowThreadProcessId`** → pid → **`OpenProcess(PROCESS_QUERY_INFORMATION=0x0400)`** → **`GetModuleFileNameEx(process, 0)`**; app name = `basename(path)`.
- **Fallback for elevated processes** (where OpenProcess fails): WMI `SELECT Name/ExecutablePath FROM Win32_Process WHERE ProcessId=...` (`get_app_name_wmi`, module-level `c = wmi.WMI()`).
- `get_window_title(hwnd)` → **`GetWindowText`**. Note: **`GetClassName` is NOT used on Windows** — class-name derivation is Linux-only (`xlib.py::get_window_class` via WM_CLASS).
- **UWP handling**: if app == `applicationframehost.exe` (`FRAME_HOST_APP`), enumerate child windows (`EnumChildWindows`) and pick the child whose pid differs from the host pid → real app name; keep host name if that fails (`lib.py::get_current_window_windows`).
- Edge cases: `hwnd == 0` (UAC prompt, lock screen, secure desktop) → poll skipped, no heartbeat (`lib.py`). App/title fall back to `"unknown"`. Error backoff up to 60 s on sustained failures; parent-death detection (`os.getppid() == 1`).
- Loop (`main.py::heartbeat_loop`): `poll_time` default **1.0 s** (`config.py`); event = `Event(timestamp=now_utc, data={app,title})` with `pulsetime = compute_pulsetime(poll_time) = max(poll_time*1.5, poll_time+1)` (jitter slack, issue #1177). Excluded windows (privacy filter / `exclude_apps` regex) are skipped entirely and the **next** heartbeat uses `pulsetime=0` so a short excluded visit can't be merged into the preceding event (privacy leak fix). `exclude_titles` redacts title to `"excluded"` and drops `url`.

## 5. AFK detection (aw-watcher-afk)

`aw-watcher-afk/aw_watcher_afk/windows.py` (ctypes):
- **`GetLastInputInfo`** (user32, `LastInputInfo{cbSize, dwTime}` — 32-bit tick) + **`GetTickCount64`** (kernel32, avoids 49.7-day overflow). `seconds_since_last_input` computes `((tick & 0xFFFFFFFF) - dwTime) & 0xFFFFFFFF` (mod-2³² wrap handling) and treats a diff near 2³² as "input ahead of tick" (`_MAX_INPUT_AHEAD_MS = 60 s`) → 0.
- `is_screen_locked()` returns `False` on Windows (TODO: `WTSQuerySessionInformation`) — a known gap.
- Thresholds (`config.py`): **timeout = 180 s**, **poll_time = 5 s** (testing: 20/1); `assert timeout >= poll_time`.
- Event model (`afk.py`): bucket `aw-watcher-afk_<hostname>`, type `afkstatus`, data `{"status": "afk"|"not-afk"}`; `ping()` sends `Event(timestamp, duration, data)` with `pulsetime = timeout + poll_time`, queued. Transitions: becomes AFK when idle ≥ timeout **or** locked (`afk_start = last_input`, or `now` when lock-triggered); returns when unlocked and idle < timeout. Two pings per transition (second at `+1 ms`) guarantee the latest event is retrievable; `last_input` clamped to `not_afk_start + 1 ms` to prevent out-of-order events (issue #61). While AFK, heartbeats continue with `duration = now - start`.
- Linux/macOS instead use pynput keyboard/mouse listeners (`listeners.py`) with held-key de-dupe (`_HELD_KEY_MAX_AGE = 300 s`); Windows uses GetLastInputInfo. `aw-watcher-input` separately logs input counts (presses, clicks, deltaX/Y, scroll).

## 6. Retention / cleanup

**There is no automatic retention anywhere in the codebase** (grep for `retention` finds only CI artifact settings). Data grows indefinitely; cleanup is manual:
- `DELETE /api/0/buckets/<id>?force=1` (deletes bucket + events), `DELETE .../events/<id>`, `POST .../events/delete` (bulk, ≤10k ids).
- `aw-sync/src/legacy_clean.rs` + `dedupe.rs`: one-off cleanup of duplicate events / staging DBs (sync feature only).
- `aw-datastore/src/recovery.rs`: corrupt-DB recovery, not deletion.
- Implication: retention is a feature *we* must add (AW has no equivalent).

## 7. Browser extension approach (aw-watcher-web)

`research/aw-watcher-web/src/` — one TS codebase, templated manifests (`{{chrome}}`/`{{firefox}}`/`{{safari}}` in `manifest.json`): Chrome/Safari MV3 service worker, Firefox MV2 persistent background script. Permissions: `tabs`, `alarms`, `notifications`, `activeTab`, `storage`; Firefox host permissions `http://127.0.0.1:5600/api/*` (+5666), Chrome `<all_urls>`.
- Heartbeat triggers (`background/heartbeat.ts`): `browser.alarms` (interval `config.heartbeat.intervalInSeconds`, pulsetime = interval + 20), `tabs.onActivated`, `tabs.onUpdated` (url/title/groupId changes on the *active* tab only). `helpers.ts::getActiveWindowTab` finds the active window's tab.
- Event data: `{url (punycode-decoded), title, audible, incognito, tabCount, profile?, tab_group?, tab_group_color?}`; bucket `aw-watcher-web-<hostname>` (hostname fetched from `GET /api/0/info`), type `web.tab.current` (`background/client.ts::getBucketId/ensureBucket`).
- Reliability: serialized heartbeat queue (promise chain) preserves order; tab snapshot taken at event time (`lookupTabAtEventTime`) so a slow server backlog doesn't misattribute tabs.
- Server-side scoping (`aw-server-rust/.../endpoints/extension_cors.rs`): Firefox gives every extension a random `moz-extension://` origin, so the server allowlists the wildcard but **narrows it** to `GET /api/0/info`, `POST /api/0/buckets/aw-watcher-web-<id>`, and `POST .../heartbeat` (403 otherwise, enforced on request + response). Chrome Web Store origin is CORS-allowlisted.

## 8. UI structure (aw-webui, Vue 3)

`research/aw-webui/src/` — embedded into the server binary at build time (RustEmbed `$AW_WEBUI_DIR`; `--webpath` override; missing-UI placeholder page). Views (`src/views/`): `Home.vue` (timeline dashboard), `Timeline.vue`, `Bucket.vue`, `Buckets.vue` (manage/delete buckets), `Graph.vue`, `Report.vue`/`WorkReport.vue`, `Search.vue`, `Stopwatch.vue`, `Trends.vue`, `QueryExplorer.vue`, `TimespiralView.vue`, `AISummaryView.vue`, `Alerts.vue`. Settings views (`src/views/settings/`): `Theme.vue` (dark mode), `CategorizationSettings.vue`, `PrivacyFilterSettings.vue`, `TimelineDurationSettings.vue`, `DaystartSettings.vue`, `ColorSettings.vue`, `LandingPageSettings.vue`, etc. Visualizations (`src/visualizations/`): `TimelineBarChart.vue`, `PeriodUsage.vue` (sunburst), `CategoryTree.vue`, `EventList.vue`, `TimelineEventList.vue`, `TimelineInspect.vue`, `Timespiral.vue`, `Summary.vue`, `Calendar.vue`, `ForceGraph.vue`, `SunburstClock/Categories.vue`, `TopBucketData.vue`. Dark mode via `dark.css` served at `/dark.css`. Status surfaces: `WatcherLivenessBanner.vue`, `NoticeHost.vue`.

## 9. What to emulate vs what to improve (our Rust rebuild: axum + rusqlite + windows crate)

**Emulate (proven designs worth keeping):**
1. Event/bucket model: `timestamp` (RFC3339 UTC start) + `duration` (f64 s), endtime derived; bucket id `<client>_<hostname>`; type strings `currentwindow`/`afkstatus`/`web.tab.current`.
2. Heartbeat merge semantics (data-equality + pulsetime window, replace-last-event) — this is the core anti-duplicate mechanism; port `aw-transform::heartbeat` logic almost verbatim.
3. Watcher loop with pulsetime slack `max(poll_time*1.5, poll_time+1)` and client-side pre-merge/queue for offline resilience.
4. Windows API chain: `GetForegroundWindow` → `GetWindowThreadProcessId` → `OpenProcess(0x0400)` → `GetModuleFileNameEx`; WMI/CIM fallback for elevated processes (the `windows` crate has no WMI — shell out to `Get-CimInstance Win32_Process` or cache pid→name); UWP `ApplicationFrameHost` child-window resolution; `hwnd==0` skip.
5. AFK: `GetLastInputInfo` + `GetTickCount64` with mod-2³² arithmetic and input-ahead guard; defaults 180 s / 5 s.
6. SQLite schema: nanosecond `starttime`/`endtime`, composite indexes `(bucketrow, starttime DESC, endtime)` + endtime-first index; single writer worker + read-only reader connection (WAL) so queries don't block heartbeats; `key_value` table for settings.
7. Endpoint surface + JSON error shape, host-header check, optional API key, extension-origin scoping.
8. Embedded web UI (RustEmbed pattern → `rust-embed` in axum; dark mode via CSS variable/`dark.css`).

**Improve (gaps / where our stack differs):**
1. **Retention**: AW has none — add a configurable purge job (delete events older than N days, per-bucket) as a first-class feature.
2. Framework: AW uses Rocket; we use axum — keep the REST shape, map routes to axum handlers; consider `tokio` + a dedicated rusqlite writer thread (or sqlx with a write mutex) mirroring the worker-thread design.
3. Query language: AW's bespoke `aw-query` expression language is heavy; consider SQL-backed aggregation endpoints (or keep `/api/0/query` compat only if we want drop-in watcher compatibility).
4. Window tracking edge cases AW misses: taskbar/Shell windows report as `explorer.exe` (no special-casing); `GetClassName` unused on Windows — using it (plus `GetWindowLong` style flags) could classify tooltips/menus/desktop as non-activity; no virtual-desktop awareness. Also cache pid→app-name to avoid per-poll `OpenProcess`/WMI cost.
5. AFK screen lock: AW returns `False` on Windows — implement via `WTSQuerySessionInformation`/session state so lock counts as AFK.
6. Browser extensions for Librewolf/Opera: AW's single codebase targets Firefox MV2 (Librewolf = Gecko → use the Firefox build; note Librewolf's localhost access caveats) and Chrome MV3 (Opera = Chromium → use the Chrome build; Opera requires enabling local-address access). Reuse the `tabs`/`alarms`/`onActivated`/`onUpdated` trigger design and the serialized-queue + snapshot-at-event-time reliability pattern; keep the server's narrowed extension CORS scope.
7. Packaging: consider a single binary embedding server + watchers + UI (aw-tauri pattern) instead of AW's multi-process Python setup.
