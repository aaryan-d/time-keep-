/* Activity Timer popup widget — vanilla JS, no dependencies.
 * TARGET MODES (plan §19.1; storage.local `target_mode` — the same keys
 * background.js uses):
 *   agent  (default) → the LOCAL AGENT (activity-timer-agent), plan.md §6:
 *     GET http://127.0.0.1:<agent_port>/api/v1/current + /api/v1/summary
 *     -> {type, app, title, exe, url, domain, site, detail?, since_ms, duration_ms} /
 *        {start_ms, end_ms, total_ms, idle_ms, by_app[], by_site[] (name/domain/detail?/ms), timeline[]}
 *   server           → the MAIN SERVER directly (plan.md §5.5), Bearer api_key:
 *     GET http://<server_host>:<server_port>/api/v2/current + /api/v2/summary
 *     (by_site rows carry the same optional detail — Today bars render "name — detail")
 * Keys: target_mode ("agent"|"server"), agent_port (5600), server_host
 * (127.0.0.1), server_port (5600 — co-located agent+server: run the server on
 * 5601 and set this), api_key (required in server mode; never echoed into the
 * UI). The popup fetches only when opened or refreshed — no polling is added.
 */

"use strict";

const DEFAULT_AGENT_PORT = 5600; // same default + storage key as background.js
const DEFAULT_SERVER_HOST = "127.0.0.1"; // server-mode default (storage.local `server_host`)
const DEFAULT_SERVER_PORT = 5600;        // server-mode default (storage.local `server_port`)
const MAX_ROWS_PER_KIND = 5; // top sites + top apps shown as bars

const target = {
  mode: "agent",
  agentPort: DEFAULT_AGENT_PORT,
  serverHost: DEFAULT_SERVER_HOST,
  serverPort: DEFAULT_SERVER_PORT,
  apiKey: "",
};

let apiBase = "http://127.0.0.1:" + DEFAULT_AGENT_PORT + "/api/v1";

function normalizePort(value, fallback) {
  const p = Number(value);
  return Number.isInteger(p) && p > 0 && p <= 65535 ? p : fallback;
}

/** Read the target keys from storage.local (set per README); fall back to defaults. */
function loadTarget() {
  const api = globalThis.browser ?? globalThis.chrome;
  // `target_mode` is canonical (§19.1); a bare `mode` key is accepted as an alias.
  return Promise.resolve(api.storage.local.get(["target_mode", "mode", "agent_port", "server_host", "server_port", "api_key"]))
    .then((stored) => {
      const s = stored || {};
      target.mode = s.target_mode === "server" || s.mode === "server" ? "server" : "agent";
      target.agentPort = normalizePort(s.agent_port, DEFAULT_AGENT_PORT);
      const host = typeof s.server_host === "string" && s.server_host.trim().length > 0 ? s.server_host.trim() : DEFAULT_SERVER_HOST;
      target.serverHost = host;
      target.serverPort = normalizePort(s.server_port, DEFAULT_SERVER_PORT);
      target.apiKey = typeof s.api_key === "string" ? s.api_key.trim() : "";
      apiBase = target.mode === "server"
        ? `http://${target.serverHost}:${target.serverPort}/api/v2`
        : `http://127.0.0.1:${target.agentPort}/api/v1`;
    })
    .catch(() => { /* keep the default base */ });
}

/** Debug diagnostics: storage.local `yt_debug` (content-script extraction),
 *  `yt_channel` (message-independent handoff) and `yt_debug_bg` (background
 *  fallback read) — render a small line so the user can see on their own machine
 *  what the YouTube channel extraction produced (Librewolf attach failures). */
function loadDebug() {
  const api = globalThis.browser ?? globalThis.chrome;
  return Promise.resolve(api.storage.local.get(["yt_debug", "yt_channel", "yt_debug_bg"]))
    .then((s) => renderDebug(s || {}))
    .catch(() => { /* storage read failure → keep the line hidden */ });
}

function debugPart(rec) {
  if (!rec || typeof rec !== "object") return "";
  const ch = typeof rec.channel === "string" && rec.channel.trim() ? rec.channel.trim() : "none";
  const err = typeof rec.error === "string" && rec.error.trim() ? ` (${rec.error.trim()})` : "";
  return `${ch}${err}`;
}

function renderDebug(s) {
  const el = $("yt-debug");
  if (!el) return;
  const parts = [];
  const cs = debugPart(s.yt_debug);
  const ho = debugPart(s.yt_channel);
  const bg = debugPart(s.yt_debug_bg);
  if (cs) parts.push(`page: ${cs}`);
  if (ho) parts.push(`handoff: ${ho}`);
  if (bg) parts.push(`fallback: ${bg}`);
  if (parts.length === 0) {
    el.textContent = "";
    el.classList.add("hidden");
    return;
  }
  el.textContent = "YT debug — " + parts.join(" · ");
  el.classList.remove("hidden");
}

let currentBaseMs = 0;   // duration_ms reported by the target for "current"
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
  const headers = {};
  if (target.mode === "server" && target.apiKey) {
    headers["Authorization"] = "Bearer " + target.apiKey; // §5.3 API-key auth on /api/v2/*
  }
  try {
    const res = await fetch(apiBase + path, { signal: ctrl.signal, headers });
    if (!res.ok) {
      // E10: carry the HTTP status so the offline note can tell an auth/permission
      // rejection (401/403 — bad/revoked API key) apart from a network failure.
      const err = new Error("HTTP " + res.status);
      err.status = res.status;
      throw err;
    }
    return await res.json();
  } finally {
    clearTimeout(timer);
  }
}

