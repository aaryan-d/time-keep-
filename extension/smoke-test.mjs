/**
 * Stubbed-runtime smoke tests for background.js (plan §19.6 X1 deliverable).
 * Run:  node extension\smoke-test.mjs   (from the repo root or anywhere)
 *
 * Loads the REAL background.js against stubbed WebExtension APIs + fetch and
 * pins the target-mode behaviour:
 *   1. agent default  → v1 agent URL/shape, no auth header
 *   2. live switch to server mode → §5.4 shape + Bearer key + device block,
 *      with the §19.1 device-id alignment read from the agent's /health
 *   3. pause awareness → {paused:true} holds the batch; retried after unpause
 *   4. explicit storage.local device_id wins (never overwritten, no /health read)
 *   5. no agent present → stable generated ext-<brand>-<hex> id, persisted
 *   6. `mode` alias switches target mode
 *   7. YouTube /watch channel via the yt-channel.js CONTENT SCRIPT: a {type:"yt-channel"}
 *      message is attached as data.detail + data.detail_kind on the open event (exactly ONE
 *      event per page — merge-safe); no detail arrives → URL-only fallback after the hold
 *      deadline; no DOM read for URL-parsed sites; the content script's candidate tiers yield
 *      clean NAMES (no "@" / site-name / UC…-ID leakage) across fake-DOM variants — plus the ytInitialData PRIMARY tier (fresh → used, outranks DOM; FROZEN/stale videoId mismatch → rejected, no stale leak; canonical @handle last resort).
 *   8. focus-based resume → blur (windowId -1) closes the row with its exact duration;
 *      the alarm must NOT reopen while unfocused; focus-regain reopens exactly once;
 *      no duplicate rows across the excursion.
 *   9. yt-channel.js SPA-navigation re-report (finding 3): wrapped history.pushState +
 *      ~2 s href poll + live MutationObserver → every video re-reports once per page
 *      URL, no duplicates for the same URL.
  *   9b. STALE-OWNER GUARD (real cross-channel SPA click): after the URL change YouTube
  *      keeps showing the OLD video's owner ~0.6–0.9 s and ytInitialData stays frozen —
  *      the stale owner must NOT be stamped on the new URL; the script re-reports only
  *      once the page re-renders (document.title / owner changed).
 *  10. detail-message guards (finding 6): a late message from an older video (url match
 *      or receipt-time openSeq fallback) can't stamp the wrong channel onto a newer page.
 *  11. re-open detail recovery (finding 4): one-shot tabs.executeScript fallback read at
 *      the hold deadline stamps detail when no content-script message arrived; failure
 *      still releases URL-only; non-detail sites never trigger it.
 *  12. device-id re-check (finding 10): generated ids re-align when the agent appears
 *      later — on pump failure and via the periodic alarm re-check; explicit ids untouched.
 *  13. E1 — device_disabled:true HOLDS the queue (parity with the agent relay): the
 *      batch is retained and retried after re-enable; the hold is NOT a pump failure
 *      (no forced device-id re-align — E6).
 *  14. E3 — heartbeat never emits a negative duration: state whose start is in the
 *      future (clock skew) is skipped, not POSTed (no negative-duration 400 loop).
 *  15. detail-message guard (finding 6, RELAXED): a url-less message with NO state at
 *      receipt (E4) stays stale and never stamps; a url-less message on a REHYDRATED
 *      state WITHOUT openSeq is ACCEPTED (seq check can't run) and re-emits the SAME
 *      timestamp; different-host url-bearing messages are rejected (genuine staleness)
 *      while url churn (&t= marker) on the SAME video is accepted (not dropped).
 *  16. E5 — worker restart with a persisted detail-hold FORCES the first emit
 *      (not heartbeat-gated).
 *  17. E7 — tab queries are windowId-driven once a window id is known; focus-regain
 *      to another window retargets queries to that windowId.
 *  18. intermittent-loss retry: the hold-deadline read fails → URL-only release; a later
 *      alarm pass retries the one-shot executeScript read → detail attached + re-emit
 *      SAME timestamp (late-detail merge lands); retries stop once obtained
 *      (per-tab detailObtained).
 *  19. yt-channel.js interval re-send + diagnostics: on a /watch page the script
 *      schedules re-checks at ~1 s/3 s/8 s (lost first message still attaches later),
 *      dedupes per URL (no spam), logs every extraction via console.debug, stores
 *      {url, channel, error, ts} in `yt_debug` AND the message-independent handoff
 *      {url, channel, detail_kind, ts} in `yt_channel` — even when runtime.sendMessage
 *      FAILS (Librewolf case); non-/watch pages schedule no 1 s/3 s/8 s re-checks.
 *  20. background yt_debug_bg + ~10 s fallback retry: the fallback read's last result
 *      + error are stored for popup diagnostics; the DEDICATED ~10 s retry timer
 *      (not the 30 s heartbeat pass) attaches detail once the read starts succeeding,
 *      without any alarm.
 *  21. storage-handoff attach (message-independent): `yt_channel` is read at openPage
 *      and on the ~10 s pass / alarm; detail attaches when its url matches the open
 *      page (host+path+v=) even when the message path is stubbed to fail; a
 *      url-MISMATCH handoff (different video id) is ignored.
 *  22. CONCURRENT MULTI-TAB TRACKING (FIX 2): the focused tab PLUS every AUDIBLE tab
 *      (playing video) are tracked at the same time — each emits its own open/close
 *      segment with its own url/title/detail/browser (the agent/server sums per site
 *      across concurrent tabs). A tab that loses focus but STAYS AUDIBLE keeps its
 *      segment open; a tab that loses both focus and audio closes; a background tab
 *      that starts playing is discovered by the audible query on the next sync pass
 *      (alarm / activation — no polling storms); a closed tab (tabs.onRemoved) closes
 *      its segment; per-tab YouTube detail attaches on an UNFOCUSED audible tab.
 *  23. OWNER-CHANNEL ONLY (FIX 1 — wrong-channel bug): the channel is the VIDEO'S OWN
 *      OWNER (ytInitialData videoSecondaryInfoRenderer owner, freshness-gated, or the
 *      owner-scoped DOM tiers). Sidebar / related-card / live-chat anchors are NEVER a
 *      source: document-wide a[href*="/@"] / a[href*="/channel/"] scans are removed,
 *      so a page with only sidebar anchors stays URL-only instead of stamping e.g.
 *      "Remcosoys Perspective" onto an xQc video; live streams report the video owner.
 *  24. REBOOT FIX — browser restart with persisted previous-session state (session
 *      storage cleared): the pre-restart segment closes CAPPED at last-alive + tail
 *      (never a reboot-spanning duration the agent would merge into the old row) and
 *      a FRESH segment opens at the current time — even when the session-restored tab
 *      has the SAME tab id + url as the persisted state.
 *  25. REBOOT FIX — tabs.onUpdated has NO tracked-tab guard: a navigation on a tab
 *      with no open state (browser restart / navigated through an untrackable page
 *      and back) is picked up promptly via the debounced sync pass — no 60 s alarm.
 *  26. REBOOT FIX regression guard — a WORKER restart inside the SAME browser
 *      session (boot marker intact) CONTINUES the segment (growing heartbeat, old
 *      start): no close+reopen churn for the common Chromium worker-kill case.
 *  27. REBOOT FIX with the agent DOWN at startup: no reboot-spanning event enters
 *      the buffer; the replay after the agent returns keeps ORIGINAL timestamps.
 * No real network, no browser needed — pure Node.
 */

import fs from "node:fs";
import vm from "node:vm";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SCRIPT = path.join(path.dirname(fileURLToPath(import.meta.url)), "background.js");
const CODE = fs.readFileSync(SCRIPT, "utf8");
const CS_CODE = fs.readFileSync(path.join(path.dirname(fileURLToPath(import.meta.url)), "yt-channel.js"), "utf8");

/** Fake DOM element stub for the content-script / fallback-read tests. */
const el = (href, text) => ({ getAttribute: () => href, textContent: text });

// Deterministic brand detection mirror (same order as background.js) so the test
// doesn't depend on whether the navigator override below succeeded.
function detectBrand(ua) {
  const u = ua || "";
  if (u.toLowerCase().includes("librewolf")) return "Librewolf";
  if (u.includes("Opera") || u.includes("OPR")) return "Opera";
  if (u.toLowerCase().includes("zen")) return "Zen";
  if (u.includes("Firefox")) return "Firefox";
  if (u.includes("Edg")) return "Edge";
  if (u.includes("Chrome")) return "Chrome";
  return "Browser";
}

const LIBREWOLF_UA =
  "Mozilla/5.0 (Windows NT 10.0; rv:128.0) Gecko/20100101 Firefox/128.0 LibreWolf/128.0";
try {
  Object.defineProperty(globalThis, "navigator", {
    value: { userAgent: LIBREWOLF_UA, platform: "Linux x86_64" },
    configurable: true,
    writable: true,
  });
} catch {
  /* Node's built-in navigator stays — expectedBrand is computed from it instead */
}
const EXPECTED_BRAND = detectBrand((globalThis.navigator || {}).userAgent);

const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
let failures = 0;
function check(name, cond, extra) {
  if (cond) {
    console.log(`  ok   ${name}`);
  } else {
    failures += 1;
    console.log(`  FAIL ${name}${extra ? ` — ${extra}` : ""}`);
  }
}

/** Fresh stub environment + load background.js once. Returns handles for driving.
 *  `executeScriptResult` — value the stubbed tabs.executeScript resolves with (finding 4
 *  fallback read): array = Chrome per-frame shape, string = Firefox bare shape;
 *  undefined → the call rejects (fallback failure).
 *  `windowId` — id the stubbed windows.getLastFocused reports (E7 startup probe).
 *  `initialTab` — the tab tabs.query reports (default: example.com/start, id 1).
 *  `sessionMarker` — storage.session boot marker state (REBOOT FIX): true (default)
 *  = SAME browser session (worker/background restart — marker survives); false =
 *  BROWSER restart (session storage cleared → marker absent → detectBrowserRestart
 *  closes previous-session segments capped). */
function loadBackground({ health = null, dom = null, executeScriptResult = undefined, windowId = 1, initialTab = null, sessionMarker = true } = {}) {
  const store = {}; // storage.local backing map
  const sess = {};  // storage.session backing map (in-memory per browser session)
  if (sessionMarker) sess.tt_boot = Date.now(); // same browser session (worker restart)
  const st = { health, paused: false, deviceDisabled: false, dom, focused: true, ingestFail: false, executeScriptResult, windowId, audibleTabs: [] }; // mutable server behaviour; `dom` = what the stubbed page DOM yields (null → nothing found); `audibleTabs` = tabs the stubbed tabs.query({audible:true}) reports (FIX 2)
  const calls = { fetch: [], alarms: [], executeScript: [], query: [] };
  let currentTab = initialTab || { id: 1, url: "https://example.com/start", title: "Start" };
  const listeners = { onChanged: [], onActivated: [], onUpdated: [], onRemoved: [], onAlarm: [], onFocusChanged: [], onMessage: [] };

  // health: null → /health rejects (agent down); string → device_id returned.
  const responder = (url) => {
    if (String(url).endsWith("/health")) {
      if (st.health === null) return Promise.reject(new Error("ECONNREFUSED"));
      return Promise.resolve({ ok: true, status: 200, json: async () => ({ ok: true, device_id: st.health }) });
    }
    if (st.ingestFail) return Promise.reject(new Error("ECONNREFUSED (ingest)")); // pump-failure hook (finding 10)
    if (st.paused) {
      // §5.4 pause: server answers 200 {paused:true} and inserts nothing.
      return Promise.resolve({ ok: true, status: 200, json: async () => ({ paused: true, inserted: 0, merged: 0, rejected: 0 }) });
    }
    if (st.deviceDisabled) {
      // §5.4 disabled device: server answers 200 {device_disabled:true} and inserts
      // nothing (the batch must be HELD, parity with the agent relay — E1).
      return Promise.resolve({ ok: true, status: 200, json: async () => ({ paused: false, inserted: 0, merged: 0, rejected: 0, device_disabled: true }) });
    }
    return Promise.resolve({ ok: true, status: 200, json: async () => ({ ok: true, inserted: 1, merged: 0, rejected: 0 }) });
  };

  const api = {
    storage: {
      local: {
        get(keys) {
          if (Array.isArray(keys)) {
            const out = {};
            for (const k of keys) if (Object.prototype.hasOwnProperty.call(store, k)) out[k] = store[k];
            return Promise.resolve(out);
          }
          return Promise.resolve(Object.prototype.hasOwnProperty.call(store, keys) ? { [keys]: store[keys] } : {});
        },
        set(obj) {
          Object.assign(store, obj);
          return Promise.resolve();
        },
      },
      // storage.session (REBOOT FIX): in-memory, survives worker/background
      // restarts, CLEARED on browser restart. `sessionMarker: false` wipes it,
      // simulating a browser restart (background.js detectBrowserRestart).
      session: {
        get(keys) {
          if (Array.isArray(keys)) {
            const out = {};
            for (const k of keys) if (Object.prototype.hasOwnProperty.call(sess, k)) out[k] = sess[k];
            return Promise.resolve(out);
          }
          return Promise.resolve(Object.prototype.hasOwnProperty.call(sess, keys) ? { [keys]: sess[keys] } : {});
        },
        set(obj) {
          Object.assign(sess, obj);
          return Promise.resolve();
        },
      },
      onChanged: { addListener: (fn) => listeners.onChanged.push(fn) },
    },
    tabs: {
      // E7: record the query shape so windowId-driven queries can be asserted.
      // FIX 2: an {audible:true} query reports the stubbed audible tabs (playing
      // video); any other query reports the focused tab. This lets the multi-tab
      // scenarios drive the concurrent focused+audible set.
      query: (q) => {
        calls.query.push(q);
        if (q && q.audible === true) return Promise.resolve(st.audibleTabs || []);
        return Promise.resolve([currentTab]);
      },
      onActivated: { addListener: (fn) => listeners.onActivated.push(fn) },
      onUpdated: { addListener: (fn) => listeners.onUpdated.push(fn) },
      // FIX 2: a tab that closes (tabs.onRemoved) ends its segment.
      onRemoved: { addListener: (fn) => listeners.onRemoved.push(fn) },
      // One-shot fallback DOM read (finding 4): resolves with st.executeScriptResult
      // when set, rejects otherwise. MUTABLE (st.executeScriptResult) so retry tests
      // can flip the result after the deadline read failed. Recorded so tests can
      // assert how many times it fired.
      executeScript: (tabId, opts) => {
        calls.executeScript.push({ tabId, opts });
        if (st.executeScriptResult === undefined) return Promise.reject(new Error("executeScript unavailable"));
        return Promise.resolve(st.executeScriptResult);
      },
    },
    // Content-script channel messages: fireMessage(channel, tabId, url) delivers a
    // {type:"yt-channel", channel, url} message from the page (sender.tab.id = tabId).
    // Omit `url` to exercise the openSeq fallback guard path (finding 6).
    runtime: {
      onMessage: { addListener: (fn) => listeners.onMessage.push(fn) },
    },
    alarms: {
      create: (name, opts) => calls.alarms.push({ name, opts }),
      onAlarm: { addListener: (fn) => listeners.onAlarm.push(fn) },
    },
    windows: {
      // Focus-based resume: fireFocusChanged(-1) = browser lost focus (user away),
      // fireFocusChanged(windowId >= 0) = focus regained / moved between windows.
      onFocusChanged: { addListener: (fn) => listeners.onFocusChanged.push(fn) },
      // Startup focus probe: the stubbed browser is focused unless st.focused says
      // otherwise; st.windowId is the window id the probe reports (E7).
      getLastFocused: () => Promise.resolve({ id: st.windowId, focused: st.focused !== false }),
    },
  };

  globalThis.browser = api;
  globalThis.fetch = (url, opts) => {
    calls.fetch.push({ url, opts });
    return Promise.resolve().then(() => responder(url));
  };

  // Wrap in a function scope: top-level let/const in a Script would land in the
  // realm's global lexical environment and collide across scenarios. The inner
  // "use strict" stays in directive position inside the wrapper. `console` is
  // shadowed with a silent stub so the console.debug diagnostics (yt_debug_bg /
  // handoff logging) don't spam the test output.
  vm.runInThisContext(
    `(function (console) {\n${CODE}\n})({ log() {}, warn() {}, debug() {}, error() {} })`,
    { filename: SCRIPT },
  );

  return {
    store,
    sess,
    st,
    calls,
    setTab: (t) => { currentTab = t; },
    // FIX 2: set the audible (playing-video) tabs the stubbed query reports.
    setAudibleTabs: (arr) => { st.audibleTabs = arr || []; },
    fireActivated: (info) => listeners.onActivated.forEach((fn) => fn(info)),
    // REBOOT FIX: a tabs.onUpdated event (URL/title change) for any tab.
    fireUpdated: (tabId, changeInfo) => listeners.onUpdated.forEach((fn) => fn(tabId, changeInfo)),
    // FIX 2: a tab closes (tabs.onRemoved) — fires the removal listener.
    fireRemoved: (tabId) => listeners.onRemoved.forEach((fn) => fn(tabId)),
    // Deliver a content-script channel message from the given tab (sender.tab.id).
    // `url` (optional) rides in the message — the background matches it against the
    // open page (finding 6 guard); omit it to test the openSeq fallback path.
    fireMessage: (channel, tabId, url) => listeners.onMessage.forEach((fn) => fn(
      url == null ? { type: "yt-channel", channel } : { type: "yt-channel", channel, url },
      { tab: { id: tabId } })),
    // Deliver a Tier-2 yt-media playback-transition message from the given tab
    // (sender.tab.id). event ∈ play|pause|ended|loadedmetadata; title = rich video
    // title; url = the page url the transition was read from.
    fireYtMedia: (event, tabId, title, url) => listeners.onMessage.forEach((fn) => fn(
      { type: "yt-media", event, title, url },
      { tab: { id: tabId } })),
    fireAlarm: () => listeners.onAlarm.forEach((fn) => fn({ name: "time-tracker-recheck" })),
    // windowId -1 = browser lost focus; >= 0 = focus regained / window switch.
    fireFocusChanged: (windowId) => listeners.onFocusChanged.forEach((fn) => fn(windowId)),
    // A real storage change updates the value AND notifies listeners.
    fireChanged: (changes) => {
      for (const [k, v] of Object.entries(changes)) store[k] = v.newValue;
      listeners.onChanged.forEach((fn) => fn(changes, "local"));
    },
  };
}

