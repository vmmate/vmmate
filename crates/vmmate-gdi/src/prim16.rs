// Ported from Wine's dlls/win32u/dibdrv/primitives.c (Copyright 2011 Huw Davies); Copyright (C)
// 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! The 16 bpp primitives (`funcs_555` and `funcs_16`): fills, lines, patterns, the
//! ROP2 blit, AlphaBlend, gradients, 1 bpp masks, glyphs, format conversion, hatch masks and
//! StretchBlt rows, bit-exact with Wine's (oracle tests). HALFTONE is in [`crate::halftone`].
//! Same contract as [`crate::prim32`] (the "dibdrv contract").
//!
//! Every 5-5-5 / masked unpack expands a field by bit replication (`(c << 3) | (c >> 2)`), the
//! same rule as Skia's `SkR16ToR32`/`SkPacked16ToR32` and Blend2D's 16 bpp fetchers use, which is
//! also exactly what Wine (and so Windows GDI) computes; the per-row loops work on `&mut [u16]`
//! slices with no table lookups, so LLVM vectorises the pack/unpack of the 5-5-5 paths. The
//! `funcs_555` / `funcs_16` split is a const generic (`F555`), one monomorphised loop per format,
//! no per-pixel branch.

use crate::color::{
    RopCodes, color_table_entries, get_field, is_555, rgb_to_pixel_masks, rgbquad_to_pixel_masks,
    udiv,
};
use crate::prim24::{kind_16, kind_32, rgb_of_16, rgb_of_32};
use crate::prim32::{
    aa_rgb, blend_rgb, blend_subpixel, calc_offset, palette, stretch_rop, triangle_coords,
    triangle_det, triangle_weights, vertices,
};
use crate::px::{p1, p4, p8, p16, p24, p32, s16, s32};
use crate::types::c::*;
use crate::types::*;
use crate::with_rop2;
use core::ptr;

#[inline(always)]
fn row<'a>(p: *mut u16, len: usize) -> &'a mut [u16] {
    // SAFETY: only called on destination rows inside the clipped rectangle (dibdrv contract);
    // no other reference to that row exists while the slice lives.
    unsafe { core::slice::from_raw_parts_mut(p, len) }
}

/// The 8-bit `(r, g, b)` of a 5-5-5 pixel (`pixel_to_colorref_555`'s expansion).
#[inline(always)]
pub(crate) fn unpack_555(v: u32) -> (u32, u32, u32) {
    (
        ((v >> 7) & 0xf8) | ((v >> 12) & 0x07),
        ((v >> 2) & 0xf8) | ((v >> 7) & 0x07),
        ((v << 3) & 0xf8) | ((v >> 2) & 0x07),
    )
}

/// A 5-5-5 pixel of 8-bit `(r, g, b)` (the top five bits of each).
#[inline(always)]
pub(crate) fn pack_555(r: u32, g: u32, b: u32) -> u32 {
    ((r << 7) & 0x7c00) | ((g << 2) & 0x03e0) | ((b >> 3) & 0x001f)
}

/// A 5-5-5 pixel of a 0x00RRGGBB value.
#[inline(always)]
fn pack_555_rgb(v: u32) -> u32 {
    ((v >> 9) & 0x7c00) | ((v >> 6) & 0x03e0) | ((v >> 3) & 0x001f)
}

/// The destination's 8-bit `(r, g, b)` of a pixel: 5-5-5, or the DIB's masks.
#[inline(always)]
fn unpack<const F555: bool>(d: &DibInfo, v: u32) -> (u32, u32, u32) {
    if F555 {
        unpack_555(v)
    } else {
        (
            get_field(v, d.red_shift, d.red_len),
            get_field(v, d.green_shift, d.green_len),
            get_field(v, d.blue_shift, d.blue_len),
        )
    }
}

