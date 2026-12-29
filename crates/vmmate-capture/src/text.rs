//! `read_text` (agent-ux-findings.md gap 3): the text a window's own
//! process paints, including text that has no window of its own (Delphi TLabel, message-form
//! bodies, owner-drawn lists, custom-drawn dialogs).
//!
//! On the helper's request, in the target's UI thread (capture.dll's WH_GETMESSAGE hook): the
//! import address table slots of the process's modules that call the GDI/USER text functions
//! (ExtTextOut, TextOut, DrawText, DrawTextEx, A and W) are pointed at recorders here, the
//! window is repainted synchronously (RedrawWindow ... RDW_UPDATENOW: WM_PAINT is sent to each
//! of its windows of this thread before it returns), and the slots are put back. A recorder
//! notes the string and where it lands (from the DC's mapping, text alignment and extent),
//! then calls the real function: the app paints as always. Only the outermost call counts
//! (DrawText drawing through ExtTextOut is one text). Glyph-index runs (ETO_GLYPH_INDEX:
//! Uniscribe) carry no characters and are only counted; nothing is ever OCR'd.
//!
//! Which modules: every module of the capture DLL's own machine except gdi32/user32 (whose
//! internal calls are not text an app drew) and this DLL. In an x86-64 process on the native
//! engine the system DLLs are ARM64X (ARM64EC code, a CHPE metadata pointer in their load
//! config): their slots are left alone, so there only the app's own modules are seen. The DLL
//! pins itself before the first patch, so a recorder address can never outlive its code.

/// What one text call drew, in the target window's client coordinates (`rect`) when the DC
/// belongs to a window of the target (or to a window painted at the time).
#[derive(Debug, Clone, PartialEq)]
pub struct Drawn {
    pub text: String,
    /// The window whose DC it went to (or that was painting, for an off-screen DC).
    pub hwnd: isize,
    pub rect: [i32; 4],
    /// The DC was off-screen (double buffering): `rect` assumes the bitmap maps the painted
    /// window's client area at (0, 0), as VCL's and most toolkits' buffers do.
    pub offscreen: bool,
    pub via: &'static str,
}

/// Limits on what one request records and returns.
pub const MAX_ITEMS: usize = 2000;
pub const MAX_TEXT_BYTES: usize = 256 * 1024;
/// Longest single string read from a call (characters).
pub const MAX_CALL_CHARS: usize = 8192;

/// The logical box of a text drawn at (x, y) with `extent` (cx, cy) and `ascent`, for the DC's
/// text alignment `align` (TA_* flags: TA_RIGHT 2, TA_CENTER 6, TA_BOTTOM 8, TA_BASELINE 24).
pub fn aligned_box(x: i32, y: i32, extent: (i32, i32), ascent: i32, align: u32) -> [i32; 4] {
    let (cx, cy) = extent;
    let left = match align & 6 {
        6 => x - cx / 2,
        2 => x - cx,
        _ => x,
    };
    let top = match align & 24 {
        24 => y - ascent,
        8 => y - cy,
        _ => y,
    };
    [left, top, left + cx, top + cy]
}

/// The JSON the DLL writes for a request: `{"texts":[...],"glyph_runs":n,"truncated":b,
/// "patched":n}`.
pub fn result_json(items: &[Drawn], glyph_runs: u32, truncated: bool, patched: u32) -> String {
    use std::fmt::Write as _;
    let mut out = String::from("{\"texts\":[");
    for (i, d) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str("{\"text\":");
        json_str(&mut out, &d.text);
        let _ = write!(
            out,
            ",\"hwnd\":{},\"rect\":[{},{},{},{}],\"via\":\"{}\"",
            d.hwnd, d.rect[0], d.rect[1], d.rect[2], d.rect[3], d.via
        );
        if d.offscreen {
            out.push_str(",\"offscreen\":true");
        }
        out.push('}');
    }
    let _ = write!(
        out,
        "],\"glyph_runs\":{glyph_runs},\"truncated\":{truncated},\"patched\":{patched}}}"
    );
    out
}

fn json_str(out: &mut String, s: &str) {
    use std::fmt::Write as _;
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(windows)]
pub use imp::read_text;

