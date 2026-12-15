//! Minimal Win32 helpers for the watchers (thin wrappers around windows-sys).

use windows_sys::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM};
use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetTickCount64};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_NAME_WIN32};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, GetClassNameW, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};

/// PROCESS_QUERY_LIMITED_INFORMATION — enough for QueryFullProcessImageNameW,
/// works on most processes (including some elevated ones) without full rights.
pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

/// Window classes that are shell/taskbar chrome, not real app activity.
const SHELL_CLASSES: &[&str] = &[
    "Progman",          // desktop background
    "Shell_TrayWnd",    // taskbar (Win10 + Win11)
    "Shell_SecondaryTrayWnd", // second taskbar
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

/// Local-time components via GetLocalTime (for "today = local midnight").
#[derive(Debug, Clone, Copy)]
pub struct LocalTime {
    pub year: i32,
    pub month: u32, // 1-12
    pub day: u32,   // 1-31
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

pub fn local_time() -> Option<LocalTime> {
    use windows_sys::Win32::Foundation::SYSTEMTIME;
    unsafe {
        let mut st = SYSTEMTIME {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        GetLocalTime(&mut st);
        if st.wYear == 0 {
            return None;
        }
        Some(LocalTime {
            year: st.wYear as i32,
            month: st.wMonth as u32,
            day: st.wDay as u32,
            hour: st.wHour as u32,
            minute: st.wMinute as u32,
            second: st.wSecond as u32,
        })
    }
}

/// Epoch milliseconds of today's local midnight.
///
/// No timezone crate is used: the UTC↔local offset is derived by comparing the
/// local wall clock (GetLocalTime) with the current UTC epoch. Local-midnight
/// epoch = (local date as-if-UTC midnight) − offset.
pub fn local_midnight_ms() -> i64 {
    let lt = match local_time() {
        Some(t) => t,
        None => return 0,
    };
    let days = days_from_civil(lt.year, lt.month, lt.day);
    let midnight_as_utc_ms = days * 86_400_000;
    let utc_now_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let local_wall_s = days * 86_400 + lt.hour as i64 * 3600 + lt.minute as i64 * 60 + lt.second as i64;
    let offset_ms = (local_wall_s - utc_now_s) * 1000;
    midnight_as_utc_ms - offset_ms
}

/// Days since Unix epoch for a civil date (Howard Hinnant's algorithm).
pub fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_from_civil_known_values() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 1, 1), 10957); // unix epoch day of 2000-01-01
        assert_eq!(days_from_civil(2026, 12, 15), 20802);
        assert_eq!(days_from_civil(2000, 2, 29), 11016); // leap day
        assert_eq!(days_from_civil(1969, 12, 31), -1);
    }

    #[test]
    fn idle_ms_is_sane() {
        let idle = idle_ms();
        assert!(idle < 24 * 3600 * 1000, "idle_ms looks bogus: {idle}");
    }

    #[test]
    fn local_time_is_populated() {
        let lt = local_time().expect("GetLocalTime failed");
        assert!(lt.year >= 2024);
        assert!((1..=12).contains(&lt.month));
        assert!((1..=31).contains(&lt.day));
    }

    #[test]
    fn local_midnight_is_recent() {
        let midnight = local_midnight_ms();
        let now = now_ms();
        // Midnight must be within the last 25 hours and not in the future.
        assert!(midnight <= now, "midnight {midnight} in future vs now {now}");
        assert!(now - midnight < 25 * 3600 * 1000, "midnight {midnight} too far back");
    }
}