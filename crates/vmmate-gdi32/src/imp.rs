// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi32/LICENSE)
//! The exports' Rust side: argument handling as Wine's (same HRESULTs; where Wine would crash on a
//! NULL pointer the call goes to Wine, which crashes the same way), then vmmate-text.

#![allow(clippy::too_many_arguments, reason = "the Windows exports' parameters")]
#![allow(
    clippy::missing_transmute_annotations,
    reason = "function pointers resolved by name, typed by their binding"
)]

use core::ffi::c_void;
use std::sync::atomic::Ordering;

use vmmate_text::itemize::{self, Nls};
use vmmate_text::script::{self, SCRIPT_COUNT, SCRIPT_INFO};
use vmmate_text::types::*;
use vmmate_text::usp::{self, ScriptCache, StringAnalysis};

use crate::gdi::{self, GdiDc, Kernel32Nls};
use crate::{__VmmIdx as Idx, GDI32, H};

// ------------------------------------------------------------------ helpers

/// `(p, n)` as a slice; None for NULL with n > 0 and for a count no array can have (on 32-bit,
/// `n * size_of::<T>()` past `isize::MAX`), where Wine would fault (the
/// caller sends the call to Wine); empty for n <= 0.
///
/// # Safety
/// `p` is NULL or valid for `n` elements.
unsafe fn sl<'a, T>(p: *const T, n: i32) -> Option<&'a [T]> {
    if n <= 0 {
        return Some(&[]);
    }
    if p.is_null() || !fits::<T>(n) {
        return None;
    }
    // SAFETY: the caller's contract.
    Some(unsafe { core::slice::from_raw_parts(p, n as usize) })
}

/// Mutable twin of [`sl`].
///
/// # Safety
/// `p` is NULL or valid for `n` elements.
unsafe fn sl_mut<'a, T>(p: *mut T, n: i32) -> Option<&'a mut [T]> {
    if n <= 0 {
        return Some(&mut []);
    }
    if p.is_null() || !fits::<T>(n) {
        return None;
    }
    // SAFETY: the caller's contract.
    Some(unsafe { core::slice::from_raw_parts_mut(p, n as usize) })
}

/// Can an array of `n` (> 0) `T`s exist (at most `isize::MAX` bytes)?
fn fits<T>(n: i32) -> bool {
    (n as usize)
        .checked_mul(size_of::<T>())
        .is_some_and(|b| b <= isize::MAX as usize)
}

/// `n` copies of `v`, or None when the allocation fails (Wine's heap_calloc failing:
/// E_OUTOFMEMORY) instead of aborting the process (an app's password
/// `cString` past the 32-bit address space).
fn filled<T: Clone>(n: usize, v: T) -> Option<Vec<T>> {
    let mut a = Vec::new();
    a.try_reserve_exact(n).ok()?;
    a.resize(n, v);
    Some(a)
}

/// `n` all-zero `T`s from a zeroed allocation, or None when it fails (Wine's heap_calloc: a
/// large one maps its pages lazily, so an app's oversized `cMaxGlyphs` costs no memory it never
/// touches).
///
/// # Safety
/// The all-zero bit pattern is a valid `T`, and `T` is not zero-sized.
unsafe fn zeroed<T>(n: usize) -> Option<Vec<T>> {
    if n == 0 {
        return Some(Vec::new());
    }
    let layout = std::alloc::Layout::array::<T>(n).ok()?;
    // SAFETY: a non-zero size (n > 0, T not zero-sized: the caller's contract).
    let p = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<T>();
    if p.is_null() {
        return None;
    }
    // SAFETY: n zeroed (so valid: the caller's contract) Ts from the global allocator with this
    // layout.
    Some(unsafe { Vec::from_raw_parts(p, n, n) })
}

fn dc_of(hdc: H) -> Option<GdiDc> {
    if hdc.is_null() {
        return None;
    }
    Some(GdiDc {
        hdc,
        g: gdi::gdi()?,
    })
}

/// The state of a caller's `SCRIPT_CACHE *`.
enum Psc<'a> {
    NoPtr,
    Empty,
    Ours(&'a ScriptCache),
    Wine,
}

/// # Safety
/// `psc` is NULL or a valid `SCRIPT_CACHE *` whose value is NULL, ours or Wine's.
unsafe fn psc_state<'a>(psc: *mut H) -> Psc<'a> {
    if psc.is_null() {
        return Psc::NoPtr;
    }
    // SAFETY: the caller's contract.
    let v = unsafe { *psc };
    if v.is_null() {
        Psc::Empty
    // SAFETY: a cache pointer (ours or Wine's), at least 8 readable bytes.
    } else if unsafe { usp::is_ours(v) } {
        // SAFETY: a live cache of ours.
        Psc::Ours(unsafe { usp::cache_ref(v as usp::Handle) })
    } else {
        Psc::Wine
    }
}

/// Wine's init_script_cache on the caller's slot (Empty or Ours; never Wine's).
///
/// # Safety
/// `psc` is NULL or valid; its value is NULL or ours.
unsafe fn init<'a>(dc: Option<&GdiDc>, psc: *mut H) -> Result<&'a ScriptCache, HRESULT> {
    if psc.is_null() {
        return Err(E_INVALIDARG);
    }
    // SAFETY: the caller's slot, holding a cache handle of ours or NULL.
    let slot = unsafe { &mut *psc.cast::<usp::Handle>() };
    let hr = usp::init_cache(dc.map(|d| d as &dyn vmmate_text::font::Dc), Some(slot));
    if hr != S_OK {
        return Err(hr);
    }
    // SAFETY: just initialised.
    Ok(unsafe { usp::cache_ref(*slot) })
}

/// Calls Wine's export `idx` for one of our caches whose script the Rust shaper does not cover:
/// `call` gets Wine's function and the slot of the cache's own Wine cache.
///
/// # Safety
/// `F` is the export's signature.
unsafe fn via_wine_cache<F: Copy>(
    idx: Idx,
    sc: &ScriptCache,
    call: impl FnOnce(F, *mut H) -> HRESULT,
) -> Option<HRESULT> {
    let i = idx as usize;
    let f = GDI32.wine_fn(i)?;
    // SAFETY: Wine's export with signature F (caller's contract).
    let f: F = unsafe { core::mem::transmute_copy(&f) };
    let mut inner = sc.wine_cache.load(Ordering::Acquire) as H;
    let before = inner;
    let hr = call(f, &mut inner);
    if inner != before
        && !inner.is_null()
        && let Err(cur) =
            sc.wine_cache
                .compare_exchange(0, inner as usize, Ordering::AcqRel, Ordering::Acquire)
        && cur != inner as usize
    {
        {
            // another thread stored one first: drop the extra reference Wine counted for us
            // SAFETY: a Wine cache we own a reference to.
            unsafe { free_wine_cache(inner) };
        }
    }
    GDI32.fell_back(i);
    Some(hr)
}

