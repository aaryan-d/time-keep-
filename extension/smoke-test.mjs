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
function loadBackground({ health = null } = {}) {
  const store = {}; // storage.local backing map
  const st = { health, paused: false }; // mutable server behaviour
  const calls = { fetch: [], alarms: [] };
  let currentTab = { id: 1, url: "https://example.com/start", title: "Start" };
  const listeners = { onChanged: [], onActivated: [], onUpdated: [], onAlarm: [] };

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
    },
    alarms: {
      create: (name, opts) => calls.alarms.push({ name, opts }),
      onAlarm: { addListener: (fn) => listeners.onAlarm.push(fn) },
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

console.log(failures === 0 ? "\nsmoke: ALL PASS" : `\nsmoke: ${failures} FAILURE(S)`);
process.exit(failures === 0 ? 0 : 1);
