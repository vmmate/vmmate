// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi32/LICENSE)
//! The device-context side of the text core in a Windows process: Wine's gdi32 (`gdi32_wine.dll`,
//! called directly, never through our own front), user32's GetSysColor, advapi32's registry and
//! kernel32's NLS, resolved once per process.

#![allow(
    clippy::missing_transmute_annotations,
    reason = "function pointers resolved by name, typed by their binding"
)]

use core::ffi::c_void;
use std::sync::OnceLock;

use vmmate_text::font::Dc;
use vmmate_text::types::*;
use vmmate_text::usp::TextDc;

pub type H = *mut c_void;

/// Wine's gdi32 entries the core needs.
#[allow(clippy::type_complexity, reason = "C function pointer types")]
pub struct Gdi {
    glyph_indices: unsafe extern "system" fn(H, *const u16, i32, *mut u16, u32) -> u32,
    font_data: unsafe extern "system" fn(H, u32, u32, *mut c_void, u32) -> u32,
    text_metrics: unsafe extern "system" fn(H, *mut TEXTMETRICW) -> i32,
    outline_metrics: unsafe extern "system" fn(H, u32, *mut c_void) -> u32,
    current_object: unsafe extern "system" fn(H, u32) -> H,
    object_w: unsafe extern "system" fn(H, i32, *mut c_void) -> i32,
    abc_i: unsafe extern "system" fn(H, u32, u32, *const u16, *mut ABC) -> i32,
    width_i: unsafe extern "system" fn(H, u32, u32, *const u16, *mut i32) -> i32,
    abc_w: unsafe extern "system" fn(H, u32, u32, *mut ABC) -> i32,
    width32_w: unsafe extern "system" fn(H, u32, u32, *mut i32) -> i32,
    charset_info: unsafe extern "system" fn(H, *mut FONTSIGNATURE, u32) -> i32,
    ext_text_out: unsafe extern "system" fn(
        H,
        i32,
        i32,
        u32,
        *const RECT,
        *const u16,
        u32,
        *const i32,
    ) -> i32,
    create_font: unsafe extern "system" fn(*const LOGFONTW) -> H,
    select_object: unsafe extern "system" fn(H, H) -> H,
    delete_object: unsafe extern "system" fn(H) -> i32,
    get_bk_mode: unsafe extern "system" fn(H) -> i32,
    set_bk_mode: unsafe extern "system" fn(H, i32) -> i32,
    get_bk_color: unsafe extern "system" fn(H) -> u32,
    set_bk_color: unsafe extern "system" fn(H, u32) -> u32,
    get_text_color: unsafe extern "system" fn(H) -> u32,
    set_text_color: unsafe extern "system" fn(H, u32) -> u32,
    /// The DC mapping state for [`Dc::transform_key`] (all or none).
    xform: Option<Xform>,
}

/// GetGraphicsMode, GetMapMode, GetWindowExtEx, GetViewportExtEx, GetWorldTransform.
#[allow(clippy::type_complexity, reason = "C function pointer types")]
struct Xform {
    graphics_mode: unsafe extern "system" fn(H) -> i32,
    map_mode: unsafe extern "system" fn(H) -> i32,
    window_ext: unsafe extern "system" fn(H, *mut [i32; 2]) -> i32,
    viewport_ext: unsafe extern "system" fn(H, *mut [i32; 2]) -> i32,
    world_transform: unsafe extern "system" fn(H, *mut [f32; 6]) -> i32,
}

