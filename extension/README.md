# Browser Extensions — Activity Timer

Website-tracking extensions for **Librewolf** (Firefox/Gecko) and **Opera** (Chromium).
One shared codebase, two manifests, no dependencies. In v2 the extensions talk **only to the
local agent** (`activity-timer-agent`), which caches events locally and relays them to the
remote main server (plan.md §3.3 / §6). The extension never talks to the server directly.

## Files

| File | Purpose |
|---|---|
| `background.js` | Shared tracking logic (WebExtension API; `browser ?? chrome`) — posts tab events to the local agent |
| `popup.html` / `popup.js` / `popup.css` | Dark toolbar widget: current activity + today's top sites/apps, read from the agent |
| `manifest.firefox.json` | Librewolf manifest (MV3, `background.scripts`) |
| `manifest.chrome.json` | Opera/Chromium manifest (MV3, `service_worker`) |
| `build-extension.ps1` | Produces loadable `firefox/` and `chrome/` folders |

## Prerequisite: the local agent must be running

The extensions POST to **`http://127.0.0.1:<port>/api/v1/buckets/aw-watcher-web/events`**
where `<port>` defaults to **5600**. That port is served by `activity-timer-agent.exe`
(the local agent), which:

- caches events in a local SQLite DB and answers `/current` + `/summary` instantly;
- relays batches to the main server (`POST /api/v2/ingest`, API key auth) every ~10 s or ≥50 rows;
- exposes `GET /health` → `{ok, agent:"activity-timer-agent", version, server_reachable, queued_events, paused, device_id}`.

Start it before using the extension (see the repo root README / `scripts/autostart.ps1`).
Quick check — open `http://127.0.0.1:5600/health` in the browser; you should get JSON with
`"ok": true`. If `server_reachable` is `false`, the agent is up but cannot reach the main
server (events queue locally and are forwarded when it comes back).

## Configuring the agent port

- The extension reads **`agent_port` from `storage.local`**; if absent, it uses **5600**.
  Both `background.js` (event POSTs) and `popup.js` (`/current`, `/summary`) honor it.
- Set it from the extension's debug console (Librewolf: `about:debugging` → *Inspect* next to
  the loaded add-on; Opera: `opera://extensions` → inspect the service worker / popup):

  ```js
  browser.storage.local.set({ agent_port: 5601 }); // or chrome.storage.local in Opera
  ```

  A live change takes effect immediately (the background script listens on
  `storage.onChanged` and retries its buffer against the new port). The popup picks it up on
  the next refresh. Reset with `browser.storage.local.remove("agent_port")`.
- **Caveat:** both manifests declare `host_permissions` for `http://localhost:5600/*` and
  `http://127.0.0.1:5600/*` only. **If you change the agent port, add the new port to
  `host_permissions` in `manifest.firefox.json` and `manifest.chrome.json`, then re-run the
  build script** — otherwise the browser blocks the requests.

## Build

```powershell
cd "E:\projects\time usage tracker"
powershell -ExecutionPolicy Bypass -File extension\build-extension.ps1
```

This creates `extension/firefox/` and `extension/chrome/`, each containing the right manifest
copied as `manifest.json` plus the shared files (`background.js`, `popup.html`, `popup.js`,
`popup.css`) — ready to load or zip. The script validates both manifests as JSON before copying.

## Install — Librewolf (step by step)

1. **Build** the extension folders (command above), or use the source folder directly.
2. **Start the agent**: make sure `activity-timer-agent.exe` is running on `127.0.0.1:5600`
   (or your configured port). Verify with `http://127.0.0.1:5600/health`.
3. Open Librewolf → address bar → **`about:debugging#/runtime/this-firefox`**.
4. Click **"Load Temporary Add-on…"**.
5. Navigate to the repo's `extension\firefox\` folder and select **`manifest.json`**
   (selecting any file inside the built `firefox/` folder works too).
6. The extension loads. If its icon isn't visible, click the puzzle-piece (**toolbar →
   Manage extension**) and pin **Time Usage Tracker**. Click the toolbar icon to open the
   popup widget — it shows the current site/app and today's totals, read from the agent's
   `GET /api/v1/current` + `GET /api/v1/summary`.
7. **Verify tracking**: open any website. The popup should show it within a moment; the
   agent's `/health` will show `queued_events` climbing briefly, then draining as the agent
   relays to the server (~10 s flush). Server-side, the event appears after that relay.
8. **After code changes**: `about:debugging` → reload (or remove + re-load) the temporary
   add-on.

**Important caveat:** temporary add-ons are **removed when Librewolf restarts** — you must
re-load them after every restart. A permanent install later = zip the `firefox/` folder and
submit to AMO for signing (out of scope for v2).

**Librewolf privacy notes:** `resistFingerprinting` / `privacy.resistFingerprinting`-related
prefs and policy-driven greppings (`policy.grep.*`) do **not** block fetches to
`http://127.0.0.1:5600` — the extension declares explicit `host_permissions` for
localhost/127.0.0.1 on the agent port, and the agent binds loopback only. If you use a
hardened policy file that blocks extension network access, allowlist the extension id
(`time-usage-tracker@local.dev`).

## Install — Opera (step by step)

1. **Build** the extension folders (command above).
2. Open **`opera://extensions`**.
3. Enable **Developer mode** (top-right toggle).
4. **Load unpacked** → select the built `extension\chrome\` folder.
5. Verify the same way: open a site, check the popup widget and the agent's `/health`.

If the widget or event uploads fail in Opera, check for a local/private network access
setting ("access to local addresses" / Local Network Access) and allow it for the extension —
recent Chromium builds gate requests from public contexts to local addresses; extensions with
explicit localhost `host_permissions` are normally exempt, but verify if data isn't arriving.

**After code changes:** `opera://extensions` → refresh icon on the extension (or remove +
re-load unpacked).

## How it talks to the agent

- Events are POSTed to `http://127.0.0.1:<port>/api/v1/buckets/aw-watcher-web/events` as
  `{"events":[{"timestamp_ms","duration_ms","data":{"url","title"}}]}`; the agent enriches
  domain/site itself, auto-creates the bucket, and queues the batch for server relay.
- Heartbeats re-send the same `timestamp_ms` + `data` with a growing `duration_ms`, so the
  agent merges them into one growing event (no row spam). Sent on state change, on the 60 s
  alarm, and at most every 30 s while active.
- Only `http`/`https` URLs are tracked; `about:`, `chrome:`, `moz-extension:`, `file:` etc.
  are skipped.
- The popup reads `GET /api/v1/current` and `GET /api/v1/summary` from the same port.
- If the agent is down (or paused — it answers `503` while tracking is paused), events are
  buffered in `storage.local` (cap 500) and retried with exponential backoff (1 s → 60 s cap)
  — nothing is lost.

## Notes

- Manifests keep the v1 display name ("Time Usage Tracker") and extension id; only the target
  changed (local agent instead of the old local server). The agent serves the identical
  v1-shaped endpoints, so no protocol change was needed.
- `host_permissions` cover port 5600 only — see **Configuring the agent port** above before
  changing ports.