// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/libpng.c
//   Copyright 2016 Dmitry Timoshkov
//   Copyright 2020 Esme Povirk
//! PNG encoder as Wine's libpng.c drives libpng: the native formats of its list, IHDR, PLTE and
//! tRNS for indexed formats, pHYs from the resolution, IDAT in 8 KiB chunks, IEND; zlib level 6;
//! libpng's filter choice (none for palette and sub-byte formats, else adaptive) unless the
//! FilterOption names one; Adam7 with InterlaceOption.

use super::deflate::zlib;
use super::{Error, Image, buf, per_metre, room};
use crate::fmt::{Fmt, row_bytes};

/// The pixel formats Wine's PNG encoder writes, in its order (the first is its fallback).
pub const FORMATS: &[Fmt] = &[
    Fmt::Bgra32,
    Fmt::Bgr24,
    Fmt::BlackWhite,
    Fmt::Gray2,
    Fmt::Gray4,
    Fmt::Gray8,
    Fmt::Gray16,
    Fmt::Bgr32,
    Fmt::Rgb48,
    Fmt::Rgba64,
    Fmt::Indexed1,
    Fmt::Indexed2,
    Fmt::Indexed4,
    Fmt::Indexed8,
];

/// The PNG encoder's options (property bag: InterlaceOption, FilterOption).
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub interlace: bool,
    /// WICPngFilterOption: 0 unspecified, 1 none, 2 sub, 3 up, 4 average, 5 Paeth, 6 adaptive
    pub filter: u32,
}

