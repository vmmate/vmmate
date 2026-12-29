// Ported from Wine's dlls/win32u/dibdrv/primitives.c (Copyright 2011 Huw Davies); Copyright (C)
// 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! The rest of the 24 bpp (`funcs_24`) primitives: lines, patterns, AlphaBlend,
//! gradients, 1 bpp masks, glyphs, format conversion, hatch masks and StretchBlt rows, bit-exact
//! with Wine's (oracle tests). The fills, the ROP2 blit and pixel reads are in [`crate::prim_lo`],
//! HALFTONE in [`crate::halftone`]. Same contract as [`crate::prim32`] (the "dibdrv contract").
//! Pixels are B, G, R bytes; colours handed in (`text_pixel`, and/xor) are 0x00RRGGBB.

use crate::color::{
    RopCodes, color_table_entries, get_field, is_555, is_8888, lens_888, masks_to_rgb,
};
use crate::prim32::{
    aa_rgb, blend_rgb, blend_subpixel, calc_offset, gradient_rgb_24, gradient_triangle_24, palette,
    stretch_rop, triangle_coords, triangle_det, vertices,
};
use crate::px::{p1, p4, p8, p16, p24, p32, s16, s32};
use crate::types::c::*;
use crate::types::*;
use crate::with_rop2;
use core::ptr;

#[inline]
fn bytes<'a>(p: *mut u8, len: usize) -> &'a mut [u8] {
    // SAFETY: only called on destination rows inside the clipped rectangle (dibdrv contract);
    // no other reference to that row exists while the slice lives.
    unsafe { core::slice::from_raw_parts_mut(p, len) }
}

/// Writes 0x00RRGGBB as the B, G, R bytes at `p`.
///
/// # Safety
/// `p` has 3 writable bytes.
#[inline(always)]
unsafe fn put3(p: *mut u8, v: u32) {
    // SAFETY: the function's contract.
    unsafe {
        *p = v as u8;
        *p.add(1) = (v >> 8) as u8;
        *p.add(2) = (v >> 16) as u8;
    }
}

/// The bytewise ROP2 of `with_rop2!`'s 32-bit closure (every ROP2 is bitwise).
macro_rules! rop8 {
    ($f:ident) => {
        |d: u8, s: u8| $f(d as u32, s as u32) as u8
    };
}
pub(crate) use rop8;

// ------------------------------------------------------------------ lines and patterns

