// Ported from Wine's dlls/win32u/dibdrv/primitives.c (Copyright 2011 Huw Davies); Copyright (C)
// 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! The palette primitives: every slot of `funcs_8` and `funcs_4`, and the last four
//! of `funcs_1` (`blend_rects_1`, `gradient_rect_1`, `create_dither_masks_1`; `halftone_1` is in
//! [`crate::halftone`]), bit-exact with Wine's (oracle tests). Same contract as
//! [`crate::prim32`] (the "dibdrv contract"). 4 bpp pixels are nibbles, high nibble first.
//!
//! Nearest colour. Wine's `rgb_to_pixel_colortable` scans the table for the first exact match,
//! else the first entry of the smallest squared distance; that is always the *first* index of the
//! minimum distance (an exact match is the minimum, 0). [`Nearest`] computes it branch-free:
//! the table is copied once per call into structure-of-arrays form, and each lookup takes the
//! minimum of `distance << 8 | index` over the entries (distance < 2^18, so the key fits in 32
//! bits and the smallest key is the smallest distance at the smallest index), a loop LLVM turns
//! into NEON `umin`s, 4 entries per instruction, instead of Wine's scalar early-exit scan. Skia
//! and Blend2D dropped indexed destinations (they only *read* palettes, through a 256-entry
//! decode table, which is what the `palette` helpers here do too); Core Graphics' indexed colour
//! spaces are likewise decode-only, so the encode side has no faster prior art that would still
//! give Wine's (and Windows GDI's) tie-breaking. Where Wine searches per pixel (`convert_to_4`,
//! `halftone_8/4/1`, gradients) a one-entry memo of the last colour skips the search on runs of
//! equal colours (exact: the same input gives the same index). Where Wine quantises through its
//! per-call 5-bit cache (`rgb_lookup_colortable`: `convert_to_8` from direct colour,
//! `blend_rects_8/4`), [`Lookup`] keeps that cache, per call on the stack like Wine's, never
//! global state, because its quantisation changes the result.
//!
//! Short colour tables (`color_table_size` < 1 << bpp, Wine's `biClrUsed`): entries at or past
//! the size are read as black ([`color_table_entries`]); Wine reads past its allocation there
//! (`blend_rects_*` index a destination table with any pixel value; `color_tables_match` compares
//! 1 << bpp entries).

use crate::color::{RopCodes, color_table_entries, dib_color_table, udiv};
use crate::prim1::{BAYER_16X16, em, filter_dibindex, rop_mask};
use crate::prim16::tri_n;
use crate::prim24::{kind_16, kind_32, rgb_of_16, rgb_of_32};
use crate::prim32::{
    blend_rgb, calc_offset, stretch_rop, triangle_coords, triangle_det, triangle_weights, vertices,
};
use crate::px::{p1, p4, p8, p16, p24, p32, s16, s32};
use crate::types::c::*;
use crate::types::*;
use crate::with_rop2;
use core::cell::Cell;
use core::mem::MaybeUninit;
use core::ptr;

#[inline(always)]
fn bytes<'a>(p: *mut u8, len: usize) -> &'a mut [u8] {
    // SAFETY: only called on destination rows inside the clipped rectangle (dibdrv contract);
    // no other reference to that row exists while the slice lives.
    unsafe { core::slice::from_raw_parts_mut(p, len) }
}

/// The palette index of pixel `pos` (from the row's first byte) of an 8, 4 or 1 bpp row.
///
/// # Safety
/// The pixel's byte is readable.
#[inline(always)]
pub(crate) unsafe fn index_at(sp: *const u8, bpp: usize, pos: usize) -> usize {
    // SAFETY: the function's contract.
    unsafe {
        match bpp {
            8 => *sp.add(pos) as usize,
            4 => {
                let b = *sp.add(pos / 2);
                (if pos & 1 != 0 { b & 0xf } else { b >> 4 }) as usize
            }
            _ => ((*sp.add(pos / 8) >> (7 - (pos & 7))) & 1) as usize,
        }
    }
}

// ------------------------------------------------------------------ nearest colour

/// `rgb_to_pixel_colortable` of one destination DIB (see the module notes).
pub(crate) struct Nearest {
    n: usize,
    r: [i32; 256],
    g: [i32; 256],
    b: [i32; 256],
    last: Cell<(u32, u32)>,
}

impl Nearest {
    /// The table `rgb_to_pixel_colortable(d, ...)` searches: the DIB's own `color_table_size`
    /// entries, else the default table of its depth.
    ///
    /// # Safety
    /// `d` is a <= 8 bpp DIB whose `color_table` (when non-null) has `color_table_size` entries.
    pub(crate) unsafe fn new(d: &DibInfo) -> Self {
        let t = dib_color_table(d);
        let size = if t.is_null() {
            0
        } else if d.color_table.is_null() {
            1usize << d.bit_count.clamp(0, 8)
        } else {
            d.color_table_size as usize
        };
        let n = size.min(256);
        let mut s = Nearest {
            n,
            r: [0; 256],
            g: [0; 256],
            b: [0; 256],
            last: Cell::new((u32::MAX, 0)),
        };
        if n > 0 {
            // SAFETY: the function's contract (`n` entries are inside the table).
            let t = unsafe { core::slice::from_raw_parts(t, n) };
            for (i, q) in t.iter().enumerate() {
                s.r[i] = q.red as i32;
                s.g[i] = q.green as i32;
                s.b[i] = q.blue as i32;
            }
        }
        s
    }

    /// The index of the nearest entry (the first one at the smallest distance).
    #[inline]
    pub(crate) fn get(&self, r: u8, g: u8, b: u8) -> u32 {
        let (r, g, b) = (r as i32, g as i32, b as i32);
        let n = self.n;
        let mut best = u32::MAX;
        for (i, ((&tr, &tg), &tb)) in self.r[..n]
            .iter()
            .zip(&self.g[..n])
            .zip(&self.b[..n])
            .enumerate()
        {
            let (dr, dg, db) = (r - tr, g - tg, b - tb);
            let key = ((dr * dr + dg * dg + db * db) as u32) << 8 | i as u32;
            best = best.min(key);
        }
        if n == 0 { 0 } else { best & 0xff }
    }

    /// [`Nearest::get`] with the one-entry memo of the last colour.
    #[inline]
    pub(crate) fn get_memo(&self, r: u8, g: u8, b: u8) -> u32 {
        let key = (r as u32) << 16 | (g as u32) << 8 | b as u32;
        let (k, v) = self.last.get();
        if k == key {
            return v;
        }
        let v = self.get(r, g, b);
        self.last.set((key, v));
        v
    }
}

/// Wine's `rgb_lookup_colortable` context: the nearest entry of each 5-5-5 cell (searched for the
/// cell's centre), filled on first use. One per call, like Wine's (36 KB on the stack).
pub(crate) struct Lookup<'a> {
    near: &'a Nearest,
    map: [MaybeUninit<u8>; 32768],
    valid: [u64; 512],
}

impl<'a> Lookup<'a> {
    pub(crate) fn new(near: &'a Nearest) -> Self {
        Lookup {
            near,
            map: [const { MaybeUninit::uninit() }; 32768],
            valid: [0; 512],
        }
    }

    /// `rgb_lookup_colortable`
    #[inline]
    pub(crate) fn get(&mut self, r: u32, g: u32, b: u32) -> u8 {
        let pos = ((((r & 0xf8) >> 3) | ((g & 0xf8) << 2) | ((b & 0xf8) << 7)) & 0x7fff) as usize;
        let (w, m) = (pos / 64, 1u64 << (pos % 64));
        if self.valid[w] & m == 0 {
            self.valid[w] |= m;
            let v = self.near.get(
                ((r & 0xf8) | 4) as u8,
                ((g & 0xf8) | 4) as u8,
                ((b & 0xf8) | 4) as u8,
            ) as u8;
            self.map[pos] = MaybeUninit::new(v);
        }
        // SAFETY: the valid bit is set only together with the write above.
        unsafe { self.map[pos].assume_init() }
    }
}

/// Wine's `color_tables_match` (two own tables compared over 1 << bpp entries, entries past a
/// table's size read as black; two default tables match).
///
/// # Safety
/// Both are palette DIBs whose own tables have `color_table_size` entries.
unsafe fn color_tables_match(d: &DibInfo, s: &DibInfo) -> bool {
    if d.color_table.is_null() || s.color_table.is_null() {
        return d.color_table.is_null() && s.color_table.is_null();
    }
    let n = 1usize << d.bit_count.clamp(0, 8);
    // SAFETY: the function's contract.
    let (a, b) = unsafe { (color_table_entries(d, n), color_table_entries(s, n)) };
    a[..n] == b[..n]
}

// ------------------------------------------------------------------ 8 bpp: fills, lines, patterns

/// `solid_rects_8`
pub(crate) unsafe extern "C" fn solid_rects_8(
    dib: *const DibInfo,
    num: i32,
    rc: *const Rect,
    and: u32,
    xor: u32,
) {
    // SAFETY: dibdrv contract (`num` rectangles, each clipped to the DIB).
    unsafe {
        let d = &*dib;
        let (a, x) = (and as u8, xor as u8);
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut p = p8(d, r.left, r.top);
            let w = (r.right - r.left).max(0) as usize;
            for _ in r.top..r.bottom {
                let line = bytes(p, w);
                if and != 0 {
                    for v in line.iter_mut() {
                        *v = (*v & a) ^ x;
                    }
                } else {
                    line.fill(x);
                }
                p = p.wrapping_offset(d.stride as isize);
            }
        }
    }
}

