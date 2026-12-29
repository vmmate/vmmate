// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/libtiff.c
//   Copyright 2010 Vincent Povirk for CodeWeavers
//   Copyright 2016 Dmitry Timoshkov
//! TIFF, baseline, every page of the IFD chain: the native formats Wine's libtiff.c
//! (tiff_get_decode_info) reports: bilevel and 4/8/16-bit gray (WhiteIsZero inverted), 8-bit
//! gray + alpha, 8-bit RGB(A), 1/4-bit RGB expanded to 24bppBGR, 16-bit RGB(A), 1/2/4/8-bit
//! palette. Uncompressed, PackBits, LZW and Deflate, horizontal predictor, strips and tiles.
//! CMYK, YCbCr, float and signed samples, JPEG/CCITT, planar-separate, FillOrder 2, BigTIFF,
//! 64bppPRGBA and the 1/4-bit RGBA layouts (Wine reads those with its own row strides) decline
//! to Wine's decoder.

use std::collections::HashSet;

use super::{Decoder, Error, Info};
use crate::fmt::{Fmt, MAX_FRAME_BYTES};

/// Pages read from one file; the chain stops at a loop, an unreadable IFD or here.
const MAX_FRAMES: usize = 1 << 16;

/// Classic TIFF ("II*\0", "MM\0*"): the two patterns Wine registers. BigTIFF (43) is not one.
#[must_use]
pub fn sniff(b: &[u8]) -> bool {
    b.starts_with(b"II*\0") || b.starts_with(b"MM\0*")
}

#[derive(Clone, Copy)]
struct Rd<'a> {
    b: &'a [u8],
    le: bool,
}

impl<'a> Rd<'a> {
    fn get(&self, at: u64, n: u64) -> Option<&'a [u8]> {
        let s = usize::try_from(at).ok()?;
        let e = usize::try_from(at.checked_add(n)?).ok()?;
        self.b.get(s..e)
    }

    fn u16(&self, at: u64) -> Option<u16> {
        let a: [u8; 2] = self.get(at, 2)?.try_into().ok()?;
        Some(if self.le {
            u16::from_le_bytes(a)
        } else {
            u16::from_be_bytes(a)
        })
    }

    fn u32(&self, at: u64) -> Option<u32> {
        let a: [u8; 4] = self.get(at, 4)?.try_into().ok()?;
        Some(if self.le {
            u32::from_le_bytes(a)
        } else {
            u32::from_be_bytes(a)
        })
    }

    /// Element `i` of an unsigned integer entry (BYTE, SHORT, LONG).
    fn int(&self, e: Entry, i: u32) -> Option<u32> {
        if i >= e.count {
            return None;
        }
        let i = u64::from(i);
        match e.ty {
            1 => self.get(e.at + i, 1).map(|b| u32::from(b[0])),
            3 => self.u16(e.at + 2 * i).map(u32::from),
            4 => self.u32(e.at + 4 * i),
            _ => None,
        }
    }
}

/// The file's byte order (little-endian: true) and every page's IFD offset, whatever the pages
/// hold (their metadata readers need no pixel format we decode).
pub fn pages(bytes: &[u8]) -> Result<(bool, Vec<u32>), Error> {
    if !sniff(bytes) {
        return Err(Error::Unsupported);
    }
    let rd = Rd {
        b: bytes,
        le: bytes[0] == b'I',
    };
    let mut next = rd.u32(4).ok_or(Error::Corrupt)?;
    let mut ifds = Vec::new();
    let mut seen = HashSet::new();
    while next != 0 && ifds.len() < MAX_FRAMES && seen.insert(next) {
        let Some(n) = rd.u16(u64::from(next)) else {
            break;
        };
        let Some(after) = rd.u32(u64::from(next) + 2 + 12 * u64::from(n)) else {
            break;
        };
        ifds.try_reserve(1).map_err(|_| Error::TooBig)?;
        ifds.push(next);
        next = after;
    }
    if ifds.is_empty() {
        return Err(Error::Corrupt);
    }
    Ok((rd.le, ifds))
}

/// The page whose IFD is at `ifd` of a file in byte order `le` (offsets from `pages`).
pub fn page_at(bytes: &[u8], le: bool, ifd: u32) -> Result<TiffFrame<'_>, Error> {
    TiffFrame::new(Rd { b: bytes, le }, ifd, true)
}