function setStatus(online, results) {
  $("status-dot").className = "dot " + (online ? "online" : "offline");
  const note = $("offline-note");
  note.classList.toggle("hidden", online);
  if (!online) {
    // E10: differentiate an auth/permission rejection (401/403) from a plain
    // network failure — the fix is different in each case.
    const rejected = (results || []).filter((r) => r && r.status === "rejected");
    const denied = rejected.find((r) => r.reason && (r.reason.status === 401 || r.reason.status === 403));
    const where = target.mode === "server"
      ? `${target.serverHost}:${target.serverPort}`
      : `127.0.0.1:${target.agentPort}`;
    if (denied) {
      note.textContent = `Not authorized (HTTP ${denied.reason.status}) — check the API key / target credentials for ${where}.`;
    } else {
      note.textContent = target.mode === "server"
        ? `Server offline — check server_host / server_port / api_key (${where}).`
        : `Agent offline — start activity-timer-agent (127.0.0.1:${target.agentPort}) to see data.`;
    }
  }
}

/** Display-only fallback detail for the CURRENT line: when /current carries no
 *  detail (cur.type === "browser" with detail null/empty — the extractor found
 *  nothing on this page), borrow the detail from the summary's by_site rows for
 *  the same site — matching cur.domain (or cur.site) — preferring the row with
 *  the most tracked ms (the site's dominant / most recent detail). Returns ""
 *  when no by_site row carries a detail, so the line renders site-only.
 *  Stored data is never altered — this only changes what is displayed. */
function summarySiteDetail(summary, cur) {
  if (!cur || cur.type !== "browser" || !summary || !Array.isArray(summary.by_site)) return "";
  const domain = String(cur.domain || "").trim().toLowerCase();
  const site = String(cur.site || "").trim().toLowerCase();
  if (!domain && !site) return "";
  let best = "";
  let bestMs = -1;
  for (const row of summary.by_site) {
    const detail = typeof row.detail === "string" ? row.detail.trim() : "";
    if (!detail) continue; // only rows that actually carry a detail
    const rowDomain = String(row.domain || "").trim().toLowerCase();
    const rowName = String(row.name || "").trim().toLowerCase();
    if (!((domain && rowDomain === domain) || (site && rowName === site))) continue;
    const ms = Number(row.ms) || 0;
    if (ms > bestMs) { bestMs = ms; best = detail; } // most tracked ms wins
  }
  return best;
}

function renderCurrent(cur, summary) {
  const hasData = !!cur && (cur.site || cur.app || cur.url || cur.type === "idle");
  let name = !hasData
    ? "No activity yet"
    : cur.site || cur.app || domainOf(cur.url) || (cur.type === "idle" ? "Idle" : "Unknown");
  // Website detail (channel/subreddit/account) — e.g. YouTube /watch shows
  // "YouTube — <channel>" so the user can verify the content-script extraction directly.
  let detail = cur && typeof cur.detail === "string" ? cur.detail.trim() : "";
  if (!detail && cur && cur.type === "browser") {
    // /current's detail is null/empty → fall back to the summary's by_site
    // detail for the same site (display-only; site-only when nothing matches).
    detail = summarySiteDetail(summary, cur);
  }
  if (detail && name && name !== "No activity yet") {
    name = `${name} — ${detail}`;
  }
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

  // E9: slice EACH kind independently — top 5 sites + top 5 apps — instead of one
  // combined slice (which could show e.g. 10 sites and 0 apps).
  const siteRows = (summary.by_site || [])
    .map((item) => {
      // Sites carry the optional detail (channel/subreddit/account) in both agent and
      // server summaries — render "name — detail" (e.g. "YouTube — vlogbrothers").
      const name = item.name || item.domain || "unknown";
      const detail = typeof item.detail === "string" ? item.detail.trim() : "";
      return { name: detail ? `${name} — ${detail}` : name, ms: Number(item.ms) || 0, kind: "site" };
    })
    .slice(0, MAX_ROWS_PER_KIND);
  const appRows = (summary.by_app || [])
    .map((item) => ({ name: item.name || "unknown", ms: Number(item.ms) || 0, kind: "app" }))
    .slice(0, MAX_ROWS_PER_KIND);
  const shown = siteRows.concat(appRows);
  if (shown.length === 0) return;

  const maxMs = Math.max(...shown.map((r) => r.ms));
  for (const row of shown) {
    addBar(barsEl, row.name, row.ms, maxMs, row.kind);
  }
}

async function refresh() {
  await loadTarget(); // pick up any mode/port/host/api_key change since the last read
  await loadDebug();  // refresh the YouTube-extraction debug line
  const [currentRes, summaryRes] = await Promise.allSettled([
    getJson("/current"),
    getJson("/summary"),
  ]);

  const online = currentRes.status === "fulfilled" || summaryRes.status === "fulfilled";
  setStatus(online, [currentRes, summaryRes]);

  if (currentRes.status === "fulfilled") {
    // The summary rides along so renderCurrent can fall back to a by_site
    // detail when /current's own detail is null/empty (display-only).
    renderCurrent(currentRes.value, summaryRes.status === "fulfilled" ? summaryRes.value : null);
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