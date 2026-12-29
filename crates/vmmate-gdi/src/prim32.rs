// Ported from Wine's dlls/win32u/dibdrv/primitives.c (Copyright 2011 Huw Davies) and related
// dibdrv/dib.c code; Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! The 32 bpp DIB primitives (`funcs_8888` and `funcs_32` of win32u's dibdrv), bit-exact with
//! Wine's `primitives.c` (the oracle tests compare every output byte), written for speed:
//! slices over destination rows so fills and blends vectorise, ROP2 loops monomorphised per ROP.
//!
//! Every function here is called by win32u's dibdrv through the primitive table with the same
//! contract as Wine's own: the DIBs are valid, every rectangle has been clipped to them, and the
//! pattern/mask/glyph sources cover the requested area. The `// SAFETY:` comments refer to it as
//! "the dibdrv contract".

use crate::color::{
    RopCodes, color_table_entries, is_555, is_8888, lens_888, masks_to_rgb, rgb_to_pixel_masks,
    rgbquad_to_pixel_masks, sdiv, sdiv64, udiv,
};
use crate::px::{p1, p4, p8, p16, p24, p32, s16, s32};
use crate::types::c::*;
use crate::types::*;
use crate::with_rop2;
use core::ptr;

#[inline]
fn row<'a>(p: *mut u32, len: i32) -> &'a mut [u32] {
    // SAFETY: only called on destination rows inside the clipped rectangle (dibdrv contract);
    // no other reference to that row exists while the slice lives.
    unsafe { core::slice::from_raw_parts_mut(p, len.max(0) as usize) }
}

// ------------------------------------------------------------------ fills and lines

/// `solid_rects_32`
pub(crate) unsafe extern "C" fn solid_rects_32(
    dib: *const DibInfo,
    num: i32,
    rc: *const Rect,
    and: u32,
    xor: u32,
) {
    // SAFETY: dibdrv contract (`num` rectangles, each clipped to the DIB).
    unsafe {
        let d = &*dib;
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut start = p32(d, r.left, r.top);
            let w = r.right - r.left;
            for _ in r.top..r.bottom {
                let line = row(start, w);
                if and != 0 {
                    for p in line.iter_mut() {
                        *p = (*p & and) ^ xor;
                    }
                } else {
                    line.fill(xor);
                }
                start = start.wrapping_offset(s32(d));
            }
        }
    }
}

/// `solid_line_32`
pub(crate) unsafe extern "C" fn solid_line_32(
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
        let mut ptr = p32(d, (*start).x, (*start).y);
        let mut err = p.err_start;
        let vstep = ((d.stride as isize) * p.y_inc as isize) / 4;
        let (major, minor) = if p.x_major != 0 {
            (p.x_inc as isize, vstep)
        } else {
            (vstep, p.x_inc as isize)
        };
        for _ in 0..p.length {
            *ptr = (*ptr & and) ^ xor;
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

/// `calc_offset`: where in a pattern of `size` pixels, tiled from `origin`, the pixel at `edge`
/// falls (always in `0..size`). Wine computes `edge - origin` in `int`; the brush origin is the
/// app's own (`SetBrushOrgEx`, unchecked), so that difference overflows for origins near the
/// ends of the range and Wine's offset then lands outside the pattern (past the brush rows: a
/// heap over-read, and a negative run length in the copy paths). Computed in 64 bits it is the
/// same value wherever Wine's does not overflow (GZ1 fuzz find).
#[inline]
pub(crate) fn calc_offset(edge: i32, size: i32, origin: i32) -> i32 {
    if size == 0 {
        return 0;
    }
    (edge as i64 - origin as i64).rem_euclid(size as i64) as i32
}

/// `pattern_rects_32`
pub(crate) unsafe extern "C" fn pattern_rects_32(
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
        let bstride = s32(b);
        let (bw, bh) = (b.width, b.height);
        let xor0 = bits.xor as *const u32;
        let and0 = bits.and as *const u32;
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let ox = calc_offset(r.left, bw, (*origin).x);
            let mut oy = calc_offset(r.top, bh, (*origin).y);
            let w = r.right - r.left;
            let mut start = p32(d, r.left, r.top);
            let mut start_xor = xor0.wrapping_offset(((oy as isize) * b.stride as isize) / 4);
            if !and0.is_null() {
                let mut start_and = and0.wrapping_offset(((oy as isize) * b.stride as isize) / 4);
                for _ in r.top..r.bottom {
                    let line = row(start, w);
                    let mut bx = ox;
                    for p in line.iter_mut() {
                        *p = (*p & *start_and.offset(bx as isize)) ^ *start_xor.offset(bx as isize);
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
                        start_and = start_and.wrapping_offset(bstride);
                        start_xor = start_xor.wrapping_offset(bstride);
                    }
                    start = start.wrapping_offset(s32(d));
                }
            } else {
                for _ in r.top..r.bottom {
                    let mut x = 0;
                    let mut bx = ox;
                    while x < w {
                        let len = (w - x).min(bw - bx);
                        ptr::copy_nonoverlapping(
                            start_xor.offset(bx as isize),
                            start.offset(x as isize),
                            len as usize,
                        );
                        x += len;
                        bx = 0;
                    }
                    start_xor = start_xor.wrapping_offset(bstride);
                    oy += 1;
                    if oy == bh {
                        start_xor = xor0;
                        oy = 0;
                    }
                    start = start.wrapping_offset(s32(d));
                }
            }
        }
    }
}

// ------------------------------------------------------------------ blits