/// `solid_line_24`
pub(crate) unsafe extern "C" fn solid_line_24(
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
        let mut ptr = p24(d, (*start).x, (*start).y);
        let mut err = p.err_start;
        let vstep = d.stride.wrapping_mul(p.y_inc) as isize;
        let hstep = p.x_inc.wrapping_mul(3) as isize;
        let (major, minor) = if p.x_major != 0 {
            (hstep, vstep)
        } else {
            (vstep, hstep)
        };
        let (a, x) = (and.to_le_bytes(), xor.to_le_bytes());
        for _ in 0..p.length {
            for k in 0..3 {
                *ptr.add(k) = (*ptr.add(k) & a[k]) ^ x[k];
            }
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

/// `pattern_rects_24`
pub(crate) unsafe extern "C" fn pattern_rects_24(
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
        let bstride = b.stride as isize;
        let (bw, bh) = (b.width, b.height);
        let xor0 = bits.xor as *const u8;
        let and0 = bits.and as *const u8;
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let ox = calc_offset(r.left, bw, (*origin).x);
            let mut oy = calc_offset(r.top, bh, (*origin).y);
            let w = (r.right - r.left).max(0) as usize;
            let mut start = p24(d, r.left, r.top);
            let mut start_xor = xor0.wrapping_offset(oy as isize * bstride);
            if !and0.is_null() {
                let mut start_and = and0.wrapping_offset(oy as isize * bstride);
                for _ in r.top..r.bottom {
                    let line = bytes(start, w * 3);
                    let mut bx = ox;
                    for px in line.as_chunks_mut::<3>().0 {
                        let o = bx as isize * 3;
                        for (k, v) in px.iter_mut().enumerate() {
                            let k = k as isize;
                            *v = (*v & *start_and.offset(o + k)) ^ *start_xor.offset(o + k);
                        }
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
                    start = start.wrapping_offset(d.stride as isize);
                }
            } else {
                for _ in r.top..r.bottom {
                    let mut x = 0;
                    let mut bx = ox;
                    let w = w as i32;
                    while x < w {
                        let len = (w - x).min(bw - bx);
                        ptr::copy_nonoverlapping(
                            start_xor.offset(bx as isize * 3),
                            start.offset(x as isize * 3),
                            len.max(0) as usize * 3,
                        );
                        x += len.max(1);
                        bx = 0;
                    }
                    start_xor = start_xor.wrapping_offset(bstride);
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

// ------------------------------------------------------------------ blends and gradients

/// `blend_rects_24`
pub(crate) unsafe extern "C" fn blend_rects_24(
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
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut sp = p32(s, r.left + off.x, r.top + off.y) as *const u32;
            let mut dp = p24(d, r.left, r.top);
            let w = (r.right - r.left).max(0) as usize;
            for _ in r.top..r.bottom {
                let line = bytes(dp, w * 3);
                let sl = core::slice::from_raw_parts(sp, w);
                for (px, &sv) in line.as_chunks_mut::<3>().0.iter_mut().zip(sl) {
                    let v = blend_rgb(px[2] as u32, px[1] as u32, px[0] as u32, sv, blend);
                    *px = [v as u8, (v >> 8) as u8, (v >> 16) as u8];
                }
                dp = dp.wrapping_offset(d.stride as isize);
                sp = sp.wrapping_offset(s32(s));
            }
        }
    }
}

/// `gradient_rect_24`
pub(crate) unsafe extern "C" fn gradient_rect_24(
    dib: *const DibInfo,
    rc: *const Rect,
    v: *const TriVertex,
    mode: i32,
) -> i32 {
    // SAFETY: dibdrv contract (`rc` clipped to the DIB; `v` has 2 or, for triangles, 3 vertices).
    unsafe {
        let d = &*dib;
        let rc = &*rc;
        let v = vertices(v, mode);
        let mut p = p24(d, rc.left, rc.top);
        let w = (rc.right - rc.left).max(0) as usize;
        let ds = d.stride as isize;
        match mode {
            GRADIENT_FILL_RECT_H => {
                for (x, px) in bytes(p, w * 3)
                    .as_chunks_mut::<3>()
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    let val = gradient_rgb_24(
                        &v,
                        (rc.left + x as i32).wrapping_sub(v[0].x) as u32,
                        v[1].x.wrapping_sub(v[0].x) as u32,
                    );
                    *px = [val as u8, (val >> 8) as u8, (val >> 16) as u8];
                }
                for _ in rc.top + 1..rc.bottom {
                    ptr::copy_nonoverlapping(p, p.wrapping_offset(ds), w * 3);
                    p = p.wrapping_offset(ds);
                }
            }
            GRADIENT_FILL_RECT_V => {
                for y in rc.top..rc.bottom {
                    let val = gradient_rgb_24(
                        &v,
                        y.wrapping_sub(v[0].y) as u32,
                        v[1].y.wrapping_sub(v[0].y) as u32,
                    );
                    let c = [val as u8, (val >> 8) as u8, (val >> 16) as u8];
                    for px in bytes(p, w * 3).as_chunks_mut::<3>().0 {
                        *px = c;
                    }
                    p = p.wrapping_offset(ds);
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
                        put3(
                            p.offset((x - rc.left) as isize * 3),
                            gradient_triangle_24(&v, x, y, det),
                        );
                    }
                    p = p.wrapping_offset(ds);
                }
            }
            _ => {}
        }
        1
    }
}

// ------------------------------------------------------------------ masks and glyphs

/// `mask_rect_24`: a 1 bpp source through its two colours and a ROP2 (Wine's unrolled loop does
/// the same per pixel; the source bit position starts at `origin.x & 7`, like Wine's).
pub(crate) unsafe extern "C" fn mask_rect_24(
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
        let colors = [
            [table[0].blue, table[0].green, table[0].red],
            [table[1].blue, table[1].green, table[1].red],
        ];
        let mut dp = p24(d, r.left, r.top);
        let mut sp = p1(s, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        let pos0 = (o.x & 7) as usize;
        with_rop2!(rop2, f => {
            let g = rop8!(f);
            for _ in r.top..r.bottom {
                let line = bytes(dp, w * 3);
                for (x, px) in line.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                    let pos = pos0 + x;
                    let c = &colors[((*sp.add(pos / 8) >> (7 - (pos & 7))) & 1) as usize];
                    for k in 0..3 {
                        px[k] = g(px[k], c[k]);
                    }
                }
                dp = dp.wrapping_offset(d.stride as isize);
                sp = sp.wrapping_offset(s.stride as isize);
            }
        });
    }
}

/// `draw_glyph_24`
pub(crate) unsafe extern "C" fn draw_glyph_24(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    ranges: *const IntensityRange,
) {
    // SAFETY: dibdrv contract (`glyph` is an 8 bpp coverage map covering the rectangle,
    // `ranges` has 17 entries).
    unsafe {
        let (d, r, g, o) = (&*dib, *rc, &*glyph, *origin);
        let mut dp = p24(d, r.left, r.top);
        let mut gp = p8(g, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        let text = [
            text_pixel as u8,
            (text_pixel >> 8) as u8,
            (text_pixel >> 16) as u8,
        ];
        for _ in r.top..r.bottom {
            let line = bytes(dp, w * 3);
            let cov = core::slice::from_raw_parts(gp, w);
            for (px, &c) in line.as_chunks_mut::<3>().0.iter_mut().zip(cov) {
                if c <= 1 {
                    continue;
                }
                if c >= 16 {
                    *px = text;
                    continue;
                }
                let v = aa_rgb(
                    px[2] as u32,
                    px[1] as u32,
                    px[0] as u32,
                    text_pixel,
                    &*ranges.add(c as usize),
                );
                *px = [v as u8, (v >> 8) as u8, (v >> 16) as u8];
            }
            dp = dp.wrapping_offset(d.stride as isize);
            gp = gp.wrapping_offset(g.stride as isize);
        }
    }
}

/// `draw_subpixel_glyph_24`
pub(crate) unsafe extern "C" fn draw_subpixel_glyph_24(
    dib: *const DibInfo,
    rc: *const Rect,
    glyph: *const DibInfo,
    origin: *const Point,
    text_pixel: u32,
    ramp: *const FontGammaRamp,
) {
    // SAFETY: dibdrv contract (`glyph` is a 32 bpp per-channel coverage map); `ramp` is null or
    // a valid gamma ramp.
    unsafe {
        let (d, r, g, o) = (&*dib, *rc, &*glyph, *origin);
        let ramp = ramp.as_ref();
        let mut dp = p24(d, r.left, r.top);
        let mut gp = p32(g, o.x, o.y) as *const u32;
        let w = (r.right - r.left).max(0) as usize;
        for _ in r.top..r.bottom {
            let line = bytes(dp, w * 3);
            let cov = core::slice::from_raw_parts(gp, w);
            for (px, &a) in line.as_chunks_mut::<3>().0.iter_mut().zip(cov) {
                if a == 0 {
                    continue;
                }
                let v = blend_subpixel(
                    px[2] as u32,
                    px[1] as u32,
                    px[0] as u32,
                    text_pixel,
                    a,
                    ramp,
                );
                *px = [v as u8, (v >> 8) as u8, (v >> 16) as u8];
            }
            dp = dp.wrapping_offset(d.stride as isize);
            gp = gp.wrapping_offset(s32(g));
        }
    }
}

/// `create_rop_masks_24`: the 8x8 and/xor pattern of a hatch brush.
pub(crate) unsafe extern "C" fn create_rop_masks_24(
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
                put3(and.add(x * 3), m.and);
                put3(xor.add(x * 3), m.xor);
            }
            and = and.wrapping_offset(d.stride as isize);
            xor = xor.wrapping_offset(d.stride as isize);
        }
    }
}

