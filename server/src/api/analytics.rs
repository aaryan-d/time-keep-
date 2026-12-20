//! §5.5 Data & analytics — all user-scoped (SQL `user_id` scoping everywhere;
//! client-supplied user ids are never trusted). The category rule engine runs
//! in Rust at query time (retroactive for free — SQLite has no regex).
//!
//! IDLE-AWARE ACTIVE TIME: every tracked total is clipped against the merged
//! idle intervals from `aw-watcher-afk` "idle" events (`idle_clip` helpers), so
//! unattended app/web time never counts as active. Clipping happens at QUERY
//! time — raw events are untouched (no data loss, retroactive). Default range =
//! today (local day boundary) → now.
//!
//! OPEN SEGMENTS (§20.1 S1): the agent stores an open window/afk segment with
//! duration 0 until it closes; range analytics EXTEND those rows at query time
//! (capped by the device's `last_seen` and the requested range end) so live
//! activity is never dropped. `/current`'s `current_elapsed` applies the SAME
//! `last_seen` cap to an open row's elapsed — a dead/offline device's open row
//! stops ticking at its last report instead of growing forever on the dashboard.
//!
//! BROWSER CANCEL-OUT (§18 parity): browser-exe window rows overlapping their
//! OWN device's web-event intervals are clipped out at query time too, so
//! browser time is never double-counted as both an app row and website rows —
//! including historical data ingested before agent-side suppression landed.
//! AUTHORITATIVE DEDUPE (§19): the same rule drives `/current` — when web
//! (extension) events exist for a device+interval, the desktop browser-app row
//! is SUPERSEDED by the web entry everywhere it overlaps (summary/timeline/
//! top-apps/daily/trends/sunburst via cancel-out; /current via
//! [`preferred_active`]). Web events also carry `detail`/`detail_kind`
//! (channel/subreddit/account) and `browser`, exposed via by_site/by_browser +
//! `browser`/`detail_kind` filters. When the selected web row lacks `detail`,
//! `/current` fills it from a genuinely overlapping same-domain row —
//! display-only, stored data untouched ([`web_detail_fallback`], agent mirror).
//!
//! §5 SHAPE RECONCILIATION (§20.1 S15): the plan's §5.5 lists bare arrays for
//! timeline/daily/heatmap/sunburst/trends, but every handler here wraps them in
//! `{start_ms, end_ms, …}` envelopes (the UI needs the echoed range, and the
//! wrappers carry per-response metadata like `granularity`). Additive fields
//! beyond §5 (`by_browser`, `detail`/`detail_kind`, `open`, `server_tz_offset_min`,
//! device tz fields) are deliberate extensions — the plan text is unchanged
//! (plan.md is out of this task's boundary), so these envelopes/additions are
//! the reconciled contract as built.

use std::collections::{BTreeMap, HashMap};

