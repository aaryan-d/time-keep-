//! Minimal Win32 helpers for the watchers (thin wrappers around windows-sys).
//! Ported from v1 `src/win32.rs` (local-midnight helpers dropped — the agent's
//! summary default is a rolling 24 h window, no local-time derivation needed).

use windows_sys::Win32::Foundation::{BOOL, CloseHandle, HWND, LPARAM};
use windows_sys::Win32::System::SystemInformation::GetTickCount64;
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
    "Progman",                 // desktop background
    "Shell_TrayWnd",           // taskbar (Win10 + Win11)
    "Shell_SecondaryTrayWnd",  // second taskbar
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
}