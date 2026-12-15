/* Activity Timer popup widget — vanilla JS, no dependencies.
 * Talks to the LOCAL AGENT (activity-timer-agent) per plan.md §6 — the agent
 * serves the v1-shaped endpoints and relays events to the main server:
 *   GET /api/v1/current  -> {type, app, title, exe, url, domain, site, since_ms, duration_ms}
 *   GET /api/v1/summary  -> {start_ms, end_ms, total_ms, idle_ms, by_app[], by_site[], timeline[]}
 * The agent port is configurable via storage.local `agent_port` (default 5600) —
 * the same key background.js uses.
 */

"use strict";

const DEFAULT_AGENT_PORT = 5600; // same default + storage key as background.js
const MAX_ROWS_PER_KIND = 5; // top sites + top apps shown as bars

let apiBase = "http://127.0.0.1:" + DEFAULT_AGENT_PORT + "/api/v1";

/** Read `agent_port` from storage.local (set per README); fall back to 5600. */
function loadApiBase() {
  const api = globalThis.browser ?? globalThis.chrome;
  return Promise.resolve(api.storage.local.get("agent_port"))
    .then((stored) => {
      const p = Number(stored && stored.agent_port);
      const port = Number.isInteger(p) && p > 0 && p <= 65535 ? p : DEFAULT_AGENT_PORT;
      apiBase = "http://127.0.0.1:" + port + "/api/v1";
    })
    .catch(() => { /* keep the default base */ });
}

let currentBaseMs = 0;   // duration_ms reported by the agent for "current"
let currentBaseAt = 0;   // Date.now() when that reading was taken
let tickTimer = null;

function $(id) {
  return document.getElementById(id);
}

function fmtDur(ms) {
  if (ms == null || !isFinite(ms) || ms < 0) return "";
  const s = Math.floor(ms / 1000);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = s % 60;
  if (h > 0) return h + "h " + m + "m";
  if (m > 0) return m + "m " + String(sec).padStart(2, "0") + "s";
  return sec + "s";
}

function domainOf(url) {
  try {
    return new URL(url).hostname;
  } catch {
    return "";
  }
}

async function getJson(path) {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 5000);
  try {
    const res = await fetch(apiBase + path, { signal: ctrl.signal });
    if (!res.ok) throw new Error("HTTP " + res.status);
    return await res.json();
  } finally {
    clearTimeout(timer);
  }
}

function setStatus(online) {
  $("status-dot").className = "dot " + (online ? "online" : "offline");
  $("offline-note").classList.toggle("hidden", online);
}

function renderCurrent(cur) {
  const hasData = !!cur && (cur.site || cur.app || cur.url || cur.type === "idle");
  const name = !hasData
    ? "No activity yet"
    : cur.site || cur.app || domainOf(cur.url) || (cur.type === "idle" ? "Idle" : "Unknown");
  $("current-name").textContent = name;
  $("current-title").textContent = hasData && cur.title && cur.title !== name ? cur.title : "";
  currentBaseMs = hasData ? Number(cur.duration_ms) || 0 : 0;
  currentBaseAt = Date.now();
  renderCurrentDuration();
}

function renderCurrentDuration() {
  const el = $("current-duration");
  if (!currentBaseMs) {
    el.textContent = "";
    return;
  }
  el.textContent = "running " + fmtDur(currentBaseMs + (Date.now() - currentBaseAt));
}

function addBar(parent, name, ms, maxMs, kind) {
  const row = document.createElement("div");
  row.className = "bar-row";

  const nameEl = document.createElement("span");
  nameEl.className = "bar-name";
  nameEl.textContent = name;
  nameEl.title = name + (kind === "app" ? " (app)" : "");

  const msEl = document.createElement("span");
  msEl.className = "bar-ms";
  msEl.textContent = fmtDur(ms);

  const track = document.createElement("div");
  track.className = "bar-track";
  const fill = document.createElement("div");
  fill.className = "bar-fill" + (kind === "app" ? " app" : "");
  fill.style.width = maxMs > 0 ? Math.max(2, Math.round((ms / maxMs) * 100)) + "%" : "0%";
  track.appendChild(fill);

  row.appendChild(nameEl);
  row.appendChild(msEl);
  row.appendChild(track);
  parent.appendChild(row);
}

function renderToday(summary) {
  const totalEl = $("today-total");
  const barsEl = $("today-bars");
  barsEl.textContent = "";

  if (!summary || typeof summary.total_ms !== "number") {
    totalEl.textContent = "No data for today yet.";
    return;
  }
  totalEl.textContent = "Total tracked: " + fmtDur(summary.total_ms);

  const rows = [];
  for (const item of summary.by_site || []) {
    rows.push({ name: item.name || item.domain || "unknown", ms: Number(item.ms) || 0, kind: "site" });
  }
  for (const item of summary.by_app || []) {
    rows.push({ name: item.name || "unknown", ms: Number(item.ms) || 0, kind: "app" });
  }
  if (rows.length === 0) return;

  const maxMs = Math.max(...rows.map((r) => r.ms));
  const shown = rows.slice(0, MAX_ROWS_PER_KIND * 2);
  for (const row of shown) {
    addBar(barsEl, row.name, row.ms, maxMs, row.kind);
  }
}

async function refresh() {
  await loadApiBase(); // pick up any agent_port change since the last read
  const [currentRes, summaryRes] = await Promise.allSettled([
    getJson("/current"),
    getJson("/summary"),
  ]);

  const online = currentRes.status === "fulfilled" || summaryRes.status === "fulfilled";
  setStatus(online);

  if (currentRes.status === "fulfilled") {
    renderCurrent(currentRes.value);
  } else {
    $("current-name").textContent = "\u2014";
    $("current-title").textContent = "";
    currentBaseMs = 0;
    renderCurrentDuration();
  }

  if (summaryRes.status === "fulfilled") {
    renderToday(summaryRes.value);
  } else {
    $("today-total").textContent = "No data for today yet.";
  }
}

function startTicking() {
  if (tickTimer) clearInterval(tickTimer);
  tickTimer = setInterval(renderCurrentDuration, 1000);
}

$("refresh").addEventListener("click", () => refresh());
startTicking();
refresh();