// Ported from Wine's dlls/win32u/dibdrv/primitives.c (Copyright 2011 Huw Davies) and related
// dibdrv/dib.c code; Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! StretchBlt's HALFTONE mode (`halftone_888`, `halftone_32`, `halftone_24`, and since WX-4e
//! `halftone_555/16/8/4/1`): bilinear interpolation, bit-exact with win32u.so. Every format runs
//! the same cached fast path through its [`HtPx`] accessor; the palette formats read their source
//! through a 256-entry decode table and write through [`crate::prim8::Nearest`].
//!
//! Wine's C computes `start + (end - start) * delta + 0.5f` per channel per pixel; clang
//! contracts the multiply-add into one `fmadd` (checked in ref1's win32u.so), so the exact result
//! is `trunc(fma(end - start, delta, start) + 0.5)`, which [`lerp`] and the NEON path reproduce.
//! Wine recomputes the source column, the clamps and both horizontal interpolations for every
//! destination pixel. Here the column table (x0, x1, dx) is built once per call (it is the same
//! for every row), each source row's horizontal interpolation is computed once and kept while
//! consecutive destination rows reuse it (upscaling), and the arithmetic runs four pixels per
//! NEON vector. `halftone_888` was the hottest DIB primitive in the 2026-10-30 census.

use crate::color::{dib_color_table, get_field, rgb_to_pixel_masks};
use crate::prim1::filter_dibindex;
use crate::prim8::Nearest;
use crate::prim16::{pack_555, unpack_555};
use crate::px::{p16, p24, p32, s16, s32};
use crate::types::{BitbltCoords, DibInfo, Rect};

#[inline]
fn clampf(v: f32, min: f32, max: f32) -> f32 {
    // Wine: max( min, min( value, max ) ) with its ?: macros
    let t = if v < max { v } else { max };
    if min > t { min } else { t }
}

#[inline]
fn clampi(v: i32, min: i32, max: i32) -> i32 {
    let t = if v < max { v } else { max };
    if min > t { min } else { t }
}

/// `linear_interpolate` as win32u.so computes it (fused multiply-add, then + 0.5, truncate).
#[inline]
pub(crate) fn lerp(start: i32, end: i32, delta: f32) -> i32 {
    (((end - start) as f32).mul_add(delta, start as f32) + 0.5) as i32
}

fn bounding(x: i32, y: i32, w: i32, h: i32) -> Rect {
    let mut r = Rect {
        left: x,
        top: y,
        right: x.wrapping_add(w),
        bottom: y.wrapping_add(h),
    };
    // a mirrored rectangle's edges move by one; Wine's int arithmetic wraps there for the app's
    // coordinates near INT_MAX (GZ1 fuzz find: a debug-build overflow panic, the same wrapped
    // rectangle in release), and so does this
    if r.left > r.right {
        let t = r.left;
        r.left = r.right.wrapping_add(1);
        r.right = t.wrapping_add(1);
    }
    if r.top > r.bottom {
        let t = r.top;
        r.top = r.bottom.wrapping_add(1);
        r.bottom = t.wrapping_add(1);
    }
    r
}

fn intersect(a: &Rect, b: &Rect) -> Rect {
    Rect {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    }
}

/// `calc_halftone_params`
pub(crate) struct Params {
    pub dst_w: i32,
    pub dst_h: i32,
    pub src: Rect,
    pub start_x: i32,
    pub start_y: i32,
    pub inc_x: f32,
    pub inc_y: f32,
}

pub(crate) fn params(dst: &BitbltCoords, src: &BitbltCoords) -> Params {
    let s = intersect(&bounding(src.x, src.y, src.width, src.height), &src.visrect);
    let d = intersect(&bounding(dst.x, dst.y, dst.width, dst.height), &dst.visrect);
    let (sw, sh) = (s.right - s.left, s.bottom - s.top);
    let (dw, dh) = (d.right - d.left, d.bottom - d.top);
    let mx = (dst.width < 0) != (src.width < 0);
    let my = (dst.height < 0) != (src.height < 0);
    Params {
        dst_w: dw,
        dst_h: dh,
        src: s,
        start_x: if mx { s.right - 1 } else { s.left },
        start_y: if my { s.bottom - 1 } else { s.top },
        inc_x: if mx {
            -(sw as f32) / dw as f32
        } else {
            sw as f32 / dw as f32
        },
        inc_y: if my {
            -(sh as f32) / dh as f32
        } else {
            sh as f32 / dh as f32
        },
    }
}

