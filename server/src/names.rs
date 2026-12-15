//! Friendly-name mapping + browser-event enrichment (ported from v1 `names.rs`).
//! The server enriches web events at ingest (§5.4): domain/site derived from the
//! URL when missing. Enrichment is deterministic so heartbeat-merge equality
//! stays stable.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::{Map, Value};

fn domain_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        HashMap::from([
            ("github.com", "GitHub"),
            ("gitlab.com", "GitLab"),
            ("youtube.com", "YouTube"),
            ("google.com", "Google"),
            ("wikipedia.org", "Wikipedia"),
            ("reddit.com", "Reddit"),
            ("stackoverflow.com", "Stack Overflow"),
            ("stackexchange.com", "Stack Exchange"),
            ("x.com", "X"),
            ("twitter.com", "X"),
            ("linkedin.com", "LinkedIn"),
            ("amazon.com", "Amazon"),
            ("netflix.com", "Netflix"),
            ("facebook.com", "Facebook"),
            ("instagram.com", "Instagram"),
            ("chatgpt.com", "ChatGPT"),
            ("claude.ai", "Claude"),
            ("npmjs.com", "npm"),
            ("crates.io", "crates.io"),
            ("docs.rs", "docs.rs"),
            ("microsoft.com", "Microsoft"),
            ("localhost", "Localhost"),
        ])
    })
}

/// Site brand name for a domain (e.g. `github.com` → `GitHub`). Falls back to
/// the first domain label with its first letter capitalized.
pub fn site_from_domain(domain: &str) -> String {
    let d = domain.trim().to_ascii_lowercase();
    if let Some(site) = domain_map().get(d.as_str()) {
        return (*site).to_string();
    }
    let first_label = d.split('.').next().unwrap_or("");
    title_case_fallback(first_label)
}

/// Extract a lowercase host from a URL: strips scheme, userinfo, port and a
/// leading `www.`. Returns None when nothing usable is found.
pub fn domain_from_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    // Skip the scheme if present.
    let rest = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    // Cut at the first path/query/fragment delimiter.
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    if host_port.is_empty() {
        return None;
    }
    // Strip userinfo (last '@' before any port).
    let after_at = match host_port.rfind('@') {
        Some(i) => &host_port[i + 1..],
        None => host_port,
    };
    // Strip the port (only when what follows is all digits).
    let host = match after_at.find(':') {
        Some(i) if !after_at[i + 1..].is_empty() && after_at[i + 1..].chars().all(|c| c.is_ascii_digit()) => {
            &after_at[..i]
        }
        _ => after_at,
    };
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host).to_string();
    if host.is_empty() || !host.contains('.') {
        // Keep bare hosts like `localhost` usable.
        if host == "localhost" {
            return Some(host);
        }
        return None;
    }
    Some(host)
}

/// The path portion of a URL (after the host, before `?`/`#`), or None when the
/// URL has no path. Used by the category rule engine's `url_path` field.
pub fn url_path_from_url(url: &str) -> Option<String> {
    let url = url.trim();
    let rest = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    // Skip scheme://host — find the first '/' after the host portion.
    let slash = rest.find('/')?;
    let path = &rest[slash..];
    let path = path.split(['?', '#']).next().unwrap_or(path);
    if path.is_empty() || path == "/" {
        return None;
    }
    Some(path.to_ascii_lowercase())
}

/// Path portion with ORIGINAL case preserved (detail labels keep e.g. a
/// subreddit's casing as typed in the URL). None when there is no path.
fn url_path_raw(url: &str) -> Option<&str> {
    let url = url.trim();
    let rest = match url.find("://") {
        Some(i) => &url[i + 3..],
        None => url,
    };
    let slash = rest.find('/')?;
    let path = &rest[slash..];
    let path = path.split(['?', '#']).next().unwrap_or(path);
    if path.is_empty() || path == "/" {
        return None;
    }
    Some(path)
}

/// First non-empty path segment of a URL (original case), or None.
fn first_path_segment(url: &str) -> Option<String> {
    let path = url_path_raw(url)?;
    path.split('/').find(|s| !s.is_empty()).map(|s| s.to_string())
}

/// Second non-empty path segment of a URL (original case), or None.
fn second_path_segment(url: &str) -> Option<String> {
    let path = url_path_raw(url)?;
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    segs.next()?;
    segs.next().map(|s| s.to_string())
}

/// X/Twitter path segments that are site pages, never account handles.
const X_RESERVED: &[&str] = &[
    "home", "explore", "notifications", "messages", "search", "settings", "i",
    "intent", "share", "compose", "hashrules", "privacy", "login", "signup",
    "account", "verified",
];

