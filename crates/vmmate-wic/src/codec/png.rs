// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/libpng.c
//   Copyright 2016 Dmitry Timoshkov
//   Copyright 2020 Esme Povirk
//! PNG: chunks parsed here (CRCs ignored, as Wine's PNG_CRC_QUIET_USE), zlib by zune-inflate,
//! unfiltering and Adam7 here. Native formats and transparency handling follow Wine's
//! libpng.c (png_decoder_initialize): 8-bit colour as BGR/BGRA, 16-bit as little-endian
//! 48bppRGB/64bppRGBA, gray+alpha and colour-keyed RGB (and colour-keyed 16-bit gray) expanded to
//! RGBA, colour-keyed gray of 1-8 bits as an indexed format with a computed palette.

use super::{Decoder, Error, Info, be32};
use crate::fmt::Fmt;

const GRAY: u8 = 0;
const RGB: u8 = 2;
const PAL: u8 = 3;
const GRAYA: u8 = 4;
const RGBA: u8 = 6;

/// How rows go from PNG's layout to WIC's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Out {
    /// same bits (indexed, gray 1-8)
    Copy,
    /// 16-bit samples, byte-swapped (gray16, rgb48, rgba64)
    Swap16,
    /// RGB8 -> BGR8
    Bgr,
    /// RGBA8 -> BGRA8
    Bgra,
    /// GA8 -> BGRA8
    GaBgra,
    /// GA16 -> RGBA16 LE
    Ga64,
    /// RGB8 + key -> BGRA8
    KeyBgra,
    /// RGB16 + key -> RGBA16 LE
    Key64,
    /// Gray16 + key -> RGBA16 LE
    GrayKey64,
}

pub struct Png<'a> {
    info: Info,
    depth: u8,
    ctype: u8,
    interlace: bool,
    out: Out,
    key: [u16; 3],
    idat: Vec<&'a [u8]>,
}

impl<'a> Png<'a> {
    pub fn new(b: &'a [u8]) -> Result<Self, Error> {
        Self::open(b, true)
    }

    /// `new` for a decoder initialised with WICDecodeMetadataCacheOnDemand, where Wine's decoder
    /// serves a file without an IEND chunk: such a file is ours too.
    pub fn new_on_demand(b: &'a [u8]) -> Result<Self, Error> {
        Self::open(b, false)
    }

