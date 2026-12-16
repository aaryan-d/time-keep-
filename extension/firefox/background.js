/**
 * Time Usage Tracker — shared extension background script.
 *
 * One codebase, two manifests (plan.md §3.5):
 *   - Firefox/Librewolf: MV3 `background.scripts` (Firefox has no service_worker).
 *   - Opera/Chromium:    MV3 `background.service_worker`.
 * `api = globalThis.browser ?? globalThis.chrome` picks the right namespace.
 *
 * Tracking model (ActivityWatch aw-watcher-web style, plan.md §3.3):
 *   - Event-driven: tabs.onActivated + tabs.onUpdated (active tab only), plus a
 *     60 s alarm that re-checks the active tab and retries buffered events. Tab
 *     activation also records the window id it happened in (E7 hardening) so
 *     every re-check queries THAT window's active tab — never a stale window.
 *   - Per-tab "current page" state: when the active tab or its URL changes, the
 *     previous event is closed (duration = now - start) and a new one opens.
 *     URL changes are debounced ~500 ms to absorb URL-bar typing churn.
 *   - Heartbeats re-send {timestamp_ms: page_start, duration_ms: elapsed,
 *     data:{url,title,browser}} with the SAME timestamp+data, so the agent's
 *     merge-on-ingest folds them into ONE growing event instead of spamming rows. Sent on
 *     state change, on the 60 s alarm, and at most every 30 s while active.
 *   - DETAIL EXTRACTION (content script): youtube.com/watch URLs carry no channel
 *     handle, so server-side URL enrichment yields site-only there. A CONTENT SCRIPT
 *     (yt-channel.js, registered in both manifests for youtube.com/*) reads the channel
 *     NAME from the page DOM and sends {type:"yt-channel", channel, url} here; the
 *     background stamps data.detail + data.detail_kind on the CURRENT open event for
 *     that tab — server enrichment passes supplied detail through. Candidates prefer
 *     the name-element INNER anchor text (the real /watch DOM puts the avatar anchor
 *     and the "Videos"/"About" tab links OUTSIDE the name element, and a hidden
 *     tooltip duplicates it — verified live 2026-12-16); generic tab labels
 *     ("Videos", "About", "Home", "Live", …), "YouTube", "@handle" and "UC…"-ID
 *     forms are rejected, so the stamped value is a clean name. The content script
 *     detects SPA navigation via wrapped history.pushState/replaceState + a ~2 s href
 *     poll + a live MutationObserver, so EVERY video re-reports (finding 3). Attach is
 *     guarded but RELAXED (finding 6): a url-bearing message is rejected only when
 *     genuinely cross-page (different host / different video id) — url churn that
 *     doesn't change the video (&t= playback marker) must not drop it. A url-less
 *     message is rejected only when NO state existed at receipt (E4) or its
 *     receipt-time openSeq no longer matches; a REHYDRATED state WITHOUT openSeq
 *     (older-version persistence) can't run the seq check → accepted.
 *     At the hold deadline a one-shot tabs.executeScript fallback read recovers detail
 *     on re-opens (focus-regain / title-change / worker-restart) where the content
 *     script won't re-report for an already-reported URL (finding 4). THREE paths
 *     recover detail for a /watch page whose open event still lacks detail:
 *     (a) the content-script message, (b) MESSAGE-INDEPENDENT STORAGE HANDOFF — the
 *     content script writes {url, channel, detail_kind, ts} to storage.local
 *     `yt_channel`; this is read at openPage, on the ~10 s pass and on the 60 s
 *     alarm, and attached when its url matches the open page (host+path+v=) — so
 *     attachment works even when runtime.sendMessage fails (Firefox/Librewolf), and
 *     (c) the executeScript fallback read, retried by a DEDICATED ~10 s timer
 *     (DETAIL_RETRY_INTERVAL_MS) plus the 30 s heartbeat pass and the 60 s alarm.
 *     When a path yields a channel it is attached to the open event (re-emit SAME
 *     timestamp + data+detail so the agent/server late-detail merge lands) and
 *     retries STOP for that page (per-tab detailObtained). Every failure falls back
 *     to URL-only.
 *     OBSERVABILITY: the content script's last extraction is in storage.local
 *     `yt_debug` and the fallback read's last result + error in `yt_debug_bg`
 *     (both logged via console.debug, both rendered by popup.js) — attach failures
 *     are diagnosable on the user's machine. reddit/x/twitch need no DOM read — their URLs already
 *     parse to channel/subreddit/account. See the extraction section.
 *   - FOCUS-BASED RESUME (leave/return precision): tabs.onActivated only fires for tab
 *     changes INSIDE browser windows — switching to a desktop app and back can fire
 *     nothing, so the row would keep heartbeating across the excursion and never resume.
 *     windows.onFocusChanged covers both browsers: on focus LOSS the current row closes
 *     with its exact duration; on REGAIN the active tab's page reopens as a fresh event
 *     (reconciliation prevents duplicate opens). See handleWindowFocusChanged().
 *   - Only http/https URLs count; about:/chrome:/moz-extension:/file: etc. skipped.
 *   - TARGET MODES (plan §19.1; storage.local `target_mode`, default "agent"):
 *       agent  → POST http://127.0.0.1:<agent_port>/api/v1/buckets/aw-watcher-web/events
 *                {"events":[…]} — the LOCAL AGENT enriches, caches, and relays to the
 *                main server (§3.3/§6).
 *       server → POST http://<server_host>:<server_port>/api/v2/ingest, Bearer <api_key>,
 *                {device:{id,…}, events:[{bucket:"aw-watcher-web",…}]} (§5.4 shape) —
 *                straight to the main server. A paused server answers 200 {paused:true}
 *                and a disabled device answers 200 {device_disabled:true}: the batch is
 *                HELD (never dropped) and retried with backoff — parity with the agent
 *                relay's 503-while-paused / hold-queue behavior (§20.3 E1/E6).
 *     Keys: `target_mode`, `agent_port` (5600), `server_host` (127.0.0.1), `server_port`
 *     (5600; co-located agent+server → server on 5601), `api_key`, `device_id`.
 *   - DEVICE-ID ALIGNMENT (§19.1/§19.2 trap): direct mode has NO agent-side cancel-out,
 *     so the device_id MUST match the agent's reported id or browser time double-counts.
 *     Explicit id wins → else the agent's /health id is reused → else a stable
 *     `ext-<brand>-<hex>` id is generated. GENERATED ids are re-checked periodically
 *     (every few minutes via the 60 s alarm, and on any pump failure — finding 10) so
 *     alignment happens even if the agent wasn't up at startup / mode-switch. README
 *     covers the host_permissions caveat for non-default ports/hosts.
 *   - Unsent events are buffered in storage.local (agent-down resilience) with
 *     backoff; a serialized promise chain preserves delivery order.
 *   - Chromium MV3 may kill the idle service worker: state is persisted to
 *     storage.local and rehydrated on restart; listeners are registered
 *     synchronously at top level so events still wake the worker.
 */

"use strict";

const api = globalThis.browser ?? globalThis.chrome;

