// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/explorer/desktop.c
//   Copyright 2006 Alexandre Julliard
//   Copyright 2013 Hans Leidekker for CodeWeavers
// - programs/explorer/systray.c
//   Copyright (C) 2004 Mike Hearn, for CodeWeavers
//   Copyright (C) 2005 Robert Shearman
//   Copyright (C) 2008 Alexandre Julliard
//! Everything that touches the OS: the desktop window, the display-settings restorer, the
//! notification-area window and the hand-off to Wine's explorer.
//!
//! One thread owns every window and runs one message loop. Window procedures never hold a
//! borrow of the state across a call that can send a message back to them (window
//! operations re-enter window procedures); a re-entered procedure that finds the state
//! busy falls back to the default handling.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INVALID_WINDOW_HANDLE, GetLastError, HANDLE,
    HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CDS_GLOBAL, CDS_NORESET, CDS_TYPE, CDS_UPDATEREGISTRY, COLOR_BTNFACE,
    ChangeDisplaySettingsExW, ClientToScreen, DEVMODEW, DISPLAY_DEVICEW, DM_BITSPERPEL,
    DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
    ENUM_DISPLAY_SETTINGS_MODE, EndPaint, EnumDisplayDevicesW, EnumDisplaySettingsExW, FillRect,
    GetSysColorBrush, HDC, InvalidateRect, PAINTSTRUCT, PaintDesktop,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_OPTION_VOLATILE, REG_SZ,
    RRF_RT_REG_SZ, RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::System::StationsAndDesktops::{
    GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, UOI_FLAGS, UOI_NAME,
    USEROBJECTFLAGS,
};
use windows::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateMutexW, CreateProcessW, GetCurrentProcessId,
    GetCurrentThreadId, GetExitCodeProcess, INFINITE, OpenProcess, PROCESS_INFORMATION,
    PROCESS_SYNCHRONIZE, STARTUPINFOW, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    DPI_AWARENESS_PER_MONITOR_AWARE, GetAwarenessFromDpiAwarenessContext,
    GetThreadDpiAwarenessContext, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRect, CS_DBLCLKS, CW_USEDEFAULT, CallWindowProcW, ClipCursor, CreateIcon,
    CreateWindowExW, DI_DEFAULTSIZE, DI_NORMAL, DefWindowProcW, DestroyIcon, DestroyWindow,
    DispatchMessageW, DrawIconEx, GWLP_WNDPROC, GetClientRect, GetDesktopWindow, GetShellWindow,
    GetSystemMetrics, GetWindowThreadProcessId, HICON, HTCLIENT, HWND_MESSAGE, HWND_TOPMOST,
    ICON_BIG, IDC_ARROW, IsWindow, KillTimer, LoadCursorW, MA_NOACTIVATE, MSG,
    MsgWaitForMultipleObjects, PM_REMOVE, PeekMessageW, PostMessageW, PostQuitMessage, QS_ALLINPUT,
    RegisterClassW, SM_CXSMICON, SM_CXVIRTUALSCREEN, SM_CYSMICON, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SendNotifyMessageW, SetCursor, SetTimer,
    SetWindowLongPtrW, SetWindowPos, SetWindowTextW, ShowWindow, WINDOW_EX_STYLE, WM_ACTIVATE,
    WM_APP, WM_CLOSE, WM_COPYDATA, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE,
    WM_NCHITTEST, WM_PAINT, WM_PARENTNOTIFY, WM_PRINTCLIENT, WM_QUIT, WM_RBUTTONDBLCLK,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SETICON, WM_SETTINGCHANGE, WM_SYSCOMMAND,
    WM_TIMER, WM_USER, WNDCLASS_STYLES, WNDCLASSW, WNDPROC, WS_CAPTION, WS_CLIPCHILDREN,
    WS_CLIPSIBLINGS, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_SYSMENU,
};
use windows::core::{GUID, PCWSTR, PWSTR};

use crate::cmdline::{self, Action, Display};
use crate::notify::{self, Tray};

/// User32's desktop window class (`#32769`).
const DESKTOP_CLASS_ATOM: u16 = 32769;
/// Largest WM_COPYDATA a tray request may be (a 256x256 32-bpp icon and its balloon icon
/// fit with room to spare).
const MAX_COPYDATA: usize = 1 << 20;
/// Set in a delegated child's environment: if Wine's explorer cannot be reached that way,
/// the child must not delegate again.
const DELEGATED: &str = "VMMATE_DESKTOP_DELEGATED";
const ICON_BORDER: i32 = 2;
const MIN_SLOTS: i32 = 8;
/// Initial size of a per-icon tray item window in item mode (the presenter moves and sizes it).
const ITEM_INIT_W: i32 = 48;
const ITEM_INIT_H: i32 = 4;
/// Timer ID on the main tray window in item mode to prune icons whose owner process died
/// without sending WM_PARENTNOTIFY.
const TRAY_TIMER_ID: usize = 1;
/// Posted to the tray window: more icon changes came in than one sync takes.
const TRAY_RESYNC: u32 = WM_APP + 1;
const TRAY_TIMER_MS: u32 = 2000;
/// Maximum re-entrant passes of [`tray_sync`] before giving up.
const MAX_SYNC_PASSES: usize = 16;

#[link(name = "user32")]
unsafe extern "system" {
    fn SetShellWindow(hwnd: HWND) -> i32;
}

pub fn ids() -> (u32, u32) {
    // SAFETY: argument-less queries of the calling process and thread.
    unsafe { (GetCurrentProcessId(), GetCurrentThreadId()) }
}

/// An error as its HRESULT (formatting `windows::core::Error` itself would import
/// oleaut32's BSTR functions, and load OLE into this process).
fn hr(e: &windows::core::Error) -> String {
    format!("{:#010x}", e.code().0 as u32)
}

fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

// ---------- log sink ----------

type DbgWrite = unsafe extern "C" fn(*const u8, u32) -> i32;
static DBG_WRITE: OnceLock<Option<DbgWrite>> = OnceLock::new();

fn sink(s: &str) {
    match DBG_WRITE.get().copied().flatten() {
        // Wine's own debug output: the unix stderr, exactly where Wine's traces go.
        // SAFETY: f is ntdll's __wine_dbg_write (init_log), which reads len bytes at the pointer:
        // s's bytes. On the 64-bit targets this crate builds for, "C" is WINAPI's ABI.
        Some(f) => unsafe {
            f(s.as_ptr(), s.len() as u32);
        },
        None => eprint!("{s}"),
    }
}

fn init_log() {
    // SAFETY: the name is a NUL-terminated string alive for the call; the exported symbol is
    // Wine's `int __wine_dbg_write(const char *, unsigned)`, the signature DbgWrite names.
    let f = unsafe {
        GetModuleHandleW(PCWSTR(wz("ntdll.dll").as_ptr()))
            .ok()
            .and_then(|m| GetProcAddress(m, windows::core::s!("__wine_dbg_write")))
            .map(|p| std::mem::transmute::<unsafe extern "system" fn() -> isize, DbgWrite>(p))
    };
    let _ = DBG_WRITE.set(f);
    crate::log::init(std::env::var("WINEDEBUG").ok().as_deref(), sink);
}

// ---------- entry ----------

