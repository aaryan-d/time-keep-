# Ecosystem Research — Lightweight Local Activity Tracker (Rust + Librewolf/Opera)

Date: 2026-12-15. Scope: landscape survey, extension strategy, Rust stack, Windows idle detection, storage tips.

## 1. Activity tracker landscape — UX patterns worth copying

- **ActivityWatch** (closest analogue): free, open source, local-first (SQLite + REST API), automatic tracking of active window/app/browser (browser-extension watcher). Data never leaves the machine. Copy: local REST API as the single source of truth; extension "watchers" that poll active-tab state; timeline-style daily UI. https://activitywatch.net / https://github.com/ActivityWatch/ActivityWatch
- **ManicTime**: captures app name, window title, document, keystrokes/mouse, and idle time; auto-marks idle when user steps away; local DB, timeline view, timesheet export. Copy: idle-time marking + auto-tagging of "what you were doing" prompts on return. https://manictime.com/features/automatic-time-tracking
- **RescueTime**: background app/website tracking with productivity scores, pause/allow/block lists, focus mode. Copy: per-site productivity labels and easy pause toggle. (Cloud-based; we copy UX only.) https://rescuetime.com
- **TimeSnapper**: screenshots + activity log, timeline. Copy: timeline scrubbing UI; skip screenshots (heavy).
- **Dark-mode dashboard takeaways**: single-page timeline (day view) with app/domain blocks; summary cards (top apps/sites today); idle gaps rendered as muted blocks; one-click pause; everything served locally from the same binary.

## 2. Browser extension specifics

### Librewolf (Gecko/Firefox)
- Firefox supports **both MV2 and MV3**; Mozilla has committed to keeping MV2 for the foreseeable future, and MV3 is enabled by default since Firefox 109 / ESR 115. Librewolf (current) runs modern Firefox, so **MV3 is fine** — but use the cross-browser shape that works on both.
- **Critical**: Firefox does NOT support `background.service_worker` (bug 1573659); use `background.scripts` (or a persistent event page). Chrome MV3 requires `background.service_worker`.
- MDN: https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/manifest.json/background
- MV2 vs MV3 notes: https://extensionworkshop.com/documentation/publish/distribute-manifest-versions

### Opera (Chromium)
- Full **MV3**: `background.service_worker`, no persistent background page; SW can be killed when idle (fine for event-driven tracking). Opera tracks Chromium's deprecation of MV2 (consumer MV2 shutdown ~end of 2026) — MV3 is the safe target.
- MV3 host permissions live in `host_permissions`, not `permissions`.

### APIs for tracking the active tab (identical in both browsers)
- `tabs.onActivated` (tab switch), `tabs.onUpdated` (URL/status change; `changeInfo.url`), `tabs.query({active: true, currentWindow: true})` for initial sync. `tab.url` is readable only with the `tabs` permission or a matching `host_permissions` entry — declare `"tabs"` (simpler than enumerating hosts).
- Chrome tabs reference: https://developer.chrome.com/docs/extensions/reference/api/tabs
- Firefox equivalent: https://developer.mozilla.org/en-US/docs/Mozilla/Add-ons/WebExtensions/API/tabs

### Reporting to the local Rust service
- Extension (service worker or background script) POSTs `{browser, tabId, url, title, timestamp}` to `http://localhost:PORT/api/events`.
- **Host permission for localhost**: MV3 requires `host_permissions: ["http://localhost/*"]` (Chromium) — Firefox accepts the same key in MV3; add `"http://127.0.0.1/*"` if you bind to 127.0.0.1. Chromium blocks `file://` fetches from extensions by default, but localhost HTTP fetch from SW/background scripts is fine with the host permission.

### ONE shared JS codebase, two manifests
- Single `background.js` written against the **WebExtension API namespace** (`browser.*` polyfill or `chrome.*` with fallback) using only events/callbacks that exist in both.
- Two manifests:
  - Firefox: `manifest_version: 3`, `background: { scripts: ["background.js"] }`
  - Opera/Chrome: `manifest_version: 3`, `background: { service_worker: "background.js" }`