// Browser brand, detected once from the user agent so every event carries it —
// lets the server label browser-directed website time ("Librewolf YouTube", etc.).
// Order matters: Librewolf/Opera/Zen UAs also contain "Firefox"/"Chrome".
// Librewolf builds emit the token in varying casing ("LibreWolf/135.0" in official
// builds, "librewolf/135.0" in some distro builds), so that check is case-insensitive;
// Zen likewise ships its token with varying casing (and some builds ship a plain
// Firefox UA with no token at all — those fall through to "Firefox"), so the Zen
// check is case-insensitive and best-effort. The other tokens ("OPR", "Firefox",
// "Edg", "Chrome") ship with stable casing.
const BROWSER_BRAND = (() => {
  const ua = (typeof navigator !== "undefined" && navigator.userAgent) || "";
  if (ua.toLowerCase().includes("librewolf")) return "Librewolf";
  if (ua.includes("Opera") || ua.includes("OPR")) return "Opera";
  if (ua.toLowerCase().includes("zen")) return "Zen";
  if (ua.includes("Firefox")) return "Firefox";
  if (ua.includes("Edg")) return "Edge";
  if (ua.includes("Chrome")) return "Chrome";
  return "Browser";
})();

const DEFAULT_AGENT_PORT = 5600;   // agent local_port default (plan §3.2); override via storage.local `agent_port`
const AGENT_HOST = "127.0.0.1";    // loopback only — the agent binds 127.0.0.1, never a remote host
const DEFAULT_SERVER_HOST = "127.0.0.1"; // server-mode default; override via storage.local `server_host`
const DEFAULT_SERVER_PORT = 5600;         // server default port; override via `server_port` (co-located: use 5601)
const WEB_BUCKET = "aw-watcher-web";      // bucket stamped on every event in server mode (§5.4 shape)
const ALARM_NAME = "time-tracker-recheck";
const ALARM_PERIOD_MINUTES = 1;           // 60 s re-check + queue retry cadence
const HEARTBEAT_MIN_INTERVAL_MS = 30_000; // heartbeat at most every 30 s while active
const URL_DEBOUNCE_MS = 500;              // debounce URL-bar typing churn
const STALE_GAP_MS = 120_000;             // no heartbeat for >2 min => worker/browser was dead
const STALE_TAIL_MS = 60_000;             // ...then don't claim time beyond last-alive + 60 s
const MAX_QUEUE_LEN = 500;                // buffer cap (agent-down resilience)
const BATCH_SIZE = 50;                    // events per POST
const DETAIL_EXTRACT_TIMEOUT_MS = 2_500;  // hard deadline for the content-script detail hold
const DETAIL_RETRY_INTERVAL_MS = 10_000; // fallback/handoff retry cadence until detail obtained
const DEVICE_ALIGN_INTERVAL_MS = 300_000; // generated device-id re-check cadence: every few minutes

// --- persistent state (survives MV3 service-worker termination) -------------
let state = null;      // { tabId, url, title, startMs, lastSentAt, detail?, detailKind?, pendingDetail?, openSeq? } | null
let queue = [];        // events awaiting delivery, oldest first
let sendChain = Promise.resolve(); // serialized POST chain -> order preserved
let workChain = Promise.resolve(); // serializes event handling (no state races)
let loaded = null;     // promise: storage rehydration done
let backoffUntil = 0;
let backoffMs = 1_000;
let debounceTimer = null;
let heartbeatTimer = null;
let focused = true; // browser-window focus: assumed until a blur event / startup probe proves otherwise
let forceFirstEmit = false; // E5: worker restarted while a detail-hold was pending — the
                           // page's FIRST event must be emitted at once, not heartbeat-gated
let lastFocusedWindowId = null; // E7: windowId-driven tab queries — `currentWindow` in a
                               // background/service-worker context is flaky across browsers
                               // (no caller window; resolves to "last focused" inconsistently),
                               // so once a window id is known (startup probe / focus change)
                               // queries target it explicitly; currentWindow is the fallback.

// --- target modes (plan §19.1: agent default + server-mode direct ingest) -----
// Resolved from storage.local at startup and re-resolved on live changes:
//   target_mode  "agent" (default) | "server"
//   agent_port   agent local port, default 5600        (agent mode; also where the
//                /health device-id alignment read goes in server mode)
//   server_host  main-server host, default 127.0.0.1   (server mode)
//   server_port  main-server port, default 5600        (server mode; when the
//                agent and server are co-located run the server on 5601 and set
//                this to 5601 — the two defaults collide on 5600 otherwise)
//   api_key      Bearer key for /api/v2/ingest         (server mode, required)
//   device_id    stable device id stamped on batches   (server mode — see
//                resolveDeviceId() below for the §19.1 alignment rules)
// A live change takes effect immediately via the onChanged listener below — no
// extension reload needed. NOTE: non-default ports/hosts must also be covered by
// host_permissions in the manifest (both ship with 127.0.0.1/localhost:5600 only)
// — see README.

const target = {
  mode: "agent", // "agent" | "server" (storage.local `target_mode`)
  agentPort: DEFAULT_AGENT_PORT,
  serverHost: DEFAULT_SERVER_HOST,
  serverPort: DEFAULT_SERVER_PORT,
  apiKey: "",
  deviceId: "",
};

// `target_mode` is the canonical key (§19.1); a bare `mode` key is accepted as an
// alias so either naming works from storage.local.
const TARGET_KEYS = ["target_mode", "mode", "agent_port", "server_host", "server_port", "api_key", "device_id"];

function normalizePort(value, fallback) {
  const p = Number(value);
  return Number.isInteger(p) && p > 0 && p <= 65535 ? p : fallback;
}

function normalizeHost(value) {
  return typeof value === "string" && value.trim().length > 0 ? value.trim() : DEFAULT_SERVER_HOST;
}

/** Read all target keys from storage.local in one shot; keep defaults on error. */
function loadTarget() {
  return Promise.resolve(api.storage.local.get(TARGET_KEYS))
    .then((stored) => {
      const s = stored || {};
      target.mode = s.target_mode === "server" || s.mode === "server" ? "server" : "agent";
      target.agentPort = normalizePort(s.agent_port, DEFAULT_AGENT_PORT);
      target.serverHost = normalizeHost(s.server_host);
      target.serverPort = normalizePort(s.server_port, DEFAULT_SERVER_PORT);
      target.apiKey = typeof s.api_key === "string" ? s.api_key.trim() : "";
      target.deviceId = typeof s.device_id === "string" && s.device_id.trim().length > 0 ? s.device_id.trim() : "";
      lastPersistedDeviceId = target.deviceId || null;
    })
    .catch(() => { /* keep defaults — agent mode on 127.0.0.1:5600 */ });
}

// --- device id (§19.1 alignment + §19.2 dedupe) --------------------------------
// Auto-generated ids carry the "ext-" prefix; anything else in storage.local is
// treated as user/agent-set and never overwritten. The agent's own ids look like
// "dev-<hex>" (agent/src/main.rs), so the prefixes can't collide.

function isGeneratedDeviceId(id) {
  return typeof id === "string" && id.startsWith("ext-");
}

function makeDeviceId() {
  // §19.1 shape: ext-<brand>-<random hex>, brand lowercased (e.g. ext-librewolf-…).
  const brand = BROWSER_BRAND.toLowerCase();
  let hex = "";
  try {
    const bytes = new Uint8Array(8);
    crypto.getRandomValues(bytes);
    hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  } catch (err) {
    hex = Math.random().toString(36).slice(2, 10) + Date.now().toString(36);
  }
  return `ext-${brand}-${hex}`;
}

