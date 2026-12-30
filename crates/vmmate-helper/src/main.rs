//! vmmate-helper: runs inside the Windows environment (i686, works in win32 and WoW64
//! prefixes; eng review D13) and gives the controller window listing, capture and input
//! through Win32 only. No macOS Screen Recording or Accessibility permission is needed.
//!
//! Usage: vmmate-helper.exe <out-file> <command> [args...]
//! Writes JSON (or a BMP for `screenshot`) to <out-file>. Exit code 0 = ok.
//! `vmmate-helper.exe NUL serve`: persistent, requests on stdin and replies on stdout
//! (`wire.rs`) until stdin closes or the environment shuts down. (An older helper given
//! these arguments reports an unknown command into NUL and exits: no file is left.)
//! Input uses posted/sent window messages; with the `fg` prefix (fg.rs) it first makes the
//! window the environment's foreground window and sends the environment's keyboard and mouse
//! (SendInput, inside the guest). Neither ever touches the Mac's focus or pointer.

#![cfg_attr(
    not(windows),
    allow(
        dead_code,
        unused_imports,
        reason = "the host build only compiles the platform-independent parts for tests"
    )
)]

mod bmp;
#[cfg(windows)]
mod bstats;
mod desktop;
mod fg;
mod hold;
mod inputwire;
mod keys;
#[allow(dead_code, reason = "validate and wrap are the controller's half")]
mod only;
mod paste;
mod pump;
mod shared;
mod wire;
use bmp::bmp;
use shared::json_str;
use std::ffi::OsString;

/// The whole `endsession` asks for at most this long (a hung app cannot hold Quit).
#[cfg_attr(not(windows), allow(dead_code, reason = "used by the Windows build"))]
const ENDSESSION_BUDGET_MS: u64 = 6_000;

/// Whether the program `image` (a `C:\\…` path) is inside `folder` (case-insensitive, whole
/// path components: `C:\\App` does not contain `C:\\Apple\\x.exe`).
#[cfg_attr(not(windows), allow(dead_code, reason = "used by the Windows build"))]
fn in_folder(image: &str, folder: &str) -> bool {
    let f = folder.trim_end_matches('\\').to_lowercase();
    let i = image.to_lowercase();
    !f.is_empty() && i.len() > f.len() + 1 && i.starts_with(&f) && i[f.len()..].starts_with('\\')
}

/// True for a check box or radio button: a button-type class (Win32 `Button`, VCL
/// `TCheckBox`/`TRadioButton`/`TGroupButton` and their subclasses) whose style is one of
/// the checkable BS_ types. Those answer BM_GETCHECK; push buttons and group boxes don't.
fn checkable(class: &str, style: u32) -> bool {
    let c = class.to_ascii_lowercase();
    (c.contains("button") || c.contains("check") || c.contains("radio"))
        // BS_CHECKBOX, BS_AUTOCHECKBOX, BS_RADIOBUTTON, BS_3STATE, BS_AUTO3STATE, BS_AUTORADIOBUTTON
        && matches!(style & 0xF, 2 | 3 | 4 | 5 | 6 | 9)
}

/// The check state a click leaves on an *automatic* check box or radio button (the
/// button proc changes it itself before it reports BN_CLICKED), from its BS_ type and
/// current BM_GETCHECK state; None for every other button (push buttons, VCL's
/// non-automatic BS_3STATE/BS_RADIOBUTTON, which toggle themselves on BN_CLICKED).
fn auto_check_after_click(style: u32, current: usize) -> Option<usize> {
    match style & 0xF {
        3 => Some(if current == 0 { 1 } else { 0 }), // BS_AUTOCHECKBOX
        6 => Some((current + 1) % 3),                // BS_AUTO3STATE: off, on, indeterminate
        9 => Some(1),                                // BS_AUTORADIOBUTTON
        _ => None,
    }
}

/// One step of `type`: a character (WM_CHAR) or Enter, typed like the Enter key
/// (WM_KEYDOWN VK_RETURN + WM_CHAR CR + WM_KEYUP) so that edit controls, rich edits and
/// Scintilla all start a new line. "\r\n", "\n" and a lone "\r" are each one Enter.
#[derive(Debug, PartialEq, Eq)]
enum TypeStep {
    Char(u16),
    Enter,
}

fn type_steps(units: &[u16]) -> Vec<TypeStep> {
    let mut out = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        match units[i] {
            0x0D => {
                out.push(TypeStep::Enter);
                if units.get(i + 1) == Some(&0x0A) {
                    i += 1;
                }
            }
            0x0A => out.push(TypeStep::Enter),
            u => out.push(TypeStep::Char(u)),
        }
        i += 1;
    }
    out
}

/// Readable name of a window message in errors.
fn msg_name(msg: u32) -> String {
    match msg {
        0x000C => "WM_SETTEXT".into(),
        0x000D => "WM_GETTEXT".into(),
        0x000E => "WM_GETTEXTLENGTH".into(),
        0x00F0 => "BM_GETCHECK".into(),
        m => format!("0x{m:04x}"),
    }
}

use std::fmt::Write as _;

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    pub type Hwnd = isize;
    pub type Bool = i32;
    pub type EnumProc = unsafe extern "system" fn(Hwnd, isize) -> Bool;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub struct Rect {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    pub struct GuiThreadInfo {
        pub size: u32,
        pub flags: u32,
        pub active: Hwnd,
        pub focus: Hwnd,
        pub capture: Hwnd,
        pub menu_owner: Hwnd,
        pub move_size: Hwnd,
        pub caret: Hwnd,
        pub caret_rect: Rect,
    }
    #[repr(C)]
    pub struct BitmapInfoHeader {
        pub size: u32,
        pub width: i32,
        pub height: i32,
        pub planes: u16,
        pub bit_count: u16,
        pub compression: u32,
        pub size_image: u32,
        pub x_ppm: i32,
        pub y_ppm: i32,
        pub clr_used: u32,
        pub clr_important: u32,
    }
    #[repr(C)]
    pub struct BitmapInfo {
        pub header: BitmapInfoHeader,
        pub colors: [u32; 1],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn EnumWindows(cb: EnumProc, lparam: isize) -> Bool;
        pub fn GetDesktopWindow() -> Hwnd;
        pub fn EnumChildWindows(parent: Hwnd, cb: EnumProc, lparam: isize) -> Bool;
        pub fn IsWindow(h: Hwnd) -> Bool;
        pub fn IsWindowVisible(h: Hwnd) -> Bool;
        pub fn IsWindowEnabled(h: Hwnd) -> Bool;
        pub fn IsHungAppWindow(h: Hwnd) -> Bool;
        pub fn GetWindowTextW(h: Hwnd, buf: *mut u16, n: i32) -> i32;
        pub fn GetClassNameW(h: Hwnd, buf: *mut u16, n: i32) -> i32;
        pub fn GetWindowThreadProcessId(h: Hwnd, pid: *mut u32) -> u32;
        pub fn GetWindowRect(h: Hwnd, r: *mut Rect) -> Bool;
        pub fn GetClientRect(h: Hwnd, r: *mut Rect) -> Bool;
        pub fn GetWindowLongW(h: Hwnd, index: i32) -> i32;
        pub fn GetParent(h: Hwnd) -> Hwnd;
        pub fn IsChild(parent: Hwnd, h: Hwnd) -> Bool;
        pub fn GetDlgCtrlID(h: Hwnd) -> i32;
        pub fn GetNextDlgGroupItem(dlg: Hwnd, ctl: Hwnd, previous: Bool) -> Hwnd;
        pub fn PrintWindow(h: Hwnd, hdc: isize, flags: u32) -> Bool;
        pub fn GetWindowDC(h: Hwnd) -> isize;
        pub fn ReleaseDC(h: Hwnd, hdc: isize) -> i32;
        pub fn PostMessageW(h: Hwnd, msg: u32, w: usize, l: isize) -> Bool;
        pub fn SendMessageTimeoutW(
            h: Hwnd,
            msg: u32,
            w: usize,
            l: isize,
            flags: u32,
            timeout: u32,
            result: *mut usize,
        ) -> isize;
        pub fn ChildWindowFromPointEx(h: Hwnd, p: Point, flags: u32) -> Hwnd;
        pub fn WindowFromPoint(p: Point) -> Hwnd;
        pub fn MapWindowPoints(from: Hwnd, to: Hwnd, pts: *mut Point, n: u32) -> i32;
        pub fn GetMenu(h: Hwnd) -> isize;
        pub fn GetMenuItemCount(m: isize) -> i32;
        pub fn SetWindowsHookExW(id: i32, proc_: isize, hmod: isize, tid: u32) -> isize;
        pub fn UnhookWindowsHookEx(h: isize) -> Bool;
        pub fn RegisterWindowMessageW(name: *const u16) -> u32;
        pub fn PostThreadMessageW(tid: u32, msg: u32, w: usize, l: isize) -> Bool;
        pub fn AttachThreadInput(from: u32, to: u32, attach: Bool) -> Bool;
        pub fn GetKeyboardState(state: *mut u8) -> Bool;
        pub fn SetKeyboardState(state: *const u8) -> Bool;
        pub fn MapVirtualKeyW(code: u32, map_type: u32) -> u32;
        pub fn GetGUIThreadInfo(tid: u32, info: *mut GuiThreadInfo) -> Bool;
        pub fn GetAncestor(h: Hwnd, flags: u32) -> Hwnd;
        pub fn GetForegroundWindow() -> Hwnd;
    }
    /// `PROCESSENTRY32W`.
    #[repr(C)]
    pub struct ProcessEntry32W {
        pub size: u32,
        pub usage: u32,
        pub pid: u32,
        pub default_heap: usize,
        pub module: u32,
        pub threads: u32,
        pub parent_pid: u32,
        pub pri_class_base: i32,
        pub flags: u32,
        pub exe_file: [u16; 260],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> isize;
        pub fn Process32FirstW(snap: isize, entry: *mut ProcessEntry32W) -> Bool;
        pub fn Process32NextW(snap: isize, entry: *mut ProcessEntry32W) -> Bool;
    }
    pub const TH32CS_SNAPPROCESS: u32 = 0x2;
    pub const TH32CS_SNAPMODULE: u32 = 0x8;
    pub const TH32CS_SNAPMODULE32: u32 = 0x10;
    pub const ERROR_BAD_LENGTH: u32 = 24;
    /// `MODULEENTRY32W`.
    #[repr(C)]
    pub struct ModuleEntry32W {
        pub size: u32,
        pub module_id: u32,
        pub pid: u32,
        pub glbl_usage: u32,
        pub proc_usage: u32,
        pub base: *mut u8,
        pub base_size: u32,
        pub module: isize,
        pub name: [u16; 256],
        pub path: [u16; 260],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn Module32FirstW(snap: isize, entry: *mut ModuleEntry32W) -> Bool;
        pub fn Module32NextW(snap: isize, entry: *mut ModuleEntry32W) -> Bool;
        pub fn GetLastError() -> u32;
        #[cfg(target_pointer_width = "64")]
        pub fn K32EnumProcessModulesEx(
            process: isize,
            modules: *mut usize,
            cb: u32,
            needed: *mut u32,
            filter: u32,
        ) -> Bool;
        #[cfg(target_pointer_width = "64")]
        pub fn K32GetModuleBaseNameW(
            process: isize,
            module: usize,
            name: *mut u16,
            size: u32,
        ) -> u32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn LoadLibraryW(name: *const u16) -> isize;
        pub fn GetProcAddress(m: isize, name: *const u8) -> isize;
        pub fn FreeLibrary(m: isize) -> Bool;
        pub fn GetTickCount() -> u32;
        pub fn GetCurrentProcessId() -> u32;
        pub fn GetCurrentThreadId() -> u32;
        pub fn OpenProcess(access: u32, inherit: Bool, pid: u32) -> isize;
        pub fn IsWow64Process(p: isize, wow64: *mut i32) -> Bool;
        pub fn CloseHandle(h: isize) -> Bool;
        pub fn WaitForSingleObject(h: isize, ms: u32) -> u32;
        pub fn CreateEventW(attr: isize, manual: Bool, initial: Bool, name: *const u16) -> isize;
        pub fn ExitProcess(code: u32) -> !;
        pub fn GetModuleHandleW(name: *const u16) -> isize;
        pub fn QueryFullProcessImageNameW(
            p: isize,
            flags: u32,
            name: *mut u16,
            len: *mut u32,
        ) -> Bool;
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        pub fn NtSetInformationProcess(p: isize, class: u32, info: *mut c_void, len: u32) -> i32;
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        pub fn CreateCompatibleDC(hdc: isize) -> isize;
        pub fn CreateDIBSection(
            hdc: isize,
            bmi: *const BitmapInfo,
            usage: u32,
            bits: *mut *mut c_void,
            section: isize,
            offset: u32,
        ) -> isize;
        pub fn SelectObject(hdc: isize, obj: isize) -> isize;
        pub fn DeleteObject(obj: isize) -> Bool;
        pub fn DeleteDC(hdc: isize) -> Bool;
        pub fn BitBlt(
            dst: isize,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            src: isize,
            sx: i32,
            sy: i32,
            rop: u32,
        ) -> Bool;
    }

    pub const WM_NULL: u32 = 0x0000;
    pub const WM_CLOSE: u32 = 0x0010;
    pub const WM_QUERYENDSESSION: u32 = 0x0011;
    pub const WM_ENDSESSION: u32 = 0x0016;
    /// lParam of the end-session messages: this app is asked to close (Restart Manager), not
    /// the whole session.
    pub const ENDSESSION_CLOSEAPP: isize = 0x1;
    pub const WM_SETTEXT: u32 = 0x000C;
    pub const WM_GETTEXT: u32 = 0x000D;
    pub const WM_GETTEXTLENGTH: u32 = 0x000E;
    pub const WM_KEYDOWN: u32 = 0x0100;
    pub const WM_KEYUP: u32 = 0x0101;
    pub const WM_CHAR: u32 = 0x0102;
    pub const WM_COMMAND: u32 = 0x0111;
    pub const BM_GETCHECK: u32 = 0x00F0;
    pub const BM_SETCHECK: u32 = 0x00F1;
    pub const GWL_STYLE: i32 = -16;
    pub const WM_LBUTTONDOWN: u32 = 0x0201;
    pub const WM_LBUTTONUP: u32 = 0x0202;
    pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
    pub const WM_RBUTTONDOWN: u32 = 0x0204;
    pub const WM_RBUTTONUP: u32 = 0x0205;
    pub const MK_LBUTTON: usize = 0x0001;
    pub const MK_RBUTTON: usize = 0x0002;
    pub const SMTO_ABORTIFHUNG: u32 = 0x0002;
    pub const CWP_SKIPINVISIBLE: u32 = 0x0001;
    pub const CWP_SKIPDISABLED: u32 = 0x0002;
    pub const PW_RENDERFULLCONTENT: u32 = 0x0002;
    pub const SRCCOPY: u32 = 0x00CC_0020;
    pub const WH_GETMESSAGE: i32 = 3;
    pub const GA_PARENT: u32 = 1;
    pub const GA_ROOT: u32 = 2;
    pub const MAPVK_VK_TO_VSC: u32 = 0;
    pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    #[cfg(target_pointer_width = "64")]
    pub const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
    #[cfg(target_pointer_width = "64")]
    pub const PROCESS_VM_READ: u32 = 0x0010;
    #[cfg(target_pointer_width = "64")]
    pub const LIST_MODULES_32BIT: u32 = 0x01;
    #[cfg(target_pointer_width = "64")]
    pub const LIST_MODULES_64BIT: u32 = 0x02;
}