/// `solid_line_8`
pub(crate) unsafe extern "C" fn solid_line_8(
    dib: *const DibInfo,
    start: *const Point,
    params: *const LineParams,
    and: u32,
    xor: u32,
) {
    // SAFETY: dibdrv contract (the line was clipped so every step stays inside the DIB).
    unsafe {
        let d = &*dib;
        let p = &*params;
        let mut ptr = p8(d, (*start).x, (*start).y);
        let mut err = p.err_start;
        let v = d.stride.wrapping_mul(p.y_inc) as isize;
        let h = p.x_inc as isize;
        let (major, minor) = if p.x_major != 0 { (h, v) } else { (v, h) };
        let (a, x) = (and as u8, xor as u8);
        for _ in 0..p.length {
            *ptr = (*ptr & a) ^ x;
            if err.wrapping_add(p.bias) > 0 {
                ptr = ptr.wrapping_offset(minor);
                err = err.wrapping_add(p.err_add_1);
            } else {
                err = err.wrapping_add(p.err_add_2);
            }
            ptr = ptr.wrapping_offset(major);
        }
    }
}

/// `pattern_rects_8`
pub(crate) unsafe extern "C" fn pattern_rects_8(
    dib: *const DibInfo,
    num: i32,
    rc: *const Rect,
    origin: *const Point,
    brush: *const DibInfo,
    bits: *const RopMaskBits,
) {
    // SAFETY: dibdrv contract; `bits` holds the brush-sized and/xor (or xor only) pixel arrays.
    unsafe {
        let d = &*dib;
        let b = &*brush;
        let bits = &*bits;
        let bs = b.stride as isize;
        let (bw, bh) = (b.width, b.height);
        let xor0 = bits.xor as *const u8;
        let and0 = bits.and as *const u8;
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let ox = calc_offset(r.left, bw, (*origin).x);
            let mut oy = calc_offset(r.top, bh, (*origin).y);
            let w = (r.right - r.left).max(0) as usize;
            let mut start = p8(d, r.left, r.top);
            let mut start_xor = xor0.wrapping_offset(oy as isize * bs);
            if !and0.is_null() {
                let mut start_and = and0.wrapping_offset(oy as isize * bs);
                for _ in r.top..r.bottom {
                    let mut bx = ox;
                    for v in bytes(start, w).iter_mut() {
                        *v = (*v & *start_and.offset(bx as isize)) ^ *start_xor.offset(bx as isize);
                        bx += 1;
                        if bx == bw {
                            bx = 0;
                        }
                    }
                    oy += 1;
                    if oy == bh {
                        start_and = and0;
                        start_xor = xor0;
                        oy = 0;
                    } else {
                        start_and = start_and.wrapping_offset(bs);
                        start_xor = start_xor.wrapping_offset(bs);
                    }
                    start = start.wrapping_offset(d.stride as isize);
                }
            } else {
                let w = w as i32;
                for _ in r.top..r.bottom {
                    let (mut x, mut bx) = (0, ox);
                    while x < w {
                        let len = (w - x).min(bw - bx);
                        ptr::copy_nonoverlapping(
                            start_xor.offset(bx as isize),
                            start.offset(x as isize),
                            len.max(0) as usize,
                        );
                        x += len.max(1);
                        bx = 0;
                    }
                    start_xor = start_xor.wrapping_offset(bs);
                    oy += 1;
                    if oy == bh {
                        start_xor = xor0;
                        oy = 0;
                    }
                    start = start.wrapping_offset(d.stride as isize);
                }
            }
        }
    }
}

/// `copy_rect_8`
pub(crate) unsafe extern "C" fn copy_rect_8(
    dst: *const DibInfo,
    rc: *const Rect,
    src: *const DibInfo,
    origin: *const Point,
    rop2: i32,
    overlap: i32,
) {
    // SAFETY: dibdrv contract (both rectangles inside their DIBs; `dst` and `src` may be the same
    // bitmap, then `overlap` says which way to walk).
    unsafe {
        let (d, s, r, o) = (&*dst, &*src, *rc, *origin);
        let (mut dp, mut sp, ds, ss) = if overlap & OVERLAP_BELOW != 0 {
            (
                p8(d, r.left, r.bottom - 1),
                p8(s, o.x, o.y + r.bottom - r.top - 1) as *const u8,
                -(d.stride as isize),
                -(s.stride as isize),
            )
        } else {
            (
                p8(d, r.left, r.top),
                p8(s, o.x, o.y) as *const u8,
                d.stride as isize,
                s.stride as isize,
            )
        };
        let w = (r.right - r.left).max(0) as usize;
        if rop2 == R2_COPYPEN {
            for _ in r.top..r.bottom {
                ptr::copy(sp, dp, w);
                dp = dp.wrapping_offset(ds);
                sp = sp.wrapping_offset(ss);
            }
            return;
        }
        let rev = overlap & OVERLAP_RIGHT != 0;
        with_rop2!(rop2, f => {
            for _ in r.top..r.bottom {
                if rev {
                    for x in (0..w).rev() {
                        *dp.add(x) = f(*dp.add(x) as u32, *sp.add(x) as u32) as u8;
                    }
                } else {
                    for x in 0..w {
                        *dp.add(x) = f(*dp.add(x) as u32, *sp.add(x) as u32) as u8;
                    }
                }
                dp = dp.wrapping_offset(ds);
                sp = sp.wrapping_offset(ss);
            }
        });
    }
}

// ------------------------------------------------------------------ 8 bpp: blends, gradients

/// `blend_rects_8`
pub(crate) unsafe extern "C" fn blend_rects_8(
    dst: *const DibInfo,
    num: i32,
    rc: *const Rect,
    src: *const DibInfo,
    offset: *const Point,
    blend: BlendFunction,
) {
    // SAFETY: dibdrv contract (a 32 bpp source covering every rectangle + offset).
    unsafe {
        let (d, s, off) = (&*dst, &*src, *offset);
        let table = color_table_entries(d, 256);
        let near = Nearest::new(d);
        let mut lk = Lookup::new(&near);
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut sp = p32(s, r.left + off.x, r.top + off.y) as *const u32;
            let mut dp = p8(d, r.left, r.top);
            let w = (r.right - r.left).max(0) as usize;
            for _ in r.top..r.bottom {
                let sl = core::slice::from_raw_parts(sp, w);
                for (v, &sv) in bytes(dp, w).iter_mut().zip(sl) {
                    let q = table[*v as usize];
                    let val = blend_rgb(q.red as u32, q.green as u32, q.blue as u32, sv, blend);
                    *v = lk.get(val >> 16, val >> 8, val);
                }
                dp = dp.wrapping_offset(d.stride as isize);
                sp = sp.wrapping_offset(s32(s));
            }
        }
    }
}

static BAYER_8X8: [[u8; 8]; 8] = [
    [0, 32, 8, 40, 2, 34, 10, 42],
    [48, 16, 56, 24, 50, 18, 58, 26],
    [12, 44, 4, 36, 14, 46, 6, 38],
    [60, 28, 52, 20, 62, 30, 54, 22],
    [3, 35, 11, 43, 1, 33, 9, 41],
    [51, 19, 59, 27, 49, 17, 57, 25],
    [15, 47, 7, 39, 13, 45, 5, 37],
    [63, 31, 55, 23, 61, 29, 53, 21],
];

/// One component of `gradient_rgb_8`: C's unsigned interpolation `/ len / 128`, plus the 16x16
/// Bayer threshold, `/ 256`, stored in a `BYTE`.
#[inline(always)]
fn g8(c0: u16, c1: u16, pos: u32, len: u32, bayer: u8) -> u8 {
    let n = (c0 as u32)
        .wrapping_mul(len.wrapping_sub(pos))
        .wrapping_add((c1 as u32).wrapping_mul(pos));
    ((udiv(n, len) / 128).wrapping_add(bayer as u32) / 256) as u8
}

/// `gradient_rgb_8`: the palette index (`rgb_to_pixel_colortable` of `r * 127`, ... truncated to
/// bytes, as the `BYTE` parameters do).
#[inline(always)]
fn gradient_rgb_8(near: &Nearest, v: &[TriVertex; 3], pos: u32, len: u32, x: u32, y: u32) -> u32 {
    let b = BAYER_16X16[(y & 15) as usize][(x & 15) as usize];
    let r = g8(v[0].red, v[1].red, pos, len, b);
    let g = g8(v[0].green, v[1].green, pos, len, b);
    let bl = g8(v[0].blue, v[1].blue, pos, len, b);
    near.get_memo(
        r.wrapping_mul(127),
        g.wrapping_mul(127),
        bl.wrapping_mul(127),
    )
}

