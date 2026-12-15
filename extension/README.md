# Browser Extensions — Activity Timer

Website-tracking extensions for **Librewolf**, **Zen Browser** (both Gecko/Firefox forks), and
**Opera** (Chromium). One shared codebase, two manifests, no dependencies. The extensions talk
**only to the local agent** (`activity-timer-agent.exe`), which caches events locally and relays
them to the remote main server (plan.md §3.3 / §6 / §18). The extension never talks to the server
directly.

> **Ordering (plan.md §18):** browser integration comes *after* the desktop agent. Download, run,
> and set up `activity-timer-agent.exe` first (§17 setup flow), then install an extension.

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
| `background.js` | Shared tracking logic (WebExtension API; `browser ?? chrome`) — posts tab events to the local agent |
| `popup.html` / `popup.js` / `popup.css` | Dark toolbar widget: current activity + today's top sites/apps, read from the agent |
| `manifest.firefox.json` | Librewolf **and Zen** manifest (MV3, `background.scripts`, gecko id `time-usage-tracker@local.dev`) |
| `manifest.chrome.json` | Opera/Chromium manifest (MV3, `service_worker`) |
| `build-extension.ps1` | Produces loadable `firefox\` and `chrome\` folders |

## Prerequisite: the local agent must be set up and running (§17)

The extensions POST to **`http://127.0.0.1:<port>/api/v1/buckets/aw-watcher-web/events`** where
`<port>` defaults to **5600**. That port is served by `activity-timer-agent.exe`, which:

- caches events in a local SQLite DB and answers `/current` + `/summary` instantly;
- relays batches to the main server (`POST /api/v2/ingest`, API-key auth) every ~10 s or ≥50 rows,
  attributed to the user you logged into during setup (§17.3);
- exposes `GET /health` → `{ok, agent:"activity-timer-agent", version, server_reachable, queued_events, paused, device_id}`.

**Check before installing any extension:** open `http://127.0.0.1:5600/health` — you should get
JSON with `"ok": true`. If `server_reachable` is `false`, the agent is up but cannot reach the main
server (events queue locally and are forwarded when it comes back).

## Where the agent port comes from / configuring it

- The agent listens on whatever `local_port` says in `agent.toml` (default **5600**). The §17
  post-setup status page (`http://127.0.0.1:<port>/status`) displays the **Agent port + version**,
  so you can copy it into the extension if you changed `local_port`.
- The extension reads **`agent_port` from `storage.local`**; if absent, it uses **5600**. Both
  `background.js` (event POSTs) and `popup.js` (`/current`, `/summary`) honor it.
- Set it from the extension's debug console (Librewolf/Zen: `about:debugging` → *Inspect* next to
  the loaded add-on; Opera: `opera://extensions` → inspect the service worker / popup):

  ```js
  browser.storage.local.set({ agent_port: 5601 }); // or chrome.storage.local in Opera
  ```

  A live change takes effect immediately (the background script listens on `storage.onChanged` and
  retries its buffer against the new port). The popup picks it up on the next refresh. Reset with
  `browser.storage.local.remove("agent_port")`.
- **Caveat:** both manifests declare `host_permissions` for `http://localhost:5600/*` and
  `http://127.0.0.1:5600/*` only. **If you change the agent port, add the new port to
  `host_permissions` in `manifest.firefox.json` and `manifest.chrome.json`, then re-run the build
  script** — otherwise the browser blocks the requests.

## Build (always step 0, all browsers)

```powershell
cd "E:\projects\time usage tracker"
powershell -ExecutionPolicy Bypass -File extension\build-extension.ps1
```

This creates `extension\firefox\` and `extension\chrome\`, each containing the right manifest
copied as `manifest.json` plus the shared files (`background.js`, `popup.html`, `popup.js`,
`popup.css`) — ready to load or zip. The script validates both manifests as JSON before copying.
There is **no Zen-specific build** — Zen loads the same `firefox\` folder.

## How the extension talks to the local agent

- **Events:** tab state changes are POSTed to
  `http://127.0.0.1:<port>/api/v1/buckets/aw-watcher-web/events` as
  `{"events":[{"timestamp_ms","duration_ms","data":{"url","title","browser"}}]}` (ActivityWatch
  `aw-watcher-web` bucket shape). The agent enriches domain/site itself, auto-creates the bucket,
  and queues the batch for server relay.
