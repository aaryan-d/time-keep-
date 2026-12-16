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

One shared codebase, two builds. Extensions have two **target modes** (plan.md §19.1): the
default is the local agent (extensions post to it; it caches and relays to the server), and an
opt-in **direct-to-server** mode posts straight to the main server (`/api/v2/ingest`, Bearer
API key) — for agent-less machines or pointing at a remote server. Full details:
`extension\README.md`.

**Step 0 — build (always):**

```powershell
powershell -ExecutionPolicy Bypass -File extension\build-extension.ps1
```

Creates `extension\firefox\` (Librewolf **and Zen** — Zen is Gecko-based, same build)
and `extension\chrome\` (Opera).

**Prerequisite (default agent mode):** agent set up and running —
`http://127.0.0.1:5600/health` returns `"ok": true` (use your configured port / the status
page). In direct-to-server mode the agent is optional — configure the target keys below.

### Librewolf + Zen (Gecko)

1. Open `about:debugging#/runtime/this-firefox` → **Load Temporary Add-on…** →
   select `extension\firefox\manifest.json`.
2. Pin the toolbar icon if needed (puzzle-piece → Manage extension).
3. **Restart caveat:** temporary add-ons are **removed when the browser restarts** —
   re-load after every restart. (Permanent install later = zip the folder, submit to
   AMO for signing.)
4. **Privacy:** hardened policy files can block extension network access — allowlist the
   extension id `time-usage-tracker@local.dev` if events don't arrive.

### Opera (Chromium)

1. Open `opera://extensions` → enable **Developer mode** → **Load unpacked** →
   select the `extension\chrome\` folder. Unpacked loads persist across restarts; after
   code changes just refresh the extension.
2. **Local-network-access note:** recent Chromium builds gate requests to local
   addresses. Extensions with explicit localhost `host_permissions` are normally exempt —
   if data isn't arriving, verify this setting for the extension.

### YouTube channel extraction — "YouTube — <channel>"

`yt-channel.js` is a **content script** registered for `youtube.com` pages in both builds. On a
`/watch` page it reads the channel NAME from the DOM (visible text preferred — never @handles or
"UC…" IDs) and stamps it on the web event, so YouTube rows carry a channel instead of staying
site-only. The popup's **CURRENT** line shows **"YouTube — <channel>"** when the target exposes the
detail: direct-to-server mode shows it instantly; in default agent mode the agent's
`/api/v1/current` is web-preferred and passes the cached `detail` through, so the popup shows the
channel as soon as the event reaches the agent (within ~30–40 s when the heartbeat fallback read
attached it). Note the popup reads the agent's `/api/v1/current`, which
is **web-preferred** — while the extension is posting it shows the extension's website entry, not the
agent's window-title entry. Site-only on the dashboard means the DOM read fell back (page not fully
loaded) or the event hasn't arrived yet — see Troubleshooting below.

### Target modes & ports (agent / direct-to-server)

All settings live in the extension's `storage.local` (set from the debug console:
`about:debugging` → Inspect; Opera: `opera://extensions` → inspect the service worker/popup):

| Key | Default | Meaning |
|---|---|---|
| `target_mode` | `"agent"` | `"agent"` \| `"server"` — picks the event target + popup source (bare `mode` key also works) |
| `agent_port` | `5600` | agent-mode target port (also where server mode reads `/health` for device-id alignment) |
| `server_host` | `127.0.0.1` | main-server host (server mode) |
| `server_port` | `5600` | main-server port (server mode — co-located: use `5601`) |
| `api_key` | — | Bearer key for `/api/v2/ingest` — **required** in server mode |
| `device_id` | auto | stable device id (server mode — see alignment below) |

Changes apply live (no reload); buffered events retry against the new target; the popup reads
the chosen target. Reset:
`browser.storage.local.remove(["target_mode","server_host","server_port","api_key","device_id","agent_port"])`.

**Switch to direct-to-server:**

```js
browser.storage.local.set({
  target_mode: "server",
  server_host: "my.server.example", // or 127.0.0.1
  server_port: 5601,                // wherever the server actually listens
  api_key: "atk_...",               // server UI → Settings → API keys
});
```

Events go straight to `POST http://<server_host>:<server_port>/api/v2/ingest` with
`Authorization: Bearer <api_key>`; the popup reads the server's `/api/v2/current` + `/summary`
with the same key.

**host_permissions caveat:** both manifests cover port **5600 only**. Any non-default port or
host (agent on 5601, server on 5601/18445, a remote host) must be added to `host_permissions`
in `manifest.firefox.json` AND `manifest.chrome.json`, then re-run `build-extension.ps1` —
otherwise the browser blocks the requests. Plain `http` to a remote host puts the API key on
the wire — prefer TLS/reverse proxy.