let lastPersistedDeviceId = null; // last value written to storage.local — an unchanged
                                 // write is skipped so our own persist never re-triggers
                                 // the onChanged re-resolve loop (agent-down churn)

function persistDeviceId() {
  if (target.deviceId === lastPersistedDeviceId) return; // no change → no storage write
  lastPersistedDeviceId = target.deviceId;
  try {
    api.storage.local.set({ device_id: target.deviceId });
  } catch (err) {
    console.warn("time-tracker: could not persist device_id", err);
  }
}

/** Synchronous defensive fallback — by flush time resolveDeviceId() has run. */
function ensureDeviceId() {
  if (!target.deviceId) {
    target.deviceId = makeDeviceId();
    persistDeviceId();
  }
  return target.deviceId;
}

/** Best-effort read of the agent's device id from its /health endpoint (§6).
 *  Null on ANY failure (agent down, wrong port, non-JSON) — never throws. */
function fetchAgentDeviceId() {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 3_000);
  return fetch(`http://${AGENT_HOST}:${target.agentPort}/health`, { signal: ctrl.signal })
    .then((res) => (res.ok ? res.json() : null))
    .then((j) => {
      const id = j && typeof j.device_id === "string" ? j.device_id.trim() : "";
      return id.length > 0 ? id : null;
    })
    .catch(() => null)
    .finally(() => clearTimeout(timer));
}

/** Resolve the server-mode device id (§19.1 alignment — the critical trap):
 *  direct mode has NO agent-side cancel-out, so if the desktop agent is ALSO
 *  running on this machine its browser-app rows and the extension's web rows must
 *  land under ONE device id or browser time double-counts (server dedupe is
 *  per-device). Order: explicit non-generated id wins → read the agent's /health
 *  and reuse its id → else keep/generate a stable ext-<brand>-<hex> id.
 *  A previously GENERATED id is re-checked later (see maybeRealignDeviceId) so
 *  alignment happens as soon as an agent appears (the old id keeps working meanwhile). */
function resolveDeviceId() {
  if (target.deviceId && !isGeneratedDeviceId(target.deviceId)) {
    return Promise.resolve(target.deviceId); // user/agent-set: never touched
  }
  return fetchAgentDeviceId().then((agentId) => {
    if (agentId) {
      target.deviceId = agentId; // aligned with the agent's reported device id
    } else if (!target.deviceId) {
      target.deviceId = makeDeviceId(); // no agent seen: stable generated id
    }
    persistDeviceId();
    return target.deviceId;
  });
}

// --- periodic device-id re-check (finding 10) ----------------------------------
// The startup / mode-switch read of /health happens ONCE. If the agent wasn't up then
// (or was reinstalled with a new id), the generated ext-… id stays misaligned and
// browser time double-counts. So GENERATED (or empty) ids are re-checked against
// /health every few minutes (60 s alarm, rate-limited) and on any pump failure —
// alignment happens as soon as the agent appears, with no user action. User-set ids
// are never touched (resolveDeviceId guards that); agent mode never reads /health.

let lastDeviceAlignAt = 0;

/** Rate-limited re-check hook. force=true bypasses the interval (pump failure /
 *  explicit mode-switch); force=false is the periodic alarm cadence. */
function maybeRealignDeviceId(force) {
  if (target.mode !== "server") return Promise.resolve();
  if (target.deviceId && !isGeneratedDeviceId(target.deviceId)) return Promise.resolve();
  const now = Date.now();
  if (!force && now - lastDeviceAlignAt < DEVICE_ALIGN_INTERVAL_MS) return Promise.resolve();
  lastDeviceAlignAt = now;
  return resolveDeviceId().catch(() => {});
}

/** Device block for the server-mode ingest body (§5.4): stable id + this machine's
 *  local clock so the server's day boundaries follow the browser's timezone — same
 *  convention as the agent (positive = east of UTC, e.g. IST = +330).
 *  E11 — HOSTNAME IS INTENTIONALLY OMITTED: browsers expose no reliable machine
 *  hostname to extension code, and §5.4 makes it optional; the server registers the
 *  device by id alone. (Agent mode ships the real hostname — the agent knows it.)
 *  Users who want a hostname can set one via the server UI's device list, or rely
 *  on agent mode's relay. */
function serverDevice() {
  const device = { id: ensureDeviceId() };
  const platform = (typeof navigator !== "undefined" && navigator.platform) || "";
  if (platform) device.os = platform;
  try {
    // JS getTimezoneOffset() returns UTC−local in minutes → flip to local−UTC.
    device.tz_offset_min = -new Date().getTimezoneOffset();
    const zone = Intl.DateTimeFormat().resolvedOptions().timeZone;
    if (zone) device.tz_name = zone;
  } catch (err) { /* clock fields are optional — omit on exotic engines */ }
  return device;
}

/** Build the POST for one batch against the configured target. */
function ingestRequest(batch) {
  if (target.mode === "server") {
    // §5.4 shape: {device:{id,...}, events:[{bucket,timestamp_ms,duration_ms,data}]}
    const events = batch.map((e) => ({
      bucket: WEB_BUCKET,
      timestamp_ms: e.timestamp_ms,
      duration_ms: e.duration_ms,
      data: e.data,
    }));
    return {
      url: `http://${target.serverHost}:${target.serverPort}/api/v2/ingest`,
      headers: { "Content-Type": "application/json", Authorization: `Bearer ${target.apiKey}` },
      body: JSON.stringify({ device: serverDevice(), events }),
    };
  }
  // v1 agent shape: {events:[...]} — the bucket is implied by the URL path.
  return {
    url: `http://${AGENT_HOST}:${target.agentPort}/api/v1/buckets/${WEB_BUCKET}/events`,
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ events: batch }),
  };
}

// --- persistence -------------------------------------------------------------

function saveState() {
  try {
    api.storage.local.set({ timeTrackerState: JSON.stringify({ state, queue }) });
  } catch (err) {
    console.warn("time-tracker: storage write failed", err);
  }
}

function loadState() {
  return Promise.resolve(api.storage.local.get("timeTrackerState"))
    .then((stored) => {
      const raw = stored && stored.timeTrackerState;
      if (typeof raw === "string" && raw.length > 0) {
        try {
          const parsed = JSON.parse(raw);
          if (parsed && typeof parsed === "object") {
            state = parsed.state || null;
            queue = Array.isArray(parsed.queue) ? parsed.queue : [];
          }
        } catch (err) {
          console.warn("time-tracker: corrupt storage, resetting");
        }
      }
    })
    .catch((err) => console.warn("time-tracker: storage read failed", err));
}

// --- event buffering + serialized delivery -----------------------------------

function sameData(a, b) {
  return JSON.stringify(a) === JSON.stringify(b);
}

function enqueueEvent(event) {
  const last = queue[queue.length - 1];
  if (last && last.timestamp_ms === event.timestamp_ms && sameData(last.data, event.data)) {
    // Coalesce: repeated heartbeats for the same page keep only the latest.
    queue[queue.length - 1] = event;
  } else {
    queue.push(event);
  }
  if (queue.length > MAX_QUEUE_LEN) {
    queue.splice(0, queue.length - MAX_QUEUE_LEN);
  }
  saveState();
  pump();
}