pub fn main() -> i32 {
    init_log();
    let raw = command_line();
    crate::trace!("main", "command line {raw:?}");
    match cmdline::parse(&raw) {
        Action::Delegate => return delegate(&raw, false),
        Action::ShellWindows => return crate::shellwin::serve_on_demand(),
        Action::Desktop => {}
    }
    let display = cmdline::display(
        std::env::var("VMMATE_DISPLAY").ok().as_deref(),
        reg_string(HKEY_CURRENT_USER, "Software\\Wine\\Drivers", "Graphics").as_deref(),
    );
    if display == Display::Other {
        return delegate(&raw, true);
    }
    serve(display)
}

fn command_line() -> String {
    // SAFETY: GetCommandLineW returns the process's NUL-terminated command line (checked for
    // null), which lives as long as the process.
    unsafe {
        let p = windows::Win32::System::Environment::GetCommandLineW();
        if p.is_null() {
            return String::new();
        }
        String::from_utf16_lossy(p.as_wide())
    }
}

/// The controller registered ShellWindows' on-demand server (crates/vmmate/src/shellwin.rs).
fn shellwindows_on_demand() -> bool {
    reg_string(
        HKEY_LOCAL_MACHINE,
        "Software\\Classes\\CLSID\\{9BA05972-F6A8-11CF-A442-00A0C90A8F39}\\LocalServer32",
        "",
    )
    .is_some_and(|v| v.to_ascii_lowercase().contains("/shellwindows"))
}

fn reg_string(root: HKEY, key: &str, value: &str) -> Option<String> {
    let mut buf = [0u16; 260];
    let mut size = (buf.len() * 2) as u32;
    let (k, v) = (wz(key), wz(value));
    // SAFETY: k and v are NUL-terminated and live for the call; buf has size bytes, the size
    // RegGetValueW is told.
    let r = unsafe {
        RegGetValueW(
            root,
            PCWSTR(k.as_ptr()),
            PCWSTR(v.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if r.is_err() {
        return None;
    }
    let n = (size as usize / 2).min(buf.len());
    let s = &buf[..n];
    let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
    Some(String::from_utf16_lossy(&s[..end]))
}

fn object_name(h: HANDLE) -> Option<String> {
    let mut buf = [0u16; 260];
    let mut need = 0u32;
    // SAFETY: buf is writable for the byte length passed; need is a valid out-pointer.
    unsafe {
        GetUserObjectInformationW(
            h,
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut need),
        )
    }
    .ok()?;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn desktop_name() -> Option<String> {
    // SAFETY: queries the calling thread's own desktop handle (not owned, nothing to close).
    let d = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    object_name(HANDLE(d.0))
}

fn station_visible() -> bool {
    // SAFETY: argument-less query of this process's window station handle (not owned).
    let Ok(ws) = (unsafe { GetProcessWindowStation() }) else {
        return false;
    };
    let mut flags = USEROBJECTFLAGS::default();
    // SAFETY: flags is a writable USEROBJECTFLAGS of exactly the size passed.
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(ws.0),
            UOI_FLAGS,
            Some((&mut flags as *mut USEROBJECTFLAGS).cast()),
            std::mem::size_of::<USEROBJECTFLAGS>() as u32,
            None,
        )
    }
    .is_ok();
    // WSF_VISIBLE
    ok && flags.dwFlags & 1 != 0
}

// ---------- hand-off to Wine's explorer ----------

/// Run Wine's builtin explorer with our command line (same desktop, same environment plus
/// a `WINEDLLOVERRIDES` entry that picks the builtin). ntdll reads the load order from the
/// *unix* environment, which a child inherits from its parent's unix side, not from the
/// Windows block; the engine (CrossOver 26.3 sources, "CW Hack 24717") promotes Windows
/// variables named `__CX_UNIX_<name>` into the child's unix environment, so the override
/// goes there too. `desktop`: we were started for a desktop: return once the child serves
/// it (win32u waits for our input-idle event, so no message wait here: see
/// `wait_desktop_ready`). VMMate's controller avoids this hop for display "desktop"
/// launches (`explorer.exe=b` in the app's environment). Otherwise wait for the child
/// and return its exit code, so whoever started explorer.exe (VMMate's `launch`
/// included) sees it live as long as Wine's explorer does.
fn delegate(raw: &str, desktop: bool) -> i32 {
    if std::env::var_os(DELEGATED).is_some() {
        crate::err!(
            "delegate",
            "Wine's explorer is not reachable (explorer.exe=b did not load the builtin)"
        );
        return 1;
    }
    let mut env: Vec<(String, String)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("WINEDLLOVERRIDES")
                && !k.eq_ignore_ascii_case("__CX_UNIX_WINEDLLOVERRIDES")
        })
        .collect();
    if !desktop && station_visible() {
        // Make sure this desktop has its desktop process before Wine's explorer runs: a
        // desktop process started from the child would inherit the override and be Wine's.
        // SAFETY: argument-less call; only its side effect (starting the desktop process) is wanted.
        let _ = unsafe { GetDesktopWindow() };
    }
    let existing = std::env::var("WINEDLLOVERRIDES").ok();
    let overrides = cmdline::builtin_override(existing.as_deref());
    env.push(("WINEDLLOVERRIDES".into(), overrides.clone()));
    env.push(("__CX_UNIX_WINEDLLOVERRIDES".into(), overrides));
    env.push((DELEGATED.into(), "1".into()));
    let mut block: Vec<u16> = Vec::new();
    for (k, v) in &env {
        block.extend(format!("{k}={v}").encode_utf16());
        block.push(0);
    }
    block.push(0);
    let app = wz("C:\\windows\\system32\\explorer.exe");
    let mut line: Vec<u16> = raw.encode_utf16().chain([0]).collect();
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: app is NUL-terminated, line a writable NUL-terminated buffer (CreateProcessW may
    // modify it), block a UTF-16 environment ending in two NULs (CREATE_UNICODE_ENVIRONMENT);
    // si and pi are valid; all live for the call.
    let r = unsafe {
        CreateProcessW(
            PCWSTR(app.as_ptr()),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT,
            Some(block.as_ptr().cast()),
            PCWSTR::null(),
            &si,
            &mut pi,
        )
    };
    if let Err(e) = r {
        crate::err!("delegate", "cannot start Wine's explorer: {}", hr(&e));
        return 1;
    }
    crate::trace!("delegate", "Wine's explorer pid {:04x}", pi.dwProcessId);
    // SAFETY: pi holds the new process's and thread's handles, owned here and closed once each.
    unsafe {
        let _ = CloseHandle(pi.hThread);
        let code = if desktop {
            wait_desktop_ready(pi.hProcess);
            0
        } else {
            WaitForSingleObject(pi.hProcess, INFINITE);
            let mut c = 0u32;
            let _ = GetExitCodeProcess(pi.hProcess, &mut c);
            c as i32
        };
        let _ = CloseHandle(pi.hProcess);
        code
    }
}

/// Wait (at most 10 s, win32u's own bound) until Wine's explorer serves our desktop, without
/// any message wait. win32u in the process that needs the desktop waits for *our* input-idle
/// event, and every message wait of this process signals it (win32u `wait_message`), so
/// `WaitForInputIdle` on the child here released that process at once: it then made a
/// threadless desktop window with no display driver and exited ("The explorer process
/// failed to start."). Wine's explorer sets the desktop's shell
/// window just before its message loop, after the desktop window and the driver; reading
/// it is a plain server call on this thread's desktop (no desktop window is started for
/// it). Also returns if the child exits. Known limit: Wine's explorer sets no shell window on
/// an invisible window station, on a desktop not named "Default"/"root", or after switching to
/// a registry-configured virtual desktop of another name; there this waits the full 10 s
/// (then win32u goes on as it would after its own timeout). The controller's display
/// "desktop" launches never come here (`explorer.exe=b`).
fn wait_desktop_ready(child: HANDLE) {
    let start = std::time::Instant::now();
    while start.elapsed() < std::time::Duration::from_secs(10) {
        // SAFETY: argument-less query.
        if !unsafe { GetShellWindow() }.0.is_null() {
            crate::trace!("delegate", "Wine's explorer serves the desktop");
            return;
        }
        // SAFETY: child is the caller's open process handle.
        if unsafe { WaitForSingleObject(child, 10) } == WAIT_OBJECT_0 {
            crate::err!(
                "delegate",
                "Wine's explorer exited before it served the desktop"
            );
            return;
        }
    }
    crate::err!(
        "delegate",
        "Wine's explorer did not serve the desktop within 10 s"
    );
}