/// `gradient_triangle_8`
#[inline(always)]
fn gradient_triangle_8(near: &Nearest, v: &[TriVertex; 3], x: i32, y: i32, det: i32) -> u32 {
    let (l1, l2) = triangle_weights(v, x, y);
    let b = BAYER_16X16[(y & 15) as usize][(x & 15) as usize] as i64;
    let c = |c: [u16; 3]| ((tri_n(c, l1, l2, det) / 128).wrapping_add(b) / 256) as u8;
    near.get_memo(
        c([v[0].red, v[1].red, v[2].red]).wrapping_mul(127),
        c([v[0].green, v[1].green, v[2].green]).wrapping_mul(127),
        c([v[0].blue, v[1].blue, v[2].blue]).wrapping_mul(127),
    )
}

/// `gradient_rect_8`
pub(crate) unsafe extern "C" fn gradient_rect_8(
    dib: *const DibInfo,
    rc: *const Rect,
    v: *const TriVertex,
    mode: i32,
) -> i32 {
    // SAFETY: dibdrv contract (`rc` clipped to the DIB; `v` has 2 or, for triangles, 3 vertices).
    unsafe {
        let (d, rc) = (&*dib, &*rc);
        let v = vertices(v, mode);
        let near = Nearest::new(d);
        let mut p = p8(d, rc.left, rc.top);
        let w = (rc.right - rc.left).max(0) as usize;
        let st = d.stride as isize;
        match mode {
            GRADIENT_FILL_RECT_H => {
                let mut y = rc.top;
                while y < rc.top.wrapping_add(16).min(rc.bottom) {
                    for (i, o) in bytes(p, w).iter_mut().enumerate() {
                        let x = rc.left + i as i32;
                        *o = gradient_rgb_8(
                            &near,
                            &v,
                            x.wrapping_sub(v[0].x) as u32,
                            v[1].x.wrapping_sub(v[0].x) as u32,
                            x as u32,
                            y as u32,
                        ) as u8;
                    }
                    y += 1;
                    p = p.wrapping_offset(st);
                }
                while y < rc.bottom {
                    ptr::copy_nonoverlapping(p.wrapping_offset(-16 * st), p, w);
                    y += 1;
                    p = p.wrapping_offset(st);
                }
            }
            GRADIENT_FILL_RECT_V => {
                for y in rc.top..rc.bottom {
                    let vals = grad_v_values(&near, &v, y);
                    for (i, o) in bytes(p, w).iter_mut().enumerate() {
                        *o = vals[((rc.left + i as i32) & 15) as usize];
                    }
                    p = p.wrapping_offset(st);
                }
            }
            GRADIENT_FILL_TRIANGLE => {
                let det = triangle_det(&v);
                if det == 0 {
                    return 0;
                }
                for y in rc.top..rc.bottom {
                    let (left, right) = triangle_coords(&v, rc, y);
                    for x in left..right {
                        *p.offset((x - rc.left) as isize) =
                            gradient_triangle_8(&near, &v, x, y, det) as u8;
                    }
                    p = p.wrapping_offset(st);
                }
            }
            _ => {}
        }
        1
    }
}

/// The 16 `GRADIENT_FILL_RECT_V` values of row `y` (one per Bayer column).
#[inline(always)]
fn grad_v_values(near: &Nearest, v: &[TriVertex; 3], y: i32) -> [u8; 16] {
    core::array::from_fn(|x| {
        gradient_rgb_8(
            near,
            v,
            y.wrapping_sub(v[0].y) as u32,
            v[1].y.wrapping_sub(v[0].y) as u32,
            x as u32,
            y as u32,
        ) as u8
    })
}

// ------------------------------------------------------------------ 8 bpp: masks, glyphs, pixels

/// The two colours of a 1 bpp mask source as destination indexes (`FILTER_DIBINDEX` of the
/// nearest entry), truncated to a byte like Wine's `BYTE dst_colors[2]`.
///
/// # Safety
/// `s` is a 1 bpp DIB and `d` a palette DIB (tables of `color_table_size` entries).
unsafe fn mask_colors(d: &DibInfo, s: &DibInfo) -> [u8; 2] {
    // SAFETY: the function's contract.
    let (t, near) = unsafe { (color_table_entries(s, 2), Nearest::new(d)) };
    core::array::from_fn(|i| filter_dibindex(t[i], near.get(t[i].red, t[i].green, t[i].blue)) as u8)
}

