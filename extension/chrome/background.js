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
 *     60 s alarm that re-checks the active tab and retries buffered events.
 *   - Per-tab "current page" state: when the active tab or its URL changes, the
 *     previous event is closed (duration = now - start) and a new one opens.
 *     URL changes are debounced ~500 ms to absorb URL-bar typing churn.
 *   - Heartbeats re-send {timestamp_ms: page_start, duration_ms: elapsed,
 *     data:{url,title,browser}} with the SAME timestamp+data, so the agent's
 *     merge-on-ingest folds them into ONE growing event instead of spamming rows. Sent on
 *     state change, on the 60 s alarm, and at most every 30 s while active.
 *   - DETAIL EXTRACTION (light): youtube.com/watch URLs carry no channel handle, so
 *     server-side URL enrichment yields site-only there. On tab change for those pages
 *     the background reads the channel NAME once via tabs.executeScript (host_permissions
 *     pre-granted in both manifests) and stamps data.detail + data.detail_kind on the
 *     event — server enrichment passes supplied detail through. Candidates prefer the
 *     VISIBLE name text over href handles; "YouTube"/"@handle"/"UC…"-ID forms are rejected,
 *     so the stamped value is a clean name. Every failure falls back to URL-only; no
 *     polling. reddit/x/twitch need no DOM read — their URLs already parse to
 *     channel/subreddit/account. See the extraction section.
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
 *                straight to the main server. Paused server answers 200 {paused:true}:
 *                the batch is held and retried (mirrors the agent's 503-while-paused).
 *     Keys: `target_mode`, `agent_port` (5600), `server_host` (127.0.0.1), `server_port`
 *     (5600; co-located agent+server → server on 5601), `api_key`, `device_id`.
 *   - DEVICE-ID ALIGNMENT (§19.1/§19.2 trap): direct mode has NO agent-side cancel-out,
 *     so the device_id MUST match the agent's reported id or browser time double-counts.
 *     Explicit id wins → else the agent's /health is read ONCE and its id reused → else a
 *     stable `ext-<brand>-<hex>` id is generated (re-checked on later startups). README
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
const DETAIL_EXTRACT_TIMEOUT_MS = 2_500;  // hard deadline for the one-shot DOM detail read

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

function persistDeviceId() {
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
 *  ONCE and reuse its id → else keep/generate a stable ext-<brand>-<hex> id.
 *  A previously GENERATED id is re-checked on later startups so alignment happens
 *  as soon as an agent appears (the old id keeps working meanwhile). */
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

/** Device block for the server-mode ingest body (§5.4): stable id + this machine's
 *  local clock so the server's day boundaries follow the browser's timezone — same
 *  convention as the agent (positive = east of UTC, e.g. IST = +330). */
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
      if (!res.ok) throw new Error("HTTP " + res.status); // agent answers 503 while paused
      // Pause awareness (§19.1/§5.4): the server IGNORES ingest while paused and
      // answers 200 {paused:true} — hold the batch and let the 60 s alarm retry it
      // later (mirrors the agent's 503-while-paused buffer). Parsed defensively:
      // the agent's v1 endpoint never sets this flag; non-JSON bodies pass through.
      return res.json().catch(() => null).then((j) => {
        if (j && j.paused === true) throw new Error("paused");
        backoffMs = 1_000;
        backoffUntil = 0;
        saveState();
        if (queue.length > 0) pump(); // drain remaining batches in order
      });
    })
    .catch(() => {
      queue.unshift(...batch);
      backoffUntil = Date.now() + backoffMs;
      backoffMs = Math.min(backoffMs * 2, 60_000);
      saveState();
    });
}

// --- light DOM detail extraction (YouTube /watch has no channel in the URL) -------
// Server-side URL enrichment yields channel/subreddit/account for known sites, EXCEPT
// youtube.com/watch… — a /watch URL carries no handle, so it enriches to site-only. For
// those pages the background reads the channel NAME from the page DOM ONCE per tab
// change (tabs.executeScript; host_permissions pre-granted in both manifests) and stamps
// data.detail + data.detail_kind on the event — server enrichment passes supplied detail
// through untouched (it only fills detail when absent). Candidates are collected in
// priority order and prefer the VISIBLE name text over href handles; empty / "YouTube" /
// "@handle" / legacy "UC…"-ID forms are rejected, so the stamped value is always a clean
// NAME (e.g. "vlogbrothers"). LIGHT: fires only on page open for listed hosts, no polling,
// every failure falls back to URL-only. The FIRST event of such a page is held until the
// read resolves or times out, so all events of the page carry identical data and
// merge-on-ingest folds them into ONE row (merge compares timestamp AND data — a mid-page
// data change would insert an overlapping duplicate).

