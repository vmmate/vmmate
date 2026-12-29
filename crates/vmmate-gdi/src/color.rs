// Ported from Wine's dlls/win32u/dibdrv/primitives.c (Copyright 2011 Huw Davies) and related
// dibdrv/dib.c code; Copyright (C) 2026 Oleg Kozynenko and the VMMate contributors. LGPL-2.1-or-later, see ../LICENSE.
// SPDX-License-Identifier: LGPL-2.1-or-later

//! Pixel formats, colour fields, ROP2 codes and default colour tables, bit-exact with Wine's
//! `dibdrv/primitives.c` and `objects.c` (shifts follow aarch64's register-shift semantics,
//! modulo 32, which is what win32u.so does where C leaves oversized shifts undefined).

use crate::types::{DibInfo, RgbQuad};

/// Wine's `funcs_8888` identity: 32 bpp with masks 0xff0000/0xff00/0xff (`init_dib_info`).
#[inline]
pub fn is_8888(d: &DibInfo) -> bool {
    d.bit_count == 32 && d.red_mask == 0xff0000 && d.green_mask == 0xff00 && d.blue_mask == 0xff
}

/// Wine's `funcs_555` identity.
#[inline]
pub fn is_555(d: &DibInfo) -> bool {
    d.bit_count == 16 && d.red_mask == 0x7c00 && d.green_mask == 0x03e0 && d.blue_mask == 0x001f
}

const FIELD_MASKS: [u32; 33] = [
    0x00, 0x80, 0xc0, 0xe0, 0xf0, 0xf8, 0xfc, 0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xff,
];

#[inline]
fn field_mask(len: i32) -> u32 {
    FIELD_MASKS.get(len as usize).copied().unwrap_or(0)
}

#[inline]
fn shl(v: u32, n: i32) -> u32 {
    v.wrapping_shl(n as u32)
}

#[inline]
fn shr(v: u32, n: i32) -> u32 {
    v.wrapping_shr(n as u32)
}

/// `get_field`: one colour component of a masked pixel, scaled to 8 bits.
#[inline]
pub fn get_field(field: u32, shift: i32, len: i32) -> u32 {
    let shift = shift - (8 - len);
    let mut f = if shift < 0 {
        shl(field, -shift)
    } else {
        shr(field, shift)
    };
    f &= field_mask(len);
    f | shr(f, len)
}

/// `put_field`
#[inline]
pub fn put_field(field: u32, shift: i32, len: i32) -> u32 {
    let shift = shift - (8 - len);
    let f = field & field_mask(len);
    if shift < 0 {
        shr(f, -shift)
    } else {
        shl(f, shift)
    }
}

/// `rgb_to_pixel_masks`
#[inline]
pub fn rgb_to_pixel_masks(d: &DibInfo, r: u32, g: u32, b: u32) -> u32 {
    put_field(r, d.red_shift, d.red_len)
        | put_field(g, d.green_shift, d.green_len)
        | put_field(b, d.blue_shift, d.blue_len)
}

/// `rgbquad_to_pixel_masks`
#[inline]
pub fn rgbquad_to_pixel_masks(d: &DibInfo, q: RgbQuad) -> u32 {
    rgb_to_pixel_masks(d, q.red as u32, q.green as u32, q.blue as u32)
}

/// `RGB(r, g, b)` of the three components a masked pixel holds.
#[inline]
pub fn masks_to_rgb(d: &DibInfo, p: u32) -> (u32, u32, u32) {
    (
        get_field(p, d.red_shift, d.red_len),
        get_field(p, d.green_shift, d.green_len),
        get_field(p, d.blue_shift, d.blue_len),
    )
}

/// `true` when all three components are 8 bits wide (the `*_len == 8` fast paths).
#[inline]
pub fn lens_888(d: &DibInfo) -> bool {
    d.red_len == 8 && d.green_len == 8 && d.blue_len == 8
}

/// `(a1, a2, x1, x2)` of `get_rop_codes`: for pen/source P, `and = (P & a1) ^ a2`,
/// `xor = (P & x1) ^ x2`, and the destination becomes `(D & and) ^ xor`.
#[derive(Clone, Copy, Debug)]
pub struct RopCodes {
    pub a1: u32,
    pub a2: u32,
    pub x1: u32,
    pub x2: u32,
}

const Z: (u32, u32) = (0, 0);
const O: (u32, u32) = (0, !0);
const P: (u32, u32) = (!0, 0);
const N: (u32, u32) = (!0, !0);
const ROP2_AND: [(u32, u32); 16] = [Z, N, N, Z, P, O, O, P, P, O, O, P, Z, N, N, Z];
const ROP2_XOR: [(u32, u32); 16] = [Z, N, Z, N, P, O, P, O, Z, N, Z, N, P, O, P, O];