function pump() {
  sendChain = sendChain.then(() => flushQueue()).catch(() => {});
}

/** Put a batch back at the head of the queue and schedule a retry (backoff).
 *  realign=true only for REAL pump failures (finding 10) — a paused or
 *  device-disabled HOLD is NOT a failure (E6) and must not force a re-align. */
function holdBatch(batch, realign) {
  queue.unshift(...batch);
  backoffUntil = Date.now() + backoffMs;
  backoffMs = Math.min(backoffMs * 2, 60_000);
  saveState();
  if (realign) maybeRealignDeviceId(true);
}

function flushQueue() {
  if (queue.length === 0) return Promise.resolve();
  if (Date.now() < backoffUntil) return Promise.resolve(); // alarm/startup retries later
  const batch = queue.splice(0, BATCH_SIZE);
  const req = ingestRequest(batch); // target-mode aware: agent v1 shape or server §5.4 shape
  return fetch(req.url, {
    method: "POST",
    headers: req.headers,
    body: req.body,
  })
    .then((res) => {
      // Parsed defensively: the agent's v1 endpoint never sets these flags; non-JSON
      // bodies pass through to the HTTP-status check below.
      return res.json().catch(() => null).then((j) => {
        // Pause awareness (§19.1/§5.4): the server IGNORES ingest while paused and
        // answers 200 {paused:true} — HOLD the batch and let the 60 s alarm retry it
        // later (mirrors the agent's 503-while-paused buffer). E6: a paused answer is
        // NOT a pump failure — no forced device-id re-align.
        if (j && j.paused === true) {
          holdBatch(batch, false);
          return;
        }
        // E1 (parity with the agent relay, agent\src\relay.rs): a DISABLED device
        // answers 200 {device_disabled:true} and inserts nothing — HOLD the batch
        // (do not drop rows) and retry with backoff until the device is re-enabled.
        // Also not a pump failure (E6) — no forced re-align.
        if (j && j.device_disabled === true) {
          holdBatch(batch, false);
          return;
        }
        if (!res.ok) throw new Error("HTTP " + res.status); // agent answers 503 while paused
        backoffMs = 1_000;
        backoffUntil = 0;
        saveState();
        if (queue.length > 0) pump(); // drain remaining batches in order
      });
    })
    .catch(() => {
      // Pump failure (finding 10): re-check the agent's device id — if the agent came
      // up after startup/mode-switch, the generated id aligns here (forced; the
      // backoff bounds how often failures — and thus reads — can happen).
      holdBatch(batch, true);
    });
}

// --- detail extraction via the YouTube content script ---------------------------
// Server-side URL enrichment yields channel/subreddit/account for known sites, EXCEPT
// youtube.com/watch… — a /watch URL carries no handle, so it enriches to site-only. The
// yt-channel.js CONTENT SCRIPT (registered in both manifests for youtube.com/*) reads the
// channel NAME from the page DOM and sends {type:"yt-channel", channel} here; the
// background stamps data.detail + data.detail_kind on the CURRENT open event for that tab
// — server enrichment passes supplied detail through untouched (it only fills detail when
// absent). The content script re-checks on SPA navigation + a couple of delays, so it
// lands on real YouTube (the old one-shot executeScript read could miss the owner-area
// markup at document_idle). Candidates prefer the name-element INNER anchor text;
// empty / "YouTube" / "@handle" / legacy "UC…"-ID / generic tab-label ("Videos",
// "About", …) forms are rejected in the content script, so the stamped value is
// always a clean NAME (e.g. "vlogbrothers", never "Videos"). LIGHT: fires
// only on page open for listed hosts, no polling, every failure falls back to URL-only.
// The FIRST event of such a page is held until the detail arrives or times out, so all
// events of the page carry identical data and merge-on-ingest folds them into ONE row
// (merge compares timestamp AND data — a mid-page data change would insert an overlapping
// duplicate). At the deadline a one-shot tabs.executeScript fallback read recovers detail
// on re-opens (finding 4); attach is guarded against late messages from older pages
// (finding 6 — url match, openSeq fallback). A MESSAGE-INDEPENDENT storage handoff
// (storage.local `yt_channel` written by the content script) is read at openPage and on
// every ~10 s pass / alarm — attachment does not depend on runtime.sendMessage.

// Table-driven: an entry fires only when its host matches AND needsDetail(pathname).
// reddit.com (/r/<sub>), x.com / twitter.com (/<handle>) and twitch.tv (/<channel>)
// already yield detail from URL parsing, so their predicates never fire — the entries
// exist to keep the mechanism table-driven for future hosts. `kind` is the default
// detail_kind when the content script supplies one without an explicit kind.
// E12: those hosts carry NO host_permissions (unused — tab url/title metadata comes
// from the `tabs` permission and detail is parsed server-side). A future host that
// DOES need a DOM read would need its own host_permissions entry in both manifests.
const DOM_DETAIL_SITES = [
  {
    matchHost: (h) => h === "youtube.com" || h.endsWith(".youtube.com"),
    needsDetail: (p) => p.startsWith("/watch"),
    kind: "channel",
  },
  { matchHost: (h) => h === "reddit.com" || h.endsWith(".reddit.com"), needsDetail: () => false, kind: "subreddit" },
  { matchHost: (h) => h === "x.com" || h === "twitter.com", needsDetail: () => false, kind: "account" },
  { matchHost: (h) => h === "twitch.tv" || h.endsWith(".twitch.tv"), needsDetail: () => false, kind: "channel" },
];

/** Site entry whose host + path need a DOM detail read, or null. */
function domDetailFor(url) {
  let u;
  try {
    u = new URL(url);
  } catch (err) {
    return null;
  }
  const host = u.hostname.toLowerCase();
  for (const site of DOM_DETAIL_SITES) {
    if (site.matchHost(host) && site.needsDetail(u.pathname)) return site;
  }
  return null;
}

/** True when the given URL is a YouTube /watch page (the content-script detail source). */
function isYouTubeWatch(url) {
  try {
    const u = new URL(url);
    const host = u.hostname.toLowerCase();
    return (host === "youtube.com" || host.endsWith(".youtube.com")) && u.pathname.startsWith("/watch");
  } catch (err) {
    return false;
  }
}

/** Does a detail message's url describe the SAME page as the open state? Genuine
 *  staleness (finding 6) = different host OR different video id (the v= param) —
 *  those are the only rejects. Host/path/query churn that doesn't change the video
 *  (the &t= playback marker added mid-page, a trailing slash) is NOT stale, so a
 *  legitimate message isn't dropped. Unparseable urls never match. */
function detailMessageMatches(msgUrl, stateUrl) {
  let a;
  let b;
  try {
    a = new URL(msgUrl);
    b = new URL(stateUrl);
  } catch (err) {
    return false;
  }
  if (a.hostname.toLowerCase() !== b.hostname.toLowerCase()) return false; // different host
  if (a.pathname !== b.pathname) return false;                            // different path
  const va = a.searchParams.get("v");
  const vb = b.searchParams.get("v");
  if (va && vb && va !== vb) return false; // different video id → genuinely stale
  return true;
}