#[cfg(windows)]
mod sys {
    use super::*;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn LoadLibraryW(name: *const u16) -> H;
        pub fn GetProcAddress(m: H, name: *const u8) -> H;
        pub fn GetStringTypeW(t: u32, s: *const u16, n: i32, out: *mut u16) -> i32;
        pub fn GetLocaleInfoW(lcid: u32, lctype: u32, data: *mut u16, n: i32) -> i32;
        pub fn GetUserDefaultLCID() -> u32;
        pub fn ConvertDefaultLocale(lcid: u32) -> u32;
        pub fn IsValidLocale(lcid: u32, flags: u32) -> i32;
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// `GetProcAddress(LoadLibraryW(dll), name)` as a function pointer (None when absent).
fn resolve(dll: &str, name: &str) -> Option<usize> {
    #[cfg(windows)]
    {
        let d = wide(dll);
        // SAFETY: NUL-terminated names; modules stay loaded for the process.
        let m = unsafe { sys::LoadLibraryW(d.as_ptr()) };
        if m.is_null() {
            return None;
        }
        let n: Vec<u8> = name.bytes().chain([0]).collect();
        // SAFETY: a loaded module and a NUL-terminated name.
        let p = unsafe { sys::GetProcAddress(m, n.as_ptr()) } as usize;
        (p != 0).then_some(p)
    }
    #[cfg(not(windows))]
    {
        let _ = (dll, name, wide);
        None
    }
}

/// Wine's gdi32 entries (None outside Windows, or when gdi32_wine.dll lacks one).
pub fn gdi() -> Option<&'static Gdi> {
    static G: OnceLock<Option<Gdi>> = OnceLock::new();
    G.get_or_init(|| {
        let r = |n: &str| resolve("gdi32_wine.dll", n);
        macro_rules! f {
            ($n:literal) => {
                // SAFETY: Wine's gdi32 export of that name has the declared signature.
                unsafe { core::mem::transmute::<usize, _>(r($n)?) }
            };
        }
        Some(Gdi {
            glyph_indices: f!("GetGlyphIndicesW"),
            font_data: f!("GetFontData"),
            text_metrics: f!("GetTextMetricsW"),
            outline_metrics: f!("GetOutlineTextMetricsW"),
            current_object: f!("GetCurrentObject"),
            object_w: f!("GetObjectW"),
            abc_i: f!("GetCharABCWidthsI"),
            width_i: f!("GetCharWidthI"),
            abc_w: f!("GetCharABCWidthsW"),
            width32_w: f!("GetCharWidth32W"),
            charset_info: f!("GetTextCharsetInfo"),
            ext_text_out: f!("ExtTextOutW"),
            create_font: f!("CreateFontIndirectW"),
            select_object: f!("SelectObject"),
            delete_object: f!("DeleteObject"),
            get_bk_mode: f!("GetBkMode"),
            set_bk_mode: f!("SetBkMode"),
            get_bk_color: f!("GetBkColor"),
            set_bk_color: f!("SetBkColor"),
            get_text_color: f!("GetTextColor"),
            set_text_color: f!("SetTextColor"),
            xform: (|| {
                Some(Xform {
                    graphics_mode: f!("GetGraphicsMode"),
                    map_mode: f!("GetMapMode"),
                    window_ext: f!("GetWindowExtEx"),
                    viewport_ext: f!("GetViewportExtEx"),
                    world_transform: f!("GetWorldTransform"),
                })
            })(),
        })
    })
    .as_ref()
}

/// An HDC of the caller.
pub struct GdiDc {
    pub hdc: H,
    pub g: &'static Gdi,
}

const OBJ_FONT: u32 = 6;