const ADAM7: [(u32, u32, u32, u32); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

/// Encodes `img` (a format of `FORMATS`) as a PNG file.
pub fn encode(img: &Image, o: &Options) -> Result<Vec<u8>, Error> {
    let rb = img.check(FORMATS)?;
    let (depth, ctype, chans): (u8, u8, u32) = match img.fmt {
        Fmt::Bgra32 => (8, 6, 4),
        Fmt::Bgr24 | Fmt::Bgr32 => (8, 2, 3),
        Fmt::BlackWhite => (1, 0, 1),
        Fmt::Gray2 => (2, 0, 1),
        Fmt::Gray4 => (4, 0, 1),
        Fmt::Gray8 => (8, 0, 1),
        Fmt::Gray16 => (16, 0, 1),
        Fmt::Rgb48 => (16, 2, 3),
        Fmt::Rgba64 => (16, 6, 4),
        Fmt::Indexed1 => (1, 3, 1),
        Fmt::Indexed2 => (2, 3, 1),
        Fmt::Indexed4 => (4, 3, 1),
        _ => (8, 3, 1),
    };
    let pal = if ctype == 3 {
        let p = img.palette.unwrap_or(&[]);
        let p = &p[..p.len().min(1 << depth)];
        if p.is_empty() {
            return Err(Error::Corrupt);
        }
        p
    } else {
        &[]
    };
    let bits = u32::from(depth) * chans;
    let orb = row_bytes(img.width, bits).ok_or(Error::TooBig)?;
    let filter = match o.filter {
        1..=6 => o.filter,
        _ if ctype == 3 || depth < 8 => 1,
        _ => 6,
    };
    let step = (bits as usize / 8).max(1);
    let mut f = Filter::new(orb, step, filter)?;

    let total = if o.interlace {
        let mut t = 0u64;
        for &(x0, y0, dx, dy) in &ADAM7 {
            let (w, h) = pass_dims(img.width, img.height, x0, y0, dx, dy);
            if w > 0 && h > 0 {
                t += (row_bytes(w, bits).ok_or(Error::TooBig)? as u64 + 1) * u64::from(h);
            }
        }
        t
    } else {
        (orb as u64 + 1) * u64::from(img.height)
    };
    let mut raw = buf(usize::try_from(total).map_err(|_| Error::TooBig)?)?;
    if o.interlace {
        let mut full = buf(orb.checked_mul(img.height as usize).ok_or(Error::TooBig)?)?;
        for y in 0..img.height {
            let at = full.len();
            full.resize(at + orb, 0);
            convert(img.fmt, img.row(y, rb), &mut full[at..]);
        }
        let mut row = buf(orb)?;
        for &(x0, y0, dx, dy) in &ADAM7 {
            let (w, h) = pass_dims(img.width, img.height, x0, y0, dx, dy);
            if w == 0 || h == 0 {
                continue;
            }
            let prb = row_bytes(w, bits).ok_or(Error::TooBig)?;
            f.reset(prb);
            for py in 0..h {
                let src = &full[((y0 + py * dy) as usize) * orb..][..orb];
                row.clear();
                row.resize(prb, 0);
                gather(src, &mut row, w, x0, dx, bits);
                f.row(&row, &mut raw);
            }
        }
    } else {
        let mut row = buf(orb)?;
        row.resize(orb, 0);
        for y in 0..img.height {
            convert(img.fmt, img.row(y, rb), &mut row);
            f.row(&row, &mut raw);
        }
    }
    let z = zlib(&raw, 6)?;
    drop(raw);

    let mut out = buf(z.len() + z.len() / 8192 * 12 + 4 * pal.len() + 128)?;
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[..4].copy_from_slice(&img.width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&img.height.to_be_bytes());
    ihdr[8] = depth;
    ihdr[9] = ctype;
    ihdr[12] = u8::from(o.interlace);
    chunk(&mut out, b"IHDR", &ihdr)?;
    if !pal.is_empty() {
        let mut plte = [0u8; 768];
        let mut trns = [0u8; 256];
        let mut ntrns = 0;
        for (i, &c) in pal.iter().enumerate() {
            plte[3 * i] = (c >> 16) as u8;
            plte[3 * i + 1] = (c >> 8) as u8;
            plte[3 * i + 2] = c as u8;
            trns[i] = (c >> 24) as u8;
            if trns[i] != 0xff {
                ntrns = i + 1;
            }
        }
        chunk(&mut out, b"PLTE", &plte[..3 * pal.len()])?;
        if ntrns > 0 {
            chunk(&mut out, b"tRNS", &trns[..ntrns])?;
        }
    }
    if img.dpi.0 != 0.0 && img.dpi.1 != 0.0 {
        let mut phys = [1u8; 9];
        phys[..4].copy_from_slice(&per_metre(img.dpi.0).to_be_bytes());
        phys[4..8].copy_from_slice(&per_metre(img.dpi.1).to_be_bytes());
        chunk(&mut out, b"pHYs", &phys)?;
    }
    for part in z.chunks(8192) {
        chunk(&mut out, b"IDAT", part)?;
    }
    chunk(&mut out, b"IEND", &[])?;
    Ok(out)
}

fn pass_dims(w: u32, h: u32, x0: u32, y0: u32, dx: u32, dy: u32) -> (u32, u32) {
    (
        (w.saturating_sub(x0)).div_ceil(dx),
        (h.saturating_sub(y0)).div_ceil(dy),
    )
}

/// One WIC row into PNG sample order (RGB(A), 16-bit big-endian, filler dropped).
fn convert(fmt: Fmt, src: &[u8], dst: &mut [u8]) {
    match fmt {
        Fmt::Bgra32 => {
            for (d, s) in dst
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0.iter())
            {
                d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
            }
        }
        Fmt::Bgr24 => {
            for (d, s) in dst
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<3>().0.iter())
            {
                d.copy_from_slice(&[s[2], s[1], s[0]]);
            }
        }
        Fmt::Bgr32 => {
            for (d, s) in dst
                .as_chunks_mut::<3>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<4>().0.iter())
            {
                d.copy_from_slice(&[s[2], s[1], s[0]]);
            }
        }
        Fmt::Gray16 | Fmt::Rgb48 | Fmt::Rgba64 => {
            for (d, s) in dst
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(src.as_chunks::<2>().0.iter())
            {
                d.copy_from_slice(&[s[1], s[0]]);
            }
        }
        _ => {
            let n = dst.len().min(src.len());
            dst[..n].copy_from_slice(&src[..n]);
        }
    }
}

/// Pixels `x0`, `x0 + dx`, ... of a packed row into `dst` (`w` pixels of `bits` each).
fn gather(src: &[u8], dst: &mut [u8], w: u32, x0: u32, dx: u32, bits: u32) {
    if bits >= 8 {
        let b = bits as usize / 8;
        for (i, d) in dst.chunks_exact_mut(b).take(w as usize).enumerate() {
            let at = (x0 as usize + i * dx as usize) * b;
            if let Some(s) = src.get(at..at + b) {
                d.copy_from_slice(s);
            }
        }
        return;
    }
    let mask = (1u8 << bits) - 1;
    for i in 0..w {
        let sx = (x0 + i * dx) * bits;
        let v = src
            .get((sx / 8) as usize)
            .map_or(0, |&b| (b >> (8 - bits - sx % 8)) & mask);
        let dxb = i * bits;
        if let Some(d) = dst.get_mut((dxb / 8) as usize) {
            *d |= v << (8 - bits - dxb % 8);
        }
    }
}

struct Filter {
    prev: Vec<u8>,
    scratch: Vec<u8>,
    len: usize,
    step: usize,
    kind: u32,
}