/// A page `page_at` accepted before in the same bytes, without walking its chunk table again
/// (O(entries), not O(strips): CopyPixels calls it per call).
pub fn page_again(bytes: &[u8], le: bool, ifd: u32) -> Result<TiffFrame<'_>, Error> {
    TiffFrame::new(Rd { b: bytes, le }, ifd, false)
}

/// One multi-page TIFF file: the IFD chain as libtiff's TIFFNumberOfDirectories walks it.
pub struct Tiff<'a> {
    rd: Rd<'a>,
    ifds: Vec<u32>,
}

impl<'a> Tiff<'a> {
    /// The header, the IFD chain and the first page's header (Wine's Initialize fails with it).
    pub fn new(bytes: &'a [u8]) -> Result<Self, Error> {
        let (le, ifds) = pages(bytes)?;
        let t = Tiff {
            rd: Rd { b: bytes, le },
            ifds,
        };
        t.frame(0)?;
        Ok(t)
    }

    #[must_use]
    pub fn frame_count(&self) -> u32 {
        self.ifds.len() as u32
    }

    /// Page `i`'s header (pixels decode on `decode_into`).
    pub fn frame(&self, i: u32) -> Result<TiffFrame<'a>, Error> {
        let at = *self.ifds.get(i as usize).ok_or(Error::Corrupt)?;
        TiffFrame::new(self.rd, at, true)
    }
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    ty: u16,
    count: u32,
    /// where the value is: the entry's own 4 bytes, or the offset they hold
    at: u64,
}

const fn type_size(ty: u16) -> u64 {
    match ty {
        1 | 2 | 6 | 7 => 1,
        3 | 8 => 2,
        4 | 9 | 11 | 13 => 4,
        5 | 10 | 12 => 8,
        _ => 0,
    }
}

const TAGS: [u16; 23] = [
    256, 257, 258, 259, 262, 266, 273, 277, 278, 279, 282, 283, 284, 296, 317, 320, 322, 323, 324,
    325, 338, 339, 34675,
];

struct Tags<'a> {
    rd: Rd<'a>,
    t: [Option<Entry>; TAGS.len()],
}

impl<'a> Tags<'a> {
    fn read(rd: Rd<'a>, at: u32) -> Result<Self, Error> {
        let at = u64::from(at);
        let n = rd.u16(at).ok_or(Error::Corrupt)?;
        let mut t = [None; TAGS.len()];
        for k in 0..u64::from(n) {
            let e = at + 2 + 12 * k;
            let (Some(tag), Some(ty), Some(count), Some(v)) =
                (rd.u16(e), rd.u16(e + 2), rd.u32(e + 4), rd.u32(e + 8))
            else {
                return Err(Error::Corrupt);
            };
            let Some(i) = TAGS.iter().position(|&x| x == tag) else {
                continue;
            };
            let at = if type_size(ty) * u64::from(count) <= 4 {
                e + 8
            } else {
                u64::from(v)
            };
            t[i].get_or_insert(Entry { ty, count, at });
        }
        Ok(Tags { rd, t })
    }

    fn entry(&self, tag: u16) -> Option<Entry> {
        self.t[TAGS.iter().position(|&x| x == tag)?]
    }

    fn first(&self, tag: u16) -> Option<u32> {
        self.rd.int(self.entry(tag)?, 0)
    }

    /// A per-sample tag's value: all samples must agree (else Wine's copy decides).
    fn per_sample(&self, tag: u16, default: u32) -> Result<u32, Error> {
        let Some(e) = self.entry(tag) else {
            return Ok(default);
        };
        let v = self.rd.int(e, 0).ok_or(Error::Unsupported)?;
        for i in 1..e.count.min(16) {
            if self.rd.int(e, i) != Some(v) {
                return Err(Error::Unsupported);
            }
        }
        Ok(v)
    }