/// A destination pixel of a 0x00RRGGBB value (`pack_555_rgb` or `rgb_to_pixel_masks`).
#[inline(always)]
fn pack_rgb<const F555: bool>(d: &DibInfo, v: u32) -> u16 {
    if F555 {
        pack_555_rgb(v) as u16
    } else {
        rgb_to_pixel_masks(d, v >> 16, v >> 8, v) as u16
    }
}

// ------------------------------------------------------------------ fills, lines, patterns

/// `solid_rects_16`
pub(crate) unsafe extern "C" fn solid_rects_16(
    dib: *const DibInfo,
    num: i32,
    rc: *const Rect,
    and: u32,
    xor: u32,
) {
    // SAFETY: dibdrv contract (`num` rectangles, each clipped to the DIB).
    unsafe {
        let d = &*dib;
        let (a, x) = (and as u16, xor as u16);
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut p = p16(d, r.left, r.top);
            let w = (r.right - r.left).max(0) as usize;
            for _ in r.top..r.bottom {
                let line = row(p, w);
                if and != 0 {
                    for v in line.iter_mut() {
                        *v = (*v & a) ^ x;
                    }
                } else {
                    line.fill(x);
                }
                p = p.wrapping_offset(s16(d));
            }
        }
    }
}

/// `solid_line_16`
pub(crate) unsafe extern "C" fn solid_line_16(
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
        let mut ptr = p16(d, (*start).x, (*start).y);
        let mut err = p.err_start;
        let v = (d.stride.wrapping_mul(p.y_inc) / 2) as isize;
        let h = p.x_inc as isize;
        let (major, minor) = if p.x_major != 0 { (h, v) } else { (v, h) };
        let (a, x) = (and as u16, xor as u16);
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

/// `pattern_rects_16`
pub(crate) unsafe extern "C" fn pattern_rects_16(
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
        let bs = s16(b);
        let (bw, bh) = (b.width, b.height);
        let xor0 = bits.xor as *const u16;
        let and0 = bits.and as *const u16;
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let ox = calc_offset(r.left, bw, (*origin).x);
            let mut oy = calc_offset(r.top, bh, (*origin).y);
            let w = (r.right - r.left).max(0) as usize;
            let mut start = p16(d, r.left, r.top);
            let mut start_xor = xor0.wrapping_offset(oy as isize * bs);
            if !and0.is_null() {
                let mut start_and = and0.wrapping_offset(oy as isize * bs);
                for _ in r.top..r.bottom {
                    let mut bx = ox;
                    for v in row(start, w).iter_mut() {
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
                    start = start.wrapping_offset(s16(d));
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
                    start = start.wrapping_offset(s16(d));
                }
            }
        }
    }
}

/// `copy_rect_16`
pub(crate) unsafe extern "C" fn copy_rect_16(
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
                p16(d, r.left, r.bottom - 1),
                p16(s, o.x, o.y + r.bottom - r.top - 1) as *const u16,
                -s16(d),
                -s16(s),
            )
        } else {
            (
                p16(d, r.left, r.top),
                p16(s, o.x, o.y) as *const u16,
                s16(d),
                s16(s),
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
                        *dp.add(x) = f(*dp.add(x) as u32, *sp.add(x) as u32) as u16;
                    }
                } else {
                    for x in 0..w {
                        *dp.add(x) = f(*dp.add(x) as u32, *sp.add(x) as u32) as u16;
                    }
                }
                dp = dp.wrapping_offset(ds);
                sp = sp.wrapping_offset(ss);
            }
        });
    }
}

// ------------------------------------------------------------------ blends and gradients