/// `copy_rect_32`: ROP2 blit between 32 bpp DIBs of the same format, overlap-safe.
pub(crate) unsafe extern "C" fn copy_rect_32(
    dst: *const DibInfo,
    rc: *const Rect,
    src: *const DibInfo,
    origin: *const Point,
    rop2: i32,
    overlap: i32,
) {
    // SAFETY: dibdrv contract; source and destination may be the same bitmap (overlap flags say
    // which direction is safe), so this works on raw pointers only.
    unsafe {
        let (d, s, r, o) = (&*dst, &*src, *rc, *origin);
        let (mut dp, mut sp, ds, ss);
        if overlap & OVERLAP_BELOW != 0 {
            dp = p32(d, r.left, r.bottom - 1);
            sp = p32(s, o.x, o.y + r.bottom - r.top - 1) as *const u32;
            ds = -s32(d);
            ss = -s32(s);
        } else {
            dp = p32(d, r.left, r.top);
            sp = p32(s, o.x, o.y) as *const u32;
            ds = s32(d);
            ss = s32(s);
        }
        let w = (r.right - r.left).max(0) as usize;
        let h = r.bottom - r.top;
        if rop2 == R2_COPYPEN {
            for _ in 0..h.max(0) {
                ptr::copy(sp, dp, w);
                dp = dp.wrapping_offset(ds);
                sp = sp.wrapping_offset(ss);
            }
            return;
        }
        let rev = overlap & OVERLAP_RIGHT != 0;
        with_rop2!(rop2, f => {
            for _ in 0..h.max(0) {
                if rev {
                    for x in (0..w).rev() {
                        *dp.add(x) = f(*dp.add(x), *sp.add(x));
                    }
                } else if (sp as usize).abs_diff(dp as usize) >= w * 4 {
                    // the rows do not overlap: a vectorisable loop over slices
                    let dl = row(dp, w as i32);
                    let sl = core::slice::from_raw_parts(sp, w);
                    for (dv, &sv) in dl.iter_mut().zip(sl) {
                        *dv = f(*dv, sv);
                    }
                } else {
                    for x in 0..w {
                        *dp.add(x) = f(*dp.add(x), *sp.add(x));
                    }
                }
                dp = dp.wrapping_offset(ds);
                sp = sp.wrapping_offset(ss);
            }
        });
    }
}

#[inline]
fn blend_color(dst: u32, src: u32, alpha: u32) -> u32 {
    let (dst, src) = (dst & 0xff, src & 0xff);
    ((src * alpha + dst * (255 - alpha) + 127) / 255) & 0xff
}

#[inline]
fn blend_argb_constant_alpha(dst: u32, src: u32, alpha: u32) -> u32 {
    blend_color(dst, src, alpha)
        | blend_color(dst >> 8, src >> 8, alpha) << 8
        | blend_color(dst >> 16, src >> 16, alpha) << 16
        | blend_color(dst >> 24, src >> 24, alpha) << 24
}

#[inline]
fn blend_argb_no_src_alpha(dst: u32, src: u32, alpha: u32) -> u32 {
    blend_color(dst, src, alpha)
        | blend_color(dst >> 8, src >> 8, alpha) << 8
        | blend_color(dst >> 16, src >> 16, alpha) << 16
        | blend_color(dst >> 24, 255, alpha) << 24
}

#[inline]
fn blend_argb_premul(dst: u32, b: u32, g: u32, r: u32, a: u32) -> u32 {
    let inv = 255 - a;
    (b + ((dst & 0xff) * inv + 127) / 255)
        | (g + (((dst >> 8) & 0xff) * inv + 127) / 255) << 8
        | (r + (((dst >> 16) & 0xff) * inv + 127) / 255) << 16
        | (a + ((dst >> 24) * inv + 127) / 255) << 24
}

#[inline]
fn blend_argb(dst: u32, src: u32) -> u32 {
    blend_argb_premul(
        dst,
        src & 0xff,
        (src >> 8) & 0xff,
        (src >> 16) & 0xff,
        src >> 24,
    )
}

#[inline]
fn blend_argb_alpha(dst: u32, src: u32, alpha: u32) -> u32 {
    let b = ((src & 0xff) * alpha + 127) / 255;
    let g = (((src >> 8) & 0xff) * alpha + 127) / 255;
    let r = (((src >> 16) & 0xff) * alpha + 127) / 255;
    let a = ((src >> 24) * alpha + 127) / 255;
    blend_argb_premul(dst, b, g, r, a)
}

#[inline]
pub(crate) fn blend_rgb(dr: u32, dg: u32, db: u32, src: u32, blend: BlendFunction) -> u32 {
    let (dr, dg, db) = (dr & 0xff, dg & 0xff, db & 0xff);
    let ca = blend.source_constant_alpha as u32;
    if blend.alpha_format & AC_SRC_ALPHA != 0 {
        let sb = ((src & 0xff) * ca + 127) / 255;
        let sg = (((src >> 8) & 0xff) * ca + 127) / 255;
        let sr = (((src >> 16) & 0xff) * ca + 127) / 255;
        let a = ((src >> 24) * ca + 127) / 255;
        return (sb + (db * (255 - a) + 127) / 255)
            | (sg + (dg * (255 - a) + 127) / 255) << 8
            | (sr + (dr * (255 - a) + 127) / 255) << 16;
    }
    blend_color(db, src, ca)
        | blend_color(dg, src >> 8, ca) << 8
        | blend_color(dr, src >> 16, ca) << 16
}

/// Runs `f(dst_pixel, src_pixel) -> new dst` over each rectangle (src at `rc + offset`).
#[inline(always)]
unsafe fn blend_loop(
    d: &DibInfo,
    num: i32,
    rc: *const Rect,
    s: &DibInfo,
    off: Point,
    mut f: impl FnMut(u32, u32) -> u32,
) {
    // SAFETY: dibdrv contract; source and destination are distinct DIB sections or, when
    // they share bits, are read and written through raw pointers only.
    unsafe {
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut sp = p32(s, r.left + off.x, r.top + off.y) as *const u32;
            let mut dp = p32(d, r.left, r.top);
            let w = (r.right - r.left).max(0) as usize;
            for _ in r.top..r.bottom {
                for x in 0..w {
                    *dp.add(x) = f(*dp.add(x), *sp.add(x));
                }
                dp = dp.wrapping_offset(s32(d));
                sp = sp.wrapping_offset(s32(s));
            }
        }
    }
}

/// `blend_rects_8888` (AlphaBlend into a.8.8.8)
pub(crate) unsafe extern "C" fn blend_rects_8888(
    dst: *const DibInfo,
    num: i32,
    rc: *const Rect,
    src: *const DibInfo,
    offset: *const Point,
    blend: BlendFunction,
) {
    // SAFETY: dibdrv contract.
    unsafe {
        let (d, s, off) = (&*dst, &*src, *offset);
        let ca = blend.source_constant_alpha as u32;
        if blend.alpha_format & AC_SRC_ALPHA != 0 {
            if ca == 255 {
                blend_loop(d, num, rc, s, off, blend_argb);
            } else {
                blend_loop(d, num, rc, s, off, |dv, sv| blend_argb_alpha(dv, sv, ca));
            }
        } else if s.compression == BI_RGB {
            blend_loop(d, num, rc, s, off, |dv, sv| {
                blend_argb_constant_alpha(dv, sv, ca)
            });
        } else {
            blend_loop(d, num, rc, s, off, |dv, sv| {
                blend_argb_no_src_alpha(dv, sv, ca)
            });
        }
    }
}

