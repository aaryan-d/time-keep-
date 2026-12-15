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