//! Event-driven foreground capture machinery (plan §16.2 E1 + §16.3 E2 power).
//!
//! A dedicated OS thread owns:
//! - `SetWinEventHook(EVENT_SYSTEM_FOREGROUND)` — fires only on real focus changes;
//! - `SetWinEventHook(EVENT_OBJECT_NAMECHANGE)` — title churn, filtered in the
//!   callback to the current foreground window (child-object noise ignored);
//! - a hidden top-level window that receives `WM_POWERBROADCAST` (suspend/resume)
//!   and WTS session lock/unlock notifications — so lock/sleep time is never
//!   misattributed as active time;
//! - the `GetMessage` pump that delivers all of the above (out-of-context WinEvent
//!   callbacks are queued on the installing thread).
//!
//! Callback discipline (research §1/§6): filter, `try_send` the HWND into a
//! bounded channel, return. All enrichment happens on the worker task
//! (`watchers/window.rs`) via `spawn_blocking`. Drop-on-full is intentional:
//! rapid alt-tab bursts shouldn't queue stale work — the worker debounces and
//! re-reads authoritative state anyway.
//!
//! Shutdown: `HookController::request_shutdown()` signals an event that wakes
//! `MsgWaitForMultipleObjectsEx`; the thread then unhooks (must happen on the
//! installing thread), unregisters WTS, destroys its window, and exits — which
//! drops the channel sender and lets the worker task finish promptly. The
//! controller OWNS the shutdown-event handle and closes it exactly once on drop
//! (A15) — the hook thread never closes it, so a late `request_shutdown()` after
//! an unexpected thread death stays safe. The message drain re-checks the
//! shutdown event before EVERY queued message (A9, PeekMessage loop), so an
//! alt-tab storm can't delay exit.
//!
//! §21 system shutdown: the hidden window also receives WM_QUERYENDSESSION /
//! WM_ENDSESSION (system shutdown / logoff / power-off). WM_QUERYENDSESSION is
//! answered TRUE (never veto) without tearing down — a later app could still
//! cancel the whole shutdown. WM_ENDSESSION is the definitive "you are about to
//! be terminated" signal: `signal_system_shutdown()` marks the runtime (recording
//! the shutdown onset) and pings `SHUTDOWN_TX`, waking main's graceful-shutdown
//! path so the window + idle watchers close their open segments with EXACT
//! durations and flush the queue before the process dies. This stops a stale
//! duration-0 open row from surviving the shutdown (the startup reconciliation
//! in `idle.rs` can only estimate that row's end afterwards).

use std::cell::RefCell;
use std::sync::Arc;

use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows_sys::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject, INFINITE};
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow,
    MsgWaitForMultipleObjectsEx, PeekMessageW, RegisterClassW, TranslateMessage, EVENT_OBJECT_NAMECHANGE,
    EVENT_SYSTEM_FOREGROUND, MSG, MWMO_ALERTABLE, OBJID_WINDOW, PM_REMOVE, QS_ALLINPUT, WNDCLASSW, WM_ENDSESSION,
    WM_QUIT, WM_QUERYENDSESSION, WS_POPUP, WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS,
};

use crate::config::RuntimeFlags;

/// Bounded token channel — drop-on-full keeps alt-tab bursts from queueing stale work.
pub const CHANNEL_CAPACITY: usize = 32;

// winnt.h power-broadcast wParam values (stable ABI; see MSDN WM_POWERBROADCAST).
const PBT_APMQUERYSUSPEND: u32 = 0x0000; // advisory query — we never veto suspend
const PBT_APMSUSPEND: u32 = 0x0004; // system is suspending
const PBT_APMSTANDBY: u32 = 0x0005; // legacy standby (unsupported on modern Windows)
const PBT_APMRESUMECRITICAL: u32 = 0x0006; // resumed after critical stop
const PBT_APMRESUMESUSPEND: u32 = 0x0007; // resumed from suspend (user input)
const PBT_APMRESUMEAUTOMATIC: u32 = 0x0012; // always sent on every resume

