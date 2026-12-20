# Activity Timer v2 — Master Plan (Single Source of Truth)

**Activity Timer** (formerly "Time Usage Tracker") is a client–server activity tracker written
entirely in **Rust**: a remotely hosted **main server** (SQLite, web UI + REST API, auth,
analytics), lightweight **local agents** on each PC (native window + idle tracking, extension
relay), and browser extensions (Librewolf + Opera) that feed tab events into the local agent.

This document replaces the v1 plan. The v1 completion summary is preserved in the appendix
(§12). The pinned v1 API contract (§13) is kept as reference where relevant.

---

## 1. Product identity & rename (requirement 1)

| Item | Value |
|---|---|
| Product / display name | **Activity Timer** |
| GitHub repo | `aaryan-d/time-keep-` (repo name stays `time-keep` — unchanged) |
| Rust binary name | `activity-timer` (server binary) and `activity-timer-agent` (agent binary) |
| Cargo crate | keep `time-keep` workspace name OR rename crates to `activity-timer-*`; pick one and be consistent. Recommended: workspace `time-keep`, binaries `activity-timer` / `activity-timer-agent`. |
| UI title / branding | "Activity Timer" everywhere in the web UI, page title, favicon, README |

No code rename work beyond binary names + UI strings; the repo URL is fixed.

---

## 2. v2 requirements (from user — all must be covered)

1. Rename to "Activity Timer" (repo stays `time-keep`; binary/display name = Activity Timer).
2. **Client–server architecture**: main server (remote, Rust) + local agent per PC (Rust, no UI)
   + browser extensions relaying to the local agent.
