//! Autostart at boot (plan §17.5) — idempotent HKCU Run-key registration.
//!
//! On a successful setup save the agent registers itself under
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` pointing at its own exe
//! path, so it starts hidden at every logon (the binary is built with
//! `windows_subsystem = "windows"` — no console window). Removal: run the exe
//! with `--remove-autostart`, or
//! `reg delete "HKCU\Software\Microsoft\Windows\CurrentVersion\Run" /v ActivityTimerAgent /f`.
//!
//! Per-user (HKCU) only — no admin rights needed. All registry calls are
//! parameterized so unit tests exercise the exact code paths against a scratch
//! subkey instead of touching the real Run key.

use std::path::Path;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_ALL_ACCESS, KEY_READ, KEY_WRITE, REG_SZ,
};

/// Subkey under HKCU where autostart entries live.
pub const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
/// Value name for this agent (stable so re-registration is idempotent).
pub const VALUE_NAME: &str = "ActivityTimerAgent";

/// The exe path to register (current executable, quoted for spaces).
pub fn current_exe_command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(quoted(&exe))
}

fn quoted(path: &Path) -> String {
    format!("\"{}\"", path.display())
}

/// Register autostart for the CURRENT exe under the real HKCU Run key.
pub fn register() -> Result<(), String> {
    let cmd = current_exe_command().ok_or("could not resolve the executable path")?;
    register_at(HKEY_CURRENT_USER, RUN_SUBKEY, VALUE_NAME, &cmd)
}

/// Remove the autostart entry from the real HKCU Run key.
/// Ok(false) when nothing was registered (idempotent).
pub fn remove() -> Result<bool, String> {
    remove_at(HKEY_CURRENT_USER, RUN_SUBKEY, VALUE_NAME)
}

// ---------------------------------------------------------------------------
// Parameterized internals (tests use a scratch subkey — never the real Run key)
// ---------------------------------------------------------------------------

/// Create/open `subkey` under `root` and set value `name` to `cmd` (REG_SZ).
/// Idempotent: re-registering just overwrites the same value.
pub fn register_at(root: HKEY, subkey: &str, name: &str, cmd: &str) -> Result<(), String> {
    let key = unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        let sub = wide(subkey);
        let status = RegCreateKeyExW(
            root,
            sub.as_ptr(),
            0,
            std::ptr::null(), // lpClass — default class
            0,                // REG_OPTION_NON_VOLATILE
            KEY_WRITE,
            std::ptr::null(), // default security
            &mut hkey,
            std::ptr::null_mut(), // disposition (don't care)
        );
        if status != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyExW failed ({subkey}): status {status}"));
        }
        hkey
    };

    let result = unsafe {
        let val = wide(name);
        let data = wide(cmd); // includes the terminating NUL
        let status = RegSetValueExW(
            key,
            val.as_ptr(),
            0,
            REG_SZ,
            data.as_ptr() as *const u8,
            (data.len() * 2) as u32,
        );
        RegCloseKey(key);
        status
    };
    if result == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(format!("RegSetValueExW failed: status {result}"))
    }
}

/// Delete the value; Ok(false) when it was never registered.
pub fn remove_at(root: HKEY, subkey: &str, name: &str) -> Result<bool, String> {
    let key = unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        let sub = wide(subkey);
        // KEY_ALL_ACCESS: RegDeleteValueW needs write/delete access on the key.
        let status = RegOpenKeyExW(root, sub.as_ptr(), 0, KEY_ALL_ACCESS, &mut hkey);
        if status != ERROR_SUCCESS {
            return Ok(false); // no key → nothing registered
        }
        hkey
    };

    let result = unsafe {
        let val = wide(name);
        let status = RegDeleteValueW(key, val.as_ptr());
        RegCloseKey(key);
        status
    };
    match result {
        ERROR_SUCCESS => Ok(true),
        ERROR_FILE_NOT_FOUND => Ok(false),
        other => Err(format!("RegDeleteValueW failed: status {other}")),
    }
}

/// Read a REG_SZ value back (test verification + diagnostics). None when absent.
pub fn read_value_at(root: HKEY, subkey: &str, name: &str) -> Option<String> {
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        let sub = wide(subkey);
        if RegOpenKeyExW(root, sub.as_ptr(), 0, KEY_READ, &mut hkey) != ERROR_SUCCESS {
            return None;
        }
        let val = wide(name);
        let mut buf = [0u16; 512];
        let mut data_len = (buf.len() * 2) as u32;
        let status = RegQueryValueExW(
            hkey,
            val.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(), // type — we assume REG_SZ
            buf.as_mut_ptr() as *mut u8,
            &mut data_len,
        );
        RegCloseKey(hkey);
        if status != ERROR_SUCCESS {
            return None;
        }
        let mut u16s: Vec<u16> = buf[..(data_len as usize) / 2].to_vec();
        // Trim the terminating NUL if present.
        while u16s.last() == Some(&0) {
            u16s.pop();
        }
        Some(String::from_utf16_lossy(&u16s))
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scratch subkeys — the real Run key is never touched by tests. Each test
    /// uses its OWN subkey so parallel test threads can't race on one key.
    const TEST_SUBKEY_A: &str = "Software\\ActivityTimerAgentAutostartTestA";
    const TEST_SUBKEY_B: &str = "Software\\ActivityTimerAgentAutostartTestB";

    #[test]
    fn register_writes_the_run_value_and_is_idempotent() {
        let _ = remove_at(HKEY_CURRENT_USER, TEST_SUBKEY_A, VALUE_NAME);
        let cmd = quoted(Path::new(r"C:\Some Dir\activity-timer-agent.exe"));

        register_at(HKEY_CURRENT_USER, TEST_SUBKEY_A, VALUE_NAME, &cmd).expect("first write");
        assert_eq!(read_value_at(HKEY_CURRENT_USER, TEST_SUBKEY_A, VALUE_NAME).as_deref(), Some(cmd.as_str()));

        // Idempotent: a second registration overwrites cleanly (same value).
        register_at(HKEY_CURRENT_USER, TEST_SUBKEY_A, VALUE_NAME, &cmd).expect("re-write");
        assert_eq!(read_value_at(HKEY_CURRENT_USER, TEST_SUBKEY_A, VALUE_NAME).as_deref(), Some(cmd.as_str()));

        let _ = remove_at(HKEY_CURRENT_USER, TEST_SUBKEY_A, VALUE_NAME);
    }

    #[test]
    fn remove_deletes_and_reports_absence() {
        let _ = remove_at(HKEY_CURRENT_USER, TEST_SUBKEY_B, VALUE_NAME);
        let cmd = quoted(Path::new(r"C:\activity-timer-agent.exe"));
        register_at(HKEY_CURRENT_USER, TEST_SUBKEY_B, VALUE_NAME, &cmd).expect("write");

        assert!(remove_at(HKEY_CURRENT_USER, TEST_SUBKEY_B, VALUE_NAME).expect("delete"));
        assert!(read_value_at(HKEY_CURRENT_USER, TEST_SUBKEY_B, VALUE_NAME).is_none());

        // Removing again is a no-op, not an error.
        assert!(!remove_at(HKEY_CURRENT_USER, TEST_SUBKEY_B, VALUE_NAME).expect("second delete"));
    }

    #[test]
    fn current_exe_command_is_quoted() {
        let cmd = current_exe_command().expect("exe path resolvable in tests");
        assert!(cmd.starts_with('"') && cmd.ends_with('"'), "path must be quoted: {cmd}");
        // Under the test harness the exe is the libtest binary — just check shape.
        assert!(cmd.to_ascii_lowercase().ends_with(".exe\""), "unexpected exe: {cmd}");
    }

    #[test]
    fn real_run_key_path_is_the_documented_one() {
        assert_eq!(RUN_SUBKEY, "Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    }
}