/// Twitch path segments that are site pages, never channel names.
const TWITCH_RESERVED: &[&str] = &[
    "directory", "search", "settings", "jobs", "downloads", "messages", "inbox",
    "friends", "leaderboard", "wallet", "drops", "friendfees",
];

/// Known-site DETAIL extraction from a URL path (website detail, §5 enrichment):
/// - `youtube.com/@handle` or `/channel/UC…` (also `/c/`, `/user/`) → ("channel", handle/id);
///   `/watch…` stays site-only (None).
/// - `reddit.com/r/<sub>` → ("subreddit", sub).
/// - `x.com` / `twitter.com` `/@user` or `/user` → ("account", handle).
/// - `twitch.tv/<channel>` → ("channel", channel).
/// Case is preserved as it appears in the URL (deterministic per URL, so
/// heartbeat-merge equality stays stable). Unknown sites/paths → None.
pub fn detail_from_url(domain: &str, url: &str) -> Option<(&'static str, String)> {
    let d = domain.trim().to_ascii_lowercase();
    match d.as_str() {
        "youtube.com" => {
            let first = first_path_segment(url)?;
            if let Some(handle) = first.strip_prefix('@') {
                if !handle.is_empty() {
                    return Some(("channel", handle.to_string()));
                }
                return None;
            }
            match first.as_str() {
                "channel" | "c" | "user" => second_path_segment(url).map(|id| ("channel", id)),
                _ => None, // /watch, /shorts, /results, … stay site-only
            }
        }
        "reddit.com" => {
            let first = first_path_segment(url)?;
            if first.eq_ignore_ascii_case("r") {
                return second_path_segment(url).map(|sub| ("subreddit", sub));
            }
            None
        }
        "x.com" | "twitter.com" => {
            let first = first_path_segment(url)?;
            let handle = first.strip_prefix('@').unwrap_or(&first);
            if handle.is_empty() || X_RESERVED.contains(&handle.to_ascii_lowercase().as_str()) {
                return None;
            }
            Some(("account", handle.to_string()))
        }
        "twitch.tv" => {
            let first = first_path_segment(url)?;
            if TWITCH_RESERVED.contains(&first.to_ascii_lowercase().as_str()) {
                return None;
            }
            Some(("channel", first))
        }
        _ => None,
    }
}

/// Exes treated as BROWSERS for the server-side cancel-out (mirrors the agent's
/// `BROWSER_EXES`): a browser-app window row overlapping its own device's web
/// events is cancelled at QUERY time so browser time isn't double-counted as
/// both an app row and website rows — including historical data ingested before
/// the agent-side suppression landed (plan §18 parity).
const BROWSER_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "librewolf.exe",
    "opera.exe",
    "brave.exe",
    "zen.exe", // Zen browser (Gecko-based, §16.7)
];

/// Friendly app names treated as browsers when a window row has no exe.
const BROWSER_APP_NAMES: &[&str] = &[
    "chrome", "microsoft edge", "edge", "firefox", "librewolf", "opera", "brave", "zen", "zen browser",
];

/// True when the exe basename (any path) is one of the known browsers.
pub fn is_browser_exe(exe: &str) -> bool {
    let base = exe.rsplit(['/', '\\']).next().unwrap_or(exe).to_ascii_lowercase();
    BROWSER_EXES.contains(&base.as_str())
}

/// True when a window event represents a browser: the exe basename when present,
/// else the friendly app name (case-insensitive). Drives cancel-out clipping.
pub fn is_browser_app(app: &str, exe: &str) -> bool {
    let e = exe.trim();
    if !e.is_empty() {
        return is_browser_exe(e);
    }
    BROWSER_APP_NAMES.contains(&app.trim().to_ascii_lowercase().as_str())
}

