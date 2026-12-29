//! The presenter's IOSurfaces: a window's pixels as a surface the window server composites
//! directly (a layer's `contents`), so a refresh is one `pread` of the changed rows from the
//! frame file into the surface. No RGB conversion, no NSImage, no copy into a view's backing
//! store, no texture upload.
//!
//! Its own few IOSurface calls (not vmmate-metal): the presenter links no Metal.

use std::ffi::c_void;

type CfTypeRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFNumberCreate(alloc: CfTypeRef, ty: isize, value: *const c_void) -> CfTypeRef;
    fn CFDictionaryCreate(
        alloc: CfTypeRef,
        keys: *const CfTypeRef,
        values: *const CfTypeRef,
        n: isize,
        key_cb: *const c_void,
        value_cb: *const c_void,
    ) -> CfTypeRef;
    fn CFRelease(cf: CfTypeRef);
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    static kIOSurfaceWidth: CfTypeRef;
    static kIOSurfaceHeight: CfTypeRef;
    static kIOSurfaceBytesPerElement: CfTypeRef;
    static kIOSurfacePixelFormat: CfTypeRef;
    fn IOSurfaceCreate(props: CfTypeRef) -> *mut c_void;
    fn IOSurfaceLock(s: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(s: *mut c_void, options: u32, seed: *mut u32) -> i32;
    fn IOSurfaceGetBaseAddress(s: *mut c_void) -> *mut c_void;
    fn IOSurfaceGetBytesPerRow(s: *mut c_void) -> usize;
    fn IOSurfaceGetHeight(s: *mut c_void) -> usize;
    fn IOSurfaceGetWidth(s: *mut c_void) -> usize;
    fn IOSurfaceIsInUse(s: *mut c_void) -> u8;
}

/// kCFNumberSInt32Type.
const CF_SINT32: isize = 3;
/// 'BGRA': the frame files' BGRX layout, byte for byte.
const FOURCC_BGRA: i32 = 0x4247_5241;

/// An owned BGRA IOSurface (released on drop; a layer showing it keeps its own reference).
pub struct Surface {
    raw: *mut c_void,
    bytes: usize,
}

/// Bytes of every live surface (the presenter's budget, `app.rs`).
static LIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Bytes of every live surface of this process.
pub fn live_bytes() -> usize {
    LIVE.load(std::sync::atomic::Ordering::Relaxed)
}

impl Surface {
    /// A `width` x `height` BGRA surface, or None.
    pub fn new(width: u32, height: u32) -> Option<Surface> {
        if width == 0 || height == 0 || width > 16384 || height > 16384 {
            return None;
        }
        let vals = [width as i32, height as i32, 4, FOURCC_BGRA];
        // SAFETY: CF objects are created and released here; the keys are the framework's
        // own CFStrings; every pointer passed is valid for the call.
        unsafe {
            let keys = [
                kIOSurfaceWidth,
                kIOSurfaceHeight,
                kIOSurfaceBytesPerElement,
                kIOSurfacePixelFormat,
            ];
            let nums = vals
                .map(|v| CFNumberCreate(std::ptr::null(), CF_SINT32, (&v as *const i32).cast()));
            let dict = if nums.iter().any(|n| n.is_null()) {
                std::ptr::null()
            } else {
                CFDictionaryCreate(
                    std::ptr::null(),
                    keys.as_ptr(),
                    nums.as_ptr(),
                    keys.len() as isize,
                    &kCFTypeDictionaryKeyCallBacks,
                    &kCFTypeDictionaryValueCallBacks,
                )
            };
            nums.iter()
                .filter(|n| !n.is_null())
                .for_each(|n| CFRelease(*n));
            if dict.is_null() {
                return None;
            }
            let raw = IOSurfaceCreate(dict);
            CFRelease(dict);
            if raw.is_null() {
                return None;
            }
            let bytes = width as usize * height as usize * 4;
            LIVE.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
            Some(Surface { raw, bytes })
        }
    }