/// `mask_rect_8`: a 1 bpp source through its two colours and a ROP2 (Wine's unrolled loop does
/// the same per pixel; the source bit position starts at `origin.x & 7`, like Wine's).
pub(crate) unsafe extern "C" fn mask_rect_8(
    dst: *const DibInfo,
    rc: *const Rect,
    src: *const DibInfo,
    origin: *const Point,
    rop2: i32,
) {
    // SAFETY: dibdrv contract (`src` is 1 bpp and covers `origin` + the rectangle).
    unsafe {
        let (d, s, r, o) = (&*dst, &*src, *rc, *origin);
        let colors = mask_colors(d, s);
        let mut dp = p8(d, r.left, r.top);
        let mut sp = p1(s, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        let pos0 = (o.x & 7) as usize;
        with_rop2!(rop2, f => {
            for _ in r.top..r.bottom {
                for (x, v) in bytes(dp, w).iter_mut().enumerate() {
                    let pos = pos0 + x;
                    let c = colors[((*sp.add(pos / 8) >> (7 - (pos & 7))) & 1) as usize];
                    *v = f(*v as u32, c as u32) as u8;
                }
                dp = dp.wrapping_offset(d.stride as isize);
                sp = sp.wrapping_offset(s.stride as isize);
            }
        });
    }
}

/// `draw_glyph_8`: no antialiasing, coverage >= 16 writes the text index.
pub(crate) unsafe extern "C" fn draw_glyph_8(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    _ranges: *const IntensityRange,
) {
    // SAFETY: dibdrv contract (`glyph` is an 8 bpp coverage map covering the rectangle).
    unsafe {
        let (d, r, g, o) = (&*dib, *rc, &*glyph, *origin);
        let mut dp = p8(d, r.left, r.top);
        let mut gp = p8(g, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        for _ in r.top..r.bottom {
            let cov = core::slice::from_raw_parts(gp, w);
            for (v, &c) in bytes(dp, w).iter_mut().zip(cov) {
                if c >= 16 {
                    *v = text_pixel as u8;
                }
            }
            dp = dp.wrapping_offset(d.stride as isize);
            gp = gp.wrapping_offset(g.stride as isize);
        }
    }
}

/// `get_pixel_8`
pub(crate) unsafe extern "C" fn get_pixel_8(dib: *const DibInfo, x: i32, y: i32) -> u32 {
    // SAFETY: dibdrv contract (the point is inside the DIB).
    unsafe { *p8(&*dib, x, y) as u32 }
}

/// `create_rop_masks_8`: the 8x8 and/xor pattern of a hatch brush.
pub(crate) unsafe extern "C" fn create_rop_masks_8(
    dib: *const DibInfo,
    hatch: *const u8,
    fg: *const RopMask,
    bg: *const RopMask,
    bits: *mut RopMaskBits,
) {
    // SAFETY: dibdrv contract (`dib` is the 8x8 brush DIB, `bits` its and/xor buffers).
    unsafe {
        let d = &*dib;
        let (fg, bg) = (*fg, *bg);
        let mut and = (*bits).and as *mut u8;
        let mut xor = (*bits).xor as *mut u8;
        for y in 0..8 {
            let h = *hatch.add(y);
            for x in 0..8 {
                let m = if h & (0x80 >> x) != 0 { fg } else { bg };
                *and.add(x) = m.and as u8;
                *xor.add(x) = m.xor as u8;
            }
            and = and.wrapping_offset(d.stride as isize);
            xor = xor.wrapping_offset(d.stride as isize);
        }
    }
}

/// The ordered-dither pixel of `create_dither_masks_8/4` at (x, y): the 3x3x3 cube cell of the
/// colour plus the 8x8 Bayer threshold, through Wine's `mapping` to the default table.
#[inline(always)]
fn dither_pixel(mapping: &[u8; 27], color: u32, x: usize, y: usize) -> u32 {
    let b8 = BAYER_8X8[y][x] as u32;
    let c = |v: u32| ((v & 0xff).div_ceil(2) + b8) / 64;
    let (r, g, b) = (c(color), c(color >> 8), c(color >> 16));
    mapping[(r * 9 + g * 3 + b) as usize] as u32
}

/// `create_dither_masks_8`
pub(crate) unsafe extern "C" fn create_dither_masks_8(
    dib: *const DibInfo,
    rop2: i32,
    color: u32,
    bits: *mut RopMaskBits,
) {
    static MAPPING: [u8; 27] = [
        0, 4, 252, 2, 6, 224, 250, 184, 254, 1, 5, 196, 3, 248, 228, 60, 188, 244, 249, 135, 253,
        39, 167, 231, 251, 191, 255,
    ];
    // SAFETY: dibdrv contract (`dib` is the 8x8 brush DIB, `bits` its and/xor buffers).
    unsafe {
        let d = &*dib;
        let c = RopCodes::new(rop2);
        let mut and = (*bits).and as *mut u8;
        let mut xor = (*bits).xor as *mut u8;
        for y in 0..8 {
            for x in 0..8 {
                let p = dither_pixel(&MAPPING, color, x, y);
                *and.add(x) = ((p & c.a1) ^ c.a2) as u8;
                *xor.add(x) = ((p & c.x1) ^ c.x2) as u8;
            }
            and = and.wrapping_offset(d.stride as isize);
            xor = xor.wrapping_offset(d.stride as isize);
        }
    }
}

// ------------------------------------------------------------------ format conversion

/// The source side of `convert_to_8/4`: a source pixel's `(r, g, b)` for the direct-colour
/// formats (32/24/16 bpp), `None` for palette sources.
///
/// # Safety
/// dibdrv contract for `convert_to`.
#[inline(always)]
unsafe fn direct_rows(
    s: &DibInfo,
    sr: &Rect,
    w: usize,
    h: i32,
    mut put_row: impl FnMut(&mut dyn FnMut(usize) -> (u32, u32, u32)),
) -> bool {
    // SAFETY: the function's contract.
    unsafe {
        match s.bit_count {
            32 => {
                let k = kind_32(s);
                let mut sp = p32(s, sr.left, sr.top) as *const u32;
                for _ in 0..h {
                    let sl = core::slice::from_raw_parts(sp, w);
                    put_row(&mut |x| rgb_of_32(s, k, sl[x]));
                    sp = sp.wrapping_offset(s32(s));
                }
            }
            24 => {
                let mut sp = p24(s, sr.left, sr.top) as *const u8;
                for _ in 0..h {
                    let sl = core::slice::from_raw_parts(sp, w * 3);
                    put_row(&mut |x| {
                        (sl[x * 3 + 2] as u32, sl[x * 3 + 1] as u32, sl[x * 3] as u32)
                    });
                    sp = sp.wrapping_offset(s.stride as isize);
                }
            }
            16 => {
                let k = kind_16(s);
                let mut sp = p16(s, sr.left, sr.top) as *const u16;
                for _ in 0..h {
                    let sl = core::slice::from_raw_parts(sp, w);
                    put_row(&mut |x| rgb_of_16(s, k, sl[x] as u32));
                    sp = sp.wrapping_offset(s16(s));
                }
            }
            _ => return false,
        }
        true
    }
}

/// A palette source: its first pixel row, the bit offset of `sr.left` in it and its depth.
#[inline(always)]
fn pal_src(s: &DibInfo, sr: &Rect) -> (*const u8, usize, usize) {
    match s.bit_count {
        8 => (p8(s, sr.left, sr.top) as *const u8, 0, 8),
        4 => (
            p4(s, sr.left, sr.top) as *const u8,
            ((s.rect.left + sr.left) & 1) as usize,
            4,
        ),
        _ => (
            p1(s, sr.left, sr.top) as *const u8,
            ((s.rect.left + sr.left) & 7) as usize,
            1,
        ),
    }
}

/// A palette source's colours as destination indexes: the nearest entry of each, through
/// `FILTER_DIBINDEX` for 1 bpp sources (Wine filters only those).
///
/// # Safety
/// Both are palette DIBs with tables of `color_table_size` entries.
unsafe fn pal_map(d: &DibInfo, s: &DibInfo) -> [u8; 256] {
    let n = 1usize << s.bit_count.clamp(0, 8);
    // SAFETY: the function's contract.
    let (t, near) = unsafe { (color_table_entries(s, n), Nearest::new(d)) };
    let mut out = [0u8; 256];
    for (o, q) in out.iter_mut().zip(&t).take(n) {
        let v = near.get(q.red, q.green, q.blue);
        *o = if s.bit_count == 1 {
            filter_dibindex(*q, v)
        } else {
            v
        } as u8;
    }
    out
}

/// `memcpy` of whole palette rows (`row_bytes` each), padding zeroed (Wine's matching-table paths).
///
/// # Safety
/// dibdrv contract for `convert_to`.
unsafe fn copy_rows(
    d: &DibInfo,
    mut sp: *const u8,
    s: &DibInfo,
    row_bytes: usize,
    h: i32,
    pad: usize,
) {
    // SAFETY: the function's contract.
    unsafe {
        let mut dp = d
            .bits
            .ptr
            .wrapping_offset(d.rect.top as isize * d.stride as isize);
        dp = dp.wrapping_offset((d.rect.left * d.bit_count / 8) as isize);
        if s.stride > 0 && s.stride == d.stride && pad == 0 {
            ptr::copy_nonoverlapping(sp, dp, h.max(0) as usize * s.stride as usize);
            return;
        }
        for _ in 0..h {
            ptr::copy_nonoverlapping(sp, dp, row_bytes);
            if pad != 0 {
                ptr::write_bytes(dp.add(row_bytes), 0, pad);
            }
            dp = dp.wrapping_offset(d.stride as isize);
            sp = sp.wrapping_offset(s.stride as isize);
        }
    }
}

/// `convert_to_8` (Wine ignores `dither` here)
pub(crate) unsafe extern "C" fn convert_to_8(
    dst: *mut DibInfo,
    src: *const DibInfo,
    sr: *const Rect,
    _dither: i32,
) {
    // SAFETY: dibdrv contract (`dst` is a fresh 8 bpp DIB at least as big as `sr`, `src` covers
    // `sr`, colour tables hold `color_table_size` entries).
    unsafe {
        let (d, s, sr) = (&*dst, &*src, &*sr);
        let w = (sr.right - sr.left).max(0) as usize;
        let h = (sr.bottom - sr.top).max(0);
        let pad = ((d.width.wrapping_add(3) & !3) - w as i32).max(0) as usize;
        let mut dp = p8(d, 0, 0);
        let ds = d.stride as isize;
        let near = Nearest::new(d);
        let mut lk = Lookup::new(&near);
        let direct = direct_rows(s, sr, w, h, |px| {
            let line = bytes(dp, w + pad);
            for (x, o) in line[..w].iter_mut().enumerate() {
                let (r, g, b) = px(x);
                *o = lk.get(r, g, b);
            }
            line[w..].fill(0);
            dp = dp.wrapping_offset(ds);
        });
        if direct || !matches!(s.bit_count, 8 | 4 | 1) {
            return;
        }
        if s.bit_count == 8 && color_tables_match(d, s) {
            copy_rows(d, p8(s, sr.left, sr.top), s, w, h, pad);
            return;
        }
        let map = pal_map(d, s);
        let (mut sp, pos0, bpp) = pal_src(s, sr);
        for _ in 0..h {
            let line = bytes(dp, w + pad);
            for (x, o) in line[..w].iter_mut().enumerate() {
                *o = map[index_at(sp, bpp, pos0 + x)];
            }
            line[w..].fill(0);
            dp = dp.wrapping_offset(ds);
            sp = sp.wrapping_offset(s.stride as isize);
        }
    }
}

// ------------------------------------------------------------------ 8 bpp: StretchBlt rows

/// `stretch_row_8`
pub(crate) unsafe extern "C" fn stretch_row_8(
    dst: *const DibInfo,
    dst_start: *const Point,
    src: *const DibInfo,
    src_start: *const Point,
    params: *const StretchParams,
    mode: i32,
    keep_dst: i32,
) {
    // SAFETY: dibdrv contract (the row's steps stay inside both DIBs).
    unsafe {
        let p = &*params;
        let mut dp = p8(&*dst, (*dst_start).x, (*dst_start).y);
        let mut sp = p8(&*src, (*src_start).x, (*src_start).y) as *const u8;
        let mut err = p.err_start;
        let codes = RopCodes::new(stretch_rop(mode));
        let plain = mode == STRETCH_DELETESCANS || keep_dst == 0;
        for _ in 0..p.length {
            *dp = if plain {
                *sp
            } else {
                codes.apply(*dp as u32, *sp as u32) as u8
            };
            dp = dp.wrapping_offset(p.dst_inc as isize);
            if err > 0 {
                sp = sp.wrapping_offset(p.src_inc as isize);
                err = err.wrapping_add(p.err_add_1);
            } else {
                err = err.wrapping_add(p.err_add_2);
            }
        }
    }
}

/// `shrink_row_8`
pub(crate) unsafe extern "C" fn shrink_row_8(
    dst: *const DibInfo,
    dst_start: *const Point,
    src: *const DibInfo,
    src_start: *const Point,
    params: *const StretchParams,
    mode: i32,
    keep_dst: i32,
) {
    // SAFETY: dibdrv contract.
    unsafe {
        let p = &*params;
        let mut dp = p8(&*dst, (*dst_start).x, (*dst_start).y);
        let mut sp = p8(&*src, (*src_start).x, (*src_start).y) as *const u8;
        let mut err = p.err_start;
        if mode == STRETCH_DELETESCANS {
            for _ in 0..p.length {
                *dp = *sp;
                sp = sp.wrapping_offset(p.src_inc as isize);
                if err > 0 {
                    dp = dp.wrapping_offset(p.dst_inc as isize);
                    err = err.wrapping_add(p.err_add_1);
                } else {
                    err = err.wrapping_add(p.err_add_2);
                }
            }
            return;
        }
        let codes = RopCodes::new(stretch_rop(mode));
        let init: u8 = if mode == STRETCH_ANDSCANS { 0xff } else { 0 };
        let mut new_pix = true;
        for _ in 0..p.length {
            if new_pix && keep_dst == 0 {
                *dp = init;
            }
            *dp = codes.apply(*dp as u32, *sp as u32) as u8;
            new_pix = false;
            sp = sp.wrapping_offset(p.src_inc as isize);
            if err > 0 {
                dp = dp.wrapping_offset(p.dst_inc as isize);
                new_pix = true;
                err = err.wrapping_add(p.err_add_1);
            } else {
                err = err.wrapping_add(p.err_add_2);
            }
        }
    }
}

// ------------------------------------------------------------------ 4 bpp

/// `do_rop_8`
///
/// # Safety
/// `p` is a valid byte.
#[inline(always)]
unsafe fn rop(p: *mut u8, and: u8, xor: u8) {
    // SAFETY: the function's contract.
    unsafe { *p = (*p & and) ^ xor };
}

/// `solid_rects_4`
pub(crate) unsafe extern "C" fn solid_rects_4(
    dib: *const DibInfo,
    num: i32,
    rc: *const Rect,
    and: u32,
    xor: u32,
) {
    // SAFETY: dibdrv contract (`num` rectangles, each clipped to the DIB).
    unsafe {
        let d = &*dib;
        let ba = ((and & 0xf) | ((and << 4) & 0xf0)) as u8;
        let bx = ((xor & 0xf) | ((xor << 4) & 0xf0)) as u8;
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let left = d.rect.left + r.left;
            let right = d.rect.left + r.right;
            let mut start = p4(d, r.left, r.top);
            for _ in r.top..r.bottom {
                let mut p = start;
                if and != 0 {
                    if left & 1 != 0 {
                        rop(p, ba | 0xf0, bx & 0x0f);
                        p = p.add(1);
                    }
                    let n = (((right & !1) - ((left + 1) & !1)) / 2).max(0) as usize;
                    for v in bytes(p, n).iter_mut() {
                        *v = (*v & ba) ^ bx;
                    }
                    if right & 1 != 0 {
                        rop(p.add(n), ba | 0x0f, bx & 0xf0);
                    }
                } else {
                    let n = ((right - ((left + 1) & !1)) / 2).max(0) as usize;
                    if left & 1 != 0 {
                        rop(p, 0xf0, bx & 0x0f);
                        p = p.add(1);
                    }
                    ptr::write_bytes(p, bx, n);
                    if right & 1 != 0 {
                        rop(p.add(n), 0x0f, bx & 0xf0);
                    }
                }
                start = start.wrapping_offset(d.stride as isize);
            }
        }
    }
}

/// `pixel_masks_4[x % 2]`
#[inline(always)]
fn nib(x: i32) -> u8 {
    if x % 2 != 0 { 0x0f } else { 0xf0 }
}

/// `solid_line_4`
pub(crate) unsafe extern "C" fn solid_line_4(
    dib: *const DibInfo,
    start: *const Point,
    params: *const LineParams,
    and: u32,
    xor: u32,
) {
    // SAFETY: dibdrv contract (the line was clipped so every step stays inside the DIB).
    unsafe {
        let d = &*dib;
        let p = &*params;
        let mut ptr = p4(d, (*start).x, (*start).y);
        let mut err = p.err_start;
        let mut x = d.rect.left + (*start).x;
        let a = ((and & 0x0f) | ((and << 4) & 0xf0)) as u8;
        let xr = ((xor & 0x0f) | ((xor << 4) & 0xf0)) as u8;
        let vstep = d.stride.wrapping_mul(p.y_inc) as isize;
        let step_x = |ptr: &mut *mut u8, x: &mut i32| {
            if *x / 2 != x.wrapping_add(p.x_inc) / 2 {
                *ptr = ptr.wrapping_offset(p.x_inc as isize);
            }
            *x = x.wrapping_add(p.x_inc);
        };
        for _ in 0..p.length {
            rop_mask(ptr, a, xr, nib(x));
            if p.x_major != 0 {
                if err.wrapping_add(p.bias) > 0 {
                    ptr = ptr.wrapping_offset(vstep);
                    err = err.wrapping_add(p.err_add_1);
                } else {
                    err = err.wrapping_add(p.err_add_2);
                }
                step_x(&mut ptr, &mut x);
            } else {
                if err.wrapping_add(p.bias) > 0 {
                    step_x(&mut ptr, &mut x);
                    err = err.wrapping_add(p.err_add_1);
                } else {
                    err = err.wrapping_add(p.err_add_2);
                }
                ptr = ptr.wrapping_offset(vstep);
            }
        }
    }
}

/// `pattern_rects_4`
pub(crate) unsafe extern "C" fn pattern_rects_4(
    dib: *const DibInfo,
    num: i32,
    rc: *const Rect,
    origin: *const Point,
    brush: *const DibInfo,
    bits: *const RopMaskBits,
) {
    // SAFETY: dibdrv contract; `bits` holds the brush-sized and/xor (or xor only) pixel arrays.
    unsafe {
        let d = &*dib;
        let b = &*brush;
        let bits = &*bits;
        let bs = b.stride as isize;
        let (bw, bh) = (b.width, b.height);
        let xor0 = bits.xor as *const u8;
        let and0 = bits.and as *const u8;
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let ox = calc_offset(r.left, bw, (*origin).x);
            let mut oy = calc_offset(r.top, bh, (*origin).y);
            let left = d.rect.left + r.left;
            let right = d.rect.left + r.right;
            let mut start = p4(d, r.left, r.top);
            let mut start_xor = xor0.wrapping_offset(oy as isize * bs);
            let mut start_and = if and0.is_null() {
                ptr::null()
            } else {
                and0.wrapping_offset(oy as isize * bs)
            };
            for _ in r.top..r.bottom {
                let mut bx = ox;
                let mut xp = start_xor.wrapping_offset((bx / 2) as isize);
                let mut ap = start_and.wrapping_offset((bx / 2) as isize);
                let mut p = start;
                for x in left..right {
                    if !and0.is_null() {
                        let (a, xr) = if x & 1 != 0 {
                            if bx & 1 != 0 {
                                let v = (*ap | 0xf0, *xp & 0x0f);
                                ap = ap.add(1);
                                xp = xp.add(1);
                                v
                            } else {
                                ((*ap >> 4) | 0xf0, (*xp >> 4) & 0x0f)
                            }
                        } else if bx & 1 != 0 {
                            let v = ((*ap << 4) | 0x0f, (*xp << 4) & 0xf0);
                            ap = ap.add(1);
                            xp = xp.add(1);
                            v
                        } else {
                            (*ap | 0x0f, *xp & 0xf0)
                        };
                        rop(p, a, xr);
                    } else if x & 1 != 0 {
                        let xr = if bx & 1 != 0 {
                            let v = *xp & 0x0f;
                            xp = xp.add(1);
                            v
                        } else {
                            (*xp >> 4) & 0x0f
                        };
                        rop(p, 0xf0, xr);
                    } else {
                        let xr = if bx & 1 != 0 {
                            let v = (*xp << 4) & 0xf0;
                            xp = xp.add(1);
                            v
                        } else {
                            *xp & 0xf0
                        };
                        rop(p, 0x0f, xr);
                    }
                    if x & 1 != 0 {
                        p = p.add(1);
                    }
                    bx += 1;
                    if bx == bw {
                        bx = 0;
                        ap = start_and;
                        xp = start_xor;
                    }
                }
                oy += 1;
                if oy == bh {
                    start_and = and0;
                    start_xor = xor0;
                    oy = 0;
                } else {
                    start_and = start_and.wrapping_offset(bs);
                    start_xor = start_xor.wrapping_offset(bs);
                }
                start = start.wrapping_offset(d.stride as isize);
            }
        }
    }
}

