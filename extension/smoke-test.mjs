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
 *   7. YouTube /watch channel via DOM: stubbed tabs.executeScript results are attached
 *      as data.detail + data.detail_kind (exactly ONE event per page — merge-safe);
 *      failed/empty reads fall back to URL-only; no DOM read for URL-parsed sites; the
 *      injected script's candidate tiers yield clean NAMES (no "@" / site-name / UC…-ID
 *      leakage) across fake-DOM variants.
 *   8. focus-based resume → blur (windowId -1) closes the row with its exact duration;
 *      the alarm must NOT reopen while unfocused; focus-regain reopens exactly once;
 *      no duplicate rows across the excursion.
 * No real network, no browser needed — pure Node.
 */

import fs from "node:fs";
import vm from "node:vm";
import path from "node:path";
import { fileURLToPath } from "node:url";

const SCRIPT = path.join(path.dirname(fileURLToPath(import.meta.url)), "background.js");
const CODE = fs.readFileSync(SCRIPT, "utf8");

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

/** Fresh stub environment + load background.js once. Returns handles for driving. */
function loadBackground({ health = null, dom = null } = {}) {
  const store = {}; // storage.local backing map
  const st = { health, paused: false, dom, focused: true }; // mutable server behaviour; `dom` = what the stubbed page DOM yields (null → nothing found)
  const calls = { fetch: [], alarms: [], executeScript: [] };
  let currentTab = { id: 1, url: "https://example.com/start", title: "Start" };
  const listeners = { onChanged: [], onActivated: [], onUpdated: [], onAlarm: [], onFocusChanged: [] };

  // health: null → /health rejects (agent down); string → device_id returned.
  const responder = (url) => {
    if (String(url).endsWith("/health")) {
      if (st.health === null) return Promise.reject(new Error("ECONNREFUSED"));
      return Promise.resolve({ ok: true, status: 200, json: async () => ({ ok: true, device_id: st.health }) });
    }
    if (st.paused) {
      // §5.4 pause: server answers 200 {paused:true} and inserts nothing.
      return Promise.resolve({ ok: true, status: 200, json: async () => ({ paused: true, inserted: 0, merged: 0, rejected: 0 }) });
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
      onChanged: { addListener: (fn) => listeners.onChanged.push(fn) },
    },
    tabs: {
      query: () => Promise.resolve([currentTab]),
      onActivated: { addListener: (fn) => listeners.onActivated.push(fn) },
      onUpdated: { addListener: (fn) => listeners.onUpdated.push(fn) },
      // Stubbed page-DOM read: resolves with the scripted result (as executeScript's
      // per-injection results array), or [] when the DOM yielded nothing.
      executeScript: (tabId, opts) => {
        calls.executeScript.push({ tabId, code: String(opts?.code || "") });
        return Promise.resolve(st.dom ? [st.dom] : []);
      },
    },
    alarms: {
      create: (name, opts) => calls.alarms.push({ name, opts }),
      onAlarm: { addListener: (fn) => listeners.onAlarm.push(fn) },
    },
    windows: {
      // Focus-based resume: fireFocusChanged(-1) = browser lost focus (user away),
      // fireFocusChanged(windowId >= 0) = focus regained / moved between windows.
      onFocusChanged: { addListener: (fn) => listeners.onFocusChanged.push(fn) },
      // Startup focus probe: the stubbed browser is focused unless st.focused says otherwise.
      getLastFocused: () => Promise.resolve({ id: 1, focused: st.focused !== false }),
    },
  };

  globalThis.browser = api;
  globalThis.fetch = (url, opts) => {
    calls.fetch.push({ url, opts });
    return Promise.resolve().then(() => responder(url));
  };

  // Wrap in a function scope: top-level let/const in a Script would land in the
  // realm's global lexical environment and collide across scenarios. The inner
  // "use strict" stays in directive position inside the wrapper.
  vm.runInThisContext(`(function () {\n${CODE}\n})()`, { filename: SCRIPT });

  return {
    store,
    st,
    calls,
    setTab: (t) => { currentTab = t; },
    fireActivated: () => listeners.onActivated.forEach((fn) => fn()),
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

// 7. YOUTUBE /watch CHANNEL VIA DOM — detail attached, fallback + lightness --------
{
  // All events ever POSTed by this environment, flattened.
  const allEvents = (env) => env.calls.fetch
    .filter((c) => (c.opts?.method ?? "GET") === "POST")
    .flatMap((c) => JSON.parse(c.opts.body).events || []);

  // a) Stubbed DOM yields a channel → data.detail + detail_kind ride on the event,
  //    and the page produces EXACTLY ONE event (merge-on-ingest stays clean).
  const env = loadBackground({ dom: { detail: "LTT", detail_kind: "channel" } });
  await sleep(150);
  env.setTab({ id: 7, url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ", title: "vid" });
  env.fireActivated();
  await sleep(250);
  check("yt: one executeScript read on the watch tab", env.calls.executeScript.length === 1 && env.calls.executeScript[0].tabId === 7,
    JSON.stringify(env.calls.executeScript.map((c) => c.tabId)));
  const yt = allEvents(env).filter((e) => String(e.data?.url || "").includes("youtube.com/watch"));
  check("yt: exactly one event for the watch page (no duplicate rows)", yt.length === 1, `got ${yt.length}`);
  check("yt: event carries data.detail + detail_kind=channel",
    yt[0]?.data?.detail === "LTT" && yt[0]?.data?.detail_kind === "channel", JSON.stringify(yt[0]?.data));

  // b) DOM read yields nothing → URL-only fallback, still exactly one event.
  const env2 = loadBackground({ dom: null });
  await sleep(150);
  env2.setTab({ id: 8, url: "https://www.youtube.com/watch?v=abc", title: "v2" });
  env2.fireActivated();
  await sleep(250);
  const yt2 = allEvents(env2).filter((e) => String(e.data?.url || "").includes("youtube.com/watch"));
  check("yt: empty DOM read falls back to URL-only", yt2.length === 1 && yt2[0]?.data?.detail === undefined && yt2[0]?.data?.detail_kind === undefined,
    JSON.stringify(yt2.map((e) => e.data)));

  // c) LIGHT: reddit/x/twitch parse from the URL → no executeScript at all.
  const env3 = loadBackground({ dom: { detail: "rust", detail_kind: "subreddit" } });
  await sleep(150);
  env3.setTab({ id: 9, url: "https://reddit.com/r/rust", title: "rust" });
  env3.fireActivated();
  await sleep(200);
  check("yt: no DOM read for URL-parsed sites (reddit)", env3.calls.executeScript.length === 0,
    JSON.stringify(env3.calls.executeScript.map((c) => c.tabId)));

  // d) The REAL injected script string vs fake DOM variants — exercises the candidate
  //    tier order and the name-cleaning (no "@", no site name, no UC… ID leakage).
  const el = (href, text) => ({ getAttribute: () => href, textContent: text });
  const runScript = (code, selectors) =>
    vm.runInNewContext(code, { document: { querySelector: (sel) => selectors[sel] || null } });
  const code = env.calls.executeScript[0].code;

  // Tier 1: owner-area anchors — VISIBLE NAME text wins over the href handle.
  const r1 = runScript(code, { "ytd-watch-metadata a[href*=\"/@\"]": el("https://www.youtube.com/@LTT", "LTT") });
  check("yt script: owner-area anchor TEXT → channel name", r1?.detail === "LTT" && r1?.detail_kind === "channel", JSON.stringify(r1));
  const r1b = runScript(code, { "#owner a[href*=\"/@\"]": el("/@vlogbrothers", "vlogbrothers") });
  check("yt script: #owner anchor TEXT → channel name", r1b?.detail === "vlogbrothers" && r1b?.detail_kind === "channel", JSON.stringify(r1b));

  // Tier 2: legacy /channel/ link — NAME text only; the UC… id in the href is never used.
  const r2 = runScript(code, { "a[href*=\"/channel/\"]": el("/channel/UCX6OQ3DkcsbYNE6H8uQVVA", "Legacy Name") });
  check("yt script: /channel/ anchor TEXT → name (not the UC… id)", r2?.detail === "Legacy Name" && r2?.detail_kind === "channel", JSON.stringify(r2));
  const r2b = runScript(code, { "a[href*=\"/channel/\"]": el("/channel/UCX6OQ3DkcsbYNE6H8uQVVA", "") });
  check("yt script: /channel/ with empty text → no ID leakage (null)", r2b === null, JSON.stringify(r2b));

  // Tier 3: document-wide @ anchor — leading "@" stripped from the text.
  const r3 = runScript(code, { "a[href*=\"/@\"]": el("/@SomeChannel", "@Some Channel") });
  check("yt script: @ anchor TEXT with leading @ → stripped name", r3?.detail === "Some Channel" && r3?.detail_kind === "channel", JSON.stringify(r3));

  // Tiers 4/5: dedicated channel-name elements.
  const r4 = runScript(code, { "#channel-name": el(null, "  Display Name  ") });
  check("yt script: #channel-name text (trimmed)", r4?.detail === "Display Name" && r4?.detail_kind === "channel", JSON.stringify(r4));
  const r4b = runScript(code, { "ytd-channel-name": el(null, "vlogbrothers") });
  check("yt script: ytd-channel-name text fallback", r4b?.detail === "vlogbrothers" && r4b?.detail_kind === "channel", JSON.stringify(r4b));
  const r4c = runScript(code, { "#owner-channel-name": el(null, "vlogbrothers") });
  check("yt script: #owner-channel-name text fallback", r4c?.detail === "vlogbrothers" && r4c?.detail_kind === "channel", JSON.stringify(r4c));

  // Rejections: the site name and legacy IDs are never accepted as the channel.
  const r5 = runScript(code, { "ytd-channel-name": el(null, " YouTube ") });
  check("yt script: 'YouTube' text rejected → null (URL-only fallback)", r5 === null, JSON.stringify(r5));
  const r6 = runScript(code, { "ytd-channel-name": el(null, "UCX6OQ3DkcsbYNE6H8uQVVA") });
  check("yt script: UC… ID text rejected → null (no ID leakage)", r6 === null, JSON.stringify(r6));
  // ID text on an @ anchor → the href handle is used instead; the ID never leaks.
  const r6b = runScript(code, { "a[href*=\"/@\"]": el("/@x", "UCX6OQ3DkcsbYNE6H8uQVVA") });
  check("yt script: ID text + @ href → handle fallback, never the ID",
    r6b?.detail === "x" && !/^UC/.test(String(r6b?.detail)), JSON.stringify(r6b));

  // Tier 6 last resort: href @handle when no visible text exists anywhere.
  const r7 = runScript(code, { "a[href*=\"/@\"]": el("/@vlogbrothers", "") });
  check("yt script: empty-text @ anchor → href handle fallback (no '@')", r7?.detail === "vlogbrothers" && r7?.detail_kind === "channel", JSON.stringify(r7));

  // Empty DOM → null.
  const r8 = runScript(code, {});
  check("yt script: empty DOM → null (URL-only fallback)", r8 === null, JSON.stringify(r8));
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
  await sleep(250); // open + DOM detail read resolves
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
  env.fireFocusChanged(0);
  await sleep(300);
  const afterReturn = evs();
  check("focus: focus-regain reopens the row exactly once",
    afterReturn.length === 3 && afterReturn[2].timestamp_ms > afterBlur[1].timestamp_ms,
    `got ${afterReturn.length}`);

  // A duplicate focus event (or a stray onActivated) must not double-open.
  env.fireFocusChanged(0);
  env.fireActivated();
  await sleep(250);
  check("focus: no duplicate rows across the excursion", evs().length === 3, `got ${evs().length}`);
}

console.log(failures === 0 ? "\nsmoke: ALL PASS" : `\nsmoke: ${failures} FAILURE(S)`);
process.exit(failures === 0 ? 0 : 1);
