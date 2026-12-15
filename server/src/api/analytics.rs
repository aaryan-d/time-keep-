//! §5.5 Data & analytics — all user-scoped (SQL `user_id` scoping everywhere;
//! client-supplied user ids are never trusted). Aggregation is SQL-side GROUP BY
//! on the fast path; the category rule engine runs in Rust at query time
//! (retroactive for free — SQLite has no regex), so filtered paths aggregate
//! from clipped rows. Default range = today (local day boundary) → now.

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
use crate::state::AppState;
use crate::timeutil;
use crate::{BUCKET_AFK, BUCKET_WEB, BUCKET_WINDOW};

#[derive(Debug, Deserialize)]
pub struct RangeQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub device: Option<String>,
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
}

#[derive(Debug, Deserialize)]
pub struct TimelineQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub device: Option<String>,
    pub bucket: Option<String>,
    pub category: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CategoryRangeQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    pub category: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TrendsQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
    /// day | week | month (default day).
    pub granularity: Option<String>,
    pub category: Option<String>,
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
            let site = row.data.get("site").and_then(Value::as_str).unwrap_or("");
            let domain = row.data.get("domain").and_then(Value::as_str).unwrap_or("");
            let name = if !site.is_empty() {
                site.to_string()
            } else if !domain.is_empty() {
                domain.to_string()
            } else {
                "unknown".to_string()
            };
            Some(Activity::Browser(name))
        }
        _ => {
            // Window bucket (and anything else) counts as app activity.
            let app = row.data.get("app").and_then(Value::as_str).unwrap_or("unknown");
            Some(Activity::App(app.to_string()))
        }
    }
}