use axum::extract::{Extension, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::categories::{categorize, CategoryRule, MatchField, MatchType, IDLE_COLOR, UNCATEGORIZED_COLOR};
use crate::db::{Db, EventRow};
use crate::error::AppError;
use crate::idle_clip::{clip_to_active, merge_intervals};
use crate::names::{display_site, domain_from_url, is_browser_app, known_site};
use crate::state::AppState;
use crate::timeutil;
use crate::{BUCKET_AFK, BUCKET_MEDIA, BUCKET_WEB, BUCKET_WINDOW};

#[derive(Debug, Deserialize)]
pub struct RangeQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub device: Option<String>,
    /// Browser filter (data.browser, e.g. "Librewolf") — ignored by /current.
    pub browser: Option<String>,
    /// Detail-kind filter ("channel" | "subreddit" | "account").
    pub detail_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SummaryQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub device: Option<String>,
    pub category: Option<String>,
    pub app: Option<String>,
    pub site: Option<String>,
    /// Keyword search over app/site/title/domain/url (§8 P1.8).
    pub q: Option<String>,
    /// Browser filter (data.browser shipped by the extension, e.g. "Librewolf").
    pub browser: Option<String>,
    /// Detail-kind filter ("channel" | "subreddit" | "account").
    pub detail_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TimelineQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub device: Option<String>,
    pub bucket: Option<String>,
    pub category: Option<String>,
    pub browser: Option<String>,
    pub detail_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CategoryRangeQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub category: Option<String>,
    /// Optional device filter — day-bounds follow that device's clock and the
    /// rows are scoped to it (device dimension feeds every chart, §7).
    pub device: Option<String>,
    pub browser: Option<String>,
    pub detail_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TrendsQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    /// day | week | month (default day).
    pub granularity: Option<String>,
    pub category: Option<String>,
    pub device: Option<String>,
    pub browser: Option<String>,
    pub detail_kind: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExportQuery {
    pub format: Option<String>,
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub device: Option<String>,
    pub category: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct WeeklyQuery {
    pub week_start_ms: Option<i64>,
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Load + compile the user's category rules (priority order; first match wins).
pub fn load_rules(db: &Db, user_id: i64) -> Result<Vec<CategoryRule>, AppError> {
    let rows = db.list_categories(user_id)?;
    let mut rules = Vec::with_capacity(rows.len());
    for r in rows {
        let (field, mtype) = (MatchField::parse(&r.match_field), MatchType::parse(&r.match_type));
        match (field, mtype) {
            (Some(f), Some(m)) => match CategoryRule::new(r.id, &r.name, &r.color, r.priority, f, m, &r.pattern, r.productivity) {
                Ok(rule) => rules.push(rule),
                Err(e) => eprintln!("[categories] skipping invalid rule #{id}: {e}", id = r.id),
            },
            _ => eprintln!("[categories] skipping rule #{} with unknown match_field/match_type", r.id),
        }
    }
    rules.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.id.cmp(&b.id)));
    Ok(rules)
}

/// What an event row represents (v1 bucket semantics).
#[derive(Debug, Clone)]
enum Activity {
    Idle,
    App(String),
    Browser(String),
    /// Media playback session (aw-watcher-media): name = media title.
    Media(String),
}

/// Display name for a MEDIA row: the stored `title` wins (verbatim, as ingested);
/// fallback `"<site> — <detail>"`; fallback the (normalized) site. Media rows
/// must NEVER land in the App(data.app) arm — they are their own dimension.
fn media_name(data: &Value) -> String {
    let title = data.get("title").and_then(Value::as_str).unwrap_or("").trim();
    if !title.is_empty() {
        return title.to_string();
    }
    let site = display_site(data, "unknown");
    let detail = data.get("detail").and_then(Value::as_str).unwrap_or("");
    if !detail.is_empty() {
        format!("{site} — {detail}")
    } else {
        site
    }
}

/// True when a WEB row is flagged as a MEDIA tab (`data.media === true`) — the
/// extension marks tabs with an active media session. Those rows are EXCLUDED
/// from site/total aggregation everywhere: the aw-watcher-media bucket carries
/// the playback time EXACTLY ONCE (no double-count between web + media rows).
pub(crate) fn is_web_media_row(row: &EventRow) -> bool {
    row.bucket_id == BUCKET_WEB && row.data.get("media").and_then(Value::as_bool) == Some(true)
}

/// Classify a clipped event row; None = afk "not-idle" (skipped everywhere,
/// matching v1 summary semantics).
fn classify(row: &EventRow) -> Option<Activity> {
    match row.bucket_id.as_str() {
        BUCKET_AFK => {
            if row.data.get("status").and_then(Value::as_str) == Some("idle") {
                Some(Activity::Idle)
            } else {
                None
            }
        }
        BUCKET_WEB => {
            // Query-time site normalization: a KNOWN domain wins over the
            // stored label ("You Tube" → "YouTube", "chatGPT" → "ChatGPT")
            // without a DB backfill; unknown domains keep the stored site,
            // then the domain, then "unknown". Feeds by_site/timeline/
            // sunburst/export/insights consistently; grouping stays per
            // (site, detail).
            Some(Activity::Browser(display_site(&row.data, "unknown")))
        }
        BUCKET_MEDIA => {
            // Media playback: own dimension (title), never the App arm.
            Some(Activity::Media(media_name(&row.data)))
        }
        _ => {
            // Window bucket (and anything else) counts as app activity.
            let app = row.data.get("app").and_then(Value::as_str).unwrap_or("unknown");
            Some(Activity::App(app.to_string()))
        }
    }
}

/// ACTIVE-bucket policy (§20.1 S14 — CONSISTENT across every consumer):
/// everything except the afk bucket counts as active — window, web, AND custom
/// watcher buckets. afk rows are idle (status=idle → clipped/muted) or skipped
/// (not-idle → never counted). Custom buckets were previously excluded from
/// daily/heatmap/sunburst/trends/goals while summary counted them — now all
/// consumers agree.
fn is_active_bucket(bucket_id: &str) -> bool {
    bucket_id != BUCKET_AFK
}

/// §20.1 S1: extend OPEN (dur-0) window/afk segments so range analytics count
/// live activity — the mirror of `/current`'s [`current_elapsed`], capped by
/// `min(now, the device's last_seen, the requested range end)`: a device that
/// went offline stops contributing at its last report; a live device extends
/// toward now (clipped to the range). Extension feeds the idle union too
/// (open idle segments clip active rows). Web rows keep their real durations.
pub(crate) fn extend_open_segments(
    rows: Vec<EventRow>,
    now_ms: i64,
    range_end: i64,
    last_seen: &HashMap<String, i64>,
) -> Vec<EventRow> {
    rows.into_iter()
        .map(|mut row| {
            let dur = row.endtime_ms - row.starttime_ms;
            if dur == 0 && (row.bucket_id == BUCKET_WINDOW || row.bucket_id == BUCKET_AFK) {
                let cap = now_ms.min(range_end).min(*last_seen.get(&row.device_id).unwrap_or(&now_ms));
                row.endtime_ms = row.starttime_ms.max(cap);
            }
            row
        })
        .collect()
}

/// Per-device merged afk "idle" intervals `[start_ms, end_ms]` (rows are already
/// clipped to the queried range by `events_in_range`). Device attribution is
/// PRESERVED so each device's media playback only subtracts from ITS OWN idle —
/// one device's playback never un-idles another device's idle. Sorted + disjoint.
pub(crate) fn idle_intervals_by_device(rows: &[EventRow]) -> HashMap<String, Vec<(i64, i64)>> {
    let mut raw: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
    for r in rows {
        if r.bucket_id == BUCKET_AFK && r.data.get("status").and_then(Value::as_str) == Some("idle") {
            raw.entry(r.device_id.clone()).or_default().push((r.starttime_ms, r.endtime_ms));
        }
    }
    for intervals in raw.values_mut() {
        *intervals = merge_intervals(std::mem::take(intervals));
    }
    raw
}

/// Total length of a merged idle union (= idle ms within the range).
fn idle_union_ms(idle: &[(i64, i64)]) -> i64 {
    idle.iter().map(|(s, e)| e - s).sum()
}

/// Remove `sub` intervals from `base` (both sorted + disjoint): returns the parts
/// of `base` NOT covered by `sub`, sorted + disjoint. Used to subtract media
/// playback from the idle union (playback is ATTENDED time, never idle).
fn subtract_intervals(base: &[(i64, i64)], sub: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for &(s, e) in base {
        // clip_to_active yields the parts of [s,e] not covered by `sub`.
        out.extend_from_slice(&clip_to_active(s, e, sub));
    }
    merge_intervals(out)
}

// ---------------------------------------------------------------------------
// §21.2(b) — reporting gaps as IDLE
// ---------------------------------------------------------------------------

/// Idle bookkeeping for one query range.
///
/// - `afk`: the merged afk "idle" union MINUS media playback (per-device
///   subtraction) — the existing clipping source, with media time excluded.
///   Media playback is ATTENDED activity, so it never counts as idle and never
///   clips active rows; `idle_ms` therefore excludes playback too.
/// - `media`: per-device merged media-session intervals (mirror of
///   [`web_intervals_by_device`]) — kept for timeline idle-rendering consistency.
/// - `gaps`: synthesized IDLE intervals for each device's REPORTING GAPS —
///   spans where the device sent no events at all and the span is longer than
///   the idle threshold (plan §21.2: "treat a reporting gap as idle in
///   analytics"). Media rows count as device coverage, so no gap is synthesized
///   during playback. Kept PER DEVICE so one device's offline span never clips
///   another device's active rows; `idle_ms` still reports the merged union.
#[derive(Debug, Default, Clone)]
pub(crate) struct IdleBook {
    afk: Vec<(i64, i64)>,
    media: HashMap<String, Vec<(i64, i64)>>,
    gaps: HashMap<String, Vec<(i64, i64)>>,
}

impl IdleBook {
    /// Build from already-extended, range-clipped rows + the idle threshold (ms).
    pub(crate) fn new(rows: &[EventRow], range_start: i64, range_end: i64, idle_threshold_ms: i64) -> Self {
        let media = media_intervals_by_device(rows);
        // Per-device afk idle, each reduced by THAT device's media playback.
        let mut afk: Vec<(i64, i64)> = Vec::new();
        for (dev, spans) in idle_intervals_by_device(rows) {
            let reduced = match media.get(dev.as_str()) {
                Some(m) => subtract_intervals(&spans, m),
                None => spans,
            };
            afk.extend_from_slice(&reduced);
        }
        let afk = merge_intervals(afk);
        Self { afk, media, gaps: gap_idle_by_device(rows, range_start, range_end, idle_threshold_ms) }
    }

    /// Total idle ms = merged union of the (media-reduced) afk idle intervals +
    /// every device's gap-idle spans (gaps and afk idle are disjoint by
    /// construction, so this is the full "unattended" picture for the range).
    fn idle_ms(&self) -> i64 {
        let mut all = self.afk.clone();
        for g in self.gaps.values() {
            all.extend_from_slice(g);
        }
        idle_union_ms(&merge_intervals(all))
    }

    /// Exclusion intervals for ONE row: the afk union PLUS this row's own
    /// device's gap-idle spans (never another device's gaps). Media playback is
    /// already removed from `afk`, so media rows are never clipped by idle.
    fn excl_for(&self, device_id: &str) -> Vec<(i64, i64)> {
        let mut v = self.afk.clone();
        if let Some(g) = self.gaps.get(device_id) {
            v.extend_from_slice(g);
        }
        v
    }
}

/// Per-device reporting gaps (> `idle_threshold_ms`) as idle intervals. Rows
/// are already clipped to [range_start, range_end] and open segments extended,
/// so a device's "reporting stream" is the union of its event intervals. A
/// REPORTING GAP is a span between two consecutive coverage intervals of the
/// SAME device with no events in between and length > the threshold: the device
/// demonstrably reported before AND after the span, so it was not reporting
/// during it → IDLE for that device (plan §21.2).
///
/// Leading (before the first coverage) and trailing (after the last coverage)
/// spans are deliberately NOT synthesized: the range boundary is a query
/// artifact, not a reporting event, and a trailing span is indistinguishable
/// from a live-but-stationary device (which emits nothing while stable). Only
/// bracketed gaps — the off→on case — are idle. Returns a sorted, disjoint gap
/// list per device; devices with no qualifying gap are absent. Pure — tested.
pub(crate) fn gap_idle_by_device(
    rows: &[EventRow],
    _range_start: i64,
    _range_end: i64,
    idle_threshold_ms: i64,
) -> HashMap<String, Vec<(i64, i64)>> {
    let mut per_device: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
    for r in rows {
        per_device.entry(r.device_id.clone()).or_default().push((r.starttime_ms, r.endtime_ms));
    }
    let mut gaps = HashMap::new();
    for (device, spans) in per_device {
        let merged = merge_intervals(spans);
        let mut list: Vec<(i64, i64)> = Vec::new();
        // Gap between consecutive disjoint coverage spans.
        for w in merged.windows(2) {
            let gap_start = w[0].1;
            let gap_end = w[1].0;
            if gap_end > gap_start && gap_end - gap_start > idle_threshold_ms {
                list.push((gap_start, gap_end));
            }
        }
        if !list.is_empty() {
            gaps.insert(device, list);
        }
    }
    gaps
}

// ---------------------------------------------------------------------------
// Browser cancel-out (§18 parity, query-time — works for historical data)
// ---------------------------------------------------------------------------

/// Merged web-event intervals PER DEVICE. The cancel-out source for browser-exe
/// app rows: a browser's window time overlapping its OWN device's web events is
/// cancelled at query time so it isn't double-counted as both an app row and
/// website rows (the agent suppresses these live; this covers data ingested
/// before that landed). Per-device scoping keeps another device's browsing from
/// cancelling this device's browser window.
pub(crate) fn web_intervals_by_device(rows: &[EventRow]) -> HashMap<String, Vec<(i64, i64)>> {
    let mut raw: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
    for r in rows {
        if r.bucket_id == BUCKET_WEB {
            raw.entry(r.device_id.clone()).or_default().push((r.starttime_ms, r.endtime_ms));
        }
    }
    for intervals in raw.values_mut() {
        *intervals = merge_intervals(std::mem::take(intervals));
    }
    raw
}

/// Merged media-session intervals PER DEVICE (mirror of [`web_intervals_by_device`]).
/// Source for subtracting playback from the idle union: media time is ATTENDED,
/// so it never counts as idle and never clips active rows. Per-device scoping
/// keeps one device's playback from un-idling another device's idle.
pub(crate) fn media_intervals_by_device(rows: &[EventRow]) -> HashMap<String, Vec<(i64, i64)>> {
    let mut raw: HashMap<String, Vec<(i64, i64)>> = HashMap::new();
    for r in rows {
        if r.bucket_id == BUCKET_MEDIA {
            raw.entry(r.device_id.clone()).or_default().push((r.starttime_ms, r.endtime_ms));
        }
    }
    for intervals in raw.values_mut() {
        *intervals = merge_intervals(std::mem::take(intervals));
    }
    raw
}

/// Effective (counted) sub-intervals of a row: idle overlaps are always removed
/// (afk union + this row's OWN device's reporting-gap idle spans), and
/// browser-exe WINDOW rows additionally have their same-device web intervals
/// removed (cancel-out — see [`web_intervals_by_device`]). Web/afk rows only
/// lose idle overlap.
pub(crate) fn effective_intervals(
    row: &EventRow,
    book: &IdleBook,
    web_by_device: &HashMap<String, Vec<(i64, i64)>>,
) -> Vec<(i64, i64)> {
    let mut excl: Vec<(i64, i64)> = book.excl_for(&row.device_id);
    if row.bucket_id == BUCKET_WINDOW {
        let app = row.data.get("app").and_then(Value::as_str).unwrap_or("");
        let exe = row.data.get("exe").and_then(Value::as_str).unwrap_or("");
        if is_browser_app(app, exe) {
            if let Some(web) = web_by_device.get(&row.device_id) {
                excl.extend_from_slice(web);
            }
        }
    }
    if excl.is_empty() {
        return clip_to_active(row.starttime_ms, row.endtime_ms, &[]);
    }
    let merged = merge_intervals(excl);
    clip_to_active(row.starttime_ms, row.endtime_ms, &merged)
}

/// Sum of effective sub-interval lengths (active ms after idle + cancel-out).
pub(crate) fn effective_ms(row: &EventRow, book: &IdleBook, web_by_device: &HashMap<String, Vec<(i64, i64)>>) -> i64 {
    effective_intervals(row, book, web_by_device)
        .iter()
        .map(|(s, e)| e - s)
        .sum()
}

/// Row-level browser filter match (data.browser, case-insensitive).
fn row_matches_browser(row: &EventRow, want: &str) -> bool {
    row.data.get("browser").and_then(Value::as_str).is_some_and(|v| v.eq_ignore_ascii_case(want))
}

/// Row-level detail-kind filter match (data.detail_kind, case-insensitive).
fn row_matches_detail_kind(row: &EventRow, want: &str) -> bool {
    row.data.get("detail_kind").and_then(Value::as_str).is_some_and(|v| v.eq_ignore_ascii_case(want))
}

/// Category name for an event (rule engine, query time → retroactive).
fn category_name(rules: &[CategoryRule], row: &EventRow) -> String {
    categorize(rules, &row.data)
        .map(|r| r.name.clone())
        .unwrap_or_else(|| "Uncategorized".to_string())
}

/// Color for a category name: the rule's color when defined, muted gray for
/// "Uncategorized", deterministic vivid hue otherwise.
fn category_color(rules: &[CategoryRule], name: &str) -> String {
    rules
        .iter()
        .find(|r| r.name.eq_ignore_ascii_case(name))
        .map(|r| r.color.clone())
        .unwrap_or_else(|| if name == "Uncategorized" { UNCATEGORIZED_COLOR.to_string() } else { crate::categories::hue_color(name) })
}

/// One top-site row: site brand + optional detail (channel/subreddit/account)
/// with a per-browser breakdown (`data.browser` from the extension).
struct SiteRow {
    name: String,
    domain: String,
    detail: String,
    detail_kind: String,
    ms: i64,
    browsers: Vec<(String, i64)>, // sorted desc by ms; empty when no browser reported
}

/// One media row: playback session grouped by (title, site, platform, media_type).
/// `site` is the query-time-normalized display brand; title/platform/media_type
/// ride through verbatim from the media event's data.
struct MediaRow {
    title: String,
    site: String,
    platform: String,
    media_type: String,
    ms: i64,
}

/// Row-level aggregation used by all summary paths. Active rows are clipped
/// against the merged idle union (`idle`) so unattended time never counts, AND
/// browser-exe app rows are cancelled against same-device web intervals
/// (`web_by_device`) so browser time isn't double-counted as both an app row
/// and website rows. Media-tab web rows (`data.media === true`) are EXCLUDED
/// (the aw-watcher-media bucket carries playback exactly once). `idle_ms` is the
/// union length (never a raw sum); `media_ms` is the total playback ms.
struct RowAgg {
    total_ms: i64,
    idle_ms: i64,
    media_ms: i64,
    by_app: Vec<(String, i64)>,
    by_site: Vec<SiteRow>,
    by_media: Vec<MediaRow>,
    by_browser: Vec<(String, i64)>,
    by_device: Vec<(String, i64)>,
    by_category: Vec<(String, i64)>,
}

fn aggregate_rows(
    rows: &[EventRow],
    rules: &[CategoryRule],
    book: &IdleBook,
    web_by_device: &HashMap<String, Vec<(i64, i64)>>,
) -> RowAgg {
    let mut total = 0i64;
    let mut media_ms = 0i64;
    let mut apps: HashMap<String, i64> = HashMap::new();
    // (site name, domain, detail) → (ms, detail_kind, per-browser ms)
    let mut sites: HashMap<(String, String, String), (i64, String, HashMap<String, i64>)> = HashMap::new();
    // (title, site, platform, media_type) → ms  (media playback breakdown)
    let mut media: HashMap<(String, String, String, String), i64> = HashMap::new();
    let mut browsers: HashMap<String, i64> = HashMap::new();
    let mut devices: HashMap<String, i64> = HashMap::new();
    let mut cats: HashMap<String, i64> = HashMap::new();

    for row in rows {
        match classify(row) {
            // Idle is accounted once via the merged union below (not per row).
            Some(Activity::Idle) => {}
            Some(Activity::App(name)) => {
                let dur = effective_ms(row, book, web_by_device);
                if dur <= 0 {
                    continue;
                }
                total += dur;
                *apps.entry(name).or_insert(0) += dur;
                *devices.entry(row.device_id.clone()).or_insert(0) += dur;
                *cats.entry(category_name(rules, row)).or_insert(0) += dur;
            }
            Some(Activity::Browser(name)) => {
                // Media-tab web rows are EXCLUDED (the media bucket carries the
                // playback exactly once — no double-count between web + media).
                if is_web_media_row(row) {
                    continue;
                }
                let dur = effective_ms(row, book, web_by_device);
                if dur <= 0 {
                    continue;
                }
                total += dur;
                let domain = row.data.get("domain").and_then(Value::as_str).unwrap_or("").to_string();
                let detail = row.data.get("detail").and_then(Value::as_str).unwrap_or("").to_string();
                let kind = row.data.get("detail_kind").and_then(Value::as_str).unwrap_or("");
                let entry = sites.entry((name, domain, detail)).or_insert_with(|| (0, String::new(), HashMap::new()));
                entry.0 += dur;
                if entry.1.is_empty() && !kind.is_empty() {
                    entry.1 = kind.to_string();
                }
                if let Some(b) = row.data.get("browser").and_then(Value::as_str) {
                    if !b.is_empty() {
                        *entry.2.entry(b.to_string()).or_insert(0) += dur;
                        *browsers.entry(b.to_string()).or_insert(0) += dur;
                    }
                }
                *devices.entry(row.device_id.clone()).or_insert(0) += dur;
                *cats.entry(category_name(rules, row)).or_insert(0) += dur;
            }
            Some(Activity::Media(name)) => {
                // Media playback counts as ACTIVE exactly once (media bucket row).
                // Groups by (title, site, platform, media_type); site is the
                // normalized display brand. Categorization runs on domain/platform
                // so the Media preset is picked up like any other active row.
                let dur = effective_ms(row, book, web_by_device);
                if dur <= 0 {
                    continue;
                }
                total += dur;
                media_ms += dur;
                let site = display_site(&row.data, "unknown");
                let title = name;
                let platform = row.data.get("platform").and_then(Value::as_str).unwrap_or("").to_string();
                let media_type = row.data.get("media_type").and_then(Value::as_str).unwrap_or("").to_string();
                *media.entry((title, site, platform, media_type)).or_insert(0) += dur;
                *devices.entry(row.device_id.clone()).or_insert(0) += dur;
                *cats.entry(category_name(rules, row)).or_insert(0) += dur;
            }
            None => {} // afk not-idle: skipped (v1 semantics)
        }
    }

    let mut by_app: Vec<(String, i64)> = apps.into_iter().collect();
    by_app.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut by_site: Vec<SiteRow> = sites
        .into_iter()
        .map(|((name, domain, detail), (ms, kind, browser_map))| {
            let mut browsers: Vec<(String, i64)> = browser_map.into_iter().collect();
            browsers.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            SiteRow { name, domain, detail, detail_kind: kind, ms, browsers }
        })
        .collect();
    by_site.sort_by(|a, b| b.ms.cmp(&a.ms).then(a.name.cmp(&b.name)).then(a.detail.cmp(&b.detail)));
    let mut by_media: Vec<MediaRow> = media
        .into_iter()
        .map(|((title, site, platform, media_type), ms)| MediaRow { title, site, platform, media_type, ms })
        .collect();
    by_media.sort_by(|a, b| b.ms.cmp(&a.ms).then(a.title.cmp(&b.title)).then(a.site.cmp(&b.site)));
    let mut by_browser: Vec<(String, i64)> = browsers.into_iter().collect();
    by_browser.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut by_device: Vec<(String, i64)> = devices.into_iter().collect();
    by_device.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut by_category: Vec<(String, i64)> = cats.into_iter().collect();
    by_category.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    RowAgg {
        total_ms: total,
        idle_ms: book.idle_ms(),
        media_ms,
        by_app,
        by_site,
        by_media,
        by_browser,
        by_device,
        by_category,
    }
}

/// Apply summary filters (category/app/site/browser/detail_kind/q) to rows.
/// AND-combined.
fn apply_filters(rows: Vec<EventRow>, rules: &[CategoryRule], q: &SummaryQuery) -> Vec<EventRow> {
    let cat_filter = q.category.as_deref();
    let app_filter = q.app.as_deref();
    let site_filter = q.site.as_deref();
    let browser_filter = q.browser.as_deref();
    let kind_filter = q.detail_kind.as_deref();
    let kw = q.q.as_deref().map(|s| s.to_lowercase());

    rows.into_iter()
        .filter(|row| {
            // Media-tab web rows are excluded everywhere (the media bucket
            // carries playback exactly once — see [`is_web_media_row`]).
            if is_web_media_row(row) {
                return false;
            }
            if let Some(cf) = cat_filter {
                // Idle time belongs to no category → excluded when filtering.
                if !is_active_bucket(&row.bucket_id) {
                    return false;
                }
                if !category_name(rules, row).eq_ignore_ascii_case(cf) {
                    return false;
                }
            }
            if let Some(af) = app_filter {
                if row.bucket_id != BUCKET_WINDOW {
                    return false;
                }
                match row.data.get("app").and_then(Value::as_str) {
                    Some(v) if v.eq_ignore_ascii_case(af) => {}
                    _ => return false,
                }
            }
            if let Some(sf) = site_filter {
                if row.bucket_id != BUCKET_WEB {
                    return false;
                }
                let site = row.data.get("site").and_then(Value::as_str).unwrap_or("");
                let domain = row.data.get("domain").and_then(Value::as_str).unwrap_or("");
                // Compare against the NORMALIZED display name too: a row shown
                // as "YouTube" (odd stored label + known domain) must be
                // findable by site=YouTube, exactly like the by_site label.
                let normalized = known_site(domain).is_some_and(|s| s.eq_ignore_ascii_case(sf));
                if !normalized && !site.eq_ignore_ascii_case(sf) && !domain.eq_ignore_ascii_case(sf) {
                    return false;
                }
            }
            if let Some(bf) = browser_filter {
                if !row_matches_browser(row, bf) {
                    return false;
                }
            }
            if let Some(kf) = kind_filter {
                if !row_matches_detail_kind(row, kf) {
                    return false;
                }
            }
            if let Some(k) = &kw {
                let hay = [
                    row.data.get("app").and_then(Value::as_str).unwrap_or("").to_lowercase(),
                    row.data.get("site").and_then(Value::as_str).unwrap_or("").to_lowercase(),
                    row.data.get("detail").and_then(Value::as_str).unwrap_or("").to_lowercase(),
                    row.data.get("browser").and_then(Value::as_str).unwrap_or("").to_lowercase(),
                    row.data.get("title").and_then(Value::as_str).unwrap_or("").to_lowercase(),
                    row.data.get("domain").and_then(Value::as_str).unwrap_or("").to_lowercase(),
                    row.data.get("url").and_then(Value::as_str).unwrap_or("").to_lowercase(),
                ]
                .join(" ");
                if !hay.contains(k) {
                    return false;
                }
            }
            true
        })
        .collect()
}

/// Merged timeline segments (v1 interval-merge semantics + category colors).
struct Segment {
    start_ms: i64,
    end_ms: i64,
    kind: String,
    name: String,
    color: String,
}

const TIMELINE_CAP: usize = 2000;

/// Timeline segments: active app/web rows are CLIPPED against the idle union
/// (idle overlaps become gaps) — and browser-exe app rows are additionally
/// cancelled against same-device web intervals (cancel-out, see
/// [`effective_intervals`]) — and afk "idle" rows render as muted "idle"
/// segments, so the band shows exactly what was watched vs. away without
/// double-counting browser time.
fn build_timeline(
    rows: &[EventRow],
    rules: &[CategoryRule],
    bucket_filter: Option<&str>,
    book: &IdleBook,
    web_by_device: &HashMap<String, Vec<(i64, i64)>>,
) -> Vec<Segment> {
    let mut raw: Vec<(i64, i64, String, String, String)> = Vec::new(); // start,end,kind,name,color
    for row in rows {
        if let Some(b) = bucket_filter {
            if row.bucket_id != b {
                continue;
            }
        }
        let activity = classify(row);
        let (kind, name) = match activity {
            Some(Activity::Idle) => ("idle", "Idle".to_string()),
            Some(Activity::App(n)) => ("app", n),
            Some(Activity::Browser(n)) => {
                // Media-tab web rows are represented by media segments
                // (exactly-once in the band — see [`is_web_media_row`]).
                if is_web_media_row(row) {
                    continue;
                }
                ("browser", n)
            }
            Some(Activity::Media(n)) => ("media", n),
            None => continue, // afk not-idle: skipped (v1 semantics)
        };
        let color = if kind == "idle" {
            IDLE_COLOR.to_string()
        } else {
            match categorize(rules, &row.data) {
                Some(r) => r.color.clone(),
                None => crate::categories::hue_color(&name),
            }
        };
        if kind == "idle" {
            // Idle rows render as the media-REDUCED afk union: playback is
            // attended, so idle segments shrink by that device's media time
            // (consistent with idle_ms). Zero-length pieces render nothing.
            let media = book.media.get(row.device_id.as_str());
            let pieces = match media {
                Some(m) => clip_to_active(row.starttime_ms, row.endtime_ms, m),
                None => clip_to_active(row.starttime_ms, row.endtime_ms, &[]),
            };
            for (s, e) in pieces {
                if e > s {
                    raw.push((s, e, kind.to_string(), name.clone(), color.clone()));
                }
            }
        } else {
            // Active rows: idle overlaps (afk + own-device reporting gaps) become
            // gaps; browser-exe rows also lose their same-device web overlap
            // (cancel-out). Media rows are never clipped by idle (playback is
            // subtracted from the idle union), so they render their full extent.
            for (s, e) in effective_intervals(row, book, web_by_device) {
                raw.push((s, e, kind.to_string(), name.clone(), color.clone()));
            }
        }
    }

    // §21.2(b): reporting gaps render as muted IDLE segments too, so the band
    // shows the off→on gap as idle rather than an unexplained blank. Gaps are
    // device-level (not bucket rows), so they render regardless of bucket_filter;
    // the merge step below folds them into adjacent idle segments.
    for gaps in book.gaps.values() {
        for &(s, e) in gaps {
            raw.push((s, e, "idle".to_string(), "Idle".to_string(), IDLE_COLOR.to_string()));
        }
    }

    // Sort by start; merge adjacent intervals with the same (kind, name).
    raw.sort_by(|a, b| a.0.cmp(&b.0).then(b.1.cmp(&a.1)));
    let mut out: Vec<Segment> = Vec::with_capacity(raw.len().min(TIMELINE_CAP));
    for (start, end, kind, name, color) in raw {
        match out.last_mut() {
            Some(last) if last.kind == kind && last.name == name && start <= last.end_ms => {
                last.end_ms = last.end_ms.max(end);
            }
            _ => {
                if out.len() >= TIMELINE_CAP {
                    break;
                }
                out.push(Segment { start_ms: start, end_ms: end, kind, name, color });
            }
        }
    }
    out
}

fn segment_json(s: &Segment) -> Value {
    json!({ "start_ms": s.start_ms, "end_ms": s.end_ms, "type": s.kind, "name": s.name, "color": s.color })
}

fn date_str_from_day_index(idx: i64) -> String {
    let (y, m, d) = timeutil::civil_from_days(idx);
    format!("{y:04}-{m:02}-{d:02}")
}

// ---------------------------------------------------------------------------
// GET /api/v2/current — live latest merged event (§5.5)
// ---------------------------------------------------------------------------

/// AUTHORITATIVE DEDUPE (§19) for /current: when the latest active row is a
/// browser-app WINDOW row, a same-device WEB row overlapping its interval
/// SUPERSEDES it — the extension's website entry is the authoritative record of
/// what the user is doing in that browser, while the desktop app row is only the
/// generic fallback. This mirrors the query-time cancel-out below (browser time
/// is counted once, as web) so /current never reports "Firefox" while the
/// extension's web rows cover the same interval — even when the app row started
/// LATER (recent_events orders by starttime DESC, so the app row would otherwise
/// win). Non-browser apps, other devices, and non-overlapping rows are untouched.
fn preferred_active<'a>(rows: &'a [EventRow], active: Option<&'a EventRow>) -> Option<&'a EventRow> {
    let a = match active {
        Some(a) => a,
        None => return None,
    };
    if a.bucket_id != BUCKET_WINDOW {
        return Some(a); // web/afk rows: nothing to supersede
    }
    let app = a.data.get("app").and_then(Value::as_str).unwrap_or("");
    let exe = a.data.get("exe").and_then(Value::as_str).unwrap_or("");
    if !is_browser_app(app, exe) {
        return Some(a); // non-browser app: web events don't supersede it
    }
    // Latest same-device web row whose interval overlaps the window row.
    let mut best: Option<&EventRow> = None;
    for r in rows {
        if r.bucket_id != BUCKET_WEB || r.device_id != a.device_id {
            continue;
        }
        if r.starttime_ms > a.endtime_ms || r.endtime_ms < a.starttime_ms {
            continue; // no overlap
        }
        match best {
            Some(b) if r.starttime_ms <= b.starttime_ms => {}
            _ => best = Some(r),
        }
    }
    best.or(Some(a))
}

/// Domain of a web row for same-domain matching: the stored `domain`, else
/// derived from `url` (same lowercase normalization as the ingest enrichment).
/// None when neither yields anything usable. Mirror of the agent's
/// `web_row_domain` (agent/src/api.rs).
fn web_row_domain(row: &EventRow) -> Option<String> {
    if let Some(d) = row.data.get("domain").and_then(Value::as_str) {
        let d = d.trim().to_ascii_lowercase();
        if !d.is_empty() {
            return Some(d);
        }
    }
    let url = row.data.get("url").and_then(Value::as_str)?;
    domain_from_url(url)
}

/// DISPLAY-LEVEL detail fallback for `/current` (intermittent YouTube channel
/// loss) — server mirror of the agent's `web_detail_fallback`
/// (agent/src/api.rs): when the selected web row carries NO `detail`, look for
/// a SAME-DOMAIN web row (same device) that GENUINELY overlaps the current
/// row's interval AND carries a `detail`, and report that detail (+ its kind)
/// instead of null. The LATEST matching row wins (starttime, then id). Stored
/// data is NEVER altered — this only shapes the response; summary/by_site and
/// exports keep the rows exactly as ingested.
///
/// Overlap is STRICT (positive-length): the extension tiles web segments
/// end-to-end (an old segment closes exactly where the next opens), so an
/// adjacent previous page must NOT leak its detail into the current one.
/// An open (dur-0) current row counts up to `now_ms`; an open CANDIDATE must
/// have started within the current interval — a duration-0 row that predates
/// it is crash residue, not a live segment, and its detail must not surface
/// either. Candidates come from the rows `/current` already loaded
/// (`recent_events`, newest first); the agent queries its local cache for the
/// same interval — same semantics, no extra round-trip on this hot endpoint.
fn web_detail_fallback(rows: &[EventRow], current: &EventRow, now_ms: i64) -> Option<(String, String)> {
    let domain = web_row_domain(current)?;
    // Current interval: [start, end]; an open (dur-0) row runs to now.
    let cur_end = if current.endtime_ms == current.starttime_ms {
        now_ms.max(current.starttime_ms)
    } else {
        current.endtime_ms
    };
    rows.iter()
        .filter(|r| r.bucket_id == BUCKET_WEB && r.id != current.id && r.device_id == current.device_id)
        .filter(|r| web_row_domain(r).as_deref() == Some(domain.as_str()))
        .filter(|r| {
            let open = r.endtime_ms == r.starttime_ms;
            // Open candidates count up to now; closed ones use their stored end.
            let cand_end = if open { now_ms } else { r.endtime_ms };
            // STRICT overlap: excludes single-point adjacency (segment tiling).
            let overlaps = r.starttime_ms < cur_end && cand_end > current.starttime_ms;
            // An open candidate must start within the current interval —
            // earlier duration-0 rows are unclosed residue, not live segments.
            let open_is_fresh = !open || r.starttime_ms >= current.starttime_ms;
            overlaps && open_is_fresh
        })
        .filter(|r| !r.data.get("detail").and_then(Value::as_str).unwrap_or("").is_empty())
        .max_by_key(|r| (r.starttime_ms, r.id))
        .map(|r| (
            r.data.get("detail").and_then(Value::as_str).unwrap_or("").to_string(),
            r.data.get("detail_kind").and_then(Value::as_str).unwrap_or("").to_string(),
        ))
}

/// The device's last report, or `now_ms` when the device is unknown (treated as
/// live) — the same fallback [`extend_open_segments`] uses for its cap.
fn last_seen_or(now_ms: i64, last_seen: &HashMap<String, i64>, device_id: &str) -> i64 {
    last_seen.get(device_id).copied().unwrap_or(now_ms)
}

/// Elapsed for the latest row (§16.2 emission model — mirrors the agent's read
/// side): an agent-bucket row (window/afk) still reading duration 0 is an OPEN
/// segment. HARDENING: the elapsed is capped by the device's last report —
/// `min(now_ms, last_seen_ms)`, mirroring [`extend_open_segments`] — so a
/// dead/offline device's open row stops ticking at its last heartbeat instead
/// of growing forever on the dashboard. Closed rows pass through with their
/// recorded duration; extension-fed web rows carry real durations from their
/// own heartbeats and are untouched.
fn current_elapsed(row: &EventRow, now_ms: i64, last_seen_ms: i64) -> i64 {
    let dur = row.endtime_ms - row.starttime_ms;
    if dur == 0 && (row.bucket_id == BUCKET_WINDOW || row.bucket_id == BUCKET_AFK) {
        let cap = now_ms.min(last_seen_ms);
        return (cap - row.starttime_ms).max(0);
    }
    dur
}

/// STALE WINDOW for the "Now playing" chip: the extension's media heartbeat
/// reports `duration_ms = now - startMs` every ≤30 s, so the latest media row's
/// `endtime_ms` is the LAST HEARTBEAT time — always slightly in the PAST relative
/// to the server's `now` at query time. Requiring `endtime >= now` would make the
/// chip flicker to null between heartbeats even while playback is active. 45 s
/// covers the ≤30 s heartbeat cadence plus margin (same-machine clocks, skew ~0).
/// Display-only: it never inflates stored durations or media_ms/by_media totals.
const MEDIA_STALE_WINDOW_MS: i64 = 45_000;

/// ADDITIVE media field for `/current`: the latest media-playback session that is
/// still running — its last heartbeat's endtime is within `MEDIA_STALE_WINDOW_MS`
/// of now (the heartbeat's endtime lags `now` between beats, so "running"
/// tolerates that lag instead of requiring `endtime >= now`). Media is ADDITIVE —
/// it never replaces the browsing/app entry. Returns the session's
/// (title, site, platform, media_type, duration_ms) or None when no session is
/// running. `duration_ms` is the elapsed so far from the STORED row — capped at
/// now, never inflated by the stale window. `rows` comes from `recent_events`
/// (starttime DESC), so the FIRST media row is the latest session; a dur-0 row
/// (opened but never heartbeated) is crash residue and never counts as running,
/// even within the stale window.
fn current_media(rows: &[EventRow], now_ms: i64) -> Option<Value> {
    let m = rows.iter().find(|r| r.bucket_id == BUCKET_MEDIA)?;
    // Crash residue: a dur-0 row (opened but never heartbeated) never counts as
    // running — the stale window must not resurrect it or show a 0-ms session.
    if m.endtime_ms <= m.starttime_ms {
        return None;
    }
    if m.endtime_ms < now_ms.saturating_sub(MEDIA_STALE_WINDOW_MS) {
        return None; // session ended — last heartbeat older than the stale window
    }
    let duration = (m.endtime_ms.min(now_ms) - m.starttime_ms).max(0);
    Some(json!({
        "title": media_name(&m.data),
        "site": display_site(&m.data, "unknown"),
        "platform": m.data.get("platform").and_then(Value::as_str).unwrap_or(""),
        "media_type": m.data.get("media_type").and_then(Value::as_str).unwrap_or(""),
        "duration_ms": duration,
    }))
}

pub async fn current(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<Value>, AppError> {
    let rows = state.db.recent_events(principal.user_id, q.device.as_deref(), 50)?;
    let now = timeutil::now_ms();
    // HARDENING (mirror of extend_open_segments): an OPEN row's elapsed is
    // capped by the device's last report — a dead/offline device's open row
    // cannot tick forever on the dashboard. Unknown device → live (now cap).
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    // ADDITIVE media field: the latest still-running media-playback session
    // (never replaces the browsing/app entry). Computed once, attached to every
    // response shape so the UI can always read `media`.
    let media = current_media(&rows, now);

    // Latest active (window/web) event and the LATEST afk event (any status —
    // a newer "not-idle" means the user is back, even if an older idle row exists).
    let mut active: Option<&EventRow> = None;
    let mut afk_latest: Option<&EventRow> = None;
    for row in &rows {
        if active.is_none() && is_active_bucket(&row.bucket_id) {
            active = Some(row);
        }
        if afk_latest.is_none() && row.bucket_id == BUCKET_AFK {
            afk_latest = Some(row);
        }
        if active.is_some() && afk_latest.is_some() {
            break;
        }
    }

    // §19 AUTHORITATIVE DEDUPE: a browser-app row overlapping same-device web
    // events is SUPERSEDED by the web entry — /current reports the website, not
    // the generic browser app (browser time counted once, as web).
    let active = preferred_active(&rows, active);

    // §21.2 — OFFLINE DEVICE IS IDLE, NOT A STALE CARD: a device that stopped
    // reporting more than the idle threshold ago is offline. Its stale rows are
    // not "current activity" — report idle (since its last report) instead of a
    // frozen multi-hour app card that keeps the hero timer guessing. This is the
    // /current mirror of the analytics reporting-gap-as-idle rule.
    let settings = state.db.get_settings(principal.user_id)?;
    let idle_threshold_ms = settings.idle_threshold_secs.saturating_mul(1000);
    let report_device = active
        .map(|a| a.device_id.clone())
        .or_else(|| afk_latest.map(|a| a.device_id.clone()));
    if let Some(dev) = report_device {
        let ls = last_seen_or(now, &last_seen, &dev);
        if now.saturating_sub(ls) > idle_threshold_ms {
            return Ok(Json(json!({
                "type": "idle", "app": null, "title": null, "url": null, "domain": null, "site": null,
                "detail": null, "detail_kind": null, "browser": null,
                // Idle since the device's last report; duration = offline span.
                "since_ms": ls, "duration_ms": now.saturating_sub(ls),
                "open": false, "device": dev,
                "media": media,
            })));
        }
    }

    // Idle wins when the latest afk event is "idle" AND its interval overlaps
    // the latest activity (or there is no activity) — an app segment overlapping
    // idle is reported as idle, not active.
    let idle_wins = match (active, afk_latest) {
        (_, Some(a)) if a.data.get("status").and_then(Value::as_str) == Some("idle") => match active {
            Some(act) => a.starttime_ms <= act.endtime_ms && a.endtime_ms >= act.starttime_ms,
            None => true,
        },
        _ => false,
    };

    if idle_wins {
        let i = afk_latest.unwrap();
        return Ok(Json(json!({
            "type": "idle", "app": null, "title": null, "url": null, "domain": null, "site": null,
            "detail": null, "detail_kind": null, "browser": null,
            "since_ms": i.starttime_ms, "duration_ms": current_elapsed(i, now, last_seen_or(now, &last_seen, &i.device_id)),
            // §20.1 S14: open = the segment is still running (dur-0 agent row).
            // Closed/stale rows report their recorded extent — consumers (the UI
            // hero timer) must NOT keep ticking on a stale row from a dead device.
            "open": i.endtime_ms == i.starttime_ms && i.bucket_id == BUCKET_AFK,
            "device": i.device_id,
            // Media can keep playing while afk reports idle (no keyboard input) —
            // the additive media field still reports a running session.
            "media": media,
        })));
    }

    match active {
        None => Ok(Json(json!({
            "type": null, "app": null, "title": null, "url": null, "domain": null, "site": null,
            "detail": null, "detail_kind": null, "browser": null,
            "since_ms": null, "duration_ms": 0, "open": false, "device": q.device.clone(),
            "media": media,
        }))),
        Some(a) => {
            let kind = match a.bucket_id.as_str() {
                BUCKET_WEB => "browser",
                BUCKET_MEDIA => "media",
                _ => "app",
            };
            // Query-time site normalization: a KNOWN domain beats the stored
            // label ("You Tube" → "YouTube", "chatGPT" → "ChatGPT") without a
            // DB backfill; unknown domains keep the stored site. Same rule as
            // the by_site/timeline labels (classify → display_site).
            let site = match known_site(a.data.get("domain").and_then(Value::as_str).unwrap_or("")) {
                Some(s) => Some(s.to_string()),
                None => a.data.get("site").and_then(Value::as_str).map(str::to_string),
            };
            // Website detail (channel/subreddit/account) + browser dimension.
            // DISPLAY-LEVEL fallback (agent mirror, intermittent YouTube channel
            // loss): when the selected web row lacks detail, report the detail
            // (+kind) of a same-domain web row that genuinely overlaps this row's
            // interval — stored data untouched (summary/by_site keep the rows as
            // ingested). The row's OWN detail always wins; window/app rows have
            // no detail to fall back on.
            let mut detail = a.data.get("detail").and_then(Value::as_str).map(str::to_string);
            let mut detail_kind = a.data.get("detail_kind").and_then(Value::as_str).map(str::to_string);
            if a.bucket_id == BUCKET_WEB && detail.as_deref().unwrap_or("").is_empty() {
                if let Some((fb_detail, fb_kind)) = web_detail_fallback(&rows, a, now) {
                    detail = Some(fb_detail);
                    if !fb_kind.is_empty() {
                        detail_kind = Some(fb_kind);
                    }
                }
            }
            Ok(Json(json!({
                "type": kind,
                "app": a.data.get("app").and_then(Value::as_str),
                // Hero-sub contract: the stored title ships through when present
                // (the hero shows the video title, never the raw url); title-less
                // rows answer null and url/domain carry the display fallback.
                // Ingest stores the extension/agent title verbatim (enrichment
                // never touches it) — pinned by the ingest + e2e tests.
                "title": a.data.get("title").and_then(Value::as_str),
                "url": a.data.get("url").and_then(Value::as_str),
                "domain": a.data.get("domain").and_then(Value::as_str),
                "site": site,
                "detail": detail.as_deref(),
                "detail_kind": detail_kind.as_deref(),
                "browser": a.data.get("browser").and_then(Value::as_str),
                "since_ms": a.starttime_ms,
                // OPEN segments report continuous elapsed up to the device's last
                // report (extend_open_segments' cap); closed rows report their
                // recorded duration.
                "duration_ms": current_elapsed(a, now, last_seen_or(now, &last_seen, &a.device_id)),
                "open": a.endtime_ms == a.starttime_ms
                    && (a.bucket_id == BUCKET_WINDOW || a.bucket_id == BUCKET_AFK),
                "device": a.device_id,
                // ADDITIVE media field (running playback session, or null) —
                // never replaces the browsing/app entry above.
                "media": media,
            })))
        }
    }
}

// ---------------------------------------------------------------------------
// GET /api/v2/summary (§5.5)
// ---------------------------------------------------------------------------

pub async fn summary(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<SummaryQuery>,
) -> Result<Json<Value>, AppError> {
    let settings = state.db.get_settings(principal.user_id)?;
    let device = q.device.as_deref();
    // Day bounds follow the selected device's clock (merged → user setting /
    // single-device fallback / server-local).
    let offset = state.db.resolve_offset_ms(principal.user_id, device, &settings);
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour, offset)?;
    let rules = load_rules(&state.db, principal.user_id)?;

    // One row-level pass backs every path: idle clipping is interval math that
    // SQL GROUP BY can't express, and the rule engine needs rows anyway. The
    // cancel-out source (web intervals per device) is computed from the UNFILTERED
    // rows so filtering never changes what gets cancelled. Open (dur-0) segments
    // are extended first (§20.1 S1) so the idle union + totals see live activity.
    // §21.2(b): reporting gaps beyond the idle threshold fold into the idle union
    // as IDLE, so an off→on gap is shown as idle instead of vanishing.
    let now = timeutil::now_ms();
    let idle_threshold_ms = settings.idle_threshold_secs.saturating_mul(1000);
    let rows = state.db.events_in_range(principal.user_id, start, end, device)?;
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    let rows = extend_open_segments(rows, now, end, &last_seen);
    let book = IdleBook::new(&rows, start, end, idle_threshold_ms);
    let web_by_device = web_intervals_by_device(&rows);

    let filtered_path =
        q.category.is_some() || q.app.is_some() || q.site.is_some() || q.q.is_some() || q.browser.is_some() || q.detail_kind.is_some();
    let rows = if filtered_path { apply_filters(rows, &rules, &q) } else { rows };
    let agg = aggregate_rows(&rows, &rules, &book, &web_by_device);

    let devices = state.db.list_devices(principal.user_id)?;
    let host: HashMap<String, String> = devices
        .into_iter()
        .map(|d| (d.id.clone(), d.hostname.unwrap_or(d.id)))
        .collect();
    let devices_json: Vec<Value> = agg
        .by_device
        .iter()
        .map(|(id, ms)| json!({ "id": id, "hostname": host.get(id).cloned().unwrap_or_else(|| id.clone()), "ms": ms }))
        .collect();

    let timeline = build_timeline(&rows, &rules, None, &book, &web_by_device);
    Ok(Json(summary_json(
        start, end, &agg.by_app, &agg.by_site, &agg.by_media, &agg.by_browser, &agg.by_category,
        &agg.total_ms, &agg.media_ms, &agg.idle_ms, &devices_json, &timeline, &rules,
    )))
}

#[allow(clippy::too_many_arguments)]
fn summary_json(
    start: i64,
    end: i64,
    by_app: &[(String, i64)],
    by_site: &[SiteRow],
    by_media: &[MediaRow],
    by_browser: &[(String, i64)],
    by_category: &[(String, i64)],
    total_ms: &i64,
    media_ms: &i64,
    idle_ms: &i64,
    devices: &[Value],
    timeline: &[Segment],
    rules: &[CategoryRule],
) -> Value {
    json!({
        "start_ms": start,
        "end_ms": end,
        "total_ms": total_ms,
        "idle_ms": idle_ms,
        // Media playback (aw-watcher-media): total + per-(title,site,platform,media_type) breakdown.
        "media_ms": media_ms,
        "by_media": by_media.iter().map(|m| json!({
            "title": m.title,
            "site": m.site,
            "platform": m.platform,
            "media_type": m.media_type,
            "ms": m.ms,
        })).collect::<Vec<_>>(),
        "by_app": by_app.iter().map(|(name, ms)| json!({ "name": name, "ms": ms })).collect::<Vec<_>>(),
        // Sites carry the optional detail (channel/subreddit/account) + per-browser split.
        "by_site": by_site.iter().map(|s| json!({
            "name": s.name,
            "domain": s.domain,
            "detail": if s.detail.is_empty() { Value::Null } else { Value::String(s.detail.clone()) },
            "detail_kind": if s.detail_kind.is_empty() { Value::Null } else { Value::String(s.detail_kind.clone()) },
            "ms": s.ms,
            "browsers": s.browsers.iter().map(|(b, ms)| json!({ "browser": b, "ms": ms })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        // Per-browser totals (data.browser shipped by the extension on web events).
        "by_browser": by_browser.iter().map(|(b, ms)| json!({ "browser": b, "ms": ms })).collect::<Vec<_>>(),
        "by_category": by_category
            .iter()
            .map(|(name, ms)| json!({ "name": name, "color": category_color(rules, name), "ms": ms }))
            .collect::<Vec<_>>(),
        "timeline": timeline.iter().map(segment_json).collect::<Vec<_>>(),
        "devices": devices,
    })
}

// ---------------------------------------------------------------------------
// GET /api/v2/timeline (§5.5)
// ---------------------------------------------------------------------------

pub async fn timeline(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<TimelineQuery>,
) -> Result<Json<Value>, AppError> {
    let settings = state.db.get_settings(principal.user_id)?;
    let offset = state.db.resolve_offset_ms(principal.user_id, q.device.as_deref(), &settings);
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour, offset)?;
    let rules = load_rules(&state.db, principal.user_id)?;
    let now = timeutil::now_ms();
    let idle_threshold_ms = settings.idle_threshold_secs.saturating_mul(1000);
    let rows = state.db.events_in_range(principal.user_id, start, end, q.device.as_deref())?;
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    let mut rows = extend_open_segments(rows, now, end, &last_seen);
    let book = IdleBook::new(&rows, start, end, idle_threshold_ms);
    // Cancel-out source from UNFILTERED rows (filters never change cancellations).
    let web_by_device = web_intervals_by_device(&rows);

    if let Some(cf) = q.category.as_deref() {
        rows.retain(|r| is_active_bucket(&r.bucket_id) && category_name(&rules, r).eq_ignore_ascii_case(cf));
    }
    if let Some(bf) = q.browser.as_deref() {
        rows.retain(|r| row_matches_browser(r, bf));
    }
    if let Some(kf) = q.detail_kind.as_deref() {
        rows.retain(|r| row_matches_detail_kind(r, kf));
    }

    let segments = build_timeline(&rows, &rules, q.bucket.as_deref(), &book, &web_by_device);
    Ok(Json(json!({ "start_ms": start, "end_ms": end, "intervals": segments.iter().map(segment_json).collect::<Vec<_>>() })))
}

// ---------------------------------------------------------------------------
// GET /api/v2/analytics/daily (§5.5 — stacked-bar source)
// ---------------------------------------------------------------------------

pub async fn daily(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<CategoryRangeQuery>,
) -> Result<Json<Value>, AppError> {
    let settings = state.db.get_settings(principal.user_id)?;
    // Day-bucketing follows the selected device's clock when filtered; merged
    // views use the user setting / single-device fallback / server-local.
    let offset = state.db.resolve_offset_ms(principal.user_id, q.device.as_deref(), &settings);
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour, offset)?;
    let h = settings.day_start_hour;
    let rules = load_rules(&state.db, principal.user_id)?;
    let now = timeutil::now_ms();
    let idle_threshold_ms = settings.idle_threshold_secs.saturating_mul(1000);
    let rows = state.db.events_in_range(principal.user_id, start, end, q.device.as_deref())?;
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    let mut rows = extend_open_segments(rows, now, end, &last_seen);
    let book = IdleBook::new(&rows, start, end, idle_threshold_ms);
    let web_by_device = web_intervals_by_device(&rows);
    // §20.1 S5: the `category` param is HONORED here (the UI sends it) — rows
    // outside the category drop out before day bucketing.
    if let Some(cf) = q.category.as_deref() {
        rows.retain(|r| is_active_bucket(&r.bucket_id) && category_name(&rules, r).eq_ignore_ascii_case(cf));
    }
    if let Some(bf) = q.browser.as_deref() {
        rows.retain(|r| row_matches_browser(r, bf));
    }
    if let Some(kf) = q.detail_kind.as_deref() {
        rows.retain(|r| row_matches_detail_kind(r, kf));
    }

    // shifted day_idx → (active total, category ms). Active rows are clipped
    // against idle (+ cancel-out for browser-exe rows) and split at day
    // boundaries so midnight-spanning activity lands on both days. Buckets
    // respect day_start_hour.
    let mut per_day: BTreeMap<i64, (i64, BTreeMap<String, i64>)> = BTreeMap::new();
    for row in &rows {
        if !is_active_bucket(&row.bucket_id) {
            continue;
        }
        // Media-tab web rows are excluded (the media bucket carries playback
        // exactly once — see [`is_web_media_row`]).
        if is_web_media_row(row) {
            continue;
        }
        let cat = category_name(&rules, row);
        for (s, e) in effective_intervals(row, &book, &web_by_device) {
            let mut cursor = s;
            while cursor < e {
                let idx = timeutil::shifted_day_index(cursor, offset, h);
                let day_end = timeutil::shifted_day_start(idx + 1, offset, h);
                let piece_end = e.min(day_end);
                let dur = piece_end - cursor;
                let entry = per_day.entry(idx).or_insert((0, BTreeMap::new()));
                entry.0 += dur;
                *entry.1.entry(cat.clone()).or_insert(0) += dur;
                cursor = piece_end;
            }
        }
    }

    let end_idx = timeutil::shifted_day_index(end, offset, h);
    // Cap at the most recent 400 days (huge ranges keep their tail, not head).
    let mut start_idx = timeutil::shifted_day_index(start, offset, h);
    if end_idx - start_idx + 1 > 400 {
        start_idx = end_idx - 399;
    }
    let mut days = Vec::new();
    for idx in start_idx..=end_idx {
        let (total, cats) = per_day.get(&idx).cloned().unwrap_or((0, BTreeMap::new()));
        let mut by_category: Vec<Value> = cats
            .iter()
            .map(|(name, ms)| json!({ "name": name, "color": category_color(&rules, name), "ms": ms }))
            .collect();
        by_category.sort_by_key(|v| std::cmp::Reverse(v["ms"].as_i64().unwrap_or(0)));
        days.push(json!({
            "day_ms_date": timeutil::shifted_day_start(idx, offset, h),
            "total_ms": total,
            "by_category": by_category,
        }));
    }

    Ok(Json(json!({ "start_ms": start, "end_ms": end, "days": days })))
}

// ---------------------------------------------------------------------------
// GET /api/v2/analytics/heatmap (§5.5 — calendar-heatmap source)
// ---------------------------------------------------------------------------

pub async fn heatmap(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<Value>, AppError> {
    let settings = state.db.get_settings(principal.user_id)?;
    let offset = state.db.resolve_offset_ms(principal.user_id, q.device.as_deref(), &settings);
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour, offset)?;
    let h = settings.day_start_hour;

    // Row-level ACTIVE totals per day: idle overlaps are clipped out (and
    // browser-exe rows cancelled against same-device web events), pieces are
    // split at shifted-day boundaries (same partition as `shifted_day_index`).
    let now = timeutil::now_ms();
    let idle_threshold_ms = settings.idle_threshold_secs.saturating_mul(1000);
    let rows = state.db.events_in_range(principal.user_id, start, end, q.device.as_deref())?;
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    let mut rows = extend_open_segments(rows, now, end, &last_seen);
    let book = IdleBook::new(&rows, start, end, idle_threshold_ms);
    let web_by_device = web_intervals_by_device(&rows);
    if let Some(bf) = q.browser.as_deref() {
        rows.retain(|r| row_matches_browser(r, bf));
    }
    if let Some(kf) = q.detail_kind.as_deref() {
        rows.retain(|r| row_matches_detail_kind(r, kf));
    }
    let mut map: HashMap<i64, i64> = HashMap::new();
    for row in &rows {
        if !is_active_bucket(&row.bucket_id) {
            continue;
        }
        // Media-tab web rows are excluded (the media bucket carries playback
        // exactly once — see [`is_web_media_row`]).
        if is_web_media_row(row) {
            continue;
        }
        for (s, e) in effective_intervals(row, &book, &web_by_device) {
            let mut cursor = s;
            while cursor < e {
                let idx = timeutil::shifted_day_index(cursor, offset, h);
                let day_end = timeutil::shifted_day_start(idx + 1, offset, h);
                let piece_end = e.min(day_end);
                *map.entry(idx).or_insert(0) += piece_end - cursor;
                cursor = piece_end;
            }
        }
    }
    let max_ms = map.values().copied().max().unwrap_or(0);

    let end_idx = timeutil::shifted_day_index(end, offset, h);
    // Cap at the most recent 400 days (huge ranges keep their tail, not head).
    let mut start_idx = timeutil::shifted_day_index(start, offset, h);
    if end_idx - start_idx + 1 > 400 {
        start_idx = end_idx - 399;
    }
    let mut cells = Vec::new();
    for idx in start_idx..=end_idx {
        let ms = map.get(&idx).copied().unwrap_or(0);
        let intensity = if max_ms > 0 { (ms as f64 / max_ms as f64 * 1000.0).round() / 1000.0 } else { 0.0 };
        cells.push(json!({ "date": date_str_from_day_index(idx), "total_ms": ms, "intensity": intensity }));
    }

    Ok(Json(json!({ "start_ms": start, "end_ms": end, "days": cells })))
}

// ---------------------------------------------------------------------------
// GET /api/v2/analytics/sunburst (§5.5 — category→app→site tree)
// ---------------------------------------------------------------------------

pub async fn sunburst(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<Value>, AppError> {
    let settings = state.db.get_settings(principal.user_id)?;
    let offset = state.db.resolve_offset_ms(principal.user_id, q.device.as_deref(), &settings);
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour, offset)?;
    let rules = load_rules(&state.db, principal.user_id)?;
    let now = timeutil::now_ms();
    let idle_threshold_ms = settings.idle_threshold_secs.saturating_mul(1000);
    let rows = state.db.events_in_range(principal.user_id, start, end, q.device.as_deref())?;
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    let mut rows = extend_open_segments(rows, now, end, &last_seen);
    let book = IdleBook::new(&rows, start, end, idle_threshold_ms);
    let web_by_device = web_intervals_by_device(&rows);
    if let Some(bf) = q.browser.as_deref() {
        rows.retain(|r| row_matches_browser(r, bf));
    }
    if let Some(kf) = q.detail_kind.as_deref() {
        rows.retain(|r| row_matches_detail_kind(r, kf));
    }

    struct CatAgg {
        ms: i64,
        apps: HashMap<String, i64>,
        sites: HashMap<String, i64>,
    }
    let mut tree: HashMap<String, CatAgg> = HashMap::new();

    for row in &rows {
        if !is_active_bucket(&row.bucket_id) {
            continue;
        }
        // Media-tab web rows are excluded (the media bucket carries playback
        // exactly once — see [`is_web_media_row`]).
        if is_web_media_row(row) {
            continue;
        }
        // ACTIVE ms only — idle overlap excluded; browser-exe rows also cancelled
        // against same-device web intervals (cancel-out).
        let dur = effective_ms(row, &book, &web_by_device);
        if dur <= 0 {
            continue;
        }
        let cat_name = category_name(&rules, row);
        let entry = tree.entry(cat_name).or_insert(CatAgg { ms: 0, apps: HashMap::new(), sites: HashMap::new() });
        entry.ms += dur;
        match classify(row) {
            Some(Activity::App(name)) => *entry.apps.entry(name).or_insert(0) += dur,
            Some(Activity::Browser(name)) => *entry.sites.entry(name).or_insert(0) += dur,
            _ => {}
        }
    }

    let mut nodes: Vec<Value> = tree
        .into_iter()
        .map(|(name, agg)| {
            let color = category_color(&rules, &name);
            let mut children: Vec<(String, i64)> = Vec::new();
            children.extend(agg.apps.into_iter());
            children.extend(agg.sites.into_iter());
            children.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            let children_json: Vec<Value> = children
                .into_iter()
                .map(|(cname, ms)| json!({ "name": cname, "color": crate::categories::hue_color(&cname), "ms": ms, "children": [] }))
                .collect();
            json!({ "name": name, "color": color, "ms": agg.ms, "children": children_json })
        })
        .collect();
    nodes.sort_by(|a, b| b["ms"].as_i64().unwrap_or(0).cmp(&a["ms"].as_i64().unwrap_or(0)));

    Ok(Json(json!({ "start_ms": start, "end_ms": end, "tree": nodes })))
}

// ---------------------------------------------------------------------------
// GET /api/v2/analytics/trends (§5.5 — granularity day|week|month)
// ---------------------------------------------------------------------------

pub async fn trends(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<TrendsQuery>,
) -> Result<Json<Value>, AppError> {
    let gran = q.granularity.as_deref().unwrap_or("day");
    if gran != "day" && gran != "week" && gran != "month" {
        return Err(AppError::bad_request("granularity must be day, week or month"));
    }
    let settings = state.db.get_settings(principal.user_id)?;
    let offset = state.db.resolve_offset_ms(principal.user_id, q.device.as_deref(), &settings);
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour, offset)?;
    let rules = load_rules(&state.db, principal.user_id)?;
    let now = timeutil::now_ms();
    let idle_threshold_ms = settings.idle_threshold_secs.saturating_mul(1000);
    let rows = state.db.events_in_range(principal.user_id, start, end, q.device.as_deref())?;
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    let mut rows = extend_open_segments(rows, now, end, &last_seen);
    let book = IdleBook::new(&rows, start, end, idle_threshold_ms);
    let web_by_device = web_intervals_by_device(&rows);
    // §20.1 S5: the `category` param is HONORED here (the UI sends it).
    if let Some(cf) = q.category.as_deref() {
        rows.retain(|r| is_active_bucket(&r.bucket_id) && category_name(&rules, r).eq_ignore_ascii_case(cf));
    }
    if let Some(bf) = q.browser.as_deref() {
        rows.retain(|r| row_matches_browser(r, bf));
    }
    if let Some(kf) = q.detail_kind.as_deref() {
        rows.retain(|r| row_matches_detail_kind(r, kf));
    }

    let h = settings.day_start_hour;
    // §20.1 S14: week/month period bounds follow day_start_hour (shifted-day
    // grid), matching the daily granularity's day boundaries.
    let period_of = |ms: i64| -> i64 {
        match gran {
            "week" => timeutil::week_start_ms(ms, offset, h),
            "month" => timeutil::month_start_ms(ms, offset, h),
            _ => timeutil::day_start_ms(ms, offset, h),
        }
    };
    // Start of the period AFTER `ps` (ps is already a period boundary).
    let next_period = |ps: i64| -> i64 {
        match gran {
            "week" => ps + 7 * timeutil::DAY_MS,
            "month" => {
                let (y, m, _) = timeutil::civil_from_days(timeutil::local_day_index(ps, offset));
                let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
                timeutil::days_from_civil(ny, nm, 1) * timeutil::DAY_MS + i64::from(h) * timeutil::HOUR_MS - offset
            }
            _ => ps + timeutil::DAY_MS,
        }
    };

    // ACTIVE ms per period: idle overlaps clipped out (+ cancel-out for
    // browser-exe rows), pieces split at period boundaries so boundary-spanning
    // activity lands on both periods.
    let mut per_period: BTreeMap<i64, (i64, BTreeMap<String, i64>)> = BTreeMap::new();
    for row in &rows {
        if !is_active_bucket(&row.bucket_id) {
            continue;
        }
        // Media-tab web rows are excluded (the media bucket carries playback
        // exactly once — see [`is_web_media_row`]).
        if is_web_media_row(row) {
            continue;
        }
        let cat = category_name(&rules, row);
        for (s, e) in effective_intervals(row, &book, &web_by_device) {
            let mut cursor = s;
            while cursor < e {
                let ps = period_of(cursor);
                let piece_end = e.min(next_period(ps));
                let dur = piece_end - cursor;
                let entry = per_period.entry(ps).or_insert((0, BTreeMap::new()));
                entry.0 += dur;
                *entry.1.entry(cat.clone()).or_insert(0) += dur;
                cursor = piece_end;
            }
        }
    }

    // Walk every period in the range (include empty ones for chart continuity).
    // Keep only the most recent 400 (huge ranges keep their tail, not head).
    let mut periods: std::collections::VecDeque<Value> = std::collections::VecDeque::new();
    let mut cursor = period_of(start);
    while cursor <= end {
        let (total, cats) = per_period.get(&cursor).cloned().unwrap_or((0, BTreeMap::new()));
        let by_category: Map<String, Value> = cats
            .into_iter()
            .map(|(name, ms)| (name, json!(ms)))
            .collect();
        periods.push_back(json!({ "period_start_ms": cursor, "total_ms": total, "by_category": by_category }));
        if periods.len() > 400 {
            periods.pop_front();
        }
        cursor = next_period(cursor);
    }

    Ok(Json(json!({ "start_ms": start, "end_ms": end, "granularity": gran, "periods": periods })))
}

// ---------------------------------------------------------------------------
// GET /api/v2/devices (§5.5)
// ---------------------------------------------------------------------------

pub async fn devices(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
) -> Result<Json<Value>, AppError> {
    let rows = state.db.list_devices(principal.user_id)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|d| {
            json!({
                "id": d.id,
                "hostname": d.hostname,
                "os": d.os,
                "last_seen_ms": d.last_seen_ms,
                "enabled": d.enabled,
                // Device's local clock (shipped on ingest) — None until reported.
                "tz_offset_min": d.tz_offset_min,
                "tz_name": d.tz_name,
            })
        })
        .collect();
    Ok(Json(json!({ "devices": out })))
}

// ---------------------------------------------------------------------------
// GET /api/v2/export (§5.5 — json|csv file download, grouped by day)
//
// Raw event view (idle overlaps NOT clipped), EXCEPT §19.2 supersede: browser-app
// window rows covered by same-device web events emit their post-cancel-out
// sub-intervals, so web-covered browser time contributes 0 ms here too.
// Open (dur-0) segments are extended like every other analytics path (§20.1 S1).
// Bounded (§20.1 S6): at most EXPORT_MAX_ROWS rows (earliest first); the JSON
// body carries `truncated`, the CSV response carries an `x-export-truncated`
// header when the range held more than the cap.
// ---------------------------------------------------------------------------

/// Row cap for exports — keeps huge ranges from materializing unbounded bodies.
const EXPORT_MAX_ROWS: i64 = 100_000;

pub async fn export(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<ExportQuery>,
) -> Result<Response, AppError> {
    let fmt = q.format.as_deref().unwrap_or("json").to_ascii_lowercase();
    if fmt != "json" && fmt != "csv" {
        return Err(AppError::bad_request("format must be json or csv"));
    }
    let settings = state.db.get_settings(principal.user_id)?;
    // Row dates follow the selected device's clock when filtered.
    let offset = state.db.resolve_offset_ms(principal.user_id, q.device.as_deref(), &settings);
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour, offset)?;
    let rules = load_rules(&state.db, principal.user_id)?;

    let now = timeutil::now_ms();
    let (rows, truncated) =
        state.db.events_in_range_limited(principal.user_id, start, end, q.device.as_deref(), EXPORT_MAX_ROWS)?;
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    let mut rows = extend_open_segments(rows, now, end, &last_seen);
    // §19.2 supersede source from UNFILTERED rows (filters never change cancellations).
    let web_by_device = web_intervals_by_device(&rows);
    if let Some(cf) = q.category.as_deref() {
        rows.retain(|r| category_name(&rules, r).eq_ignore_ascii_case(cf));
    }

    // Row objects (sorted by start → grouped-by-day naturally). §19.2: browser-app
    // window rows covered by same-device web events emit their post-cancel-out
    // sub-intervals here too — web-covered time contributes 0 ms in the export
    // (fully covered rows drop out; fragmented remainders split into parts). Idle
    // overlaps are NOT clipped: export stays the raw event view otherwise.
    let mut row_objs: Vec<Value> = Vec::with_capacity(rows.len());
    for row in &rows {
        // Media-tab web rows are excluded (the media bucket carries playback
        // exactly once — see [`is_web_media_row`]).
        if is_web_media_row(row) {
            continue;
        }
        let (kind, name) = match classify(row) {
            Some(Activity::Idle) => ("idle", "Idle".to_string()),
            Some(Activity::App(n)) => ("app", n),
            Some(Activity::Browser(n)) => ("browser", n),
            Some(Activity::Media(n)) => ("media", n),
            None => ("afk", String::new()), // afk not-idle: keep in exports, unlabeled
        };
        let cat = categorize(&rules, &row.data).map(|r| r.name.clone()).unwrap_or_default();
        // title/site columns: title rides through verbatim; site is the
        // normalized display brand for web/media rows (empty for window/afk).
        let title = row.data.get("title").and_then(Value::as_str).unwrap_or("");
        let site = if row.bucket_id == BUCKET_WEB || row.bucket_id == BUCKET_MEDIA {
            display_site(&row.data, "")
        } else {
            String::new()
        };
        for (s, e) in effective_intervals(row, &IdleBook::default(), &web_by_device) {
            row_objs.push(json!({
                "date": timeutil::local_date_str(s, offset),
                "start_ms": s,
                "end_ms": e,
                "type": kind,
                "name": name,
                "title": title,
                "site": site,
                "domain": row.data.get("domain").and_then(Value::as_str).unwrap_or(""),
                "category": cat,
                "device": row.device_id,
                "duration_ms": e - s,
            }));
        }
    }

    let filename = format!("activity-timer-export.{fmt}");
    if fmt == "json" {
        let body = json!({
            "start_ms": start, "end_ms": end,
            "generated_ms": timeutil::now_ms(),
            "truncated": truncated,
            "rows": row_objs,
        });
        return Ok(download_response("application/json; charset=utf-8", &filename, body.to_string()));
    }

    // CSV: header + one row per event, grouped by day.
    let mut csv = String::from("date,type,name,title,site,domain,category,device,start_ms,end_ms,duration_ms\n");
    for r in &row_objs {
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{}\n",
            csv_field(r["date"].as_str().unwrap_or("")),
            csv_field(r["type"].as_str().unwrap_or("")),
            csv_field(r["name"].as_str().unwrap_or("")),
            csv_field(r["title"].as_str().unwrap_or("")),
            csv_field(r["site"].as_str().unwrap_or("")),
            csv_field(r["domain"].as_str().unwrap_or("")),
            csv_field(r["category"].as_str().unwrap_or("")),
            csv_field(r["device"].as_str().unwrap_or("")),
            r["start_ms"].as_i64().unwrap_or(0),
            r["end_ms"].as_i64().unwrap_or(0),
            r["duration_ms"].as_i64().unwrap_or(0),
        ));
    }
    let mut resp = download_response("text/csv; charset=utf-8", &filename, csv);
    if truncated {
        // §20.1 S6: flag truncation out-of-band (CSV has no metadata row).
        resp.headers_mut().insert(axum::http::HeaderName::from_static("x-export-truncated"), axum::http::HeaderValue::from_static("true"));
    }
    Ok(resp)
}