/// An empty vector with room for `n` elements, or `None` when the allocation fails (no abort).
fn try_with_capacity<T>(n: usize) -> Option<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).ok()?;
    Some(v)
}

/// `n` zeros, or `None` when the allocation fails.
fn try_zeros(n: usize) -> Option<Vec<i32>> {
    let mut v = try_with_capacity(n)?;
    v.resize(n, 0);
    Some(v)
}

/// The three channel rows of one cached source row.
fn try_channels(n: usize) -> Option<[Vec<i32>; 3]> {
    Some([try_zeros(n)?, try_zeros(n)?, try_zeros(n)?])
}

/// The column/row tables: `(i0, i1, frac)` per destination index, Wine's float walk; `None` when
/// the allocation fails.
type Axis = (Vec<i32>, Vec<i32>, Vec<f32>);

/// One axis' sample positions: `(i0, i1, frac)` per destination index, Wine's float walk.
fn axis(n: i32, start: i32, inc: f32, lo: i32, hi: i32) -> Option<Axis> {
    let n = n.max(0) as usize;
    let (mut i0, mut i1, mut fr) = (
        try_with_capacity(n)?,
        try_with_capacity(n)?,
        try_with_capacity(n.checked_add(4)?)?,
    );
    let mut f = start as f32;
    let (lof, hif) = (lo as f32, (hi - 1) as f32);
    for _ in 0..n {
        f = clampf(f, lof, hif);
        let a = f as i32;
        i0.push(a);
        i1.push(clampi(a + 1, lo, hi - 1));
        fr.push(f - a as f32);
        f += inc;
    }
    Some((i0, i1, fr))
}

/// Horizontal pass of one source row: three channel rows of interpolated 0..255 values.
struct HRow {
    y: i32,
    c: [Vec<i32>; 3],
}

/// How a HALFTONE source is read and its destination written: Wine's `halftone_888/32/24` differ
/// only in these. Row pointers are byte addresses; `load`/`store` index pixels within a row.
pub(crate) trait HtPx {
    /// The source row `y` (pixel 0 of the visible rectangle).
    fn src_row(&self, y: i32) -> *const u8;
    /// The `(r, g, b)` of source pixel `x` of `row`.
    ///
    /// # Safety
    /// `row` came from [`HtPx::src_row`] and `x` is inside the clipped source rectangle.
    unsafe fn load(&self, row: *const u8, x: i32) -> [i32; 3];
    /// The first destination row and the distance between rows in bytes.
    fn dst_rows(&self) -> (*mut u8, isize);
    /// Writes `(r, g, b)` (each 0..=255) to destination pixel `x` of `row`.
    ///
    /// # Safety
    /// `row` is a destination row and `x` < the destination width.
    unsafe fn store(&self, row: *mut u8, x: usize, v: [i32; 3]);
}

/// a.8.8.8 to a.8.8.8 (`halftone_888`).
struct Px888<'a> {
    d: &'a DibInfo,
    s: &'a DibInfo,
}

impl HtPx for Px888<'_> {
    #[inline(always)]
    fn src_row(&self, y: i32) -> *const u8 {
        p32(self.s, 0, y) as *const u8
    }
    #[inline(always)]
    unsafe fn load(&self, row: *const u8, x: i32) -> [i32; 3] {
        // SAFETY: the trait contract.
        ch888(unsafe { *(row as *const u32).offset(x as isize) })
    }
    #[inline(always)]
    fn dst_rows(&self) -> (*mut u8, isize) {
        (p32(self.d, 0, 0).cast(), s32(self.d) * 4)
    }
    #[inline(always)]
    unsafe fn store(&self, row: *mut u8, x: usize, v: [i32; 3]) {
        // SAFETY: the trait contract.
        unsafe { *(row as *mut u32).add(x) = pack888(v[0], v[1], v[2]) };
    }
}

