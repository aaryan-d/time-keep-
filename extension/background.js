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
 *   - Only http/https URLs count; about:/chrome:/moz-extension:/file: etc. skipped.
 *   - Events POST to the LOCAL AGENT (activity-timer-agent) at
 *     http://127.0.0.1:<port>/api/v1/buckets/aw-watcher-web/events as
 *     {"events":[{timestamp_ms,duration_ms,data}]}; the agent enriches domain/site,
 *     caches locally, and relays batches to the main server (plan.md §3.3/§6).
 *   - The agent port is configurable: storage.local key `agent_port` overrides the
 *     default 5600 (settings hook below; see README for the host_permissions caveat).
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

const DEFAULT_AGENT_PORT = 5600; // agent local_port default (plan §3.2); override via storage.local `agent_port`
const AGENT_HOST = "127.0.0.1";  // loopback only — the agent binds 127.0.0.1, never a remote host
const ALARM_NAME = "time-tracker-recheck";
const ALARM_PERIOD_MINUTES = 1;           // 60 s re-check + queue retry cadence
const HEARTBEAT_MIN_INTERVAL_MS = 30_000; // heartbeat at most every 30 s while active
const URL_DEBOUNCE_MS = 500;              // debounce URL-bar typing churn
const STALE_GAP_MS = 120_000;             // no heartbeat for >2 min => worker/browser was dead
const STALE_TAIL_MS = 60_000;             // ...then don't claim time beyond last-alive + 60 s
const MAX_QUEUE_LEN = 500;                // buffer cap (agent-down resilience)
const BATCH_SIZE = 50;                    // events per POST

// --- persistent state (survives MV3 service-worker termination) -------------
let state = null;      // { tabId, url, title, startMs, lastSentAt } | null
let queue = [];        // events awaiting delivery, oldest first
let sendChain = Promise.resolve(); // serialized POST chain -> order preserved
let workChain = Promise.resolve(); // serializes event handling (no state races)
let loaded = null;     // promise: storage rehydration done
let backoffUntil = 0;
let backoffMs = 1_000;
let debounceTimer = null;
let heartbeatTimer = null;
let agentPort = DEFAULT_AGENT_PORT; // resolved from storage.local `agent_port` at startup

// --- settings hook: configurable agent port (plan §3.3) ----------------------
// storage.local key `agent_port` overrides the default 5600. A live change takes
// effect immediately via the onChanged listener below — no extension reload needed.
// NOTE: a non-default port must also be covered by host_permissions in the
// manifest (both ship with 5600 only) — see README.

function normalizePort(value) {
  const p = Number(value);
  return Number.isInteger(p) && p > 0 && p <= 65535 ? p : DEFAULT_AGENT_PORT;
}

/** Read `agent_port` from storage.local; fall back to the default 5600. */
function loadAgentPort() {
  return Promise.resolve(api.storage.local.get("agent_port"))
    .then((stored) => { agentPort = normalizePort(stored && stored.agent_port); })
    .catch(() => { agentPort = DEFAULT_AGENT_PORT; });
}

/** POST target on the local agent — rebuilt from the current port. */
function eventsUrl() {
  return `http://${AGENT_HOST}:${agentPort}/api/v1/buckets/aw-watcher-web/events`;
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
  return fetch(eventsUrl(), {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ events: batch }),
  })
    .then((res) => {
      if (!res.ok) throw new Error("HTTP " + res.status);
      backoffMs = 1_000;
      backoffUntil = 0;
      saveState();
      if (queue.length > 0) pump(); // drain remaining batches in order
    })
    .catch(() => {
      queue.unshift(...batch);
      backoffUntil = Date.now() + backoffMs;
      backoffMs = Math.min(backoffMs * 2, 60_000);
      saveState();
    });
}

// --- page state transitions --------------------------------------------------

function isTrackable(url) {
  return typeof url === "string" && /^https?:\/\//i.test(url);
}

function closeCurrent(now) {
  if (!state || state.startMs == null) return;
  const { url, title, startMs, lastSentAt } = state;
  let end = now;
  // If heartbeats stopped a while ago (worker killed / browser closed), don't
  // claim time beyond the last known-alive moment + a small tail.
  const lastAlive = lastSentAt || startMs;
  if (now - lastAlive > STALE_GAP_MS) {
    end = Math.min(end, lastAlive + STALE_TAIL_MS);
  }
  state = null;
  saveState();
  enqueueEvent({ timestamp_ms: startMs, duration_ms: Math.max(0, end - startMs), data: { url, title, browser: BROWSER_BRAND } });
}

function openPage(tab, now) {
  state = { tabId: tab.id, url: tab.url, title: tab.title || "", startMs: now, lastSentAt: now };
  saveState();
  enqueueEvent({ timestamp_ms: now, duration_ms: 0, data: { url: state.url, title: state.title, browser: BROWSER_BRAND } });
}

function maybeHeartbeat(now) {
  if (!state || state.startMs == null) return;
  if (now - state.lastSentAt < HEARTBEAT_MIN_INTERVAL_MS) return; // at most every 30 s
  state.lastSentAt = now;
  saveState();
  enqueueEvent({
    timestamp_ms: state.startMs,
    duration_ms: now - state.startMs,
    data: { url: state.url, title: state.title, browser: BROWSER_BRAND },
  });
}

/** Single source of truth for "what is the active tab right now". */
async function handleActiveTab() {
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

api.alarms.onAlarm.addListener((alarm) => {
  if (alarm && alarm.name === ALARM_NAME) onAlarm();
});

// Settings hook: a live `agent_port` change in storage.local retargets delivery
// immediately (buffered events are retried against the new port right away).
if (api.storage.onChanged && typeof api.storage.onChanged.addListener === "function") {
  api.storage.onChanged.addListener((changes, areaName) => {
    if (areaName !== "local" || !changes || !changes.agent_port) return;
    agentPort = normalizePort(changes.agent_port.newValue);
    pump();
  });
}

// --- startup / install: rehydrate, seed from the current active tab ----------

loaded = loadAgentPort().then(loadState).then(() => {
  api.alarms.create(ALARM_NAME, { periodInMinutes: ALARM_PERIOD_MINUTES });
  startHeartbeatTimer();
  schedule(handleActiveTab); // seed state (or re-sync after worker restart)
  pump();                    // flush anything buffered while the agent was down
});