#[cfg(windows)]
mod imp {
    use super::{Drawn, MAX_CALL_CHARS, MAX_ITEMS, MAX_TEXT_BYTES};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    type Hwnd = isize;
    type Hdc = isize;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct Point {
        x: i32,
        y: i32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Size {
        cx: i32,
        cy: i32,
    }
    /// TEXTMETRICW (only tmAscent is read).
    #[repr(C)]
    struct TextMetricW {
        height: i32,
        ascent: i32,
        rest: [u8; 52],
    }
    #[repr(C)]
    struct PaintStruct {
        hdc: Hdc,
        erase: i32,
        rc: Rect,
        restore: i32,
        inc_update: i32,
        reserved: [u8; 32],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn WindowFromDC(hdc: Hdc) -> Hwnd;
        fn ScreenToClient(h: Hwnd, p: *mut Point) -> i32;
        fn RedrawWindow(h: Hwnd, rc: *const Rect, rgn: isize, flags: u32) -> i32;
        fn GetAncestor(h: Hwnd, flags: u32) -> Hwnd;
    }
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn GetTextExtentPoint32W(hdc: Hdc, s: *const u16, c: i32, sz: *mut Size) -> i32;
        fn GetTextAlign(hdc: Hdc) -> u32;
        fn GetTextMetricsW(hdc: Hdc, tm: *mut TextMetricW) -> i32;
        fn LPtoDP(hdc: Hdc, pts: *mut Point, n: i32) -> i32;
        fn GetDCOrgEx(hdc: Hdc, p: *mut Point) -> i32;
        fn GetCurrentPositionEx(hdc: Hdc, p: *mut Point) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn GetTickCount64() -> u64;
        fn OpenThread(access: u32, inherit: i32, tid: u32) -> isize;
        fn GetExitCodeThread(t: isize, code: *mut u32) -> i32;
        fn CloseHandle(h: isize) -> i32;
        fn GetCurrentProcess() -> isize;
        fn GetModuleHandleW(name: *const u16) -> isize;
        fn GetModuleHandleExW(flags: u32, name: *const u16, out: *mut isize) -> i32;
        fn GetProcAddress(m: isize, name: *const u8) -> usize;
        fn K32EnumProcessModules(p: isize, mods: *mut isize, cb: u32, needed: *mut u32) -> i32;
        fn FreeLibrary(m: isize) -> i32;
        fn VirtualQuery(addr: usize, info: *mut MemInfo, n: usize) -> usize;
        fn VirtualProtect(addr: *mut core::ffi::c_void, n: usize, prot: u32, old: *mut u32) -> i32;
        fn MultiByteToWideChar(cp: u32, f: u32, s: *const u8, n: i32, w: *mut u16, wn: i32) -> i32;
    }

    const RDW_INVALIDATE: u32 = 0x0001;
    const RDW_ERASE: u32 = 0x0004;
    const RDW_ALLCHILDREN: u32 = 0x0080;
    const RDW_UPDATENOW: u32 = 0x0100;
    const RDW_ERASENOW: u32 = 0x0200;
    const TA_UPDATECP: u32 = 1;
    const ETO_GLYPH_INDEX: u32 = 0x0010;
    const DT_CALCRECT: u32 = 0x0400;
    const PAGE_READWRITE: u32 = 0x04;
    const GA_ROOT: u32 = 2;
    const PIN: u32 = 0x1 | 0x4; // GET_MODULE_HANDLE_EX_FLAG_PIN | FROM_ADDRESS

    /// The hooked functions, by index into ORIG.
    const NAMES: [(&str, &[u8]); 10] = [
        ("gdi32.dll", b"ExtTextOutW\0"),
        ("gdi32.dll", b"ExtTextOutA\0"),
        ("gdi32.dll", b"TextOutW\0"),
        ("gdi32.dll", b"TextOutA\0"),
        ("user32.dll", b"DrawTextW\0"),
        ("user32.dll", b"DrawTextA\0"),
        ("user32.dll", b"DrawTextExW\0"),
        ("user32.dll", b"DrawTextExA\0"),
        ("user32.dll", b"BeginPaint\0"),
        ("user32.dll", b"EndPaint\0"),
    ];
    static ORIG: [AtomicUsize; 10] = [const { AtomicUsize::new(0) }; 10];

    /// The thread recording (0: none), its call depth and the window it is painting.
    static TID: AtomicU32 = AtomicU32::new(0);
    static DEPTH: AtomicU32 = AtomicU32::new(0);
    /// A request is running (a second one, e.g. retrieved by a loop the repaint runs, is
    /// answered empty instead of re-patching the slots).
    static BUSY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    struct Rec {
        root: Hwnd,
        items: Vec<Drawn>,
        bytes: usize,
        glyph_runs: u32,
        truncated: bool,
        /// BeginPaint/EndPaint nesting of the recording thread.
        painting: Vec<Hwnd>,
    }
    static REC: Mutex<Option<Rec>> = Mutex::new(None);

    fn recording() -> bool {
        // SAFETY: plain query.
        TID.load(Ordering::SeqCst) == unsafe { GetCurrentThreadId() }
    }

    /// Runs `call` (the real function); records first when this is the recording thread's
    /// outermost text call.
    fn around<T>(note: impl FnOnce(), call: impl FnOnce() -> T) -> T {
        if !recording() {
            return call();
        }
        if DEPTH.fetch_add(1, Ordering::SeqCst) == 0 {
            note();
        }
        let r = call();
        DEPTH.fetch_sub(1, Ordering::SeqCst);
        r
    }

    fn orig(i: usize) -> usize {
        ORIG[i].load(Ordering::SeqCst)
    }