/// 32 bpp bit fields (`halftone_32`).
struct Px32<'a> {
    d: &'a DibInfo,
    s: &'a DibInfo,
}

impl HtPx for Px32<'_> {
    #[inline(always)]
    fn src_row(&self, y: i32) -> *const u8 {
        p32(self.s, 0, y) as *const u8
    }
    #[inline(always)]
    unsafe fn load(&self, row: *const u8, x: i32) -> [i32; 3] {
        // SAFETY: the trait contract.
        let p = unsafe { *(row as *const u32).offset(x as isize) };
        let s = self.s;
        [
            get_field(p, s.red_shift, s.red_len) as i32,
            get_field(p, s.green_shift, s.green_len) as i32,
            get_field(p, s.blue_shift, s.blue_len) as i32,
        ]
    }
    #[inline(always)]
    fn dst_rows(&self) -> (*mut u8, isize) {
        (p32(self.d, 0, 0).cast(), s32(self.d) * 4)
    }
    #[inline(always)]
    unsafe fn store(&self, row: *mut u8, x: usize, v: [i32; 3]) {
        let px = rgb_to_pixel_masks(
            self.d,
            v[0] as u32 & 0xff,
            v[1] as u32 & 0xff,
            v[2] as u32 & 0xff,
        );
        // SAFETY: the trait contract.
        unsafe { *(row as *mut u32).add(x) = px };
    }
}

/// 24 bpp B, G, R bytes (`halftone_24`).
struct Px24<'a> {
    d: &'a DibInfo,
    s: &'a DibInfo,
}

impl HtPx for Px24<'_> {
    #[inline(always)]
    fn src_row(&self, y: i32) -> *const u8 {
        p24(self.s, 0, y) as *const u8
    }
    #[inline(always)]
    unsafe fn load(&self, row: *const u8, x: i32) -> [i32; 3] {
        // SAFETY: the trait contract.
        unsafe {
            let p = row.offset(x as isize * 3);
            [*p.add(2) as i32, *p.add(1) as i32, *p as i32]
        }
    }
    #[inline(always)]
    fn dst_rows(&self) -> (*mut u8, isize) {
        (p24(self.d, 0, 0), self.d.stride as isize)
    }
    #[inline(always)]
    unsafe fn store(&self, row: *mut u8, x: usize, v: [i32; 3]) {
        // SAFETY: the trait contract.
        unsafe {
            let p = row.add(x * 3);
            *p = v[2] as u8;
            *p.add(1) = v[1] as u8;
            *p.add(2) = v[0] as u8;
        }
    }
}

/// 16 bpp 5-5-5 (`halftone_555`) or bit fields (`halftone_16`).
struct Px16<'a, const F555: bool> {
    d: &'a DibInfo,
    s: &'a DibInfo,
}

impl<const F555: bool> HtPx for Px16<'_, F555> {
    #[inline(always)]
    fn src_row(&self, y: i32) -> *const u8 {
        p16(self.s, 0, y) as *const u8
    }
    #[inline(always)]
    unsafe fn load(&self, row: *const u8, x: i32) -> [i32; 3] {
        // SAFETY: the trait contract.
        let p = unsafe { *(row as *const u16).offset(x as isize) } as u32;
        let s = self.s;
        if F555 {
            let (r, g, b) = unpack_555(p);
            [r as i32, g as i32, b as i32]
        } else {
            [
                get_field(p, s.red_shift, s.red_len) as i32,
                get_field(p, s.green_shift, s.green_len) as i32,
                get_field(p, s.blue_shift, s.blue_len) as i32,
            ]
        }
    }
    #[inline(always)]
    fn dst_rows(&self) -> (*mut u8, isize) {
        (p16(self.d, 0, 0).cast(), s16(self.d) * 2)
    }
    #[inline(always)]
    unsafe fn store(&self, row: *mut u8, x: usize, v: [i32; 3]) {
        let (r, g, b) = (v[0] as u32 & 0xff, v[1] as u32 & 0xff, v[2] as u32 & 0xff);
        let px = if F555 {
            pack_555(r, g, b)
        } else {
            rgb_to_pixel_masks(self.d, r, g, b)
        };
        // SAFETY: the trait contract.
        unsafe { *(row as *mut u16).add(x) = px as u16 };
    }
}