// ---------------------------------------------------------------------------
console.log(`smoke: background.js target modes (brand=${EXPECTED_BRAND})`);

// 1. AGENT DEFAULT — v1 agent URL/shape, no auth header -----------------------
{
  const env = loadBackground();
  await sleep(150); // startup chain seeds the active tab + flushes
  const post = env.calls.fetch.find((c) => (c.opts?.method ?? "GET") === "POST");
  check("agent: alarm created", env.calls.alarms.some((a) => a.name === "time-tracker-recheck"));
  check("agent: posts to v1 agent URL", !!post && post.url === "http://127.0.0.1:5600/api/v1/buckets/aw-watcher-web/events", post?.url);
  const body = post ? JSON.parse(post.opts.body) : null;
  check("agent: body is {events:[...]} only", !!body && Array.isArray(body.events) && body.device === undefined);
  const ev = body?.events?.[0];
  check(
    "agent: event shape {timestamp_ms,duration_ms,data}",
    !!ev && typeof ev.timestamp_ms === "number" && typeof ev.duration_ms === "number" && !!ev.data,
  );
  check("agent: data carries url/title/browser", ev?.data?.url === "https://example.com/start" && ev?.data?.browser === EXPECTED_BRAND);
  check("agent: no Authorization header", !post?.opts?.headers?.Authorization);
}

// 2. LIVE SWITCH → SERVER MODE — §5.4 shape + Bearer + /health device alignment
{
  const env = loadBackground({ health: "dev-agent-xyz" });
  await sleep(150);
  env.fireChanged({
    target_mode: { newValue: "server" },
    server_host: { newValue: "my.server.example" },
    server_port: { newValue: 5601 },
    api_key: { newValue: "atk_testkey" },
  });
  await sleep(150); // loadTarget + resolveDeviceId (reads /health once)
  check("server: device_id aligned to the agent's /health id", env.store.device_id === "dev-agent-xyz", String(env.store.device_id));

  env.setTab({ id: 2, url: "https://reddit.com/r/rust", title: "rust" });
  env.fireActivated();
  await sleep(150);
  const posts = env.calls.fetch.filter((c) => (c.opts?.method ?? "GET") === "POST");
  const post = posts[posts.length - 1];
  check("server: posts to /api/v2/ingest on host:port", !!post && post.url === "http://my.server.example:5601/api/v2/ingest", post?.url);
  check("server: Bearer api_key header", post?.opts?.headers?.Authorization === "Bearer atk_testkey");
  const body = post ? JSON.parse(post.opts.body) : null;
  check("server: body is {device, events}", !!body && !!body.device && Array.isArray(body.events));
  check("server: device.id = aligned agent id", body?.device?.id === "dev-agent-xyz");
  check("server: device carries os + tz clock fields", !!body?.device?.os && typeof body?.device?.tz_offset_min === "number" && !!body?.device?.tz_name);
  const ev = body?.events?.[0];
  check("server: events stamped with aw-watcher-web bucket", ev?.bucket === "aw-watcher-web");
  check("server: event keeps {timestamp_ms,duration_ms,data}", !!ev && typeof ev.timestamp_ms === "number" && typeof ev.duration_ms === "number" && !!ev.data);
}

// 3. PAUSE AWARENESS — {paused:true} holds the batch, retry delivers it --------
{
  const env = loadBackground({ health: "dev-agent-xyz" });
  await sleep(150);
  env.fireChanged({ target_mode: { newValue: "server" }, api_key: { newValue: "atk_testkey" } });
  await sleep(150);

  // Server paused → 200 {paused:true}: the batch must be HELD, not lost.
  env.st.paused = true;
  env.setTab({ id: 3, url: "https://paused.example/page", title: "held" });
  env.fireActivated();
  await sleep(200);
  const queued = JSON.parse(env.store.timeTrackerState || '{"queue":[]}').queue || [];
  check("pause: batch retained in storage.local queue while paused", queued.some((e) => e.data?.url === "https://paused.example/page"));

  // Unpause + let the 1 s backoff expire → the alarm retry delivers it.
  env.st.paused = false;
  await sleep(1_200);
  env.fireAlarm();
  await sleep(250);
  const retried = env.calls.fetch.filter((c) => String(c.opts?.body ?? "").includes("paused.example"));
  check("pause: buffered batch delivered after unpause", retried.length >= 1);
}

// 4. EXPLICIT device_id WINS — never overwritten, no /health read -------------
{
  const env = loadBackground({ health: "dev-agent-xyz" });
  await sleep(150);
  env.store.device_id = "manual-device-1"; // user-set (e.g. copied from the agent)
  const healthReadsBefore = env.calls.fetch.filter((c) => String(c.url).endsWith("/health")).length;
  env.fireChanged({ target_mode: { newValue: "server" }, api_key: { newValue: "atk_testkey" } });
  await sleep(150);
  check("override: explicit device_id kept", env.store.device_id === "manual-device-1");
  const healthReadsAfter = env.calls.fetch.filter((c) => String(c.url).endsWith("/health")).length;
  check("override: no /health read when an explicit id exists", healthReadsAfter === healthReadsBefore);

  env.setTab({ id: 4, url: "https://manual.example/page", title: "m" });
  env.fireActivated();
  await sleep(150);
  const posts = env.calls.fetch.filter((c) => (c.opts?.method ?? "GET") === "POST");
  const body = posts.length ? JSON.parse(posts[posts.length - 1].opts.body) : null;
  check("override: device.id = explicit id", body?.device?.id === "manual-device-1");
}

// 5. NO AGENT PRESENT — generated ext-<brand>-<hex> id, persisted -------------
{
  const env = loadBackground({ health: null }); // /health rejects (agent down)
  await sleep(150);
  env.fireChanged({ target_mode: { newValue: "server" }, api_key: { newValue: "atk_testkey" } });
  await sleep(200);
  const id = env.store.device_id || "";
  check("generated: stable ext-<brand>-<hex> id", new RegExp(`^ext-${EXPECTED_BRAND.toLowerCase()}-[0-9a-f]{16}$`).test(id), id);

  env.setTab({ id: 5, url: "https://noagent.example/page", title: "n" });
  env.fireActivated();
  await sleep(150);
  const posts = env.calls.fetch.filter((c) => (c.opts?.method ?? "GET") === "POST");
  const body = posts.length ? JSON.parse(posts[posts.length - 1].opts.body) : null;
  check("generated: device.id = generated id", body?.device?.id === id);

  // Later startup, still no agent → the SAME persisted id is kept (stable).
  const env2 = loadBackground({ health: null });
  await sleep(150);
  env2.store.device_id = id; // persisted from scenario 5
  env2.fireChanged({ target_mode: { newValue: "server" }, api_key: { newValue: "atk_testkey" } });
  await sleep(200);
  check("generated: id stable across restarts while agent absent", env2.store.device_id === id, String(env2.store.device_id));
}

// 6. `mode` ALIAS — a bare `mode:"server"` key also switches target mode -------
{
  const env = loadBackground({ health: "dev-agent-xyz" });
  await sleep(150);
  env.fireChanged({ mode: { newValue: "server" }, api_key: { newValue: "atk_alias" } });
  await sleep(150);
  env.setTab({ id: 6, url: "https://alias.example/page", title: "a" });
  env.fireActivated();
  await sleep(150);
  const posts = env.calls.fetch.filter((c) => (c.opts?.method ?? "GET") === "POST");
  const post = posts[posts.length - 1];
  check("alias: bare `mode` key switches to server target", !!post && post.url === "http://127.0.0.1:5600/api/v2/ingest", post?.url);
  check("alias: Bearer key applied", post?.opts?.headers?.Authorization === "Bearer atk_alias");
}