    /// UTF-16 of a W call (`n` < 0: NUL-terminated), bounded.
    unsafe fn wide_text(s: *const u16, n: i32) -> Option<Vec<u16>> {
        if s.is_null() {
            return None;
        }
        let len = if n < 0 {
            let mut l = 0usize;
            // SAFETY: the caller's NUL-terminated string, read up to the bound.
            while l < MAX_CALL_CHARS && unsafe { *s.add(l) } != 0 {
                l += 1;
            }
            l
        } else {
            (n as usize).min(MAX_CALL_CHARS)
        };
        // SAFETY: len characters of the caller's string.
        Some(unsafe { std::slice::from_raw_parts(s, len) }.to_vec())
    }

    /// UTF-16 of an A call (ANSI code page).
    unsafe fn ansi_text(s: *const u8, n: i32) -> Option<Vec<u16>> {
        if s.is_null() {
            return None;
        }
        let len = if n < 0 {
            let mut l = 0usize;
            // SAFETY: as above.
            while l < MAX_CALL_CHARS && unsafe { *s.add(l) } != 0 {
                l += 1;
            }
            l
        } else {
            (n as usize).min(MAX_CALL_CHARS)
        };
        if len == 0 {
            return Some(Vec::new());
        }
        let mut w = vec![0u16; len];
        // SAFETY: len bytes in, at most len characters out.
        let k = unsafe { MultiByteToWideChar(0, 0, s, len as i32, w.as_mut_ptr(), len as i32) };
        w.truncate(k.max(0) as usize);
        Some(w)
    }

    /// The device box of logical `r` on `hdc`, in the root's client coordinates when the DC
    /// is a window's (else in the painted window's, flagged off-screen).
    fn place(hdc: Hdc, r: [i32; 4], rec: &Rec) -> (Hwnd, [i32; 4], bool) {
        let mut pts = [Point { x: r[0], y: r[1] }, Point { x: r[2], y: r[3] }];
        // SAFETY: plain GDI queries on the caller's DC; pts holds two points.
        unsafe {
            LPtoDP(hdc, pts.as_mut_ptr(), 2);
            let w = WindowFromDC(hdc);
            if w != 0 {
                let mut org = Point::default();
                GetDCOrgEx(hdc, &mut org);
                for p in &mut pts {
                    p.x += org.x;
                    p.y += org.y;
                    ScreenToClient(rec.root, p);
                }
                return (w, [pts[0].x, pts[0].y, pts[1].x, pts[1].y], false);
            }
        }
        let w = rec.painting.last().copied().unwrap_or(rec.root);
        (w, [pts[0].x, pts[0].y, pts[1].x, pts[1].y], true)
    }

    fn push(hdc: Hdc, text: Vec<u16>, logical: [i32; 4], via: &'static str) {
        let mut g = REC.lock().unwrap_or_else(|e| e.into_inner());
        let Some(rec) = g.as_mut() else { return };
        let s = String::from_utf16_lossy(&text);
        if s.trim().is_empty() {
            return;
        }
        if rec.items.len() >= MAX_ITEMS || rec.bytes + s.len() > MAX_TEXT_BYTES {
            rec.truncated = true;
            return;
        }
        let (hwnd, rect, offscreen) = place(hdc, logical, rec);
        rec.bytes += s.len();
        rec.items.push(Drawn {
            text: s,
            hwnd,
            rect,
            offscreen,
            via,
        });
    }

    /// A text drawn at (x, y) with the DC's alignment (ExtTextOut, TextOut).
    fn note_point(hdc: Hdc, x: i32, y: i32, text: Option<Vec<u16>>, via: &'static str) {
        let Some(text) = text else { return };
        // SAFETY: plain GDI queries on the caller's DC; out-structures are valid.
        let (align, sz, ascent, at) = unsafe {
            let align = GetTextAlign(hdc);
            let mut sz = Size::default();
            GetTextExtentPoint32W(hdc, text.as_ptr(), text.len() as i32, &mut sz);
            let mut tm = TextMetricW {
                height: 0,
                ascent: 0,
                rest: [0; 52],
            };
            GetTextMetricsW(hdc, &mut tm);
            let mut at = Point { x, y };
            if align & TA_UPDATECP != 0 {
                GetCurrentPositionEx(hdc, &mut at);
            }
            (align, sz, tm.ascent, at)
        };
        let b = super::aligned_box(at.x, at.y, (sz.cx, sz.cy), ascent, align);
        push(hdc, text, b, via);
    }

    fn note_rect(hdc: Hdc, rc: *const Rect, fmt: u32, text: Option<Vec<u16>>, via: &'static str) {
        if fmt & DT_CALCRECT != 0 || rc.is_null() {
            return;
        }
        let Some(text) = text else { return };
        // SAFETY: the caller's rectangle.
        let r = unsafe { *rc };
        // DrawText's prefix character (&) is not text the user sees
        let text: Vec<u16> = if fmt & 0x0800 == 0 {
            // DT_NOPREFIX not set: drop single '&', keep "&&" as '&'
            let mut out = Vec::with_capacity(text.len());
            let mut it = text.iter().copied().peekable();
            while let Some(c) = it.next() {
                if c == b'&' as u16 {
                    if it.peek() == Some(&(b'&' as u16)) {
                        it.next();
                        out.push(c);
                    }
                    continue;
                }
                out.push(c);
            }
            out
        } else {
            text
        };
        push(hdc, text, [r.left, r.top, r.right, r.bottom], via);
    }

