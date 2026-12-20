//! §5.6 Categories / tags / goals / pause / settings — user-scoped CRUD.
//! Category rules are applied at QUERY time (retroactive for free); pause is
//! honored by ingest (§5.4).

use axum::extract::{Extension, Path, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;

use crate::api::read_json;
use crate::auth::Principal;
use crate::categories::{categorize, CategoryRule, MatchField, MatchType};
use crate::db::{CategoryInsert, GoalInsert, GoalUpdate};
use crate::error::AppError;
use crate::names::known_site;
use crate::state::AppState;
use crate::timeutil;
use crate::{BUCKET_AFK, BUCKET_WEB, BUCKET_WINDOW};

// ---------------------------------------------------------------------------
// Categories (§5.6: GET/PUT — PUT replaces the rule set)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct CategoryIn {
    name: String,
    #[serde(default)]
    color: Option<String>,
    #[serde(default)]
    priority: Option<i64>,
    match_field: String,
    match_type: String,
    pattern: String,
    #[serde(default)]
    productivity: Option<String>,
}

fn category_to_json(r: &CategoryRule) -> Value {
    json!({
        "id": r.id,
        "name": r.name,
        "color": r.color,
        "priority": r.priority,
        "match_field": r.match_field.as_str(),
        "match_type": r.match_type.as_str(),
        "pattern": r.pattern,
        "productivity": r.productivity,
    })
}

/// GET /api/v2/categories — the user's rule set in priority order.
pub async fn get_categories(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, AppError> {
    let rows = state.db.list_categories(principal.user_id)?;
    let mut rules = Vec::new();
    for r in rows {
        if let (Some(f), Some(m)) = (MatchField::parse(&r.match_field), MatchType::parse(&r.match_type)) {
            if let Ok(rule) = CategoryRule::new(r.id, &r.name, &r.color, r.priority, f, m, &r.pattern, r.productivity) {
                rules.push(rule);
            }
        }
    }
    rules.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.id.cmp(&b.id)));
    Ok(Json(json!({ "categories": rules.iter().map(category_to_json).collect::<Vec<_>>() })))
}

/// PUT /api/v2/categories — replace the whole rule set. Accepts either
/// `{"categories":[...]}` or a bare `[...]` array. Invalid regex/field/type → 400.
pub async fn put_categories(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    let raw: Value = read_json(req).await?;
    let list: &[Value] = match raw {
        Value::Array(ref arr) => arr,
        Value::Object(ref obj) => obj
            .get("categories")
            .and_then(Value::as_array)
            .ok_or_else(|| AppError::bad_request("expected {\"categories\": [...]} or a bare array"))?,
        _ => return Err(AppError::bad_request("expected {\"categories\": [...]} or a bare array")),
    };

    let mut inserts = Vec::with_capacity(list.len());
    for (i, item) in list.iter().enumerate() {
        let c: CategoryIn = serde_json::from_value(item.clone())
            .map_err(|e| AppError::bad_request(format!("category #{i}: invalid shape: {e}")))?;
        let field = MatchField::parse(&c.match_field)
            .ok_or_else(|| AppError::bad_request(format!("category #{i}: match_field must be app|exe|title|domain|url_path")))?;
        let mtype = MatchType::parse(&c.match_type)
            .ok_or_else(|| AppError::bad_request(format!("category #{i}: match_type must be exact|contains|regex")))?;
        // CategoryRule::new validates name/pattern/regex/productivity (400s).
        let rule = CategoryRule::new(
            0, // id assigned by DB; 0 is fine for validation-only use
            &c.name,
            c.color.as_deref().unwrap_or("#8b5cf6"),
            c.priority.unwrap_or(0),
            field,
            mtype,
            &c.pattern,
            c.productivity.clone(),
        )?;
        inserts.push(CategoryInsert {
            name: rule.name.clone(),
            color: rule.color.clone(),
            priority: rule.priority,
            match_field: field,
            match_type: mtype,
            pattern: rule.pattern.clone(),
            productivity: rule.productivity.clone(),
        });
    }

    state.db.replace_categories(principal.user_id, inserts).await?;

    // Echo the stored rule set back (with real ids).
    let rows = state.db.list_categories(principal.user_id)?;
    let mut rules = Vec::new();
    for r in rows {
        if let (Some(f), Some(m)) = (MatchField::parse(&r.match_field), MatchType::parse(&r.match_type)) {
            if let Ok(rule) = CategoryRule::new(r.id, &r.name, &r.color, r.priority, f, m, &r.pattern, r.productivity) {
                rules.push(rule);
            }
        }
    }
    rules.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.id.cmp(&b.id)));
    Ok(Json(json!({ "categories": rules.iter().map(category_to_json).collect::<Vec<_>>() })))
}

