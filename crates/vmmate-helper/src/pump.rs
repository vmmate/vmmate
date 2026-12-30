//! `helper.exe NUL input [end]`: the input pump of an on-screen presented environment. Reads
//! `inputwire` records from stdin and replays them with `SendInput`, as hardware input of the
//! environment's desktop (the focused window gets them the way a Windows keyboard and mouse
//! would deliver them). Also notes `ClipMark` and puts pasted UTF-16 text on the Windows
//! clipboard when Windows has not copied since the mark. Exits when stdin closes (the
//! presenter went away). Nothing is logged.

#[cfg(windows)]
pub(crate) mod sys {
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct MouseInput {
        pub dx: i32,
        pub dy: i32,
        pub mouse_data: u32,
        pub flags: u32,
        pub time: u32,
        pub extra: usize,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KeybdInput {
        pub vk: u16,
        pub scan: u16,
        pub flags: u32,
        pub time: u32,
        pub extra: usize,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub union InputUnion {
        pub mi: MouseInput,
        pub ki: KeybdInput,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Input {
        pub kind: u32,
        pub u: InputUnion,
    }
    pub const INPUT_MOUSE: u32 = 0;
    pub const INPUT_KEYBOARD: u32 = 1;
    pub const MOUSEEVENTF_MOVE: u32 = 0x0001;
    pub const MOUSEEVENTF_LEFTDOWN: u32 = 0x0002;
    pub const MOUSEEVENTF_LEFTUP: u32 = 0x0004;
    pub const MOUSEEVENTF_RIGHTDOWN: u32 = 0x0008;
    pub const MOUSEEVENTF_RIGHTUP: u32 = 0x0010;
    pub const MOUSEEVENTF_MIDDLEDOWN: u32 = 0x0020;
    pub const MOUSEEVENTF_MIDDLEUP: u32 = 0x0040;
    pub const MOUSEEVENTF_WHEEL: u32 = 0x0800;
    pub const MOUSEEVENTF_HWHEEL: u32 = 0x1000;
    pub const MOUSEEVENTF_VIRTUALDESK: u32 = 0x4000;
    pub const MOUSEEVENTF_ABSOLUTE: u32 = 0x8000;
    pub const KEYEVENTF_EXTENDEDKEY: u32 = 0x0001;
    pub const KEYEVENTF_KEYUP: u32 = 0x0002;
    pub const KEYEVENTF_UNICODE: u32 = 0x0004;
    pub const SM_XVIRTUALSCREEN: i32 = 76;
    pub const SM_YVIRTUALSCREEN: i32 = 77;
    pub const SM_CXVIRTUALSCREEN: i32 = 78;
    pub const SM_CYVIRTUALSCREEN: i32 = 79;

    #[link(name = "user32")]
    unsafe extern "system" {
        pub fn SendInput(n: u32, inputs: *const Input, size: i32) -> u32;
        pub fn GetSystemMetrics(index: i32) -> i32;
        pub fn MapVirtualKeyW(code: u32, map_type: u32) -> u32;
        pub fn IsWindow(hwnd: isize) -> i32;
        pub fn GetAncestor(hwnd: isize, flags: u32) -> isize;
        pub fn SetForegroundWindow(hwnd: isize) -> i32;
        pub fn SetWindowPos(
            hwnd: isize,
            after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
        pub fn PostMessageW(hwnd: isize, msg: u32, wparam: usize, lparam: isize) -> i32;
        pub fn SetProcessDpiAwarenessContext(context: isize) -> i32;
        pub fn GetWindowThreadProcessId(hwnd: isize, pid: *mut u32) -> u32;
        pub fn GetClassNameW(hwnd: isize, buf: *mut u16, n: i32) -> i32;
        pub fn GetClipboardSequenceNumber() -> u32;
        pub fn OpenClipboard(hwnd: isize) -> i32;
        pub fn CloseClipboard() -> i32;
        pub fn EmptyClipboard() -> i32;
        pub fn SetClipboardData(format: u32, mem: isize) -> isize;
        #[allow(clippy::too_many_arguments, reason = "Win32 CreateWindowExW")]
        pub fn CreateWindowExW(
            ex_style: u32,
            class: *const u16,
            name: *const u16,
            style: u32,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            parent: isize,
            menu: isize,
            instance: isize,
            param: *mut c_void,
        ) -> isize;
        pub fn DestroyWindow(hwnd: isize) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetCurrentProcessId() -> u32;
        pub fn OpenProcess(access: u32, inherit: i32, pid: u32) -> isize;
        pub fn TerminateProcess(process: isize, code: u32) -> i32;
        pub fn CloseHandle(h: isize) -> i32;
        pub fn GlobalAlloc(flags: u32, bytes: usize) -> isize;
        pub fn GlobalLock(mem: isize) -> *mut c_void;
        pub fn GlobalUnlock(mem: isize) -> i32;
        pub fn GlobalFree(mem: isize) -> isize;
    }
    pub const HWND_MESSAGE: isize = -3;
    pub const CF_UNICODETEXT: u32 = 13;
    pub const GMEM_MOVEABLE: u32 = 0x0002;
    pub const PROCESS_TERMINATE: u32 = 0x0001;
    pub const GA_ROOT: u32 = 2;
    pub const SWP_NOSIZE: u32 = 0x0001;
    pub const SWP_NOZORDER: u32 = 0x0004;
    pub const SWP_NOACTIVATE: u32 = 0x0010;
    pub const SWP_NOOWNERZORDER: u32 = 0x0200;
    pub const SWP_ASYNCWINDOWPOS: u32 = 0x4000;
    pub const WM_SYSCOMMAND: u32 = 0x0112;
    pub const SC_MINIMIZE: usize = 0xF020;
    pub const SC_MAXIMIZE: usize = 0xF030;
    pub const SC_CLOSE: usize = 0xF060;
    pub const SC_RESTORE: usize = 0xF120;
    /// DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2
    pub const PER_MONITOR_AWARE_V2: isize = -4;
    #[allow(dead_code, reason = "keeps the c_void import used on every target")]
    pub type Unused = c_void;
}

/// Window classes of the environment's shell (desktop, taskbar, tray): their process is never
/// ended for an app's Quit.
pub const SHELL_CLASSES: &[&str] = &["Shell_TrayWnd", "Progman", "WorkerW", "#32769"];

/// End the process that owns top-level window `h` (the person's forced Quit), unless it is the
/// shell's or this pump's own.
#[cfg(windows)]
fn terminate_owner(h: isize) {
    use sys::*;
    let mut buf = [0u16; 64];
    // SAFETY: a buffer of the length given; a stale handle fails.
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
    let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    if SHELL_CLASSES.contains(&class.as_str()) {
        return;
    }
    let mut pid = 0u32;
    // SAFETY: a valid out pointer.
    unsafe { GetWindowThreadProcessId(h, &mut pid) };
    // SAFETY: no preconditions.
    if pid == 0 || pid == unsafe { GetCurrentProcessId() } {
        return;
    }
    // SAFETY: plain calls; the handle is closed below.
    unsafe {
        let p = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if p != 0 {
            TerminateProcess(p, 1);
            CloseHandle(p);
        }
    }
}

/// Pixel (x, y) of the virtual screen -> the 0..=65535 absolute range of `SendInput`.
pub fn absolute(x: i32, y: i32, origin: (i32, i32), size: (i32, i32)) -> (i32, i32) {
    let norm = |v: i32, o: i32, s: i32| {
        if s <= 1 {
            return 0;
        }
        let p = (v - o).clamp(0, s - 1) as i64;
        ((p * 65535 + (s as i64 - 1) / 2) / (s as i64 - 1)) as i32
    };
    (norm(x, origin.0, size.0), norm(y, origin.1, size.1))
}

/// Put UTF-16 `text` on the Windows clipboard as `CF_UNICODETEXT` while `paste.may_set` still
/// holds. Returns true only when `SetClipboardData` succeeds.
#[cfg(windows)]
fn set_clipboard(text: &[u16], paste: &crate::paste::Paste) -> bool {
    use sys::*;
    const STATIC: [u16; 7] = [
        b'S' as u16,
        b'T' as u16,
        b'A' as u16,
        b'T' as u16,
        b'I' as u16,
        b'C' as u16,
        0,
    ];
    // SAFETY: STATIC is NUL-terminated; HWND_MESSAGE creates a message-only window.
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            STATIC.as_ptr(),
            std::ptr::null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            0,
            0,
            std::ptr::null_mut(),
        )
    };
    if hwnd == 0 {
        return false;
    }
    let mut opened = false;
    for i in 0..20 {
        // SAFETY: `hwnd` is a live window created above.
        if unsafe { OpenClipboard(hwnd) } != 0 {
            opened = true;
            break;
        }
        if i + 1 < 20 {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    if !opened {
        // SAFETY: `hwnd` was created above; the pump runs no message loop so it must not stay.
        unsafe { DestroyWindow(hwnd) };
        return false;
    }
    let mut ok = false;
    // SAFETY: GetClipboardSequenceNumber has no preconditions.
    if paste.may_set(unsafe { GetClipboardSequenceNumber() })
        && let Some(bytes) = text.len().checked_add(1).and_then(|n| n.checked_mul(2))
    {
        // Allocate before EmptyClipboard so an allocation failure leaves the clipboard as it was.
        // SAFETY: plain GMEM_MOVEABLE allocation of `bytes` bytes; freed below unless
        // ownership passes to SetClipboardData.
        let mem = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) };
        if mem != 0 {
            // SAFETY: `mem` is a live GMEM_MOVEABLE handle of `bytes` bytes.
            let ptr = unsafe { GlobalLock(mem) }.cast::<u16>();
            if !ptr.is_null() {
                // SAFETY: `ptr` points to `text.len() + 1` writable `u16`s while locked.
                unsafe {
                    std::ptr::copy_nonoverlapping(text.as_ptr(), ptr, text.len());
                    *ptr.add(text.len()) = 0;
                    GlobalUnlock(mem);
                }
                // SAFETY: the clipboard is open and owned by `hwnd`.
                if unsafe { EmptyClipboard() } != 0 {
                    // SAFETY: the clipboard is open and empty; `mem` is an unlocked
                    // GMEM_MOVEABLE block with NUL-terminated UTF-16 text.
                    if unsafe { SetClipboardData(CF_UNICODETEXT, mem) } != 0 {
                        ok = true;
                    } else {
                        // SAFETY: SetClipboardData failed, so this process still owns `mem`.
                        unsafe { GlobalFree(mem) };
                    }
                } else {
                    // SAFETY: EmptyClipboard failed, so `mem` was never given to the system.
                    unsafe { GlobalFree(mem) };
                }
            } else {
                // SAFETY: GlobalLock failed; `mem` was never given to the system.
                unsafe { GlobalFree(mem) };
            }
        }
    }
    // SAFETY: the clipboard was opened above.
    unsafe { CloseClipboard() };
    // SAFETY: `hwnd` was created above; destroyed always because the pump runs no message loop.
    unsafe { DestroyWindow(hwnd) };
    ok
}

#[cfg(windows)]
pub fn run(end: bool) -> ! {
    use crate::inputwire::{Input as Rec, RECORD};
    use std::io::Read;
    use sys::*;

    fn send(inputs: &[Input]) {
        let t = crate::bstats::start();
        // SAFETY: a valid array of `inputs.len()` INPUT structs of the declared size.
        unsafe {
            SendInput(
                inputs.len() as u32,
                inputs.as_ptr(),
                std::mem::size_of::<Input>() as i32,
            )
        };
        crate::bstats::sent(t);
    }
    fn mouse(dx: i32, dy: i32, data: u32, flags: u32) -> Input {
        Input {
            kind: INPUT_MOUSE,
            u: InputUnion {
                mi: MouseInput {
                    dx,
                    dy,
                    mouse_data: data,
                    flags,
                    time: 0,
                    extra: 0,
                },
            },
        }
    }
    fn key(vk: u16, scan: u16, flags: u32) -> Input {
        Input {
            kind: INPUT_KEYBOARD,
            u: InputUnion {
                ki: KeybdInput {
                    vk,
                    scan,
                    flags,
                    time: 0,
                    extra: 0,
                },
            },
        }
    }
    let abs = |x: i32, y: i32| {
        // SAFETY: GetSystemMetrics has no preconditions.
        let (o, s) = unsafe {
            (
                (
                    GetSystemMetrics(SM_XVIRTUALSCREEN),
                    GetSystemMetrics(SM_YVIRTUALSCREEN),
                ),
                (
                    GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    GetSystemMetrics(SM_CYVIRTUALSCREEN),
                ),
            )
        };
        absolute(x, y, o, s)
    };
    let at = |x: i32, y: i32| {
        let (ax, ay) = abs(x, y);
        mouse(
            ax,
            ay,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )
    };
    // Window rects in records are screen pixels: unscaled, whatever the display's DPI.
    // SAFETY: no preconditions; a failure leaves the default awareness.
    unsafe { SetProcessDpiAwarenessContext(PER_MONITOR_AWARE_V2) };
    // A record's window: an existing top-level window (the pump never acts on child windows).
    let top = |hwnd: u32| {
        let h = hwnd as isize;
        // SAFETY: both take any value; a stale handle fails.
        (unsafe { IsWindow(h) } != 0 && unsafe { GetAncestor(h, GA_ROOT) } == h).then_some(h)
    };
    if end {
        end_with_last_program();
    }
    let mut paste = crate::paste::Paste::default();
    let mut looked: Option<std::time::Instant> = None;
    let mut stdin = std::io::stdin().lock();
    let mut r = [0u8; RECORD];
    while stdin.read_exact(&mut r).is_ok() {
        // A system process does not keep the desktop open: a program that needed one only after
        // the last had closed has a new one.
        if end && r != [0; RECORD] && looked.is_none_or(|t| t.elapsed().as_secs() >= 1) {
            crate::desktop::rejoin();
            looked = Some(std::time::Instant::now());
        }
        let Some(rec) = Rec::decode(&r) else {
            continue;
        };
        match paste.take(&rec) {
            crate::paste::Step::None => {}
            crate::paste::Step::Mark => {
                // SAFETY: GetClipboardSequenceNumber has no preconditions.
                paste.marked(unsafe { GetClipboardSequenceNumber() });
            }
            crate::paste::Step::Set(text) => {
                // SAFETY: GetClipboardSequenceNumber has no preconditions.
                if paste.may_set(unsafe { GetClipboardSequenceNumber() })
                    && set_clipboard(&text, &paste)
                {
                    // SAFETY: GetClipboardSequenceNumber has no preconditions.
                    paste.marked(unsafe { GetClipboardSequenceNumber() });
                }
            }
        }
        match rec {
            Rec::Move { x, y } => send(&[at(x, y)]),
            Rec::Button { x, y, button, down } => {
                let f = match (button, down) {
                    (0, true) => MOUSEEVENTF_LEFTDOWN,
                    (0, false) => MOUSEEVENTF_LEFTUP,
                    (1, true) => MOUSEEVENTF_RIGHTDOWN,
                    (1, false) => MOUSEEVENTF_RIGHTUP,
                    (_, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (_, false) => MOUSEEVENTF_MIDDLEUP,
                };
                send(&[at(x, y), mouse(0, 0, 0, f)]);
            }
            Rec::Wheel {
                x,
                y,
                delta,
                horizontal,
            } => {
                let f = if horizontal {
                    MOUSEEVENTF_HWHEEL
                } else {
                    MOUSEEVENTF_WHEEL
                };
                send(&[at(x, y), mouse(0, 0, delta as u32, f)]);
            }
            Rec::Key { vk, down, extended } => {
                // SAFETY: MapVirtualKeyW has no preconditions (MAPVK_VK_TO_VSC = 0).
                let scan = unsafe { MapVirtualKeyW(vk as u32, 0) } as u16;
                let mut f = if down { 0 } else { KEYEVENTF_KEYUP };
                if extended {
                    f |= KEYEVENTF_EXTENDEDKEY;
                }
                send(&[key(vk, scan, f)]);
            }
            Rec::Char { unit } => {
                send(&[
                    key(0, unit, KEYEVENTF_UNICODE),
                    key(0, unit, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP),
                ]);
            }
            Rec::Activate { hwnd } => {
                if let Some(h) = top(hwnd) {
                    // SAFETY: an existing window.
                    unsafe { SetForegroundWindow(h) };
                }
            }
            Rec::Place {
                hwnd,
                x,
                y,
                w,
                h,
                size,
            } => {
                if let Some(hw) = top(hwnd) {
                    // Posted to the window's thread: a hung app never stalls the pump.
                    let mut f =
                        SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_ASYNCWINDOWPOS;
                    if !size {
                        f |= SWP_NOSIZE;
                    }
                    // SAFETY: an existing window; plain values.
                    unsafe {
                        SetWindowPos(
                            hw,
                            0,
                            i32::from(x),
                            i32::from(y),
                            i32::from(w),
                            i32::from(h),
                            f,
                        )
                    };
                }
            }
            Rec::SysCommand {
                hwnd,
                cmd: crate::inputwire::SysCmd::Terminate,
            } => {
                if let Some(h) = top(hwnd) {
                    terminate_owner(h);
                }
            }
            Rec::SysCommand { hwnd, cmd } => {
                use crate::inputwire::SysCmd;
                if let Some(h) = top(hwnd) {
                    let sc = match cmd {
                        SysCmd::Close => SC_CLOSE,
                        SysCmd::Minimize => SC_MINIMIZE,
                        SysCmd::Restore => SC_RESTORE,
                        SysCmd::Maximize => SC_MAXIMIZE,
                        SysCmd::Terminate => continue,
                    };
                    // SAFETY: an existing window; a posted message never blocks.
                    unsafe { PostMessageW(h, WM_SYSCOMMAND, sc, 0) };
                }
            }
            Rec::ClipMark
            | Rec::PasteBegin { .. }
            | Rec::PasteText { .. }
            | Rec::PasteEnd { .. } => {}
        }
    }
    std::process::exit(0)
}

/// Leave when the environment's last program has: as long as the pump counts as one, the
/// wineserver never shuts down, and presenter and pump wait for each other. The wineserver
/// decides (`make_process_system`): any program it still has, with or without a window, keeps the
/// environment up, one that starts before the shutdown stops it, and none can start after. The
/// pump still counts until a program has a window, so that a slow start keeps its desktop.
#[cfg(windows)]
fn end_with_last_program() {
    let _ = std::thread::Builder::new().spawn(|| {
        crate::hold::until_window(0);
        if let Some(event) = crate::make_system() {
            // SAFETY: event is the handle Wine returned.
            if unsafe { crate::win::WaitForSingleObject(event, u32::MAX) } == 0 {
                // SAFETY: ends this process (nothing to clean up).
                unsafe { crate::win::ExitProcess(0) }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::absolute;

    #[test]
    fn absolute_spans_the_virtual_screen() {
        assert_eq!(absolute(0, 0, (0, 0), (1920, 1080)), (0, 0));
        assert_eq!(absolute(1919, 1079, (0, 0), (1920, 1080)), (65535, 65535));
        let (x, _) = absolute(960, 0, (0, 0), (1920, 1080));
        assert!((32700..32800).contains(&x), "{x}");
        assert_eq!(absolute(-50, 5000, (0, 0), (100, 100)), (0, 65535));
        assert_eq!(absolute(10, 10, (0, 0), (1, 0)), (0, 0));
    }
}