    fn open(b: &'a [u8], need_iend: bool) -> Result<Self, Error> {
        if !b.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err(Error::Unsupported);
        }
        let mut at = 8;
        let (mut ihdr, mut plte, mut trns, mut phys, mut iccp) = (None, None, None, None, false);
        let mut idat = Vec::new();
        let (mut iend, mut plte_seen, mut data_done) = (false, false, false);
        while let Some(len) = be32(b, at) {
            let ty = b.get(at + 4..at + 8).ok_or(Error::Corrupt)?;
            // libpng's chunk header check (png_read_chunk_header): a length over 2^31 - 1 or a type
            // that is not four letters (the third upper case) is a broken stream, and Wine's decoder
            // refuses it (WINCODEC_ERR_UNKNOWNIMAGEFORMAT) when it reads that header
            if len > 0x7fff_ffff || !chunk_type_valid(ty) {
                return Err(Error::Corrupt);
            }
            let len = len as usize;
            // checked: on the 32-bit face a chunk length near 4 GiB would wrap
            let end = (at + 8).checked_add(len).ok_or(Error::Corrupt)?;
            let data = b.get(at + 8..end).ok_or(Error::Corrupt)?;
            // Wine's decoder drives libpng's sequential reader (png_read_info, png_read_image, never
            // png_read_end; libpng 1.6.40 in Wine 9, 1.6.44 in Wine 10, 1.6.51 in Wine 11, the same
            // rules here): the chunks before the first IDAT are handled, the image data is that IDAT
            // and the IDATs right after it, and nothing after them is read (the walk only goes on to
            // check headers and find IEND, see below)
            let (depth, ctype) = ihdr.map_or((0, 0), |h: &[u8]| (h[8], h[9]));
            match ty {
                b"IEND" => {
                    iend = true;
                    break;
                }
                // a zlib stream that does not end in the first run of IDATs is libpng's "Not enough
                // image data" (png_read_IDAT_data reads the next chunk header and finds no IDAT): the
                // inflate of the first run fails and Wine's decoder answers; IDATs after another
                // chunk are never read ("Too many IDATs found" is only png_read_end's)
                b"IDAT" if !data_done => {
                    // png_read_info: "Missing PLTE before IDAT"
                    if ctype == PAL && plte.is_none() {
                        return Err(Error::Corrupt);
                    }
                    // png_read_finish_IDAT reads the CRC of the last IDAT it read (png_crc_finish):
                    // a file that ends inside it fails Wine's read callback ("failed reading data"),
                    // so Wine's CreateDecoder refuses it (WINCODEC_ERR_UNKNOWNIMAGEFORMAT) even with
                    // WICDecodeMetadataCacheOnDemand (diff-fuzz wic seed 3 case 3410)
                    if b.len() < end + 4 {
                        return Err(Error::Corrupt);
                    }
                    idat.push(data);
                }
                _ if !idat.is_empty() => data_done = true,
                // png_handle_IHDR: a second IHDR is "out of place", a length other than 13 "invalid"
                b"IHDR" => {
                    if ihdr.is_some() || len != 13 {
                        return Err(Error::Corrupt);
                    }
                    ihdr = Some(data);
                }
                b"PLTE" => {
                    // png_handle_PLTE: up to libpng 1.6.46 (Wine 9's 1.6.40, Wine 10's 1.6.44) a
                    // second PLTE is an error whatever the colour type and gray ignores the first;
                    // from 1.6.47 (CrossOver 26.3's 1.6.51) a second or gray PLTE is a benign error
                    // unless the image is a palette one; ours hands a second PLTE to Wine's decoder
                    // either way (safe in both). An empty one fails png_set_PLTE ("Invalid
                    // palette"); a length that is not whole entries (or over 256 of them) fails a
                    // palette image and is ignored in RGB(A); a palette image keeps 2^depth entries
                    // at most
                    let n = len / 3;
                    let color = ctype & 2 != 0;
                    if plte_seen
                        || (color && len == 0)
                        || (ctype == PAL && (!len.is_multiple_of(3) || n > 256))
                    {
                        return Err(Error::Corrupt);
                    }
                    plte_seen = true;
                    // RGB with a colour key read before the PLTE: libpng drops the key's count but
                    // keeps it valid ("tRNS must be after"); Wine's decoder answers that file
                    if ctype == RGB && trns.is_some() {
                        return Err(Error::Corrupt);
                    }
                    if ctype == PAL {
                        // (a depth over 8 fails the IHDR check after the walk)
                        plte = Some(&data[..3 * n.min(1 << depth.min(8))]);
                    }
                }
                // png_handle_tRNS: the first valid one; a key of the wrong length, a palette's alphas
                // before its PLTE, empty or longer than it, and alphas of an alpha type are ignored
                b"tRNS" if trns.is_none() => {
                    let valid = match ctype {
                        GRAY => len == 2,
                        RGB => len == 6,
                        PAL => plte.is_some_and(|p: &[u8]| len != 0 && len <= p.len() / 3),
                        _ => false,
                    };
                    if valid {
                        trns = Some(data);
                    }
                }
                // png_handle_pHYs: the first one of 9 bytes; others are ignored
                b"pHYs" if phys.is_none() && len == 9 => phys = Some(data),
                b"iCCP" => iccp = true,
                // png_handle_unknown: a critical chunk (first letter upper case) libpng has no handler
                // for is "unhandled critical chunk" (Wine sets no keep rule and no callback)
                _ if ty[0].is_ascii_uppercase() => return Err(Error::Corrupt),
                _ => {}
            }
            if ihdr.is_none() {
                return Err(Error::Corrupt);
            }
            at = end + 4;
        }
        let h = ihdr.ok_or(Error::Corrupt)?;
        let (width, height) = (be32(h, 0).unwrap_or(0), be32(h, 4).unwrap_or(0));
        let (depth, ctype, interlace) = (h[8], h[9], h[12]);
        let depth_ok = match ctype {
            GRAY => matches!(depth, 1 | 2 | 4 | 8 | 16),
            PAL => matches!(depth, 1 | 2 | 4 | 8),
            RGB | GRAYA | RGBA => matches!(depth, 8 | 16),
            _ => false,
        };
        if !depth_ok || h[10] != 0 || h[11] != 0 || interlace > 1 || width == 0 || height == 0 {
            return Err(Error::Corrupt);
        }
        if idat.is_empty() {
            return Err(Error::Corrupt);
        }
        // png_check_IHDR: past libpng's default user limits (PNG_USER_WIDTH_MAX and _HEIGHT_MAX,
        // 1000000 in Wine 9.0 to 11.0; Wine's decoder sets none) the IHDR is an error
        if width > 1_000_000 || height > 1_000_000 {
            return Err(Error::TooBig);
        }
        // tRNS: palette alphas, or the colour key (16-bit values)
        let mut key = [0u16; 3];
        let keyed = match (ctype, trns) {
            (GRAY, Some(t)) if t.len() >= 2 => {
                key[0] = u16::from_be_bytes([t[0], t[1]]);
                true
            }
            (RGB, Some(t)) if t.len() >= 6 => {
                for (i, k) in key.iter_mut().enumerate() {
                    *k = u16::from_be_bytes([t[2 * i], t[2 * i + 1]]);
                }
                true
            }
            _ => false,
        };
        let (fmt, out) = match (ctype, depth) {
            (RGB, 8) if keyed => (Fmt::Bgra32, Out::KeyBgra),
            (RGB, 16) if keyed => (Fmt::Rgba64, Out::Key64),
            (GRAY, 16) if keyed => (Fmt::Rgba64, Out::GrayKey64),
            (GRAYA, 8) => (Fmt::Bgra32, Out::GaBgra),
            (GRAYA, _) => (Fmt::Rgba64, Out::Ga64),
            (RGBA, 8) => (Fmt::Bgra32, Out::Bgra),
            (RGBA, _) => (Fmt::Rgba64, Out::Swap16),
            (GRAY, d) if !keyed => (
                match d {
                    1 => Fmt::BlackWhite,
                    2 => Fmt::Gray2,
                    4 => Fmt::Gray4,
                    8 => Fmt::Gray8,
                    _ => Fmt::Gray16,
                },
                if d == 16 { Out::Swap16 } else { Out::Copy },
            ),
            (GRAY | PAL, d) => (
                match d {
                    1 => Fmt::Indexed1,
                    2 => Fmt::Indexed2,
                    4 => Fmt::Indexed4,
                    _ => Fmt::Indexed8,
                },
                Out::Copy,
            ),
            (RGB, 8) => (Fmt::Bgr24, Out::Bgr),
            (_, _) => (Fmt::Rgb48, Out::Swap16),
        };
        let palette = if ctype == PAL {
            let p = plte.ok_or(Error::Corrupt)?;
            let n = p.len() / 3;
            if n > 256 {
                return Err(Error::Corrupt);
            }
            let alphas = trns.unwrap_or(&[]);
            Some(
                (0..n)
                    .map(|i| {
                        let a = alphas.get(i).copied().unwrap_or(0xff) as u32;
                        a << 24
                            | (p[3 * i] as u32) << 16
                            | (p[3 * i + 1] as u32) << 8
                            | p[3 * i + 2] as u32
                    })
                    .collect(),
            )
        } else if ctype == GRAY && keyed && depth <= 8 {
            let n = 1u32 << depth;
            Some(
                (0..n)
                    .map(|i| {
                        let a: u32 = if i == key[0] as u32 { 0 } else { 0xff };
                        let v = i * 255 / (n - 1);
                        a << 24 | v << 16 | v << 8 | v
                    })
                    .collect(),
            )
        } else {
            None
        };
        let dpi = match phys {
            Some(p) if p.len() >= 9 && p[8] == 1 => (
                be32(p, 0).unwrap_or(0) as f64 * 0.0254,
                be32(p, 4).unwrap_or(0) as f64 * 0.0254,
            ),
            _ => (96.0, 96.0),
        };
        let info = Info {
            width,
            height,
            fmt,
            dpi,
            palette,
            color_contexts: u32::from(iccp),
        };
        info.layout()?;
        let png = Png {
            info,
            depth,
            ctype,
            interlace: interlace == 1,
            out,
            key,
            idat,
        };
        // Deflate expands at most 1032:1: IDAT data too short to hold the image's rows can only
        // fail (after allocating the frame), so it fails here, before anything is allocated.
        let packed: usize = png.idat.iter().map(|d| d.len()).sum();
        if packed.saturating_mul(1032).saturating_add(64) < png.filtered_len() {
            return Err(Error::Corrupt);
        }
        // no IEND header: Wine's frame walks the chunk headers to IEND for metadata, and with
        // WICDecodeMetadataCacheOnLoad its GetFrame fails (E_FAIL) at the end of the file, so Wine's
        // decoder serves the file (wic-rust.md §5 item 3). With WICDecodeMetadataCacheOnDemand
        // (`new_on_demand`) Wine's GetFrame succeeds and only its metadata readers meet the end;
        // ours decodes the pixels and the Wine decoder that answers metadata is made on demand too
        // (com/decoder.rs wine_decoder), so it fails where Wine's does.
        if need_iend && !iend {
            return Err(Error::Corrupt);
        }
        Ok(png)
    }

    /// Bytes of filtered rows (filter byte + row) the image's IDAT data inflates to.
    fn filtered_len(&self) -> usize {
        let (w, h) = (self.info.width as usize, self.info.height as usize);
        if !self.interlace {
            return (self.png_row(w) + 1) * h;
        }
        ADAM7
            .iter()
            .map(|&(x0, y0, dx, dy)| {
                let (pw, ph) = (
                    w.saturating_sub(x0).div_ceil(dx),
                    h.saturating_sub(y0).div_ceil(dy),
                );
                if pw == 0 || ph == 0 {
                    0
                } else {
                    (self.png_row(pw) + 1) * ph
                }
            })
            .sum()
    }

    fn channels(&self) -> usize {
        match self.ctype {
            RGB => 3,
            GRAYA => 2,
            RGBA => 4,
            _ => 1,
        }
    }

    /// bytes per row of `w` pixels in PNG's layout
    fn png_row(&self, w: usize) -> usize {
        (w * self.channels() * self.depth as usize).div_ceil(8)
    }

    /// PNG's filter unit (bytes per complete pixel, at least 1)
    fn fbpp(&self) -> usize {
        (self.channels() * self.depth as usize / 8).max(1)
    }

    /// The inflated, filtered data (exactly what the image needs; more is ignored, less is corrupt).
    fn inflate(&self, need: usize) -> Result<Vec<u8>, Error> {
        let mut z: Vec<u8> = Vec::new();
        let data: &[u8] = if self.idat.len() == 1 {
            self.idat[0]
        } else {
            let total = self
                .idat
                .iter()
                .try_fold(0usize, |a, c| a.checked_add(c.len()))
                .ok_or(Error::TooBig)?;
            z.try_reserve_exact(total).map_err(|_| Error::TooBig)?;
            for c in &self.idat {
                z.extend_from_slice(c);
            }
            &z
        };
        // zune-inflate allocates its output (size_hint, zero-filled) and grows it by Vec::resize,
        // both infallible. The hint covers the limit plus the largest step past it (a stored block
        // of 64 KiB, a match, its fast-copy slack), so valid data never grows the buffer; data
        // past the limit is an error right after. 32-bit processes first check that the buffer
        // and one doubling fit (else Wine's decoder decides).
        let limit = need.saturating_add(1 << 16);
        let hint = limit.saturating_add(1 << 17);
        if !super::room_for(hint.saturating_mul(3)) {
            return Err(Error::TooBig);
        }
        // the zlib stream's Adler-32 checked, as libpng's zlib does: a damaged IDAT fails here and
        // goes to Wine's decoder (wic-rust.md §5 item 3), which refuses it in CreateDecoder
        // (WINCODEC_ERR_UNKNOWNIMAGEFORMAT); unchecked, zune-inflate decoded the damage into pixels
        let opts = zune_inflate::DeflateOptions::default()
            .set_confirm_checksum(true)
            .set_limit(limit)
            .set_size_hint(hint);
        let raw = zune_inflate::DeflateDecoder::new_with_options(data, opts)
            .decode_zlib()
            .map_err(|_| Error::Corrupt)?;
        if raw.len() < need {
            return Err(Error::Corrupt);
        }
        Ok(raw)
    }

    /// Convert one row in PNG's layout (unfiltered) to WIC's.
    fn emit(&self, src: &[u8], dst: &mut [u8], w: usize) {
        let k8 = [
            (self.key[0] & 0xff) as u8,
            (self.key[1] & 0xff) as u8,
            (self.key[2] & 0xff) as u8,
        ];
        match self.out {
            Out::Copy => dst.copy_from_slice(&src[..dst.len()]),
            Out::Swap16 => {
                for (d, s) in dst
                    .as_chunks_mut::<2>()
                    .0
                    .iter_mut()
                    .zip(src.as_chunks::<2>().0.iter())
                {
                    d[0] = s[1];
                    d[1] = s[0];
                }
            }
            Out::Bgr => crate::convert::swap_rb24(src, dst, w),
            Out::Bgra => crate::convert::swap_rb32(src, dst, w),
            Out::GaBgra => {
                for (d, s) in dst
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(src.as_chunks::<2>().0.iter())
                    .take(w)
                {
                    d.copy_from_slice(&[s[0], s[0], s[0], s[1]]);
                }
            }
            Out::Ga64 => {
                for (d, s) in dst
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(src.as_chunks::<4>().0.iter())
                    .take(w)
                {
                    let (g, a) = ([s[1], s[0]], [s[3], s[2]]);
                    d[0..2].copy_from_slice(&g);
                    d[2..4].copy_from_slice(&g);
                    d[4..6].copy_from_slice(&g);
                    d[6..8].copy_from_slice(&a);
                }
            }
            Out::KeyBgra => {
                for (d, s) in dst
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(src.as_chunks::<3>().0.iter())
                    .take(w)
                {
                    let a = if s[0] == k8[0] && s[1] == k8[1] && s[2] == k8[2] {
                        0
                    } else {
                        0xff
                    };
                    d.copy_from_slice(&[s[2], s[1], s[0], a]);
                }
            }
            Out::Key64 => {
                for (d, s) in dst
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(src.as_chunks::<6>().0.iter())
                    .take(w)
                {
                    let v = [
                        u16::from_be_bytes([s[0], s[1]]),
                        u16::from_be_bytes([s[2], s[3]]),
                        u16::from_be_bytes([s[4], s[5]]),
                    ];
                    let a: u16 = if v == self.key { 0 } else { 0xffff };
                    for (i, x) in [v[0], v[1], v[2], a].into_iter().enumerate() {
                        d[2 * i..2 * i + 2].copy_from_slice(&x.to_le_bytes());
                    }
                }
            }
            Out::GrayKey64 => {
                for (d, s) in dst
                    .as_chunks_mut::<8>()
                    .0
                    .iter_mut()
                    .zip(src.as_chunks::<2>().0.iter())
                    .take(w)
                {
                    let g = u16::from_be_bytes([s[0], s[1]]);
                    let a: u16 = if g == self.key[0] { 0 } else { 0xffff };
                    for (i, x) in [g, g, g, a].into_iter().enumerate() {
                        d[2 * i..2 * i + 2].copy_from_slice(&x.to_le_bytes());
                    }
                }
            }
        }
    }
}