    /// The IOSurfaceRef (toll-free bridged to an `IOSurface` object: a layer's contents).
    pub fn raw(&self) -> *mut c_void {
        self.raw
    }

    /// The window server (or anyone) still uses it: a layer showed it and its compositing
    /// may not be done. Writing it then could tear.
    pub fn in_use(&self) -> bool {
        // SAFETY: a live surface.
        unsafe { IOSurfaceIsInUse(self.raw) != 0 }
    }

    /// Write the pixels on the CPU: `f` gets the surface's memory (rows `bytes per row`
    /// apart) while it is locked. False if the lock failed.
    pub fn write<R>(&self, f: impl FnOnce(&mut [u8], usize) -> R) -> Option<R> {
        // SAFETY: a live surface, locked for CPU access around the write; its memory is
        // bytes-per-row x height bytes from its base address while locked.
        unsafe {
            if IOSurfaceLock(self.raw, 0, std::ptr::null_mut()) != 0 {
                return None;
            }
            let base = IOSurfaceGetBaseAddress(self.raw).cast::<u8>();
            let row = IOSurfaceGetBytesPerRow(self.raw);
            let rows = IOSurfaceGetHeight(self.raw);
            let r =
                (!base.is_null()).then(|| f(std::slice::from_raw_parts_mut(base, row * rows), row));
            IOSurfaceUnlock(self.raw, 0, std::ptr::null_mut());
            r
        }
    }
}

impl Surface {
    /// A copy of the pixels (width, height, bytes per row, rows): the test hook's read-back
    /// of what a layer shows.
    pub fn read(&self) -> Option<(u32, u32, usize, Vec<u8>)> {
        // SAFETY: a live surface, locked read-only around the copy; its memory is
        // bytes-per-row x height bytes from its base address while locked.
        unsafe {
            if IOSurfaceLock(self.raw, 1, std::ptr::null_mut()) != 0 {
                return None;
            }
            let base = IOSurfaceGetBaseAddress(self.raw).cast::<u8>();
            let row = IOSurfaceGetBytesPerRow(self.raw);
            let rows = IOSurfaceGetHeight(self.raw);
            let w = IOSurfaceGetWidth(self.raw);
            let r = (!base.is_null()).then(|| {
                (
                    w as u32,
                    rows as u32,
                    row,
                    std::slice::from_raw_parts(base, row * rows).to_vec(),
                )
            });
            IOSurfaceUnlock(self.raw, 1, std::ptr::null_mut());
            r
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        LIVE.fetch_sub(self.bytes, std::sync::atomic::Ordering::Relaxed);
        // SAFETY: we own one reference.
        unsafe { CFRelease(self.raw) };
    }
}

/// Make every pixel of `rect` (l, t, r, b) in BGRX rows `stride` bytes apart opaque: the
/// frames' fourth byte is undefined (GDI leaves it 0), the window server reads it as alpha.
pub fn opaque(px: &mut [u8], stride: usize, rect: [usize; 4]) {
    let [l, t, r, b] = rect;
    for y in t..b {
        let Some(row) = px.get_mut(y * stride + l * 4..y * stride + r * 4) else {
            return;
        };
        for p in row.as_chunks_mut::<4>().0 {
            p[3] = 0xff;
        }
    }
}

/// Side of the corner squares in [`opaque_inside`] where premultiplied alpha is kept for
/// rounded corners.
const CORNER: usize = 48;
/// Smallest window side considered for a self-drawn shadow.
const MIN_SHADOW_SIDE: usize = 48;
/// Widest shadow margin accepted on any side (pixels).
const MAX_SHADOW_MARGIN: usize = 160;
/// Largest alpha accepted on the outermost ring of a shadow window.
const OUTER_ALPHA_MAX: u8 = 8;

fn premul(p: [u8; 4]) -> bool {
    p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]
}