// ------------------------------------------------------------------ format conversion

/// `(r, g, b)` bytes of a 32 bpp source pixel, as Wine's `convert_to_*` read them: a.8.8.8
/// directly, 8-bit fields by shift, other masks through `get_field`.
#[inline(always)]
pub(crate) fn rgb_of_32(s: &DibInfo, kind: u8, v: u32) -> (u32, u32, u32) {
    match kind {
        0 => ((v >> 16) & 0xff, (v >> 8) & 0xff, v & 0xff),
        1 => (
            v.wrapping_shr(s.red_shift as u32) & 0xff,
            v.wrapping_shr(s.green_shift as u32) & 0xff,
            v.wrapping_shr(s.blue_shift as u32) & 0xff,
        ),
        _ => masks_to_rgb(s, v),
    }
}

/// [`rgb_of_32`]'s `kind` for a source.
#[inline]
pub(crate) fn kind_32(s: &DibInfo) -> u8 {
    if is_8888(s) {
        0
    } else if lens_888(s) {
        1
    } else {
        2
    }
}

/// `(r, g, b)` bytes of a 16 bpp source pixel (Wine's 5.5.5 / 5-5-5 / 5-6-5 / masks paths).
#[inline(always)]
pub(crate) fn rgb_of_16(s: &DibInfo, kind: u8, v: u32) -> (u32, u32, u32) {
    let five = |sh: i32| {
        let c = v.wrapping_shr(sh as u32);
        ((c << 3) & 0xf8) | ((c >> 2) & 0x07)
    };
    match kind {
        0 => (
            ((v >> 7) & 0xf8) | ((v >> 12) & 0x07),
            ((v >> 2) & 0xf8) | ((v >> 7) & 0x07),
            ((v << 3) & 0xf8) | ((v >> 2) & 0x07),
        ),
        1 => (five(s.red_shift), five(s.green_shift), five(s.blue_shift)),
        2 => {
            let g = v.wrapping_shr(s.green_shift as u32);
            (
                five(s.red_shift),
                ((g << 2) & 0xfc) | ((g >> 4) & 0x03),
                five(s.blue_shift),
            )
        }
        _ => (
            get_field(v, s.red_shift, s.red_len),
            get_field(v, s.green_shift, s.green_len),
            get_field(v, s.blue_shift, s.blue_len),
        ),
    }
}

