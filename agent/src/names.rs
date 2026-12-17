//! Friendly-name mapping: exe basename → app name, domain → site brand.
//! Both maps are case-insensitive (keys stored lowercase). Ported from v1.

use std::collections::HashMap;
use std::sync::OnceLock;

use serde_json::Value;

fn exe_map() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        HashMap::from([
            ("chrome.exe", "Chrome"),
            ("msedge.exe", "Microsoft Edge"),
            ("firefox.exe", "Firefox"),
            ("librewolf.exe", "Librewolf"),
            ("opera.exe", "Opera"),
            ("brave.exe", "Brave"),
            ("explorer.exe", "Explorer"),
            ("code.exe", "Visual Studio Code"),
            ("windowsterminal.exe", "Windows Terminal"),
            ("wt.exe", "Windows Terminal"),
            ("powershell.exe", "PowerShell"),
            ("pwsh.exe", "PowerShell"),
            ("cmd.exe", "Command Prompt"),
            ("photoshop.exe", "Adobe Photoshop"),
            ("winword.exe", "Word"),
            ("excel.exe", "Excel"),
            ("powerpnt.exe", "PowerPoint"),
            ("outlook.exe", "Outlook"),
            ("notepad.exe", "Notepad"),
            ("spotify.exe", "Spotify"),
            ("discord.exe", "Discord"),
            ("slack.exe", "Slack"),
            ("steam.exe", "Steam"),
            ("obs64.exe", "OBS"),
            ("obs32.exe", "OBS"),
            ("blender.exe", "Blender"),
            ("idea64.exe", "IntelliJ IDEA"),
            ("pycharm64.exe", "PyCharm"),
            ("devenv.exe", "Visual Studio"),
            ("acrord32.exe", "Adobe Acrobat"),
            ("chromeproxy.exe", "Chrome"),
            ("taskmgr.exe", "Task Manager"),
        ])
    })
}

/// Exes treated as BROWSERS for the window-watcher cancel-out (§18): foreground
/// time in these apps is NEVER tracked as a window app row — unconditionally,
/// it belongs solely to the extension's website entries (`watchers/window.rs`).
/// Case-insensitive basename match.
const BROWSER_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "librewolf.exe",
    "opera.exe",
    "brave.exe",
    "zen.exe", // Zen browser (Gecko-based, §16.7)
];

/// True when the exe basename is one of the known browsers.
pub fn is_browser_exe(exe: &str) -> bool {
    let base = exe_rsplit_basename(exe).to_ascii_lowercase();
    BROWSER_EXES.contains(&base.as_str())
}

/// Windows shell / system hosts that are NEVER real user activity (§21.1).
/// These hosts (Start menu, search, text input, console, lock/logon screens)
/// sit in the foreground at boot, lock, and Start-menu/Search usage — tracking
/// them produced bogus multi-hour rows like "StartMenuExperienceHost 9h".
/// The window watcher treats a foreground in one of these as NON-activity:
/// it closes any open segment and emits NOTHING (same cancel-out as browsers).
/// Case-insensitive basename match.
const SHELL_SYSTEM_EXES: &[&str] = &[
    "startmenuexperiencehost.exe", // Win10/11 Start menu + taskbar experience
    "shellexperiencehost.exe",     // shell flyouts / notifications
    "searchhost.exe",              // Win11 search host
    "startmenuhost.exe",           // Start menu host
    "shellhost.exe",               // shell host
    "runtimebroker.exe",           // UWP runtime broker (foreground during app churn)
    "textinputhost.exe",           // touch keyboard / text input
    "searchprotocolhost.exe",      // search indexer
    "searchfilterhost.exe",         // search indexer
    "conhost.exe",                 // console host (console windows)
    "lockapp.exe",                 // session lock screen (Win10/11)
    "logonui.exe",                 // logon UI (legacy)
];

/// True when the exe basename is a Windows shell/system host → never activity
/// (§21.1). The window watcher cancels these out exactly like browsers: close
/// the open segment, emit no row.
pub fn is_shell_system_exe(exe: &str) -> bool {
    let base = exe_rsplit_basename(exe).to_ascii_lowercase();
    SHELL_SYSTEM_EXES.contains(&base.as_str())
}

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