// 7. YOUTUBE /watch CHANNEL VIA CONTENT SCRIPT — detail attached, fallback + lightness
{
  // All events ever POSTed by this environment, flattened.
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);

  // a) Content script sends a channel → data.detail + detail_kind ride on the open
  //    event, and the page produces EXACTLY ONE event (merge-on-ingest stays clean).
  const env = loadBackground();
  await sleep(150);
  env.setTab({ id: 7, url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ", title: "vid" });
  env.fireActivated();
  await sleep(250); // first event is HELD (pendingDetail) until detail arrives
  check("yt: first event held while detail pending (no URL-only row yet)",
    allEvents(env).filter((e) => String(e.data?.url || "").includes("youtube.com/watch")).length === 0,
    JSON.stringify(allEvents(env).map((e) => e.data)));
  env.fireMessage("LTT", 7);
  await sleep(250);
  const yt = allEvents(env).filter((e) => String(e.data?.url || "").includes("youtube.com/watch"));
  check("yt: exactly one event for the watch page (no duplicate rows)", yt.length === 1, `got ${yt.length}`);
  check("yt: event carries data.detail + detail_kind=channel",
    yt[0]?.data?.detail === "LTT" && yt[0]?.data?.detail_kind === "channel", JSON.stringify(yt[0]?.data));

  // b) No channel message arrives → URL-only fallback after the hold deadline, still
  //    exactly one event (the row lands even when the content script finds nothing).
  const env2 = loadBackground();
  await sleep(150);
  env2.setTab({ id: 8, url: "https://www.youtube.com/watch?v=abc", title: "v2" });
  env2.fireActivated();
  await sleep(2_900); // hold deadline (DETAIL_EXTRACT_TIMEOUT_MS = 2.5 s) releases URL-only
  const yt2 = allEvents(env2).filter((e) => String(e.data?.url || "").includes("watch?v=abc"));
  check("yt: no channel message falls back to URL-only after the deadline",
    yt2.length === 1 && yt2[0]?.data?.detail === undefined && yt2[0]?.data?.detail_kind === undefined,
    JSON.stringify(yt2.map((e) => e.data)));

  // c) LIGHT: reddit/x/twitch parse from the URL → no detail hold, no message needed.
  const env3 = loadBackground();
  await sleep(150);
  env3.setTab({ id: 9, url: "https://reddit.com/r/rust", title: "rust" });
  env3.fireActivated();
  await sleep(200);
  const rd = allEvents(env3).filter((e) => String(e.data?.url || "").includes("reddit.com"));
  check("yt: URL-parsed site emits immediately (no detail hold)", rd.length === 1 && rd[0]?.data?.detail === undefined,
    JSON.stringify(rd.map((e) => e.data)));

  // d) A channel message for a NON-watch page is ignored (only /watch carries a channel).
  const env4 = loadBackground();
  await sleep(150);
  env4.setTab({ id: 11, url: "https://www.youtube.com/@LTT", title: "LTT" });
  env4.fireActivated();
  await sleep(200);
  env4.fireMessage("LTT", 11);
  await sleep(200);
  const ch = allEvents(env4).filter((e) => String(e.data?.url || "").includes("@LTT"));
  check("yt: channel message on a non-watch page is ignored",
    ch.length === 1 && ch[0]?.data?.detail === undefined, JSON.stringify(ch.map((e) => e.data)));

  // e) A SECOND channel message for the same page does not duplicate or overwrite.
  const env5 = loadBackground();
  await sleep(150);
  env5.setTab({ id: 12, url: "https://www.youtube.com/watch?v=dup", title: "v" });
  env5.fireActivated();
  await sleep(250);
  env5.fireMessage("First", 12);
  await sleep(200);
  env5.fireMessage("Second", 12);
  await sleep(200);
  const dup = allEvents(env5).filter((e) => String(e.data?.url || "").includes("watch?v=dup"));
  check("yt: second channel message ignored (first clean value wins, one row)",
    dup.length === 1 && dup[0]?.data?.detail === "First", JSON.stringify(dup.map((e) => e.data)));

  // f) The REAL content script vs fake DOM variants — exercises the candidate tier order
  //    and the name-cleaning (no "@", no site name, no UC… ID leakage, no generic
  //    tab labels like "Videos"). extractChannel is driven through a stubbed
  //    document (querySelector + querySelectorAll; a selector may map to an
  //    ARRAY of anchors to exercise iteration); it returns "" when nothing
  //    usable is found.

  // Run the content script against a fake DOM + fake location; return extractChannel's
  // result by reading the message the script would send (cleaned channel name).
  // `opts.ytInitialData` seeds window.ytInitialData (the PRIMARY source); `opts.docTitle`
  // seeds document.title (used by the stale-owner re-render gate).
  const runContent = (selectors, href = "https://www.youtube.com/watch?v=x", opts = {}) => {
    let sent = null;
    const listOf = (sel) => {
      const v = selectors[sel];
      if (!v) return [];
      return Array.isArray(v) ? v : [v];
    };
    const ctx = {
      globalThis: {},
      location: { href },
      URL, // host global the vm context doesn't inherit (real browsers have it)
      document: {
        documentElement: {},
        title: opts.docTitle || "",
        querySelector: (sel) => listOf(sel)[0] || null,
        querySelectorAll: (sel) => listOf(sel),
      },
      window: {
        addEventListener: () => {},
        history: { pushState: () => {}, replaceState: () => {} },
        ytInitialData: opts.ytInitialData,
      },
      MutationObserver: class { constructor(cb) { this.cb = cb; } observe() {} disconnect() {} },
      setTimeout: () => 0, // suppress the delayed re-checks
      setInterval: () => 0, // suppress the href poll
      clearTimeout: () => {},
      console: { log() {}, warn() {}, debug() {}, error() {} },
    };
    ctx.globalThis.browser = { runtime: { sendMessage: (msg) => { sent = msg; } } };
    vm.runInNewContext(CS_CODE, ctx);
    return sent && sent.type === "yt-channel" ? sent.channel : null;
  };

  // Tier 1: owner-area anchors — VISIBLE NAME text wins over the href handle.
  const r1 = runContent({ "ytd-watch-metadata a[href*=\"/@\"]": el("https://www.youtube.com/@LTT", "LTT") });
  check("yt script: owner-area anchor TEXT → channel name", r1 === "LTT", JSON.stringify(r1));
  const r1b = runContent({ "#owner a[href*=\"/@\"]": el("/@vlogbrothers", "vlogbrothers") });
  check("yt script: #owner anchor TEXT → channel name", r1b === "vlogbrothers", JSON.stringify(r1b));

  // Tier 2: legacy /channel/ link WITHIN the owner area — NAME text only; the UC… id
  // in the href is never used. (FIX 1: owner-scoped — a document-wide /channel/ scan
  // would also match sidebar/related links, so it is no longer a source.)
  const r2 = runContent({ "#owner a[href*=\"/channel/\"]": el("/channel/UCX6OQ3DkcsbYNE6H8uQVVA", "Legacy Name") });
  check("yt script: owner /channel/ anchor TEXT → name (not the UC… id)", r2 === "Legacy Name", JSON.stringify(r2));
  const r2b = runContent({ "#owner a[href*=\"/channel/\"]": el("/channel/UCX6OQ3DkcsbYNE6H8uQVVA", "") });
  check("yt script: owner /channel/ with empty text → no ID leakage (null)", r2b === null, JSON.stringify(r2b));

  // Tier 3: owner-area @ anchor — leading "@" stripped from the text.
  const r3 = runContent({ "#channel-name a": el("/@SomeChannel", "@Some Channel") });
  check("yt script: owner @ anchor TEXT with leading @ → stripped name", r3 === "Some Channel", JSON.stringify(r3));

  // Tiers 4/5: dedicated channel-name elements.
  const r4 = runContent({ "#channel-name": el(null, "  Display Name  ") });
  check("yt script: #channel-name text (trimmed)", r4 === "Display Name", JSON.stringify(r4));
  const r4b = runContent({ "ytd-channel-name": el(null, "vlogbrothers") });
  check("yt script: ytd-channel-name text fallback", r4b === "vlogbrothers", JSON.stringify(r4b));
  const r4c = runContent({ "#owner-channel-name": el(null, "vlogbrothers") });
  check("yt script: #owner-channel-name text fallback", r4c === "vlogbrothers", JSON.stringify(r4c));

  // Rejections: the site name and legacy IDs are never accepted as the channel.
  const r5 = runContent({ "ytd-channel-name": el(null, " YouTube ") });
  check("yt script: 'YouTube' text rejected → null (URL-only fallback)", r5 === null, JSON.stringify(r5));
  const r6 = runContent({ "ytd-channel-name": el(null, "UCX6OQ3DkcsbYNE6H8uQVVA") });
  check("yt script: UC… ID text rejected → null (no ID leakage)", r6 === null, JSON.stringify(r6));
  // ID text on an owner @ anchor → the href handle is used instead; the ID never leaks.
  const r6b = runContent({ "#owner a[href*=\"/@\"]": el("/@x", "UCX6OQ3DkcsbYNE6H8uQVVA") });
  check("yt script: ID text + owner @ href → handle fallback, never the ID",
    r6b === "x" && !/^UC/.test(String(r6b)), JSON.stringify(r6b));

  // Tier 6 last resort: href @handle from an OWNER-scoped anchor when no visible text
  // exists anywhere. (FIX 1: a document-wide a[href*="/@"] is no longer a source —
  // that scan matched sidebar/related/live-chat anchors and caused the wrong channel.)
  const r7 = runContent({ "#owner a[href*=\"/@\"]": el("/@vlogbrothers", "") });
  check("yt script: empty-text owner @ anchor → href handle fallback (no '@')", r7 === "vlogbrothers", JSON.stringify(r7));

  // Empty DOM → null.
  const r8 = runContent({});
  check("yt script: empty DOM → null (URL-only fallback)", r8 === null, JSON.stringify(r8));

  // Real-DOM regressions (selector tiers probed LIVE on youtube.com /watch,
  // 2026-12-16): the old tiers returned "" for the owner anchor (first match is
  // the EMPTY avatar) and then "Videos" (first /channel/ link is the tab link on
  // @handle-style channels) → the dashboard showed "YouTube — Videos".
  const r9 = runContent({ "ytd-channel-name a[href*=\"/@\"]": [el("/@jawed", ""), el("/@jawed", "jawed")] });
  check("yt script: avatar-first anchors → iterate to the name", r9 === "jawed", JSON.stringify(r9));
  const r10 = runContent({ "#owner a[href*=\"/channel/\"]": [el("/channel/UCx/videos", "Videos"), el("/channel/UCx", "Real Name")] });
  check("yt script: 'Videos' tab link rejected → real owner /channel/ name", r10 === "Real Name", JSON.stringify(r10));
  const r11 = runContent({ "#owner a[href*=\"/@\"]": el("/@rick", "Rick Astley 4.57m subscribers") });
  check("yt script: subscriber-count suffix stripped → 'Rick Astley'", r11 === "Rick Astley", JSON.stringify(r11));
  const r12 = runContent({ "#channel-name": el(null, "jawed jawed") });
  check("yt script: hidden-tooltip doubled phrase collapsed → single name", r12 === "jawed", JSON.stringify(r12));
  const r13 = runContent({ "#owner a[href*=\"/channel/\"]": el("/@analog", "/ @analogshiftofficial") });
  check("yt script: '@'-containing share junk rejected", r13 === null, JSON.stringify(r13));
  const r14 = runContent({
    "ytd-channel-name a[href*=\"/@\"]": el("/@LTT", "Linus Tech Tips"),
    "#owner a[href*=\"/channel/\"]": el("/channel/UCx", "Videos"),
  });
  check("yt script: name-element inner anchor wins over tab-link junk", r14 === "Linus Tech Tips", JSON.stringify(r14));

  // --- ytInitialData PRIMARY (tier 0) — the verified real-page source ----------
  // On /watch the channel name lives at videoSecondaryInfoRenderer.owner.videoOwnerRenderer.title
  // (NO top-level channelMetadataRenderer / videoDetails). It is read straight from the page
  // (no network), so it lands even before the DOM renders. FRESHNESS GATE: ytInitialData is
  // FROZEN on SPA navigation, so it is used only when its currentVideoEndpoint.videoId === the
  // URL's v= param — a stale one must never supply the channel.
  const ytFreshFor = (vid, name, canonical) => ({
    currentVideoEndpoint: { watchEndpoint: { videoId: vid } },
    contents: {
      twoColumnWatchNextResults: {
        results: {
          results: {
            contents: [
              {
                videoSecondaryInfoRenderer: {
                  owner: {
                    videoOwnerRenderer: {
                      title: { runs: [{ text: name }] },
                      navigationEndpoint: {
                        commandMetadata: { webCommandMetadata: { url: canonical } },
                      },
                    },
                  },
                },
              },
            ],
          },
        },
      },
    },
  });

  const y1 = runContent({}, "https://www.youtube.com/watch?v=vid1", { ytInitialData: ytFreshFor("vid1", "Rick Astley", "/@RickAstleyYT") });
  check("yt script: ytInitialData owner title → channel (empty DOM, fresh)", y1 === "Rick Astley", JSON.stringify(y1));

  const y2 = runContent({ "#channel-name a": el("/@other", "DOMName") }, "https://www.youtube.com/watch?v=vid1", { ytInitialData: ytFreshFor("vid1", "True Name", "/@true") });
  check("yt script: ytInitialData title beats DOM anchor name (primary outranks DOM)", y2 === "True Name", JSON.stringify(y2));

  // FRESHNESS GATE: frozen/stale ytInitialData (videoId mismatch) is rejected — with an
  // empty DOM the script stays silent (no stale channel leaks onto the new video).
  const y3 = runContent({}, "https://www.youtube.com/watch?v=NEWVID", { ytInitialData: ytFreshFor("OLDVID", "Stale Channel", "/@stale") });
  check("yt script: stale ytInitialData (videoId mismatch) rejected → null", y3 === null, JSON.stringify(y3));

  // Stale ytInitialData + a rendered DOM name → the DOM tier supplies it (gate falls through).
  const y4 = runContent({ "#channel-name a": el("/@dom", "DOM Name") }, "https://www.youtube.com/watch?v=NEWVID", { ytInitialData: ytFreshFor("OLDVID", "Stale Channel", "/@stale") });
  check("yt script: stale ytInitialData → DOM tier fallback", y4 === "DOM Name", JSON.stringify(y4));

  // Cleaning gate applies to ytInitialData titles too: "YouTube" / UC…-ID rejected.
  const y5 = runContent({}, "https://www.youtube.com/watch?v=vid1", { ytInitialData: ytFreshFor("vid1", "YouTube", "") });
  check("yt script: ytInitialData 'YouTube' title rejected → null", y5 === null, JSON.stringify(y5));
  const y6 = runContent({}, "https://www.youtube.com/watch?v=vid1", { ytInitialData: ytFreshFor("vid1", "UCX6OQ3DkcsbYNE6H8uQVVA", "") });
  check("yt script: ytInitialData UC… ID rejected → null", y6 === null, JSON.stringify(y6));

  // Canonical-handle last resort: title unusable but webCommandMetadata.url handle present.
  const y7 = runContent({}, "https://www.youtube.com/watch?v=vid1", { ytInitialData: ytFreshFor("vid1", "", "/@vlogbrothers") });
  check("yt script: ytInitialData canonical @handle last resort (no '@')", y7 === "vlogbrothers", JSON.stringify(y7));
}

// 8. FOCUS-BASED RESUME — blur closes the row, focus-regain reopens once -----------
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);

  const env = loadBackground(); // agent mode, stubbed browser focused
  await sleep(150); // startup seeds the start tab
  const url = "https://www.youtube.com/watch?v=resume";
  env.setTab({ id: 10, url, title: "vid" });
  env.fireActivated();
  await sleep(2_900); // open + hold deadline releases the first event URL-only (no message)
  const evs = () => allEvents(env).filter((e) => String(e.data?.url || "") === url);

  check("focus: page opens with one event", evs().length === 1, `got ${evs().length}`);

  // Leave to a desktop app: the browser window LOSES focus (windowId -1).
  env.fireFocusChanged(-1);
  await sleep(200);
  const afterBlur = evs();
  check("focus: blur closes the row (same timestamp, exact duration)",
    afterBlur.length === 2 && afterBlur[1].timestamp_ms === afterBlur[0].timestamp_ms && afterBlur[1].duration_ms >= 0,
    JSON.stringify(afterBlur.map((e) => [e.timestamp_ms, e.duration_ms])));

  // While away the 60 s alarm must NOT reopen the row.
  env.fireAlarm();
  await sleep(200);
  check("focus: no reopen while the browser stays unfocused", evs().length === 2, `got ${evs().length}`);

  // Return: focus REGAINED (windowId >= 0) → the page row reopens as a fresh event.
  // The reopen also holds its first event for the detail deadline, so wait it out.
  env.fireFocusChanged(0);
  await sleep(2_900);
  const afterReturn = evs();
  check("focus: focus-regain reopens the row exactly once",
    afterReturn.length === 3 && afterReturn[2].timestamp_ms > afterBlur[1].timestamp_ms,
    `got ${afterReturn.length}`);

  // A duplicate focus event (or a stray onActivated) must not double-open.
  env.fireFocusChanged(0);
  env.fireActivated();
  await sleep(2_900);
  check("focus: no duplicate rows across the excursion", evs().length === 3, `got ${evs().length}`);
}