/// `do_rop_codes_line_4` / `do_rop_codes_line_rev_4` with the ROP2 as a byte closure.
///
/// # Safety
/// `len` pixels from nibble `dx` (0/1) of `dst` and `sx` of `src` are inside their rows.
#[inline(always)]
unsafe fn rop_line_4(
    mut dst: *mut u8,
    mut dx: i32,
    mut src: *const u8,
    mut sx: i32,
    len: i32,
    rev: bool,
    g: impl Fn(u8, u8) -> u8 + Copy,
) {
    // SAFETY: the function's contract.
    unsafe {
        if !rev {
            for _ in 0..len {
                if dx & 1 != 0 {
                    let sv = if sx & 1 != 0 {
                        let v = *src;
                        src = src.add(1);
                        v
                    } else {
                        *src >> 4
                    };
                    em(dst, sv, 0x0f, g);
                    dst = dst.add(1);
                } else {
                    let sv = if sx & 1 != 0 {
                        let v = *src << 4;
                        src = src.add(1);
                        v
                    } else {
                        *src
                    };
                    em(dst, sv, 0xf0, g);
                }
                dx += 1;
                sx += 1;
            }
        } else {
            sx += len - 1;
            dx += len - 1;
            src = src.wrapping_offset((sx / 2) as isize);
            dst = dst.wrapping_offset((dx / 2) as isize);
            for _ in 0..len {
                if dx & 1 != 0 {
                    let sv = if sx & 1 != 0 {
                        *src
                    } else {
                        let v = *src >> 4;
                        src = src.wrapping_sub(1);
                        v
                    };
                    em(dst, sv, 0x0f, g);
                } else {
                    let sv = if sx & 1 != 0 {
                        *src << 4
                    } else {
                        let v = *src;
                        src = src.wrapping_sub(1);
                        v
                    };
                    em(dst, sv, 0xf0, g);
                    dst = dst.wrapping_sub(1);
                }
                dx -= 1;
                sx -= 1;
            }
        }
    }
}