/// Runs the Rust side of a shaping or placing call under exhaustion watch (see
/// [`usp::watched`]): a call that ran out of a bound whose result is not Wine's
/// ([`usp::EXHAUSTED_DECLINE`]) is traced and goes to Wine through the cache's own Wine cache
/// (`wine`), with the caller's analysis as it came in and its output buffers (`outs`) cleared.
/// Never wrong glyphs from a cut-short run, also when Wine then fails. A step bound is never
/// declined ([`usp::declines`]): Wine would not finish.
///
/// # Safety
/// `sa` is NULL or the caller's analysis; `psc` as for [`psc_state`]; `outs` as for
/// [`clear_outs`].
unsafe fn guarded(
    idx: Idx,
    hdc: H,
    psc: *mut H,
    sa: *mut SCRIPT_ANALYSIS,
    outs: &[(*mut u8, usize)],
    mut rust: impl FnMut() -> Option<HRESULT>,
    wine: impl FnOnce(&ScriptCache) -> Option<HRESULT>,
) -> Option<HRESULT> {
    // SAFETY: NULL or the caller's analysis.
    let saved = unsafe { sa.as_ref() }.copied();
    let restore = || {
        if let Some(s) = saved {
            // SAFETY: the caller's analysis.
            unsafe { *sa = s };
        }
    };
    let (r, x) = usp::watched(
        || {
            restore();
            rust()
        },
        |_| {},
    );
    if x == 0 {
        return r;
    }
    let i = idx as usize;
    let decline = usp::declines(x) && GDI32.wine_fn(i).is_some();
    if usp::trace_on() {
        let dc = dc_of(hdc);
        usp::trace_exhausted(
            GDI32.exports[i].name,
            x,
            decline,
            saved.map(|a| a.eScript()),
            dc.as_ref().map(|d| d as _),
        );
    }
    if !decline {
        return r;
    }
    // SAFETY: the caller's slot (init made it ours, else the Rust side failed before shaping).
    match unsafe { psc_state(psc) } {
        Psc::Ours(sc) => {
            restore();
            // SAFETY: the caller's output buffers.
            unsafe { clear_outs(outs) };
            wine(sc)
        }
        _ => r,
    }
}

/// Zeroes a declined call's output buffers (NULL or empty ones skipped) before Wine runs, so a
/// Wine call that fails early leaves no partial Rust output behind (cleared rather than
/// snapshotted: the common, non-declined call pays nothing).
///
/// # Safety
/// Each `(p, len)` is NULL, empty, or `len` writable bytes of the caller.
unsafe fn clear_outs(outs: &[(*mut u8, usize)]) {
    for &(p, len) in outs {
        if !p.is_null() && len != 0 {
            // SAFETY: the caller's `len` writable bytes at `p`.
            unsafe { core::ptr::write_bytes(p, 0, len) };
        }
    }
}

/// An output buffer of `n` entries for [`guarded`] to clear on decline (none for a count whose
/// byte size wraps `usize`: [`sl`] declines those arrays before anything is written).
fn out<T>(p: *mut T, n: i32) -> (*mut u8, usize) {
    (
        p.cast(),
        usize::try_from(n)
            .ok()
            .and_then(|n| n.checked_mul(core::mem::size_of::<T>()))
            .unwrap_or(0),
    )
}

/// Wine's ScriptFreeCache on a Wine cache.
///
/// # Safety
/// `c` is a Wine cache the caller holds a reference to.
unsafe fn free_wine_cache(c: H) {
    if let Some(f) = GDI32.wine_fn(Idx::ScriptFreeCache as usize) {
        let mut c = c;
        // SAFETY: Wine's ScriptFreeCache(SCRIPT_CACHE *).
        let f: unsafe extern "system" fn(*mut H) -> HRESULT = unsafe { core::mem::transmute(f) };
        // SAFETY: a slot holding the cache.
        unsafe { f(&mut c) };
    }
}

// ------------------------------------------------------------------ NLS

struct FaceNls;
static NLS: FaceNls = FaceNls;

impl Nls for FaceNls {
    fn ctype1(&self, s: &[u16], out: &mut [u16]) {
        Kernel32Nls::string_type(1, s, out);
    }
    fn ctype2(&self, s: &[u16], out: &mut [u16]) {
        Kernel32Nls::string_type(2, s, out);
    }
    fn convert_default_locale(&self, lcid: u32) -> u32 {
        Kernel32Nls::convert_default_locale(lcid)
    }
    fn is_valid_locale(&self, lcid: u32) -> bool {
        Kernel32Nls::is_valid_locale(lcid)
    }
    fn digit_substitution(&self, lcid: u32) -> Option<u32> {
        Kernel32Nls::digit_substitution(lcid)
    }
    fn latin1(&self) -> Option<&vmmate_text::itemize::Latin1> {
        static L: std::sync::OnceLock<vmmate_text::itemize::Latin1> = std::sync::OnceLock::new();
        if let Some(l) = L.get() {
            return Some(l);
        }
        // a failed query is not cached: this call takes the per-string path, the next retries
        let l = vmmate_text::itemize::Latin1::new(&FaceNls)?;
        Some(L.get_or_init(|| l))
    }
}

// ------------------------------------------------------------------ properties and caches

struct PropTable([*const SCRIPT_PROPERTIES; SCRIPT_COUNT]);
// SAFETY: pointers to immutable statics.
unsafe impl Sync for PropTable {}
static PROPS: PropTable = PropTable({
    let mut t = [core::ptr::null(); SCRIPT_COUNT];
    let mut i = 0;
    while i < SCRIPT_COUNT {
        t[i] = &SCRIPT_INFO[i].props;
        i += 1;
    }
    t
});

pub unsafe fn get_properties(
    props: *mut *const *const SCRIPT_PROPERTIES,
    num: *mut i32,
) -> Option<HRESULT> {
    if props.is_null() && num.is_null() {
        return Some(E_INVALIDARG);
    }
    // SAFETY: the caller's non-NULL out pointers.
    unsafe {
        if !num.is_null() {
            *num = SCRIPT_COUNT as i32;
        }
        if !props.is_null() {
            *props = PROPS.0.as_ptr();
        }
    }
    Some(S_OK)
}

pub unsafe fn free_cache(psc: *mut H) -> Option<HRESULT> {
    // SAFETY: the caller's slot.
    match unsafe { psc_state(psc) } {
        Psc::NoPtr | Psc::Empty => Some(S_OK),
        Psc::Wine => None,
        Psc::Ours(_) => {
            // SAFETY: a slot holding our handle.
            let (hr, wine) = unsafe { usp::free_cache(Some(&mut *psc.cast::<usp::Handle>())) };
            if wine != 0 {
                // SAFETY: the cache's own Wine cache (one reference).
                unsafe { free_wine_cache(wine as H) };
            }
            Some(hr)
        }
    }
}

