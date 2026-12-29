// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/icoformat.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//! ICO, every entry, as Wine's icoformat.c reports them: 32bppBGRA frames from the entry's packed
//! DIB (half its header's height; the AND mask makes pixels transparent unless the 32-bit data
//! carries alpha) or its PNG, converted the way Wine's converter does. The directory is checked
//! at open as Wine checks it; a frame we do not decode (core headers, RLE, ...) is Wine's frame.

use super::{Error, Info, le16, le32};
use crate::convert;
use crate::fmt::{Fmt, row_bytes};

/// ICONHEADER with idReserved 0, idType 1 (Wine's decoder takes nothing else; CUR is type 2).
#[must_use]
pub fn sniff(b: &[u8]) -> bool {
    b.len() >= 4 && b[..4] == [0, 0, 1, 0]
}

#[derive(Clone, Copy, Debug)]
pub struct Entry {
    pub offset: u32,
    pub size: u32,
}

pub struct Ico {
    pub entries: Vec<Entry>,
}

impl Ico {
    /// The directory (Wine's IcoDecoder_Initialize: every entry inside the file, with its 32-bit
    /// offset + size sum as Wine adds them).
    pub fn new(b: &[u8]) -> Result<Ico, Error> {
        if !sniff(b) {
            return Err(Error::Unsupported);
        }
        let n = le16(b, 4).ok_or(Error::Corrupt)?;
        if n == 0 {
            return Err(Error::Unsupported);
        }
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(usize::from(n))
            .map_err(|_| Error::TooBig)?;
        for i in 0..usize::from(n) {
            let at = 6 + 16 * i;
            let size = le32(b, at + 8).ok_or(Error::Corrupt)?;
            let offset = le32(b, at + 12).ok_or(Error::Corrupt)?;
            if u64::from(size.wrapping_add(offset)) > b.len() as u64 {
                return Err(Error::Corrupt);
            }
            entries.push(Entry { offset, size });
        }
        Ok(Ico { entries })
    }

    /// Bytes frame `i` decodes to, from its header alone (None: unreadable), so a caller can
    /// budget before decoding.
    #[must_use]
    pub fn frame_bytes(&self, b: &[u8], i: usize) -> Option<u64> {
        let e = self.entries.get(i)?;
        let d = b.get(e.offset as usize..)?;
        let (w, h) = match le32(d, 0)? {
            40 | 108 | 124 => (
                u64::from((le32(d, 4)? as i32).unsigned_abs()),
                u64::from((le32(d, 8)? as i32).unsigned_abs() / 2),
            ),
            0x474e_5089 => {
                let be = |at: usize| Some(u32::from_be_bytes(d.get(at..at + 4)?.try_into().ok()?));
                (u64::from(be(16)?), u64::from(be(20)?))
            }
            _ => return None,
        };
        w.checked_mul(h)?.checked_mul(4)
    }

    /// Frame `i` in 32bppBGRA (`Unsupported`: Wine's frame decodes it).
    pub fn frame(&self, b: &[u8], i: usize) -> Result<(Info, Vec<u8>), Error> {
        let e = self.entries.get(i).ok_or(Error::Corrupt)?;
        let start = e.offset as usize;
        let end = start.checked_add(e.size as usize).ok_or(Error::Corrupt)?;
        let d = b.get(start..end).ok_or(Error::Corrupt)?;
        match le32(d, 0).ok_or(Error::Corrupt)? {
            40 | 108 | 124 => dib(d),
            0x474e_5089 => png(d),
            _ => Err(Error::Unsupported),
        }
    }
}