/// `blend_rects_32`
pub(crate) unsafe extern "C" fn blend_rects_32(
    dst: *const DibInfo,
    num: i32,
    rc: *const Rect,
    src: *const DibInfo,
    offset: *const Point,
    blend: BlendFunction,
) {
    // SAFETY: dibdrv contract.
    unsafe {
        let (d, s, off) = (&*dst, &*src, *offset);
        if lens_888(d) {
            let (rs, gs, bs) = (
                d.red_shift as u32,
                d.green_shift as u32,
                d.blue_shift as u32,
            );
            blend_loop(d, num, rc, s, off, |dv, sv| {
                let v = blend_rgb(
                    dv.wrapping_shr(rs),
                    dv.wrapping_shr(gs),
                    dv.wrapping_shr(bs),
                    sv,
                    blend,
                );
                (v & 0xff).wrapping_shl(bs)
                    | ((v >> 8) & 0xff).wrapping_shl(gs)
                    | ((v >> 16) & 0xff).wrapping_shl(rs)
            });
        } else {
            blend_loop(d, num, rc, s, off, |dv, sv| {
                let (r, g, b) = masks_to_rgb(d, dv);
                let v = blend_rgb(r, g, b, sv, blend);
                rgb_to_pixel_masks(d, v >> 16, v >> 8, v)
            });
        }
    }
}

// ------------------------------------------------------------------ gradients

#[inline]
fn grad_c(c0: u16, c1: u16, pos: u32, len: u32) -> u32 {
    (udiv(
        (c0 as u32)
            .wrapping_mul(len.wrapping_sub(pos))
            .wrapping_add((c1 as u32).wrapping_mul(pos)),
        len,
    ) / 256)
        & 0xff
}

#[inline]
pub(crate) fn gradient_rgb_24(v: &[TriVertex; 3], pos: u32, len: u32) -> u32 {
    grad_c(v[0].red, v[1].red, pos, len) << 16
        | grad_c(v[0].green, v[1].green, pos, len) << 8
        | grad_c(v[0].blue, v[1].blue, pos, len)
}

#[inline]
fn gradient_rgb_8888(v: &[TriVertex; 3], pos: u32, len: u32) -> u32 {
    grad_c(v[0].alpha, v[1].alpha, pos, len) << 24 | gradient_rgb_24(v, pos, len)
}

#[inline]
fn edge_coord(y: i32, x1: i32, y1: i32, x2: i32, y2: i32) -> i32 {
    if x2 > x1 {
        x2.wrapping_add(sdiv(
            y.wrapping_sub(y2).wrapping_mul(x2.wrapping_sub(x1)),
            y2.wrapping_sub(y1),
        ))
    } else {
        x1.wrapping_add(sdiv(
            y.wrapping_sub(y1).wrapping_mul(x2.wrapping_sub(x1)),
            y2.wrapping_sub(y1),
        ))
    }
}

#[inline]
pub(crate) fn triangle_coords(v: &[TriVertex; 3], rc: &Rect, y: i32) -> (i32, i32) {
    let x1 = if y < v[1].y {
        edge_coord(y, v[0].x, v[0].y, v[1].x, v[1].y)
    } else {
        edge_coord(y, v[1].x, v[1].y, v[2].x, v[2].y)
    };
    let x2 = edge_coord(y, v[0].x, v[0].y, v[2].x, v[2].y);
    (rc.left.max(x1.min(x2)), rc.right.min(x1.max(x2)))
}

#[inline]
pub(crate) fn triangle_det(v: &[TriVertex; 3]) -> i32 {
    (v[2].y.wrapping_sub(v[1].y))
        .wrapping_mul(v[2].x.wrapping_sub(v[0].x))
        .wrapping_sub((v[2].x.wrapping_sub(v[1].x)).wrapping_mul(v[2].y.wrapping_sub(v[0].y)))
}

#[inline]
fn tri_c(c: [u16; 3], l1: i64, l2: i64, det: i32) -> u32 {
    let det = det as i64;
    let n = (c[0] as i64)
        .wrapping_mul(l1)
        .wrapping_add((c[1] as i64).wrapping_mul(l2))
        .wrapping_add((c[2] as i64).wrapping_mul(det.wrapping_sub(l1).wrapping_sub(l2)));
    (sdiv64(n, det) / 256) as u8 as u32
}

#[inline]
pub(crate) fn triangle_weights(v: &[TriVertex; 3], x: i32, y: i32) -> (i64, i64) {
    let l1 = (v[1].y.wrapping_sub(v[2].y))
        .wrapping_mul(x.wrapping_sub(v[2].x))
        .wrapping_sub((v[1].x.wrapping_sub(v[2].x)).wrapping_mul(y.wrapping_sub(v[2].y)));
    let l2 = (v[2].y.wrapping_sub(v[0].y))
        .wrapping_mul(x.wrapping_sub(v[2].x))
        .wrapping_sub((v[2].x.wrapping_sub(v[0].x)).wrapping_mul(y.wrapping_sub(v[2].y)));
    (l1 as i64, l2 as i64)
}

#[inline]
pub(crate) fn gradient_triangle_24(v: &[TriVertex; 3], x: i32, y: i32, det: i32) -> u32 {
    let (l1, l2) = triangle_weights(v, x, y);
    tri_c([v[0].red, v[1].red, v[2].red], l1, l2, det) << 16
        | tri_c([v[0].green, v[1].green, v[2].green], l1, l2, det) << 8
        | tri_c([v[0].blue, v[1].blue, v[2].blue], l1, l2, det)
}

#[inline]
fn gradient_triangle_8888(v: &[TriVertex; 3], x: i32, y: i32, det: i32) -> u32 {
    let (l1, l2) = triangle_weights(v, x, y);
    tri_c([v[0].alpha, v[1].alpha, v[2].alpha], l1, l2, det) << 24
        | gradient_triangle_24(v, x, y, det)
}