pub unsafe fn get_font_properties(
    hdc: H,
    psc: *mut H,
    sfp: *mut SCRIPT_FONTPROPERTIES,
) -> Option<HRESULT> {
    if sfp.is_null() {
        return Some(E_INVALIDARG);
    }
    // SAFETY: the caller's slot.
    if matches!(unsafe { psc_state(psc) }, Psc::Wine) {
        return None;
    }
    let dc = dc_of(hdc);
    // SAFETY: slot NULL, empty or ours.
    let sc = match unsafe { init(dc.as_ref(), psc) } {
        Ok(sc) => sc,
        Err(hr) => return Some(hr),
    };
    // SAFETY: the caller's structure.
    unsafe {
        if (*sfp).cBytes != size_of::<SCRIPT_FONTPROPERTIES>() as i32 {
            return Some(E_INVALIDARG);
        }
        *sfp = sc.sfp;
    }
    Some(S_OK)
}

pub unsafe fn cache_get_height(hdc: H, psc: *mut H, height: *mut i32) -> Option<HRESULT> {
    if height.is_null() {
        return Some(E_INVALIDARG);
    }
    // SAFETY: the caller's slot.
    if matches!(unsafe { psc_state(psc) }, Psc::Wine) {
        return None;
    }
    let dc = dc_of(hdc);
    // SAFETY: slot NULL, empty or ours.
    match unsafe { init(dc.as_ref(), psc) } {
        Ok(sc) => {
            // SAFETY: the caller's out pointer.
            unsafe { *height = sc.tm.tmHeight };
            Some(S_OK)
        }
        Err(hr) => Some(hr),
    }
}

pub unsafe fn get_glyph_abc_width(
    hdc: H,
    psc: *mut H,
    glyph: u16,
    abc: *mut ABC,
) -> Option<HRESULT> {
    if abc.is_null() {
        return Some(E_INVALIDARG);
    }
    // SAFETY: the caller's slot.
    if matches!(unsafe { psc_state(psc) }, Psc::Wine) {
        return None;
    }
    let dc = dc_of(hdc);
    // SAFETY: slot NULL, empty or ours.
    match unsafe { init(dc.as_ref(), psc) } {
        // SAFETY: the caller's out pointer.
        Ok(sc) => Some(usp::get_glyph_abc_width(
            dc.as_ref().map(|d| d as _),
            sc,
            glyph,
            unsafe { &mut *abc },
        )),
        Err(hr) => Some(hr),
    }
}

pub unsafe fn get_cmap(
    hdc: H,
    psc: *mut H,
    chars: *const u16,
    n: i32,
    flags: u32,
    glyphs: *mut u16,
) -> Option<HRESULT> {
    // SAFETY: the caller's slot.
    if matches!(unsafe { psc_state(psc) }, Psc::Wine) {
        return None;
    }
    // SAFETY: the caller's buffers of n entries.
    let (chars, out) = unsafe { (sl(chars, n)?, sl_mut(glyphs, n)?) };
    let dc = dc_of(hdc);
    // SAFETY: slot NULL, empty or ours.
    match unsafe { init(dc.as_ref(), psc) } {
        Ok(sc) => Some(usp::get_cmap(
            dc.as_ref().map(|d| d as _),
            sc,
            chars,
            flags,
            out,
        )),
        Err(hr) => Some(hr),
    }
}

// ------------------------------------------------------------------ shape / place / text out

type ShapeOtFn = unsafe extern "system" fn(
    H,
    *mut H,
    *mut SCRIPT_ANALYSIS,
    u32,
    u32,
    *mut i32,
    *mut *mut TEXTRANGE_PROPERTIES,
    i32,
    *const u16,
    i32,
    i32,
    *mut u16,
    *mut SCRIPT_CHARPROP,
    *mut u16,
    *mut SCRIPT_GLYPHPROP,
    *mut i32,
) -> HRESULT;

