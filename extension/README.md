# Browser Extensions — Activity Timer

Website-tracking extensions for **Librewolf**, **Zen Browser** (both Gecko/Firefox forks), and
**Opera** (Chromium). One shared codebase, two manifests, no dependencies. The extensions have two
**target modes** (plan.md §19.1) — the default is the local agent; an opt-in mode talks straight to
the main server:

| Mode | `storage.local` keys | Event POST | Popup reads |
|---|---|---|---|
| **agent** — DEFAULT | `agent_port` (default 5600) | `POST http://127.0.0.1:<agent_port>/api/v1/buckets/aw-watcher-web/events`, body `{"events":[…]}` | agent `/api/v1/current` + `/api/v1/summary` |
| **server** — DIRECT (opt-in) | `target_mode="server"`, `server_host`, `server_port`, `api_key`, `device_id` | `POST http://<server_host>:<server_port>/api/v2/ingest` with `Authorization: Bearer <api_key>`, body `{device:{id,…}, events:[{bucket:"aw-watcher-web",…}]}` (the existing §5.4 shape — no new endpoint) | server `/api/v2/current` + `/api/v2/summary` with the same Bearer key |

- `target_mode` absent → `"agent"` → today's behavior untouched (backward compat). A bare `mode` key
  is also accepted as an alias for `target_mode`.
- Live retarget: switching mode/host/port in `storage.local` takes effect immediately (the background
  script listens on `storage.onChanged`); buffered events retry against the NEW target. No extension
  reload needed. The popup picks changes up on its next refresh.
- **Ordering (plan.md §18/§19.1):** agent-first (§17 setup → §18 install) remains the DEFAULT and
  recommended path; direct mode is for agent-less machines or pointing the extension straight at a
  remote server.

> **Ordering caveat (plan.md §18):** with the default agent mode, browser integration comes *after*
> the desktop agent. Download, run, and set up `activity-timer-agent.exe` first (§17 setup flow), then
> install an extension.

## Browser matrix — which built folder each browser loads

| Browser | Engine | Load this folder | Load method |
|---|---|---|---|
| **Librewolf** | Gecko (Firefox fork) | `extension\firefox\` | `about:debugging` → Load Temporary Add-on |
| **Zen Browser** | **Gecko-based (Firefox fork)** | `extension\firefox\` — **unchanged, no Zen-specific build** | `about:debugging` → Load Temporary Add-on (same as Librewolf) |
| **Opera** | Chromium | `extension\chrome\` | `opera://extensions` → Developer mode → Load unpacked |

Zen needs **zero new code**: it is Gecko-based, so the existing Firefox MV3 build loads on it
unchanged. The temporary-add-on restart caveat applies identically (see the Zen guide below).

## Files

| File | Purpose |
|---|---|
| `background.js` | Shared tracking logic (WebExtension API; `browser ?? chrome`) — posts tab events to the configured target (agent or server); attaches YouTube `/watch` channel NAME supplied by the `yt-channel.js` content script (visible text only — never @handles/IDs), with a guarded-but-relaxed attach guard and a heartbeat/alarm retry-read for pages still lacking detail; closes the web row when the browser window loses focus and reopens it on focus-regain |
| `yt-channel.js` | **Content script** registered for `https://www.youtube.com/*` + `https://youtube.com/*` (run_at document_idle). Reads the channel NAME — PRIMARY from `window.ytInitialData` (the `/watch` owner-renderer title; read-only, no network/hooks), with robust DOM selectors as fallbacks — and sends `{type:"yt-channel", channel, url}` to the background. SPA navigation is detected three ways — wrapped `history.pushState`/`replaceState`, a ~2 s `location.href` poll safety net, and a live MutationObserver — so EVERY video re-reports once per page URL (fixes the old bug where the channel was lost on the second+ video); ytInitialData is FROZEN across SPA navigation, so it is trusted only when its videoId matches the URL's `v=` (freshness gate), and after a URL change the DOM is trusted only once the page re-renders (stale-owner guard — the old owner area is never stamped onto the new video); the report is stamped only AFTER the background send resolves, so a failed send retries on a later re-check |
| `popup.html` / `popup.js` / `popup.css` | Dark toolbar widget: current activity + today's top sites/apps, read from the configured target. The Current line shows the channel when present (`YouTube — <channel>`); Today bars also render `name — detail` when a `by_site` row carries detail — so you can verify extraction directly |
| `manifest.firefox.json` | Librewolf **and Zen** manifest (MV3, `background.scripts`, gecko id `time-usage-tracker@local.dev`, `content_scripts` for yt-channel.js) |
| `manifest.chrome.json` | Opera/Chromium manifest (MV3, `service_worker`, `content_scripts` for yt-channel.js) |
| `build-extension.ps1` | Produces loadable `firefox\` and `chrome\` folders — manifest as `manifest.json` + shared `background.js`, `yt-channel.js`, `popup.html`, `popup.js`, `popup.css` |
| `smoke-test.mjs` | Stubbed-runtime tests for the target modes + YouTube `/watch` channel-name extraction (content-script message attach + fake-DOM candidate tiers) + guard-relaxation scenarios (rehydrated-state acceptance, cross-page rejection, url-churn acceptance) + heartbeat/alarm retry-read + focus-based resume (`node extension\smoke-test.mjs`) — not shipped in the built folders |

## Target-mode configuration (storage.local)

Set the keys from the extension's debug console (Librewolf/Zen: `about:debugging` → *Inspect* next to
the loaded add-on; Opera: `opera://extensions` → inspect the service worker / popup):