    /// A resolution value as libtiff returns it (a float; x/0 and non-finite values are 0).
    fn real(&self, tag: u16) -> f32 {
        let Some(e) = self.entry(tag).filter(|e| e.count > 0) else {
            return 0.0;
        };
        let rd = self.rd;
        let v = match e.ty {
            1 | 3 | 4 => rd.int(e, 0).map(|v| v as f32),
            5 | 10 => rd.u32(e.at).zip(rd.u32(e.at + 4)).map(|(n, d)| {
                let (n, d) = if e.ty == 5 {
                    (f64::from(n), f64::from(d))
                } else {
                    (f64::from(n as i32), f64::from(d as i32))
                };
                if d == 0.0 { 0.0 } else { (n / d) as f32 }
            }),
            11 => rd.u32(e.at).map(f32::from_bits),
            12 => rd.u32(e.at).zip(rd.u32(e.at + 4)).map(|(a, b)| {
                let (hi, lo) = if rd.le { (b, a) } else { (a, b) };
                f64::from_bits((u64::from(hi) << 32) | u64::from(lo)) as f32
            }),
            _ => None,
        };
        v.filter(|v| v.is_finite()).unwrap_or(0.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Comp {
    None,
    PackBits,
    Lzw,
    Deflate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    /// the stored bits are WIC's (gray, palette, 16-bit RGB(A) once in host byte order)
    Copy,
    /// 8-bit RGB / RGBA: R and B swapped
    Bgr(usize),
    /// 8-bit gray + alpha to BGRA
    GrayAlpha,
    /// 1/4-bit RGB to 24bppBGR
    Expand,
}

/// One page: its header parsed and checked, pixels decoded on `decode_into`.
pub struct TiffFrame<'a> {
    rd: Rd<'a>,
    ifd: u32,
    info: Info,
    bps: u32,
    spp: u32,
    comp: Comp,
    predictor: bool,
    mode: Mode,
    invert: bool,
    tiled: bool,
    tw: u32,
    th: u32,
    offsets: Entry,
    counts: Entry,
    /// bytes of one decoded row of a strip or tile, as stored
    scan: usize,
}

impl<'a> TiffFrame<'a> {
    fn new(rd: Rd<'a>, ifd: u32, walk: bool) -> Result<Self, Error> {
        let tags = Tags::read(rd, ifd)?;
        let width = tags.first(256).ok_or(Error::Corrupt)?;
        let height = tags.first(257).ok_or(Error::Corrupt)?;
        let bps = tags.per_sample(258, 1)?;
        let spp = tags.first(277).unwrap_or(1);
        let photometric = tags.first(262).ok_or(Error::Unsupported)?;
        let planar = tags.first(284).unwrap_or(1);
        let extra = tags.first(338).unwrap_or(0);
        if tags.per_sample(339, 1)? != 1
            || tags.first(266).unwrap_or(1) != 1
            || (spp != 1 && planar != 1)
        {
            return Err(Error::Unsupported);
        }
        let comp = match tags.first(259).unwrap_or(1) {
            1 => Comp::None,
            5 => Comp::Lzw,
            8 | 32946 => Comp::Deflate,
            32773 => Comp::PackBits,
            _ => return Err(Error::Unsupported),
        };
        let alpha = |pre: Fmt, straight: Fmt| match extra {
            1 => Ok(pre),
            0 | 2 => Ok(straight),
            _ => Err(Error::Unsupported),
        };
        let (fmt, mode) = match (photometric, spp, bps) {
            (0 | 1, 1, 1) => (Fmt::BlackWhite, Mode::Copy),
            (0 | 1, 1, 4) => (Fmt::Gray4, Mode::Copy),
            (0 | 1, 1, 8) => (Fmt::Gray8, Mode::Copy),
            (0 | 1, 1, 16) => (Fmt::Gray16, Mode::Copy),
            (1, 2, 8) => (alpha(Fmt::Pbgra32, Fmt::Bgra32)?, Mode::GrayAlpha),
            (2, 3, 8) => (Fmt::Bgr24, Mode::Bgr(3)),
            (2, 4, 8) => (alpha(Fmt::Pbgra32, Fmt::Bgra32)?, Mode::Bgr(4)),
            (2, 3, 1 | 4) => (Fmt::Bgr24, Mode::Expand),
            (2, 3, 16) => (Fmt::Rgb48, Mode::Copy),
            (2, 4, 16) if extra != 1 => (alpha(Fmt::Rgba64, Fmt::Rgba64)?, Mode::Copy),
            (3, 1, 1) => (Fmt::Indexed1, Mode::Copy),
            (3, 1, 2) => (Fmt::Indexed2, Mode::Copy),
            (3, 1, 4) => (Fmt::Indexed4, Mode::Copy),
            (3, 1, 8) => (Fmt::Indexed8, Mode::Copy),
            _ => return Err(Error::Unsupported),
        };
        let predictor = match (comp, tags.first(317).unwrap_or(1)) {
            (Comp::None | Comp::PackBits, _) | (_, 1) => false,
            (_, 2) if bps == 8 || bps == 16 => true,
            _ => return Err(Error::Unsupported),
        };
        let palette = if fmt.indexed() {
            let e = tags.entry(320).ok_or(Error::Unsupported)?;
            let n = 1u32 << bps;
            if e.ty != 3 || e.count != 3 * n {
                return Err(Error::Unsupported);
            }
            let mut p = Vec::new();
            p.try_reserve_exact(n as usize).map_err(|_| Error::TooBig)?;
            for i in 0..n {
                let (Some(r), Some(g), Some(b)) =
                    (rd.int(e, i), rd.int(e, n + i), rd.int(e, 2 * n + i))
                else {
                    return Err(Error::Corrupt);
                };
                p.push(0xff00_0000 | ((r << 8) & 0xff_0000) | (g & 0xff00) | ((b >> 8) & 0xff));
            }
            Some(p)
        } else {
            None
        };
        let (xres, yres) = (tags.real(282), tags.real(283));
        let dpi = if xres == 0.0 || yres == 0.0 {
            (96.0, 96.0)
        } else if tags.first(296) == Some(3) {
            (f64::from(xres) * 2.54, f64::from(yres) * 2.54)
        } else {
            (f64::from(xres), f64::from(yres))
        };
        let info = Info {
            width,
            height,
            fmt,
            dpi,
            palette,
            color_contexts: u32::from(tags.entry(34675).is_some()),
        };
        let (_, frame_bytes) = info.layout()?;

        let tiled = tags.entry(322).is_some();
        let (tw, th, offsets, counts) = if tiled {
            (
                tags.first(322).ok_or(Error::Corrupt)?,
                tags.first(323).ok_or(Error::Corrupt)?,
                tags.entry(324).ok_or(Error::Corrupt)?,
                tags.entry(325).ok_or(Error::Unsupported)?,
            )
        } else {
            (
                width,
                tags.first(278).unwrap_or(height).min(height),
                tags.entry(273).ok_or(Error::Corrupt)?,
                tags.entry(279).ok_or(Error::Unsupported)?,
            )
        };
        if tw == 0 || th == 0 {
            return Err(Error::Corrupt);
        }
        let src_bits = u64::from(bps) * u64::from(spp);
        if tiled && mode == Mode::Copy && (u64::from(tw) * src_bits) % 8 != 0 {
            return Err(Error::Unsupported);
        }
        let scan = (u64::from(tw) * src_bits).div_ceil(8);
        let chunk = scan * u64::from(th);
        let chunks = u64::from(width.div_ceil(tw)) * u64::from(height.div_ceil(th));
        let decoded = chunks.checked_mul(chunk).ok_or(Error::TooBig)?;
        if chunk > MAX_FRAME_BYTES as u64 || decoded > 4 * frame_bytes as u64 + (16 << 20) {
            return Err(Error::TooBig);
        }
        for e in [offsets, counts] {
            if !matches!(e.ty, 3 | 4) || u64::from(e.count) < chunks {
                return Err(Error::Corrupt);
            }
            rd.get(e.at, u64::from(e.count) * type_size(e.ty))
                .ok_or(Error::Corrupt)?;
        }
        if comp == Comp::Deflate && !super::room_for((chunk as usize).saturating_mul(3)) {
            return Err(Error::TooBig);
        }
        // every chunk's stored bytes, as far as the file holds them, must be able to hold its rows
        // (the codec's best ratio): a tiny file never claims a huge page
        let (ratio, slack) = match comp {
            Comp::None => (1, 0),
            Comp::PackBits => (64, 128),
            Comp::Lzw => (2731, 4096),
            Comp::Deflate => (1032, 1 << 10),
        };
        let across = u64::from(width.div_ceil(tw));
        let arr = |e: Entry, i: u64| -> Option<u64> {
            if e.ty == 3 {
                rd.u16(e.at + 2 * i).map(u64::from)
            } else {
                rd.u32(e.at + 4 * i).map(u64::from)
            }
        };
        let len = rd.b.len() as u64;
        for i in 0..if walk { chunks } else { 0 } {
            let rows = if tiled {
                u64::from(th)
            } else {
                u64::from(th).min(u64::from(height) - (i / across) * u64::from(th))
            };
            let off = arr(offsets, i).ok_or(Error::Corrupt)?;
            let n = arr(counts, i)
                .ok_or(Error::Corrupt)?
                .min(len.checked_sub(off).ok_or(Error::Corrupt)?);
            if scan * rows > n.saturating_mul(ratio).saturating_add(slack) {
                return Err(Error::Corrupt);
            }
        }
        Ok(TiffFrame {
            rd,
            ifd,
            info,
            bps,
            spp,
            comp,
            predictor,
            mode,
            invert: photometric == 0,
            tiled,
            tw,
            th,
            offsets,
            counts,
            scan: scan as usize,
        })
    }

    /// Where this page's IFD is (its metadata reader: `meta::read_at`).
    #[must_use]
    pub fn ifd_offset(&self) -> u32 {
        self.ifd
    }

    /// The file's byte order (the metadata reader's persist options).
    #[must_use]
    pub fn little_endian(&self) -> bool {
        self.rd.le
    }

    fn arr(&self, e: Entry, i: u64) -> Option<u64> {
        if e.ty == 3 {
            self.rd.u16(e.at + 2 * i).map(u64::from)
        } else {
            self.rd.u32(e.at + 4 * i).map(u64::from)
        }
    }

    /// Strip or tile `i`'s first `need` decoded bytes, in host byte order, predictor undone.
    fn chunk<'b>(&self, i: u64, buf: &'b mut Vec<u8>, need: usize) -> Result<&'b [u8], Error>
    where
        'a: 'b,
    {
        let (Some(off), Some(n)) = (self.arr(self.offsets, i), self.arr(self.counts, i)) else {
            return Err(Error::Corrupt);
        };
        let raw = self.rd.get(off, n).ok_or(Error::Corrupt)?;
        if self.comp == Comp::None && !self.predictor && (self.bps != 16 || self.rd.le) {
            return raw.get(..need).ok_or(Error::Corrupt);
        }
        buf.clear();
        match self.comp {
            Comp::None => buf.extend_from_slice(raw.get(..need).ok_or(Error::Corrupt)?),
            Comp::PackBits => {
                buf.resize(need, 0);
                packbits(raw, buf)?;
            }
            Comp::Lzw => {
                buf.resize(need, 0);
                lzw(raw, buf)?;
            }
            Comp::Deflate => {
                let limit = need.saturating_add(1 << 16);
                let hint = need
                    .min(raw.len().saturating_mul(4))
                    .saturating_add(1 << 10);
                let opts = zune_inflate::DeflateOptions::default()
                    .set_confirm_checksum(false)
                    .set_limit(limit)
                    .set_size_hint(hint);
                let out = zune_inflate::DeflateDecoder::new_with_options(raw, opts)
                    .decode_zlib()
                    .map_err(|_| Error::Corrupt)?;
                buf.extend_from_slice(out.get(..need).ok_or(Error::Corrupt)?);
            }
        }
        if self.bps == 16 && !self.rd.le {
            for s in buf.as_chunks_mut::<2>().0 {
                s.swap(0, 1);
            }
        }
        if self.predictor {
            let spp = self.spp as usize;
            let samples = self.tw as usize * spp;
            for row in buf.chunks_exact_mut(self.scan) {
                if self.bps == 8 {
                    for i in spp..samples.min(row.len()) {
                        row[i] = row[i].wrapping_add(row[i - spp]);
                    }
                } else {
                    let s = row.as_chunks_mut::<2>().0;
                    for i in spp..samples.min(s.len()) {
                        let v =
                            u16::from_le_bytes(s[i]).wrapping_add(u16::from_le_bytes(s[i - spp]));
                        s[i] = v.to_le_bytes();
                    }
                }
            }
        }
        Ok(buf)
    }

    /// The first `n` pixels of a stored row into `dst` (WIC's layout).
    fn emit(&self, src: &[u8], n: usize, dst: &mut [u8]) -> Option<()> {
        match self.mode {
            Mode::Copy => {
                let len = (n * (self.bps * self.spp) as usize).div_ceil(8);
                let d = dst.get_mut(..len)?;
                d.copy_from_slice(src.get(..len)?);
                if self.invert {
                    for b in d {
                        *b = !*b;
                    }
                }
            }
            Mode::Bgr(3) => {
                let d = dst.get_mut(..n * 3)?.as_chunks_mut::<3>().0;
                let s = src.get(..n * 3)?.as_chunks::<3>().0;
                for (d, s) in d.iter_mut().zip(s) {
                    *d = [s[2], s[1], s[0]];
                }
            }
            Mode::Bgr(4) => {
                let d = dst.get_mut(..n * 4)?.as_chunks_mut::<4>().0;
                let s = src.get(..n * 4)?.as_chunks::<4>().0;
                for (d, s) in d.iter_mut().zip(s) {
                    *d = u32::from_le_bytes(*s)
                        .swap_bytes()
                        .rotate_right(8)
                        .to_le_bytes();
                }
            }
            Mode::Bgr(_) => return None,
            Mode::GrayAlpha => {
                let s = src.get(..n * 2)?;
                let d = dst.get_mut(..n * 4)?;
                for (d, s) in d
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(s.as_chunks::<2>().0)
                {
                    *d = [s[0], s[0], s[0], s[1]];
                }
            }
            Mode::Expand => {
                let bps = self.bps as usize;
                let (mask, scale) = if bps == 1 { (1, 255) } else { (15, 17) };
                let d = dst.get_mut(..n * 3)?;
                for (i, p) in d.as_chunks_mut::<3>().0.iter_mut().enumerate() {
                    for c in 0..3 {
                        let bit = (i * 3 + c) * bps;
                        let v = (*src.get(bit / 8)? >> (8 - bps - bit % 8)) & mask;
                        p[2 - c] = v * scale;
                    }
                }
            }
        }
        Some(())
    }
}

impl Decoder for TiffFrame<'_> {
    fn info(&self) -> &Info {
        &self.info
    }