/// Homebrew's i686 MinGW ships SJLJ libgcc, but Rust's prebuilt std references the DWARF
/// `_Unwind_Resume`. The helper is built with `panic = "abort"`, so unwinding never
/// happens; this stub satisfies the linker and aborts if it is ever reached.
#[cfg(all(windows, target_arch = "x86", panic = "abort"))]
#[unsafe(no_mangle)]
pub extern "C" fn _Unwind_Resume() -> ! {
    std::process::abort()
}

/// Hard bound on every cross-process SendMessage, so a hung app cannot hang the helper.
#[cfg(windows)]
const SEND_TIMEOUT_MS: u32 = 3000;

fn parse_i64(s: &str, what: &str) -> Result<i64, String> {
    s.trim()
        .parse::<i64>()
        .map_err(|_| format!("{what}: not an integer: {s:?}"))
}

#[cfg(windows)]
mod imp {
    use super::win::*;
    use super::*;

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        use std::os::windows::ffi::OsStrExt;
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    fn text_of(h: Hwnd) -> String {
        let mut buf = [0u16; 512];
        // SAFETY: buf is writable for its length.
        let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    fn class_of(h: Hwnd) -> String {
        let mut buf = [0u16; 256];
        // SAFETY: buf is writable for its length.
        let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    fn rect_of(h: Hwnd) -> Rect {
        let mut r = Rect::default();
        // SAFETY: r is a valid out-pointer.
        unsafe { GetWindowRect(h, &mut r) };
        r
    }

    fn window_json(out: &mut String, h: Hwnd) {
        let mut pid = 0u32;
        // SAFETY: pid is a valid out-pointer.
        unsafe { GetWindowThreadProcessId(h, &mut pid) };
        let r = rect_of(h);
        let _ = write!(out, "{{\"hwnd\":{h},\"pid\":{pid},\"title\":");
        json_str(out, &text_of(h));
        out.push_str(",\"class\":");
        json_str(out, &class_of(h));
        // SAFETY: plain queries on a window handle.
        let (vis, en, parent, id) = unsafe {
            (
                IsWindowVisible(h) != 0,
                IsWindowEnabled(h) != 0,
                GetParent(h),
                GetDlgCtrlID(h),
            )
        };
        // `hung`: a busy UI thread cannot paint, so a blank window that is hung is busy,
        // not broken (OBS polls the network on its UI thread at start-up).
        let hung = vis && is_hung(h);
        let _ = write!(
            out,
            ",\"rect\":[{},{},{},{}],\"visible\":{vis},\"enabled\":{en},\"hung\":{hung},\"parent\":{parent},\"ctrl_id\":{id},\"wow64\":{}",
            r.left,
            r.top,
            r.right,
            r.bottom,
            is_wow64(pid)
        );
        // Check boxes and radio buttons: their state, which their text does not show.
        // SAFETY: plain query on a window handle.
        let style = unsafe { GetWindowLongW(h, GWL_STYLE) } as u32;
        if !hung && super::checkable(&class_of(h), style) {
            match send(h, BM_GETCHECK, 0, 0) {
                Ok(0) => out.push_str(",\"checked\":false"),
                Ok(1) => out.push_str(",\"checked\":true"),
                Ok(_) => out.push_str(",\"checked\":\"indeterminate\""),
                Err(_) => {}
            }
        }
        out.push('}');
    }

    /// True if `pid` is a 32-bit process running under WoW64 (needs the 32-bit capture DLL).
    fn is_wow64(pid: u32) -> bool {
        // SAFETY: query-only handle, closed before returning.
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p == 0 {
                return false;
            }
            let mut w = 0i32;
            let ok = IsWow64Process(p, &mut w) != 0;
            CloseHandle(p);
            ok && w != 0
        }
    }

    pub(crate) unsafe extern "system" fn collect(h: Hwnd, l: isize) -> Bool {
        // SAFETY: l is the &mut Vec<Hwnd> passed by the caller for the duration of Enum*.
        let v = unsafe { &mut *(l as *mut Vec<Hwnd>) };
        v.push(h);
        1
    }

    /// How long a window's thread may take to answer a probe before it counts as hung.
    pub const HUNG_PROBE_MS: u32 = 250;

    /// Whether the window's thread is not processing messages: Windows' own verdict, or no
    /// answer to a `WM_NULL` within [`HUNG_PROBE_MS`] (what "Not Responding" detection
    /// does). Wine's `IsHungAppWindow` alone only fires while a *sent* message waits, so a
    /// thread that stopped pumping with only posted input pending never counts as hung.
    pub fn is_hung(h: Hwnd) -> bool {
        let mut res = 0usize;
        // SAFETY: plain queries on a window handle; the timeout bounds the send.
        unsafe {
            IsHungAppWindow(h) != 0
                || SendMessageTimeoutW(h, WM_NULL, 0, 0, SMTO_ABORTIFHUNG, HUNG_PROBE_MS, &mut res)
                    == 0
        }
    }

    fn check_window(h: Hwnd) -> Result<(), String> {
        // SAFETY: IsWindow accepts any value.
        if unsafe { IsWindow(h) } == 0 {
            return Err(format!("no such window: {h}"));
        }
        Ok(())
    }

    pub fn windows() -> Result<String, String> {
        let mut v: Vec<Hwnd> = Vec::new();
        // SAFETY: collect only pushes into v, which outlives the call.
        unsafe { EnumWindows(collect, &mut v as *mut _ as isize) };
        let mut out = String::from("[");
        let mut first = true;
        for h in v {
            // SAFETY: plain query.
            if unsafe { IsWindowVisible(h) } == 0 {
                continue;
            }
            if !first {
                out.push(',');
            }
            first = false;
            window_json(&mut out, h);
        }
        out.push(']');
        Ok(out)
    }

    /// Where keyboard input goes now, for `steam_login` before it types a field: the
    /// foreground window, and the active and focused windows of `h`'s thread
    /// (`GetGUIThreadInfo`); `focus_in_window` when the focus is `h` or one of its children.
    pub fn focus(h: Hwnd) -> Result<String, String> {
        check_window(h)?;
        // SAFETY: plain queries; info is a valid out-structure with its size set.
        let (fg, active, focus, inside) = unsafe {
            let fg = GetForegroundWindow();
            let tid = GetWindowThreadProcessId(h, std::ptr::null_mut());
            let mut info = GuiThreadInfo {
                size: std::mem::size_of::<GuiThreadInfo>() as u32,
                ..Default::default()
            };
            let ok = tid != 0 && GetGUIThreadInfo(tid, &mut info) != 0;
            let (active, focus) = if ok {
                (info.active, info.focus)
            } else {
                (0, 0)
            };
            let inside = focus != 0 && (focus == h || IsChild(h, focus) != 0);
            (fg, active, focus, inside)
        };
        Ok(format!(
            "{{\"hwnd\":{h},\"foreground\":{fg},\"active\":{active},\"focus\":{focus},\"focus_in_window\":{inside}}}"
        ))
    }

    /// The environment's processes (Toolhelp snapshot): pid, parent pid, and the full image
    /// path (`QueryFullProcessImageNameW`; empty when it cannot be read).
    pub fn procs() -> Result<String, String> {
        // SAFETY: plain call; the handle is closed below.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        if snap == 0 || snap == -1 {
            return Err("CreateToolhelp32Snapshot failed".into());
        }
        let mut e = ProcessEntry32W {
            size: std::mem::size_of::<ProcessEntry32W>() as u32,
            usage: 0,
            pid: 0,
            default_heap: 0,
            module: 0,
            threads: 0,
            parent_pid: 0,
            pri_class_base: 0,
            flags: 0,
            exe_file: [0; 260],
        };
        let mut out = String::from("[");
        // SAFETY: e is a valid entry with its size set; snap is our snapshot handle.
        let mut more = unsafe { Process32FirstW(snap, &mut e) } != 0;
        let mut first = true;
        while more {
            let n = e.exe_file.iter().position(|&c| c == 0).unwrap_or(260);
            let name = String::from_utf16_lossy(&e.exe_file[..n]);
            let mut path = String::new();
            // SAFETY: query-only handle, closed before use ends.
            unsafe {
                let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, e.pid);
                if p != 0 {
                    let mut buf = [0u16; 1024];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut len) != 0 {
                        path = String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]);
                    }
                    CloseHandle(p);
                }
            }
            if !first {
                out.push(',');
            }
            first = false;
            let _ = write!(
                out,
                "{{\"pid\":{},\"ppid\":{},\"name\":",
                e.pid, e.parent_pid
            );
            json_str(&mut out, &name);
            out.push_str(",\"path\":");
            json_str(&mut out, &path);
            out.push('}');
            // SAFETY: as above.
            more = unsafe { Process32NextW(snap, &mut e) } != 0;
        }
        // SAFETY: closing our handle.
        unsafe { CloseHandle(snap) };
        out.push(']');
        Ok(out)
    }

    pub fn controls(h: Hwnd) -> Result<String, String> {
        check_window(h)?;
        let mut v: Vec<Hwnd> = Vec::new();
        // SAFETY: as above.
        unsafe { EnumChildWindows(h, collect, &mut v as *mut _ as isize) };
        let mut out = String::from("[");
        for (i, c) in v.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            window_json(&mut out, *c);
        }
        out.push(']');
        Ok(out)
    }

    pub fn menus(h: Hwnd) -> Result<String, String> {
        check_window(h)?;
        // SAFETY: plain queries.
        let m = unsafe { GetMenu(h) };
        let count = if m == 0 {
            0
        } else {
            // SAFETY: plain query on the menu handle GetMenu just returned.
            unsafe { GetMenuItemCount(m) }
        };
        if count <= 0 {
            // Wine returns the HMENU cross-process, but menu contents live in the owning
            // process, so the count reads as empty: ask inside the process.
            return match in_process(h, "vmmate_menus_v1", 0, |r| {
                format!("C:\\vmmate\\io\\menu-{r}.json")
            })? {
                Some(b) => String::from_utf8(b).map_err(|_| "menu JSON not UTF-8".to_string()),
                None => Ok("[]".into()),
            };
        }
        let mut out = String::new();
        shared::menu_json(&mut out, m, 0);
        Ok(out)
    }

    /// The text `h`'s process paints into it, recorded in-process during a forced repaint
    /// (capture.dll text.rs): `{"texts":[{text, hwnd, rect, via, offscreen?}], ...}`.
    pub fn read_text(h: Hwnd) -> Result<String, String> {
        match in_process(h, "vmmate_text_v1", 0, |r| {
            format!("C:\\vmmate\\io\\text-{r}.json")
        })? {
            Some(b) => String::from_utf8(b).map_err(|_| "text JSON not UTF-8".to_string()),
            None => Err("no capture.dll for this window's process (bitness)".into()),
        }
    }

    /// The input guard (`only`, only.rs): Ok when every window from `h` up to its top-level
    /// window belongs to a process whose program is one of `entries` and none of those processes
    /// has the Steam overlay loaded, read now, right before the input is sent.
    pub fn guard_window(h: Hwnd, entries: &[String]) -> Result<(), String> {
        check_window(h).map_err(|e| format!("{}: {e}; nothing was sent", only::REFUSED))?;
        let mut seen: Vec<u32> = Vec::new();
        let mut w = h;
        for _ in 0..64 {
            let mut pid = 0u32;
            // SAFETY: pid is a valid out-pointer.
            unsafe { GetWindowThreadProcessId(w, &mut pid) };
            if !seen.contains(&pid) {
                seen.push(pid);
                let Some(image) = (pid != 0).then(|| image_of(pid)).flatten() else {
                    return Err(format!(
                        "{}: the program of window {w}'s process (pid {pid}) cannot be read; nothing was sent",
                        only::REFUSED
                    ));
                };
                if !only::allowed(&image, entries) {
                    return Err(only::refusal(w as i64, pid, &image, entries));
                }
                if let Some(m) = overlay_module(pid, &image)? {
                    return Err(only::overlay_refusal(w as i64, pid, &image, &m));
                }
            }
            // SAFETY: plain queries on a window handle (a stale one returns 0).
            let (parent, root) = unsafe { (GetAncestor(w, GA_PARENT), GetAncestor(w, GA_ROOT)) };
            if w == root || parent == 0 || root == 0 {
                return Ok(());
            }
            w = parent;
        }
        Err(format!(
            "{}: window {h} is nested too deep to check; nothing was sent",
            only::REFUSED
        ))
    }

    /// The Steam overlay's DLL loaded in process `pid` (program `image`), if any (Toolhelp module
    /// snapshot, plus `K32EnumProcessModulesEx` for a WoW64 target from a 64-bit helper). A
    /// process whose modules cannot be listed, or whose list lacks its own program (the positive
    /// control: an empty or partial list proves nothing), is refused.
    fn overlay_module(pid: u32, image: &str) -> Result<Option<String>, String> {
        let mut snap = -1;
        for _ in 0..4 {
            // SAFETY: plain call; the handle is closed below.
            snap =
                unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid) };
            // SAFETY: plain call.
            if snap != -1 || unsafe { GetLastError() } != ERROR_BAD_LENGTH {
                break;
            }
        }
        if snap == -1 || snap == 0 {
            return Err(format!(
                "{}: the modules of process {pid} cannot be listed (is the Steam overlay loaded?); nothing was sent",
                only::REFUSED
            ));
        }
        // A 32-bit (WoW64) process: its 32-bit modules must show, or a 32-bit overlay
        // DLL could go unseen. Unknown bitness is refused.
        // SAFETY: query-only handle, closed before the block ends; w is a valid out-pointer.
        let wow64 = unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            let mut w = 0i32;
            let ok = p != 0 && IsWow64Process(p, &mut w) != 0;
            if p != 0 {
                CloseHandle(p);
            }
            ok.then_some(w != 0)
        };
        let Some(wow64) = wow64 else {
            // SAFETY: closing the snapshot taken above.
            unsafe { CloseHandle(snap) };
            return Err(format!(
                "{}: the bitness of process {pid} cannot be read; nothing was sent",
                only::REFUSED
            ));
        };
        // SAFETY: an all-zero MODULEENTRY32W is valid (null pointers and zero handles).
        let mut e: ModuleEntry32W = unsafe { std::mem::zeroed() };
        e.size = std::mem::size_of::<ModuleEntry32W>() as u32;
        let (mut found, mut itself) = (None, false);
        #[cfg(not(target_pointer_width = "64"))]
        let mut saw32 = false;
        // SAFETY: snap is a live snapshot; e is a valid entry with its size set.
        let mut more = unsafe { Module32FirstW(snap, &mut e) } != 0;
        while more {
            let len = e.name.iter().position(|&c| c == 0).unwrap_or(e.name.len());
            let name = String::from_utf16_lossy(&e.name[..len]);
            if only::is_overlay(&name) {
                found = Some(name);
                break;
            }
            itself |= only::same_program(&name, image);
            #[cfg(not(target_pointer_width = "64"))]
            {
                let plen = e.path.iter().position(|&c| c == 0).unwrap_or(e.path.len());
                saw32 |= only::is_wow64_module(&String::from_utf16_lossy(&e.path[..plen]));
            }
            // SAFETY: as above.
            more = unsafe { Module32NextW(snap, &mut e) } != 0;
        }
        // SAFETY: closing the snapshot taken above.
        unsafe { CloseHandle(snap) };
        if found.is_none() && !itself {
            return Err(format!(
                "{}: the module list of process {pid} lacks its own program, so GameOverlayRenderer cannot be ruled out; nothing was sent",
                only::REFUSED
            ));
        }
        #[cfg(target_pointer_width = "64")]
        if found.is_none() && wow64 {
            return wow64_overlay_module(pid, image);
        }
        #[cfg(not(target_pointer_width = "64"))]
        if found.is_none() && wow64 && !saw32 {
            return Err(only::wow64_unproven(pid, image));
        }
        Ok(found)
    }

    #[cfg(target_pointer_width = "64")]
    fn enum_process_modules(p: isize, pid: u32, filter: u32) -> Result<Vec<usize>, String> {
        const MAX_MODULES: usize = 16_384;
        let elem = std::mem::size_of::<usize>();
        let mut buf = vec![0usize; 256];
        for _ in 0..8 {
            let bytes = (buf.len() * elem) as u32;
            let mut needed = 0u32;
            // SAFETY: p is a live handle with PROCESS_QUERY_INFORMATION | PROCESS_VM_READ;
            // buf has `bytes` writable bytes and `needed` is a valid out-pointer.
            let ok =
                unsafe { K32EnumProcessModulesEx(p, buf.as_mut_ptr(), bytes, &mut needed, filter) };
            if ok == 0 {
                return Err(format!(
                    "{}: the modules of process {pid} cannot be listed (K32EnumProcessModulesEx failed); nothing was sent",
                    only::REFUSED
                ));
            }
            let needed_usize = needed as usize;
            if !needed_usize.is_multiple_of(elem) {
                return Err(format!(
                    "{}: K32EnumProcessModulesEx returned an unaligned size for process {pid}; nothing was sent",
                    only::REFUSED
                ));
            }
            let count = needed_usize / elem;
            if needed <= bytes {
                buf.truncate(count);
                return Ok(buf);
            }
            if count > MAX_MODULES {
                return Err(format!(
                    "{}: the module list of process {pid} exceeds the size limit; nothing was sent",
                    only::REFUSED
                ));
            }
            buf.resize(count.max(buf.len().saturating_mul(2)).min(MAX_MODULES), 0);
        }
        Err(format!(
            "{}: the module list of process {pid} did not fit after retrying; nothing was sent",
            only::REFUSED
        ))
    }

    #[cfg(target_pointer_width = "64")]
    fn wow64_overlay_from(p: isize, pid: u32, image: &str) -> Result<Option<String>, String> {
        let handles32 = enum_process_modules(p, pid, LIST_MODULES_32BIT)?;
        let mods64 = enum_process_modules(p, pid, LIST_MODULES_64BIT)?;
        let mut mods32 = Vec::with_capacity(handles32.len());
        let mut buf = [0u16; 512];
        let cap = (buf.len() - 1) as u32;
        for h in handles32 {
            // SAFETY: p is a live handle with PROCESS_QUERY_INFORMATION | PROCESS_VM_READ;
            // buf has cap + 1 writable u16s.
            let n = unsafe { K32GetModuleBaseNameW(p, h, buf.as_mut_ptr(), cap) };
            if n == 0 || n >= cap - 1 {
                return Err(format!(
                    "{}: a 32-bit module name of process {pid} cannot be read; nothing was sent",
                    only::REFUSED
                ));
            }
            mods32.push((h, String::from_utf16_lossy(&buf[..n as usize])));
        }
        only::wow64_modules(&mods32, &mods64, pid, image)
    }

    #[cfg(target_pointer_width = "64")]
    fn wow64_overlay_module(pid: u32, image: &str) -> Result<Option<String>, String> {
        // SAFETY: handle opened for module queries and VM reads, closed below.
        let p = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
        if p == 0 {
            return Err(format!(
                "{}: process {pid} cannot be opened to list its 32-bit modules; nothing was sent",
                only::REFUSED
            ));
        }
        let res = wow64_overlay_from(p, pid, image);
        // SAFETY: closing the process handle opened above.
        unsafe { CloseHandle(p) };
        res
    }

    /// The entries of the `only` request being served, if any.
    fn guarded() -> Option<Vec<String>> {
        super::GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Under the guard, `guard_window` for `w`, the window that is about to get the input;
    /// Ok without one.
    pub fn guard_final(w: Hwnd) -> Result<(), String> {
        match guarded() {
            Some(entries) => guard_window(w, &entries),
            None => Ok(()),
        }
    }

    /// Under the guard, `guard_final` for the windows hardware keys go to now: the foreground
    /// window and its thread's focused window.
    pub fn guard_foreground() -> Result<(), String> {
        if guarded().is_none() {
            return Ok(());
        }
        // SAFETY: plain query.
        let fg = unsafe { GetForegroundWindow() };
        if fg == 0 {
            return Err(format!(
                "{}: no foreground window; nothing was sent",
                only::REFUSED
            ));
        }
        guard_final(fg)?;
        // SAFETY: plain queries; info is a valid out-structure with its size set.
        let focus = unsafe {
            let tid = GetWindowThreadProcessId(fg, std::ptr::null_mut());
            let mut info = GuiThreadInfo {
                size: std::mem::size_of::<GuiThreadInfo>() as u32,
                ..Default::default()
            };
            if tid != 0 && GetGUIThreadInfo(tid, &mut info) != 0 {
                info.focus
            } else {
                0
            }
        };
        if focus != 0 && focus != fg {
            guard_final(focus)?;
        }
        Ok(())
    }
    /// Ask a window to close the way its title-bar close button does (WM_CLOSE).
    /// The full program path of process `pid` (`QueryFullProcessImageNameW`), if readable.
    fn image_of(pid: u32) -> Option<String> {
        // SAFETY: query-only handle, closed before returning; buf/len describe a writable buffer.
        unsafe {
            let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if p == 0 {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(p);
            ok.then(|| String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]))
        }
    }

    /// Ask the hidden top-level windows of the desktop (tray owners, message-only helpers of
    /// apps that hide on close, e.g. Pidgin) to end, the way Windows asks at log-off:
    /// WM_QUERYENDSESSION, then WM_ENDSESSION to each one that agrees, ENDSESSION_CLOSEAPP,
    /// 2 s each at most, [`super::ENDSESSION_BUDGET_MS`] in all, and never to a hung thread.
    /// With `folder`, only windows of processes whose program is in that folder (the app's
    /// own: Wine's explorer and services, and other apps, are left alone). Visible windows are
    /// left to `close` (WM_CLOSE: the app may ask its person about unsaved work). This
    /// helper's own windows are skipped. Returns how many hidden windows were asked, ended,
    /// refused and skipped (out of time).
    pub fn endsession(folder: Option<&str>) -> Result<String, String> {
        let mut v: Vec<Hwnd> = Vec::new();
        // SAFETY: collect only pushes into v, which outlives the call.
        unsafe { EnumWindows(collect, &mut v as *mut _ as isize) };
        // SAFETY: plain query.
        let me = unsafe { GetCurrentProcessId() };
        let t0 = std::time::Instant::now();
        let (mut asked, mut ended, mut refused, mut skipped) = (0u32, 0u32, 0u32, 0u32);
        let mut images: std::collections::HashMap<u32, bool> = Default::default();
        for h in v {
            let mut pid = 0u32;
            // SAFETY: plain queries on an enumerated window; pid is a valid out-pointer.
            let (visible, _) =
                unsafe { (IsWindowVisible(h), GetWindowThreadProcessId(h, &mut pid)) };
            if visible != 0 || pid == me || pid == 0 {
                continue;
            }
            if let Some(f) = folder {
                let ours = *images
                    .entry(pid)
                    .or_insert_with(|| image_of(pid).is_some_and(|i| super::in_folder(&i, f)));
                if !ours {
                    continue;
                }
            }
            if t0.elapsed().as_millis() as u64 >= super::ENDSESSION_BUDGET_MS {
                skipped += 1;
                continue;
            }
            asked += 1;
            let mut res: usize = 0;
            // SAFETY: SendMessageTimeoutW on an enumerated window; res is a valid out-pointer.
            let ok = unsafe {
                SendMessageTimeoutW(
                    h,
                    WM_QUERYENDSESSION,
                    0,
                    ENDSESSION_CLOSEAPP,
                    SMTO_ABORTIFHUNG,
                    2000,
                    &mut res,
                )
            };
            if ok == 0 || res == 0 {
                refused += 1;
                continue;
            }
            // SAFETY: as above.
            unsafe {
                SendMessageTimeoutW(
                    h,
                    WM_ENDSESSION,
                    1,
                    ENDSESSION_CLOSEAPP,
                    SMTO_ABORTIFHUNG,
                    2000,
                    &mut res,
                )
            };
            ended += 1;
        }
        Ok(format!(
            "{{\"asked\":{asked},\"ended\":{ended},\"refused\":{refused},\"skipped\":{skipped}}}"
        ))
    }

    /// Ask a window to close the way its title-bar close button does (WM_CLOSE).
    pub fn close(h: Hwnd) -> Result<String, String> {
        check_window(h)?;
        // SAFETY: posting to a validated window.
        if unsafe { PostMessageW(h, WM_CLOSE, 0, 0) } == 0 {
            return Err("PostMessage(WM_CLOSE) failed".into());
        }
        Ok("{\"ok\":true}".into())
    }

    pub fn menu_command(h: Hwnd, id: i64) -> Result<String, String> {
        check_window(h)?;
        // SAFETY: posting a message to a validated window.
        let ok = unsafe { PostMessageW(h, WM_COMMAND, (id as usize) & 0xFFFF, 0) };
        if ok == 0 {
            return Err("PostMessage(WM_COMMAND) failed".into());
        }
        Ok("{\"ok\":true}".into())
    }

    fn send(h: Hwnd, msg: u32, w: usize, l: isize) -> Result<usize, String> {
        // A hung thread will not answer: say so after the 250 ms probe, not after 3 s.
        if is_hung(h) {
            return Err(format!(
                "window {h} is not responding (its UI thread is busy; retry later)"
            ));
        }
        let mut res = 0usize;
        // SAFETY: res is a valid out-pointer; the timeout bounds the call.
        let ok = unsafe {
            SendMessageTimeoutW(h, msg, w, l, SMTO_ABORTIFHUNG, SEND_TIMEOUT_MS, &mut res)
        };
        if ok == 0 {
            return Err(format!(
                "window {h} is not responding: no answer to {} within {SEND_TIMEOUT_MS} ms",
                super::msg_name(msg)
            ));
        }
        Ok(res)
    }

    pub fn set_text(h: Hwnd, text: &std::ffi::OsStr) -> Result<String, String> {
        check_window(h)?;
        let w = wide(text);
        send(h, WM_SETTEXT, 0, w.as_ptr() as isize)?;
        Ok("{\"ok\":true}".into())
    }

    pub fn get_text(h: Hwnd) -> Result<String, String> {
        check_window(h)?;
        let len = send(h, WM_GETTEXTLENGTH, 0, 0)?.min(1 << 20);
        let mut buf = vec![0u16; len + 1];
        let n = send(h, WM_GETTEXT, buf.len(), buf.as_mut_ptr() as isize)?.min(len);
        let mut out = String::from("{\"text\":");
        json_str(&mut out, &String::from_utf16_lossy(&buf[..n]));
        out.push('}');
        Ok(out)
    }

    /// `type`; with `focus` its window is made the foreground window first (fg.rs) and a
    /// child `h` gets the keyboard focus; the characters are posted to `h` either way.
    pub fn type_text(h: Hwnd, text: &std::ffi::OsStr, focus: bool) -> Result<String, String> {
        check_window(h)?;
        if focus {
            let f = super::fg::imp::activate(h, true);
            let out = type_posted(h, text)?;
            return Ok(super::fg::annotate(out, &f, "messages", None));
        }
        type_posted(h, text)
    }

    fn type_posted(h: Hwnd, text: &std::ffi::OsStr) -> Result<String, String> {
        let w = wide(text);
        let steps = super::type_steps(&w[..w.len() - 1]);
        for step in &steps {
            let ok = match step {
                // SAFETY: posting to a validated window; WM_CHAR carries no pointers.
                super::TypeStep::Char(u) => unsafe { PostMessageW(h, WM_CHAR, *u as usize, 1) },
                // SAFETY: posting to a validated window; key messages carry no pointers.
                super::TypeStep::Enter => unsafe {
                    PostMessageW(h, WM_KEYDOWN, 0x0D, 1);
                    PostMessageW(h, WM_CHAR, 0x0D, 1);
                    PostMessageW(h, WM_KEYUP, 0x0D, (1 | (1 << 30) | (1 << 31)) as isize)
                },
            };
            if ok == 0 {
                return Err("PostMessage failed".into());
            }
        }
        let enters = steps
            .iter()
            .filter(|s| **s == super::TypeStep::Enter)
            .count();
        Ok(format!(
            "{{\"ok\":true,\"chars\":{},\"enters\":{enters}}}",
            steps.len() - enters
        ))
    }

    /// Where a key for `h` goes: like a keyboard, to the focused control when `h` is a
    /// top-level window whose thread has focus on one of its children (Notepad++'s editor,
    /// a dialog's field); otherwise `h` itself.
    fn key_target(h: Hwnd) -> Hwnd {
        // SAFETY: plain queries; info is a valid out-structure with its size set.
        unsafe {
            if GetAncestor(h, GA_ROOT) != h {
                return h;
            }
            let tid = GetWindowThreadProcessId(h, std::ptr::null_mut());
            let mut info = GuiThreadInfo {
                size: std::mem::size_of::<GuiThreadInfo>() as u32,
                ..Default::default()
            };
            if tid != 0
                && GetGUIThreadInfo(tid, &mut info) != 0
                && info.focus != 0
                && IsChild(h, info.focus) != 0
            {
                info.focus
            } else {
                h
            }
        }
    }

    /// Press a key, or a chord ("ctrl+s", "alt+f4"; `sync_ms` bounds the wait for the
    /// app to process a chord, see `chord`). With `fg_hold` (the `fg` prefix: hold time in
    /// ms) the window is made the foreground window first and the key is hardware input
    /// held that long (fg.rs), so raw input, DirectInput and GetAsyncKeyState see it too;
    /// if the window cannot be activated the key is posted as without it.
    pub fn key(
        h: Hwnd,
        spec: &str,
        sync_ms: Option<u32>,
        fg_hold: Option<u32>,
    ) -> Result<String, String> {
        check_window(h)?;
        let c = super::keys::parse(spec)?;
        if let Some(hold) = fg_hold {
            let f = super::fg::imp::activate(h, true);
            let note = match (f.ok, f.child_focus_failed) {
                (true, true) => {
                    "the control did not take the keyboard focus: the key was posted to it"
                        .to_string()
                }
                (true, false) => match super::fg::imp::still_foreground(f.root) {
                    Ok(()) => {
                        let target = key_target(h);
                        let mut out = format!("{{\"ok\":true,\"target\":{target},\"key\":");
                        json_str(&mut out, spec);
                        out.push('}');
                        let send = || super::fg::imp::keys(c, hold).map(|()| out);
                        let r = match sync_ms {
                            Some(ms) => synced(target, ms, send, || {})?,
                            None => send()?,
                        };
                        return Ok(super::fg::annotate(r, &f, "input", None));
                    }
                    Err(e) => e,
                },
                (false, _) => "not the foreground window: the key was posted to it".to_string(),
            };
            let out = key_posted(h, spec, c, sync_ms)?;
            return Ok(super::fg::annotate(out, &f, "messages", Some(&note)));
        }
        key_posted(h, spec, c, sync_ms)
    }

    fn key_posted(
        h: Hwnd,
        spec: &str,
        c: super::keys::Chord,
        sync_ms: Option<u32>,
    ) -> Result<String, String> {
        // an Alt tap goes the chord way too: WM_SYSKEY* messages, synced
        if c.has_modifiers() || c.is_alt_tap() {
            return chord(h, spec, c, sync_ms.unwrap_or(CHORD_WAIT_MS));
        }
        let target = key_target(h);
        guard_final(target)?;
        let code = c.vk;
        // SAFETY: posting to a validated window.
        unsafe {
            PostMessageW(target, WM_KEYDOWN, code as usize, 1);
            if code == 0x0D || code == 0x09 || code == 0x1B || code == 0x08 {
                PostMessageW(target, WM_CHAR, code as usize, 1);
            }
            PostMessageW(
                target,
                WM_KEYUP,
                code as usize,
                (1 | (1 << 30) | (1 << 31)) as isize,
            );
        }
        let out = format!("{{\"ok\":true,\"target\":{target}}}");
        match sync_ms {
            Some(ms) => synced(target, ms, || Ok(out), || {}),
            None => Ok(out),
        }
    }

    /// Default bound on a chord's wait when the controller gave none.
    const CHORD_WAIT_MS: u32 = 5_000;

    /// A modifier chord the way a keyboard delivers it, as posted messages (without `fg`,
    /// which sends it as the environment's keyboard instead): the helper shares the window thread's input
    /// state (AttachThreadInput), marks the modifiers held in it (SetKeyboardState), posts
    /// the key messages (WM_SYS* with the Alt bit for Alt chords), waits until the thread
    /// has processed them (the sync marker) and restores the state. So GetKeyState,
    /// TranslateAccelerator (Ctrl+S) and TranslateMessage (Ctrl+A -> 0x01) in the app see
    /// the modifiers; GetAsyncKeyState (the physical keyboard) does not.
    fn chord(h: Hwnd, spec: &str, c: super::keys::Chord, ms: u32) -> Result<String, String> {
        let target = key_target(h);
        guard_final(target)?;
        // SAFETY: plain calls with a validated window.
        let (me, tid) = unsafe {
            (
                GetCurrentThreadId(),
                GetWindowThreadProcessId(target, std::ptr::null_mut()),
            )
        };
        // SAFETY: attaching our own thread's input to the window's thread; undone below.
        if tid == 0 || unsafe { AttachThreadInput(me, tid, 1) } == 0 {
            return Err(format!(
                "could not share keyboard state with the thread of window {target} (AttachThreadInput failed); use `menu` for the command instead"
            ));
        }
        let mut saved = [0u8; 256];
        // SAFETY: 256-byte buffers, as the API requires.
        unsafe {
            GetKeyboardState(saved.as_mut_ptr());
            let mut held = saved;
            for vk in c.held() {
                held[vk as usize] |= 0x80;
            }
            SetKeyboardState(held.as_ptr());
        }
        let restore = move || {
            // SAFETY: restoring the state read above and detaching what we attached.
            unsafe {
                SetKeyboardState(saved.as_ptr());
                AttachThreadInput(me, tid, 0);
            }
        };
        // SAFETY: plain call.
        let msgs = c.messages(|vk| unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC) });
        let mut out = format!("{{\"ok\":true,\"target\":{target},\"key\":");
        json_str(&mut out, spec);
        out.push('}');
        synced(
            target,
            ms,
            || {
                for (m, w, l) in msgs {
                    // SAFETY: posting to a validated window.
                    if unsafe { PostMessageW(target, m, w, l) } == 0 {
                        return Err("PostMessage failed".into());
                    }
                }
                Ok(out)
            },
            restore,
        )
    }

    /// Click at client coordinates of `h`. The message goes to the deepest visible,
    /// enabled child under the point, in that child's client coordinates. Buttons get
    /// WM_COMMAND/BN_CLICKED to their parent instead (no focus needed). With `fg_hold` (the
    /// `fg` prefix: hold time in ms) the window is made the foreground window first and the
    /// click is hardware input where it can be (fg.rs).
    pub fn click(
        h: Hwnd,
        at: Option<(i32, i32)>,
        button: &str,
        fg_hold: Option<u32>,
        settle_ms: u32,
    ) -> Result<String, String> {
        check_window(h)?;
        let mut target = h;
        let (x, y) = at.unwrap_or_else(|| {
            let mut r = Rect::default();
            // SAFETY: r is a valid out-pointer.
            unsafe { GetClientRect(h, &mut r) };
            (r.right / 2, r.bottom / 2)
        });
        let mut p = Point { x, y };
        // The window a person's click there reaches: WindowFromPoint's z-order and visibility
        // (the topmost shown window under the point, overlapping siblings included), when that is
        // h or one of its children. Steam's store CefBrowserWindow overlaps the SteamUI one; a
        // ChildWindowFromPointEx descent picks the topmost child whose rect holds the point,
        // without WindowFromPoint's window-region and HTTRANSPARENT hit tests. Otherwise
        // (another window covers the point, or it is off screen) the descent below, as before.
        let mut s = p;
        // SAFETY: s is a valid in/out point; 0 = screen coordinates.
        unsafe { MapWindowPoints(h, 0, &mut s, 1) };
        // SAFETY: plain query with a by-value point.
        let under = unsafe { WindowFromPoint(s) };
        // SAFETY: plain query on two window handles; stale ones return 0.
        if under != 0 && under != h && unsafe { IsChild(h, under) } != 0 {
            // SAFETY: s is a valid in/out point.
            unsafe { MapWindowPoints(0, under, &mut s, 1) };
            target = under;
            p = s;
        }
        for _ in 0..16 {
            // SAFETY: plain query with a by-value point.
            let child =
                unsafe { ChildWindowFromPointEx(target, p, CWP_SKIPINVISIBLE | CWP_SKIPDISABLED) };
            // Descend only into genuine children: Wine can return an unrelated window
            // (observed: a toolbar sibling for a point inside an Open button).
            // SAFETY: plain query on two window handles; stale ones return 0.
            if child == 0 || child == target || unsafe { IsChild(target, child) } == 0 {
                break;
            }
            // SAFETY: p is a valid in/out point.
            unsafe { MapWindowPoints(target, child, &mut p, 1) };
            target = child;
        }
        guard_final(target)?;
        let class = class_of(target).to_ascii_lowercase();
        let Some(hold) = fg_hold else {
            return click_posted(target, p, button, &class);
        };
        // `fg`: the window becomes the foreground window, then a hardware click where it can
        // be one (fg.rs); otherwise the posted click below, with the reason as `note`.
        let f = super::fg::imp::activate(h, false);
        // SAFETY: plain query.
        let is_button = !matches!(button, "right" | "double")
            && class.contains("button")
            && unsafe { GetParent(target) } != 0;
        let note = if !f.ok {
            "not the foreground window: the click was posted to it".to_string()
        } else if is_button {
            "a button is clicked through WM_COMMAND (BN_CLICKED) to its parent".to_string()
        } else {
            match super::fg::imp::click_point(f.root, target, p) {
                Ok(s) => {
                    super::fg::imp::click(s, button, hold, settle_ms)?;
                    return Ok(super::fg::annotate(
                        click_reply(target, p),
                        &f,
                        "input",
                        None,
                    ));
                }
                Err(e) => format!("{e}: the click was posted"),
            }
        };
        let out = click_posted(target, p, button, &class)?;
        Ok(super::fg::annotate(out, &f, "messages", Some(&note)))
    }

    /// The click as posted messages (buttons: WM_COMMAND to the parent).
    fn click_posted(target: Hwnd, p: Point, button: &str, class: &str) -> Result<String, String> {
        let lparam = ((p.y as u32 & 0xFFFF) << 16 | (p.x as u32 & 0xFFFF)) as isize;
        // SAFETY: posting to windows we just enumerated.
        unsafe {
            match button {
                "right" => {
                    PostMessageW(target, WM_RBUTTONDOWN, MK_RBUTTON, lparam);
                    PostMessageW(target, WM_RBUTTONUP, 0, lparam);
                }
                "double" => {
                    PostMessageW(target, WM_LBUTTONDOWN, MK_LBUTTON, lparam);
                    PostMessageW(target, WM_LBUTTONUP, 0, lparam);
                    PostMessageW(target, WM_LBUTTONDBLCLK, MK_LBUTTON, lparam);
                    PostMessageW(target, WM_LBUTTONUP, 0, lparam);
                }
                _ => {
                    let parent = GetParent(target);
                    if class.contains("button") && parent != 0 {
                        // Invoke the way the button itself reports a click: WM_COMMAND
                        // (BN_CLICKED = 0 in the high word) to its parent. Unlike BM_CLICK
                        // this needs no focus or activation, so it works on background
                        // windows (standard dialogs and Delphi VCL alike).
                        // An automatic check box / radio button changes its own state
                        // before it notifies; BN_CLICKED alone left the .NET Framework
                        // and InstallShield licence boxes unticked (Install stayed
                        // disabled). Same thread queue, so the state lands first.
                        let style = GetWindowLongW(target, GWL_STYLE) as u32;
                        let cur = if style & 0xF == 9 {
                            0
                        } else {
                            send(target, BM_GETCHECK, 0, 0).unwrap_or(0)
                        };
                        if let Some(next) = super::auto_check_after_click(style, cur) {
                            if style & 0xF == 9 {
                                uncheck_radio_group(parent, target);
                            }
                            PostMessageW(target, BM_SETCHECK, next, 0);
                        }
                        let id = GetDlgCtrlID(target) as usize & 0xFFFF;
                        PostMessageW(parent, WM_COMMAND, id, target);
                    } else {
                        PostMessageW(target, WM_LBUTTONDOWN, MK_LBUTTON, lparam);
                        PostMessageW(target, WM_LBUTTONUP, 0, lparam);
                    }
                }
            }
        }
        Ok(click_reply(target, p))
    }

    fn click_reply(target: Hwnd, p: Point) -> String {
        let mut out = format!("{{\"ok\":true,\"target\":{target},\"class\":");
        json_str(&mut out, &class_of(target));
        let _ = write!(out, ",\"x\":{},\"y\":{}}}", p.x, p.y);
        out
    }

    /// What the button proc does for a clicked BS_AUTORADIOBUTTON: clear the other
    /// automatic radio buttons of its group (GetNextDlgGroupItem order, as Windows does).
    fn uncheck_radio_group(parent: Hwnd, radio: Hwnd) {
        let mut h = radio;
        for _ in 0..64 {
            // SAFETY: plain query on windows of one dialog.
            h = unsafe { GetNextDlgGroupItem(parent, h, 0) };
            if h == 0 || h == radio {
                break;
            }
            // SAFETY: plain query on a window handle.
            let style = unsafe { GetWindowLongW(h, GWL_STYLE) } as u32;
            if class_of(h).eq_ignore_ascii_case("button") && style & 0xF == 9 {
                // SAFETY: posting to a window of the same dialog.
                unsafe { PostMessageW(h, BM_SETCHECK, 0, 0) };
            }
        }
    }

    /// Run one request inside the window's owning process: hook
    /// the window's thread with capture.dll (same bitness as this helper), post the
    /// registered `message` with a fresh request id, and wait for the DLL's output file.
    /// Ok(None): capture.dll is not installed.
    fn in_process(
        h: Hwnd,
        message: &str,
        lparam: isize,
        path_of: fn(usize) -> String,
    ) -> Result<Option<Vec<u8>>, String> {
        check_window(h)?;
        // A hung thread will not read the request: say so now instead of after 5 s.
        if is_hung(h) {
            return Err(format!(
                "window {h} is not responding (its UI thread is busy; retry later)"
            ));
        }
        let mut pid = 0u32;
        // SAFETY: valid window and out-pointer.
        let tid = unsafe { GetWindowThreadProcessId(h, &mut pid) };
        let Some(hook) = Hook::install(tid, pid)? else {
            return Ok(None);
        };
        let msg = registered(message);
        let request = request_id();
        let path = path_of(request);
        // SAFETY: posting to a validated window.
        unsafe { PostMessageW(h, msg, request, lparam) };
        let mut result = Err(format!(
            "window {h} did not process the {message} request within 5 s (is its message loop running?)"
        ));
        for _ in 0..250 {
            if let Ok(b) = std::fs::read(&path) {
                let _ = std::fs::remove_file(&path);
                result = Ok(Some(b));
                break;
            }
            if std::fs::metadata(format!("{path}.err")).is_ok() {
                let _ = std::fs::remove_file(format!("{path}.err"));
                result = Err(format!("in-process {message} failed"));
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(hook);
        result
    }

    /// capture.dll's WH_GETMESSAGE hook on one thread, removed (and the module reference
    /// released) on drop. Wine loads the DLL into the thread's process at its next
    /// GetMessage/PeekMessage, so the DLL's bitness, i.e. this helper's, must match it.
    pub struct Hook {
        module: isize,
        hook: isize,
    }

    /// The machine field of the main image of process `pid` (0x8664 for x86-64 and ARM64EC
    /// programs, 0xaa64 for ARM64), or None when it cannot be read.
    fn process_machine(pid: u32) -> Option<u16> {
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        // SAFETY: plain call; the handle is closed below.
        let p = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if p == 0 {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        // SAFETY: buf/len describe a writable buffer; p is a process handle.
        let ok = unsafe { QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut len) };
        // SAFETY: closing our handle.
        unsafe { CloseHandle(p) };
        if ok == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        let mut head = [0u8; 4096];
        use std::io::Read;
        let n = std::fs::File::open(path).ok()?.read(&mut head).ok()?;
        let pe = u32::from_le_bytes(head.get(0x3c..0x40)?.try_into().ok()?) as usize;
        if head.get(pe..pe + 4)? != b"PE\0\0" || pe + 6 > n {
            return None;
        }
        Some(u16::from_le_bytes([head[pe + 4], head[pe + 5]]))
    }

    /// RVA of export `name` in the PE file `data` (no forwarders), or None.
    fn export_rva(data: &[u8], name: &[u8]) -> Option<u32> {
        let u16at = |o: usize| Some(u16::from_le_bytes(data.get(o..o + 2)?.try_into().ok()?));
        let u32at = |o: usize| Some(u32::from_le_bytes(data.get(o..o + 4)?.try_into().ok()?));
        let pe = u32at(0x3c)? as usize;
        let nsec = u16at(pe + 6)? as usize;
        let opt = pe + 24;
        let opt_size = u16at(pe + 20)? as usize;
        let dir = match u16at(opt)? {
            0x20b => opt + 112,
            0x10b => opt + 96,
            _ => return None,
        };
        let exp_rva = u32at(dir)?;
        let secs = opt + opt_size;
        // file offset of an RVA through the section table
        let off = |rva: u32| -> Option<usize> {
            (0..nsec).find_map(|i| {
                let s = secs + i * 40;
                let (va, vsize, raw) = (
                    u32at(s + 12)?,
                    u32at(s + 8)?.max(u32at(s + 16)?),
                    u32at(s + 20)?,
                );
                (rva >= va && rva < va + vsize).then(|| (rva - va + raw) as usize)
            })
        };
        let e = off(exp_rva)?;
        let (nnames, funcs, names, ords) = (
            u32at(e + 24)?,
            off(u32at(e + 28)?)?,
            off(u32at(e + 32)?)?,
            off(u32at(e + 36)?)?,
        );
        (0..nnames as usize).find_map(|i| {
            let n = off(u32at(names + 4 * i)?)?;
            let s = data.get(n..n + name.len() + 1)?;
            if &s[..name.len()] != name || s[name.len()] != 0 {
                return None;
            }
            u32at(funcs + 4 * u16at(ords + 2 * i)? as usize)
        })
    }

    /// The WH_GETMESSAGE hook for an x86-64 (or ARM64EC) process from this native arm64 helper
    /// (arm64-wine.md phase 4): such a process cannot load our arm64 capture.dll, so the hook
    /// names the x86-64 capture.dll (`x64\capture.dll` next to the helper), which the target
    /// loads and runs through its x86-64 emulator. Wine keeps a hook as module path + offset
    /// from the module base (win32u `NtUserSetWindowsHookEx`, user32 `get_hook_proc`), so the
    /// DLL never has to be loaded here: the offset is the export's RVA from the file.
    fn install_foreign(tid: u32, dll_path: &std::path::Path) -> Result<Option<isize>, String> {
        let Ok(data) = std::fs::read(dll_path) else {
            return Ok(None);
        };
        let rva =
            export_rva(&data, b"vmmate_hook").ok_or("x64 capture.dll has no vmmate_hook export")?;
        type SetHookEx =
            unsafe extern "system" fn(isize, *const UnicodeString, u32, i32, isize, Bool) -> isize;
        let w32u: Vec<u16> = "win32u.dll"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: NUL-terminated names; win32u is loaded in every GUI-capable process.
        let f = unsafe {
            GetProcAddress(
                GetModuleHandleW(w32u.as_ptr()),
                c"NtUserSetWindowsHookEx".as_ptr().cast(),
            )
        };
        if f == 0 {
            return Err("win32u has no NtUserSetWindowsHookEx".into());
        }
        // SAFETY: the signature of win32u's NtUserSetWindowsHookEx.
        let set: SetHookEx = unsafe { std::mem::transmute(f) };
        let mut path: Vec<u16> = dll_path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .collect();
        let us = UnicodeString {
            len: (path.len() * 2) as u16,
            max: (path.len() * 2) as u16,
            buf: path.as_mut_ptr(),
        };
        // Any non-zero base works: only proc - base (the RVA) reaches the server.
        const BASE: isize = 0x1000_0000;
        // SAFETY: valid UNICODE_STRING for the call's duration; a thread hook on tid.
        let hook = unsafe { set(BASE, &us, tid, WH_GETMESSAGE, BASE + rva as isize, 0) };
        if hook == 0 {
            return Err("NtUserSetWindowsHookEx failed for the x86-64 capture.dll".into());
        }
        Ok(Some(hook))
    }

    #[repr(C)]
    struct UnicodeString {
        len: u16,
        max: u16,
        buf: *mut u16,
    }

    impl Hook {
        /// Ok(None): capture.dll is not installed next to the helper.
        pub fn install(tid: u32, pid: u32) -> Result<Option<Hook>, String> {
            let dir = std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.to_path_buf()))
                .ok_or("cannot locate helper directory")?;
            // A native arm64 helper and an emulated target: the capture.dll of the target's
            // machine (x86-64/ARM64EC: x64\, i386 under WoW64: x86\), arm64-wine.md 9 and 10.
            if cfg!(target_arch = "aarch64") {
                let sub = match process_machine(pid) {
                    Some(0x8664) => Some("x64"),
                    Some(0x014c) => Some("x86"),
                    _ => None,
                };
                if let Some(sub) = sub {
                    return Ok(install_foreign(tid, &dir.join(sub).join("capture.dll"))?
                        .map(|hook| Hook { module: 0, hook }));
                }
            }
            let dll_path = dir.join("capture.dll");
            let dll: Vec<u16> = dll_path
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: dll is NUL-terminated; the module is freed on drop or below.
            let module = unsafe { LoadLibraryW(dll.as_ptr()) };
            if module == 0 {
                return Ok(None);
            }
            // SAFETY: NUL-terminated export name; module is loaded.
            let hook_proc = unsafe { GetProcAddress(module, c"vmmate_hook".as_ptr().cast()) };
            if hook_proc == 0 || tid == 0 {
                // SAFETY: module was loaded above.
                unsafe { FreeLibrary(module) };
                return Err("capture.dll has no vmmate_hook export or window has no thread".into());
            }
            // SAFETY: installs a thread hook from a loaded module; removed on drop.
            let hook = unsafe { SetWindowsHookExW(WH_GETMESSAGE, hook_proc, module, tid) };
            if hook == 0 {
                // SAFETY: as above.
                unsafe { FreeLibrary(module) };
                return Err(
                    "SetWindowsHookExW failed (process bitness must match the helper)".into(),
                );
            }
            Ok(Some(Hook { module, hook }))
        }
    }

    impl Drop for Hook {
        fn drop(&mut self) {
            // SAFETY: removing the hook we installed and releasing our module reference.
            unsafe {
                UnhookWindowsHookEx(self.hook);
                if self.module != 0 {
                    FreeLibrary(self.module);
                }
            }
        }
    }

    fn registered(name: &str) -> u32 {
        let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: NUL-terminated name.
        unsafe { RegisterWindowMessageW(name.as_ptr()) }
    }

    /// A request id no other request of this or another helper uses at the same time.
    fn request_id() -> usize {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        // SAFETY: plain calls.
        let (tick, pid) = unsafe { (GetTickCount() as usize, GetCurrentProcessId() as usize) };
        (tick ^ (pid << 12)).wrapping_add(N.fetch_add(1, Ordering::Relaxed) << 24)
    }

    /// Longest `sync` wait the helper accepts (the controller's request limit is 60 s).
    pub const SYNC_MAX_MS: u32 = 30_000;

    /// Deliver input with `input` and wait (up to `timeout_ms`) until the window's thread
    /// has processed it: a marker thread message goes into its queue behind the input and
    /// capture.dll's hook sets an event once it comes out with nothing left queued (see
    /// shared::sync_step). Appends `"sync":{"idle","ms"}` to the input's JSON reply.
    /// `after` runs once the wait is over (or failed), on every path: a chord restores the
    /// keyboard state there.
    pub fn synced(
        h: Hwnd,
        timeout_ms: u32,
        input: impl FnOnce() -> Result<String, String>,
        after: impl FnOnce(),
    ) -> Result<String, String> {
        struct Defer<F: FnOnce()>(Option<F>);
        impl<F: FnOnce()> Drop for Defer<F> {
            fn drop(&mut self) {
                if let Some(f) = self.0.take() {
                    f();
                }
            }
        }
        let _after = Defer(Some(after));
        check_window(h)?;
        let mut pid = 0u32;
        // SAFETY: valid window and out-pointer.
        let tid = unsafe { GetWindowThreadProcessId(h, &mut pid) };
        if tid == 0 {
            return Err(format!("no such window: {h}"));
        }
        // SAFETY: plain call.
        let me = unsafe { GetCurrentProcessId() };
        // A native arm64 helper hooks i386 (WoW64) processes too, with their own capture.dll
        // (`Hook::install`, `install_foreign`).
        if !cfg!(target_arch = "aarch64") && is_wow64(pid) != is_wow64(me) {
            return Err(format!(
                "{}: window {h} belongs to a {}-bit process",
                super::wire::ARCH_MISMATCH,
                if is_wow64(pid) { 32 } else { 64 }
            ));
        }
        let t0 = std::time::Instant::now();
        let hook = Hook::install(tid, pid)?;
        let request = request_id();
        let ev_name: Vec<u16> = super::shared::sync_event_name(request)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: NUL-terminated name; the handle is closed below.
        let ev = unsafe { CreateEventW(0, 1, 0, ev_name.as_ptr()) };
        let result = input();
        let sync = match (&result, &hook) {
            (Err(_), _) => None,
            (Ok(_), None) => {
                // No hook to tell: give the app a moment (a chord's state stays set).
                std::thread::sleep(std::time::Duration::from_millis(u64::from(
                    timeout_ms.min(200),
                )));
                Some(
                    "{\"idle\":null,\"error\":\"capture.dll is not installed in this environment (env_create a new one)\"}"
                        .to_string(),
                )
            }
            (Ok(_), Some(_)) if ev == 0 => {
                Some("{\"idle\":null,\"error\":\"CreateEvent failed\"}".to_string())
            }
            (Ok(_), Some(_)) => {
                let msg = registered(super::shared::SYNC_MESSAGE);
                // SAFETY: posting a thread message.
                let posted = unsafe { PostThreadMessageW(tid, msg, request, 0) } != 0;
                // SAFETY: ev is a valid event handle.
                let idle =
                    posted && unsafe { WaitForSingleObject(ev, timeout_ms.min(SYNC_MAX_MS)) } == 0;
                let ms = t0.elapsed().as_millis();
                Some(if !posted {
                    format!(
                        "{{\"idle\":true,\"ms\":{ms},\"note\":\"the window's thread has exited\"}}"
                    )
                } else if idle {
                    format!("{{\"idle\":true,\"ms\":{ms}}}")
                } else {
                    // SAFETY: IsWindow accepts any value.
                    let hung = unsafe { IsWindow(h) } != 0 && is_hung(h);
                    format!("{{\"idle\":false,\"ms\":{ms},\"hung\":{hung}}}")
                })
            }
        };
        drop(hook);
        if ev != 0 {
            // SAFETY: our own handle.
            unsafe { CloseHandle(ev) };
        }
        let mut json = result?;
        if let Some(sync) = sync
            && json.ends_with('}')
        {
            json.pop();
            json.push_str(",\"sync\":");
            json.push_str(&sync);
            json.push('}');
        }
        Ok(json)
    }

    /// Screenshot rendered inside the app process; direct capture only without the DLL.
    pub fn screenshot(h: Hwnd, full: bool) -> Result<Vec<u8>, String> {
        match in_process(h, "vmmate_capture_v1", full as isize, |r| {
            format!("C:\\vmmate\\io\\cap-{r}.bmp")
        })? {
            Some(b) => Ok(b),
            None => screenshot_direct(h)
                .map_err(|e| format!("{e} (capture.dll not found, direct capture used)")),
        }
    }

    /// Direct capture from the helper process. Works only for windows the helper can
    /// render (fails cross-process under Wine); kept as a fallback.
    pub fn screenshot_direct(h: Hwnd) -> Result<Vec<u8>, String> {
        check_window(h)?;
        let r = rect_of(h);
        let (w, hgt) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || hgt <= 0 || w > 8192 || hgt > 8192 {
            return Err(format!("window {h} has unusable size {w}x{hgt}"));
        }
        let bmi = BitmapInfo {
            header: BitmapInfoHeader {
                size: std::mem::size_of::<BitmapInfoHeader>() as u32,
                width: w,
                height: -hgt,
                planes: 1,
                bit_count: 32,
                compression: 0,
                size_image: 0,
                x_ppm: 0,
                y_ppm: 0,
                clr_used: 0,
                clr_important: 0,
            },
            colors: [0],
        };
        let n = (w as usize) * (hgt as usize) * 4;
        // SAFETY: standard GDI sequence; every created object is released below and
        // `bits` is only read while the DIB section is alive.
        unsafe {
            let mem = CreateCompatibleDC(0);
            if mem == 0 {
                return Err("CreateCompatibleDC failed".into());
            }
            let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem, &bmi, 0, &mut bits, 0, 0);
            if dib == 0 || bits.is_null() {
                DeleteDC(mem);
                return Err("CreateDIBSection failed".into());
            }
            let old = SelectObject(mem, dib);
            let mut ok = PrintWindow(h, mem, PW_RENDERFULLCONTENT) != 0;
            let mut pixels = std::slice::from_raw_parts(bits as *const u8, n).to_vec();
            if !ok || pixels.iter().all(|&b| b == 0) {
                let wdc = GetWindowDC(h);
                if wdc != 0 {
                    ok = BitBlt(mem, 0, 0, w, hgt, wdc, 0, 0, SRCCOPY) != 0;
                    ReleaseDC(h, wdc);
                    pixels = std::slice::from_raw_parts(bits as *const u8, n).to_vec();
                }
            }
            SelectObject(mem, old);
            DeleteObject(dib);
            DeleteDC(mem);
            if !ok {
                return Err("PrintWindow and BitBlt both failed".into());
            }
            Ok(bmp(w, hgt, &pixels))
        }
    }

    pub fn osarg(a: &OsString) -> &std::ffi::OsStr {
        a.as_os_str()
    }
}