// ---------- the desktop ----------

struct State {
    desktop: HWND,
    tray: Option<TrayWin>,
    /// A full-screen process whose exit restores the display settings.
    fullscreen: Option<HANDLE>,
}

struct Item {
    owner: u32,
    id: u32,
    hwnd: HWND,
    tip: Vec<u16>,
    icon: Option<HICON>,
}

struct TrayWin {
    hwnd: HWND,
    icons: Tray<HICON>,
    icon_cx: i32,
    icon_cy: i32,
    closed: bool,
    item_mode: bool,
    items: Vec<Item>,
    syncing: bool,
    sync_dirty: bool,
    pending_free: Vec<HICON>,
    timer_on: bool,
}

thread_local! {
    static STATE: RefCell<State> = const {
        RefCell::new(State { desktop: HWND(std::ptr::null_mut()), tray: None, fullscreen: None })
    };
}

static DESKTOP_ORIG: AtomicIsize = AtomicIsize::new(0);

fn serve(display: Display) -> i32 {
    let guid = crate::random_guid();
    let (driver, error) = match display {
        Display::Null => ("null", None),
        // SAFETY: the temporary NUL-terminated name lives until the end of the statement, past the call.
        _ => match unsafe { LoadLibraryW(PCWSTR(wz("winemagic.drv").as_ptr())) } {
            Ok(_) => ("winemagic.drv", None),
            Err(e) => {
                crate::err!("serve", "cannot load winemagic.drv: {}", hr(&e));
                (
                    "winemagic.drv",
                    Some(format!("Cannot load winemagic.drv: {}", hr(&e))),
                )
            }
        },
    };
    publish_driver(guid, driver, error.as_deref());
    crate::trace!(
        "serve",
        "desktop {:?}, display {:032x} driver {driver}",
        desktop_name(),
        guid
    );

    let g = GUID::from_u128(guid);
    let style = WS_POPUP | WS_CLIPSIBLINGS | WS_CLIPCHILDREN;
    // SAFETY: the class is an atom (a pointer-sized integer, as CreateWindowExW allows); the
    // creation parameter points to g, alive for the call (user32 reads the display GUID).
    let desktop = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(DESKTOP_CLASS_ATOM as usize as *const u16),
            PCWSTR::null(),
            style,
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            Some((&g as *const GUID).cast()),
        )
    } {
        Ok(h) => h,
        Err(e) => {
            // Another desktop process won the race for this desktop.
            crate::trace!("serve", "no desktop window: {}", hr(&e));
            return 0;
        }
    };
    // The desktop's HWND_MESSAGE parent, owned here like the desktop window.
    let message = wz("Message");
    // SAFETY: message is a NUL-terminated class name alive for the call.
    if let Err(e) = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(message.as_ptr()),
            PCWSTR::null(),
            style,
            0,
            0,
            100,
            100,
            None,
            None,
            None,
            None,
        )
    } {
        crate::err!("serve", "no message window: {}", hr(&e));
    }
    STATE.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            s.desktop = desktop;
        }
    });
    let orig =
        // SAFETY: desktop is our window; desktop_proc has the WNDPROC signature and lives for the
        // whole program. The previous procedure is kept for chaining.
        unsafe { SetWindowLongPtrW(desktop, GWLP_WNDPROC, desktop_proc as *const () as isize) };
    DESKTOP_ORIG.store(orig, Ordering::Relaxed);
    // SAFETY: desktop is our window; plain integer arguments; ClipCursor(None) releases any clip.
    unsafe {
        let _ = SetWindowPos(
            desktop,
            None,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
            SWP_SHOWWINDOW,
        );
        let _ = ClipCursor(None);
    }
    init_display_settings();
    if PERF_SCALED.load(Ordering::Relaxed) {
        // performance mode changed the mode: the desktop window covers the scaled screen
        // SAFETY: desktop is our window; plain integer arguments.
        unsafe {
            let _ = SetWindowPos(
                desktop,
                None,
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
                SWP_SHOWWINDOW,
            );
        }
    }
    // The notification area and the shell window belong to the interactive desktop; a
    // sandbox desktop (Chromium/Firefox: an invisible window station) needs neither.
    if station_visible() {
        init_tray();
        crate::appbar_sys::init();
        if desktop_name().is_some_and(|n| n == "Default") {
            // SAFETY: desktop is our live window; user32's SetShellWindow takes an HWND (declared above).
            unsafe { SetShellWindow(desktop) };
            // ShellWindows is started by COM on demand when the controller registered
            // `explorer.exe /shellwindows` as its LocalServer32: registering it here made
            // combase start RpcSs on every desktop (+~19 ms to the first window). Without that
            // entry (an older controller, VMMATE_SHELLWINDOWS=eager) the desktop serves it.
            if !shellwindows_on_demand() {
                crate::shellwin::start();
            }
        }
    }
    crate::trace!("serve", "message loop on desktop {:?}", desktop.0);
    run_loop();
    crate::trace!("serve", "desktop closed");
    0
}

/// Name the desktop's display driver where every process of the desktop looks for it
/// (`HKLM\...\Control\Video\{guid}\0000`, volatile), as Wine's explorer does.
fn publish_driver(guid: u128, driver: &str, error: Option<&str>) {
    let key = wz(&crate::video_key(guid));
    let mut h = HKEY::default();
    // SAFETY: key is a NUL-terminated path alive for the call; h is a valid out-pointer.
    let r = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut h,
            None,
        )
    };
    if r.is_err() {
        crate::err!("publish_driver", "cannot create the video key: {r:?}");
        return;
    }
    let (name, data) = match error {
        None => ("GraphicsDriver", driver),
        Some(e) => ("DriverError", e),
    };
    let v: Vec<u8> = data
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let n = wz(name);
    // SAFETY: h is the key opened above (closed once here); n is NUL-terminated and v the value's
    // bytes, both alive for the call.
    unsafe {
        let r = RegSetValueExW(h, PCWSTR(n.as_ptr()), None, REG_SZ, Some(&v));
        if r.is_err() {
            crate::err!("publish_driver", "cannot set {name}: {r:?}");
        }
        let _ = RegCloseKey(h);
    }
}