pub unsafe fn shape(
    hdc: H,
    psc: *mut H,
    chars: *const u16,
    n: i32,
    max_glyphs: i32,
    sa: *mut SCRIPT_ANALYSIS,
    glyphs: *mut u16,
    log_clust: *mut u16,
    sva: *mut SCRIPT_VISATTR,
    n_glyphs: *mut i32,
) -> Option<HRESULT> {
    if sva.is_null() || n_glyphs.is_null() {
        return Some(E_INVALIDARG);
    }
    if n > max_glyphs {
        return Some(E_OUTOFMEMORY);
    }
    if sa.is_null() {
        return None;
    }
    // SAFETY: the caller's analysis.
    let e = unsafe { (*sa).eScript() };
    // SAFETY: the caller's slot.
    let state = unsafe { psc_state(psc) };
    if matches!(state, Psc::Wine) {
        return None;
    }
    type F = unsafe extern "system" fn(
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
    let wine = |sc: &ScriptCache| {
        // SAFETY: ScriptShape's signature; the caller's arguments with the cache swapped.
        unsafe {
            via_wine_cache::<F>(Idx::ScriptShape, sc, |f, inner| {
                f(
                    hdc, inner, chars, n, max_glyphs, sa, glyphs, log_clust, sva, n_glyphs,
                )
            })
        }
    };
    if !usp::script_supported(e) {
        let Psc::Ours(sc) = state else { return None };
        return wine(sc);
    }
    let rust = || {
        // SAFETY: both are plain words, valid all-zero.
        let (cp, gp) = unsafe {
            (
                zeroed::<SCRIPT_CHARPROP>(n.max(0) as usize),
                zeroed::<SCRIPT_GLYPHPROP>(max_glyphs.max(0) as usize),
            )
        };
        let (Some(mut cp), Some(mut gp)) = (cp, gp) else {
            return Some(E_OUTOFMEMORY);
        };
        // SAFETY: our own buffers, the caller's other arguments.
        let hr = unsafe {
            shape_ot_inner(
                hdc,
                psc,
                sa,
                script::info(e).tag,
                0,
                chars,
                n,
                max_glyphs,
                log_clust,
                cp.as_mut_ptr(),
                glyphs,
                gp.as_mut_ptr(),
                n_glyphs,
            )?
        };
        if hr >= 0 {
            // SAFETY: the caller's count and visual attribute array of max_glyphs entries.
            unsafe {
                for (i, g) in gp.iter().take((*n_glyphs).max(0) as usize).enumerate() {
                    *sva.add(i) = g.sva;
                }
            }
        }
        Some(hr)
    };
    let outs = [
        out(glyphs, max_glyphs),
        out(log_clust, n),
        out(sva, max_glyphs),
        out(n_glyphs, 1),
    ];
    // SAFETY: the caller's analysis, slot and output buffers.
    unsafe { guarded(Idx::ScriptShape, hdc, psc, sa, &outs, rust, wine) }
}

pub unsafe fn shape_open_type(
    hdc: H,
    psc: *mut H,
    sa: *mut SCRIPT_ANALYSIS,
    tag_script: u32,
    tag_lang: u32,
    range_chars: *mut i32,
    range_props: *mut *mut TEXTRANGE_PROPERTIES,
    n_ranges: i32,
    chars: *const u16,
    n: i32,
    max_glyphs: i32,
    log_clust: *mut u16,
    char_props: *mut SCRIPT_CHARPROP,
    glyphs: *mut u16,
    glyph_props: *mut SCRIPT_GLYPHPROP,
    n_glyphs: *mut i32,
) -> Option<HRESULT> {
    if glyph_props.is_null() || n_glyphs.is_null() || char_props.is_null() {
        return Some(E_INVALIDARG);
    }
    if n > max_glyphs {
        return Some(E_OUTOFMEMORY);
    }
    // SAFETY: the caller's slot.
    let state = unsafe { psc_state(psc) };
    if matches!(state, Psc::Wine) {
        return None;
    }
    // SAFETY: the caller's analysis (NULL allowed).
    let e = unsafe { sa.as_ref() }.map(SCRIPT_ANALYSIS::eScript);
    let wine = |sc: &ScriptCache| {
        // SAFETY: ScriptShapeOpenType's signature; the caller's arguments with the cache swapped.
        unsafe {
            via_wine_cache::<ShapeOtFn>(Idx::ScriptShapeOpenType, sc, |f, inner| {
                f(
                    hdc,
                    inner,
                    sa,
                    tag_script,
                    tag_lang,
                    range_chars,
                    range_props,
                    n_ranges,
                    chars,
                    n,
                    max_glyphs,
                    log_clust,
                    char_props,
                    glyphs,
                    glyph_props,
                    n_glyphs,
                )
            })
        }
    };
    if let Some(e) = e
        && !usp::script_supported(e)
    {
        let Psc::Ours(sc) = state else { return None };
        return wine(sc);
    }
    let rust = || {
        // SAFETY: the caller's arguments.
        unsafe {
            shape_ot_inner(
                hdc,
                psc,
                sa,
                tag_script,
                tag_lang,
                chars,
                n,
                max_glyphs,
                log_clust,
                char_props,
                glyphs,
                glyph_props,
                n_glyphs,
            )
        }
    };
    let outs = [
        out(glyphs, max_glyphs),
        out(log_clust, n),
        out(char_props, n),
        out(glyph_props, max_glyphs),
        out(n_glyphs, 1),
    ];
    // SAFETY: the caller's analysis, slot and output buffers.
    unsafe { guarded(Idx::ScriptShapeOpenType, hdc, psc, sa, &outs, rust, wine) }
}

/// ScriptShapeOpenType after its first checks (glyph_props/n_glyphs/char_props non-NULL, n <=
/// max_glyphs, the cache NULL or ours, the script supported).
///
/// # Safety
/// The export's contract.
unsafe fn shape_ot_inner(
    hdc: H,
    psc: *mut H,
    sa: *mut SCRIPT_ANALYSIS,
    tag_script: u32,
    tag_lang: u32,
    chars: *const u16,
    n: i32,
    max_glyphs: i32,
    log_clust: *mut u16,
    char_props: *mut SCRIPT_CHARPROP,
    glyphs: *mut u16,
    glyph_props: *mut SCRIPT_GLYPHPROP,
    n_glyphs: *mut i32,
) -> Option<HRESULT> {
    // SAFETY: the caller's count.
    unsafe { *n_glyphs = n };
    let dc = dc_of(hdc);
    // SAFETY: slot NULL, empty or ours.
    let sc = match unsafe { init(dc.as_ref(), psc) } {
        Ok(sc) => sc,
        Err(hr) => return Some(hr),
    };
    if log_clust.is_null() {
        return Some(E_FAIL);
    }
    // SAFETY: the caller's buffers: n chars, clusters and char props; max_glyphs glyphs and props.
    let (chars, lc, cp, g, gp) = unsafe {
        (
            sl(chars, n)?,
            sl_mut(log_clust, n)?,
            sl_mut(char_props, n)?,
            sl_mut(glyphs, max_glyphs)?,
            sl_mut(glyph_props, max_glyphs)?,
        )
    };
    // SAFETY: the caller's analysis or NULL.
    let sa = unsafe { sa.as_mut() };
    // SAFETY: the caller's count.
    let ng = unsafe { &mut *n_glyphs };
    Some(usp::shape_open_type(
        dc.as_ref().map(|d| d as _),
        sc,
        sa,
        tag_script,
        tag_lang,
        chars,
        max_glyphs,
        lc,
        cp,
        g,
        gp,
        ng,
    ))
}

pub unsafe fn place(
    hdc: H,
    psc: *mut H,
    glyphs: *const u16,
    n: i32,
    sva: *const SCRIPT_VISATTR,
    sa: *mut SCRIPT_ANALYSIS,
    adv: *mut i32,
    goffset: *mut GOFFSET,
    abc: *mut ABC,
) -> Option<HRESULT> {
    if sva.is_null() {
        return Some(E_INVALIDARG);
    }
    if goffset.is_null() {
        return Some(E_FAIL);
    }
    if sa.is_null() {
        return None;
    }
    // SAFETY: the caller's analysis.
    let e = unsafe { (*sa).eScript() };
    // SAFETY: the caller's slot.
    let state = unsafe { psc_state(psc) };
    if matches!(state, Psc::Wine) {
        return None;
    }
    type F = unsafe extern "system" fn(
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
    let wine = |sc: &ScriptCache| {
        // SAFETY: ScriptPlace's signature; the caller's arguments with the cache swapped.
        unsafe {
            via_wine_cache::<F>(Idx::ScriptPlace, sc, |f, inner| {
                f(hdc, inner, glyphs, n, sva, sa, adv, goffset, abc)
            })
        }
    };
    if !usp::script_supported(e) {
        let Psc::Ours(sc) = state else { return None };
        return wine(sc);
    }
    // SAFETY: the caller's n visual attributes.
    let gp: Vec<SCRIPT_GLYPHPROP> = unsafe { sl(sva, n)? }
        .iter()
        .map(|&s| SCRIPT_GLYPHPROP {
            sva: s,
            reserved: 0,
        })
        .collect();
    let rust = || {
        // SAFETY: the caller's arguments and our glyph props.
        unsafe {
            place_inner(
                hdc,
                psc,
                sa,
                script::info(e).tag,
                0,
                glyphs,
                gp.as_ptr(),
                n,
                adv,
                goffset,
                abc,
            )
        }
    };
    let outs = [out(adv, n), out(goffset, n), out(abc, 1)];
    // SAFETY: the caller's analysis, slot and output buffers.
    unsafe { guarded(Idx::ScriptPlace, hdc, psc, sa, &outs, rust, wine) }
}

pub unsafe fn place_open_type(
    hdc: H,
    psc: *mut H,
    sa: *mut SCRIPT_ANALYSIS,
    tag_script: u32,
    tag_lang: u32,
    range_chars: *mut i32,
    range_props: *mut *mut TEXTRANGE_PROPERTIES,
    n_ranges: i32,
    chars: *const u16,
    log_clust: *mut u16,
    char_props: *mut SCRIPT_CHARPROP,
    n_chars: i32,
    glyphs: *const u16,
    glyph_props: *const SCRIPT_GLYPHPROP,
    n: i32,
    adv: *mut i32,
    goffset: *mut GOFFSET,
    abc: *mut ABC,
) -> Option<HRESULT> {
    if glyph_props.is_null() {
        return Some(E_INVALIDARG);
    }
    if sa.is_null() {
        return None;
    }
    // SAFETY: the caller's analysis.
    let e = unsafe { (*sa).eScript() };
    // SAFETY: the caller's slot.
    let state = unsafe { psc_state(psc) };
    if matches!(state, Psc::Wine) {
        return None;
    }
    type F = unsafe extern "system" fn(
        H,
        *mut H,
        *mut SCRIPT_ANALYSIS,
        u32,
        u32,
        *mut i32,
        *mut *mut TEXTRANGE_PROPERTIES,
        i32,
        *const u16,
        *mut u16,
        *mut SCRIPT_CHARPROP,
        i32,
        *const u16,
        *const SCRIPT_GLYPHPROP,
        i32,
        *mut i32,
        *mut GOFFSET,
        *mut ABC,
    ) -> HRESULT;
    let wine = |sc: &ScriptCache| {
        // SAFETY: ScriptPlaceOpenType's signature; the caller's arguments with the cache swapped.
        unsafe {
            via_wine_cache::<F>(Idx::ScriptPlaceOpenType, sc, |f, inner| {
                f(
                    hdc,
                    inner,
                    sa,
                    tag_script,
                    tag_lang,
                    range_chars,
                    range_props,
                    n_ranges,
                    chars,
                    log_clust,
                    char_props,
                    n_chars,
                    glyphs,
                    glyph_props,
                    n,
                    adv,
                    goffset,
                    abc,
                )
            })
        }
    };
    if !usp::script_supported(e) {
        let Psc::Ours(sc) = state else { return None };
        return wine(sc);
    }
    let rust = || {
        // SAFETY: the caller's arguments.
        unsafe {
            place_inner(
                hdc,
                psc,
                sa,
                tag_script,
                tag_lang,
                glyphs,
                glyph_props,
                n,
                adv,
                goffset,
                abc,
            )
        }
    };
    let outs = [out(adv, n), out(goffset, n), out(abc, 1)];
    // SAFETY: the caller's analysis, slot and output buffers.
    unsafe { guarded(Idx::ScriptPlaceOpenType, hdc, psc, sa, &outs, rust, wine) }
}

/// ScriptPlaceOpenType after the glyph-props check (cache NULL or ours, script supported).
///
/// # Safety
/// The export's contract.
unsafe fn place_inner(
    hdc: H,
    psc: *mut H,
    sa: *mut SCRIPT_ANALYSIS,
    tag_script: u32,
    tag_lang: u32,
    glyphs: *const u16,
    glyph_props: *const SCRIPT_GLYPHPROP,
    n: i32,
    adv: *mut i32,
    goffset: *mut GOFFSET,
    abc: *mut ABC,
) -> Option<HRESULT> {
    let dc = dc_of(hdc);
    // SAFETY: slot NULL, empty or ours.
    let sc = match unsafe { init(dc.as_ref(), psc) } {
        Ok(sc) => sc,
        Err(hr) => return Some(hr),
    };
    if goffset.is_null() {
        return Some(E_FAIL);
    }
    // SAFETY: the caller's arrays of n entries (advances optional, ABC optional).
    unsafe {
        let g = sl(glyphs, n)?;
        let gp = sl(glyph_props, n)?;
        let go = sl_mut(goffset, n)?;
        let adv = if adv.is_null() {
            None
        } else {
            Some(sl_mut(adv, n)?)
        };
        Some(usp::place_open_type(
            dc.as_ref().map(|d| d as _),
            sc,
            &*sa,
            tag_script,
            tag_lang,
            g,
            gp,
            adv,
            go,
            abc.as_mut(),
        ))
    }
}

pub unsafe fn text_out(
    hdc: H,
    psc: *mut H,
    x: i32,
    y: i32,
    options: u32,
    rect: *const RECT,
    sa: *const SCRIPT_ANALYSIS,
    _reserved: *const u16,
    _ireserved: i32,
    glyphs: *const u16,
    n: i32,
    adv: *const i32,
    _justify: *const i32,
    goffset: *const GOFFSET,
) -> Option<HRESULT> {
    if hdc.is_null() || psc.is_null() || adv.is_null() || sa.is_null() || glyphs.is_null() {
        return Some(E_INVALIDARG);
    }
    // SAFETY: the caller's slot.
    if matches!(unsafe { psc_state(psc) }, Psc::Wine) {
        return None;
    }
    let dc = dc_of(hdc)?;
    // SAFETY: slot empty or ours.
    let sc = match unsafe { init(Some(&dc), psc) } {
        Ok(sc) => sc,
        Err(hr) => return Some(hr),
    };
    // SAFETY: the caller's arrays of n entries.
    unsafe {
        let g = sl(glyphs, n)?;
        let a = sl(adv, n)?;
        let go = if goffset.is_null() {
            None
        } else {
            Some(sl(goffset, n)?)
        };
        Some(usp::text_out(
            &dc,
            Some(sc),
            x,
            y,
            options,
            rect.as_ref(),
            &*sa,
            g,
            a,
            go,
        ))
    }
}

// ------------------------------------------------------------------ caret, widths

pub unsafe fn cp_to_x(
    cp: i32,
    trailing: i32,
    n_chars: i32,
    n_glyphs: i32,
    log_clust: *const u16,
    sva: *const SCRIPT_VISATTR,
    adv: *const i32,
    sa: *const SCRIPT_ANALYSIS,
    x: *mut i32,
) -> Option<HRESULT> {
    if sa.is_null() || x.is_null() || n_chars <= 0 {
        return None;
    }
    // SAFETY: the caller's arrays (clusters n_chars, glyph arrays n_glyphs).
    unsafe {
        let lc = sl(log_clust, n_chars)?;
        let sv = sl(sva, n_glyphs)?;
        let a = sl(adv, n_glyphs)?;
        // Wine sums advances up to the first cluster's glyph on RTL runs and reads glyph arrays by
        // cluster values: out-of-range values go to Wine
        if lc.iter().any(|&c| i32::from(c) >= n_glyphs) {
            return None;
        }
        *x = usp::cp_to_x(cp, trailing != 0, n_chars, n_glyphs, lc, sv, a, &*sa);
    }
    Some(S_OK)
}

pub unsafe fn x_to_cp(
    x: i32,
    n_chars: i32,
    n_glyphs: i32,
    log_clust: *const u16,
    sva: *const SCRIPT_VISATTR,
    adv: *const i32,
    sa: *const SCRIPT_ANALYSIS,
    cp: *mut i32,
    trailing: *mut i32,
) -> Option<HRESULT> {
    if sa.is_null() || cp.is_null() || trailing.is_null() || n_chars <= 0 {
        return None;
    }
    // SAFETY: the caller's arrays.
    unsafe {
        let lc = sl(log_clust, n_chars)?;
        let sv = sl(sva, n_glyphs)?;
        let a = sl(adv, n_glyphs)?;
        if lc.iter().any(|&c| i32::from(c) >= n_glyphs) {
            return None;
        }
        let (c, t) = usp::x_to_cp(x, n_chars, n_glyphs, lc, sv, a, &*sa);
        *cp = c;
        *trailing = t;
    }
    Some(S_OK)
}

pub unsafe fn get_logical_widths(
    sa: *const SCRIPT_ANALYSIS,
    n_chars: i32,
    n_glyphs: i32,
    adv: *const i32,
    log_clust: *const u16,
    sva: *const SCRIPT_VISATTR,
    widths: *mut i32,
) -> Option<HRESULT> {
    if sa.is_null() || n_chars <= 0 {
        return None;
    }
    // SAFETY: the caller's arrays.
    unsafe {
        let lc = sl(log_clust, n_chars)?;
        let sv = sl(sva, n_glyphs)?;
        let a = sl(adv, n_glyphs)?;
        let w = sl_mut(widths, n_chars)?;
        if lc.iter().any(|&c| i32::from(c) >= n_glyphs) {
            return None;
        }
        usp::get_logical_widths(&*sa, n_glyphs, a, lc, sv, w);
    }
    Some(S_OK)
}

pub unsafe fn apply_logical_width(
    _dx: *const i32,
    n_chars: i32,
    _n_glyphs: i32,
    _log_clust: *const u16,
    _sva: *const SCRIPT_VISATTR,
    adv: *const i32,
    _sa: *const SCRIPT_ANALYSIS,
    _abc: *mut ABC,
    justify: *mut i32,
) -> Option<HRESULT> {
    // Wine: justify[i] = advance[i] for i < num_chars
    // SAFETY: the caller's arrays of n_chars entries.
    unsafe {
        let a = sl(adv, n_chars)?;
        sl_mut(justify, n_chars)?.copy_from_slice(a);
    }
    Some(S_OK)
}

pub unsafe fn justify(
    _sva: *const SCRIPT_VISATTR,
    adv: *const i32,
    n: i32,
    _dx: i32,
    _min_kashida: i32,
    justify: *mut i32,
) -> Option<HRESULT> {
    // SAFETY: the caller's arrays of n entries.
    unsafe {
        let a = sl(adv, n)?;
        sl_mut(justify, n)?.copy_from_slice(a);
    }
    Some(S_OK)
}

// ------------------------------------------------------------------ itemize, break, layout

pub unsafe fn itemize(
    chars: *const u16,
    n: i32,
    max_items: i32,
    control: *const SCRIPT_CONTROL,
    state: *const SCRIPT_STATE,
    items: *mut SCRIPT_ITEM,
    n_items: *mut i32,
) -> Option<HRESULT> {
    // SAFETY: the caller's arguments.
    unsafe {
        itemize_open_type(
            chars,
            n,
            max_items,
            control,
            state,
            items,
            core::ptr::null_mut(),
            n_items,
        )
    }
}

pub unsafe fn itemize_open_type(
    chars: *const u16,
    n: i32,
    max_items: i32,
    control: *const SCRIPT_CONTROL,
    state: *const SCRIPT_STATE,
    items: *mut SCRIPT_ITEM,
    tags: *mut u32,
    n_items: *mut i32,
) -> Option<HRESULT> {
    if chars.is_null() || n <= 0 || items.is_null() || max_items < 2 {
        return Some(E_INVALIDARG);
    }
    // SAFETY: the caller's arrays: n chars, max_items items (+ tags), and the count.
    unsafe {
        let c = sl(chars, n)?;
        let it = sl_mut(items, max_items)?;
        let tg = if tags.is_null() {
            None
        } else {
            Some(sl_mut(tags, max_items)?)
        };
        let mut cnt = 0;
        let hr = itemize::itemize(
            &NLS,
            c,
            max_items,
            control.as_ref(),
            state.as_ref(),
            it,
            tg,
            &mut cnt,
        );
        if !n_items.is_null() {
            *n_items = cnt;
        }
        Some(hr)
    }
}

pub unsafe fn is_complex(chars: *const u16, n: i32, flags: u32) -> Option<HRESULT> {
    if chars.is_null() || n < 0 {
        return Some(E_INVALIDARG);
    }
    // SAFETY: the caller's n characters.
    Some(itemize::is_complex(&NLS, unsafe { sl(chars, n)? }, flags))
}

pub unsafe fn layout(
    runs: i32,
    levels: *const u8,
    vis_to_log: *mut i32,
    log_to_vis: *mut i32,
) -> Option<HRESULT> {
    if levels.is_null() || (vis_to_log.is_null() && log_to_vis.is_null()) {
        return Some(E_INVALIDARG);
    }
    // SAFETY: the caller's arrays of `runs` entries.
    unsafe {
        let l = sl(levels, runs)?;
        let v = if vis_to_log.is_null() {
            None
        } else {
            Some(sl_mut(vis_to_log, runs)?)
        };
        let lv = if log_to_vis.is_null() {
            None
        } else {
            Some(sl_mut(log_to_vis, runs)?)
        };
        Some(itemize::layout(l, v, lv))
    }
}

pub unsafe fn brk(
    chars: *const u16,
    n: i32,
    sa: *const SCRIPT_ANALYSIS,
    la: *mut SCRIPT_LOGATTR,
) -> Option<HRESULT> {
    if n < 0 || la.is_null() {
        return Some(E_INVALIDARG);
    }
    if n == 0 {
        return Some(E_FAIL);
    }
    if sa.is_null() {
        return None;
    }
    // SAFETY: the caller's arrays of n entries.
    unsafe {
        Some(vmmate_text::brk::script_break(
            sl(chars, n)?,
            &*sa,
            sl_mut(la, n)?,
        ))
    }
}

// ------------------------------------------------------------------ script string analysis

pub unsafe fn string_analyse(
    hdc: H,
    string: *const c_void,
    n: i32,
    _n_glyphs: i32,
    charset: i32,
    flags: u32,
    _req_width: i32,
    control: *mut SCRIPT_CONTROL,
    state: *mut SCRIPT_STATE,
    _dx: *const i32,
    tabdef: *mut SCRIPT_TABDEF,
    _in_class: *const u8,
    pssa: *mut H,
) -> Option<HRESULT> {
    if charset != -1 {
        return Some(E_INVALIDARG);
    }
    if n < 1 || string.is_null() {
        return Some(E_INVALIDARG);
    }
    if flags & usp::SSA_GLYPHS != 0 && hdc.is_null() {
        return Some(E_PENDING);
    }
    if pssa.is_null() {
        return None;
    }
    let pw;
    let s = if flags & usp::SSA_PASSWORD != 0 {
        // SAFETY: the caller's string (non-NULL, n >= 1).
        let Some(v) = filled(n as usize, unsafe { *string.cast::<u16>() }) else {
            return Some(E_OUTOFMEMORY);
        };
        pw = v;
        &pw[..]
    } else {
        // SAFETY: the caller's n UTF-16 characters.
        unsafe { sl(string.cast::<u16>(), n)? }
    };
    // SAFETY: the caller's optional structures.
    let (ctl, st) = unsafe {
        (
            control.as_ref().copied().unwrap_or_default(),
            state.as_ref().copied().unwrap_or_default(),
        )
    };
    // (items with the terminator, item count, plain: see itemize::itemize_ex)
    let itemized = || -> Result<(Vec<SCRIPT_ITEM>, i32, bool), Option<HRESULT>> {
        let num = n.checked_add(1).ok_or(None)?;
        let mut items = filled(num as usize, SCRIPT_ITEM::default()).ok_or(Some(E_OUTOFMEMORY))?;
        let mut cnt = 0;
        let mut plain = false;
        let hr = itemize::itemize_ex(
            &NLS,
            s,
            num,
            Some(&ctl),
            Some(&st),
            &mut items,
            None,
            &mut cnt,
            &mut plain,
        );
        if hr < 0 {
            return Err(Some(hr));
        }
        items.truncate(cnt as usize + 1);
        if !usp::analysis_supported(&items[..cnt as usize]) {
            return Err(None);
        }
        Ok((items, cnt, plain))
    };
    // cache off: main's order, itemize before the tab stops and the DC are read
    let mode = usp::cache::mode();
    let early = if mode == usp::cache::Mode::Off {
        match itemized() {
            Ok(r) => Some(r),
            Err(e) => return e,
        }
    } else {
        None
    };
    let tab = if tabdef.is_null() {
        None
    } else {
        // SAFETY: the caller's tab definition and its stops.
        unsafe {
            let t = &*tabdef;
            Some(usp::TabDef {
                scale: t.iScale,
                stops: sl(t.pTabStops, t.cTabStops)?.to_vec(),
                origin: t.iTabOrigin,
            })
        }
    };
    let dc = dc_of(hdc);
    if flags & usp::SSA_GLYPHS != 0 && dc.is_none() {
        return None;
    }
    let args = usp::AnalyseArgs {
        hdc: hdc as usize,
        chars: s,
        flags,
        control: Some(ctl),
        state: Some(st),
        tabdef: tab,
    };
    // the shaping cache (VMMATE_TEXT_CACHE): a hit skips itemize, shape and place
    let mut look = usp::cache::begin(dc.as_ref().map(|d| d as _), &args);
    if mode == usp::cache::Mode::On
        && let Some(a) = look.as_mut().and_then(|l| l.hit(hdc as usize))
    {
        // SAFETY: the caller's out pointer.
        unsafe { *pssa = Box::into_raw(a).cast() };
        return Some(S_OK);
    }
    // an edited long line: itemize only around the change when the line was plain,
    // then re-analyse only the change (usp::incr)
    let prior = match (look.as_ref(), dc.as_ref()) {
        (Some(l), Some(_)) => l.prior(&args),
        _ => None,
    };
    let quick = prior.as_ref().and_then(|pr| pr.itemize(&NLS, &args));
    let (items, cnt, plain) = match quick {
        Some((it, c)) if mode == usp::cache::Mode::On => {
            if !usp::analysis_supported(&it[..c as usize]) {
                return None;
            }
            (it, c, true)
        }
        quick => {
            let full = match early.map_or_else(itemized, Ok) {
                Ok(r) => r,
                Err(e) => return e,
            };
            // verify mode: the incremental itemize must be the full one
            if let Some((it, c)) = quick
                && (c != full.1 || it != full.0 || !full.2)
            {
                usp::cache::MISMATCHES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                usp::trace_cache_mismatch(s.len(), flags, dc.as_ref().map(|d| d as _));
            }
            full
        }
    };
    let mut spliced = None;
    if let (Some(l), Some(d), Some(pr)) = (look.as_ref(), dc.as_ref(), prior.as_ref()) {
        spliced = l.incremental_from(pr, d, &args, &items, cnt);
        if mode == usp::cache::Mode::On
            && let Some(a) = spliced.take()
        {
            l.remember_items(&args, &a, &items, plain);
            // SAFETY: the caller's out pointer.
            unsafe { *pssa = Box::into_raw(a).cast() };
            return Some(S_OK);
        }
    }
    let (res, x) = usp::watched(
        || usp::string_analyse(dc.as_ref().map(|d| d as _), &NLS, &args, items.clone(), cnt),
        |r| {
            if let Ok(a) = r {
                free_analysis(a);
            }
        },
    );
    // verify mode: the incremental analysis must be the full one (and the full run clean)
    if let Some(c) = spliced.take() {
        if x != 0 || !res.as_ref().is_ok_and(|a| usp::cache::same_analysis(&c, a)) {
            usp::cache::MISMATCHES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
            usp::trace_cache_mismatch(s.len(), flags, dc.as_ref().map(|d| d as _));
        }
        free_analysis(c);
    }
    if x != 0 {
        let decline =
            usp::declines(x) && GDI32.wine_fn(Idx::ScriptStringAnalyse as usize).is_some();
        if usp::trace_on() {
            let script = items[..cnt as usize]
                .iter()
                .map(|i| i.a.eScript())
                .find(|&e| e != 0);
            usp::trace_exhausted(
                "ScriptStringAnalyse",
                x,
                decline,
                script,
                dc.as_ref().map(|d| d as _),
            );
        }
        if decline {
            if let Ok(a) = res {
                free_analysis(a);
            }
            return None;
        }
    }
    match res {
        Ok(a) => {
            if let Some(l) = look.as_mut() {
                if mode == usp::cache::Mode::Verify
                    && let Some(c) = l.hit(hdc as usize)
                {
                    if !usp::cache::same_analysis(&c, &a) {
                        usp::cache::MISMATCHES.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                        usp::trace_cache_mismatch(s.len(), flags, dc.as_ref().map(|d| d as _));
                    }
                    free_analysis(c);
                } else if x == 0 {
                    // only a clean analysis: an exhausted one may have been served bounded
                    l.store(&a);
                }
                if x == 0 {
                    l.remember_items(&args, &a, &items, plain);
                }
            }
            // SAFETY: the caller's out pointer.
            unsafe { *pssa = Box::into_raw(a).cast() };
            Some(S_OK)
        }
        Err(hr) => Some(hr),
    }
}

/// One of our analyses, or None (NULL or Wine's: the call goes to Wine).
///
/// # Safety
/// `ssa` is NULL or a string analysis (ours or Wine's).
unsafe fn ours<'a>(ssa: H) -> Option<&'a mut StringAnalysis> {
    // SAFETY: an analysis pointer (8 readable bytes) or NULL.
    if unsafe { usp::is_our_ssa(ssa) } {
        // SAFETY: a live analysis of ours.
        Some(unsafe { &mut *ssa.cast::<StringAnalysis>() })
    } else {
        None
    }
}

pub unsafe fn string_free(pssa: *mut H) -> Option<HRESULT> {
    // SAFETY: the caller's slot.
    if pssa.is_null() || unsafe { (*pssa).is_null() } {
        return Some(E_INVALIDARG);
    }
    // SAFETY: the slot's analysis.
    let p = unsafe { *pssa };
    // SAFETY: an analysis pointer.
    unsafe { ours(p) }?;
    // SAFETY: ours, made by Box::into_raw.
    Some(free_analysis(unsafe {
        Box::from_raw(p.cast::<StringAnalysis>())
    }))
}

/// Frees one of our analyses with the fonts it made (ScriptStringFree's work).
fn free_analysis(a: Box<StringAnalysis>) -> HRESULT {
    let hdc = a.hdc as H;
    let del = |h: usize| {
        if let Some(dc) = dc_of(hdc) {
            vmmate_text::usp::TextDc::delete_object(&dc, h);
        } else if let Some(g) = gdi::gdi() {
            let dc = GdiDc {
                hdc: core::ptr::null_mut(),
                g,
            };
            vmmate_text::usp::TextDc::delete_object(&dc, h);
        }
    };
    a.free(&del)
}

pub unsafe fn string_out(
    ssa: H,
    x: i32,
    y: i32,
    options: u32,
    rect: *const RECT,
    min_sel: i32,
    max_sel: i32,
    disabled: i32,
) -> Option<HRESULT> {
    if ssa.is_null() {
        return Some(E_INVALIDARG);
    }
    // SAFETY: an analysis pointer.
    let a = unsafe { ours(ssa) }?;
    if a.ssa_flags & usp::SSA_GLYPHS == 0 {
        return Some(E_INVALIDARG);
    }
    let dc = dc_of(a.hdc as H)?;
    // SAFETY: the caller's rectangle or NULL.
    Some(a.out(
        &dc,
        x,
        y,
        options,
        unsafe { rect.as_ref() },
        min_sel,
        max_sel,
        disabled != 0,
    ))
}

pub unsafe fn string_cp_to_x(ssa: H, cp: i32, trailing: i32, x: *mut i32) -> Option<HRESULT> {
    if ssa.is_null() || x.is_null() {
        return Some(S_FALSE);
    }
    // SAFETY: an analysis pointer.
    let a = unsafe { ours(ssa) }?;
    match a.cp_to_x(cp, trailing != 0) {
        Ok(v) => {
            // SAFETY: the caller's out pointer.
            unsafe { *x = v };
            Some(S_OK)
        }
        Err(hr) => Some(hr),
    }
}

pub unsafe fn string_x_to_cp(ssa: H, x: i32, cp: *mut i32, trailing: *mut i32) -> Option<HRESULT> {
    if ssa.is_null() || cp.is_null() || trailing.is_null() {
        return Some(S_FALSE);
    }
    // SAFETY: an analysis pointer.
    let a = unsafe { ours(ssa) }?;
    match a.x_to_cp(x) {
        Ok((c, t)) => {
            // SAFETY: the caller's out pointers.
            unsafe {
                *cp = c;
                *trailing = t;
            }
            Some(S_OK)
        }
        Err(hr) => Some(hr),
    }
}

pub unsafe fn string_logical_widths(ssa: H, dx: *mut i32) -> Option<HRESULT> {
    if ssa.is_null() {
        return Some(S_FALSE);
    }
    // SAFETY: an analysis pointer.
    let a = unsafe { ours(ssa) }?;
    if a.ssa_flags & usp::SSA_GLYPHS == 0 {
        return Some(S_FALSE);
    }
    if dx.is_null() {
        return None;
    }
    let n = a.clip_len;
    // SAFETY: the caller's array of one width per character.
    Some(a.logical_widths(unsafe { sl_mut(dx, n)? }))
}

pub unsafe fn string_validate(ssa: H) -> Option<HRESULT> {
    if ssa.is_null() {
        return Some(E_INVALIDARG);
    }
    // SAFETY: an analysis pointer.
    Some(unsafe { ours(ssa) }?.validate())
}

pub unsafe fn string_p_size(ssa: H) -> Option<*const SIZE> {
    if ssa.is_null() {
        return Some(core::ptr::null());
    }
    // SAFETY: an analysis pointer.
    let a = unsafe { ours(ssa) }?;
    Some(a.size().map_or(core::ptr::null(), |s| s as *const SIZE))
}

pub unsafe fn string_p_log_attr(ssa: H) -> Option<*const SCRIPT_LOGATTR> {
    if ssa.is_null() {
        return Some(core::ptr::null());
    }
    // SAFETY: an analysis pointer.
    let a = unsafe { ours(ssa) }?;
    Some(
        a.log_attrs()
            .map_or(core::ptr::null(), <[SCRIPT_LOGATTR]>::as_ptr),
    )
}

pub unsafe fn string_pc_out_chars(ssa: H) -> Option<*const i32> {
    if ssa.is_null() {
        return Some(core::ptr::null());
    }
    // SAFETY: an analysis pointer.
    let a = unsafe { ours(ssa) }?;
    Some(&a.clip_len)
}

pub unsafe fn string_get_order(ssa: H, order: *mut u32) -> Option<HRESULT> {
    if ssa.is_null() {
        return Some(S_FALSE);
    }
    // SAFETY: an analysis pointer.
    let a = unsafe { ours(ssa) }?;
    if a.ssa_flags & usp::SSA_GLYPHS == 0 {
        return Some(S_FALSE);
    }
    if order.is_null() {
        return None;
    }
    let total: i32 = a.glyphs.iter().map(|g| g.n_glyphs.max(0)).sum();
    // SAFETY: the caller's array of one entry per glyph.
    Some(a.order(unsafe { sl_mut(order, total)? }))
}