impl RopCodes {
    /// `get_rop_codes` (R2_BLACK = 1 .. R2_WHITE = 16; other values wrap like a table index would not,
    /// but Wine never passes them).
    #[inline]
    pub fn new(rop: i32) -> Self {
        let i = ((rop - 1) & 15) as usize;
        Self {
            a1: ROP2_AND[i].0,
            a2: ROP2_AND[i].1,
            x1: ROP2_XOR[i].0,
            x2: ROP2_XOR[i].1,
        }
    }

    /// `do_rop_codes_32`
    #[inline]
    pub fn apply(&self, dst: u32, src: u32) -> u32 {
        (dst & ((src & self.a1) ^ self.a2)) ^ ((src & self.x1) ^ self.x2)
    }
}

/// Runs `$body` with `$f` bound to the ROP2's operation as a closure `|d, s| -> u32`, one
/// monomorphised copy per ROP (Wine's `ROPS_ALL`); R2_NOP and invalid codes run nothing.
#[macro_export]
#[doc(hidden)]
macro_rules! with_rop2 {
    ($rop:expr, $f:ident => $body:block) => {
        match $rop {
            1 => {
                let $f = |_d: u32, _s: u32| 0u32;
                $body
            }
            2 => {
                let $f = |d: u32, s: u32| !(d | s);
                $body
            }
            3 => {
                let $f = |d: u32, s: u32| d & !s;
                $body
            }
            4 => {
                let $f = |_d: u32, s: u32| !s;
                $body
            }
            5 => {
                let $f = |d: u32, s: u32| !d & s;
                $body
            }
            6 => {
                let $f = |d: u32, _s: u32| !d;
                $body
            }
            7 => {
                let $f = |d: u32, s: u32| d ^ s;
                $body
            }
            8 => {
                let $f = |d: u32, s: u32| !(d & s);
                $body
            }
            9 => {
                let $f = |d: u32, s: u32| d & s;
                $body
            }
            10 => {
                let $f = |d: u32, s: u32| !(d ^ s);
                $body
            }
            12 => {
                let $f = |d: u32, s: u32| d | !s;
                $body
            }
            13 => {
                let $f = |_d: u32, s: u32| s;
                $body
            }
            14 => {
                let $f = |d: u32, s: u32| !d | s;
                $body
            }
            15 => {
                let $f = |d: u32, s: u32| d | s;
                $body
            }
            16 => {
                let $f = |_d: u32, _s: u32| !0u32;
                $body
            }
            _ => {}
        }
    };
}

const fn q(blue: u8, green: u8, red: u8) -> RgbQuad {
    RgbQuad {
        blue,
        green,
        red,
        reserved: 0,
    }
}

static TABLE_1: [RgbQuad; 2] = [q(0, 0, 0), q(0xff, 0xff, 0xff)];
static TABLE_4: [RgbQuad; 16] = [
    q(0x00, 0x00, 0x00),
    q(0x00, 0x00, 0x80),
    q(0x00, 0x80, 0x00),
    q(0x00, 0x80, 0x80),
    q(0x80, 0x00, 0x00),
    q(0x80, 0x00, 0x80),
    q(0x80, 0x80, 0x00),
    q(0x80, 0x80, 0x80),
    q(0xc0, 0xc0, 0xc0),
    q(0x00, 0x00, 0xff),
    q(0x00, 0xff, 0x00),
    q(0x00, 0xff, 0xff),
    q(0xff, 0x00, 0x00),
    q(0xff, 0x00, 0xff),
    q(0xff, 0xff, 0x00),
    q(0xff, 0xff, 0xff),
];
static TABLE_8: [RgbQuad; 256] = table_8();

const fn table_8() -> [RgbQuad; 256] {
    // the default system palette's first and last 10 entries, and a 3-3-2 cube between them
    // (the literal list in win32u's dib.c, `get_default_color_table`)
    const FIRST: [RgbQuad; 10] = [
        q(0x00, 0x00, 0x00),
        q(0x00, 0x00, 0x80),
        q(0x00, 0x80, 0x00),
        q(0x00, 0x80, 0x80),
        q(0x80, 0x00, 0x00),
        q(0x80, 0x00, 0x80),
        q(0x80, 0x80, 0x00),
        q(0xc0, 0xc0, 0xc0),
        q(0xc0, 0xdc, 0xc0),
        q(0xf0, 0xca, 0xa6),
    ];
    const LAST: [RgbQuad; 10] = [
        q(0xf0, 0xfb, 0xff),
        q(0xa4, 0xa0, 0xa0),
        q(0x80, 0x80, 0x80),
        q(0x00, 0x00, 0xff),
        q(0x00, 0xff, 0x00),
        q(0x00, 0xff, 0xff),
        q(0xff, 0x00, 0x00),
        q(0xff, 0x00, 0xff),
        q(0xff, 0xff, 0x00),
        q(0xff, 0xff, 0xff),
    ];
    let mut t = [q(0, 0, 0); 256];
    let mut i = 0;
    while i < 256 {
        t[i] = if i < 10 {
            FIRST[i]
        } else if i >= 246 {
            LAST[i - 246]
        } else {
            q(
                ((i >> 6) as u8) * 0x40,
                (((i >> 3) & 7) as u8) * 0x20,
                ((i & 7) as u8) * 0x20,
            )
        };
        i += 1;
    }
    t
}