/// The message loop: messages for every window of this thread, and the exit of a
/// full-screen process whose display mode must be undone.
fn run_loop() {
    let mut msg = MSG::default();
    loop {
        // SAFETY: msg is a writable MSG.
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            if msg.message == WM_QUIT {
                return;
            }
            // SAFETY: msg was just filled by PeekMessageW.
            unsafe { DispatchMessageW(&msg) };
        }
        let fs = STATE.with(|s| s.try_borrow().ok().and_then(|s| s.fullscreen));
        let handles: Vec<HANDLE> = fs.into_iter().collect();
        // SAFETY: handles holds the open full-screen process handle, if any; it outlives the call.
        let r = unsafe {
            MsgWaitForMultipleObjects(
                (!handles.is_empty()).then_some(&handles[..]),
                false,
                INFINITE,
                QS_ALLINPUT,
            )
        };
        if fs.is_some() && r == WAIT_OBJECT_0 {
            crate::trace!(
                "run_loop",
                "full-screen process exited: restoring display settings"
            );
            // SAFETY: null device and mode: restore every display's registry mode; no pointers passed.
            unsafe {
                ChangeDisplaySettingsExW(PCWSTR::null(), None, None, CDS_TYPE(0), None);
            }
            STATE.with(|s| {
                if let Ok(mut s) = s.try_borrow_mut()
                    && let Some(h) = s.fullscreen.take()
                {
                    // SAFETY: h is the full-screen process handle just taken out of the state: closed once.
                    unsafe {
                        let _ = CloseHandle(h);
                    }
                }
            });
        }
    }
}

unsafe extern "system" fn desktop_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            // wineserver: the desktop's last user is gone.
            // SAFETY: no pointers; posts WM_QUIT to this thread.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        WM_SYSCOMMAND => {
            // SC_CLOSE on the desktop would log off (Wine's explorer): an application of
            // the environment does not get that through the desktop window.
            if wp.0 & 0xfff0 == 0xf060 {
                return LRESULT(0);
            }
        }
        WM_SETCURSOR => {
            // SAFETY: IDC_ARROW is a system cursor id; SetCursor takes the shared cursor it returns.
            unsafe {
                if let Ok(c) = LoadCursorW(None, IDC_ARROW) {
                    SetCursor(Some(c));
                }
            }
            return LRESULT(1);
        }
        WM_NCHITTEST => return LRESULT(HTCLIENT as isize),
        WM_ERASEBKGND => {
            // SAFETY: WM_ERASEBKGND's wParam is the device context to paint, valid during the message.
            unsafe {
                let _ = PaintDesktop(HDC(wp.0 as *mut c_void));
            }
            return LRESULT(1);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            // SAFETY: hwnd is the window being painted; ps is filled by BeginPaint and handed back
            // to EndPaint; hdc is used in between.
            unsafe {
                let hdc = BeginPaint(hwnd, &mut ps);
                let _ = PaintDesktop(hdc);
                let _ = EndPaint(hwnd, &ps);
            }
            return LRESULT(0);
        }
        // No wallpaper: nothing to reload.
        WM_SETTINGCHANGE => return LRESULT(0),
        WM_PARENTNOTIFY => {
            if wp.0 & 0xffff == WM_DESTROY as usize {
                tray_owner_gone(lp.0 as u32);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    let orig = DESKTOP_ORIG.load(Ordering::Relaxed);
    if orig == 0 {
        // SAFETY: forwards this window procedure's own arguments.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    // SAFETY: orig is the non-zero previous window procedure SetWindowLongPtrW returned; WNDPROC
    // is an Option of a function pointer, so a non-zero isize is its Some.
    let orig: WNDPROC = unsafe { std::mem::transmute::<isize, WNDPROC>(orig) };
    // SAFETY: chains to the class's original procedure with this procedure's own arguments.
    unsafe { CallWindowProcW(orig, hwnd, msg, wp, lp) }
}

// ---------- display-settings restorer ----------

/// Performance mode set the first display's mode (the desktop window is resized to it).
static PERF_SCALED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The mode a performance-mode session renders at on display `name` whose current mode is
/// `native` (`VMMATE_PERFMODE` spatial or interp in this process's environment: the launch that
/// started the session): the listed mode `vmmate_perfmode::perfmode_mode` picks, at
/// the native depth. None: not in performance mode, or no such mode (logged).
fn perfmode_mode(name: PCWSTR, native: &DEVMODEW) -> Option<DEVMODEW> {
    use vmmate_perfmode::{Perf, PerfMode};
    let perf = Perf::current();
    if !matches!(perf.mode, PerfMode::Spatial | PerfMode::Interp) {
        return None;
    }
    let mut sizes = Vec::new();
    for n in 0..4096u32 {
        let mut m = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // SAFETY: name is the caller's NUL-terminated device name, m a sized DEVMODEW.
        let ok = unsafe {
            EnumDisplaySettingsExW(
                name,
                ENUM_DISPLAY_SETTINGS_MODE(n),
                &mut m,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
        };
        if !ok.as_bool() {
            break;
        }
        if m.dmBitsPerPel == native.dmBitsPerPel || m.dmBitsPerPel == 0 {
            sizes.push((m.dmPelsWidth, m.dmPelsHeight));
        }
    }
    let native_size = (native.dmPelsWidth, native.dmPelsHeight);
    let Some((w, h)) = vmmate_perfmode::perfmode_mode(&sizes, native_size, perf.scale_percent)
    else {
        crate::err!(
            "init_display_settings",
            "performance mode: no {} % mode of {}x{} listed: native",
            perf.scale_percent,
            native_size.0,
            native_size.1
        );
        return None;
    };
    let got = u64::from(w) * 100 / u64::from(native_size.0.max(1));
    if got + 2 < u64::from(perf.scale_percent) {
        // an engine without the preset's mode (patch 0255 before 59 % was listed): the session
        // renders smaller than its label says; the record's scale is the launch's
        crate::err!(
            "init_display_settings",
            "performance mode: no {} % mode of {}x{}: {}x{} ({got} %) instead",
            perf.scale_percent,
            native_size.0,
            native_size.1,
            w,
            h
        );
    }
    let mut m = *native;
    m.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL;
    m.dmPelsWidth = w;
    m.dmPelsHeight = h;
    Some(m)
}

/// Store every display's current mode in the registry (what "restore" goes back to) and
/// start the restorer window win32u tells about full-screen mode changes.
fn init_display_settings() {
    let mut i = 0;
    loop {
        let mut dev = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: dev is a writable DISPLAY_DEVICEW with cb set to its size.
        if !unsafe { EnumDisplayDevicesW(PCWSTR::null(), i, &mut dev, 0) }.as_bool() {
            break;
        }
        i += 1;
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let name = PCWSTR(dev.DeviceName.as_ptr());
        // SAFETY: name points into dev.DeviceName (NUL-terminated by EnumDisplayDevicesW), alive
        // across both calls; mode is a DEVMODEW with dmSize set.
        unsafe {
            if !EnumDisplaySettingsExW(
                name,
                ENUM_CURRENT_SETTINGS,
                &mut mode,
                ENUM_DISPLAY_SETTINGS_FLAGS(0),
            )
            .as_bool()
            {
                crate::err!("init_display_settings", "no current mode for display {i}");
                continue;
            }
            // performance mode (docs/designs/perfmode.md): the session's first display renders
            // at the scaled mode from the start (stored as its registry mode and applied now)
            let scaled = (i == 1).then(|| perfmode_mode(name, &mode)).flatten();
            let flags = if scaled.is_some() {
                CDS_GLOBAL | CDS_UPDATEREGISTRY
            } else {
                CDS_GLOBAL | CDS_UPDATEREGISTRY | CDS_NORESET
            };
            let target = scaled.unwrap_or(mode);
            let r = ChangeDisplaySettingsExW(name, Some(&target), None, flags, None);
            if let Some(m) = scaled {
                PERF_SCALED.store(r.0 == 0, Ordering::Relaxed);
                crate::err!(
                    "init_display_settings",
                    "performance mode: display {i} renders at {}x{} of {}x{} ({})",
                    m.dmPelsWidth,
                    m.dmPelsHeight,
                    mode.dmPelsWidth,
                    mode.dmPelsHeight,
                    r.0
                );
            }
            if r.0 != 0 {
                crate::err!(
                    "init_display_settings",
                    "cannot store display {i}'s mode: {}",
                    r.0
                );
            }
        }
    }
    // One restorer per wineserver, as Wine's (another desktop process may already run it).
    let mutex = wz("__wine_display_settings_restorer_mutex");
    // SAFETY: mutex is a NUL-terminated name alive for the call. The handle is deliberately kept
    // open for the life of the process (it marks the restorer as running).
    match unsafe { CreateMutexW(None, true, PCWSTR(mutex.as_ptr())) } {
        // SAFETY: reads this thread's last-error value.
        Ok(_) if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS => return,
        Ok(_) => {}
        Err(e) => {
            crate::err!("init_display_settings", "restorer mutex: {}", hr(&e));
            return;
        }
    }
    let class = wz("__wine_display_settings_restorer");
    if let Err(e) = register_class(&class, restorer_proc, None, WNDCLASS_STYLES(0)) {
        crate::err!("init_display_settings", "restorer class: {}", hr(&e));
        return;
    }
    // SAFETY: class is a NUL-terminated class name registered above, alive for the call.
    if let Err(e) = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR::null(),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            None,
            None,
        )
    } {
        crate::err!("init_display_settings", "restorer window: {}", hr(&e));
    }
}

fn register_class(
    name: &[u16],
    proc_: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    cursor: Option<windows::Win32::UI::WindowsAndMessaging::HCURSOR>,
    style: WNDCLASS_STYLES,
) -> windows::core::Result<()> {
    let wc = WNDCLASSW {
        lpfnWndProc: Some(proc_),
        lpszClassName: PCWSTR(name.as_ptr()),
        hInstance: HINSTANCE::default(),
        hCursor: cursor.unwrap_or_default(),
        style,
        ..Default::default()
    };
    // SAFETY: wc is fully initialised; the class name pointer is the caller's NUL-terminated
    // name, alive for the call (RegisterClassW copies it).
    if unsafe { RegisterClassW(&wc) } == 0 {
        return Err(windows::core::Error::from_thread());
    }
    Ok(())
}

unsafe extern "system" fn restorer_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_USER {
        // win32u after a mode change: lp is the full-screen process (0: none).
        let pid = lp.0 as u32;
        crate::trace!("restorer_proc", "full-screen process {pid:04x}");
        let new = if pid != 0 {
            // SAFETY: no pointers; the handle returned is owned and closed when replaced.
            unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ok()
        } else {
            None
        };
        let old = STATE.with(|s| match s.try_borrow_mut() {
            Ok(mut s) => std::mem::replace(&mut s.fullscreen, new),
            Err(_) => new,
        });
        if let Some(h) = old {
            // SAFETY: h is the previous full-screen process handle, owned and closed once.
            unsafe {
                let _ = CloseHandle(h);
            }
        }
        return LRESULT(0);
    }
    // SAFETY: forwards this window procedure's own arguments.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

// ---------- notification area ----------

/// Run `f` with this thread in per-monitor-v2 DPI awareness so item windows and screen
/// coordinates use physical pixels, restoring the previous context afterwards if the thread
/// was not already per-monitor aware.
fn with_per_monitor_dpi<R>(f: impl FnOnce() -> R) -> R {
    // SAFETY: queries and updates this thread's DPI awareness context; no pointers are
    // dereferenced. A non-null return value from SetThreadDpiAwarenessContext is a valid
    // previous context handle (note: -1 is DPI_AWARENESS_CONTEXT_UNAWARE, valid).
    let prev: Option<DPI_AWARENESS_CONTEXT> = unsafe {
        let cur = GetThreadDpiAwarenessContext();
        if GetAwarenessFromDpiAwarenessContext(cur) == DPI_AWARENESS_PER_MONITOR_AWARE {
            None
        } else {
            let old = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            (!old.0.is_null()).then_some(old)
        }
    };
    let out = f();
    if let Some(old) = prev {
        // SAFETY: `old` is the valid context handle returned by SetThreadDpiAwarenessContext.
        unsafe {
            let _ = SetThreadDpiAwarenessContext(old);
        }
    }
    out
}

fn init_tray() {
    let item_mode = notify::items_on(
        std::env::var("VMMATE_PRESENTED").ok().as_deref(),
        std::env::var("VMMATE_DESKTOP_TRAY").ok().as_deref(),
    );
    let class = wz("Shell_TrayWnd");
    // SAFETY: IDC_ARROW is a system cursor id (shared cursor, never destroyed).
    let cursor = unsafe { LoadCursorW(None, IDC_ARROW) }.ok();
    if let Err(e) = register_class(&class, tray_proc, cursor, CS_DBLCLKS) {
        crate::err!("init_tray", "tray class: {}", hr(&e));
        return;
    }
    // SAFETY: plain metric query.
    let icon_cx = unsafe { GetSystemMetrics(SM_CXSMICON) } + 2 * ICON_BORDER;
    // SAFETY: plain metric query.
    let icon_cy = unsafe { GetSystemMetrics(SM_CYSMICON) } + 2 * ICON_BORDER;
    let (w, h) = tray_size(icon_cx, icon_cy, 0);
    let title = wz("");
    // SAFETY: class and title are NUL-terminated strings alive for the call.
    let hwnd = match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR(title.as_ptr()),
            WS_CAPTION | WS_SYSMENU,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            w,
            h,
            None,
            None,
            None,
            None,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            crate::err!("init_tray", "tray window: {}", hr(&e));
            return;
        }
    };
    STATE.with(|s| {
        if let Ok(mut s) = s.try_borrow_mut() {
            s.tray = Some(TrayWin {
                hwnd,
                icons: Tray::default(),
                icon_cx,
                icon_cy,
                closed: false,
                item_mode,
                items: Vec::new(),
                syncing: false,
                sync_dirty: false,
                pending_free: Vec::new(),
                timer_on: false,
            });
        }
    });
}