/// `copy_rect_4`
pub(crate) unsafe extern "C" fn copy_rect_4(
    dst: *const DibInfo,
    rc: *const Rect,
    src: *const DibInfo,
    origin: *const Point,
    rop2: i32,
    overlap: i32,
) {
    // SAFETY: dibdrv contract (both rectangles inside their DIBs; `dst` and `src` may be the same
    // bitmap, then `overlap` says which way to walk).
    unsafe {
        let (d, s, r, o) = (&*dst, &*src, *rc, *origin);
        let left = d.rect.left + r.left;
        let right = d.rect.left + r.right;
        let org_x = s.rect.left + o.x;
        let (mut dp, mut sp, ds, ss) = if overlap & OVERLAP_BELOW != 0 {
            (
                p4(d, r.left, r.bottom - 1),
                p4(s, o.x, o.y + r.bottom - r.top - 1) as *const u8,
                -(d.stride as isize),
                -(s.stride as isize),
            )
        } else {
            (
                p4(d, r.left, r.top),
                p4(s, o.x, o.y) as *const u8,
                d.stride as isize,
                s.stride as isize,
            )
        };
        if rop2 == R2_COPYPEN && left & 1 == 0 && org_x & 1 == 0 && right & 1 == 0 {
            let n = ((right - left) / 2).max(0) as usize;
            for _ in r.top..r.bottom {
                ptr::copy(sp, dp, n);
                dp = dp.wrapping_offset(ds);
                sp = sp.wrapping_offset(ss);
            }
            return;
        }
        let rev = overlap & OVERLAP_RIGHT != 0;
        with_rop2!(rop2, f => {
            let g = |dv: u8, sv: u8| f(dv as u32, sv as u32) as u8;
            for _ in r.top..r.bottom {
                rop_line_4(dp, left & 1, sp, org_x & 1, right - left, rev, g);
                dp = dp.wrapping_offset(ds);
                sp = sp.wrapping_offset(ss);
            }
        });
    }
}

/// Writes index `v` (a `BYTE`/`DWORD` as Wine has it) to the nibble at `pos` of a 4 bpp row,
/// keeping the other nibble: `v | (b & 0xf0)` / `(v << 4) | (b & 0x0f)`, truncated to a byte.
///
/// # Safety
/// The byte is writable.
#[inline(always)]
unsafe fn put4(row: *mut u8, pos: usize, v: u32) {
    // SAFETY: the function's contract.
    unsafe {
        let b = row.add(pos / 2);
        *b = if pos & 1 != 0 {
            (v | (*b as u32 & 0xf0)) as u8
        } else {
            ((v << 4) | (*b as u32 & 0x0f)) as u8
        };
    }
}

/// `blend_rects_4`
pub(crate) unsafe extern "C" fn blend_rects_4(
    dst: *const DibInfo,
    num: i32,
    rc: *const Rect,
    src: *const DibInfo,
    offset: *const Point,
    blend: BlendFunction,
) {
    // SAFETY: dibdrv contract (a 32 bpp source covering every rectangle + offset).
    unsafe {
        let (d, s, off) = (&*dst, &*src, *offset);
        let table = color_table_entries(d, 16);
        let near = Nearest::new(d);
        let mut lk = Lookup::new(&near);
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut sp = p32(s, r.left + off.x, r.top + off.y) as *const u32;
            let mut dp = p4(d, r.left, r.top);
            let w = (r.right - r.left).max(0) as usize;
            let pos0 = ((d.rect.left + r.left) & 1) as usize;
            for _ in r.top..r.bottom {
                let sl = core::slice::from_raw_parts(sp, w);
                for (j, &sv) in sl.iter().enumerate() {
                    let x = pos0 + j;
                    let q = table[index_at(dp, 4, x)];
                    let val = blend_rgb(q.red as u32, q.green as u32, q.blue as u32, sv, blend);
                    put4(dp, x, lk.get(val >> 16, val >> 8, val) as u32);
                }
                dp = dp.wrapping_offset(d.stride as isize);
                sp = sp.wrapping_offset(s32(s));
            }
        }
    }
}

/// `gradient_rect_4`
pub(crate) unsafe extern "C" fn gradient_rect_4(
    dib: *const DibInfo,
    rc: *const Rect,
    v: *const TriVertex,
    mode: i32,
) -> i32 {
    // SAFETY: dibdrv contract (`rc` clipped to the DIB; `v` has 2 or, for triangles, 3 vertices).
    unsafe {
        let (d, rc) = (&*dib, &*rc);
        let v = vertices(v, mode);
        let near = Nearest::new(d);
        let mut p = p4(d, rc.left, rc.top);
        let st = d.stride as isize;
        let pos0 = ((d.rect.left + rc.left) & 1) as usize;
        match mode {
            GRADIENT_FILL_RECT_H => {
                let mut y = rc.top;
                while y < rc.top.wrapping_add(16).min(rc.bottom) {
                    for (i, x) in (rc.left..rc.right).enumerate() {
                        let val = gradient_rgb_8(
                            &near,
                            &v,
                            x.wrapping_sub(v[0].x) as u32,
                            v[1].x.wrapping_sub(v[0].x) as u32,
                            x as u32,
                            y as u32,
                        ) as u8;
                        put4(p, pos0 + i, val as u32);
                    }
                    y += 1;
                    p = p.wrapping_offset(st);
                }
                while y < rc.bottom {
                    let base = p;
                    let up = move |o: isize| *base.offset(o - 16 * st);
                    let (mut x, mut pos) = (rc.left, pos0 as isize);
                    if pos != 0 {
                        *p = (up(0) & 0x0f) | (*p & 0xf0);
                        pos += 1;
                        x += 1;
                    }
                    while x < rc.right - 1 {
                        *p.offset(pos / 2) = up(pos / 2);
                        x += 2;
                        pos += 2;
                    }
                    if x < rc.right {
                        let b = p.offset(pos / 2);
                        *b = (*b & 0x0f) | (up(pos / 2) & 0xf0);
                    }
                    y += 1;
                    p = p.wrapping_offset(st);
                }
            }
            GRADIENT_FILL_RECT_V => {
                for y in rc.top..rc.bottom {
                    let vals = grad_v_values(&near, &v, y);
                    for (i, x) in (rc.left..rc.right).enumerate() {
                        put4(p, pos0 + i, vals[(x & 15) as usize] as u32);
                    }
                    p = p.wrapping_offset(st);
                }
            }
            GRADIENT_FILL_TRIANGLE => {
                let det = triangle_det(&v);
                if det == 0 {
                    return 0;
                }
                for y in rc.top..rc.bottom {
                    let (left, right) = triangle_coords(&v, rc, y);
                    for x in left..right {
                        let pos = (x - rc.left) as usize + pos0;
                        put4(
                            p,
                            pos,
                            gradient_triangle_8(&near, &v, x, y, det) as u8 as u32,
                        );
                    }
                    p = p.wrapping_offset(st);
                }
            }
            _ => {}
        }
        1
    }
}

/// `mask_rect_4`
pub(crate) unsafe extern "C" fn mask_rect_4(
    dst: *const DibInfo,
    rc: *const Rect,
    src: *const DibInfo,
    origin: *const Point,
    rop2: i32,
) {
    // SAFETY: dibdrv contract (`src` is 1 bpp and covers `origin` + the rectangle).
    unsafe {
        let (d, s, r, o) = (&*dst, &*src, *rc, *origin);
        // both nibbles of the colour byte (Wine: `dst_colors[i] |= dst_colors[i] << 4`)
        let colors = mask_colors(d, s).map(|c| c | (c << 4));
        let left = d.rect.left + r.left;
        let right = d.rect.left + r.right;
        let mut dp = p4(d, r.left, r.top);
        let mut sp = p1(s, o.x, o.y) as *const u8;
        let pos0 = (o.x & 7) as usize;
        with_rop2!(rop2, f => {
            let g = |dv: u8, sv: u8| f(dv as u32, sv as u32) as u8;
            for _ in r.top..r.bottom {
                let mut p = dp;
                for (i, x) in (left..right).enumerate() {
                    let pos = pos0 + i;
                    let c = colors[((*sp.add(pos / 8) >> (7 - (pos & 7))) & 1) as usize];
                    if x & 1 != 0 {
                        em(p, c, 0x0f, g);
                        p = p.add(1);
                    } else {
                        em(p, c, 0xf0, g);
                    }
                }
                dp = dp.wrapping_offset(d.stride as isize);
                sp = sp.wrapping_offset(s.stride as isize);
            }
        });
    }
}