// 9. yt-channel.js SPA-NAVIGATION RE-REPORT (finding 3) — YouTube navigates videos via
//    History-API pushState (no popstate/hashchange): the script must re-report the NEW
//    video's channel after navigation, once per page URL, and must NOT duplicate.
{
  const urlA = "https://www.youtube.com/watch?v=AAA";
  const urlB = "https://www.youtube.com/watch?v=BBB";
  const urlC = "https://www.youtube.com/watch?v=CCC";
  const domFor = (name) => ({ "ytd-watch-metadata a[href*=\"/@\"]": el("https://www.youtube.com/@x", name) });
  const doms = { [urlA]: domFor("First"), [urlB]: domFor("Second"), [urlC]: domFor("Third") };

  const sent = [];
  let observerCb = null;
  let pollCb = null;
  const ctx = {
    globalThis: {},
    location: { href: urlA },
    document: {
      documentElement: {},
      querySelector: (sel) => (doms[ctx.location.href] || {})[sel] || null,
      querySelectorAll: (sel) => {
        const el = (doms[ctx.location.href] || {})[sel];
        return el ? [el] : [];
      },
    },
    window: {
      addEventListener: () => {},
      history: { pushState: () => {}, replaceState: () => {} },
    },
    MutationObserver: class { constructor(cb) { observerCb = cb; } observe() {} disconnect() {} },
    setTimeout: (cb) => { cb(); return 0; }, // run re-checks / observer throttle immediately
    setInterval: (cb) => { pollCb = cb; return 0; }, // capture the ~2 s href poll
    clearTimeout: () => {},
    console: { log() {}, warn() {}, debug() {}, error() {} },
  };
  ctx.globalThis.browser = { runtime: { sendMessage: (msg) => sent.push(msg) } };
  vm.runInNewContext(CS_CODE, ctx);

  check("nav: initial video reports its channel once (message carries url)",
    sent.length === 1 && sent[0].channel === "First" && sent[0].url === urlA, JSON.stringify(sent));
  await sleep(0); // drain microtasks: the send's .then stamps reportedUrl (E2)

  // pushState navigation: URL changes → reportedUrl reset → the new video re-reports.
  ctx.location.href = urlB;
  ctx.window.history.pushState(null, "", urlB); // wrapped → checkHref detects the change
  observerCb();                                  // SPA DOM swap → report for the new URL
  await sleep(0);
  check("nav: pushState navigation re-reports the new video's channel",
    sent.length === 2 && sent[1].channel === "Second" && sent[1].url === urlB, JSON.stringify(sent));

  // Same URL again → no duplicate report (reportedUrl blocks re-sends per exact URL).
  observerCb();
  await sleep(0);
  check("nav: no duplicate report for the same page URL", sent.length === 2, JSON.stringify(sent));

  // Safety-net poll: a navigation that bypasses the wrapper is caught by the href poll.
  ctx.location.href = urlC;
  pollCb(); // ~2 s poll detects the href change → onNavigate resets reportedUrl
  observerCb();
  await sleep(0);
  check("nav: href-poll safety net re-reports when pushState is bypassed",
    sent.length === 3 && sent[2].channel === "Third" && sent[2].url === urlC, JSON.stringify(sent));
}

// 9b. STALE-OWNER GUARD (verified on a REAL cross-channel SPA click: Rick Astley →
//     Michael Jackson video). After the URL changes YouTube keeps showing the OLD video's
//     owner area for ~0.6–0.9 s and window.ytInitialData stays FROZEN (same object ref,
//     stale videoId). The script must NOT stamp the stale owner onto the new URL, and must
//     re-report once the page re-renders (document.title / owner name change).
{
  const urlA = "https://www.youtube.com/watch?v=AAA";
  const urlB = "https://www.youtube.com/watch?v=BBB";

  // Frozen ytInitialData: fresh for A (videoId AAA); the SAME object persists for B (stale).
  const ytFrozen = {
    currentVideoEndpoint: { watchEndpoint: { videoId: "AAA" } },
    contents: {
      twoColumnWatchNextResults: {
        results: {
          results: {
            contents: [
              {
                videoSecondaryInfoRenderer: {
                  owner: {
                    videoOwnerRenderer: {
                      title: { runs: [{ text: "First" }] },
                      navigationEndpoint: {
                        commandMetadata: { webCommandMetadata: { url: "/@first" } },
                      },
                    },
                  },
                },
              },
            ],
          },
        },
      },
    },
  };

  // Per-phase DOM + title. "staleB" = DOM/title still show video A (pre-render window).
  let phase = "A";
  const phases = {
    A:      { owner: el("/@first", "First"),   title: "First vid - YouTube" },
    staleB: { owner: el("/@first", "First"),   title: "First vid - YouTube" },
    B:      { owner: el("/@second", "Second"), title: "Second vid - YouTube" },
  };

  const sent = [];
  let observerCb = null;
  const ctx = {
    globalThis: {},
    location: { href: urlA },
    URL, // host global the vm context doesn't inherit (real browsers have it)
    document: {
      documentElement: {},
      get title() { return phases[phase].title; },
      querySelector: (sel) => (sel === "#channel-name a" ? phases[phase].owner : null),
      querySelectorAll: (sel) => (sel === "#channel-name a" ? [phases[phase].owner] : []),
    },
    window: {
      addEventListener: () => {},
      history: { pushState: () => {}, replaceState: () => {} },
      ytInitialData: ytFrozen,
    },
    MutationObserver: class { constructor(cb) { observerCb = cb; } observe() {} disconnect() {} },
    setTimeout: (cb) => { cb(); return 0; }, // run re-checks / observer throttle immediately
    setInterval: () => 0,
    clearTimeout: () => {},
    console: { log() {}, warn() {}, debug() {}, error() {} },
  };
  ctx.globalThis.browser = { runtime: { sendMessage: (msg) => sent.push(msg) } };
  vm.runInNewContext(CS_CODE, ctx);

  // Initial load: ytInitialData is FRESH for A → the PRIMARY source reports "First".
  check("stale-owner: initial video reports the ytInitialData channel",
    sent.length === 1 && sent[0].channel === "First" && sent[0].url === urlA, JSON.stringify(sent));
  await sleep(0); // drain: reportedUrl=urlA, lastChannel="First", lastReportedTitle="First vid - YouTube"

  // pushState to B while the DOM/title STILL show A (stale) — the stale owner must NOT be sent.
  phase = "staleB";
  ctx.location.href = urlB;
  ctx.window.history.pushState(null, "", urlB); // wrapper → checkHref → onNavigate (snapshot title)
  await sleep(0);
  check("stale-owner: stale DOM after URL change is NOT stamped (no send)",
    sent.length === 1, JSON.stringify(sent));

  // Page re-renders for B (owner + title change) → observer tick → re-report "Second".
  phase = "B";
  observerCb();
  await sleep(0);
  check("stale-owner: re-render re-reports the NEW video's channel",
    sent.length === 2 && sent[1].channel === "Second" && sent[1].url === urlB, JSON.stringify(sent));

  // Same URL again → no duplicate (reportedUrl blocks re-sends per exact URL).
  observerCb();
  await sleep(0);
  check("stale-owner: no duplicate report for the same URL", sent.length === 2, JSON.stringify(sent));
}

// 10. DETAIL-MESSAGE GUARDS (finding 6) — a late message from an older video must not
//     stamp the wrong channel onto a newer page.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);

  // a) URL guard: a message carrying an OLDER video's url is ignored on the newer page.
  const env = loadBackground();
  await sleep(150);
  const urlA = "https://www.youtube.com/watch?v=staleA";
  const urlB = "https://www.youtube.com/watch?v=newB";
  env.setTab({ id: 40, url: urlA, title: "a" });
  env.fireActivated();
  await sleep(250);
  env.fireMessage("ChannelA", 40, urlA);
  await sleep(200);
  const evA = allEvents(env).filter((e) => e.data?.url === urlA);
  check("guard: matching-url message stamps detail on its own page",
    evA.length >= 1 && evA.some((e) => e.data.detail === "ChannelA"), JSON.stringify(evA.map((e) => e.data)));

  // Navigate to video B, then a LATE message from video A arrives → ignored (url mismatch).
  env.setTab({ id: 40, url: urlB, title: "b" });
  env.fireActivated();
  await sleep(250);
  env.fireMessage("LateFromOldPage", 40, urlA);
  await sleep(200);
  check("guard: late older-url message ignored (new page stays held, unstamped)",
    allEvents(env).filter((e) => e.data?.url === urlB).length === 0,
    JSON.stringify(allEvents(env).map((e) => e.data)));
  await sleep(2_900); // hold deadline: fallback read fails (no stub) → URL-only release
  const evB = allEvents(env).filter((e) => e.data?.url === urlB);
  check("guard: new page stays URL-only (no wrong channel stamped)",
    evB.length === 1 && !evB[0].data.detail, JSON.stringify(evB.map((e) => e.data)));

  // b) openSeq guard: a URL-LESS message received against the older open is skipped once
  //    a newer page opens (receipt-time seq no longer matches at attach time).
  const env2 = loadBackground();
  await sleep(150);
  const urlC = "https://www.youtube.com/watch?v=seqC";
  const urlD = "https://www.youtube.com/watch?v=seqD";
  env2.setTab({ id: 41, url: urlC, title: "c" });
  env2.fireActivated();
  await sleep(250);
  env2.setTab({ id: 41, url: urlD, title: "d" });
  env2.fireActivated();              // queues handleActiveTab (C -> D) — runs as a microtask
  env2.fireMessage("NoUrlLate", 41);  // state is STILL C: receipt-time seq = C's openSeq
  await sleep(400);
  check("guard: url-less late message skipped (openSeq mismatch)",
    allEvents(env2).filter((e) => e.data?.url === urlD).length === 0,
    JSON.stringify(allEvents(env2).map((e) => e.data)));
  await sleep(2_900);
  const evD = allEvents(env2).filter((e) => e.data?.url === urlD);
  check("guard: newer page URL-only (stale url-less message didn't stamp)",
    evD.length === 1 && !evD[0].data.detail, JSON.stringify(evD.map((e) => e.data)));
}

// 11. RE-OPEN DETAIL RECOVERY (finding 4) — one-shot tabs.executeScript fallback read at
//     the hold deadline recovers detail when no content-script message arrived.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);

  // a) No message arrives; at release the fallback read stamps detail (array shape —
  //    Chrome answers one result per frame).
  const env = loadBackground({ executeScriptResult: ["FallbackChannel"] });
  await sleep(150);
  env.setTab({ id: 50, url: "https://www.youtube.com/watch?v=fb", title: "fb" });
  env.fireActivated();
  await sleep(250);
  check("fallback: detail still held while pending (no message yet)",
    allEvents(env).filter((e) => String(e.data?.url || "").includes("watch?v=fb")).length === 0,
    JSON.stringify(allEvents(env).map((e) => e.data)));
  await sleep(2_900); // release deadline: fallback read runs, then the event lands
  const ev = allEvents(env).filter((e) => String(e.data?.url || "").includes("watch?v=fb"));
  check("fallback: release-time executeScript read stamps detail",
    ev.length === 1 && ev[0].data.detail === "FallbackChannel" && ev[0].data.detail_kind === "channel",
    JSON.stringify(ev.map((e) => e.data)));
  check("fallback: executeScript called exactly once (one-shot)", env.calls.executeScript.length === 1);

  // b) Bare-value shape (Firefox may answer a bare value) — handled.
  const env2 = loadBackground({ executeScriptResult: "BareFallback" });
  await sleep(150);
  env2.setTab({ id: 51, url: "https://www.youtube.com/watch?v=fb2", title: "fb2" });
  env2.fireActivated();
  await sleep(2_900);
  const ev2 = allEvents(env2).filter((e) => String(e.data?.url || "").includes("watch?v=fb2"));
  check("fallback: bare-value result shape handled",
    ev2.length === 1 && ev2[0].data.detail === "BareFallback", JSON.stringify(ev2.map((e) => e.data)));

  // c) Non-detail sites never trigger the fallback read.
  const env3 = loadBackground({ executeScriptResult: ["X"] });
  await sleep(150);
  env3.setTab({ id: 52, url: "https://example.com/page", title: "e" });
  env3.fireActivated();
  await sleep(300);
  check("fallback: no executeScript for non-detail sites", env3.calls.executeScript.length === 0);

  // d) Fallback failure (rejects) → still releases URL-only (the row lands regardless).
  const env4 = loadBackground({ executeScriptResult: undefined });
  await sleep(150);
  env4.setTab({ id: 53, url: "https://www.youtube.com/watch?v=fb3", title: "fb3" });
  env4.fireActivated();
  await sleep(2_900);
  const ev4 = allEvents(env4).filter((e) => String(e.data?.url || "").includes("watch?v=fb3"));
  check("fallback: failed read still releases URL-only",
    ev4.length === 1 && !ev4[0].data.detail, JSON.stringify(ev4.map((e) => e.data)));

  // e) The embedded fallback-read code itself: candidate tiers + cleaning, exercised
  //    against fake DOMs. The template literal is extracted from background.js source
  //    and EVALUATED (its escapes resolve), then the emitted code is run per fake DOM.
  const m = /const YT_FALLBACK_READ_CODE = (`[\s\S]*?`);/.exec(CODE);
  check("fallback: YT_FALLBACK_READ_CODE constant present in source", !!m);
  let fallbackCode = null;
  if (m) {
    try {
      fallbackCode = vm.runInNewContext("(" + m[1] + ")");
    } catch (err) {
      fallbackCode = null;
    }
  }
  check("fallback: template literal evaluates to code", typeof fallbackCode === "string" && fallbackCode.length > 0);
  if (typeof fallbackCode === "string") {
    const runFallback = (selectors, opts = {}) => {
      const listOf = (sel) => {
        const v = selectors[sel];
        if (!v) return [];
        return Array.isArray(v) ? v : [v];
      };
      const ctx = {
        document: {
          querySelector: (sel) => listOf(sel)[0] || null,
          querySelectorAll: (sel) => listOf(sel),
        },
        window: { ytInitialData: opts.ytInitialData },
        location: { href: opts.href || "https://www.youtube.com/watch?v=x" },
        URL, // host global the vm context doesn't inherit (real browsers have it)
      };
      try {
        return vm.runInNewContext(fallbackCode, ctx);
      } catch (err) {
        return null;
      }
    };
    check("fallback code: owner-anchor TEXT → name",
      runFallback({ "ytd-watch-metadata a[href*=\"/@\"]": el("https://www.youtube.com/@LTT", "LTT") }) === "LTT");
    check("fallback code: 'YouTube' rejected → ''",
      runFallback({ "ytd-channel-name": el(null, " YouTube ") }) === "");
    check("fallback code: UC… ID rejected → ''",
      runFallback({ "ytd-channel-name": el(null, "UCX6OQ3DkcsbYNE6H8uQVVA") }) === "");
    check("fallback code: empty DOM → ''", runFallback({}) === "");
    // Real-DOM mirror checks (same tiers as yt-channel.js, probed live 2026-12-16):
    check("fallback code: avatar-first anchors → iterate to the name",
      runFallback({ "ytd-channel-name a[href*=\"/@\"]": [el("/@jawed", ""), el("/@jawed", "jawed")] }) === "jawed");
    check("fallback code: 'Videos' tab link rejected → real owner /channel/ name",
      runFallback({ "#owner a[href*=\"/channel/\"]": [el("/channel/UCx/videos", "Videos"), el("/channel/UCx", "Real Name")] }) === "Real Name");
    check("fallback code: subscriber suffix stripped",
      runFallback({ "#owner a[href*=\"/@\"]": el("/@rick", "Rick Astley 4.57m subscribers") }) === "Rick Astley");
    check("fallback code: doubled phrase collapsed",
      runFallback({ "#channel-name": el(null, "jawed jawed") }) === "jawed");

    // ytInitialData PRIMARY mirrored in the fallback read (freshness-gated), same as
    // yt-channel.js tier 0. The fallback runs at the 2.5 s hold deadline, where the DOM
    // is rendered even after an SPA navigation — but the ytInitialData tier still helps
    // on slow renders and must reject a FROZEN (stale) ytInitialData.
    const fbYt = (vid, name, canonical) => ({
      currentVideoEndpoint: { watchEndpoint: { videoId: vid } },
      contents: {
        twoColumnWatchNextResults: {
          results: {
            results: {
              contents: [
                {
                  videoSecondaryInfoRenderer: {
                    owner: {
                      videoOwnerRenderer: {
                        title: { runs: [{ text: name }] },
                        navigationEndpoint: {
                          commandMetadata: { webCommandMetadata: { url: canonical } },
                        },
                      },
                    },
                  },
                },
              ],
            },
          },
        },
      },
    });
    check("fallback code: ytInitialData owner title (fresh) → name",
      runFallback({}, { ytInitialData: fbYt("vid1", "Rick Astley", "/@rick"), href: "https://www.youtube.com/watch?v=vid1" }) === "Rick Astley");
    check("fallback code: stale ytInitialData (videoId mismatch) + empty DOM → ''",
      runFallback({}, { ytInitialData: fbYt("OLD", "Stale", "/@s"), href: "https://www.youtube.com/watch?v=NEW" }) === "");
    check("fallback code: stale ytInitialData + DOM name → DOM name (gate falls through)",
      runFallback({ "#channel-name a": el("/@dom", "DOM Name") }, { ytInitialData: fbYt("OLD", "Stale", "/@s"), href: "https://www.youtube.com/watch?v=NEW" }) === "DOM Name");
    check("fallback code: ytInitialData canonical handle last resort",
      runFallback({}, { ytInitialData: fbYt("vid1", "", "/@vlogbrothers"), href: "https://www.youtube.com/watch?v=vid1" }) === "vlogbrothers");
  }
}