    fn decode_into(&self, out: &mut [u8]) -> Result<(), Error> {
        let (stride, size) = self.info.layout()?;
        if out.len() != size {
            return Err(Error::Corrupt);
        }
        let h = self.info.height as usize;
        let bh = self.band_height();
        let mut buf = Vec::new();
        for b in 0..self.bands() {
            let y0 = b * bh;
            let y1 = h.min(y0 + bh);
            self.decode_band(b, &mut buf, &mut out[y0 * stride..y1 * stride])?;
        }
        Ok(())
    }
}

/// Uncompressed strips are served in bands of this many rows (straight from the file).
const RAW_BAND_ROWS: usize = 16;

impl TiffFrame<'_> {
    /// Rows the page decodes at a time: a strip or a row of tiles (uncompressed strips: at most
    /// RAW_BAND_ROWS of one).
    #[must_use]
    pub fn band_height(&self) -> usize {
        let th = self.th as usize;
        if self.raw() {
            th.min(RAW_BAND_ROWS)
        } else {
            th
        }
    }

    /// The page's bands, top to bottom.
    #[must_use]
    pub fn bands(&self) -> usize {
        (self.info.height as usize).div_ceil(self.band_height())
    }

    /// Strips whose stored bytes are the decoded rows (no compression, swap or predictor).
    fn raw(&self) -> bool {
        !self.tiled && self.comp == Comp::None && !self.predictor && (self.bps != 16 || self.rd.le)
    }

    /// Band `b`'s rows (WIC's layout, the frame's stride) into all of `out`; `buf` is scratch
    /// kept between calls.
    pub fn decode_band(&self, b: usize, buf: &mut Vec<u8>, out: &mut [u8]) -> Result<(), Error> {
        let (stride, _) = self.info.layout()?;
        let (w, h) = (self.info.width as usize, self.info.height as usize);
        let (tw, th) = (self.tw as usize, self.th as usize);
        let bh = self.band_height();
        let y0 = b.checked_mul(bh).filter(|&y| y < h).ok_or(Error::Corrupt)?;
        let n = bh.min(h - y0);
        if out.len() != n * stride {
            return Err(Error::Corrupt);
        }
        if self.raw() {
            let i = (y0 / th) as u64;
            let (Some(off), Some(len)) = (self.arr(self.offsets, i), self.arr(self.counts, i))
            else {
                return Err(Error::Corrupt);
            };
            let at = (y0 % th) * self.scan;
            let src = self
                .rd
                .get(off, len)
                .and_then(|s| s.get(at..at + n * self.scan))
                .ok_or(Error::Corrupt)?;
            for (s, d) in src
                .chunks_exact(self.scan)
                .zip(out.chunks_exact_mut(stride))
            {
                self.emit(s, w, d).ok_or(Error::Corrupt)?;
            }
            return Ok(());
        }
        let dbits = self.info.fmt.bpp() as usize;
        let across = w.div_ceil(tw);
        if buf.capacity() < self.scan * th {
            buf.try_reserve_exact(self.scan * th - buf.len())
                .map_err(|_| Error::TooBig)?;
        }
        let rows = if self.tiled { th } else { n };
        for tx in 0..across {
            let x0 = tx * tw;
            let data = self.chunk((b * across + tx) as u64, buf, self.scan * rows)?;
            for (src, d) in data
                .chunks_exact(self.scan)
                .take(n)
                .zip(out.chunks_exact_mut(stride))
            {
                let d = d.get_mut(x0 * dbits / 8..).ok_or(Error::Corrupt)?;
                self.emit(src, tw.min(w - x0), d).ok_or(Error::Corrupt)?;
            }
        }
        Ok(())
    }
}