/// `draw_glyph_4`: no antialiasing, coverage >= 16 writes the text index.
pub(crate) unsafe extern "C" fn draw_glyph_4(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    _ranges: *const IntensityRange,
) {
    // SAFETY: dibdrv contract (`glyph` is an 8 bpp coverage map covering the rectangle).
    unsafe {
        let (d, r, g, o) = (&*dib, *rc, &*glyph, *origin);
        let mut dp = p4(d, r.left, r.top);
        let mut gp = p8(g, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        let pos0 = ((d.rect.left + r.left) & 1) as usize;
        for _ in r.top..r.bottom {
            let cov = core::slice::from_raw_parts(gp, w);
            for (x, &c) in cov.iter().enumerate() {
                if c >= 16 {
                    put4(dp, pos0 + x, text_pixel);
                }
            }
            dp = dp.wrapping_offset(d.stride as isize);
            gp = gp.wrapping_offset(g.stride as isize);
        }
    }
}

/// `get_pixel_4`
pub(crate) unsafe extern "C" fn get_pixel_4(dib: *const DibInfo, x: i32, y: i32) -> u32 {
    // SAFETY: dibdrv contract (the point is inside the DIB).
    unsafe {
        let d = &*dib;
        let b = *p4(d, x, y);
        if (d.rect.left + x) & 1 != 0 {
            (b & 0x0f) as u32
        } else {
            ((b >> 4) & 0x0f) as u32
        }
    }
}

/// `create_rop_masks_4`: the 8x8 and/xor pattern of a hatch brush, two pixels per byte.
pub(crate) unsafe extern "C" fn create_rop_masks_4(
    dib: *const DibInfo,
    hatch: *const u8,
    fg: *const RopMask,
    bg: *const RopMask,
    bits: *mut RopMaskBits,
) {
    // SAFETY: dibdrv contract (`dib` is the 8x8 brush DIB, `bits` its and/xor buffers).
    unsafe {
        let d = &*dib;
        let (fg, bg) = (*fg, *bg);
        let mut and = (*bits).and as *mut u8;
        let mut xor = (*bits).xor as *mut u8;
        for y in 0..8 {
            let h = *hatch.add(y);
            for x in 0..8 {
                let m = if h & (0x80 >> x) != 0 { fg } else { bg };
                let (a, xr) = (and.add(x / 2), xor.add(x / 2));
                if x & 1 != 0 {
                    *a |= (m.and & 0x0f) as u8;
                    *xr |= (m.xor & 0x0f) as u8;
                } else {
                    *a = ((m.and << 4) & 0xf0) as u8;
                    *xr = ((m.xor << 4) & 0xf0) as u8;
                }
            }
            and = and.wrapping_offset(d.stride as isize);
            xor = xor.wrapping_offset(d.stride as isize);
        }
    }
}

/// `create_dither_masks_4` (the odd pixel's `|=` takes the whole `DWORD`'s low byte, so with an
/// inverting ROP it also sets the even pixel's nibble, as Wine does)
pub(crate) unsafe extern "C" fn create_dither_masks_4(
    dib: *const DibInfo,
    rop2: i32,
    color: u32,
    bits: *mut RopMaskBits,
) {
    static MAPPING: [u8; 27] = [
        0, 4, 12, 2, 6, 6, 10, 6, 14, 1, 5, 5, 3, 7, 8, 3, 8, 8, 9, 5, 13, 3, 8, 8, 11, 8, 15,
    ];
    // SAFETY: dibdrv contract (`dib` is the 8x8 brush DIB, `bits` its and/xor buffers).
    unsafe {
        let d = &*dib;
        let c = RopCodes::new(rop2);
        let mut and = (*bits).and as *mut u8;
        let mut xor = (*bits).xor as *mut u8;
        for y in 0..8 {
            for x in 0..8 {
                let p = dither_pixel(&MAPPING, color, x, y);
                let (av, xv) = ((p & c.a1) ^ c.a2, (p & c.x1) ^ c.x2);
                let (a, xr) = (and.add(x / 2), xor.add(x / 2));
                if x & 1 != 0 {
                    *a |= av as u8;
                    *xr |= xv as u8;
                } else {
                    *a = (av << 4) as u8;
                    *xr = (xv << 4) as u8;
                }
            }
            and = and.wrapping_offset(d.stride as isize);
            xor = xor.wrapping_offset(d.stride as isize);
        }
    }
}

/// One `convert_to_4` destination row: `v(x)` gives pixel x's index (a `BYTE`); even pixels clear
/// the low nibble, then padding as Wine writes it.
///
/// # Safety
/// The row has `(w + 1) / 2 + pad` writable bytes.
#[inline(always)]
unsafe fn row4(dp: *mut u8, w: usize, pad: usize, mut v: impl FnMut(usize) -> u8) {
    let line = bytes(dp, w.div_ceil(2) + pad);
    for x in 0..w {
        let val = v(x);
        let b = &mut line[x / 2];
        *b = if x & 1 != 0 {
            (val & 0x0f) | (*b & 0xf0)
        } else {
            (val << 4) & 0xf0
        };
    }
    line[w.div_ceil(2)..].fill(0);
}

/// `convert_to_4` (Wine ignores `dither` here)
pub(crate) unsafe extern "C" fn convert_to_4(
    dst: *mut DibInfo,
    src: *const DibInfo,
    sr: *const Rect,
    _dither: i32,
) {
    // SAFETY: dibdrv contract (`dst` is a fresh 4 bpp DIB at least as big as `sr`, `src` covers
    // `sr`, colour tables hold `color_table_size` entries).
    unsafe {
        let (d, s, sr) = (&*dst, &*src, &*sr);
        let w = (sr.right - sr.left).max(0) as usize;
        let h = (sr.bottom - sr.top).max(0);
        let pad = ((d.width.wrapping_add(7) & !7) / 2 - (w as i32 + 1) / 2).max(0) as usize;
        let mut dp = p4(d, 0, 0);
        let ds = d.stride as isize;
        let near = Nearest::new(d);
        let direct = direct_rows(s, sr, w, h, |px| {
            row4(dp, w, pad, |x| {
                let (r, g, b) = px(x);
                near.get_memo(r as u8, g as u8, b as u8) as u8
            });
            dp = dp.wrapping_offset(ds);
        });
        if direct || !matches!(s.bit_count, 8 | 4 | 1) {
            return;
        }
        if s.bit_count == 4 && color_tables_match(d, s) && (s.rect.left + sr.left) & 1 == 0 {
            copy_rows(d, p4(s, sr.left, sr.top), s, w.div_ceil(2), h, pad);
            return;
        }
        let map = pal_map(d, s);
        let (mut sp, pos0, bpp) = pal_src(s, sr);
        for _ in 0..h {
            row4(dp, w, pad, |x| map[index_at(sp, bpp, pos0 + x)]);
            dp = dp.wrapping_offset(ds);
            sp = sp.wrapping_offset(s.stride as isize);
        }
    }
}

/// `stretch_row_4`
pub(crate) unsafe extern "C" fn stretch_row_4(
    dst: *const DibInfo,
    dst_start: *const Point,
    src: *const DibInfo,
    src_start: *const Point,
    params: *const StretchParams,
    mode: i32,
    keep_dst: i32,
) {
    // SAFETY: dibdrv contract (the row's steps stay inside both DIBs).
    unsafe {
        let (d, s, p) = (&*dst, &*src, &*params);
        let mut dp = p4(d, (*dst_start).x, (*dst_start).y);
        let mut sp = p4(s, (*src_start).x, (*src_start).y) as *const u8;
        let mut dx = d.rect.left + (*dst_start).x;
        let mut sx = s.rect.left + (*src_start).x;
        let mut err = p.err_start;
        let mode = if keep_dst == 0 {
            STRETCH_DELETESCANS
        } else {
            mode
        };
        let codes = RopCodes::new(stretch_rop(mode));
        let g = |dv: u8, sv: u8| codes.apply(dv as u32, sv as u32) as u8;
        for _ in 0..p.length {
            let sv = if sx & 1 != 0 {
                (*sp & 0x0f) | (*sp << 4)
            } else {
                (*sp & 0xf0) | (*sp >> 4)
            };
            em(dp, sv, if dx & 1 != 0 { 0x0f } else { 0xf0 }, g);
            if (dx & !1) != (dx.wrapping_add(p.dst_inc) & !1) {
                dp = dp.wrapping_offset(p.dst_inc as isize);
            }
            dx = dx.wrapping_add(p.dst_inc);
            if err > 0 {
                if (sx & !1) != (sx.wrapping_add(p.src_inc) & !1) {
                    sp = sp.wrapping_offset(p.src_inc as isize);
                }
                sx = sx.wrapping_add(p.src_inc);
                err = err.wrapping_add(p.err_add_1);
            } else {
                err = err.wrapping_add(p.err_add_2);
            }
        }
    }
}

/// `shrink_row_4`
pub(crate) unsafe extern "C" fn shrink_row_4(
    dst: *const DibInfo,
    dst_start: *const Point,
    src: *const DibInfo,
    src_start: *const Point,
    params: *const StretchParams,
    mode: i32,
    keep_dst: i32,
) {
    // SAFETY: dibdrv contract.
    unsafe {
        let (d, s, p) = (&*dst, &*src, &*params);
        let mut dp = p4(d, (*dst_start).x, (*dst_start).y);
        let mut sp = p4(s, (*src_start).x, (*src_start).y) as *const u8;
        let mut dx = d.rect.left + (*dst_start).x;
        let mut sx = s.rect.left + (*src_start).x;
        let mut err = p.err_start;
        let codes = RopCodes::new(stretch_rop(mode));
        let g = |dv: u8, sv: u8| codes.apply(dv as u32, sv as u32) as u8;
        let init: u8 = if mode == STRETCH_ANDSCANS { 0xff } else { 0 };
        let mut new_pix = true;
        for _ in 0..p.length {
            let m = if dx & 1 != 0 { 0x0f } else { 0xf0 };
            if new_pix && keep_dst == 0 {
                rop_mask(dp, 0, init, m);
            }
            let sv = if sx & 1 != 0 {
                (*sp & 0x0f) | (*sp << 4)
            } else {
                (*sp & 0xf0) | (*sp >> 4)
            };
            em(dp, sv, m, g);
            new_pix = false;
            if (sx & !1) != (sx.wrapping_add(p.src_inc) & !1) {
                sp = sp.wrapping_offset(p.src_inc as isize);
            }
            sx = sx.wrapping_add(p.src_inc);
            if err > 0 {
                if (dx & !1) != (dx.wrapping_add(p.dst_inc) & !1) {
                    dp = dp.wrapping_offset(p.dst_inc as isize);
                }
                dx = dx.wrapping_add(p.dst_inc);
                new_pix = true;
                err = err.wrapping_add(p.err_add_1);
            } else {
                err = err.wrapping_add(p.err_add_2);
            }
        }
    }
}

// ------------------------------------------------------------------ the rest of 1 bpp

/// Sets bit `pos` of a 1 bpp row to `v`'s (0 or 0xff).
///
/// # Safety
/// The byte is writable.
#[inline(always)]
unsafe fn put1(row: *mut u8, pos: usize, v: u8) {
    // SAFETY: the function's contract.
    unsafe {
        let m = 0x80u8 >> (pos & 7);
        let b = row.add(pos / 8);
        *b = (*b & !m) | (v & m);
    }
}

/// `blend_rects_1` (each blended colour goes to the nearest of the two entries)
pub(crate) unsafe extern "C" fn blend_rects_1(
    dst: *const DibInfo,
    num: i32,
    rc: *const Rect,
    src: *const DibInfo,
    offset: *const Point,
    blend: BlendFunction,
) {
    // SAFETY: dibdrv contract (a 32 bpp source covering every rectangle + offset).
    unsafe {
        let (d, s, off) = (&*dst, &*src, *offset);
        let table = color_table_entries(d, 2);
        let near = Nearest::new(d);
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut sp = p32(s, r.left + off.x, r.top + off.y) as *const u32;
            let mut dp = p1(d, r.left, r.top);
            let w = (r.right - r.left).max(0) as usize;
            let pos0 = ((d.rect.left + r.left) & 7) as usize;
            for _ in r.top..r.bottom {
                let sl = core::slice::from_raw_parts(sp, w);
                for (j, &sv) in sl.iter().enumerate() {
                    let x = pos0 + j;
                    let q = table[index_at(dp, 1, x)];
                    let val = blend_rgb(q.red as u32, q.green as u32, q.blue as u32, sv, blend);
                    let idx = near.get_memo((val >> 16) as u8, (val >> 8) as u8, val as u8);
                    put1(dp, x, if idx != 0 { 0xff } else { 0 });
                }
                dp = dp.wrapping_offset(d.stride as isize);
                sp = sp.wrapping_offset(s32(s));
            }
        }
    }
}