- **Browser brand:** every event's `data` carries `browser`, detected from the user agent —
  one of `Librewolf`, `Opera`, `Firefox`, `Edge`, `Chrome`, or `Browser`. This lets the server label
  browser-directed website time, so the dashboard can show **"Librewolf · YouTube"** style labels and
  filter by browser.
- **Heartbeat merge:** heartbeats re-send the same `timestamp_ms` + `data` with a growing
  `duration_ms`, so the agent's merge-on-ingest folds them into ONE growing event (no row spam).
  Sent on state change, on the 60 s alarm, and at most every 30 s while active.
- **Filtering:** only `http`/`https` URLs are tracked; `about:`, `moz-extension:`, `chrome:`,
  `file:` etc. are skipped.
- **Buffering on agent-down:** if the agent is down (or paused — it answers `503` while tracking is
  paused), events are buffered in `storage.local` (cap 500) and retried with exponential backoff
  (1 s → 60 s cap); delivery order is preserved. Nothing is lost. The agent itself relays to the
  server (§3.2/§6).
- **Popup:** reads `GET /api/v1/current` + `GET /api/v1/summary` from the same port.

---

## Install — Librewolf (step by step)

1. **Build** the extension folders (command above), or use a previous build if code is unchanged.
2. **Agent prerequisite:** confirm `activity-timer-agent.exe` is set up (§17) and running —
   `http://127.0.0.1:5600/health` returns `"ok": true` (use your configured port / the status page).
3. Open Librewolf → address bar → **`about:debugging#/runtime/this-firefox`**.
4. Click **"Load Temporary Add-on…"**.
5. Navigate to `extension\firefox\` and select **`manifest.json`** (selecting any file inside the
   built folder works too).
6. If the icon isn't visible, use the puzzle-piece (**toolbar → Manage extension**) and pin
   **Time Usage Tracker**. Click the toolbar icon: the popup shows the current site + today's
   totals (agent `/current` + `/summary`).
7. **Verify:** open a website → the popup shows it within a moment; agent `/health` shows
   `queued_events` climbing briefly then draining as the agent relays (~10 s flush). Server-side,
   the event appears in the server UI under your §17 setup user within ~10 s.
8. **After code changes:** re-run the build script, then `about:debugging` → reload (or remove +
   re-load) the temporary add-on.

**Important caveat:** temporary add-ons are **removed when Librewolf restarts** — you must re-load
them after every restart. A permanent install later = zip the `firefox\` folder and submit it to
AMO (addons.mozilla.org) for signing, then install the signed `.xpi` (out of scope for v2).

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
5. Pin the toolbar icon if needed; the popup behaves identically to Librewolf (agent `/current` +
   `/summary`).
6. **Verify:** same checklist as Librewolf — open a site, check the popup, then confirm the event
   appears server-side under the §17 setup user within ~10 s (relay flush).
7. **After code changes:** re-run the build script, then reload/re-load in `about:debugging`.

**Restart caveat (identical to Librewolf):** temporary add-ons are **removed when Zen restarts** —
re-load after every restart. Permanent install later = zip the `firefox\` folder and submit to AMO
for signing; install the signed `.xpi` (out of scope for v2).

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

1. Agent `GET /health` reachable and `"server_reachable": true`.
2. Popup widget shows the open site (agent-side, instant).
3. Agent `GET /api/v1/summary` includes the site within seconds (local cache).
4. **Server-side:** the event appears in the server UI under the §17 setup user within ~10 s
   (relay flush), with domain/site enrichment applied.

If step 4 fails while steps 1–3 pass, the agent→server relay is the suspect (check `agent.toml`
host/port/key and `server_reachable`), not the extension. If steps 2–3 fail, check the browser's
privacy/allowlist notes for that browser above.

## Notes

- Manifests keep the v1 display name ("Time Usage Tracker") and extension id; only the target
  changed (local agent instead of the old local server). The agent serves the identical v1-shaped
  endpoints, so no protocol change was needed.
- `host_permissions` cover port 5600 only — see **Where the agent port comes from** above before
  changing ports.