#[inline(always)]
unsafe fn blend_rects<const F555: bool>(
    d: &DibInfo,
    num: i32,
    rc: *const Rect,
    s: &DibInfo,
    off: Point,
    blend: BlendFunction,
) {
    // SAFETY: the callers' dibdrv contract (a 32 bpp source covering every rectangle + offset).
    unsafe {
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut sp = p32(s, r.left + off.x, r.top + off.y) as *const u32;
            let mut dp = p16(d, r.left, r.top);
            let w = (r.right - r.left).max(0) as usize;
            for _ in r.top..r.bottom {
                let sl = core::slice::from_raw_parts(sp, w);
                for (v, &sv) in row(dp, w).iter_mut().zip(sl) {
                    let (dr, dg, db) = unpack::<F555>(d, *v as u32);
                    *v = pack_rgb::<F555>(d, blend_rgb(dr, dg, db, sv, blend));
                }
                dp = dp.wrapping_offset(s16(d));
                sp = sp.wrapping_offset(s32(s));
            }
        }
    }
}

/// `blend_rects_555`
pub(crate) unsafe extern "C" fn blend_rects_555(
    dst: *const DibInfo,
    num: i32,
    rc: *const Rect,
    src: *const DibInfo,
    offset: *const Point,
    blend: BlendFunction,
) {
    // SAFETY: dibdrv contract.
    unsafe { blend_rects::<true>(&*dst, num, rc, &*src, *offset, blend) }
}

/// `blend_rects_16`
pub(crate) unsafe extern "C" fn blend_rects_16(
    dst: *const DibInfo,
    num: i32,
    rc: *const Rect,
    src: *const DibInfo,
    offset: *const Point,
    blend: BlendFunction,
) {
    // SAFETY: dibdrv contract.
    unsafe { blend_rects::<false>(&*dst, num, rc, &*src, *offset, blend) }
}

pub(crate) static BAYER_4X4: [[u8; 4]; 4] =
    [[0, 8, 2, 10], [12, 4, 14, 6], [3, 11, 1, 9], [15, 7, 13, 5]];

/// One component of `gradient_rgb_555`: C's unsigned interpolation `/ len / 128`, plus the 4x4
/// Bayer threshold, stored in an `int`, `/ 16` clamped to 0..=31.
#[inline(always)]
fn g555(c0: u16, c1: u16, pos: u32, len: u32, bayer: u8) -> u32 {
    let n = (c0 as u32)
        .wrapping_mul(len.wrapping_sub(pos))
        .wrapping_add((c1 as u32).wrapping_mul(pos));
    let v = (udiv(n, len) / 128).wrapping_add(bayer as u32) as i32;
    (v / 16).clamp(0, 31) as u32
}

/// `gradient_rgb_555`
#[inline(always)]
pub(crate) fn gradient_rgb_555(v: &[TriVertex; 3], pos: u32, len: u32, x: u32, y: u32) -> u32 {
    let b = BAYER_4X4[(y & 3) as usize][(x & 3) as usize];
    g555(v[0].red, v[1].red, pos, len, b) << 10
        | g555(v[0].green, v[1].green, pos, len, b) << 5
        | g555(v[0].blue, v[1].blue, pos, len, b)
}

/// `(c0 * l1 + c1 * l2 + c2 * (det - l1 - l2)) / det` of a triangle gradient (INT64 in Wine).
#[inline(always)]
pub(crate) fn tri_n(c: [u16; 3], l1: i64, l2: i64, det: i32) -> i64 {
    let det = det as i64;
    let n = (c[0] as i64)
        .wrapping_mul(l1)
        .wrapping_add((c[1] as i64).wrapping_mul(l2))
        .wrapping_add((c[2] as i64).wrapping_mul(det.wrapping_sub(l1).wrapping_sub(l2)));
    crate::color::sdiv64(n, det)
}

/// `gradient_triangle_555`
#[inline(always)]
pub(crate) fn gradient_triangle_555(v: &[TriVertex; 3], x: i32, y: i32, det: i32) -> u32 {
    let (l1, l2) = triangle_weights(v, x, y);
    let b = BAYER_4X4[(y & 3) as usize][(x & 3) as usize] as i64;
    let c = |c: [u16; 3]| {
        let r = (tri_n(c, l1, l2, det) / 128).wrapping_add(b) as i32;
        (r / 16).clamp(0, 31) as u32
    };
    c([v[0].red, v[1].red, v[2].red]) << 10
        | c([v[0].green, v[1].green, v[2].green]) << 5
        | c([v[0].blue, v[1].blue, v[2].blue])
}