/// `get_dib_color_table`: the DIB's own table, else win32u's default for its depth (null above 8).
#[inline]
pub fn dib_color_table(d: &DibInfo) -> *const RgbQuad {
    if !d.color_table.is_null() {
        return d.color_table;
    }
    match d.bit_count {
        1 => TABLE_1.as_ptr(),
        4 => TABLE_4.as_ptr(),
        8 => TABLE_8.as_ptr(),
        _ => core::ptr::null(),
    }
}

/// The first `n` (<= 256) colour-table entries of a <= 8 bpp DIB, bounded by what the table holds.
///
/// Wine allocates a DIB's own colour table with only `biClrUsed` entries (`dib.c`
/// `CreateDIBSection`, `dibdrv/dc.c` `init_dib_info`: `color_table_size`), yet its `convert_to_*`
/// and `mask_rect_*` read all `1 << bpp` entries of it: a heap over-read whose out-of-range values
/// are whatever follows the allocation. Here entries at or past `color_table_size` are read as a
/// zero `RGBQUAD` (black), the value Wine's own bounds-checked paths use for such indexes
/// (`pixel_to_colorref_colortable` returns 0, `halftone_*` from palette sources use `zero_rgb`).
/// The default tables (no own table) are always full size.
///
/// # Safety
/// `d` is a DIB of 1, 4 or 8 bpp (or has its own table) and `color_table` points at
/// `color_table_size` readable entries when non-null.
pub unsafe fn color_table_entries(d: &DibInfo, n: usize) -> [RgbQuad; 256] {
    let mut out = [RgbQuad::default(); 256];
    let n = n.min(256);
    let t = dib_color_table(d);
    if t.is_null() {
        return out;
    }
    let avail = if d.color_table.is_null() {
        n.min(1usize << d.bit_count.clamp(0, 8))
    } else {
        n.min(d.color_table_size as usize)
    };
    // SAFETY: the function's contract (`avail` entries are inside the table).
    unsafe { core::ptr::copy_nonoverlapping(t, out.as_mut_ptr(), avail) };
    out
}

/// Signed division with aarch64 `sdiv` semantics (x / 0 = 0, MIN / -1 = MIN), never a panic.
#[inline]
pub fn sdiv(a: i32, b: i32) -> i32 {
    if b == 0 { 0 } else { a.wrapping_div(b) }
}

/// Signed 64-bit division with aarch64 semantics.
#[inline]
pub fn sdiv64(a: i64, b: i64) -> i64 {
    if b == 0 { 0 } else { a.wrapping_div(b) }
}

/// Unsigned division with aarch64 `udiv` semantics (x / 0 = 0).
#[inline]
pub fn udiv(a: u32, b: u32) -> u32 {
    a.checked_div(b).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_8_spot_checks() {
        assert_eq!(TABLE_8[10], q(0x00, 0x20, 0x40));
        assert_eq!(TABLE_8[16], q(0x00, 0x40, 0x00));
        assert_eq!(TABLE_8[64], q(0x40, 0x00, 0x00));
        assert_eq!(TABLE_8[245], q(0xc0, 0xc0, 0xa0));
        assert_eq!(TABLE_8[246], q(0xf0, 0xfb, 0xff));
    }

    #[test]
    fn rop_codes_match_named_ops() {
        for rop in 1..=16 {
            let c = RopCodes::new(rop);
            for &(d, s) in &[
                (0u32, 0u32),
                (0xffff_0000, 0x0ff0_0ff0),
                (0x1234_5678, 0x9abc_def0),
            ] {
                let mut want = d;
                with_rop2!(rop, f => { want = f(d, s); });
                assert_eq!(c.apply(d, s), want, "rop {rop}");
            }
        }
    }

    #[test]
    fn fields_round_trip_565() {
        // 5-6-5: red 0xf800, green 0x07e0, blue 0x001f
        let (rs, rl, gs, gl, bs, bl) = (11, 5, 5, 6, 0, 5);
        let p = 0xf800 | 0x07e0;
        assert_eq!(get_field(p, rs, rl), 0xff);
        assert_eq!(get_field(p, gs, gl), 0xff);
        assert_eq!(get_field(p, bs, bl), 0);
        assert_eq!(put_field(0xff, rs, rl) | put_field(0xff, gs, gl), p);
    }
}