impl Filter {
    fn new(n: usize, step: usize, kind: u32) -> Result<Self, Error> {
        let mut prev = buf(n)?;
        prev.resize(n, 0);
        let size = if kind == 6 {
            n.checked_mul(5).ok_or(Error::TooBig)?
        } else {
            n
        };
        let mut scratch = buf(size)?;
        scratch.resize(size, 0);
        Ok(Filter {
            prev,
            scratch,
            len: n,
            step,
            kind,
        })
    }

    fn reset(&mut self, n: usize) {
        self.len = n;
        self.prev[..n].fill(0);
    }

    /// Filters `cur` (`len` bytes) against the previous row and appends type byte and data.
    fn row(&mut self, cur: &[u8], out: &mut Vec<u8>) {
        let n = self.len;
        let (cur, prev) = (&cur[..n], &self.prev[..n]);
        let s = self.step.min(n);
        if self.kind == 6 {
            let mut best = (u64::MAX, 0usize);
            for t in 0..5usize {
                let dst = &mut self.scratch[t * n..(t + 1) * n];
                apply(t as u8, cur, prev, s, dst);
                let cost: u64 = dst
                    .iter()
                    .map(|&v| u64::from((v as i8).unsigned_abs()))
                    .sum();
                if cost < best.0 {
                    best = (cost, t);
                }
            }
            out.push(best.1 as u8);
            out.extend_from_slice(&self.scratch[best.1 * n..(best.1 + 1) * n]);
        } else {
            let t = self.kind as usize - 1;
            let dst = &mut self.scratch[..n];
            apply(t as u8, cur, prev, s, dst);
            out.push(t as u8);
            out.extend_from_slice(dst);
        }
        self.prev[..n].copy_from_slice(cur);
    }
}

fn apply(t: u8, cur: &[u8], prev: &[u8], s: usize, dst: &mut [u8]) {
    match t {
        0 => dst.copy_from_slice(cur),
        1 => {
            dst[..s].copy_from_slice(&cur[..s]);
            for ((d, &c), &l) in dst[s..].iter_mut().zip(&cur[s..]).zip(cur) {
                *d = c.wrapping_sub(l);
            }
        }
        2 => {
            for ((d, &c), &u) in dst.iter_mut().zip(cur).zip(prev) {
                *d = c.wrapping_sub(u);
            }
        }
        3 => {
            for ((d, &c), &u) in dst[..s].iter_mut().zip(cur).zip(prev) {
                *d = c.wrapping_sub(u >> 1);
            }
            for (((d, &c), &u), &l) in dst[s..].iter_mut().zip(&cur[s..]).zip(&prev[s..]).zip(cur) {
                *d = c.wrapping_sub(((u16::from(u) + u16::from(l)) >> 1) as u8);
            }
        }
        _ => {
            for ((d, &c), &u) in dst[..s].iter_mut().zip(cur).zip(prev) {
                *d = c.wrapping_sub(u);
            }
            for ((((d, &c), &b), &a), &cc) in dst[s..]
                .iter_mut()
                .zip(&cur[s..])
                .zip(&prev[s..])
                .zip(cur)
                .zip(prev)
            {
                let (a16, b16, c16) = (i16::from(a), i16::from(b), i16::from(cc));
                let pa = (b16 - c16).abs();
                let pb = (a16 - c16).abs();
                let pc = (a16 + b16 - 2 * c16).abs();
                let pred = if pa <= pb && pa <= pc {
                    a
                } else if pb <= pc {
                    b
                } else {
                    cc
                };
                *d = c.wrapping_sub(pred);
            }
        }
    }
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) -> Result<(), Error> {
    room(out, data.len() + 12)?;
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let at = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[at..]);
    out.extend_from_slice(&crc.to_be_bytes());
    Ok(())
}

const CRC_TABLES: [[u32; 256]; 8] = {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut j = 1;
    while j < 8 {
        let mut i = 0;
        while i < 256 {
            let p = t[j - 1][i];
            t[j][i] = (p >> 8) ^ t[0][(p & 0xff) as usize];
            i += 1;
        }
        j += 1;
    }
    t
};

/// CRC-32 (ISO-HDLC, PNG's) of `data`, slicing by 8.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let t = &CRC_TABLES;
    let mut c = !0u32;
    let (blocks, rest) = data.as_chunks::<8>();
    for b in blocks {
        let lo = c ^ u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        c = t[7][(lo & 0xff) as usize]
            ^ t[6][((lo >> 8) & 0xff) as usize]
            ^ t[5][((lo >> 16) & 0xff) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][b[4] as usize]
            ^ t[2][b[5] as usize]
            ^ t[1][b[6] as usize]
            ^ t[0][b[7] as usize];
    }
    for &b in rest {
        c = t[0][((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}