/// A 5-5-5 gradient value as the destination's pixel.
#[inline(always)]
fn from_555<const F555: bool>(d: &DibInfo, v: u32) -> u16 {
    if F555 {
        v as u16
    } else {
        let (r, g, b) = unpack_555(v);
        rgb_to_pixel_masks(d, r, g, b) as u16
    }
}

#[inline(always)]
unsafe fn gradient_rect<const F555: bool>(
    d: &DibInfo,
    rc: &Rect,
    v: &[TriVertex; 3],
    mode: i32,
) -> i32 {
    // SAFETY: the callers' dibdrv contract (`rc` clipped to the DIB).
    unsafe {
        let mut p = p16(d, rc.left, rc.top);
        let w = (rc.right - rc.left).max(0) as usize;
        let st = s16(d);
        match mode {
            GRADIENT_FILL_RECT_H => {
                let mut y = rc.top;
                while y < (rc.top.wrapping_add(4)).min(rc.bottom) {
                    for (i, o) in row(p, w).iter_mut().enumerate() {
                        let x = rc.left + i as i32;
                        *o = from_555::<F555>(
                            d,
                            gradient_rgb_555(
                                v,
                                x.wrapping_sub(v[0].x) as u32,
                                v[1].x.wrapping_sub(v[0].x) as u32,
                                x as u32,
                                y as u32,
                            ),
                        );
                    }
                    y += 1;
                    p = p.wrapping_offset(st);
                }
                while y < rc.bottom {
                    ptr::copy_nonoverlapping(p.wrapping_offset(-4 * st), p, w);
                    y += 1;
                    p = p.wrapping_offset(st);
                }
            }
            GRADIENT_FILL_RECT_V => {
                for y in rc.top..rc.bottom {
                    let vals: [u16; 4] = core::array::from_fn(|x| {
                        from_555::<F555>(
                            d,
                            gradient_rgb_555(
                                v,
                                y.wrapping_sub(v[0].y) as u32,
                                v[1].y.wrapping_sub(v[0].y) as u32,
                                x as u32,
                                y as u32,
                            ),
                        )
                    });
                    for (i, o) in row(p, w).iter_mut().enumerate() {
                        *o = vals[((rc.left + i as i32) & 3) as usize];
                    }
                    p = p.wrapping_offset(st);
                }
            }
            GRADIENT_FILL_TRIANGLE => {
                let det = triangle_det(v);
                if det == 0 {
                    return 0;
                }
                for y in rc.top..rc.bottom {
                    let (left, right) = triangle_coords(v, rc, y);
                    for x in left..right {
                        *p.offset((x - rc.left) as isize) =
                            from_555::<F555>(d, gradient_triangle_555(v, x, y, det));
                    }
                    p = p.wrapping_offset(st);
                }
            }
            _ => {}
        }
        1
    }
}

/// `gradient_rect_555`
pub(crate) unsafe extern "C" fn gradient_rect_555(
    dib: *const DibInfo,
    rc: *const Rect,
    v: *const TriVertex,
    mode: i32,
) -> i32 {
    // SAFETY: dibdrv contract (`v` has 2 or, for triangles, 3 vertices).
    unsafe { gradient_rect::<true>(&*dib, &*rc, &vertices(v, mode), mode) }
}

/// `gradient_rect_16`
pub(crate) unsafe extern "C" fn gradient_rect_16(
    dib: *const DibInfo,
    rc: *const Rect,
    v: *const TriVertex,
    mode: i32,
) -> i32 {
    // SAFETY: dibdrv contract.
    unsafe { gradient_rect::<false>(&*dib, &*rc, &vertices(v, mode), mode) }
}

// ------------------------------------------------------------------ masks and glyphs