/// Rows of `f` (with its `pal`) as 32bppBGRA, Wine's converter's results.
fn to_bgra<'a>(
    info: &Info,
    row: impl Fn(usize) -> Option<&'a [u8]>,
    out: &mut [u8],
) -> Result<(), Error> {
    let w = info.width as usize;
    let pal = match (&info.palette, convert::gray_palette(info.fmt)) {
        (Some(p), _) => p.clone(),
        (None, Some(g)) => g,
        (None, None) => Vec::new(),
    };
    let mut tmp = Vec::new();
    for (y, d) in out.chunks_exact_mut(4 * w).enumerate() {
        let s = row(y).ok_or(Error::Corrupt)?;
        if !convert::convert_row(info.fmt, s, Fmt::Bgra32, d, w, &pal, &mut tmp) {
            return Err(Error::Unsupported);
        }
    }
    Ok(())
}

fn alloc(info: &Info) -> Result<Vec<u8>, Error> {
    let n = row_bytes(info.width, 32)
        .and_then(|r| r.checked_mul(info.height as usize))
        .ok_or(Error::TooBig)?;
    if n > crate::fmt::MAX_FRAME_BYTES {
        return Err(Error::TooBig);
    }
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::TooBig)?;
    v.resize(n, 0);
    Ok(v)
}

fn dib(d: &[u8]) -> Result<(Info, Vec<u8>), Error> {
    let bmp = super::bmp::Bmp::packed(d, true)?;
    let src = super::Decoder::info(&bmp).clone();
    let (stride, _) = src.layout()?;
    let (off, step, topdown) = bmp.rows_in_file();
    let (w, h) = (src.width as usize, src.height as usize);
    let row = |y: usize| {
        let fy = if topdown { y } else { h - 1 - y };
        d.get(fy.checked_mul(step)?.checked_add(off)?..)?
            .get(..stride)
    };
    let info = Info {
        fmt: Fmt::Bgra32,
        palette: None,
        ..src.clone()
    };
    let mut px = alloc(&info)?;
    // 32-bit data is read as it is, its fourth byte as alpha (Wine reads the BMP frame without a
    // converter); all of it zero means no alpha, and then the AND mask decides
    let mut has_alpha = matches!(src.fmt, Fmt::Bgr32 | Fmt::Bgra32);
    if has_alpha {
        for (y, d) in px.chunks_exact_mut(4 * w).enumerate() {
            d.copy_from_slice(row(y).ok_or(Error::Corrupt)?);
        }
    } else {
        to_bgra(&src, row, &mut px)?;
    }
    if has_alpha && px.as_chunks::<4>().0.iter().all(|p| p[3] == 0) {
        px.as_chunks_mut::<4>()
            .0
            .iter_mut()
            .for_each(|p| p[3] = 0xff);
        has_alpha = false;
    }
    if !has_alpha {
        let and_row = w.div_ceil(32) * 4;
        let mask_at = off.checked_add(step.checked_mul(h).ok_or(Error::Corrupt)?);
        // a mask past the entry's end is not read (Wine's short read): the pixels stay opaque
        if let Some(m) = mask_at
            .and_then(|m| Some((m, m.checked_add(and_row.checked_mul(h)?)?)))
            .and_then(|(m, e)| d.get(m..e))
        {
            for y in 0..h {
                let my = if topdown { y } else { h - 1 - y };
                let mrow = &m[my * and_row..][..and_row];
                for (x, p) in px[y * 4 * w..][..4 * w]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .enumerate()
                {
                    if mrow[x / 8] >> (7 - x % 8) & 1 != 0 {
                        p.fill(0);
                    } else {
                        p[3] = 0xff;
                    }
                }
            }
        }
    }
    Ok((info, px))
}

fn png(d: &[u8]) -> Result<(Info, Vec<u8>), Error> {
    let f = super::decode(super::Kind::Png, d)?;
    let info = Info {
        fmt: Fmt::Bgra32,
        palette: None,
        color_contexts: 0,
        ..f.info.clone()
    };
    let mut px = alloc(&info)?;
    to_bgra(
        &f.info,
        |y| f.pixels.get(y * f.stride..)?.get(..f.stride),
        &mut px,
    )?;
    Ok((info, px))
}