/// Friendly app name for an exe path or basename. Falls back to the basename
/// without its extension (e.g. `C:\Tools\Foo Bar\foo-bar.exe` → `Foo Bar`).
pub fn app_from_exe(exe: &str) -> String {
    let base = exe_rsplit_basename(exe).to_ascii_lowercase();
    if let Some(name) = exe_map().get(base.as_str()) {
        return (*name).to_string();
    }
    // Strip the extension for the fallback label.
    match base.rfind('.') {
        Some(dot) if dot > 0 => title_case_fallback(&base[..dot]),
        _ => title_case_fallback(&base),
    }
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

/// The mapped brand for a domain ONLY when it is in the domain map — None for
/// unknown domains (callers fall back to the stored site label). Query-time
/// normalization helper: a KNOWN domain always beats whatever odd label was
/// stored on the event ("You Tube", "chatGPT", …), correcting display without
/// a DB backfill. Mirrors server/src/names.rs `known_site`.
pub fn known_site(domain: &str) -> Option<&'static str> {
    let d = domain.trim().to_ascii_lowercase();
    domain_map().get(d.as_str()).copied()
}

/// Display site name for a web event's data: a known-domain brand wins, else
/// the stored `site`, else the `domain` string, else `fallback`. Used by the
/// site-label builders (/current + /summary by_site) so odd stored labels
/// ("You Tube"/"chatGPT") render as the mapped brand while grouping stays per
/// (site, detail). Mirrors server/src/names.rs `display_site`.
pub fn display_site(data: &Value, fallback: &str) -> String {
    let domain = data.get("domain").and_then(Value::as_str).unwrap_or("");
    if let Some(site) = known_site(domain) {
        return site.to_string();
    }
    let site = data.get("site").and_then(Value::as_str).unwrap_or("");
    if !site.is_empty() {
        return site.to_string();
    }
    if !domain.is_empty() {
        return domain.to_string();
    }
    fallback.to_string()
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
        Some(i) if after_at[i + 1..].chars().all(|c| c.is_ascii_digit()) && !after_at[i + 1..].is_empty() => {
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

fn exe_rsplit_basename(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

/// Capitalize the first character, leave the rest as-is (`foo bar` → `Foo bar`).
fn title_case_fallback(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exe_map_hits_are_case_insensitive() {
        assert_eq!(app_from_exe("chrome.exe"), "Chrome");
        assert_eq!(app_from_exe("CHROME.EXE"), "Chrome");
        assert_eq!(app_from_exe(r"C:\Program Files\Google\Chrome\Application\chrome.exe"), "Chrome");
        assert_eq!(app_from_exe("Code.exe"), "Visual Studio Code");
        assert_eq!(app_from_exe("winword.exe"), "Word");
        assert_eq!(app_from_exe("obs64.exe"), "OBS");
    }

    #[test]
    fn exe_map_fallback_strips_extension() {
        assert_eq!(app_from_exe("foobar.exe"), "Foobar");
        assert_eq!(app_from_exe(r"C:\Games\Some Game\somegame.exe"), "Somegame");
        assert_eq!(app_from_exe("noext"), "Noext");
    }

    #[test]
    fn task_manager_maps_to_friendly_name() {
        assert_eq!(app_from_exe("taskmgr.exe"), "Task Manager");
        assert_eq!(app_from_exe("TASKMGR.EXE"), "Task Manager");
        assert_eq!(app_from_exe(r"C:\Windows\System32\TaskMgr.exe"), "Task Manager");
    }

    #[test]
    fn browser_exes_are_recognized_case_insensitively() {
        for exe in ["chrome.exe", "msedge.exe", "firefox.exe", "librewolf.exe", "opera.exe", "brave.exe", "zen.exe"] {
            assert!(is_browser_exe(exe), "{exe} should be a known browser");
        }
        assert!(is_browser_exe("CHROME.EXE"));
        assert!(is_browser_exe(r"C:\Program Files\Mozilla Firefox\firefox.exe"));
        // Non-browsers stay false (taskmgr is a system tool, not a browser).
        assert!(!is_browser_exe("taskmgr.exe"));
        assert!(!is_browser_exe("code.exe"));
        assert!(!is_browser_exe("chrome_proxy.exe"));
    }

    #[test]
    fn shell_system_exes_are_recognized_case_insensitively() {
        // §21.1: every shell/system host on the skip list must be recognized —
        // these produced the bogus "StartMenuExperienceHost 9h" rows.
        for exe in [
            "StartMenuExperienceHost.exe",
            "ShellExperienceHost.exe",
            "SearchHost.exe",
            "StartMenuHost.exe",
            "ShellHost.exe",
            "RuntimeBroker.exe",
            "TextInputHost.exe",
            "SearchProtocolHost.exe",
            "SearchFilterHost.exe",
            "Conhost.exe",
            "LockApp.exe",
            "LogonUI.exe",
        ] {
            assert!(is_shell_system_exe(exe), "{exe} should be skipped as shell/system");
        }
        // Case-insensitive + full paths (the watcher resolves full exe paths).
        assert!(is_shell_system_exe("STARTMENUEXPERIENCEHOST.EXE"));
        assert!(is_shell_system_exe(r"C:\Windows\SystemApps\Microsoft.Windows.StartMenuExperienceHost_cw5n1h2txyewy\StartMenuExperienceHost.exe"));
        assert!(is_shell_system_exe(r"C:\Windows\System32\Conhost.exe"));
        // Real apps are NOT shell/system — they stay tracked.
        assert!(!is_shell_system_exe("winword.exe"));
        assert!(!is_shell_system_exe("code.exe"));
        assert!(!is_shell_system_exe("chrome.exe"));
        // Shell-ish names that are NOT on the list must not be skipped.
        assert!(!is_shell_system_exe("explorer.exe"));
        assert!(!is_shell_system_exe("taskmgr.exe"));
    }

    #[test]
    fn domain_map_hits() {
        assert_eq!(site_from_domain("github.com"), "GitHub");
        assert_eq!(site_from_domain("GITHUB.COM"), "GitHub");
        assert_eq!(site_from_domain("x.com"), "X");
        assert_eq!(site_from_domain("twitter.com"), "X");
        assert_eq!(site_from_domain("stackoverflow.com"), "Stack Overflow");
    }

    #[test]
    fn known_site_only_hits_the_map() {
        // Query-time normalization source: mapped brands, case-insensitive.
        assert_eq!(known_site("youtube.com"), Some("YouTube"));
        assert_eq!(known_site("YOUTUBE.COM"), Some("YouTube"));
        assert_eq!(known_site("chatgpt.com"), Some("ChatGPT"));
        assert_eq!(known_site("github.com"), Some("GitHub"));
        // Unknown domains → None (callers keep the stored site label, NOT the
        // title-case fallback — that is site_from_domain's job at ingest).
        assert_eq!(known_site("someblog.io"), None);
        assert_eq!(known_site(""), None);
    }

    #[test]
    fn display_site_normalizes_odd_stored_labels() {
        use serde_json::json;
        // Known domain beats the stored label — "You Tube" → "YouTube",
        // "chatGPT" → "ChatGPT" without a DB backfill.
        assert_eq!(display_site(&json!({"site": "You Tube", "domain": "youtube.com"}), "unknown"), "YouTube");
        assert_eq!(display_site(&json!({"site": "chatGPT", "domain": "chatgpt.com"}), "unknown"), "ChatGPT");
        // Known domain wins even when the stored label is a DIFFERENT brand.
        assert_eq!(display_site(&json!({"site": "Reddit", "domain": "youtube.com"}), "unknown"), "YouTube");
        // Unknown domain → the stored site wins over the title-case fallback.
        assert_eq!(display_site(&json!({"site": "My Blog", "domain": "myblog.io"}), "unknown"), "My Blog");
        // No stored site → the domain string itself.
        assert_eq!(display_site(&json!({"domain": "myblog.io"}), "unknown"), "myblog.io");
        // Neither → the caller's fallback.
        assert_eq!(display_site(&json!({}), "unknown"), "unknown");
        assert_eq!(display_site(&json!({"site": "RSS"}), "unknown"), "RSS");
    }

    #[test]
    fn domain_fallback_capitalizes_first_label() {
        assert_eq!(site_from_domain("someblog.io"), "Someblog");
        assert_eq!(site_from_domain("abc.def.ghi"), "Abc");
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
    fn enrichment_pairing() {
        let domain = domain_from_url("https://reddit.com/r/rust").unwrap();
        assert_eq!(site_from_domain(&domain), "Reddit");
    }
}