/** Attach a channel detail supplied by the yt-channel.js content script (or the
 *  background's fallback read) to the CURRENT open web event for that tab —
 *  merge-safe. The hold-first-event logic in openPage() keeps the page's FIRST event
 *  pending until detail arrives (or times out), so every event of the page carries
 *  identical data and merge-on-ingest folds them into ONE row.
 *  Guarded (finding 6) so a LATE message from an older video can't stamp the wrong
 *  channel onto a newer page — but RELAXED so legitimate messages aren't dropped:
 *   - only acts when a trackable state exists for this tab;
 *   - url-bearing messages (current content scripts + the fallback read): accepted
 *     when the message's host/path matches the open page AND the video id doesn't
 *     differ — only GENUINE cross-page staleness (different host / different video
 *     id) is rejected; url churn that doesn't change the video (the &t= playback
 *     marker added mid-page) must NOT drop the message;
 *   - url-less messages (older content scripts): seqAtReceipt === null (NO state
 *     existed at receipt — E4: a message received before any page was open must
 *     never stamp a page opened afterwards) → skip; mismatched seq (newer page
 *     opened since receipt) → skip. A REHYDRATED state WITHOUT openSeq
 *     (older-version persistence) can't run the seq check → the message came from
 *     the tracked tab's page → ACCEPT (not dropped);
 *   - only YouTube /watch pages carry a channel here; a detail already attached wins
 *     (first clean value). Attaching also clears pendingDetail so the first event is
 *     no longer held — heartbeats resume and the release timer becomes a no-op. */
function attachChannelDetail(tabId, channel, msgUrl, seqAtReceipt) {
  const detail = typeof channel === "string" ? channel.trim() : "";
  if (!detail || !state || state.tabId !== tabId) return;
  if (msgUrl) {
    if (!detailMessageMatches(msgUrl, state.url)) return; // genuinely cross-page — skip
  } else if (seqAtReceipt === null) {
    // E4: NO state existed at receipt — the message predates any open page; it must
    // never stamp a page opened afterwards.
    return;
  } else if (state.openSeq != null && state.openSeq !== seqAtReceipt) {
    // Newer page opened since receipt → stale. (state.openSeq == null: rehydrated
    // state without openSeq — the seq check can't run → accept, see above.)
    return;
  }
  if (state.detail) return; // already attached — keep the first clean value
  if (!isYouTubeWatch(state.url)) return; // only YouTube /watch pages carry a channel here
  state.detail = detail;
  state.detailKind = "channel";
  state.pendingDetail = false; // first event no longer held — heartbeats resume
  saveState();
  // Re-emit the open event WITH detail so the row ends up carrying it. Same timestamp +
  // now-complete data: heartbeats/enqueues for this page coalesce on identical data, and
  // merge-on-ingest folds the re-emitted event into the existing row (no duplicate).
  enqueueEvent({ timestamp_ms: state.startMs, duration_ms: Math.max(0, Date.now() - state.startMs), data: eventData(state) });
}

// --- page state transitions --------------------------------------------------

function isTrackable(url) {
  return typeof url === "string" && /^https?:\/\//i.test(url);
}

/** Event data for the current state — identical across a page's lifetime so heartbeats
 *  merge cleanly; detail/detail_kind ride along once known (YouTube /watch DOM read). */
function eventData(state) {
  const data = { url: state.url, title: state.title, browser: BROWSER_BRAND };
  if (state.detail) {
    data.detail = state.detail;
    data.detail_kind = state.detailKind || "channel";
  }
  return data;
}

function closeCurrent(now) {
  if (!state || state.startMs == null) return;
  const { startMs, lastSentAt } = state;
  let end = now;
  // If heartbeats stopped a while ago (worker killed / browser closed), don't
  // claim time beyond the last known-alive moment + a small tail.
  const lastAlive = lastSentAt || startMs;
  if (now - lastAlive > STALE_GAP_MS) {
    end = Math.min(end, lastAlive + STALE_TAIL_MS);
  }
  const data = eventData(state); // carries detail when the page had one
  state = null;
  saveState();
  enqueueEvent({ timestamp_ms: startMs, duration_ms: Math.max(0, end - startMs), data });
}

// One-shot fallback read used at the detail-hold RELEASE time (finding 4): when no
// content-script message arrived, tabs.executeScript re-reads the channel from the page.
// This recovers detail on RE-OPENS (focus-regain / title-change / worker-restart) where
// the content script won't re-report for an already-reported URL, and on first opens
// whose DOM wasn't ready by the deadline. MIRRORS yt-channel.js's tiers EXACTLY
// (verified on real /watch pages, 2026-12-16):
//   0) ytInitialData PRIMARY — videoSecondaryInfoRenderer.owner.videoOwnerRenderer.title
//      (the exact channel name; /watch ytInitialData has NO top-level channelMetadataRenderer
//      / videoDetails). FRESHNESS-GATED: ytInitialData is FROZEN on SPA navigation, so it
//      is trusted only when currentVideoEndpoint.watchEndpoint.videoId === the URL's v=.
//   1-5) DOM tiers: name-element INNER anchor, iterated owner/@ anchors (first is the EMPTY
//      avatar), legacy /channel/ NAME text, dedicated name elements, href @handle.
//   6) ytInitialData canonical handle — final last resort.
// Cleaning gate unchanged: generic-label ("Videos", "About", "Home", "Live", …), "YouTube",
// UC…-ID and "@"/"/"-junk rejected; subscriber-count suffix and exact doubled-phrase stripped.
// Only used for YouTube /watch pages; every failure falls back to URL-only.
const YT_FALLBACK_READ_CODE = `(() => {
  const GENERIC = new Set(["videos", "video", "about", "home", "live", "playlists", "playlist", "subscriptions", "subscription", "history", "watch later", "watchlater", "your videos", "youtube", "youtube music", "music youtube", "subscribe", "subscribed", "sign in", "signin", "music"]);
  const clean = (raw) => {
    if (!raw) return "";
    let t = String(raw).replace(/\\s+/g, " ").trim().replace(/^@+/, "").trim();
    if (!t || t.toLowerCase() === "youtube") return "";
    if (/^UC[0-9A-Za-z_-]{20,}$/.test(t)) return "";
    t = t.replace(/\\s+[\\d.,]+\\s*[kKmMbB]?\\s*subscribers$/i, "").trim();
    if (!t) return "";
    if (t.includes("@") || t.startsWith("/")) return "";
    const words = t.split(" ");
    if (words.length % 2 === 0) {
      const half = words.length / 2;
      const first = words.slice(0, half).join(" ").toLowerCase();
      if (first === words.slice(half).join(" ").toLowerCase()) t = words.slice(0, half).join(" ");
    }
    if (GENERIC.has(t.toLowerCase())) return "";
    return t;
  };
  const text = (el) => (el ? (el.textContent || "").trim() : "");
  const q = (sel) => { try { return document.querySelector(sel); } catch (e) { return null; } };
  const qAll = (sel) => { try { return Array.from(document.querySelectorAll(sel)); } catch (e) { return []; } };
  const firstAnchorName = (sels) => {
    for (const sel of sels) {
      for (const a of qAll(sel)) { const t = clean(text(a)); if (t) return t; }
    }
    return "";
  };
  // ytInitialData PRIMARY (freshness-gated) — mirrors yt-channel.js tier 0.
  const yt = (typeof window !== "undefined" && window.ytInitialData) || null;
  const ytOwner = () => {
    try {
      const twoCol = yt && yt.contents && yt.contents.twoColumnWatchNextResults;
      const results = twoCol && twoCol.results && twoCol.results.results && twoCol.results.results.contents;
      if (!Array.isArray(results)) return null;
      for (const item of results) {
        const vsi = item && item.videoSecondaryInfoRenderer;
        const owner = vsi && vsi.owner;
        const vor = owner && owner.videoOwnerRenderer;
        if (!vor || !vor.title) continue;
        const title = vor.title.runs ? vor.title.runs.map((r) => (r && r.text) || "").join("") : (vor.title.simpleText || "");
        const canonical = (vor.navigationEndpoint && vor.navigationEndpoint.commandMetadata && vor.navigationEndpoint.commandMetadata.webCommandMetadata && vor.navigationEndpoint.commandMetadata.webCommandMetadata.url) || "";
        return { title: String(title || ""), canonical: String(canonical || "") };
      }
    } catch (e) {}
    return null;
  };
  let urlV = null;
  try { urlV = new URL(location.href).searchParams.get("v"); } catch (e) {}
  const ytFresh = !urlV || !!(yt && yt.currentVideoEndpoint && yt.currentVideoEndpoint.watchEndpoint && yt.currentVideoEndpoint.watchEndpoint.videoId === urlV);
  let t = "";
  if (ytFresh) { const o = ytOwner(); if (o) t = clean(o.title); }
  if (t) return t;
  t = firstAnchorName(['ytd-channel-name a[href*="/@"]', "#channel-name a", "ytd-channel-name yt-formatted-string", "#channel-name yt-formatted-string"]);
  if (t) return t;
  t = firstAnchorName(['#owner a[href*="/@"]', 'ytd-watch-metadata a[href*="/@"]', 'a[href*="/@"]']);
  if (t) return t;
  for (const a of qAll('a[href*="/channel/"]')) { const ct = clean(text(a)); if (ct) return ct; }
  for (const sel of ["#owner-channel-name", "#channel-name", "ytd-channel-name", ".channel-name"]) {
    const nt = clean(text(q(sel)));
    if (nt) return nt;
  }
  const hrefSels = ['ytd-channel-name a[href*="/@"]', "#channel-name a", '#owner a[href*="/@"]', 'ytd-watch-metadata a[href*="/@"]', 'a[href*="/@"]'];
  for (const sel of hrefSels) {
    const a = q(sel);
    const m = a ? /\\/@([^/?#]+)/.exec(a.getAttribute("href") || "") : null;
    if (m) { const h = clean(m[1]); if (h) return h; }
  }
  // ytInitialData canonical handle — final last resort (freshness-gated).
  if (ytFresh) {
    const o = ytOwner();
    if (o) { const m = /\\/@([^/?#]+)/.exec(o.canonical || ""); if (m) { const h = clean(m[1]); if (h) return h; } }
  }
  return "";
})()`;