// 12. DEVICE-ID RE-CHECK (finding 10) — generated ids re-align when the agent appears
//     later (pump-failure hook + periodic alarm re-check); explicit ids untouched.
{
  // a) Pump-failure hook: agent down at switch (generated id persisted); agent comes up;
  //    a failed ingest POST triggers the re-check → id aligns + persists.
  const env = loadBackground({ health: null });
  await sleep(150);
  env.fireChanged({ target_mode: { newValue: "server" }, api_key: { newValue: "atk_testkey" } });
  await sleep(200);
  const id1 = env.store.device_id || "";
  check("recheck: generated id while the agent is down",
    new RegExp(`^ext-${EXPECTED_BRAND.toLowerCase()}-`).test(id1), id1);

  env.st.health = "dev-agent-later"; // agent comes up
  env.st.ingestFail = true;          // ingest POST fails → pump-failure hook
  env.setTab({ id: 60, url: "https://example.com/x", title: "x" });
  env.fireActivated();
  await sleep(250);
  check("recheck: pump-failure re-check aligns id to the agent's /health",
    env.store.device_id === "dev-agent-later", String(env.store.device_id));

  // b) Periodic alarm hook: fresh env, agent down at switch, agent appears; the 60 s
  //    alarm's rate-limited re-check aligns it (the first alarm passes — the startup
  //    resolve isn't a rate-limited check).
  const env2 = loadBackground({ health: null });
  await sleep(150);
  env2.fireChanged({ target_mode: { newValue: "server" }, api_key: { newValue: "atk_testkey" } });
  await sleep(200);
  env2.st.health = "dev-agent-periodic";
  env2.fireAlarm();
  await sleep(250);
  check("recheck: periodic alarm re-check aligns id when the agent appears",
    env2.store.device_id === "dev-agent-periodic", String(env2.store.device_id));

  // c) Explicit device_id is never re-checked / overwritten.
  const env3 = loadBackground({ health: null });
  await sleep(150);
  env3.store.device_id = "manual-device-9";
  env3.fireChanged({ target_mode: { newValue: "server" }, api_key: { newValue: "atk_testkey" } });
  await sleep(150);
  env3.st.health = "dev-agent-x";
  env3.fireAlarm();
  await sleep(250);
  check("recheck: explicit device_id untouched by re-checks",
    env3.store.device_id === "manual-device-9", String(env3.store.device_id));
}

// 13. E1 — device_disabled:true HOLDS the queue (parity with the agent relay) ----------
{
  const env = loadBackground({ health: null }); // generated-id path; /health rejects (agent down)
  await sleep(150);
  env.fireChanged({ target_mode: { newValue: "server" }, api_key: { newValue: "atk_testkey" } });
  await sleep(200);
  const healthReads = env.calls.fetch.filter((c) => String(c.url).endsWith("/health")).length;

  env.st.deviceDisabled = true;
  env.setTab({ id: 70, url: "https://disabled.example/page", title: "d" });
  env.fireActivated();
  await sleep(250);
  const queued = JSON.parse(env.store.timeTrackerState || '{"queue":[]}').queue || [];
  check("device_disabled(E1): batch HELD in the buffer (rows not dropped)",
    queued.some((e) => e.data?.url === "https://disabled.example/page"),
    JSON.stringify(queued.map((e) => e.data?.url)));
  // E6: a disabled-device hold is NOT a pump failure — no forced device-id re-align.
  const healthReadsAfter = env.calls.fetch.filter((c) => String(c.url).endsWith("/health")).length;
  check("device_disabled(E1/E6): hold does not force a device-id re-align",
    healthReadsAfter === healthReads, `health reads ${healthReadsAfter} vs ${healthReads}`);

  // Re-enable → backoff expires → the 60 s alarm retry delivers the held batch.
  env.st.deviceDisabled = false;
  await sleep(1_200);
  env.fireAlarm();
  await sleep(250);
  const delivered = env.calls.fetch.filter((c) => String(c.opts?.body ?? "").includes("disabled.example"));
  check("device_disabled(E1): held batch delivered after re-enable", delivered.length >= 1);
}

// 14. E3 — heartbeat never emits a negative duration (now < startMs → skip) ------------
{
  const env = loadBackground();
  // Clock-skew / stale persisted state: the open page's start is IN THE FUTURE and the
  // heartbeat gate (lastSentAt 60 s ago) is due — the emit must be SKIPPED, not POSTed.
  env.store.timeTrackerState = JSON.stringify({
    state: { tabId: 1, url: "https://example.com/start", title: "Start", startMs: Date.now() + 60_000, lastSentAt: Date.now() - 60_000, detail: null, detailKind: null, pendingDetail: false, openSeq: 1 },
    queue: [],
  });
  await sleep(200);
  const posts = env.calls.fetch.filter((c) => (c.opts?.method ?? "GET") === "POST");
  const negative = posts.filter((c) => {
    try { return (JSON.parse(c.opts.body).events || []).some((e) => e.duration_ms < 0); } catch { return false; }
  });
  check("heartbeat(E3): no POST when now < startMs (skip, not a negative-duration 400 loop)",
    posts.length === 0 && negative.length === 0, `posts=${posts.length} negative=${negative.length}`);
}

// 15. DETAIL-MESSAGE GUARD (finding 6, RELAXED) — E4 staleness + rehydrated acceptance
//     + genuine cross-page rejection boundaries ------------------------------------------------
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const holeUrl = "https://www.youtube.com/watch?v=hole";
  const persisted = JSON.stringify({
    state: { tabId: 1, url: holeUrl, title: "v", startMs: Date.now() - 60_000, lastSentAt: Date.now() - 60_000, detail: null, detailKind: null, pendingDetail: false },
    queue: [],
  });

  // a) E4 PRESERVED: a url-less message received when NO state existed (seqAtReceipt
  //    === null — the message predates any open page) stays stale even after state is
  //    rehydrated by attach time → never stamps.
  const env = loadBackground({ initialTab: { id: 1, url: holeUrl, title: "v" } });
  env.store.timeTrackerState = persisted; // rehydrated by loadState (no openSeq field)
  env.fireMessage("NoUrlPreState", 1);    // fired BEFORE startup → state == null at receipt
  await sleep(300);
  const evs = allEvents(env).filter((e) => e.data?.url === holeUrl);
  check("guard(E4): url-less message with NO state at receipt stays stale — no detail stamped",
    evs.length > 0 && evs.every((e) => !e.data.detail), JSON.stringify(evs.map((e) => e.data)));

  // b) REHYDRATED-STATE ACCEPTANCE: the same persisted state (no openSeq — older-version
  //    persistence) + a url-less message received AFTER startup → the seq check can't
  //    run → the message (from the tracked tab's page) is ACCEPTED and stamps detail,
  //    re-emitting the SAME timestamp (late-detail merge lands).
  const env2 = loadBackground({ initialTab: { id: 1, url: holeUrl, title: "v" } });
  env2.store.timeTrackerState = persisted;
  await sleep(150); // startup: same page; the due heartbeat emits a URL-only row (baseline)
  env2.fireMessage("RehydratedChannel", 1); // seqAtReceipt = undefined (no openSeq) → accepted
  await sleep(200);
  const evs2 = allEvents(env2).filter((e) => e.data?.url === holeUrl);
  check("guard: url-less message on a rehydrated state (no openSeq) is ACCEPTED — detail stamped",
    evs2.some((e) => e.data.detail === "RehydratedChannel" && e.data.detail_kind === "channel"),
    JSON.stringify(evs2.map((e) => e.data)));
  check("guard: acceptance re-emits the SAME timestamp (merge-safe late detail)",
    evs2.length >= 2 && evs2[evs2.length - 1].timestamp_ms === evs2[0].timestamp_ms,
    JSON.stringify(evs2.map((e) => [e.timestamp_ms, e.data.detail])));

  // c) RELAXED-guard boundaries on url-bearing messages:
  //    - different HOST → genuinely stale → rejected (new page stays held/unstamped);
  //    - same host/path with url churn (&t= playback marker) → NOT stale → accepted
  //      (the old exact-search guard would have dropped this legitimate message).
  const urlW = "https://www.youtube.com/watch?v=churn";
  const env3 = loadBackground();
  await sleep(150);
  env3.setTab({ id: 42, url: urlW, title: "w" });
  env3.fireActivated();
  await sleep(250);
  env3.fireMessage("OtherHost", 42, "https://vimeo.com/watch?v=churn"); // different host
  await sleep(200);
  check("guard: different-host message rejected (genuine cross-page staleness)",
    allEvents(env3).filter((e) => e.data?.url === urlW).length === 0,
    JSON.stringify(allEvents(env3).map((e) => e.data)));
  env3.fireMessage("ChurnOk", 42, `${urlW}&t=12`); // url churn, same video id
  await sleep(200);
  const evW = allEvents(env3).filter((e) => e.data?.url === urlW);
  check("guard: url-churn message on the SAME video is ACCEPTED (not dropped)",
    evW.length === 1 && evW[0].data.detail === "ChurnOk", JSON.stringify(evW.map((e) => e.data)));
}

// 16. E5 — worker restart with a persisted detail-hold FORCES the first emit ------------
{
  const env = loadBackground(); // default tab example.com/start
  // Persisted state mid detail-hold with a FRESH lastSentAt: without the forced emit
  // the 30 s heartbeat gate would leave the first event unemitted after the restart.
  env.store.timeTrackerState = JSON.stringify({
    state: { tabId: 1, url: "https://example.com/start", title: "Start", startMs: Date.now() - 5_000, lastSentAt: Date.now() - 5_000, detail: null, detailKind: null, pendingDetail: true, openSeq: 1 },
    queue: [],
  });
  await sleep(200);
  const posts = env.calls.fetch.filter((c) => (c.opts?.method ?? "GET") === "POST");
  const evs = posts.flatMap((c) => { try { return JSON.parse(c.opts.body).events || []; } catch { return []; } })
    .filter((e) => e.data?.url === "https://example.com/start");
  check("restart(E5): pendingDetail cleared + first event emitted immediately (force, not heartbeat-gated)",
    evs.length >= 1 && evs.every((e) => e.duration_ms >= 0), JSON.stringify(evs.map((e) => [e.timestamp_ms, e.duration_ms])));
}

// 17. E7 — windowId-driven FOCUSED-tab queries once a window id is known -----------------
// FIX 2: syncTabs now issues TWO queries per pass — an audible query (window-agnostic,
// playing video can be in any window) and a focused-tab query (windowId-driven). The E7
// guarantee is about the FOCUSED query, so we filter for it (q.active === true).
{
  const env = loadBackground({ windowId: 3 });
  await sleep(150);
  const focusedQs = () => env.calls.query.filter((q) => q && q.active === true);
  const q1 = focusedQs()[0];
  check("query(E7): startup probe records the window id; first FOCUSED query is windowId-driven",
    !!q1 && q1.windowId === 3 && q1.currentWindow === undefined, JSON.stringify(q1));
  check("query(E7): an audible query is issued each pass (FIX 2 concurrent tracking)",
    env.calls.query.some((q) => q && q.audible === true), JSON.stringify(env.calls.query));
  env.fireFocusChanged(7); // focus regained to another browser window
  await sleep(150);
  const fq2 = focusedQs();
  const q2 = fq2[fq2.length - 1];
  check("query(E7): focus-regain retargets focused queries to the new windowId",
    !!q2 && q2.windowId === 7, JSON.stringify(q2));
  env.fireActivated({ tabId: 1, windowId: 9 }); // activation names its own window
  await sleep(150);
  const fq3 = focusedQs();
  const q3 = fq3[fq3.length - 1];
  check("query(E7): tab activation records its windowId → later focused queries target it",
    !!q3 && q3.windowId === 9, JSON.stringify(q3));
}

// 18. INTERMITTENT-LOSS RETRY — heartbeat/alarm fallback read attaches detail when the
//     content-script message path fails (MV3 worker races / rehydrated state / guard
//     drop): the hold-deadline read fails → URL-only release; a later alarm pass retries
//     the one-shot executeScript read → detail attached + re-emit SAME timestamp (the
//     agent/server late-detail merge lands); retries STOP once obtained (detailObtained).
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const url = "https://www.youtube.com/watch?v=retry";
  const env = loadBackground({ executeScriptResult: undefined }); // deadline read FAILS
  await sleep(150);
  env.setTab({ id: 80, url, title: "v" });
  env.fireActivated();
  await sleep(2_900); // hold released URL-only (deadline read failed — message path lost)
  const evs = allEvents(env).filter((e) => e.data?.url === url);
  check("retry: URL-only row lands when the deadline read fails",
    evs.length === 1 && !evs[0].data.detail, JSON.stringify(evs.map((e) => e.data)));
  check("retry: deadline read fired exactly once", env.calls.executeScript.length === 1);

  env.st.executeScriptResult = "RetryChannel"; // the read now succeeds
  env.fireAlarm();                             // 60 s alarm pass retries the read
  await sleep(300);
  const evs2 = allEvents(env).filter((e) => e.data?.url === url);
  check("retry: alarm-pass read attaches detail with the SAME timestamp (merge lands)",
    evs2.length === 2 && evs2[1].data.detail === "RetryChannel" && evs2[1].data.detail_kind === "channel"
      && evs2[1].timestamp_ms === evs[0].timestamp_ms,
    JSON.stringify(evs2.map((e) => [e.timestamp_ms, e.data.detail])));
  check("retry: read retried on the alarm pass", env.calls.executeScript.length === 2);

  // detailObtained: a further alarm pass must NOT read again (retries stopped for the page).
  env.fireAlarm();
  await sleep(300);
  check("retry: retries stop once detail obtained (detailObtained)",
    env.calls.executeScript.length === 2, `executeScript calls ${env.calls.executeScript.length}`);
}

