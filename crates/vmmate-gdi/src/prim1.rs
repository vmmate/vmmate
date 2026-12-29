// Ported from Wine's dlls/win32u/dibdrv/primitives.c (Copyright 2011 Huw Davies); Copyright (C)
// 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! The 1 bpp (`funcs_1`) primitives beyond fills and pixel reads: lines, patterns,
//! the bit-shifting ROP2 blit, format conversion to mono (with and without dithering), hatch
//! masks, StretchBlt rows, glyphs and the colour-table maps (also used by `funcs_4`/`funcs_8`),
//! bit-exact with Wine's (oracle tests). Same contract as [`crate::prim32`] (the "dibdrv
//! contract"). Bits are MSB first; `rect.left` counts in pixels, so a row's first pixel can sit
//! anywhere in its byte.
//!
//! One deliberate difference: Wine's `copy_rect_bits_rev_align_1` (R2_COPYPEN, right-to-left,
//! source and destination equally aligned, not byte-aligned at both ends) `memmove`s its run of
//! whole bytes starting at the run's *last* byte, so it writes `full_bytes - 1` bytes to the right
//! of the rectangle (past the end of the row, or of the bitmap, for a rectangle at its right edge)
//! and leaves the run's other bytes uncopied. Here the run is moved where it belongs.
//!
//! A second one (GZ1 fuzz find): Wine's `copy_rect_bits_rev_shr_1` (right-to-left, the source
//! bits shifted right, the right edge not byte-aligned) writes the right edge byte through
//! `edge_masks_1[dst_x & 7]`, the left edge's mask, instead of `~edge_masks_1[dst_end & 7]` as
//! its three siblings do: it writes pixels right of the rectangle (outside the clip) and leaves
//! some of the rectangle's own unwritten. Any ROP; a same-bitmap blit to the right
//! (OVERLAP_RIGHT) at different bit alignments reaches it. Here the right edge gets its own mask.

use crate::color::{RopCodes, color_table_entries, dib_color_table, rgbquad_to_pixel_masks};
use crate::prim_lo::edge_1;
use crate::prim24::{kind_16, kind_32, rgb_of_16, rgb_of_32, rop8};
use crate::prim32::{calc_offset, stretch_rop};
use crate::px::{p1, p4, p8, p16, p24, p32, s16, s32};
use crate::types::c::*;
use crate::types::*;
use crate::with_rop2;
use core::ptr;

/// `pixel_masks_1[x % 8]` for a pixel column `x` >= 0.
#[inline(always)]
fn bit(x: i32) -> u8 {
    0x80u8 >> (x & 7)
}

/// `do_rop_mask_8`
///
/// # Safety
/// `p` is a valid byte.
#[inline(always)]
pub(crate) unsafe fn rop_mask(p: *mut u8, and: u8, xor: u8, mask: u8) {
    // SAFETY: the function's contract.
    unsafe { *p = (*p & (and | !mask)) ^ (xor & mask) };
}

/// `do_rop_codes_mask_8` with the ROP2 as a closure: the masked bits of `*p` become `g(*p, s)`.
///
/// # Safety
/// `p` is a valid byte.
#[inline(always)]
pub(crate) unsafe fn em(p: *mut u8, s: u8, mask: u8, g: impl Fn(u8, u8) -> u8) {
    // SAFETY: the function's contract.
    unsafe {
        let d = *p;
        *p = (d & !mask) | (g(d, s) & mask);
    }
}

/// `x << n` truncated to a byte (C's promoted shift, then the `BYTE` store).
#[inline(always)]
fn shl8(x: u8, n: i32) -> u8 {
    ((x as u32) << (n & 31)) as u8
}

#[inline(always)]
fn shr8(x: u8, n: i32) -> u8 {
    ((x as u32) >> (n & 31)) as u8
}

// ------------------------------------------------------------------ lines and patterns

/// `solid_line_1`
pub(crate) unsafe extern "C" fn solid_line_1(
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
        let mut ptr = p1(d, (*start).x, (*start).y);
        let mut err = p.err_start;
        let mut x = d.rect.left.wrapping_add((*start).x);
        let a: u8 = if and & 1 != 0 { 0xff } else { 0 };
        let xr: u8 = if xor & 1 != 0 { 0xff } else { 0 };
        let vstep = d.stride.wrapping_mul(p.y_inc) as isize;
        let xstep = |ptr: *mut u8, x: i32| {
            if x / 8 != x.wrapping_add(p.x_inc) / 8 {
                ptr.wrapping_offset(p.x_inc as isize)
            } else {
                ptr
            }
        };
        if p.x_major != 0 {
            for _ in 0..p.length {
                rop_mask(ptr, a, xr, bit(x));
                if err.wrapping_add(p.bias) > 0 {
                    ptr = ptr.wrapping_offset(vstep);
                    err = err.wrapping_add(p.err_add_1);
                } else {
                    err = err.wrapping_add(p.err_add_2);
                }
                ptr = xstep(ptr, x);
                x = x.wrapping_add(p.x_inc);
            }
        } else {
            for _ in 0..p.length {
                rop_mask(ptr, a, xr, bit(x));
                if err.wrapping_add(p.bias) > 0 {
                    ptr = xstep(ptr, x);
                    x = x.wrapping_add(p.x_inc);
                    err = err.wrapping_add(p.err_add_1);
                } else {
                    err = err.wrapping_add(p.err_add_2);
                }
                ptr = ptr.wrapping_offset(vstep);
            }
        }
    }
}