/// PNG's chunk type rule as libpng checks it (PNG_CHUNK_NAME_VALID): ASCII letters, the third
/// (reserved) one upper case. The reserved-bit rule depends on the libpng version: 1.6.51
/// (Wine 11.0's libs/png, the one CrossOver 26.3's sources bundle) has it; 1.6.40 (Wine 9.0) and
/// 1.6.44 (Wine 10.0) check letters only and accept a type like "phys". Ours follows the stricter
/// rule, so on an older libpng such files still go to Wine's decoder and get Wine's answer.
fn chunk_type_valid(t: &[u8]) -> bool {
    t.iter().enumerate().all(|(i, &c)| {
        if i == 2 {
            c.is_ascii_uppercase()
        } else {
            c.is_ascii_alphabetic()
        }
    })
}

/// Where libpng stops reading a PNG (after the last IDAT chunk of the first run of IDATs, the
/// image data): the stream position Wine's PNG decoder leaves behind (it never reads to IEND;
/// callers and tests look at it).
#[must_use]
pub fn data_end(b: &[u8]) -> Option<usize> {
    let mut at = 8;
    let mut end = None;
    while let Some(len) = be32(b, at) {
        let next = at.checked_add(12)?.checked_add(len as usize)?;
        match b.get(at + 4..at + 8)? {
            b"IDAT" => end = Some(next.min(b.len())),
            _ if end.is_some() => break,
            b"IEND" => break,
            _ => {}
        }
        at = next;
    }
    end
}