impl Dc for GdiDc {
    fn glyph_indices(&self, chars: &[u16], out: &mut [u16], flags: u32) -> bool {
        // SAFETY: Wine's export; buffers of `chars.len()` entries.
        unsafe {
            (self.g.glyph_indices)(
                self.hdc,
                chars.as_ptr(),
                chars.len() as i32,
                out.as_mut_ptr(),
                flags,
            ) != GDI_ERROR
        }
    }
    fn font_data(&self, tag: u32, offset: u32, buf: Option<&mut [u8]>) -> u32 {
        let (p, n) = buf.map_or((core::ptr::null_mut(), 0), |b| {
            (b.as_mut_ptr().cast(), b.len() as u32)
        });
        // SAFETY: Wine's export; a buffer of n bytes or NULL/0.
        unsafe { (self.g.font_data)(self.hdc, tag, offset, p, n) }
    }
    fn text_metrics(&self) -> Option<TEXTMETRICW> {
        let mut tm = TEXTMETRICW::default();
        // SAFETY: Wine's export; a TEXTMETRICW out.
        (unsafe { (self.g.text_metrics)(self.hdc, &mut tm) } != 0).then_some(tm)
    }
    fn outline_metrics(&self) -> Option<OutlineMetrics> {
        // SAFETY: Wine's export; size query.
        let size = unsafe { (self.g.outline_metrics)(self.hdc, 0, core::ptr::null_mut()) };
        if size < 108 {
            return None;
        }
        let mut buf = vec![0u32; (size as usize).div_ceil(4)];
        buf[0] = size;
        // SAFETY: Wine's export; a buffer of `size` bytes (otmSize set).
        unsafe { (self.g.outline_metrics)(self.hdc, size, buf.as_mut_ptr().cast()) };
        let b: &[u8] = {
            // SAFETY: the u32 buffer viewed as bytes.
            unsafe { core::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), buf.len() * 4) }
        };
        let i32_at = |o: usize| i32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let mut tm = TEXTMETRICW::default();
        // SAFETY: OUTLINETEXTMETRICW.otmTextMetrics at offset 4, a TEXTMETRICW (60 bytes).
        unsafe {
            core::ptr::copy_nonoverlapping(
                b.as_ptr().add(4),
                (&raw mut tm).cast::<u8>(),
                size_of::<TEXTMETRICW>(),
            )
        };
        Some(OutlineMetrics {
            otmTextMetrics: tm,
            otmEMSquare: i32_at(96) as u32,
            otmAscent: i32_at(100),
            otmDescent: i32_at(104),
        })
    }
    fn logfont(&self) -> Option<LOGFONTW> {
        let mut lf = LOGFONTW::default();
        // SAFETY: Wine's exports; a LOGFONTW out.
        let n = unsafe {
            let f = (self.g.current_object)(self.hdc, OBJ_FONT);
            (self.g.object_w)(f, size_of::<LOGFONTW>() as i32, (&raw mut lf).cast())
        };
        (n != 0).then_some(lf)
    }
    fn char_abc_widths_i(&self, glyphs: &[u16], out: &mut [ABC]) -> bool {
        // SAFETY: Wine's export; n glyphs in, n ABC out.
        unsafe {
            (self.g.abc_i)(
                self.hdc,
                0,
                glyphs.len() as u32,
                glyphs.as_ptr(),
                out.as_mut_ptr(),
            ) != 0
        }
    }
    fn char_width_i(&self, glyphs: &[u16], out: &mut [i32]) -> bool {
        // SAFETY: Wine's export; n glyphs in, n widths out.
        unsafe {
            (self.g.width_i)(
                self.hdc,
                0,
                glyphs.len() as u32,
                glyphs.as_ptr(),
                out.as_mut_ptr(),
            ) != 0
        }
    }
    fn char_abc_width_w(&self, c: u32, out: &mut ABC) -> bool {
        // SAFETY: Wine's export; one ABC out.
        unsafe { (self.g.abc_w)(self.hdc, c, c, out) != 0 }
    }
    fn text_charset_info(&self) -> (u32, FONTSIGNATURE) {
        let mut fs = FONTSIGNATURE::default();
        // SAFETY: Wine's export; a FONTSIGNATURE out.
        let cs = unsafe { (self.g.charset_info)(self.hdc, &mut fs, 0) };
        (cs as u32, fs)
    }
    fn transform_key(&self) -> [u32; 12] {
        let mut k = [0u32; 12];
        let Some(x) = &self.g.xform else { return k };
        let (mut we, mut ve, mut wt) = ([0i32; 2], [0i32; 2], [0f32; 6]);
        // SAFETY: Wine's exports on the caller's HDC; SIZE and XFORM outs.
        unsafe {
            k[0] = (x.graphics_mode)(self.hdc) as u32;
            k[1] = (x.map_mode)(self.hdc) as u32;
            (x.window_ext)(self.hdc, &mut we);
            (x.viewport_ext)(self.hdc, &mut ve);
            (x.world_transform)(self.hdc, &mut wt);
        }
        k[2..4].copy_from_slice(&we.map(|v| v as u32));
        k[4..6].copy_from_slice(&ve.map(|v| v as u32));
        k[6..12].copy_from_slice(&wt.map(f32::to_bits));
        k
    }
}

