//! Minimal Win32 helpers for the watchers (thin wrappers around windows-sys).
//! Ported from v1 `src/win32.rs` (local-midnight helpers dropped — the agent's
//! summary default is a rolling 24 h window, no local-time derivation needed).

use windows_sys::Win32::Foundation::{BOOL, CloseHandle, FILETIME, HWND, LPARAM};
use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClassNameW, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};

/// PROCESS_QUERY_LIMITED_INFORMATION — enough for QueryFullProcessImageNameW,
/// works on most processes (including some elevated ones) without full rights.
pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

/// Window classes that are shell/taskbar chrome or the lock screen — not real
/// app activity. LogonUI/LockApp keep a session lock from being recorded as
/// foreground activity (belt-and-braces next to the E2 suspend flag).
const SHELL_CLASSES: &[&str] = &[
    "Progman",                 // desktop background
    "Shell_TrayWnd",           // taskbar (Win10 + Win11)
    "Shell_SecondaryTrayWnd",  // second taskbar
    "LogonUI",                 // session lock screen (legacy)
    "LockApp",                 // session lock screen (Win10/11)
];

/// Foreground window handle, or None when there is none (UAC / secure desktop).
pub fn foreground_window() -> Option<HWND> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() {
            None
        } else {
            Some(hwnd)
        }
    }
}

/// Window text (title), empty string on failure.
pub fn window_text(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 512];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

/// Window class name (used to filter shell/taskbar windows). Empty on failure.
pub fn window_class(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let len = GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len <= 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

/// True when the window belongs to shell/taskbar chrome → not user activity.
pub fn is_shell_window(hwnd: HWND) -> bool {
    let class = window_class(hwnd);
    SHELL_CLASSES.iter().any(|c| class.eq_ignore_ascii_case(c))
}

/// Owning process id of a window (0 on failure).
pub fn window_pid(hwnd: HWND) -> u32 {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        pid
    }
}

/// Full exe path of a process via OpenProcess + QueryFullProcessImageNameW.
/// None when the process can't be queried (e.g. elevated while we aren't).
pub fn process_exe_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = windows_sys::Win32::System::Threading::QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            buf.as_mut_ptr(),
            &mut len,
        );
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        if path.is_empty() {
            None
        } else {
            Some(path)
        }
    }
}

/// First child window whose owning pid differs from `host_pid` (UWP apps are
/// hosted by ApplicationFrameHost.exe). Returns None when no such child exists.
pub fn find_uwp_child_window(host_pid: u32, host_hwnd: HWND) -> Option<HWND> {
    struct Finder {
        host_pid: u32,
        found: HWND,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let finder = &mut *(lparam as *mut Finder);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != 0 && pid != finder.host_pid {
            finder.found = hwnd;
            return 0; // FALSE → stop enumeration
        }
        1 // TRUE → keep enumerating
    }

    let mut finder = Finder { host_pid, found: std::ptr::null_mut() };
    unsafe {
        EnumChildWindows(host_hwnd, Some(enum_cb), &mut finder as *mut Finder as LPARAM);
    }
    if !finder.found.is_null() {
        Some(finder.found)
    } else {
        None
    }
}

/// Milliseconds since the last keyboard/mouse input (mod-2³² wrap handled,
/// with an input-ahead guard: a diff near 2³² means "input ahead of tick" → 0).
pub fn idle_ms() -> u64 {
    unsafe {
        let mut lii = LASTINPUTINFO { cbSize: 0, dwTime: 0 };
        lii.cbSize = std::mem::size_of::<LASTINPUTINFO>() as u32;
        if GetLastInputInfo(&mut lii) == 0 {
            return 0;
        }
        let tick = GetTickCount64();
        let diff = (tick & 0xFFFF_FFFF).wrapping_sub(lii.dwTime as u64) & 0xFFFF_FFFF;
        // Input-ahead guard (mirrors aw-watcher-afk's _MAX_INPUT_AHEAD_MS):
        // diffs within 60 s of 2³² are treated as 0.
        if diff > 0xFFFF_FFFF - 60_000 {
            0
        } else {
            diff
        }
    }
}

/// Current epoch time in milliseconds (UTC).
pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// E4 self-measurement (plan §16.6): working set + CPU time of THIS process
// ---------------------------------------------------------------------------