// ---------------------------------------------------------------------------
// Tags (§5.6)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct TagIn {
    name: String,
    #[serde(default)]
    color: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AttachTagIn {
    tag_id: i64,
}

/// GET /api/v2/tags
pub async fn list_tags(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, AppError> {
    let rows = state.db.list_tags(principal.user_id)?;
    let out: Vec<Value> = rows
        .iter()
        .map(|t| json!({ "id": t.id, "name": t.name, "color": t.color }))
        .collect();
    Ok(Json(json!({ "tags": out })))
}

/// POST /api/v2/tags — create a manual tag.
pub async fn create_tag(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let body: TagIn = read_json(req).await?;
    let name = body.name.trim().to_string();
    if name.is_empty() || name.len() > 64 {
        return Err(AppError::bad_request("tag name must be 1-64 characters"));
    }
    let id = state.db.create_tag(principal.user_id, &name, body.color.as_deref()).await?;
    Ok((StatusCode::CREATED, Json(json!({ "tag": { "id": id, "name": name, "color": body.color } }))))
}

/// DELETE /api/v2/tags/:id — 404 when the tag isn yours.
pub async fn delete_tag(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let deleted = state.db.delete_tag(principal.user_id, id).await?;
    if !deleted {
        return Err(AppError::not_found("tag not found"));
    }
    Ok(Json(json!({ "deleted": true })))
}

/// POST /api/v2/events/:id/tags — attach a tag to one of YOUR events.
pub async fn attach_tag(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(event_id): Path<i64>,
    req: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    let body: AttachTagIn = read_json(req).await?;
    // Ownership checks — a tag can only be attached to your own event.
    if !state.db.event_belongs_to_user(event_id, principal.user_id)? {
        return Err(AppError::not_found("event not found"));
    }
    if !state.db.tag_belongs_to_user(body.tag_id, principal.user_id)? {
        return Err(AppError::not_found("tag not found"));
    }
    state.db.attach_event_tag(event_id, body.tag_id).await?;
    Ok(Json(json!({ "ok": true })))
}

// ---------------------------------------------------------------------------
// Goals (§5.6) + progress
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct GoalIn {
    name: String,
    direction: String,
    target_ms: i64,
    target_kind: String,
    #[serde(default)]
    target_ref: Option<String>,
    #[serde(default)]
    schedule: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct GoalUpdateIn {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    direction: Option<String>,
    #[serde(default)]
    target_ms: Option<i64>,
    #[serde(default)]
    target_kind: Option<String>,
    #[serde(default)]
    target_ref: Option<String>,
    #[serde(default)]
    schedule: Option<Value>,
}

const GOAL_DIRECTIONS: &[&str] = &["more", "less"];
const GOAL_KINDS: &[&str] = &["category", "app", "site", "total"];

// ---------------------------------------------------------------------------
// Goal schedules (§20.1 S12 — EVALUATED, not dropped)
//
// `schedule` is a JSON object (plan §4) with optional keys:
//   "days"  — array of weekday names ("mon".."sun", full names accepted,
//             case-insensitive) OR integers 0-6 in JS convention (Sunday=0).
//   "hours" — array of [startHour, endHour) local-hour pairs (0-24, start<end).
// Absent/null/empty keys = unrestricted. Evaluation is per activity piece at
// its START instant (local day-of-week + hour). The write path 400s malformed
// shapes; evaluation treats unparseable legacy values as unrestricted.
// ---------------------------------------------------------------------------

fn weekday_index(s: &str) -> Option<i64> {
    match s.trim().to_ascii_lowercase().as_str() {
        "sun" | "sunday" => Some(0),
        "mon" | "monday" => Some(1),
        "tue" | "tuesday" => Some(2),
        "wed" | "wednesday" => Some(3),
        "thu" | "thursday" => Some(4),
        "fri" | "friday" => Some(5),
        "sat" | "saturday" => Some(6),
        _ => None,
    }
}

/// Parse `days` → JS weekday indices (Sun=0..Sat=6). None = malformed.
fn parse_schedule_days(v: &Value) -> Option<Vec<i64>> {
    let arr = match v.get("days") {
        None | Some(Value::Null) => return Some(Vec::new()), // absent → unrestricted
        Some(Value::Array(a)) => a,
        Some(_) => return None,
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        match item {
            Value::Number(n) => match n.as_i64() {
                Some(d) if (0..=6).contains(&d) => out.push(d),
                _ => return None,
            },
            Value::String(s) => match weekday_index(s) {
                Some(d) => out.push(d),
                None => return None,
            },
            _ => return None,
        }
    }
    Some(out)
}

/// Parse `hours` → [(start, end)] local-hour windows. None = malformed.
fn parse_schedule_hours(v: &Value) -> Option<Vec<(i64, i64)>> {
    let arr = match v.get("hours") {
        None | Some(Value::Null) => return Some(Vec::new()),
        Some(Value::Array(a)) => a,
        Some(_) => return None,
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let pair = match item.as_array() {
            Some(p) if p.len() == 2 => p,
            _ => return None,
        };
        match (pair[0].as_i64(), pair[1].as_i64()) {
            (Some(a), Some(b)) if (0..=24).contains(&a) && (0..=24).contains(&b) && a < b => out.push((a, b)),
            _ => return None,
        }
    }
    Some(out)
}

/// True when instant `ms` (local time at `offset_ms`) falls inside the goal's
/// schedule. Unparseable/legacy values count as unrestricted (defensive).
fn schedule_ok(schedule: Option<&str>, ms: i64, offset_ms: i64) -> bool {
    let Some(s) = schedule else { return true };
    let v = match serde_json::from_str::<Value>(s) {
        Ok(v) => v,
        Err(_) => return true,
    };
    if v.as_object().is_none() {
        return true;
    }
    if let Some(days) = parse_schedule_days(&v) {
        if !days.is_empty() {
            // JS weekday convention: 1970-01-01 was a Thursday (getDay == 4).
            let dow = (timeutil::local_day_index(ms, offset_ms).rem_euclid(7) + 4) % 7;
            if !days.contains(&dow) {
                return false;
            }
        }
    }
    if let Some(hours) = parse_schedule_hours(&v) {
        if !hours.is_empty() {
            let h = timeutil::local_hour(ms, offset_ms);
            if !hours.iter().any(|&(a, b)| h >= a && h < b) {
                return false;
            }
        }
    }
    true
}

/// Write-path validation (§5.6): schedule must be an object with well-formed
/// days/hours when present.
fn validate_schedule(s: &Value) -> Result<(), AppError> {
    if parse_schedule_days(s).is_none() {
        return Err(AppError::bad_request(
            "schedule.days must be an array of weekday names (mon..sun) or integers 0-6 (Sunday=0)",
        ));
    }
    if parse_schedule_hours(s).is_none() {
        return Err(AppError::bad_request(
            "schedule.hours must be an array of [startHour, endHour) pairs (0-24, start < end)",
        ));
    }
    Ok(())
}

fn validate_goal_in(name: &str, direction: &str, target_ms: i64, kind: &str, schedule: Option<&Value>) -> Result<(), AppError> {
    if name.trim().is_empty() || name.len() > 128 {
        return Err(AppError::bad_request("goal name must be 1-128 characters"));
    }
    if !GOAL_DIRECTIONS.contains(&direction) {
        return Err(AppError::bad_request("direction must be 'more' or 'less'"));
    }
    if target_ms < 0 {
        return Err(AppError::bad_request("target_ms must be >= 0"));
    }
    if !GOAL_KINDS.contains(&kind) {
        return Err(AppError::bad_request("target_kind must be category|app|site|total"));
    }
    // target_ref presence is checked by callers (they have the merged value).
    if let Some(s) = schedule {
        // schedule must be a JSON object when present (days/hours shape checked).
        if !s.is_object() {
            return Err(AppError::bad_request("schedule must be a JSON object"));
        }
        validate_schedule(s)?;
    }
    Ok(())
}

fn goal_to_json(g: &crate::db::GoalRow) -> Value {
    json!({
        "id": g.id,
        "name": g.name,
        "direction": g.direction,
        "target_ms": g.target_ms,
        "target_kind": g.target_kind,
        "target_ref": g.target_ref,
        "schedule": g.schedule.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()),
        "created_ms": g.created_ms,
    })
}

/// GET /api/v2/goals
pub async fn list_goals(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, AppError> {
    let rows = state.db.list_goals(principal.user_id)?;
    Ok(Json(json!({ "goals": rows.iter().map(goal_to_json).collect::<Vec<_>>() })))
}

/// POST /api/v2/goals
pub async fn create_goal(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Result<(StatusCode, Json<Value>), AppError> {
    let body: GoalIn = read_json(req).await?;
    validate_goal_in(&body.name, &body.direction, body.target_ms, &body.target_kind, body.schedule.as_ref())?;
    if body.target_ref.is_none() && body.target_kind != "total" {
        return Err(AppError::bad_request(format!("target_ref is required for '{}' goals", body.target_kind)));
    }

    let schedule_str = body.schedule.as_ref().map(|s| s.to_string());
    let goal = GoalInsert {
        name: body.name.trim().to_string(),
        direction: body.direction.clone(),
        target_ms: body.target_ms,
        target_kind: body.target_kind.clone(),
        target_ref: body.target_ref.clone(),
        schedule: schedule_str,
    };
    let id = state.db.create_goal(principal.user_id, goal).await?;

    let rows = state.db.list_goals(principal.user_id)?;
    let created = rows.into_iter().find(|g| g.id == id).map(|g| goal_to_json(&g));
    Ok((StatusCode::CREATED, Json(json!({ "goal": created }))))
}

/// PUT /api/v2/goals/:id — partial update.
pub async fn update_goal(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    req: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    let body: GoalUpdateIn = read_json(req).await?;

    // Validate the merged result against existing values.
    let rows = state.db.list_goals(principal.user_id)?;
    let existing = rows.into_iter().find(|g| g.id == id).ok_or_else(|| AppError::not_found("goal not found"))?;

    let name = body.name.clone().unwrap_or(existing.name.clone());
    let direction = body.direction.clone().unwrap_or(existing.direction.clone());
    let target_ms = body.target_ms.unwrap_or(existing.target_ms);
    let kind = body.target_kind.clone().unwrap_or(existing.target_kind.clone());
    let target_ref = body.target_ref.clone().or(existing.target_ref.clone());
    validate_goal_in(&name, &direction, target_ms, &kind, body.schedule.as_ref())?;
    if target_ref.is_none() && kind != "total" {
        return Err(AppError::bad_request(format!("target_ref is required for '{kind}' goals")));
    }

    let schedule_str = body.schedule.as_ref().map(|s| s.to_string());
    let update = GoalUpdate {
        name: body.name.map(|n| n.trim().to_string()),
        direction: body.direction,
        target_ms: body.target_ms,
        target_kind: body.target_kind,
        target_ref: body.target_ref,
        schedule: schedule_str,
    };
    let existed = state.db.update_goal(principal.user_id, id, update).await?;
    if !existed {
        return Err(AppError::not_found("goal not found"));
    }

    let rows = state.db.list_goals(principal.user_id)?;
    let updated = rows.into_iter().find(|g| g.id == id).map(|g| goal_to_json(&g));
    Ok(Json(json!({ "goal": updated })))
}

/// DELETE /api/v2/goals/:id
pub async fn delete_goal(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
) -> Result<Json<Value>, AppError> {
    let deleted = state.db.delete_goal(principal.user_id, id).await?;
    if !deleted {
        return Err(AppError::not_found("goal not found"));
    }
    Ok(Json(json!({ "deleted": true })))
}

#[derive(Debug, Deserialize)]
pub struct ProgressQuery {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
}

/// GET /api/v2/goals/progress — evaluate every goal over [start,end] (default: today).
pub async fn goals_progress(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Query(q): Query<ProgressQuery>,
) -> Result<Json<Value>, AppError> {
    let settings = state.db.get_settings(principal.user_id)?;
    let offset = state.db.resolve_offset_ms(principal.user_id, None, &settings);
    let (start, end) = crate::api::resolve_range(q.start_ms, q.end_ms, settings.day_start_hour, offset)?;

    let goals = state.db.list_goals(principal.user_id)?;
    if goals.is_empty() {
        return Ok(Json(json!({ "start_ms": start, "end_ms": end, "progress": [] })));
    }

    // One row fetch serves all goals. Goal progress uses the SAME active-time
    // math as the summary: idle overlaps clipped out and browser-exe window
    // rows cancelled against same-device web intervals, so goals never count
    // time the dashboard excludes. Open (dur-0) segments extended first (§20.1
    // S1) so live activity counts toward goals too.
    let now = timeutil::now_ms();
    let rows = state.db.events_in_range(principal.user_id, start, end, None)?;
    let last_seen = state.db.device_last_seen(principal.user_id)?;
    let rows = crate::api::analytics::extend_open_segments(rows, now, end, &last_seen);
    let rules = crate::api::analytics::load_rules(&state.db, principal.user_id)?;
    // §21.2(b): goals use the SAME idle book as the summary — afk idle + per-device
    // reporting gaps — so a "total" goal still equals the summary's tracked ms.
    let idle_threshold_ms = settings.idle_threshold_secs.saturating_mul(1000);
    let book = crate::api::analytics::IdleBook::new(&rows, start, end, idle_threshold_ms);
    let web_by_device: HashMap<String, Vec<(i64, i64)>> = crate::api::analytics::web_intervals_by_device(&rows);

    let mut out = Vec::with_capacity(goals.len());
    for g in &goals {
        let current_ms = goal_current_ms(&rows, &rules, &book, &web_by_device, g, offset);
        let pct = if g.target_ms > 0 { (current_ms as f64 / g.target_ms as f64) * 100.0 } else { 0.0 };
        let hit = if g.direction == "more" { current_ms >= g.target_ms } else { current_ms <= g.target_ms };
        out.push(json!({
            "goal": goal_to_json(g),
            "current_ms": current_ms,
            "pct": (pct * 10.0).round() / 10.0,
            "hit": hit,
        }));
    }

    Ok(Json(json!({ "start_ms": start, "end_ms": end, "progress": out })))
}

/// Current ms for one goal over the fetched rows — ACTIVE-clipped exactly like
/// the summary (idle overlaps removed; browser-exe window rows cancelled against
/// same-device web events). afk rows never contribute, so a "total" goal equals
/// the summary's tracked ms. §20.1 S14: custom-bucket rows count as ACTIVE too
/// (consistent with every other consumer — only afk is excluded). §20.1 S12:
/// the goal `schedule` filters pieces by their start instant (local weekday +
/// hour windows).
fn goal_current_ms(
    rows: &[crate::db::EventRow],
    rules: &[CategoryRule],
    book: &crate::api::analytics::IdleBook,
    web_by_device: &HashMap<String, Vec<(i64, i64)>>,
    g: &crate::db::GoalRow,
    offset_ms: i64,
) -> i64 {
    let mut total = 0i64;
    for row in rows {
        if row.bucket_id == BUCKET_AFK {
            continue; // afk idle / not-idle rows never count toward goals
        }
        // Media-tab web rows are excluded (the media bucket carries playback
        // exactly once — keeps a "total" goal equal to the summary's tracked_ms).
        if crate::api::analytics::is_web_media_row(row) {
            continue;
        }
        for (s, e) in crate::api::analytics::effective_intervals(row, book, web_by_device) {
            if !schedule_ok(g.schedule.as_deref(), s, offset_ms) {
                continue; // piece outside the goal's schedule window
            }
            let dur = e - s;
            match g.target_kind.as_str() {
                "total" => total += dur,
                "category" => {
                    let ref_name = g.target_ref.as_deref().unwrap_or("");
                    // target_ref may be a category name (or numeric id).
                    let matched = categorize(rules, &row.data).is_some_and(|r| {
                        r.name.eq_ignore_ascii_case(ref_name) || r.id.to_string() == ref_name
                    });
                    if matched {
                        total += dur;
                    }
                }
                "app" => {
                    let app = row.data.get("app").and_then(Value::as_str).unwrap_or("");
                    if app.eq_ignore_ascii_case(g.target_ref.as_deref().unwrap_or("")) && row.bucket_id == BUCKET_WINDOW {
                        total += dur;
                    }
                }
                "site" => {
                    let site = row.data.get("site").and_then(Value::as_str).unwrap_or("");
                    let domain = row.data.get("domain").and_then(Value::as_str).unwrap_or("");
                    let want = g.target_ref.as_deref().unwrap_or("");
                    // Query-time normalization: a site goal named "YouTube"
                    // must also count rows whose stored label is odd ("You
                    // Tube") but whose domain maps to YouTube — matching what
                    // the by_site/current labels display.
                    let normalized = known_site(domain).is_some_and(|s| s.eq_ignore_ascii_case(want));
                    if row.bucket_id == BUCKET_WEB && (normalized || site.eq_ignore_ascii_case(want) || domain.eq_ignore_ascii_case(want)) {
                        total += dur;
                    }
                }
                _ => {}
            }
        }
    }
    total
}

// ---------------------------------------------------------------------------
// Devices — per-device tracking toggle
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct DeviceEnabledIn {
    pub enabled: bool,
}

/// PUT /api/v2/devices/:id/enabled — `{enabled: bool}`. Disabled devices are
/// ignored at ingest (response carries `device_disabled:true`) and their rows
/// are excluded from summaries/analytics; the device row itself is kept.
pub async fn set_device_enabled(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<String>,
    req: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    let body: DeviceEnabledIn = read_json(req).await?;
    let id = id.trim();
    if id.is_empty() {
        return Err(AppError::bad_request("device id must not be empty"));
    }
    let existed = state.db.set_device_enabled(principal.user_id, id, body.enabled).await?;
    if !existed {
        return Err(AppError::not_found("device not found"));
    }
    Ok(Json(json!({ "id": id, "enabled": body.enabled })))
}

// ---------------------------------------------------------------------------
// Pause (§5.6 — honored by ingest §5.4)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct PauseIn {
    pub paused: bool,
    #[serde(default)]
    pub until_ms: Option<i64>,
}

fn pause_state_json(paused: bool, until_ms: i64) -> Value {
    json!({
        "paused": paused,
        "until_ms": if paused && until_ms > 0 { json!(until_ms) } else { Value::Null },
    })
}

/// GET /api/v2/pause — effective pause state (expiry-aware).
pub async fn get_pause(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, AppError> {
    let settings = state.db.get_settings(principal.user_id)?;
    let now = timeutil::now_ms();
    Ok(Json(pause_state_json(settings.is_paused_at(now), settings.pause_until_ms)))
}

/// PUT /api/v2/pause — `{paused: bool, until_ms?}`. `until_ms` omitted/0 =
/// paused indefinitely; a past timestamp is rejected.
pub async fn put_pause(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    let body: PauseIn = read_json(req).await?;
    let now = timeutil::now_ms();

    let mut until = 0i64;
    if body.paused {
        until = body.until_ms.unwrap_or(0);
        if until != 0 && until <= now {
            return Err(AppError::bad_request("until_ms must be in the future (or omitted for an indefinite pause)"));
        }
    }

    state.db
        .upsert_settings(
            principal.user_id,
            vec![
                ("paused".to_string(), body.paused.to_string()),
                ("pause_until_ms".to_string(), until.to_string()),
            ],
            None,
        )
        .await
        ?;

    Ok(Json(pause_state_json(body.paused, until)))
}

// ---------------------------------------------------------------------------
// Settings (§5.6)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct SettingsIn {
    #[serde(default)]
    pub retention_days: Option<i64>,
    #[serde(default)]
    pub idle_threshold_secs: Option<i64>,
    #[serde(default)]
    pub day_start_hour: Option<u32>,
    // NOTE: `timezone_offset_min` is deliberately NOT a typed field here —
    // serde's Option<T> collapses JSON null and "absent" into the same None.
    // put_settings inspects the raw body map instead so the three cases stay
    // distinguishable: absent = leave unchanged, null = clear (back to
    // single-device/server-local fallback), number = set (-720..=840).
}

fn settings_json(s: &crate::db::UserSettings) -> Value {
    json!({
        "retention_days": s.retention_days,
        "idle_threshold_secs": s.idle_threshold_secs,
        "day_start_hour": s.day_start_hour,
        "timezone_offset_min": s.tz_offset_min,
    })
}

/// GET /api/v2/settings
pub async fn get_settings(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
) -> Result<Json<Value>, AppError> {
    let s = state.db.get_settings(principal.user_id)?;
    Ok(Json(settings_json(&s)))
}

/// PUT /api/v2/settings — partial update with range validation. The raw body is
/// inspected as JSON so `timezone_offset_min` can distinguish absent (leave
/// unchanged) from null (clear) — serde's Option<T> would collapse both.
pub async fn put_settings(
    State(state): State<AppState>,
    Extension(principal): Extension<Principal>,
    req: axum::extract::Request,
) -> Result<Json<Value>, AppError> {
    let raw: Value = read_json(req).await?;
    let body: SettingsIn = serde_json::from_value(raw.clone())
        .map_err(|e| AppError::bad_request(format!("invalid settings body: {e}")))?;

    if let Some(d) = body.retention_days {
        if !(1..=3650).contains(&d) {
            return Err(AppError::bad_request("retention_days must be between 1 and 3650"));
        }
    }
    if let Some(s) = body.idle_threshold_secs {
        if !(60..=600).contains(&s) {
            return Err(AppError::bad_request("idle_threshold_secs must be between 60 and 600"));
        }
    }
    if let Some(h) = body.day_start_hour {
        if h > 23 {
            return Err(AppError::bad_request("day_start_hour must be between 0 and 23"));
        }
    }

    let mut pairs = Vec::new();
    if let Some(s) = body.idle_threshold_secs {
        pairs.push(("idle_threshold_secs".to_string(), s.to_string()));
    }
    if let Some(h) = body.day_start_hour {
        pairs.push(("day_start_hour".to_string(), h.to_string()));
    }
    match raw.get("timezone_offset_min") {
        // null → clear (stored empty; get_settings reads it back as None).
        Some(Value::Null) => pairs.push(("timezone_offset_min".to_string(), String::new())),
        Some(v) => {
            let m = v
                .as_i64()
                .ok_or_else(|| AppError::bad_request("timezone_offset_min must be an integer (minutes) or null"))?;
            if !(-720..=840).contains(&m) {
                return Err(AppError::bad_request("timezone_offset_min must be between -720 and 840"));
            }
            pairs.push(("timezone_offset_min".to_string(), m.to_string()));
        }
        None => {} // absent → leave unchanged
    }

    state.db.upsert_settings(principal.user_id, pairs, body.retention_days).await?;

    let s = state.db.get_settings(principal.user_id)?;
    Ok(Json(settings_json(&s)))
}
