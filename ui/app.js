"use strict";

/* ==========================================================================
 * Activity Timer v2 — colorful-dark SPA (plan §7). Vanilla JS, no deps.
 *
 * Server contract (plan §5): every /api/v2/* call carries
 * `Authorization: Bearer <token>`; errors are {"error":{"code","message"}}.
 * Charts are hand-rolled SVG/DOM — no chart libraries.
 * ========================================================================== */

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

const $ = (id) => document.getElementById(id);
const DAY_MS = 86400000;
const SVG_NS = "http://www.w3.org/2000/svg";

function pad2(n) { return String(n).padStart(2, "0"); }

/** Human duration: "45s", "12m", "1h 20m". */
function fmtDur(ms) {
  if (ms == null || !isFinite(ms)) return "—";
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m`;
  const h = Math.floor(m / 60);
  const rem = m % 60;
  return rem ? `${h}h ${rem}m` : `${h}h`;
}

/** Compact duration for chart axes: "6.5h" / "45m". */
function fmtDurShort(ms) {
  if (ms == null || !isFinite(ms)) return "—";
  const h = ms / 3600000;
  if (h >= 1) return `${h.toFixed(h >= 10 ? 0 : 1)}h`;
  return `${Math.round(ms / 60000)}m`;
}

/** Live elapsed timer: H:MM:SS. */
function fmtTimer(ms) {
  const s = Math.max(0, Math.floor(ms / 1000));
  return `${Math.floor(s / 3600)}:${pad2(Math.floor(s / 60) % 60)}:${pad2(s % 60)}`;
}

function fmtClock(ms) {
  return new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
}

const MONTHS = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];

// ---------------------------------------------------------------------------
// Timezone handling — day labels/boundaries follow the SELECTED offset:
// device filter → user setting → single-device fallback → viewer's clock.
// Mirrors the server's Db::resolve_offset_ms so UI ranges and server buckets
// always agree ("the date has to be shipped from the local app").
// ---------------------------------------------------------------------------

/** The viewer's own UTC offset in minutes (e.g. +330 for IST). */
function viewerTzMin() {
  return -new Date().getTimezoneOffset();
}

/** Offset (minutes) day boundaries should follow right now — mirrors the
 * server's Db::resolve_offset_ms exactly:
 * - device filter → that device's tz, else SERVER-LOCAL (setting ignored);
 * - merged → user setting → single-device fallback → server-local → viewer. */
function resolvedTzMin() {
  const f = state.filters;
  if (f.device) {
    const d = state.devices.find((x) => x.id === f.device);
    if (d && d.tz_offset_min != null) return Number(d.tz_offset_min);
    return state.serverTzMin != null ? Number(state.serverTzMin) : viewerTzMin();
  }
  if (state.tzSettingMin != null) return Number(state.tzSettingMin);
  // Exactly one device known → follow its clock (server does the same when it
  // is the only one with data).
  if (state.devices.length === 1 && state.devices[0].tz_offset_min != null) {
    return Number(state.devices[0].tz_offset_min);
  }
  return state.serverTzMin != null ? Number(state.serverTzMin) : viewerTzMin();
}

/** Epoch ms of local midnight for `ms` at the given UTC offset (minutes). */
function dayStartAt(ms, offsetMin) {
  const o = offsetMin * 60000;
  return Math.floor((ms + o) / DAY_MS) * DAY_MS - o;
}

/** "UTC+05:30" style label for an offset in minutes. */
function tzLabel(offsetMin) {
  const sign = offsetMin < 0 ? "-" : "+";
  const a = Math.abs(offsetMin);
  return `UTC${sign}${pad2(Math.floor(a / 60))}:${pad2(a % 60)}`;
}

/** Day label at the selected offset (matches server day bucketing). */
function fmtDateShort(ms) {
  const d = new Date(ms + resolvedTzMin() * 60000);
  return `${MONTHS[d.getUTCMonth()]} ${d.getUTCDate()}`;
}

function toDateInputValue(ms) {
  const d = new Date(ms + resolvedTzMin() * 60000);
  return `${d.getUTCFullYear()}-${pad2(d.getUTCMonth() + 1)}-${pad2(d.getUTCDate())}`;
}

function fromDateInputValue(v) {
  const [y, m, d] = v.split("-").map(Number);
  return Date.UTC(y, m - 1, d) - resolvedTzMin() * 60000;
}

function timeAgo(ms) {
  if (!ms) return "never";
  const s = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (s < 60) return "just now";
  if (s < 3600) return `${Math.floor(s / 60)}m ago`;
  if (s < 86400) return `${Math.floor(s / 3600)}h ago`;
  return `${Math.floor(s / 86400)}d ago`;
}

function debounce(fn, ms) {
  let t;
  return (...args) => { clearTimeout(t); t = setTimeout(() => fn(...args), ms); };
}

function escHtml(s) {
  return String(s ?? "").replace(/[&<>"']/g, (c) => ({
    "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;",
  })[c]);
}

/** Create an SVG element with attributes in one call. */
function svgEl(tag, attrs) {
  const el = document.createElementNS(SVG_NS, tag);
  for (const [k, v] of Object.entries(attrs || {})) el.setAttribute(k, v);
  return el;
}

// ---------------------------------------------------------------------------
// Color system — mirrors the server exactly (categories.rs hue_color).
// FNV-1a 64-bit over UTF-8 bytes → curated 16-hue palette. Deterministic:
// the same app/site always gets the same hue across every view.
// ---------------------------------------------------------------------------

const PALETTE = [
  "#f43f5e", "#fb923c", "#facc15", "#a3e635", "#4ade80", "#2dd4bf", "#22d3ee",
  "#38bdf8", "#60a5fa", "#818cf8", "#a78bfa", "#c084fc", "#e879f9", "#f472b6",
  "#fb7185", "#f97316",
];
const IDLE_COLOR = "#52525b";   // server IDLE_COLOR
const UNCAT_COLOR = "#71717a";  // server UNCATEGORIZED_COLOR
const MEDIA_COLOR = "#c084fc";  // media playback — server Media preset color

const _encoder = new TextEncoder();
const _MASK64 = 0xFFFFFFFFFFFFFFFFn;

function hueColor(name) {
  let h = 0xcbf29ce484222325n;
  for (const b of _encoder.encode(String(name))) {
    h ^= BigInt(b);
    h = (h * 0x100000001b3n) & _MASK64;
  }
  return PALETTE[Number(h % BigInt(PALETTE.length))];
}

/** Client-side mirror of the server rule engine (first match wins). */
function fieldValueFor(rule, cur) {
  switch (rule.match_field) {
    case "app": return cur.app || null;
    case "exe": return null; // /current does not expose exe
    case "title": return cur.title || null;
    case "domain": return cur.domain || null;
    case "url_path": {
      if (!cur.url) return null;
      try { return new URL(cur.url).pathname; } catch { return null; }
    }
    default: return null;
  }
}

function ruleMatches(rule, cur) {
  const v = fieldValueFor(rule, cur);
  if (v == null) return false;
  if (rule.match_type === "exact") return v.toLowerCase() === String(rule.pattern).toLowerCase();
  if (rule.match_type === "contains") return v.toLowerCase().includes(String(rule.pattern).toLowerCase());
  try { return new RegExp(rule.pattern).test(v); } catch { return false; }
}

/** Category rule matching the current activity, or null. */
function categoryFor(cur) {
  if (!cur || !cur.type || cur.type === "idle") return null;
  for (const r of state.rules) if (ruleMatches(r, cur)) return r;
  return null;
}

/** Hue for a top-list entity name (apps/sites). */
function entityColor(name) { return hueColor(name); }

// ---------------------------------------------------------------------------
// Website DETAIL labels — real channel/subreddit/account vs generic page tab
// ---------------------------------------------------------------------------

// Generic page labels that are NOT entities: YouTube's "Videos"/"Home"/"Live"
// tabs, etc. A detail equal to one of these is page chrome, not a channel, so
// it must never be appended to the site label ("YouTube — Videos" is noise;
// "YouTube — LTT" is a real channel). Case-insensitive comparison.
const GENERIC_DETAILS = new Set([
  "videos", "video", "home", "live", "shorts", "feed", "feeds", "subscriptions",
  "subscription", "explore", "trending", "playlists", "playlist", "history",
  "notifications", "settings", "help", "about", "press", "ads", "developers",
  "music", "movies", "sports", "news", "gaming", "channels", "posts", "comments",
  "search", "uploads", "featured", "popular", "latest", "topics", "more",
  "classic", "entertainment", "site", "website", "unknown",
]);

/** True when a website detail is a real channel/subreddit/account name — not
 *  empty, not a generic page label, not a URL/path fragment, and not simply a
 *  repeat of the site name itself. */
function isRealDetail(detail, site) {
  const d = String(detail ?? "").trim();
  if (!d) return false;
  if (/^https?:\/\//i.test(d)) return false;   // a URL is not a channel name
  if (d.startsWith("/")) return false;         // a path fragment is not a channel name
  if (GENERIC_DETAILS.has(d.toLowerCase())) return false;
  if (site && d.toLowerCase() === String(site).trim().toLowerCase()) return false;
  return true;
}

/** "site — detail" label, appending the detail ONLY when it is a real channel. */
function siteLabel(site, detail) {
  const s = String(site ?? "").trim() || "Website";
  return isRealDetail(detail, s) ? `${s} — ${String(detail).trim()}` : s;
}

/** "title — site" label for a by_media / top_media row. Every field is
 *  optional on older servers, so each side falls back gracefully. */
function mediaRowLabel(m) {
  m = m || {};
  const title = String(m.title || "").trim();
  const site = String(m.site || "").trim();
  if (title && site) return `${title} — ${site}`;
  return title || site || "Media";
}

// ---------------------------------------------------------------------------
// App state
// ---------------------------------------------------------------------------

const state = {
  token: localStorage.getItem("at_token") || "",
  user: null,
  page: "overview",
  period: "today",
  custom: { start: null, end: null }, // local-midnight ms (selected offset)
  granularity: "day",
  filters: { app: "", site: "", category: "", device: "", q: "", browser: "", detail: "" },
  rules: [],            // category rules (server priority order)
  paused: false,
  current: null,        // last /current payload
  currentAt: 0,         // when /current was last received (informational)
  serverDown: false,
  cache: {},            // per-page payloads, re-rendered on resize
  devices: [],          // device list (tz_offset_min drives day labels)
  tzSettingMin: null,   // user-chosen offset for the merged view (settings)
  serverTzMin: null,    // server-local offset (/info) — canonical fallback
};

// ---------------------------------------------------------------------------
// API client
// ---------------------------------------------------------------------------

function qs(params) {
  const p = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== "" && v != null) p.set(k, String(v));
  }
  const s = p.toString();
  return s ? `?${s}` : "";
}

async function api(path, opts = {}) {
  const headers = { ...(opts.headers || {}) };
  if (state.token) headers.Authorization = `Bearer ${state.token}`;
  if (opts.body !== undefined && !(opts.body instanceof Blob)) {
    headers["Content-Type"] = "application/json";
    opts = { ...opts, body: JSON.stringify(opts.body) };
  }

  let res;
  try {
    res = await fetch(path, { ...opts, headers });
  } catch {
    markOffline();
    throw new Error("server unreachable");
  }
  markOnline();

  if (!res.ok) {
    let msg = `HTTP ${res.status}`;
    try {
      const j = await res.json();
      if (j && j.error && j.error.message) msg = j.error.message;
    } catch { /* keep default */ }
    const err = new Error(msg);
    err.status = res.status;
    if (res.status === 401 && state.user) doLogout();
    throw err;
  }
  if (res.status === 204) return null;
  const ct = res.headers.get("content-type") || "";
  if (ct.includes("application/json")) return res.json();
  return res.text();
}

/** Fetch a file download (export endpoint) with auth, then save it. */
async function downloadExport(format) {
  try {
    const [start, end] = periodRange();
    const f = state.filters;
    const url = `/api/v2/export${qs({
      format, start_ms: start, end_ms: end, device: f.device || undefined, category: f.category || undefined,
    })}`;
    const res = await fetch(url, { headers: { Authorization: `Bearer ${state.token}` } });
    if (!res.ok) throw new Error(`export failed (HTTP ${res.status})`);
    const blob = await res.blob();
    const a = document.createElement("a");
    a.href = URL.createObjectURL(blob);
    a.download = `activity-timer-export.${format}`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(a.href), 4000);
    toast(`Exported ${format.toUpperCase()}`);
  } catch (e) {
    toast(e.message, true);
  }
}

// ---------------------------------------------------------------------------
// Status chip + toasts + tooltip
// ---------------------------------------------------------------------------

function markOnline() {
  if (!state.serverDown) return;
  state.serverDown = false;
  $("status-chip").classList.remove("down");
  $("status-text").textContent = "Live";
}

function markOffline() {
  if (state.serverDown) return;
  state.serverDown = true;
  $("status-chip").classList.add("down");
  $("status-text").textContent = "Offline";
}

function toast(msg, isErr = false) {
  const el = document.createElement("div");
  el.className = `toast${isErr ? " err" : ""}`;
  el.textContent = msg;
  $("toasts").appendChild(el);
  setTimeout(() => el.remove(), 3800);
}

const tipEl = () => $("tooltip");

function showTip(html, clientX, clientY) {
  const tip = tipEl();
  tip.innerHTML = html;
  tip.hidden = false;
  positionTip(clientX, clientY);
}

function hideTip() { tipEl().hidden = true; }

function positionTip(clientX, clientY) {
  const tip = tipEl();
  const pad = 14;
  let x = clientX + pad;
  let y = clientY + pad;
  const r = tip.getBoundingClientRect();
  if (x + r.width > window.innerWidth - 8) x = clientX - r.width - pad;
  if (y + r.height > window.innerHeight - 8) y = clientY - r.height - pad;
  tip.style.left = `${Math.max(4, x)}px`;
  tip.style.top = `${Math.max(4, y)}px`;
}

/** Global tooltip delegation for anything carrying data-tip. */
function initTooltip() {
  document.addEventListener("mouseover", (e) => {
    const el = e.target.closest("[data-tip]");
    if (el) { showTip(el.dataset.tip, e.clientX, e.clientY); }
  });
  document.addEventListener("mousemove", (e) => {
    const el = e.target.closest("[data-tip]");
    if (el && !tipEl().hidden) positionTip(e.clientX, e.clientY);
  });
  document.addEventListener("mouseout", (e) => {
    if (e.target.closest("[data-tip]")) hideTip();
  });
}

// ---------------------------------------------------------------------------
// Period ranges + hash routing
// ---------------------------------------------------------------------------

/** [start_ms, end_ms] for the selected period (boundaries at the SELECTED tz offset). */
function periodRange() {
  const now = Date.now();
  const tz = resolvedTzMin();
  if (state.period === "custom") {
    if (state.custom.start != null && state.custom.end != null) {
      return [state.custom.start, Math.min(state.custom.end + DAY_MS - 1, now)];
    }
    return [dayStartAt(now, tz), now];
  }
  const m = dayStartAt(now, tz); // today's local midnight at the selected offset
  switch (state.period) {
    case "yesterday": return [m - DAY_MS, m];
    case "week": {
      const dow = (new Date(m + tz * 60000).getUTCDay() + 6) % 7; // Monday = 0
      return [m - dow * DAY_MS, now];
    }
    case "month": {
      const d = new Date(now + tz * 60000);
      return [Date.UTC(d.getUTCFullYear(), d.getUTCMonth(), 1) - tz * 60000, now];
    }
    default: return [m, now]; // today
  }
}

function rangeLabel() {
  const [start, end] = periodRange();
  if (state.period === "today") return `Today · ${fmtDateShort(Date.now())}`;
  if (state.period === "yesterday") return `Yesterday · ${fmtDateShort(start)}`;
  if (state.period === "week") return `This week · from ${fmtDateShort(start)}`;
  if (state.period === "month") return `This month · from ${fmtDateShort(start)}`;
  return `${fmtDateShort(start)} – ${fmtDateShort(Math.min(end, state.custom.end != null ? state.custom.end + DAY_MS - 1 : end))}`;
}

function syncHash() {
  const p = new URLSearchParams();
  p.set("period", state.period);
  if (state.period === "custom" && state.custom.start != null) {
    p.set("from", toDateInputValue(state.custom.start));
    p.set("to", toDateInputValue(state.custom.end));
  }
  const f = state.filters;
  if (f.app) p.set("app", f.app);
  if (f.site) p.set("site", f.site);
  if (f.browser) p.set("browser", f.browser);
  if (f.detail) p.set("detail", f.detail);
  if (f.category) p.set("cat", f.category);
  if (f.device) p.set("dev", f.device);
  if (f.q) p.set("q", f.q);
  if (state.page === "analytics") p.set("gran", state.granularity);
  history.replaceState(null, "", `#/${state.page}?${p.toString()}`);
}