/// Shared body of `gradient_rect_8888`/`_32`: `pix_h(pos, len)`, `pix_t(x, y, det)` give a pixel.
#[inline(always)]
unsafe fn gradient_rect(
    d: &DibInfo,
    rc: &Rect,
    v: &[TriVertex; 3],
    mode: i32,
    pix_h: impl Fn(u32, u32) -> u32,
    pix_t: impl Fn(i32, i32, i32) -> u32,
) -> i32 {
    // SAFETY: dibdrv contract (`rc` clipped to the DIB; `v` points at the three vertices).
    unsafe {
        let mut p = p32(d, rc.left, rc.top);
        let w = rc.right - rc.left;
        match mode {
            GRADIENT_FILL_RECT_H => {
                let first = row(p, w);
                for (x, px) in first.iter_mut().enumerate() {
                    *px = pix_h(
                        (rc.left + x as i32).wrapping_sub(v[0].x) as u32,
                        v[1].x.wrapping_sub(v[0].x) as u32,
                    );
                }
                for _ in rc.top + 1..rc.bottom {
                    ptr::copy_nonoverlapping(p, p.wrapping_offset(s32(d)), w.max(0) as usize);
                    p = p.wrapping_offset(s32(d));
                }
            }
            GRADIENT_FILL_RECT_V => {
                for y in rc.top..rc.bottom {
                    let val = pix_h(
                        y.wrapping_sub(v[0].y) as u32,
                        v[1].y.wrapping_sub(v[0].y) as u32,
                    );
                    row(p, w).fill(val);
                    p = p.wrapping_offset(s32(d));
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
                        *p.offset((x - rc.left) as isize) = pix_t(x, y, det);
                    }
                    p = p.wrapping_offset(s32(d));
                }
            }
            _ => {}
        }
        1
    }
}

/// `gradient_rect_8888`
pub(crate) unsafe extern "C" fn gradient_rect_8888(
    dib: *const DibInfo,
    rc: *const Rect,
    v: *const TriVertex,
    mode: i32,
) -> i32 {
    // SAFETY: dibdrv contract; `v` has two (rectangles) or three (triangles) vertices, and
    // Wine's own code reads the third only for triangles, as does this.
    unsafe {
        let v3 = vertices(v, mode);
        gradient_rect(
            &*dib,
            &*rc,
            &v3,
            mode,
            |p, l| gradient_rgb_8888(&v3, p, l),
            |x, y, det| gradient_triangle_8888(&v3, x, y, det),
        )
    }
}

/// `gradient_rect_32`
pub(crate) unsafe extern "C" fn gradient_rect_32(
    dib: *const DibInfo,
    rc: *const Rect,
    v: *const TriVertex,
    mode: i32,
) -> i32 {
    // SAFETY: as gradient_rect_8888.
    unsafe {
        let d = &*dib;
        let v3 = vertices(v, mode);
        let to_pixel = |val: u32| {
            if lens_888(d) {
                (val & 0xff).wrapping_shl(d.blue_shift as u32)
                    | ((val >> 8) & 0xff).wrapping_shl(d.green_shift as u32)
                    | ((val >> 16) & 0xff).wrapping_shl(d.red_shift as u32)
            } else {
                rgb_to_pixel_masks(d, val >> 16, val >> 8, val)
            }
        };
        gradient_rect(
            d,
            &*rc,
            &v3,
            mode,
            |p, l| to_pixel(gradient_rgb_24(&v3, p, l)),
            |x, y, det| to_pixel(gradient_triangle_24(&v3, x, y, det)),
        )
    }
}

/// The vertices of one gradient call (the third only exists for triangles).
///
/// # Safety
/// `v` points at 2 vertices, or 3 when `mode` is `GRADIENT_FILL_TRIANGLE`.
#[inline]
pub(crate) unsafe fn vertices(v: *const TriVertex, mode: i32) -> [TriVertex; 3] {
    // SAFETY: the function's contract.
    unsafe {
        [
            *v,
            *v.add(1),
            if mode == GRADIENT_FILL_TRIANGLE {
                *v.add(2)
            } else {
                TriVertex::default()
            },
        ]
    }
}

// ------------------------------------------------------------------ masks and glyphs