/// Undo one row's filter in place (`prev`: the previous unfiltered row, or zeros). Sub, Average
/// and Paeth carry a dependency from one pixel to the next: they run a pixel (`N` bytes, fixed
/// at compile time) at a time with the left and upper-left pixels in registers, which lets LLVM
/// keep the per-byte work in vector lanes (libpng's NEON filters do the same by hand).
fn unfilter(ft: u8, row: &mut [u8], prev: &[u8], bpp: usize) -> Result<(), Error> {
    match ft {
        0 => Ok(()),
        2 => {
            for (r, p) in row.iter_mut().zip(prev) {
                *r = r.wrapping_add(*p);
            }
            Ok(())
        }
        1 | 3 | 4 => {
            match bpp {
                1 => unfilter_n::<1>(ft, row, prev),
                2 => unfilter_n::<2>(ft, row, prev),
                3 => unfilter_n::<3>(ft, row, prev),
                4 => unfilter_n::<4>(ft, row, prev),
                6 => unfilter_n::<6>(ft, row, prev),
                _ => unfilter_n::<8>(ft, row, prev),
            }
            Ok(())
        }
        _ => Err(Error::Corrupt),
    }
}

#[inline(always)]
fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let (a16, b16, c16) = (i16::from(a), i16::from(b), i16::from(c));
    let pa = (b16 - c16).abs();
    let pb = (a16 - c16).abs();
    let pc = (a16 + b16 - 2 * c16).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