fn pixel(px: &[u8], stride: usize, x: usize, y: usize) -> Option<[u8; 4]> {
    let off = y.checked_mul(stride)?.checked_add(x.checked_mul(4)?)?;
    px.get(off..off.checked_add(4)?)?.try_into().ok()
}

/// Walk inwards from one edge along the middle row or column until the first `alpha == 255`
/// pixel; returns its distance from the edge if it is in `1..=MAX_SHADOW_MARGIN`, strictly
/// before a third of `side`, non-decreasing in alpha, and crosses at least 3 distinct values
/// strictly between 0 and 255.
fn shadow_margin(side: usize, at: impl Fn(usize) -> Option<[u8; 4]>) -> Option<usize> {
    let max_d = MAX_SHADOW_MARGIN.min((side / 3).saturating_sub(1));
    let mut prev = 0u8;
    let mut distinct = 0usize;
    for d in 0..=max_d {
        let a = at(d)?[3];
        if a == 255 {
            return (d >= 1 && distinct >= 3).then_some(d);
        }
        if a < prev {
            return None;
        }
        if a > prev {
            distinct += 1;
            prev = a;
        }
    }
    None
}

fn rect_premul(px: &[u8], stride: usize, rect: [usize; 4]) -> bool {
    let [l, t, r, b] = rect;
    let (Some(lb), Some(rb)) = (l.checked_mul(4), r.checked_mul(4)) else {
        return false;
    };
    if lb > rb {
        return false;
    }
    for y in t..b {
        let Some(off) = y.checked_mul(stride) else {
            return false;
        };
        let (Some(start), Some(end)) = (off.checked_add(lb), off.checked_add(rb)) else {
            return false;
        };
        let Some(row) = px.get(start..end) else {
            return false;
        };
        if !row.as_chunks::<4>().0.iter().all(|&p| premul(p)) {
            return false;
        }
    }
    true
}

/// Whether a layered window's picture is shown with its own alpha: every pixel is premultiplied
/// and not all are opaque. Such a window has no solid part (an empty box). GDI drawing leaves
/// colour over alpha 0 and fails this; plain black drawn that way looks like an empty picture,
/// which only passes with `empty_ok` (a popup fading in or out).
pub fn own_alpha(px: &[u8], stride: usize, (w, h): (usize, usize), empty_ok: bool) -> bool {
    if w == 0 || h == 0 || !rect_premul(px, stride, [0, 0, w, h]) {
        return false;
    }
    let any = |f: fn(u8) -> bool| {
        px.chunks(stride)
            .take(h)
            .any(|row| row.as_chunks::<4>().0.iter().take(w).any(|p| f(p[3])))
    };
    any(|a| a != 0xff) && (empty_ok || any(|a| a != 0))
}

/// The solid part `(l, t, r, b)` of a window that draws its own premultiplied transparent
/// shadow in BGRA rows `stride` bytes apart, or `None` when the pixels do not prove one.
pub fn shadow_box(px: &[u8], stride: usize, size: (usize, usize)) -> Option<[usize; 4]> {
    let (w, h) = size;
    if w < MIN_SHADOW_SIDE || h < MIN_SHADOW_SIDE {
        return None;
    }
    let row_bytes = w.checked_mul(4)?;
    if stride < row_bytes {
        return None;
    }
    let need = (h - 1).checked_mul(stride)?.checked_add(row_bytes)?;
    if px.len() < need {
        return None;
    }
    // Check first, cheapest: every pixel of the outermost ring has alpha <= 8 and is premultiplied.
    let ring_ok = |p: [u8; 4]| p[3] <= OUTER_ALPHA_MAX && premul(p);
    for y in [0, h - 1] {
        let start = y.checked_mul(stride)?;
        let end = start.checked_add(row_bytes)?;
        if !px
            .get(start..end)?
            .as_chunks::<4>()
            .0
            .iter()
            .all(|&p| ring_ok(p))
        {
            return None;
        }
    }
    for y in 1..h - 1 {
        if !ring_ok(pixel(px, stride, 0, y)?) || !ring_ok(pixel(px, stride, w - 1, y)?) {
            return None;
        }
    }
    let (mid_x, mid_y) = (w / 2, h / 2);
    let l = shadow_margin(w, |d| pixel(px, stride, d, mid_y))?;
    let mr = shadow_margin(w, |d| pixel(px, stride, w - 1 - d, mid_y))?;
    let t = shadow_margin(h, |d| pixel(px, stride, mid_x, d))?;
    let mb = shadow_margin(h, |d| pixel(px, stride, mid_x, h - 1 - d))?;
    let r = w - mr;
    let b = h - mb;
    // Every pixel outside the solid box must be premultiplied.
    let bands = [[0, 0, w, t], [0, b, w, h], [0, t, l, b], [r, t, w, b]];
    if !bands.into_iter().all(|band| rect_premul(px, stride, band)) {
        return None;
    }
    Some([l, t, r, b])
}