/** Debug diagnostics: storage.local `yt_debug_bg` = {url, channel, error, ts} —
 *  the LAST fallback-read result + any error (console.debug logs it; popup.js
 *  renders it) so attach failures are diagnosable on the user's machine. */
function recordDetailDebug(url, channel, error) {
  const rec = { url: url || "", channel: channel || null, error: error || null, ts: Date.now() };
  console.debug("time-tracker: yt fallback read", rec);
  try {
    api.storage.local.set({ yt_debug_bg: rec });
  } catch (err) {
    console.warn("time-tracker: yt_debug_bg write failed", err);
  }
}

/** One-shot tabs.executeScript fallback read (finding 4). Returns a clean channel name
 *  or null — never throws. Chrome answers an array (one result per frame); Firefox may
 *  answer a bare value — both shapes are handled. Every attempt is recorded to
 *  `yt_debug_bg` (result + error) for the popup's debug line. */
async function readDetailFallback(tabId, url) {
  if (!api.tabs || typeof api.tabs.executeScript !== "function") {
    recordDetailDebug(url, null, "executeScript unavailable");
    return null;
  }
  try {
    const res = await api.tabs.executeScript(tabId, { code: YT_FALLBACK_READ_CODE });
    const r = Array.isArray(res)
      ? res.find((x) => typeof x === "string" && x.trim().length > 0)
      : res;
    const channel = typeof r === "string" && r.trim().length > 0 ? r.trim() : null;
    recordDetailDebug(url, channel, channel ? null : "no channel found");
    return channel;
  } catch (err) {
    recordDetailDebug(url, null, (err && err.message) || String(err));
    return null; // engine/permission failure → URL-only release
  }
}

/** MESSAGE-INDEPENDENT storage handoff: read storage.local `yt_channel` — written by
 *  yt-channel.js on every extraction ({url, channel, detail_kind, ts}). Returns
 *  {channel, url} or null. The URL-match guard lives in attachChannelDetail
 *  (host+path+v= via detailMessageMatches), so a stale handoff from an older video
 *  can never stamp the open page. */
async function readChannelHandoff() {
  try {
    const stored = await api.storage.local.get("yt_channel");
    const rec = stored && stored.yt_channel;
    if (!rec || typeof rec !== "object") return null;
    const channel = typeof rec.channel === "string" ? rec.channel.trim() : "";
    if (!channel || typeof rec.url !== "string") return null;
    return { channel, url: rec.url };
  } catch (err) {
    return null; // storage read failure → fall through to the executeScript path
  }
}

// --- periodic detail-recovery (the intermittent-missing-detail fix) --------------
// The content-script message path can lose detail intermittently: MV3 worker races
// (message received while the worker dies before attach), rehydrated state, and the
// attach guards dropping messages — on Librewolf runtime.sendMessage can fail outright.
// So a /watch page whose open event still lacks detail is recovered by TWO standing
// paths, driven by a DEDICATED ~10 s timer (DETAIL_RETRY_INTERVAL_MS) plus the 30 s
// heartbeat pass and the 60 s alarm:
//   (b) MESSAGE-INDEPENDENT storage handoff — storage.local `yt_channel` written by
//       yt-channel.js ({url, channel, detail_kind, ts}); attached when its url matches
//       the open page (host+path+v= via attachChannelDetail's guard);
//   (c) the one-shot tabs.executeScript read (same tiers + cleaning gate as
//       yt-channel.js: ytInitialData owner freshness-gated → DOM inner anchor →
//       /channel/ name → href @handle).
// Until one yields a channel: detail is attached to the open event (attachChannelDetail
// re-emits the SAME timestamp with data+detail so the agent/server late-detail merge
// lands) and retries STOP for that page instance (per-tab detailObtained, keyed
// tabId → openSeq). Nothing found yet → the next pass retries; failures stay URL-only.
const detailObtained = new Map(); // tabId -> openSeq of the page whose read yielded a channel
let detailReadInFlight = false;   // one read at a time — timer pass and alarm don't stack