/// File-download response with Content-Disposition attachment.
fn download_response(content_type: &str, filename: &str, body: String) -> Response {
    let mut headers = axum::http::HeaderMap::new();
    if let Ok(v) = axum::http::HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    let disposition = format!("attachment; filename=\"{filename}\"");
    if let Ok(v) = axum::http::HeaderValue::from_str(&disposition) {
        headers.insert(header::CONTENT_DISPOSITION, v);
    }
    (StatusCode::OK, headers, body).into_response()
}

/// CSV field escaping (RFC4180) + formula-injection guard (§20.1 S16): a field
/// starting with `=`, `+`, `-`, `@` or a tab is interpreted as a FORMULA by
/// spreadsheet apps — prefix it with a single quote so it exports as inert
/// text, then apply RFC4180 quoting.
fn csv_field(v: &str) -> String {
    let guarded: String = match v.chars().next() {
        Some('=') | Some('+') | Some('-') | Some('@') | Some('\t') => format!("'{v}"),
        _ => v.to_string(),
    };
    let v = guarded.as_str();
    let q = '"';
    if v.contains(q) || v.contains(',') || v.contains('\n') || v.contains('\r') {
        let mut out = String::with_capacity(v.len() + 2);
        out.push(q);
        for c in v.chars() {
            if c == q {
                out.push(q);
            }
            out.push(c);
        }
        out.push(q);
        out
    } else {
        v.to_string()
    }
}