// wsctf.h WM_WTSSESSION_CHANGE lParam values (stable ABI).
const WTS_SESSION_LOCK: u32 = 0x7;
const WTS_SESSION_UNLOCK: u32 = 0x8;

/// Messages from the hook thread to the worker task.
pub enum HookSignal {
    /// First message: WinEventHook registration succeeded → event-driven mode.
    Installed,
    /// Registration failed (or setup errored) → caller falls back to polling.
    Failed(String),
    /// A foreground/title/power/session change happened. The HWND bits are
    /// informational — the worker re-reads authoritative state when it wakes.
    Changed(isize),
}

/// Handle for asking the hook thread to shut down (safe from any thread).
/// A15 closed-handle hygiene: the controller OWNS the event handle — the hook
/// thread never closes it, so `request_shutdown()` after the thread has already
/// exited (e.g. an unexpected death) signals a still-valid handle instead of a
/// recycled one. The handle is closed exactly once, here on drop.
pub struct HookController {
    shutdown_evt: isize, // HANDLE as isize; 0 = none installed
}

impl HookController {
    /// Signal the hook thread to exit (SetEvent wakes MsgWaitForMultipleObjectsEx).
    pub fn request_shutdown(&self) {
        if self.shutdown_evt != 0 {
            unsafe {
                SetEvent(self.shutdown_evt as *mut std::ffi::c_void);
            }
        }
    }
}

impl Drop for HookController {
    fn drop(&mut self) {
        if self.shutdown_evt != 0 {
            unsafe {
                CloseHandle(self.shutdown_evt as *mut std::ffi::c_void);
            }
            self.shutdown_evt = 0;
        }
    }
}

// The WinEvent callback is a bare `extern "system" fn` (no closure capture), so
// it reaches the channel + runtime flags through thread-locals installed on the
// hook thread before its message pump starts. Callbacks only ever run on that
// same thread, so RefCell borrows never contend.
thread_local! {
    static TOKEN_TX: RefCell<Option<mpsc::Sender<HookSignal>>> = RefCell::new(None);
    static RUNTIME: RefCell<Option<Arc<RuntimeFlags>>> = RefCell::new(None);
    /// §21: the system-shutdown signal channel (main selects on the receiver).
    /// The window proc sends on it when the OS delivers WM_ENDSESSION, waking
    /// main's graceful-shutdown path so the watchers close their open segments
    /// and flush before the process is terminated.
    static SHUTDOWN_TX: RefCell<Option<mpsc::Sender<()>>> = RefCell::new(None);
}

/// Start the hook thread. Returns a shutdown controller + the signal channel.
/// The first message on the channel is `Installed` or `Failed(reason)`.
///
/// `sys_shutdown_tx` is the §21 system-shutdown signal channel: the hidden
/// window's proc sends on it when the OS delivers WM_ENDSESSION (shutdown /
/// logoff / power-off), waking main's graceful-shutdown path so the window +
/// idle watchers close their open segments (exact durations) and flush the queue
/// before the process is terminated. A clone is moved into the hook thread; the
/// caller keeps its own sender alive so the receiver never spuriously closes.
pub fn start(runtime: Arc<RuntimeFlags>, sys_shutdown_tx: mpsc::Sender<()>) -> (HookController, mpsc::Receiver<HookSignal>) {
    let (tx, rx) = mpsc::channel::<HookSignal>(CHANNEL_CAPACITY);

    let shutdown_evt = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
    if shutdown_evt.is_null() {
        // try_send (not async send): this is a plain sync function.
        let _ = tx.try_send(HookSignal::Failed(format!(
            "CreateEventW failed: {}",
            std::io::Error::last_os_error()
        )));
        drop(tx);
        return (HookController { shutdown_evt: 0 }, rx);
    }

    let controller = HookController { shutdown_evt: shutdown_evt as isize };
    // HANDLE (*mut c_void) is not Send — hand the event over to the thread as an
    // integer and cast it back inside (the handle is only ever used on that thread).
    // A15: the thread borrows it; the CONTROLLER owns it and closes it on drop.
    let evt_for_thread = shutdown_evt as isize;
    let tx_for_thread = tx.clone();
    let shutdown_tx_for_thread = sys_shutdown_tx.clone();
    let spawned = std::thread::Builder::new()
        .name("agent-winevent".into())
        .spawn(move || hook_thread(tx_for_thread, evt_for_thread, runtime, shutdown_tx_for_thread));

    if spawned.is_err() {
        let _ = tx.try_send(HookSignal::Failed("failed to spawn hook thread".to_string()));
        drop(tx);
        // A15: hand back the OWNING controller — its Drop closes the handle
        // exactly once (no manual CloseHandle here, no double-close).
        return (controller, rx);
    }

    (controller, rx)
}