/// [`rgb_of_16`]'s `kind` for a source.
#[inline]
pub(crate) fn kind_16(s: &DibInfo) -> u8 {
    if is_555(s) {
        0
    } else if s.red_len == 5 && s.green_len == 5 && s.blue_len == 5 {
        1
    } else if s.red_len == 5 && s.green_len == 6 && s.blue_len == 5 {
        2
    } else {
        3
    }
}

/// `h` destination rows of `w` pixels from source rows at `sp` (`ss` bytes apart), `px(row, x)`
/// giving source pixel `x` as 0x00RRGGBB, each row zero-padded by `pad` bytes.
///
/// # Safety
/// dibdrv contract for `convert_to`.
#[allow(
    clippy::too_many_arguments,
    reason = "one row loop shared by every source format"
)]
#[inline(always)]
unsafe fn rows24(
    mut dp: *mut u8,
    ds: isize,
    w: usize,
    h: i32,
    pad: usize,
    mut sp: *const u8,
    ss: isize,
    px: impl Fn(*const u8, usize) -> u32,
) {
    for _ in 0..h {
        for (x, o) in bytes(dp, w * 3)
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .enumerate()
        {
            let v = px(sp, x);
            *o = [v as u8, (v >> 8) as u8, (v >> 16) as u8];
        }
        if pad != 0 {
            // SAFETY: the function's contract (the padding is inside the destination row).
            unsafe { ptr::write_bytes(dp.add(w * 3), 0, pad) };
        }
        dp = dp.wrapping_offset(ds);
        sp = sp.wrapping_offset(ss);
    }
}

/// `convert_to_24`
pub(crate) unsafe extern "C" fn convert_to_24(
    dst: *mut DibInfo,
    src: *const DibInfo,
    sr: *const Rect,
    _dither: i32,
) {
    // SAFETY: dibdrv contract (`dst` is a fresh DIB at least as big as `sr`, `src` covers `sr`).
    unsafe {
        let (d, s, sr) = (&*dst, &*src, &*sr);
        let mut dp = p24(d, 0, 0);
        let w = (sr.right - sr.left).max(0) as usize;
        let h = (sr.bottom - sr.top).max(0);
        let pad = ((d.width.wrapping_mul(3).wrapping_add(3) & !3) - w as i32 * 3).max(0) as usize;
        let ds = d.stride as isize;
        let pack = |(r, g, b): (u32, u32, u32)| (r & 0xff) << 16 | (g & 0xff) << 8 | (b & 0xff);
        match s.bit_count {
            32 => {
                let k = kind_32(s);
                rows24(
                    dp,
                    ds,
                    w,
                    h,
                    pad,
                    p32(s, sr.left, sr.top) as *const u8,
                    s32(s) * 4,
                    |sp, x| pack(rgb_of_32(s, k, *(sp as *const u32).add(x))),
                );
            }
            24 => {
                let sp = p24(s, sr.left, sr.top) as *const u8;
                if s.stride > 0 && s.stride == d.stride && pad == 0 {
                    ptr::copy_nonoverlapping(sp, dp, h as usize * s.stride as usize);
                } else {
                    let mut sp = sp;
                    for _ in 0..h {
                        ptr::copy_nonoverlapping(sp, dp, w * 3);
                        if pad != 0 {
                            ptr::write_bytes(dp.add(w * 3), 0, pad);
                        }
                        dp = dp.wrapping_offset(ds);
                        sp = sp.wrapping_offset(s.stride as isize);
                    }
                }
            }
            16 => {
                let k = kind_16(s);
                rows24(
                    dp,
                    ds,
                    w,
                    h,
                    pad,
                    p16(s, sr.left, sr.top) as *const u8,
                    s16(s) * 2,
                    |sp, x| pack(rgb_of_16(s, k, *(sp as *const u16).add(x) as u32)),
                );
            }
            8 => {
                let pal = palette(s, 256, |q| {
                    (q.red as u32) << 16 | (q.green as u32) << 8 | q.blue as u32
                });
                rows24(
                    dp,
                    ds,
                    w,
                    h,
                    pad,
                    p8(s, sr.left, sr.top) as *const u8,
                    s.stride as isize,
                    |sp, x| pal[*sp.add(x) as usize],
                );
            }
            4 => {
                let pal = palette(s, 16, |q| {
                    (q.red as u32) << 16 | (q.green as u32) << 8 | q.blue as u32
                });
                let pos0 = ((s.rect.left + sr.left) & 1) as usize;
                rows24(
                    dp,
                    ds,
                    w,
                    h,
                    pad,
                    p4(s, sr.left, sr.top) as *const u8,
                    s.stride as isize,
                    |sp, x| {
                        let pos = pos0 + x;
                        let b = *sp.add(pos / 2);
                        pal[if pos & 1 != 0 { b & 0xf } else { b >> 4 } as usize]
                    },
                );
            }
            1 => {
                let pal = palette(s, 2, |q| {
                    (q.red as u32) << 16 | (q.green as u32) << 8 | q.blue as u32
                });
                let pos0 = ((s.rect.left + sr.left) & 7) as usize;
                rows24(
                    dp,
                    ds,
                    w,
                    h,
                    pad,
                    p1(s, sr.left, sr.top) as *const u8,
                    s.stride as isize,
                    |sp, x| {
                        let pos = pos0 + x;
                        pal[((*sp.add(pos / 8) >> (7 - (pos & 7))) & 1) as usize]
                    },
                );
            }
            _ => {}
        }
    }
}