3. **Auth & multi-user**: one ADMIN (manages users, cannot see others' personal data) + PERSONAL
   logins (each user sees only their own data). Session tokens. Server binds `0.0.0.0` behind auth.
4. **API keys** per user/server so external AI agents can query the REST API for insights.
   Documented endpoints + key usage.
5. **UI v2 redesign**: colorful, NOT monochrome black-and-white; per-app/per-site/per-category
   color system; premium Whoop/Oura/Linear/Stripe-style polish; period tabs Today / Yesterday /
   Week / Month; dedicated ANALYTICS page (timeline bands, stacked bars, calendar heatmap,
   sunburst/treemap, trends) with granular filtering (app, site, category, device, custom range,
   search). **Theme direction: DECIDED = colorful dark** (dark base, vivid per-activity hues,
   glowing accents, gradients). UI skills `ui-ux-pro-max` / `frontend-design` must be loaded and
   applied during the UI phase.
6. Feature additions from `research/macos-trackers-features.md` (categories, tags, goals, reports,
   insights, focus/pause, idle improvements, device dimension, search) — prioritized in §8.
7. Detailed **Librewolf extension install guide** (§9).
8. **Git push** to `https://github.com/aaryan-d/time-keep-` as a final phase (§10), credentials noted.
9. **Implementation phases with sub-agent assignments** (§10). Rust everywhere, low RAM, SQLite.
10. Pinned v1 API contract kept as reference (§13); NEW server API contract defined explicitly (§5).

---

## 3. v2 architecture

```
                 ┌──────────────────────────────────────────────────────────┐
                 │  MAIN SERVER  (Rust, user's remote host, binds 0.0.0.0)  │
                 │  • axum + tokio + rusqlite (SQLite, WAL)                 │
                 │  • Auth: users (admin/user), session tokens, API keys    │
                 │  • Serves web UI (embedded, rust-embed) + REST API       │
                 │  • Ingest relay endpoint (agents POST event batches)     │
                 │  • Categorization/tags/goals/pause server-side           │
                 │  • Analytics aggregation (summary, timeline, heatmap,    │
                 │    sunburst, trends), exports, insights                  │
                 │  • Retention purge (per-user configurable)               │
                 └───────▲──────────────────────────▲───────────────────────┘
                         │ POST /api/v2/ingest     │  (batched, API key,
                         │ (batched events,        │   offline-retry queue)
                         │  device_id + user key)  │
        ┌────────────────┴──────────┐   ┌─────────┴──────────────────────┐
        │ LOCAL AGENT  (Rust, each  │   │  Browser extensions            │
        │ PC; no UI; low RAM)       │   │  Librewolf (Firefox MV3)       │
        │ • port of v1 window-watcher│  │  Opera (Chromium MV3)          │
        │ • port of v1 idle-watcher  │   │  role unchanged: export tab   │
        │ • localhost endpoint for   │   │  events to LOCAL agent only   │
        │   extensions (same shape   │   │  (no web interface needed)    │
        │   as v1 API)               │   └───────────────────────────────┘
        │ • forwards batches to main │
        │   server over HTTP w/API key│
        │ • config.toml: server host │
        │   + port + API key         │
        │ • /health tiny status JSON │
        └────────────────────────────┘
```

### 3.1 Main server (Phase 1, Q4SUB)

- New crate/binary `activity-timer-server` (or restructure `src/` into a workspace; keep v1
  code as the agent's foundation — see §3.2).
- Stack (unchanged from v1 research): axum 0.7, tokio (1–2 workers), rusqlite bundled (WAL,
  `synchronous=NORMAL`, single writer task + reader connection), rust-embed for UI, tower-http
  (CORS + rate-limit), serde. Target < ~50 MB RAM at idle (server serves many users; still small).
- Binds `0.0.0.0:5600` by default (configurable `--host/--port`). **All data endpoints require
  auth** (session token or API key). Public: `/`, `/assets/*`, `/api/v2/health`, `/api/v2/auth/*`.
- Auth storage: `users(id, username UNIQUE, password_hash, role, created_ms)`,
  `sessions(token_hash, user_id, created_ms, expires_ms)`, `api_keys(id, user_id, name,
  key_hash, prefix, created_ms, last_used_ms)`. Passwords: **argon2** (or `rust-argon2`);
  tokens/keys stored hashed, shown once.
- Multi-tenant: every event row carries `user_id` + `device_id`. Non-admin queries are scoped
  to the caller's `user_id` **in SQL** (never trust client-supplied user ids). Admin can list
  users and delete them but has **no endpoint that reads another user's events/summaries**
  (enforced: admin data endpoints operate on their own data only; user management endpoints
  are role-gated).
- Retention: per-user `retention_days` (default 90), nightly purge job (v1 logic, generalized).

### 3.2 Local agent (Phase 2, Q4SUB)

- New crate/binary `activity-timer-agent` — **port of v1's watchers** (window-watcher, idle-watcher,
  name maps, heartbeat merge, offline buffering) from `src/`, minus the UI serving.
- Local HTTP server on `127.0.0.1:5600` (default; configurable) exposing the **same v1-shaped
  endpoints** the extensions already speak (`POST /api/v1/buckets/:id/events`, `GET /api/v1/current`,
  `GET /api/v1/summary`) so extensions need minimal change — plus `GET /health` (tiny status:
  agent up, server reachable, pending queue size, paused flag).
- Agent keeps a **small local SQLite cache** (`agent.db`: recent events only, e.g. 7-day ring +
  offline forward queue) so `/current` and `/summary` answer instantly and nothing is lost when
  the server is unreachable. Minimal RAM target: < ~20 MB.
- **Forwarding**: buffer events → flush every ~10 s or ≥50 rows → `POST {server}/api/v2/ingest`
  with `Authorization: Bearer <api_key>` (agent's key). Heartbeat-merge happens server-side
  (v1 merge semantics, §13). On failure: persist to queue table, retry with backoff (1s→60s cap).
- Config `agent.toml` (gitignored; ship `agent.example.toml`):
  ```toml
  server_host = "my.server.example"
  server_port = 5600
  api_key     = "atk_..."          # per-user API key from the server UI
  device_id   = "auto"             # or explicit; auto-generated + persisted in agent.db
  local_port  = 5600
  idle_threshold_secs = 180
  ```
- CLI flags override: `--server-host --server-port --api-key --local-port --data-dir`.
- No UI required. Windows autostart script reused from v1 (`scripts/autostart.ps1`, renamed binary).

### 3.3 Browser extensions (Phase 4, Q4SUB)

- Role unchanged: Librewolf + Opera extensions export tab events **only to the LOCAL agent**
  (`http://127.0.0.1:5600/api/v1/buckets/aw-watcher-web/events`). No web interface in the
  extension; popup widget keeps working against the agent's `/current` + `/summary`.
- Changes needed: make the agent port configurable in `background.js` (default 5600, stored in
  `storage.local`); keep buffering/retry logic (now against the agent, which itself relays to the
  server). Manifests unchanged (Firefox `background.scripts` MV3 / Chromium `service_worker` MV3).
- Build script `extension/build-extension.ps1` still outputs `extension/firefox/` + `extension/chrome/`.

---

## 4. Data model (server SQLite)

Tables (all tenant-scoped by `user_id` where user data):

| Table | Columns | Notes |
|---|---|---|
| `users` | id, username UNIQUE, password_hash, role ('admin'\|'user'), created_ms, retention_days | argon2 hash |
| `sessions` | token_hash PK, user_id, created_ms, expires_ms | bearer token = random 32-byte hex; hashed at rest |
| `api_keys` | id, user_id, name, key_hash, prefix, created_ms, last_used_ms | key shown once at creation |
| `devices` | id (TEXT, agent-generated), user_id, hostname, os, last_seen_ms, created_ms | registered on first ingest |
| `buckets` | id TEXT (`aw-watcher-window` / `aw-watcher-afk` / `aw-watcher-web`), user_id, device_id, type, created_ms | AW-style ids, scoped per user+device |
| `events` | id INTEGER PK, bucket_id FK, user_id, device_id, starttime_ms, endtime_ms, data TEXT(JSON) | index `(user_id, bucket_id, starttime_ms DESC, endtime_ms)`; v1 merge-on-ingest semantics |
| `categories` | id, user_id, name, color, priority, match_field ('app'\|'exe'\|'title'\|'domain'\|'url_path'), match_type ('exact'\|'contains'\|'regex'), pattern | rule engine; applied at query time (retroactive for free) |
| `tags` | id, user_id, name, color | manual tags |
| `event_tags` | event_id, tag_id | many-to-many |
| `goals` | id, user_id, name, direction ('more'\|'less'), target_ms, target_kind ('category'\|'app'\|'site'\|'total'), target_ref, schedule (JSON: days/hours), created_ms | evaluated server-side |
| `settings` | user_id, key, value | retention_days, pause_until_ms, idle_threshold, etc. |

Event `data` shapes — identical to v1 (§13): app `{app,title,exe}`, browser `{url,domain,site,title}`,
idle `{status}`. Units: epoch **milliseconds** everywhere.

---

## 5. NEW server API contract (v2) — buildable spec

Base: `http://<host>:5600`. Auth: `Authorization: Bearer <session_token | api_key>` on all
`/api/v2/*` except `/health`, `/auth/*`. CORS: allow `*` on `/api/v2/*` (agents are server-side
clients; UI is same-origin). JSON errors: `{"error":{"code","message"}}`, 400/401/403/404/409/429.

### 5.1 Auth & sessions

| Method | Path | Body / params | Response | Notes |
|---|---|---|---|---|
| POST | `/api/v2/auth/login` | `{username, password}` | `200 {token, expires_ms, user:{id, username, role}}` | 401 on bad creds; rate-limited (5/min/IP) |
| POST | `/api/v2/auth/logout` | — | `200 {ok:true}` | deletes session |
| GET | `/api/v2/auth/me` | — | `{user:{id, username, role}}` | |

Session tokens: 32-byte random hex, hashed at rest, default expiry 7 days (configurable),
revocable via logout. UI stores token in `localStorage`.

### 5.2 Admin user management (role=admin only; 403 otherwise)

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v2/admin/users` | — | `[{id, username, role, created_ms, device_count, last_seen_ms}]` — metadata only, **no personal data** |
| POST | `/api/v2/admin/users` | `{username, password, role?}` | `{id, username, role}` (201; 409 on dup) |
| PUT | `/api/v2/admin/users/:id` | `{password?}` | updated user |
| DELETE | `/api/v2/admin/users/:id` | — | `{deleted:true}` (cascades their events/sessions/keys) |

**Privacy rule (hard):** admin has NO endpoint returning another user's events, summaries,
devices, categories, goals, or exports. Enforced in SQL scoping + route gating. (Mirrors Timing's
"team admins only see aggregate times" privacy model, but stricter: zero personal-data access.)

### 5.3 API keys (requirement 4 — external AI agents)

| Method | Path | Body | Response |
|---|---|---|---|
| GET | `/api/v2/keys` | — | `[{id, name, prefix, created_ms, last_used_ms}]` (never full secret) |
| POST | `/api/v2/keys` | `{name}` | `{id, key:"atk_<32-byte-hex>"}` — full key shown ONCE |
| DELETE | `/api/v2/keys/:id` | — | `{deleted:true}` |

**Key usage (document this in README + UI):** any `/api/v2/*` data endpoint accepts
`Authorization: Bearer atk_...` (or header `X-API-Key: atk_...`). Keys are scoped to the owning
user's data — an AI agent holding a user's key can query only that user's data. Example:
```
curl -H "Authorization: Bearer atk_..." \
  "http://my.server:5600/api/v2/summary?start_ms=...&end_ms=..."
```
This is the Activity Watch / Timing-MCP / ManicTime-MCP analogue: external agents (Claude, etc.)
pull summaries/trends/insights and produce analysis.

### 5.4 Ingest relay (agents → server)

| Method | Path | Body | Response |
|---|---|---|---|
| POST | `/api/v2/ingest` | `{device:{id, hostname, os}, events:[{bucket, timestamp_ms, duration_ms, data}]}` | `{inserted:n, merged:m, rejected:n}` |

- Auth: agent's API key. Auto-creates device + buckets on first sight.
- **Heartbeat merge on ingest** (v1 semantics, §13): same bucket + same timestamp + same data →
  extend last event's duration (`max(existing, incoming)`); else insert. Reject negative durations (400).
- Server enriches browser events (domain/site from URL) at ingest — same as v1.
- Idempotency: repeated batches are safe (merge semantics); agents may retry freely.

### 5.5 Data & analytics (user-scoped)

| Method | Path | Params | Response shape |
|---|---|---|---|
| GET | `/api/v2/current` | `device?` | `{type, app, title, url, domain, site, since_ms, duration_ms, device}` (live latest merged event) |
| GET | `/api/v2/summary` | `start_ms, end_ms, device?, category?, app?, site?, q?` | `{start_ms, end_ms, total_ms, idle_ms, by_app:[{name,ms}], by_site:[{name,domain,ms}], by_category:[{name,color,ms}], timeline:[{start_ms,end_ms,type,name}], devices:[{id,hostname,ms}]}` |
| GET | `/api/v2/timeline` | `start_ms, end_ms, device?, bucket?, category?` | merged intervals `[{start_ms, end_ms, type, name, color}]` (idle muted) |
| GET | `/api/v2/analytics/daily` | `start_ms, end_ms, category?` | `[{day_ms_date, total_ms, by_category:[{name,color,ms}]}]` — stacked-bar source |
| GET | `/api/v2/analytics/heatmap` | `start_ms, end_ms` | `[{date, total_ms, intensity}]` — calendar-heatmap source |
| GET | `/api/v2/analytics/sunburst` | `start_ms, end_ms` | tree `[{name, color, ms, children:[...]}]` (category→app→site) — sunburst/treemap source |
| GET | `/api/v2/analytics/trends` | `start_ms, end_ms, granularity=day\|week\|month, category?` | `[{period_start_ms, total_ms, by_category:{...}}]` |
| GET | `/api/v2/devices` | — | `[{id, hostname, os, last_seen_ms}]` |
| GET | `/api/v2/export` | `format=json\|csv, start_ms, end_ms, device?, category?` | file download (grouped-by-day rows for csv) |
| GET | `/api/v2/insights/weekly` | `week_start_ms?` | `{totals, top_apps, top_sites, top_categories, best_focus_hours, distraction_ms, deltas_vs_prev}` — RescueTime-style weekly summary, computed server-side; also consumed by AI agents |
| GET | `/api/v2/health` | — | `{ok:true, version}` (public) |
| GET | `/api/v2/info` | — | `{version, port, retention_days, paused, buckets, devices}` |

Aggregation is SQL-side (GROUP BY on starttime buckets), no aw-query language — same decision as v1.
Default range: today, local midnight (server TZ config `--tz` optional; default server-local).

### 5.6 Categories, tags, goals, pause (user-scoped CRUD)

| Method | Path | Body | Notes |
|---|---|---|---|
| GET/PUT | `/api/v2/categories` | `[{name, color, priority, match_field, match_type, pattern}]` | PUT replaces the rule set; applied at query/summary time (retroactive) |
| GET/POST/DELETE | `/api/v2/tags`, `/api/v2/tags/:id` | `{name, color}` | manual tags |
| POST | `/api/v2/events/:id/tags` | `{tag_id}` | attach tag to an event |
| GET/POST/PUT/DELETE | `/api/v2/goals` | `{name, direction, target_ms, target_kind, target_ref, schedule}` | + `GET /api/v2/goals/progress` → `[{goal, current_ms, pct, hit}]` |
| GET/PUT | `/api/v2/pause` | `{paused:bool, until_ms?}` | pause tracking; agents read it via `/health` and stop forwarding while paused (server also ignores ingest while paused, returning `{paused:true}`) |
| GET/PUT | `/api/v2/settings` | `{retention_days, idle_threshold_secs, day_start_hour}` | user settings |

---

## 6. Agent local contract (compat + health)

Agent (127.0.0.1:5600) keeps v1 shapes for extensions:

| Method | Path | Notes |
|---|---|---|
| POST | `/api/v1/buckets/:id/events` | batch ingest; agent caches locally + queues for server relay |
| GET | `/api/v1/current` | from local cache (fast, no server round-trip) |
| GET | `/api/v1/summary` | from local cache (last 24h) |
| GET | `/health` | `{ok, agent:"activity-timer-agent", version, server_reachable:bool, queued_events:n, paused:bool, device_id}` |
| GET | `/api/v1/health` | v1 alias `{ok:true}` (kept for old popup code) |

Pause: agent polls server `/api/v2/pause` (or receives push via ingest response) and stops
local capture while paused (watchers still run but emit nothing / mark paused).

---

## 7. UI v2 redesign (Phase 3, Q4SUB + UI skills)

**Theme — DECIDED (user confirmed): colorful dark.** Dark base, vivid per-app/per-site/per-category
hues, glowing accents, gradients, premium Whoop/Oura/Linear/Stripe-style polish. NOT monochrome
black-and-white. The v1 near-black + single-indigo palette is replaced.

- **Color system**: deterministic hue per app/site/category (hash → curated vivid palette, e.g.
  12–16 hues); category colors user-settable (categories table); idle = muted gray blocks;
  gradients/glows on cards and chart fills; consistent spacing/typography (Inter/system),
  card-based layout, subtle borders, depth via shadow not heavy chrome.
- **Load and apply skills `ui-ux-pro-max` and `frontend-design` during the UI phase** before
  writing CSS/components (per instruction #5).
- **Navigation**: header with brand "Activity Timer", period tabs **Today / Yesterday / Week / Month**,
  page tabs **Overview / Analytics / Settings** (+ Admin panel for admin role).
- **Overview page**: live current-activity hero card (ticking timer, category color), stat cards
  (tracked, idle, devices), top apps / top sites time bars, 24h timeline bands (idle muted),
  weekly mini-chart, insights card (weekly summary from API).
- **Analytics page** (dedicated, more graphs):
  - timeline bands (stacked category bands across the day),
  - stacked bars (daily totals split by category — `analytics/daily`),
  - calendar heatmap (`analytics/heatmap`),
  - sunburst / treemap (category→app→site — `analytics/sunburst`),
  - trends line/area chart (`analytics/trends`, granularity day/week/month).
  - **Granular filtering**: app, site, category, device, custom date range, keyword search —
    all feed every chart via query params.
- Charts: hand-rolled lightweight SVG (no heavy chart libs — keeps bundle small, matches v1 ethos);
  sunburst/treemap as SVG arcs/rects.
- Served embedded via rust-embed from the server binary (single-file distribution).
- Settings page: categories (rules + colors), tags, goals, pause toggle, retention, device list,
  API-key management (create/revoke, show-once), theme accent choice (optional).
- Admin page (role-gated): user list, add/delete user, reset password. Clearly labeled that
  personal data is never visible.

---

## 8. Feature additions from Part-1 research (prioritized — see research/macos-trackers-features.md §3)

**P1 (in v2):**
1. Categories with colors + priority-ordered matching rules (app/exe/title/domain/url-path;
   exact/contains/regex), retroactive at query time. [RescueTime/AW/ManicTime/Timing]
2. Pause / focus toggle (server flag; agents stop forwarding; UI button). [RescueTime/Clockify]
3. Goals + alerts (direction more/less × category/app/site/total; progress endpoint; notification
   on hit/at-risk — UI + API; enforcement/blocking deferred). [RescueTime]
4. Reports & export (JSON + CSV any range grouped by day/week; HTML timesheet view). [Timing/Toggl/AW]
5. Weekly/daily insight summaries (server-computed totals, top items, best focus hours,
   distraction count, week-over-week deltas). [RescueTime weekly summary + End-of-Day report]
6. Idle improvements: audible/active browser tab counts as active (AW rule); idle gaps stay
   visible + optional away-label; configurable threshold (have). [AW/Timing/ManicTime/Hikage]
7. Device dimension everywhere (register device on ingest; device filter on every endpoint;
   merged multi-device default view). [AW v0.14 / Timing group-by-device]
8. Keyword search over events (app/site/title within range). [RescueTime]

**P2 (v2.x):** auto-tag rules w/ retroactive re-tag (ManicTime); productivity score per app/category
(RescueTime pulse / Timing score); calendar heatmap; sunburst/treemap; manual/offline time entries
(Timing/RescueTime offline activity); print-styled PDF-via-browser reports.

**P3 (later / rejected):** focus-session site blocking (needs extension enforcement); MCP wrapper
over the API-key endpoints; team/org aggregate reporting; calendar-event integration; screenshots
(rejected — weight/privacy); keystroke counters (rejected — privacy/weight).

---

## 9. Librewolf extension install guide (detailed — requirement 7)

**Where the files live:** the `extension\` folder in the repo root contains the shared source
(`background.js`, `popup.*`, `manifest.firefox.json`, `manifest.chrome.json`,
`build-extension.ps1`). The build script produces two loadable folders:

```
extension\
├── background.js            (shared logic, browser ?? chrome)
├── popup.html / popup.js / popup.css
├── manifest.firefox.json    (Librewolf: MV3, background.scripts)
├── manifest.chrome.json     (Opera: MV3, service_worker)
├── build-extension.ps1
├── firefox\   ← build output: manifest.json + shared files (Librewolf)
└── chrome\    ← build output: manifest.json + shared files (Opera)
```

**Build step (always first):**
```powershell
cd "E:\projects\time usage tracker"
powershell -ExecutionPolicy Bypass -File extension\build-extension.ps1
```
This copies the right manifest as `manifest.json` into `extension\firefox\` and
`extension\chrome\` alongside the shared files.

**Load into Librewolf — step by step:**
1. Make sure the local agent is running (`activity-timer-agent.exe`) on `127.0.0.1:5600`
   (the extension posts tab events there; the agent relays to the main server).
2. Open Librewolf → address bar → `about:debugging#/runtime/this-firefox`.
3. Click **"Load Temporary Add-on…"**.
4. Navigate to the repo's `extension\firefox\` folder and select **`manifest.json`**
   (or any file inside the built `firefox/` folder).
5. The extension loads; click its toolbar icon to open the popup widget (current site + today's
   totals, read from the agent's `/current` + `/summary`).
6. Verify: open a website; the agent's `/health` or the popup should show the site; server-side,
   the event should appear after the agent's forward flush (~10 s).

**Important caveat (documented in v1):** temporary add-ons are **removed when Librewolf restarts** —
re-load after every restart. Permanent install later = zip the `firefox/` folder and submit to
AMO for signing (out of scope for v2; note it).

**Librewolf privacy notes (carried from v1 README):** `resistFingerprinting` / policy greppings do
not block fetches to `http://127.0.0.1:5600`; the extension declares explicit `host_permissions`
for localhost/127.0.0.1 on the agent port. If a hardened policy blocks extension network access,
allowlist the extension id.

**Opera (for completeness):** `opera://extensions` → Developer mode → **Load unpacked** →
`extension\chrome\` folder. Recent Chromium builds may gate local-address access; extensions with
explicit localhost `host_permissions` are normally exempt — verify if data isn't arriving.

**After code changes:** Librewolf `about:debugging` → reload/re-load the temporary add-on;
Opera → refresh icon on the extension.

---

## 10. Implementation phases & sub-agent assignments (requirement 9)

Rust everywhere, SQLite, low RAM. Phases run roughly in order; 3 and 4 can parallelize against
the pinned contracts (§5, §6).

| Phase | Scope | Assignee | Deliverable |
|---|---|---|---|
| **Phase 1 — MAIN SERVER** | New `activity-timer-server` crate: auth (users/sessions/API keys, argon2), admin user management, ingest relay w/ heartbeat merge + device registration, categories/tags/goals/pause/settings CRUD, analytics endpoints (summary/timeline/daily/heatmap/sunburst/trends/insights/export), retention, rust-embed UI stub, binds 0.0.0.0, rate limiting. Unit tests for merge + scoping + rule engine. | **Q4SUB** | server binary + `cargo test` green + live curl checks of §5 |
| **Phase 2 — LOCAL AGENT** | Port v1 `src/` watchers into `activity-timer-agent`: window + idle watchers, name maps, local SQLite cache + offline queue, forward-to-server batches w/ API key, `/health`, pause awareness, `agent.toml` + `agent.example.toml`, CLI flags, autostart script rename. | **Q4SUB** | agent binary + live relay test (agent→server ingest verified) |
| **Phase 3 — UI REDESIGN** | Colorful-dark design system; Overview + Analytics + Settings + Admin pages; period tabs; all charts (§7); filtering; API-key UI; load **ui-ux-pro-max** + **frontend-design** skills first. Replaces v1 dark-only UI. | **Q4SUB** (+ UI skills) | new embedded UI; visual review screenshot |
| **Phase 4 — EXTENSION RETARGET + Librewolf guide** | `background.js` port configurability (default 5600), popup against agent endpoints, rebuild firefx/chrome folders, write the §9 guide into extension README + plan. | **Q4SUB** | rebuilt extension folders + guide; node --check + manifest validation |
| **Phase 5 — GIT PUSH** | `git init` → add → commit → `branch -M main` → `remote add origin https://github.com/aaryan-d/time-keep-` → `push -u origin main`. | **orchestrator** | repo pushed; see §11 credential notes |

Integration check (after 1+2): extension → agent → server → UI end-to-end (events visible in
dashboard, merge counts correct, pause stops data, multi-device view works).

---

## 11. Git push phase (requirement 8) — commands + credentials

```powershell
cd "E:\projects\time usage tracker"
git init
git add .
git commit -m "Activity Timer v2: client-server tracker (server + agent + extensions)"
git branch -M main
git remote add origin https://github.com/aaryan-d/time-keep-
git push -u origin main
```

**Credential handling (note):**
- HTTPS push needs credentials: on Windows, **Git Credential Manager** pops a browser/GitHub
  login on first push (recommended). Alternative: a **Personal Access Token** (fine-grained,
  repo-scoped) used as the password — never commit it.
- Ensure `.gitignore` excludes: `data/`, `target/`, `agent.db`, `agent.toml` (contains the API
  key!), any `*.db`/`*.log`. Ship `agent.example.toml` instead.
- Repo name given by the user ends with a dash: `time-keep-`. Use it exactly as written; if the
  actual GitHub repo is `time-keep` (no trailing dash), adjust the remote URL before pushing.
- First push may require the repo to exist on GitHub (create `aaryan-d/time-keep-` first) or
  use `gh repo create` if `gh` is authenticated.

---

## 12. History: v1 (completed)

v1 "Time Usage Tracker" — local-first single-binary tracker — was fully implemented 2026-12-15:

- **Phase A core backend**: axum 0.7 + tokio + rusqlite 0.32 (bundled, WAL) + windows-sys 0.59 +
  rust-embed + tower-http CORS; 1.8 MB release binary, zero warnings, 26/26 tests. Dedicated
  std::thread writer + reader connection; heartbeat merge; batched flush; retention purge
  (startup + 24 h, default 90 d); window watcher (pid cache, shell/taskbar class filtering, UWP
  child-window resolution, hwnd==0 skip); idle watcher (GetLastInputInfo + GetTickCount64,
  mod-2³² wrap + input-ahead guard, 180 s default); names maps + server-side web-event enrichment.
- **Phase B dashboard UI**: vanilla-JS dark-only single page (1,441 lines): live current-activity
  hero card w/ ticking timer, date nav, tracked+idle stat cards, top apps/sites bars, 24h SVG
  timeline, 7-day week chart, settings dialog. Visual review passed (one banner bug fixed in D).
- **Phase C extensions**: shared `background.js` (259 lines) + popup widget + Firefox/Chromium
  MV3 manifests + build script; verified via node --check, manifest JSON validity, stubbed-API
  runtime smoke test.
- **Phase D integration/packaging**: banner fix verified live; graceful Ctrl+C shutdown;
  root README; `scripts/autostart.ps1`; extension↔server payload cross-check; live E2E 15/15;
  1.81 MB binary, zero warnings, 26/26 tests.
- Known v1 gaps carried forward (to fix/keep in v2): `summary.total_ms` may overlap app+browser
  (label as "tracked time"); idle watcher ignored pause (v2 pause is server-side and honored);
  Librewolf temporary add-ons unload on restart (documented §9); Ctrl+C not simulated live.

---

## 13. Pinned v1 API contract (reference — agent compatibility + merge semantics)

v1 server (implemented) bound `127.0.0.1:5600`; the **agent preserves these shapes** so existing
extensions keep working:

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/v1/current` | live current activity `{type, app, title, url, domain, site, since_ms, duration_ms}` |
| GET | `/api/v1/buckets` | `[{id, name, type}]` |
| POST | `/api/v1/buckets/:id/events` | batch ingest `{events:[{timestamp_ms, duration_ms, data}]}` → `{inserted, merged}` |
| GET | `/api/v1/buckets/:id/events?start_ms&end_ms&limit` | read events (overlap semantics, clipped) |
| DELETE | `/api/v1/buckets/:id/events?start_ms&end_ms` | delete → `{deleted}` |
| GET | `/api/v1/summary?start_ms&end_ms` | totals by_app/by_site + timeline |
| GET | `/api/v1/info` | version/port/retention/idle_threshold/paused/buckets |
| PUT | `/api/v1/config` | retention/idle_threshold/paused |
| GET | `/api/v1/health` | `{ok:true}` |

**Pinned semantics (reuse in v2 server ingest):**
- Units: epoch **milliseconds** (`timestamp_ms`, `duration_ms`).
- Bucket ids: `aw-watcher-window` (currentwindow), `aw-watcher-afk` (afkstatus),
  `aw-watcher-web` (web.tab.current); auto-created on first event.
- **Heartbeat merge**: same bucket + same `timestamp_ms` + same `data` → set last event's
  `duration_ms = max(existing, incoming)`; else insert. Reject negative durations (400).
- Event data shapes: app `{app,title,exe}`; browser `{url,domain,site,title}` (server enriches
  domain/site from URL); idle `{status:"idle"|"not-idle"}`.
- CORS permissive on `/api/v1/*` (safe: loopback-bound agent).

v2 adds the §5 contract on top; v1 shapes remain the agent↔extension interface.

---

## 14. Success criteria (v2)

- `cargo build --release` → two small binaries (`activity-timer-server`, `activity-timer-agent`),
  zero warnings; server < ~50 MB RAM idle, agent < ~20 MB.
- Server reachable remotely (`0.0.0.0`), login works, admin can add users, personal users see
  only their own data; admin cannot read anyone's events.
- Agent on a PC tracks apps + idle, forwards batches to the server with its API key; events merge
  (no row spam); survives server downtime (queue + retry).
- Extensions in Librewolf + Opera feed the local agent; sites appear server-side; popup widget works.
- UI: colorful-dark theme, period tabs, Overview + Analytics pages with all charts + filtering;
  settings (categories/tags/goals/pause/keys) functional.
- API keys: an external client can `curl` summary/trends/insights with a key and get correct data.
- Repo pushed to `https://github.com/aaryan-d/time-keep-` on `main`.

---

## 15. Status log

- [x] 2026-12-15: v1 plan + implementation complete (see §12 appendix).
- [x] 2026-12-15: Part-1 macOS feature research written → `research/macos-trackers-features.md`
  (feature matrix + prioritized adoption list).
- [x] 2026-12-15: **Theme decision CONFIRMED by user = colorful dark** (dark base, vivid
  per-app/per-site/per-category hues, glowing accents, gradients, Whoop/Linear/Stripe polish).
  Recorded in §7 as decided (no open marker remains).
- [x] 2026-12-15: v2 master plan written (this file) — architecture, §5 server API contract,
  §6 agent contract, §8 prioritized features, §9 Librewolf guide, §10 phases w/ sub-agents,
  §11 git push, §13 v1 reference contract.
- [ ] Phase 1 — MAIN SERVER (Q4SUB) — dispatched (new `server\` package, binary
  `activity-timer-server`; auth/admin/API-keys/ingest/analytics/categories/goals;
  0.0.0.0 bind; embedded login stub; full UI deferred to Phase 3).
- [x] Phase 1 — MAIN SERVER — done (`server\`, binary `activity-timer-server`, 3.1 MB,
  42/42 tests, live-verified: argon2 auth, admin privacy rule, API keys, ingest merge,
  per-user scoping, pause, rate-limit, analytics shapes, persistence). Deviations noted
  (logout/me auth-protected, productivity column, extra deps regex/sha2, tail-cap analytics).
- [ ] Phase 2 — LOCAL AGENT (Q4SUB) — dispatched (`agent\`, binary `activity-timer-agent`;
  port v1 watchers + local cache + offline queue + relay to server w/ API key; agent.toml).
- [x] Phase 2 — LOCAL AGENT — done (`agent\`, binary `activity-timer-agent`, 2.0 MB,
  54/54 tests, live relay verified: device registration, queue drain + startup retry,
  extension compat w/ enrichment, pause 503-buffer, idle-seed clamp bug found+fixed).
  Flagged: server batched-writer latency keeps ~6 in-flight heartbeats (bounded, no loss).
- [x] Phase 3 — UI REDESIGN — done (`ui\` 3,530 lines colorful-dark SPA; server gains
  rust-embed static serving). Orchestrator visual review PASSED: glass topbar, glowing
  hero day-ring tinted by current category, colored time bars / stacked category bars /
  trend area / calendar heatmap / treemap / day timeline, colored insight chips, period
  tabs + filter chips. One bug found+fixed in review: squarify() rects carried `.item`
  but renderTreemap read `.node` → undefined `.color` throw + blank treemap; fixed by
  carrying `node` in squarify rects; rebuild + re-review confirmed treemap renders,
  zero console errors.
- [x] Phase 4 — EXTENSION RETARGET — done: configurable `agent_port` (storage.local,
  default 5600, live retarget via storage.onChanged), popup reads agent /current+/summary,
  firefox/+chrome/ folders regenerated, README rewritten with the detailed step-by-step
  Librewolf guide. Verified: node --check, manifest JSON, build hashes, 6/6 stubbed-runtime
  smoke tests (default port, override, about:blank filter, buffer-on-agent-down).
- [x] Phase 5 — GIT PUSH — done: repo initialized, 80 files committed, pushed to
  https://github.com/aaryan-d/time-keep- on `main` (c171e7c → 0ed5c06, in sync with
  origin/main). Stray '=ro' artifact removed. .gitignore excludes runtime DBs, agent.toml,
  and cloned research repos.
- [x] Integration E2E — verified across phases: extension→agent (compat + buffering),
  agent→server (relay, device registration, merge, pause), server→UI (seeded 30-day data,
  colorful-dark dashboard review, treemap bug fixed, zero console errors).
- [x] Idle-aware active time — done: mirrored `idle_clip` helper (merge/build/active_ms/
  clip_to_active) in server+agent; all analytics ACTIVE-clipped at query time (raw events
  untouched); `/current` overlap rule; UI relabeled Active vs Idle (idle excluded from
  tracked). 50 server + 67 agent tests; live-verified clip (window 60s + idle 20s → active
  40s, idle 20s, timeline split, export raw). E0 gate for §16 efficiency rework satisfied.
- [x] §16 efficiency rework — done (agent\): event-driven SetWinEventHook foreground +
  EVENT_OBJECT_NAMECHANGE on a GetMessage/MsgWaitForMultipleObjects thread, 400 ms debounce,
  20 s safety poll + polling fallback, adaptive idle cadence (2 s active / 30 s idle) +
  WM_POWERBROADCAST/WTS lock suspension, message-driven writer (killed 30-wakeups/min timer),
  bounded caches, relaxed relay flush. MEASURED live: rss ~11.2 MB (<20 MB), 0 ms CPU/min
  stationary, 4–6 wakeups/min idle (<10). 86/86 tests, 1.99 MB binary, zero warnings.
  /health gains rss_kb/cpu_ms_last_min/wakeups_last_min.
- [x] Category presets + per-device toggle — done (server\ + ui\): 5 default category
  presets (Work/Dev/Social/Media/Communication) seeded per-user idempotently, retroactive;
  devices.enabled column + ingest gate + UI on/off switch; disabled device excluded from
  totals (rows kept, re-enable restores). 55 lib + 6 e2e tests; live 21/21.
- [x] Docker image — built + pushed to Docker Hub as `doomboom/activitytimer:latest`
  and `:v2.1.0` (digest sha256:fbbe498f…; earlier v2.0.0 = c9a6d4ca…, superseded). Multi-stage
  Dockerfile (rust:bookworm build → debian-slim runtime, non-root, volume /data, curl
  healthcheck on /api/v2/health). v2.1.0 includes idle-clipping, category presets, device
  toggle, and timezone shipping. Deploy: `docker run -d -p 5600:5600 -v
  activitytimer-data:/data doomboom/activitytimer:latest`.
- [x] Local-clock/timezone shipping — done: agent computes local_tz (GetLocalTime vs UTC +
  GetDynamicTimeZoneInformation) and ships tz_offset_min/tz_name in every ingest device block;
  server stores devices.timezone_offset_min/tz_name (migration-safe) + resolve_offset_ms
  (device filter → device tz; merged → settings → single-device → server-local); all
  day-bounds/insights use it; UI mirrors resolution + shows per-device tz + settings field.
  agent 89/89, server 57 lib + 7 e2e; live-verified offset-driven day boundaries + real agent.
  SERVER SIDE FULLY COMPLETE.
- [x] Agent setup website + .exe packaging (v2.2.0) — done: setup mode `/setup` form
  (server host/port/API key/username/password), auto-created API key, `agent.toml` beside exe,
  status page, release workflow; 107 tests; live-verified setup→relay→attribution.
- [x] Agent improvements — done: `taskmgr.exe`→"Task Manager"; browser cancel-out (extension
  active ⇒ generic browser app row suppressed, browser time directed by extension); GUI
  subsystem (no console window); tray icon (Open status / Pause / Quit); HKCU autostart;
  123 tests; live-verified tray + cancel-out + autostart; RSS ~13.7 MB. Committed 9ac8587.
- [x] Extension browser brand — done: `data.browser` on every event; case-insensitive
  Librewolf detection (LibreWolf/librewolf); 10/10 brand-matrix pass.
- [x] Release v2.2.1 published — exe downloadable at
  `…/releases/download/v2.2.1/activity-timer-agent.exe`.
- [x] Docs — README/CHANGELOG updated for agent (GUI/tray/autostart/cancel-out/taskmgr) +
  extension brand. Committed c9f0205.
- [ ] Server+UI website detail (channel/subreddit/account) + browser dimension + cancel-out
  clipping + hero-timer continuous fix + UI labels/badges/filters — Q4B running.

---

## Appendix A — project layout (v2 target)

```
E:\projects\time usage tracker\        (repo: aaryan-d/time-keep-)
├── plan.md                  ← this file (single source of truth)
├── research\                (activitywatch-findings.md, ecosystem-research.md,
│                            macos-trackers-features.md)
├── Cargo.toml               (workspace; binaries below)
├── src-server\  OR src\     (Phase 1: activity-timer-server)
├── src-agent\               (Phase 2: activity-timer-agent — port of v1 src/)
├── ui\                      (Phase 3: colorful-dark embedded UI)
├── extension\               (Phase 4: shared background.js + 2 manifests + popup + build script)
├── scripts\autostart.ps1    (agent autostart, renamed binary)
├── agent.example.toml       (template; real agent.toml gitignored)
├── data\                    (runtime SQLite — gitignored)
└── README.md                (install/run/API/extension/install/git notes)
```

---

## 16 — Local Windows Agent: efficiency plan (v2.1)

**Scope:** a REWORK of `activity-timer-agent` (`agent\src\`) for maximum efficiency on a laptop.
Everything above (§1–§15) stays intact; this section only re-plans the agent's internals.
Current measured baseline (from source inspection of `agent\src\`, 2026-12-15):

- Window watcher polls the foreground window every **1 s** (`watchers/window.rs`) — 86,400 wakeups/day.
- Idle watcher polls `GetLastInputInfo` every **5 s** (`watchers/idle.rs`) — 17,280 wakeups/day.
- DB writer batches every **2 s / 100 rows** (`db.rs`); WAL, `synchronous=NORMAL`, `cache_size=-4000` (~4 MB page cache).
- Relay flushes every **10 s / 50 rows** with heartbeat collapse + backoff 1 s → 60 s (`relay.rs`).
- tokio runtime with 2 worker threads; 7-day local cache ring purged hourly; no UI.

### 16.1 Goals & budgets (hard targets)

| Budget | Target | Notes |
|---|---|---|
| RAM (working set, steady state) | **< ~20 MB**, ideal < 15 MB | measured via `GetProcessMemoryInfo` / Task Manager; `/health` exposes `rss_kb` |
| CPU when stationary (idle laptop, no window changes) | **near-idle**: < 0.1 % avg, < 1 ms CPU/min | no per-second timers; event-driven capture |
| CPU when active | bounded, < 1 % avg | event handling is O(changes), not O(time) |
| Wakeups (timer ticks + DB commits + HTTP posts) | **< 10/min idle**, ~1/min active | the real battery metric on a laptop |
| Battery drain | minimal: agent must not measurably shorten battery life vs. off | verified per §16.6 |
| Footprint | single binary, no UI, loopback-only HTTP (`127.0.0.1`), same v1 contract (§6/§13) | unchanged |

### 16.2 Tracking architecture decision — RECOMMENDED: event-driven + slow safety poll

Options compared:

| Option | Wakeups when stationary | Accuracy | Risk | Battery verdict |
|---|---|---|---|---|
| **A. 1 s polling (current)** | ~86,400/day window polls + 17,280/day idle polls; CPU wakes every tick regardless of change | good (1 s granularity) | none new | **worst** — constant timer wakeups keep the CPU out of deep C-states even when nothing changes |
| **B. Event-driven `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` (+ `EVENT_OBJECT_NAMECHANGE` scoped to the foreground window)** | ~0 when stationary; one callback per real change | exact (fires on the change itself); title changes captured via NAMECHANGE on the focused hwnd only | hook needs its own message-pump thread; possible missed events → keep a slow safety poll; UAC/lock-screen hwnd==0 handled explicitly | **best** — zero work until something actually changes |
| **C. Adaptive polling (poll fast when active, slow when idle)** | fewer wakeups than A, but still periodic | coarser during idle | moderate complexity | middle ground; helps idle, not stationary-active desk |

**Decision: B (event-driven window capture) + adaptive idle polling (see 16.3), with a slow
safety poll (every 15–30 s) under B as a missed-event backstop.** Justification (first
principles, pending research confirmation — see note below):

1. On a laptop the dominant cost is *wakeup count*, not per-tick CPU. A 1 s poll costs a
   C-state exit + cache refill every second even when the user stares at an unchanged window.
   Event hooks cost nothing until a real change occurs.
2. `EVENT_SYSTEM_FOREGROUND` fires only on focus change — exactly the moments the window
   watcher must act (open/close segments). Title churn is covered by `EVENT_OBJECT_NAMECHANGE`
   filtered to the current foreground hwnd (avoids spam from background windows).
3. Missed-event risk is bounded by the safety poll: if the hook stream ever stalls, the
   15–30 s poll re-syncs state. This keeps v2 correctness (no lost segments) at ~1/30th the
   wakeup cost of polling.
4. Segment semantics stay identical to today (open segment + merge-on-change): on a change
   event, close the old segment with `duration = now - start` and open a new one. **Per-second
   heartbeats disappear entirely** → far fewer SQLite writes, fewer relay rows, and the
   existing `merge_batch` heartbeat-collapse becomes mostly dead code (kept for extension
   heartbeats, which still arrive per-browser-heartbeat).
5. Implementation shape: dedicated OS thread calling `SetWinEventHook` with its own
   `PeekMessage`/`GetMessage` pump (hooks deliver callbacks on the installing thread);
   events are forwarded to the async side over a bounded `mpsc` channel; the watcher task
   consumes them and emits through the existing `Sink`. No new dependencies (windows-sys
   already present).

**Research note:** `research\agent-efficiency-research.md` does not exist yet. The design above
is reasoned from first principles; a research sub-agent should produce that file (WinEventHook
reliability/cadence practice, Activity Watcher cadence, laptop wakeup/battery studies) and
§16.2 must be re-confirmed or amended once it lands. Marked **PENDING RESEARCH CONFIRMATION**.

### 16.3 Idle detection — `GetLastInputInfo` with adaptive cadence

Keep the existing `GetLastInputInfo` + `GetTickCount64` logic (mod-2³² wrap, input-ahead
guard, threshold read dynamically — all already correct in `watchers/idle.rs`), but make the
cadence adaptive instead of fixed 5 s:

| State | Poll cadence | Why |
|---|---|---|
| Active (`idle_ms < threshold`) | **2 s** | cheap syscall (~µs); keeps transition detection tight |
| Just crossed threshold (idle event about to emit) | 2 s until the idle transition is emitted, then relax | emission must not lag |
| Idle (status == idle, stable) | **30 s** | accuracy is unaffected: idle-event timestamps use `last_input_time`, so a 30 s detection lag only delays *emission*, never the recorded time |

Config additions in `agent.toml` (defaults shown):

```toml
idle_threshold_secs   = 180     # existing
idle_poll_active_secs = 2       # new
idle_poll_idle_secs   = 30      # new
safety_poll_secs      = 20      # new — window-hook missed-event backstop (16.2)
```

While paused: both watchers stay silent (existing behavior). While the agent is idle, the
idle poll at 30 s plus zero window polling means the whole agent can sit at < 1 wakeup/min.

### 16.4 Write / relay batching policy (keep wakeups low)

- **Local DB writer (`db.rs`):** keep the batch window (2 s / row-limit) and the dedicated
  writer thread + prepared statements (already implemented). With event-driven capture the
  op volume collapses to "per real change", so the 2 s window costs almost nothing. Keep
  reply-forcing immediate flush for extension ingest (already implemented).
- **Relay (`relay.rs`):** keep flush-every-10 s / ≥50 rows + offline queue + backoff 1 s→60 s
  (all existing). Add **idle-aware relaxation**: when the window hook has reported no change
  and idle status is stable for > 2 min, stretch the flush interval to **30 s** (one small
  HTTP POST instead of six). Radio/WiFi wakeups are the real battery cost; fewer POSTs matter.
  Empty queue → skip the POST (verify/ensure current code does this; if not, add it).
- **Queue discipline:** offline queue never purged (existing); bounded per-cycle drain (existing);
  heartbeat collapse on batch (existing — now mostly moot for window/idle heartbeats, still
  needed for extension web heartbeats).
- **Disk:** WAL + `PASSIVE` checkpoint per flush (existing); add `PRAGMA wal_checkpoint`
  cap via `journal_size_limit` so the WAL can't grow unbounded during long offline periods.

### 16.5 Memory design (RAM < ~20 MB)

- **Fixed caches:** the pid→exe `HashMap` in `window.rs` is currently unbounded — cap it
  (e.g. 256 entries, evict-oldest on overflow). Exe-name map (`names.rs`) is static/loaded once.
- **Prepared statements:** already used by the writer (`WriteStmts`) — keep; no per-op SQL text.
- **Bounded ring:** 7-day cache ring + hourly purge (existing). Under event-driven capture the
  row count is tiny (only real changes), so the ring stays a few MB at most. Optionally shrink
  to 3 days if measurement shows the DB file is the RAM/disk hog — keep 7 d unless data says otherwise.
- **Modest SQLite pragmas (existing, tuned):** `journal_mode=WAL`, `synchronous=NORMAL`,
  `cache_size=-2000` (reduce from -4000 → ~2 MB page cache; measured impact on `/current`
  latency must be checked — revert to -4000 if queries regress). Add `busy_timeout=2000`.
- **Runtime:** keep tokio `worker_threads = 2` (api + relay); the hook thread is a plain OS
  thread (no tokio cost). No jemalloc / no global allocators — default is fine at this scale.
- **Allocation hygiene:** event-driven path removes the per-second `json!` heartbeat allocation;
  reuse buffers where trivial, don't micro-optimize beyond that.

### 16.6 Measurement / verification plan (prove the budgets)

1. **Self-reported stats:** extend `GET /health` with `rss_kb` (via `K32GetProcessMemoryInfo`
   working set), `cpu_ms_last_min` (delta of `GetProcessTimes` kernel+user over 60 s),
   `wakeups_last_min` (instrumented counters: timer ticks, DB commits, HTTP posts), and
   `queued_events`. This is the built-in verification harness.
2. **External checks:** PowerShell `Get-Process activity-timer-agent | Select WorkingSet64, CPU`
   and `Get-Counter '\Process(activity-timer-agent)\% Processor Time'`; Task Manager as fallback.
3. **A/B protocol:** run old agent (1 s poll) and reworked agent side-by-side for 30 min
   stationary-idle + 30 min active use each; record `/health` stats and `agent.db` size.
   Accept when: stationary RSS < 20 MB, stationary CPU < 1 ms/min, wakeups < 10/min idle.
4. **Battery:** optional long test — leave agent running on battery 1 h vs. agent off 1 h and
   compare drain (or use `powercfg /energy` report). Proxy metric (wakeups/min) is the primary
   acceptance criterion; battery test is confirmatory.
5. **Regression guard:** all existing 54 agent tests must stay green; add unit tests for the
   adaptive-cadence state machine and the event→segment mapping (pure functions, testable
   without a live hook); live smoke test for the hook thread (focus-change + title-change
   produce correct segments; safety poll re-syncs after a simulated stall).

### 16.7 Zen browser note (Gecko → Firefox extension reuse; integration DEFERRED)

- **Zen is Gecko-based** (a Firefox fork), so the existing **Firefox MV3 extension**
  (`extension\firefox\`, built by `build-extension.ps1`) works on Zen unchanged — load via
  `about:debugging#/runtime/this-firefox` → "Load Temporary Add-on" (same caveat as Librewolf:
  temporary add-ons unload on Zen restart; permanent install later = AMO-signed zip, out of scope).
- **Browser integration is DEFERRED for this rework.** Priority: the desktop collector
  (window watcher) first — it already captures browser windows by app/title from the OS side.
- **Reuse path when we do integrate:** Zen loads `extension\firefox\` → posts tab events to
  `POST http://127.0.0.1:5600/api/v1/buckets/aw-watcher-web/events` (existing v1 contract, §6/§13)
  → agent caches + relays. No new code required beyond the configurable port (already done in Phase 4).

### 16.8 Phases & sub-agent assignments (DEFERRED until the in-flight idle-aware agent finishes)

**Gate:** the currently-running agent task is still editing `agent\`. Do NOT start any of the
phases below until that work has landed and `agent\src\` is re-read at kickoff — otherwise we
will collide on `watchers/`, `db.rs`, `relay.rs`, `main.rs`.

| Phase | Scope | Assignee | Deliverable |
|---|---|---|---|
| **E0 — Gate & re-survey** | Wait for idle-aware agent edits to land; re-read `agent\src\`; confirm no open file locks | orchestrator | go/no-go note appended to §15 log |
| **E1 — Event-driven window watcher** | New `watchers/eventwin.rs`: dedicated thread, `SetWinEventHook(EVENT_SYSTEM_FOREGROUND + EVENT_OBJECT_NAMECHANGE scoped to foreground hwnd)`, message pump, mpsc → async task; segment open/close on events (no per-second heartbeats); bounded pid cache; 15–30 s safety poll backstop; UAC/hwnd==0 + lock-screen handling; pause silent | Q4SUB | replaces `window.rs` polling; unit tests for event→segment mapping; live focus/title-change smoke test |
| **E2 — Adaptive idle watcher** | `idle.rs` cadence states (2 s active / 30 s idle per §16.3); new config keys; keep existing seed/clamp logic and tests | Q4SUB | adaptive idle polling; cadence unit tests |
| **E3 — Batch/memory tuning + stats** | Relay idle-relaxation (30 s when quiet) + empty-queue skip; `cache_size=-2000` + `journal_size_limit` + `busy_timeout`; `/health` stats (`rss_kb`, `cpu_ms_last_min`, `wakeups_last_min`); allocation hygiene pass | Q4SUB | tuned relay/db + stats endpoint; existing tests green |
| **E4 — Measurement & verification** | Run §16.6 A/B protocol; produce before/after table; amend §16.2 once `research\agent-efficiency-research.md` lands (or author it via a research sub-agent) | Q4SUB (+ research sub-agent for the research file) | verification report appended to §15; budgets met or gaps documented |

Phases E1→E2→E3 are sequential (shared files); E4 after E3. All under binary
`activity-timer-agent`; no contract changes (§6/§13 stay pinned).

### 16.9 Status

- [ ] §16 written (efficiency rework plan). Implementation **deferred** until the in-flight
  idle-aware agent finishes editing `agent\` (file-conflict gate, §16.8 E0).
- [ ] `research\agent-efficiency-research.md` — **pending**; must confirm/amend §16.2.

---

## 17 — Local agent as a downloadable .exe with a minimal setup website (v2.2)

**Goal:** the user DOWNLOADS a single Rust binary — `activity-timer-agent.exe` — and RUNS it on
their desktop (the old ActivityWatch installer experience). On first run (no saved config) the
agent serves a **tiny localhost setup page**; after setup it serves a **simple status page**.
There is NO full dashboard in the agent — the dashboard stays on the main server (§7). The
agent's §16 efficiency budgets are reused unchanged: **< ~20 MB RAM, near-idle CPU when
stationary, < 10 wakeups/min idle** (§16.1 — already measured at 11.2 MB RSS / 0 ms CPU/min /
4–6 wakeups/min after the §16 rework; the setup/status pages add no timers and no steady-state
cost — they only respond to requests).

### 17.1 First-run detection & trigger condition

Trigger (from the current `agent\src\config.rs` behavior): the agent enters **setup mode** when
BOTH hold:

1. `config::find_config_file()` finds **no `agent.toml`** (not in CWD, not next to the exe, not
   two levels up), AND
2. the resolved `api_key` is empty (today `main.rs` prints "NO api_key configured (local cache
   only, relay disabled)" — setup mode replaces that dead-end state).

With a config file present (or `--api-key` passed on the CLI), setup mode is OFF and the agent
runs exactly as today — the existing `agent.toml`/CLI path keeps working unchanged.

### 17.2 Setup flow — the minimal setup website

- Agent serves on `127.0.0.1:<local_port>` (loopback only, unchanged bind):
  - `GET /setup` — a minimal HTML form (single page, ~one file embedded via rust-embed):
    **server host**, **server port**, **API key** (optional), **username**, **password**.
  - `POST /setup` — the agent validates against the main server, then SAVES the config.
  - `GET /` and `GET /status` — after setup, the root/status page replaces the setup form
    (see 17.4). While unconfigured, `/` redirects to `/setup`.
- **Validation sequence** (against the user-entered host:port, using the §5 server contract):
  1. `GET http://host:port/api/v2/health` → server reachable? (fail → "server not reachable").
  2. `POST /api/v2/auth/login` `{username, password}` → `200 {token, user}`; 401 → "bad
     credentials". Display the returned `user.username` in the page so the user sees WHO owns
     the data.
  3. `GET /api/v2/auth/me` with `Bearer <token>` → confirms identity/role.
  4. **API key**: if the user pasted an existing `atk_...` key, verify it with
     `GET /api/v2/auth/me` + `Bearer <key>`. If the field is left EMPTY, the agent
     **auto-creates a key** using the login session: `POST /api/v2/keys`
     `{name: "agent-<hostname>"}` → the shown-once `atk_...` is captured by the agent and
     persisted (never shown back in the browser).
- **Saving:** the agent writes a standard `agent.toml` (same schema as `agent.example.toml`:
  `server_host`, `server_port`, `api_key`, `device_id = "auto"`, `local_port`, plus the §16.3
  cadence keys at defaults) **next to the executable** — `find_config_file()`'s exe-dir candidate
  then matches on every later run, and `default_data_dir` resolves to `<exe dir>/db`. Setup also
  records `setup_done` + setup timestamp in `agent.db` meta as a redundant marker. The page shows
  "Setup saved — tracking started" and then swaps to the status view.
- **Applying the config in-process:** `Config` is already `Arc<Config>`; on save the agent
  replaces the arc contents (ArcSwap-style swap or re-resolve + restart of the relay/pause
  tasks). Fallback if the swap proves fiddly: print "restart the agent to apply" — acceptable
  for a double-click exe. Watchers' cadence keys are read once at spawn, so a restart is the
  safe default; hot-swap is the polish.
- **Security:** setup POST is loopback-only and rate-limited (e.g. 10/min); the API key is never
  echoed back to the page after saving; `agent.toml` stays gitignored if the exe lives inside the
  repo (it normally lives in the download/stable folder — see 17.5).

### 17.3 Data attribution

Events land under **the user owning the API key / the logged-in username**: the agent relays to
`POST /api/v2/ingest` with `Authorization: Bearer atk_...`; the server scopes ingest to that
key's `user_id` (§5.4 — never trust client-supplied user ids). The device row is registered under
that user too, so the server UI shows the device + events for exactly that login. One exe per PC;
the same exe on another PC with the same key joins the same user's device list (§5.5 devices).

### 17.4 Post-setup status page (NOT a dashboard)

`GET /` (or `/status`) renders one small page — a few cards, no charts:

| Field | Source |
|---|---|
| Server reachable + server host:port | `RuntimeFlags.server_reachable` (relay/pause poller) |
| Queued events | `db.queue_count()` |
| Paused | `RuntimeFlags.paused` |
| Device id / hostname / OS / tz | `AppState` (already on `/health`) |
| RSS / CPU / wakeups last minute | §16.6 stats (already on `/health`) |
| Agent port + version | `local_port`, `VERSION` — also tells the user what `agent_port` to set in extensions (§18) |

The page polls the agent's own `/health` JSON every ~5 s with a few lines of vanilla JS — no new
endpoints, no server round-trips from the browser. This is deliberately minimal: analytics,
charts, categories, and history all live on the main server's UI (§7).

### 17.5 Distribution — how the user obtains the .exe

- **Build (documented):** `cargo build --release -p activity-timer-agent` →
  `target/release/activity-timer-agent.exe` → rename/copy to `activity-timer-agent.exe`.
  **Windows x86_64 only** (win32 watchers); no cross-platform build claimed.
- **GitHub Release asset (recommended):** attach the exe to a release on
  `aaryan-d/time-keep-` — manual `gh release create v2.2.0 activity-timer-agent.exe`, or a
  GitHub Actions workflow (`windows-latest`, release build, upload asset). Users download from
  the Releases page; no installer, no MSI — just run the exe (ActivityWatch-style simplicity).
- **User experience:** download → double-click → browser opens `http://127.0.0.1:5600/setup`
  (agent prints the URL on launch) → fill in host/port/key/username/password → tracking starts.
- **Autostart:** existing `scripts\autostart.ps1` (renamed binary path) — update it to point at
  the downloaded exe location; document a Startup-folder shortcut as the no-script alternative.
- **Upgrades:** replacing the exe keeps `agent.toml` + `agent.db` (exe dir / data dir), so setup
  survives upgrades; recommend keeping the exe in a stable folder (e.g. `%LOCALAPPDATA%\ActivityTimer\`).

### 17.6 Phases & sub-agent assignments

| Phase | Scope | Assignee | Deliverable |
|---|---|---|---|
| **S1 — Setup website + first-run flow** | `api.rs`: `/setup` page + `POST /setup` (validate via §5 login/me/keys, auto-create key when empty), config writer (agent.toml next to exe + `setup_done` meta), in-process config apply (or restart prompt), `/status` minimal page; setup-mode trigger in `main.rs`; rate-limit the POST; unit tests for validation-failure paths + config file written in the exact `agent.example.toml` schema | **Q4SUB** | setup/status routes live; fresh exe with no config reaches setup page; saved toml is re-readable by `config::resolve()` |
| **S2 — .exe packaging + release** | release build script (`scripts\build-agent-exe.ps1`: build → rename → copy out), GitHub Release asset via `gh` (or Actions workflow), update `scripts\autostart.ps1` + README download/run instructions | **Q4SUB** | `activity-timer-agent.exe` downloadable from the repo's Releases; autostart script matches the exe path |
| **S3 — Live verification** | fresh exe, no config → setup page → login validation → key auto-created → agent.toml written → relay delivers events under the logged-in user (server UI shows device + events); status page fields correct; budgets re-measured (§16.1 unchanged) | **Q4SUB** | end-to-end report appended to §15; `/health` stats still within budgets |

S1 → S2 → S3 sequential (S2 packages what S1 builds). No contract changes: §6/§13 stay pinned;
the setup/status routes are agent-local additions, and the CLI/`agent.toml` precedence
(`CLI > file > defaults`) is untouched.

### 17.7 Status log

- [ ] 2026-12-15: §17 written — downloadable-exe agent + minimal localhost setup/status website
  (validated login + API key, attribution under the logged-in user, GitHub Release distribution).
  Implementation **pending** (phases S1–S3, Q4SUB). §16 budgets reused unchanged.

---

## 18 — Browser / extension integration process (Librewolf, Opera, **Zen**)

**Ordering (user requirement): browser integration comes AFTER the desktop agent (.exe).** The
agent must be built, downloaded, and set up (§17) before any extension matters — extensions post
tab events to the LOCAL agent only, never to the server directly (§3.3, unchanged).

### 18.1 Browser matrix — which extension folder each browser loads

| Browser | Engine | Extension folder | Load method |
|---|---|---|---|
| **Librewolf** | Gecko (Firefox fork) | `extension\firefox\` | `about:debugging` → Load Temporary Add-on |
| **Zen** | **Gecko-based (Firefox fork)** | `extension\firefox\` — **unchanged, no new code** | `about:debugging` → Load Temporary Add-on (same as Librewolf) |
| **Opera** | Chromium | `extension\chrome\` | `opera://extensions` → Developer mode → Load unpacked |

Zen needs **zero new code**: it is Gecko-based, so the existing Firefox MV3 extension
(`extension\firefox\`, built by `build-extension.ps1`) loads on it unchanged — per §16.7. The
temporary-add-on caveat applies identically: **temporary add-ons are removed when the browser
restarts** — re-load after every restart. Permanent install later = zip the `firefox/` folder and
submit to AMO for signing (out of scope; noted in guides).

### 18.2 Extension ↔ agent wiring (already implemented in Phase 4 — reused as-is)

- `background.js` posts to `POST http://127.0.0.1:<agent_port>/api/v1/buckets/aw-watcher-web/events`
  where `agent_port` is configurable in `storage.local` (**default 5600**, live retarget via
  `storage.onChanged`). The agent's port is whatever `local_port` says in `agent.toml` — the §17
  status page displays it so the user can copy it into the extension's port setting.
- Buffering/retry against the agent is unchanged; the agent itself relays to the server (§3.2/§6).
- Popup widget reads the agent's `/api/v1/current` + `/api/v1/summary` — unchanged.
- Manifests unchanged (Firefox `background.scripts` MV3 / Chromium `service_worker` MV3);
  explicit `host_permissions` for `http://127.0.0.1:*` remain (Librewolf's hardened policies and
  Chromium local-address gating are covered by that declaration).

### 18.3 Step-by-step install guides (per browser)

**Step 0 — build (always first, all browsers):**
```powershell
cd "E:\projects\time usage tracker"
powershell -ExecutionPolicy Bypass -File extension\build-extension.ps1
```
Outputs loadable folders `extension\firefox\` (Librewolf + Zen) and `extension\chrome\` (Opera).

**Step 0.5 — agent prerequisite (all browsers):** the §17 exe is downloaded, run, and set up
(`agent.toml` saved, relay active). Confirm with `curl http://127.0.0.1:5600/health` →
`{ok:true, server_reachable:true}`.

**Librewolf:**
1. `about:debugging#/runtime/this-firefox` → **Load Temporary Add-on…** → select
   `extension\firefox\manifest.json`.
2. Toolbar icon → popup shows current site + today's totals (agent `/current` + `/summary`).
3. Verify: open a website → agent `/health` shows it flowing; server-side event appears after the
   agent's ~10 s forward flush under the setup user (§17.3).
4. Caveat: re-load after every Librewolf restart (temporary add-on).
5. Privacy: `resistFingerprinting` does not block localhost fetches; if a hardened policy blocks
   extension network access, allowlist the extension id (§9 notes carry over).

**Zen (Gecko — identical to Librewolf):**
1. `about:debugging#/runtime/this-firefox` → **Load Temporary Add-on…** → select
   `extension\firefox\manifest.json` (same built folder — no Zen-specific build exists).
2. Same popup + verification steps as Librewolf.
3. Caveat: temporary add-ons unload on **Zen restart** — re-load after every restart; permanent
   install later = AMO-signed zip (out of scope).
4. Note: Zen's privacy defaults are stricter than stock Firefox; the extension's explicit
   `127.0.0.1` `host_permissions` are the exemption path — if tab events don't arrive, check the
   browser's network/content-block settings for the extension id (same check as Librewolf step 5).

**Opera (Chromium):**
1. `opera://extensions` → enable **Developer mode** → **Load unpacked** → select
   `extension\chrome\`.
2. Same popup + verification steps.
3. Recent Chromium builds gate local-address access; extensions with explicit localhost
   `host_permissions` are normally exempt — verify if data isn't arriving (§9 note).
4. After code changes: refresh icon on the extension (no restart caveat — unpacked persists).

**Verification checklist (every browser):**
- Agent `/health` reachable and `server_reachable:true`.
- Popup widget shows the open site (agent-side, instant).
- Agent `/api/v1/summary` includes the site within seconds (local cache).
- Server-side: event appears in the server UI under the §17 setup user within ~10 s (relay flush),
  with domain/site enrichment applied.

### 18.4 Phases & sub-agent assignments

| Phase | Scope | Assignee | Deliverable |
|---|---|---|---|
| **B1 — Guides: Zen + per-browser README** | Add the Zen section (Gecko reuse, temporary-add-on restart caveat, stricter-privacy check) to `extension\README` + a §18-style guide in plan; confirm `build-extension.ps1` output is unchanged (no Zen-specific build needed); document the agent-port source (`agent.toml` `local_port` / §17 status page) | **Q4SUB** | updated extension README + guide; build script re-verified |
| **B2 — Live per-browser verification** | Load the built folders into Librewolf, Zen, and Opera against the live §17 agent; run the §18.3 verification checklist on each; record results | **Q4SUB** | three-browser verification report appended to §15 |

B1 and B2 run only after §17 (S1–S3) lands — the ordering requirement. No new agent endpoints
and no manifest changes are expected; if Zen's privacy defaults block the localhost POST, the fix
is documentation/allowlisting, not code.

### 18.5 Status log

- [ ] 2026-12-15: §18 written — browser integration process incl. **Zen** (Gecko → reuses
  `extension\firefox\` unchanged via `about:debugging`, temporary-add-on restart caveat), Opera
  via `extension\chrome\`, agent-port config (`storage.local`, default 5600), per-browser install
  guides + verification checklist. Integration runs **after** the §17 desktop agent (.exe).
  Implementation **pending** (phases B1–B2, Q4SUB).

---

## 19 — Extension target modes, authoritative dedupe, port separation, Librewolf release/install (v2.3)

**Scope:** amends the §3.3/§18 rule "extensions post to the LOCAL agent only, never to the server
directly" — the extension gains a second, opt-in target mode (DIRECT to the main server) plus a
**server-authoritative dedupe** so browser time is never recorded twice when the agent AND the
extension are both active. Port separation and the Librewolf release/install path are formalized.
Everything above (§1–§18) stays intact; this section only ADDS behavior. Verified against the
current code first: `extension\background.js` (event-driven, `agent_port` via `storage.local`,
default 5600), `server\src\api\analytics.rs` (query-time browser cancel-out already implemented),
`agent\src\extension.rs` (live cancel-out stamp).

### 19.1 Extension target modes (storage.local, live-switchable)

Two modes, one codebase (`background.js` + `popup.js`):

| Mode | storage.local keys | Event POST | Popup reads |
|---|---|---|---|
| **agent** — DEFAULT (existing, unchanged) | `agent_port` (default 5600) | `POST http://127.0.0.1:<agent_port>/api/v1/buckets/aw-watcher-web/events` | agent `/api/v1/current` + `/api/v1/summary` |
| **server** — DIRECT (new, opt-in) | `target_mode="server"`, `server_host`, `server_port` (default 5600), `api_key` (`atk_...`), `device_id` | `POST http://<server_host>:<server_port>/api/v2/ingest` with `Authorization: Bearer <api_key>`, body `{device:{id,hostname,os}, events:[{bucket:"aw-watcher-web", timestamp_ms, duration_ms, data}]}` — the EXISTING §5.4 shape, no new endpoint | server `/api/v2/current` + `/api/v2/summary` with the same Bearer key |

- `target_mode` absent → `"agent"` → today's behavior untouched (backward compat). Live retarget
  via the existing `storage.onChanged` hook: switching mode/host/port takes effect immediately;
  buffered events retry against the NEW target.
- Direct-mode device block: `device.id` = a stable per-install id persisted in `storage.local`
  (`ext-<brand>-<random hex>` generated on first run); `hostname`/`os` best-effort from the UA or
  omitted (both optional in §5.4). CORS is permissive on `/api/v2/*` (§5 base), so cross-origin
  POSTs from the extension work against a remote server.
- **Pause awareness:** the server ignores ingest while paused and returns `paused:true` (§5.4) —
  the extension must stop sending while that flag is set (mirrors the agent's 503-buffer).
- **Dedupe alignment (important):** when the desktop agent is ALSO running on the same machine,
  set the extension's `device_id` to the SAME id the agent reports (agent `/health` `device_id`,
  the §17 status page, or server `/api/v2/devices`). Otherwise the agent's browser-app rows
  (device A) and the extension's web rows (device B) sit on different devices, neither cancels the
  other (§19.2 is device-scoped), and browser time could be double-counted. Documented in README.
- **Security note:** the API key lives in `storage.local` (the browser profile) — same exposure
  class as the agent's gitignored `agent.toml`; never committed, never echoed into the popup UI.
- §18 ordering rule AMENDED here: agent-first (§17 setup → §18 install) remains the DEFAULT and
  recommended path; direct mode is for agent-less machines / pointing the extension straight at a
  remote server.

### 19.2 Authoritative dedupe on the SERVER (the server decides which source wins)

Requirement: when web (extension) events exist for a device+interval, the desktop browser-app row
is **superseded** — excluded from summaries/timeline/top-apps — and `/current` prefers the web
entry. Browser time is never recorded twice when agent + extension are both active.

Already in the code (verified):
- **Agent-side live cancel-out** (`agent\src\extension.rs` + `watchers\window.rs`): a successful
  web ingest stamps `LAST_WEB_EVENT_MS`; while it is < 120 s old the window watcher SKIPS emitting
  a generic browser-app row → no double-record at INGEST time in agent mode.
- **Server-side query-time cancel-out** (`server\src\api\analytics.rs`): `web_intervals_by_device`
  (merged web intervals per device) + `effective_intervals` subtract same-device web intervals
  from browser-exe window rows (`is_browser_app`) before idle-clipping — already applied to summary
  (`by_app`/`total_ms`/categories), timeline, daily/heatmap/sunburst/trends and weekly insights.
  Works retroactively on historical rows and covers data ingested before the agent cancel-out.

What §19 ADDS (the "authoritative" part):
1. **`/current` prefers web:** when the latest rows for a device include BOTH a browser-app
   (window) row and a web row, the WEB row wins regardless of recency (today `/current` is
   newest-starttime-first). Rationale: the extension's URL-level data (site/detail/browser) is
   strictly richer than a generic "Chrome" app row.
2. **Supersede semantics pinned by tests:** for any device+interval covered by web events, the
   browser-app row contributes 0 ms in EVERY consumer (summary by_app/total, timeline, top-apps,
   export) — add unit + e2e tests that pin it (browser row + covering web row on one device →
   browser excluded everywhere, web counted once).
3. **Direct-mode parity:** in direct mode there is NO agent-side cancel-out (the extension talks
   to the server itself) — the server's query-time cancel-out is the ONLY guard, so the
   device-id alignment from §19.1 is mandatory; e2e test: agent browser-app rows + extension web
   rows on the SAME device id → exactly one source counted.
4. **Never double-recorded:** agent mode = suppress at ingest (agent) + cancel at query (server),
   belt-and-suspenders; direct mode = cancel at query (server, aligned device id). Either way each
   browser interval lands in exactly one source.

### 19.3 Port separation (agent vs server, co-location rule)

| Component | Port | Notes |
|---|---|---|
| Agent `local_port` | **5600** default | loopback `127.0.0.1` bind only; `agent.toml` / §17 setup page |
| Server (bare/remote) | **5600** default | binds `0.0.0.0` (§5 base, `server\src\main.rs --port`) |
| Server (Docker) | **18445 → 5600** mapped | `docker-compose.yml` |
| Extension target port | `agent_port` default **5600** (agent mode) / `server_port` (server mode) | `storage.local` |

**Co-location rule:** when agent + server run on the SAME machine they must not share a port —
agent stays **5600**, server moves to **5601** (or runs via Docker on 18445). The agent binds
loopback, the server binds 0.0.0.0; a collision makes one bind fail at startup. Document the rule
in README + the §17 status page (which already shows `local_port` so the user knows what
`agent_port` to set in the extension).

**host_permissions caveat (hard):** both manifests declare
`host_permissions: ["http://localhost:5600/*", "http://127.0.0.1:5600/*"]` — port **5600 only**.
Any non-default port (agent on 5601, direct-to-server on 5601/18445, or a non-loopback server
host) requires editing `manifest.firefox.json` + `manifest.chrome.json` `host_permissions` and
re-running `build-extension.ps1` — otherwise the browser blocks the POST. This is already the
documented caveat in `extension\README` ("Where the agent port comes from"); §19 extends it to the
direct-mode server port.

### 19.4 Extension detail efficiency (event-driven, super-efficient budget)

- **No polling** (already true — keep it): `tabs.onActivated` + `tabs.onUpdated` on the active tab
  only, 500 ms URL debounce, heartbeats capped at 30 s, one 60 s alarm for re-check + queue retry.
  No new timers, no periodic fetch loops. MV3 survival: listeners registered synchronously at top
  level, state persisted to `storage.local`, rehydrated on worker restart.
- **URL → channel/subreddit/account enrichment is SERVER-SIDE** (`server\src\names.rs`
  `detail_from_url` / `enrich_web_event`: YouTube `@handle` / `/channel/UC…` → channel,
  `reddit.com/r/<sub>` → subreddit, X/Twitter `@user` → account, Twitch → channel). The extension
  ships raw `{url, title, browser}` only; domain/site/detail enrichment happens at ingest — the
  known-site list grows server-side with NO extension update needed.
- Budget (same doctrine as §16, applied to the extension): `background.js` stays ~320 lines, zero
  deps, one serialized POST chain, bounded queue (500), coalesced heartbeats (same timestamp+data →
  merge-on-ingest folds them into one growing row). The popup is on-demand (opens on click; 5 s
  fetch timeouts; a 1 s local tick only re-renders the duration readout — no network).

### 19.5 Librewolf release + install (pointer, not duplication)

- **Release artifact:** `build-extension.ps1` outputs `extension\firefox\` (manifest.firefox.json
  copied as `manifest.json` + shared `background.js`/`popup.*`) — that built folder IS the
  Librewolf release. Ship the folder; permanent install later = zip it for AMO signing (out of
  scope, noted in §9/§18). Build script output is unchanged by §19 (same shared files, same
  manifests — only the port caveat documentation grows).
- **Install:** Librewolf → `about:debugging#/runtime/this-firefox` → **Load Temporary Add-on…** →
  select `extension\firefox\manifest.json`.
- **Restart caveat:** temporary add-ons are REMOVED when Librewolf restarts — re-load after every
  restart (identical for Zen). Opera unpacked loads persist (refresh icon after code changes).
- **Guide pointer:** the full per-browser steps live in `extension\README.md` (Librewolf/Zen/Opera
  sections) and plan §9 / §18.3 — §19 does not re-document them; it only adds the target-mode
  settings and the port caveat to those guides.

### 19.6 Phases & sub-agent assignments

| Phase | Scope | Assignee | Deliverable |
|---|---|---|---|
| **X1 — Extension target modes** | `background.js`: `target_mode`/`server_host`/`server_port`/`api_key`/`device_id` storage keys; direct POST to `/api/v2/ingest` with Bearer + `paused:true` awareness; live retarget hook; `popup.js` reads whichever target it points at (agent v1 endpoints vs server v2 + key); manifests unchanged (caveat documented); `node --check` + stubbed-runtime smoke tests (agent default, server mode, live switch) | **Q4SUB** | both modes verified against a live agent + live server |
| **X2 — Authoritative dedupe (server)** | `/current` web-over-app preference; unit/e2e tests pinning supersede semantics (covered interval → browser row excluded from summary/timeline/top-apps; one source per interval); device-id alignment e2e (agent + extension, same device) | **Q4SUB** | dedupe verified live; tests green |
| **X3 — Port separation docs** | co-location rule (agent 5600 / server 5601, Docker 18445) + host_permissions edit procedure for non-default ports, written into README + §17 status-page hint + extension README | **Q4LITE** (docs) | updated docs; no port-collision surprise |
| **X4 — Librewolf release/install guide refresh** | pointer section in `extension\README` (built folder = release, temporary add-on, restart caveat, target-mode + port caveats); confirm `build-extension.ps1` output unchanged | **Q4LITE** (docs) | refreshed guide pointers |

Ordering: X2 is server-side and testable against seeded data immediately; X1 → X2 e2e (direct-mode
dedupe needs X1's device-id story); X3/X4 docs run alongside. NO §5/§6 contract changes: direct
mode reuses the existing §5.4 ingest shape; the agent contract and v1 shapes stay pinned.

### 19.7 Status log

- [ ] 2026-12-16: §19 written — extension target modes (agent default / DIRECT-to-server via
  `storage.local` host+port+API key), server-authoritative dedupe (web events supersede
  browser-app rows for device+interval; `/current` prefers web; browser time never double-counted
  when agent + extension both active), port separation (agent 5600 / server 5600 bare / 18445
  Docker / 5601 co-located; host_permissions caveat for non-default ports), event-driven extension
  efficiency + server-side URL→detail enrichment, Librewolf release/install pointer.
  Implementation **pending** (phases X1–X4: code Q4SUB, docs Q4LITE).

---

## 20 — Audit fix plan (2026-12-16)

Consolidated from three read-only audits (server = Q4B, extension = Q4LITE, agent = Q4SUB).
Prioritized: P1 = data-loss / accuracy / security, P2 = robustness / performance, P3 = consistency / docs.

### 20.1 Server fixes (Q4B — `server\` + `ui\` hero)
P1:
- S1 include open (dur-0) segments in ALL range analytics (mirror `current_elapsed`, cap by device `last_seen`): summary/timeline/daily/heatmap/sunburst/trends/insights/goals/export + the idle union; tests. (Most impactful gap.)
- S2 login rate limit: do NOT trust `X-Forwarded-For` unless behind a configured proxy; use `ConnectInfo`; add per-username limit.
- S3 password reset invalidates that user's sessions.
- S4 merge by `(user,device,bucket,starttime_ms)` equality instead of "stream last row".
- S5 honor (or drop) the `category` param on `/analytics/daily` + `/analytics/trends`.
P2:
- S6 add `events(user_id, endtime_ms)` index; bound/stream large exports.
- S7 reader pool / per-request connections (WAL concurrent readers).
- S8 generalize column migrations (protect `categories.productivity` + future columns).
- S9 validate ingest `tz_offset_min` range (else NULL/400).
- S10 `spawn_blocking` around argon2 hash/verify.
- S11 allow `browser` (and future enrichment keys) as detail-like extras in late-detail merge.
- S12 evaluate or drop goal `schedule`.
- S13 delete or fence off dead SQL aggregation fast paths.
P3:
- S14 consistent custom-bucket policy; `day_start_hour` in week/month bounds; soften stale-web `/current`.
- S15 reconcile plan §5 shapes (wrappers) or update plan; add `--tz`/`TZ` or document Docker-UTC; true `rejected` counts; cap future timestamps.
- S16 CSV injection guard; bootstrap-admin hardening; purge expired sessions in retention loop.
- UI hero: render "site — detail" when `detail` present (currently site-only).

### 20.2 Agent fixes (Q4SUB — `agent\`)
P1:
- A1 paused-response HOLDS the queue (no `queue_delete`) + test (mirror device_disabled).
- A2 exit-while-paused must not re-extend an already-closed segment (`closed` flag).
- A3 suspend/sleep onset timestamp + onset token; resume closes open segment AT onset (sleep not credited to last app).
P2:
- A4 `/current` latest-start-first mirror of server (supersede only when browser-overlap).
- A5 server-only pause flag comparison (`server_paused()` getter).
- A6 setup CSRF: Origin/Referer host check or per-run nonce; gate re-setup.
- A7 char-safe hostname truncate (no panic under `panic=abort`).
- A8 http_client: connect inside one timeout; cap response body.
- A9 hook drain re-checks shutdown (PeekMessage loop).
- A10 fall back to polling on unexpected hook-thread death.
- A11 device_disabled hold gets backoff (no forever re-POST).
- A12 bind before tray spawn; MessageBox on fatal GUI-mode startup errors.
- A13 surface DB-writer send failures (health field / tray).
P3:
- A14 tz offset round to nearest minute.
- A15 HookController closed-handle hygiene.
- A16 document missing §13 v1 routes + dead `idle_threshold` writer + 503-while-paused deviation.
- A17 align agent/server idle-overlap (effective end) or document divergence.

### 20.3 Extension fixes (Q4LITE — `extension\`)
P1:
- E1 `device_disabled:true` HOLDS the queue (parity with agent relay) + test.
- E2 `yt-channel.js` set `reportedUrl` AFTER send resolves + `.catch()` unsets/retries.
- E3 clamp `maybeHeartbeat` duration (`Math.max(0,…)`, skip if `now<start`) — no negative-duration 400 loop.
P2:
- E4 openSeq guard hole: `seqAtReceipt==null` + no url → treat stale (skip).
- E5 worker-restart forces first emit (not heartbeat-gated).
- E6 pause not treated as pump failure (skip forced re-align).
- E7 verify `tabs.query({currentWindow})` per-browser; prefer windowId-driven if flaky.
P3:
- E8 remove stale README "agent /current lacks detail" passages; add `yt-channel.js` to build list.
- E9 popup Today bars slice per-kind (5 sites + 5 apps) not combined.
- E10 offline message differentiate 401/permission vs network.
- E11 server-mode device `hostname` best-effort or document omission.
- E12 unused reddit/x/twitch host_permissions: comment or drop.
- E13 smoke-test cases for E1/E3/E4.

### 20.4 Phases + assignment
- **Fix-S (Q4B):** server P1→P2→P3 + ui hero render. Boundary `server\` + `ui\`.
- **Fix-A (Q4SUB):** agent P1→P2→P3. Boundary `agent\`.
- **Fix-E (Q4LITE):** extension P1→P2→P3. Boundary `extension\`.
Order within each: P1 first (data loss / accuracy / security), then P2, then P3. Tests green per
component; rebuild agent exe + server image + reload extension after fixes land.

### 20.5 Status log
- [ ] 2026-12-16: §20 audit fix plan written; Fix-S/Fix-A/Fix-E dispatched (P1 first).
---

## 21 � Restart / shutdown robustness + tray menu fix (2026-12-17)

User reports after PC off?on: server shows a bogus shell process ("StartMenuExperienceHost") with a multi-hour elapsed, 0 devices/active, and the PC-off?on gap is not recorded as idle; the taskbar tray menu renders as an empty white bar (no Quit/options).

### 21.1 Shell/system process skip (agent)
- The window watcher must treat Windows shell/system hosts as NON-activity: skip exes like `StartMenuExperienceHost.exe`, `ShellExperienceHost.exe`, `SearchHost.exe`, `StartMenuHost.exe`, `ShellHost.exe`, `RuntimeBroker.exe`, `TextInputHost.exe`, `SearchProtocolHost.exe`, `SearchFilterHost.exe`, `Conhost.exe`, `LockApp.exe`, `LogonUI.exe` (never emit rows for them).
- Prevents bogus "StartMenuExperienceHost 9h" rows.

### 21.2 Shutdown/off?on gap recorded as IDLE (agent + server)
- On agent startup: compute the gap = now - last_event_ts. If gap > idle threshold: close any open segment at its start (do NOT let it span the off period) and emit an IDLE event covering [gap_start, gap_end] so the in-between time is idle on the server (not active/sleep). Seed the idle watcher's clock so the gap isn't double-counted.
- Server: treat a reporting gap as idle in analytics (open-segment/idle union) so the dashboard shows the gap as idle, and /current doesn't show a stale multi-hour app.

### 21.3 Tray menu fix (agent)
- The tray context menu renders as an empty white bar. Fix the Shell_NotifyIcon menu handling: ensure the popup menu is created and tracked on WM_CONTEXTMENU (or the tray callback message) so the options (Open status / Pause / Resume / Quit) appear and are clickable. Verify the menu is not empty.

### 21.4 Idle correctness while PC on
- Confirm idle detection works while the PC is on but the user is inactive (GetLastInputInfo), and the idle gap from 21.2 merges correctly with ongoing idle.

### 21.5 Phases + assignment
- Investigate (Q4B): read server db + agent db + sources; identify the exact error rows (StartMenuExperienceHost span, 0 devices, gap handling) and report.
- Implement (Q4SUB): 21.1 + 21.2 + 21.3 + 21.4 fixes; tests; rebuild exe.
- Orchestrator: verify + rebuild + publish.

### 21.6 Status log
- [ ] 2026-12-17: �21 written; Q4B investigate + Q4SUB implement dispatched.