/// 8, 4 and 1 bpp (`halftone_8/4/1`): the source through its colour table (an index at or past
/// `color_table_size` reads as black, Wine's `zero_rgb`, even for a default table), the
/// destination through the nearest entry (1 bpp: `rgb_to_pixel_mono` without dithering).
struct PxPal<'a, const BPP: usize> {
    d: &'a DibInfo,
    s: &'a DibInfo,
    pal: [[i32; 3]; 256],
    near: Nearest,
    /// 1 bpp: a one-entry table matches the background pixel value instead
    raw: bool,
    bg_pixel: u32,
}

impl<'a, const BPP: usize> PxPal<'a, BPP> {
    /// # Safety
    /// `d` and `s` are BPP-bit palette DIBs whose own tables have `color_table_size` entries.
    unsafe fn new(d: &'a DibInfo, s: &'a DibInfo) -> Self {
        let mut pal = [[0i32; 3]; 256];
        let t = dib_color_table(s);
        if !t.is_null() {
            let have = if s.color_table.is_null() {
                1usize << s.bit_count.clamp(0, 8)
            } else {
                s.color_table_size as usize
            };
            let n = (s.color_table_size as usize).min(have).min(256);
            // SAFETY: the function's contract (`n` entries are inside the table).
            let t = unsafe { core::slice::from_raw_parts(t, n) };
            for (o, q) in pal.iter_mut().zip(t) {
                *o = [q.red as i32, q.green as i32, q.blue as i32];
            }
        }
        // SAFETY: the function's contract.
        let near = unsafe { Nearest::new(d) };
        let dt = dib_color_table(d);
        // A DIB's own table can be empty (`color_table_size` 0, Wine's `biClrUsed`); only the
        // built-in default tables (`color_table` NULL) are known to hold entry 0.
        let dt_has_entry = d.color_table.is_null() || d.color_table_size > 0;
        let bg_pixel = if BPP == 1 && !dt.is_null() && dt_has_entry {
            // SAFETY: `dt` is non-null and holds at least one entry (checked above).
            let q = unsafe { *dt };
            filter_dibindex(
                q,
                q.red as u32 | (q.green as u32) << 8 | (q.blue as u32) << 16,
            )
        } else {
            0
        };
        PxPal {
            d,
            s,
            pal,
            near,
            raw: d.color_table_size == 1,
            bg_pixel,
        }
    }
}

impl<const BPP: usize> HtPx for PxPal<'_, BPP> {
    #[inline(always)]
    fn src_row(&self, y: i32) -> *const u8 {
        let s = self.s;
        s.bits
            .ptr
            .wrapping_offset((s.rect.top as isize + y as isize) * s.stride as isize)
    }
    #[inline(always)]
    unsafe fn load(&self, row: *const u8, x: i32) -> [i32; 3] {
        let c = (self.s.rect.left + x) as usize;
        // SAFETY: the trait contract.
        self.pal[unsafe { crate::prim8::index_at(row, BPP, c) }]
    }
    #[inline(always)]
    fn dst_rows(&self) -> (*mut u8, isize) {
        let d = self.d;
        (
            d.bits
                .ptr
                .wrapping_offset(d.rect.top as isize * d.stride as isize),
            d.stride as isize,
        )
    }
    #[inline(always)]
    unsafe fn store(&self, row: *mut u8, x: usize, v: [i32; 3]) {
        let (r, g, b) = (v[0] as u8, v[1] as u8, v[2] as u8);
        let pos = self.d.rect.left as usize + x;
        // SAFETY: the trait contract.
        unsafe {
            match BPP {
                8 => *row.add(pos) = self.near.get_memo(r, g, b) as u8,
                4 => {
                    let val = self.near.get_memo(r, g, b) as u8;
                    let p = row.add(pos / 2);
                    *p = if pos & 1 != 0 {
                        (val & 0x0f) | (*p & 0xf0)
                    } else {
                        (val << 4) & 0xf0
                    };
                }
                _ => {
                    let set = if self.raw {
                        (r as u32 | (g as u32) << 8 | (b as u32) << 16) == self.bg_pixel
                    } else {
                        self.near.get_memo(r, g, b) != 0
                    };
                    let m = 0x80u8 >> (pos & 7);
                    let p = row.add(pos / 8);
                    if pos & 7 == 0 {
                        *p = 0;
                    }
                    *p = (*p & !m) | if set { m } else { 0 };
                }
            }
        }
    }
}