// ---------------------------------------------------------------------------
// GET /api/v2/insights/weekly (§5.5 — RescueTime-style weekly summary)
// ---------------------------------------------------------------------------

pub async fn insights_weekly(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<WeeklyQuery>,
) -> Result<Json<Value>, AppError> {
    let settings = state.db.get_settings(principal.user_id)?;
    // Week boundaries follow the merged-view offset (user setting / single-device
    // fallback / server-local) AND day_start_hour (§20.1 S14).
    let offset = state.db.resolve_offset_ms(principal.user_id, None, &settings);
    let h = settings.day_start_hour;
    let now = timeutil::now_ms();
    let ws = match q.week_start_ms {
        Some(t) => timeutil::week_start_ms(t, offset, h),
        None => timeutil::week_start_ms(now, offset, h),
    };
    let we = ws + 7 * timeutil::DAY_MS;

    let rules = load_rules(&state.db, principal.user_id)?;
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    let rows = extend_open_segments(state.db.events_in_range(principal.user_id, ws, we, None)?, now, we, &last_seen);
    let prev_rows = extend_open_segments(
        state.db.events_in_range(principal.user_id, ws - 7 * timeutil::DAY_MS, ws, None)?,
        now,
        ws,
        &last_seen,
    );

    // ACTIVE-clipped totals for this week and the previous one (idle clipping +
    // browser-exe cancel-out against same-device web intervals). §21.2(b):
    // reporting gaps fold into each week's idle union as IDLE.
    let idle_threshold_ms = settings.idle_threshold_secs.saturating_mul(1000);
    let book = IdleBook::new(&rows, ws, we, idle_threshold_ms);
    let prev_book = IdleBook::new(&prev_rows, ws - 7 * timeutil::DAY_MS, ws, idle_threshold_ms);
    let web_by_device = web_intervals_by_device(&rows);
    let prev_web_by_device = web_intervals_by_device(&prev_rows);
    let agg = aggregate_rows(&rows, &rules, &book, &web_by_device);
    let prev_agg = aggregate_rows(&prev_rows, &rules, &prev_book, &prev_web_by_device);

    // Days tracked + best focus hours (local hour-of-day over ACTIVE ms:
    // idle overlaps clipped out per piece, browser-exe rows cancelled).
    let mut days: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut hour_ms = [0i64; 24];
    let mut distraction_ms = 0i64;
    for row in &rows {
        if !is_active_bucket(&row.bucket_id) {
            continue;
        }
        // Media-tab web rows are excluded (the media bucket carries playback
        // exactly once — see [`is_web_media_row`]).
        if is_web_media_row(row) {
            continue;
        }
        let distracting = categorize(&rules, &row.data)
            .is_some_and(|rule| rule.productivity.as_deref() == Some("distracting"));
        for (s, e) in effective_intervals(row, &book, &web_by_device) {
            let dur = e - s;
            // Shifted-day index so "days tracked" matches the day_start_hour
            // week boundary (§20.1 S14).
            days.insert(timeutil::shifted_day_index(s, offset, h));
            hour_ms[timeutil::local_hour(s, offset).clamp(0, 23) as usize] += dur;
            if distracting {
                distraction_ms += dur;
            }
        }
    }

    let mut hours: Vec<(i64, i64)> = hour_ms.iter().enumerate().map(|(h, ms)| (h as i64, *ms)).collect();
    hours.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let best_focus_hours: Vec<Value> = hours
        .iter()
        .take(3)
        .filter(|(_, ms)| *ms > 0)
        .map(|(h, ms)| json!({ "hour": h, "ms": ms }))
        .collect();

    let top_apps: Vec<Value> = agg.by_app.iter().take(5).map(|(n, ms)| json!({ "name": n, "ms": ms })).collect();
    let top_sites: Vec<Value> = agg
        .by_site
        .iter()
        .take(5)
        .map(|s| json!({
            "name": s.name,
            "domain": s.domain,
            "detail": if s.detail.is_empty() { Value::Null } else { Value::String(s.detail.clone()) },
            "detail_kind": if s.detail_kind.is_empty() { Value::Null } else { Value::String(s.detail_kind.clone()) },
            "ms": s.ms,
        }))
        .collect();
    let top_categories: Vec<Value> = agg
        .by_category
        .iter()
        .take(5)
        .map(|(n, ms)| json!({ "name": n, "color": category_color(&rules, n), "ms": ms }))
        .collect();
    // Top media-playback sessions (title/site/platform/media_type + ms).
    let top_media: Vec<Value> = agg
        .by_media
        .iter()
        .take(5)
        .map(|m| json!({
            "title": m.title,
            "site": m.site,
            "platform": m.platform,
            "media_type": m.media_type,
            "ms": m.ms,
        }))
        .collect();

    Ok(Json(json!({
        "week_start_ms": ws,
        "week_end_ms": we,
        "totals": {
            "tracked_ms": agg.total_ms,
            "idle_ms": agg.idle_ms,
            "media_ms": agg.media_ms,
            "days_tracked": days.len(),
        },
        "top_apps": top_apps,
        "top_sites": top_sites,
        "top_media": top_media,
        "top_categories": top_categories,
        "best_focus_hours": best_focus_hours,
        "distraction_ms": distraction_ms,
        "deltas_vs_prev": {
            "tracked_ms": { "prev_ms": prev_agg.total_ms, "delta_ms": agg.total_ms - prev_agg.total_ms },
            "idle_ms": { "prev_ms": prev_agg.idle_ms, "delta_ms": agg.idle_ms - prev_agg.idle_ms },
            "media_ms": { "prev_ms": prev_agg.media_ms, "delta_ms": agg.media_ms - prev_agg.media_ms },
        },
    })))
}