/// Working set size of this process in KB via GetProcessMemoryInfo; 0 on failure.
/// Exposed as `/health` `rss_kb` — the RAM-budget verification harness.
pub fn working_set_kb() -> u64 {
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        // MSDN contract: `cb` must be set to the struct size BEFORE the call.
        counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) == 0 {
            return 0;
        }
        (counters.WorkingSetSize as u64) / 1024
    }
}

/// Total CPU time (user + kernel, in 100 ns units) consumed by this process.
/// None on failure. Sampled every 60 s by the metrics sampler → `cpu_ms_last_min`.
pub fn process_cpu_total_100ns() -> Option<u64> {
    unsafe {
        let mut creation: FILETIME = std::mem::zeroed();
        let mut exit: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        if GetProcessTimes(GetCurrentProcess(), &mut creation, &mut exit, &mut kernel, &mut user) == 0 {
            return None;
        }
        Some(filetime_to_u64(kernel) + filetime_to_u64(user))
    }
}

fn filetime_to_u64(t: FILETIME) -> u64 {
    ((t.dwHighDateTime as u64) << 32) | (t.dwLowDateTime as u64)
}

/// Computer name (hostname) via GetComputerNameW. Falls back to the COMPUTERNAME
/// env var, then "unknown". Used for device registration on the server.
pub fn computer_name() -> String {
    unsafe {
        let mut buf = [0u16; 256];
        let mut len = buf.len() as u32;
        let ok = windows_sys::Win32::System::WindowsProgramming::GetComputerNameW(buf.as_mut_ptr(), &mut len);
        if ok != 0 && len > 0 {
            let name = String::from_utf16_lossy(&buf[..len as usize]);
            if !name.trim().is_empty() {
                return name;
            }
        }
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown".to_string())
}

/// OS label sent to the server for device registration (e.g. "windows-x86_64").
pub fn os_label() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

// ---------------------------------------------------------------------------
// Local timezone — shipped with every ingest batch so the server can bucket
// days by the DEVICE's clock (user requirement: "looked at the clock on the
// computer it's on").
// ---------------------------------------------------------------------------

/// Days since the Unix epoch for a civil date (Howard Hinnant's algorithm —
/// same implementation as the server's timeutil).
fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = y as i64;
    let m = m as i64;
    let d = d as i64;
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = y_adj - era * 400; // [0, 399]
    let mp = (m + 9) % 12; // Mar=0 .. Feb=11
    let doy = (153 * mp + 2) / 5 + d - 1; // [0, 365]
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    era * 146_097 + doe - 719_468
}

/// The machine's local timezone: `(UTC offset in minutes, timezone name)`.
/// Positive offset = east of UTC (e.g. IST = +330).
///
/// The offset is derived by comparing `GetLocalTime` with the current UTC epoch
/// (the same trick the server uses for local-midnight boundaries) — exact and
/// DST-safe. The name comes from `GetTimeZoneInformation`'s `TimeZoneKeyName`;
/// when unavailable it falls back to an offset-derived label ("UTC+05:30").
pub fn local_tz() -> (i32, String) {
    let offset_min = local_offset_minutes();
    let name = timezone_key_name().unwrap_or_else(|| tz_offset_label(offset_min));
    (offset_min, name)
}

/// UTC↔local offset in minutes via GetLocalTime vs the current UTC epoch.
fn local_offset_minutes() -> i32 {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    unsafe {
        let mut st: SYSTEMTIME = std::mem::zeroed();
        GetLocalTime(&mut st); // returns () in windows-sys 0.59
        if st.wYear == 0 {
            return 0;
        }
        let days = days_from_civil(st.wYear as i32, st.wMonth as u32, st.wDay as u32);
        let local_wall_s = days * 86_400 + st.wHour as i64 * 3600 + st.wMinute as i64 * 60 + st.wSecond as i64;
        let utc_now_s = now_ms() / 1000;
        // A14: round to the NEAREST minute — the two clock reads are a few ms
        // apart and wSecond truncates, so raw division can land ±1 min off a
        // true whole-minute boundary (Windows offsets are minute-granular).
        round_to_nearest_minute(local_wall_s - utc_now_s) as i32
    }
}

/// Round a UTC↔local SECOND difference to the nearest minute (A14). Pure — tested.
fn round_to_nearest_minute(diff_s: i64) -> i64 {
    let sign = if diff_s < 0 { -1 } else { 1 };
    sign * ((diff_s.abs() + 30) / 60)
}

