# macOS Time-Tracker Feature Research — What to Adopt into Activity Timer v2

Research date: 2026-12-15. Sources: vendor sites/docs (timingapp.com, rescuetime.com,
manictime.com/docs, docs.activitywatch.net, support.apple.com Screen Time guides,
gettimex.app, swiftfox.studio/apps/tally, timecardmac.site, hikage.app,
cuckoo.thetlb.co.uk, clockify.me, toggl.com, chronoid.app, rize.io) plus
comparison articles (knowledgework.ai, tristiks.com, actitime.com).

Scope note: the requested candidates **Atrocat, TimeAware, and Moment** are niche/low-visibility
apps with thin public documentation (searches surfaced no authoritative feature pages; the closest
matches are the Raycast extension "Time Awareness" and menu-bar utilities like Aware/Timeow/Tally).
They occupy the "menu-bar daily-total + idle detection" niche, which IS well covered below by
Timex, Tally, Timecard, Aware, Timeow, and Hikage. The matrix therefore covers the
well-documented majors plus the menu-bar niche cohort that fills the same gap.

---

## 1. Feature matrix

Legend: ● = yes / rich, ◐ = partial or paid-tier, ○ = no.

| Feature | Timing | RescueTime | ManicTime | ActivityWatch | macOS Screen Time | Menu-bar niche (Timex/Tally/Timecard/Hikage/Cuckoo) | Clockify/Toggl/Chronoid/Rize (team tools, secondary) |
|---|---|---|---|---|---|---|---|
| **Automatic tracking (no timers)** | ● apps+docs+websites+paths | ● apps+sites+docs | ● apps+sites+docs+git context | ● window+title (+extension URLs) | ● apps+websites | ● frontmost app/window/tab | ● (auto-tracker; some manual-timer-first) |
| **Categorization / tags** | ● projects + rules (⌥-drag creates rule; rule editor) | ● fixed categories + sub-categories + productivity levels; per-activity overrides | ● auto-tag rules (app/title/domain/path, wildcards+regex), retroactive, Absorb/gap-fill | ● user-defined category rules (regex, field-scoped, priority, child categories, colors, rule profiles/"sets") | ○ (only Apple's fixed app categories) | ◐ Tally categories (focus/neutral/distracting); Timecard shifts; Chronoid smart rules | ● projects+tasks+tags; keyword→project autofill |
| **Goals & alerts** | ◐ reminders to review activities | ● goals (more/less than, per productivity level/category/app/site/total, schedules, automations: notify/start focus/open page) + real-time alerts, distraction/attention alerts | ◐ work-time targets, overtime/attendance alerts, scheduled email reports | ○ (none core) | ◐ App Limits + Time Allowances + Downtime schedules (enforcement, not goals) | ◐ Tally goals+daily/weekly limits (non-blocking); Timecard shift streaks | ◐ reminders, Pomodoro, overtime alerts |
| **Reports & exports** | ● PDF/XLSX/CSV/HTML/JSON; rounding to billing increments; billing status; team reports | ● reports by category/app/site/productivity; weekly summaries; keyword search; unlimited history (paid) | ● overtime/productivity/attendance/app-usage/timesheet/invoice reports; email-scheduled reports | ◐ JSON/CSV export (streams large buckets); work-time report; billable export (v0.14) | ○ reports only in-app (day/week charts) | ◐ CSV/JSON export (Tally, Timecard); timecard "print" | ● CSV/XLS/PDF invoicing reports |
| **Week/month views** | ● week/day breakdowns, stats screen | ● trends over weeks/months/years; weekly summaries | ● week/month/team views | ◐ weekly/monthly barchart (v0.11+); trends | ● Day/Week toggle + scroll back through periods | ● day/week/month/year + any range (Tally, Timecard, Timex "Last 7/This month") | ● week/month dashboards |
| **Timeline granularity** | ● per-day timeline incl. calendar events; minute-level | ◐ 5-min "shift" blocks for productivity scoring | ● parallel timelines (apps / websites / docs), second-level, zoomable | ● swimlane timeline (window/AFK/browser), merge-by-app, minute blocks, custom ranges | ○ hourly bars only | ● 24-hour timeline, second-by-second (Timex), hour-by-hour dial (Timecard) | ◐ day timeline (Toggl Calendar Timeline) |
| **Insights / summaries** | ● AI activity summaries; meeting/call detection; productivity score in menu bar (color-coded) | ● weekly summaries, daily End-of-Day report, Morning Forecast, Focus Zones ("best hours to focus"), distraction count | ◐ active-time %, productivity reports | ◐ trends/sunburst/timespiral visualizations (no narrative AI) | ○ (no insights, just counts) | ◐ focus score / Focus % (Timex, Tally) | ◐ Rize/Timely AI tagging + summaries |
| **Focus / pause** | ● pause tracking (menu bar: pause until tomorrow / for a period) | ● pause toggle (duration or until time; paused time unrecoverable); Focus Sessions w/ app+site blocking, Focus Zones, auto-start on distraction limit | ● off-the-record (pause recording) | ○ (pause toggle in v1 UI only) | ● Downtime (scheduled blocking) + App Limits | ● pause buttons (Tally widget, Timex, Cuckoo); Timecard shift blocking (Social/Entertainment) | ● Focus mode / Pomodoro (Clockify, Toggl, Chronoid blocker) |
| **Idle handling** | ● configurable away threshold (3 min default); LONGER grace when screen kept awake (video/fullscreen, ~3h); "ask what I did when I'm back" prompt; idle excludes timers unless configured | ● idle detection on desktop; away-time not counted | ● idle marked automatically; away prompt to classify (meeting/break/call); "don't go away if app prevents sleep"; session lock/unlock tracking | ● AFK 3 min default; **audible browser tab counts as active** (video/meetings); configurable timeout | ○ (n/a — OS-level, no idle concept) | ● strong idle handling: Hikage uses keyboard+pointer+**foreground playback+mic**; Timex counts audio/mic activity in front app (fixes "1h call dropped after 2 quiet min"); Cuckoo cuts idle back to last keypress, treats lock/sleep as stop; away gaps offered back as manual entries | ● Clockify idle prompt (keep/discard/discard-and-continue); TimeCamp auto-pause/resume; Hubstaff two-tier prompts |
| **Browser tracking** | ● URLs/domains native (macOS) | ● website tracking cloud-wide | ● via browser extension (URL Tracker for Chrome) | ● aw-watcher-web extension (Chrome/Firefox; URL, title, audible, incognito, tab groups) | ● websites (Safari/Chrome families) | ◐ browser tab tracking varies (Hikage: major browsers; Timex: browser tabs) | ◐ extensions (Toggl/TimeCamp/Clockify browser extensions) |
| **API / integrations** | ● Web API + AppleScript + Zapier + **MCP server** (Claude/Codex agents file activities) | ● Analytic Data API + Resource API (read/write: goals, alerts, focus sessions, offline time); API key or OAuth2 | ● **MCP server for AI** (ask questions about tracked work) | ● REST API (buckets/events/query language); optional API key on server (v0.14) | ○ no public API | ● local REST API w/ token (Timex 127.0.0.1:41741, `get_summary`/`list_activities` tools) | ● REST APIs (Clockify/Toggl/TimeCamp) |
| **Multi-device** | ● sync across Macs + cloud backup; iOS Screen Time import; phone-call import; group-by-device | ● devices across platforms; iOS Screen Time access | ● local per-device, syncs to Server; office/remote detection | ● multi-device merge into one Activity view (v0.14); per-device bucket delete | ● across devices signed into same Apple ID | ○ mostly single-Mac | ● cloud sync across devices |
| **Local/privacy** | ● local by default, optional sync (no E2E encryption on sync servers — noted) | ● cloud (data leaves device) | ● local, optional Server sync | ● local-first, never uploaded | ● on-device | ● strictly local | ● varies (cloud-first) |
| **RAM/lightweight** | ● native, "not Electron" | ◐ cloud + desktop agent | ◐ desktop client + optional screenshots (heavy if on) | ◐ Tauri option; classic stack heavier | ● OS built-in | ● tiny (1–11 MB apps, <1% CPU claims) | ◐ varies |

---

## 2. Cross-cutting patterns worth stealing

1. **Rules-based categorization is the killer feature everywhere** (Timing ⌥-drag rules, ManicTime
   retroactive autotags, ActivityWatch regex category rules, Chronoid smart rules). Deterministic
   rules > AI guesses for a self-hosted tracker.
2. **Idle honesty beats idle removal**: keep the gap visible, classify it later (ManicTime away
   prompt, Cuckoo/Timex offer gap back), and don't flag idle during audio/video activity
   (AW audible-as-active, Hikage playback/mic, Timex audio-in-front-app).
3. **Goals are directional + schedulable** (RescueTime: more/less than × level/category/app/site/total,
   time filters, automations on "at risk" / "hit").
4. **Menu-bar/daily-total niche** validates our v1 live card + today total; the polish layer
   (color-coded score, streaks, break reminders) is cheap and loved.
5. **API-for-agents is now table stakes**: Timing MCP, ManicTime MCP, Timex local token API.
   Our per-user API keys + REST endpoints directly serve this.
6. **Exports are boring but expected**: CSV/JSON minimum; grouped-by-day/week timesheet format.
7. **Nothing heavy**: every beloved tool is native/tiny (Timing "not Electron", Timex <1% CPU,
   Aware 1.8 MB). Screenshots are the one feature consistently skipped for weight/privacy.

---

## 3. Prioritized feature list for Activity Timer v2 (Rust, low-RAM constraint)

### P1 — must-have for v2 (high value, cheap in Rust/SQLite)
1. **Categories with colors + matching rules** — rules match app/exe, window title, domain, URL
   path (exact/contains/regex), priority-ordered, per-user; events categorized server-side at
   ingest/query time; retroactive application. (RescueTime categories + AW rules + ManicTime tags.)
   This is also the basis of the **per-app/per-site/per-category color system** for the UI.
2. **Pause / focus toggle** — pause tracking for a duration or until a time (server-side flag;
   agents stop ingesting while paused); UI button + agent health endpoint exposes state.
   (RescueTime pause, Clockify auto-stop, ManicTime off-the-record.)
3. **Goals + alerts** — daily targets per category/app/site/total, direction (more/less),
   progress endpoints, notification on hit/at-risk. (RescueTime goals.) SQLite tables +
   server-side evaluation; no blocking enforcement in v2 (see P3).
4. **Reports & export** — JSON + CSV export for any range, grouped by day/week; simple HTML
   timesheet view. (Timing/Toggl exports; AW streaming CSV.)
5. **Weekly/daily insight summaries** — server-computed: totals, top apps/sites/categories,
   best focus hours, distraction count, week-over-week deltas. Powers the UI "Insights" card
   and the API (AI agents can consume it). (RescueTime weekly summaries + End-of-Day report.)
6. **Idle improvements** — (a) audible/active browser tab counts as active when web events are
   present (AW rule); (b) keep idle gaps visible in timeline (already in v1) + optional
   "classify away time" manual label; (c) configurable threshold (v1 has it). Skip mic/playback
   detection (needs extra macOS/Windows APIs; document as future).
7. **Device dimension everywhere** — agents register device_id+hostname; every summary/timeline/
   export accepts a device filter; multi-device merged view by default. (AW v0.14 merged Activity
   view, Timing group-by-device.) Essential for the client-server design anyway.
8. **Keyword search** — search events by app/site/title within a range. (RescueTime keyword search.)

### P2 — should-have (v2.x)
9. **Auto-tagging rules with retroactive re-tag** (ManicTime) — same rule engine as categories but
   for user tags; recompute tags over stored events.
10. **Productivity score per app/category** (RescueTime pulse, Timing score) — per-user rating
    (focus / other-work / neutral / personal / distracting) that colors charts and feeds goals.
11. **Calendar heatmap** (Screen Time / ATracker) — per-day intensity grid; cheap from daily totals.
12. **Sunburst / treemap** (AW PeriodUsage) — category→app→site drill-down; SVG in UI.
13. **Manual/offline time entries** (Timing, RescueTime offline activity) — POST a manual event
    (meeting/break label) into the user's data; shows in timeline as a distinct color.
14. **PDF/HTML styled reports** — print-friendly timesheet page (browser print → PDF); no PDF lib needed.

### P3 — later / optional
15. **Focus-session enforcement** (block distracting sites) — needs extension-level blocking
    (RescueTime blocks via browser); design as extension rule list served by server. Heavy; defer.
16. **AI-agent integrations beyond API keys** — MCP-style server (Timing/ManicTime) or a
    `/api/v2/tools` endpoint describing available queries; the API-key endpoints already cover
    the core need, so MCP is a thin wrapper later.
17. **Screenshots** — explicitly rejected (weight/privacy; every comparison lists it as the heavy option).
18. **Team/org reporting with aggregate-only privacy** (Timing team admins see aggregates) —
    out of scope for v2 single-admin design; revisit if multi-admin needed.
19. **Calendar-event integration** (Timing) — needs calendar APIs; defer.

### Explicitly NOT adopting (weighed)
- Screenshots (RAM/disk/privacy), keystroke/mouse counters (privacy + weight), Pomodoro timers
  (out of product scope), forced app blocking (v1 is a tracker, not a blocker), cloud sync inside
  the server (the server IS the sync point in v2).

---

## 4. How this maps onto the v2 architecture

- Categories/tags/goals/pause live **server-side** (single source of truth, shared across devices;
  agents just forward events).
- Insights/exports/analytics are **server endpoints** → UI graphs AND external AI agents via API keys.
- Device dimension comes free from the agent registration handshake.
- UI color system: deterministic hue per app/site/category (hash → palette), rendered with the
  confirmed **colorful-dark** theme.

Sources: timingapp.com/features + /help/{settings,faq,reports,rules}; rescuetime.com/features +
help.rescuetime.com articles (goals, focus sessions, activities/categories, Assistant, API overview,
api-docs/alerts-and-goals); manictime.com/features + docs.manictime.com (tracking, autotagging,
idle-and-away-time, reports); docs.activitywatch.net (getting-started, watchers, UI, changelog
v0.11–v0.14) + activitywatch.net; support.apple.com Screen Time guides (App & Website Activity,
App Limits, Downtime, Schedules/Time Allowances); gettimex.app, swiftfox.studio/apps/tally,
timecardmac.site, hikage.app, cuckoo.thetlb.co.uk, nosleeplab.com/apps/aware, github.com/f-person/timeow-mac,
raycast.com Time Awareness; clockify.me (auto-tracker, idle detection), toggl.com, chronoid.app,
rize.io/blog idle-detection comparison; knowledgework.ai + tristiks.com + actitime.com Mac
tracker comparisons (2026).