function parseHash() {
  const raw = location.hash.replace(/^#\/?/, "");
  const [pathPart, queryPart] = raw.split("?");
  const page = ["overview", "analytics", "settings", "admin"].includes(pathPart) ? pathPart : "overview";
  state.page = (page === "admin" && (!state.user || state.user.role !== "admin")) ? "overview" : page;

  const p = new URLSearchParams(queryPart || "");
  const period = p.get("period");
  if (["today", "yesterday", "week", "month", "custom"].includes(period)) state.period = period;
  if (state.period === "custom") {
    const from = p.get("from"), to = p.get("to");
    if (from && to) {
      state.custom.start = fromDateInputValue(from);
      state.custom.end = fromDateInputValue(to);
      $("range-start").value = from;
      $("range-end").value = to;
    }
  }
  const gran = p.get("gran");
  if (["day", "week", "month"].includes(gran)) state.granularity = gran;
  state.filters.app = p.get("app") || "";
  state.filters.site = p.get("site") || "";
  state.filters.browser = p.get("browser") || "";
  state.filters.detail = p.get("detail") || "";
  state.filters.category = p.get("cat") || "";
  state.filters.device = p.get("dev") || "";
  state.filters.q = p.get("q") || "";
}

// ---------------------------------------------------------------------------
// Auth / boot
// ---------------------------------------------------------------------------

function showLogin() {
  $("shell").hidden = true;
  $("view-login").hidden = false;
  $("login-username").focus();
}

async function enterShell(user) {
  state.user = user;
  $("user-name").textContent = user.username;
  const roleEl = $("user-role");
  roleEl.hidden = false;
  roleEl.textContent = user.role;
  roleEl.className = `role-badge role-badge-${user.role === "admin" ? "admin" : "user"}`;
  $("tab-admin").hidden = user.role !== "admin";
  if (state.page === "admin" && user.role !== "admin") state.page = "overview";

  $("view-login").hidden = true;
  $("shell").hidden = false;

  // Category rules feed the hero hue + category filters; load before first render.
  try {
    const r = await api("/api/v2/categories");
    state.rules = r.categories || [];
  } catch { /* hero falls back to hash hues */ }

  try {
    const p = await api("/api/v2/pause");
    setPausedUi(!!p.paused);
  } catch { /* non-fatal */ }

  // Timezone inputs for day labels: user setting + device clocks + server-local
  // offset (canonical fallback — mirrors the server's resolution order).
  try {
    const [s, d, info] = await Promise.all([api("/api/v2/settings"), api("/api/v2/devices"), api("/api/v2/info")]);
    state.tzSettingMin = s.timezone_offset_min ?? null;
    state.devices = d.devices || [];
    state.serverTzMin = info.server_tz_offset_min ?? null;
    $("foot-info").textContent = `server v${info.version} · port ${info.port} · retention ${info.retention_days}d`;
  } catch {
    // Non-fatal: day labels fall back to the viewer's clock.
    api("/api/v2/info").then((info) => {
      $("foot-info").textContent = `server v${info.version} · port ${info.port} · retention ${info.retention_days}d`;
    }).catch(() => {});
  }

  applyPageUi();
  applyPeriodUi();
  syncHash();
  requestAnimationFrame(movePill);
  renderPage();
}

function doLogout() {
  if (state.token) {
    fetch("/api/v2/auth/logout", {
      method: "POST",
      headers: { Authorization: `Bearer ${state.token}` },
    }).catch(() => {});
  }
  state.token = "";
  state.user = null;
  state.current = null;
  state.cache = {};          // drop cached payloads — no stale re-renders, frees RAM
  clearPendingCharts();      // drop deferred chart renders from the old session
  localStorage.removeItem("at_token");
  showLogin();
}

async function boot() {
  initTooltip();
  initTopbar();
  initSettingsForms();
  initAdminForms();
  initDialogs();

  if (state.token) {
    try {
      const r = await api("/api/v2/auth/me");
      parseHash();
      await enterShell(r.user);
      return;
    } catch (e) {
      if (e.status === 401) {
        state.token = "";
        localStorage.removeItem("at_token");
      } else if (e.status !== 401) {
        toast(e.message, true);
      }
      showLogin();
      return;
    }
  }
  parseHash();
  showLogin();
}

// ---------------------------------------------------------------------------
// Topbar: page tabs, period segmented control, custom range, pause, logout
// ---------------------------------------------------------------------------

function applyPageUi() {
  for (const btn of $("page-tabs").querySelectorAll("button")) {
    btn.setAttribute("aria-pressed", String(btn.dataset.page === state.page));
  }
  for (const name of ["overview", "analytics", "settings", "admin"]) {
    $(`view-${name}`).hidden = state.page !== name;
  }
}

function applyPeriodUi() {
  for (const btn of $("period-tabs").querySelectorAll("button")) {
    btn.setAttribute("aria-pressed", String(btn.dataset.period === state.period));
  }
  $("custom-range").hidden = state.period !== "custom";
  $("range-label").textContent = rangeLabel();
  movePill();
}

/** Slide the pill behind the active period segment (transform-based).
 *  Uses rect deltas so it stays aligned when the tabs wrap onto a second row. */
function movePill() {
  const seg = $("period-tabs");
  const pill = seg.querySelector(".seg-pill");
  const active = seg.querySelector('button[aria-pressed="true"]');
  if (!active) return;
  const sr = seg.getBoundingClientRect();
  const ar = active.getBoundingClientRect();
  // Pill's containing block is the padding box → subtract the border width.
  pill.style.width = `${ar.width}px`;
  pill.style.height = `${ar.height}px`;
  pill.style.transform = `translateX(${ar.left - sr.left - seg.clientLeft}px)`;
  pill.style.top = `${ar.top - sr.top - seg.clientTop}px`;
}

function setPausedUi(paused) {
  state.paused = paused;
  const btn = $("pause-btn");
  btn.setAttribute("aria-pressed", String(paused));
  btn.textContent = paused ? "Resume tracking" : "Pause tracking";
  const chk = $("set-paused");
  if (chk) chk.checked = paused;
}

async function togglePause() {
  try {
    const r = await api("/api/v2/pause", { method: "PUT", body: { paused: !state.paused } });
    setPausedUi(!!r.paused);
    toast(r.paused ? "Tracking paused — agents will stop sending data" : "Tracking resumed");
  } catch (e) {
    toast(e.message, true);
  }
}

function initTopbar() {
  // Page tabs (click + arrow-key navigation).
  const pageTabs = $("page-tabs");
  pageTabs.addEventListener("click", (e) => {
    const btn = e.target.closest("button[data-page]");
    if (!btn) return;
    state.page = btn.dataset.page;
    applyPageUi();
    syncHash();
    renderPage();
  });
  pageTabs.addEventListener("keydown", (e) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    const btns = [...pageTabs.querySelectorAll("button:not([hidden])")];
    const i = btns.indexOf(document.activeElement);
    if (i === -1) return;
    e.preventDefault();
    const next = btns[(i + (e.key === "ArrowRight" ? 1 : btns.length - 1)) % btns.length];
    next.focus();
  });

  // Period segmented control.
  const periodTabs = $("period-tabs");
  periodTabs.addEventListener("click", (e) => {
    const btn = e.target.closest("button[data-period]");
    if (!btn) return;
    state.period = btn.dataset.period;
    applyPeriodUi();
    syncHash();
    renderPage();
  });
  periodTabs.addEventListener("keydown", (e) => {
    if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
    const btns = [...periodTabs.querySelectorAll("button")];
    const i = btns.indexOf(document.activeElement);
    if (i === -1) return;
    e.preventDefault();
    const next = btns[(i + (e.key === "ArrowRight" ? 1 : btns.length - 1)) % btns.length];
    next.focus();
  });

  $("range-apply").addEventListener("click", () => {
    const from = $("range-start").value;
    const to = $("range-end").value;
    if (!from || !to) { toast("Pick both dates for a custom range", true); return; }
    const s = fromDateInputValue(from);
    const e2 = fromDateInputValue(to);
    if (e2 < s) { toast("End date is before start date", true); return; }
    state.custom.start = s;
    state.custom.end = e2;
    applyPeriodUi();
    syncHash();
    renderPage();
  });

  $("pause-btn").addEventListener("click", togglePause);
  $("logout-btn").addEventListener("click", () => doLogout());

  window.addEventListener("resize", debounce(() => {
    movePill();
    rerenderCharts();
  }, 250));
}

function renderPage() {
  // Page switch hides the previous page's charts — drop any deferred renders
  // (the incoming page's loaders re-schedule their own).
  clearPendingCharts();
  if (state.page === "overview") loadOverview();
  else if (state.page === "analytics") loadAnalytics();
  else if (state.page === "settings") loadSettings();
  else if (state.page === "admin") loadAdmin();
}

// ---------------------------------------------------------------------------
// Lazy chart rendering — charts build DOM only when near the viewport.
// Data still loads in parallel; only the expensive SVG/DOM construction is
// deferred, so off-screen charts cost ~nothing (CPU + RAM).
// ---------------------------------------------------------------------------

const pendingCharts = new Map(); // container element -> deferred render fn
let chartObserver = null;

/** True when the element sits inside (or just outside) the viewport. */
function nearViewport(el) {
  const r = el.getBoundingClientRect();
  return r.top < window.innerHeight + 240 && r.bottom > -240;
}

