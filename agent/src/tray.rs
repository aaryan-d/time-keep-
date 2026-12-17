//! System-tray icon via raw Shell_NotifyIcon FFI (no extra crates — plan §17).
//!
//! A dedicated OS thread owns a hidden top-level window and pumps its messages;
//! the tray callback arrives on that thread. Minimal context menu: Open status
//! page / Pause–Resume tracking / Quit. Overhead is zero when idle — the thread
//! blocks in GetMessageW until a real event.
//!
//! §21.3 tray-menu fix: the window is a HIDDEN TOP-LEVEL tool window
//! (`WS_EX_TOOLWINDOW`, never shown), NOT a message-only window (`HWND_MESSAGE`).
//! A message-only window can never become the foreground window, so the
//! `SetForegroundWindow` that MSDN requires before `TrackPopupMenu` for a
//! notification-icon menu silently fails — on Windows 11 that renders the popup
//! as an empty white bar and leaves it un-clickable. A real (invisible) top-level
//! window can be foregrounded, so the menu renders and dismisses correctly.
//!
//! The menu is also hardened against the other empty-bar causes:
//! - the tray callback is filtered to right-click / `WM_CONTEXTMENU` only (a
//!   right-click delivers BOTH a DOWN and an UP callback; showing the menu on
//!   both re-enters `TrackPopupMenu`'s modal loop → nested/empty menu),
//! - a re-entrancy guard refuses to track a menu while one is already open,
//! - `TPM_RETURNCMD` returns the chosen id directly (no WM_COMMAND routing),
//! - the menu is verified NON-EMPTY (`GetMenuItemCount`) before it is tracked.
//!
//! Quit signals the async side over an mpsc channel (main.rs selects it next to
//! Ctrl+C) and ends this thread's message loop; `TrayHandle::stop()` does the
//! same from the shutdown path so the icon is always removed cleanly.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Shell::{
    NOTIFYICONDATAW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    GWLP_USERDATA, GetCursorPos, GetMenuItemCount, GetMessageW, GetWindowLongPtrW, HMENU, IDI_APPLICATION, LoadIconW,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassExW,
    SetForegroundWindow, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RETURNCMD, TrackPopupMenu,
    TranslateMessage, UnregisterClassW, WNDCLASSEXW, WM_APP, WM_CONTEXTMENU, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL,
    WM_QUIT, WM_RBUTTONUP, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};

use crate::config::RuntimeFlags;
use crate::setup;

/// Per-window context (leaked once per process — a few dozen bytes).
struct TrayCtx {
    port: u16,
    runtime: Arc<RuntimeFlags>,
    quit_tx: mpsc::Sender<()>,
    /// §21.3 re-entrancy guard: true while a popup menu is being tracked, so a
    /// second tray callback (a right-click fires DOWN + UP) can't nest another
    /// `TrackPopupMenu` and render an empty bar.
    menu_open: AtomicBool,
}

/// Tray callback message id (WM_APP-based; never collides with window messages).
const TRAY_CALLBACK: u32 = WM_APP + 1;
/// The single tray icon's id.
const TRAY_ID: usize = 1;

// Menu item ids (TrackPopupMenu with TPM_RETURNCMD returns the chosen id).
const ID_OPEN: i32 = 101;
const ID_PAUSE: i32 = 102;
const ID_QUIT: i32 = 103;

const CLASS_NAME: &str = "ActivityTimerAgentTrayWindow";
const TOOLTIP: &str = "Activity Timer";

/// Handle for the shutdown path: posts WM_QUIT to the tray thread so it removes
/// the icon and exits. Harmless if the thread already ended or never started.
pub struct TrayHandle {
    thread_id: Arc<AtomicU32>,
}

impl TrayHandle {
    /// Ask the tray thread to quit (removes the icon, unregisters the class).
    pub fn stop(&self) {
        let tid = self.thread_id.load(Ordering::Relaxed);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
    }
}

/// Spawn the tray thread. Returns None when the thread can't start or window/
/// icon registration fails — the agent keeps running headless; never fatal.
pub fn spawn(local_port: u16, runtime: Arc<RuntimeFlags>, quit_tx: mpsc::Sender<()>) -> Option<TrayHandle> {
    let thread_id = Arc::new(AtomicU32::new(0));
    let tid_for_thread = thread_id.clone();

    std::thread::Builder::new()
        .name("tray".to_string())
        .stack_size(64 * 1024)
        .spawn(move || unsafe { tray_main(local_port, runtime, quit_tx, tid_for_thread) })
        .ok()
        .map(|_| TrayHandle { thread_id })
}