/// Outer size of the tray window for `shown` icons (at least MIN_SLOTS wide).
fn tray_size(icon_cx: i32, icon_cy: i32, shown: usize) -> (i32, i32) {
    let slots = (shown as i32).max(MIN_SLOTS);
    let mut r = RECT {
        left: 0,
        top: 0,
        right: icon_cx.saturating_mul(slots),
        bottom: icon_cy,
    };
    // SAFETY: r is a writable RECT.
    unsafe {
        let _ = AdjustWindowRect(&mut r, WS_CAPTION, false);
    }
    (r.right - r.left, r.bottom - r.top)
}

/// Show / resize / hide the tray window after a change. Called with the state released.
fn tray_layout(hwnd: HWND, icon_cx: i32, icon_cy: i32, shown: usize, closed: bool) {
    // SAFETY: hwnd is the tray window this thread created; no pointers besides None.
    unsafe {
        if shown == 0 || closed {
            let _ = ShowWindow(hwnd, SW_HIDE);
        } else {
            let (w, h) = tray_size(icon_cx, icon_cy, shown);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                w,
                h,
                SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            );
        }
        let _ = InvalidateRect(Some(hwnd), None, true);
    }
}

/// Reconcile the per-icon item windows (and the dead-owner poll timer) with the tray table
/// in item mode. Never holds the `STATE` borrow across any window call; re-entrant calls mark
/// dirty and defer their freed icons to the outer pass.
fn tray_sync(mut freed: Vec<HICON>) {
    let entered = STATE.with(|s| {
        let Ok(mut s) = s.try_borrow_mut() else {
            return false;
        };
        let Some(t) = s.tray.as_mut() else {
            return false;
        };
        if !t.item_mode {
            return false;
        }
        if t.syncing {
            t.sync_dirty = true;
            t.pending_free.append(&mut freed);
            return false;
        }
        t.syncing = true;
        t.sync_dirty = false;
        true
    });
    if !entered {
        destroy_icons(freed);
        return;
    }

    let class = wz("Shell_TrayWnd");
    for _ in 0..MAX_SYNC_PASSES {
        let plan = STATE.with(|s| {
            let Ok(mut s) = s.try_borrow_mut() else {
                return None;
            };
            let t = s.tray.as_mut()?;
            t.sync_dirty = false;
            let want: Vec<(u32, u32, Vec<u16>, Option<HICON>)> = t
                .icons
                .shown()
                .take(notify::MAX_ITEMS)
                .map(|i| (i.owner, i.id, i.tip.clone(), i.image))
                .collect();
            let want_timer = !t.icons.is_empty();
            let timer_change = (want_timer != t.timer_on).then_some((t.hwnd, want_timer));
            t.timer_on = want_timer;

            let mut to_destroy = Vec::new();
            let mut to_retitle = Vec::new();
            let mut to_reicon = Vec::new();
            let mut kept = Vec::with_capacity(t.items.len());
            for mut item in t.items.drain(..) {
                if let Some((_, _, tip, icon)) = want
                    .iter()
                    .find(|(o, id, _, _)| *o == item.owner && *id == item.id)
                {
                    if item.tip != *tip {
                        item.tip = tip.clone();
                        to_retitle.push((item.hwnd, tip.clone()));
                    }
                    if item.icon != *icon {
                        item.icon = *icon;
                        to_reicon.push((item.hwnd, *icon));
                    }
                    kept.push(item);
                } else {
                    to_destroy.push(item.hwnd);
                }
            }
            t.items = kept;

            let mut to_create = Vec::new();
            for (owner, id, tip, icon) in want {
                if !t.items.iter().any(|i| i.owner == owner && i.id == id) {
                    to_create.push((owner, id, tip, icon));
                }
            }
            Some((timer_change, to_destroy, to_retitle, to_reicon, to_create))
        });

        let Some((timer_change, to_destroy, to_retitle, to_reicon, to_create)) = plan else {
            break;
        };

        if let Some((main_hwnd, on)) = timer_change {
            if on {
                // SAFETY: main_hwnd is our tray window; no callback pointer (WM_TIMER goes to
                // tray_proc).
                let ok = unsafe { SetTimer(Some(main_hwnd), TRAY_TIMER_ID, TRAY_TIMER_MS, None) };
                if ok == 0 {
                    STATE.with(|s| {
                        if let Ok(mut s) = s.try_borrow_mut()
                            && let Some(t) = s.tray.as_mut()
                        {
                            t.timer_on = false;
                        }
                    });
                }
            } else {
                // SAFETY: main_hwnd is our tray window with TRAY_TIMER_ID started above.
                unsafe {
                    let _ = KillTimer(Some(main_hwnd), TRAY_TIMER_ID);
                }
            }
        }

        for hwnd in to_destroy {
            // SAFETY: hwnd is an item window this thread created and just removed from items.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }

        for (hwnd, tip) in to_retitle {
            let title = notify::item_title(&tip);
            // SAFETY: hwnd is our live item window; title is NUL-terminated and outlives the call.
            unsafe {
                let _ = SetWindowTextW(hwnd, PCWSTR(title.as_ptr()));
            }
        }

        for (hwnd, icon) in to_reicon {
            let lp = icon.map_or(0isize, |h| h.0 as isize);
            // SAFETY: hwnd is our own window; WM_SETICON takes ICON_BIG and an HICON (or 0).
            unsafe {
                let _ = SendMessageW(
                    hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(lp)),
                );
            }
        }

        if !to_create.is_empty() {
            let created: Vec<Item> = with_per_monitor_dpi(|| {
                let mut out = Vec::with_capacity(to_create.len());
                for (owner, id, tip, icon) in to_create {
                    let title = notify::item_title(&tip);
                    // SAFETY: class and title are NUL-terminated strings alive for the call.
                    let hwnd = match unsafe {
                        CreateWindowExW(
                            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                            PCWSTR(class.as_ptr()),
                            PCWSTR(title.as_ptr()),
                            WS_POPUP,
                            0,
                            0,
                            ITEM_INIT_W,
                            ITEM_INIT_H,
                            None,
                            None,
                            None,
                            None,
                        )
                    } {
                        Ok(h) => h,
                        Err(e) => {
                            crate::err!("tray", "item window: {}", hr(&e));
                            continue;
                        }
                    };
                    if let Some(h) = icon {
                        // SAFETY: hwnd is our own window; h is a live HICON owned by the tray table.
                        unsafe {
                            let _ = SendMessageW(
                                hwnd,
                                WM_SETICON,
                                Some(WPARAM(ICON_BIG as usize)),
                                Some(LPARAM(h.0 as isize)),
                            );
                        }
                    }
                    // SAFETY: hwnd is our own window; HWND_TOPMOST keeps it in the topmost band.
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            Some(HWND_TOPMOST),
                            0,
                            0,
                            ITEM_INIT_W,
                            ITEM_INIT_H,
                            SWP_NOACTIVATE | SWP_SHOWWINDOW,
                        );
                    }
                    out.push(Item {
                        owner,
                        id,
                        hwnd,
                        tip,
                        icon,
                    });
                }
                out
            });
            if !created.is_empty() {
                STATE.with(|s| {
                    if let Ok(mut s) = s.try_borrow_mut()
                        && let Some(t) = s.tray.as_mut()
                    {
                        t.items.extend(created);
                    }
                });
            }
        }

        let dirty = STATE.with(|s| {
            s.try_borrow()
                .ok()
                .and_then(|s| s.tray.as_ref().map(|t| t.sync_dirty))
                .unwrap_or(false)
        });
        if !dirty {
            break;
        }
    }

    let extra = STATE.with(|s| {
        let Ok(mut s) = s.try_borrow_mut() else {
            return Vec::new();
        };
        let Some(t) = s.tray.as_mut() else {
            return Vec::new();
        };
        t.syncing = false;
        if t.sync_dirty {
            // Changes kept coming in: go on from the message loop. The replaced icons stay until
            // then, because an item window may still show one of them.
            t.sync_dirty = false;
            // SAFETY: a posted message without pointers to this thread's own window.
            let posted = unsafe { PostMessageW(Some(t.hwnd), TRAY_RESYNC, WPARAM(0), LPARAM(0)) };
            if posted.is_ok() {
                return Vec::new();
            }
        }
        std::mem::take(&mut t.pending_free)
    });
    raise_tray();
    destroy_icons(freed);
    destroy_icons(extra);
}