/// `mask_rect_16`: a 1 bpp source through its two colours and a ROP2 (Wine's unrolled loop does
/// the same per pixel; the source bit position starts at `origin.x & 7`, like Wine's).
pub(crate) unsafe extern "C" fn mask_rect_16(
    dst: *const DibInfo,
    rc: *const Rect,
    src: *const DibInfo,
    origin: *const Point,
    rop2: i32,
) {
    // SAFETY: dibdrv contract (`src` is 1 bpp and covers `origin` + the rectangle).
    unsafe {
        let (d, s, r, o) = (&*dst, &*src, *rc, *origin);
        let t = color_table_entries(s, 2);
        let colors: [u32; 2] = core::array::from_fn(|i| {
            if is_555(d) {
                pack_555(t[i].red as u32, t[i].green as u32, t[i].blue as u32)
            } else {
                rgbquad_to_pixel_masks(d, t[i]) & 0xffff
            }
        });
        let mut dp = p16(d, r.left, r.top);
        let mut sp = p1(s, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        let pos0 = (o.x & 7) as usize;
        with_rop2!(rop2, f => {
            for _ in r.top..r.bottom {
                for (x, v) in row(dp, w).iter_mut().enumerate() {
                    let pos = pos0 + x;
                    let c = colors[((*sp.add(pos / 8) >> (7 - (pos & 7))) & 1) as usize];
                    *v = f(*v as u32, c) as u16;
                }
                dp = dp.wrapping_offset(s16(d));
                sp = sp.wrapping_offset(s.stride as isize);
            }
        });
    }
}

/// The glyph colour as 0x00RRGGBB: 5-5-5 expanded, or the masks' fields.
#[inline(always)]
fn text_rgb<const F555: bool>(d: &DibInfo, t: u32) -> u32 {
    if F555 {
        ((t << 9) & 0xf80000)
            | ((t << 4) & 0x070000)
            | ((t << 6) & 0x00f800)
            | ((t << 1) & 0x000700)
            | ((t << 3) & 0x0000f8)
            | ((t >> 2) & 0x000007)
    } else {
        get_field(t, d.red_shift, d.red_len) << 16
            | get_field(t, d.green_shift, d.green_len) << 8
            | get_field(t, d.blue_shift, d.blue_len)
    }
}

#[inline(always)]
unsafe fn draw_glyph<const F555: bool>(
    d: &DibInfo,
    r: Rect,
    g: &DibInfo,
    o: Point,
    text_pixel: u32,
    ranges: *const IntensityRange,
) {
    // SAFETY: the callers' dibdrv contract (`glyph` is an 8 bpp coverage map covering the
    // rectangle, `ranges` has 17 entries).
    unsafe {
        let mut dp = p16(d, r.left, r.top);
        let mut gp = p8(g, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        let text = text_rgb::<F555>(d, text_pixel);
        for _ in r.top..r.bottom {
            let cov = core::slice::from_raw_parts(gp, w);
            for (v, &c) in row(dp, w).iter_mut().zip(cov) {
                if c <= 1 {
                    continue;
                }
                if c >= 16 {
                    *v = text_pixel as u16;
                    continue;
                }
                let (dr, dg, db) = unpack::<F555>(d, *v as u32);
                *v = pack_rgb::<F555>(d, aa_rgb(dr, dg, db, text, &*ranges.add(c as usize)));
            }
            dp = dp.wrapping_offset(s16(d));
            gp = gp.wrapping_offset(g.stride as isize);
        }
    }
}

/// `draw_glyph_555`
pub(crate) unsafe extern "C" fn draw_glyph_555(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    ranges: *const IntensityRange,
) {
    // SAFETY: dibdrv contract.
    unsafe { draw_glyph::<true>(&*dib, *rc, &*glyph, *origin, text_pixel, ranges) }
}

/// `draw_glyph_16`
pub(crate) unsafe extern "C" fn draw_glyph_16(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    ranges: *const IntensityRange,
) {
    // SAFETY: dibdrv contract.
    unsafe { draw_glyph::<false>(&*dib, *rc, &*glyph, *origin, text_pixel, ranges) }
}

/// Wine's 16 bpp subpixel glyphs ignore the gamma ramp (they pass NULL).
#[inline(always)]
unsafe fn draw_subpixel_glyph<const F555: bool>(
    d: &DibInfo,
    r: Rect,
    g: &DibInfo,
    o: Point,
    text_pixel: u32,
) {
    // SAFETY: the callers' dibdrv contract (`glyph` is a 32 bpp per-channel coverage map).
    unsafe {
        let mut dp = p16(d, r.left, r.top);
        let mut gp = p32(g, o.x, o.y) as *const u32;
        let w = (r.right - r.left).max(0) as usize;
        let text = text_rgb::<F555>(d, text_pixel);
        for _ in r.top..r.bottom {
            let cov = core::slice::from_raw_parts(gp, w);
            for (v, &a) in row(dp, w).iter_mut().zip(cov) {
                if a == 0 {
                    continue;
                }
                let (dr, dg, db) = unpack::<F555>(d, *v as u32);
                *v = pack_rgb::<F555>(d, blend_subpixel(dr, dg, db, text, a, None));
            }
            dp = dp.wrapping_offset(s16(d));
            gp = gp.wrapping_offset(s32(g));
        }
    }
}

/// `draw_subpixel_glyph_555`
pub(crate) unsafe extern "C" fn draw_subpixel_glyph_555(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    _ramp: *const FontGammaRamp,
) {
    // SAFETY: dibdrv contract.
    unsafe { draw_subpixel_glyph::<true>(&*dib, *rc, &*glyph, *origin, text_pixel) }
}

/// `draw_subpixel_glyph_16`
pub(crate) unsafe extern "C" fn draw_subpixel_glyph_16(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    _ramp: *const FontGammaRamp,
) {
    // SAFETY: dibdrv contract.
    unsafe { draw_subpixel_glyph::<false>(&*dib, *rc, &*glyph, *origin, text_pixel) }
}

// ------------------------------------------------------------------ pixels and colours

/// `get_pixel_16`
pub(crate) unsafe extern "C" fn get_pixel_16(dib: *const DibInfo, x: i32, y: i32) -> u32 {
    // SAFETY: dibdrv contract (the point is inside the DIB).
    unsafe { *p16(&*dib, x, y) as u32 }
}

/// `colorref_to_pixel_555`
pub(crate) unsafe extern "C" fn colorref_to_pixel_555(_dib: *const DibInfo, c: u32) -> u32 {
    ((c >> 19) & 0x1f) | ((c >> 6) & 0x03e0) | ((c << 7) & 0x7c00)
}

/// `pixel_to_colorref_555`
pub(crate) unsafe extern "C" fn pixel_to_colorref_555(_dib: *const DibInfo, p: u32) -> u32 {
    let (r, g, b) = unpack_555(p);
    r | g << 8 | b << 16
}

/// `create_rop_masks_16`: the 8x8 and/xor pattern of a hatch brush.
pub(crate) unsafe extern "C" fn create_rop_masks_16(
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
        let mut and = (*bits).and as *mut u16;
        let mut xor = (*bits).xor as *mut u16;
        for y in 0..8 {
            let h = *hatch.add(y);
            for x in 0..8 {
                let m = if h & (0x80 >> x) != 0 { fg } else { bg };
                *and.add(x) = m.and as u16;
                *xor.add(x) = m.xor as u16;
            }
            and = and.wrapping_offset(s16(d));
            xor = xor.wrapping_offset(s16(d));
        }
    }
}

// ------------------------------------------------------------------ format conversion

/// `h` destination rows of `w` pixels from source rows at `sp` (`ss` bytes apart), `px(row, x)`
/// giving destination pixel `x`, each row zero-padded by `pad` bytes.
///
/// # Safety
/// dibdrv contract for `convert_to`.
#[allow(
    clippy::too_many_arguments,
    reason = "one row loop shared by every source format"
)]
#[inline(always)]
unsafe fn rows16(
    mut dp: *mut u16,
    ds: isize,
    w: usize,
    h: i32,
    pad: usize,
    mut sp: *const u8,
    ss: isize,
    px: impl Fn(*const u8, usize) -> u16,
) {
    for _ in 0..h {
        for (x, o) in row(dp, w).iter_mut().enumerate() {
            *o = px(sp, x);
        }
        if pad != 0 {
            // SAFETY: the function's contract (the padding is inside the destination row).
            unsafe { ptr::write_bytes(dp.add(w) as *mut u8, 0, pad) };
        }
        dp = dp.wrapping_offset(ds);
        sp = sp.wrapping_offset(ss);
    }
}