impl TextDc for GdiDc {
    fn ext_text_out(
        &self,
        x: i32,
        y: i32,
        options: u32,
        rect: Option<&RECT>,
        glyphs: &[u16],
        dx: Option<&[i32]>,
    ) -> bool {
        let r = rect.map_or(core::ptr::null(), |r| r as *const RECT);
        let d = dx.map_or(core::ptr::null(), <[i32]>::as_ptr);
        // SAFETY: Wine's export; n glyphs and (with ETO_PDY) 2n dx values.
        unsafe {
            (self.g.ext_text_out)(
                self.hdc,
                x,
                y,
                options,
                r,
                glyphs.as_ptr(),
                glyphs.len() as u32,
                d,
            ) != 0
        }
    }
    fn char_width32_w(&self, c: u32) -> Option<i32> {
        let mut w = 0;
        // SAFETY: Wine's export; one width out.
        (unsafe { (self.g.width32_w)(self.hdc, c, c, &mut w) } != 0).then_some(w)
    }
    fn create_font(&self, lf: &LOGFONTW) -> usize {
        // SAFETY: Wine's export.
        unsafe { (self.g.create_font)(lf) as usize }
    }
    fn select_object(&self, h: usize) -> usize {
        // SAFETY: Wine's export.
        unsafe { (self.g.select_object)(self.hdc, h as H) as usize }
    }
    fn delete_object(&self, h: usize) {
        // SAFETY: Wine's export.
        unsafe { (self.g.delete_object)(h as H) };
    }
    fn fallback_face(&self, script: u16) -> [u16; 32] {
        fallback_face(script)
    }
    fn bk_mode(&self) -> i32 {
        // SAFETY: Wine's export.
        unsafe { (self.g.get_bk_mode)(self.hdc) }
    }
    fn set_bk_mode(&self, m: i32) -> i32 {
        // SAFETY: Wine's export.
        unsafe { (self.g.set_bk_mode)(self.hdc, m) }
    }
    fn bk_color(&self) -> u32 {
        // SAFETY: Wine's export.
        unsafe { (self.g.get_bk_color)(self.hdc) }
    }
    fn set_bk_color(&self, c: u32) -> u32 {
        // SAFETY: Wine's export.
        unsafe { (self.g.set_bk_color)(self.hdc, c) }
    }
    fn text_color(&self) -> u32 {
        // SAFETY: Wine's export.
        unsafe { (self.g.get_text_color)(self.hdc) }
    }
    fn set_text_color(&self, c: u32) -> u32 {
        // SAFETY: Wine's export.
        unsafe { (self.g.set_text_color)(self.hdc, c) }
    }
    fn sys_color(&self, idx: i32) -> u32 {
        static F: OnceLock<Option<usize>> = OnceLock::new();
        match *F.get_or_init(|| resolve("user32.dll", "GetSysColor")) {
            Some(p) => {
                // SAFETY: user32's GetSysColor(int) -> COLORREF.
                let f: unsafe extern "system" fn(i32) -> u32 = unsafe { core::mem::transmute(p) };
                // SAFETY: a plain value call.
                unsafe { f(idx) }
            }
            None => 0,
        }
    }
}