/// Apply a tray table change to the UI (classic tray layout or item-mode sync) and then
/// destroy the icons no longer in use (so item windows receive their new icon before the
/// old HICON is destroyed).
fn tray_update(freed: Vec<HICON>) {
    let classic = STATE.with(|s| {
        let s = s.try_borrow().ok()?;
        let t = s.tray.as_ref()?;
        (!t.item_mode).then(|| {
            (
                t.hwnd,
                t.icon_cx,
                t.icon_cy,
                t.icons.shown_count(),
                t.closed,
            )
        })
    });
    match classic {
        Some((hwnd, cx, cy, shown, closed)) => {
            destroy_icons(freed);
            tray_layout(hwnd, cx, cy, shown, closed);
        }
        None => tray_sync(freed),
    }
}

/// Keep the hidden tray window the first `Shell_TrayWnd` in Z order: a program's
/// `FindWindow("Shell_TrayWnd")` means the taskbar, never one icon's window.
fn raise_tray() {
    let main = STATE.with(|s| {
        let s = s.try_borrow().ok()?;
        let t = s.tray.as_ref()?;
        (t.item_mode && !t.items.is_empty()).then_some(t.hwnd)
    });
    if let Some(hwnd) = main {
        // SAFETY: hwnd is the tray window this thread created; it stays hidden.
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

/// Remove icons whose owner window died without sending WM_PARENTNOTIFY (e.g. a killed
/// process) and sync the item windows.
fn tray_timer() {
    let owners = STATE.with(|s| {
        let Ok(s) = s.try_borrow() else {
            return Vec::new();
        };
        let Some(t) = s.tray.as_ref().filter(|t| t.item_mode) else {
            return Vec::new();
        };
        t.icons.owners()
    });
    if owners.is_empty() {
        return;
    }
    // SAFETY: IsWindow accepts any handle value and only queries whether it is a live window.
    let dead: Vec<u32> = owners
        .into_iter()
        .filter(|&o| !unsafe { IsWindow(Some(HWND(o as i32 as isize as *mut c_void))) }.as_bool())
        .collect();
    if dead.is_empty() {
        return;
    }
    let freed: Vec<HICON> = STATE.with(|s| {
        let Ok(mut s) = s.try_borrow_mut() else {
            return Vec::new();
        };
        let Some(t) = s.tray.as_mut() else {
            return Vec::new();
        };
        dead.into_iter()
            .flat_map(|o| t.icons.remove_owner(o))
            .collect()
    });
    tray_update(freed);
}

fn is_item_window(hwnd: HWND) -> bool {
    STATE.with(|s| {
        s.try_borrow()
            .ok()
            .and_then(|s| s.tray.as_ref().map(|t| t.item_mode && hwnd != t.hwnd))
            .unwrap_or(false)
    })
}

fn destroy_icons(icons: Vec<HICON>) {
    for i in icons {
        // SAFETY: i is an icon CreateIcon made that the tray table gave back: destroyed once.
        unsafe {
            let _ = DestroyIcon(i);
        }
    }
}

/// Apply one `Shell_NotifyIcon` request (WM_COPYDATA to the tray window).
fn tray_copydata(source: usize, cds: *const COPYDATASTRUCT) -> bool {
    if cds.is_null() {
        return false;
    }
    // SAFETY: cds is WM_COPYDATA's non-null lParam, valid for the duration of the message.
    let cds = unsafe { &*cds };
    let len = cds.cbData as usize;
    if cds.lpData.is_null() || len == 0 || len > MAX_COPYDATA {
        return false;
    }
    // SAFETY: lpData is non-null and holds cbData bytes (WM_COPYDATA's contract), valid during
    // the message; len is cbData, checked above.
    let data = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, len) };
    let req = match notify::parse(cds.dwData, data) {
        Ok(r) => r,
        Err(e) => {
            crate::trace!("tray", "bad request {} from {source:#x}: {e:?}", cds.dwData);
            return false;
        }
    };
    crate::trace!(
        "tray",
        "NIM {} owner {:#x} id {} flags {:#x}",
        req.msg,
        req.owner,
        req.id,
        req.flags
    );
    // Clicks are sent to the owner: one of this thread's own windows would get them as calls of
    // its window procedure with made-up values.
    let owner = HWND(req.owner as i32 as isize as *mut c_void);
    // SAFETY: takes any handle value; no process id is asked for.
    let thread = unsafe { GetWindowThreadProcessId(owner, None) };
    if thread == 0 || thread == ids().1 {
        return false; // no window (or every one: HWND_BROADCAST), or our own
    }
    let item_mode = STATE.with(|s| {
        s.try_borrow()
            .ok()
            .and_then(|s| s.tray.as_ref().map(|t| t.item_mode))
            .unwrap_or(false)
    });
    let make = |b: &notify::IconBits| -> Option<HICON> {
        if item_mode && b.bpp == 1 {
            // In item mode, winemagic's glue only reports icons that have a colour bitmap:
            // promote monochrome (1 bpp) icons to 32-bpp BGRA with their 1-bpp AND mask.
            let img = b.colour_32(data)?;
            // SAFETY: img.mask holds height rows of a 1-bpp bitmap and img.color height rows
            // of a 32-bpp bitmap (colour_32 checked width/height in 1..=256 and exact sizes);
            // both buffers outlive the call, which only reads them.
            return unsafe {
                CreateIcon(
                    None,
                    b.width as i32,
                    b.height as i32,
                    1,
                    32,
                    img.mask.as_ptr(),
                    img.color.as_ptr(),
                )
            }
            .ok();
        }
        // CreateIcon reads rows padded to 16 bits, more than the request carries for some
        // widths: copy the bits into buffers of exactly that size first.
        let img = b.image(data)?;
        // SAFETY: img.mask holds height rows of a 1-bpp bitmap and img.color height rows of a
        // bpp bitmap, each row padded to 16 bits: exactly what CreateIcon (CreateBitmap) reads
        // for this width and height, one plane and this bpp (IconBits::image checked them:
        // 1..=256 pixels per side, planes 1, bpp one of 1/4/8/16/24/32; for bpp 1, a
        // monochrome icon, CreateIcon reads both as `height` rows of 1 bpp and stacks them).
        // Both buffers outlive the call, which only reads them.
        unsafe {
            CreateIcon(
                None,
                b.width as i32,
                b.height as i32,
                b.planes as u8,
                b.bpp as u8,
                img.mask.as_ptr(),
                img.color.as_ptr(),
            )
        }
        .ok()
    };
    // Build the image before borrowing the state (CreateIcon sends no message, but keep
    // the rule simple: no OS call under the borrow except the table update).
    let image = req.icon.as_ref().and_then(make);
    let mut image = Some(image);
    let out = STATE.with(|s| {
        let mut s = s.try_borrow_mut().ok()?;
        let t = s.tray.as_mut()?;
        let (ok, freed) = t.icons.apply(&req, |_| image.take().flatten());
        Some((ok, freed))
    });
    // An image the table did not take (failed add, no icon flag) is ours to free.
    destroy_icons(image.into_iter().flatten().collect());
    match out {
        Some((ok, freed)) => {
            tray_update(freed);
            ok
        }
        None => false,
    }
}