fn is_active_bucket(bucket_id: &str) -> bool {
    bucket_id == BUCKET_WINDOW || bucket_id == BUCKET_WEB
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

/// Row-level aggregation used by filtered paths and category breakdowns.
struct RowAgg {
    total_ms: i64,
    idle_ms: i64,
    by_app: Vec<(String, i64)>,
    by_site: Vec<(String, String, i64)>,
    by_device: Vec<(String, i64)>,
    by_category: Vec<(String, i64)>,
}

fn aggregate_rows(rows: &[EventRow], rules: &[CategoryRule]) -> RowAgg {
    let mut total = 0i64;
    let mut idle = 0i64;
    let mut apps: HashMap<String, i64> = HashMap::new();
    let mut sites: HashMap<(String, String), i64> = HashMap::new();
    let mut devices: HashMap<String, i64> = HashMap::new();
    let mut cats: HashMap<String, i64> = HashMap::new();

    for row in rows {
        let dur = row.endtime_ms - row.starttime_ms;
        if dur <= 0 {
            continue;
        }
        match classify(row) {
            Some(Activity::Idle) => idle += dur,
            Some(Activity::App(name)) => {
                total += dur;
                *apps.entry(name).or_insert(0) += dur;
                *devices.entry(row.device_id.clone()).or_insert(0) += dur;
                *cats.entry(category_name(rules, row)).or_insert(0) += dur;
            }
            Some(Activity::Browser(name)) => {
                total += dur;
                let domain = row.data.get("domain").and_then(Value::as_str).unwrap_or("").to_string();
                *sites.entry((name, domain)).or_insert(0) += dur;
                *devices.entry(row.device_id.clone()).or_insert(0) += dur;
                *cats.entry(category_name(rules, row)).or_insert(0) += dur;
            }
            None => {} // afk not-idle: skipped (v1 semantics)
        }
    }

    let mut by_app: Vec<(String, i64)> = apps.into_iter().collect();
    by_app.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut by_site: Vec<(String, String, i64)> = sites
        .into_iter()
        .map(|((name, domain), ms)| (name, domain, ms))
        .collect();
    by_site.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
    let mut by_device: Vec<(String, i64)> = devices.into_iter().collect();
    by_device.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut by_category: Vec<(String, i64)> = cats.into_iter().collect();
    by_category.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    RowAgg { total_ms: total, idle_ms: idle, by_app, by_site, by_device, by_category }
}

/// Apply summary filters (category/app/site/q) to rows. AND-combined.
fn apply_filters(rows: Vec<EventRow>, rules: &[CategoryRule], q: &SummaryQuery) -> Vec<EventRow> {
    let cat_filter = q.category.as_deref();
    let app_filter = q.app.as_deref();
    let site_filter = q.site.as_deref();
    let kw = q.q.as_deref().map(|s| s.to_lowercase());

    rows.into_iter()
        .filter(|row| {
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
                if !site.eq_ignore_ascii_case(sf) && !domain.eq_ignore_ascii_case(sf) {
                    return false;
                }
            }
            if let Some(k) = &kw {
                let hay = [
                    row.data.get("app").and_then(Value::as_str).unwrap_or("").to_lowercase(),
                    row.data.get("site").and_then(Value::as_str).unwrap_or("").to_lowercase(),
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

fn build_timeline(rows: &[EventRow], rules: &[CategoryRule], bucket_filter: Option<&str>) -> Vec<Segment> {
    let mut raw: Vec<(i64, i64, String, String, String)> = Vec::new(); // start,end,kind,name,color
    for row in rows {
        if let Some(b) = bucket_filter {
            if row.bucket_id != b {
                continue;
            }
        }
        let (kind, name) = match classify(row) {
            Some(Activity::Idle) => ("idle", "Idle".to_string()),
            Some(Activity::App(n)) => ("app", n),
            Some(Activity::Browser(n)) => ("browser", n),
            None => continue,
        };
        let color = if kind == "idle" {
            IDLE_COLOR.to_string()
        } else {
            let cat = categorize(rules, &row.data);
            match cat {
                Some(r) => r.color.clone(),
                None => crate::categories::hue_color(&name),
            }
        };
        raw.push((row.starttime_ms, row.endtime_ms, kind.to_string(), name, color));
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

pub async fn current(
    State(state): State<AppState>,
    Extension(principal): Extension<crate::auth::Principal>,
    Query(q): Query<RangeQuery>,
) -> Result<Json<Value>, AppError> {
    let rows = state.db.recent_events(principal.user_id, q.device.as_deref(), 50)?;

    // Latest active (window/web) event and latest idle afk event.
    let mut active: Option<&EventRow> = None;
    let mut idle: Option<&EventRow> = None;
    for row in &rows {
        if active.is_none() && is_active_bucket(&row.bucket_id) {
            active = Some(row);
        }
        if idle.is_none() && row.bucket_id == BUCKET_AFK && row.data.get("status").and_then(Value::as_str) == Some("idle") {
            idle = Some(row);
        }
        if active.is_some() && idle.is_some() {
            break;
        }
    }

    // Idle wins when the most recent idle started at/after the last activity.
    let idle_wins = match (active, idle) {
        (_, Some(i)) => match active {
            Some(a) => i.starttime_ms >= a.starttime_ms,
            None => true,
        },
        _ => false,
    };

    if idle_wins {
        let i = idle.unwrap();
        return Ok(Json(json!({
            "type": "idle", "app": null, "title": null, "url": null, "domain": null, "site": null,
            "since_ms": i.starttime_ms, "duration_ms": i.endtime_ms - i.starttime_ms, "device": i.device_id,
        })));
    }

    match active {
        None => Ok(Json(json!({
            "type": null, "app": null, "title": null, "url": null, "domain": null, "site": null,
            "since_ms": null, "duration_ms": 0, "device": q.device.clone(),
        }))),
        Some(a) => {
            let kind = if a.bucket_id == BUCKET_WEB { "browser" } else { "app" };
            Ok(Json(json!({
                "type": kind,
                "app": a.data.get("app").and_then(Value::as_str),
                "title": a.data.get("title").and_then(Value::as_str),
                "url": a.data.get("url").and_then(Value::as_str),
                "domain": a.data.get("domain").and_then(Value::as_str),
                "site": a.data.get("site").and_then(Value::as_str),
                "since_ms": a.starttime_ms,
                "duration_ms": a.endtime_ms - a.starttime_ms,
                "device": a.device_id,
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
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour)?;
    let device = q.device.as_deref();
    let rules = load_rules(&state.db, principal.user_id)?;

    let filtered_path = q.category.is_some() || q.app.is_some() || q.site.is_some() || q.q.is_some();

    if filtered_path {
        // Rule-engine/keyword filters can't run in SQLite → aggregate rows.
        let rows = state.db.events_in_range(principal.user_id, start, end, device)?;
        let rows = apply_filters(rows, &rules, &q);
        let agg = aggregate_rows(&rows, &rules);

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

        let timeline = build_timeline(&rows, &rules, None);
        return Ok(Json(summary_json(start, end, &agg.by_app, &agg.by_site, &agg.by_category, &agg.total_ms, &agg.idle_ms, &devices_json, &timeline, &rules)));
    }

    // Fast path: SQL-side GROUP BY aggregations + rows for timeline/categories.
    let total = state.db.sum_active(principal.user_id, start, end, device)?;
    let idle = state.db.sum_idle(principal.user_id, start, end, device)?;
    let by_app = state.db.group_by_app(principal.user_id, start, end, device)?;
    let by_site = state.db.group_by_site(principal.user_id, start, end, device)?;
    let by_device = state.db.group_by_device(principal.user_id, start, end)?;

    // Timeline + category breakdown need row-level data (rule engine).
    let rows = state.db.events_in_range(principal.user_id, start, end, device)?;
    let agg = aggregate_rows(&rows, &rules);
    let timeline = build_timeline(&rows, &rules, None);

    let devices_json: Vec<Value> = by_device
        .iter()
        .map(|(id, hostname, ms)| json!({ "id": id, "hostname": hostname, "ms": ms }))
        .collect();

    Ok(Json(summary_json(start, end, &by_app, &by_site, &agg.by_category, &total, &idle, &devices_json, &timeline, &rules)))
}

#[allow(clippy::too_many_arguments)]
fn summary_json(
    start: i64,
    end: i64,
    by_app: &[(String, i64)],
    by_site: &[(String, String, i64)],
    by_category: &[(String, i64)],
    total_ms: &i64,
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
        "by_app": by_app.iter().map(|(name, ms)| json!({ "name": name, "ms": ms })).collect::<Vec<_>>(),
        "by_site": by_site.iter().map(|(name, domain, ms)| json!({ "name": name, "domain": domain, "ms": ms })).collect::<Vec<_>>(),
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
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour)?;
    let rules = load_rules(&state.db, principal.user_id)?;
    let mut rows = state.db.events_in_range(principal.user_id, start, end, q.device.as_deref())?;

    if let Some(cf) = q.category.as_deref() {
        rows.retain(|r| is_active_bucket(&r.bucket_id) && category_name(&rules, r).eq_ignore_ascii_case(cf));
    }

    let segments = build_timeline(&rows, &rules, q.bucket.as_deref());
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
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour)?;
    let offset = timeutil::local_offset_ms();
    let h = settings.day_start_hour;
    let rules = load_rules(&state.db, principal.user_id)?;
    let rows = state.db.events_in_range(principal.user_id, start, end, None)?;

    // shifted day_idx → (total, category ms) — buckets respect day_start_hour.
    let mut per_day: BTreeMap<i64, (i64, BTreeMap<String, i64>)> = BTreeMap::new();
    for row in &rows {
        if !is_active_bucket(&row.bucket_id) {
            continue;
        }
        let dur = row.endtime_ms - row.starttime_ms;
        if dur <= 0 {
            continue;
        }
        let idx = timeutil::shifted_day_index(row.starttime_ms, offset, h);
        let entry = per_day.entry(idx).or_insert((0, BTreeMap::new()));
        entry.0 += dur;
        *entry.1.entry(category_name(&rules, row)).or_insert(0) += dur;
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
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour)?;
    let offset = timeutil::local_offset_ms();
    let h = settings.day_start_hour;

    // SQL-side GROUP BY on day buckets. Passing `offset - h*HOUR` makes the
    // SQL day index match `shifted_day_index` (day boundaries at h:00 local).
    let shifted_offset = offset - i64::from(h) * timeutil::HOUR_MS;
    let by_day = state.db.group_by_day_totals(principal.user_id, start, end, shifted_offset)?;
    let map: HashMap<i64, i64> = by_day.into_iter().collect();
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
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour)?;
    let rules = load_rules(&state.db, principal.user_id)?;
    let rows = state.db.events_in_range(principal.user_id, start, end, None)?;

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
        let dur = row.endtime_ms - row.starttime_ms;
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
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour)?;
    let offset = timeutil::local_offset_ms();
    let rules = load_rules(&state.db, principal.user_id)?;
    let rows = state.db.events_in_range(principal.user_id, start, end, None)?;

    let period_of = |ms: i64| -> i64 {
        match gran {
            "week" => timeutil::week_start_ms(ms, offset),
            "month" => timeutil::month_start_ms(ms, offset),
            _ => timeutil::day_start_ms(ms, offset, settings.day_start_hour),
        }
    };

    let mut per_period: BTreeMap<i64, (i64, BTreeMap<String, i64>)> = BTreeMap::new();
    for row in &rows {
        if !is_active_bucket(&row.bucket_id) {
            continue;
        }
        let dur = row.endtime_ms - row.starttime_ms;
        if dur <= 0 {
            continue;
        }
        let ps = period_of(row.starttime_ms);
        let entry = per_period.entry(ps).or_insert((0, BTreeMap::new()));
        entry.0 += dur;
        *entry.1.entry(category_name(&rules, row)).or_insert(0) += dur;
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
        cursor = match gran {
            "week" => cursor + 7 * timeutil::DAY_MS,
            "month" => {
                let (y, m, _) = timeutil::civil_from_days(timeutil::local_day_index(cursor, offset));
                let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
                timeutil::days_from_civil(ny, nm, 1) * timeutil::DAY_MS - offset
            }
            _ => cursor + timeutil::DAY_MS,
        };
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
        .map(|d| json!({ "id": d.id, "hostname": d.hostname, "os": d.os, "last_seen_ms": d.last_seen_ms }))
        .collect();
    Ok(Json(json!({ "devices": out })))
}

// ---------------------------------------------------------------------------
// GET /api/v2/export (§5.5 — json|csv file download, grouped by day)
// ---------------------------------------------------------------------------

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
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour)?;
    let offset = timeutil::local_offset_ms();
    let rules = load_rules(&state.db, principal.user_id)?;

    let mut rows = state.db.events_in_range(principal.user_id, start, end, q.device.as_deref())?;
    if let Some(cf) = q.category.as_deref() {
        rows.retain(|r| category_name(&rules, r).eq_ignore_ascii_case(cf));
    }

    // Row objects (sorted by start → grouped-by-day naturally).
    let mut row_objs: Vec<Value> = Vec::with_capacity(rows.len());
    for row in &rows {
        let (kind, name) = match classify(row) {
            Some(Activity::Idle) => ("idle", "Idle".to_string()),
            Some(Activity::App(n)) => ("app", n),
            Some(Activity::Browser(n)) => ("browser", n),
            None => ("afk", String::new()), // afk not-idle: keep in exports, unlabeled
        };
        let cat = categorize(&rules, &row.data).map(|r| r.name.clone()).unwrap_or_default();
        row_objs.push(json!({
            "date": timeutil::local_date_str(row.starttime_ms, offset),
            "start_ms": row.starttime_ms,
            "end_ms": row.endtime_ms,
            "type": kind,
            "name": name,
            "domain": row.data.get("domain").and_then(Value::as_str).unwrap_or(""),
            "category": cat,
            "device": row.device_id,
            "duration_ms": row.endtime_ms - row.starttime_ms,
        }));
    }

    let filename = format!("activity-timer-export.{fmt}");
    if fmt == "json" {
        let body = json!({
            "start_ms": start, "end_ms": end,
            "generated_ms": timeutil::now_ms(),
            "rows": row_objs,
        });
        return Ok(download_response("application/json; charset=utf-8", &filename, body.to_string()));
    }

    // CSV: header + one row per event, grouped by day.
    let mut csv = String::from("date,type,name,domain,category,device,start_ms,end_ms,duration_ms\n");
    for r in &row_objs {
        csv.push_str(&format!(
            "{},{},{},{},{},{},{},{},{}\n",
            csv_field(r["date"].as_str().unwrap_or("")),
            csv_field(r["type"].as_str().unwrap_or("")),
            csv_field(r["name"].as_str().unwrap_or("")),
            csv_field(r["domain"].as_str().unwrap_or("")),
            csv_field(r["category"].as_str().unwrap_or("")),
            csv_field(r["device"].as_str().unwrap_or("")),
            r["start_ms"].as_i64().unwrap_or(0),
            r["end_ms"].as_i64().unwrap_or(0),
            r["duration_ms"].as_i64().unwrap_or(0),
        ));
    }
    Ok(download_response("text/csv; charset=utf-8", &filename, csv))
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

/// CSV field escaping (RFC4180): quote fields containing comma/quote/newline.
fn csv_field(v: &str) -> String {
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
    let offset = timeutil::local_offset_ms();
    let now = timeutil::now_ms();
    let ws = match q.week_start_ms {
        Some(t) => timeutil::week_start_ms(t, offset),
        None => timeutil::week_start_ms(now, offset),
    };
    let we = ws + 7 * timeutil::DAY_MS;

    let rules = load_rules(&state.db, principal.user_id)?;
    let rows = state.db.events_in_range(principal.user_id, ws, we, None)?;
    let prev_rows = state.db.events_in_range(principal.user_id, ws - 7 * timeutil::DAY_MS, ws, None)?;

    let agg = aggregate_rows(&rows, &rules);
    let prev_agg = aggregate_rows(&prev_rows, &rules);

    // Days tracked + best focus hours (local hour-of-day over active ms).
    let mut days: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut hour_ms = [0i64; 24];
    let mut distraction_ms = 0i64;
    for row in &rows {
        if !is_active_bucket(&row.bucket_id) {
            continue;
        }
        let dur = row.endtime_ms - row.starttime_ms;
        if dur <= 0 {
            continue;
        }
        days.insert(timeutil::local_day_index(row.starttime_ms, offset));
        hour_ms[timeutil::local_hour(row.starttime_ms, offset).clamp(0, 23) as usize] += dur;
        if let Some(rule) = categorize(&rules, &row.data) {
            if rule.productivity.as_deref() == Some("distracting") {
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
        .map(|(n, d, ms)| json!({ "name": n, "domain": d, "ms": ms }))
        .collect();
    let top_categories: Vec<Value> = agg
        .by_category
        .iter()
        .take(5)
        .map(|(n, ms)| json!({ "name": n, "color": category_color(&rules, n), "ms": ms }))
        .collect();

    Ok(Json(json!({
        "week_start_ms": ws,
        "week_end_ms": we,
        "totals": {
            "tracked_ms": agg.total_ms,
            "idle_ms": agg.idle_ms,
            "days_tracked": days.len(),
        },
        "top_apps": top_apps,
        "top_sites": top_sites,
        "top_categories": top_categories,
        "best_focus_hours": best_focus_hours,
        "distraction_ms": distraction_ms,
        "deltas_vs_prev": {
            "tracked_ms": { "prev_ms": prev_agg.total_ms, "delta_ms": agg.total_ms - prev_agg.total_ms },
            "idle_ms": { "prev_ms": prev_agg.idle_ms, "delta_ms": agg.idle_ms - prev_agg.idle_ms },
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
        "buckets": buckets.into_iter().map(|(id, t)| json!({ "id": id, "type": t })).collect::<Vec<_>>(),
        "devices": devices.iter().map(|d| json!({ "id": d.id, "hostname": d.hostname, "os": d.os, "last_seen_ms": d.last_seen_ms })).collect::<Vec<_>>(),
    })))
}

