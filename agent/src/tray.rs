//! System-tray icon via raw Shell_NotifyIcon FFI (no extra crates — plan §17).
//!
//! A dedicated OS thread owns a hidden message-only window (HWND_MESSAGE parent)
//! and pumps its messages; the tray callback arrives on that thread. Minimal
//! context menu: Open status page / Pause–Resume tracking / Quit. Overhead is
//! zero when idle — the thread blocks in GetMessageW until a real event.
//!
//! Quit signals the async side over an mpsc channel (main.rs selects it next to
//! Ctrl+C) and ends this thread's message loop; `TrayHandle::stop()` does the
//! same from the shutdown path so the icon is always removed cleanly.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::Shell::{
    NOTIFYICONDATAW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow, DispatchMessageW,
    GWLP_USERDATA, GetCursorPos, GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, IDI_APPLICATION, LoadIconW,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, PostMessageW, PostQuitMessage, PostThreadMessageW, RegisterClassExW,
    SetForegroundWindow, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage,
    UnregisterClassW, WNDCLASSEXW, WM_APP, WM_NULL, WM_QUIT, WS_OVERLAPPED,
};

use crate::config::RuntimeFlags;
use crate::setup;

/// Per-window context (leaked once per process — a few dozen bytes).
struct TrayCtx {
    port: u16,
    runtime: Arc<RuntimeFlags>,
    quit_tx: mpsc::Sender<()>,
}

/// Tray callback message id (WM_APP-based; never collides with window messages).
const TRAY_CALLBACK: u32 = WM_APP + 1;
/// The single tray icon's id.
const TRAY_ID: usize = 1;

// Menu item ids (TrackPopupMenu returns the chosen id as i32).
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

    let hwnd = CreateWindowExW(
        0,
        class_w.as_ptr(),
        std::ptr::null(),
        WS_OVERLAPPED,
        0, 0, 0, 0,
        HWND_MESSAGE, // message-only parent → invisible window
        std::ptr::null_mut(),
        hinst,
        std::ptr::null(),
    );
    if hwnd.is_null() {
        eprintln!("[tray] hidden window creation failed — running without a tray icon");
        UnregisterClassW(class_w.as_ptr(), hinst);
        return;
    }

    // Attach the context (port + runtime + quit channel) to the window.
    let ctx = Box::into_raw(Box::new(TrayCtx { port, runtime, quit_tx }));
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

/// Window procedure: handles the tray callback (menu) + default processing.
unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == TRAY_CALLBACK && wparam == TRAY_ID as usize {
        show_menu(hwnd);
        return 0;
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// Build the context menu at the cursor and run the chosen action. Rebuilt per
/// click so the Pause/Resume label always reflects current state.
unsafe fn show_menu(hwnd: HWND) {
    let ctx_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if ctx_ptr == 0 {
        return;
    }
    let ctx: &TrayCtx = unsafe { &*(ctx_ptr as *const TrayCtx) };

    let menu = CreateMenu();
    if menu.is_null() {
        return;
    }

    // A13: surface local-cache write failures (DB writer gone) — a grayed info
    // item so the user sees events are being dropped and should restart.
    if ctx.runtime.db_write_failures() > 0 {
        AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, wide("Cache writes failing — restart agent").as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    }

    AppendMenuW(menu, MF_STRING, ID_OPEN as usize, wide("Open status page").as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let pause_label = if ctx.runtime.paused() { "Resume tracking" } else { "Pause tracking" };
    AppendMenuW(menu, MF_STRING, ID_PAUSE as usize, wide(pause_label).as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, ID_QUIT as usize, wide("Quit").as_ptr());

    let mut pt: POINT = std::mem::zeroed();
    if GetCursorPos(&mut pt) == 0 {
        DestroyMenu(menu);
        return;
    }
    // Foreground + WM_NULL dance so the menu dismisses when clicking elsewhere.
    SetForegroundWindow(hwnd);

    let chosen = TrackPopupMenu(
        menu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    DestroyMenu(menu);
    PostMessageW(hwnd, WM_NULL, 0, 0);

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

fn fill_tip(buf: &mut [u16], text: &str) {
    for (slot, ch) in buf.iter_mut().zip(text.encode_utf16()) {
        *slot = ch;
    }
    // Remaining slots stay 0 (terminator + padding).
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}