/// The reference port (Wine's loop, one pixel at a time): the oracle for the fast paths' tests.
pub(crate) fn halftone_ref(dc: &BitbltCoords, sc: &BitbltCoords, px: &impl HtPx) {
    let p = params(dc, sc);
    let mut fy = p.start_y as f32;
    let (mut dp, ds) = px.dst_rows();
    for _ in 0..p.dst_h.max(0) {
        fy = clampf(fy, p.src.top as f32, (p.src.bottom - 1) as f32);
        let y0 = fy as i32;
        let y1 = clampi(y0 + 1, p.src.top, p.src.bottom - 1);
        let dy = fy - y0 as f32;
        let r0 = px.src_row(y0);
        let r1 = px.src_row(y1);
        let mut fx = p.start_x as f32;
        for x in 0..p.dst_w.max(0) as usize {
            fx = clampf(fx, p.src.left as f32, (p.src.right - 1) as f32);
            let x0 = fx as i32;
            let x1 = clampi(x0 + 1, p.src.left, p.src.right - 1);
            let dx = fx - x0 as f32;
            // SAFETY: dibdrv contract (the source rectangle was intersected with the visible one).
            let (a, b, c, e) = unsafe {
                (
                    px.load(r0, x0),
                    px.load(r0, x1),
                    px.load(r1, x0),
                    px.load(r1, x1),
                )
            };
            let v: [i32; 3] =
                core::array::from_fn(|k| lerp(lerp(a[k], b[k], dx), lerp(c[k], e[k], dx), dy));
            // SAFETY: as above, for the destination.
            unsafe { px.store(dp, x, v) };
            fx += p.inc_x;
        }
        dp = dp.wrapping_offset(ds);
        fy += p.inc_y;
    }
}

#[inline(always)]
fn ch888(p: u32) -> [i32; 3] {
    [
        ((p >> 16) & 0xff) as i32,
        ((p >> 8) & 0xff) as i32,
        (p & 0xff) as i32,
    ]
}

#[inline(always)]
fn pack888(r: i32, g: i32, b: i32) -> u32 {
    ((r as u32) << 16 & 0xff0000) | ((g as u32) << 8 & 0xff00) | (b as u32 & 0xff)
}