fn hook_thread(tx: mpsc::Sender<HookSignal>, shutdown_evt_isize: isize, runtime: Arc<RuntimeFlags>, sys_shutdown_tx: mpsc::Sender<()>) {
    // A15: the event handle is BORROWED here — HookController owns it and closes
    // it on drop. This thread never calls CloseHandle on it.
    let shutdown_evt = shutdown_evt_isize as HANDLE;
    TOKEN_TX.with(|t| *t.borrow_mut() = Some(tx.clone()));
    RUNTIME.with(|r| *r.borrow_mut() = Some(runtime));
    SHUTDOWN_TX.with(|t| *t.borrow_mut() = Some(sys_shutdown_tx));

    // 1. Hidden top-level window: WM_POWERBROADCAST is broadcast to top-level
    //    windows, and WTS session notifications are sent to the registered hwnd.
    let hwnd = unsafe { create_hidden_window() };
    if hwnd.is_null() {
        let _ = tx.try_send(HookSignal::Failed(format!(
            "CreateWindowExW/RegisterClassW failed: {}",
            std::io::Error::last_os_error()
        )));
        return;
    }

    // 2. WinEvent hooks — installed on THIS thread: out-of-context callbacks are
    //    delivered via this thread's message queue.
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    let fg_hook: HWINEVENTHOOK = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            std::ptr::null_mut(),
            Some(win_event_proc),
            0,
            0,
            flags,
        )
    };
    if fg_hook.is_null() {
        let _ = tx.try_send(HookSignal::Failed(format!(
            "SetWinEventHook(EVENT_SYSTEM_FOREGROUND) failed: {}",
            std::io::Error::last_os_error()
        )));
        unsafe {
            DestroyWindow(hwnd);
        }
        return;
    }
    // Name-change hook is best-effort: title churn is also caught by the safety poll.
    let name_hook: HWINEVENTHOOK = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_NAMECHANGE,
            EVENT_OBJECT_NAMECHANGE,
            std::ptr::null_mut(),
            Some(win_event_proc),
            0,
            0,
            flags,
        )
    };

    // 3. Session lock/unlock notifications (best-effort). Even without them a lock
    //    shows up as a NULL foreground window, which the worker treats as
    //    non-activity — so degradation is safe, just less precise.
    let wts_ok = unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) } != 0;

    let _ = tx.try_send(HookSignal::Installed);

    // 4. Message pump until the shutdown event is signaled. MsgWaitForMultipleObjectsEx
    //    merges "wait for shutdown" with "wake on any queued message" — no polling,
    //    no extra thread (research §6).
    let objects = [shutdown_evt];
    loop {
        let wait_result = unsafe {
            MsgWaitForMultipleObjectsEx(1, objects.as_ptr(), INFINITE, QS_ALLINPUT, MWMO_ALERTABLE)
        };
        if wait_result == WAIT_OBJECT_0 {
            break; // shutdown signaled
        }
        if wait_result != WAIT_OBJECT_0 + 1 {
            break; // unexpected (INFINITE ⇒ no timeout); treat as fatal
        }
        // A9: drain queued messages ONE AT A TIME with PeekMessage, re-checking
        // the shutdown event before EVERY message — an alt-tab storm must not
        // delay exit (the old blind GetMessage loop drained the whole queue).
        let mut quit = false;
        while !quit {
            if unsafe { WaitForSingleObject(shutdown_evt, 0) } == WAIT_OBJECT_0 {
                break; // shutdown signaled mid-drain
            }
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            let got = unsafe { PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) };
            if got == 0 {
                break; // queue drained (or error) → back to MsgWaitForMultipleObjectsEx
            }
            if msg.message == WM_QUIT {
                quit = true; // GetMessageW-equivalent semantics: WM_QUIT ends the pump
                break;
            }
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if quit {
            break;
        }
    }

    // 5. Cleanup ON THE INSTALLING THREAD (UnhookWinEvent must run here).
    //    A15: the shutdown-event handle is NOT closed here — HookController owns
    //    it and closes it exactly once on drop.
    unsafe {
        if !fg_hook.is_null() {
            UnhookWinEvent(fg_hook);
        }
        if !name_hook.is_null() {
            UnhookWinEvent(name_hook);
        }
        if wts_ok {
            WTSUnRegisterSessionNotification(hwnd);
        }
        DestroyWindow(hwnd);
    }
}