// ------------------------------------------------------------------ StretchBlt rows

/// `stretch_row_24`
pub(crate) unsafe extern "C" fn stretch_row_24(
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
        let mut dp = p24(&*dst, (*dst_start).x, (*dst_start).y);
        let mut sp = p24(&*src, (*src_start).x, (*src_start).y) as *const u8;
        let (dinc, sinc) = (
            p.dst_inc.wrapping_mul(3) as isize,
            p.src_inc.wrapping_mul(3) as isize,
        );
        let mut err = p.err_start;
        let codes = RopCodes::new(stretch_rop(mode));
        let plain = mode == STRETCH_DELETESCANS || keep_dst == 0;
        for _ in 0..p.length {
            for k in 0..3 {
                *dp.add(k) = if plain {
                    *sp.add(k)
                } else {
                    codes.apply(*dp.add(k) as u32, *sp.add(k) as u32) as u8
                };
            }
            dp = dp.wrapping_offset(dinc);
            if err > 0 {
                sp = sp.wrapping_offset(sinc);
                err = err.wrapping_add(p.err_add_1);
            } else {
                err = err.wrapping_add(p.err_add_2);
            }
        }
    }
}

/// `shrink_row_24`
pub(crate) unsafe extern "C" fn shrink_row_24(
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
        let mut dp = p24(&*dst, (*dst_start).x, (*dst_start).y);
        let mut sp = p24(&*src, (*src_start).x, (*src_start).y) as *const u8;
        let (dinc, sinc) = (
            p.dst_inc.wrapping_mul(3) as isize,
            p.src_inc.wrapping_mul(3) as isize,
        );
        let mut err = p.err_start;
        if mode == STRETCH_DELETESCANS {
            for _ in 0..p.length {
                ptr::copy(sp, dp, 3);
                sp = sp.wrapping_offset(sinc);
                if err > 0 {
                    dp = dp.wrapping_offset(dinc);
                    err = err.wrapping_add(p.err_add_1);
                } else {
                    err = err.wrapping_add(p.err_add_2);
                }
            }
            return;
        }
        let codes = RopCodes::new(stretch_rop(mode));
        let init = if mode == STRETCH_ANDSCANS { 0xff } else { 0 };
        let mut new_pix = true;
        for _ in 0..p.length {
            if new_pix && keep_dst == 0 {
                ptr::write_bytes(dp, init, 3);
            }
            for k in 0..3 {
                *dp.add(k) = codes.apply(*dp.add(k) as u32, *sp.add(k) as u32) as u8;
            }
            new_pix = false;
            sp = sp.wrapping_offset(sinc);
            if err > 0 {
                dp = dp.wrapping_offset(dinc);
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
    fn put_get_round_trip() {
        let mut b = [0u8; 3];
        // SAFETY: a 3-byte buffer.
        unsafe {
            put3(b.as_mut_ptr(), 0x00a1b2c3);
            assert_eq!(b, [0xc3, 0xb2, 0xa1]);
        }
    }
}