fn title_case_fallback(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Add `domain`/`site` (and known-site `detail`/`detail_kind`) to a web event's
/// data when a `url` is present and the fields are missing. Mutates in place;
/// deterministic output keeps heartbeat merge equality stable (serde_json maps
/// serialize with sorted keys). `data.browser` (shipped by the extension, e.g.
/// "Librewolf"/"Firefox"/"Opera"/"Zen") is passed through untouched — it is
/// stored as-is and drives the per-browser totals + filter.
pub fn enrich_web_event(data: &mut Map<String, Value>) {
    let url = match data.get("url").and_then(Value::as_str) {
        Some(u) => u.to_string(),
        None => return,
    };
    if !data.contains_key("domain") {
        if let Some(domain) = domain_from_url(&url) {
            data.insert("domain".into(), Value::String(domain));
        }
    }
    if !data.contains_key("site") {
        let domain = data.get("domain").and_then(Value::as_str).unwrap_or("").to_string();
        if !domain.is_empty() {
            data.insert("site".into(), Value::String(site_from_domain(&domain)));
        }
    }
    // Website detail: channel / subreddit / account for known sites (§5 enrichment).
    if !data.contains_key("detail") {
        let domain = data.get("domain").and_then(Value::as_str).unwrap_or("");
        if let Some((kind, detail)) = detail_from_url(domain, &url) {
            data.insert("detail".into(), Value::String(detail));
            data.insert("detail_kind".into(), Value::String(kind.to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domain_map_hits() {
        assert_eq!(site_from_domain("github.com"), "GitHub");
        assert_eq!(site_from_domain("GITHUB.COM"), "GitHub");
        assert_eq!(site_from_domain("x.com"), "X");
        assert_eq!(site_from_domain("stackoverflow.com"), "Stack Overflow");
    }

    #[test]
    fn domain_fallback_capitalizes_first_label() {
        assert_eq!(site_from_domain("someblog.io"), "Someblog");
    }

    #[test]
    fn url_host_extraction() {
        assert_eq!(domain_from_url("https://github.com/org/repo").as_deref(), Some("github.com"));
        assert_eq!(domain_from_url("http://WWW.Example.COM:8080/path?q=1").as_deref(), Some("example.com"));
        assert_eq!(domain_from_url("https://user@sub.domain.co.uk/x").as_deref(), Some("sub.domain.co.uk"));
        assert_eq!(domain_from_url("not a url at all").is_none(), true);
        assert_eq!(domain_from_url("").is_none(), true);
    }

    #[test]
    fn url_path_extraction() {
        assert_eq!(url_path_from_url("https://github.com/aaryan-d/time-keep-").as_deref(), Some("/aaryan-d/time-keep-"));
        assert_eq!(url_path_from_url("https://example.com/search?q=rust").as_deref(), Some("/search"));
        assert_eq!(url_path_from_url("https://example.com/").is_none(), true);
        assert_eq!(url_path_from_url("https://example.com").is_none(), true);
    }

    #[test]
    fn enrichment_adds_domain_and_site() {
        let mut data = Map::new();
        data.insert("url".into(), Value::String("https://github.com/aaryan-d/time-keep-".into()));
        enrich_web_event(&mut data);
        assert_eq!(data["domain"].as_str(), Some("github.com"));
        assert_eq!(data["site"].as_str(), Some("GitHub"));
    }

    #[test]
    fn enrichment_respects_existing_fields() {
        let mut data = Map::new();
        data.insert("url".into(), Value::String("https://github.com/x".into()));
        data.insert("domain".into(), Value::String("custom.local".into()));
        enrich_web_event(&mut data);
        assert_eq!(data["domain"].as_str(), Some("custom.local"));
        assert_eq!(data["site"].as_str(), Some("Custom"));
    }

    #[test]
    fn enrichment_without_url_is_noop() {
        let mut data = Map::new();
        data.insert("status".into(), Value::String("idle".into()));
        enrich_web_event(&mut data);
        assert_eq!(data.len(), 1);
    }

    #[test]
    fn enrichment_serialization_is_deterministic() {
        // Merge equality depends on stable serialization (sorted keys).
        let mut a = Map::new();
        a.insert("title".into(), Value::String("t".into()));
        a.insert("url".into(), Value::String("https://github.com/x".into()));
        let mut b = Map::new();
        b.insert("url".into(), Value::String("https://github.com/x".into()));
        b.insert("title".into(), Value::String("t".into()));
        enrich_web_event(&mut a);
        enrich_web_event(&mut b);
        assert_eq!(Value::Object(a).to_string(), Value::Object(b).to_string());
    }

    #[test]
    fn detail_youtube_channel_handle() {
        let d = detail_from_url("youtube.com", "https://youtube.com/@LTT");
        assert_eq!(d, Some(("channel", "LTT".to_string())));
        // Sub-pages of a handle still resolve to the channel.
        let d = detail_from_url("youtube.com", "https://www.youtube.com/@LTT/videos?app=desktop");
        assert_eq!(d, Some(("channel", "LTT".to_string())));
    }

    #[test]
    fn detail_youtube_channel_id_and_vanity() {
        let d = detail_from_url("youtube.com", "https://youtube.com/channel/UCX6OQ3DkcsbYNE6H8uQVMa");
        assert_eq!(d, Some(("channel", "UCX6OQ3DkcsbYNE6H8uQVMa".to_string())));
        let d = detail_from_url("youtube.com", "https://youtube.com/c/LinusTechTips");
        assert_eq!(d, Some(("channel", "LinusTechTips".to_string())));
    }

    #[test]
    fn detail_youtube_watch_stays_site_only() {
        assert_eq!(detail_from_url("youtube.com", "https://youtube.com/watch?v=abc").is_none(), true);
        assert_eq!(detail_from_url("youtube.com", "https://youtube.com/").is_none(), true);
        assert_eq!(detail_from_url("youtube.com", "https://youtube.com/feed/subscriptions").is_none(), true);
    }

    #[test]
    fn detail_reddit_subreddit() {
        let d = detail_from_url("reddit.com", "https://reddit.com/r/rust");
        assert_eq!(d, Some(("subreddit", "rust".to_string())));
        // Post pages + query strings still resolve to the subreddit.
        let d = detail_from_url("reddit.com", "https://reddit.com/r/rust/comments/xyz/?sort=top");
        assert_eq!(d, Some(("subreddit", "rust".to_string())));
    }

    #[test]
    fn detail_x_account() {
        // Canonical X URLs carry no '@' in the path; tolerate both forms.
        let d = detail_from_url("x.com", "https://x.com/santoshi");
        assert_eq!(d, Some(("account", "santoshi".to_string())));
        let d = detail_from_url("twitter.com", "https://twitter.com/@santoshi/status/123");
        assert_eq!(d, Some(("account", "santoshi".to_string())));
        // Site pages are never accounts.
        assert_eq!(detail_from_url("x.com", "https://x.com/home").is_none(), true);
        assert_eq!(detail_from_url("x.com", "https://x.com/search?q=rust").is_none(), true);
        assert_eq!(detail_from_url("x.com", "https://x.com/").is_none(), true);
    }

    #[test]
    fn detail_twitch_channel() {
        let d = detail_from_url("twitch.tv", "https://twitch.tv/shroud");
        assert_eq!(d, Some(("channel", "shroud".to_string())));
        assert_eq!(detail_from_url("twitch.tv", "https://twitch.tv/directory").is_none(), true);
        assert_eq!(detail_from_url("twitch.tv", "https://twitch.tv/").is_none(), true);
    }

    #[test]
    fn detail_unknown_sites_have_no_detail() {
        assert_eq!(detail_from_url("github.com", "https://github.com/aaryan-d/time-keep-").is_none(), true);
        assert_eq!(detail_from_url("wikipedia.org", "https://en.wikipedia.org/wiki/Rust").is_none(), true);
    }

    #[test]
    fn enrichment_adds_detail_for_known_sites() {
        let mut data = Map::new();
        data.insert("url".into(), Value::String("https://youtube.com/@LTT".into()));
        enrich_web_event(&mut data);
        assert_eq!(data["site"].as_str(), Some("YouTube"));
        assert_eq!(data["detail"].as_str(), Some("LTT"));
        assert_eq!(data["detail_kind"].as_str(), Some("channel"));

        let mut data = Map::new();
        data.insert("url".into(), Value::String("https://reddit.com/r/rust".into()));
        enrich_web_event(&mut data);
        assert_eq!(data["site"].as_str(), Some("Reddit"));
        assert_eq!(data["detail"].as_str(), Some("rust"));
        assert_eq!(data["detail_kind"].as_str(), Some("subreddit"));

        // /watch stays site-only: no detail keys.
        let mut data = Map::new();
        data.insert("url".into(), Value::String("https://youtube.com/watch?v=abc".into()));
        enrich_web_event(&mut data);
        assert!(data.get("detail").is_none());
        assert!(data.get("detail_kind").is_none());
    }

    #[test]
    fn enrichment_respects_existing_detail() {
        let mut data = Map::new();
        data.insert("url".into(), Value::String("https://youtube.com/@LTT".into()));
        data.insert("detail".into(), Value::String("custom".into()));
        enrich_web_event(&mut data);
        assert_eq!(data["detail"].as_str(), Some("custom"));
        assert!(data.get("detail_kind").is_none());
    }

    #[test]
    fn browser_exe_detection() {
        assert!(is_browser_exe("chrome.exe"));
        assert!(is_browser_exe(r"C:\Program Files\Mozilla Firefox\firefox.exe"));
        assert!(is_browser_exe("LIBREWOLF.EXE"));
        assert!(is_browser_exe("zen.exe"));
        assert!(!is_browser_exe("code.exe"));
        assert!(!is_browser_exe("chrome_proxy.exe"));
        // App-name fallback when no exe is present.
        assert!(is_browser_app("Librewolf", ""));
        assert!(is_browser_app("Microsoft Edge", ""));
        assert!(!is_browser_app("Visual Studio Code", ""));
        // Exe wins when present (app name alone can't flip a non-browser exe).
        assert!(!is_browser_app("Chrome", "code.exe"));
    }
}