/// Minimal WinEvent callback: filter, try_send the HWND, return. Never slow —
/// Windows silently drops/unhooks hooks whose callbacks block (research §1).
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    _id_child: i32,
    _id_event_thread: u32,
    _dwms_event_time: u32,
) {
    match event {
        // Focus change — the dominant signal. Forward even NULL hwnd (lock/UAC):
        // the worker closes the open segment on NULL foreground.
        EVENT_SYSTEM_FOREGROUND => send_token(hwnd as isize),
        // Title churn scoped to the foreground window only; child-object name
        // noise (progress bars etc.) is ignored. GetForegroundWindow is a cheap
        // user32 read — no allocation, no blocking.
        EVENT_OBJECT_NAMECHANGE => {
            if id_object == OBJID_WINDOW && hwnd == GetForegroundWindow() {
                send_token(hwnd as isize);
            }
        }
        _ => {}
    }
}

fn send_token(hwnd: isize) {
    TOKEN_TX.with(|t| {
        if let Some(tx) = t.borrow().as_ref() {
            let _ = tx.try_send(HookSignal::Changed(hwnd)); // drop on full: freshest state wins
        }
    });
}

/// Window proc for the hidden window: power + session + shutdown messages handled
/// here, everything else goes to DefWindowProcW.
unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_POWERBROADCAST => {
            handle_power(wparam as u32);
            1 // TRUE — we processed it
        }
        WM_WTSSESSION_CHANGE => {
            handle_session(lparam as u32);
            1
        }
        // §21: system shutdown / logoff / power-off. WM_QUERYENDSESSION is the
        // "are you ready to end?" query — we ALLOW the shutdown (return TRUE) but
        // do NOT tear down yet: a different app could still veto the whole
        // shutdown, and closing segments on a vetoed query would truncate the
        // current session. WM_ENDSESSION is the definitive "the session is ending
        // and you are about to be terminated" signal — that is where we close the
        // open segments (exact durations) and flush, before the OS kills us.
        WM_QUERYENDSESSION => 1, // TRUE — never veto the shutdown
        WM_ENDSESSION => {
            signal_system_shutdown();
            1
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// §21: handle a definitive system-shutdown signal (WM_ENDSESSION). Marks the
/// runtime as shutting down (recording the shutdown onset) and wakes main's
/// graceful-shutdown path via `SHUTDOWN_TX`, so the window + idle watchers close
/// their open segments with exact durations and the forward queue is flushed —
/// all before the OS terminates the process. This is what prevents a stale
/// duration-0 open row from surviving the shutdown (the startup reconciliation
/// can only ESTIMATE that row's end afterwards). Safe to call repeatedly.
fn signal_system_shutdown() {
    RUNTIME.with(|r| {
        if let Some(rt) = r.borrow().as_ref() {
            rt.set_system_shutdown();
        }
    });
    SHUTDOWN_TX.with(|t| {
        if let Some(tx) = t.borrow().as_ref() {
            // Capacity-1 channel; one signal is enough (drop-on-full is fine).
            let _ = tx.try_send(());
        }
    });
}

fn handle_power(wparam: u32) {
    match wparam {
        PBT_APMQUERYSUSPEND => {} // advisory — suspend proceeds regardless
        // A3: onset token — nudge watchers NOW so they close the open segment AT
        // the recorded onset instead of waiting for the next safety poll (up to
        // safety_poll_secs late; sleep would otherwise be credited to the last app).
        PBT_APMSUSPEND | PBT_APMSTANDBY => {
            set_suspended(true);
            send_token(0);
        }
        // RESUMEAUTOMATIC is sent on EVERY resume; the others cover input-driven
        // and critical-stop resumes. Battery/power-status events are ignored so a
        // status change can't falsely clear the suspended flag during a lock.
        PBT_APMRESUMECRITICAL | PBT_APMRESUMESUSPEND | PBT_APMRESUMEAUTOMATIC => {
            set_suspended(false);
            send_token(0); // nudge watchers to re-sync with the resumed state
        }
        _ => {}
    }
}

fn handle_session(lparam: u32) {
    match lparam {
        // A3: onset token — same rationale as PBT_APMSUSPEND above.
        WTS_SESSION_LOCK => {
            set_suspended(true);
            send_token(0);
        }
        WTS_SESSION_UNLOCK => {
            set_suspended(false);
            send_token(0); // re-sync promptly after unlock
        }
        _ => {} // console/remote connect/disconnect etc. — irrelevant here
    }
}

fn set_suspended(suspended: bool) {
    RUNTIME.with(|r| {
        if let Some(rt) = r.borrow().as_ref() {
            rt.set_session_suspended(suspended);
        }
    });
}

/// Hidden (never-shown) top-level window on the hook thread. WS_POPUP without
/// WS_VISIBLE keeps it invisible while still receiving broadcasts/notifications.
unsafe fn create_hidden_window() -> HWND {
    let class_name: Vec<u16> = "ActivityTimerAgentHidden"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    let wc = WNDCLASSW {
        style: 0,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: std::ptr::null_mut(), // NULL instance handle is valid for a simple class
        hIcon: std::ptr::null_mut(),
        hCursor: std::ptr::null_mut(),
        hbrBackground: std::ptr::null_mut(),
        lpszMenuName: std::ptr::null(),
        lpszClassName: class_name.as_ptr(),
    };
    if RegisterClassW(&wc) == 0 {
        return std::ptr::null_mut();
    }
    CreateWindowExW(
        0,
        class_name.as_ptr(),
        std::ptr::null(),
        WS_POPUP,
        0,
        0,
        0,
        0,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        std::ptr::null(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Install fresh thread-local state for a `signal_system_shutdown` test and
    /// return the runtime + a receiver for the shutdown signal. Each cargo-test
    /// runs on its own thread, so the thread-locals start empty; we still overwrite
    /// them explicitly to be safe against thread reuse.
    fn install_shutdown_thread_locals() -> (Arc<RuntimeFlags>, mpsc::Receiver<()>) {
        let runtime = Arc::new(RuntimeFlags::new());
        let (tx, rx) = mpsc::channel(1);
        RUNTIME.with(|r| *r.borrow_mut() = Some(runtime.clone()));
        SHUTDOWN_TX.with(|t| *t.borrow_mut() = Some(tx));
        (runtime, rx)
    }

    #[test]
    fn signal_system_shutdown_marks_runtime_and_signals_main() {
        // §21: a simulated WM_ENDSESSION must (a) mark the runtime as shutting
        // down with a recorded onset and (b) ping main's graceful-shutdown path.
        let (runtime, mut rx) = install_shutdown_thread_locals();
        assert!(!runtime.system_shutdown());

        let before = crate::win32::now_ms();
        signal_system_shutdown();

        assert!(runtime.system_shutdown(), "WM_ENDSESSION must set the shutdown flag");
        let onset = runtime.shutdown_onset_ms();
        assert!(onset >= before && onset <= crate::win32::now_ms(), "shutdown onset recorded");
        assert!(rx.try_recv().is_ok(), "main's graceful-shutdown path must be woken");
    }

    #[test]
    fn signal_system_shutdown_is_idempotent() {
        // A repeated WM_ENDSESSION must not move the recorded onset (the first
        // false→true flip wins) — the open segments still close at the FIRST
        // shutdown instant.
        let (runtime, mut rx) = install_shutdown_thread_locals();
        signal_system_shutdown();
        assert!(runtime.system_shutdown());
        let first_onset = runtime.shutdown_onset_ms();
        assert!(first_onset > 0, "first signal records an onset");

        // Move the onset to a sentinel, then signal again: a repeat must NOT
        // overwrite the recorded onset.
        runtime.set_shutdown_onset_ms_for_test(12_345);
        signal_system_shutdown();
        assert_eq!(runtime.shutdown_onset_ms(), 12_345, "repeat must not move the onset");
        assert!(rx.try_recv().is_ok(), "each signal still pings main");
    }

    #[test]
    fn shutdown_message_ids_match_win32_abi() {
        // Guard the ABI constants the handler keys on (winuser.h): WM_QUERYENDSESSION
        // = 0x11 (17), WM_ENDSESSION = 0x16 (22). A drift here would silently break
        // the shutdown handler.
        assert_eq!(WM_QUERYENDSESSION, 17);
        assert_eq!(WM_ENDSESSION, 22);
    }

    #[test]
    fn wnd_proc_wm_queryendsession_allows_shutdown_without_tearing_down() {
        // §21: WM_QUERYENDSESSION is the "are you ready?" query. The handler must
        // return TRUE (1) so the shutdown is NEVER vetoed, but must NOT tear down
        // (no shutdown flag) — a later app could still cancel the whole shutdown,
        // and closing segments on a vetoed query would truncate the session.
        // (hwnd is unused on this branch, so null is safe here.)
        let (runtime, mut rx) = install_shutdown_thread_locals();
        let result = unsafe { wnd_proc(std::ptr::null_mut(), WM_QUERYENDSESSION, 0, 0) };
        assert_eq!(result, 1, "WM_QUERYENDSESSION must return TRUE (allow shutdown)");
        assert!(!runtime.system_shutdown(), "WM_QUERYENDSESSION must not tear down");
        assert!(rx.try_recv().is_err(), "WM_QUERYENDSESSION must not signal main");
    }

    #[test]
    fn wnd_proc_wm_endsession_signals_shutdown() {
        // §21: WM_ENDSESSION is the definitive termination signal. The handler must
        // mark the runtime (record onset) AND wake main's graceful-shutdown path so
        // the watchers close their open segments + flush before the process dies.
        // (hwnd is unused on this branch, so null is safe here.)
        let (runtime, mut rx) = install_shutdown_thread_locals();
        let result = unsafe { wnd_proc(std::ptr::null_mut(), WM_ENDSESSION, 0, 0) };
        assert_eq!(result, 1, "WM_ENDSESSION processed");
        assert!(runtime.system_shutdown(), "WM_ENDSESSION must set the shutdown flag");
        assert!(runtime.shutdown_onset_ms() > 0, "WM_ENDSESSION must record the onset");
        assert!(rx.try_recv().is_ok(), "WM_ENDSESSION must wake main's graceful shutdown");
    }
}