/// A window was destroyed (desktop WM_PARENTNOTIFY): drop its icons.
fn tray_owner_gone(owner: u32) {
    let freed = STATE.with(|s| {
        let mut s = s.try_borrow_mut().ok()?;
        let t = s.tray.as_mut()?;
        let had = t.icons.owners().contains(&owner);
        let freed = t.icons.remove_owner(owner);
        let changed = if t.item_mode {
            had
        } else {
            !freed.is_empty() || t.icons.shown_count() > 0
        };
        changed.then_some(freed)
    });
    if let Some(freed) = freed {
        tray_update(freed);
    }
}

fn tray_paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: hwnd is the window being painted; ps is writable and handed back to EndPaint.
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    tray_draw(hwnd, hdc);
    // SAFETY: ps came from BeginPaint on the same window.
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}

/// Draw the shown icons, left to right (WM_PAINT, and WM_PRINTCLIENT for in-process
/// captures).
fn tray_draw(hwnd: HWND, hdc: HDC) {
    // SAFETY: plain metric queries.
    let (sx, sy) = unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) };
    // Copy what to draw out of the state; DrawIconEx sends no message to this window.
    let icons: Vec<(i32, HICON)> = STATE.with(|s| {
        let Ok(s) = s.try_borrow() else {
            return Vec::new();
        };
        let Some(t) = s.tray.as_ref() else {
            return Vec::new();
        };
        t.icons
            .shown()
            .enumerate()
            .filter_map(|(i, ic)| Some((i as i32 * t.icon_cx, *ic.image.as_ref()?)))
            .collect()
    });
    let mut rc = RECT::default();
    // SAFETY: rc is a writable RECT; hdc is the caller's device context for hwnd; the brush is a
    // shared system brush.
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
        let _ = FillRect(hdc, &rc, GetSysColorBrush(COLOR_BTNFACE));
    }
    let cy = rc.bottom - rc.top;
    for (x, icon) in icons {
        // SAFETY: hdc is the caller's device context; icon is a live icon the tray table owns (not
        // destroyed while this thread draws).
        unsafe {
            let _ = DrawIconEx(
                hdc,
                x + ICON_BORDER,
                (cy - sy) / 2,
                icon,
                sx,
                sy,
                0,
                None,
                DI_DEFAULTSIZE | DI_NORMAL,
            );
        }
    }
}