// 19. yt-channel.js INTERVAL RE-SEND + yt_debug + yt_channel HANDOFF (Librewolf
//     attach robustness): on a /watch page the script schedules re-checks at
//     ~1 s/3 s/8 s (a lost first message still attaches later), dedupes per URL,
//     logs every extraction via console.debug, stores {url, channel, error, ts}
//     in `yt_debug` AND the message-independent handoff {url, channel,
//     detail_kind, ts} in `yt_channel` — even when runtime.sendMessage FAILS.
{
  const url = "https://www.youtube.com/watch?v=dbg";
  const dom = { '#owner a[href*="/@"]': el("/@scishow", "SciShow") };
  const mkCtx = (href, send, selDom) => {
    const timers = [];
    const debugLogs = [];
    const store = {};
    const sent = [];
    const ctx = {
      globalThis: {},
      location: { href },
      URL, // host global the vm context doesn't inherit (real browsers have it)
      document: {
        documentElement: {},
        querySelector: (sel) => (selDom ? selDom[sel] : null) || null,
        querySelectorAll: (sel) => {
          const v = selDom ? selDom[sel] : null;
          if (!v) return [];
          return Array.isArray(v) ? v : [v];
        },
      },
      window: {
        addEventListener: () => {},
        history: { pushState: () => {}, replaceState: () => {} },
      },
      MutationObserver: class { constructor(cb) { this.cb = cb; } observe() {} disconnect() {} },
      setTimeout: (cb, ms) => { timers.push({ cb, ms }); return timers.length; }, // record, don't run
      setInterval: () => 0,
      clearTimeout: () => {},
      console: { debug: (...a) => debugLogs.push(a), log() {}, warn() {}, error() {} },
    };
    ctx.globalThis.browser = {
      runtime: {
        sendMessage: (msg) => {
          sent.push(msg);
          return send(msg);
        },
      },
      storage: { local: { set: (o) => { Object.assign(store, o); return Promise.resolve(); } } },
    };
    vm.runInNewContext(CS_CODE, ctx);
    return { timers, debugLogs, store, sent };
  };

  // a) Normal send: document_idle report + ~1 s/3 s/8 s re-checks on /watch.
  const a = mkCtx(url, () => Promise.resolve(), dom);
  check("interval: document_idle send carries the channel",
    a.sent.length === 1 && a.sent[0].channel === "SciShow" && a.sent[0].url === url, JSON.stringify(a.sent));
  check("interval: /watch re-checks scheduled at ~1s/3s/8s",
    [1000, 3000, 8000].every((ms) => a.timers.some((t) => t.ms === ms)), JSON.stringify(a.timers.map((t) => t.ms)));
  await sleep(0); // drain: reportedUrl stamped, yt_debug written

  check("debug: yt_debug stores {url, channel, ts}",
    !!a.store.yt_debug && a.store.yt_debug.url === url && a.store.yt_debug.channel === "SciShow"
      && typeof a.store.yt_debug.ts === "number", JSON.stringify(a.store.yt_debug));
  check("debug: handoff yt_channel stores {url, channel, detail_kind, ts}",
    !!a.store.yt_channel && a.store.yt_channel.url === url && a.store.yt_channel.channel === "SciShow"
      && a.store.yt_channel.detail_kind === "channel" && typeof a.store.yt_channel.ts === "number",
    JSON.stringify(a.store.yt_channel));
  check("debug: extraction result logged to console.debug",
    a.debugLogs.some((args) => args[1] && args[1].channel === "SciShow"), JSON.stringify(a.debugLogs));

  // b) Per-URL dedupe: firing the 8 s re-check for the SAME url must NOT re-send.
  const t8 = a.timers.find((t) => t.ms === 8000);
  t8.cb();
  await sleep(0);
  check("interval: per-URL dedupe — 8s re-check does not spam (sent stays 1)",
    a.sent.length === 1, JSON.stringify(a.sent));

  // c) MESSAGE-INDEPENDENT: sendMessage FAILS → the handoff is STILL written and
  //    yt_debug records the error (Librewolf diagnosis).
  const c = mkCtx(url, () => Promise.reject(new Error("bg down")), dom);
  await sleep(0);
  check("handoff: yt_channel written even when sendMessage fails",
    !!c.store.yt_channel && c.store.yt_channel.channel === "SciShow" && c.store.yt_channel.detail_kind === "channel",
    JSON.stringify(c.store.yt_channel));
  check("debug: failed send recorded in yt_debug.error",
    !!c.store.yt_debug && typeof c.store.yt_debug.error === "string" && c.store.yt_debug.error.includes("bg down"),
    JSON.stringify(c.store.yt_debug));

  // d) Empty extraction: yt_debug records channel "" (what the page produced);
  //    no handoff (nothing usable to hand off).
  const d = mkCtx(url, () => Promise.resolve(), {});
  await sleep(0);
  check("debug: empty extraction stores channel '' (diagnosable)",
    !!d.store.yt_debug && d.store.yt_debug.channel === "" && d.store.yt_debug.url === url,
    JSON.stringify(d.store.yt_debug));
  check("debug: empty extraction writes NO handoff", !d.store.yt_channel, JSON.stringify(d.store.yt_channel));

  // e) Non-/watch page: no 1 s/3 s/8 s re-checks scheduled.
  const e = mkCtx("https://www.youtube.com/", () => Promise.resolve(), {});
  check("interval: non-/watch page schedules no 1s/3s/8s re-checks",
    !e.timers.some((t) => t.ms === 1000 || t.ms === 3000 || t.ms === 8000),
    JSON.stringify(e.timers.map((t) => t.ms)));
}

// 20. BACKGROUND yt_debug_bg + ~10 s FALLBACK RETRY: the fallback read's last
//     result + error are stored for popup diagnostics, and the DEDICATED ~10 s
//     retry timer (not the 30 s heartbeat pass) attaches detail once the read
//     starts succeeding — no alarm fired.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const url = "https://www.youtube.com/watch?v=bgdbg";
  const env = loadBackground({ executeScriptResult: undefined }); // reads FAIL
  await sleep(150);
  env.setTab({ id: 90, url, title: "v" });
  env.fireActivated();
  await sleep(2_900); // hold released URL-only; the deadline read recorded a failure
  check("bgdebug: yt_debug_bg records the failed deadline read",
    !!env.store.yt_debug_bg && env.store.yt_debug_bg.url === url && env.store.yt_debug_bg.channel === null
      && typeof env.store.yt_debug_bg.error === "string" && typeof env.store.yt_debug_bg.ts === "number",
    JSON.stringify(env.store.yt_debug_bg));

  env.st.executeScriptResult = "SciShow"; // the read now succeeds
  await sleep(10_600); // the ~10 s retry timer fires (no alarm fired here)
  const evs = allEvents(env).filter((e) => e.data?.url === url);
  check("bgretry: detail attaches within ~10 s (faster than the 30 s heartbeat pass)",
    evs.length === 2 && evs[1].data.detail === "SciShow" && evs[1].data.detail_kind === "channel"
      && evs[1].timestamp_ms === evs[0].timestamp_ms,
    JSON.stringify(evs.map((e) => [e.timestamp_ms, e.data.detail])));
  check("bgdebug: yt_debug_bg records the successful read",
    env.store.yt_debug_bg.channel === "SciShow" && !env.store.yt_debug_bg.error,
    JSON.stringify(env.store.yt_debug_bg));
  check("bgretry: executeScript fired once at the deadline + once on the ~10 s pass",
    env.calls.executeScript.length === 2, `executeScript calls ${env.calls.executeScript.length}`);
}

// 21. STORAGE-HANDOFF ATTACH (message-independent) — `yt_channel` is read at
//     openPage and on the ~10 s pass; detail attaches when its url matches the
//     open page (host+path+v=) even when the message path is stubbed to fail
//     (no message ever arrives); a url-MISMATCH handoff is ignored.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const url = "https://www.youtube.com/watch?v=handoff";

  // a) Handoff present at OPEN → attaches at open time without any message.
  const env = loadBackground({ executeScriptResult: undefined });
  env.store.yt_channel = { url, channel: "SciShow", detail_kind: "channel", ts: Date.now() };
  await sleep(150);
  env.setTab({ id: 91, url, title: "v" });
  env.fireActivated();
  await sleep(250);
  const evs = allEvents(env).filter((e) => e.data?.url === url);
  check("handoff: attach at open time without any message (detail on the first event)",
    evs.length === 1 && evs[0].data.detail === "SciShow" && evs[0].data.detail_kind === "channel",
    JSON.stringify(evs.map((e) => e.data)));

  // b) Message path dead + deadline read fails → URL-only; the handoff written
  //    afterwards attaches on the ~10 s pass (no alarm fired), SAME timestamp.
  const env2 = loadBackground({ executeScriptResult: undefined });
  await sleep(150);
  env2.setTab({ id: 92, url, title: "v" });
  env2.fireActivated();
  await sleep(2_900); // hold released URL-only (no handoff, no message, read fails)
  const first = allEvents(env2).filter((e) => e.data?.url === url);
  check("handoff: URL-only row lands when every path is dead",
    first.length === 1 && !first[0].data.detail, JSON.stringify(first.map((e) => e.data)));
  env2.store.yt_channel = { url, channel: "SciShow", detail_kind: "channel", ts: Date.now() };
  await sleep(10_600); // the ~10 s pass reads the handoff
  const evs2 = allEvents(env2).filter((e) => e.data?.url === url);
  check("handoff: ~10 s pass attaches the handoff detail with the SAME timestamp (merge lands)",
    evs2.length === 2 && evs2[1].data.detail === "SciShow" && evs2[1].timestamp_ms === evs2[0].timestamp_ms,
    JSON.stringify(evs2.map((e) => [e.timestamp_ms, e.data.detail])));

  // c) URL-MISMATCH handoff (different video id) is IGNORED — page stays URL-only.
  const env3 = loadBackground({ executeScriptResult: undefined });
  env3.store.yt_channel = {
    url: "https://www.youtube.com/watch?v=OTHER",
    channel: "Wrong Channel", detail_kind: "channel", ts: Date.now(),
  };
  await sleep(150);
  env3.setTab({ id: 93, url, title: "v" });
  env3.fireActivated();
  await sleep(2_900); // open-time handoff rejected (v= mismatch) + deadline read fails
  const evs3 = allEvents(env3).filter((e) => e.data?.url === url);
  check("handoff: url-mismatch storage handoff ignored (no wrong channel stamped)",
    evs3.length === 1 && !evs3[0].data.detail, JSON.stringify(evs3.map((e) => e.data)));
}

// 22. CONCURRENT MULTI-TAB TRACKING (FIX 2) — the user watches a YouTube video in one
//     tab AND scrolls Twitter/Reddit in another: BOTH must be counted (summed per day
//     by the agent/server), not just the focused tab. The tracked set = focused tab +
//     every AUDIBLE tab (playing video). Each concurrently-active tab emits its OWN
//     open/close segment (own url/title/detail/browser). A tab that loses focus but
//     STAYS AUDIBLE keeps its segment open; losing BOTH closes it; audible discovery
//     happens on sync passes (activation / alarm) via tabs.query({audible:true}) — no
//     polling storms; a closed tab (tabs.onRemoved) closes its segment; per-tab YouTube
//     detail attaches on an UNFOCUSED audible tab.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  // Web-segment events only: media playback sessions (data.platform) now ride the
  // same data.url, so filter them out — this scenario asserts the WEB segments.
  // (Media-session assertions live in the dedicated media scenarios below.)
  const evsFor = (env, url) => allEvents(env).filter((e) => e.data?.url === url && e.data.platform === undefined);

  const TW = { id: 100, url: "https://x.com/user", title: "Twitter" };          // focused
  const AUDIO = { id: 101, url: "https://example.com/stream", title: "Audio" }; // audible, unfocused

  const env = loadBackground();
  await sleep(150); // startup seeds the default tab
  env.setTab(TW);
  env.setAudibleTabs([AUDIO]);
  env.fireActivated();
  await sleep(300);

  // a) BOTH concurrently-active tabs emit: the focused tab AND the audible tab.
  check("multi: focused tab opens its own segment",
    evsFor(env, TW.url).length === 1, JSON.stringify(evsFor(env, TW.url).map((e) => e.data)));
  check("multi: audible (unfocused) tab opens its own segment — BOTH counted (summed per day)",
    evsFor(env, AUDIO.url).length === 1, JSON.stringify(evsFor(env, AUDIO.url).map((e) => e.data)));

  // b) A duplicate activation must not double-open either tab.
  env.fireActivated();
  await sleep(300);
  check("multi: no duplicate opens across a duplicate activation",
    evsFor(env, TW.url).length === 1 && evsFor(env, AUDIO.url).length === 1,
    JSON.stringify([evsFor(env, TW.url).length, evsFor(env, AUDIO.url).length]));

  // c) Focus moves to a third tab: the audible tab KEEPS its segment open (loses focus
  //    but stays audible); the previously-focused (non-audible) tab closes.
  const TW2 = { id: 102, url: "https://reddit.com/r/test", title: "Reddit" };
  env.setTab(TW2);
  env.fireActivated();
  await sleep(300);
  check("multi: tab that loses focus but STAYS AUDIBLE keeps its segment open",
    evsFor(env, AUDIO.url).length === 1, JSON.stringify(evsFor(env, AUDIO.url).map((e) => [e.timestamp_ms, e.duration_ms])));
  check("multi: new focused tab opens; old non-audible focused tab closes",
    evsFor(env, TW2.url).length === 1 && evsFor(env, TW.url).length === 2,
    JSON.stringify([evsFor(env, TW2.url).length, evsFor(env, TW.url).length]));
  const twEvs = evsFor(env, TW.url);
  check("multi: closing tab emits its close event with the SAME timestamp (merge-safe)",
    twEvs.length === 2 && twEvs[1].timestamp_ms === twEvs[0].timestamp_ms,
    JSON.stringify(twEvs.map((e) => [e.timestamp_ms, e.duration_ms])));

  // d) The audible tab goes silent (and is unfocused) → its segment closes.
  env.setAudibleTabs([]);
  env.fireAlarm();
  await sleep(300);
  const audioEvs = evsFor(env, AUDIO.url);
  check("multi: tab losing BOTH focus and audio closes its segment",
    audioEvs.length === 2 && audioEvs[1].timestamp_ms === audioEvs[0].timestamp_ms,
    JSON.stringify(audioEvs.map((e) => [e.timestamp_ms, e.duration_ms])));

  // e) A background tab STARTS playing → discovered by the audible query on the alarm
  //    pass (event-driven discovery; no polling storm).
  const PLAY = { id: 103, url: "https://music.example/live", title: "Playing" };
  env.setAudibleTabs([PLAY]);
  env.fireAlarm();
  await sleep(300);
  check("multi: background tab that starts playing is discovered + opened (alarm pass)",
    evsFor(env, PLAY.url).length === 1, JSON.stringify(evsFor(env, PLAY.url).map((e) => e.data)));

  // f) A tab CLOSES (tabs.onRemoved) → its segment closes with its exact duration.
  env.fireRemoved(PLAY.id);
  await sleep(300);
  const playEvs = evsFor(env, PLAY.url);
  check("multi: closed tab closes its segment (tabs.onRemoved)",
    playEvs.length === 2 && playEvs[1].timestamp_ms === playEvs[0].timestamp_ms,
    JSON.stringify(playEvs.map((e) => [e.timestamp_ms, e.duration_ms])));

  // g) Per-tab YouTube detail on an UNFOCUSED audible tab: the background tab's own
  //    segment carries its own channel detail; the focused tab tracks independently.
  const YT = { id: 104, url: "https://www.youtube.com/watch?v=multi", title: "yt" };
  env.setAudibleTabs([YT]);
  env.fireAlarm();
  await sleep(300); // opens; first event HELD for detail (pendingDetail)
  check("multi: background YouTube tab's first event is held for detail",
    evsFor(env, YT.url).length === 0, JSON.stringify(evsFor(env, YT.url).map((e) => e.data)));
  env.fireMessage("xQc", YT.id, YT.url);
  await sleep(250);
  const ytEvs = evsFor(env, YT.url);
  check("multi: per-tab detail attaches on the UNFOCUSED audible tab (own segment)",
    ytEvs.length === 1 && ytEvs[0].data.detail === "xQc" && ytEvs[0].data.detail_kind === "channel",
    JSON.stringify(ytEvs.map((e) => e.data)));
  check("multi: focused tab keeps its own independent segment alongside the audible one",
    evsFor(env, TW2.url).length >= 1, JSON.stringify(evsFor(env, TW2.url).map((e) => e.data)));
}