    unsafe extern "system" fn ext_text_out_w(
        hdc: Hdc,
        x: i32,
        y: i32,
        opt: u32,
        rc: *const Rect,
        s: *const u16,
        c: u32,
        dx: *const i32,
    ) -> i32 {
        type F = unsafe extern "system" fn(
            Hdc,
            i32,
            i32,
            u32,
            *const Rect,
            *const u16,
            u32,
            *const i32,
        ) -> i32;
        around(
            || {
                if opt & ETO_GLYPH_INDEX != 0 {
                    if let Some(r) = REC.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
                        r.glyph_runs += 1;
                    }
                } else {
                    // SAFETY: the caller's string of c characters.
                    note_point(
                        hdc,
                        x,
                        y,
                        unsafe { wide_text(s, c.min(MAX_CALL_CHARS as u32) as i32) },
                        "ExtTextOutW",
                    );
                }
            },
            // SAFETY: the real ExtTextOutW, same arguments.
            || unsafe { std::mem::transmute::<usize, F>(orig(0))(hdc, x, y, opt, rc, s, c, dx) },
        )
    }

    unsafe extern "system" fn ext_text_out_a(
        hdc: Hdc,
        x: i32,
        y: i32,
        opt: u32,
        rc: *const Rect,
        s: *const u8,
        c: u32,
        dx: *const i32,
    ) -> i32 {
        type F = unsafe extern "system" fn(
            Hdc,
            i32,
            i32,
            u32,
            *const Rect,
            *const u8,
            u32,
            *const i32,
        ) -> i32;
        around(
            || {
                if opt & ETO_GLYPH_INDEX == 0 {
                    // SAFETY: the caller's string of c bytes.
                    note_point(
                        hdc,
                        x,
                        y,
                        unsafe { ansi_text(s, c.min(MAX_CALL_CHARS as u32) as i32) },
                        "ExtTextOutA",
                    );
                }
            },
            // SAFETY: the real function, same arguments.
            || unsafe { std::mem::transmute::<usize, F>(orig(1))(hdc, x, y, opt, rc, s, c, dx) },
        )
    }

    unsafe extern "system" fn text_out_w(hdc: Hdc, x: i32, y: i32, s: *const u16, c: i32) -> i32 {
        type F = unsafe extern "system" fn(Hdc, i32, i32, *const u16, i32) -> i32;
        around(
            // SAFETY: the caller's string.
            || note_point(hdc, x, y, unsafe { wide_text(s, c.max(0)) }, "TextOutW"),
            // SAFETY: the real function, same arguments.
            || unsafe { std::mem::transmute::<usize, F>(orig(2))(hdc, x, y, s, c) },
        )
    }

    unsafe extern "system" fn text_out_a(hdc: Hdc, x: i32, y: i32, s: *const u8, c: i32) -> i32 {
        type F = unsafe extern "system" fn(Hdc, i32, i32, *const u8, i32) -> i32;
        around(
            // SAFETY: the caller's string.
            || note_point(hdc, x, y, unsafe { ansi_text(s, c.max(0)) }, "TextOutA"),
            // SAFETY: the real function, same arguments.
            || unsafe { std::mem::transmute::<usize, F>(orig(3))(hdc, x, y, s, c) },
        )
    }

    unsafe extern "system" fn draw_text_w(
        hdc: Hdc,
        s: *const u16,
        n: i32,
        rc: *mut Rect,
        f: u32,
    ) -> i32 {
        type F = unsafe extern "system" fn(Hdc, *const u16, i32, *mut Rect, u32) -> i32;
        around(
            // SAFETY: the caller's string and rectangle.
            || note_rect(hdc, rc, f, unsafe { wide_text(s, n) }, "DrawTextW"),
            // SAFETY: the real function, same arguments.
            || unsafe { std::mem::transmute::<usize, F>(orig(4))(hdc, s, n, rc, f) },
        )
    }

    unsafe extern "system" fn draw_text_a(
        hdc: Hdc,
        s: *const u8,
        n: i32,
        rc: *mut Rect,
        f: u32,
    ) -> i32 {
        type F = unsafe extern "system" fn(Hdc, *const u8, i32, *mut Rect, u32) -> i32;
        around(
            // SAFETY: the caller's string and rectangle.
            || note_rect(hdc, rc, f, unsafe { ansi_text(s, n) }, "DrawTextA"),
            // SAFETY: the real function, same arguments.
            || unsafe { std::mem::transmute::<usize, F>(orig(5))(hdc, s, n, rc, f) },
        )
    }

    unsafe extern "system" fn draw_text_ex_w(
        hdc: Hdc,
        s: *mut u16,
        n: i32,
        rc: *mut Rect,
        f: u32,
        p: *mut core::ffi::c_void,
    ) -> i32 {
        type F = unsafe extern "system" fn(
            Hdc,
            *mut u16,
            i32,
            *mut Rect,
            u32,
            *mut core::ffi::c_void,
        ) -> i32;
        around(
            // SAFETY: the caller's string and rectangle.
            || note_rect(hdc, rc, f, unsafe { wide_text(s, n) }, "DrawTextExW"),
            // SAFETY: the real function, same arguments.
            || unsafe { std::mem::transmute::<usize, F>(orig(6))(hdc, s, n, rc, f, p) },
        )
    }

    unsafe extern "system" fn draw_text_ex_a(
        hdc: Hdc,
        s: *mut u8,
        n: i32,
        rc: *mut Rect,
        f: u32,
        p: *mut core::ffi::c_void,
    ) -> i32 {
        type F = unsafe extern "system" fn(
            Hdc,
            *mut u8,
            i32,
            *mut Rect,
            u32,
            *mut core::ffi::c_void,
        ) -> i32;
        around(
            // SAFETY: the caller's string and rectangle.
            || note_rect(hdc, rc, f, unsafe { ansi_text(s, n) }, "DrawTextExA"),
            // SAFETY: the real function, same arguments.
            || unsafe { std::mem::transmute::<usize, F>(orig(7))(hdc, s, n, rc, f, p) },
        )
    }

    unsafe extern "system" fn begin_paint(h: Hwnd, ps: *mut PaintStruct) -> Hdc {
        type F = unsafe extern "system" fn(Hwnd, *mut PaintStruct) -> Hdc;
        if recording()
            && let Some(r) = REC.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
            && r.painting.len() < 64
        {
            r.painting.push(h);
        }
        // SAFETY: the real function, same arguments.
        unsafe { std::mem::transmute::<usize, F>(orig(8))(h, ps) }
    }

    unsafe extern "system" fn end_paint(h: Hwnd, ps: *const PaintStruct) -> i32 {
        type F = unsafe extern "system" fn(Hwnd, *const PaintStruct) -> i32;
        if recording()
            && let Some(r) = REC.lock().unwrap_or_else(|e| e.into_inner()).as_mut()
            && r.painting.last() == Some(&h)
        {
            r.painting.pop();
        }
        // SAFETY: the real function, same arguments.
        unsafe { std::mem::transmute::<usize, F>(orig(9))(h, ps) }
    }

    fn hooks() -> [usize; 10] {
        [
            ext_text_out_w as *const () as usize,
            ext_text_out_a as *const () as usize,
            text_out_w as *const () as usize,
            text_out_a as *const () as usize,
            draw_text_w as *const () as usize,
            draw_text_a as *const () as usize,
            draw_text_ex_w as *const () as usize,
            draw_text_ex_a as *const () as usize,
            begin_paint as *const () as usize,
            end_paint as *const () as usize,
        ]
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// MEMORY_BASIC_INFORMATION (32- and 64-bit layouts).
    #[repr(C)]
    #[derive(Default)]
    struct MemInfo {
        base: usize,
        alloc_base: usize,
        alloc_protect: u32,
        #[cfg(target_pointer_width = "64")]
        partition: u32,
        size: usize,
        state: u32,
        protect: u32,
        typ: u32,
    }
    const MEM_COMMIT: u32 = 0x1000;
    const PAGE_NOACCESS: u32 = 0x01;
    const PAGE_GUARD: u32 = 0x100;
    const PAGE_EXECUTE_ANY: u32 = 0x10 | 0x20 | 0x40 | 0x80;
    const PAGE_EXECUTE_READWRITE: u32 = 0x40;

    /// The committed, accessible region around `addr`: (start, end, protection).
    fn region(addr: usize) -> Option<(usize, usize, u32)> {
        let mut mi = MemInfo::default();
        // SAFETY: mi is a valid out-structure of the size passed.
        let n = unsafe { VirtualQuery(addr, &mut mi, std::mem::size_of::<MemInfo>()) };
        (n != 0
            && mi.state == MEM_COMMIT
            && mi.protect != 0
            && mi.protect & (PAGE_NOACCESS | PAGE_GUARD) == 0)
            .then(|| (mi.base, mi.base.saturating_add(mi.size), mi.protect))
    }

    /// The last region `at` found readable (one request at a time: BUSY).
    static READABLE: Mutex<(usize, usize)> = Mutex::new((0, 0));

    /// Whether `n` bytes at `addr` can be read (committed, not no-access or guard pages): a
    /// packed or protected image need not have every page of its SizeOfImage mapped.
    fn readable(addr: usize, n: usize) -> bool {
        let Some(end) = addr.checked_add(n) else {
            return false;
        };
        let mut c = READABLE.lock().unwrap_or_else(|e| e.into_inner());
        if addr >= c.0 && end <= c.1 {
            return true;
        }
        let mut at = addr;
        while at < end {
            match region(at) {
                Some((lo, hi, _)) if hi > at => {
                    *c = (lo, hi);
                    at = hi;
                }
                _ => return false,
            }
        }
        true
    }

    /// Read a value of `T` at `base + off` of a loaded image, if inside `size` and readable.
    unsafe fn at<T: Copy>(base: usize, size: usize, off: usize) -> Option<T> {
        if off.checked_add(std::mem::size_of::<T>())? > size {
            return None;
        }
        let p = base.checked_add(off)?;
        if !readable(p, std::mem::size_of::<T>()) {
            return None;
        }
        // SAFETY: inside the mapped image (bounded by its SizeOfImage) and committed readable.
        Some(unsafe { std::ptr::read_unaligned(p as *const T) })
    }

    /// The IAT slots of module `base` that hold one of `targets` (or still our recorder for
    /// it, left by a request an exception cut short), with the target's index. None of an
    /// ARM64X module in an x86-64 process (CHPE metadata: its slots are ARM64EC code's).
    unsafe fn slots(
        base: usize,
        targets: &[usize; 10],
        hooks: &[usize; 10],
    ) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        // SAFETY: reads of the loaded image's headers, bounds-checked against SizeOfImage.
        unsafe {
            let Some(pe) = at::<u32>(base, 4096, 0x3c).map(|v| v as usize) else {
                return out;
            };
            if pe > 4096 || at::<u32>(base, 4096 + 8, pe) != Some(0x0000_4550) {
                return out;
            }
            let opt = pe + 24;
            let magic = at::<u16>(base, 4096 + 256, opt).unwrap_or(0);
            let (size_off, dirs) = match magic {
                0x20b => (56, opt + 112),
                0x10b => (56, opt + 96),
                _ => return out,
            };
            let Some(size) = at::<u32>(base, 4096 + 256, opt + size_off).map(|v| v as usize) else {
                return out;
            };
            let dir = |i: usize| -> (usize, usize) {
                (
                    at::<u32>(base, size, dirs + 8 * i).unwrap_or(0) as usize,
                    at::<u32>(base, size, dirs + 8 * i + 4).unwrap_or(0) as usize,
                )
            };
            // load config (directory 10): CHPEMetadataPointer at 0xC8 (64-bit only). Only an
            // x86-64 capture DLL skips such modules: in a native arm64 process an ARM64X DLL's
            // slots hold native code addresses, like ours.
            if cfg!(target_arch = "x86_64") && magic == 0x20b {
                let (lc, lc_size) = dir(10);
                if lc != 0 && lc_size >= 0xD0 {
                    let declared = at::<u32>(base, size, lc).unwrap_or(0) as usize;
                    if declared >= 0xD0 && at::<u64>(base, size, lc + 0xC8).unwrap_or(0) != 0 {
                        return out;
                    }
                }
            }
            let ptr = if magic == 0x20b { 8 } else { 4 };
            let (imp, _) = dir(1);
            if imp == 0 {
                return out;
            }
            // descriptors of 20 bytes, ended by a zero one; bounded
            for d in 0..512 {
                let desc = imp + d * 20;
                let first_thunk = at::<u32>(base, size, desc + 16).unwrap_or(0) as usize;
                let name = at::<u32>(base, size, desc + 12).unwrap_or(0);
                if first_thunk == 0 && name == 0 {
                    break;
                }
                if first_thunk == 0 {
                    continue;
                }
                for k in 0..16384 {
                    let slot = first_thunk + k * ptr;
                    let v = if ptr == 8 {
                        at::<u64>(base, size, slot).map(|v| v as usize)
                    } else {
                        at::<u32>(base, size, slot).map(|v| v as usize)
                    };
                    let Some(v) = v else { break };
                    if v == 0 {
                        break;
                    }
                    if let Some(i) = targets
                        .iter()
                        .zip(hooks)
                        .position(|(&t, &h)| t != 0 && (t == v || h == v))
                    {
                        out.push((base + slot, i));
                    }
                }
            }
        }
        out
    }

    /// Write `value` into the IAT slot `slot` (made writable for the write).
    unsafe fn write_slot(slot: usize, value: usize) -> bool {
        let mut old = 0u32;
        let n = std::mem::size_of::<usize>();
        // an unaligned slot is never patched: it could not be restored atomically
        if !slot.is_multiple_of(n) {
            return false;
        }
        // an IAT merged into code keeps execute permission while it is written (other threads
        // may be running code on that page)
        let Some((_, _, prot)) = region(slot) else {
            return false;
        };
        let rw = if prot & PAGE_EXECUTE_ANY != 0 {
            PAGE_EXECUTE_READWRITE
        } else {
            PAGE_READWRITE
        };
        // SAFETY: slot is an IAT entry of a loaded module; its protection is restored.
        unsafe {
            if VirtualProtect(slot as *mut _, n, rw, &mut old) == 0 {
                return false;
            }
            std::ptr::write_volatile(slot as *mut usize, value);
            let mut tmp = 0u32;
            VirtualProtect(slot as *mut _, n, old, &mut tmp);
        }
        true
    }

    /// Put `orig` back into `slot` if it still holds `hook`, in one atomic compare-and-swap (a
    /// hooking library replacing the slot at the same moment keeps its value).
    unsafe fn restore_slot(slot: usize, hook: usize, orig: usize) {
        let n = std::mem::size_of::<usize>();
        if !slot.is_multiple_of(n) || !readable(slot, n) {
            return;
        }
        let Some((_, _, prot)) = region(slot) else {
            return;
        };
        let rw = if prot & PAGE_EXECUTE_ANY != 0 {
            PAGE_EXECUTE_READWRITE
        } else {
            PAGE_READWRITE
        };
        let mut old = 0u32;
        // SAFETY: an aligned, committed IAT slot; its protection is restored.
        unsafe {
            if VirtualProtect(slot as *mut _, n, rw, &mut old) == 0 {
                return;
            }
            let a = &*(slot as *const AtomicUsize);
            let _ = a.compare_exchange(hook, orig, Ordering::SeqCst, Ordering::SeqCst);
            let mut tmp = 0u32;
            VirtualProtect(slot as *mut _, n, old, &mut tmp);
        }
    }

    /// Repaint `h`'s root window with the recorders in place; the result JSON.
    pub fn read_text(h: Hwnd) -> String {
        // SAFETY: plain queries.
        let (me, now) = unsafe { (GetCurrentThreadId(), GetTickCount64()) };
        let marker = 0u8;
        let sp = &marker as *const u8 as usize;
        {
            let mut b = OWNER.lock().unwrap_or_else(|e| e.into_inner());
            if BUSY.load(Ordering::SeqCst) {
                // A request that can no longer be running is stale: its thread is gone, it is
                // this thread with its frame unwound (we are above it on the stack), or it is
                // older than any repaint takes (the helper gives up after 5 s). Then recover
                // (its slots, if any were left, are found and restored by this request).
                // Anything else is a real overlap.
                let stale = (b.0 == me && sp > b.1)
                    || (b.0 != me && !thread_alive(b.0))
                    || now.saturating_sub(b.2) > 30_000;
                if !stale {
                    return "{\"texts\":[],\"glyph_runs\":0,\"truncated\":false,\"busy\":true}"
                        .into();
                }
                TID.store(0, Ordering::SeqCst);
                *REC.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            BUSY.store(true, Ordering::SeqCst);
            *b = (me, sp, now);
        }
        read_text_once(h)
    }

    /// Whether thread `tid` of this process still runs.
    fn thread_alive(tid: u32) -> bool {
        const THREAD_QUERY_LIMITED_INFORMATION: u32 = 0x0800;
        const STILL_ACTIVE: u32 = 259;
        // SAFETY: plain calls; the handle is closed.
        unsafe {
            let t = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid);
            if t == 0 {
                return false;
            }
            let mut code = 0u32;
            let ok = GetExitCodeThread(t, &mut code) != 0;
            CloseHandle(t);
            // only a known exit code means gone: a failed query is not proof of it
            !ok || code == STILL_ACTIVE
        }
    }

    /// The thread, stack address and start (ms) of the running request (see read_text).
    static OWNER: Mutex<(u32, usize, u64)> = Mutex::new((0, 0, 0));

    /// A request's patches, undone when it ends however it ends (as far as unwinding runs
    /// destructors): recording off, every slot that still holds our recorder back to its
    /// function, module references released, the request no longer busy.
    struct Patches {
        /// (slot, the function it held, our recorder)
        slots: Vec<(usize, usize, usize)>,
        held: Vec<isize>,
    }

    impl Drop for Patches {
        fn drop(&mut self) {
            TID.store(0, Ordering::SeqCst);
            for &(slot, orig, hook) in &self.slots {
                // only a slot that still holds our recorder: someone else (the app, another
                // hooking library) may have replaced it meanwhile
                // SAFETY: an IAT slot of a held module (aligned), swapped only from our hook.
                unsafe { restore_slot(slot, hook, orig) };
            }
            for &h in &self.held {
                // SAFETY: the reference taken when the module was walked.
                unsafe { FreeLibrary(h) };
            }
            BUSY.store(false, Ordering::SeqCst);
        }
    }

    fn read_text_once(h: Hwnd) -> String {
        *READABLE.lock().unwrap_or_else(|e| e.into_inner()) = (0, 0);
        // SAFETY: plain query on a window of this thread.
        let root = match unsafe { GetAncestor(h, GA_ROOT) } {
            0 => h,
            r => r,
        };
        let mut targets = [0usize; 10];
        for (i, (dll, name)) in NAMES.iter().enumerate() {
            let m = {
                let w = wide(dll);
                // SAFETY: NUL-terminated name.
                unsafe { GetModuleHandleW(w.as_ptr()) }
            };
            if m != 0 {
                // SAFETY: NUL-terminated export name.
                targets[i] = unsafe { GetProcAddress(m, name.as_ptr()) };
            }
            ORIG[i].store(targets[i], Ordering::SeqCst);
        }
        // Pin this DLL: a recorder's address may sit in a register of another thread after
        // the slots are restored; the code must stay.
        let mut me = 0isize;
        // SAFETY: an address inside this module; out-pointer valid.
        unsafe { GetModuleHandleExW(PIN, read_text as *const () as *const u16, &mut me) };
        let skip: Vec<isize> = ["gdi32.dll", "user32.dll", "win32u.dll"]
            .iter()
            .map(|d| {
                let w = wide(d);
                // SAFETY: NUL-terminated name.
                unsafe { GetModuleHandleW(w.as_ptr()) }
            })
            .chain(std::iter::once(me))
            .collect();
        let mut mods = vec![0isize; 1024];
        let mut needed = 0u32;
        // SAFETY: mods is a writable array of the size given.
        let ok = unsafe {
            K32EnumProcessModules(
                GetCurrentProcess(),
                mods.as_mut_ptr(),
                (mods.len() * std::mem::size_of::<isize>()) as u32,
                &mut needed,
            )
        };
        let n = if ok != 0 {
            (needed as usize / std::mem::size_of::<isize>()).min(mods.len())
        } else {
            0
        };
        let hooks = hooks();
        // undone on every way out of this function
        let mut p = Patches {
            slots: Vec::new(),
            held: Vec::new(),
        };
        for &m in &mods[..n] {
            if m == 0 || skip.contains(&m) {
                continue;
            }
            let mut h = 0isize;
            // SAFETY: FROM_ADDRESS with the module's base; fails if it was unloaded meanwhile.
            if unsafe { GetModuleHandleExW(0x4, m as *const u16, &mut h) } == 0 || h != m {
                continue;
            }
            // each walked module is held (a reference) until its slots are back
            p.held.push(h);
            // SAFETY: m is a module of this process, held while it is walked and patched.
            for (slot, i) in unsafe { slots(m as usize, &targets, &hooks) } {
                // SAFETY: an IAT slot holding targets[i] (or already our recorder).
                if unsafe { write_slot(slot, hooks[i]) } {
                    p.slots.push((slot, targets[i], hooks[i]));
                }
            }
        }
        *REC.lock().unwrap_or_else(|e| e.into_inner()) = Some(Rec {
            root,
            items: Vec::new(),
            bytes: 0,
            glyph_runs: 0,
            truncated: false,
            painting: Vec::new(),
        });
        DEPTH.store(0, Ordering::SeqCst);
        // SAFETY: plain query.
        TID.store(unsafe { GetCurrentThreadId() }, Ordering::SeqCst);
        // SAFETY: repaint of a window of this thread: WM_PAINT is sent before it returns.
        unsafe {
            RedrawWindow(
                root,
                std::ptr::null(),
                0,
                RDW_INVALIDATE | RDW_ERASE | RDW_ALLCHILDREN | RDW_UPDATENOW | RDW_ERASENOW,
            )
        };
        let patched = p.slots.len();
        // the record first, then the patches (whose end clears BUSY): a request that starts
        // after that must not find this one's record
        TID.store(0, Ordering::SeqCst);
        let taken = REC.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(p);
        let rec = taken.unwrap_or(Rec {
            root,
            items: Vec::new(),
            bytes: 0,
            glyph_runs: 0,
            truncated: false,
            painting: Vec::new(),
        });
        super::result_json(&rec.items, rec.glyph_runs, rec.truncated, patched as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alignment_boxes() {
        // left/top
        assert_eq!(aligned_box(10, 20, (30, 12), 9, 0), [10, 20, 40, 32]);
        // right + bottom
        assert_eq!(aligned_box(40, 32, (30, 12), 9, 2 | 8), [10, 20, 40, 32]);
        // centre + baseline
        assert_eq!(aligned_box(25, 29, (30, 12), 9, 6 | 24), [10, 20, 40, 32]);
    }

    #[test]
    fn result_json_escapes_and_flags() {
        let j = result_json(
            &[Drawn {
                text: "A \"remote\"\nfile".into(),
                hwnd: 65_604,
                rect: [1, 2, 3, 4],
                offscreen: true,
                via: "DrawTextW",
            }],
            2,
            false,
            7,
        );
        assert_eq!(
            j,
            "{\"texts\":[{\"text\":\"A \\\"remote\\\"\\nfile\",\"hwnd\":65604,\"rect\":[1,2,3,4],\"via\":\"DrawTextW\",\"offscreen\":true}],\"glyph_runs\":2,\"truncated\":false,\"patched\":7}"
        );
    }
}