async function maybeRetryDetailRead() {
  if (!state || !isYouTubeWatch(state.url)) return;
  if (state.detail || state.pendingDetail) return; // detail present, or the hold owns the read
  const seq = state.openSeq;
  if (detailObtained.get(state.tabId) === seq) return; // this page already yielded a channel
  const tabId = state.tabId;
  const url = state.url;
  // Path (b): the storage handoff — message-independent.
  const handoff = await readChannelHandoff();
  if (handoff) {
    attachChannelDetail(tabId, handoff.channel, handoff.url, seq);
    if (state && state.tabId === tabId && state.detail) {
      detailObtained.set(tabId, seq); // attached → stop retrying for this page
      return;
    }
  }
  // Path (c): the executeScript fallback read.
  if (detailReadInFlight) return;
  detailReadInFlight = true;
  let channel = null;
  try {
    channel = await readDetailFallback(tabId, url);
  } finally {
    detailReadInFlight = false;
  }
  if (!channel) return; // nothing readable yet — a later pass retries
  // A channel was obtained: attach it to the open event (guard: same tab + same page →
  // accepted; a mid-read navigation makes the guard reject the stamp) and stop retrying
  // for THIS page instance. attachChannelDetail re-emits same timestamp + data+detail.
  attachChannelDetail(tabId, channel, url, seq);
  detailObtained.set(tabId, seq);
}

// Dedicated ~10 s retry driver: the 30 s heartbeat pass / 60 s alarm are too slow for
// the Librewolf attach failure — a detail-less /watch page recovers within ~10 s once
// a path starts succeeding. maybeRetryDetailRead's guards make idle passes cheap.
let detailRetryTimer = null;
function startDetailRetryTimer() {
  if (detailRetryTimer) clearTimeout(detailRetryTimer);
  detailRetryTimer = setTimeout(async () => {
    detailRetryTimer = null;
    await maybeRetryDetailRead();
    startDetailRetryTimer();
  }, DETAIL_RETRY_INTERVAL_MS);
}

let openSeq = 0; // monotonic guard — stale async detail reads can't touch newer state

function openPage(tab, now) {
  const seq = ++openSeq;
  forceFirstEmit = false; // a fresh open emits its own first event — the restart flag is moot
  state = {
    tabId: tab.id, url: tab.url, title: tab.title || "", startMs: now, lastSentAt: now,
    detail: null, detailKind: null, pendingDetail: false, openSeq: seq,
  };
  const site = domDetailFor(tab.url);
  if (!site) {
    saveState();
    enqueueEvent({ timestamp_ms: now, duration_ms: 0, data: eventData(state) });
    return;
  }
  // Detail comes from the yt-channel.js CONTENT SCRIPT (it reads the page DOM and sends
  // {type:"yt-channel", channel, url}). Hold the FIRST event until detail arrives or times
  // out so every event of this page carries identical data and merge-on-ingest folds them
  // into one row. Heartbeats are suppressed while held; if the worker dies mid-hold,
  // startup clears pendingDetail and handleActiveTab emits the first event URL-only.
  state.pendingDetail = true;
  saveState();
  // Path (b) at OPEN: the content script may have already written the channel to
  // storage.local `yt_channel` (message-independent) — read it now and attach when
  // its url matches this page. A write that lands AFTER this open is picked up by
  // the ~10 s pass / alarm instead.
  readChannelHandoff().then((h) => {
    if (h) attachChannelDetail(tab.id, h.channel, h.url, seq);
  });
  setTimeout(async () => {
    if (!state || state.tabId !== tab.id || state.url !== tab.url || state.openSeq !== seq || !state.pendingDetail) return;
    // Deadline reached with no content-script message yet. Before releasing URL-only,
    // one-shot fallback DOM read (finding 4) — recovers detail on re-opens (focus-regain
    // / title-change / worker-restart) where the content script won't re-report for an
    // already-reported URL, and on slow first renders.
    const detail = isYouTubeWatch(tab.url) ? await readDetailFallback(tab.id, tab.url) : null;
    if (!state || state.tabId !== tab.id || state.url !== tab.url || state.openSeq !== seq || !state.pendingDetail) return;
    if (detail) {
      state.detail = detail;
      state.detailKind = "channel";
    }
    // Release the first event (with detail when the fallback found one, else URL-only)
    // so the row still lands.
    state.pendingDetail = false;
    saveState();
    enqueueEvent({ timestamp_ms: now, duration_ms: Math.max(0, Date.now() - now), data: eventData(state) });
  }, DETAIL_EXTRACT_TIMEOUT_MS);
}

/** Heartbeat for the open page. force=true bypasses the 30 s gate (E5: the forced
 *  first emit after a worker restart). Returns true when an event was enqueued.
 *  E3: never emit a negative duration — skip when now < startMs, clamp to 0. */
function maybeHeartbeat(now, force) {
  if (!state || state.startMs == null) return false;
  if (state.pendingDetail) return false; // first event still held for the content-script detail
  if (!force && now - state.lastSentAt < HEARTBEAT_MIN_INTERVAL_MS) return false; // at most every 30 s
  if (now < state.startMs) return false; // clock skew / stale state — skip, never a negative-duration 400 loop
  state.lastSentAt = now;
  saveState();
  enqueueEvent({ timestamp_ms: state.startMs, duration_ms: Math.max(0, now - state.startMs), data: eventData(state) });
  return true;
}

/** Single source of truth for "what is the active tab right now".
 *  E7: query by the last-known window id when we have one (deterministic across
 *  Firefox/Gecko + Chromium background/service-worker contexts); `currentWindow`
 *  is only the fallback for when no window id is known (no windows API). */
async function handleActiveTab() {
  if (!focused) return; // browser unfocused (user away): no (re)opening until focus returns
  const now = Date.now();
  const query = lastFocusedWindowId != null
    ? { active: true, windowId: lastFocusedWindowId }
    : { active: true, currentWindow: true };
  const tabs = await api.tabs.query(query);
  const tab = tabs && tabs[0];
  if (!tab || !isTrackable(tab.url)) {
    closeCurrent(now); // internal page / no window -> stop tracking
    return;
  }
  const title = tab.title || "";
  if (state && state.tabId === tab.id && state.url === tab.url) {
    if (state.title !== title) {
      // Title changed: close + reopen so heartbeat-merge data stays consistent.
      closeCurrent(now);
      openPage(tab, now);
    } else {
      // Same page: extend the growing event if due. E5 — the forced first emit
      // after a worker restart bypasses the 30 s gate; the flag survives until an
      // emit actually happens.
      if (maybeHeartbeat(now, forceFirstEmit)) forceFirstEmit = false;
    }
  } else {
    closeCurrent(now);
    openPage(tab, now);
  }
}

// --- window-focus tracking (leave/return precision) -----------------------------
// tabs.onActivated only fires for tab changes INSIDE browser windows — switching to a
// desktop app and back can fire NOTHING, so the row would keep heartbeating across the
// excursion and never resume on return. windows.onFocusChanged fires in both browsers
// (Firefox/Gecko and Chromium): on LOSS (windowId -1) the current row closes with its
// exact duration and (re)opening is suppressed until focus returns; on REGAIN
// (windowId >= 0, also window-to-window switches inside the browser) the active tab's
// page reopens as a fresh event. handleActiveTab reconciles against existing state, so
// duplicate focus/activation events never double-open. The agent side already closes its
// app row on leaving the browser (event-driven foreground capture) and cancel-out
// dedupes any residual overlap — leave/return is precise end-to-end.

