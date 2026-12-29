// Ported from Wine's dlls/win32u/dibdrv/primitives.c (Copyright 2011 Huw Davies); Copyright (C)
// 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! The first 24 bpp (`funcs_24`) and 1 bpp (`funcs_1`) primitives: fills, the 24 bpp
//! ROP2 blit and pixel reads, bit-exact with Wine's (oracle tests). Every other slot of those
//! tables stays Wine's. Same contract as [`crate::prim32`] (the "dibdrv contract").

use crate::px::{p1, p24};
use crate::types::c::*;
use crate::types::*;
use crate::with_rop2;
use core::ptr;

#[inline]
fn bytes<'a>(p: *mut u8, len: usize) -> &'a mut [u8] {
    // SAFETY: only called on destination rows inside the clipped rectangle (dibdrv contract).
    unsafe { core::slice::from_raw_parts_mut(p, len) }
}

/// `solid_rects_24`: `dst = (dst & and) ^ xor` per colour byte (Wine works on whole 32-bit
/// words of 4-pixel triplets with edge masks; per byte the result is the same).
pub(crate) unsafe extern "C" fn solid_rects_24(
    dib: *const DibInfo,
    num: i32,
    rc: *const Rect,
    and: u32,
    xor: u32,
) {
    let a = [and as u8, (and >> 8) as u8, (and >> 16) as u8];
    let x = [xor as u8, (xor >> 8) as u8, (xor >> 16) as u8];
    // 12 bytes = 4 pixels: whole words, so the bulk of a row goes 4 bytes at a time
    let wa = [
        u32::from_le_bytes([a[0], a[1], a[2], a[0]]),
        u32::from_le_bytes([a[1], a[2], a[0], a[1]]),
        u32::from_le_bytes([a[2], a[0], a[1], a[2]]),
    ];
    let wx = [
        u32::from_le_bytes([x[0], x[1], x[2], x[0]]),
        u32::from_le_bytes([x[1], x[2], x[0], x[1]]),
        u32::from_le_bytes([x[2], x[0], x[1], x[2]]),
    ];
    // SAFETY: dibdrv contract (`num` rectangles, each clipped to the DIB).
    unsafe {
        let d = &*dib;
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let mut start = p24(d, r.left, r.top);
            let len = (r.right - r.left).max(0) as usize * 3;
            for _ in r.top..r.bottom {
                let line = bytes(start, len);
                let (chunks, rest) = line.as_chunks_mut::<12>();
                for c in chunks {
                    for k in 0..3 {
                        let w = u32::from_le_bytes([
                            c[4 * k],
                            c[4 * k + 1],
                            c[4 * k + 2],
                            c[4 * k + 3],
                        ]);
                        let v = if and == 0 { wx[k] } else { (w & wa[k]) ^ wx[k] };
                        c[4 * k..4 * k + 4].copy_from_slice(&v.to_le_bytes());
                    }
                }
                for (j, b) in rest.iter_mut().enumerate() {
                    *b = (*b & a[j % 3]) ^ x[j % 3];
                }
                start = start.wrapping_offset(d.stride as isize);
            }
        }
    }
}