/// The input command after `fg` (`fg <cmd> ...` or `fg sync <ms> <cmd> ...`): only `click`,
/// `key` and `type` take it.
fn fg_command<'a>(rest: &[&'a str]) -> Result<&'a str, String> {
    let inner = match rest.first() {
        Some(&"sync") => rest.get(2).copied(),
        w => w.copied(),
    };
    match inner {
        Some(c @ ("click" | "key" | "type")) => Ok(c),
        _ => Err(format!("fg: not click, key or type: {inner:?}")),
    }
}

/// `fg <input command> ...` (also `fg sync <ms> <input command> ...`): `click`, `key` and
/// `type` make their window the foreground window first and deliver hardware input where
/// they can (fg.rs); `key` and `click` then take an optional hold time in ms as their last
/// argument. Without the prefix they post window messages and change no focus.
/// The entries of the `only` request being served (only.rs): set for its duration, read by
/// the input paths right before they send.
#[cfg(windows)]
static GUARD: std::sync::Mutex<Option<Vec<String>>> = std::sync::Mutex::new(None);

#[cfg(windows)]
fn dispatch(args: &[OsString]) -> Result<Vec<u8>, String> {
    match args.first().and_then(|a| a.to_str()) {
        Some("fg") => {
            let rest: Vec<&str> = args[1..].iter().map(|a| a.to_str().unwrap_or("")).collect();
            fg_command(&rest)?;
            dispatch_with(&args[1..], true)
        }
        // `only <names> <request>`: the input guard (only.rs) around one input request.
        Some("only") => {
            let names = only::names(&args.get(1).map(|a| a.to_string_lossy()).unwrap_or_default());
            let rest = &args[args.len().min(2)..];
            let words: Vec<String> = rest
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            let words: Vec<&str> = words.iter().map(String::as_str).collect();
            let h = only::target(&words)?;
            if names.is_empty() {
                return Err(format!("{}: no program names", only::REFUSED));
            }
            imp::guard_window(h as isize, &names)?;
            if words.first() == Some(&only::CHECK) {
                return Ok(br#"{"allowed":true}"#.to_vec());
            }
            // the final targets (a child under the point, the focused control, the foreground
            // window at SendInput) are checked against it right before sending
            *GUARD.lock().unwrap_or_else(|e| e.into_inner()) = Some(names);
            let r = dispatch(rest);
            *GUARD.lock().unwrap_or_else(|e| e.into_inner()) = None;
            r
        }
        _ => dispatch_with(args, false),
    }
}

#[cfg(windows)]
fn dispatch_with(args: &[OsString], fg: bool) -> Result<Vec<u8>, String> {
    let s = |i: usize| -> Result<String, String> {
        args.get(i)
            .map(|a| a.to_string_lossy().into_owned())
            .ok_or_else(|| format!("missing argument {i}"))
    };
    let cmd = s(0)?;
    let hwnd = |i: usize| -> Result<isize, String> { Ok(parse_i64(&s(i)?, "hwnd")? as isize) };
    // With `fg`: the hold time (argument i, optional), else None (posted input).
    let hold = |i: usize| -> Result<Option<u32>, String> {
        if !fg {
            return Ok(None);
        }
        fg::hold(s(i).ok().as_deref()).map(Some)
    };
    let res = match cmd.as_str() {
        // `sync <timeout ms> <input command> <hwnd> ...`: the input, then wait until the
        // window's thread has processed it.
        "sync" => {
            let ms = parse_i64(&s(1)?, "sync timeout")?.clamp(1, i64::from(imp::SYNC_MAX_MS));
            let inner = &args[2..];
            let what = inner.first().map(|a| a.to_string_lossy().into_owned());
            if !matches!(
                what.as_deref(),
                Some("click" | "type" | "set_text" | "key" | "menu" | "close")
            ) {
                return Err(format!("sync: not an input command: {what:?}"));
            }
            let h = parse_i64(&s(3)?, "hwnd")? as isize;
            if what.as_deref() == Some("key") {
                // A key waits itself: a chord keeps its modifiers held until then.
                imp::key(h, &s(4)?, Some(ms as u32), hold(5)?)?
            } else {
                imp::synced(
                    h,
                    ms as u32,
                    || dispatch_with(inner, fg).map(|b| String::from_utf8_lossy(&b).into_owned()),
                    || {},
                )?
            }
        }
        "windows" => imp::windows()?,
        "focus" => imp::focus(hwnd(1)?)?,
        "procs" => imp::procs()?,
        "controls" => imp::controls(hwnd(1)?)?,
        "menus" => imp::menus(hwnd(1)?)?,
        "read_text" => imp::read_text(hwnd(1)?)?,
        "menu" => imp::menu_command(hwnd(1)?, parse_i64(&s(2)?, "menu id")?)?,
        "screenshot" => {
            return imp::screenshot(hwnd(1)?, s(2).map(|f| f == "full").unwrap_or(false));
        }
        "click" => {
            // "center center": the middle of the window's client area.
            let at = match (s(2)?.as_str(), s(3)?.as_str()) {
                ("center", "center") => None,
                (x, y) => Some((parse_i64(x, "x")? as i32, parse_i64(y, "y")? as i32)),
            };
            imp::click(
                hwnd(1)?,
                at,
                &s(4).unwrap_or_else(|_| "left".into()),
                hold(5)?,
                fg::settle(s(6).ok().as_deref())?,
            )?
        }
        "type" => imp::type_text(hwnd(1)?, imp::osarg(args.get(2).ok_or("missing text")?), fg)?,
        "set_text" => imp::set_text(hwnd(1)?, imp::osarg(args.get(2).ok_or("missing text")?))?,
        "get_text" => imp::get_text(hwnd(1)?)?,
        "key" => imp::key(hwnd(1)?, &s(2)?, None, hold(3)?)?,
        "close" => imp::close(hwnd(1)?)?,
        "endsession" => imp::endsession(args.get(1).and_then(|a| a.to_str()))?,
        "ping" => "{\"ok\":true}".to_string(),
        other => return Err(format!("unknown command {other:?}")),
    };
    Ok(res.into_bytes())
}

/// Wine's `ProcessWineMakeProcessSystem`: the process stops counting as a user process
/// (it no longer keeps the environment's wineserver alive) and gets an event that is
/// set when the server shuts down.
#[cfg(windows)]
const PROCESS_WINE_MAKE_PROCESS_SYSTEM: u32 = 1000;

/// Make this process a Wine system process; the shutdown event, None when Wine refuses.
#[cfg(windows)]
fn make_system() -> Option<isize> {
    let mut event: isize = 0;
    // SAFETY: the info buffer is a HANDLE-sized out value, as the class requires.
    let st = unsafe {
        win::NtSetInformationProcess(
            -1,
            PROCESS_WINE_MAKE_PROCESS_SYSTEM,
            (&mut event as *mut isize).cast(),
            std::mem::size_of::<*mut isize>() as u32,
        )
    };
    (st == 0 && event != 0).then_some(event)
}

/// Persistent mode: one request per frame on stdin, one reply per frame on stdout.
#[cfg(windows)]
fn serve() -> ! {
    use std::io::Write as _;
    let event = make_system();
    // Tick of the last request; 0 while one is being served.
    use std::sync::atomic::{AtomicU32, Ordering};
    static LAST: AtomicU32 = AtomicU32::new(0);
    // SAFETY: GetTickCount takes no arguments and only reads the tick counter.
    LAST.store(unsafe { win::GetTickCount() }.max(1), Ordering::SeqCst);
    // Like Wine's own system processes, leave when the environment shuts down (its last
    // user process is gone), so a helper never holds an environment up; and leave after
    // IDLE_EXIT_MS without requests (the controller stops using it 10 s earlier).
    // The watchdog sleeps until the idle deadline instead of polling every second: each wakeup
    // of an idle environment restarts the wineserver's 16 ms clock for a while (server-idle-tick.md;
    // a 1 s poll kept it at ~12 wakeups/s).
    let _ = std::thread::Builder::new().spawn(move || {
        loop {
            let last = LAST.load(Ordering::SeqCst);
            // while a request is served (last == 0), look again after a full window
            let idle = if last == 0 {
                0
            } else {
                // SAFETY: GetTickCount takes no arguments and only reads the tick counter.
                unsafe { win::GetTickCount() }.wrapping_sub(last)
            };
            if last != 0 && idle > wire::IDLE_EXIT_MS {
                // SAFETY: ExitProcess takes an exit code only and does not return; nothing borrowed outlives it.
                unsafe { win::ExitProcess(0) }
            }
            // (while a request is served, look again in a second, so the exit stays at most a
            // second late after it)
            let wait = if last == 0 {
                1000
            } else {
                (wire::IDLE_EXIT_MS - idle.min(wire::IDLE_EXIT_MS)).max(100) + 1
            };
            if let Some(event) = event {
                // SAFETY: event is the handle Wine returned above.
                if unsafe { win::WaitForSingleObject(event, wait) } == 0 {
                    // SAFETY: ExitProcess takes an exit code only and does not return; nothing borrowed outlives it.
                    unsafe { win::ExitProcess(0) }
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(wait as u64));
            }
        }
    });
    let mut input = std::io::stdin().lock();
    let mut output = std::io::stdout().lock();
    loop {
        let args = match wire::read_request(&mut input) {
            Ok(Some(a)) => a,
            // Closed by the controller, or a request we cannot parse: stop either way.
            // SAFETY: ExitProcess takes an exit code only and does not return; nothing borrowed outlives it.
            Ok(None) | Err(_) => unsafe { win::ExitProcess(0) },
        };
        LAST.store(0, Ordering::SeqCst);
        let is_ping = args.first().map(String::as_str) == Some("ping");
        let (status, bytes, exit_after) = if !is_ping && desktop::closed() {
            // This helper is still attached to a closed desktop: run nothing, tell the
            // controller to ask a fresh helper, and exit. STATUS_RESTART + status 1 ensures
            // an older controller also kills this helper and reports the error.
            (
                1 | wire::STATUS_RESTART | wire::STATUS_DESKTOP_CLOSED,
                error_json("helper desktop was closed"),
                true,
            )
        } else {
            let args: Vec<OsString> = args.into_iter().map(OsString::from).collect();
            let (status, bytes) = match dispatch(&args) {
                Ok(b) => (0, b),
                Err(e) => (1, error_json(&e)),
            };
            let (status, bytes) = if bytes.len() > wire::MAX_REPLY {
                (1, error_json("reply over the size cap"))
            } else {
                (status, bytes)
            };
            // An activation worker is still blocked in another thread's message (fg.rs): the
            // reply says this helper is leaving, so the controller never reuses it.
            let poisoned = fg::POISONED.load(Ordering::SeqCst);
            let status = if poisoned {
                status | wire::STATUS_RESTART
            } else {
                status
            };
            (status, bytes, poisoned)
        };
        if output
            .write_all(&wire::reply_header(status, bytes.len()))
            .and_then(|()| output.write_all(&bytes))
            .and_then(|()| output.flush())
            .is_err()
        {
            // SAFETY: ExitProcess takes an exit code only and does not return; nothing borrowed outlives it.
            unsafe { win::ExitProcess(0) }
        }
        if exit_after {
            // SAFETY: ExitProcess takes an exit code only and does not return; nothing borrowed outlives it.
            unsafe { win::ExitProcess(0) }
        }
        // SAFETY: GetTickCount takes no arguments and only reads the tick counter.
        LAST.store(unsafe { win::GetTickCount() }.max(1), Ordering::SeqCst);
    }
}

#[cfg(windows)]
fn error_json(e: &str) -> Vec<u8> {
    let mut j = String::from("{\"error\":");
    json_str(&mut j, e);
    j.push('}');
    j.into_bytes()
}

#[cfg(windows)]
fn main() {
    // Per-monitor-v2 DPI aware, as the pump: window rects and points are the screen's pixels.
    // DPI-unaware, a presented Retina environment (192 DPI) scaled them by half, and a negative
    // edge (a maximized window's) came back as 22369618.
    // SAFETY: no preconditions; a failure leaves the default awareness.
    unsafe { pump::sys::SetProcessDpiAwarenessContext(pump::sys::PER_MONITOR_AWARE_V2) };
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if args.len() >= 2 && args[1] == "serve" {
        // `NUL serve hold`: the early desktop hold (hold.rs), started before the helper becomes a
        // system process
        if args.get(2).is_some_and(|a| a == "hold") {
            hold::spawn();
        }
        serve();
    }
    if args.len() == 3 && args[1] == "hold" {
        hold::run(args[2].to_str().and_then(|s| s.parse().ok()).unwrap_or(0));
    }
    // The on-screen presenter's input pump (pump.rs): records on stdin until it closes.
    // `NUL input end`: it also ends with the environment's last program.
    if args.len() >= 2 && args[1] == "input" {
        pump::run(args.get(2).is_some_and(|a| a == "end"));
    }
    let Some(out) = args.first().cloned() else {
        eprintln!("usage: vmmate-helper.exe <out-file> <command> [args...]");
        std::process::exit(2);
    };
    let (code, bytes) = match dispatch(&args[1..]) {
        Ok(b) => (0, b),
        Err(e) => (1, error_json(&e)),
    };
    if std::fs::write(&out, &bytes).is_err() {
        std::process::exit(3);
    }
    std::process::exit(code);
}

#[cfg(not(windows))]
fn main() {
    eprintln!("vmmate-helper is a Windows program; build with --target i686-pc-windows-gnu");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endsession_folder_matches_whole_components() {
        assert!(in_folder(
            "C:\\Program Files (x86)\\Pidgin\\pidgin.exe",
            "c:\\program files (x86)\\pidgin"
        ));
        assert!(in_folder("C:\\App\\bin\\a.exe", "C:\\App\\"));
        assert!(!in_folder("C:\\Apple\\x.exe", "C:\\App"));
        assert!(!in_folder("C:\\windows\\explorer.exe", "C:\\App"));
        assert!(!in_folder("C:\\App", "C:\\App"));
        assert!(!in_folder("C:\\x.exe", ""));
    }

    #[test]
    fn fg_takes_only_input_commands_with_or_without_sync() {
        assert_eq!(fg_command(&["key", "1", "a"]), Ok("key"));
        assert_eq!(fg_command(&["sync", "5000", "click", "1"]), Ok("click"));
        assert_eq!(fg_command(&["sync", "5000", "type", "1", "x"]), Ok("type"));
        for bad in [
            &["set_text", "1", "x"][..],
            &["sync", "5000", "menu", "1", "2"],
            &["sync", "5000"],
            &["windows"],
            &[],
        ] {
            assert!(fg_command(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn json_escapes_quotes_controls_and_unicode() {
        let mut s = String::new();
        json_str(&mut s, "a\"b\\c\n\u{1}é");
        assert_eq!(s, "\"a\\\"b\\\\c\\n\\u0001é\"");
    }

    #[test]
    fn only_check_and_radio_styles_are_checkable() {
        assert!(checkable("Button", 3)); // BS_AUTOCHECKBOX
        assert!(checkable("TDBCheckBox", 5)); // VCL TCheckBox: BS_3STATE
        assert!(checkable("TGroupButton", 4 | 0x5000_0000)); // radio in a TRadioGroup
        assert!(checkable("Button", 9)); // BS_AUTORADIOBUTTON
        assert!(!checkable("Button", 0)); // push button
        assert!(!checkable("Button", 7)); // group box
        assert!(!checkable("Edit", 3));
    }

    #[test]
    fn a_click_sets_the_state_of_automatic_buttons_only() {
        assert_eq!(auto_check_after_click(3 | 0x5001_0000, 0), Some(1)); // auto check box: tick
        assert_eq!(auto_check_after_click(3, 1), Some(0)); // and untick
        assert_eq!(auto_check_after_click(6, 1), Some(2)); // auto 3-state: on -> indeterminate
        assert_eq!(auto_check_after_click(6, 2), Some(0));
        assert_eq!(auto_check_after_click(9, 0), Some(1)); // auto radio: always checked
        assert_eq!(auto_check_after_click(9, 1), Some(1));
        assert_eq!(auto_check_after_click(0, 0), None); // push button
        assert_eq!(auto_check_after_click(5, 0), None); // VCL TCheckBox (BS_3STATE) toggles itself
        assert_eq!(auto_check_after_click(4, 0), None); // VCL radio (BS_RADIOBUTTON)
    }

    #[test]
    fn menu_flags_only_name_set_states() {
        let f = |state| {
            let mut s = String::new();
            shared::menu_flags_json(&mut s, state);
            s
        };
        assert_eq!(f(0), "");
        assert_eq!(f(0x0800), ",\"separator\":true");
        assert_eq!(f(0x0001 | 0x0008), ",\"disabled\":true,\"checked\":true");
        assert_eq!(f(u32::MAX), "");
    }

    #[test]
    fn newlines_are_typed_as_enter() {
        use TypeStep::{Char, Enter};
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(
            type_steps(&w("a\nb\r\nc\rd")),
            vec![Char(97), Enter, Char(98), Enter, Char(99), Enter, Char(100)]
        );
        assert_eq!(type_steps(&w("\r\n\n")), vec![Enter, Enter]);
        assert_eq!(type_steps(&w("é\t")), vec![Char(0xE9), Char(9)]);
        assert_eq!(msg_name(0x000E), "WM_GETTEXTLENGTH");
        assert_eq!(msg_name(0x1234), "0x1234");
    }

    #[test]
    fn bmp_header_is_top_down_32bit() {
        let b = bmp(2, 1, &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(&b[0..2], b"BM");
        assert_eq!(
            u32::from_le_bytes(b[2..6].try_into().unwrap()) as usize,
            b.len()
        );
        assert_eq!(i32::from_le_bytes(b[22..26].try_into().unwrap()), -1);
        assert_eq!(u16::from_le_bytes(b[28..30].try_into().unwrap()), 32);
        assert_eq!(&b[54..], &[1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn sync_marker_reposts_while_input_is_queued() {
        use shared::{SYNC_MAX_ROUNDS, SyncStep, sync_step};
        const QS_KEY: u32 = 0x0001;
        const QS_POSTMESSAGE: u32 = 0x0008;
        const QS_TIMER: u32 = 0x0010;
        const QS_PAINT: u32 = 0x0020;
        // GetQueueStatus: high word = what is in the queue now, low word = new since.
        assert_eq!(sync_step(0, QS_POSTMESSAGE << 16), SyncStep::Repost(1));
        assert_eq!(sync_step(3, QS_KEY << 16), SyncStep::Repost(4));
        assert_eq!(sync_step(0, 0), SyncStep::Signal);
        // Repaints and timers come on their own schedule: not input still to process.
        assert_eq!(sync_step(0, (QS_PAINT | QS_TIMER) << 16), SyncStep::Signal);
        // Only "arrived since the last call" bits: nothing is queued now.
        assert_eq!(sync_step(0, QS_POSTMESSAGE), SyncStep::Signal);
        // An app that never stops posting to itself still gets an answer.
        assert_eq!(
            sync_step(SYNC_MAX_ROUNDS - 1, QS_POSTMESSAGE << 16),
            SyncStep::Signal
        );
        assert_eq!(shared::sync_event_name(42), "vmmate_sync_42");
    }

    #[test]
    fn integers_parse_or_explain() {
        assert_eq!(parse_i64(" 42 ", "x").unwrap(), 42);
        assert!(parse_i64("4x", "x").unwrap_err().contains("not an integer"));
    }
}
