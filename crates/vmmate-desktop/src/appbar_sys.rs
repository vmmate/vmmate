// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - programs/explorer/appbar.c
//   Copyright 2008 Vincent Povirk for CodeWeavers
//! The appbar server's OS side (`VMMATE_DESKTOP_APPBAR=1`, default off): the message-only
//! `WineAppBar` window on the desktop thread, the reply through the caller's mapping and the
//! ABN_POSCHANGED posts. The rules are in `appbar`; docs/designs/desktop-appbar.md.
//!
//! The caller waits in `SendMessageTimeoutW(SMTO_BLOCK, INFINITE)` until the handler returns, so
//! the handler never sends a message: it calls only IsWindow, PostMessageW and the handle and
//! mapping functions, none of which dispatches messages, and the bar list's borrow ends before
//! any of them.

use std::cell::RefCell;
use std::ffi::c_void;

use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, HANDLE, HINSTANCE, HWND, LPARAM,
    LRESULT, WPARAM,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Memory::{
    FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, PROCESS_DUP_HANDLE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GetSystemMetrics, GetWindowThreadProcessId, HWND_MESSAGE,
    IsWindow, PostMessageW, RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLOSE, WM_COPYDATA, WNDCLASSW,
};
use windows::core::PCWSTR;

use crate::appbar::{self, Bars, CMD_SIZE, RESPONSE_SIZE};

thread_local! {
    static BARS: RefCell<Bars> = RefCell::new(Bars::default());
}

/// The switch (`VMMATE_DESKTOP_APPBAR`, on unless `0` since the all-on build; VMMATE_ is its
/// twin, vmmate-brand).
fn enabled() -> bool {
    appbar::switch_on(std::env::var("VMMATE_DESKTOP_APPBAR").ok().as_deref())
}

/// A window handle as shell32 sends it (`HandleToLong`), sign-extended as Wine's `LongToHandle`.
fn hwnd(h: u32) -> HWND {
    HWND(h as i32 as isize as *mut c_void)
}

/// Create the `WineAppBar` window on this (the desktop's) thread when the switch is on.
pub fn init() {
    if !enabled() {
        return;
    }
    let class: Vec<u16> = appbar::CLASS.encode_utf16().chain([0]).collect();
    let wc = WNDCLASSW {
        lpfnWndProc: Some(appbar_proc),
        lpszClassName: PCWSTR(class.as_ptr()),
        hInstance: HINSTANCE::default(),
        ..Default::default()
    };
    // SAFETY: wc is fully initialised; the class name is NUL-terminated and alive for the call
    // (RegisterClassW copies it).
    if unsafe { RegisterClassW(&wc) } == 0 {
        crate::err!("appbar", "cannot register {}", appbar::CLASS);
        return;
    }
    // SAFETY: class is a NUL-terminated name alive for the call; HWND_MESSAGE makes a message-only window.
    match unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class.as_ptr()),
            PCWSTR(class.as_ptr()),
            WINDOW_STYLE(0),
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
        Ok(h) => crate::trace!("appbar", "serving appbars on {:?}", h.0),
        Err(e) => crate::err!("appbar", "no appbar window: {:#010x}", e.code().0 as u32),
    }
}