**Device-id alignment (server mode — the double-count trap):** direct mode has **no agent-side
cancel-out**, so the server's per-device dedupe is the only guard. The extension reuses the
agent's `device_id` (read once from `http://127.0.0.1:<agent_port>/health`) so browser time
lands under ONE device and is not double-counted; an explicit `device_id` always wins (copy the
agent's id from `/health` or the status page). With no agent reachable it generates a stable
`ext-<brand>-…` id and re-checks `/health` on later startups.

**Pause awareness (server mode):** while tracking is paused the server answers
`200 {paused:true}` and inserts nothing — the extension holds the batch and retries via its
60 s alarm (agent mode: the agent's `503`-while-paused). Nothing is lost.

**Ports when agent + server share a PC:** they must not share a port — agent stays **5600**; a
native server moves to **5601** (set `server_port: 5601`). Docker's server listens on 5600
in-container, published as **18445** on the host, so it never collides with the agent.

### Verify (every browser)

1. Agent `GET /health` → `"ok": true`, `"server_reachable": true` (agent mode).
2. Open a website → the toolbar **popup** shows it + today's totals (instant).
3. **Server-side:** the event appears in the server UI under your setup user within
   ~10 s (relay flush) as a website entry with site + detail (channel / subreddit / account).

Server mode: steps 2–3 apply immediately (no relay flush); additionally confirm the
extension's `device_id` matches the agent's, so browser time is counted once.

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
  browsers are tracked normally again. In direct-to-server mode the same guarantee comes
  from server-side per-device dedupe — keep the extension's `device_id` aligned with the
  agent's (Target modes section above).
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

### Communication troubleshooting — the extension → agent → server chain

When a site (or a YouTube channel) doesn't show up, verify the chain in order:

1. **Agent `/health`** — `http://127.0.0.1:5600/health` → `"ok": true`;
   `"server_reachable": true` = the agent can reach the server; `"queued_events"` climbs
   briefly then drains as batches relay (~10 s flush). A growing queue (or
   `server_reachable:false`) points at the relay (`agent.toml` host/port/key), not the
   extension — events queue locally and are never lost.
2. **Popup CURRENT line** — open a YouTube `/watch` video → within seconds the Current line
   shows the site entry. The popup reads the agent's `/api/v1/current`, which is
   **web-preferred**: while the extension is posting it reports the **extension's website
   entry**, not the agent's window-title entry — the popup is not a mirror of what the exe
   reports. The channel suffix (`YouTube — <channel>`) appears when the target exposes
   `detail` — both modes do: direct-to-server instantly, and the agent's `/api/v1/current` is
   web-preferred and passes the cached detail through. If the popup shows site-only while the
   stored rows carry detail, it's a display fallback; if the stored rows have NO detail, the
   content-script/fallback read isn't running — see the Permanent-install checklist below.
3. **Server top-sites** — within ~10 s the dashboard row shows **"YouTube — <channel>"**
   (channel NAME). Dashboard showing only the video title / site-only "YouTube" means either
   the **channel DOM read fell back** (page not fully loaded — the background holds the
   first event 2.5 s waiting for the channel message, then falls back to URL-only) **or the
   web event isn't reaching the server** (check agent `queued_events` / relay; direct mode:
   `host_permissions` + target keys).
4. **After code changes:** re-run `build-extension.ps1`, then reload the extension —
   Librewolf/Zen: `about:debugging` → reload (or remove + re-load); Opera:
   `opera://extensions` → refresh. A stale build/add-on is the most common cause of
   "my change didn't appear".

## Permanent install (survives restarts)

Temporary add-ons (about:debugging) are **unloaded when the browser restarts** — re-load them after
every restart. A permanent install via `.xpi` **survives restarts**. For a PERMANENT install:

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

1. **Panel permission:** open YouTube → toolbar puzzle-piece → the extension must show
   **"Can always read and change data on this site"** (YouTube `host_permissions` granted; the
   content script can run).
2. **Popup CURRENT within ~30–40 s:** open a `/watch` video → CURRENT shows
   **"YouTube — <channel>"** — immediately via the content script, or within ~30–40 s via the
   heartbeat fallback read if the first message was lost.
3. **Stored detail (agent, port 5600):**
   `Invoke-RestMethod http://127.0.0.1:5600/api/v1/summary | ConvertTo-Json -Depth 5` → the
   `by_site` YouTube rows carry `"detail": "<channel>"` (+ `"detail_kind": "channel"`);
   `/api/v1/current` shows the same detail on the web entry while the video is open. (There is no
   raw GET web-events endpoint on the agent — `summary`/`current` are the read path.)
4. **Troubleshooting:** site-only CURRENT but stored rows carry detail → display fallback (the
   agent's `/current` is web-preferred and passes detail through — reopen the popup); stored rows
   have NO detail → the content script/fallback read isn't running (re-check the panel permission,
   reinstall a fresh xpi).
5. **Temporary vs permanent:** temporary add-ons unload on every restart; the permanent xpi
   survives restarts.
