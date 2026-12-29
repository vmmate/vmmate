// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! CopyPixels' arithmetic, portable so the host fuzzes it (crates/vmmate-wic/fuzz, target
//! `convert`): the rectangle and buffer checks of Wine's copy_pixels, and the copies and
//! conversions of a rectangle of a frame into the caller's buffer. Every size, stride and offset
//! comes from the app or the file: all of it is checked in 64-bit arithmetic, and a row the frame
//! does not have is an error, never a panic (the DLL is panic=abort).

use crate::convert;
use crate::fmt::Fmt;

/// A WICRect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// The call's arguments are wrong (E_INVALIDARG, as Wine's copy_pixels).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Invalid;

/// The rectangle (None: the whole `w` x `h` source), checked to lie inside it.
pub fn rect_or_full(rc: Option<Rect>, w: u32, h: u32) -> Result<Rect, Invalid> {
    let (Ok(wi), Ok(hi)) = (i32::try_from(w), i32::try_from(h)) else {
        return Err(Invalid);
    };
    let Some(r) = rc else {
        return Ok(Rect {
            x: 0,
            y: 0,
            w: wi,
            h: hi,
        });
    };
    if r.x < 0
        || r.y < 0
        || r.w < 0
        || r.h < 0
        || i64::from(r.x) + i64::from(r.w) > i64::from(w)
        || i64::from(r.y) + i64::from(r.h) > i64::from(h)
    {
        return Err(Invalid);
    }
    Ok(r)
}

/// Bytes of one row of `width` pixels at `bpp` bits (None: does not fit in memory).
#[must_use]
pub fn row_bytes(width: i32, bpp: u32) -> Option<usize> {
    let bits = u64::try_from(width).ok()?.checked_mul(u64::from(bpp))?;
    usize::try_from(bits.div_ceil(8)).ok()
}

/// The destination holds `h` rows of `row` bytes, `stride` apart, in `size` bytes (Wine's checks).
pub fn check_buffer(row: usize, h: usize, stride: u32, size: u32) -> Result<(), Invalid> {
    if (stride as u64) < row as u64 {
        return Err(Invalid);
    }
    if h > 0 && (stride as u64) * (h as u64 - 1) + row as u64 > u64::from(size) {
        return Err(Invalid);
    }
    Ok(())
}

/// Copy `rc` (or all) of a `w` x `h` frame at `bpp` bits, rows from `src` (top-down), into `dst`
/// (the caller's buffer, `dst.len()` = its size) at `stride`; sub-byte formats at any x (Wine
/// fails those with E_FAIL; Windows shifts them, as we do).
pub fn copy_rect<'a>(
    bpp: u32,
    src: impl Fn(usize) -> Option<&'a [u8]>,
    w: u32,
    h: u32,
    rc: Option<Rect>,
    stride: u32,
    dst: &mut [u8],
) -> Result<(), Invalid> {
    let r = rect_or_full(rc, w, h)?;
    let row = row_bytes(r.w, bpp).ok_or(Invalid)?;
    check_buffer(
        row,
        r.h as usize,
        stride,
        u32::try_from(dst.len()).unwrap_or(u32::MAX),
    )?;
    if r.w == 0 || r.h == 0 {
        return Ok(());
    }
    let bit0 = r.x as usize as u64 * u64::from(bpp);
    let first = usize::try_from(bit0 / 8).map_err(|_| Invalid)?;
    let sh = (bit0 % 8) as u32;
    for y in 0..r.h as usize {
        let s = src(r.y as usize + y).ok_or(Invalid)?;
        let at = y * stride as usize;
        let d = dst.get_mut(at..at + row).ok_or(Invalid)?;
        if sh == 0 {
            d.copy_from_slice(s.get(first..first + row).ok_or(Invalid)?);
        } else {
            let s = s.get(first..).ok_or(Invalid)?;
            if s.len() < row {
                return Err(Invalid);
            }
            for (i, o) in d.iter_mut().enumerate() {
                let hi = s[i] << sh;
                let lo = s.get(i + 1).map_or(0, |b| b >> (8 - sh));
                *o = hi | lo;
            }
        }
    }
    Ok(())
}

/// What `convert_rect` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Converted {
    Done,
    /// the rectangle starts inside a byte of a sub-byte source: the caller converts from a
    /// shifted copy (CopyPixels of the source)
    Unaligned,
}