- Use WebExtension polyfill (or `chrome ?? browser`) so the same file runs in both. Tooling: `web-ext` for Firefox, plain zip/build for Chromium. Cross-browser guide: https://extension.js.org/docs/features/cross-browser-compatibility
- Keep the code event-driven (no timers kept alive); a single SW in Chromium may be terminated and restarted, so persist nothing in memory.

## 3. Rust stack recommendations (low-RAM local service)

| Concern | Pick | Why |
|---|---|---|
| Web framework | **axum** | Modern, tower-based ecosystem, low idle RAM (~1 MB), easy middleware; actix is marginally faster but axum is the community default in 2025–2026. Sources: https://users.rust-lang.org/t/axum-instead-of-actix-web/71205 , https://www.reddit.com/r/rust/comments/1ozt50s/actixweb_vs_axum_in_20252026/ |
| Async runtime | **tokio** (single-threaded or 1–2 worker threads; `rt` features minimized) | axum requires it; keep worker count at 1 for a local service to shrink footprint |
| SQLite | **rusqlite** (bundled feature) | Thin, fast, no ORM; wrap in a `Mutex<Connection>` or use one dedicated writer task |
| Windows API | **windows-sys** (not `winapi`, not full `windows`) | Generated bindings, much faster compile + smaller footprint than `windows`; `winapi` is hand-maintained and stale. For idle detection you only need `Win32_UI_WindowsAndMessaging` (`GetLastInputInfo`). Guidance: https://microsoft.github.io/windows-rs/book/rust-getting-started/windows-or-windows-sys.html |
| Serialization | **serde + serde_json** | De-facto standard for the JSON API |
| Static assets | **rust-embed** (release embeds, dev reads from disk) or `include_str!` for a single index.html | `rust-embed` gives live reload during dev; helpers: `axum_embed`, `static-serve`. https://docs.rs/crate/rust-embed |

Notes: bind to `127.0.0.1` only; serve embedded dashboard + JSON API from the same binary; consider `tracing` with minimal env filters.

## 4. Windows idle detection

- API: **`GetLastInputInfo`** (`user32.dll`, Win32). Compute `idle_ms = GetTickCount64() - lii.dwTime`. Docs: https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-getlastinputinfo
- Poll every **30–60 s** (cheap; one syscall). No need for `SetWindowsHookEx` (needs a DLL, heavier).
- Thresholds: idle ≥ **3–5 min** → mark AFK gap (common default used by ManicTime-style tools and RescueTime's idle handling); some tools use 2 min. Make it configurable; don't split events at short pauses (video watching etc.).
- Caveats: returns stale/0 under some auto-login configs (https://stackoverflow.com/questions/6146114) — acceptable for our use; also note idle ≠ away (screensavers don't count as input). Combine with browser events: an AFK gap while a tab is "active" means the tab wasn't actually being viewed.

## 5. Storage efficiency (SQLite)

- `PRAGMA journal_mode=WAL` — enables non-blocking reads and append-style commits, ~2–3x faster writes; checkpoint regularly to keep the WAL small. https://www.sqlite.org/wal.html
- `PRAGMA synchronous=NORMAL` — safe with WAL against app crashes; avoids per-commit fsync. https://sqlite.org/pragma.html#pragma_synchronous
- **Batched inserts**: buffer events, flush in a single transaction every ~5–10 s or 100+ rows (Android perf guide: unbatched writes pay lock+fsync cost per row — https://developer.android.com/topic/performance/sqlite-performance-best-practices)
- **Prepared statements** reused per statement type (rusqlite `prepare` once, `cache_statement`).
- Schema: append-only events table (`ts, kind, app/domain, title, idle`), indexes on `(ts)` and `(domain, ts)`; derive timelines by query, no update-heavy state.
- RAM footprint: single connection, small `cache_size` pragma, no mmap; binary with embedded assets; run as a tray/background process.

## Recommended build shape

1. Rust binary: axum + tokio (1 worker) + rusqlite (WAL, synchronous=NORMAL) + windows-sys idle poller + rust-embed dashboard.
2. Extension: one `background.js` (WebExtension API), two manifests (`background.scripts` for Librewolf, `service_worker` for Opera), permissions `["tabs"]` + `host_permissions: ["http://localhost:*/"]`.
3. Copy ActivityWatch-style local timeline UI (dark mode), ManicTime-style idle gaps, RescueTime-style pause toggle.