unsafe fn tray_main(port: u16, runtime: Arc<RuntimeFlags>, quit_tx: mpsc::Sender<()>, thread_id: Arc<AtomicU32>) {
    let hinst = GetModuleHandleW(std::ptr::null());
    let class_w = wide(CLASS_NAME);

    // Hidden message-only window (no taskbar entry, no painting).
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst,
        lpszClassName: class_w.as_ptr(),
        ..std::mem::zeroed()
    };
    if RegisterClassExW(&class) == 0 {
        eprintln!("[tray] class registration failed — running without a tray icon");
        return; // registration failed — run headless without a tray icon
    }

    // §21.3: a hidden TOP-LEVEL tool window, not a message-only window. It is
    // never shown (no WS_VISIBLE) and WS_EX_TOOLWINDOW keeps it out of the
    // taskbar and Alt-Tab, but unlike HWND_MESSAGE it CAN become the foreground
    // window — which TrackPopupMenu requires for a notification-icon menu.
    let hwnd = CreateWindowExW(
        WS_EX_TOOLWINDOW,
        class_w.as_ptr(),
        std::ptr::null(),
        WS_OVERLAPPED,
        0, 0, 0, 0,
        std::ptr::null_mut(), // top-level window (foreground-able)
        std::ptr::null_mut(),
        hinst,
        std::ptr::null(),
    );
    if hwnd.is_null() {
        eprintln!("[tray] hidden window creation failed — running without a tray icon");
        UnregisterClassW(class_w.as_ptr(), hinst);
        return;
    }

    // Attach the context (port + runtime + quit channel + menu guard) to the window.
    let ctx = Box::into_raw(Box::new(TrayCtx {
        port,
        runtime,
        quit_tx,
        menu_open: AtomicBool::new(false),
    }));
    SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as *mut std::ffi::c_void as isize);

    // Publish the real OS thread id so TrayHandle::stop() can wake this loop.
    thread_id.store(GetCurrentThreadId(), Ordering::Relaxed);

    // Add the tray icon. Prefer the branded icon embedded by build.rs (resource
    // id 101); fall back to the system icon so the tray never breaks.
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ID as u32;
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = TRAY_CALLBACK;
    // MAKEINTRESOURCE(101): the embedded icon's resource id as a pointer (high
    // word zero). Fall back to the system icon if the branded one can't load.
    let mut h_icon = LoadIconW(hinst, 101 as *const u16);
    if h_icon.is_null() {
        h_icon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
    }
    nid.hIcon = h_icon;
    fill_tip(&mut nid.szTip, TOOLTIP);
    if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
        eprintln!("[tray] Shell_NotifyIconW(NIM_ADD) failed — running without a tray icon");
        DestroyWindow(hwnd);
        UnregisterClassW(class_w.as_ptr(), hinst);
        return;
    }

    // Message pump: blocks until WM_QUIT — zero CPU/wakeups while idle (§16.1).
    let mut msg: MSG = std::mem::zeroed();
    while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
        TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }

    // Clean exit: remove the icon and destroy the window.
    Shell_NotifyIconW(NIM_DELETE, &nid);
    DestroyWindow(hwnd);
    UnregisterClassW(class_w.as_ptr(), hinst);
}