/// `memcpy` of whole 16 bpp rows (Wine's same-format paths), padding zeroed.
///
/// # Safety
/// dibdrv contract for `convert_to`.
#[inline(always)]
unsafe fn copy16(d: &DibInfo, s: &DibInfo, sr: &Rect, w: usize, h: i32, pad: usize) {
    // SAFETY: the function's contract.
    unsafe {
        let mut dp = p16(d, 0, 0) as *mut u8;
        let mut sp = p16(s, sr.left, sr.top) as *const u8;
        if s.stride > 0 && s.stride == d.stride && pad == 0 {
            ptr::copy_nonoverlapping(sp, dp, h.max(0) as usize * s.stride as usize);
            return;
        }
        for _ in 0..h {
            ptr::copy_nonoverlapping(sp, dp, w * 2);
            if pad != 0 {
                ptr::write_bytes(dp.add(w * 2), 0, pad);
            }
            dp = dp.wrapping_offset(d.stride as isize);
            sp = sp.wrapping_offset(s.stride as isize);
        }
    }
}

/// Shared body of `convert_to_555` / `convert_to_16`.
#[inline(always)]
unsafe fn convert_to<const F555: bool>(d: &DibInfo, s: &DibInfo, sr: &Rect) {
    // SAFETY: the callers' dibdrv contract (`dst` is a fresh DIB at least as big as `sr`, `src`
    // covers `sr`).
    unsafe {
        let dp = p16(d, 0, 0);
        let w = (sr.right - sr.left).max(0) as usize;
        let h = (sr.bottom - sr.top).max(0);
        let pad = ((d.width.wrapping_add(1) & !1).wrapping_mul(2) - w as i32 * 2).max(0) as usize;
        let ds = s16(d);
        let pk = |(r, g, b): (u32, u32, u32)| -> u16 {
            if F555 {
                pack_555(r & 0xff, g & 0xff, b & 0xff) as u16
            } else {
                rgb_to_pixel_masks(d, r, g, b) as u16
            }
        };
        match s.bit_count {
            32 => {
                let k = kind_32(s);
                rows16(
                    dp,
                    ds,
                    w,
                    h,
                    pad,
                    p32(s, sr.left, sr.top) as *const u8,
                    s32(s) * 4,
                    |sp, x| pk(rgb_of_32(s, k, *(sp as *const u32).add(x))),
                );
            }
            24 => rows16(
                dp,
                ds,
                w,
                h,
                pad,
                p24(s, sr.left, sr.top) as *const u8,
                s.stride as isize,
                |sp, x| {
                    let p = sp.add(x * 3);
                    pk((*p.add(2) as u32, *p.add(1) as u32, *p as u32))
                },
            ),
            16 => {
                let same = if F555 {
                    is_555(s)
                } else {
                    !is_555(s)
                        && s.red_mask == d.red_mask
                        && s.green_mask == d.green_mask
                        && s.blue_mask == d.blue_mask
                };
                if same {
                    copy16(d, s, sr, w, h, pad);
                } else {
                    let k = kind_16(s);
                    rows16(
                        dp,
                        ds,
                        w,
                        h,
                        pad,
                        p16(s, sr.left, sr.top) as *const u8,
                        s16(s) * 2,
                        |sp, x| pk(rgb_of_16(s, k, *(sp as *const u16).add(x) as u32)),
                    );
                }
            }
            8 | 4 | 1 => {
                let n = 1usize << s.bit_count;
                let pal = palette(s, n, |q| {
                    if F555 {
                        pack_555(q.red as u32, q.green as u32, q.blue as u32)
                    } else {
                        rgbquad_to_pixel_masks(d, q) & 0xffff
                    }
                });
                let bpp = s.bit_count as usize;
                let (sp, pos0) = match bpp {
                    8 => (p8(s, sr.left, sr.top) as *const u8, 0),
                    4 => (
                        p4(s, sr.left, sr.top) as *const u8,
                        ((s.rect.left + sr.left) & 1) as usize,
                    ),
                    _ => (
                        p1(s, sr.left, sr.top) as *const u8,
                        ((s.rect.left + sr.left) & 7) as usize,
                    ),
                };
                rows16(dp, ds, w, h, pad, sp, s.stride as isize, |sp, x| {
                    pal[crate::prim8::index_at(sp, bpp, pos0 + x)] as u16
                });
            }
            _ => {}
        }
    }
}

