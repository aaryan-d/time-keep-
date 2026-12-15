//! Category rule engine (plan §4/§5.6, research P1.1).
//!
//! Rules are user-defined: `match_field` (app|exe|title|domain|url_path) ×
//! `match_type` (exact|contains|regex), ordered by `priority` (lower number =
//! checked first; first match wins). Applied at QUERY time, so they are
//! retroactive for free. Exact/contains matching is case-insensitive; regex is
//! case-sensitive unless the pattern uses `(?i)`.

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::error::AppError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchField {
    App,
    Exe,
    Title,
    Domain,
    UrlPath,
}

impl MatchField {
    pub fn as_str(&self) -> &'static str {
        match self {
            MatchField::App => "app",
            MatchField::Exe => "exe",
            MatchField::Title => "title",
            MatchField::Domain => "domain",
            MatchField::UrlPath => "url_path",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "app" => Some(MatchField::App),
            "exe" => Some(MatchField::Exe),
            "title" => Some(MatchField::Title),
            "domain" => Some(MatchField::Domain),
            "url_path" => Some(MatchField::UrlPath),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchType {
    Exact,
    Contains,
    Regex,
}

impl MatchType {
    pub fn as_str(&self) -> &'static str {
        match self {
            MatchType::Exact => "exact",
            MatchType::Contains => "contains",
            MatchType::Regex => "regex",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "exact" => Some(MatchType::Exact),
            "contains" => Some(MatchType::Contains),
            "regex" => Some(MatchType::Regex),
            _ => None,
        }
    }
}

/// Productivity hint used by weekly insights (distraction time). Optional;
/// `None` = neutral. Small addition beyond §4 so `distraction_ms` has a source.
pub const PRODUCTIVITY_VALUES: &[&str] = &["focus", "neutral", "distracting"];

/// A compiled category rule (DB row + precompiled regex).
#[derive(Debug, Clone)]
pub struct CategoryRule {
    pub id: i64,
    pub name: String,
    pub color: String,
    pub priority: i64,
    pub match_field: MatchField,
    pub match_type: MatchType,
    pub pattern: String,
    pub productivity: Option<String>,
    regex: Option<Regex>,
}

impl CategoryRule {
    /// Build + validate a rule. Invalid regex or unknown field/type → 400.
    pub fn new(
        id: i64,
        name: &str,
        color: &str,
        priority: i64,
        match_field: MatchField,
        match_type: MatchType,
        pattern: &str,
        productivity: Option<String>,
    ) -> Result<Self, AppError> {
        if name.trim().is_empty() {
            return Err(AppError::bad_request("category name must not be empty"));
        }
        if pattern.is_empty() {
            return Err(AppError::bad_request("category pattern must not be empty"));
        }
        let regex = match match_type {
            MatchType::Regex => Some(
                Regex::new(pattern)
                    .map_err(|e| AppError::bad_request(format!("invalid regex '{pattern}': {e}")))?,
            ),
            _ => None,
        };
        if let Some(p) = &productivity {
            if !PRODUCTIVITY_VALUES.contains(&p.as_str()) {
                return Err(AppError::bad_request(format!(
                    "productivity must be one of {}",
                    PRODUCTIVITY_VALUES.join(", ")
                )));
            }
        }
        Ok(Self {
            id,
            name: name.trim().to_string(),
            color: if color.trim().is_empty() { "#8b5cf6".to_string() } else { color.trim().to_string() },
            priority,
            match_field,
            match_type,
            pattern: pattern.to_string(),
            productivity,
            regex,
        })
    }

    /// The event-data field this rule matches against (url_path is derived).
    fn field_value<'a>(&self, data: &'a Value) -> Option<std::borrow::Cow<'a, str>> {
        match self.match_field {
            MatchField::App => data.get("app").and_then(Value::as_str).map(std::borrow::Cow::Borrowed),
            MatchField::Exe => data.get("exe").and_then(Value::as_str).map(std::borrow::Cow::Borrowed),
            MatchField::Title => data.get("title").and_then(Value::as_str).map(std::borrow::Cow::Borrowed),
            MatchField::Domain => data.get("domain").and_then(Value::as_str).map(std::borrow::Cow::Borrowed),
            MatchField::UrlPath => {
                let url = data.get("url").and_then(Value::as_str)?;
                crate::names::url_path_from_url(url).map(std::borrow::Cow::Owned)
            }
        }
    }

    pub fn matches(&self, data: &Value) -> bool {
        let value = match self.field_value(data) {
            Some(v) => v,
            None => return false,
        };
        match self.match_type {
            MatchType::Exact => value.eq_ignore_ascii_case(&self.pattern),
            MatchType::Contains => value.to_lowercase().contains(&self.pattern.to_lowercase()),
            MatchType::Regex => self.regex.as_ref().is_some_and(|r| r.is_match(&value)),
        }
    }
}