/// `gradient_rect_1` (`gradient_rgb_8`'s index, any non-zero one setting the bit)
pub(crate) unsafe extern "C" fn gradient_rect_1(
    dib: *const DibInfo,
    rc: *const Rect,
    v: *const TriVertex,
    mode: i32,
) -> i32 {
    // SAFETY: dibdrv contract (`rc` clipped to the DIB; `v` has 2 or, for triangles, 3 vertices).
    unsafe {
        let (d, rc) = (&*dib, &*rc);
        let v = vertices(v, mode);
        let near = Nearest::new(d);
        let mut p = p1(d, rc.left, rc.top);
        let st = d.stride as isize;
        let pos0 = ((d.rect.left + rc.left) & 7) as usize;
        let on = |i: u32| if i as u8 != 0 { 0xffu8 } else { 0 };
        match mode {
            GRADIENT_FILL_RECT_H => {
                let mut y = rc.top;
                while y < rc.top.wrapping_add(16).min(rc.bottom) {
                    for (i, x) in (rc.left..rc.right).enumerate() {
                        let val = gradient_rgb_8(
                            &near,
                            &v,
                            x.wrapping_sub(v[0].x) as u32,
                            v[1].x.wrapping_sub(v[0].x) as u32,
                            x as u32,
                            y as u32,
                        );
                        put1(p, pos0 + i, on(val));
                    }
                    y += 1;
                    p = p.wrapping_offset(st);
                }
                while y < rc.bottom {
                    for i in 0..(rc.right - rc.left).max(0) as usize {
                        let pos = pos0 + i;
                        put1(p, pos, *p.wrapping_offset(-16 * st).add(pos / 8));
                    }
                    y += 1;
                    p = p.wrapping_offset(st);
                }
            }
            GRADIENT_FILL_RECT_V => {
                for y in rc.top..rc.bottom {
                    let vals = grad_v_values(&near, &v, y).map(|i| on(i as u32));
                    for (i, x) in (rc.left..rc.right).enumerate() {
                        put1(p, pos0 + i, vals[(x & 15) as usize]);
                    }
                    p = p.wrapping_offset(st);
                }
            }
            GRADIENT_FILL_TRIANGLE => {
                let det = triangle_det(&v);
                if det == 0 {
                    return 0;
                }
                for y in rc.top..rc.bottom {
                    let (left, right) = triangle_coords(&v, rc, y);
                    for x in left..right {
                        let pos = (x - rc.left) as usize + pos0;
                        put1(p, pos, on(gradient_triangle_8(&near, &v, x, y, det)));
                    }
                    p = p.wrapping_offset(st);
                }
            }
            _ => {}
        }
        1
    }
}

/// `create_dither_masks_1`: the 8x8 ordered dither of the colour's grey level.
pub(crate) unsafe extern "C" fn create_dither_masks_1(
    dib: *const DibInfo,
    rop2: i32,
    color: u32,
    bits: *mut RopMaskBits,
) {
    // SAFETY: dibdrv contract (`dib` is the 8x8 brush DIB, `bits` its and/xor buffers).
    unsafe {
        let d = &*dib;
        let c = RopCodes::new(rop2);
        let grey =
            (30 * (color & 0xff) + 59 * ((color >> 8) & 0xff) + 11 * ((color >> 16) & 0xff) + 200)
                / 400;
        let mut and = (*bits).and as *mut u8;
        let mut xor = (*bits).xor as *mut u8;
        for row in BAYER_8X8.iter() {
            let (mut a, mut xr) = (0u8, 0u8);
            for (x, &b) in row.iter().enumerate() {
                let p: u32 = if grey + b as u32 > 63 { 0xff } else { 0 };
                let m = 0x80u8 >> x;
                a |= ((p & c.a1) ^ c.a2) as u8 & m;
                xr |= ((p & c.x1) ^ c.x2) as u8 & m;
            }
            *and = a;
            *xor = xr;
            and = and.wrapping_offset(d.stride as isize);
            xor = xor.wrapping_offset(d.stride as isize);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wine's scan: first exact match, else the first entry of the smallest distance.
    fn wine_nearest(t: &[RgbQuad], r: u8, g: u8, b: u8) -> u32 {
        let (mut best, mut best_diff) = (0, u32::MAX);
        for (i, q) in t.iter().enumerate() {
            let d = |a: u8, b: u8| (a as i32 - b as i32) * (a as i32 - b as i32);
            let diff = (d(r, q.red) + d(g, q.green) + d(b, q.blue)) as u32;
            if diff == 0 {
                return i as u32;
            }
            if diff < best_diff {
                best_diff = diff;
                best = i as u32;
            }
        }
        best
    }

    #[test]
    fn nearest_matches_wine_scan() {
        let mut s = 0x1234_5678_9abc_def0u64;
        let mut next = || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for n in [1usize, 2, 3, 16, 17, 255, 256] {
            // few distinct colours, so ties and exact matches are common
            let t: Vec<RgbQuad> = (0..n)
                .map(|_| RgbQuad {
                    red: (next() % 4) as u8 * 85,
                    green: (next() % 4) as u8 * 85,
                    blue: (next() % 3) as u8 * 127,
                    reserved: 0,
                })
                .collect();
            let d = DibInfo {
                bit_count: 8,
                width: 1,
                height: 1,
                compression: 0,
                rect: Rect::default(),
                stride: 4,
                bits: GdiImageBits {
                    ptr: ptr::null_mut(),
                    is_copy: 0,
                    free: None,
                    param: ptr::null_mut(),
                },
                red_mask: 0,
                green_mask: 0,
                blue_mask: 0,
                red_shift: 0,
                green_shift: 0,
                blue_shift: 0,
                red_len: 0,
                green_len: 0,
                blue_len: 0,
                color_table: t.as_ptr(),
                color_table_size: n as u32,
                funcs: ptr::null(),
            };
            // SAFETY: `t` has `n` entries.
            let near = unsafe { Nearest::new(&d) };
            for _ in 0..2000 {
                let (r, g, b) = (next() as u8, next() as u8, next() as u8);
                assert_eq!(near.get(r, g, b), wine_nearest(&t, r, g, b), "n {n}");
                assert_eq!(near.get_memo(r, g, b), wine_nearest(&t, r, g, b), "n {n}");
                let q = t[(next() as usize) % n];
                assert_eq!(
                    near.get(q.red, q.green, q.blue),
                    wine_nearest(&t, q.red, q.green, q.blue)
                );
            }
        }
    }
}