/// Window procedure: dispatches the tray callback (§21.3 filters it by the mouse
/// event carried in lParam) + default processing.
unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == TRAY_CALLBACK {
        handle_tray_callback(hwnd, lparam);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// §21.3: dispatch ONE tray callback. The callback's lParam carries the mouse
/// event (low word). Right-click / context-menu events open the popup menu;
/// left-click / double-click opens the status page directly. Filtering to the UP
/// / context events is what stops a single right-click — which delivers BOTH a
/// WM_RBUTTONDOWN and a WM_RBUTTONUP callback — from showing the menu twice and
/// re-entering `TrackPopupMenu`'s modal loop (the empty-bar bug).
unsafe fn handle_tray_callback(hwnd: HWND, lparam: LPARAM) {
    let event = (lparam as u32) & 0xFFFF;
    match event {
        WM_RBUTTONUP | WM_CONTEXTMENU => show_menu(hwnd),
        WM_LBUTTONUP | WM_LBUTTONDBLCLK => open_status_page(hwnd),
        _ => {} // DOWN / other events: no action
    }
}

/// Build the tray popup menu (Open status / Pause–Resume / Quit, plus a grayed
/// cache-failure notice when the DB writer is failing). Returns the HMENU — the
/// caller destroys it. Kept separate from tracking so it is unit-testable
/// (§21.3 "verify the menu is not empty").
unsafe fn build_menu(paused: bool, db_write_failures: u64) -> HMENU {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return menu;
    }

    // A13: surface local-cache write failures (DB writer gone) — a grayed info
    // item so the user sees events are being dropped and should restart.
    if db_write_failures > 0 {
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, wide("Cache writes failing — restart agent").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    }

    AppendMenuW(menu, MF_STRING, ID_OPEN as usize, wide("Open status page").as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let pause_label = if paused { "Resume tracking" } else { "Pause tracking" };
    AppendMenuW(menu, MF_STRING, ID_PAUSE as usize, wide(pause_label).as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, ID_QUIT as usize, wide("Quit").as_ptr());

    menu
}

/// Build the context menu at the cursor, track it, and run the chosen action.
/// Rebuilt per click so the Pause/Resume label always reflects current state.
/// §21.3: re-entrancy-guarded, verified non-empty, tracked with TPM_RETURNCMD.
unsafe fn show_menu(hwnd: HWND) {
    let ctx_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if ctx_ptr == 0 {
        return;
    }
    let ctx: &TrayCtx = unsafe { &*(ctx_ptr as *const TrayCtx) };

    // §21.3 re-entrancy guard: never track a menu while one is already open —
    // TrackPopupMenu runs a nested modal loop that can re-dispatch a queued tray
    // callback. `swap` returns the previous value; bail if a menu is open.
    if ctx.menu_open.swap(true, Ordering::SeqCst) {
        return;
    }

    let menu = build_menu(ctx.runtime.paused(), ctx.runtime.db_write_failures());
    // §21.3: never track an EMPTY menu — that is the "empty white bar" symptom.
    if menu.is_null() || GetMenuItemCount(menu) <= 0 {
        if !menu.is_null() {
            DestroyMenu(menu);
        }
        ctx.menu_open.store(false, Ordering::SeqCst);
        return;
    }

    let mut pt: POINT = std::mem::zeroed();
    if GetCursorPos(&mut pt) == 0 {
        DestroyMenu(menu);
        ctx.menu_open.store(false, Ordering::SeqCst);
        return;
    }

    // MSDN: the owner window must be foreground before TrackPopupMenu, or the
    // menu won't dismiss on an outside click (and on Windows 11 renders blank).
    // The §21.3 top-level window makes this SetForegroundWindow succeed.
    SetForegroundWindow(hwnd);

    let chosen = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    DestroyMenu(menu);
    // Second half of the MSDN dance: post a benign message so the task switch is
    // finalized and the menu dismisses when the user clicks elsewhere.
    PostMessageW(hwnd, WM_NULL, 0, 0);
    ctx.menu_open.store(false, Ordering::SeqCst);

    match chosen {
        ID_OPEN => setup::open_browser(&format!("http://127.0.0.1:{}/status", ctx.port)),
        ID_PAUSE => {
            // Sticky local pause: the server pause poller won't override it until
            // the user resumes here (server-side pause still wins over resume).
            let now_paused = !ctx.runtime.user_paused();
            ctx.runtime.set_user_paused(now_paused);
        }
        ID_QUIT => {
            let _ = ctx.quit_tx.try_send(()); // wakes main's graceful shutdown
            PostQuitMessage(0); // ends this thread's message loop → icon cleanup
        }
        _ => {} // menu dismissed — nothing to do
    }
}

/// Open the local status page (left-click / double-click on the tray icon).
unsafe fn open_status_page(hwnd: HWND) {
    let ctx_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if ctx_ptr == 0 {
        return;
    }
    let ctx: &TrayCtx = unsafe { &*(ctx_ptr as *const TrayCtx) };
    setup::open_browser(&format!("http://127.0.0.1:{}/status", ctx.port));
}

fn fill_tip(buf: &mut [u16], text: &str) {
    for (slot, ch) in buf.iter_mut().zip(text.encode_utf16()) {
        *slot = ch;
    }
    // Remaining slots stay 0 (terminator + padding).
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_is_not_empty() {
        // §21.3: the popup menu must actually contain items — an empty menu is
        // the "empty white bar" bug. Base menu = Open + separator + Pause +
        // separator + Quit = 5 items.
        unsafe {
            let menu = build_menu(false, 0);
            assert!(!menu.is_null(), "CreatePopupMenu must succeed");
            assert_eq!(GetMenuItemCount(menu), 5, "tray menu must not be empty");
            DestroyMenu(menu);
        }
    }

    #[test]
    fn tray_menu_resumes_label_and_cache_notice() {
        // Paused → the item is still present (label flips to Resume); a cache
        // write failure adds a grayed notice + separator (5 + 2 = 7).
        unsafe {
            let menu = build_menu(true, 3);
            assert!(!menu.is_null());
            assert_eq!(GetMenuItemCount(menu), 7);
            DestroyMenu(menu);
        }
    }
}