/// A mouse message on the tray window: tell the icon under the pointer's owner.
fn tray_mouse(hwnd: HWND, msg: u32, lp: LPARAM) {
    let x = (lp.0 & 0xffff) as u16 as i16 as i32;
    let y = ((lp.0 >> 16) & 0xffff) as u16 as i16 as i32;
    let item_key: Option<(u32, u32)> = STATE.with(|s| {
        let s = s.try_borrow().ok()?;
        let t = s.tray.as_ref()?;
        (t.item_mode && hwnd != t.hwnd)
            .then(|| {
                t.items
                    .iter()
                    .find(|i| i.hwnd == hwnd)
                    .map(|i| (i.owner, i.id))
            })
            .flatten()
    });
    let mut pt = POINT { x, y };
    if item_key.is_some() {
        // The leftmost client column (x == 0) is inert: the presenter clicks there to close an
        // open menu without notifying the owner.
        if x <= 0 {
            return;
        }
        with_per_monitor_dpi(|| {
            // SAFETY: pt is a writable POINT; hwnd is our live item window.
            unsafe {
                let _ = ClientToScreen(hwnd, &mut pt);
            }
        });
    } else {
        // SAFETY: pt is a writable POINT; hwnd is the tray window.
        unsafe {
            let _ = ClientToScreen(hwnd, &mut pt);
        }
    }
    let target = STATE.with(|s| {
        let s = s.try_borrow().ok()?;
        let t = s.tray.as_ref()?;
        let icon = match item_key {
            Some((owner, id)) => t.icons.get(owner, id)?,
            None => {
                if t.item_mode || x < 0 || t.icon_cx <= 0 {
                    return None;
                }
                t.icons.slot((x / t.icon_cx) as usize)?
            }
        };
        (icon.callback != 0).then(|| {
            (
                icon.owner,
                icon.id,
                icon.callback,
                notify::notifications(icon, msg, pt.x, pt.y),
            )
        })
    });
    let Some((owner, id, callback, notes)) = target else {
        return;
    };
    let owner_hwnd = HWND(owner as i32 as isize as *mut c_void);
    for (n, (wp, lp)) in notes.into_iter().enumerate() {
        // SAFETY: no pointers: the owner's handle and message are plain values (an invalid handle
        // only fails).
        let r = unsafe { SendNotifyMessageW(owner_hwnd, callback, WPARAM(wp), LPARAM(lp)) };
        // SAFETY: reads this thread's last-error value.
        if r.is_err() && n == 0 && unsafe { GetLastError() } == ERROR_INVALID_WINDOW_HANDLE {
            // The owner is gone without telling us: drop its icon.
            let img = STATE.with(|s| {
                let mut s = s.try_borrow_mut().ok()?;
                let t = s.tray.as_mut()?;
                Some(t.icons.remove(owner, id))
            });
            if let Some(img) = img {
                tray_update(img.into_iter().collect());
            }
            return;
        }
    }
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_COPYDATA => {
            return LRESULT(tray_copydata(wp.0, lp.0 as *const COPYDATASTRUCT) as isize);
        }
        WM_ACTIVATE if wp.0 & 0xffff != 0 && is_item_window(hwnd) => {
            // The foreground made this item window the first one: put the tray window back
            // (`raise_tray`) once that is through.
            // SAFETY: a posted message without pointers to this thread's own window.
            unsafe {
                let _ = PostMessageW(Some(hwnd), TRAY_RESYNC, WPARAM(0), LPARAM(0));
            }
        }
        WM_MOUSEACTIVATE if is_item_window(hwnd) => {
            return LRESULT(MA_NOACTIVATE as isize);
        }
        WM_PAINT => {
            if is_item_window(hwnd) {
                let mut ps = PAINTSTRUCT::default();
                let mut rc = RECT::default();
                // SAFETY: hwnd is our item window; ps is handed back to EndPaint; the brush is a
                // shared system brush.
                unsafe {
                    let hdc = BeginPaint(hwnd, &mut ps);
                    let _ = GetClientRect(hwnd, &mut rc);
                    let _ = FillRect(hdc, &rc, GetSysColorBrush(COLOR_BTNFACE));
                    let _ = EndPaint(hwnd, &ps);
                }
            } else {
                tray_paint(hwnd);
            }
            return LRESULT(0);
        }
        WM_ERASEBKGND => {
            if is_item_window(hwnd) {
                let mut rc = RECT::default();
                // SAFETY: WM_ERASEBKGND's wParam is a valid HDC during the message; rc is writable;
                // the brush is a shared system brush.
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    let _ = FillRect(
                        HDC(wp.0 as *mut c_void),
                        &rc,
                        GetSysColorBrush(COLOR_BTNFACE),
                    );
                }
            }
            return LRESULT(1);
        }
        WM_PRINTCLIENT => {
            if is_item_window(hwnd) {
                let mut rc = RECT::default();
                // SAFETY: WM_PRINTCLIENT's wParam is a valid HDC during the message; rc is writable.
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    let _ = FillRect(
                        HDC(wp.0 as *mut c_void),
                        &rc,
                        GetSysColorBrush(COLOR_BTNFACE),
                    );
                }
            } else {
                tray_draw(hwnd, HDC(wp.0 as *mut c_void));
            }
            return LRESULT(0);
        }
        WM_CLOSE => {
            if is_item_window(hwnd) {
                return LRESULT(0);
            }
            // Not destroyed, only hidden (and kept hidden), as Wine's tray.
            STATE.with(|s| {
                if let Ok(mut s) = s.try_borrow_mut()
                    && let Some(t) = s.tray.as_mut()
                {
                    t.closed = true;
                }
            });
            // SAFETY: hwnd is the tray window receiving this message.
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            return LRESULT(0);
        }
        WM_TIMER if wp.0 == TRAY_TIMER_ID => {
            tray_timer();
            return LRESULT(0);
        }
        TRAY_RESYNC => {
            tray_sync(Vec::new());
            return LRESULT(0);
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_LBUTTONDBLCLK | WM_RBUTTONDBLCLK
        | WM_MBUTTONDBLCLK => {
            tray_mouse(hwnd, msg, lp);
            if msg == WM_LBUTTONUP || msg == WM_RBUTTONUP {
                raise_tray(); // the click made this item window the first one
            }
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: forwards this window procedure's own arguments.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
