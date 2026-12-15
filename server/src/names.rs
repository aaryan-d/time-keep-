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

fn title_case_fallback(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Add `domain`/`site` to a web event's data when a `url` is present and the
/// fields are missing. Mutates in place; deterministic output keeps heartbeat
/// merge equality stable (serde_json maps serialize with sorted keys).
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
}