/// The fast path: column table once, horizontal rows cached, NEON arithmetic for 8.8.8.
///
/// Returns `false`, having written nothing, when its tables cannot be allocated (a huge
/// destination); the caller then runs [`halftone_ref`], which needs no memory, instead of the
/// allocator aborting the process.
fn halftone_fast(dc: &BitbltCoords, sc: &BitbltCoords, px: &impl HtPx, neon888: bool) -> bool {
    let p = params(dc, sc);
    if p.dst_w <= 0 || p.dst_h <= 0 {
        return true;
    }
    let w = p.dst_w as usize;
    let Some((x0, x1, dx)) = axis(p.dst_w, p.start_x, p.inc_x, p.src.left, p.src.right) else {
        return false;
    };
    let Some((y0s, y1s, dys)) = axis(p.dst_h, p.start_y, p.inc_y, p.src.top, p.src.bottom) else {
        return false;
    };
    let (Some(c0), Some(c1)) = (try_channels(w + 4), try_channels(w + 4)) else {
        return false;
    };
    let mut cache: [HRow; 2] = [HRow { y: i32::MIN, c: c0 }, HRow { y: i32::MIN, c: c1 }];
    let (mut dp, ds) = px.dst_rows();
    let fill = |h: &mut HRow, y: i32| {
        h.y = y;
        let r = px.src_row(y);
        #[cfg(target_arch = "aarch64")]
        if neon888 {
            // SAFETY: dibdrv contract; the column indices lie in the clipped source rectangle.
            unsafe { neon::hrow888(r as *const u32, &x0, &x1, &dx, &mut h.c) };
            return;
        }
        let _ = neon888;
        for x in 0..w {
            // SAFETY: as above.
            let (a, b) = unsafe { (px.load(r, x0[x]), px.load(r, x1[x])) };
            for k in 0..3 {
                h.c[k][x] = lerp(a[k], b[k], dx[x]);
            }
        }
    };
    for ((&y0, &y1), &dy) in y0s.iter().zip(&y1s).zip(&dys) {
        // keep the cached rows that this destination row needs, fill the others
        let (t, b) = slots(&cache, y0, y1);
        let t = match t {
            Some(i) => i,
            None => {
                let i = if b == Some(0) { 1 } else { 0 };
                fill(&mut cache[i], y0);
                i
            }
        };
        let b = match b {
            Some(i) => i,
            None if y1 == y0 => t,
            None => {
                let i = 1 - t;
                fill(&mut cache[i], y1);
                i
            }
        };
        let (top, bot) = (&cache[t].c, &cache[b].c);
        #[cfg(target_arch = "aarch64")]
        if neon888 {
            // SAFETY: dibdrv contract: `w` destination pixels from the DIB origin are inside it.
            unsafe { neon::vrow888(dp as *mut u32, w, top, bot, dy) };
            dp = dp.wrapping_offset(ds);
            continue;
        }
        for x in 0..w {
            let v: [i32; 3] = core::array::from_fn(|k| lerp(top[k][x], bot[k][x], dy));
            // SAFETY: as above.
            unsafe { px.store(dp, x, v) };
        }
        dp = dp.wrapping_offset(ds);
    }
    true
}