/** Render now if visible, otherwise defer until the container scrolls close. */
function scheduleChart(container, render) {
  if (nearViewport(container)) { pendingCharts.delete(container); render(); return; }
  if (!("IntersectionObserver" in window)) { render(); return; } // ancient browsers: eager
  if (!chartObserver) {
    chartObserver = new IntersectionObserver((entries) => {
      for (const en of entries) {
        if (!en.isIntersecting) continue;
        const fn = pendingCharts.get(en.target);
        pendingCharts.delete(en.target);
        chartObserver.unobserve(en.target);
        if (fn) fn();
      }
    }, { rootMargin: "240px 0px" });
  }
  pendingCharts.set(container, render);
  chartObserver.observe(container);
}

/** Drop all deferred renders (called on page switch). */
function clearPendingCharts() {
  if (chartObserver) for (const el of pendingCharts.keys()) chartObserver.unobserve(el);
  pendingCharts.clear();
}

/** Re-render cached charts after a resize (px-based SVG needs fresh geometry).
 *  Off-screen charts are deferred until they scroll back into view. */
function rerenderCharts() {
  const c = state.cache;
  if (state.page === "overview") {
    if (c.timeline) scheduleChart($("timeline-band"), () => renderTimelineBand($("timeline-band"), $("timeline-hours"), $("timeline-summary"), c.timeline.segs, c.timeline.start, c.timeline.end, $("timeline-media")));
    if (c.week) scheduleChart($("week-chart"), () => renderWeekChart($("week-chart"), $("week-summary"), c.week.days));
  } else if (state.page === "analytics") {
    if (c.trend) scheduleChart($("trend-chart"), () => renderTrendArea($("trend-chart"), $("trend-summary"), c.trend.periods, c.trend.granularity));
    if (c.daily) scheduleChart($("daily-chart"), () => renderStackedDaily($("daily-chart"), $("daily-legend"), $("daily-summary"), c.daily.days));
    if (c.heatmap) scheduleChart($("heatmap-chart"), () => renderHeatmap($("heatmap-chart"), c.heatmap.days));
    if (c.tree) scheduleChart($("treemap-chart"), () => renderTreemap($("treemap-chart"), $("treemap-legend"), filterTree(c.tree.raw)));
    if (c.atimeline) scheduleChart($("analytics-timeline"), () => renderTimelineBand($("analytics-timeline"), $("analytics-timeline-hours"), $("analytics-timeline-summary"), filterSegments(c.atimeline.segs), c.atimeline.start, c.atimeline.end, $("analytics-timeline-media")));
  }
}

// ---------------------------------------------------------------------------
// Overview view
// ---------------------------------------------------------------------------

