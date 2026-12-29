// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi32/LICENSE)
//! The Script* face's argument handling and its coexistence with Wine's objects.
//! Expected HRESULTs are Windows' as Wine's dlls/usp10/tests/usp10.c records
//! them (those checks pass on Windows); where Windows would fault the face sends the call to Wine
//! (None from the implementation).
//!
//! On the Windows targets (under Wine) the tests put Wine's own gdi32 beside the test executable
//! as gdi32_wine.dll, the name the face loads Wine's copy by, so they also get real device
//! contexts and Wine's real Script* exports: Wine-made caches and string analyses, and every
//! export's route to Wine. On the host there is no DC and no Wine copy; those tests return early
//! there, and wine_copy_loads fails on Windows if the copy did not load.

use core::ffi::c_void;
use core::ptr::{null, null_mut};
use std::sync::Mutex;

use vmmate_text::types::*;
use vmmate_text::usp;

use crate::{__VmmIdx as Idx, GDI32, H, gdi, imp};

fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().collect()
}

/// Wine's copy loaded (Windows targets: copied beside the executable first). Every test calls
/// it before anything that resolves Wine's gdi32 (both lookups cache their first answer).
fn setup() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        #[cfg(windows)]
        {
            let dest = std::env::current_exe()
                .expect("test executable")
                .with_file_name("gdi32_wine.dll");
            if !dest.exists() {
                let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\windows".into());
                let tmp = dest.with_extension(format!("{}.tmp", std::process::id()));
                std::fs::copy(format!("{root}\\system32\\gdi32.dll"), &tmp)
                    .expect("copy Wine's gdi32");
                std::fs::rename(&tmp, &dest).expect("rename Wine's gdi32 copy");
            }
        }
        gdi::gdi().is_some() && GDI32.wine_fn(Idx::ScriptFreeCache as usize).is_some()
    })
}

/// Tests that run Wine's Uniscribe, or count the exports' fallbacks, run one at a time: Wine
/// 9.0's shares one cache per font between threads and fills it without a lock, so two threads
/// shaping one font crash it with no face in the call (wine_uniscribe_is_not_thread_safe).
static WINE: Mutex<()> = Mutex::new(());

fn wine_lock() -> std::sync::MutexGuard<'static, ()> {
    WINE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Wine's export i with signature F.
fn wine<F: Copy>(i: Idx) -> F {
    let a = GDI32.wine_fn(i as usize).expect("Wine's export");
    // SAFETY: F is the export's signature (each caller's binding).
    unsafe { core::mem::transmute_copy(&a) }
}

/// A memory DC with a TrueType font selected, made by Wine's copy (as an app's calls through
/// the face are). None on the host.
struct Dc {
    hdc: H,
    font: H,
    old: H,
}

#[cfg(windows)]
mod sys {
    use super::H;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub fn GetModuleHandleW(name: *const u16) -> H;
        pub fn GetProcAddress(m: H, name: *const u8) -> H;
    }
}

/// name from Wine's gdi32 copy.
#[cfg(windows)]
fn gdi_fn<F: Copy>(name: &str) -> F {
    let m: Vec<u16> = "gdi32_wine.dll".encode_utf16().chain([0]).collect();
    let n: Vec<u8> = name.bytes().chain([0]).collect();
    // SAFETY: NUL-terminated names; the copy is loaded (setup).
    let p = unsafe { sys::GetProcAddress(sys::GetModuleHandleW(m.as_ptr()), n.as_ptr()) };
    assert!(!p.is_null(), "{name} in gdi32_wine.dll");
    // SAFETY: F is the export's signature (each caller's binding).
    unsafe { core::mem::transmute_copy(&p) }
}

impl Dc {
    fn new(height: i32) -> Option<Self> {
        Self::with_face("Courier New", height)
    }

    fn with_face(face: &str, height: i32) -> Option<Self> {
        if !setup() {
            return None;
        }
        #[cfg(windows)]
        {
            let create_dc: unsafe extern "system" fn(H) -> H = gdi_fn("CreateCompatibleDC");
            let create_font: unsafe extern "system" fn(*const LOGFONTW) -> H =
                gdi_fn("CreateFontIndirectW");
            let select: unsafe extern "system" fn(H, H) -> H = gdi_fn("SelectObject");
            let mut lf = LOGFONTW {
                lfHeight: height,
                lfWeight: 400,
                ..LOGFONTW::default()
            };
            for (d, s) in lf.lfFaceName.iter_mut().zip(face.encode_utf16()) {
                *d = s;
            }
            // SAFETY: GDI calls on objects this test owns.
            unsafe {
                let hdc = create_dc(null_mut());
                assert!(!hdc.is_null(), "CreateCompatibleDC");
                let font = create_font(&lf);
                assert!(!font.is_null(), "CreateFontIndirectW");
                let old = select(hdc, font);
                Some(Self { hdc, font, old })
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (face, height);
            None
        }
    }
}

impl Drop for Dc {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            let select: unsafe extern "system" fn(H, H) -> H = gdi_fn("SelectObject");
            let delete_dc: unsafe extern "system" fn(H) -> i32 = gdi_fn("DeleteDC");
            let delete: unsafe extern "system" fn(H) -> i32 = gdi_fn("DeleteObject");
            // SAFETY: this test's DC and font.
            unsafe {
                select(self.hdc, self.old);
                delete(self.font);
                delete_dc(self.hdc);
            }
        }
        #[cfg(not(windows))]
        let _ = (self.hdc, self.font, self.old);
    }
}

/// s itemized by the face (no control or state), with its terminator item.
fn items(s: &[u16]) -> Vec<SCRIPT_ITEM> {
    let mut it = vec![SCRIPT_ITEM::default(); s.len() + 1];
    let mut n = 0;
    // SAFETY: s.len() characters, it.len() items.
    let hr = unsafe {
        imp::itemize(
            s.as_ptr(),
            s.len() as i32,
            it.len() as i32,
            null(),
            null(),
            it.as_mut_ptr(),
            &mut n,
        )
    };
    assert_eq!(hr, Some(S_OK));
    it.truncate(n as usize + 1);
    it
}

/// A cache slot holding one of ours for dc (via ScriptCacheGetHeight).
fn our_cache(dc: &Dc) -> H {
    let mut sc: H = null_mut();
    let mut h = 0;
    // SAFETY: a live DC and an empty slot.
    let hr = unsafe { imp::cache_get_height(dc.hdc, &mut sc, &mut h) };
    assert_eq!(hr, Some(S_OK));
    // SAFETY: just made, 8 readable bytes.
    assert!(unsafe { usp::is_ours(sc) });
    assert!(h > 0);
    sc
}

/// Memory that is neither our cache nor our analysis (no magic word): Wine's object as far as
/// the face can tell.
fn foreign() -> Box<[u64; 16]> {
    Box::new([0x1234_5678_9abc_def0; 16])
}

/// Wine's ScriptCache refcount (usp10_internal.h: a list entry, then the DWORD refcount).
///
/// # Safety
/// `c` is a live Wine cache.
unsafe fn wine_refcount(c: H) -> u32 {
    // SAFETY: the caller's live Wine cache.
    unsafe {
        c.cast::<u8>()
            .add(2 * size_of::<usize>())
            .cast::<u32>()
            .read()
    }
}

/// A font with Devanagari glyphs (Wine finds it through fontconfig: fonts-noto on Ubuntu).
const DEVANAGARI_FONT: &str = "Noto Sans Devanagari";
const LATIN: &str = "Test";
/// Devanagari: shaped by Wine, not by the Rust shaper.
const INDIC: &str = "\u{0915}\u{093f}\u{0937}";

// ------------------------------------------------------------------ arguments (no DC)