/// Which cache slots already hold rows `y0` and `y1`.
fn slots(cache: &[HRow; 2], y0: i32, y1: i32) -> (Option<usize>, Option<usize>) {
    let find = |y: i32| cache.iter().position(|h| h.y == y);
    (find(y0), find(y1))
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use core::arch::aarch64::*;

    /// Horizontal pass of one 8.8.8 source row, four columns per vector.
    ///
    /// # Safety
    /// `r` is the source row; every index in `x0`/`x1` addresses a pixel of it; `c`'s rows have
    /// room for `x0.len()` rounded up to 4.
    #[inline]
    pub unsafe fn hrow888(
        r: *const u32,
        x0: &[i32],
        x1: &[i32],
        dx: &[f32],
        c: &mut [Vec<i32>; 3],
    ) {
        let n = x0.len();
        // SAFETY: the function's contract; the tail reads/writes stay within the +4 slack of the
        // column and channel vectors, and gathers in the tail repeat the last valid column.
        unsafe {
            let half = vdupq_n_f32(0.5);
            let m = vdupq_n_u32(0xff);
            let mut i = 0;
            while i < n {
                let mut a = [0u32; 4];
                let mut b = [0u32; 4];
                let mut f = [0f32; 4];
                for k in 0..4 {
                    let j = (i + k).min(n - 1);
                    a[k] = *r.offset(*x0.get_unchecked(j) as isize);
                    b[k] = *r.offset(*x1.get_unchecked(j) as isize);
                    f[k] = *dx.get_unchecked(j);
                }
                let (va, vb, vf) = (
                    vld1q_u32(a.as_ptr()),
                    vld1q_u32(b.as_ptr()),
                    vld1q_f32(f.as_ptr()),
                );
                let lerp = |sa: uint32x4_t, sb: uint32x4_t| {
                    let ca = vandq_u32(sa, m);
                    let cb = vandq_u32(sb, m);
                    let diff = vcvtq_f32_s32(vsubq_s32(
                        vreinterpretq_s32_u32(cb),
                        vreinterpretq_s32_u32(ca),
                    ));
                    vcvtq_s32_f32(vaddq_f32(vfmaq_f32(vcvtq_f32_u32(ca), diff, vf), half))
                };
                vst1q_s32(
                    c[0].as_mut_ptr().add(i),
                    lerp(vshrq_n_u32::<16>(va), vshrq_n_u32::<16>(vb)),
                );
                vst1q_s32(
                    c[1].as_mut_ptr().add(i),
                    lerp(vshrq_n_u32::<8>(va), vshrq_n_u32::<8>(vb)),
                );
                vst1q_s32(c[2].as_mut_ptr().add(i), lerp(va, vb));
                i += 4;
            }
        }
    }

    /// Vertical pass and packing of one destination row.
    ///
    /// # Safety
    /// `dp` has `w` writable pixels; `top`/`bot` rows hold `w` (+ slack to a multiple of 4) values.
    #[inline]
    pub unsafe fn vrow888(
        dp: *mut u32,
        w: usize,
        top: &[Vec<i32>; 3],
        bot: &[Vec<i32>; 3],
        dy: f32,
    ) {
        // SAFETY: the function's contract.
        unsafe {
            let half = vdupq_n_f32(0.5);
            let vdy = vdupq_n_f32(dy);
            let lerp = |k: usize, i: usize| {
                let t = vld1q_s32(top[k].as_ptr().add(i));
                let b = vld1q_s32(bot[k].as_ptr().add(i));
                let diff = vcvtq_f32_s32(vsubq_s32(b, t));
                vreinterpretq_u32_s32(vcvtq_s32_f32(vaddq_f32(
                    vfmaq_f32(vcvtq_f32_s32(t), diff, vdy),
                    half,
                )))
            };
            let mut i = 0;
            while i + 4 <= w {
                let px = vorrq_u32(
                    vorrq_u32(vshlq_n_u32::<16>(lerp(0, i)), vshlq_n_u32::<8>(lerp(1, i))),
                    lerp(2, i),
                );
                vst1q_u32(dp.add(i), px);
                i += 4;
            }
            if i < w {
                let px = vorrq_u32(
                    vorrq_u32(vshlq_n_u32::<16>(lerp(0, i)), vshlq_n_u32::<8>(lerp(1, i))),
                    lerp(2, i),
                );
                let mut tmp = [0u32; 4];
                vst1q_u32(tmp.as_mut_ptr(), px);
                for (k, v) in tmp.iter().enumerate().take(w - i) {
                    *dp.add(i + k) = *v;
                }
            }
        }
    }
}

/// `halftone_888`
pub(crate) unsafe extern "C" fn halftone_888(
    dst: *const DibInfo,
    dc: *const BitbltCoords,
    src: *const DibInfo,
    sc: *const BitbltCoords,
) {
    // SAFETY: dibdrv contract (valid DIBs and coordinates, source converted to the destination's format).
    let (d, dc, s, sc) = unsafe { (&*dst, &*dc, &*src, &*sc) };
    let px = Px888 { d, s };
    if !halftone_fast(dc, sc, &px, cfg!(target_arch = "aarch64")) {
        halftone_ref(dc, sc, &px);
    }
}

/// `halftone_32`
pub(crate) unsafe extern "C" fn halftone_32(
    dst: *const DibInfo,
    dc: *const BitbltCoords,
    src: *const DibInfo,
    sc: *const BitbltCoords,
) {
    // SAFETY: as halftone_888.
    let (d, dc, s, sc) = unsafe { (&*dst, &*dc, &*src, &*sc) };
    let px = Px32 { d, s };
    if !halftone_fast(dc, sc, &px, false) {
        halftone_ref(dc, sc, &px);
    }
}

/// `halftone_24`
pub(crate) unsafe extern "C" fn halftone_24(
    dst: *const DibInfo,
    dc: *const BitbltCoords,
    src: *const DibInfo,
    sc: *const BitbltCoords,
) {
    // SAFETY: as halftone_888.
    let (d, dc, s, sc) = unsafe { (&*dst, &*dc, &*src, &*sc) };
    let px = Px24 { d, s };
    if !halftone_fast(dc, sc, &px, false) {
        halftone_ref(dc, sc, &px);
    }
}