/// Wine's find_fallback_font: HKCU\Software\Wine\Uniscribe\Fallback, value `<tag hex>`, else
/// the script's default face.
fn fallback_face(script: u16) -> [u16; 32] {
    let mut face = [0u16; 32];
    let def = vmmate_text::script::info(script).fallback_font;
    for (d, c) in face.iter_mut().zip(def.encode_utf16()) {
        *d = c;
    }
    type Open = unsafe extern "system" fn(usize, *const u8, *mut usize) -> i32;
    type Query =
        unsafe extern "system" fn(usize, *const u16, *mut u32, *mut u32, *mut u8, *mut u32) -> i32;
    type Close = unsafe extern "system" fn(usize) -> i32;
    let (Some(o), Some(q), Some(c)) = (
        resolve("advapi32.dll", "RegOpenKeyA"),
        resolve("advapi32.dll", "RegQueryValueExW"),
        resolve("advapi32.dll", "RegCloseKey"),
    ) else {
        return face;
    };
    // SAFETY: advapi32's exports with these signatures.
    let (open, query, close): (Open, Query, Close) = unsafe {
        (
            core::mem::transmute(o),
            core::mem::transmute(q),
            core::mem::transmute(c),
        )
    };
    const HKEY_CURRENT_USER: usize = 0x8000_0001;
    let mut key = 0usize;
    // SAFETY: a NUL-terminated key path and an out handle.
    if unsafe {
        open(
            HKEY_CURRENT_USER,
            c"Software\\Wine\\Uniscribe\\Fallback".as_ptr().cast(),
            &mut key,
        )
    } != 0
    {
        return face;
    }
    let name = wide(&format!("{:x}", vmmate_text::script::info(script).tag));
    let mut buf = [0u16; 32];
    let mut count = 64u32;
    let mut ty = 0u32;
    // SAFETY: a 64-byte buffer and its size.
    let r = unsafe {
        query(
            key,
            name.as_ptr(),
            core::ptr::null_mut(),
            &mut ty,
            buf.as_mut_ptr().cast(),
            &mut count,
        )
    };
    // SAFETY: the key opened above.
    unsafe { close(key) };
    if r == 0 {
        face = buf;
    }
    face
}

/// kernel32's NLS for the core (bulk GetStringTypeW).
pub struct Kernel32Nls;

impl Kernel32Nls {
    pub fn string_type(t: u32, s: &[u16], out: &mut [u16]) {
        #[cfg(windows)]
        // SAFETY: n characters in, n words out.
        unsafe {
            sys::GetStringTypeW(t, s.as_ptr(), s.len() as i32, out.as_mut_ptr());
        }
        #[cfg(not(windows))]
        {
            let _ = (t, s);
            out.fill(0);
        }
    }
    pub fn locale_info(lcid: u32, lctype: u32, out: &mut [u16]) -> i32 {
        #[cfg(windows)]
        // SAFETY: a buffer of out.len() characters.
        unsafe {
            sys::GetLocaleInfoW(lcid, lctype, out.as_mut_ptr(), out.len() as i32)
        }
        #[cfg(not(windows))]
        {
            let _ = (lcid, lctype, out);
            0
        }
    }
    pub fn convert_default_locale(lcid: u32) -> u32 {
        #[cfg(windows)]
        // SAFETY: a value call.
        unsafe {
            sys::ConvertDefaultLocale(lcid)
        }
        #[cfg(not(windows))]
        lcid
    }
    pub fn is_valid_locale(lcid: u32) -> bool {
        #[cfg(windows)]
        // SAFETY: a value call (LCID_INSTALLED).
        unsafe {
            sys::IsValidLocale(lcid, 1) != 0
        }
        #[cfg(not(windows))]
        {
            let _ = lcid;
            true
        }
    }
    /// GetLocaleInfoW(LOCALE_IDIGITSUBSTITUTION | LOCALE_RETURN_NUMBER).
    pub fn digit_substitution(lcid: u32) -> Option<u32> {
        let mut v = [0u16; 2];
        (Self::locale_info(lcid, 0x1014 | 0x2000_0000, &mut v) != 0)
            .then(|| u32::from(v[0]) | u32::from(v[1]) << 16)
    }
    pub fn user_default_lcid() -> u32 {
        #[cfg(windows)]
        // SAFETY: no arguments.
        unsafe {
            sys::GetUserDefaultLCID()
        }
        #[cfg(not(windows))]
        0x409
    }
}