async function loadOverview() {
  const [start, end] = periodRange();
  try {
    const [summary, weekRes, insights] = await Promise.all([
      api(`/api/v2/summary${qs({ start_ms: start, end_ms: end })}`),
      api(`/api/v2/analytics/daily${qs({ start_ms: weekStartMs(), end_ms: Date.now() })}`),
      api("/api/v2/insights/weekly"),
    ]);
    state.cache.overviewSummary = summary;
    state.cache.timeline = { segs: summary.timeline || [], start: summary.start_ms, end: summary.end_ms };
    state.cache.week = { days: weekRes.days || [] };
    state.cache.insights = insights;

    renderStats(summary);
    scheduleChart($("timeline-band"), () => renderTimelineBand($("timeline-band"), $("timeline-hours"), $("timeline-summary"), summary.timeline || [], summary.start_ms, summary.end_ms, $("timeline-media")));
    renderTopBars($("top-apps"), $("top-apps-total"), (summary.by_app || []).map((a) => ({ name: a.name, ms: a.ms })), summary.total_ms);
    // Sites carry the detail (channel/subreddit/account). The label is the
    // site name (data.site — server/agent-enriched, e.g. "YouTube"); the
    // detail is appended as "site — detail" ONLY when it is a real channel
    // (generic page labels like "Videos"/"Home"/"Live" fold into the plain
    // site row). Rows are grouped by (site, detail) so the same pair never
    // appears twice; hue stays keyed on the site brand.
    const siteRows = new Map(); // site\0detail → merged row
    for (const s of summary.by_site || []) {
      const site = String(s.name || s.domain || "Website").trim();
      const detail = isRealDetail(s.detail, site) ? String(s.detail).trim() : null;
      const key = detail ? `${site}\u0000${detail}` : site;
      let row = siteRows.get(key);
      if (!row) {
        row = {
          name: siteLabel(site, detail),
          sub: s.domain || "",
          ms: 0,
          color: entityColor(site),
          badge: "",
          browsers: [],
        };
        siteRows.set(key, row);
      }
      row.ms += s.ms || 0;
      if (!row.sub) row.sub = s.domain || "";
      for (const b of s.browsers || []) {
        const existing = row.browsers.find((x) => x.browser === b.browser);
        if (existing) existing.ms += b.ms || 0;
        else row.browsers.push({ browser: b.browser, ms: b.ms || 0 });
      }
    }
    const topSites = [...siteRows.values()];
    for (const r of topSites) {
      r.browsers.sort((a, b) => b.ms - a.ms);
      r.badge = r.browsers.length ? r.browsers[0].browser : "";
    }
    topSites.sort((a, b) => b.ms - a.ms);
    renderTopBars($("top-sites"), $("top-sites-total"), topSites, summary.total_ms);
    // Top media playback (by_media — optional): "title — site" rows, capped
    // like the other lists. The card stays hidden when the server predates
    // media (no by_media) or nothing played in the range.
    const mediaRows = (Array.isArray(summary.by_media) ? summary.by_media : []).map((m) => ({
      name: mediaRowLabel(m),
      sub: [String(m.platform || "").trim(), String(m.media_type || "").trim()].filter(Boolean).join(" · "),
      ms: Number(m.ms) || 0,
      color: MEDIA_COLOR,
    }));
    $("card-top-media").hidden = mediaRows.length === 0;
    if (mediaRows.length) {
      renderTopBars($("top-media"), $("top-media-total"), mediaRows, summary.media_ms ?? 0, "media");
    }
    scheduleChart($("week-chart"), () => renderWeekChart($("week-chart"), $("week-summary"), weekRes.days || []));
    renderInsights(insights);
    updateRing();
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
  pollCurrent(true);
}

function weekStartMs() {
  const tz = resolvedTzMin();
  const m = dayStartAt(Date.now(), tz);
  const dow = (new Date(m + tz * 60000).getUTCDay() + 6) % 7;
  return m - dow * DAY_MS;
}

function renderStats(summary) {
  $("stat-tracked").textContent = fmtDur(summary.total_ms);
  $("stat-idle").textContent = fmtDur(summary.idle_ms);
  // Media playback total. media_ms is an optional field (older servers omit
  // it): fmtDur(null) renders "—", never "undefined".
  $("stat-media").textContent = fmtDur(summary.media_ms ?? null);
  const bm = Array.isArray(summary.by_media) ? summary.by_media : [];
  $("stat-media-hint").textContent = bm.length
    ? `${bm.length} title${bm.length === 1 ? "" : "s"} in range`
    : "no playback in range";
  const devs = summary.devices || [];
  $("stat-devices").textContent = String(devs.length);
  $("stat-devices-hint").textContent = devs.length
    ? devs.map((d) => d.hostname || d.id).slice(0, 2).join(", ") + (devs.length > 2 ? ` +${devs.length - 2}` : "")
    : "seen in range";

  const cats = summary.by_category || [];
  const top = cats[0];
  const el = $("stat-topcat");
  if (top) {
    el.textContent = top.name;
    el.style.color = top.color;
    $("stat-topcat-hint").textContent = `${fmtDur(top.ms)} · ${cats.length} categories`;
  } else {
    el.textContent = "—";
    el.style.color = "";
    $("stat-topcat-hint").textContent = "no category data";
  }
}

/** Horizontal time bars for top apps / sites / media. Items: {name, ms, sub?,
 *  color?, badge?, browsers?} — `color` overrides the name-derived hue (sites
 *  key it on the brand even when the label carries a detail); `badge` is the
 *  top browser; `browsers` (per-browser ms split) enrich the tooltip. `unit`
 *  words the total/percentage ("active" by default, "media" for playback). */
function renderTopBars(container, totalEl, items, totalMs, unit = "active") {
  container.innerHTML = "";
  if (!items.length) {
    container.innerHTML = '<p class="empty-row">No activity recorded for this period.</p>';
    totalEl.textContent = "";
    return;
  }
  const top = items.slice(0, 8);
  const max = Math.max(...top.map((i) => i.ms), 1);
  totalEl.textContent = `${fmtDur(totalMs)} ${unit}`;
  for (const item of top) {
    const color = item.color || entityColor(item.name);
    const row = document.createElement("div");
    row.className = "bar-row";
    let tip = `<div class="tt-title"><span class="tt-dot" style="background:${color}"></span>${escHtml(item.name)}</div>`;
    if (item.sub) tip += `<div class="tt-row">${escHtml(item.sub)}</div>`;
    for (const b of item.browsers || []) {
      tip += `<div class="tt-row">${escHtml(b.browser)} · ${fmtDur(b.ms)}</div>`;
    }
    tip += `<div class="tt-row">${fmtDur(item.ms)} · ${totalMs > 0 ? Math.round((item.ms / totalMs) * 100) : 0}% of ${unit}</div>`;
    row.dataset.tip = tip;
    row.innerHTML =
      `<span class="bar-swatch" style="background:${color};color:${color}"></span>` +
      `<span class="bar-label">` +
      `<span class="bar-name">${escHtml(item.name)}</span>` +
      (item.badge ? `<span class="bar-badge">${escHtml(item.badge)}</span>` : "") +
      `</span>` +
      `<span class="bar-track"><span class="bar-fill" style="width:${(item.ms / max) * 100}%;background:linear-gradient(90deg, ${color}, ${color}cc)"></span></span>` +
      `<span class="bar-ms">${fmtDur(item.ms)}</span>`;
    container.appendChild(row);
  }
  if (items.length > top.length) {
    const more = document.createElement("p");
    more.className = "empty-row";
    more.textContent = `+${items.length - top.length} more`;
    container.appendChild(more);
  }
}

// ---------------------------------------------------------------------------
// Timeline band (div segments + adaptive tick labels)
// ---------------------------------------------------------------------------

/** Sequential day band + optional media lane. `mediaEl` (optional) is the
 *  time-positioned lane BELOW the band: playback blocks placed at their true
 *  start/span so overlapping sessions render honestly (the flex strip clips
 *  them at 100%). The lane hides itself when the range has no media segments
 *  (older servers never emit type "media" → lane stays hidden). */
function renderTimelineBand(container, hoursEl, summaryEl, segs, start, end, mediaEl) {
  container.innerHTML = "";
  hoursEl.innerHTML = "";
  const span = Math.max(1, end - start);

  let activeMs = 0;
  let idleMs = 0;
  let mediaMs = 0;
  let mediaCount = 0;
  if (mediaEl) mediaEl.innerHTML = "";

  segs.forEach((s, idx) => {
    const a = Math.max(s.start_ms, start);
    const b = Math.min(s.end_ms, end);
    if (b <= a) return;
    const dur = b - a;
    if (s.type === "idle") idleMs += dur; else activeMs += dur;

    // Media lane: same clamping/percentage math as the main band segments and
    // hour ticks (position = (x - start) / span), so the lane lines up with
    // both. Segments stay in the main lane too (unchanged sequential strip).
    if (s.type === "media" && mediaEl) {
      mediaCount += 1;
      mediaMs += dur;
      const mseg = document.createElement("div");
      mseg.className = "timeline-media-seg";
      mseg.style.left = `${((a - start) / span) * 100}%`;
      mseg.style.width = `${(dur / span) * 100}%`;
      mseg.dataset.tip =
        `<div class="tt-title"><span class="tt-dot" style="background:${MEDIA_COLOR}"></span>${escHtml(s.name)}</div>` +
        `<div class="tt-row">${fmtClock(s.start_ms)} – ${fmtClock(s.end_ms)}</div>` +
        `<div class="tt-row">${fmtDur(dur)} · media playback</div>`;
      mediaEl.appendChild(mseg);
    }

    const color = s.type === "idle" ? IDLE_COLOR : s.color;
    const div = document.createElement("div");
    div.className = "tl-seg";
    div.style.width = `${(dur / span) * 100}%`;
    div.style.background = color;
    div.style.animationDelay = `${Math.min(idx, 20) * 12}ms`;
    div.dataset.tip =
      `<div class="tt-title"><span class="tt-dot" style="background:${color}"></span>${escHtml(s.name)}</div>` +
      `<div class="tt-row">${fmtClock(s.start_ms)} – ${fmtClock(s.end_ms)}</div>` +
      `<div class="tt-row">${fmtDur(dur)} · ${s.type}</div>`;
    container.appendChild(div);
  });

  // Empty media lane → hide it (no empty box under the band).
  if (mediaEl) mediaEl.hidden = mediaCount === 0;

  // Tick labels: hour steps for day-scale ranges, day steps beyond that.
  // Hours/days are computed at the SELECTED tz offset (start is its local midnight).
  const STEP_H = [1, 3, 6, 12];
  const spanH = span / 3600000;
  if (spanH <= 30) {
    const stepH = STEP_H.find((h) => spanH / h <= 10) || 12;
    for (let h = 0; h * 3600000 <= span; h += stepH) {
      const tick = document.createElement("span");
      tick.className = "tl-hour";
      tick.style.left = `${((h * 3600000) / span) * 100}%`;
      tick.textContent = `${pad2(new Date(start + h * 3600000 + resolvedTzMin() * 60000).getUTCHours())}:00`;
      hoursEl.appendChild(tick);
    }
  } else {
    let d = dayStartAt(start, resolvedTzMin());
    if (d < start) d += DAY_MS;
    const stepDays = spanH / 24 <= 14 ? 1 : spanH / 24 <= 30 ? 2 : 7;
    while (d <= end) {
      const tick = document.createElement("span");
      tick.className = "tl-hour";
      tick.style.left = `${((d - start) / span) * 100}%`;
      tick.textContent = fmtDateShort(d);
      hoursEl.appendChild(tick);
      d += stepDays * DAY_MS; // consecutive midnights are exactly DAY apart
    }
  }

  if (summaryEl) {
    // Media count/duration term only when playback actually happened (media
    // time is part of "active" — the term makes the split visible).
    const mediaTerm = mediaCount ? ` · ${mediaCount} media · ${fmtDur(mediaMs)}` : "";
    summaryEl.textContent = segs.length
      ? `${segs.length} activities · ${fmtDur(activeMs)} active · ${fmtDur(idleMs)} idle${mediaTerm}`
      : "No activity recorded for this range.";
  }
}

// ---------------------------------------------------------------------------
// Week mini-chart (stacked columns by category) + insights card
// ---------------------------------------------------------------------------

function renderWeekChart(container, summaryEl, days) {
  container.innerHTML = "";
  if (!days.length) {
    container.innerHTML = '<p class="empty-row">No data for this week yet.</p>';
    if (summaryEl) summaryEl.textContent = "";
    return;
  }
  const max = Math.max(...days.map((d) => d.total_ms), 1);
  let weekTotal = 0;
  for (const day of days) {
    weekTotal += day.total_ms;
    const col = document.createElement("div");
    col.className = "wb-col";

    const val = document.createElement("span");
    val.className = "wb-val";
    val.textContent = day.total_ms > 0 ? fmtDurShort(day.total_ms) : "";
    col.appendChild(val);

    const stack = document.createElement("div");
    stack.className = "wb-stack";
    stack.style.height = `${Math.max(2, (day.total_ms / max) * 100)}%`;
    if (!day.total_ms) stack.style.background = "var(--surface-2)";
    for (const c of day.by_category || []) {
      const seg = document.createElement("div");
      seg.className = "wb-seg";
      seg.style.height = `${(c.ms / Math.max(day.total_ms, 1)) * 100}%`;
      seg.style.background = c.color;
      seg.dataset.tip = `<div class="tt-title"><span class="tt-dot" style="background:${c.color}"></span>${escHtml(c.name)}</div><div class="tt-row">${fmtDateShort(day.day_ms_date)} · ${fmtDur(c.ms)}</div>`;
      stack.appendChild(seg);
    }
    col.appendChild(stack);

    const label = document.createElement("span");
    label.className = "wb-label";
    // Weekday at the selected offset (day_ms_date is that day's local midnight).
    label.textContent = ["S", "M", "T", "W", "T", "F", "S"][new Date(day.day_ms_date + resolvedTzMin() * 60000).getUTCDay()];
    col.appendChild(label);
    container.appendChild(col);
  }
  if (summaryEl) {
    const peak = days.reduce((a, b) => (b.total_ms > a.total_ms ? b : a), days[0]);
    summaryEl.textContent = `${fmtDur(weekTotal)} active this week · peak ${fmtDateShort(peak.day_ms_date)} (${fmtDurShort(peak.total_ms)})`;
  }
}

function renderInsights(ins) {
  const box = $("insights");
  const t = ins.totals || {};
  const deltas = ins.deltas_vs_prev || {};
  const deltaHtml = (d) => {
    if (!d || !d.delta_ms) return '<span class="muted" style="font-size:12px">flat vs prev</span>';
    const up = d.delta_ms > 0;
    return `<span class="${up ? "delta-up" : "delta-down"}">${up ? "▲" : "▼"} ${fmtDur(Math.abs(d.delta_ms))} vs prev week</span>`;
  };

  const focusChips = (ins.best_focus_hours || [])
    .map((h) => `<span class="focus-hour">${pad2(h.hour)}:00–${pad2((h.hour + 1) % 24)}:00 · ${fmtDurShort(h.ms)}</span>`)
    .join("");

  const catChips = (ins.top_categories || [])
    .map((c) => `<span class="cat-chip" style="--cat-color:${escHtml(c.color)}">${escHtml(c.name)} · ${fmtDurShort(c.ms)}</span>`)
    .join(" ");

  // Top media playback sessions (top_media — optional): the section is skipped
  // entirely on older servers / when nothing played, so no empty "—" block.
  const mediaChips = (Array.isArray(ins.top_media) ? ins.top_media : [])
    .map((m) => `<span class="media-chip">${escHtml(mediaRowLabel(m))} · ${fmtDurShort(m.ms ?? 0)}</span>`)
    .join(" ");
  const mediaSection = mediaChips
    ? `<div>
      <span class="k muted" style="font-size:12px">Top media</span>
      <div class="focus-hours">${mediaChips}</div>
    </div>`
    : "";

  box.innerHTML = `
    <div class="insight-grid">
      <div class="insight-item"><span class="k">Active</span><span class="v">${fmtDur(t.tracked_ms)}</span>${deltaHtml(deltas.tracked_ms)}</div>
      <div class="insight-item"><span class="k">Idle</span><span class="v">${fmtDur(t.idle_ms)}</span>${deltaHtml(deltas.idle_ms)}</div>
      <div class="insight-item"><span class="k">Media</span><span class="v">${fmtDur(t.media_ms ?? null)}</span>${deltaHtml(deltas.media_ms)}</div>
      <div class="insight-item"><span class="k">Days tracked</span><span class="v">${t.days_tracked ?? 0}</span><span class="muted" style="font-size:12px">this week</span></div>
    </div>
    <div>
      <span class="k muted" style="font-size:12px">Best focus hours</span>
      <div class="focus-hours">${focusChips || '<span class="muted" style="font-size:13px">Not enough data yet.</span>'}</div>
    </div>
    <div>
      <span class="k muted" style="font-size:12px">Top categories</span>
      <div class="focus-hours">${catChips || '<span class="muted" style="font-size:13px">—</span>'}</div>
    </div>
    ${mediaSection}
    <div class="insight-item"><span class="k">Distracting time (rules marked distracting)</span><span class="v">${fmtDur(ins.distraction_ms)}</span></div>
  `;
}

// ---------------------------------------------------------------------------
// Live current activity (hero card) — polled every 5 s, ticks locally every s
// ---------------------------------------------------------------------------

/** Display-only fallback detail for the hero: when /current's detail is
 *  null/empty (the extractor found nothing on this page), look up the overview
 *  summary's by_site rows for the same site — matching cur.domain (or
 *  cur.site) — and return the detail of the row with the most tracked ms (the
 *  site's dominant / most recent detail). Returns "" when nothing matches, so
 *  the hero renders the plain site. Stored data is never altered — display
 *  only. */
function heroFallbackDetail(cur) {
  const summary = state.cache.overviewSummary;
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

/** Elapsed ms for a /current.media session: the server-capped duration at
 *  fetch time plus the local delta since the response arrived, so the chip
 *  ticks smoothly between 5 s polls (same softening idea as the hero timer). */
function mediaChipElapsed(c) {
  const m = c && c.media;
  if (!m || typeof m !== "object") return 0;
  const base = Number(m.duration_ms) || 0;
  // currentAt is 0 until the first /current lands — no delta then.
  const delta = state.currentAt ? Math.max(0, Date.now() - state.currentAt) : 0;
  return base + delta;
}

/** "Now playing" chip: the ADDITIVE media session from /current.media — shown
 *  alongside the browsing/app entry, never replacing it. Hidden when the field
 *  is absent (older servers / no running session) so nothing renders stale. */
function renderMediaChip(c) {
  const chip = $("hero-media");
  if (!chip) return;
  const m = c && c.media;
  if (!m || typeof m !== "object") {
    chip.hidden = true;
    chip.textContent = "";
    chip.removeAttribute("data-tip");
    return;
  }
  const title = String(m.title || "").trim();
  const site = String(m.site || "").trim();
  const label = title || site || "Media";
  const parts = [label];
  if (site && site !== label) parts.push(site);
  parts.push(fmtDur(mediaChipElapsed(c)));
  chip.hidden = false;
  chip.textContent = parts.join(" · ");
  const meta = [String(m.platform || "").trim(), String(m.media_type || "").trim()].filter(Boolean).join(" · ");
  chip.dataset.tip =
    `<div class="tt-title"><span class="tt-dot" style="background:${MEDIA_COLOR}"></span>${escHtml(label)}</div>` +
    (site ? `<div class="tt-row">${escHtml(site)}</div>` : "") +
    (meta ? `<div class="tt-row">${escHtml(meta)}</div>` : "") +
    `<div class="tt-row">playing ${fmtDur(mediaChipElapsed(c))}</div>`;
}

async function pollCurrent(force = false) {
  if (!state.user) return;
  if (!force && state.page !== "overview") return;
  try {
    const c = await api("/api/v2/current");
    state.current = c;
    state.currentAt = Date.now();
    renderHero(c);
  } catch (e) {
    if (e.status !== 401 && force) toast(e.message, true);
  }
}

function renderHero(c) {
  const card = $("hero-card");
  const nameEl = $("hero-name");
  const subEl = $("hero-sub");
  const kindEl = $("hero-kind");
  const catEl = $("hero-category");
  const browserEl = $("hero-browser");
  const devEl = $("hero-device");

  let color = IDLE_COLOR;
  let name = "No activity recorded";
  let sub = "Start using your computer — the agent reports within seconds.";
  let kind = "—";
  let catName = null;

  if (c && c.type === "idle") {
    kind = "Idle";
    name = "Idle";
    sub = `No input for ${fmtDur(c.duration_ms)} · since ${fmtClock(c.since_ms)}`;
    color = IDLE_COLOR;
    browserEl.hidden = true;
  } else if (c && c.type) {
    const rule = categoryFor(c);
    if (c.type === "browser") {
      // Site + detail (channel/subreddit/account): "YouTube — LTT". The detail
      // is appended ONLY when it is a real channel — generic page labels
      // ("Videos"/"Home"/"Live") are page chrome, not entities, so the hero
      // shows the plain site for those.
      const site = c.site || c.domain || "Website";
      // Display-only fallback: when /current's detail is null/empty, borrow
      // the site's detail from the summary's by_site rows (most tracked ms
      // wins) so the hero still shows "YouTube — <channel>". No match → the
      // plain site. Stored data untouched.
      const detail = c.detail != null && String(c.detail).trim() !== ""
        ? c.detail
        : heroFallbackDetail(c);
      name = siteLabel(site, detail);
      kind = "Website";
      sub = c.title || c.url || c.domain || "";
      color = rule ? rule.color : entityColor(site);
    } else if (c.type === "media") {
      // Media MAIN entry: the latest tracked event IS a playback session
      // (server maps the media bucket to type "media"). The additive
      // /current.media chip is separate — it may be absent (session ended).
      name = String(c.title || "").trim() || String(c.site || "").trim() || "Media";
      kind = "Media";
      sub = String(c.site || "").trim() || String(c.domain || "").trim();
      color = rule ? rule.color : MEDIA_COLOR;
    } else {
      // App activities use data.app — the SAME field top-apps aggregates, so
      // the hero name and the top-apps name always agree.
      name = c.app || "App";
      kind = "App";
      sub = c.title || c.url || c.domain || "";
      color = rule ? rule.color : entityColor(name);
    }
    if (rule) catName = rule.name;
    if (c.browser) {
      browserEl.hidden = false;
      browserEl.textContent = c.browser;
    } else {
      browserEl.hidden = true;
    }
  } else {
    browserEl.hidden = true;
  }

  card.style.setProperty("--hero-color", color);
  kindEl.textContent = kind;
  kindEl.className = `chip${kind === "—" ? " chip-muted" : ""}`;
  nameEl.textContent = name;
  subEl.textContent = sub;
  renderMediaChip(c);

  if (catName) {
    catEl.hidden = false;
    catEl.style.setProperty("--cat-color", color);
    catEl.textContent = catName;
  } else {
    catEl.hidden = true;
  }
  devEl.textContent = c && c.device ? `device ${c.device.slice(0, 8)}` : "";

  const playing = c && c.media && String(c.media.title || "").trim();
  card.setAttribute("aria-label",
    `Current activity: ${name}${catName ? `, category ${catName}` : ""}${c && c.browser ? `, browser ${c.browser}` : ""}${playing ? `, now playing ${playing}` : ""}. Elapsed timer below; ring shows the share of the selected period that is active (idle excluded).`);

  updateRing();
  tickTimer();
}

const RING_C = 2 * Math.PI * 52; // r=52 in the 120-viewBox SVG

function updateRing() {
  const ring = $("ring-progress");
  const summary = state.cache.overviewSummary;
  let pct = 0;
  if (summary && summary.end_ms > summary.start_ms) {
    pct = Math.min(1, (summary.total_ms || 0) / (summary.end_ms - summary.start_ms));
  }
  ring.setAttribute("stroke-dasharray", String(RING_C));
  ring.setAttribute("stroke-dashoffset", String(RING_C * (1 - pct)));
}

function tickTimer() {
  // "Now playing" elapsed ticks too — media keeps playing while the main
  // entry is idle/null, so this runs before the main timer's early return.
  renderMediaChip(state.current);
  const c = state.current;
  const el = $("hero-timer");
  if (!c || !c.type || c.since_ms == null) {
    el.textContent = "--:--:--";
    return;
  }
  const elapsed = Date.now() - c.since_ms;
  // Stale-web softening (§20 audit): a CLOSED activity (open:false — a recorded
  // row, e.g. a stale web row from a device that stopped reporting) must not
  // keep ticking forever; show its recorded extent instead. OPEN segments (the
  // server's dur-0 agent rows) tick continuously from since_ms. Older servers
  // without the `open` field keep ticking (backward compatible).
  const shown = c.open === false ? Math.max(0, Math.min(elapsed, c.duration_ms || 0)) : elapsed;
  el.textContent = fmtTimer(shown);
}

// ---------------------------------------------------------------------------
// Analytics view — filters feed every chart the contract allows
// (browser + detail_kind are server-side query params on every endpoint)
// ---------------------------------------------------------------------------

async function loadAnalytics() {
  const [start, end] = periodRange();

  // Filter options come from an unfiltered summary + device list.
  try {
    const summary = await api(`/api/v2/summary${qs({ start_ms: start, end_ms: end })}`);
    populateFilterOptions(summary);
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
  try {
    const devs = await api("/api/v2/devices");
    populateDeviceOptions(devs.devices || []);
  } catch { /* options stay as-is */ }

  renderFilterChips();
  syncFilterInputs();
  await Promise.all([loadTrend(), loadDaily(), loadHeatmap(), loadTreemap(), loadAnalyticsTimeline()]);
}

function populateFilterOptions(summary) {
  fillSelect($("filter-app"), (summary.by_app || []).map((a) => ({ value: a.name, label: a.name })), "All apps", state.filters.app);
  fillSelect($("filter-site"), (summary.by_site || []).map((s) => ({ value: s.name, label: s.name })), "All sites", state.filters.site);
  // Browser options from the per-browser totals (data.browser shipped by extensions).
  fillSelect($("filter-browser"), (summary.by_browser || []).map((b) => ({ value: b.browser, label: b.browser })), "All browsers", state.filters.browser);
  // Detail-kind options = the kinds actually present (channel/subreddit/account).
  const kinds = [...new Set((summary.by_site || []).map((s) => s.detail_kind).filter(Boolean))];
  fillSelect($("filter-detail"), kinds.map((k) => ({ value: k, label: k.charAt(0).toUpperCase() + k.slice(1) })), "All details", state.filters.detail);
  const catNames = [...state.rules.map((r) => r.name), "Uncategorized"];
  fillSelect($("filter-category"), catNames.map((n) => ({ value: n, label: n })), "All categories", state.filters.category);
}

function populateDeviceOptions(devices) {
  state.devices = devices; // feeds resolvedTzMin (day labels follow the device filter)
  const pairs = devices.map((d) => ({
    value: d.id,
    label: (d.hostname || d.id.slice(0, 8)) + (d.enabled === false ? " (off)" : ""),
  }));
  fillSelect($("filter-device"), pairs, "All devices", state.filters.device);
}

function fillSelect(sel, items, allLabel, current) {
  sel.innerHTML = "";
  const all = document.createElement("option");
  all.value = "";
  all.textContent = allLabel;
  sel.appendChild(all);
  for (const it of items) {
    const opt = document.createElement("option");
    opt.value = it.value;
    opt.textContent = it.label;
    sel.appendChild(opt);
  }
  if (current && items.some((it) => it.value === current)) {
    sel.value = current;
  } else if (current) {
    // Keep an active filter visible even when it's missing from the option list.
    const opt = document.createElement("option");
    opt.value = current;
    opt.textContent = current;
    sel.appendChild(opt);
    sel.value = current;
  } else {
    sel.value = "";
  }
}

function syncFilterInputs() {
  $("filter-app").value = state.filters.app;
  $("filter-site").value = state.filters.site;
  $("filter-browser").value = state.filters.browser;
  $("filter-detail").value = state.filters.detail;
  $("filter-category").value = state.filters.category;
  $("filter-device").value = state.filters.device;
  $("filter-q").value = state.filters.q;
}

function renderFilterChips() {
  const box = $("filter-chips");
  box.innerHTML = "";
  const f = state.filters;
  const entries = [
    ["app", "App", f.app], ["site", "Site", f.site], ["browser", "Browser", f.browser],
    ["detail", "Detail", f.detail], ["category", "Category", f.category],
    ["device", "Device", f.device], ["q", "Search", f.q],
  ].filter(([, , v]) => v);
  if (!entries.length) return;
  for (const [key, label, value] of entries) {
    const chip = document.createElement("span");
    chip.className = "filter-chip";
    chip.innerHTML = `${label}: ${escHtml(value)} <button type="button" aria-label="Remove ${label} filter">&#10005;</button>`;
    chip.querySelector("button").addEventListener("click", () => {
      state.filters[key] = "";
      syncFilterInputs();
      renderFilterChips();
      syncHash();
      loadAnalytics();
    });
    box.appendChild(chip);
  }
  const clear = document.createElement("button");
  clear.type = "button";
  clear.className = "chip-clear";
  clear.textContent = "Clear all";
  clear.addEventListener("click", () => {
    state.filters = { app: "", site: "", category: "", device: "", q: "", browser: "", detail: "" };
    syncFilterInputs();
    renderFilterChips();
    syncHash();
    loadAnalytics();
  });
  box.appendChild(clear);
}

function initAnalyticsFilters() {
  const onChange = (key) => (e) => {
    state.filters[key] = e.target.value;
    renderFilterChips();
    syncHash();
    loadAnalytics();
  };
  $("filter-app").addEventListener("change", onChange("app"));
  $("filter-site").addEventListener("change", onChange("site"));
  $("filter-browser").addEventListener("change", onChange("browser"));
  $("filter-detail").addEventListener("change", onChange("detail"));
  $("filter-category").addEventListener("change", onChange("category"));
  $("filter-device").addEventListener("change", onChange("device"));
  $("filter-q").addEventListener("input", debounce(onChange("q"), 400));
  $("export-json").addEventListener("click", () => downloadExport("json"));
  $("export-csv").addEventListener("click", () => downloadExport("csv"));

  const granTabs = $("granularity-tabs");
  granTabs.addEventListener("click", (e) => {
    const btn = e.target.closest("button[data-gran]");
    if (!btn) return;
    state.granularity = btn.dataset.gran;
    for (const b of granTabs.querySelectorAll("button")) b.setAttribute("aria-pressed", String(b === btn));
    syncHash();
    loadTrend();
  });
}

async function loadTrend() {
  const [start, end] = periodRange();
  const f = state.filters;
  try {
    const r = await api(`/api/v2/analytics/trends${qs({ start_ms: start, end_ms: end, granularity: state.granularity, category: f.category || undefined, device: f.device || undefined, browser: f.browser || undefined, detail_kind: f.detail || undefined })}`);
    state.cache.trend = { periods: r.periods || [], granularity: r.granularity };
    scheduleChart($("trend-chart"), () => renderTrendArea($("trend-chart"), $("trend-summary"), r.periods || [], r.granularity));
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

async function loadDaily() {
  const [start, end] = periodRange();
  const f = state.filters;
  try {
    const r = await api(`/api/v2/analytics/daily${qs({ start_ms: start, end_ms: end, category: f.category || undefined, device: f.device || undefined, browser: f.browser || undefined, detail_kind: f.detail || undefined })}`);
    state.cache.daily = { days: r.days || [] };
    scheduleChart($("daily-chart"), () => renderStackedDaily($("daily-chart"), $("daily-legend"), $("daily-summary"), r.days || []));
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

async function loadHeatmap() {
  const [start, end] = periodRange();
  const f = state.filters;
  try {
    const r = await api(`/api/v2/analytics/heatmap${qs({ start_ms: start, end_ms: end, device: f.device || undefined, browser: f.browser || undefined, detail_kind: f.detail || undefined })}`);
    state.cache.heatmap = { days: r.days || [] };
    scheduleChart($("heatmap-chart"), () => renderHeatmap($("heatmap-chart"), r.days || []));
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

async function loadTreemap() {
  const [start, end] = periodRange();
  const f = state.filters;
  try {
    const r = await api(`/api/v2/analytics/sunburst${qs({ start_ms: start, end_ms: end, device: f.device || undefined, browser: f.browser || undefined, detail_kind: f.detail || undefined })}`);
    state.cache.tree = { raw: r.tree || [] };
    scheduleChart($("treemap-chart"), () => renderTreemap($("treemap-chart"), $("treemap-legend"), filterTree(r.tree || [])));
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

async function loadAnalyticsTimeline() {
  const [start, end] = periodRange();
  const f = state.filters;
  try {
    const r = await api(`/api/v2/timeline${qs({ start_ms: start, end_ms: end, device: f.device || undefined, category: f.category || undefined, browser: f.browser || undefined, detail_kind: f.detail || undefined })}`);
    state.cache.atimeline = { segs: r.intervals || [], start: r.start_ms, end: r.end_ms };
    scheduleChart($("analytics-timeline"), () => renderTimelineBand($("analytics-timeline"), $("analytics-timeline-hours"), $("analytics-timeline-summary"),
      filterSegments(r.intervals || []), r.start_ms, r.end_ms, $("analytics-timeline-media")));
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

/** Client-side app/site/keyword filter over timeline segments (name match).
 *  Media segments carry no app/site dimension on the wire, so they survive the
 *  app/site filters (the media lane must not vanish under an unrelated filter)
 *  and match the keyword search by title — like every other segment type. */
function filterSegments(segs) {
  const f = state.filters;
  if (!f.app && !f.site && !f.q) return segs;
  return segs.filter((s) => {
    const n = String(s.name).toLowerCase();
    if (s.type === "media") return !f.q || n.includes(f.q.toLowerCase());
    if (f.app && !(s.type === "app" && n === f.app.toLowerCase())) return false;
    if (f.site && !(s.type === "browser" && n === f.site.toLowerCase())) return false;
    if (f.q && !n.includes(f.q.toLowerCase())) return false;
    return true;
  });
}

/** Client-side filter over the sunburst tree (category → children). */
function filterTree(tree) {
  const f = state.filters;
  if (!f.category && !f.app && !f.site && !f.q) return tree;
  const out = [];
  for (const cat of tree) {
    if (f.category && cat.name.toLowerCase() !== f.category.toLowerCase()) continue;
    let children = cat.children || [];
    if (f.app) children = children.filter((c) => c.name.toLowerCase() === f.app.toLowerCase());
    if (f.site) children = children.filter((c) => c.name.toLowerCase() === f.site.toLowerCase());
    if (f.q) {
      const q = f.q.toLowerCase();
      const catHit = cat.name.toLowerCase().includes(q);
      children = children.filter((c) => catHit || c.name.toLowerCase().includes(q));
    }
    const ms = children.reduce((s, c) => s + (c.ms || 0), 0);
    if (!children.length && !f.q) continue; // category empty after filtering
    out.push({ ...cat, children, ms: children.length ? ms : cat.ms });
  }
  return out.sort((a, b) => (b.ms || 0) - (a.ms || 0));
}

// ---------------------------------------------------------------------------
// Charts — hand-rolled SVG / DOM
// ---------------------------------------------------------------------------

/** Trend area chart with gradient fill + hover crosshair. */
function renderTrendArea(container, summaryEl, periods, granularity) {
  container.innerHTML = "";
  if (!periods.length) {
    container.innerHTML = '<p class="empty-row">No data for this range.</p>';
    if (summaryEl) summaryEl.textContent = "";
    return;
  }

  const W = Math.max(320, container.clientWidth || 600);
  const H = 210;
  const padL = 46, padR = 14, padT = 12, padB = 26;
  const innerW = W - padL - padR;
  const innerH = H - padT - padB;

  const totals = periods.map((p) => p.total_ms || 0);
  const maxMs = Math.max(...totals, 1);
  const n = periods.length;
  const xAt = (i) => padL + (n === 1 ? innerW / 2 : (i * innerW) / (n - 1));
  const yAt = (ms) => padT + innerH - (ms / maxMs) * innerH;

  const svg = svgEl("svg", { viewBox: `0 0 ${W} ${H}`, width: W, height: H, role: "img" });
  svg.setAttribute("aria-label", `Active time per ${granularity}, ${n} periods`);

  // Gradient fill under the line.
  const defs = svgEl("defs");
  const grad = svgEl("linearGradient", { id: "trend-grad", x1: "0", y1: "0", x2: "0", y2: "1" });
  grad.appendChild(svgEl("stop", { offset: "0%", "stop-color": "#818cf8", "stop-opacity": "0.35" }));
  grad.appendChild(svgEl("stop", { offset: "100%", "stop-color": "#818cf8", "stop-opacity": "0" }));
  defs.appendChild(grad);
  svg.appendChild(defs);

  // Horizontal gridlines + y labels.
  for (let g = 0; g <= 4; g++) {
    const ms = (maxMs * g) / 4;
    const y = yAt(ms);
    svg.appendChild(svgEl("line", { x1: padL, y1: y, x2: W - padR, y2: y, class: "grid-line" }));
    const label = svgEl("text", { x: padL - 8, y: y + 4, "text-anchor": "end", class: "axis-label" });
    label.textContent = fmtDurShort(ms);
    svg.appendChild(label);
  }

  // Area + line paths.
  let linePath = "";
  periods.forEach((p, i) => {
    linePath += `${i === 0 ? "M" : "L"}${xAt(i).toFixed(1)},${yAt(p.total_ms || 0).toFixed(1)} `;
  });
  const areaPath = `${linePath}L${xAt(n - 1).toFixed(1)},${padT + innerH} L${xAt(0).toFixed(1)},${padT + innerH} Z`;
  svg.appendChild(svgEl("path", { d: areaPath, fill: "url(#trend-grad)", stroke: "none" }));
  svg.appendChild(svgEl("path", { d: linePath.trim(), fill: "none", stroke: "#818cf8", "stroke-width": "2", "stroke-linejoin": "round" }));

  // X labels: first / middle / last period.
  const labelIdx = [...new Set([0, Math.floor((n - 1) / 2), n - 1])];
  for (const i of labelIdx) {
    const d = new Date(periods[i].period_start_ms + resolvedTzMin() * 60000);
    const text = svgEl("text", { x: xAt(i), y: H - 8, "text-anchor": i === 0 ? "start" : i === n - 1 ? "end" : "middle", class: "axis-label" });
    text.textContent = granularity === "month"
      ? `${MONTHS[d.getUTCMonth()]} ${d.getUTCFullYear()}`
      : fmtDateShort(periods[i].period_start_ms);
    svg.appendChild(text);
  }

  // Crosshair (hidden until hover).
  const cross = svgEl("g", { style: "display:none" });
  const crossLine = svgEl("line", { y1: padT, y2: padT + innerH, stroke: "#94a3b8", "stroke-width": "1", "stroke-dasharray": "3 3" });
  const crossDot = svgEl("circle", { r: "4", fill: "#818cf8", stroke: "#0F172A", "stroke-width": "2" });
  cross.appendChild(crossLine);
  cross.appendChild(crossDot);
  svg.appendChild(cross);

  // Hover capture overlay.
  const overlay = svgEl("rect", { x: padL, y: padT, width: innerW, height: innerH, fill: "transparent" });
  overlay.addEventListener("mousemove", (e) => {
    const rect = svg.getBoundingClientRect();
    const mx = ((e.clientX - rect.left) / rect.width) * W;
    let i = n === 1 ? 0 : Math.round(((mx - padL) / innerW) * (n - 1));
    i = Math.max(0, Math.min(n - 1, i));
    const p = periods[i];
    cross.style.display = "";
    crossLine.setAttribute("x1", xAt(i));
    crossLine.setAttribute("x2", xAt(i));
    crossDot.setAttribute("cx", xAt(i));
    crossDot.setAttribute("cy", yAt(p.total_ms || 0));
    const d = new Date(p.period_start_ms);
    const cats = Object.entries(p.by_category || {}).sort((a, b) => b[1] - a[1]).slice(0, 3)
      .map(([name, ms]) => `<div class="tt-row">${escHtml(name)} · ${fmtDur(ms)}</div>`).join("");
    showTip(
      `<div class="tt-title"><span class="tt-dot" style="background:#818cf8"></span>${fmtDateShort(p.period_start_ms)}</div>` +
      `<div class="tt-row">Active: ${fmtDur(p.total_ms || 0)}</div>${cats}`,
      e.clientX, e.clientY);
  });
  overlay.addEventListener("mouseleave", () => { cross.style.display = "none"; hideTip(); });
  svg.appendChild(overlay);

  container.appendChild(svg);

  if (summaryEl) {
    const peak = periods.reduce((a, b) => ((b.total_ms || 0) > (a.total_ms || 0) ? b : a), periods[0]);
    const avg = totals.reduce((s, v) => s + v, 0) / n;
    summaryEl.textContent = `${n} ${granularity} periods · peak ${fmtDateShort(peak.period_start_ms)} (${fmtDurShort(peak.total_ms || 0)}) · avg ${fmtDurShort(avg)} per ${granularity}`;
  }
}

/** Stacked daily bars (div columns) + category legend. */
function renderStackedDaily(container, legendEl, summaryEl, days) {
  container.innerHTML = "";
  legendEl.innerHTML = "";
  if (!days.length) {
    container.innerHTML = '<p class="empty-row">No data for this range.</p>';
    if (summaryEl) summaryEl.textContent = "";
    return;
  }

  const max = Math.max(...days.map((d) => d.total_ms), 1);
  const wrap = document.createElement("div");
  wrap.className = "stacked-bars";

  let grandTotal = 0;
  const catTotals = new Map();
  for (const day of days) {
    grandTotal += day.total_ms;
    for (const c of day.by_category || []) {
      catTotals.set(c.name, { color: c.color, ms: (catTotals.get(c.name)?.ms || 0) + c.ms });
    }

    const col = document.createElement("div");
    col.className = "sb-col";
    const stack = document.createElement("div");
    stack.className = "sb-stack";
    stack.style.height = `${Math.max(day.total_ms ? 2 : 1, (day.total_ms / max) * 100)}%`;
    if (!day.total_ms) stack.style.background = "var(--surface-2)";
    for (const c of day.by_category || []) {
      const seg = document.createElement("div");
      seg.className = "sb-seg";
      seg.style.height = `${(c.ms / Math.max(day.total_ms, 1)) * 100}%`;
      seg.style.background = c.color;
      seg.dataset.tip = `<div class="tt-title"><span class="tt-dot" style="background:${c.color}"></span>${escHtml(c.name)}</div><div class="tt-row">${fmtDateShort(day.day_ms_date)} · ${fmtDur(c.ms)}</div>`;
      stack.appendChild(seg);
    }
    col.appendChild(stack);
    wrap.appendChild(col);
  }
  container.appendChild(wrap);

  // Axis: first / middle / last day labels (flex space-between).
  const axis = document.createElement("div");
  axis.className = "sb-axis";
  const idxs = days.length >= 3 ? [0, Math.floor((days.length - 1) / 2), days.length - 1] : [0, days.length - 1];
  axis.innerHTML = idxs.map((i) => `<span>${fmtDateShort(days[i].day_ms_date)}</span>`).join("");
  container.appendChild(axis);

  // Legend with totals (text labels — never color alone).
  const cats = [...catTotals.entries()].sort((a, b) => b[1].ms - a[1].ms).slice(0, 12);
  for (const [name, info] of cats) {
    const item = document.createElement("span");
    item.className = "legend-item";
    item.innerHTML = `<span class="swatch" style="background:${info.color};box-shadow:0 0 5px ${info.color}"></span>${escHtml(name)} · ${fmtDur(info.ms)}`;
    legendEl.appendChild(item);
  }

  if (summaryEl) {
    const peak = days.reduce((a, b) => (b.total_ms > a.total_ms ? b : a), days[0]);
    summaryEl.textContent = `${fmtDur(grandTotal)} active · ${days.length} days · peak ${fmtDateShort(peak.day_ms_date)} (${fmtDurShort(peak.total_ms)})`;
  }
}

/** Calendar heatmap — weeks × days grid, indigo ramp by intensity. */
function renderHeatmap(container, days) {
  container.innerHTML = "";
  if (!days.length) {
    container.innerHTML = '<p class="empty-row">No data for this range.</p>';
    return;
  }

  const CELL = 13, GAP = 3, STEP = CELL + GAP;
  const TOP = 16, LEFT = 30;

  // Column index per cell: weeks since the Monday before the first day. The
  // server's `date` strings are already calendar dates at the selected offset —
  // pure UTC arithmetic keeps the grid self-consistent regardless of viewer tz.
  const parseDate = (s) => {
    const [y, m, d] = s.split("-").map(Number);
    return Date.UTC(y, m - 1, d);
  };
  const first = parseDate(days[0].date);
  const firstDow = (new Date(first).getUTCDay() + 6) % 7; // Monday = 0
  const firstMonday = first - firstDow * 7 * DAY_MS;
  const cols = days.map((d) => {
    const ms = parseDate(d.date);
    return { d, dt: new Date(ms), dow: (new Date(ms).getUTCDay() + 6) % 7, col: Math.round((ms - firstMonday) / (7 * DAY_MS)) };
  });
  const nCols = Math.max(...cols.map((c) => c.col)) + 1;

  const W = LEFT + nCols * STEP;
  const H = TOP + 7 * STEP;
  const svg = svgEl("svg", { viewBox: `0 0 ${W} ${H}`, width: W, height: H, role: "img" });
  svg.setAttribute("aria-label", `Calendar heatmap of active time across ${days.length} days`);
  svg.style.maxWidth = "100%";

  // Weekday labels (Mon / Wed / Fri).
  for (const [row, label] of [[0, "Mon"], [2, "Wed"], [4, "Fri"]]) {
    const t = svgEl("text", { x: LEFT - 6, y: TOP + row * STEP + CELL - 2, "text-anchor": "end", class: "axis-label" });
    t.textContent = label;
    svg.appendChild(t);
  }

  // Month labels where the month changes within a column.
  let lastMonth = -1;
  for (const c of cols) {
    const m = c.dt.getUTCMonth();
    if (m !== lastMonth && c.dow === 0) {
      const t = svgEl("text", { x: LEFT + c.col * STEP, y: TOP - 5, class: "axis-label" });
      t.textContent = MONTHS[m];
      svg.appendChild(t);
      lastMonth = m;
    }
  }

  // Ramp: #1E293B → #4338CA → #818CF8 → #C7D2FE by intensity.
  const ramp = [[30, 41, 59], [67, 56, 202], [129, 140, 248], [199, 210, 254]];
  function rampColor(intensity) {
    if (intensity <= 0) return "rgb(30,41,59)";
    const t = Math.min(1, intensity);
    const seg = Math.min(2, Math.floor(t * 3));
    const local = t * 3 - seg;
    const a = ramp[seg], b = ramp[seg + 1];
    const mix = a.map((v, i) => Math.round(v + (b[i] - v) * local));
    return `rgb(${mix.join(",")})`;
  }

  for (const c of cols) {
    const rect = svgEl("rect", {
      x: LEFT + c.col * STEP,
      y: TOP + c.dow * STEP,
      width: CELL, height: CELL,
      rx: 2.5,
      class: "hm-cell",
      fill: rampColor(c.d.intensity || 0),
      stroke: "rgba(255,255,255,0.05)",
      "stroke-width": "0.5",
    });
    rect.dataset.tip = `<div class="tt-title">${escHtml(c.d.date)}</div><div class="tt-row">Active: ${fmtDur(c.d.total_ms || 0)}</div>`;
    svg.appendChild(rect);
  }

  container.appendChild(svg);
}

/** Squarified treemap layout (classic greedy row algorithm). */
function squarify(items, x, y, w, h) {
  const rects = [];
  const total = items.reduce((s, it) => s + it.value, 0);
  if (total <= 0 || w <= 0 || h <= 0 || !items.length) return rects;
  const scale = (w * h) / total;
  const areas = items.map((it) => it.value * scale);

  const worst = (row, side) => {
    if (!row.length) return Infinity;
    const sum = row.reduce((a, b) => a + b, 0);
    const mx = Math.max(...row), mn = Math.min(...row);
    const s2 = sum * sum, side2 = side * side;
    return Math.max((side2 * mx) / s2, s2 / (side2 * mn));
  };

  let i = 0;
  while (i < items.length) {
    const side = Math.min(w, h);
    const row = [];
    const rowAreas = [];
    let j = i;
    while (j < areas.length) {
      const cand = rowAreas.concat(areas[j]);
      if (!row.length || worst(cand, side) <= worst(rowAreas, side)) {
        row.push(items[j]);
        rowAreas.push(areas[j]);
        j++;
      } else break;
    }
    const rowSum = rowAreas.reduce((a, b) => a + b, 0);
    if (w >= h) {
      const rh = rowSum / w;
      let cx = x;
      for (let k = 0; k < row.length; k++) {
        const rw = rowAreas[k] / rh;
        rects.push({ item: row[k], node: row[k].node, x: cx, y, w: rw, h: rh });
        cx += rw;
      }
      y += rh; h -= rh;
    } else {
      const rw = rowSum / h;
      let cy = y;
      for (let k = 0; k < row.length; k++) {
        const rh2 = rowAreas[k] / rw;
        rects.push({ item: row[k], node: row[k].node, x, y: cy, w: rw, h: rh2 });
        cy += rh2;
      }
      x += rw; w -= rw;
    }
    i = j;
  }
  return rects;
}

/** Treemap: categories (tinted) → apps/sites (vivid), with text labels. */
function renderTreemap(container, legendEl, tree) {
  container.innerHTML = "";
  legendEl.innerHTML = "";
  const nodes = (tree || []).filter((n) => (n.ms || 0) > 0);
  if (!nodes.length) {
    container.innerHTML = '<p class="empty-row">No category data for this range.</p>';
    return;
  }

  const W = Math.max(320, container.clientWidth || 600);
  const H = 300;
  const svg = svgEl("svg", { viewBox: `0 0 ${W} ${H}`, width: W, height: H, role: "img" });
  svg.setAttribute("aria-label", `Treemap of active time by category and app or site, ${nodes.length} categories`);

  const catItems = nodes.map((n) => ({ value: n.ms, node: n }));
  const catRects = squarify(catItems, 0, 0, W, H);
  const grandTotal = nodes.reduce((s, n) => s + (n.ms || 0), 0);

  for (const cr of catRects) {
    const cat = cr.node;
    // Category container: tinted fill + hue border.
    svg.appendChild(svgEl("rect", {
      x: cr.x + 1, y: cr.y + 1, width: Math.max(0, cr.w - 2), height: Math.max(0, cr.h - 2),
      rx: 6, fill: cat.color, "fill-opacity": "0.16", stroke: cat.color, "stroke-opacity": "0.55", "stroke-width": "1",
    }));

    const inner = { x: cr.x + 4, y: cr.y + 4, w: Math.max(0, cr.w - 8), h: Math.max(0, cr.h - 8) };
    const children = (cat.children || []).filter((c) => (c.ms || 0) > 0).slice(0, 24);
    if (!children.length) {
      // Leaf category (no app/site detail): one labeled block.
      const r = svgEl("rect", { x: inner.x, y: inner.y, width: inner.w, height: inner.h, rx: 4, fill: cat.color, "fill-opacity": "0.75" });
      r.dataset.tip = `<div class="tt-title"><span class="tt-dot" style="background:${cat.color}"></span>${escHtml(cat.name)}</div><div class="tt-row">${fmtDur(cat.ms)} · ${Math.round((cat.ms / grandTotal) * 100)}%</div>`;
      svg.appendChild(r);
      if (inner.w > 60 && inner.h > 18) {
        const t = svgEl("text", { x: inner.x + 6, y: inner.y + 14, class: "tm-label" });
        t.textContent = truncate(cat.name, Math.floor(inner.w / 7));
        svg.appendChild(t);
      }
      continue;
    }

    const childRects = squarify(children.map((c) => ({ value: c.ms, node: c })), inner.x, inner.y, inner.w, inner.h);
    for (const chr of childRects) {
      const child = chr.node;
      const r = svgEl("rect", {
        x: chr.x + 0.5, y: chr.y + 0.5, width: Math.max(0, chr.w - 1), height: Math.max(0, chr.h - 1),
        rx: 3, fill: child.color, "fill-opacity": "0.85", class: "tm-rect",
      });
      r.dataset.tip = `<div class="tt-title"><span class="tt-dot" style="background:${child.color}"></span>${escHtml(child.name)}</div><div class="tt-row">${fmtDur(child.ms)} · ${Math.round((child.ms / grandTotal) * 100)}% of total</div><div class="tt-row">category: ${escHtml(cat.name)}</div>`;
      svg.appendChild(r);
      if (chr.w > 56 && chr.h > 16) {
        const t = svgEl("text", { x: chr.x + 5, y: chr.y + 13, class: "tm-label" });
        t.textContent = truncate(child.name, Math.floor(chr.w / 7));
        svg.appendChild(t);
      }
    }

    // Category name label when there is room above the children.
    if (cr.h > 34 && cr.w > 70) {
      const t = svgEl("text", { x: cr.x + 6, y: cr.y + 13, class: "tm-label" });
      t.style.fill = "#e2e8f0"; // light text on the tinted category background
      t.textContent = truncate(cat.name, Math.floor(cr.w / 7));
      svg.appendChild(t);
    }
  }

  container.appendChild(svg);

  // Legend: categories with totals (text labels beside swatches).
  for (const n of nodes.slice(0, 14)) {
    const item = document.createElement("div");
    item.className = "tm-item";
    item.innerHTML = `<span class="swatch" style="background:${n.color};color:${n.color}"></span>` +
      `<span class="name">${escHtml(n.name)}</span><span class="ms">${fmtDur(n.ms)}</span>`;
    legendEl.appendChild(item);
  }
}

function truncate(s, max) {
  if (max < 3) return "";
  return s.length > max ? `${s.slice(0, max - 1)}…` : s;
}

// ---------------------------------------------------------------------------
// Settings view
// ---------------------------------------------------------------------------

const MATCH_FIELDS = ["app", "exe", "title", "domain", "url_path"];
const MATCH_TYPES = ["exact", "contains", "regex"];
const PRODUCTIVITY = ["", "focus", "neutral", "distracting"];

async function loadSettings() {
  await Promise.all([loadCategories(), loadTags(), loadGoals(), loadTracking(), loadDevices(), loadKeys()]);
}

// --- Categories -----------------------------------------------------------

async function loadCategories() {
  try {
    const r = await api("/api/v2/categories");
    state.rules = r.categories || [];
    renderCatRows();
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

function renderCatRows() {
  const box = $("cat-list");
  box.innerHTML = "";
  if (!state.rules.length) {
    box.innerHTML = '<p class="empty-row">No category rules yet — add one to color-code your activity.</p>';
    return;
  }
  for (const rule of state.rules) {
    const row = document.createElement("div");
    row.className = "cat-row";
    row.innerHTML = `
      <input type="text" data-k="name" value="${escHtml(rule.name)}" placeholder="Name" aria-label="Category name" />
      <input type="color" data-k="color" value="${escHtml(rule.color || "#8b5cf6")}" aria-label="Category color" />
      <input type="number" data-k="priority" value="${rule.priority ?? 0}" aria-label="Priority" title="Priority (lower = checked first)" />
      <select data-k="match_field" aria-label="Match field">${MATCH_FIELDS.map((f) => `<option value="${f}"${f === rule.match_field ? " selected" : ""}>${f}</option>`).join("")}</select>
      <select data-k="match_type" aria-label="Match type">${MATCH_TYPES.map((t) => `<option value="${t}"${t === rule.match_type ? " selected" : ""}>${t}</option>`).join("")}</select>
      <input type="text" data-k="pattern" value="${escHtml(rule.pattern)}" placeholder="Pattern" aria-label="Match pattern" />
      <select data-k="productivity" aria-label="Productivity">${PRODUCTIVITY.map((p) => `<option value="${p}"${(p || "") === (rule.productivity || "") ? " selected" : ""}>${p || "— none —"}</option>`).join("")}</select>
      <button type="button" class="rm" aria-label="Remove rule">&#10005;</button>`;
    row.querySelector(".rm").addEventListener("click", () => {
      row.remove();
      state.rules = readCatRows().filter((r) => r.name); // keep in-memory copy consistent
    });
    box.appendChild(row);
  }
}

function readCatRows() {
  return [...$("cat-list").querySelectorAll(".cat-row")].map((row) => {
    const get = (k) => row.querySelector(`[data-k="${k}"]`);
    return {
      name: get("name").value.trim(),
      color: get("color").value,
      priority: Number(get("priority").value) || 0,
      match_field: get("match_field").value,
      match_type: get("match_type").value,
      pattern: get("pattern").value,
      productivity: get("productivity").value || null,
    };
  });
}

async function saveCategories() {
  const rows = readCatRows().filter((r) => r.name && r.pattern);
  try {
    const r = await api("/api/v2/categories", { method: "PUT", body: { categories: rows } });
    state.rules = r.categories || [];
    renderCatRows();
    toast(`Saved ${state.rules.length} category rules`);
  } catch (e) {
    toast(e.message, true);
  }
}

// --- Tags -----------------------------------------------------------------

async function loadTags() {
  try {
    const r = await api("/api/v2/tags");
    renderTags(r.tags || []);
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

function renderTags(tags) {
  const box = $("tag-list");
  box.innerHTML = "";
  if (!tags.length) {
    box.innerHTML = '<p class="empty-row">No tags yet.</p>';
    return;
  }
  for (const t of tags) {
    const chip = document.createElement("span");
    chip.className = "tag-chip";
    chip.style.setProperty("--tag-color", t.color || "#818cf8");
    chip.innerHTML = `${escHtml(t.name)} <button type="button" aria-label="Delete tag ${escHtml(t.name)}">&#10005;</button>`;
    armConfirm(chip.querySelector("button"), async () => {
      try {
        await api(`/api/v2/tags/${t.id}`, { method: "DELETE" });
        toast(`Deleted tag "${t.name}"`);
        loadTags();
      } catch (e) { toast(e.message, true); }
    });
    box.appendChild(chip);
  }
}

// --- Goals ----------------------------------------------------------------

async function loadGoals() {
  try {
    const [start, end] = periodRange();
    const [goalsRes, progRes] = await Promise.all([
      api("/api/v2/goals"),
      api(`/api/v2/goals/progress${qs({ start_ms: start, end_ms: end })}`),
    ]);
    renderGoals(goalsRes.goals || [], progRes.progress || []);
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

function renderGoals(goals, progress) {
  const box = $("goal-list");
  box.innerHTML = "";
  if (!goals.length) {
    box.innerHTML = '<p class="empty-row">No goals yet — set one to track a target for this period.</p>';
    return;
  }
  const progById = new Map(progress.map((p) => [p.goal.id, p]));
  for (const g of goals) {
    const p = progById.get(g.id);
    const current = p ? p.current_ms : 0;
    const pct = p ? Math.min(100, p.pct) : 0;
    const dirText = g.direction === "more" ? "at least" : "at most";
    const row = document.createElement("div");
    row.className = "goal-row";
    row.innerHTML = `
      <div class="goal-top">
        <span class="goal-name">${escHtml(g.name)}</span>
        <span class="goal-target">${dirText} ${fmtDur(g.target_ms)}${g.target_ref ? ` · ${escHtml(g.target_ref)}` : ""} (${escHtml(g.target_kind)})</span>
        <span class="${p && p.hit ? "goal-hit" : "goal-miss"}">${p && p.hit ? "on target" : `${pct}%`}</span>
        <button type="button" class="rm btn btn-ghost btn-sm" style="margin-left:auto">Delete</button>
      </div>
      <div class="goal-bar"><div class="goal-fill${p && p.hit && g.direction === "more" ? " over" : ""}" style="width:${pct}%"></div></div>`;
    armConfirm(row.querySelector(".rm"), async () => {
      try {
        await api(`/api/v2/goals/${g.id}`, { method: "DELETE" });
        toast(`Deleted goal "${g.name}"`);
        loadGoals();
      } catch (e) { toast(e.message, true); }
    });
    box.appendChild(row);
  }
}

// --- Tracking settings ----------------------------------------------------

async function loadTracking() {
  try {
    const s = await api("/api/v2/settings");
    $("set-retention").value = s.retention_days;
    $("set-idle").value = s.idle_threshold_secs;
    $("set-daystart").value = s.day_start_hour;
    state.tzSettingMin = s.timezone_offset_min ?? null;
    $("set-tzoffset").value = s.timezone_offset_min == null ? "" : s.timezone_offset_min;
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

async function saveTracking(e) {
  e.preventDefault();
  try {
    const tzRaw = $("set-tzoffset").value.trim();
    const body = {
      retention_days: Number($("set-retention").value),
      idle_threshold_secs: Number($("set-idle").value),
      day_start_hour: Number($("set-daystart").value),
      // Empty → null (clear): merged view falls back to single-device/server-local.
      timezone_offset_min: tzRaw === "" ? null : Number(tzRaw),
    };
    const r = await api("/api/v2/settings", { method: "PUT", body });
    state.tzSettingMin = r.timezone_offset_min ?? null;
    const wantPaused = $("set-paused").checked;
    if (wantPaused !== state.paused) {
      const p = await api("/api/v2/pause", { method: "PUT", body: { paused: wantPaused } });
      setPausedUi(!!p.paused);
    }
    toast("Settings saved");
    applyPeriodUi(); // range label may shift with the new offset
    renderPage();
  } catch (err) {
    toast(err.message, true);
  }
}

// --- Devices --------------------------------------------------------------

async function loadDevices() {
  try {
    const r = await api("/api/v2/devices");
    state.devices = r.devices || []; // feeds resolvedTzMin (day labels)
    renderDevices(r.devices || []);
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

function renderDevices(devices) {
  const box = $("device-list");
  box.innerHTML = "";
  if (!devices.length) {
    box.innerHTML = '<p class="empty-row">No devices reported yet — start an agent to register one.</p>';
    return;
  }
  const viewer = viewerTzMin();
  for (const d of devices) {
    const enabled = d.enabled !== false; // default on when the flag is absent
    // The device's local clock as shipped on ingest (null until reported).
    const tzMin = d.tz_offset_min != null ? Number(d.tz_offset_min) : null;
    const tzText = tzMin != null ? `${tzLabel(tzMin)}${d.tz_name ? ` · ${d.tz_name}` : ""}` : "tz unknown";
    const differs = tzMin != null && tzMin !== viewer;
    const row = document.createElement("div");
    row.className = "device-row" + (enabled ? "" : " device-off");
    row.innerHTML = `
      <span><strong>${escHtml(d.hostname || d.id.slice(0, 8))}</strong> <span class="os">${escHtml(d.os || "")}</span> <span class="dev-tz" data-tip="Device's local clock — day boundaries follow it when this device is selected">${escHtml(tzText)}</span>${enabled ? "" : ' <span class="dev-badge">disabled</span>'}${differs ? ` <span class="dev-tz-note" data-tip="This device's timezone differs from yours (${tzLabel(viewer)}) — its days are bucketed by the device's clock">≠ your clock</span>` : ""}</span>
      <span class="kmeta">id ${escHtml(d.id.slice(0, 8))}</span>
      <span class="seen">seen ${timeAgo(d.last_seen_ms)}</span>
      <label class="switch" title="${enabled ? "Tracking on — disable to ignore this device's events" : "Tracking off — enable to resume ingesting"}">
        <input type="checkbox" ${enabled ? "checked" : ""} aria-label="Enable tracking for ${escHtml(d.hostname || d.id.slice(0, 8))}" />
        <span class="slider"></span>
      </label>`;
    const input = row.querySelector("input");
    input.addEventListener("change", async () => {
      const want = input.checked;
      try {
        await api(`/api/v2/devices/${encodeURIComponent(d.id)}/enabled`, { method: "PUT", body: { enabled: want } });
        toast(want
          ? `Enabled "${d.hostname || d.id.slice(0, 8)}" — events will be ingested again`
          : `Disabled "${d.hostname || d.id.slice(0, 8)}" — its events are ignored and excluded from totals`);
        loadDevices(); // refresh from the server (muted state + truth)
      } catch (e) {
        input.checked = !want; // revert on failure
        toast(e.message, true);
      }
    });
    box.appendChild(row);
  }
}

// --- API keys -------------------------------------------------------------

async function loadKeys() {
  try {
    const r = await api("/api/v2/keys");
    renderKeys(r.keys || []);
  } catch (e) {
    if (e.status !== 401) toast(e.message, true);
  }
}

function renderKeys(keys) {
  const box = $("key-list");
  box.innerHTML = "";
  if (!keys.length) {
    box.innerHTML = '<p class="empty-row">No API keys — create one to let external tools query your data.</p>';
    return;
  }
  for (const k of keys) {
    const row = document.createElement("div");
    row.className = "key-row";
    row.innerHTML = `
      <span class="kname">${escHtml(k.name)}</span>
      <span class="key-prefix">${escHtml(k.prefix)}…</span>
      <span class="kmeta">created ${fmtDateShort(k.created_ms)} · used ${timeAgo(k.last_used_ms)}</span>
      <button type="button" class="btn btn-danger btn-sm">Revoke</button>`;
    armConfirm(row.querySelector("button"), async () => {
      try {
        await api(`/api/v2/keys/${k.id}`, { method: "DELETE" });
        toast(`Revoked key "${k.name}"`);
        loadKeys();
      } catch (e) { toast(e.message, true); }
    });
    box.appendChild(row);
  }
}

function revealKey(key) {
  const box = $("key-reveal");
  box.hidden = false;
  box.innerHTML = `
    <span class="warn">Copy this key now — it is shown once and never again.</span>
    <code>${escHtml(key)}</code>
    <div class="row-actions">
      <button type="button" class="btn btn-ghost btn-sm" id="key-copy">Copy</button>
      <button type="button" class="btn btn-ghost btn-sm" id="key-dismiss">Dismiss</button>
    </div>`;
  $("key-copy").addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(key);
      toast("Key copied to clipboard");
    } catch {
      toast("Clipboard unavailable — select the key manually", true);
    }
  });
  $("key-dismiss").addEventListener("click", () => { box.hidden = true; box.innerHTML = ""; });
}

/** Two-step confirm: first click arms the button, second executes. */
function armConfirm(btn, fn) {
  let armed = false;
  let timer = null;
  const original = btn.textContent;
  btn.addEventListener("click", () => {
    if (!armed) {
      armed = true;
      btn.textContent = "Sure?";
      timer = setTimeout(() => { armed = false; btn.textContent = original; }, 3000);
      return;
    }
    clearTimeout(timer);
    fn();
  });
}

// --- Settings form wiring -------------------------------------------------

function initSettingsForms() {
  $("cat-add").addEventListener("click", () => {
    state.rules.push({
      id: 0, name: "", color: "#8b5cf6", priority: state.rules.length,
      match_field: "app", match_type: "contains", pattern: "", productivity: null,
    });
    renderCatRows();
    const rows = $("cat-list").querySelectorAll(".cat-row");
    if (rows.length) rows[rows.length - 1].querySelector('[data-k="name"]').focus();
  });
  $("cat-save").addEventListener("click", saveCategories);

  $("tag-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const name = $("tag-name").value.trim();
    if (!name) return;
    try {
      await api("/api/v2/tags", { method: "POST", body: { name, color: $("tag-color").value } });
      $("tag-name").value = "";
      toast(`Added tag "${name}"`);
      loadTags();
    } catch (err) { toast(err.message, true); }
  });

  $("goal-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const kind = $("goal-kind").value;
    const ref = $("goal-ref").value.trim();
    if (kind !== "total" && !ref) { toast("Pick a target for category/app/site goals", true); return; }
    const hours = Number($("goal-hours").value);
    if (!(hours > 0)) { toast("Enter a target in hours", true); return; }
    try {
      await api("/api/v2/goals", {
        method: "POST",
        body: {
          name: $("goal-name").value.trim(),
          direction: $("goal-direction").value,
          target_ms: Math.round(hours * 3600000),
          target_kind: kind,
          target_ref: kind === "total" ? null : ref,
        },
      });
      $("goal-form").reset();
      toast("Goal added");
      loadGoals();
    } catch (err) { toast(err.message, true); }
  });

  $("tracking-form").addEventListener("submit", saveTracking);

  $("key-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const name = $("key-name").value.trim();
    if (!name) return;
    try {
      const r = await api("/api/v2/keys", { method: "POST", body: { name } });
      $("key-name").value = "";
      revealKey(r.key);
      toast(`Created key "${name}"`);
      loadKeys();
    } catch (err) { toast(err.message, true); }
  });
}

// ---------------------------------------------------------------------------
// Admin view (role-gated; metadata only — never personal data)
// ---------------------------------------------------------------------------

let pendingResetId = null;
let pendingDeleteId = null;

async function loadAdmin() {
  try {
    const r = await api("/api/v2/admin/users");
    renderUsers(r.users || []);
  } catch (e) {
    if (e.status === 403) toast("Admin role required", true);
    else if (e.status !== 401) toast(e.message, true);
  }
}

function renderUsers(users) {
  const box = $("admin-users");
  $("user-count").textContent = `${users.length} account${users.length === 1 ? "" : "s"}`;
  if (!users.length) {
    box.innerHTML = '<p class="empty-row">No users yet.</p>';
    return;
  }
  const rows = users.map((u) => {
    const self = state.user && u.id === state.user.id;
    return `<tr>
      <td><strong>${escHtml(u.username)}</strong>${self ? ' <span class="muted" style="font-size:12px">(you)</span>' : ""}</td>
      <td><span class="role-badge role-badge-${u.role === "admin" ? "admin" : "user"}">${escHtml(u.role)}</span></td>
      <td class="num">${fmtDateShort(u.created_ms)}</td>
      <td class="num">${u.device_count ?? 0}</td>
      <td class="num">${u.last_seen_ms ? timeAgo(u.last_seen_ms) : "never"}</td>
      <td><div class="table-actions">
        <button type="button" class="btn btn-ghost btn-sm" data-action="reset" data-id="${u.id}" data-name="${escHtml(u.username)}">Reset password</button>
        ${self ? "" : `<button type="button" class="btn btn-danger btn-sm" data-action="delete" data-id="${u.id}" data-name="${escHtml(u.username)}">Delete</button>`}
      </div></td>
    </tr>`;
  }).join("");
  box.innerHTML = `<table>
    <thead><tr><th>Username</th><th>Role</th><th>Created</th><th>Devices</th><th>Last seen</th><th></th></tr></thead>
    <tbody>${rows}</tbody>
  </table>`;

  box.querySelectorAll("button[data-action]").forEach((btn) => {
    btn.addEventListener("click", () => {
      const id = Number(btn.dataset.id);
      const name = btn.dataset.name;
      if (btn.dataset.action === "reset") {
        pendingResetId = id;
        $("dlg-reset-sub").textContent = `Set a new password for "${name}". Their session stays valid.`;
        $("dlg-reset-pass").value = "";
        $("dlg-reset").showModal();
      } else {
        pendingDeleteId = id;
        $("dlg-delete-sub").textContent =
          `Delete "${name}" and ALL of their data (events, sessions, keys, devices, categories, goals)? This cannot be undone.`;
        $("dlg-delete").showModal();
      }
    });
  });
}

function initAdminForms() {
  $("admin-add-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    try {
      await api("/api/v2/admin/users", {
        method: "POST",
        body: {
          username: $("new-username").value.trim(),
          password: $("new-password").value,
          role: $("new-role").value,
        },
      });
      $("admin-add-form").reset();
      toast("User added");
      loadAdmin();
    } catch (err) { toast(err.message, true); }
  });

  $("dlg-reset-form").addEventListener("submit", async (e) => {
    if (pendingResetId == null) return;
    e.preventDefault();
    try {
      await api(`/api/v2/admin/users/${pendingResetId}`, { method: "PUT", body: { password: $("dlg-reset-pass").value } });
      toast("Password updated");
      $("dlg-reset").close();
    } catch (err) { toast(err.message, true); }
  });

  $("dlg-delete-form").addEventListener("submit", async (e) => {
    if (pendingDeleteId == null) return;
    e.preventDefault();
    try {
      await api(`/api/v2/admin/users/${pendingDeleteId}`, { method: "DELETE" });
      toast("User deleted");
      $("dlg-delete").close();
      loadAdmin();
    } catch (err) { toast(err.message, true); }
  });
}

function initDialogs() {
  for (const dlg of [$("dlg-reset"), $("dlg-delete")]) {
    dlg.querySelectorAll("[data-close]").forEach((btn) => btn.addEventListener("click", () => dlg.close()));
  }
}

// ---------------------------------------------------------------------------
// Login form + polling loops
// ---------------------------------------------------------------------------

function initLoginForm() {
  $("login-form").addEventListener("submit", async (e) => {
    e.preventDefault();
    const errEl = $("login-error");
    errEl.hidden = true;
    try {
      const r = await api("/api/v2/auth/login", {
        method: "POST",
        body: { username: $("login-username").value.trim(), password: $("login-password").value },
      });
      state.token = r.token;
      localStorage.setItem("at_token", r.token);
      $("login-password").value = "";
      parseHash();
      await enterShell(r.user);
      toast(`Welcome, ${r.user.username}`);
    } catch (err) {
      errEl.textContent = err.message || "Sign-in failed";
      errEl.hidden = false;
    }
  });
}

let tickCount = 0;

function startPolling() {
  // 1 s: hero timer tick. Every 5 s: /current (overview only). Every 60 s: refresh.
  setInterval(() => {
    if (!state.user) return;
    if (state.page === "overview") tickTimer(); // hero is the only visible consumer
    tickCount++;
    if (tickCount % 5 === 0 && state.page === "overview" && !document.hidden) pollCurrent();
    if (tickCount % 60 === 0 && state.page === "overview" && !document.hidden) {
      loadOverviewDataOnly();
      api("/api/v2/pause").then((p) => setPausedUi(!!p.paused)).catch(() => {});
    }
  }, 1000);
}

/** Refresh overview aggregates without re-polling /current. */
async function loadOverviewDataOnly() {
  const [start, end] = periodRange();
  try {
    const summary = await api(`/api/v2/summary${qs({ start_ms: start, end_ms: end })}`);
    state.cache.overviewSummary = summary;
    state.cache.timeline = { segs: summary.timeline || [], start: summary.start_ms, end: summary.end_ms };
    renderStats(summary);
    scheduleChart($("timeline-band"), () => renderTimelineBand($("timeline-band"), $("timeline-hours"), $("timeline-summary"), summary.timeline || [], summary.start_ms, summary.end_ms, $("timeline-media")));
    updateRing();
  } catch { /* offline handling already done */ }
}

// ---------------------------------------------------------------------------
// Boot
// ---------------------------------------------------------------------------

initLoginForm();
initAnalyticsFilters();
window.addEventListener("hashchange", () => {
  if (!state.user) return;
  parseHash();
  applyPageUi();
  applyPeriodUi();
  renderPage();
});
startPolling();
boot();