/// Windows timezone display name (e.g. "India Standard Time"); None when the
/// API fails or the key is empty. Uses the DYNAMIC info struct — only it carries
/// `TimeZoneKeyName` (the plain TIME_ZONE_INFORMATION does not).
fn timezone_key_name() -> Option<String> {
    use windows_sys::Win32::System::Time::{GetDynamicTimeZoneInformation, DYNAMIC_TIME_ZONE_INFORMATION, TIME_ZONE_ID_INVALID};
    unsafe {
        let mut tzi: DYNAMIC_TIME_ZONE_INFORMATION = std::mem::zeroed();
        if GetDynamicTimeZoneInformation(&mut tzi) == TIME_ZONE_ID_INVALID {
            return None;
        }
        let len = tzi.TimeZoneKeyName.iter().position(|&c| c == 0).unwrap_or(tzi.TimeZoneKeyName.len());
        let name = String::from_utf16_lossy(&tzi.TimeZoneKeyName[..len]);
        if name.trim().is_empty() {
            None
        } else {
            Some(name)
        }
    }
}

/// "UTC+05:30" / "UTC-08:00" style label for an offset in minutes.
pub fn tz_offset_label(offset_min: i32) -> String {
    let sign = if offset_min < 0 { '-' } else { '+' };
    let a = offset_min.abs();
    format!("UTC{}{:02}:{:02}", sign, a / 60, a % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_ms_is_sane() {
        let idle = idle_ms();
        assert!(idle < 24 * 3600 * 1000, "idle_ms looks bogus: {idle}");
    }

    #[test]
    fn now_ms_is_recent() {
        let now = now_ms();
        // After 2024-01-01 and before 2100.
        assert!(now > 1_704_067_200_000 && now < 4_102_444_800_000);
    }

    #[test]
    fn computer_name_is_non_empty() {
        let name = computer_name();
        assert!(!name.trim().is_empty());
        assert_ne!(name, "unknown", "GetComputerNameW should work on Windows");
    }

    #[test]
    fn os_label_has_os_and_arch() {
        let label = os_label();
        assert!(label.contains('-'));
        assert!(label.starts_with("windows"));
    }

    #[test]
    fn working_set_is_sane() {
        let kb = working_set_kb();
        // A running Rust test binary is at least a few MB; sanity-bound it.
        assert!(kb > 1_024, "working set looks bogus: {kb} KB");
        assert!(kb < 4 * 1_024 * 1_024, "working set implausibly large: {kb} KB");
    }

    #[test]
    fn process_cpu_total_is_available_and_non_decreasing() {
        let a = process_cpu_total_100ns().expect("GetProcessTimes should work for self");
        let b = process_cpu_total_100ns().expect("GetProcessTimes should work for self");
        assert!(b >= a, "CPU total went backwards: {a} → {b}");
    }

    #[test]
    fn days_from_civil_known_values() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2026, 12, 15), 20802);
    }

    #[test]
    fn local_tz_offset_is_plausible() {
        let (offset_min, name) = local_tz();
        // Real-world offsets span UTC-12:00 .. UTC+14:00.
        assert!((-14 * 60..=14 * 60).contains(&offset_min), "implausible offset: {offset_min}");
        assert!(!name.trim().is_empty(), "timezone name must not be empty");
    }

    #[test]
    fn tz_offset_label_formats() {
        assert_eq!(tz_offset_label(330), "UTC+05:30"); // IST
        assert_eq!(tz_offset_label(-330), "UTC-05:30");
        assert_eq!(tz_offset_label(0), "UTC+00:00");
        assert_eq!(tz_offset_label(-60), "UTC-01:00");
        assert_eq!(tz_offset_label(840), "UTC+14:00");
    }

    #[test]
    fn tz_offset_rounds_to_nearest_minute() {
        // A14: exact boundaries stay exact …
        assert_eq!(round_to_nearest_minute(19_800), 330); // IST +05:30
        assert_eq!(round_to_nearest_minute(-19_800), -330);
        assert_eq!(round_to_nearest_minute(0), 0);
        // … and ms-level jitter between the two clock reads can't flip a minute.
        assert_eq!(round_to_nearest_minute(19_799), 330); // 1 s under the boundary
        assert_eq!(round_to_nearest_minute(19_801), 330); // 1 s over
        assert_eq!(round_to_nearest_minute(3_599), 60); // 59:59 → 60 (raw truncation gave 59)
        assert_eq!(round_to_nearest_minute(-3_599), -60);
        assert_eq!(round_to_nearest_minute(3_631), 61); // past the half-minute → 61
    }
}