#[test]
fn get_properties_arguments() {
    setup();
    let mut props: *const *const SCRIPT_PROPERTIES = null();
    let mut num = 0;
    // SAFETY: NULL or this test's out pointers.
    unsafe {
        assert_eq!(
            imp::get_properties(null_mut(), null_mut()),
            Some(E_INVALIDARG)
        );
        assert_eq!(imp::get_properties(null_mut(), &mut num), Some(S_OK));
        assert!(num > 0);
        assert_eq!(imp::get_properties(&mut props, null_mut()), Some(S_OK));
        assert!(!props.is_null());
        num = 0;
        props = null();
        assert_eq!(imp::get_properties(&mut props, &mut num), Some(S_OK));
        assert!(num as usize == vmmate_text::script::SCRIPT_COUNT && !props.is_null());
        assert!(!(*props.add(num as usize - 1)).is_null());
    }
}

#[test]
fn free_cache_null_and_empty() {
    setup();
    let mut sc: H = null_mut();
    // SAFETY: NULL or this test's slot.
    unsafe {
        assert_eq!(imp::free_cache(null_mut()), Some(S_OK));
        assert_eq!(imp::free_cache(&mut sc), Some(S_OK));
    }
    assert!(sc.is_null());
}

#[test]
fn cache_queries_without_dc() {
    setup();
    let mut sc: H = null_mut();
    let mut sfp = SCRIPT_FONTPROPERTIES {
        cBytes: size_of::<SCRIPT_FONTPROPERTIES>() as i32,
        ..Default::default()
    };
    let mut height = 0;
    let mut abc = ABC::default();
    let chars = w("Testa");
    let mut glyphs = [0u16; 5];
    let (c, g) = (chars.as_ptr(), glyphs.as_mut_ptr());
    let n: H = null_mut();
    // SAFETY: NULL or this test's buffers.
    unsafe {
        assert_eq!(
            imp::get_font_properties(n, n.cast(), n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::get_font_properties(n, n.cast(), &mut sfp),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::get_font_properties(n, &mut sc, n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::get_font_properties(n, &mut sc, &mut sfp),
            Some(E_PENDING)
        );
        assert!(sc.is_null());

        assert_eq!(
            imp::cache_get_height(n, n.cast(), n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::cache_get_height(n, &mut sc, n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::cache_get_height(n, &mut sc, &mut height),
            Some(E_PENDING)
        );
        assert!(sc.is_null());

        assert_eq!(
            imp::get_glyph_abc_width(n, n.cast(), 1, n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::get_glyph_abc_width(n, &mut sc, 1, n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::get_glyph_abc_width(n, &mut sc, 1, &mut abc),
            Some(E_PENDING)
        );
        assert!(sc.is_null());

        assert_eq!(
            imp::get_cmap(n, n.cast(), null(), 0, 0, n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(imp::get_cmap(n, n.cast(), c, 5, 0, g), Some(E_INVALIDARG));
        assert_eq!(imp::get_cmap(n, &mut sc, c, 5, 0, g), Some(E_PENDING));
        assert!(sc.is_null());
        // NULL arrays with a count: Wine reads them (and faults), so Wine takes the call
        assert_eq!(imp::get_cmap(n, &mut sc, null(), 5, 0, g), None);
        assert_eq!(imp::get_cmap(n, &mut sc, c, 5, 0, n.cast()), None);
    }
}

#[test]
fn shape_arguments_without_dc() {
    setup();
    let s = w(LATIN);
    let mut it = items(&s);
    let mut sc: H = null_mut();
    let mut glyphs = [0u16; 8];
    let mut lc = [0u16; 8];
    let mut sva = [SCRIPT_VISATTR::default(); 8];
    let mut cp = [SCRIPT_CHARPROP::default(); 8];
    let mut gp = [SCRIPT_GLYPHPROP::default(); 8];
    let mut nb = -1;
    let a: *mut SCRIPT_ANALYSIS = &mut it[0].a;
    let (c, g, l, v) = (
        s.as_ptr(),
        glyphs.as_mut_ptr(),
        lc.as_mut_ptr(),
        sva.as_mut_ptr(),
    );
    let n: H = null_mut();
    // SAFETY: this test's buffers (8 entries each) or NULL.
    unsafe {
        assert_eq!(
            imp::shape(n, &mut sc, c, 4, 4, a, g, l, n.cast(), &mut nb),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::shape(n, &mut sc, c, 4, 4, a, g, l, v, n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::shape(n, &mut sc, c, 4, 3, a, g, l, v, &mut nb),
            Some(E_OUTOFMEMORY)
        );
        assert_eq!(
            imp::shape(n, &mut sc, c, 4, 4, a, g, n.cast(), v, &mut nb),
            Some(E_PENDING)
        );
        assert_eq!(
            imp::shape(n, &mut sc, c, 4, 8, a, g, l, v, &mut nb),
            Some(E_PENDING)
        );
        assert!(sc.is_null());
        // no analysis: Wine dereferences it
        assert_eq!(
            imp::shape(n, &mut sc, c, 4, 8, n.cast(), g, l, v, &mut nb),
            None
        );

        let (cpp, gpp) = (cp.as_mut_ptr(), gp.as_mut_ptr());
        let ot = |sc: *mut H, max: i32, cpp: *mut SCRIPT_CHARPROP, gpp, nb: *mut i32| {
            imp::shape_open_type(
                n,
                sc,
                a,
                0,
                0,
                n.cast(),
                n.cast(),
                0,
                c,
                4,
                max,
                l,
                cpp,
                g,
                gpp,
                nb,
            )
        };
        assert_eq!(ot(&mut sc, 4, cpp, n.cast(), &mut nb), Some(E_INVALIDARG));
        assert_eq!(ot(&mut sc, 4, cpp, gpp, n.cast()), Some(E_INVALIDARG));
        assert_eq!(ot(&mut sc, 4, n.cast(), gpp, &mut nb), Some(E_INVALIDARG));
        assert_eq!(ot(&mut sc, 3, cpp, gpp, &mut nb), Some(E_OUTOFMEMORY));
        assert_eq!(ot(&mut sc, 4, cpp, gpp, &mut nb), Some(E_PENDING));
        assert!(sc.is_null());
    }
}

#[test]
fn place_and_text_out_arguments_without_dc() {
    setup();
    let s = w(LATIN);
    let mut it = items(&s);
    let mut sc: H = null_mut();
    let glyphs = [1u16; 4];
    let sva = [SCRIPT_VISATTR::default(); 4];
    let gp = [SCRIPT_GLYPHPROP::default(); 4];
    let mut adv = [0i32; 4];
    let mut off = [GOFFSET::default(); 4];
    let mut abc = ABC::default();
    let a: *mut SCRIPT_ANALYSIS = &mut it[0].a;
    let (g, v, ad, o) = (
        glyphs.as_ptr(),
        sva.as_ptr(),
        adv.as_mut_ptr(),
        off.as_mut_ptr(),
    );
    let n: H = null_mut();
    // SAFETY: this test's buffers (4 entries each) or NULL.
    unsafe {
        assert_eq!(
            imp::place(n, &mut sc, g, 4, null(), a, ad, o, &mut abc),
            Some(E_INVALIDARG)
        );
        // Windows 7 on: E_FAIL without offsets (usp10.c accepts E_INVALIDARG from Vista)
        assert_eq!(
            imp::place(n, &mut sc, g, 4, v, a, ad, n.cast(), n.cast()),
            Some(E_FAIL)
        );
        assert_eq!(
            imp::place(n, &mut sc, g, 4, v, a, ad, n.cast(), &mut abc),
            Some(E_FAIL)
        );
        assert_eq!(
            imp::place(n, &mut sc, g, 4, v, a, ad, o, n.cast()),
            Some(E_PENDING)
        );
        assert!(sc.is_null());
        assert_eq!(
            imp::place(n, &mut sc, g, 4, v, n.cast(), ad, o, n.cast()),
            None
        );

        let pot = |gpp: *const SCRIPT_GLYPHPROP, sc: *mut H| {
            imp::place_open_type(
                n,
                sc,
                a,
                0,
                0,
                n.cast(),
                n.cast(),
                0,
                s.as_ptr(),
                n.cast(),
                n.cast(),
                4,
                g,
                gpp,
                4,
                ad,
                o,
                n.cast(),
            )
        };
        assert_eq!(pot(null(), &mut sc), Some(E_INVALIDARG));
        assert_eq!(pot(gp.as_ptr(), &mut sc), Some(E_PENDING));
        assert!(sc.is_null());

        let t = |hdc: H,
                 sc: *mut H,
                 a: *const SCRIPT_ANALYSIS,
                 g: *const u16,
                 k: i32,
                 ad: *const i32| {
            imp::text_out(hdc, sc, 0, 0, 0, null(), a, null(), 0, g, k, ad, null(), o)
        };
        assert_eq!(
            t(n, n.cast(), null(), null(), 0, null()),
            Some(E_INVALIDARG)
        );
        assert_eq!(t(n, n.cast(), a, g, 4, ad), Some(E_INVALIDARG));
        assert_eq!(t(n, &mut sc, null(), null(), 0, null()), Some(E_INVALIDARG));
        // the DC is required
        assert_eq!(t(n, &mut sc, a, g, 4, ad), Some(E_INVALIDARG));
        assert!(sc.is_null());
    }
}

#[test]
fn caret_and_width_arguments() {
    setup();
    let it = items(&w("abc"));
    let a: *const SCRIPT_ANALYSIS = &it[0].a;
    let lc = [0u16, 1, 2];
    let mut sva = [SCRIPT_VISATTR::default(); 3];
    for v in &mut sva {
        v.set_fClusterStart(1);
    }
    let adv = [10, 20, 30];
    let (mut x, mut cp, mut tr) = (-1, -1, -1);
    let mut widths = [0i32; 3];
    let mut j = [0i32; 3];
    let (l, v, ad) = (lc.as_ptr(), sva.as_ptr(), adv.as_ptr());
    let n = null_mut::<i32>();
    // SAFETY: this test's arrays (3 entries) or NULL.
    unsafe {
        assert_eq!(imp::cp_to_x(1, 0, 3, 3, l, v, ad, a, &mut x), Some(S_OK));
        assert_eq!(x, 10);
        assert_eq!(imp::cp_to_x(1, 1, 3, 3, l, v, ad, a, &mut x), Some(S_OK));
        assert_eq!(x, 30);
        assert_eq!(
            imp::x_to_cp(15, 3, 3, l, v, ad, a, &mut cp, &mut tr),
            Some(S_OK)
        );
        assert_eq!((cp, tr), (1, 0));
        assert_eq!(
            imp::x_to_cp(25, 3, 3, l, v, ad, a, &mut cp, &mut tr),
            Some(S_OK)
        );
        assert_eq!((cp, tr), (1, 1));
        assert_eq!(
            imp::get_logical_widths(a, 3, 3, ad, l, v, widths.as_mut_ptr()),
            Some(S_OK)
        );
        assert_eq!(widths, adv);

        // Wine's own handling (or fault): no analysis, out pointer, characters or arrays;
        // clusters naming glyphs past n_glyphs
        assert_eq!(imp::cp_to_x(1, 0, 3, 3, l, v, ad, null(), &mut x), None);
        assert_eq!(imp::cp_to_x(1, 0, 3, 3, l, v, ad, a, n), None);
        assert_eq!(imp::cp_to_x(1, 0, 0, 3, l, v, ad, a, &mut x), None);
        assert_eq!(imp::cp_to_x(1, 0, -1, 3, l, v, ad, a, &mut x), None);
        assert_eq!(imp::cp_to_x(1, 0, 3, 3, null(), v, ad, a, &mut x), None);
        assert_eq!(imp::cp_to_x(1, 0, 3, 2, l, v, ad, a, &mut x), None);
        assert_eq!(imp::x_to_cp(1, 3, 3, l, v, ad, a, n, &mut tr), None);
        assert_eq!(imp::x_to_cp(1, 3, 3, l, v, ad, a, &mut cp, n), None);
        assert_eq!(imp::x_to_cp(1, 0, 3, l, v, ad, a, &mut cp, &mut tr), None);
        assert_eq!(
            imp::x_to_cp(1, 3, 3, l, null(), ad, a, &mut cp, &mut tr),
            None
        );
        assert_eq!(imp::x_to_cp(1, 3, 2, l, v, ad, a, &mut cp, &mut tr), None);
        assert_eq!(
            imp::get_logical_widths(null(), 3, 3, ad, l, v, widths.as_mut_ptr()),
            None
        );
        assert_eq!(imp::get_logical_widths(a, 3, 3, ad, l, v, n), None);
        assert_eq!(
            imp::get_logical_widths(a, 3, 2, ad, l, v, widths.as_mut_ptr()),
            None
        );

        // Wine: justify[i] = advance[i]
        assert_eq!(imp::justify(v, ad, 3, 0, 0, j.as_mut_ptr()), Some(S_OK));
        assert_eq!(j, adv);
        j = [0; 3];
        assert_eq!(
            imp::apply_logical_width(null(), 3, 3, l, v, ad, a, null_mut(), j.as_mut_ptr()),
            Some(S_OK)
        );
        assert_eq!(j, adv);
        assert_eq!(imp::justify(v, null(), 3, 0, 0, j.as_mut_ptr()), None);
        assert_eq!(imp::justify(v, ad, 3, 0, 0, n), None);
        assert_eq!(imp::justify(null(), null(), 0, 0, 0, n), Some(S_OK));
        assert_eq!(
            imp::apply_logical_width(null(), 3, 3, l, v, ad, a, null_mut(), n),
            None
        );
    }
}

#[test]
fn itemize_arguments_and_terminator() {
    setup();
    let s = w(LATIN);
    let mut it = [SCRIPT_ITEM::default(); 10];
    let mut tags = [0u32; 10];
    let mut n = -1;
    let (c, i) = (s.as_ptr(), it.as_mut_ptr());
    // SAFETY: this test's arrays or NULL.
    unsafe {
        assert_eq!(
            imp::itemize(null(), 4, 10, null(), null(), i, null_mut()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::itemize(c, 4, 10, null(), null(), null_mut(), null_mut()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::itemize(c, 4, 1, null(), null(), i, null_mut()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::itemize(c, 0, 10, null(), null(), i, &mut n),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::itemize(c, -1, 10, null(), null(), i, &mut n),
            Some(E_INVALIDARG)
        );
        assert_eq!(n, -1);
        assert_eq!(
            imp::itemize_open_type(c, 4, 1, null(), null(), i, tags.as_mut_ptr(), &mut n),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::itemize(c, 4, 10, null(), null(), i, null_mut()),
            Some(S_OK)
        );
    }
    // max_items counts the terminator: one item needs two, and nothing past max_items is written
    let sentinel = SCRIPT_ITEM {
        iCharPos: -7,
        ..SCRIPT_ITEM::default()
    };
    let mut it = [sentinel; 3];
    let mut tags = [0xdead_beef_u32; 3];
    // SAFETY: 4 characters; 2 of the 3 items and tags offered.
    let hr = unsafe {
        imp::itemize_open_type(
            c,
            4,
            2,
            null(),
            null(),
            it.as_mut_ptr(),
            tags.as_mut_ptr(),
            &mut n,
        )
    };
    assert_eq!(hr, Some(S_OK));
    assert_eq!(n, 1);
    assert_eq!((it[0].iCharPos, it[1].iCharPos), (0, 4));
    assert_eq!(it[2], sentinel);
    assert_eq!(tags[0], vmmate_text::script::info(it[0].a.eScript()).tag);
    if cfg!(windows) {
        assert_eq!(tags[0], u32::from_le_bytes(*b"latn"));
    }
    assert_eq!(tags[2], 0xdead_beef);
    // usp10.c: Windows needs more items than it returns for this one, and says so
    let s6 = w("Testf   \r\nend");
    let mut it = [SCRIPT_ITEM::default(); 4];
    // SAFETY: 13 characters, 4 items.
    let hr = unsafe { imp::itemize(s6.as_ptr(), 13, 4, null(), null(), it.as_mut_ptr(), &mut n) };
    if cfg!(windows) {
        // (the host has no NLS character types: CR and LF do not split items there)
        assert_eq!(hr, Some(E_OUTOFMEMORY));
    }
}

#[test]
fn is_complex_layout_break_arguments() {
    setup();
    let s = w("ab");
    let crlf = w(" \r\n");
    let it = items(&crlf);
    let mut la = [SCRIPT_LOGATTR::default(); 3];
    let levels = [0u8, 1, 1, 0];
    let mut v2l = [0i32; 4];
    let mut l2v = [0i32; 4];
    let (vp, lp) = (v2l.as_mut_ptr(), l2v.as_mut_ptr());
    // SAFETY: this test's arrays or NULL.
    unsafe {
        assert_eq!(imp::is_complex(null(), 0, 0), Some(E_INVALIDARG));
        assert_eq!(imp::is_complex(null(), 1, 0), Some(E_INVALIDARG));
        assert_eq!(imp::is_complex(s.as_ptr(), -1, 0x2), Some(E_INVALIDARG));
        assert_eq!(imp::is_complex(s.as_ptr(), 0, 0x2), Some(S_FALSE));
        assert_eq!(imp::is_complex(s.as_ptr(), 2, 0), Some(S_FALSE));

        assert_eq!(imp::layout(4, null(), vp, lp), Some(E_INVALIDARG));
        assert_eq!(
            imp::layout(4, levels.as_ptr(), null_mut(), null_mut()),
            Some(E_INVALIDARG)
        );
        assert_eq!(imp::layout(4, levels.as_ptr(), vp, lp), Some(S_OK));
        assert_eq!(v2l, [0, 2, 1, 3]);
        assert_eq!(l2v, [0, 2, 1, 3]);
        assert_eq!(imp::layout(0, levels.as_ptr(), vp, null_mut()), Some(S_OK));

        let a = &it[0].a;
        assert_eq!(imp::brk(crlf.as_ptr(), 0, a, la.as_mut_ptr()), Some(E_FAIL));
        assert_eq!(
            imp::brk(crlf.as_ptr(), -1, a, la.as_mut_ptr()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::brk(crlf.as_ptr(), 1, a, null_mut()),
            Some(E_INVALIDARG)
        );
        assert_eq!(imp::brk(crlf.as_ptr(), 3, null(), la.as_mut_ptr()), None);
        assert_eq!(imp::brk(crlf.as_ptr(), 3, a, la.as_mut_ptr()), Some(S_OK));
    }
    // usp10.c: the space is white space; no soft break before CR or between CR and LF
    assert_eq!(la[0].fWhiteSpace(), 1);
    assert_eq!(la[1].fSoftBreak(), 0);
    assert_eq!(la[2].fSoftBreak(), 0);
}

/// ScriptStringAnalyse on this test's buffers (no control, state, dx, class or tab stops
/// unless given).
unsafe fn analyse(
    hdc: H,
    p: *const c_void,
    n: i32,
    charset: i32,
    flags: u32,
    tab: *mut SCRIPT_TABDEF,
    pssa: *mut H,
) -> Option<HRESULT> {
    // SAFETY: the caller's string, tab definition and slot.
    unsafe {
        imp::string_analyse(
            hdc,
            p,
            n,
            0,
            charset,
            flags,
            0,
            null_mut(),
            null_mut(),
            null(),
            tab,
            null(),
            pssa,
        )
    }
}

#[test]
fn string_analyse_arguments() {
    setup();
    let s = w("abc");
    let p = s.as_ptr().cast::<c_void>();
    let n: H = null_mut();
    let mut ssa: H = null_mut();
    let (mut x, mut cp, mut tr) = (-1, -1, -1);
    let mut dx = [0i32; 3];
    let mut order = [0u32; 3];
    // SAFETY: this test's string (3 characters) and slots, or NULL.
    unsafe {
        assert_eq!(
            analyse(n, p, 3, 0, 0, n.cast(), &mut ssa),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            analyse(n, p, 0, -1, 0, n.cast(), &mut ssa),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            analyse(n, p, -5, -1, 0, n.cast(), &mut ssa),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            analyse(n, null(), 3, -1, 0, n.cast(), &mut ssa),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            analyse(n, p, 3, -1, usp::SSA_GLYPHS, n.cast(), &mut ssa),
            Some(E_PENDING)
        );
        assert!(ssa.is_null());
        // no out pointer: Wine writes through it
        assert_eq!(analyse(n, p, 3, -1, 0, n.cast(), n.cast()), None);

        // an analysis without glyphs needs no DC; the glyph queries say S_FALSE or NULL on it
        assert_eq!(
            analyse(n, p, 3, -1, usp::SSA_BREAK, n.cast(), &mut ssa),
            Some(S_OK)
        );
        assert!(usp::is_our_ssa(ssa));
        assert_eq!(
            imp::string_out(ssa, 0, 0, 0, null(), -1, -1, 0),
            Some(E_INVALIDARG)
        );
        assert_eq!(imp::string_cp_to_x(ssa, 1, 0, &mut x), Some(S_FALSE));
        assert_eq!(imp::string_x_to_cp(ssa, 1, &mut cp, &mut tr), Some(S_FALSE));
        assert_eq!(
            imp::string_logical_widths(ssa, dx.as_mut_ptr()),
            Some(S_FALSE)
        );
        assert_eq!(
            imp::string_get_order(ssa, order.as_mut_ptr()),
            Some(S_FALSE)
        );
        assert_eq!(imp::string_p_size(ssa), Some(null()));
        let la = imp::string_p_log_attr(ssa).expect("ours");
        assert!(!la.is_null());
        assert_eq!(*imp::string_pc_out_chars(ssa).expect("ours"), 3);
        assert_eq!(imp::string_validate(ssa), Some(S_OK));
        assert_eq!(imp::string_free(&mut ssa), Some(S_OK));
        assert_eq!((x, cp, tr), (-1, -1, -1));

        // without SSA_BREAK there are no logical attributes
        let mut ssa: H = null_mut();
        assert_eq!(analyse(n, p, 3, -1, 0, n.cast(), &mut ssa), Some(S_OK));
        assert_eq!(imp::string_p_log_attr(ssa), Some(null()));
        assert_eq!(imp::string_free(&mut ssa), Some(S_OK));

        // a password string is its first character n times: nothing past it is read
        let one = [u16::from(b'x')];
        let mut ssa: H = null_mut();
        assert_eq!(
            analyse(
                n,
                one.as_ptr().cast(),
                64,
                -1,
                usp::SSA_PASSWORD,
                n.cast(),
                &mut ssa
            ),
            Some(S_OK)
        );
        assert_eq!(*imp::string_pc_out_chars(ssa).expect("ours"), 64);
        assert_eq!(imp::string_free(&mut ssa), Some(S_OK));
    }
}

#[test]
fn string_queries_on_null() {
    setup();
    let (mut x, mut cp, mut tr) = (0, 0, 0);
    let mut dx = [0i32; 1];
    let mut order = [0u32; 1];
    let mut ssa: H = null_mut();
    let n: H = null_mut();
    // SAFETY: NULL analyses; this test's out pointers.
    unsafe {
        assert_eq!(
            imp::string_out(n, 0, 0, 0, null(), -1, -1, 0),
            Some(E_INVALIDARG)
        );
        assert_eq!(imp::string_cp_to_x(n, 0, 0, &mut x), Some(S_FALSE));
        assert_eq!(imp::string_x_to_cp(n, 0, &mut cp, &mut tr), Some(S_FALSE));
        assert_eq!(
            imp::string_logical_widths(n, dx.as_mut_ptr()),
            Some(S_FALSE)
        );
        assert_eq!(imp::string_validate(n), Some(E_INVALIDARG));
        assert_eq!(imp::string_p_size(n), Some(null()));
        assert_eq!(imp::string_p_log_attr(n), Some(null()));
        assert_eq!(imp::string_pc_out_chars(n), Some(null()));
        assert_eq!(imp::string_get_order(n, order.as_mut_ptr()), Some(S_FALSE));
        assert_eq!(imp::string_free(n.cast()), Some(E_INVALIDARG));
        assert_eq!(imp::string_free(&mut ssa), Some(E_INVALIDARG));
    }
}

// ------------------------------------------------------------------ Wine's objects (no DC)

#[test]
fn foreign_cache_goes_to_wine() {
    setup();
    let mem = foreign();
    let wc = mem.as_ptr() as H;
    let mut sc = wc;
    let s = w(LATIN);
    let mut it = items(&s);
    let a: *mut SCRIPT_ANALYSIS = &mut it[0].a;
    let mut sfp = SCRIPT_FONTPROPERTIES {
        cBytes: size_of::<SCRIPT_FONTPROPERTIES>() as i32,
        ..Default::default()
    };
    let (mut h, mut abc, mut nb) = (0, ABC::default(), 0);
    let mut glyphs = [0u16; 8];
    let mut lc = [0u16; 8];
    let mut sva = [SCRIPT_VISATTR::default(); 8];
    let mut cp = [SCRIPT_CHARPROP::default(); 8];
    let mut gp = [SCRIPT_GLYPHPROP::default(); 8];
    let mut adv = [0i32; 8];
    let mut off = [GOFFSET::default(); 8];
    let (c, g, l, v) = (
        s.as_ptr(),
        glyphs.as_mut_ptr(),
        lc.as_mut_ptr(),
        sva.as_mut_ptr(),
    );
    let (ad, o) = (adv.as_mut_ptr(), off.as_mut_ptr());
    let n: H = null_mut();
    let fake_dc = 0x1000 as H;
    // SAFETY: a slot holding foreign memory; this test's buffers.
    unsafe {
        assert_eq!(imp::free_cache(&mut sc), None);
        assert_eq!(imp::get_font_properties(n, &mut sc, &mut sfp), None);
        assert_eq!(imp::cache_get_height(n, &mut sc, &mut h), None);
        assert_eq!(imp::get_glyph_abc_width(n, &mut sc, 1, &mut abc), None);
        assert_eq!(imp::get_cmap(n, &mut sc, c, 4, 0, g), None);
        assert_eq!(imp::shape(n, &mut sc, c, 4, 8, a, g, l, v, &mut nb), None);
        assert_eq!(
            imp::shape_open_type(
                n,
                &mut sc,
                a,
                0,
                0,
                n.cast(),
                n.cast(),
                0,
                c,
                4,
                8,
                l,
                cp.as_mut_ptr(),
                g,
                gp.as_mut_ptr(),
                &mut nb
            ),
            None
        );
        assert_eq!(imp::place(n, &mut sc, g, 4, v, a, ad, o, n.cast()), None);
        assert_eq!(
            imp::place_open_type(
                n,
                &mut sc,
                a,
                0,
                0,
                n.cast(),
                n.cast(),
                0,
                c,
                l,
                cp.as_mut_ptr(),
                4,
                g,
                gp.as_ptr(),
                4,
                ad,
                o,
                n.cast()
            ),
            None
        );
        assert_eq!(
            imp::text_out(
                fake_dc,
                &mut sc,
                0,
                0,
                0,
                null(),
                a,
                null(),
                0,
                g,
                4,
                ad,
                null(),
                o
            ),
            None
        );
    }
    assert_eq!(sc, wc, "the slot is Wine's to change");
    assert_eq!(*mem, *foreign(), "nothing written into Wine's cache");
}

#[test]
fn foreign_analysis_goes_to_wine() {
    setup();
    let mem = foreign();
    let wa = mem.as_ptr() as H;
    let mut ssa = wa;
    let (mut x, mut cp, mut tr) = (0, 0, 0);
    let mut dx = [0i32; 4];
    let mut order = [0u32; 4];
    // SAFETY: foreign memory as an analysis; this test's out pointers.
    unsafe {
        assert_eq!(imp::string_free(&mut ssa), None);
        assert_eq!(imp::string_out(wa, 0, 0, 0, null(), -1, -1, 0), None);
        assert_eq!(imp::string_cp_to_x(wa, 0, 0, &mut x), None);
        assert_eq!(imp::string_x_to_cp(wa, 0, &mut cp, &mut tr), None);
        assert_eq!(imp::string_logical_widths(wa, dx.as_mut_ptr()), None);
        assert_eq!(imp::string_validate(wa), None);
        assert_eq!(imp::string_p_size(wa), None);
        assert_eq!(imp::string_p_log_attr(wa), None);
        assert_eq!(imp::string_pc_out_chars(wa), None);
        assert_eq!(imp::string_get_order(wa, order.as_mut_ptr()), None);
    }
    assert_eq!(ssa, wa);
    assert_eq!(*mem, *foreign());
}

// ------------------------------------------------------------------ 32-bit sizes

/// Counts whose arrays would pass the 32-bit address space: the face
/// made slices of them (debug builds abort on the from_raw_parts precondition, release builds
/// read wild) and multiplied them into buffer sizes that wrapped. Now Wine takes the call (it
/// faults on such an array as Windows does), and the allocations Wine makes with heap_calloc
/// fail as Wine's do: E_OUTOFMEMORY.
#[cfg(target_pointer_width = "32")]
#[test]
fn sizes_past_the_address_space() {
    setup();
    const BIG: i32 = i32::MAX;
    let s = w(LATIN);
    let mut it = items(&s);
    let a: *mut SCRIPT_ANALYSIS = &mut it[0].a;
    let mut sc: H = null_mut();
    let mut g = [0u16; 8];
    let mut i32s = [0i32; 8];
    let mut lc = [0u16; 8];
    let mut sva = [SCRIPT_VISATTR::default(); 8];
    let mut items8 = [SCRIPT_ITEM::default(); 8];
    let mut la = [SCRIPT_LOGATTR::default(); 8];
    let levels = [0u8; 8];
    let (mut k, mut t) = (0, 0);
    let (c, gp, lp, vp, ip) = (
        s.as_ptr(),
        g.as_mut_ptr(),
        lc.as_mut_ptr(),
        sva.as_mut_ptr(),
        i32s.as_mut_ptr(),
    );
    let n: H = null_mut();
    // SAFETY: small buffers with counts no buffer can have; nothing reads past their start.
    unsafe {
        // ScriptShape: cMaxGlyphs glyph properties (Wine: heap_calloc fails)
        assert_eq!(
            imp::shape(n, &mut sc, c, 4, BIG, a, gp, lp, vp, &mut k),
            Some(E_OUTOFMEMORY)
        );
        assert_eq!(
            imp::shape(n, &mut sc, c, BIG / 2, BIG, a, gp, lp, vp, &mut k),
            Some(E_OUTOFMEMORY)
        );
        assert!(sc.is_null());
        if setup() {
            let _g = wine_lock();
            let shape: ShapeFn = wine(Idx::ScriptShape);
            assert_eq!(
                shape(n, &mut sc, c, 4, BIG, a, gp, lp, vp, &mut k),
                E_OUTOFMEMORY
            );
            assert_eq!(
                shape(n, &mut sc, c, BIG / 2, BIG, a, gp, lp, vp, &mut k),
                E_OUTOFMEMORY
            );
            assert!(sc.is_null());
        }
        // arrays of BIG characters, items, levels, glyphs
        assert_eq!(imp::get_cmap(n, &mut sc, c, BIG, 0, gp), None);
        assert_eq!(imp::is_complex(c, BIG, 0), None);
        assert_eq!(
            imp::itemize(c, 4, BIG, null(), null(), items8.as_mut_ptr(), &mut k),
            None
        );
        assert_eq!(imp::layout(BIG, levels.as_ptr(), ip, n.cast()), None);
        assert_eq!(imp::brk(c, BIG, &it[0].a, la.as_mut_ptr()), None);
        assert_eq!(
            imp::cp_to_x(0, 0, BIG, 4, lp, vp, ip, &it[0].a, &mut k),
            None
        );
        assert_eq!(
            imp::x_to_cp(0, 4, BIG, lp, vp, ip, &it[0].a, &mut k, &mut t),
            None
        );
        assert_eq!(imp::justify(vp, ip, BIG, 0, 0, ip), None);

        // ScriptStringAnalyse: a password string of BIG characters (Wine: heap_calloc fails;
        // only the first character is read), a plain one (Wine reads it), BIG tab stops
        let mut ssa: H = null_mut();
        assert_eq!(
            analyse(n, c.cast(), BIG, -1, usp::SSA_PASSWORD, n.cast(), &mut ssa),
            Some(E_OUTOFMEMORY)
        );
        assert_eq!(analyse(n, c.cast(), BIG, -1, 0, n.cast(), &mut ssa), None);
        let mut tab = SCRIPT_TABDEF {
            cTabStops: BIG,
            iScale: 0,
            pTabStops: ip,
            iTabOrigin: 0,
        };
        assert_eq!(
            analyse(n, c.cast(), 4, -1, usp::SSA_TAB, &mut tab, &mut ssa),
            None
        );
        assert!(ssa.is_null());
    }
}

// ------------------------------------------------------------------ with a DC (Wine)

#[test]
fn wine_copy_loads() {
    let ok = setup();
    if cfg!(windows) {
        assert!(ok, "Wine's gdi32 did not load as gdi32_wine.dll");
        let dc = Dc::new(-16).expect("a DC");
        let mut sc = our_cache(&dc);
        // SAFETY: our cache.
        assert_eq!(unsafe { imp::free_cache(&mut sc) }, Some(S_OK));
    } else {
        assert!(!ok);
    }
}

#[test]
fn cache_queries_with_dc() {
    let Some(dc) = Dc::new(-16) else { return };
    let mut sc: H = null_mut();
    let mut sfp = SCRIPT_FONTPROPERTIES::default();
    let mut height = 123;
    let chars = w("Testa");
    let mut glyphs = [0u16; 5];
    let mut again = [0u16; 5];
    let n: H = null_mut();
    // SAFETY: a live DC; this test's buffers.
    unsafe {
        assert_eq!(
            imp::get_font_properties(dc.hdc, n.cast(), n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::get_font_properties(dc.hdc, n.cast(), &mut sfp),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::get_font_properties(dc.hdc, &mut sc, n.cast()),
            Some(E_INVALIDARG)
        );
        assert!(sc.is_null());
        // a wrong cBytes fails after the cache is made
        sfp.cBytes = size_of::<SCRIPT_FONTPROPERTIES>() as i32 - 1;
        assert_eq!(
            imp::get_font_properties(dc.hdc, &mut sc, &mut sfp),
            Some(E_INVALIDARG)
        );
        assert!(usp::is_ours(sc));
        assert_eq!(sfp.cBytes, size_of::<SCRIPT_FONTPROPERTIES>() as i32 - 1);
        sfp.cBytes += 1;
        assert_eq!(
            imp::get_font_properties(dc.hdc, &mut sc, &mut sfp),
            Some(S_OK)
        );
        assert_eq!(imp::free_cache(&mut sc), Some(S_OK));
        assert!(sc.is_null());

        assert_eq!(
            imp::cache_get_height(dc.hdc, n.cast(), &mut height),
            Some(E_INVALIDARG)
        );
        assert_eq!(height, 123);

        assert_eq!(
            imp::get_cmap(dc.hdc, &mut sc, chars.as_ptr(), 5, 0, glyphs.as_mut_ptr()),
            Some(S_OK)
        );
        assert!(usp::is_ours(sc));
        assert!(glyphs.iter().all(|&g| g != 0));
        // a made cache serves without the DC
        assert_eq!(
            imp::get_cmap(n, &mut sc, chars.as_ptr(), 5, 0, again.as_mut_ptr()),
            Some(S_OK)
        );
        assert_eq!(again, glyphs);
        assert_eq!(imp::free_cache(&mut sc), Some(S_OK));
        assert!(sc.is_null());
        // freeing the emptied slot again is a no-op, as in Wine
        assert_eq!(imp::free_cache(&mut sc), Some(S_OK));
    }
}

#[test]
fn shape_and_place_with_dc() {
    let Some(dc) = Dc::new(-16) else { return };
    let _g = wine_lock();
    let s = w(LATIN);
    let mut it = items(&s);
    let a: *mut SCRIPT_ANALYSIS = &mut it[0].a;
    let mut sc: H = null_mut();
    let mut glyphs = [0u16; 8];
    let mut lc = [0u16; 8];
    let mut sva = [SCRIPT_VISATTR::default(); 8];
    let mut nb = 0;
    let mut adv = [0i32; 8];
    let mut off = [GOFFSET::default(); 8];
    let mut abc = ABC::default();
    let (c, g, l, v) = (
        s.as_ptr(),
        glyphs.as_mut_ptr(),
        lc.as_mut_ptr(),
        sva.as_mut_ptr(),
    );
    let (ad, o) = (adv.as_mut_ptr(), off.as_mut_ptr());
    let n: H = null_mut();
    // SAFETY: a live DC; this test's buffers (8 entries).
    unsafe {
        // Windows 7 on: E_FAIL without clusters
        assert_eq!(
            imp::shape(dc.hdc, &mut sc, c, 4, 4, a, g, n.cast(), v, &mut nb),
            Some(E_FAIL)
        );
        assert_eq!(
            imp::shape(dc.hdc, &mut sc, c, 4, 3, a, g, l, v, &mut nb),
            Some(E_OUTOFMEMORY)
        );
        assert_eq!(
            imp::shape(dc.hdc, &mut sc, c, 4, 4, a, g, l, v, &mut nb),
            Some(S_OK)
        );
        assert_eq!(nb, 4);
        assert_eq!(&lc[..4], &[0, 1, 2, 3]);
        assert!(usp::is_ours(sc));

        assert_eq!(
            imp::place(dc.hdc, &mut sc, g, 4, null(), a, ad, o, n.cast()),
            Some(E_INVALIDARG)
        );
        assert_eq!(
            imp::place(dc.hdc, &mut sc, g, 4, v, a, ad, n.cast(), n.cast()),
            Some(E_FAIL)
        );
        assert_eq!(
            imp::place(dc.hdc, &mut sc, g, 4, v, a, ad, o, &mut abc),
            Some(S_OK)
        );
        assert!(adv[..4].iter().all(|&x| x > 0));

        // the same calls on a Wine cache: Wine's answers
        let mut wc: H = null_mut();
        let (mut wg, mut wl, mut wv, mut wn) =
            ([0u16; 8], [0u16; 8], [SCRIPT_VISATTR::default(); 8], 0);
        let hr = wine::<ShapeFn>(Idx::ScriptShape)(
            dc.hdc,
            &mut wc,
            c,
            4,
            4,
            a,
            wg.as_mut_ptr(),
            wl.as_mut_ptr(),
            wv.as_mut_ptr(),
            &mut wn,
        );
        assert_eq!(hr, S_OK);
        assert_eq!((glyphs, lc, sva, nb), (wg, wl, wv, wn));
        let (mut wa, mut wo, mut wabc) = ([0i32; 8], [GOFFSET::default(); 8], ABC::default());
        let hr = wine::<PlaceFn>(Idx::ScriptPlace)(
            dc.hdc,
            &mut wc,
            g,
            4,
            v,
            a,
            wa.as_mut_ptr(),
            wo.as_mut_ptr(),
            &mut wabc,
        );
        assert_eq!(hr, S_OK);
        assert_eq!((adv, off, abc), (wa, wo, wabc));
        assert_eq!(wine::<FreeFn>(Idx::ScriptFreeCache)(&mut wc), S_OK);

        let t = |sc: *mut H| {
            imp::text_out(
                dc.hdc,
                sc,
                0,
                0,
                0,
                null(),
                a,
                null(),
                0,
                g,
                4,
                ad,
                null(),
                o,
            )
        };
        assert_eq!(t(n.cast()), Some(E_INVALIDARG));
        assert_eq!(t(&mut sc), Some(S_OK));
        assert_eq!(imp::free_cache(&mut sc), Some(S_OK));
    }
}

#[test]
fn place_needs_the_dc_for_new_widths() {
    let Some(dc) = Dc::new(-19) else { return };
    let s = w(LATIN);
    let mut it = items(&s);
    let a: *mut SCRIPT_ANALYSIS = &mut it[0].a;
    let mut sc: H = null_mut();
    let mut glyphs = [0u16; 4];
    let mut lc = [0u16; 4];
    let mut sva = [SCRIPT_VISATTR::default(); 4];
    let mut nb = 0;
    let mut adv = [0i32; 4];
    let mut off = [GOFFSET::default(); 4];
    let (g, v, ad, o) = (
        glyphs.as_mut_ptr(),
        sva.as_mut_ptr(),
        adv.as_mut_ptr(),
        off.as_mut_ptr(),
    );
    let n: H = null_mut();
    // SAFETY: a live DC; this test's buffers (4 entries).
    unsafe {
        assert_eq!(
            imp::shape(
                dc.hdc,
                &mut sc,
                s.as_ptr(),
                4,
                4,
                a,
                g,
                lc.as_mut_ptr(),
                v,
                &mut nb
            ),
            Some(S_OK)
        );
        // usp10.c: a cache that has shaped these glyphs but not measured them needs the DC
        assert_eq!(
            imp::place(n, &mut sc, g, 4, v, a, ad, o, n.cast()),
            Some(E_PENDING)
        );
        assert_eq!(
            imp::place(dc.hdc, &mut sc, g, 4, v, a, ad, o, n.cast()),
            Some(S_OK)
        );
        assert_eq!(imp::free_cache(&mut sc), Some(S_OK));
    }
}

#[test]
fn string_analysis_with_dc() {
    let Some(dc) = Dc::new(-16) else { return };
    let s = w("abc");
    let mut ssa: H = null_mut();
    let (mut x, mut cp, mut tr) = (0, 0, 0);
    let mut dx = [0i32; 3];
    let mut order = [9u32; 4];
    let flags = usp::SSA_GLYPHS | usp::SSA_BREAK;
    // SAFETY: a live DC; this test's string and out pointers.
    unsafe {
        assert_eq!(
            analyse(
                dc.hdc,
                s.as_ptr().cast(),
                3,
                -1,
                flags,
                null_mut(),
                &mut ssa
            ),
            Some(S_OK)
        );
        assert!(usp::is_our_ssa(ssa));
        assert_eq!(imp::string_validate(ssa), Some(S_OK));
        let size = imp::string_p_size(ssa).expect("ours");
        assert!(!size.is_null() && (*size).cx > 0 && (*size).cy > 0);
        assert_eq!(imp::string_logical_widths(ssa, dx.as_mut_ptr()), Some(S_OK));
        assert_eq!(dx.iter().sum::<i32>(), (*size).cx);
        assert_eq!(imp::string_get_order(ssa, order.as_mut_ptr()), Some(S_OK));
        assert_eq!(order, [0, 1, 2, 9]);
        assert_eq!(imp::string_cp_to_x(ssa, 0, 1, &mut x), Some(S_OK));
        assert_eq!(x, dx[0]);
        assert_eq!(
            imp::string_x_to_cp(ssa, dx[0] + 1, &mut cp, &mut tr),
            Some(S_OK)
        );
        assert_eq!((cp, tr), (1, 0));
        assert_eq!(imp::string_cp_to_x(ssa, 0, 0, null_mut()), Some(S_FALSE));
        assert_eq!(
            imp::string_x_to_cp(ssa, 0, null_mut(), &mut tr),
            Some(S_FALSE)
        );
        // no width or order array: Wine writes through it
        assert_eq!(imp::string_logical_widths(ssa, null_mut()), None);
        assert_eq!(imp::string_get_order(ssa, null_mut()), None);
        // usp10.c: a position past the string fails and invalidates the analysis, which its
        // free then reports (Wine's ScriptStringFree)
        assert_eq!(imp::string_cp_to_x(ssa, 4, 0, &mut x), Some(E_INVALIDARG));
        assert_eq!(imp::string_validate(ssa), Some(S_FALSE));
        assert_eq!(imp::string_free(&mut ssa), Some(E_INVALIDARG));
    }
}

// ------------------------------------------------------------------ Wine's objects (Wine)

type HeightFn = unsafe extern "system" fn(H, *mut H, *mut i32) -> HRESULT;
type FreeFn = unsafe extern "system" fn(*mut H) -> HRESULT;
type ShapeFn = unsafe extern "system" fn(
    H,
    *mut H,
    *const u16,
    i32,
    i32,
    *mut SCRIPT_ANALYSIS,
    *mut u16,
    *mut u16,
    *mut SCRIPT_VISATTR,
    *mut i32,
) -> HRESULT;
type PlaceFn = unsafe extern "system" fn(
    H,
    *mut H,
    *const u16,
    i32,
    *const SCRIPT_VISATTR,
    *mut SCRIPT_ANALYSIS,
    *mut i32,
    *mut GOFFSET,
    *mut ABC,
) -> HRESULT;
type AnalyseFn = unsafe extern "system" fn(
    H,
    *const c_void,
    i32,
    i32,
    i32,
    u32,
    i32,
    *mut SCRIPT_CONTROL,
    *mut SCRIPT_STATE,
    *const i32,
    *mut SCRIPT_TABDEF,
    *const u8,
    *mut H,
) -> HRESULT;

fn fallbacks(i: Idx) -> u64 {
    GDI32.exports[i as usize].counts().1
}

#[test]
fn wine_cache_goes_to_wine() {
    let Some(dc) = Dc::new(-16) else { return };
    let _g = wine_lock();
    let mut wc: H = null_mut();
    let (mut h, mut h2) = (0, 0);
    // SAFETY: Wine's exports and ours on a live DC and this test's slots.
    unsafe {
        assert_eq!(
            wine::<HeightFn>(Idx::ScriptCacheGetHeight)(dc.hdc, &mut wc, &mut h),
            S_OK
        );
        assert!(!wc.is_null() && !usp::is_ours(wc));
        assert_eq!(imp::cache_get_height(dc.hdc, &mut wc, &mut h2), None);
        assert_eq!(imp::free_cache(&mut wc), None);
        let before = fallbacks(Idx::ScriptFreeCache);
        assert_eq!(crate::ScriptCacheGetHeight(dc.hdc, &mut wc, &mut h2), S_OK);
        assert_eq!(h2, h);
        assert_eq!(crate::ScriptFreeCache(&mut wc), S_OK);
        assert!(wc.is_null(), "Wine's free empties the slot");
        assert_eq!(fallbacks(Idx::ScriptFreeCache), before + 1);
        assert_eq!(crate::ScriptFreeCache(&mut wc), S_OK);
        assert_eq!(crate::ScriptFreeCache(null_mut()), S_OK);
        assert_eq!(fallbacks(Idx::ScriptFreeCache), before + 1);
    }
}

#[test]
fn our_cache_never_reaches_wine() {
    let Some(dc) = Dc::new(-17) else { return };
    let _g = wine_lock();
    let mut a = our_cache(&dc);
    let mut b = our_cache(&dc);
    assert_eq!(a, b, "one cache per font, counted");
    let mut h = 0;
    let before = fallbacks(Idx::ScriptFreeCache);
    // SAFETY: two references to one cache of ours.
    unsafe {
        assert_eq!(crate::ScriptFreeCache(&mut a), S_OK);
        assert!(a.is_null());
        assert_eq!(
            crate::ScriptCacheGetHeight(null_mut(), &mut b, &mut h),
            S_OK
        );
        assert!(h > 0);
        assert_eq!(crate::ScriptFreeCache(&mut b), S_OK);
        assert!(b.is_null());
    }
    assert_eq!(fallbacks(Idx::ScriptFreeCache), before);
}

#[test]
fn our_cache_with_a_wine_cache_inside() {
    let Some(dc) = Dc::with_face(DEVANAGARI_FONT, -18) else {
        return;
    };
    let _g = wine_lock();
    let s = w(INDIC);
    let mut it = items(&s);
    assert!(
        !usp::script_supported(it[0].a.eScript()),
        "Devanagari is Wine's here (pick another unported script if this changes)"
    );
    let mut sc = our_cache(&dc);
    let mut wsa = it[0].a;
    let mut glyphs = [0u16; 16];
    let mut lc = [0u16; 3];
    let mut sva = [SCRIPT_VISATTR::default(); 16];
    let mut nb = 0;
    // SAFETY: our cache, a live DC, this test's buffers.
    unsafe {
        let hr = imp::shape(
            dc.hdc,
            &mut sc,
            s.as_ptr(),
            3,
            16,
            &mut it[0].a,
            glyphs.as_mut_ptr(),
            lc.as_mut_ptr(),
            sva.as_mut_ptr(),
            &mut nb,
        );
        // Wine's answer on a cache of its own (S_OK with the font's glyphs; a prefix without a
        // Devanagari font substitutes one without and both say USP_E_SCRIPT_NOT_IN_FONT)
        let mut wc: H = null_mut();
        let (mut wg, mut wl, mut wv, mut wn) =
            ([0u16; 16], [0u16; 3], [SCRIPT_VISATTR::default(); 16], 0);
        let whr = wine::<ShapeFn>(Idx::ScriptShape)(
            dc.hdc,
            &mut wc,
            s.as_ptr(),
            3,
            16,
            &mut wsa,
            wg.as_mut_ptr(),
            wl.as_mut_ptr(),
            wv.as_mut_ptr(),
            &mut wn,
        );
        if whr != S_OK {
            eprintln!("note: no {DEVANAGARI_FONT} here: Wine answered {whr:#x}");
        }
        assert_eq!(hr, Some(whr));
        assert_eq!((glyphs, lc, sva, nb, it[0].a), (wg, wl, wv, wn, wsa));
        assert!(usp::is_ours(sc), "the caller keeps our cache");
        let inner = usp::cache_ref(sc as usp::Handle)
            .wine_cache
            .load(std::sync::atomic::Ordering::Acquire);
        assert_ne!(inner, 0, "Wine's cache lives inside ours");
        assert!(!usp::is_ours(inner as H));
        // Wine shares one cache per font: this test's is the inner one, now counted twice
        assert_eq!(wc as usize, inner);
        assert_eq!(wine_refcount(wc), 2);
        // one free releases both: ours, and its reference to Wine's
        assert_eq!(imp::free_cache(&mut sc), Some(S_OK));
        assert!(sc.is_null());
        assert_eq!(wine_refcount(wc), 1);
        assert_eq!(wine::<FreeFn>(Idx::ScriptFreeCache)(&mut wc), S_OK);
    }
}

#[test]
fn declined_analysis_is_wines_alone() {
    let Some(dc) = Dc::new(-16) else { return };
    let _g = wine_lock();
    let s = w(INDIC);
    let p = w("abc");
    let flags = usp::SSA_GLYPHS;
    let an = |s: &[u16], pssa: *mut H| -> HRESULT {
        // SAFETY: a live DC, the string and the caller's slot.
        unsafe {
            crate::ScriptStringAnalyse(
                dc.hdc,
                s.as_ptr().cast(),
                s.len() as i32,
                0,
                -1,
                flags,
                0,
                null_mut(),
                null_mut(),
                null(),
                null_mut(),
                null(),
                pssa,
            )
        }
    };
    let mut ssa: H = null_mut();
    // SAFETY: a live DC, this test's strings and slots.
    unsafe {
        assert_eq!(
            analyse(
                dc.hdc,
                s.as_ptr().cast(),
                3,
                -1,
                flags,
                null_mut(),
                &mut ssa
            ),
            None,
            "the Rust shaper cannot make it: Wine's"
        );
        assert!(ssa.is_null(), "and nothing of ours is left behind");
        assert_eq!(an(&s, &mut ssa), S_OK);
        assert!(!ssa.is_null() && !usp::is_our_ssa(ssa));
        assert_eq!(crate::ScriptStringValidate(ssa), S_OK);
        assert_eq!(*crate::ScriptString_pcOutChars(ssa), 3);
        assert_eq!(crate::ScriptStringFree(&mut ssa), S_OK);

        // Wine's own analysis of plain text: every query on it is Wine's
        let mut wa: H = null_mut();
        let hr = wine::<AnalyseFn>(Idx::ScriptStringAnalyse)(
            dc.hdc,
            p.as_ptr().cast(),
            3,
            0,
            -1,
            flags,
            0,
            null_mut(),
            null_mut(),
            null(),
            null_mut(),
            null(),
            &mut wa,
        );
        assert_eq!(hr, S_OK);
        assert!(!usp::is_our_ssa(wa));
        assert_eq!(imp::string_validate(wa), None);
        let mut x = 0;
        assert_eq!(crate::ScriptStringCPtoX(wa, 1, 0, &mut x), S_OK);
        assert!(x > 0);
        let before = fallbacks(Idx::ScriptStringFree);
        assert_eq!(crate::ScriptStringFree(&mut wa), S_OK);
        assert_eq!(fallbacks(Idx::ScriptStringFree), before + 1);

        // ours goes through the exports without reaching Wine
        let mut ours: H = null_mut();
        assert_eq!(an(&p, &mut ours), S_OK);
        assert!(usp::is_our_ssa(ours));
        assert_eq!(crate::ScriptStringFree(&mut ours), S_OK);
        assert_eq!(fallbacks(Idx::ScriptStringFree), before + 1);
    }
}

/// Several threads analysing strings in one font share one cache of ours: the Rust face holds
/// up where Wine's does not (wine_uniscribe_is_not_thread_safe). Every string is new, so each
/// call itemizes, shapes and places.
#[test]
fn our_shared_cache_across_threads() {
    setup();
    let hs: Vec<_> = (0..4)
        .map(|k| {
            std::thread::spawn(move || {
                let Some(dc) = Dc::new(-21) else { return };
                for i in 0..150 {
                    let s = w(&format!("thread {k} line {i}, fi ffl"));
                    let mut ssa: H = null_mut();
                    let flags = usp::SSA_GLYPHS | usp::SSA_BREAK;
                    // SAFETY: a live DC, this thread's string and slot.
                    unsafe {
                        let hr = analyse(
                            dc.hdc,
                            s.as_ptr().cast(),
                            s.len() as i32,
                            -1,
                            flags,
                            null_mut(),
                            &mut ssa,
                        );
                        assert_eq!(hr, Some(S_OK));
                        assert!(usp::is_our_ssa(ssa));
                        assert_eq!(imp::string_validate(ssa), Some(S_OK));
                        assert_eq!(imp::string_free(&mut ssa), Some(S_OK));
                    }
                }
            })
        })
        .collect();
    for h in hs {
        h.join().expect("a thread failed");
    }
}

/// Wine 9.0's own ScriptStringAnalyse from four threads on one font, with no face in the call:
/// it crashes within a few hundred calls on both arches (use after free in gdi32's Uniscribe).
/// Kept as the repro; scripts the Rust shaper declines
/// (Indic, Khmer, Sinhala) inherit this from Wine.
#[test]
#[ignore = "crashes the process: Wine's bug, the repro"]
fn wine_uniscribe_is_not_thread_safe() {
    assert!(setup(), "needs Wine's copy");
    let hs: Vec<_> = (0..4)
        .map(|k| {
            std::thread::spawn(move || {
                let dc = Dc::new(-16).expect("a DC");
                let s = w(if k % 2 == 0 { INDIC } else { "abc" });
                let analyse: AnalyseFn = wine(Idx::ScriptStringAnalyse);
                let free: FreeFn = wine(Idx::ScriptStringFree);
                for _ in 0..300 {
                    let mut wa: H = null_mut();
                    // SAFETY: Wine's exports on a live DC, this thread's string and slot.
                    unsafe {
                        let hr = analyse(
                            dc.hdc,
                            s.as_ptr().cast(),
                            s.len() as i32,
                            0,
                            -1,
                            usp::SSA_GLYPHS,
                            0,
                            null_mut(),
                            null_mut(),
                            null(),
                            null_mut(),
                            null(),
                            &mut wa,
                        );
                        assert_eq!(hr, S_OK);
                        assert_eq!(free(&mut wa), S_OK);
                    }
                }
            })
        })
        .collect();
    for h in hs {
        h.join().expect("a thread failed");
    }
}
