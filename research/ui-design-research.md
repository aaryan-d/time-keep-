# UI Design Research — "Activity Timer" v2 Colorful Premium Dashboard

Date: 2026-12-15. Scope: design guidance only (no code changes). Goal: replace the near-monochrome v1 UI (`ui/styles.css`: one indigo accent + teal) with a colorful, premium dark dashboard with per-app/per-site colors, more charts, and period filtering.

## 1. What makes premium dark dashboards feel polished (Whoop / Oura / Linear / Stripe / Vercel)

Transferable patterns, extracted concretely:

1. **Layered elevation, not flat panels.** Premium dark UIs use 3–4 surface levels: page bg → card → elevated card/hover → popover. Each step is a small lightness bump (~4–6%) plus a hairline border that gets *lighter* as elevation rises (e.g. `rgba(255,255,255,0.06)` → `0.10`). V1 has only bg/panel-2; v2 needs a 3-step ladder.
2. **Ambient glow / gradient wash.** Whoop and Oura put a soft radial gradient behind the hero area (brand hue at ~8–15% alpha fading to transparent). Linear/Vercel use a subtle top-of-page gradient + faint grid or noise. Cheap trick: `radial-gradient(60% 40% at 50% 0%, rgba(99,102,241,.18), transparent)` on the page, plus `box-shadow: 0 0 24px rgba(accent,.25)` on the "currently tracking" card.
3. **One hero element with a ring/arc.** Whoop/Oura's signature: a big number inside a glowing progress ring. For us: current-activity card with elapsed timer + an SVG arc showing % of day tracked so far. This is the single most "premium" component we can add.
4. **Typography scale with tabular numerals.** Linear/Stripe use a strict type scale (12 / 13 / 14 / 16 / 20 / 28 / 36) and `font-variant-numeric: tabular-nums` for all times and stats so numbers don't jitter. Timers should be large (28–36px), semibold, monospace or tabular sans.
5. **Spacing rhythm.** 4px base grid; cards use 16–20px padding, gaps 12–16px, section gaps 24–32px. Dense-dashboard variant (per the ui-ux-pro-max density=8 dial): 8–32px scale.
6. **Motion is short and purposeful.** 150–250ms ease-out on hover/press; chart segments fade/scale-in on load (stagger 30ms); tab-switch crossfades data, never re-layouts abruptly. Respect `prefers-reduced-motion`.
7. **Color is data, never decoration.** Stripe/Linear keep chrome neutral (slate/zinc) and spend color on *state and data*. This is the key to "colorful but premium": vivid hues belong to apps/sites/categories, UI chrome stays neutral.
8. **Glass accents, used sparingly.** backdrop-filter blur 10–15px + `rgba(255,255,255,0.08–0.15)` borders for sticky topbars/popovers only (per skill's glassmorphism style result). Don't glass whole cards — cost and muddiness.

## 2. Per-category color systems (RescueTime / ManicTime / ActivityWatch) and our palette

How the reference tools do it:
- **RescueTime**: colors by *productivity category* — productive = green/teal, neutral = blue/gray, distracting = red/orange. Category color, not app color.
- **ManicTime**: colors per *application*, assigned from a fixed multi-hue palette, stable per app; timeline blocks are colored chips with white text.
- **ActivityWatch**: color comes from *tags* (user-defined); default events are neutral gray, category colors only appear via tagging. Weak default — our v2 improves on it.

**Our recommendation (hybrid):** deterministic per-entity color + category roll-up.
- Assign each app/site/domain a color by hashing its name (djb2 or FNV-1a mod palette length) → same app always gets the same color across day/week/month views. Deterministic beats random (recognizable, stable).
- Category layer: aggregate apps/sites into categories (Work, Communication, Media, Social, Games, Browsing, Idle...) with their own fixed semantic colors; charts can switch between "by app" and "by category" granularity.

**Vivid 16-hue palette for dark backgrounds** (Tailwind 400-level — light enough for 4.5:1+ contrast as chart fills/text-on-dark, distinct hue steps, none collide with status colors):

| # | Hue | Hex | Typical use |
|---|-----|-----|-------------|
| 1 | Red | `#f87171` | distracting/urgent apps |
| 2 | Rose | `#fb7185` | |
| 3 | Orange | `#fb923c` | social media |
| 4 | Amber | `#fbbf24` | warnings/leisure |
| 5 | Lime | `#a3e635` | |
| 6 | Green | `#4ade80` | productive/work (also `--ok`) |
| 7 | Emerald | `#34d399` | productive alt |
| 8 | Teal | `#2dd4bf` | websites (keeps v1's site color) |
| 9 | Cyan | `#22d3ee` | |
| 10 | Sky | `#38bdf8` | browsers/neutral |
| 11 | Blue | `#60a5fa` | |
| 12 | Indigo | `#818cf8` | primary accent (v1's `#6e78ff` family) |
| 13 | Violet | `#a78bfa` | |
| 14 | Purple | `#c084fc` | |
| 15 | Fuchsia | `#e879f9` | |
| 16 | Pink | `#f472b6` | |

Rules: (a) never place two palette neighbors adjacent in a stacked bar — reorder or skip one index; (b) idle stays neutral `#39414d`; (c) text on a hue chip = near-white `#f8fafc`, chip borders = hue at 40% alpha; (d) hue at 12–15% alpha = soft tint for card glows/selected states.

## 3. Chart choices for time analytics (hand-rolled SVG, no library)

Ranked by fit for "more graphs, more granularity" + SVG feasibility:

1. **Day timeline band (hero chart)** — full-width horizontal strip, one rounded segment per activity, width ∝ duration, hue-filled, hover tooltip (app + start–end + duration), click → drill to detail. Trivial SVG: a flex row of `<div>`s or one `<svg>` with rects + `rx`. This is the ActivityWatch/ManicTime signature view; keep it, but colorize it.
2. **Stacked horizontal composition bar** — one bar per category/app split with legend; used for "day mix" and per-category drill-down. Same rect technique; animate width on load (transform, not layout).
3. **Donut/ring (top N + Other)** — `stroke-dasharray` arcs on circles; center shows total tracked time. Great for "top 8 apps today". SVG-only, cheap.
4. **Calendar heatmap** — GitHub-style 7×N grid (weeks × days), cell fill = minutes tracked interpolated across 3–4 steps of one hue (e.g. indigo ramp `#1e1b4b → #4338ca → #818cf8 → #c7d2fe`). Excellent for Month view granularity; pure `<rect>` grid, ~53×7 cells.
5. **Trend area/line** — minutes per day over the selected period (30/90 days), gradient fill under the line (`fill` hue at 20% opacity fading to 0), axis ticks + hover crosshair. Per skill chart guidance: line chart is the right pick for trend-over-time; <1000 points → SVG is fine.
6. **Treemap (optional, phase 2)** — squarified treemap of apps nested inside categories; more code (~60 lines) but big granularity payoff. Defer until 1–5 ship.
7. **Bullet/gauge for KPIs** — skill's chart DB recommends bullet charts for KPI-vs-target grids; we can add a "focus goal" bullet (tracked vs target hours) later.

Every chart needs: legend, tooltip on hover, text labels (never color-alone), and a tabular fallback list for accessibility.

## 4. Period tabs + filtering UX patterns

- **Segmented period control**: `Today | Yesterday | This Week | This Month | Custom` as a Linear-style segmented pill — sliding indicator behind the active segment (transform-based, 200ms), arrow-key navigation. "Custom" opens a small popover with presets (last 7/14/30 days) + two date inputs.
- **Keep v1's day stepper** (‹ Today › + date input) *inside* the Today/Yesterday modes so date navigation isn't lost.
- **Filter toolbar** (sticky under the tabs): multi-select comboboxes for **App**, **Site**, **Category**, **Device/Browser**, each with type-ahead search; active filters render as dismissible chips above the charts with a "Clear all" link. Filters apply to all charts on the page (shared filter state).
- **Granularity toggle**: `By app / By category / By device` radio pills — drives chart grouping.
- **Search box** filters the top-lists table (app name substring).
- Patterns from modern analytics apps: chips-over-charts for filter visibility (Amplitude/Plausible style), URL hash persistence (`#period=week&apps=...`) so views are shareable/bookmarkable, and instant refetch with skeleton shimmer (no full-page reload).

## 5. Layout wireframes

**v2 Dashboard (period-scoped home):**
```
┌ topbar: brand · status chip · pause · settings (glass, sticky) ┐
┌ HERO: current activity card — app hue glow, big tabular timer,│
│        SVG day-progress ring, category chip                    │
├ period segmented tabs  +  filter toolbar (app/site/cat/device) │
├ KPI strip: Tracked · Idle · Active apps · Top category (4 cards)│
├ TIMELINE BAND (full width, colored segments, hover tooltips)   │
├ 2-col: stacked composition bar (category mix) │ donut (top apps)│
├ TOP LISTS: apps table + sites table w/ sparkline, search box   │
└ footer: retention/status note                                  ┘
```

**v2 Analytics page (range-oriented):**
```
├ same period tabs + filters
├ TREND AREA chart (tracked minutes/day, gradient fill)
├ CALENDAR HEATMAP (week×day, hue ramp)
├ stacked bars per day (granularity toggle)
├ treemap (phase 2) + per-category drill-down cards
└ detail panel: click any chart segment → app detail (sessions list)
```

Visual system for both: page bg `#0b0f17`, cards `#151b26` / elevated `#1b2330`, borders `rgba(255,255,255,0.07→0.10)`, ambient indigo radial glow at top, hero card indigo glow, all data hues from §2, chrome text slate/`#e6edf3`/`#8b949e`.

## 6. Applying the installed `ui-ux-pro-max` skill

Skill base: `C:\Users\santoshi dontula\.agents\skills\ui-ux-pro-max`; run `python scripts/search.py "<query>" [--domain|--design-system|--stack]` from that dir (use the absolute script path). Queries already run for this doc:

- `"...time tracking analytics dashboard dark premium" --design-system --density 8 -p "Activity Timer"` → resolved: **Dark Mode (OLED)** style, App-Shell pattern (sidebar + filter bar + KPI strip + data table + detail panel), tokens bg `#0F172A` / card `#1B2336` / accent `#22C55E`, typography **Fira Code + Fira Sans**, effects "minimal glow, dark-to-light transitions", checklist (no emoji icons, 150–300ms hover, visible focus, reduced-motion, 375/768/1024/1440 breakpoints). Adopt these tokens/effects as the v2 base; keep our indigo accent instead of green if green reads too "status-y".
- `"...vibrant colorful categories dark background" --domain color` → dark indigo-family palettes (bg `#0F0F23`, card `#1B1B30`, accent orange/green) confirm the dark+one-vivid-accent direction; they don't supply a 16-hue data palette, so §2's Tailwind-400 ramp is our own fallback (labeled as such).
- `"...time analytics dashboard charts" --domain chart` → bullet/gauge for KPI-vs-target, line/area for trend-over-time (SVG fine <1000 pts; never hue-alone for series). Use as-is.
- `"glassmorphism dark glow premium" --domain style` → glassmorphism: blur 10–20px, `rgba(255,255,255,0.1–0.2)` borders, dark-mode ✓, cost low. Apply to topbar/popovers only.

Queries still to run **during implementation**:
1. `python scripts/search.py "activity timer local tracking dark premium dashboard" --design-system --density 8 --tokens css -p "Activity Timer" --persist --output-dir "<project-root>"` → persist MASTER.md + tokens.css; re-read before each page build.
2. `--domain ux "segmented control tabs keyboard navigation"`, `"multi-select filter search chips"`, `"chart tooltip hover accessibility"`
3. `--domain ux "dark mode contrast"` (quick-reference §6 `color-dark-mode` + `color-accessible-pairs`) to validate every hue-vs-bg pair ≥4.5:1 for text.
4. `--domain typography "dashboard analytics precise"` if we want a font beyond system-ui (skill suggested Fira Sans/Fira Code).
5. `--domain icons "decorative icon aria hidden"` + Lucide/Heroicons for SVG icons (no emoji).
6. `--domain gsap "chart stagger entrance"` only if we animate chart segments (or hand-roll CSS transitions; GSAP optional).
7. Before delivery: read `references/pro-rules.md` checklist and `references/quick-reference.md` §1–§3.

## 7. Summary of key recommendations

1. Neutral chrome + vivid data color is the formula: slate/indigo shell, 16-hue Tailwind-400 palette for apps/sites/categories, deterministic hash-based per-entity color.
2. Layered elevation (3 surface steps + rising hairline borders), one ambient radial glow, glass only on topbar/popovers.
3. Hero current-activity card with glow ring + tabular timer is the premium anchor.
4. Charts in priority order: colored timeline band → stacked composition bar → donut → calendar heatmap → trend area; treemap deferred. All hand-rolled SVG, with tooltips + legends + text labels.
5. Segmented Today/Yesterday/Week/Month/Custom control with sliding pill, filter chips (app/site/category/device) + granularity toggle, hash-persisted views.
6. Drive implementation through the ui-ux-pro-max skill: persist a design system (tokens), then per-component domain searches; validate dark contrast pairs before shipping.