/// `pattern_rects_1`
pub(crate) unsafe extern "C" fn pattern_rects_1(
    dib: *const DibInfo,
    num: i32,
    rc: *const Rect,
    origin: *const Point,
    brush: *const DibInfo,
    bits: *const RopMaskBits,
) {
    // SAFETY: dibdrv contract; `bits` holds the brush-sized 1 bpp and/xor (or xor only) arrays.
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
            let left = d.rect.left + r.left;
            let right = d.rect.left + r.right;
            let mut start = p1(d, r.left, r.top);
            let mut start_xor = xor0.wrapping_offset(oy as isize * bstride);
            if !and0.is_null() {
                let mut start_and = and0.wrapping_offset(oy as isize * bstride);
                for _ in r.top..r.bottom {
                    let mut bx = ox;
                    let mut and_ptr = start_and.wrapping_offset((bx / 8) as isize);
                    let mut xor_ptr = start_xor.wrapping_offset((bx / 8) as isize);
                    let mut ptr = start;
                    for x in left..right {
                        let bm = bit(bx);
                        let pm = bit(x);
                        let ba = if *and_ptr & bm != 0 { 0xff } else { 0 } | !pm;
                        let bxr = if *xor_ptr & bm != 0 { 0xff } else { 0 } & pm;
                        *ptr = (*ptr & ba) ^ bxr;
                        if x & 7 == 7 {
                            ptr = ptr.wrapping_add(1);
                        }
                        if bx & 7 == 7 {
                            and_ptr = and_ptr.wrapping_add(1);
                            xor_ptr = xor_ptr.wrapping_add(1);
                        }
                        bx += 1;
                        if bx == bw {
                            bx = 0;
                            and_ptr = start_and;
                            xor_ptr = start_xor;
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
                    let mut bx = ox;
                    let mut xor_ptr = start_xor.wrapping_offset((bx / 8) as isize);
                    let mut ptr = start;
                    for x in left..right {
                        let pm = bit(x);
                        let bxr = if *xor_ptr & bit(bx) != 0 { 0xff } else { 0 } & pm;
                        *ptr = (*ptr & !pm) ^ bxr;
                        if x & 7 == 7 {
                            ptr = ptr.wrapping_add(1);
                        }
                        if bx & 7 == 7 {
                            xor_ptr = xor_ptr.wrapping_add(1);
                        }
                        bx += 1;
                        if bx == bw {
                            bx = 0;
                            xor_ptr = start_xor;
                        }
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

// ------------------------------------------------------------------ blits

/// The geometry of one `copy_rect_1` call, in Wine's `copy_rect_bits_*_1` terms: `dst_x`/`src_x`
/// are the bit positions (0..8) of the first pixel in the first destination/source byte,
/// `cx`/`cy` the size, `ds`/`ss` the row steps (negative for bottom-to-top).
#[derive(Clone, Copy)]
struct Bits1 {
    dst: *mut u8,
    src: *const u8,
    dst_x: i32,
    src_x: i32,
    cx: i32,
    cy: i32,
    ds: isize,
    ss: isize,
}

impl Bits1 {
    /// `(dst_x + cx)`, and the run of whole destination bytes between the edges.
    #[inline(always)]
    fn ends(&self) -> (i32, usize) {
        let dst_end = self.dst_x + self.cx;
        let full = ((dst_end - ((self.dst_x + 7) & !7)) / 8).max(0) as usize;
        (dst_end, full)
    }

    /// Runs `row(dst, src)` for each of the `cy` rows from the given first-row pointers.
    #[inline(always)]
    fn rows(&self, d0: *mut u8, s0: *const u8, mut row: impl FnMut(*mut u8, *const u8)) {
        let (mut d, mut s) = (d0, s0);
        for _ in 0..self.cy.max(0) {
            row(d, s);
            d = d.wrapping_offset(self.ds);
            s = s.wrapping_offset(self.ss);
        }
    }
}

/// `copy_rect_bits_partial_1`: start and end in the same destination byte, neither aligned.
///
/// # Safety
/// dibdrv contract for `copy_rect`.
#[inline(always)]
unsafe fn partial_1(b: Bits1, g: impl Fn(u8, u8) -> u8 + Copy) {
    let off = (b.src_x & 7) - (b.dst_x & 7);
    let dst_end = b.dst_x + b.cx;
    let mut mask = edge_1(b.dst_x);
    if dst_end & 7 != 0 {
        mask &= !edge_1(dst_end);
    }
    // SAFETY: the function's contract (the bytes Wine's loop reads and writes).
    b.rows(b.dst, b.src, |d, s| unsafe {
        let sv = if off == 0 {
            *s
        } else if off > 0 {
            let mut v = shl8(*s, off);
            if (dst_end & 7) + off > 8 {
                v |= shr8(*s.add(1), 8 - off);
            }
            v
        } else {
            shr8(*s, -off)
        };
        em(d, sv, mask, g);
    });
}

/// `copy_rect_bits_align_1` (`copy` = R2_COPYPEN, whose whole bytes are `memmove`d).
///
/// # Safety
/// dibdrv contract for `copy_rect`.
#[inline(always)]
unsafe fn align_1(b: Bits1, copy: bool, g: impl Fn(u8, u8) -> u8 + Copy) {
    let (dst_end, full) = b.ends();
    // SAFETY: the function's contract.
    b.rows(b.dst, b.src, |mut d, mut s| unsafe {
        if b.dst_x & 7 != 0 {
            em(d, *s, edge_1(b.dst_x), g);
            s = s.add(1);
            d = d.add(1);
        }
        if copy {
            ptr::copy(s, d, full);
            s = s.add(full);
            d = d.add(full);
        } else {
            for _ in 0..full {
                *d = g(*d, *s);
                s = s.add(1);
                d = d.add(1);
            }
        }
        if dst_end & 7 != 0 {
            em(d, *s, !edge_1(dst_end), g);
        }
    });
}

/// `copy_rect_bits_shl_1`: the source sits `off` (1..8) bits further into its byte.
///
/// # Safety
/// dibdrv contract for `copy_rect`.
#[inline(always)]
unsafe fn shl_1(b: Bits1, off: i32, g: impl Fn(u8, u8) -> u8 + Copy) {
    let (dst_end, full) = b.ends();
    // SAFETY: the function's contract (Wine reads `src[1]` of each step the same way).
    b.rows(b.dst, b.src, |mut d, mut s| unsafe {
        let two = |s: *const u8| shl8(*s, off) | shr8(*s.add(1), 8 - off);
        if b.dst_x & 7 != 0 {
            em(d, two(s), edge_1(b.dst_x), g);
            s = s.add(1);
            d = d.add(1);
        }
        for _ in 0..full {
            *d = g(*d, two(s));
            s = s.add(1);
            d = d.add(1);
        }
        if dst_end & 7 != 0 {
            let mut sv = shl8(*s, off);
            if (dst_end & 7) + off > 8 {
                sv |= shr8(*s.add(1), 8 - off);
            }
            em(d, sv, !edge_1(dst_end), g);
        }
    });
}

/// `copy_rect_bits_shr_1`: the source sits `-off` (1..8) bits less far into its byte.
///
/// # Safety
/// dibdrv contract for `copy_rect`.
#[inline(always)]
unsafe fn shr_1(b: Bits1, off: i32, g: impl Fn(u8, u8) -> u8 + Copy) {
    let (dst_end, full) = b.ends();
    // SAFETY: the function's contract.
    b.rows(b.dst, b.src, |mut d, mut s| unsafe {
        let mut last = 0u8;
        if b.dst_x & 7 != 0 {
            last = *s;
            em(d, shr8(*s, -off), edge_1(b.dst_x), g);
            s = s.add(1);
            d = d.add(1);
        }
        for _ in 0..full {
            let sv = shl8(last, 8 + off) | shr8(*s, -off);
            last = *s;
            *d = g(*d, sv);
            s = s.add(1);
            d = d.add(1);
        }
        if dst_end & 7 != 0 {
            let mut sv = shl8(last, 8 + off);
            if (dst_end & 7) + off > 0 {
                sv |= shr8(*s, -off);
            }
            em(d, sv, !edge_1(dst_end), g);
        }
    });
}

/// The last destination/source bytes of the rows, where the right-to-left variants start.
#[inline(always)]
fn rev_starts(b: &Bits1) -> (*mut u8, *const u8) {
    let dst_end = b.dst_x + b.cx;
    let src_end = b.src_x + b.cx;
    (
        b.dst.wrapping_offset(((dst_end - 1) / 8) as isize),
        b.src.wrapping_offset(((src_end - 1) / 8) as isize),
    )
}

/// `copy_rect_bits_rev_align_1` (with Wine's misplaced R2_COPYPEN `memmove` corrected, see the
/// module documentation).
///
/// # Safety
/// dibdrv contract for `copy_rect`.
#[inline(always)]
unsafe fn rev_align_1(b: Bits1, copy: bool, g: impl Fn(u8, u8) -> u8 + Copy) {
    let (dst_end, full) = b.ends();
    let (d0, s0) = rev_starts(&b);
    // SAFETY: the function's contract.
    b.rows(d0, s0, |mut d, mut s| unsafe {
        if dst_end & 7 != 0 {
            em(d, *s, !edge_1(dst_end), g);
            s = s.wrapping_sub(1);
            d = d.wrapping_sub(1);
        }
        if copy {
            if full > 0 {
                ptr::copy(s.sub(full - 1), d.sub(full - 1), full);
            }
            s = s.wrapping_sub(full);
            d = d.wrapping_sub(full);
        } else {
            for _ in 0..full {
                *d = g(*d, *s);
                s = s.wrapping_sub(1);
                d = d.wrapping_sub(1);
            }
        }
        if b.dst_x & 7 != 0 {
            em(d, *s, edge_1(b.dst_x), g);
        }
    });
}

/// `copy_rect_bits_rev_shl_1`
///
/// # Safety
/// dibdrv contract for `copy_rect`.
#[inline(always)]
unsafe fn rev_shl_1(b: Bits1, off: i32, g: impl Fn(u8, u8) -> u8 + Copy) {
    let (dst_end, full) = b.ends();
    let (d0, s0) = rev_starts(&b);
    // SAFETY: the function's contract.
    b.rows(d0, s0, |mut d, mut s| unsafe {
        let mut last = 0u8;
        if dst_end & 7 != 0 {
            last = *s;
            em(d, shl8(*s, off), !edge_1(dst_end), g);
            s = s.wrapping_sub(1);
            d = d.wrapping_sub(1);
        }
        for _ in 0..full {
            let sv = shl8(*s, off) | shr8(last, 8 - off);
            last = *s;
            *d = g(*d, sv);
            s = s.wrapping_sub(1);
            d = d.wrapping_sub(1);
        }
        if b.dst_x & 7 != 0 {
            let mut sv = shr8(last, 8 - off);
            if (b.dst_x & 7) + off < 8 {
                sv |= shl8(*s, off);
            }
            em(d, sv, edge_1(b.dst_x), g);
        }
    });
}

/// `copy_rect_bits_rev_shr_1`. Wine masks the row's last byte with `edge_masks_1[dst_x & 7]`
/// (the first byte's mask) where `~edge_masks_1[dst_end & 7]` is meant; that is kept, for
/// bit-exactness (it only changes bits inside that byte).
///
/// # Safety
/// dibdrv contract for `copy_rect`.
#[inline(always)]
unsafe fn rev_shr_1(b: Bits1, off: i32, g: impl Fn(u8, u8) -> u8 + Copy) {
    let (dst_end, full) = b.ends();
    let (d0, s0) = rev_starts(&b);
    // SAFETY: the function's contract (Wine reads `src[-1]` of each step the same way).
    b.rows(d0, s0, |mut d, mut s| unsafe {
        let two = |s: *const u8| shl8(*s.wrapping_sub(1), 8 + off) | shr8(*s, -off);
        if dst_end & 7 != 0 {
            // the right edge byte: Wine masks it with the left edge's mask (see the module docs)
            em(d, two(s), !edge_1(dst_end), g);
            s = s.wrapping_sub(1);
            d = d.wrapping_sub(1);
        }
        for _ in 0..full {
            *d = g(*d, two(s));
            s = s.wrapping_sub(1);
            d = d.wrapping_sub(1);
        }
        if b.dst_x & 7 != 0 {
            let mut sv = shr8(*s, -off);
            if (b.dst_x & 7) + off < 0 {
                sv |= shl8(*s.wrapping_sub(1), 8 + off);
            }
            em(d, sv, edge_1(b.dst_x), g);
        }
    });
}

/// `copy_rect_1`: ROP2 blit between 1 bpp DIBs at any bit alignment, overlap-safe.
pub(crate) unsafe extern "C" fn copy_rect_1(
    dst: *const DibInfo,
    rc: *const Rect,
    src: *const DibInfo,
    origin: *const Point,
    rop2: i32,
    overlap: i32,
) {
    // SAFETY: dibdrv contract; source and destination may be the same bitmap (the overlap flags
    // say which direction is safe), so this works on raw pointers only.
    unsafe {
        let (d, s, r, o) = (&*dst, &*src, *rc, *origin);
        let left = d.rect.left + r.left;
        let right = d.rect.left + r.right;
        let org_x = s.rect.left + o.x;
        let (dp, sp, ds, ss);
        if overlap & OVERLAP_BELOW != 0 {
            dp = p1(d, r.left, r.bottom - 1);
            sp = p1(s, o.x, o.y + r.bottom - r.top - 1) as *const u8;
            ds = -(d.stride as isize);
            ss = -(s.stride as isize);
        } else {
            dp = p1(d, r.left, r.top);
            sp = p1(s, o.x, o.y) as *const u8;
            ds = d.stride as isize;
            ss = s.stride as isize;
        }
        let cy = r.bottom - r.top;
        if rop2 == R2_COPYPEN && left & 7 == 0 && org_x & 7 == 0 && right & 7 == 0 {
            let n = ((right - left) / 8).max(0) as usize;
            let (mut dp, mut sp) = (dp, sp);
            for _ in 0..cy.max(0) {
                ptr::copy(sp, dp, n);
                dp = dp.wrapping_offset(ds);
                sp = sp.wrapping_offset(ss);
            }
            return;
        }
        let b = Bits1 {
            dst: dp,
            src: sp,
            dst_x: left & 7,
            src_x: org_x & 7,
            cx: right - left,
            cy,
            ds,
            ss,
        };
        let copy = rop2 == R2_COPYPEN;
        with_rop2!(rop2, f => {
            let g = rop8!(f);
            if left & 7 != 0 && right & 7 != 0 && (left & !7) == (right & !7) {
                partial_1(b, g);
            } else if overlap & OVERLAP_RIGHT != 0 {
                let off = ((org_x + right - left - 1) & 7) - ((right - 1) & 7);
                if off == 0 {
                    rev_align_1(b, copy, g);
                } else if off > 0 {
                    rev_shl_1(b, off, g);
                } else {
                    rev_shr_1(b, off, g);
                }
            } else {
                let off = (org_x & 7) - (left & 7);
                if off == 0 {
                    align_1(b, copy, g);
                } else if off > 0 {
                    shl_1(b, off, g);
                } else {
                    shr_1(b, off, g);
                }
            }
        });
    }
}

// ------------------------------------------------------------------ colour tables

/// `rgb_to_pixel_colortable`: the index of the nearest colour-table entry (the first exact match,
/// else the first of the smallest squared distance).
///
/// # Safety
/// `d` is a <= 8 bpp DIB whose `color_table` (when non-null) has `color_table_size` entries.
pub(crate) unsafe fn rgb_to_pixel_colortable(d: &DibInfo, r: u8, g: u8, b: u8) -> u32 {
    let t = dib_color_table(d);
    if t.is_null() {
        return 0;
    }
    let size = if d.color_table.is_null() {
        1usize << d.bit_count.clamp(0, 8)
    } else {
        d.color_table_size as usize
    };
    // SAFETY: the function's contract (`size` entries are inside the table).
    let t = unsafe { core::slice::from_raw_parts(t, size) };
    let (mut best, mut best_diff) = (0usize, u32::MAX);
    for (i, q) in t.iter().enumerate() {
        let dr = r as i32 - q.red as i32;
        let dg = g as i32 - q.green as i32;
        let db = b as i32 - q.blue as i32;
        let diff = (dr * dr + dg * dg + db * db) as u32;
        if diff == 0 {
            return i as u32;
        }
        if diff < best_diff {
            best_diff = diff;
            best = i;
        }
    }
    best as u32
}

/// `colorref_to_pixel_colortable` (`funcs_8`, `funcs_4`, `funcs_1`)
pub(crate) unsafe extern "C" fn colorref_to_pixel_colortable(dib: *const DibInfo, c: u32) -> u32 {
    // SAFETY: `dib` is a valid palette DIB (dibdrv contract).
    unsafe { rgb_to_pixel_colortable(&*dib, c as u8, (c >> 8) as u8, (c >> 16) as u8) }
}

/// `pixel_to_colorref_colortable`: the entry's COLORREF, 0 past the table. For a DIB without its
/// own table Wine indexes the default table unchecked; here an index past it is 0 too.
pub(crate) unsafe extern "C" fn pixel_to_colorref_colortable(dib: *const DibInfo, p: u32) -> u32 {
    // SAFETY: `dib` is a valid palette DIB (dibdrv contract).
    unsafe {
        let d = &*dib;
        let t = dib_color_table(d);
        let size = if d.color_table.is_null() {
            if t.is_null() {
                0
            } else {
                1u32 << d.bit_count.clamp(0, 8)
            }
        } else {
            d.color_table_size
        };
        if p >= size {
            return 0;
        }
        let q = *t.add(p as usize);
        q.red as u32 | (q.green as u32) << 8 | (q.blue as u32) << 16
    }
}

// ------------------------------------------------------------------ format conversion

pub(crate) static BAYER_16X16: [[u8; 16]; 16] = [
    [
        0, 128, 32, 160, 8, 136, 40, 168, 2, 130, 34, 162, 10, 138, 42, 170,
    ],
    [
        192, 64, 224, 96, 200, 72, 232, 104, 194, 66, 226, 98, 202, 74, 234, 106,
    ],
    [
        48, 176, 16, 144, 56, 184, 24, 152, 50, 178, 18, 146, 58, 186, 26, 154,
    ],
    [
        240, 112, 208, 80, 248, 120, 216, 88, 242, 114, 210, 82, 250, 122, 218, 90,
    ],
    [
        12, 140, 44, 172, 4, 132, 36, 164, 14, 142, 46, 174, 6, 134, 38, 166,
    ],
    [
        204, 76, 236, 108, 196, 68, 228, 100, 206, 78, 238, 110, 198, 70, 230, 102,
    ],
    [
        60, 188, 28, 156, 52, 180, 20, 148, 62, 190, 30, 158, 54, 182, 22, 150,
    ],
    [
        252, 124, 220, 92, 244, 116, 212, 84, 254, 126, 222, 94, 246, 118, 214, 86,
    ],
    [
        3, 131, 35, 163, 11, 139, 43, 171, 1, 129, 33, 161, 9, 137, 41, 169,
    ],
    [
        195, 67, 227, 99, 203, 75, 235, 107, 193, 65, 225, 97, 201, 73, 233, 105,
    ],
    [
        51, 179, 19, 147, 59, 187, 27, 155, 49, 177, 17, 145, 57, 185, 25, 153,
    ],
    [
        243, 115, 211, 83, 251, 123, 219, 91, 241, 113, 209, 81, 249, 121, 217, 89,
    ],
    [
        15, 143, 47, 175, 7, 135, 39, 167, 13, 141, 45, 173, 5, 133, 37, 165,
    ],
    [
        207, 79, 239, 111, 199, 71, 231, 103, 205, 77, 237, 109, 197, 69, 229, 101,
    ],
    [
        63, 191, 31, 159, 55, 183, 23, 151, 61, 189, 29, 157, 53, 181, 21, 149,
    ],
    [
        255, 127, 223, 95, 247, 119, 215, 87, 253, 125, 221, 93, 245, 117, 213, 85,
    ],
];

/// `FILTER_DIBINDEX`: a DIBINDEX entry (`0x10ff` in its high word) stands for its low word.
#[inline(always)]
pub(crate) fn filter_dibindex(q: RgbQuad, other: u32) -> u32 {
    if q.red == 0xff && q.reserved == 0x10 {
        q.blue as u32 | (q.green as u32) << 8
    } else {
        other
    }
}

/// The destination side of `convert_to_1`: `rgb_to_pixel_mono` with the destination's state.
struct Mono<'a> {
    d: &'a DibInfo,
    dither: bool,
    raw: bool,
    bg_pixel: u32,
}

impl Mono<'_> {
    /// `rgb_to_pixel_mono`: 0xff or 0 for source pixel `(x, y)`.
    ///
    /// # Safety
    /// `d` is the 1 bpp destination (its table has `color_table_size` entries).
    #[inline(always)]
    unsafe fn px(&self, x: i32, y: i32, src_pixel: u32, r: u32, g: u32, b: u32) -> u32 {
        let ret = if !self.raw {
            let (mut r, mut g, mut b) = (r as u8, g as u8, b as u8);
            if self.dither {
                let l = (30 * r as i32 + 59 * g as i32 + 11 * b as i32) / 100
                    + BAYER_16X16[(y & 15) as usize][(x & 15) as usize] as i32;
                let v = if l > 255 { 255 } else { 0 };
                (r, g, b) = (v, v, v);
            }
            // SAFETY: the function's contract.
            unsafe { rgb_to_pixel_colortable(self.d, r, g, b) }
        } else {
            (src_pixel == self.bg_pixel) as u32
        };
        if ret != 0 { 0xff } else { 0 }
    }
}

/// `convert_to_1`: any format to 1 bpp through the destination's two colours (nearest entry, or
/// with `dither` a 16x16 Bayer threshold of the luminance; a one-entry table matches the
/// background pixel value instead).
pub(crate) unsafe extern "C" fn convert_to_1(
    dst: *mut DibInfo,
    src: *const DibInfo,
    sr: *const Rect,
    dither: i32,
) {
    // SAFETY: dibdrv contract (`dst` is a fresh 1 bpp DIB at least as big as `sr`, `src` covers
    // `sr`, colour tables hold `color_table_size` entries).
    unsafe {
        let (d, s, sr) = (&*dst, &*src, *sr);
        let w = (sr.right - sr.left).max(0);
        let pad = ((((d.width + 31) & !31) / 8) - (w + 7) / 8).max(0) as usize;
        let bg = color_table_entries(d, 1)[0];
        let mut m = Mono {
            d,
            dither: dither != 0,
            raw: d.color_table_size == 1,
            bg_pixel: 0,
        };
        let mut dp = p1(d, 0, 0);
        let ds = d.stride as isize;
        // one row: `pix(sp, i, x, y)` gives the destination byte (0 or 0xff) of the row's pixel i
        let mut rows =
            |mut sp: *const u8, ss: isize, pix: &dyn Fn(*const u8, usize, i32, i32) -> u8| {
                for y in sr.top..sr.bottom {
                    let mut o = dp;
                    let mut acc = 0u8;
                    let mut bit_pos = 0;
                    for (i, x) in (sr.left..sr.right).enumerate() {
                        acc |= pix(sp, i, x, y) & (0x80 >> bit_pos);
                        bit_pos += 1;
                        if bit_pos == 8 {
                            *o = acc;
                            o = o.add(1);
                            acc = 0;
                            bit_pos = 0;
                        }
                    }
                    if bit_pos != 0 {
                        *o = acc;
                    }
                    if pad != 0 {
                        if bit_pos != 0 {
                            o = o.add(1);
                        }
                        ptr::write_bytes(o, 0, pad);
                    }
                    dp = dp.wrapping_offset(ds);
                    sp = sp.wrapping_offset(ss);
                }
            };
        match s.bit_count {
            32 => {
                m.bg_pixel = filter_dibindex(bg, rgbquad_to_pixel_masks(s, bg));
                let k = kind_32(s);
                let m = &m;
                rows(
                    p32(s, sr.left, sr.top) as *const u8,
                    s32(s) * 4,
                    &|sp, i, x, y| {
                        let v = *(sp as *const u32).add(i);
                        let (r, g, b) = rgb_of_32(s, k, v);
                        m.px(x, y, v, r, g, b) as u8
                    },
                );
            }
            24 => {
                m.bg_pixel = filter_dibindex(
                    bg,
                    bg.red as u32 | (bg.green as u32) << 8 | (bg.blue as u32) << 16,
                );
                let m = &m;
                rows(
                    p24(s, sr.left, sr.top) as *const u8,
                    s.stride as isize,
                    &|sp, i, x, y| {
                        let q = sp.add(i * 3);
                        let (r, g, b) = (*q.add(2) as u32, *q.add(1) as u32, *q as u32);
                        m.px(x, y, r | g << 8 | b << 16, r, g, b) as u8
                    },
                );
            }
            16 => {
                m.bg_pixel = filter_dibindex(bg, rgbquad_to_pixel_masks(s, bg));
                let k = kind_16(s);
                let m = &m;
                rows(
                    p16(s, sr.left, sr.top) as *const u8,
                    s16(s) * 2,
                    &|sp, i, x, y| {
                        let v = *(sp as *const u16).add(i) as u32;
                        let (r, g, b) = rgb_of_16(s, k, v);
                        m.px(x, y, v, r, g, b) as u8
                    },
                );
            }
            8 | 4 | 1 => {
                let bpp = s.bit_count;
                m.bg_pixel =
                    filter_dibindex(bg, rgb_to_pixel_colortable(s, bg.red, bg.green, bg.blue));
                let table = color_table_entries(s, 1 << bpp);
                let m = &m;
                let (sp, pos0) = match bpp {
                    8 => (p8(s, sr.left, sr.top), 0),
                    4 => (
                        p4(s, sr.left, sr.top),
                        ((s.rect.left + sr.left) & 1) as usize,
                    ),
                    _ => (
                        p1(s, sr.left, sr.top),
                        ((s.rect.left + sr.left) & 7) as usize,
                    ),
                };
                rows(sp as *const u8, s.stride as isize, &|sp, i, x, y| {
                    let idx = match bpp {
                        8 => *sp.add(i) as usize,
                        4 => {
                            let pos = pos0 + i;
                            let b = *sp.add(pos / 2);
                            (if pos & 1 != 0 { b & 0xf } else { b >> 4 }) as usize
                        }
                        _ => {
                            let pos = pos0 + i;
                            ((*sp.add(pos / 8) >> (7 - (pos & 7))) & 1) as usize
                        }
                    };
                    let q = table[idx];
                    let v = m.px(
                        x,
                        y,
                        idx as u32,
                        q.red as u32,
                        q.green as u32,
                        q.blue as u32,
                    );
                    if bpp == 1 {
                        filter_dibindex(q, v) as u8
                    } else {
                        v as u8
                    }
                });
            }
            _ => {}
        }
    }
}

// ------------------------------------------------------------------ masks, rows and glyphs

/// `create_rop_masks_1`: the 8x8 and/xor bit patterns of a hatch brush.
pub(crate) unsafe extern "C" fn create_rop_masks_1(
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
        let full = |v: u32| if v & 1 != 0 { 0xffu8 } else { 0 };
        let (fa, fx, ba, bx) = (full(fg.and), full(fg.xor), full(bg.and), full(bg.xor));
        let mut and = (*bits).and as *mut u8;
        let mut xor = (*bits).xor as *mut u8;
        for y in 0..8 {
            let h = *hatch.add(y);
            *and = (fa & h) | (ba & !h);
            *xor = (fx & h) | (bx & !h);
            and = and.wrapping_offset(d.stride as isize);
            xor = xor.wrapping_offset(d.stride as isize);
        }
    }
}

/// `stretch_row_1`
pub(crate) unsafe extern "C" fn stretch_row_1(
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
        let mut dp = p1(d, (*dst_start).x, (*dst_start).y);
        let mut sp = p1(s, (*src_start).x, (*src_start).y) as *const u8;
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
            let sv = if *sp & bit(sx) != 0 { 0xff } else { 0 };
            em(dp, sv, bit(dx), g);
            if (dx & !7) != (dx.wrapping_add(p.dst_inc) & !7) {
                dp = dp.wrapping_offset(p.dst_inc as isize);
            }
            dx = dx.wrapping_add(p.dst_inc);
            if err > 0 {
                if (sx & !7) != (sx.wrapping_add(p.src_inc) & !7) {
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

/// `shrink_row_1`
pub(crate) unsafe extern "C" fn shrink_row_1(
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
        let mut dp = p1(d, (*dst_start).x, (*dst_start).y);
        let mut sp = p1(s, (*src_start).x, (*src_start).y) as *const u8;
        let mut dx = d.rect.left + (*dst_start).x;
        let mut sx = s.rect.left + (*src_start).x;
        let mut err = p.err_start;
        let codes = RopCodes::new(stretch_rop(mode));
        let g = |dv: u8, sv: u8| codes.apply(dv as u32, sv as u32) as u8;
        let init: u8 = if mode == STRETCH_ANDSCANS { 0xff } else { 0 };
        let mut new_pix = true;
        for _ in 0..p.length {
            if new_pix && keep_dst == 0 {
                rop_mask(dp, 0, init, bit(dx));
            }
            let sv = if *sp & bit(sx) != 0 { 0xff } else { 0 };
            em(dp, sv, bit(dx), g);
            new_pix = false;
            if (sx & !7) != (sx.wrapping_add(p.src_inc) & !7) {
                sp = sp.wrapping_offset(p.src_inc as isize);
            }
            sx = sx.wrapping_add(p.src_inc);
            if err > 0 {
                if (dx & !7) != (dx.wrapping_add(p.dst_inc) & !7) {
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

/// `draw_glyph_1`: no antialiasing, coverage >= 16 sets the text colour's bit.
pub(crate) unsafe extern "C" fn draw_glyph_1(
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
        let mut dp = p1(d, r.left, r.top);
        let mut gp = p8(g, o.x, o.y) as *const u8;
        let w = (r.right - r.left).max(0) as usize;
        let text: u8 = if text_pixel & 1 != 0 { 0xff } else { 0 };
        let pos0 = ((d.rect.left + r.left) & 7) as usize;
        for _ in r.top..r.bottom {
            let cov = core::slice::from_raw_parts(gp, w);
            for (x, &c) in cov.iter().enumerate() {
                if c >= 16 {
                    let pos = pos0 + x;
                    let m = 0x80u8 >> (pos & 7);
                    let b = dp.add(pos / 8);
                    *b = (*b & !m) | (text & m);
                }
            }
            dp = dp.wrapping_offset(d.stride as isize);
            gp = gp.wrapping_offset(g.stride as isize);
        }
    }
}

/// `mask_rect_null` (`funcs_1` has no 1 bpp mask blit: dibdrv converts first)
pub(crate) unsafe extern "C" fn mask_rect_null(
    _dst: *const DibInfo,
    _rc: *const Rect,
    _src: *const DibInfo,
    _origin: *const Point,
    _rop2: i32,
) {
}

/// `draw_subpixel_glyph_null`
pub(crate) unsafe extern "C" fn draw_subpixel_glyph_null(
    _dib: *const DibInfo,
    _rc: *const Rect,
    _glyph: *const DibInfo,
    _origin: *const Point,
    _text_pixel: u32,
    _ramp: *const FontGammaRamp,
) {
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: i32) -> i32 {
            (self.next() % n.max(1) as u64) as i32
        }
    }

    fn dib(bits: *mut u8, w: i32, stride: i32) -> DibInfo {
        DibInfo {
            bit_count: 1,
            width: w,
            height: 1,
            compression: BI_RGB,
            rect: Rect {
                left: 0,
                top: 0,
                right: w,
                bottom: 1,
            },
            stride,
            bits: GdiImageBits {
                ptr: bits,
                is_copy: 0,
                free: None,
                param: core::ptr::null_mut(),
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
            color_table: core::ptr::null(),
            color_table_size: 0,
            funcs: core::ptr::null(),
        }
    }

    fn bit(b: &[u8], x: i32) -> u32 {
        (b[x as usize / 8] >> (7 - (x & 7))) as u32 & 1
    }

    /// The fuzz find: a right-to-left copy (OVERLAP_RIGHT) whose source bits shift right wrote
    /// the right edge byte through the left edge's mask. Every ROP, every alignment: the
    /// rectangle's pixels are the ROP of source and destination, every other bit is unchanged.
    #[test]
    fn copy_rect_1_right_to_left_matches_the_pixel_model() {
        let mut r = Rng(0x5eed_6721);
        let mut rev_shr = 0;
        for _ in 0..20000 {
            let w = 9 + r.below(120);
            let stride = ((w + 31) >> 3) & !3;
            let mut src: Vec<u8> = (0..stride).map(|_| r.next() as u8).collect();
            let mut dst: Vec<u8> = (0..stride).map(|_| r.next() as u8).collect();
            let before = dst.clone();
            let l = r.below(w - 1);
            let right = l + 1 + r.below(w - l);
            let ox = r.below(w - (right - l) + 1);
            let rop = 1 + r.below(16);
            let off = ((ox + right - l - 1) & 7) - ((right - 1) & 7);
            if off < 0 && right & 7 != 0 && (l & !7) != (right & !7) {
                rev_shr += 1;
            }
            let (d, s) = (
                dib(dst.as_mut_ptr(), w, stride),
                dib(src.as_mut_ptr(), w, stride),
            );
            let rc = Rect {
                left: l,
                top: 0,
                right,
                bottom: 1,
            };
            let o = Point { x: ox, y: 0 };
            // SAFETY: one-row DIBs, the rectangle and the source run inside them.
            unsafe { copy_rect_1(&d, &rc, &s, &o, rop, OVERLAP_RIGHT) };
            for x in 0..stride * 8 {
                let old = bit(&before, x);
                let want = if (l..right).contains(&x) {
                    let sv = if bit(&src, ox + x - l) != 0 { !0 } else { 0 };
                    let dv = if old != 0 { !0 } else { 0 };
                    let mut v = dv;
                    with_rop2!(rop, f => { v = f(dv, sv); });
                    v & 1
                } else {
                    old
                };
                assert_eq!(
                    bit(&dst, x),
                    want,
                    "w {w} rect {l}..{right} origin {ox} rop {rop}: bit {x}"
                );
            }
        }
        assert!(
            rev_shr > 1000,
            "only {rev_shr} cases reached copy_rect_bits_rev_shr_1"
        );
    }
}