/// Make `rect` inside `solid` `(l, t, r, b)` opaque in BGRA rows `stride` bytes apart, leaving
/// pixels outside `solid` alone. In the four [`CORNER`] squares of `solid` each row keeps the
/// premultiplied pixels from the outer edge up to its first opaque one (rounded corners).
pub fn opaque_inside(px: &mut [u8], stride: usize, rect: [usize; 4], solid: [usize; 4]) {
    let [sl, st, sr, sb] = solid;
    if sl >= sr || st >= sb {
        return;
    }
    let c = CORNER.min((sr - sl) / 2).min((sb - st) / 2);
    for y in rect[1].max(st)..rect[3].min(sb) {
        let (mut l, mut r) = (sl, sr);
        if y < st + c || y >= sb - c {
            let cut =
                |x: &usize| pixel(px, stride, *x, y).is_some_and(|p| p[3] != 0xff && premul(p));
            l += (sl..sl + c).take_while(cut).count();
            r -= (sr - c..sr).rev().take_while(cut).count();
        }
        let (l, r) = (l.max(rect[0]), r.min(rect[2]));
        if l < r {
            opaque(px, stride, [l, y, r, y + 1]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic BGRA window with a premultiplied shadow band of widths `[l, t, r, b]` and
    /// transparent rounded corners of `radius` inside the solid box.
    fn shadow_window(w: usize, h: usize, margins: [usize; 4], radius: usize) -> Vec<u8> {
        let [ml, mt, mr, mb] = margins;
        let [sl, st, sr, sb] = [ml, mt, w - mr, h - mb];
        let mut px = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let dst = &mut px[(y * w + x) * 4..(y * w + x) * 4 + 4];
                if (sl..sr).contains(&x) && (st..sb).contains(&y) {
                    let dx = if x < sl + radius {
                        (sl + radius - 1) - x
                    } else {
                        x.saturating_sub(sr - radius)
                    };
                    let dy = if y < st + radius {
                        (st + radius - 1) - y
                    } else {
                        y.saturating_sub(sb - radius)
                    };
                    if dx > 0 && dy > 0 && dx * dx + dy * dy >= radius * radius {
                        dst.copy_from_slice(&[0, 0, 0, 0]);
                    } else {
                        dst.copy_from_slice(&[200, 150, 100, 255]);
                    }
                } else {
                    let frac = |d: usize, m: usize| {
                        if m == 0 { 1.0 } else { d as f64 / m as f64 }
                    };
                    let fl = if x < sl { frac(x, ml) } else { 1.0 };
                    let fr = if x >= sr { frac(w - 1 - x, mr) } else { 1.0 };
                    let ft = if y < st { frac(y, mt) } else { 1.0 };
                    let fb = if y >= sb { frac(h - 1 - y, mb) } else { 1.0 };
                    let p = fl.min(fr).min(ft).min(fb);
                    let a = (p * p * 120.0).round() as u8;
                    dst.copy_from_slice(&[a / 4, a / 4, a / 4, a]);
                }
            }
        }
        px
    }

    #[test]
    fn opaque_sets_alpha_inside_the_rect_only() {
        let mut px = vec![0u8; 16 * 3];
        opaque(&mut px, 16, [1, 1, 3, 2]);
        let alpha: Vec<u8> = px.chunks(4).map(|p| p[3]).collect();
        assert_eq!(alpha, [0, 0, 0, 0, 0, 255, 255, 0, 0, 0, 0, 0]);
        // out of range: no panic
        opaque(&mut px, 16, [0, 2, 9, 9]);
    }

    #[test]
    fn shadow_box_recognises_self_drawn_shadow_only() {
        let (w, h) = (200, 160);
        let stride = w * 4;
        let px = shadow_window(w, h, [12, 8, 12, 16], 10);
        assert_eq!(
            shadow_box(&px, stride, (w, h)),
            Some([12, 8, w - 12, h - 16])
        );

        // all alpha 0 with coloured content
        let mut colored = vec![0u8; 100 * 100 * 4];
        for p in colored.as_chunks_mut::<4>().0 {
            *p = [40, 80, 120, 0];
        }
        assert_eq!(shadow_box(&colored, 100 * 4, (100, 100)), None);

        // black borders with alpha 0 around alpha 255 content without a ramp (letterboxed game)
        let mut letterbox = vec![0u8; 120 * 100 * 4];
        for y in 12..88 {
            for x in 16..104 {
                letterbox[(y * 120 + x) * 4..(y * 120 + x) * 4 + 4]
                    .copy_from_slice(&[80, 90, 100, 255]);
            }
        }
        assert_eq!(shadow_box(&letterbox, 120 * 4, (120, 100)), None);

        // all alpha 255
        let mut all_opaque = vec![0u8; 100 * 100 * 4];
        opaque(&mut all_opaque, 100 * 4, [0, 0, 100, 100]);
        assert_eq!(shadow_box(&all_opaque, 100 * 4, (100, 100)), None);

        // a colour above its alpha in the band (not on the outermost ring or midlines)
        let mut bad_band = px.clone();
        bad_band[(3 * w + 3) * 4..(3 * w + 3) * 4 + 4].copy_from_slice(&[40, 0, 0, 10]);
        assert_eq!(shadow_box(&bad_band, stride, (w, h)), None);

        // tiny sizes, short buffer, undersized stride and overflowing sizes: None, no panic
        let tiny = vec![0u8; 47 * 48 * 4];
        assert_eq!(shadow_box(&tiny, 47 * 4, (47, 48)), None);
        assert_eq!(shadow_box(&tiny, 48 * 4, (48, 47)), None);
        assert_eq!(shadow_box(&[], 0, (0, 0)), None);
        assert_eq!(shadow_box(&px[..px.len() - 1], stride, (w, h)), None);
        assert_eq!(shadow_box(&px, stride - 4, (w, h)), None);
        assert_eq!(shadow_box(&px, stride, (usize::MAX, h)), None);

        // one side without a margin
        let no_right = shadow_window(w, h, [12, 8, 0, 16], 10);
        assert_eq!(shadow_box(&no_right, stride, (w, h)), None);
    }

    #[test]
    fn layered_pictures_keep_their_alpha_only_when_premultiplied() {
        // a tooltip with a rounded corner, half faded out
        let mut px = [30u8, 30, 30, 60].repeat(8 * 4);
        px[..4].fill(0);
        assert!(own_alpha(&px, 8 * 4, (8, 4), false));
        // an empty solid box leaves every pixel alone
        let before = px.clone();
        opaque_inside(&mut px, 8 * 4, [0, 0, 8, 4], [0; 4]);
        assert_eq!(px, before);
        // GDI text over alpha 0
        px[40..44].copy_from_slice(&[200, 200, 200, 0]);
        assert!(!own_alpha(&px, 8 * 4, (8, 4), false));
        // no picture, short buffer
        assert!(!own_alpha(&px, 8 * 4, (0, 4), true));
        assert!(!own_alpha(&px[..100], 8 * 4, (8, 4), true));
        // all black over alpha 0: a main window stays black, a popup may fade in from nothing
        let empty = [0u8; 8 * 4 * 4];
        assert!(!own_alpha(&empty, 8 * 4, (8, 4), false));
        assert!(own_alpha(&empty, 8 * 4, (8, 4), true));
        // all opaque: an ordinary window; the stride's padding does not count
        let mut solid = [255u8; 10 * 4 * 4];
        assert!(!own_alpha(&solid, 10 * 4, (10, 4), true));
        solid[8 * 4 + 3] = 0;
        assert!(!own_alpha(&solid, 10 * 4, (8, 4), true));
    }

    #[test]
    fn opaque_inside_keeps_band_and_premultiplied_corners() {
        let (w, h) = (200, 160);
        let stride = w * 4;
        let mut px = shadow_window(w, h, [12, 8, 12, 16], 10);
        let solid = shadow_box(&px, stride, (w, h)).unwrap();
        let before = px.clone();

        // content pixel with alpha 0 inside (outside corner squares)
        let mid = (80 * w + 100) * 4;
        px[mid..mid + 4].copy_from_slice(&[50, 60, 70, 0]);
        // premultiplied semi-transparent pixel in the top-left corner square
        let aa_corner = (8 * w + 13) * 4;
        px[aa_corner..aa_corner + 4].copy_from_slice(&[10, 10, 10, 20]);
        // black GDI pixel (alpha 0) in the corner square, behind an opaque one
        let hole = (30 * w + 40) * 4;
        px[hole..hole + 4].copy_from_slice(&[0, 0, 0, 0]);
        // non-premultiplied pixel in the top-left corner square
        let bad_corner = (15 * w + 20) * 4;
        px[bad_corner..bad_corner + 4].copy_from_slice(&[80, 40, 20, 0]);

        opaque_inside(&mut px, stride, [0, 0, w, h], solid);

        assert_eq!(&px[mid..mid + 4], &[50, 60, 70, 255]);
        // rounded corner cutout stays transparent
        let cutout = (8 * w + 12) * 4;
        assert_eq!(&px[cutout..cutout + 4], &[0, 0, 0, 0]);
        assert_eq!(&px[aa_corner..aa_corner + 4], &[10, 10, 10, 20]);
        assert_eq!(&px[bad_corner..bad_corner + 4], &[80, 40, 20, 255]);
        assert_eq!(&px[hole..hole + 4], &[0, 0, 0, 255]);
        // shadow band outside solid is unchanged
        let [sl, st, sr, sb] = solid;
        for y in 0..h {
            for x in 0..w {
                if !(sl..sr).contains(&x) || !(st..sb).contains(&y) {
                    let o = (y * w + x) * 4;
                    assert_eq!(
                        &px[o..o + 4],
                        &before[o..o + 4],
                        "band changed at ({x}, {y})"
                    );
                }
            }
        }
        // out of range and inverted rects: no panic
        opaque_inside(&mut px, stride, [0, 0, usize::MAX, usize::MAX], solid);
        opaque_inside(&mut px, stride, [10, 10, 5, 5], [20, 20, 10, 10]);
    }

    #[test]
    #[ignore = "an IOSurface client: run under scripts/with-lock.sh gpu-tests (--ignored)"]
    fn surfaces_lock_and_write() {
        vmmate_gpulock::gpu_test_guard!();
        let s = Surface::new(5, 3).expect("IOSurface");
        let row = s
            .write(|px, row| {
                assert!(row >= 20 && px.len() >= row * 3);
                px[0] = 9;
                row
            })
            .unwrap();
        assert_eq!(s.write(|px, r| (px[0], r)), Some((9, row)));
        assert!(Surface::new(0, 3).is_none());
    }
}