/// `halftone_555`
pub(crate) unsafe extern "C" fn halftone_555(
    dst: *const DibInfo,
    dc: *const BitbltCoords,
    src: *const DibInfo,
    sc: *const BitbltCoords,
) {
    // SAFETY: as halftone_888.
    let (d, dc, s, sc) = unsafe { (&*dst, &*dc, &*src, &*sc) };
    let px = Px16::<true> { d, s };
    if !halftone_fast(dc, sc, &px, false) {
        halftone_ref(dc, sc, &px);
    }
}

/// `halftone_16`
pub(crate) unsafe extern "C" fn halftone_16(
    dst: *const DibInfo,
    dc: *const BitbltCoords,
    src: *const DibInfo,
    sc: *const BitbltCoords,
) {
    // SAFETY: as halftone_888.
    let (d, dc, s, sc) = unsafe { (&*dst, &*dc, &*src, &*sc) };
    let px = Px16::<false> { d, s };
    if !halftone_fast(dc, sc, &px, false) {
        halftone_ref(dc, sc, &px);
    }
}

/// `halftone_8` / `halftone_4` / `halftone_1`
///
/// # Safety
/// As halftone_888, both DIBs of `BPP` bits with tables of `color_table_size` entries.
unsafe fn halftone_pal<const BPP: usize>(
    dst: *const DibInfo,
    dc: *const BitbltCoords,
    src: *const DibInfo,
    sc: *const BitbltCoords,
) {
    // SAFETY: the function's contract.
    let (d, dc, s, sc) = unsafe { (&*dst, &*dc, &*src, &*sc) };
    // SAFETY: as above.
    let px = unsafe { PxPal::<BPP>::new(d, s) };
    if !halftone_fast(dc, sc, &px, false) {
        halftone_ref(dc, sc, &px);
    }
}

/// `halftone_8`
pub(crate) unsafe extern "C" fn halftone_8(
    dst: *const DibInfo,
    dc: *const BitbltCoords,
    src: *const DibInfo,
    sc: *const BitbltCoords,
) {
    // SAFETY: dibdrv contract.
    unsafe { halftone_pal::<8>(dst, dc, src, sc) }
}

/// `halftone_4`
pub(crate) unsafe extern "C" fn halftone_4(
    dst: *const DibInfo,
    dc: *const BitbltCoords,
    src: *const DibInfo,
    sc: *const BitbltCoords,
) {
    // SAFETY: dibdrv contract.
    unsafe { halftone_pal::<4>(dst, dc, src, sc) }
}

/// `halftone_1`
pub(crate) unsafe extern "C" fn halftone_1(
    dst: *const DibInfo,
    dc: *const BitbltCoords,
    src: *const DibInfo,
    sc: *const BitbltCoords,
) {
    // SAFETY: dibdrv contract.
    unsafe { halftone_pal::<1>(dst, dc, src, sc) }
}

/// The reference port of `halftone_888`, for tests and the bench.
pub fn halftone_888_ref(d: &DibInfo, dc: &BitbltCoords, s: &DibInfo, sc: &BitbltCoords) {
    halftone_ref(dc, sc, &Px888 { d, s });
}

/// The fast path without NEON, for tests and the bench.
pub fn halftone_888_scalar(d: &DibInfo, dc: &BitbltCoords, s: &DibInfo, sc: &BitbltCoords) {
    let px = Px888 { d, s };
    if !halftone_fast(dc, sc, &px, false) {
        halftone_ref(dc, sc, &px);
    }
}

/// The reference port of `halftone_24`, for tests.
pub fn halftone_24_ref(d: &DibInfo, dc: &BitbltCoords, s: &DibInfo, sc: &BitbltCoords) {
    halftone_ref(dc, sc, &Px24 { d, s });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fuzz find: a mirrored source at the end of the int range overflowed in a debug build.
    #[test]
    fn bounding_wraps_like_wine() {
        let r = bounding(i32::MAX, i32::MAX, -1, -1);
        assert_eq!((r.left, r.right), (i32::MAX, i32::MIN));
        assert_eq!((r.top, r.bottom), (i32::MAX, i32::MIN));
    }
}