const YT_WATCH_DETAIL_SCRIPT = `(function () {
  try {
    var text = function (el) { return el ? (el.textContent || "").trim() : ""; };
    // Accept only candidates that look like a channel NAME: non-empty, not the site
    // name itself, no leading "@" handle form, and not a legacy UC… channel ID.
    // Whitespace is collapsed so nested markup never leaks into the value.
    var clean = function (raw) {
      if (!raw) return "";
      var t = String(raw).replace(/\\s+/g, " ").trim().replace(/^@+/, "").trim();
      if (!t || t.toLowerCase() === "youtube") return "";
      if (/^UC[0-9A-Za-z_-]{20,}$/.test(t)) return ""; // legacy channel ID, not a name
      return t;
    };
    var q = function (sel) {
      try { return document.querySelector(sel); } catch (e) { return null; }
    };
    // Candidate tiers — VISIBLE NAME text first, in priority order:
    // 1) owner-area channel anchors (sidebar recommendations also carry /@ links).
    var ownerSels = ['ytd-watch-metadata a[href*="/@"]', '#owner a[href*="/@"]'];
    for (var i = 0; i < ownerSels.length; i++) {
      var t = clean(text(q(ownerSels[i])));
      if (t) return { detail: t, detail_kind: "channel" };
    }
    // 2) legacy /channel/ link — NAME text only; the UC… id in the href is never used.
    var c = q('a[href*="/channel/"]');
    if (c) {
      var ct = clean(text(c));
      if (ct) return { detail: ct, detail_kind: "channel" };
    }
    // 3) any @handle anchor — NAME text (clean() strips a leading "@").
    var at = clean(text(q('a[href*="/@"]')));
    if (at) return { detail: at, detail_kind: "channel" };
    // 4) dedicated channel-name elements (watch metadata / owner panel).
    var nameSels = ['#channel-name', 'ytd-channel-name', '.channel-name'];
    for (var j = 0; j < nameSels.length; j++) {
      var nt = clean(text(q(nameSels[j])));
      if (nt) return { detail: nt, detail_kind: "channel" };
    }
    // 5) #owner-channel-name.
    var ot = clean(text(q('#owner-channel-name')));
    if (ot) return { detail: ot, detail_kind: "channel" };
    // 6) last resort: the @handle from an anchor's href — still a name-like value,
    //    "@" stripped; used only when no visible text exists anywhere.
    var hrefSels = ownerSels.concat(['a[href*="/@"]']);
    for (var k = 0; k < hrefSels.length; k++) {
      var a = q(hrefSels[k]);
      var m = a ? /\\/@([^\\/?#]+)/.exec(a.getAttribute("href") || "") : null;
      if (m) {
        var h = clean(m[1]);
        if (h) return { detail: h, detail_kind: "channel" };
      }
    }
    return null; // nothing usable → caller falls back to URL-only
  } catch (e) {
    return null; // DOM read failed → caller falls back to URL-only
  }
})()`;

// Table-driven: an entry fires only when its host matches AND needsDom(pathname).
// reddit.com (/r/<sub>), x.com / twitter.com (/<handle>) and twitch.tv (/<channel>)
// already yield detail from URL parsing, so their predicates never fire — the entries
// exist to keep the mechanism table-driven for future hosts.
const DOM_DETAIL_SITES = [
  {
    matchHost: (h) => h === "youtube.com" || h.endsWith(".youtube.com"),
    needsDom: (p) => p.startsWith("/watch"),
    kind: "channel",
    script: YT_WATCH_DETAIL_SCRIPT,
  },
  { matchHost: (h) => h === "reddit.com" || h.endsWith(".reddit.com"), needsDom: () => false, kind: "subreddit", script: null },
  { matchHost: (h) => h === "x.com" || h === "twitter.com", needsDom: () => false, kind: "account", script: null },
  { matchHost: (h) => h === "twitch.tv" || h.endsWith(".twitch.tv"), needsDom: () => false, kind: "channel", script: null },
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
    if (site.matchHost(host) && site.needsDom(u.pathname)) return site;
  }
  return null;
}

/** One-shot DOM read on a tab; resolves to {detail, detail_kind} | null — never rejects.
 *  Hard deadline: an unresolved/hanging read falls back to URL-only after the timeout. */