// 23. OWNER-CHANNEL ONLY (FIX 1 — wrong-channel bug): the channel is the VIDEO'S OWN
//     OWNER (ytInitialData videoSecondaryInfoRenderer owner, freshness-gated, or the
//     owner-scoped DOM tiers). Sidebar / related-card / live-chat anchors are NEVER a
//     source — document-wide a[href*="/@"] / a[href*="/channel/"] scans are removed, so
//     a page with only sidebar anchors stays URL-only instead of stamping e.g.
//     "Remcosoys Perspective" onto an xQc video; live streams report the video owner.
{
  // Self-contained owner-vs-sidebar probe (same shape as scenario 7's runContent):
  // run the REAL yt-channel.js against a fake DOM + fake location; the reported channel
  // is read from the message the script would send (null = nothing reported).
  const runOwner = (selectors, href = "https://www.youtube.com/watch?v=x", opts = {}) => {
    let sent = null;
    const listOf = (sel) => {
      const v = selectors[sel];
      if (!v) return [];
      return Array.isArray(v) ? v : [v];
    };
    const ctx = {
      globalThis: {},
      location: { href },
      URL,
      document: {
        documentElement: {},
        title: opts.docTitle || "",
        querySelector: (sel) => listOf(sel)[0] || null,
        querySelectorAll: (sel) => listOf(sel),
      },
      window: {
        addEventListener: () => {},
        history: { pushState: () => {}, replaceState: () => {} },
        ytInitialData: opts.ytInitialData,
      },
      MutationObserver: class { constructor(cb) { this.cb = cb; } observe() {} disconnect() {} },
      setTimeout: () => 0,
      setInterval: () => 0,
      clearTimeout: () => {},
      console: { log() {}, warn() {}, debug() {}, error() {} },
    };
    ctx.globalThis.browser = { runtime: { sendMessage: (msg) => { sent = msg; } } };
    vm.runInNewContext(CS_CODE, ctx);
    return sent && sent.type === "yt-channel" ? sent.channel : null;
  };
  const ytFreshFor = (vid, name, canonical) => ({
    currentVideoEndpoint: { watchEndpoint: { videoId: vid } },
    contents: {
      twoColumnWatchNextResults: {
        results: {
          results: {
            contents: [
              {
                videoSecondaryInfoRenderer: {
                  owner: {
                    videoOwnerRenderer: {
                      title: { runs: [{ text: name }] },
                      navigationEndpoint: {
                        commandMetadata: { webCommandMetadata: { url: canonical } },
                      },
                    },
                  },
                },
              },
            ],
          },
        },
      },
    },
  });

  const watch = "https://www.youtube.com/watch?v=xqclive";

  // a) The wrong-channel bug regression: a page whose ONLY channel anchor is a
  //    sidebar/related @ anchor (no owner area) must NOT report that sidebar channel.
  const s1 = runOwner({ "a[href*=\"/@\"]": el("/@RemcosoysPerspective", "Remcosoys Perspective") }, watch);
  check("owner: sidebar/related @ anchor alone → NO channel (URL-only, not the sidebar)",
    s1 === null, JSON.stringify(s1));

  // b) A live-chat user anchor is never a source either.
  const s2 = runOwner({ "yt-live-chat-renderer a[href*=\"/@\"]": el("/@chatter", "Chatter") }, watch);
  check("owner: live-chat anchor alone → NO channel (URL-only, not the chatter)",
    s2 === null, JSON.stringify(s2));

  // c) A related-card /channel/ anchor alone is never a source.
  const s3 = runOwner({ "ytd-compact-video-renderer a[href*=\"/channel/\"]": el("/channel/UCsidebar", "Sidebar Channel") }, watch);
  check("owner: related-card /channel/ anchor alone → NO channel (URL-only)",
    s3 === null, JSON.stringify(s3));

  // d) Owner area PRESENT alongside sidebar anchors → the OWNER wins (xQc, not sidebar).
  const s4 = runOwner({
    "ytd-video-owner-renderer a[href*=\"/@\"]": el("/@xQc", "xQc"),
    "a[href*=\"/@\"]": el("/@RemcosoysPerspective", "Remcosoys Perspective"),
  }, watch);
  check("owner: owner anchor beats sidebar anchor → xQc (the video's owner)",
    s4 === "xQc", JSON.stringify(s4));

  // e) Fresh ytInitialData owner beats sidebar DOM anchors (primary is owner-only).
  const s5 = runOwner(
    { "a[href*=\"/@\"]": el("/@RemcosoysPerspective", "Remcosoys Perspective") },
    watch,
    { ytInitialData: ytFreshFor("xqclive", "xQc", "/@xQc") },
  );
  check("owner: fresh ytInitialData owner beats sidebar DOM anchor → xQc",
    s5 === "xQc", JSON.stringify(s5));

  // f) Stale ytInitialData + sidebar anchor → NO channel (no stale/sidebar leak).
  const s6 = runOwner(
    { "a[href*=\"/@\"]": el("/@RemcosoysPerspective", "Remcosoys Perspective") },
    "https://www.youtube.com/watch?v=NEWVID",
    { ytInitialData: ytFreshFor("OLDVID", "Stale Channel", "/@stale") },
  );
  check("owner: stale ytInitialData + sidebar anchor → NO channel (no leak)",
    s6 === null, JSON.stringify(s6));

  // g) LIVE stream: the video owner is reported (ytInitialData owner), chat/sidebar
  //    anchors ignored — for LIVE use the video owner, not the streamer's sidebar.
  const s7 = runOwner(
    {
      "ytd-video-owner-renderer a[href*=\"/@\"]": el("/@xQc", "xQc"),
      "yt-live-chat-renderer a[href*=\"/@\"]": el("/@chatter", "Chatter"),
      "a[href*=\"/@\"]": el("/@RemcosoysPerspective", "Remcosoys Perspective"),
    },
    "https://www.youtube.com/watch?v=livestream",
    { ytInitialData: ytFreshFor("livestream", "xQc", "/@xQc") },
  );
  check("owner: LIVE stream reports the video owner (xQc), never chat/sidebar",
    s7 === "xQc", JSON.stringify(s7));

  // h) Live stream with NO ytInitialData but an owner-scoped DOM anchor → owner reported.
  const s8 = runOwner(
    {
      "ytd-video-owner-renderer a[href*=\"/@\"]": el("/@lofigirl", "Lofi Girl"),
      "yt-live-chat-renderer a[href*=\"/@\"]": el("/@chatter", "Chatter"),
    },
    "https://www.youtube.com/watch?v=jfKfPfyJRdk",
  );
  check("owner: LIVE stream owner-scoped DOM anchor → owner (no ytInitialData needed)",
    s8 === "Lofi Girl", JSON.stringify(s8));
}

// 24. REBOOT FIX — browser restart with persisted previous-session state
// (storage.session cleared): the pre-restart segment closes CAPPED at
// last-alive + tail (never a reboot-spanning duration the agent would merge
// into the old row) and a FRESH segment opens at the current time — even when
// the session-restored tab has the SAME tab id + url as the persisted state
// (the reported "stuck on the last page I viewed before the reboot" bug).
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const t0 = Date.now();
  const OLD_URL = "https://old.example/pre-reboot-page";
  const env = loadBackground({ sessionMarker: false }); // browser restart: session storage wiped
  // Seeded synchronously — the startup chain's storage reads run as microtasks
  // after this assignment (same pattern as scenarios 14/15/16).
  env.store.timeTrackerState = JSON.stringify({
    states: { 1: { tabId: 1, url: OLD_URL, title: "Pre reboot", startMs: t0 - 3_600_000, lastSentAt: t0 - 3_600_000, detail: null, detailKind: null, pendingDetail: false, openSeq: 7 } },
    queue: [],
  });
  env.setTab({ id: 1, url: OLD_URL, title: "Pre reboot" }); // session restore: same tab id + url
  await sleep(400);
  const evs = allEvents(env).filter((e) => e.data?.url === OLD_URL);
  check("reboot: no event claims a duration spanning the reboot gap (> STALE_GAP)",
    evs.length > 0 && evs.every((e) => e.duration_ms <= 120_000),
    JSON.stringify(evs.map((e) => [e.timestamp_ms - t0, e.duration_ms])));
  check("reboot: the pre-restart segment closes capped at last-alive + 60 s tail",
    evs.some((e) => e.timestamp_ms <= t0 - 3_500_000 && e.duration_ms <= 62_000),
    JSON.stringify(evs.map((e) => [e.timestamp_ms - t0, e.duration_ms])));
  check("reboot: a FRESH segment opens at the current time (actual current page state)",
    evs.some((e) => e.timestamp_ms >= t0 - 5_000 && e.duration_ms === 0),
    JSON.stringify(evs.map((e) => [e.timestamp_ms - t0, e.duration_ms])));
}

// 25. REBOOT FIX — tabs.onUpdated has NO tracked-tab guard: a navigation on a
// tab with no open state (new-tab page after a restart; or a tab that
// navigated through an untrackable page and back) is picked up promptly via
// the debounced sync pass — no 60 s alarm needed.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const NEW_URL = "https://news.example/article";

  // a) After a browser restart: the focused tab sits on an untrackable page
  //    (no open state); the user navigates to an http page.
  const env = loadBackground({ sessionMarker: false });
  env.store.timeTrackerState = JSON.stringify({ states: {}, queue: [] });
  env.setTab({ id: 1, url: "chrome://newtab", title: "New Tab" });
  await sleep(300);
  env.setTab({ id: 1, url: NEW_URL, title: "Article" });
  env.fireUpdated(1, { url: NEW_URL, status: "complete", title: "Article" });
  await sleep(1_200); // 500 ms debounce + sync pass — NO alarm fired
  check("reboot: navigation on an untracked tab is picked up promptly (no alarm needed)",
    allEvents(env).some((e) => e.data?.url === NEW_URL),
    JSON.stringify(allEvents(env).map((e) => e.data?.url)));

  // b) Same session, alive worker: the focused tab navigates through an
  //    untrackable page (its segment closes) and BACK — the return navigation
  //    is still tracked promptly.
  const env2 = loadBackground({ sessionMarker: true });
  await sleep(300); // startup opens the default tab
  env2.setTab({ id: 1, url: "chrome://settings", title: "Settings" });
  env2.fireAlarm(); // sync: tab no longer trackable → segment closes
  await sleep(300);
  env2.setTab({ id: 1, url: NEW_URL, title: "Article" });
  env2.fireUpdated(1, { url: NEW_URL, status: "complete", title: "Article" });
  await sleep(1_200); // NO alarm after the return navigation
  check("reboot: navigating back from an untrackable page is tracked promptly (alive worker)",
    allEvents(env2).some((e) => e.data?.url === NEW_URL),
    JSON.stringify(allEvents(env2).map((e) => e.data?.url)));
}

// 26. REBOOT FIX regression guard — a WORKER restart inside the SAME browser
// session (boot marker intact) CONTINUES the segment (growing heartbeat, old
// start): no close+reopen churn for the common Chromium worker-kill case.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const t0 = Date.now();
  const URL = "https://example.com/continued";
  const env = loadBackground({ sessionMarker: true }); // same browser session
  env.store.timeTrackerState = JSON.stringify({
    states: { 1: { tabId: 1, url: URL, title: "C", startMs: t0 - 100_000, lastSentAt: t0 - 40_000, detail: null, detailKind: null, pendingDetail: false, openSeq: 3 } },
    queue: [],
  });
  env.setTab({ id: 1, url: URL, title: "C" });
  await sleep(400);
  const evs = allEvents(env).filter((e) => e.data?.url === URL);
  check("reboot guard: same-session worker restart CONTINUES the segment (old start, growing duration)",
    evs.some((e) => e.timestamp_ms === t0 - 100_000 && e.duration_ms >= 100_000),
    JSON.stringify(evs.map((e) => [e.timestamp_ms - t0, e.duration_ms])));
  check("reboot guard: same-session worker restart does NOT close+reopen the segment",
    !evs.some((e) => e.timestamp_ms >= t0 - 5_000),
    JSON.stringify(evs.map((e) => [e.timestamp_ms - t0, e.duration_ms])));
}