```js
// --- agent mode (default — nothing to set; these are just the defaults) ---
browser.storage.local.set({ agent_port: 5600 });

// --- server mode (DIRECT) ---
browser.storage.local.set({
  target_mode: "server",          // "agent" (default) | "server"
  server_host: "my.server.example", // default 127.0.0.1
  server_port: 5601,              // default 5600 — see the co-location rule below
  api_key: "atk_...",             // per-user API key from the server UI (§5.3) — REQUIRED in server mode
  device_id: "dev-abc123",        // optional — see Device-id alignment below; auto-resolved otherwise
});
```

- **agent mode:** events go to the local agent, which enriches domain/site, caches locally, and relays
  batches to the main server (§3.2/§6). The popup reads the agent's `/api/v1/current` + `/summary`.
- **server mode:** events are stamped with `bucket:"aw-watcher-web"` and POSTed straight to
  `/api/v2/ingest` with the Bearer key; the device block also ships the browser machine's clock
  (`tz_offset_min`/`tz_name`, positive = east of UTC — same convention as the agent) so the server's
  day boundaries follow it. The device block carries NO hostname (E11: browsers expose none
  reliably and §5.4 makes it optional) — the server registers the device by id alone; agent mode
  ships the real hostname via the agent. The popup reads `/api/v2/current` + `/summary` with the
  same key.