/// First matching rule in priority order (rules must be pre-sorted by
/// priority ASC, then id ASC). Returns None when uncategorized.
pub fn categorize<'a>(rules: &'a [CategoryRule], data: &Value) -> Option<&'a CategoryRule> {
    rules.iter().find(|r| r.matches(data))
}

/// Muted gray for idle blocks (colorful-dark theme: idle stays muted).
pub const IDLE_COLOR: &str = "#52525b";
/// Neutral gray for uncategorized activity.
pub const UNCATEGORIZED_COLOR: &str = "#71717a";

/// Deterministic vivid hue per name (hash → curated palette) — the UI color
/// system's server-side source (plan §7).
const PALETTE: &[&str] = &[
    "#f43f5e", "#fb923c", "#facc15", "#a3e635", "#4ade80", "#2dd4bf", "#22d3ee",
    "#38bdf8", "#60a5fa", "#818cf8", "#a78bfa", "#c084fc", "#e879f9", "#f472b6",
    "#fb7185", "#f97316",
];

pub fn hue_color(name: &str) -> String {
    // FNV-1a 64-bit — stable across processes/versions.
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in name.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    PALETTE[(hash as usize) % PALETTE.len()].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(field: MatchField, mtype: MatchType, pattern: &str) -> CategoryRule {
        CategoryRule::new(1, "Test", "#ffffff", 0, field, mtype, pattern, None).unwrap()
    }

    #[test]
    fn exact_is_case_insensitive() {
        let r = rule(MatchField::App, MatchType::Exact, "chrome");
        assert!(r.matches(&json!({"app": "Chrome"})));
        assert!(r.matches(&json!({"app": "chrome.exe"})) == false); // exact != contains
        assert!(!r.matches(&json!({"app": "Firefox"})));
    }

    #[test]
    fn contains_matches_substring() {
        let r = rule(MatchField::Title, MatchType::Contains, "rust");
        assert!(r.matches(&json!({"title": "The Rust Programming Language"})));
        assert!(r.matches(&json!({"title": "main.rs - rust analyzer"}))); // case-insensitive
        assert!(!r.matches(&json!({"title": "Python"})));
    }

    #[test]
    fn regex_respects_case_and_anchors() {
        let r = rule(MatchField::Domain, MatchType::Regex, r"^github\.com$");
        assert!(r.matches(&json!({"domain": "github.com"})));
        assert!(!r.matches(&json!({"domain": "api.github.com"})));
        assert!(!r.matches(&json!({"domain": "GitHub.com"}))); // case-sensitive by default
    }

    #[test]
    fn exe_and_url_path_fields() {
        let r = rule(MatchField::Exe, MatchType::Contains, "chrome");
        assert!(r.matches(&json!({"exe": r"C:\Program Files\Google\Chrome\Application\chrome.exe"})));
        let p = rule(MatchField::UrlPath, MatchType::Contains, "/time-keep-");
        assert!(p.matches(&json!({"url": "https://github.com/aaryan-d/time-keep-"})));
        assert!(!p.matches(&json!({"url": "https://github.com/other/repo"})));
    }

    #[test]
    fn missing_field_never_matches() {
        let r = rule(MatchField::Domain, MatchType::Exact, "example.com");
        assert!(!r.matches(&json!({"app": "Chrome"}))); // no domain field → no match
    }

    #[test]
    fn priority_order_first_match_wins() {
        let work = CategoryRule::new(1, "Work", "#22d3ee", 1, MatchField::Domain, MatchType::Exact, "github.com", None).unwrap();
        let social = CategoryRule::new(2, "Social", "#f472b6", 5, MatchField::Domain, MatchType::Contains, "github", None).unwrap();
        let rules = vec![work.clone(), social.clone()]; // sorted by priority ASC
        let cat = categorize(&rules, &json!({"domain": "github.com"}));
        assert_eq!(cat.map(|c| c.name.as_str()), Some("Work"));
    }

    #[test]
    fn invalid_regex_is_rejected() {
        let bad = CategoryRule::new(1, "X", "#fff", 0, MatchField::Domain, MatchType::Regex, "([", None);
        assert!(bad.is_err());
    }

    #[test]
    fn hue_color_is_deterministic_and_in_palette() {
        assert_eq!(hue_color("GitHub"), hue_color("GitHub"));
        assert!(PALETTE.contains(&hue_color("GitHub").as_str()));
        assert_ne!(hue_color("GitHub"), hue_color("YouTube")); // not guaranteed but holds for this pair
    }
}