/// PackBits into all of `out` (as libtiff: a run past the end is cut, short data is an error).
fn packbits(src: &[u8], out: &mut [u8]) -> Result<(), Error> {
    let (mut i, mut o) = (0, 0);
    while o < out.len() {
        let c = *src.get(i).ok_or(Error::Corrupt)? as i8;
        i += 1;
        if c >= 0 {
            let n = c as usize + 1;
            let s = src.get(i..i + n).ok_or(Error::Corrupt)?;
            let k = n.min(out.len() - o);
            out[o..o + k].copy_from_slice(&s[..k]);
            i += n;
            o += k;
        } else if c != -128 {
            let n = (1 - isize::from(c)) as usize;
            let v = *src.get(i).ok_or(Error::Corrupt)?;
            i += 1;
            let k = n.min(out.len() - o);
            out[o..o + k].fill(v);
            o += k;
        }
    }
    Ok(())
}

/// TIFF LZW (MSB-first, 9-12 bit codes, early change) into all of `out`; old-style
/// (LSB-first) data is Wine's.
fn lzw(src: &[u8], out: &mut [u8]) -> Result<(), Error> {
    const CLEAR: usize = 256;
    const EOI: usize = 257;
    if src.len() >= 2 && src[0] == 0 && src[1] & 1 != 0 {
        return Err(Error::Unsupported);
    }
    // every code's string is a substring of `out` already written: (start, length); roots are bytes
    let mut at = [0usize; 4096];
    let mut len = [1u16; 4096];
    let (mut acc, mut nacc, mut i) = (0u64, 0u32, 0usize);
    let mut nbits = 9u32;
    let mut free = 258usize;
    let mut prev: Option<(usize, usize)> = None;
    let mut o = 0usize;
    while o < out.len() {
        if nacc < nbits {
            if let Some(w) = src.get(i..i + 4) {
                acc = (acc << 32) | u64::from(u32::from_be_bytes([w[0], w[1], w[2], w[3]]));
                nacc += 32;
                i += 4;
            } else {
                while nacc < nbits {
                    acc = (acc << 8) | u64::from(*src.get(i).ok_or(Error::Corrupt)?);
                    nacc += 8;
                    i += 1;
                }
            }
        }
        nacc -= nbits;
        let c = ((acc >> nacc) & ((1 << nbits) - 1)) as usize;
        acc &= (1 << nacc) - 1;
        if c == CLEAR {
            nbits = 9;
            free = 258;
            prev = None;
            continue;
        }
        if c == EOI {
            break;
        }
        let Some((p, po)) = prev else {
            if c > 255 {
                return Err(Error::Corrupt);
            }
            out[o] = c as u8;
            prev = Some((c, o));
            o += 1;
            continue;
        };
        if c > free || (c == free && free >= 4096) {
            return Err(Error::Corrupt);
        }
        if free < 4096 {
            at[free] = po;
            len[free] = len[p] + 1;
            free += 1;
            if free >= (1 << nbits) - 1 && nbits < 12 {
                nbits += 1;
            }
        }
        let n = (len[c] as usize).min(out.len() - o);
        if c < 256 {
            out[o] = c as u8;
        } else {
            let s = at[c];
            if s + n <= o && n <= 16 && o + 16 <= out.len() {
                // 16 bytes at once: the bytes past `n` are rewritten by the codes that follow
                let mut t = [0u8; 16];
                t.copy_from_slice(&out[s..s + 16]);
                out[o..o + 16].copy_from_slice(&t);
            } else if s + n <= o {
                out.copy_within(s..s + n, o);
            } else {
                for j in 0..n {
                    out[o + j] = out[s + j];
                }
            }
        }
        prev = Some((c, o));
        o += n;
    }
    if o < out.len() {
        return Err(Error::Corrupt);
    }
    Ok(())
}