- **Pause awareness (§5.4):** while tracking is paused the server answers `200 {paused:true}` and
  inserts nothing — the extension HOLDS the batch in its buffer and retries via the 60 s alarm (the
  agent-mode equivalent is the agent's `503`-while-paused). Nothing is lost either way.
- **Security note (§19.1):** the API key lives in `storage.local` (the browser profile) — same exposure
  class as the agent's gitignored `agent.toml`; never committed, never echoed into the popup UI.
- Reset everything: `browser.storage.local.remove(["target_mode","server_host","server_port","api_key","device_id","agent_port"])`.

## Device-id alignment (§19.1/§19.2 — the critical trap)

**Why it matters:** in DIRECT server mode there is **no agent-side cancel-out** (the extension talks
to the server itself), so the server's query-time dedupe is the only guard — and it is **per-device**.
If the desktop agent is ALSO running on that machine and reports under a DIFFERENT device id, the
agent's browser-app rows (device A) and the extension's web rows (device B) sit on two devices,
neither cancels the other, and **browser time double-counts** for the overlap.

**How alignment is achieved (automatic):** when the extension switches into server mode it reads the
local agent's `GET http://127.0.0.1:<agent_port>/health` (3 s timeout, best-effort) and reuses the
agent's `device_id` — so both sources land under ONE device id and the server's cancel-out dedupes
them. Generated ids are then re-checked periodically (every few minutes via the 60 s alarm, and on
any ingest pump failure), so alignment also happens when the agent wasn't up at startup/mode-switch.
Resolution order:

1. An explicit `device_id` in `storage.local` always wins (never overwritten, never re-checked). Copy
   the agent's id from its `/health`, the §17 status page, or the server's `/api/v2/devices` if you
   prefer setting it by hand.
2. Otherwise the agent's `/health` is read at startup / mode-switch; its id is reused + persisted.
3. With no agent reachable, a stable generated id `ext-<brand>-<random hex>` (e.g.
   `ext-librewolf-1a2b3c4d5e6f7a8b`) is persisted. A previously GENERATED id is re-checked against
   `/health` every few minutes and on pump failure, so alignment happens automatically as soon as an
   agent appears — no restart or reload needed.

If the ids ever mismatch (agent down at switch time, agent reinstalled with a new id), browser time
double-counts for the overlap until you align: set `device_id` to the agent's current id (step 1) or
remove `device_id` and reload the extension (steps 2–3 re-run). Genuinely separate machines keep their
own device ids — that scoping is intentional (two machines browsing concurrently must not cancel each
other out).

## Prerequisite: the local agent must be set up and running (§17) — agent mode

In the DEFAULT agent mode the extensions POST to **`http://127.0.0.1:<port>/api/v1/buckets/aw-watcher-web/events`**
where `<port>` defaults to **5600**. That port is served by `activity-timer-agent.exe`, which:

- caches events in a local SQLite DB and answers `/current` + `/summary` instantly;
- relays batches to the main server (`POST /api/v2/ingest`, API-key auth) every ~10 s or ≥50 rows,
  attributed to the user you logged into during setup (§17.3);
- exposes `GET /health` → `{ok, agent:"activity-timer-agent", version, server_reachable, queued_events, paused, device_id}`.

**Check before installing any extension:** open `http://127.0.0.1:5600/health` — you should get
JSON with `"ok": true`. If `server_reachable` is `false`, the agent is up but cannot reach the main
server (events queue locally and are forwarded when it comes back).

In **server mode** the agent is optional — the extension talks to the server directly (see above).

## Port separation (§19.3) + host_permissions caveat

| Component | Port | Notes |
|---|---|---|
| Agent `local_port` | **5600** default | loopback `127.0.0.1` bind only; `agent.toml` / §17 setup page |
| Server (bare/remote) | **5600** default | binds `0.0.0.0` (`server\src\main.rs --port`) |
| Server (Docker) | **18445 → 5600** mapped | `docker-compose.yml` |
| Extension target port | `agent_port` default **5600** (agent mode) / `server_port` default **5600** (server mode) | `storage.local` |

**Co-location rule:** when agent + server run on the SAME machine they must not share a port — the
agent stays **5600**, the server moves to **5601** (`activity-timer-server.exe --port 5601`, or Docker
on 18445). The agent binds loopback, the server binds 0.0.0.0; a collision makes one bind fail at
startup. Then set the extension's `server_port: 5601` (server mode) — agent mode keeps using
`agent_port: 5600`. The §17 post-setup status page shows the agent's **local_port**, so you know what
to put in `agent_port`.

**host_permissions (pre-granted):** both manifests declare:

```json
"host_permissions": [
  "http://localhost:5600/*", "http://127.0.0.1:5600/*",
  "https://www.youtube.com/*", "https://youtube.com/*"
]
```

(E12: the former reddit/x/twitter/twitch entries were DROPPED — unused: tab `url`/`title` metadata
comes from the `tabs` permission (no per-host permission needed), reddit/x/twitch detail is parsed
SERVER-SIDE from the URL, and no content script or fetch touches those hosts. The YouTube entries stay:
the `yt-channel.js` content script registers there and the one-shot `tabs.executeScript` fallback read
needs YouTube host permission.) Firefox may show a single install-confirmation listing the YouTube sites
when the add-on loads; accept it once and you never have to touch the permissions UI again (without them,
Firefox reports *"can't read and change data on this site"* on YouTube). The **port 5600 entries are still the only loopback
coverage** — any non-default target requires editing `host_permissions` in `manifest.firefox.json` AND
`manifest.chrome.json`, then re-running `build-extension.ps1` — otherwise the browser blocks the
requests:

- agent on 5601 → add `http://localhost:5601/*` + `http://127.0.0.1:5601/*`;
- direct-to-server co-located on 5601 (or Docker's 18445) → add that port's entries;
- a REMOTE server host → add `http://<server_host>:<port>/*` (and `https://…` if the server is behind
  TLS — note plain `http` to a remote host exposes the API key on the wire; prefer TLS/reverse proxy).

Example — for a co-located setup keep ALL shipped entries (loopback + YouTube) and add the 5601
pair:

```json
"host_permissions": [
  "http://localhost:5600/*", "http://127.0.0.1:5600/*",
  "https://www.youtube.com/*", "https://youtube.com/*",
  "http://localhost:5601/*", "http://127.0.0.1:5601/*"
]
```

## Build (always step 0, all browsers)

```powershell
cd "E:\projects\time usage tracker"
powershell -ExecutionPolicy Bypass -File extension\build-extension.ps1
```

This creates `extension\firefox\` and `extension\chrome\`, each containing the right manifest
copied as `manifest.json` plus the shared files (`background.js`, `yt-channel.js`, `popup.html`,
`popup.js`, `popup.css`) — ready to load or zip. The script validates both manifests as JSON before copying.
There is **no Zen-specific build** — Zen loads the same `firefox\` folder. The built folder IS the
Librewolf release artifact (§19.5); permanent install later = zip it for AMO signing (out of scope).

After code changes, sanity-check without a browser:

```powershell
node --check extension\background.js
node --check extension\popup.js
node extension\smoke-test.mjs   # stubbed-runtime target-mode + channel-extraction tests
```

## How the extension talks to its target

- **Events (agent mode):** tab state changes are POSTed to
  `http://127.0.0.1:<port>/api/v1/buckets/aw-watcher-web/events` as
  `{"events":[{"timestamp_ms","duration_ms","data":{"url","title","browser"}}]}` (ActivityWatch
  `aw-watcher-web` bucket shape). The agent enriches domain/site itself, auto-creates the bucket,
  and queues the batch for server relay.
- **Events (server mode):** same events, but POSTed to `/api/v2/ingest` as
  `{device:{id, os?, tz_offset_min?, tz_name?}, events:[{bucket:"aw-watcher-web", timestamp_ms, duration_ms, data}]}`
  with `Authorization: Bearer <api_key>`. The server enriches domain/site/detail at ingest (§5.4) and
  auto-creates device + bucket on first sight.
- **Browser brand:** every event's `data` carries `browser`, detected from the user agent —
  one of `Librewolf`, `Opera`, `Firefox`, `Edge`, `Chrome`, or `Browser`. This lets the server label
  browser-directed website time, so the dashboard can show **"Librewolf · YouTube"** style labels and
  filter by browser.
- **Heartbeat merge:** heartbeats re-send the same `timestamp_ms` + `data` with a growing
  `duration_ms`, so merge-on-ingest folds them into ONE growing event (no row spam) — in both modes.
  Sent on state change, on the 60 s alarm, and at most every 30 s while active.
- **Concurrent multi-tab tracking:** the tracked set is the FOCUSED tab PLUS every tab with
  AUDIBLE audio (playing video) — discovered via `tabs.query({audible:true})` inside every sync pass
  (tab activation / focus change / tracked-tab URL-title change / the 30 s timer / the 60 s alarm).
  `tabs.onUpdated` does NOT report audible changes, so audible tabs are found by query rather than by
  polling — one cheap query pair per sync, heartbeats gated at 30 s (no polling storms). Each
  concurrently-active tab keeps its OWN per-tab state and emits its OWN open/close event stream (own
  url/title/detail/browser), so a video playing in one tab while a second site is scrolled in another
  are BOTH counted — the agent/server sums per-site across concurrent tabs. A tab that loses focus but
  STAYS audible keeps its segment open; losing both focus and audio (or closing the tab via
  `tabs.onRemoved`) closes its segment with its exact duration. Browser-window blur closes ALL open
  segments (away time isn't counted) and focus-regain reopens the focused + audible tabs.
- **Filtering:** only `http`/`https` URLs are tracked; `about:`, `moz-extension:`, `chrome:`,
  `file:` etc. are skipped. URL → channel/subreddit/account enrichment is SERVER-SIDE (§19.4) for
  URL-parseable sites, so the known-site list grows without an extension update — with one exception,
  see the next bullet.
- **Channel on `/watch` pages via a CONTENT SCRIPT:** a `youtube.com/watch?v=…` URL carries no channel
  handle, so URL enrichment yields site-only there. The `yt-channel.js` content script (registered in
  BOTH manifests for `https://www.youtube.com/*` + `https://youtube.com/*`, run_at document_idle) closes
  that gap: it reads the channel NAME — PRIMARY from `window.ytInitialData` (read-only), with the page DOM as fallbacks — and sends `{type:"yt-channel", channel, url}` to
  the background, which stamps `data.detail` + `data.detail_kind:"channel"` on the CURRENT open event for
  that tab — server enrichment passes supplied detail through untouched. **Why a content script:** YouTube
  is an SPA, so the old one-shot `tabs.executeScript` read could run before the owner-area markup existed
  and return nothing (the row stayed site-only "YouTube"). **SPA navigation (the big fix):** YouTube
  switches videos via History-API `pushState`/`replaceState` — no `popstate`/`hashchange` fires — so the
  script detects navigation three ways: the history methods are WRAPPED (immediate detection), a ~2 s
  `location.href` poll is a safety net for navigations that bypass the wrapper, and a LIVE MutationObserver
  (no longer disconnects after reporting; throttled) catches late DOM fills. `reportedUrl` resets on every
  URL change, so EVERY video re-reports once per page URL — previously the channel was lost on the second+
  video. The PRIMARY source is `window.ytInitialData` (`videoSecondaryInfoRenderer.owner.videoOwnerRenderer.title`), freshness-gated to the URL's `v=` (it is frozen on SPA navigation); DOM candidates are then collected in priority order and prefer the VISIBLE channel NAME text over href
  handles — ALL OWNER-SCOPED to the video's own owner area: name-element inner anchor (`ytd-channel-name`
  / `#channel-name`) → owner-card `@` anchors (`ytd-video-owner-renderer` / `#owner` / `ytd-watch-metadata`)
  → owner-container `/channel/` link text → dedicated owner name elements (`#owner-channel-name`).
  DOCUMENT-WIDE scans are deliberately NOT used: a bare `a[href*="/@"]` / `a[href*="/channel/"]` also
  matches sidebar / related-card / live-chat anchors, which caused the wrong-channel bug (a sidebar
  channel stamped onto a video it doesn't belong to — e.g. a live stream's chat users); a page whose
  owner area yields nothing stays URL-only, and LIVE streams report the video owner, never the sidebar.
  The @handle from an OWNER-scoped anchor's href is only a last resort when no visible text
  exists. Candidates that are empty, `"YouTube"`, or a legacy `UC…` channel ID are rejected, so the
  stamped value is always a clean NAME (e.g. `"vlogbrothers"` — never `"@vlogbrothers"` or `"UCh…"`).
  The background holds the page's FIRST event until detail arrives or a 2.5 s deadline passes, so all
  events of the page carry identical data and merge-on-ingest folds them into ONE row — no
  duplicate/overlapping rows. Attach is GUARDED — but RELAXED — so a late message from an older video
  can't stamp the wrong channel onto a newer page WITHOUT dropping legitimate messages: a url-bearing
  message is rejected only when it is genuinely cross-page (different host / different `v=` video id);
  url churn that doesn't change the video (the `&t=` playback marker) is accepted. A url-less message
  is skipped only when NO state existed at receipt (E4) or its receipt-time openSeq no longer matches;
  a rehydrated state WITHOUT openSeq (older-version persistence) can't run the seq check, so its
  messages are accepted. A second message for the same page is ignored (first clean value wins).
  At the deadline a one-shot `tabs.executeScript` fallback read re-reads the DOM, which recovers
  detail on RE-OPENS (focus-regain / title-change / worker-restart) where the content script won't
  re-report for an already-reported URL. **Intermittent-loss retry:** the content-script message path
  can still lose detail (MV3 worker races, rehydrated state, guard drops) and the deadline read is
  one-shot — so EVERY ~30 s heartbeat pass and the 60 s alarm ALSO retry that read for a `/watch` page
  whose open event still lacks detail. When a retry yields a channel it is attached to the open event
  (re-emit SAME `timestamp_ms` + data+detail, so the agent/server late-detail merge folds it into the
  existing row) and retries STOP for that page (per-tab `detailObtained`). Every failure (no message,
  empty read, failed fallback) falls back to URL-only. reddit/x/twitch need no DOM read: their URLs
  already parse to subreddit/account/channel (the mechanism is table-driven in `background.js` if
  another host ever needs it).
- **Focus-based resume (leave/return precision):** `tabs.onActivated` only fires for tab changes
  INSIDE browser windows — switching to a desktop app and back can fire nothing, which would leave the
  web row heartbeating across the excursion and never resuming. The background also listens on
  `windows.onFocusChanged` (supported by both Firefox/Gecko and Chromium): when the browser window
  LOSES focus ALL open rows close (the focused tab AND every audible tab) with their EXACT durations;
  when it REGAINS focus the focused tab's and any audible tab's pages reopen as fresh events (duration
  0). State reconciliation prevents duplicate opens, and the
  60 s alarm won't reopen rows while the browser stays unfocused. The agent side already closes its app
  row on leaving the browser (event-driven foreground capture) and cancel-out dedupes any residual
  overlap — leave/return is precise end-to-end with no double-counting.
- **Buffering:** if the target is down (or paused), events are buffered in `storage.local` (cap 500)
  and retried with exponential backoff (1 s → 60 s cap); delivery order is preserved. Nothing is lost.
  Event-driven only — no polling (§19.4): tab listeners + one 60 s alarm for re-check/retry.
- **Popup:** reads `GET …/current` + `GET …/summary` from the configured target (agent v1 or server v2
  + Bearer key). On-demand only — it fetches when opened/refreshed; the 1 s tick just re-renders the
  duration readout. In agent mode the agent's `/api/v1/current` is **web-preferred** — while the
  extension is actively posting it reports the **extension's website entry** (site + title), not the
  agent's window-title entry — so the popup shows the extension's own website entry; it is NOT a mirror
  of what the desktop exe (window watcher) reports. (When the extension goes quiet, the window entry
  takes over — expected.) **The Current line shows the channel when present** — `YouTube — <channel>`
  (e.g. "YouTube — vlogbrothers") — so you can verify the content-script extraction directly in the
  popup: BOTH targets expose `detail` on `/current` and on the `by_site` summary rows. **Today bars**
  slice each kind independently — top 5 sites + top 5 apps (not one combined slice) — and render
  `name — detail` when a row carries detail. If the popup reports "Not authorized (HTTP 401/403)",
  the target rejected the API key/credentials — check `api_key` (server mode); a plain network
  failure names the target to start/verify instead.

---

## Install — Librewolf (step by step)

1. **Build** the extension folders (command above), or use a previous build if code is unchanged.
2. **Agent prerequisite (agent mode):** confirm `activity-timer-agent.exe` is set up (§17) and running —
   `http://127.0.0.1:5600/health` returns `"ok": true` (use your configured port / the status page).
   In server mode this step is optional — configure the target keys instead.
3. Open Librewolf → address bar → **`about:debugging#/runtime/this-firefox`**.
4. Click **"Load Temporary Add-on…"**.
5. Navigate to `extension\firefox\` and select **`manifest.json`** (selecting any file inside the
   built folder works too).
6. If the icon isn't visible, use the puzzle-piece (**toolbar → Manage extension**) and pin
   **Time Usage Tracker**. Click the toolbar icon: the popup shows the current site + today's totals.
7. **Verify:** open a website → the popup shows it within a moment; agent `/health` shows
   `queued_events` climbing briefly then draining as the agent relays (~10 s flush). Server-side,
   the event appears in the server UI under your §17 setup user within ~10 s.
8. **After code changes:** re-run the build script, then `about:debugging` → reload (or remove +
   re-load) the temporary add-on.

**Important caveat:** temporary add-ons are **removed when Librewolf restarts** — you must re-load
them after every restart (§19.5). A permanent install later = zip the `firefox\` folder and submit it
to AMO (addons.mozilla.org) for signing, then install the signed `.xpi` (out of scope for v2).

**Librewolf privacy notes:** `resistFingerprinting` and policy greppings do **not** block fetches
to `http://127.0.0.1:5600` — the extension declares explicit localhost/127.0.0.1
`host_permissions`, and the agent binds loopback only. If you use a hardened policy file that
blocks extension network access, allowlist the extension id (`time-usage-tracker@local.dev`).

## Install — Zen Browser (step by step)

Zen is **Gecko-based**, so it loads the exact same `extension\firefox\` build — no new code, no
Zen-specific build exists.

1. **Build** the extension folders (command above) — you get `extension\firefox\` as usual.
2. **Agent prerequisite:** same as Librewolf — `http://127.0.0.1:5600/health` → `"ok": true`.
3. Open Zen → address bar → **`about:debugging#/runtime/this-firefox`**.
4. Click **"Load Temporary Add-on…"** and select `extension\firefox\manifest.json`.
5. Pin the toolbar icon if needed; the popup behaves identically to Librewolf.
6. **Verify:** same checklist as Librewolf — open a site, check the popup, then confirm the event
   appears server-side under the §17 setup user within ~10 s (relay flush).
7. **After code changes:** re-run the build script, then reload/re-load in `about:debugging`.

**Restart caveat (identical to Librewolf):** temporary add-ons are **removed when Zen restarts** —
re-load after every restart (§19.5). Permanent install later = zip the `firefox\` folder and submit to
AMO for signing; install the signed `.xpi` (out of scope for v2).

**Zen privacy-default check:** Zen ships stricter privacy defaults than stock Firefox. The
extension's explicit `http://127.0.0.1:5600/*` / `http://localhost:5600/*` `host_permissions` are
the exemption path — if tab events don't arrive, check the browser's network/content-blocking
settings for the extension id (`time-usage-tracker@local.dev`) and allowlist it (same check as the
Librewolf privacy note). The fix is documentation/allowlisting, not code.

## Install — Opera (step by step)

1. **Build** the extension folders (command above) — Opera loads `extension\chrome\`.
2. **Agent prerequisite:** same — `http://127.0.0.1:5600/health` → `"ok": true`.
3. Open **`opera://extensions`**.
4. Enable **Developer mode** (top-right toggle).
5. **Load unpacked** → select the built `extension\chrome\` folder.
6. Pin the toolbar icon if needed; verify exactly as above: open a site, check the popup widget and
    the agent's `/health`, then confirm the event appears server-side under the §17 setup user
    within ~10 s.
7. **After code changes:** re-run the build script, then `opera://extensions` → refresh icon on the
   extension (no restart caveat — unpacked loads persist).

**Local-network-access note:** recent Chromium builds gate requests from public contexts to local
addresses ("access to local addresses" / Local Network Access). Extensions with explicit localhost
`host_permissions` are normally exempt — if data isn't arriving, verify this setting for the
extension (plan.md §9 note carries over).

---

## Verification checklist (run in EVERY browser)

Agent mode (default):

1. Agent `GET /health` reachable and `"server_reachable": true`.
2. Popup widget shows the open site (agent-side, instant).
3. Agent `GET /api/v1/summary` includes the site within seconds (local cache).
4. **Server-side:** the event appears in the server UI under the §17 setup user within ~10 s
   (relay flush), with domain/site enrichment applied.

Server mode (direct):

1. `target_mode`/`server_host`/`server_port`/`api_key` set; non-default port/host covered by
   `host_permissions` (see the caveat above) and the extension rebuilt/reloaded.
2. Popup widget shows the open site within seconds (server `/api/v2/current`).
3. Server `GET /api/v2/summary` includes the site immediately, enriched (domain/site/detail).
4. **Dedupe check (§19.2):** with the desktop agent also active on that machine, browser time is
   counted ONCE — confirm the extension's `device_id` matches the agent's (`/health` → `device_id`,
   or server `/api/v2/devices` shows ONE device for the machine), and the server UI/dashboard shows
   website rows, not a duplicated browser-app row.

Channel name + focus-resume checks (run in EVERY browser):

1. **Channel on `/watch`:** open a YouTube watch video → within seconds the server UI shows the row as
   **"YouTube — <channel>"** with the channel NAME (e.g. "vlogbrothers"), never "@handle" or a "UC…"
   ID. The extension popup's Current line also shows `YouTube — <channel>` once the event reaches the
   target — both `/current` endpoints expose `detail`. Site-only "YouTube" means
   the content script found no usable name and fell back to URL-only (check that the page was fully
   loaded when opened; the background holds the first event for 2.5 s waiting for the channel message).
2. **Leave/return resume:** with a video playing, switch to a desktop app → the web row STOPS at the
   moment of leaving (exact duration) and the agent's app row takes over; return to the browser → the
   video row RESTARTS as a fresh row. No time is counted for the excursion on either side, and no
   duplicate/overlapping rows appear across the excursion.
3. **SPA-navigation re-report:** play one video, then click ANOTHER video in the same tab (YouTube navigates
   via the History API — no page reload) → the second video's row ALSO shows **"YouTube — <channel>"** within
   seconds (the content script re-reports on every navigation). The first video's channel must NOT be stamped
   onto the second video, and neither row should be duplicated. The popup's Today bars show the channel
   suffix (`YouTube — <channel>`) once the rows reach the target.

If step 4 fails in agent mode while steps 1–3 pass, the agent→server relay is the suspect (check
`agent.toml` host/port/key and `server_reachable`), not the extension. If steps 2–3 fail, check the
browser's privacy/allowlist notes for that browser above.

## Communication troubleshooting — verify the extension → agent → server chain

When a site (or a YouTube channel) doesn't show up, walk the chain in order:

1. **Agent `/health`** (`http://127.0.0.1:<agent_port>/health`): `"ok": true`;
   `"server_reachable": true` = the agent can reach the main server; `"queued_events"` climbs briefly
   then drains as batches relay (~10 s flush). A queue that keeps growing (or `server_reachable:false`)
   points at the relay (`agent.toml` host/port/key), not the extension — events queue locally and are
   never lost.
2. **Popup CURRENT line:** open a YouTube `/watch` video → within seconds the Current line shows the
   site entry. It reads the configured target's `/current`; in agent mode that is the agent's
   `/api/v1/current`, which is **web-preferred** — while the extension posts it reports the
   **extension's website entry**, not the agent's window-title entry (dispel the "the extension just
   reports what the exe reports" reading — the popup is the extension's own website entry). The channel
   suffix appears as soon as the event reaches the target — both `/current` endpoints expose `detail`
   (server instantly; agent from its local cache).
3. **Server top-sites / dashboard:** within ~10 s (relay flush) the row shows **"YouTube — <channel>"**
   with the channel NAME (e.g. "vlogbrothers"). If the dashboard shows only the video title or
   site-only "YouTube", one of two things happened:
   - the **content-script DOM read fell back** — no usable channel name (page not fully loaded when
     opened; the background holds the page's first event 2.5 s waiting for the channel message, then
     falls back to URL-only); or
   - the **web event isn't reaching the server** — check the agent's `queued_events` /
     `server_reachable` / relay config (agent mode), or `host_permissions` + target keys (server mode).
4. **After code changes:** re-run `build-extension.ps1`, then reload the extension — Librewolf/Zen:
   `about:debugging` → reload (or remove + re-load); Opera: `opera://extensions` → refresh the
   extension. A stale build/add-on is the most common cause of "my change didn't appear".

## Notes

- Manifests keep the v1 display name ("Time Usage Tracker") and extension id; §19 only adds the
  target-mode settings + port caveat documentation — manifests are otherwise unchanged (§19.5: build
  script output unchanged).
- `host_permissions` pre-grant localhost/127.0.0.1 port 5600 **plus** YouTube (content script +
  executeScript fallback; the reddit/x/twitch entries were dropped as unused — their detail is parsed
  server-side and tab url metadata comes from the `tabs` permission) — no manual permission change is
  needed; see
  **Port separation (§19.3)** above before changing ports or targeting a remote host.
- Server-side dedupe is authoritative (§19.2): web (extension) events supersede desktop browser-app
  rows for the same device+interval in summary/timeline/top-apps/daily/trends/sunburst/export, and
  `/current` prefers the web entry — so browser time is never recorded twice when agent + extension
  are both active (agent mode: suppress at ingest + cancel at query; direct mode: cancel at query with
  aligned device ids).

## Permanent install (survives restarts)

Temporary add-ons (about:debugging) are **unloaded when the browser restarts** — re-load them after
every restart. A permanent install via `.xpi` **survives restarts** — no re-load needed. For a
PERMANENT install:

**Librewolf / Zen (Firefox/Gecko):**
1. Run `extension\make-extension-xpi.ps1` → produces `extension\firefox.xpi`.
2. `about:config` → set `xpinstall.signatures.required` = `false` (allows local unsigned installs).
3. `about:addons` → "Install Add-on From File..." → pick `extension\firefox.xpi`.
   The extension is now installed permanently and stays across restarts.
(Alternative signed route: submit the xpi to AMO as unlisted, then install the signed build.)

**Opera (Chromium):** `opera://extensions` → Developer mode → Load unpacked → `extension\chrome\`
folder. Unpacked loads persist across restarts (no signature needed). `extension\chrome.zip` is the
folder zip if you prefer.

Note: after any code change, rebuild (`build-extension.ps1` / `make-extension-xpi.ps1`) and reinstall
the xpi (or refresh the unpacked Opera load).

### Permanent-install verification checklist (YouTube channel)

Run after a PERMANENT xpi install (Librewolf/Zen; the same checks apply to the Opera unpacked load):

1. **Panel permission on YouTube:** open `https://www.youtube.com/` → toolbar puzzle-piece → the
   extension's entry must show **"Can always read and change data on this site"** — the YouTube
   `host_permissions` are granted and the `yt-channel.js` content script can run. Without this the
   channel is never read.
2. **Popup CURRENT within ~30–40 s:** open a YouTube `/watch` video → the popup's CURRENT line shows
   **"YouTube — <channel>"**. The content script normally reports immediately; if that message is
   lost, the background's heartbeat/alarm fallback re-read (every ~30 s while the page still lacks
   detail) attaches it, so expect the channel within ~30–40 s of opening the video.
3. **Stored detail on the agent** (agent mode, port 5600) — PowerShell:

   ```powershell
   Invoke-RestMethod http://127.0.0.1:5600/api/v1/summary | ConvertTo-Json -Depth 5
   ```

   The `by_site` rows for YouTube carry `"detail": "<channel>"` + `"detail_kind": "channel"`; while
   the video is open, `Invoke-RestMethod http://127.0.0.1:5600/api/v1/current | ConvertTo-Json -Depth 5`
   returns the web entry with the same `detail`. (The agent exposes no raw GET event-list endpoint —
   `GET /api/v1/buckets/:id/events` is not implemented — so `summary`/`current` are the read path.)
4. **Troubleshooting:**
   - **CURRENT shows site-only "YouTube" BUT the stored rows carry `detail`** → display fallback:
     the agent's `/api/v1/current` is web-preferred and passes the same-domain web entry's detail
     through, so reopen/refresh the popup — the channel appears on the next render.
   - **Stored rows have NO `detail` at all** → the content script / fallback read isn't running:
     re-check the panel permission (step 1), then rebuild and reinstall a fresh xpi
     (`make-extension-xpi.ps1` → remove the old add-on in `about:addons` → install the new one).
5. **Temporary vs permanent:** temporary add-ons (about:debugging) are **unloaded on every restart**
   (re-load after each restart); the permanent xpi install **survives restarts** — verify once after
   installing, and again only after a code change + reinstall.