/// `convert_to_555`
pub(crate) unsafe extern "C" fn convert_to_555(
    dst: *mut DibInfo,
    src: *const DibInfo,
    sr: *const Rect,
    _dither: i32,
) {
    // SAFETY: dibdrv contract.
    unsafe { convert_to::<true>(&*dst, &*src, &*sr) }
}

/// `convert_to_16`
pub(crate) unsafe extern "C" fn convert_to_16(
    dst: *mut DibInfo,
    src: *const DibInfo,
    sr: *const Rect,
    _dither: i32,
) {
    // SAFETY: dibdrv contract.
    unsafe { convert_to::<false>(&*dst, &*src, &*sr) }
}

// ------------------------------------------------------------------ StretchBlt rows

/// `stretch_row_16`
pub(crate) unsafe extern "C" fn stretch_row_16(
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
        let mut dp = p16(&*dst, (*dst_start).x, (*dst_start).y);
        let mut sp = p16(&*src, (*src_start).x, (*src_start).y) as *const u16;
        let mut err = p.err_start;
        let codes = RopCodes::new(stretch_rop(mode));
        let plain = mode == STRETCH_DELETESCANS || keep_dst == 0;
        for _ in 0..p.length {
            *dp = if plain {
                *sp
            } else {
                codes.apply(*dp as u32, *sp as u32) as u16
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

/// `shrink_row_16`
pub(crate) unsafe extern "C" fn shrink_row_16(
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
        let mut dp = p16(&*dst, (*dst_start).x, (*dst_start).y);
        let mut sp = p16(&*src, (*src_start).x, (*src_start).y) as *const u16;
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
        let init: u16 = if mode == STRETCH_ANDSCANS { 0xffff } else { 0 };
        let mut new_pix = true;
        for _ in 0..p.length {
            if new_pix && keep_dst == 0 {
                *dp = init;
            }
            *dp = codes.apply(*dp as u32, *sp as u32) as u16;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_unpack_555() {
        for v in [0u32, 0x7fff, 0x1234, 0x7c00, 0x03e0, 0x001f] {
            let (r, g, b) = unpack_555(v);
            assert_eq!(pack_555(r, g, b), v);
            assert_eq!(pack_555_rgb(r << 16 | g << 8 | b), v);
        }
    }

    #[test]
    fn gradient_555_clamps() {
        let mut v = [TriVertex::default(); 3];
        v[1].red = 0xffff;
        // pos past len wraps the unsigned arithmetic; the component is clamped to 0..=31
        assert!(gradient_rgb_555(&v, 5, 3, 0, 0) >> 10 <= 31);
        assert_eq!(gradient_rgb_555(&v, 3, 3, 0, 0) >> 10, 31);
        assert_eq!(gradient_rgb_555(&v, 0, 3, 0, 0) >> 10, 0);
    }
}