/** Best-effort startup probe: if the browser starts unfocused (e.g. the extension was
 *  loaded while the user is away), don't open rows until focus arrives. Also records
 *  the window id for E7's windowId-driven queries. Never blocks. */
function seedFocus() {
  if (!api.windows || typeof api.windows.getLastFocused !== "function") return Promise.resolve();
  return Promise.resolve(api.windows.getLastFocused({ populate: true }))
    .then((w) => {
      if (w && typeof w.focused === "boolean") focused = w.focused;
      if (w && typeof w.id === "number") lastFocusedWindowId = w.id; // E7
    })
    .catch(() => {}); // unknown → keep assumed-focused
}

function handleWindowFocusChanged(windowId) {
  if (windowId == null || windowId < 0) {
    // Browser LOST focus (user switched to another app/window): close the row now so
    // the away time isn't counted; suppress (re)opening until focus returns.
    focused = false;
    schedule(() => closeCurrent(Date.now()));
  } else {
    // Focus REGAINED (or moved between browser windows): reopen for the active tab —
    // a fresh event (duration 0); reconciliation prevents duplicate opens.
    focused = true;
    if (typeof windowId === "number" && windowId >= 0) lastFocusedWindowId = windowId; // E7
    schedule(handleActiveTab);
  }
}

// --- scheduling helpers ------------------------------------------------------

function schedule(fn) {
  workChain = workChain
    .then(async () => {
      await loaded;
      try {
        await fn();
      } catch (err) {
        console.warn("time-tracker: handling failed", err);
      }
    })
    .catch(() => {});
}

function scheduleRecheck() {
  if (debounceTimer) clearTimeout(debounceTimer);
  debounceTimer = setTimeout(() => {
    debounceTimer = null;
    schedule(handleActiveTab);
  }, URL_DEBOUNCE_MS);
}

function startHeartbeatTimer() {
  // Best-effort 30 s cadence while this context stays alive (reliable in the
  // Firefox background script; in Chromium the service worker may be killed —
  // the 60 s alarm then guarantees at least one heartbeat per minute).
  // Each pass ALSO retries the detail read for a detail-less /watch page (the
  // intermittent-missing-detail fix): heartbeat + alarm are the retry drivers.
  if (heartbeatTimer) clearTimeout(heartbeatTimer);
  heartbeatTimer = setTimeout(async () => {
    heartbeatTimer = null;
    schedule(async () => {
      maybeHeartbeat(Date.now());
      await maybeRetryDetailRead();
    });
    startHeartbeatTimer();
  }, HEARTBEAT_MIN_INTERVAL_MS);
}

function onAlarm() {
  schedule(async () => {
    await handleActiveTab(); // re-check active tab + heartbeat if due
    pump();                  // retry buffered events (backoff may have expired)
    await maybeRealignDeviceId(false); // periodic device-id re-check (finding 10, rate-limited)
    await maybeRetryDetailRead(); // 60 s alarm: retry detail read for detail-less /watch pages
  });
}

// --- listeners: registered synchronously at top level (MV3 wake-up requirement)

api.tabs.onActivated.addListener((activeInfo) => schedule(async () => {
  // E7 hardening: an activation names the window it happened in — record it so
  // queries stay windowId-driven for THAT window even if a focus event was
  // missed (window switches fire onFocusChanged; tab clicks inside one window
  // fire onActivated with its windowId).
  if (activeInfo && typeof activeInfo.windowId === "number" && activeInfo.windowId >= 0) {
    lastFocusedWindowId = activeInfo.windowId;
  }
  await handleActiveTab();
}));

api.tabs.onUpdated.addListener((tabId, changeInfo) => {
  if (!state || tabId !== state.tabId) return; // only the tracked (active) tab
  const urlChanged = typeof changeInfo.url === "string";
  const titleSettled = changeInfo.status === "complete" && typeof changeInfo.title === "string";
  if (urlChanged || titleSettled) scheduleRecheck();
});

// YouTube channel detail: the yt-channel.js content script reads the page DOM and sends
// {type:"yt-channel", channel, url}. Attach it to the CURRENT open web event for that tab
// (merge-safe + guarded — see attachChannelDetail). Registered synchronously at top level
// so a message still wakes a killed Chromium service worker.
if (api.runtime && api.runtime.onMessage && typeof api.runtime.onMessage.addListener === "function") {
  api.runtime.onMessage.addListener((msg, sender) => {
    if (!msg || msg.type !== "yt-channel") return;
    const tabId = sender && sender.tab ? sender.tab.id : null;
    if (tabId == null) return; // only page-originated messages carry a tab
    // Capture the receipt-time openSeq: attachChannelDetail uses it to reject messages
    // that were read against an older page (finding 6).
    const seqAtReceipt = state ? state.openSeq : null;
    schedule(() => attachChannelDetail(tabId, msg.channel, msg.url, seqAtReceipt));
  });
}

// Focus-based resume: fires when the browser window gains/loses focus (both browsers).
if (api.windows && api.windows.onFocusChanged && typeof api.windows.onFocusChanged.addListener === "function") {
  api.windows.onFocusChanged.addListener((windowId) => handleWindowFocusChanged(windowId));
}

api.alarms.onAlarm.addListener((alarm) => {
  if (alarm && alarm.name === ALARM_NAME) onAlarm();
});

// Settings hook: a live change to ANY target key (mode/ports/host/api_key/device_id)
// retargets delivery immediately — buffered events are retried against the new
// target right away.
if (api.storage.onChanged && typeof api.storage.onChanged.addListener === "function") {
  api.storage.onChanged.addListener((changes, areaName) => {
    if (areaName !== "local" || !changes) return;
    if (!TARGET_KEYS.some((k) => Object.prototype.hasOwnProperty.call(changes, k))) return;
    loadTarget().then(() => {
      // Switching INTO server mode resolves the device id (agent /health alignment).
      if (target.mode === "server") return resolveDeviceId();
    }).then(() => pump());
  });
}

// --- startup / install: rehydrate, seed from the current active tab ----------

loaded = loadTarget()
  .then(() => {
    // Server mode needs a stable, agent-aligned device id (§19.1) — best-effort,
    // never blocks tracking (falls back to a generated ext-<brand>-<hex> id).
    if (target.mode === "server") return resolveDeviceId();
  })
  .then(() => loadState())
  .then(() => {
    // A worker killed mid detail-hold leaves `pendingDetail` persisted: clear it so
    // handleActiveTab emits the page's first event right away (URL-only fallback; the
    // content script may still attach detail later via attachChannelDetail). E5: the
    // emit is FORCED (bypasses the 30 s heartbeat gate) — a fast worker restart must
    // not leave the held first event unemitted until the next gate opens.
    if (state && state.pendingDetail) {
      state.pendingDetail = false;
      forceFirstEmit = true;
      saveState();
    }
    return seedFocus(); // best-effort: don't open rows if the browser starts unfocused
  })
  .then(() => {
    api.alarms.create(ALARM_NAME, { periodInMinutes: ALARM_PERIOD_MINUTES });
    startHeartbeatTimer();
    startDetailRetryTimer(); // ~10 s detail-recovery driver (Librewolf attach robustness)
    schedule(handleActiveTab); // seed state (or re-sync after worker restart)
    pump();                    // flush anything buffered while the target was down
  });