unsafe extern "system" fn appbar_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_COPYDATA {
        copydata(lp.0 as *const COPYDATASTRUCT);
        return LRESULT(1);
    }
    // any process may send WM_CLOSE; the server lives as long as the desktop
    if msg == WM_CLOSE {
        return LRESULT(0);
    }
    // SAFETY: forwards this window procedure's own arguments.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn copydata(cds: *const COPYDATASTRUCT) {
    if cds.is_null() {
        return;
    }
    // SAFETY: cds is WM_COPYDATA's non-null lParam, valid for the duration of the message.
    let cds = unsafe { &*cds };
    if cds.cbData as usize != CMD_SIZE || cds.lpData.is_null() {
        crate::trace!("appbar", "ignored: {} bytes", cds.cbData);
        return;
    }
    // SAFETY: lpData is non-null and holds cbData (= CMD_SIZE) bytes (WM_COPYDATA's contract),
    // valid during the message; copied out at once.
    let bytes = unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, CMD_SIZE) };
    let Some(cmd) = appbar::parse(bytes) else {
        return;
    };
    // the message is a DWORD on every caller's side
    let msg = cds.dwData as u32 as usize;
    // SAFETY: plain metric queries.
    let taskbar =
        unsafe { appbar::taskbar(GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let windows = BARS.with(|b| b.try_borrow().map(|b| b.windows()).unwrap_or_default());
    // SAFETY: IsWindow only queries a handle value (any value is allowed).
    let dead: Vec<u32> = windows
        .into_iter()
        .filter(|&h| !unsafe { IsWindow(Some(hwnd(h))) }.as_bool())
        .collect();
    let mut data = cmd.data;
    if msg == appbar::ABM_NEW && !owned_by_caller(cmd.data.hwnd, cmd.return_process) {
        crate::trace!(
            "appbar",
            "ABM_NEW for {:08x} refused: not a window of process {:04x}",
            cmd.data.hwnd,
            cmd.return_process
        );
        reply(
            cmd.return_process,
            cmd.return_map,
            &appbar::encode(0, &data),
        );
        return;
    }
    let Some((outcome, pruned)) = BARS.with(|b| {
        let mut b = b.try_borrow_mut().ok()?;
        let pruned = b.prune(|h| !dead.contains(&h));
        Some((b.handle(msg, &mut data, taskbar), pruned))
    }) else {
        crate::err!("appbar", "bar list busy");
        return;
    };
    let replied = reply(
        cmd.return_process,
        cmd.return_map,
        &appbar::encode(outcome.result, &data),
    );
    crate::trace!(
        "appbar",
        "ABM {msg} hwnd {:08x} edge {} rc {:?} -> {} rc {:?} edge {}{} (pruned {}, notify {})",
        cmd.data.hwnd,
        cmd.data.edge,
        cmd.data.rc,
        outcome.result,
        data.rc,
        data.edge,
        if replied { "" } else { ", no reply" },
        dead.len(),
        pruned.len() + outcome.notify.len()
    );
    for (h, m, wp) in pruned.into_iter().chain(outcome.notify) {
        // SAFETY: plain values; posting to a window that died meanwhile just fails.
        let _ = unsafe { PostMessageW(Some(hwnd(h)), m, WPARAM(wp), LPARAM(0)) };
    }
}

/// Whether `h` is a window of process `pid` and `pid` is not this process: a bar registers
/// only its own windows, so the desktop never posts callbacks to someone else's.
fn owned_by_caller(h: u32, pid: u32) -> bool {
    let mut owner = 0u32;
    // SAFETY: owner is a valid out-pointer; any handle value is allowed (0 for a non-window).
    let tid = unsafe { GetWindowThreadProcessId(hwnd(h), Some(&mut owner)) };
    // SAFETY: argument-less query.
    tid != 0 && owner == pid && pid != unsafe { GetCurrentProcessId() }
}

/// Write the response into the caller's mapping (as Wine's explorer: duplicate the handle it
/// named from its process, map it, write, close). Our own process is refused.
fn reply(pid: u32, map: u32, resp: &[u8; RESPONSE_SIZE]) -> bool {
    // SAFETY: argument-less query.
    if pid == unsafe { GetCurrentProcessId() } {
        crate::err!("appbar", "reply to our own process refused");
        return false;
    }
    // SAFETY: no pointers; the handle returned is owned and closed below.
    let Ok(process) = (unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, pid) }) else {
        crate::err!("appbar", "cannot open process {pid:04x}");
        return false;
    };
    let mut local = HANDLE::default();
    // SAFETY: process is our open handle; the source handle is a value in that process (checked
    // by the server); local is a valid out-pointer. Only FILE_MAP_WRITE access is asked for.
    let dup = unsafe {
        DuplicateHandle(
            process,
            HANDLE(map as usize as *mut c_void),
            GetCurrentProcess(),
            &mut local,
            FILE_MAP_WRITE.0,
            false,
            DUPLICATE_HANDLE_OPTIONS(0),
        )
    };
    // SAFETY: process is owned here and closed once.
    unsafe {
        let _ = CloseHandle(process);
    }
    if dup.is_err() {
        crate::err!("appbar", "cannot duplicate the reply mapping of {pid:04x}");
        return false;
    }
    // SAFETY: local is our duplicate of a section handle with FILE_MAP_WRITE; the view is
    // RESPONSE_SIZE bytes (MapViewOfFile fails if the section is smaller).
    let view = unsafe { MapViewOfFile(local, FILE_MAP_WRITE, 0, 0, RESPONSE_SIZE) };
    let ok = !view.Value.is_null();
    if ok {
        // SAFETY: view maps at least RESPONSE_SIZE writable bytes; resp is a separate buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(resp.as_ptr(), view.Value as *mut u8, RESPONSE_SIZE);
            let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: view.Value });
        }
    } else {
        crate::err!("appbar", "cannot map the reply of {pid:04x}");
    }
    // SAFETY: local is owned here and closed once.
    unsafe {
        let _ = CloseHandle(local);
    }
    ok
}