// 27. REBOOT FIX with the agent DOWN at startup: no reboot-spanning event
// enters the buffer; the replay after the agent returns keeps ORIGINAL
// timestamps (historical events, not re-stamped at replay time).
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const t0 = Date.now();
  const staleTs = t0 - 3_600_000;
  const OLD_URL = "https://old.example/pre-reboot-page";
  const env = loadBackground({ sessionMarker: false, ingestFail: true }); // agent down at startup
  env.store.timeTrackerState = JSON.stringify({
    states: { 1: { tabId: 1, url: OLD_URL, title: "Pre reboot", startMs: staleTs, lastSentAt: staleTs, detail: null, detailKind: null, pendingDetail: false, openSeq: 7 } },
    queue: [{ timestamp_ms: staleTs, duration_ms: 30_000, data: { url: OLD_URL, title: "Pre reboot", browser: "Test" } }],
  });
  env.setTab({ id: 1, url: OLD_URL, title: "Pre reboot" });
  await sleep(400); // agent down: everything buffers
  const queued = JSON.parse(env.store.timeTrackerState || '{"queue":[]}').queue || [];
  check("reboot offline: no reboot-spanning event enters the buffer",
    queued.every((e) => e.duration_ms <= 120_000),
    JSON.stringify(queued.map((e) => [e.timestamp_ms - t0, e.duration_ms])));
  env.st.ingestFail = false; // agent comes back
  await sleep(1_200); // backoff expires
  env.fireAlarm();
  await sleep(400);
  const replayed = allEvents(env);
  check("reboot offline: replay keeps ORIGINAL timestamps",
    replayed.some((e) => e.timestamp_ms === staleTs),
    JSON.stringify(replayed.map((e) => [e.timestamp_ms - t0, e.duration_ms])));
  check("reboot offline: replay contains no reboot-spanning event",
    replayed.every((e) => e.duration_ms <= 120_000),
    JSON.stringify(replayed.map((e) => [e.timestamp_ms - t0, e.duration_ms])));
}

// ---------------------------------------------------------------------------
// MEDIA PLAYBACK TRACKING (aw-watcher-media) — scenarios 28-34
// ---------------------------------------------------------------------------

// 28. TIER 1 AUDIBLE DISCOVERY opens a media session (aw-watcher-media) and flags
//     the media tab's web row with data.media:true. Full pinned data shape.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const mediaEvs = (env) => allEvents(env).filter((e) => e.data?.platform !== undefined);
  const webEvs = (env) => allEvents(env).filter((e) => e.data?.platform === undefined);

  const SPOT = { id: 200, url: "https://open.spotify.com/track/xyz", title: "My Song" };
  const env = loadBackground();
  await sleep(150); // startup seeds the default tab
  env.setTab(SPOT);            // focused tab IS the media tab
  env.setAudibleTabs([SPOT]);  // ...and it's audible (playing)
  env.fireActivated();
  await sleep(300);

  const me = mediaEvs(env).filter((e) => e.data?.url === SPOT.url);
  check("media: audible discovery opens a media session (aw-watcher-media)",
    me.length >= 1, JSON.stringify(me.map((e) => e.data)));
  check("media: session data carries platform/media_type/title/tab_id/playing",
    me[0]?.data?.platform === "spotify" && me[0]?.data?.media_type === "music"
      && me[0]?.data?.title === "My Song" && me[0]?.data?.tab_id === "200"
      && me[0]?.data?.playing === true, JSON.stringify(me[0]?.data));
  check("media: session opens with duration_ms 0 at the discovery timestamp",
    me[0]?.duration_ms === 0 && typeof me[0]?.timestamp_ms === "number",
    JSON.stringify(me[0] && [me[0].timestamp_ms, me[0].duration_ms]));
  check("media: session data carries domain + browser + url",
    me[0]?.data?.domain === "open.spotify.com" && me[0]?.data?.browser === EXPECTED_BRAND
      && me[0]?.data?.url === SPOT.url, JSON.stringify(me[0]?.data));
  check("media: non-YouTube detail = tab title context (detail_kind=title)",
    me[0]?.data?.detail === "My Song" && me[0]?.data?.detail_kind === "title",
    JSON.stringify(me[0]?.data));

  // The media tab's WEB row is flagged data.media:true (server excludes it from totals).
  const we = webEvs(env).filter((e) => e.data?.url === SPOT.url);
  check("media: web row of a media tab carries data.media === true",
    we.length === 1 && we[0].data.media === true, JSON.stringify(we.map((e) => e.data)));

  // agent mode: media events POST to the bucket-specific v1 URL.
  const mediaPost = env.calls.fetch.find((c) => String(c.url).includes("/buckets/aw-watcher-media/events"));
  check("media: media events POST to the aw-watcher-media bucket URL", !!mediaPost, mediaPost?.url);
  const webPost = env.calls.fetch.find((c) => String(c.url).includes("/buckets/aw-watcher-web/events"));
  check("media: web events still POST to the aw-watcher-web bucket URL", !!webPost, webPost?.url);
}

// 29. HEARTBEAT DISCIPLINE — a media session re-sends the SAME timestamp_ms with a
//     growing duration (merge-on-ingest folds it into ONE growing row).
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const mediaEvs = (env) => allEvents(env).filter((e) => e.data?.platform !== undefined);

  const t0 = Date.now();
  const startMs = t0 - 60_000; // session opened 60 s ago, last heartbeat 60 s ago
  const SPOT_URL = "https://open.spotify.com/track/xyz";
  const env = loadBackground();
  // Seed a persisted media session whose last heartbeat is STALE (60 s ago) so the
  // next sync pass is due to heartbeat it (mediaKey matches the tab URL → no restart).
  env.store.timeTrackerState = JSON.stringify({
    states: {},
    mediaStates: {
      200: { tabId: 200, startMs, lastSentAt: startMs, title: "My Song", url: SPOT_URL,
             domain: "open.spotify.com", site: "Open", platform: "spotify", mediaType: "music",
             mediaKey: "/track/xyz", detail: null, detailKind: null, openSeq: 1 },
    },
    queue: [],
  });
  env.setAudibleTabs([{ id: 200, url: SPOT_URL, title: "My Song" }]);
  await sleep(300); // startup sync: heartbeat due (lastSentAt 60 s old)

  const me = mediaEvs(env).filter((e) => e.data?.url === SPOT_URL);
  check("media heartbeat: re-sends the SAME timestamp_ms (session start, not now)",
    me.length >= 1 && me[0].timestamp_ms === startMs,
    JSON.stringify(me.map((e) => [e.timestamp_ms - t0, e.duration_ms])));
  check("media heartbeat: growing duration (~60 s since session start)",
    me[0] && me[0].duration_ms >= 60_000, JSON.stringify(me[0] && me[0].duration_ms));
}

// 30. BLUR POLICY — media sessions on audible tabs STAY OPEN while the browser
//     window loses focus (a podcast keeps counting); web segments close + reopen.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const mediaEvs = (env) => allEvents(env).filter((e) => e.data?.platform !== undefined);
  const webEvs = (env) => allEvents(env).filter((e) => e.data?.platform === undefined);

  const SPOT = { id: 200, url: "https://open.spotify.com/track/xyz", title: "My Song" };
  const env = loadBackground();
  await sleep(150);
  env.setTab(SPOT);
  env.setAudibleTabs([SPOT]);
  env.fireActivated();
  await sleep(300);
  const meBefore = mediaEvs(env).filter((e) => e.data?.url === SPOT.url);
  check("media blur: session opened (one media event so far)", meBefore.length === 1,
    JSON.stringify(meBefore.map((e) => e.duration_ms)));

  // Browser loses focus: web segments close, but the media session stays open.
  env.fireFocusChanged(-1);
  await sleep(200);
  const meAfterBlur = mediaEvs(env).filter((e) => e.data?.url === SPOT.url);
  check("media blur: media session does NOT close on window blur (podcast keeps counting)",
    meAfterBlur.length === 1, JSON.stringify(meAfterBlur.map((e) => [e.timestamp_ms, e.duration_ms])));
  const persisted = JSON.parse(env.store.timeTrackerState || "{}");
  check("media blur: media session state persists as open after blur",
    persisted.mediaStates && persisted.mediaStates["200"] != null,
    JSON.stringify(Object.keys(persisted.mediaStates || {})));
  const weBlur = webEvs(env).filter((e) => e.data?.url === SPOT.url);
  check("media blur: web segment closes on blur (close event, same ts)",
    weBlur.length === 2 && weBlur[1].timestamp_ms === weBlur[0].timestamp_ms,
    JSON.stringify(weBlur.map((e) => [e.timestamp_ms, e.duration_ms])));

  // Focus regained: the web segment reopens (still flagged media:true — session active).
  env.fireFocusChanged(0);
  await sleep(300);
  const weAfter = webEvs(env).filter((e) => e.data?.url === SPOT.url);
  check("media blur: focus-regain reopens the web segment, still flagged media:true",
    weAfter.length === 3 && weAfter[2].data.media === true, JSON.stringify(weAfter.map((e) => e.data.media)));
  const meFinal = mediaEvs(env).filter((e) => e.data?.url === SPOT.url);
  check("media blur: media session still open after blur + refocus (no close event)",
    meFinal.length === 1, JSON.stringify(meFinal.map((e) => e.duration_ms)));
}

// 31. TAB REMOVAL — a closed tab (tabs.onRemoved) closes its media session too.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const mediaEvs = (env) => allEvents(env).filter((e) => e.data?.platform !== undefined);

  const SPOT = { id: 200, url: "https://open.spotify.com/track/xyz", title: "My Song" };
  const env = loadBackground();
  await sleep(150);
  env.setTab(SPOT);
  env.setAudibleTabs([SPOT]);
  env.fireActivated();
  await sleep(300);

  env.fireRemoved(200);
  await sleep(300);
  const me = mediaEvs(env).filter((e) => e.data?.url === SPOT.url);
  check("media removal: closed tab closes its media session (open + close, same ts)",
    me.length === 2 && me[1].timestamp_ms === me[0].timestamp_ms,
    JSON.stringify(me.map((e) => [e.timestamp_ms, e.duration_ms])));
  const persisted = JSON.parse(env.store.timeTrackerState || "{}");
  check("media removal: media session state is gone after tab removal",
    !persisted.mediaStates || persisted.mediaStates["200"] == null,
    JSON.stringify(Object.keys(persisted.mediaStates || {})));
}

// 32. YOUTUBE IDENTITY — the mediaKey is the v= VIDEO ID: seek-induced &t= churn
//     (same v=) does NOT restart the session.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const mediaEvs = (env) => allEvents(env).filter((e) => e.data?.platform !== undefined);

  const url1 = "https://www.youtube.com/watch?v=abc123";
  const url2 = "https://www.youtube.com/watch?v=abc123&t=45"; // seek churn, same v=
  const env = loadBackground();
  await sleep(150);
  env.setTab({ id: 201, url: url1, title: "My Video" });
  env.setAudibleTabs([{ id: 201, url: url1, title: "My Video" }]);
  env.fireActivated();
  await sleep(300);
  const me1 = mediaEvs(env).filter((e) => e.data?.url === url1);
  check("media youtube: session opened for the v= video id (media_type=video)",
    me1.length === 1 && me1[0].data.media_type === "video", JSON.stringify(me1.map((e) => e.data)));
  const startTs = me1[0]?.timestamp_ms;

  // Seek churn: the URL gains &t=45 (same v=). The media session must NOT restart.
  env.setTab({ id: 201, url: url2, title: "My Video" });
  env.setAudibleTabs([{ id: 201, url: url2, title: "My Video" }]);
  env.fireUpdated(201, { url: url2 }); // URL change → debounced sync pass
  await sleep(700);

  const persisted = JSON.parse(env.store.timeTrackerState || "{}");
  const ms = persisted.mediaStates && persisted.mediaStates["201"];
  check("media youtube: &t= churn keeps the SAME media session (startMs + mediaKey unchanged)",
    ms != null && ms.startMs === startTs && ms.mediaKey === "abc123",
    JSON.stringify(ms && { startDelta: ms.startMs - startTs, mediaKey: ms.mediaKey }));
  const distinctTs = new Set(mediaEvs(env).filter((e) => e.data?.tab_id === "201").map((e) => e.timestamp_ms));
  check("media youtube: &t= churn did NOT open a new media session (one timestamp)",
    distinctTs.size === 1, JSON.stringify([...distinctTs]));
}

// 33. data.media FLAG — a media tab's web row is flagged true; a non-media tab's
//     web row carries NO media flag (the server excludes only flagged rows).
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const webEvs = (env) => allEvents(env).filter((e) => e.data?.platform === undefined);

  const SPOT = { id: 200, url: "https://open.spotify.com/track/xyz", title: "My Song" }; // audible (media)
  const BROWSE = { id: 300, url: "https://example.com/page", title: "Browsing" };        // focused, NOT audible
  const env = loadBackground();
  await sleep(150);
  env.setTab(BROWSE);
  env.setAudibleTabs([SPOT]);
  env.fireActivated();
  await sleep(300);

  const weMedia = webEvs(env).filter((e) => e.data?.url === SPOT.url);
  const weBrowse = webEvs(env).filter((e) => e.data?.url === BROWSE.url);
  check("media flag: media tab's web row carries data.media === true",
    weMedia.length === 1 && weMedia[0].data.media === true, JSON.stringify(weMedia.map((e) => e.data)));
  check("media flag: non-media tab's web row carries NO media flag",
    weBrowse.length === 1 && weBrowse[0].data.media === undefined, JSON.stringify(weBrowse.map((e) => e.data)));
}

// 34. YOUTUBE TIER 2 (yt-media messages) — play opens the media session with the
//     rich video title; pause closes it; a play of a NEW video id opens a new session.
{
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);
  const mediaEvs = (env) => allEvents(env).filter((e) => e.data?.platform !== undefined);

  const url1 = "https://www.youtube.com/watch?v=vid1";
  const url2 = "https://www.youtube.com/watch?v=vid2";
  const env = loadBackground();
  await sleep(150);
  // Tab 201 is focused but NOT audible — only the yt-media play message opens the
  // media session (Tier 2, no Tier 1 audible discovery).
  env.setTab({ id: 201, url: url1, title: "Video One" });
  env.setAudibleTabs([]);
  env.fireActivated();
  await sleep(300); // web state opens (held for detail — irrelevant to the media session)

  env.fireYtMedia("play", 201, "Rich Video Title", url1);
  await sleep(250);
  let me = mediaEvs(env).filter((e) => e.data?.url === url1);
  check("yt-media: play opens the media session with the rich video title",
    me.length === 1 && me[0].data.title === "Rich Video Title" && me[0].data.platform === "youtube"
      && me[0].data.media_type === "video", JSON.stringify(me.map((e) => e.data)));

  env.fireYtMedia("pause", 201, "Rich Video Title", url1);
  await sleep(250);
  me = mediaEvs(env).filter((e) => e.data?.url === url1);
  check("yt-media: pause closes the media session (open + close, same ts)",
    me.length === 2 && me[1].timestamp_ms === me[0].timestamp_ms,
    JSON.stringify(me.map((e) => [e.timestamp_ms, e.duration_ms])));

  env.fireYtMedia("play", 201, "Video Two Title", url2);
  await sleep(250);
  const me2 = mediaEvs(env).filter((e) => e.data?.url === url2);
  check("yt-media: play of a new video id opens a NEW media session (rich title)",
    me2.length === 1 && me2[0].data.title === "Video Two Title" && me2[0].data.url === url2,
    JSON.stringify(me2.map((e) => e.data)));
}

console.log(failures === 0 ? "\nsmoke: ALL PASS" : `\nsmoke: ${failures} FAILURE(S)`);
process.exit(failures === 0 ? 0 : 1);