/// `copy_rect_24`: ROP2 blit between 24 bpp DIBs, overlap-safe (bytewise like Wine's
/// `do_rop_codes_line_8`; every ROP2 is bitwise, so the 32-bit ROP functions serve per byte).
pub(crate) unsafe extern "C" fn copy_rect_24(
    dst: *const DibInfo,
    rc: *const Rect,
    src: *const DibInfo,
    origin: *const Point,
    rop2: i32,
    overlap: i32,
) {
    // SAFETY: dibdrv contract; source and destination may be the same bitmap.
    unsafe {
        let (d, s, r, o) = (&*dst, &*src, *rc, *origin);
        let (mut dp, mut sp, ds, ss);
        if overlap & OVERLAP_BELOW != 0 {
            dp = p24(d, r.left, r.bottom - 1);
            sp = p24(s, o.x, o.y + r.bottom - r.top - 1) as *const u8;
            ds = -(d.stride as isize);
            ss = -(s.stride as isize);
        } else {
            dp = p24(d, r.left, r.top);
            sp = p24(s, o.x, o.y) as *const u8;
            ds = d.stride as isize;
            ss = s.stride as isize;
        }
        let w = (r.right - r.left).max(0) as usize * 3;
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
            let g = |dv: u8, sv: u8| f(dv as u32, sv as u32) as u8;
            for _ in 0..h.max(0) {
                if rev {
                    for x in (0..w).rev() {
                        *dp.add(x) = g(*dp.add(x), *sp.add(x));
                    }
                } else if (sp as usize).abs_diff(dp as usize) >= w {
                    let dl = bytes(dp, w);
                    let sl = core::slice::from_raw_parts(sp, w);
                    for (dv, &sv) in dl.iter_mut().zip(sl) {
                        *dv = g(*dv, sv);
                    }
                } else {
                    for x in 0..w {
                        *dp.add(x) = g(*dp.add(x), *sp.add(x));
                    }
                }
                dp = dp.wrapping_offset(ds);
                sp = sp.wrapping_offset(ss);
            }
        });
    }
}

/// `get_pixel_24`
pub(crate) unsafe extern "C" fn get_pixel_24(dib: *const DibInfo, x: i32, y: i32) -> u32 {
    // SAFETY: dibdrv contract (the point is inside the DIB).
    unsafe {
        let p = p24(&*dib, x, y);
        *p as u32 | (*p.add(1) as u32) << 8 | (*p.add(2) as u32) << 16
    }
}

/// Wine's `edge_masks_1[n]`: the bits of pixels `n..8` of a byte (MSB first).
#[inline]
pub(crate) fn edge_1(n: i32) -> u8 {
    0xffu8 >> (n & 7)
}

/// `solid_rects_1`: `dst = (dst & and) ^ xor` on the bits of the rectangle, `and`/`xor` taken
/// from bit 0 (Wine splits a row into masked edge bytes and whole bytes; per byte the covered
/// bits get the same result).
pub(crate) unsafe extern "C" fn solid_rects_1(
    dib: *const DibInfo,
    num: i32,
    rc: *const Rect,
    and: u32,
    xor: u32,
) {
    let ba: u8 = if and & 1 != 0 { 0xff } else { 0 };
    let bx: u8 = if xor & 1 != 0 { 0xff } else { 0 };
    let rop = |p: &mut u8, m: u8| *p = (*p & (ba | !m)) ^ (bx & m);
    // SAFETY: dibdrv contract (`num` rectangles, each clipped to the DIB).
    unsafe {
        let d = &*dib;
        for i in 0..num.max(0) as usize {
            let r = *rc.add(i);
            let left = d.rect.left + r.left;
            let right = d.rect.left + r.right;
            let mut start = p1(d, r.left, r.top);
            for _ in r.top..r.bottom {
                if (left & !7) == (right & !7) {
                    rop(&mut *start, edge_1(left) & !edge_1(right));
                } else {
                    let mut p = start;
                    if left & 7 != 0 {
                        rop(&mut *p, edge_1(left));
                        p = p.add(1);
                    }
                    let full = (((right & !7) - ((left + 7) & !7)) / 8).max(0) as usize;
                    let mid = bytes(p, full);
                    if ba == 0 {
                        mid.fill(bx);
                    } else {
                        for b in mid {
                            *b ^= bx;
                        }
                    }
                    if right & 7 != 0 {
                        rop(&mut *p.add(full), !edge_1(right));
                    }
                }
                start = start.wrapping_offset(d.stride as isize);
            }
        }
    }
}

/// `get_pixel_1`
pub(crate) unsafe extern "C" fn get_pixel_1(dib: *const DibInfo, x: i32, y: i32) -> u32 {
    // SAFETY: dibdrv contract (the point is inside the DIB).
    unsafe {
        let d = &*dib;
        let p = p1(d, x, y);
        (*p & (0x80u8 >> ((d.rect.left + x) & 7)) != 0) as u32
    }
}
