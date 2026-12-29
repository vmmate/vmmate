//! vmmate-capture.dll: in-process window capture.
//!
//! Cross-process `PrintWindow`/`BitBlt` fails under Wine because GDI objects and window
//! surfaces belong to the owning process. The helper therefore installs a
//! `WH_GETMESSAGE` hook from this DLL on the target window's thread. Wine loads the DLL
//! into the target process; when the target's message loop retrieves our registered
//! "vmmate_capture_v1" message, `vmmate_hook` renders the window *in-process* and
//! writes `C:\vmmate\io\cap-<request>.bmp`. The message is then neutralized (WM_NULL)
//! so the app never sees it. The same hook answers input sync markers (shared.rs
//! `SYNC_MESSAGE`): once one comes out of the queue with no input or posted messages
//! behind it, it sets the helper's named event.

#[cfg(windows)]
#[path = "../../vmmate-helper/src/bmp.rs"]
mod bmp;
#[cfg(windows)]
#[path = "../../vmmate-helper/src/shared.rs"]
mod shared;

/// Path of the BMP for a capture request (shared contract with the helper).
pub fn capture_path(request: usize) -> String {
    format!("C:\\vmmate\\io\\cap-{request}.bmp")
}

pub const CAPTURE_MESSAGE: &str = "vmmate_capture_v1";
/// Menu tree of the window, as JSON (Wine's GetMenu is per-process).
pub const MENUS_MESSAGE: &str = "vmmate_menus_v1";

/// Path of the menu JSON for a request (shared contract with the helper).
pub fn menu_path(request: usize) -> String {
    format!("C:\\vmmate\\io\\menu-{request}.json")
}

/// Text the window's process paints, recorded during a forced repaint (text.rs).
pub const TEXT_MESSAGE: &str = "vmmate_text_v1";

/// Path of the painted-text JSON for a request (shared contract with the helper).
pub fn text_path(request: usize) -> String {
    format!("C:\\vmmate\\io\\text-{request}.json")
}