/// `mask_rect_32`: a 1 bpp source through its two colours and a ROP2.
pub(crate) unsafe extern "C" fn mask_rect_32(
    dst: *const DibInfo,
    rc: *const Rect,
    src: *const DibInfo,
    origin: *const Point,
    rop2: i32,
) {
    // SAFETY: dibdrv contract (`src` is 1 bpp and covers `origin` + the rectangle).
    unsafe {
        let (d, s, r, o) = (&*dst, &*src, *rc, *origin);
        let table = color_table_entries(s, 2);
        let mut colors = [0u32; 2];
        for (i, c) in colors.iter_mut().enumerate() {
            let q = table[i];
            *c = if is_8888(d) {
                (q.red as u32) << 16 | (q.green as u32) << 8 | q.blue as u32
            } else {
                rgbquad_to_pixel_masks(d, q)
            };
        }
        let mut dp = p32(d, r.left, r.top);
        let mut sp = p1(s, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        let pos0 = (o.x & 7) as usize;
        let (c0, c1) = (colors[0], colors[1]);
        with_rop2!(rop2, f => {
            for _ in r.top..r.bottom {
                let line = row(dp, w as i32);
                let bit = |pos: usize| (*sp.add(pos / 8) >> (7 - (pos & 7))) & 1 != 0;
                // leading pixels up to a source byte boundary, then 8 pixels per source byte
                let head = ((8 - pos0) & 7).min(w);
                let (lead, rest) = line.split_at_mut(head);
                for (x, px) in lead.iter_mut().enumerate() {
                    *px = f(*px, if bit(pos0 + x) { c1 } else { c0 });
                }
                let mut byte = sp.add((pos0 + head) / 8);
                let (chunks, tail) = rest.as_chunks_mut::<8>();
                for chunk in chunks {
                    let b = *byte;
                    for (k, px) in chunk.iter_mut().enumerate() {
                        *px = f(*px, if b & (0x80 >> k) != 0 { c1 } else { c0 });
                    }
                    byte = byte.add(1);
                }
                for (k, px) in tail.iter_mut().enumerate() {
                    *px = f(*px, if *byte & (0x80 >> k) != 0 { c1 } else { c0 });
                }
                dp = dp.wrapping_offset(s32(d));
                sp = sp.wrapping_offset(s.stride as isize);
            }
        });
    }
}

#[inline]
fn aa_color(dst: u32, text: u32, min_comp: u8, max_comp: u8) -> u32 {
    let (dst, text) = (dst & 0xff, text & 0xff);
    if dst == text {
        return dst;
    }
    if dst > text {
        let diff = dst - text;
        let range = (max_comp as u32).wrapping_sub(text);
        (text.wrapping_add(udiv(diff.wrapping_mul(range), 0xff - text))) & 0xff
    } else {
        let diff = text - dst;
        let range = text.wrapping_sub(min_comp as u32);
        (text.wrapping_sub(udiv(diff.wrapping_mul(range), text))) & 0xff
    }
}

#[inline]
pub(crate) fn aa_rgb(r: u32, g: u32, b: u32, text: u32, range: &IntensityRange) -> u32 {
    aa_color(b, text, range.b_min, range.b_max)
        | aa_color(g, text >> 8, range.g_min, range.g_max) << 8
        | aa_color(r, text >> 16, range.r_min, range.r_max) << 16
}

#[inline(always)]
unsafe fn glyph_loop(
    d: &DibInfo,
    r: Rect,
    glyph: &DibInfo,
    o: Point,
    text_pixel: u32,
    ranges: *const IntensityRange,
    aa: impl Fn(u32, &IntensityRange) -> u32,
) {
    // SAFETY: dibdrv contract (`glyph` is an 8 bpp coverage map covering the rectangle,
    // `ranges` has 17 entries).
    unsafe {
        let mut dp = p32(d, r.left, r.top);
        let mut gp = p8(glyph, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        for _ in r.top..r.bottom {
            let line = row(dp, w as i32);
            let g = core::slice::from_raw_parts(gp, w);
            for (px, &cov) in line.iter_mut().zip(g) {
                if cov <= 1 {
                    continue;
                }
                if cov >= 16 {
                    *px = text_pixel;
                    continue;
                }
                *px = aa(*px, &*ranges.add(cov as usize));
            }
            dp = dp.wrapping_offset(s32(d));
            gp = gp.wrapping_offset(glyph.stride as isize);
        }
    }
}

/// `draw_glyph_8888`
pub(crate) unsafe extern "C" fn draw_glyph_8888(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    ranges: *const IntensityRange,
) {
    // SAFETY: dibdrv contract.
    unsafe {
        glyph_loop(&*dib, *rc, &*glyph, *origin, text_pixel, ranges, |p, rg| {
            aa_rgb(p >> 16, p >> 8, p, text_pixel, rg)
        });
    }
}

/// `draw_glyph_32`
pub(crate) unsafe extern "C" fn draw_glyph_32(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    ranges: *const IntensityRange,
) {
    // SAFETY: dibdrv contract.
    unsafe {
        let d = &*dib;
        let (tr, tg, tb) = masks_to_rgb(d, text_pixel);
        let text = tr << 16 | tg << 8 | tb;
        glyph_loop(d, *rc, &*glyph, *origin, text_pixel, ranges, |p, rg| {
            let (r, g, b) = masks_to_rgb(d, p);
            let v = aa_rgb(r, g, b, text, rg);
            rgb_to_pixel_masks(d, v >> 16, v >> 8, v)
        });
    }
}

#[inline]
fn blend_color_gamma(dst: u32, text: u32, alpha: u32, ramp: &FontGammaRamp) -> u32 {
    let (dst, text, alpha) = (dst & 0xff, text & 0xff, alpha & 0xff);
    if alpha == 0 {
        return dst;
    }
    if alpha == 255 {
        return text;
    }
    if dst == text {
        return dst;
    }
    ramp.encode[blend_color(
        ramp.decode[dst as usize] as u32,
        ramp.decode[text as usize] as u32,
        alpha,
    ) as usize] as u32
}

#[inline]
pub(crate) fn blend_subpixel(
    r: u32,
    g: u32,
    b: u32,
    text: u32,
    alpha: u32,
    ramp: Option<&FontGammaRamp>,
) -> u32 {
    if let Some(ramp) = ramp.filter(|r| r.gamma != 1000) {
        return blend_color_gamma(r, text >> 16, alpha >> 16, ramp) << 16
            | blend_color_gamma(g, text >> 8, alpha >> 8, ramp) << 8
            | blend_color_gamma(b, text, alpha, ramp);
    }
    blend_color(r, text >> 16, (alpha >> 16) & 0xff) << 16
        | blend_color(g, text >> 8, (alpha >> 8) & 0xff) << 8
        | blend_color(b, text, alpha & 0xff)
}

#[inline(always)]
unsafe fn subpixel_loop(
    d: &DibInfo,
    r: Rect,
    glyph: &DibInfo,
    o: Point,
    f: impl Fn(u32, u32) -> u32,
) {
    // SAFETY: dibdrv contract (`glyph` is a 32 bpp per-channel coverage map).
    unsafe {
        let mut dp = p32(d, r.left, r.top);
        let mut gp = p32(glyph, o.x, o.y) as *const u32;
        let w = (r.right - r.left).max(0) as usize;
        for _ in r.top..r.bottom {
            let line = row(dp, w as i32);
            let g = core::slice::from_raw_parts(gp, w);
            for (px, &a) in line.iter_mut().zip(g) {
                if a != 0 {
                    *px = f(*px, a);
                }
            }
            dp = dp.wrapping_offset(s32(d));
            gp = gp.wrapping_offset(s32(glyph));
        }
    }
}

/// `draw_subpixel_glyph_8888`
pub(crate) unsafe extern "C" fn draw_subpixel_glyph_8888(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    ramp: *const FontGammaRamp,
) {
    // SAFETY: dibdrv contract; `ramp` is null or a valid gamma ramp.
    unsafe {
        let ramp = ramp.as_ref();
        subpixel_loop(&*dib, *rc, &*glyph, *origin, |p, a| {
            blend_subpixel(p >> 16, p >> 8, p, text_pixel, a, ramp)
        });
    }
}

/// `draw_subpixel_glyph_32`
pub(crate) unsafe extern "C" fn draw_subpixel_glyph_32(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    ramp: *const FontGammaRamp,
) {
    // SAFETY: as draw_subpixel_glyph_8888.
    unsafe {
        let d = &*dib;
        let ramp = ramp.as_ref();
        let (tr, tg, tb) = masks_to_rgb(d, text_pixel);
        let text = tr << 16 | tg << 8 | tb;
        subpixel_loop(d, *rc, &*glyph, *origin, |p, a| {
            let (r, g, b) = masks_to_rgb(d, p);
            let v = blend_subpixel(r, g, b, text, a, ramp);
            rgb_to_pixel_masks(d, v >> 16, v >> 8, v)
        });
    }
}

// ------------------------------------------------------------------ pixels and colours

/// `get_pixel_32`
pub(crate) unsafe extern "C" fn get_pixel_32(dib: *const DibInfo, x: i32, y: i32) -> u32 {
    // SAFETY: dibdrv contract (the point is inside the DIB).
    unsafe { *p32(&*dib, x, y) }
}

/// `colorref_to_pixel_888`
pub(crate) unsafe extern "C" fn colorref_to_pixel_888(_dib: *const DibInfo, c: u32) -> u32 {
    ((c >> 16) & 0xff) | (c & 0xff00) | ((c << 16) & 0xff0000)
}

/// `colorref_to_pixel_masks`
pub(crate) unsafe extern "C" fn colorref_to_pixel_masks(dib: *const DibInfo, c: u32) -> u32 {
    // SAFETY: `dib` is a valid DIB (dibdrv contract).
    let d = unsafe { &*dib };
    rgb_to_pixel_masks(d, c & 0xff, (c >> 8) & 0xff, (c >> 16) & 0xff)
}

/// `pixel_to_colorref_888`
pub(crate) unsafe extern "C" fn pixel_to_colorref_888(_dib: *const DibInfo, p: u32) -> u32 {
    ((p >> 16) & 0xff) | (p & 0xff00) | ((p << 16) & 0xff0000)
}

/// `pixel_to_colorref_masks`
pub(crate) unsafe extern "C" fn pixel_to_colorref_masks(dib: *const DibInfo, p: u32) -> u32 {
    // SAFETY: `dib` is a valid DIB (dibdrv contract).
    let d = unsafe { &*dib };
    let (r, g, b) = masks_to_rgb(d, p);
    (r & 0xff) | (g & 0xff) << 8 | (b & 0xff) << 16
}

/// `create_rop_masks_32`: the 8x8 and/xor pattern of a hatch brush.
pub(crate) unsafe extern "C" fn create_rop_masks_32(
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
        let mut and = (*bits).and as *mut u32;
        let mut xor = (*bits).xor as *mut u32;
        for y in 0..8 {
            let h = *hatch.add(y);
            for x in 0..8 {
                let m = if h & (0x80 >> x) != 0 { fg } else { bg };
                *and.add(x) = m.and;
                *xor.add(x) = m.xor;
            }
            and = and.wrapping_offset(s32(d));
            xor = xor.wrapping_offset(s32(d));
        }
    }
}

// ------------------------------------------------------------------ format conversion

/// The colour table of a <= 8 bpp source as destination pixels: `n` entries like Wine, but entries
/// past the table's `color_table_size` are black instead of Wine's heap over-read
/// ([`color_table_entries`]).
///
/// # Safety
/// `s` is a 1/4/8 bpp DIB whose `color_table` (when non-null) has `color_table_size` entries.
#[inline]
pub(crate) unsafe fn palette(s: &DibInfo, n: usize, f: impl Fn(RgbQuad) -> u32) -> [u32; 256] {
    let mut out = [0u32; 256];
    // SAFETY: the function's contract.
    let t = unsafe { color_table_entries(s, n) };
    for (o, q) in out.iter_mut().zip(t.iter()).take(n) {
        *o = f(*q);
    }
    out
}

/// Shared body of `convert_to_8888` and `convert_to_32`: `rgb(r, g, b)` makes a destination pixel
/// from 8-bit components; `from32` handles 32 bpp sources (they have format-specific fast paths).
#[inline(always)]
unsafe fn convert_to(
    dst: &DibInfo,
    src: &DibInfo,
    sr: &Rect,
    rgb: impl Fn(u32, u32, u32) -> u32,
    from32: impl Fn(Block),
) {
    // SAFETY: dibdrv contract (`dst` is a fresh DIB at least as big as `sr`, `src` covers `sr`).
    unsafe {
        let mut dp = p32(dst, 0, 0);
        let w = sr.right - sr.left;
        let h = sr.bottom - sr.top;
        let pad = ((dst.width - w) * 4).max(0) as usize;
        let wu = w.max(0) as usize;
        let ds = s32(dst);
        let pad_row = |p: *mut u32| {
            if pad != 0 {
                ptr::write_bytes(p.cast::<u8>(), 0, pad);
            }
        };
        match src.bit_count {
            32 => from32(Block {
                dp,
                sp: p32(src, sr.left, sr.top),
                ds,
                ss: s32(src),
                w,
                h,
                pad,
            }),
            24 => {
                let mut sp = p24(src, sr.left, sr.top) as *const u8;
                for _ in 0..h.max(0) {
                    for x in 0..wu {
                        let q = sp.add(x * 3);
                        *dp.add(x) = rgb(*q.add(2) as u32, *q.add(1) as u32, *q as u32);
                    }
                    pad_row(dp.add(wu));
                    dp = dp.wrapping_offset(ds);
                    sp = sp.wrapping_offset(src.stride as isize);
                }
            }
            16 => {
                let mut sp = p16(src, sr.left, sr.top) as *const u16;
                let (rs, gs, bs) = (
                    src.red_shift as u32,
                    src.green_shift as u32,
                    src.blue_shift as u32,
                );
                let five = |v: u32, s: u32| {
                    let c = v.wrapping_shr(s);
                    ((c << 3) & 0xf8) | ((c >> 2) & 0x07)
                };
                let conv: &dyn Fn(u32) -> u32 = if is_555(src) {
                    &|v| {
                        rgb(
                            ((v >> 7) & 0xf8) | ((v >> 12) & 0x07),
                            ((v >> 2) & 0xf8) | ((v >> 7) & 0x07),
                            ((v << 3) & 0xf8) | ((v >> 2) & 0x07),
                        )
                    }
                } else if src.red_len == 5 && src.green_len == 5 && src.blue_len == 5 {
                    &|v| rgb(five(v, rs), five(v, gs), five(v, bs))
                } else if src.red_len == 5 && src.green_len == 6 && src.blue_len == 5 {
                    &|v| {
                        let g = v.wrapping_shr(gs);
                        rgb(
                            five(v, rs),
                            ((g << 2) & 0xfc) | ((g >> 4) & 0x03),
                            five(v, bs),
                        )
                    }
                } else {
                    &|v| {
                        let (r, g, b) = masks_to_rgb(src, v);
                        rgb(r, g, b)
                    }
                };
                for _ in 0..h.max(0) {
                    for x in 0..wu {
                        *dp.add(x) = conv(*sp.add(x) as u32);
                    }
                    pad_row(dp.add(wu));
                    dp = dp.wrapping_offset(ds);
                    sp = sp.wrapping_offset(s16(src));
                }
            }
            8 => {
                let pal = palette(src, 256, |q| {
                    rgb(q.red as u32, q.green as u32, q.blue as u32)
                });
                let mut sp = p8(src, sr.left, sr.top) as *const u8;
                for _ in 0..h.max(0) {
                    for x in 0..wu {
                        *dp.add(x) = pal[*sp.add(x) as usize];
                    }
                    pad_row(dp.add(wu));
                    dp = dp.wrapping_offset(ds);
                    sp = sp.wrapping_offset(src.stride as isize);
                }
            }
            4 => {
                let pal = palette(src, 16, |q| {
                    rgb(q.red as u32, q.green as u32, q.blue as u32)
                });
                let mut sp = p4(src, sr.left, sr.top) as *const u8;
                let pos0 = ((src.rect.left + sr.left) & 1) as usize;
                for _ in 0..h.max(0) {
                    for x in 0..wu {
                        let pos = pos0 + x;
                        let b = *sp.add(pos / 2);
                        *dp.add(x) = pal[if pos & 1 != 0 { b & 0xf } else { b >> 4 } as usize];
                    }
                    pad_row(dp.add(wu));
                    dp = dp.wrapping_offset(ds);
                    sp = sp.wrapping_offset(src.stride as isize);
                }
            }
            1 => {
                let pal = palette(src, 2, |q| rgb(q.red as u32, q.green as u32, q.blue as u32));
                let mut sp = p1(src, sr.left, sr.top) as *const u8;
                let pos0 = ((src.rect.left + sr.left) & 7) as usize;
                for _ in 0..h.max(0) {
                    for x in 0..wu {
                        let pos = pos0 + x;
                        *dp.add(x) = pal[((*sp.add(pos / 8) >> (7 - (pos & 7))) & 1) as usize];
                    }
                    pad_row(dp.add(wu));
                    dp = dp.wrapping_offset(ds);
                    sp = sp.wrapping_offset(src.stride as isize);
                }
            }
            _ => {}
        }
    }
}

/// A block of 32 bpp rows to convert: destination/source starts and strides (pixels), size, padding bytes.
#[derive(Clone, Copy)]
struct Block {
    dp: *mut u32,
    sp: *const u32,
    ds: isize,
    ss: isize,
    w: i32,
    h: i32,
    pad: usize,
}

/// Copies `h` rows of `w` pixels with zero padding, or the whole block at once when the strides
/// agree (Wine's `memcpy` of `h * stride` bytes, gap bytes included).
///
/// # Safety
/// dibdrv contract for `convert_to`.
#[inline]
unsafe fn copy_rows(b: Block, sstride: i32, dstride: i32) {
    let Block {
        dp,
        sp,
        ds,
        ss,
        w,
        h,
        pad,
    } = b;
    // SAFETY: the function's contract.
    unsafe {
        if sstride > 0 && sstride == dstride && pad == 0 {
            ptr::copy_nonoverlapping(
                sp.cast::<u8>(),
                dp.cast::<u8>(),
                (h.max(0) as usize) * sstride as usize,
            );
            return;
        }
        let (mut dp, mut sp) = (dp, sp);
        let wu = w.max(0) as usize;
        for _ in 0..h.max(0) {
            ptr::copy_nonoverlapping(sp, dp, wu);
            if pad != 0 {
                ptr::write_bytes(dp.add(wu).cast::<u8>(), 0, pad);
            }
            dp = dp.wrapping_offset(ds);
            sp = sp.wrapping_offset(ss);
        }
    }
}

/// Maps `h` rows of `w` 32 bpp source pixels through `f`, with zero padding.
///
/// # Safety
/// dibdrv contract for `convert_to`.
#[inline(always)]
unsafe fn map_rows(b: Block, f: impl Fn(u32) -> u32) {
    let Block {
        dp,
        sp,
        ds,
        ss,
        w,
        h,
        pad,
    } = b;
    // SAFETY: the function's contract.
    unsafe {
        let (mut dp, mut sp) = (dp, sp);
        let wu = w.max(0) as usize;
        for _ in 0..h.max(0) {
            let line = row(dp, w);
            let s = core::slice::from_raw_parts(sp, wu);
            for (o, &v) in line.iter_mut().zip(s) {
                *o = f(v);
            }
            if pad != 0 {
                ptr::write_bytes(dp.add(wu).cast::<u8>(), 0, pad);
            }
            dp = dp.wrapping_offset(ds);
            sp = sp.wrapping_offset(ss);
        }
    }
}

/// `convert_to_8888`
pub(crate) unsafe extern "C" fn convert_to_8888(
    dst: *mut DibInfo,
    src: *const DibInfo,
    sr: *const Rect,
    _dither: i32,
) {
    // SAFETY: dibdrv contract.
    unsafe {
        let (d, s) = (&*dst, &*src);
        convert_to(
            d,
            s,
            &*sr,
            |r, g, b| (r << 16) & 0xff0000 | (g << 8) & 0xff00 | b & 0xff,
            |b| {
                if is_8888(s) {
                    copy_rows(b, s.stride, d.stride);
                } else if lens_888(s) {
                    let (rs, gs, bs) = (
                        s.red_shift as u32,
                        s.green_shift as u32,
                        s.blue_shift as u32,
                    );
                    map_rows(b, |v| {
                        (v.wrapping_shr(rs) & 0xff) << 16
                            | (v.wrapping_shr(gs) & 0xff) << 8
                            | (v.wrapping_shr(bs) & 0xff)
                    });
                } else {
                    map_rows(b, |v| {
                        let (r, g, b) = masks_to_rgb(s, v);
                        r << 16 | g << 8 | b
                    });
                }
            },
        );
    }
}

/// `convert_to_32`
pub(crate) unsafe extern "C" fn convert_to_32(
    dst: *mut DibInfo,
    src: *const DibInfo,
    sr: *const Rect,
    _dither: i32,
) {
    // SAFETY: dibdrv contract.
    unsafe {
        let (d, s) = (&*dst, &*src);
        convert_to(
            d,
            s,
            &*sr,
            |r, g, b| rgb_to_pixel_masks(d, r, g, b),
            |b| {
                if is_8888(s) {
                    map_rows(b, |v| rgb_to_pixel_masks(d, v >> 16, v >> 8, v));
                } else if s.red_mask == d.red_mask
                    && s.green_mask == d.green_mask
                    && s.blue_mask == d.blue_mask
                {
                    copy_rows(b, s.stride, d.stride);
                } else if lens_888(s) && lens_888(d) {
                    let (rs, gs, bs) = (
                        s.red_shift as u32,
                        s.green_shift as u32,
                        s.blue_shift as u32,
                    );
                    let (dr, dg, db) = (
                        d.red_shift as u32,
                        d.green_shift as u32,
                        d.blue_shift as u32,
                    );
                    map_rows(b, |v| {
                        (v.wrapping_shr(rs) & 0xff).wrapping_shl(dr)
                            | (v.wrapping_shr(gs) & 0xff).wrapping_shl(dg)
                            | (v.wrapping_shr(bs) & 0xff).wrapping_shl(db)
                    });
                } else {
                    map_rows(b, |v| {
                        let (r, g, b) = masks_to_rgb(s, v);
                        rgb_to_pixel_masks(d, r, g, b)
                    });
                }
            },
        );
    }
}

// ------------------------------------------------------------------ StretchBlt rows

/// `stretch_row_32`
pub(crate) unsafe extern "C" fn stretch_row_32(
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
        let mut dp = p32(&*dst, (*dst_start).x, (*dst_start).y);
        let mut sp = p32(&*src, (*src_start).x, (*src_start).y) as *const u32;
        let mut err = p.err_start;
        let codes = RopCodes::new(stretch_rop(mode));
        let plain = mode == STRETCH_DELETESCANS || keep_dst == 0;
        for _ in 0..p.length {
            *dp = if plain { *sp } else { codes.apply(*dp, *sp) };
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

#[inline]
pub(crate) fn stretch_rop(mode: i32) -> i32 {
    match mode {
        STRETCH_ORSCANS => 15, // R2_MERGEPEN
        STRETCH_ANDSCANS => 9, // R2_MASKPEN
        _ => R2_COPYPEN,
    }
}

/// `shrink_row_32`
pub(crate) unsafe extern "C" fn shrink_row_32(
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
        let mut dp = p32(&*dst, (*dst_start).x, (*dst_start).y);
        let mut sp = p32(&*src, (*src_start).x, (*src_start).y) as *const u32;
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
        let init = if mode == STRETCH_ANDSCANS { !0u32 } else { 0 };
        let mut new_pix = true;
        for _ in 0..p.length {
            if new_pix && keep_dst == 0 {
                *dp = init;
            }
            *dp = codes.apply(*dp, *sp);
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
    fn calc_offset_is_in_the_pattern_for_any_origin() {
        // Wine's values where its int arithmetic does not overflow
        assert_eq!(calc_offset(5, 8, 2), 3);
        assert_eq!(calc_offset(0, 8, 3), 5);
        assert_eq!(calc_offset(0, 8, 8), 0);
        assert_eq!(calc_offset(7, 3, -100), 2);
        assert_eq!(calc_offset(3, 0, 1), 0);
        for origin in [
            i32::MIN,
            i32::MIN + 1,
            i32::MAX,
            i32::MAX - 1,
            -2_147_483_646,
        ] {
            for edge in [0, 1, 8, 299] {
                for size in [1, 3, 5, 8, 17] {
                    let o = calc_offset(edge, size, origin);
                    let want = (edge as i64 - origin as i64).rem_euclid(size as i64) as i32;
                    assert_eq!(o, want, "edge {edge} size {size} origin {origin}");
                }
            }
        }
    }

    /// The fuzz find: a pattern brush at origin (INT_MIN, INT_MIN) tiled from a column whose
    /// offset Wine computes as 5 in a 3-pixel pattern (a negative copy length, then a copy of
    /// gigabytes); every pixel now comes from the pattern.
    #[test]
    fn pattern_rects_with_an_extreme_brush_origin() {
        let (w, h) = (6, 2);
        let mut dst = vec![0u32; (w * h) as usize];
        let xor: Vec<u32> = (0..3 * 2).map(|i| 0x100 + i).collect();
        let fmt = |bits: *mut u32, w: i32, h: i32| DibInfo {
            bit_count: 32,
            width: w,
            height: h,
            compression: BI_RGB,
            rect: Rect {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
            stride: w * 4,
            bits: GdiImageBits {
                ptr: bits.cast(),
                is_copy: 0,
                free: None,
                param: core::ptr::null_mut(),
            },
            red_mask: 0xff0000,
            green_mask: 0xff00,
            blue_mask: 0xff,
            red_shift: 16,
            green_shift: 8,
            blue_shift: 0,
            red_len: 8,
            green_len: 8,
            blue_len: 8,
            color_table: core::ptr::null(),
            color_table_size: 0,
            funcs: core::ptr::null(),
        };
        let d = fmt(dst.as_mut_ptr(), w, h);
        let b = fmt(core::ptr::null_mut(), 3, 2);
        let bits = RopMaskBits {
            and: core::ptr::null_mut(),
            xor: xor.as_ptr() as *mut _,
        };
        let origin = Point {
            x: i32::MIN,
            y: i32::MIN,
        };
        let rc = Rect {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        // SAFETY: a 6x2 destination, a 3x2 xor pattern, the rectangle inside the destination.
        unsafe { pattern_rects_32(&d, 1, &rc, &origin, &b, &bits) };
        for y in 0..h {
            for x in 0..w {
                let bx = (x as i64 - i32::MIN as i64).rem_euclid(3) as usize;
                let by = (y as i64 - i32::MIN as i64).rem_euclid(2) as usize;
                assert_eq!(dst[(y * w + x) as usize], xor[by * 3 + bx], "({x}, {y})");
            }
        }
    }
}