// ---------------------------------------------------------------------------
// GET /api/v2/info (§5.5)
// ---------------------------------------------------------------------------

pub async fn info(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
) -> Result<Json<Value>, AppError> {
    let settings = state.db.get_settings(principal.user_id)?;
    let buckets = state.db.list_buckets(principal.user_id)?;
    let devices = state.db.list_devices(principal.user_id)?;

    Ok(Json(json!({
        "version": state.version,
        "port": state.port,
        "retention_days": settings.retention_days,
        "paused": settings.is_paused_at(timeutil::now_ms()),
        // Server-local UTC offset (minutes) — lets the UI mirror the day-boundary
        // fallback exactly when a device never reported its clock.
        "server_tz_offset_min": timeutil::local_offset_ms() / 60_000,
        "buckets": buckets.into_iter().map(|(id, t)| json!({ "id": id, "type": t })).collect::<Vec<_>>(),
        "devices": devices.iter().map(|d| json!({ "id": d.id, "hostname": d.hostname, "os": d.os, "last_seen_ms": d.last_seen_ms, "enabled": d.enabled, "tz_offset_min": d.tz_offset_min, "tz_name": d.tz_name })).collect::<Vec<_>>(),
    })))
}

// ---------------------------------------------------------------------------
// Tests: /current open-segment elapsed derivation (§16.2 parity with agent;
// open elapsed capped by the device's last report — extend_open_segments mirror)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn row(bucket: &str, start: i64, dur: i64) -> EventRow {
        EventRow {
            id: 1,
            bucket_id: bucket.to_string(),
            device_id: "dev".to_string(),
            starttime_ms: start,
            endtime_ms: start + dur,
            data: json!({}),
        }
    }

    fn row_on(bucket: &str, start: i64, dur: i64, device: &str, data: Value) -> EventRow {
        EventRow {
            id: 1,
            bucket_id: bucket.to_string(),
            device_id: device.to_string(),
            starttime_ms: start,
            endtime_ms: start + dur,
            data,
        }
    }

    // --- §19 authoritative dedupe: /current prefers web over browser-app rows ---

    #[test]
    fn current_prefers_web_over_overlapping_browser_app_row() {
        // App row starts LATER (recent_events DESC would pick it) but the web
        // interval covers it → the web entry supersedes.
        let win = row_on(BUCKET_WINDOW, 5_000, 10_000, "dev", json!({"app": "Firefox", "exe": "firefox.exe"}));
        let web = row_on(BUCKET_WEB, 3_000, 9_000, "dev", json!({"url": "https://reddit.com/r/rust"}));
        let rows = vec![win, web];
        let pref = preferred_active(&rows, Some(&rows[0])).unwrap();
        assert_eq!(pref.bucket_id, BUCKET_WEB);
    }

    #[test]
    fn browser_app_detected_by_name_without_exe_is_superseded() {
        let win = row_on(BUCKET_WINDOW, 5_000, 10_000, "dev", json!({"app": "Librewolf"}));
        let web = row_on(BUCKET_WEB, 4_000, 20_000, "dev", json!({"url": "https://youtube.com/"}));
        let rows = vec![win, web];
        let pref = preferred_active(&rows, Some(&rows[0])).unwrap();
        assert_eq!(pref.bucket_id, BUCKET_WEB);
    }

    #[test]
    fn browser_app_kept_when_no_web_overlap() {
        // Web row ended before the app row started → no overlap → app stands.
        let win = row_on(BUCKET_WINDOW, 10_000, 5_000, "dev", json!({"app": "Firefox", "exe": "firefox.exe"}));
        let web = row_on(BUCKET_WEB, 1_000, 5_000, "dev", json!({"url": "https://reddit.com/"}));
        let rows = vec![win, web];
        let pref = preferred_active(&rows, Some(&rows[0])).unwrap();
        assert_eq!(pref.bucket_id, BUCKET_WINDOW);
    }

    #[test]
    fn other_devices_web_events_never_supersede() {
        // Per-device scoping: another machine's browsing must not cancel this one.
        let win = row_on(BUCKET_WINDOW, 5_000, 10_000, "dev-a", json!({"app": "Chrome", "exe": "chrome.exe"}));
        let web = row_on(BUCKET_WEB, 3_000, 9_000, "dev-b", json!({"url": "https://reddit.com/"}));
        let rows = vec![win, web];
        let pref = preferred_active(&rows, Some(&rows[0])).unwrap();
        assert_eq!(pref.bucket_id, BUCKET_WINDOW);
    }

    #[test]
    fn non_browser_app_rows_are_never_superseded() {
        // Web events overlapping a VS Code window row don't supersede it — the
        // cancel-out (and this dedupe) only applies to browser apps.
        let win = row_on(BUCKET_WINDOW, 5_000, 10_000, "dev", json!({"app": "Visual Studio Code", "exe": "code.exe"}));
        let web = row_on(BUCKET_WEB, 3_000, 9_000, "dev", json!({"url": "https://reddit.com/"}));
        let rows = vec![win, web];
        let pref = preferred_active(&rows, Some(&rows[0])).unwrap();
        assert_eq!(pref.bucket_id, BUCKET_WINDOW);
    }

    #[test]
    fn latest_overlapping_web_row_wins_when_several_exist() {
        let win = row_on(BUCKET_WINDOW, 5_000, 10_000, "dev", json!({"app": "Firefox", "exe": "firefox.exe"}));
        let web_old = row_on(BUCKET_WEB, 1_000, 6_000, "dev", json!({"url": "https://old.example/"}));
        let web_new = row_on(BUCKET_WEB, 4_000, 8_000, "dev", json!({"url": "https://new.example/"}));
        let rows = vec![win, web_old, web_new];
        let pref = preferred_active(&rows, Some(&rows[0])).unwrap();
        assert_eq!(pref.bucket_id, BUCKET_WEB);
        assert_eq!(pref.data.get("url").and_then(Value::as_str), Some("https://new.example/"));
    }

    #[test]
    fn web_and_missing_active_rows_pass_through() {
        let web = row_on(BUCKET_WEB, 3_000, 9_000, "dev", json!({"url": "https://reddit.com/"}));
        let rows = vec![web.clone()];
        let pref = preferred_active(&rows, Some(&rows[0])).unwrap();
        assert_eq!(pref.bucket_id, BUCKET_WEB);
        assert!(preferred_active(&rows, None).is_none());
    }

    // --- concurrent multi-tab web events: per-site sums, no double-count ---

    /// CONCURRENT MULTI-TAB web events: the extension emits web events for
    /// multiple concurrently-active tabs (focused + audible/playing), each with
    /// its own open/close segment. by_site SUMS the concurrent tabs' time per
    /// site (two X tabs summed; YouTube counted separately) and the total
    /// counts every tab's time.
    #[test]
    fn aggregate_rows_sums_concurrent_tabs_per_site() {
        // Two X/Twitter tabs (different urls, same site) + one YouTube tab,
        // all active concurrently and overlapping in time.
        let rows = vec![
            row_on(BUCKET_WEB, 10_000, 30_000, "dev", json!({"domain": "twitter.com", "site": "X", "url": "https://twitter.com/home"})),
            row_on(BUCKET_WEB, 15_000, 20_000, "dev", json!({"domain": "twitter.com", "site": "X", "url": "https://twitter.com/explore"})),
            row_on(BUCKET_WEB, 12_000, 40_000, "dev", json!({"domain": "youtube.com", "site": "YouTube", "url": "https://youtube.com/watch?v=x"})),
        ];
        let agg = aggregate_rows(&rows, &[], &IdleBook::default(), &HashMap::new());
        // Every concurrent tab's time counts: 30 + 20 + 40.
        assert_eq!(agg.total_ms, 90_000);
        assert_eq!(agg.by_site.len(), 2, "one row per site");
        let x = agg.by_site.iter().find(|s| s.name == "X").expect("X site row");
        assert_eq!(x.ms, 50_000, "two concurrent X tabs summed per site");
        let yt = agg.by_site.iter().find(|s| s.name == "YouTube").expect("YouTube site row");
        assert_eq!(yt.ms, 40_000);
    }

    /// Timeline/summary must not double-count: overlapping concurrent segments
    /// of the SAME site fold into ONE timeline band segment (the band shows the
    /// union), while by_site still sums both tabs' time.
    #[test]
    fn timeline_merges_concurrent_same_site_tabs_into_one_segment() {
        let rows = vec![
            row_on(BUCKET_WEB, 10_000, 30_000, "dev", json!({"domain": "twitter.com", "site": "X", "url": "https://twitter.com/home"})),
            row_on(BUCKET_WEB, 15_000, 20_000, "dev", json!({"domain": "twitter.com", "site": "X", "url": "https://twitter.com/explore"})),
        ];
        let segs = build_timeline(&rows, &[], None, &IdleBook::default(), &HashMap::new());
        assert_eq!(segs.len(), 1, "overlapping same-site tabs render as ONE band segment");
        assert_eq!(segs[0].kind, "browser");
        assert_eq!(segs[0].name, "X");
        assert_eq!(segs[0].start_ms, 10_000);
        assert_eq!(segs[0].end_ms, 40_000);
    }

    /// A single tab's one merged row counts exactly ONCE in the summary —
    /// heartbeat merge keeps the same tab as one row, so no double-count.
    #[test]
    fn single_tab_row_counts_once_in_summary() {
        let rows = vec![
            row_on(BUCKET_WEB, 10_000, 30_000, "dev", json!({"domain": "youtube.com", "site": "YouTube", "url": "https://youtube.com/watch?v=x"})),
        ];
        let agg = aggregate_rows(&rows, &[], &IdleBook::default(), &HashMap::new());
        assert_eq!(agg.total_ms, 30_000);
        assert_eq!(agg.by_site[0].ms, 30_000);
    }

    // --- display-level detail fallback (agent mirror): /current detail fill ---

    fn web_row(id: i64, start: i64, dur: i64, device: &str, data: Value) -> EventRow {
        EventRow {
            id,
            bucket_id: BUCKET_WEB.to_string(),
            device_id: device.to_string(),
            starttime_ms: start,
            endtime_ms: start + dur,
            data,
        }
    }

    #[test]
    fn detail_fallback_reports_overlapping_same_domain_detail() {
        // Current [10s, 20s] WITHOUT detail (domain derived from its url);
        // candidate [15s, 25s] carries LTT/channel → genuine overlap fills it.
        let current = web_row(1, 10_000, 10_000, "dev", json!({"url": "https://www.youtube.com/watch?v=a"}));
        let cand = web_row(2, 15_000, 10_000, "dev", json!({"url": "https://youtube.com/@LTT", "detail": "LTT", "detail_kind": "channel"}));
        let rows = vec![current.clone(), cand];
        let fb = web_detail_fallback(&rows, &current, 30_000).expect("positive overlap must fill detail");
        assert_eq!(fb, ("LTT".to_string(), "channel".to_string()));
    }

    #[test]
    fn detail_fallback_latest_match_wins() {
        // Several overlapping same-domain candidates → the LATEST (starttime,
        // then id) wins, mirroring the agent's max_by_key((ts, id)).
        let current = web_row(1, 10_000, 10_000, "dev", json!({"domain": "youtube.com"}));
        let old = web_row(2, 10_500, 2_000, "dev", json!({"domain": "youtube.com", "detail": "OldChan", "detail_kind": "channel"}));
        let new = web_row(3, 16_000, 2_000, "dev", json!({"domain": "youtube.com", "detail": "NewChan", "detail_kind": "channel"}));
        let rows = vec![current.clone(), old, new];
        let fb = web_detail_fallback(&rows, &current, 30_000).expect("overlap exists");
        assert_eq!(fb.0, "NewChan");
    }

    #[test]
    fn detail_fallback_out_of_interval_does_not_leak() {
        // Candidate ENDED before the current interval started → no overlap.
        let current = web_row(1, 10_000, 10_000, "dev", json!({"domain": "youtube.com"}));
        let cand = web_row(2, 1_000, 4_000, "dev", json!({"domain": "youtube.com", "detail": "OldChan", "detail_kind": "channel"}));
        let rows = vec![current.clone(), cand];
        assert!(web_detail_fallback(&rows, &current, 30_000).is_none(), "out-of-interval detail must not leak");
    }

    #[test]
    fn detail_fallback_different_domain_does_not_leak() {
        // Overlaps the interval but a DIFFERENT domain → no fallback.
        let current = web_row(1, 10_000, 10_000, "dev", json!({"domain": "youtube.com"}));
        let cand = web_row(2, 11_000, 9_000, "dev", json!({"domain": "github.com", "detail": "gh-user", "detail_kind": "account"}));
        let rows = vec![current.clone(), cand];
        assert!(web_detail_fallback(&rows, &current, 30_000).is_none(), "different-domain detail must not leak");
    }

    #[test]
    fn detail_fallback_adjacent_tile_does_not_leak() {
        // The extension tiles web segments end-to-end: the previous tile closes
        // EXACTLY where the current opens (and a next tile opens exactly at the
        // current's end). Adjacent ≠ overlapping — single-point contact must
        // never leak the neighbor's detail.
        let current = web_row(1, 20_000, 10_000, "dev", json!({"domain": "youtube.com"}));
        let prev = web_row(2, 10_000, 10_000, "dev", json!({"domain": "youtube.com", "detail": "TileChan", "detail_kind": "channel"}));
        let next = web_row(3, 30_000, 10_000, "dev", json!({"domain": "youtube.com", "detail": "NextChan", "detail_kind": "channel"}));
        let rows = vec![current.clone(), prev, next];
        assert!(web_detail_fallback(&rows, &current, 50_000).is_none(), "an adjacent tile's detail must not leak");
    }

    #[test]
    fn detail_fallback_open_current_row_counts_to_now() {
        // Open (dur-0) current row runs to now; a CLOSED same-domain row that
        // genuinely overlaps [now-1s, now] carries the detail (agent open-case).
        let now = 30_000;
        let current = web_row(1, now - 1_000, 0, "dev", json!({"domain": "youtube.com"}));
        let cand = web_row(2, now - 3_000, 2_500, "dev", json!({"domain": "youtube.com", "detail": "OpenChan", "detail_kind": "channel"}));
        let rows = vec![current.clone(), cand];
        let fb = web_detail_fallback(&rows, &current, now).expect("open current counts to now");
        assert_eq!(fb.0, "OpenChan");
    }

    #[test]
    fn detail_fallback_open_candidate_must_start_inside_current_interval() {
        // A dur-0 candidate PREDATING the current interval is crash residue —
        // its detail must not surface; a dur-0 candidate INSIDE the interval is
        // a live segment and does qualify.
        let now = 30_000;
        let current = web_row(1, 10_000, 10_000, "dev", json!({"domain": "youtube.com"}));
        let residue = web_row(2, 5_000, 0, "dev", json!({"domain": "youtube.com", "detail": "Ghost", "detail_kind": "channel"}));
        let live = web_row(3, 15_000, 0, "dev", json!({"domain": "youtube.com", "detail": "Live", "detail_kind": "channel"}));
        let rows = vec![current.clone(), residue, live];
        let fb = web_detail_fallback(&rows, &current, now).expect("live open candidate qualifies");
        assert_eq!(fb.0, "Live", "residue must not win");
    }

    #[test]
    fn detail_fallback_is_device_scoped() {
        // Server adaptation: the agent's cache is single-device, so its device
        // check is vacuous there; on the server another machine's same-domain
        // row must not fill this device's detail (same per-device scoping as
        // preferred_active / cancel-out).
        let current = web_row(1, 10_000, 10_000, "dev-a", json!({"domain": "youtube.com"}));
        let other = web_row(2, 11_000, 9_000, "dev-b", json!({"domain": "youtube.com", "detail": "OtherBox", "detail_kind": "channel"}));
        let rows = vec![current.clone(), other];
        assert!(web_detail_fallback(&rows, &current, 30_000).is_none(), "another device's detail must not leak");
    }

    #[test]
    fn detail_fallback_only_web_rows_qualify() {
        // Window/afk rows never qualify as detail sources, even if they somehow
        // carried a detail field and overlapped.
        let current = web_row(1, 10_000, 10_000, "dev", json!({"domain": "youtube.com"}));
        let win = EventRow {
            id: 2,
            bucket_id: BUCKET_WINDOW.to_string(),
            device_id: "dev".to_string(),
            starttime_ms: 11_000,
            endtime_ms: 20_000,
            data: json!({"app": "Firefox", "detail": "NotAWebDetail"}),
        };
        let rows = vec![current.clone(), win];
        assert!(web_detail_fallback(&rows, &current, 30_000).is_none());
    }

    #[test]
    fn open_window_segment_reports_continuous_elapsed() {
        // Duration-0 window row = OPEN segment, live device (last report at or
        // after now) → elapsed = now - since.
        let r = row(BUCKET_WINDOW, 1_000, 0);
        assert_eq!(current_elapsed(&r, 5_000, 5_000), 4_000);
    }

    #[test]
    fn open_afk_segment_reports_continuous_elapsed() {
        let r = row(BUCKET_AFK, 1_000, 0);
        assert_eq!(current_elapsed(&r, 5_000, 5_000), 4_000);
    }

    #[test]
    fn closed_rows_pass_through_untouched() {
        // The last_seen cap only applies to OPEN rows: closed rows keep their
        // recorded extent even when the device's last report is stale.
        let w = row(BUCKET_WINDOW, 1_000, 3_000);
        assert_eq!(current_elapsed(&w, 9_000, 4_000), 3_000); // recorded extent, not now-start
        let a = row(BUCKET_AFK, 1_000, 2_000);
        assert_eq!(current_elapsed(&a, 9_000, 4_000), 2_000);
    }

    #[test]
    fn web_rows_keep_their_real_durations() {
        // Extension-fed web rows are not agent buckets — even a 0-duration row
        // passes through (web heartbeats carry real extents), stale or not.
        let w = row(BUCKET_WEB, 1_000, 500);
        assert_eq!(current_elapsed(&w, 9_000, 4_000), 500);
        let z = row(BUCKET_WEB, 1_000, 0);
        assert_eq!(current_elapsed(&z, 9_000, 4_000), 0);
    }

    #[test]
    fn elapsed_never_goes_negative() {
        // Clock skew guard (since_ms slightly ahead of now).
        let r = row(BUCKET_WINDOW, 9_000, 0);
        assert_eq!(current_elapsed(&r, 5_000, 5_000), 0);
    }

    // --- /current hardening: open elapsed capped by the device's last report --

    #[test]
    fn open_row_elapsed_capped_by_stale_last_seen() {
        // Device last reported at 6 s but "now" is 10 s: the open row stops
        // ticking at its last heartbeat — 6 s − 1 s = 5 s, NOT 10 s − 1 s = 9 s.
        let r = row(BUCKET_WINDOW, 1_000, 0);
        assert_eq!(current_elapsed(&r, 10_000, 6_000), 5_000);
    }

    #[test]
    fn open_row_elapsed_full_when_last_seen_is_fresh() {
        // Live device (last report ahead of now): cap = now → full now − since.
        let r = row(BUCKET_WINDOW, 1_000, 0);
        assert_eq!(current_elapsed(&r, 10_000, 12_000), 9_000);
    }

    #[test]
    fn open_afk_row_elapsed_capped_by_stale_last_seen() {
        // The idle branch carries the same cap: a dead device's open idle row
        // cannot tick forever either.
        let r = row(BUCKET_AFK, 1_000, 0);
        assert_eq!(current_elapsed(&r, 10_000, 6_000), 5_000);
    }

    #[test]
    fn stale_last_seen_before_row_start_yields_zero() {
        // Mirror of extend_open_segments' starttime.max(cap): a device whose
        // last report predates the open row's start contributes nothing.
        let r = row(BUCKET_WINDOW, 10_000, 0);
        assert_eq!(current_elapsed(&r, 20_000, 5_000), 0);
    }

    #[test]
    fn last_seen_equal_to_now_reports_full_elapsed() {
        // Boundary: last report exactly at now → the cap is a no-op.
        let r = row(BUCKET_WINDOW, 1_000, 0);
        assert_eq!(current_elapsed(&r, 10_000, 10_000), 9_000);
    }

    #[test]
    fn unknown_device_treated_as_live_for_the_cap() {
        // extend_open_segments' fallback: no last report → now cap (live).
        let empty = HashMap::new();
        assert_eq!(last_seen_or(10_000, &empty, "gone"), 10_000);
        let mut ls = HashMap::new();
        ls.insert("dev".to_string(), 6_000);
        assert_eq!(last_seen_or(10_000, &ls, "dev"), 6_000);
    }

    // --- §20.1 S1: open-segment extension for range analytics --------------

    #[test]
    fn open_segments_extend_to_last_seen_cap() {
        let now = 10_000;
        let range_end = 20_000;
        let mut last_seen = HashMap::new();
        last_seen.insert("dev".to_string(), 8_000); // device went offline at 8 s

        let open_win = row_on(BUCKET_WINDOW, 5_000, 0, "dev", json!({"app": "Chrome"}));
        let closed = row_on(BUCKET_WINDOW, 1_000, 4_000, "dev", json!({"app": "Firefox"}));
        let open_idle = row_on(BUCKET_AFK, 6_000, 0, "dev", json!({"status": "idle"}));
        let open_web = row_on(BUCKET_WEB, 3_000, 0, "dev", json!({"url": "https://x.com/"}));

        let rows = extend_open_segments(vec![open_win, closed, open_idle, open_web], now, range_end, &last_seen);
        // Window open segment: capped at the device's last_seen (8 s), NOT now.
        assert_eq!(rows[0].endtime_ms, 8_000);
        // Closed rows pass through untouched.
        assert_eq!(rows[1].endtime_ms, 5_000);
        // Open idle segment extends too (the idle union feeds clipping).
        assert_eq!(rows[2].endtime_ms, 8_000);
        // Web rows keep their real durations (0 stays 0).
        assert_eq!(rows[3].endtime_ms, 3_000);
    }

    #[test]
    fn open_segments_capped_by_range_end_and_live_last_seen() {
        let now = 10_000;
        let mut last_seen = HashMap::new();
        last_seen.insert("dev".to_string(), 12_000); // live device (last_seen ahead of now)

        // Range end BEFORE now → capped at the range end.
        let r = row_on(BUCKET_WINDOW, 5_000, 0, "dev", json!({"app": "Chrome"}));
        let rows = extend_open_segments(vec![r], now, 7_000, &last_seen);
        assert_eq!(rows[0].endtime_ms, 7_000);

        // Live device: capped at now (last_seen beyond now can't extend past now).
        let r2 = row_on(BUCKET_WINDOW, 5_000, 0, "dev", json!({"app": "Chrome"}));
        let rows2 = extend_open_segments(vec![r2], now, 20_000, &last_seen);
        assert_eq!(rows2[0].endtime_ms, 10_000);

        // Unknown device → treated as live (now cap).
        let r3 = row_on(BUCKET_WINDOW, 5_000, 0, "gone", json!({"app": "Chrome"}));
        let rows3 = extend_open_segments(vec![r3], now, 20_000, &HashMap::new());
        assert_eq!(rows3[0].endtime_ms, 10_000);
    }

    // --- §21.2(b): reporting gaps as IDLE ----------------------------------

    #[test]
    fn gap_idle_flags_bounded_offline_gap() {
        // Device reports [0,1000] and [10000,11000]; the 9 s span between them
        // exceeds the 3 s threshold → idle [1000, 10000].
        let rows = vec![
            row_on(BUCKET_WINDOW, 0, 1_000, "dev", json!({"app": "A"})),
            row_on(BUCKET_WINDOW, 10_000, 1_000, "dev", json!({"app": "B"})),
        ];
        let gaps = gap_idle_by_device(&rows, 0, 12_000, 3_000);
        assert_eq!(gaps.get("dev"), Some(&vec![(1_000, 10_000)]));
    }

    #[test]
    fn gap_idle_ignores_gaps_at_or_below_threshold() {
        // 2 s gap ≤ 3 s threshold → continuous, not idle.
        let rows = vec![
            row_on(BUCKET_WINDOW, 0, 1_000, "dev", json!({"app": "A"})),
            row_on(BUCKET_WINDOW, 3_000, 1_000, "dev", json!({"app": "B"})),
        ];
        let gaps = gap_idle_by_device(&rows, 0, 5_000, 3_000);
        assert!(gaps.get("dev").is_none(), "a gap at/below the threshold is not idle");
    }

    #[test]
    fn gap_idle_does_not_synthesize_leading_or_trailing_spans() {
        // Leading (range starts before first coverage) and trailing (device's
        // last coverage before range end) spans are query artifacts, NOT
        // reporting gaps — a single coverage span produces NO idle gap even
        // when the range extends far beyond it.
        let rows = vec![row_on(BUCKET_WINDOW, 5_000, 1_000, "dev", json!({"app": "A"}))];
        let gaps = gap_idle_by_device(&rows, 0, 100_000, 3_000);
        assert!(gaps.get("dev").is_none(), "leading/trailing spans are not reporting gaps");
    }

    #[test]
    fn gap_idle_is_per_device_and_never_cross_contaminates() {
        // Two devices each bracketing their OWN offline gap: the idle span is
        // attributed to the device that stopped reporting, never the other.
        let rows = vec![
            // dev-a: coverage [0,1000] then [20000,21000] → bounded gap [1000,20000].
            row_on(BUCKET_WINDOW, 0, 1_000, "dev-a", json!({"app": "A"})),
            row_on(BUCKET_WINDOW, 20_000, 1_000, "dev-a", json!({"app": "A2"})),
            // dev-b: coverage [5000,6000] then [30000,31000] → bounded gap [6000,30000].
            row_on(BUCKET_WINDOW, 5_000, 1_000, "dev-b", json!({"app": "B"})),
            row_on(BUCKET_WINDOW, 30_000, 1_000, "dev-b", json!({"app": "B2"})),
        ];
        let gaps = gap_idle_by_device(&rows, 0, 40_000, 3_000);
        assert_eq!(gaps.get("dev-a"), Some(&vec![(1_000, 20_000)]));
        assert_eq!(gaps.get("dev-b"), Some(&vec![(6_000, 30_000)]));
    }

    #[test]
    fn idle_book_idle_ms_merges_afk_idle_and_gap_idle() {
        // afk idle [2000,3000] + reporting gap idle [3000,9000] → merged union
        // [2000,9000] = 7000 ms of idle.
        let rows = vec![
            row_on(BUCKET_WINDOW, 0, 2_000, "dev", json!({"app": "A"})),
            row_on(BUCKET_AFK, 2_000, 1_000, "dev", json!({"status": "idle"})),
            row_on(BUCKET_WINDOW, 9_000, 1_000, "dev", json!({"app": "B"})),
        ];
        let book = IdleBook::new(&rows, 0, 11_000, 3_000);
        assert_eq!(book.idle_ms(), 7_000);
        // Clipping: a window row overlapping the gap loses that overlap.
        let web = HashMap::new();
        let win = row_on(BUCKET_WINDOW, 0, 2_000, "dev", json!({"app": "A"}));
        // [0,2000] does not overlap idle [2000,9000] → untouched.
        assert_eq!(effective_ms(&win, &book, &web), 2_000);
    }

    // --- §20.1 S16: CSV formula-injection guard ----------------------------

    #[test]
    fn csv_field_neutralizes_formula_prefixes() {
        assert_eq!(csv_field("=SUM(A1)"), "'=SUM(A1)");
        assert_eq!(csv_field("+1"), "'+1");
        assert_eq!(csv_field("-2"), "'-2");
        assert_eq!(csv_field("@cmd"), "'@cmd");
        // Plain fields pass through; RFC4180 quoting still applies.
        assert_eq!(csv_field("Chrome"), "Chrome");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        // Guarded + comma → quoted as a whole.
        assert_eq!(csv_field("=a,b"), "\"'=a,b\"");
    }

    // --- Media playback tracking (aw-watcher-media) -------------------------

    #[test]
    fn classify_media_arm_uses_title_and_fallbacks() {
        // Title wins verbatim.
        let m = row_on(BUCKET_MEDIA, 1_000, 5_000, "dev", json!({"title": "Rick Astley - Never Gonna Give You Up", "domain": "youtube.com"}));
        assert!(matches!(classify(&m), Some(Activity::Media(n)) if n == "Rick Astley - Never Gonna Give You Up"));
        // No title → "site — detail".
        let m2 = row_on(BUCKET_MEDIA, 1_000, 5_000, "dev", json!({"domain": "youtube.com", "detail": "LTT"}));
        assert!(matches!(classify(&m2), Some(Activity::Media(n)) if n == "YouTube — LTT"));
        // No title/detail → the normalized site.
        let m3 = row_on(BUCKET_MEDIA, 1_000, 5_000, "dev", json!({"domain": "spotify.com"}));
        assert!(matches!(classify(&m3), Some(Activity::Media(n)) if n == "spotify.com" || n == "Spotify"));
        // Media NEVER lands in the App arm (even with an "app" field present).
        let m4 = row_on(BUCKET_MEDIA, 1_000, 5_000, "dev", json!({"app": "Chrome", "title": "vid"}));
        assert!(matches!(classify(&m4), Some(Activity::Media(n)) if n == "vid"));
    }

    #[test]
    fn media_intervals_by_device_merges_per_device() {
        let rows = vec![
            row_on(BUCKET_MEDIA, 1_000, 2_000, "dev-a", json!({"title": "a"})),
            row_on(BUCKET_MEDIA, 2_500, 2_000, "dev-a", json!({"title": "b"})), // overlaps → merges to [1000,4500]
            row_on(BUCKET_MEDIA, 1_000, 1_000, "dev-b", json!({"title": "c"})),
        ];
        let media = media_intervals_by_device(&rows);
        assert_eq!(media.get("dev-a"), Some(&vec![(1_000, 4_500)]));
        assert_eq!(media.get("dev-b"), Some(&vec![(1_000, 2_000)]));
    }

    #[test]
    fn idle_book_subtracts_media_per_device() {
        // Same device: afk idle [2000,5000] + media [3000,4000] → idle union
        // shrinks to [2000,3000]∪[4000,5000] = 2000 ms (playback is attended).
        let rows = vec![
            row_on(BUCKET_AFK, 2_000, 3_000, "dev", json!({"status": "idle"})),
            row_on(BUCKET_MEDIA, 3_000, 1_000, "dev", json!({"title": "vid"})),
        ];
        let book = IdleBook::new(&rows, 0, 11_000, 3_000);
        assert_eq!(book.idle_ms(), 2_000);

        // Per-device scoping: dev-b's media must NOT shrink dev-a's idle.
        let rows2 = vec![
            row_on(BUCKET_AFK, 2_000, 3_000, "dev-a", json!({"status": "idle"})),
            row_on(BUCKET_MEDIA, 3_000, 1_000, "dev-b", json!({"title": "vid"})),
        ];
        let book2 = IdleBook::new(&rows2, 0, 11_000, 3_000);
        assert_eq!(book2.idle_ms(), 3_000, "another device's playback never un-idles this device");
    }

    #[test]
    fn media_rows_are_never_clipped_by_idle() {
        // Media playback is subtracted from the idle union, so a media row is
        // never clipped by idle — it renders its full extent.
        let rows = vec![
            row_on(BUCKET_AFK, 2_000, 3_000, "dev", json!({"status": "idle"})),
            row_on(BUCKET_MEDIA, 3_000, 1_000, "dev", json!({"title": "vid"})),
        ];
        let book = IdleBook::new(&rows, 0, 11_000, 3_000);
        let media = row_on(BUCKET_MEDIA, 3_000, 1_000, "dev", json!({"title": "vid"}));
        assert_eq!(effective_ms(&media, &book, &HashMap::new()), 1_000);
    }

    #[test]
    fn idle_segments_shrink_by_media_in_timeline() {
        // afk idle [2000,5000] + media [3000,4000] → the band shows idle
        // [2000,3000], media [3000,4000], idle [4000,5000] (idle renders as the
        // media-reduced union, consistent with idle_ms).
        let rows = vec![
            row_on(BUCKET_AFK, 2_000, 3_000, "dev", json!({"status": "idle"})),
            row_on(BUCKET_MEDIA, 3_000, 1_000, "dev", json!({"title": "vid"})),
        ];
        let book = IdleBook::new(&rows, 0, 11_000, 3_000);
        let segs = build_timeline(&rows, &[], None, &book, &HashMap::new());
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[0].kind, "idle");
        assert_eq!((segs[0].start_ms, segs[0].end_ms), (2_000, 3_000));
        assert_eq!(segs[1].kind, "media");
        assert_eq!(segs[1].name, "vid");
        assert_eq!((segs[1].start_ms, segs[1].end_ms), (3_000, 4_000));
        assert_eq!(segs[2].kind, "idle");
        assert_eq!((segs[2].start_ms, segs[2].end_ms), (4_000, 5_000));
    }

    #[test]
    fn aggregate_rows_excludes_web_media_counts_media_bucket() {
        // A media-tab web row (data.media=true) is EXCLUDED from by_site/total;
        // the media bucket row carries the playback exactly once.
        let rows = vec![
            row_on(BUCKET_WEB, 1_000, 19_000, "dev", json!({"domain": "youtube.com", "site": "YouTube", "url": "https://youtube.com/watch?v=x", "media": true})),
            row_on(BUCKET_MEDIA, 1_000, 19_000, "dev", json!({"title": "vid", "domain": "youtube.com", "platform": "youtube", "media_type": "video"})),
            row_on(BUCKET_WEB, 1_000, 9_000, "dev", json!({"domain": "reddit.com", "site": "Reddit", "url": "https://reddit.com/r/rust"})),
        ];
        let agg = aggregate_rows(&rows, &[], &IdleBook::default(), &HashMap::new());
        // total = media 19000 + normal web 9000 (media-tab web row excluded).
        assert_eq!(agg.total_ms, 28_000);
        assert_eq!(agg.media_ms, 19_000);
        assert_eq!(agg.by_site.len(), 1, "the media-tab YouTube web row must not appear in by_site");
        assert_eq!(agg.by_site[0].name, "Reddit");
        assert_eq!(agg.by_media.len(), 1);
        assert_eq!(agg.by_media[0].title, "vid");
        assert_eq!(agg.by_media[0].ms, 19_000);
    }

    #[test]
    fn by_media_keyed_by_title_site_platform_media_type() {
        // Two sessions with the SAME (title,site,platform,media_type) sum into
        // one row; a different title is its own row.
        let rows = vec![
            row_on(BUCKET_MEDIA, 1_000, 1_000, "dev", json!({"title": "A", "domain": "youtube.com", "platform": "youtube", "media_type": "video"})),
            row_on(BUCKET_MEDIA, 5_000, 2_000, "dev", json!({"title": "A", "domain": "youtube.com", "platform": "youtube", "media_type": "video"})),
            row_on(BUCKET_MEDIA, 1_000, 1_000, "dev", json!({"title": "B", "domain": "spotify.com", "platform": "spotify", "media_type": "music"})),
        ];
        let agg = aggregate_rows(&rows, &[], &IdleBook::default(), &HashMap::new());
        assert_eq!(agg.by_media.len(), 2);
        let a = agg.by_media.iter().find(|m| m.title == "A").unwrap();
        assert_eq!(a.ms, 3_000, "same-key sessions sum");
        assert_eq!(a.site, "YouTube", "site is the normalized display brand");
        assert_eq!(a.platform, "youtube");
        assert_eq!(a.media_type, "video");
        let b = agg.by_media.iter().find(|m| m.title == "B").unwrap();
        assert_eq!(b.ms, 1_000);
        assert_eq!(agg.media_ms, 4_000);
    }

    #[test]
    fn build_timeline_media_segments_keep_cross_identity_overlaps() {
        // A media segment overlapping a genuine browser segment stays SEPARATE
        // (cross-identity overlaps are not merged); a media-tab web row is
        // skipped (represented by the media segment).
        let rows = vec![
            row_on(BUCKET_MEDIA, 1_000, 1_000, "dev", json!({"title": "vid", "domain": "youtube.com"})),
            row_on(BUCKET_WEB, 1_500, 1_000, "dev", json!({"domain": "reddit.com", "site": "Reddit", "url": "https://reddit.com/r/rust"})),
            row_on(BUCKET_WEB, 1_000, 1_000, "dev", json!({"domain": "youtube.com", "site": "YouTube", "url": "https://youtube.com/watch?v=x", "media": true})),
        ];
        let segs = build_timeline(&rows, &[], None, &IdleBook::default(), &HashMap::new());
        assert_eq!(segs.len(), 2, "media + genuine browser overlap = two separate segments; media-tab web row skipped");
        let media = segs.iter().find(|s| s.kind == "media").expect("media segment");
        assert_eq!(media.name, "vid");
        assert_eq!((media.start_ms, media.end_ms), (1_000, 2_000));
        let browser = segs.iter().find(|s| s.kind == "browser").expect("browser segment");
        assert_eq!(browser.name, "Reddit");
        assert_eq!((browser.start_ms, browser.end_ms), (1_500, 2_500));
    }

    #[test]
    fn current_media_reports_latest_running_session() {
        let now = 5_000;
        // Running session (endtime >= now) → reported, duration capped at now.
        let running = row_on(BUCKET_MEDIA, 1_000, 5_000, "dev", json!({"title": "vid", "domain": "youtube.com", "platform": "youtube", "media_type": "video"}));
        let m = current_media(&[running], now).expect("running session reported");
        assert_eq!(m["title"], json!("vid"));
        assert_eq!(m["site"], json!("YouTube"));
        assert_eq!(m["platform"], json!("youtube"));
        assert_eq!(m["media_type"], json!("video"));
        assert_eq!(m["duration_ms"], json!(4_000), "min(endtime, now) - start");
        // No media rows → None.
        assert!(current_media(&[], now).is_none());
    }

    #[test]
    fn current_media_running_within_stale_window_flicker_case() {
        // Production flicker case: the media heartbeat reports endtime = beat
        // time, so BETWEEN beats the latest row's endtime is in the PAST of now.
        // A session whose last heartbeat was ~20 s ago is still RUNNING (within
        // the 45 s stale window) — the "Now playing" chip must not report null.
        let now = 100_000;
        let session = row_on(BUCKET_MEDIA, 70_000, 10_000, "dev", json!({"title": "pod", "domain": "spotify.com", "platform": "spotify", "media_type": "music"}));
        // endtime = 80_000 = now - 20_000 (last heartbeat 20 s ago).
        let m = current_media(&[session], now).expect("still running within the stale window");
        assert_eq!(m["title"], json!("pod"));
        assert_eq!(m["media_type"], json!("music"));
        // duration_ms is the STORED elapsed (endtime - start), NOT inflated up to now.
        assert_eq!(m["duration_ms"], json!(10_000), "stored duration, not inflated to now");
    }

    #[test]
    fn current_media_null_when_heartbeat_older_than_stale_window() {
        let now = 100_000;
        // Last heartbeat 90 s ago (> the 45 s window) → the session is over.
        let ended = row_on(BUCKET_MEDIA, 10_000, 5_000, "dev", json!({"title": "old"}));
        // endtime = 15_000 < now - 45_000 = 55_000.
        assert!(current_media(&[ended], now).is_none());
        // Boundary: endtime exactly at the window edge still counts as running.
        let edge = row_on(BUCKET_MEDIA, 40_000, 15_000, "dev", json!({"title": "edge"}));
        // endtime = 55_000 == now - 45_000.
        assert!(current_media(&[edge], now).is_some(), "endtime == now - window is still running");
    }

    #[test]
    fn current_media_dur0_crash_residue_never_counts() {
        let now = 100_000;
        // A dur-0 row (opened but never heartbeated) is crash residue: it must
        // never count as running EVEN WITHIN the stale window, and never show a
        // 0-ms session.
        let residue = row_on(BUCKET_MEDIA, 90_000, 0, "dev", json!({"title": "opened, never beat"}));
        // endtime == starttime = 90_000 — inside the 45 s window, but dur-0.
        assert!(current_media(&[residue], now).is_none());
        // Older dur-0 residue too (the pre-existing rule).
        let old_residue = row_on(BUCKET_MEDIA, 1_000, 0, "dev", json!({"title": "old residue"}));
        assert!(current_media(&[old_residue], now).is_none());
    }

    #[test]
    fn current_media_duration_capped_at_now_no_inflation() {
        // A FUTURE endtime (clock skew / pre-closed row) caps duration at now —
        // the stale window never inflates it past the stored extent.
        let now = 100_000;
        let future = row_on(BUCKET_MEDIA, 80_000, 30_000, "dev", json!({"title": "future"}));
        // endtime = 110_000 > now.
        let m = current_media(&[future], now).expect("running");
        assert_eq!(m["duration_ms"], json!(20_000), "min(endtime, now) - start = 20_000, not 30_000");
    }

    #[test]
    fn apply_filters_excludes_web_media_rows() {
        let rows = vec![
            row_on(BUCKET_WEB, 1_000, 5_000, "dev", json!({"domain": "youtube.com", "site": "YouTube", "media": true})),
            row_on(BUCKET_WEB, 1_000, 5_000, "dev", json!({"domain": "reddit.com", "site": "Reddit"})),
        ];
        let q = SummaryQuery {
            start_ms: None, end_ms: None, device: None, category: None, app: None,
            site: None, q: None, browser: None, detail_kind: None,
        };
        let out = apply_filters(rows, &[], &q);
        assert_eq!(out.len(), 1, "media-tab web row excluded even with no filters");
        assert_eq!(out[0].data.get("site").and_then(Value::as_str), Some("Reddit"));
    }

    #[test]
    fn media_rows_categorize_via_domain() {
        // The Media preset matches on domain — a media row with a streaming
        // domain picks up "Media" (rule engine runs on data.domain, query-time).
        let rule = CategoryRule::new(1, "Media", "#c084fc", 0, MatchField::Domain, MatchType::Regex, r"(?i)(youtube|netflix|spotify|twitch)", None).unwrap();
        let rules = [rule];
        let m = row_on(BUCKET_MEDIA, 1_000, 5_000, "dev", json!({"title": "vid", "domain": "youtube.com"}));
        assert_eq!(category_name(&rules, &m), "Media");
        let m2 = row_on(BUCKET_MEDIA, 1_000, 5_000, "dev", json!({"title": "song", "domain": "open-blog.io"}));
        assert_eq!(category_name(&rules, &m2), "Uncategorized");
    }
}