/// Convert `rc` (or all) of a `w` x `h` source in `sf`, rows from `src` (top-down, in place),
/// to `df` into `dst` at `stride`; `pal` is the source's palette (indexed, low-bit gray).
#[allow(
    clippy::too_many_arguments,
    reason = "CopyPixels' arguments plus the source's layout"
)]
pub fn convert_rect<'a>(
    sf: Fmt,
    src: impl Fn(usize) -> Option<&'a [u8]>,
    w: u32,
    h: u32,
    df: Fmt,
    rc: Option<Rect>,
    stride: u32,
    dst: &mut [u8],
    pal: &[u32],
) -> Result<Converted, Invalid> {
    let r = rect_or_full(rc, w, h)?;
    let row = row_bytes(r.w, df.bpp()).ok_or(Invalid)?;
    check_buffer(
        row,
        r.h as usize,
        stride,
        u32::try_from(dst.len()).unwrap_or(u32::MAX),
    )?;
    if r.w == 0 || r.h == 0 {
        return Ok(Converted::Done);
    }
    let bit0 = r.x as usize as u64 * u64::from(sf.bpp());
    if !bit0.is_multiple_of(8) {
        return Ok(Converted::Unaligned);
    }
    let first = usize::try_from(bit0 / 8).map_err(|_| Invalid)?;
    let mut tmp = Vec::new();
    for y in 0..r.h as usize {
        let s = src(r.y as usize + y)
            .and_then(|s| s.get(first..))
            .ok_or(Invalid)?;
        let at = y * stride as usize;
        let d = dst.get_mut(at..at + row).ok_or(Invalid)?;
        if !convert::convert_row(sf, s, df, d, r.w as usize, pal, &mut tmp) {
            return Err(Invalid);
        }
    }
    Ok(Converted::Done)
}

/// Why `convert_via` failed.
#[derive(Debug, PartialEq, Eq)]
pub enum Via<E> {
    /// the call's arguments are wrong (E_INVALIDARG)
    Invalid,
    /// a band buffer could not be allocated (E_OUTOFMEMORY)
    NoMem,
    /// the source's own CopyPixels failed: its error, as it is
    Source(E),
}

/// Convert `rc` (or all) of a `w` x `h` source in `sf` that is read through `copy` (another
/// bitmap source's CopyPixels: rectangle, stride, buffer) to `df` into `dst` at `stride`, in bands
/// of up to `band_bytes` of source rows; `pal` is the source's palette. A sub-byte source is asked
/// for whole bytes (the rectangle widened left to a byte boundary) and shifted here: Wine's frames
/// fail a rectangle that starts inside a byte with E_FAIL, Windows' frames shift it (diff-fuzz wic
/// seed 3 cases 7181 and 13538: a damaged PNG is Wine's frame, converted by ours).
#[allow(
    clippy::too_many_arguments,
    reason = "CopyPixels' arguments plus the source's layout and reader"
)]
pub fn convert_via<E>(
    sf: Fmt,
    w: u32,
    h: u32,
    df: Fmt,
    rc: Option<Rect>,
    stride: u32,
    dst: &mut [u8],
    pal: &[u32],
    band_bytes: usize,
    mut copy: impl FnMut(Rect, u32, &mut [u8]) -> Result<(), E>,
) -> Result<(), Via<E>> {
    let r = rect_or_full(rc, w, h).map_err(|_| Via::Invalid)?;
    let row = row_bytes(r.w, df.bpp()).ok_or(Via::Invalid)?;
    check_buffer(
        row,
        r.h as usize,
        stride,
        u32::try_from(dst.len()).unwrap_or(u32::MAX),
    )
    .map_err(|_| Via::Invalid)?;
    if r.w == 0 || r.h == 0 {
        return Ok(());
    }
    let bpp = sf.bpp();
    let lead = if (1..8).contains(&bpp) {
        r.x % (8 / bpp as i32)
    } else {
        0
    };
    let sr = Rect {
        x: r.x - lead,
        w: r.w + lead,
        ..r
    };
    let srow = row_bytes(sr.w, bpp)
        .filter(|&n| u32::try_from(n).is_ok())
        .ok_or(Via::Invalid)?;
    let arow = row_bytes(r.w, bpp).ok_or(Via::Invalid)?;
    let rh = r.h as usize;
    let band = (band_bytes / srow.max(1)).clamp(1, rh);
    let alloc = |n: usize| {
        let mut v = Vec::new();
        v.try_reserve_exact(n).map_err(|_| Via::NoMem)?;
        v.resize(n, 0u8);
        Ok(v)
    };
    let mut sbuf = alloc(srow * band)?;
    let mut abuf = if lead == 0 {
        Vec::new()
    } else {
        alloc(arow * band)?
    };
    let mut y = 0;
    while y < rh {
        let n = band.min(rh - y);
        let br = Rect {
            y: r.y + y as i32,
            h: n as i32,
            ..sr
        };
        copy(br, srow as u32, &mut sbuf[..srow * n]).map_err(Via::Source)?;
        let (rows, rs) = if lead == 0 {
            (&sbuf, srow)
        } else {
            let sub = Rect {
                x: lead,
                y: 0,
                w: r.w,
                h: n as i32,
            };
            let band_row = |i: usize| sbuf.get(i * srow..(i + 1) * srow);
            copy_rect(
                bpp,
                band_row,
                sr.w as u32,
                n as u32,
                Some(sub),
                arow as u32,
                &mut abuf[..arow * n],
            )
            .map_err(|_| Via::Invalid)?;
            (&abuf, arow)
        };
        let out = dst.get_mut(y * stride as usize..).ok_or(Via::Invalid)?;
        let band_row = |i: usize| rows.get(i * rs..(i + 1) * rs);
        convert_rect(
            sf, band_row, r.w as u32, n as u32, df, None, stride, out, pal,
        )
        .map_err(|_| Via::Invalid)?;
        y += n;
    }
    Ok(())
}