function extractPageDetail(tabId, script) {
  if (!api.tabs || typeof api.tabs.executeScript !== "function") return Promise.resolve(null);
  let timer = null;
  const deadline = new Promise((resolve) => {
    timer = setTimeout(() => resolve(null), DETAIL_EXTRACT_TIMEOUT_MS);
  });
  return Promise.race([
    Promise.resolve()
      .then(() => api.tabs.executeScript(tabId, { code: script }))
      .then((results) => {
        const r = Array.isArray(results) ? results[0] : results;
        return r && typeof r === "object" && typeof r.detail === "string" && r.detail.trim().length > 0 ? r : null;
      })
      .catch(() => null), // no host permission / page gone / engine error → URL-only
    deadline,
  ]).finally(() => clearTimeout(timer));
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

let openSeq = 0; // monotonic guard — stale async detail reads can't touch newer state

function openPage(tab, now) {
  const seq = ++openSeq;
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
  // Detail lives in the page DOM (e.g. YouTube /watch): hold the FIRST event until the
  // read resolves or times out so every event of this page carries identical data and
  // merge-on-ingest folds them into one row. Heartbeats are suppressed while held; if
  // the worker dies mid-read, startup clears pendingDetail and handleActiveTab emits
  // the first event URL-only. extractPageDetail never rejects — the .then always runs.
  state.pendingDetail = true;
  saveState();
  extractPageDetail(tab.id, site.script).then((result) => {
    if (!state || state.tabId !== tab.id || state.url !== tab.url || state.openSeq !== seq || !state.pendingDetail) return;
    state.pendingDetail = false;
    if (result && typeof result.detail === "string" && result.detail.trim().length > 0) {
      state.detail = result.detail.trim();
      state.detailKind = typeof result.detail_kind === "string" && result.detail_kind ? result.detail_kind : site.kind;
    }
    saveState();
    enqueueEvent({ timestamp_ms: now, duration_ms: Math.max(0, Date.now() - now), data: eventData(state) });
  });
}

function maybeHeartbeat(now) {
  if (!state || state.startMs == null) return;
  if (state.pendingDetail) return; // first event still held for the DOM detail read
  if (now - state.lastSentAt < HEARTBEAT_MIN_INTERVAL_MS) return; // at most every 30 s
  state.lastSentAt = now;
  saveState();
  enqueueEvent({ timestamp_ms: state.startMs, duration_ms: now - state.startMs, data: eventData(state) });
}

/** Single source of truth for "what is the active tab right now". */
async function handleActiveTab() {
  if (!focused) return; // browser unfocused (user away): no (re)opening until focus returns
  const now = Date.now();
  const tabs = await api.tabs.query({ active: true, currentWindow: true });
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
      maybeHeartbeat(now); // same page: extend the growing event if due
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
 *  loaded while the user is away), don't open rows until focus arrives. Never blocks. */
function seedFocus() {
  if (!api.windows || typeof api.windows.getLastFocused !== "function") return Promise.resolve();
  return Promise.resolve(api.windows.getLastFocused({ populate: true }))
    .then((w) => {
      if (w && typeof w.focused === "boolean") focused = w.focused;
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
  if (heartbeatTimer) clearTimeout(heartbeatTimer);
  heartbeatTimer = setTimeout(() => {
    heartbeatTimer = null;
    schedule(() => maybeHeartbeat(Date.now()));
    startHeartbeatTimer();
  }, HEARTBEAT_MIN_INTERVAL_MS);
}

function onAlarm() {
  schedule(async () => {
    await handleActiveTab(); // re-check active tab + heartbeat if due
    pump();                  // retry buffered events (backoff may have expired)
  });
}

// --- listeners: registered synchronously at top level (MV3 wake-up requirement)

api.tabs.onActivated.addListener(() => schedule(handleActiveTab));

api.tabs.onUpdated.addListener((tabId, changeInfo) => {
  if (!state || tabId !== state.tabId) return; // only the tracked (active) tab
  const urlChanged = typeof changeInfo.url === "string";
  const titleSettled = changeInfo.status === "complete" && typeof changeInfo.title === "string";
  if (urlChanged || titleSettled) scheduleRecheck();
});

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
    // A worker killed mid DOM-detail-read leaves `pendingDetail` persisted: clear it so
    // handleActiveTab emits the page's first event right away (URL-only fallback).
    if (state && state.pendingDetail) {
      state.pendingDetail = false;
      saveState();
    }
    return seedFocus(); // best-effort: don't open rows if the browser starts unfocused
  })
  .then(() => {
    api.alarms.create(ALARM_NAME, { periodInMinutes: ALARM_PERIOD_MINUTES });
    startHeartbeatTimer();
    schedule(handleActiveTab); // seed state (or re-sync after worker restart)
    pump();                    // flush anything buffered while the target was down
  });