/// Sub (1), Average (3), Paeth (4) for pixels of `N` bytes (rows whose length is a multiple of
/// `N`: every PNG row with at least 8 bits per pixel; 1/2/4-bit rows use N = 1).
fn unfilter_n<const N: usize>(ft: u8, row: &mut [u8], prev: &[u8]) {
    let (rows, _) = row.as_chunks_mut::<N>();
    let (ups, _) = prev.as_chunks::<N>();
    let mut a = [0u8; N];
    let mut c = [0u8; N];
    match ft {
        1 => {
            for r in rows {
                for k in 0..N {
                    r[k] = r[k].wrapping_add(a[k]);
                }
                a = *r;
            }
        }
        3 => {
            for (r, b) in rows.iter_mut().zip(ups) {
                for k in 0..N {
                    r[k] = r[k].wrapping_add(((u16::from(a[k]) + u16::from(b[k])) >> 1) as u8);
                }
                a = *r;
            }
        }
        _ => {
            for (r, b) in rows.iter_mut().zip(ups) {
                for k in 0..N {
                    r[k] = r[k].wrapping_add(paeth(a[k], b[k], c[k]));
                }
                a = *r;
                c = *b;
            }
        }
    }
}

const ADAM7: [(usize, usize, usize, usize); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

impl Decoder for Png<'_> {
    fn info(&self) -> &Info {
        &self.info
    }

    fn decode_into(&self, out: &mut [u8]) -> Result<(), Error> {
        let (w, h) = (self.info.width as usize, self.info.height as usize);
        let (stride, size) = self.info.layout()?;
        if out.len() < size {
            return Err(Error::Corrupt);
        }
        let rb = self.png_row(w);
        let bpp = self.fbpp();
        let raw = self.inflate(self.filtered_len())?;
        if !self.interlace {
            let mut prev = vec![0u8; rb];
            let mut cur = vec![0u8; rb];
            for y in 0..h {
                let line = &raw[y * (rb + 1)..(y + 1) * (rb + 1)];
                cur.copy_from_slice(&line[1..]);
                unfilter(line[0], &mut cur, &prev, bpp)?;
                self.emit(&cur, &mut out[y * stride..y * stride + stride], w);
                std::mem::swap(&mut prev, &mut cur);
            }
            return Ok(());
        }
        // Adam7: unfilter each pass, scatter its pixels into a full image in PNG's layout
        let mut full = Vec::new();
        full.try_reserve_exact(rb * h).map_err(|_| Error::TooBig)?;
        full.resize(rb * h, 0);
        let bits = self.channels() * self.depth as usize;
        let mut at = 0;
        for &(x0, y0, dx, dy) in &ADAM7 {
            let (pw, ph) = (
                w.saturating_sub(x0).div_ceil(dx),
                h.saturating_sub(y0).div_ceil(dy),
            );
            if pw == 0 || ph == 0 {
                continue;
            }
            let prb = self.png_row(pw);
            let mut prev = vec![0u8; prb];
            let mut cur = vec![0u8; prb];
            for py in 0..ph {
                let line = &raw[at..at + prb + 1];
                at += prb + 1;
                cur.copy_from_slice(&line[1..]);
                unfilter(line[0], &mut cur, &prev, bpp)?;
                let row = &mut full[(y0 + py * dy) * rb..(y0 + py * dy + 1) * rb];
                for px in 0..pw {
                    let x = x0 + px * dx;
                    if bits >= 8 {
                        let n = bits / 8;
                        row[x * n..x * n + n].copy_from_slice(&cur[px * n..px * n + n]);
                    } else {
                        let (sb, db) = (px * bits, x * bits);
                        let v = (cur[sb / 8] >> (8 - bits - sb % 8)) & ((1u8 << bits) - 1);
                        let shift = 8 - bits - db % 8;
                        row[db / 8] =
                            (row[db / 8] & !(((1u8 << bits) - 1) << shift)) | (v << shift);
                    }
                }
                std::mem::swap(&mut prev, &mut cur);
            }
        }
        for y in 0..h {
            self.emit(
                &full[y * rb..(y + 1) * rb],
                &mut out[y * stride..y * stride + stride],
                w,
            );
        }
        Ok(())
    }
}