pub mod text;

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    type Hwnd = isize;

    #[repr(C)]
    pub struct Msg {
        pub hwnd: Hwnd,
        pub message: u32,
        pub wparam: usize,
        pub lparam: isize,
        pub time: u32,
        pub pt: [i32; 2],
    }
    #[repr(C)]
    #[derive(Default)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    struct BitmapInfoHeader {
        size: u32,
        width: i32,
        height: i32,
        planes: u16,
        bit_count: u16,
        compression: u32,
        size_image: u32,
        x_ppm: i32,
        y_ppm: i32,
        clr_used: u32,
        clr_important: u32,
    }
    #[repr(C)]
    struct BitmapInfo {
        header: BitmapInfoHeader,
        colors: [u32; 1],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn CallNextHookEx(h: isize, code: i32, w: usize, l: isize) -> isize;
        fn RegisterWindowMessageW(name: *const u16) -> u32;
        fn GetMenu(h: Hwnd) -> isize;
        fn GetAncestor(h: Hwnd, flags: u32) -> Hwnd;
        fn GetClientRect(h: Hwnd, r: *mut Rect) -> i32;
        fn GetDC(h: Hwnd) -> isize;
        fn GetWindowDC(h: Hwnd) -> isize;
        fn GetWindowRect(h: Hwnd, r: *mut Rect) -> i32;
        fn PrintWindow(h: Hwnd, hdc: isize, flags: u32) -> i32;
        fn ReleaseDC(h: Hwnd, hdc: isize) -> i32;
        fn GetQueueStatus(flags: u32) -> u32;
        fn PostThreadMessageW(tid: u32, msg: u32, w: usize, l: isize) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn OpenEventW(access: u32, inherit: i32, name: *const u16) -> isize;
        fn SetEvent(h: isize) -> i32;
        fn CloseHandle(h: isize) -> i32;
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn CreateCompatibleDC(hdc: isize) -> isize;
        fn CreateDIBSection(
            hdc: isize,
            bmi: *const BitmapInfo,
            usage: u32,
            bits: *mut *mut c_void,
            s: isize,
            o: u32,
        ) -> isize;
        fn SelectObject(hdc: isize, obj: isize) -> isize;
        fn DeleteObject(obj: isize) -> i32;
        fn DeleteDC(hdc: isize) -> i32;
        fn BitBlt(
            d: isize,
            x: i32,
            y: i32,
            w: i32,
            h: i32,
            s: isize,
            sx: i32,
            sy: i32,
            rop: u32,
        ) -> i32;
    }

    const HC_ACTION: i32 = 0;
    const PM_REMOVE: usize = 1;
    const GA_ROOT: u32 = 2;
    const PW_RENDERFULLCONTENT: u32 = 2;
    const PW_CLIENTONLY: u32 = 1;
    const SRCCOPY: u32 = 0x00CC_0020;

    /// A registered message id, looked up once per process: the hook sees every message
    /// of the thread while it is installed, and each lookup is a wineserver round trip.
    fn registered(slot: &std::sync::atomic::AtomicU32, name: &str) -> u32 {
        use std::sync::atomic::Ordering;
        let id = slot.load(Ordering::Relaxed);
        if id != 0 {
            return id;
        }
        let name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: name is NUL-terminated and outlives the call.
        let id = unsafe { RegisterWindowMessageW(name.as_ptr()) };
        slot.store(id, Ordering::Relaxed);
        id
    }
    static CAPTURE_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static MENUS_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static SYNC_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    static TEXT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    fn write_atomic(path: &str, bytes: &[u8]) {
        let tmp = format!("{path}.part");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    /// Render `h` (in this process) into a 32-bit BMP. Default: the client area, so
    /// screenshot pixel (x, y) is exactly the client coordinate `click` takes. `full`:
    /// the whole window including frame and menu bar (Wine draws menus non-client).
    fn render(h: Hwnd, full: bool) -> Option<Vec<u8>> {
        let mut r = Rect::default();
        // SAFETY: r is a valid out-pointer.
        unsafe {
            if full {
                GetWindowRect(h, &mut r);
            } else {
                GetClientRect(h, &mut r);
            }
        }
        let (w, hgt) = (r.right - r.left, r.bottom - r.top);
        if w <= 0 || hgt <= 0 || w > 8192 || hgt > 8192 {
            return None;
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
        // SAFETY: standard GDI sequence on objects owned by this process; everything
        // created is released, and `bits` is read only while the DIB is alive.
        unsafe {
            let mem = CreateCompatibleDC(0);
            if mem == 0 {
                return None;
            }
            let mut bits: *mut c_void = std::ptr::null_mut();
            let dib = CreateDIBSection(mem, &bmi, 0, &mut bits, 0, 0);
            if dib == 0 || bits.is_null() {
                DeleteDC(mem);
                return None;
            }
            let old = SelectObject(mem, dib);
            // The window's own surface first: it holds exactly what every child control
            // painted. PrintWindow (WM_PRINT) is the fallback; not every control
            // implements WM_PRINT, so it can miss buttons and labels.
            let mut ok = false;
            let cdc = if full { GetWindowDC(h) } else { GetDC(h) };
            if cdc != 0 {
                ok = BitBlt(mem, 0, 0, w, hgt, cdc, 0, 0, SRCCOPY) != 0;
                ReleaseDC(h, cdc);
            }
            let mut px = std::slice::from_raw_parts(bits as *const u8, n).to_vec();
            if !ok || px.iter().all(|&b| b == 0) {
                let flags = if full {
                    PW_RENDERFULLCONTENT
                } else {
                    PW_RENDERFULLCONTENT | PW_CLIENTONLY
                };
                ok = PrintWindow(h, mem, flags) != 0;
                px = std::slice::from_raw_parts(bits as *const u8, n).to_vec();
            }
            SelectObject(mem, old);
            DeleteObject(dib);
            DeleteDC(mem);
            ok.then(|| super::bmp::bmp(w, hgt, &px))
        }
    }

    const EVENT_MODIFY_STATE: u32 = 0x0002;

    /// An input sync marker (shared::SYNC_MESSAGE) came out of this thread's queue: every
    /// message posted before it has been dispatched. Post it again while input or posted
    /// messages are still queued (what the input caused), else set the helper's event.
    fn sync_marker(request: usize, round: usize, message: u32) {
        // SAFETY: plain queue query of the calling thread.
        let status = unsafe { GetQueueStatus(super::shared::SYNC_BUSY_QS) };
        match super::shared::sync_step(round, status) {
            super::shared::SyncStep::Repost(next) => {
                // SAFETY: posting a thread message to this thread.
                unsafe {
                    PostThreadMessageW(GetCurrentThreadId(), message, request, next as isize)
                };
            }
            super::shared::SyncStep::Signal => {
                let name: Vec<u16> = super::shared::sync_event_name(request)
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                // SAFETY: name is NUL-terminated; the handle is closed right away.
                unsafe {
                    let ev = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
                    if ev != 0 {
                        SetEvent(ev);
                        CloseHandle(ev);
                    }
                }
            }
        }
    }

    /// WH_GETMESSAGE hook procedure, exported for SetWindowsHookExW.
    ///
    /// # Safety
    /// Called by user32 with `lparam` pointing at the MSG being retrieved.
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn vmmate_hook(code: i32, wparam: usize, lparam: isize) -> isize {
        if code == HC_ACTION && wparam == PM_REMOVE && lparam != 0 {
            // SAFETY: for WH_GETMESSAGE, lparam is a valid, writable MSG pointer.
            let msg = unsafe { &mut *(lparam as *mut Msg) };
            let capture = registered(&CAPTURE_ID, super::CAPTURE_MESSAGE);
            let menus = registered(&MENUS_ID, super::MENUS_MESSAGE);
            let sync = registered(&SYNC_ID, super::shared::SYNC_MESSAGE);
            let text = registered(&TEXT_ID, super::TEXT_MESSAGE);
            if msg.message != 0 && msg.message == sync && msg.hwnd == 0 {
                sync_marker(msg.wparam, msg.lparam.max(0) as usize, sync);
                msg.message = 0; // WM_NULL: the app never sees our message
            } else if msg.message != 0 && msg.message == text && msg.hwnd != 0 {
                let request = msg.wparam;
                msg.message = 0; // neutralised first: the repaint below re-enters the loop
                let json = super::text::read_text(msg.hwnd);
                write_atomic(&super::text_path(request), json.as_bytes());
            } else if msg.message != 0 && (msg.message == capture || msg.message == menus) {
                let request = msg.wparam;
                // SAFETY: plain query on a window handle of this thread.
                let root = unsafe { GetAncestor(msg.hwnd, GA_ROOT) };
                let target = if root != 0 { root } else { msg.hwnd };
                if msg.message == capture {
                    let path = super::capture_path(request);
                    match render(target, msg.lparam == 1) {
                        Some(b) => write_atomic(&path, &b),
                        None => write_atomic(&format!("{path}.err"), b"render failed"),
                    }
                } else {
                    let mut out = String::new();
                    // SAFETY: GetMenu on a window of this thread.
                    let m = unsafe { GetMenu(target) };
                    if m == 0 {
                        out.push_str("[]");
                    } else {
                        super::shared::menu_json(&mut out, m, 0);
                    }
                    write_atomic(&super::menu_path(request), out.as_bytes());
                }
                msg.message = 0; // WM_NULL: the app never sees our message
            }
        }
        // SAFETY: forwarding to the next hook as required.
        unsafe { CallNextHookEx(0, code, wparam, lparam) }
    }
}

/// Homebrew's i686 MinGW ships SJLJ libgcc; see vmmate-helper for the same stub.
#[cfg(all(windows, target_arch = "x86", panic = "abort"))]
#[unsafe(no_mangle)]
pub extern "C" fn _Unwind_Resume() -> ! {
    std::process::abort()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_path_contract() {
        assert_eq!(capture_path(42), "C:\\vmmate\\io\\cap-42.bmp");
        assert_eq!(CAPTURE_MESSAGE, "vmmate_capture_v1");
    }
}
