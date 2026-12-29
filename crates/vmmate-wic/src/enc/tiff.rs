// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/libtiff.c
//   Copyright 2010 Vincent Povirk for CodeWeavers
//   Copyright 2016 Dmitry Timoshkov
//! TIFF encoder (multi-frame, little-endian) with the tags Wine's libtiff.c sets: Photometric,
//! PlanarConfig 1, BitsPerSample, SamplesPerPixel, ExtraSamples for alpha, width and height,
//! resolution in inches when given, ColorMap for indexed formats with a palette; BGR(A) is
//! stored as RGB(A). Wine ignores TiffCompressionMethod and writes uncompressed (one strip per
//! frame, libtiff's default); this encoder honours it: LZW (with horizontal differencing for
//! LZWHDifferencing), PackBits, Deflate. CCITT G3/G4: `Unsupported`.

use super::deflate::zlib_into;
use super::{Error, Image, buf, room};
use crate::fmt::Fmt;

/// The pixel formats Wine's TIFF encoder writes, in its order (the first is its fallback;
/// 64bppPRGBA has no `Fmt`).
pub const FORMATS: &[Fmt] = &[
    Fmt::Bgr24,
    Fmt::Rgb24,
    Fmt::BlackWhite,
    Fmt::Gray4,
    Fmt::Gray8,
    Fmt::Bgra32,
    Fmt::Pbgra32,
    Fmt::Rgb48,
    Fmt::Rgba64,
    Fmt::Indexed1,
    Fmt::Indexed4,
    Fmt::Indexed8,
];

/// One frame's options (property bag: TiffCompressionMethod, CompressionQuality).
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// WICTiffCompressionOption: 0 don't care, 1 none, 2 CCITT3, 3 CCITT4, 4 LZW, 5 RLE
    /// (PackBits), 6 ZIP, 7 LZW with horizontal differencing
    pub compression: u32,
    /// 0.0-1.0: the Deflate level for ZIP (0: zlib's default, 6)
    pub quality: f32,
}

/// Rows per compressed strip aim at this many bytes.
const STRIP_BYTES: usize = 64 << 10;

/// Frames this large compress their strips (independent of one another) on several threads.
const PARALLEL_BYTES: usize = 1 << 20;

/// A run of strips compressed: their bytes and each one's size.
type Part = Result<(Vec<u8>, Vec<u32>), Error>;

struct Layout {
    photometric: u16,
    bps: u16,
    samples: u16,
    extra: Option<u16>,
    swap: bool,
}

fn layout(f: Fmt) -> Layout {
    let (photometric, bps, samples, extra, swap) = match f {
        Fmt::Bgr24 => (2, 8, 3, None, true),
        Fmt::Rgb24 => (2, 8, 3, None, false),
        Fmt::BlackWhite => (1, 1, 1, None, false),
        Fmt::Gray4 => (1, 4, 1, None, false),
        Fmt::Gray8 => (1, 8, 1, None, false),
        Fmt::Bgra32 => (2, 8, 4, Some(2), true),
        Fmt::Pbgra32 => (2, 8, 4, Some(1), true),
        Fmt::Rgb48 => (2, 16, 3, None, false),
        Fmt::Rgba64 => (2, 16, 4, Some(2), false),
        Fmt::Indexed1 => (3, 1, 1, None, false),
        Fmt::Indexed4 => (3, 4, 1, None, false),
        _ => (3, 8, 1, None, false),
    };
    Layout {
        photometric,
        bps,
        samples,
        extra,
        swap,
    }
}

/// Encodes `frames` (each a format of `FORMATS`) as one TIFF file, one IFD per frame.
pub fn encode(frames: &[(Image, Options)]) -> Result<Vec<u8>, Error> {
    if frames.is_empty() {
        return Err(Error::Corrupt);
    }
    let mut rbs = Vec::new();
    rbs.try_reserve_exact(frames.len())
        .map_err(|_| Error::TooBig)?;
    for (img, o) in frames {
        rbs.push(img.check(FORMATS)?);
        if !matches!(o.compression, 0 | 1 | 4..=7) {
            return Err(Error::Unsupported);
        }
    }
    let mut out = buf(8 + frames
        .iter()
        .zip(&rbs)
        .map(|((i, o), &rb)| {
            let raw = rb.saturating_mul(i.height as usize);
            if matches!(o.compression, 0 | 1) {
                raw.saturating_add(512)
            } else {
                raw / 2
            }
        })
        .fold(0usize, usize::saturating_add)
        .min(1 << 26))?;
    out.extend_from_slice(&HEADER);
    let mut link = 4usize;
    for ((img, o), &rb) in frames.iter().zip(&rbs) {
        let p = piece(img, o, out.len())?;
        if let Some(s) = out.get_mut(link..link + 4) {
            s.copy_from_slice(&(p.ifd as u32).to_le_bytes());
        }
        room(&mut out, p.bytes.len())?;
        out.extend_from_slice(&p.bytes);
        if p.rows_follow {
            let at = out.len();
            room(&mut out, rb.saturating_mul(img.height as usize))?;
            for y in 0..img.height {
                out.extend_from_slice(img.row(y, rb));
            }
            to_file_order(img.fmt, &mut out[at..]);
        }
        link = p.link;
    }
    Ok(out)
}

/// The file header (little-endian; its first IFD's offset, at 4, patched once known).
pub const HEADER: [u8; 8] = *b"II*\0\0\0\0\0";

/// One frame of a TIFF file, to be written at file offset `base` (after the header and every
/// earlier frame). The previous IFD's next pointer (the header's, for the first) gets `ifd`.
pub struct Piece {
    /// the bytes at `base`: an uncompressed frame's IFD, which its rows follow (top-down,
    /// packed, in file order: `to_file_order`); otherwise the frame's strips and IFD
    pub bytes: Vec<u8>,
    pub rows_follow: bool,
    /// file offsets of this frame's IFD and of its next-IFD pointer, and the frame's end
    pub ifd: usize,
    pub link: usize,
    pub end: usize,
}

/// Lays out one frame at file offset `base`.
pub fn piece(img: &Image, o: &Options, base: usize) -> Result<Piece, Error> {
    let rb = img.check(FORMATS)?;
    if !matches!(o.compression, 0 | 1 | 4..=7) {
        return Err(Error::Unsupported);
    }
    let raw = matches!(o.compression, 0 | 1);
    let (bytes, ifd_at, end) = if raw {
        let size = rb.checked_mul(img.height as usize).ok_or(Error::TooBig)?;
        let size32 = u32::try_from(size).map_err(|_| Error::TooBig)?;
        let l = layout(img.fmt);
        let strips = |at: u32| Strips {
            compression: 1,
            predictor: false,
            rows: img.height,
            offsets: vec_of(1, |_| at),
            counts: vec_of(1, |_| size32),
        };
        let mut dry = buf(512)?;
        ifd(&mut dry, base, img, &l, strips(0))?;
        let at = base.checked_add(dry.len()).ok_or(Error::TooBig)?;
        let mut bytes = buf(dry.len())?;
        let at32 = u32::try_from(at).map_err(|_| Error::TooBig)?;
        let ifd_at = ifd(&mut bytes, base, img, &l, strips(at32))?;
        (bytes, ifd_at, at.checked_add(size).ok_or(Error::TooBig)?)
    } else {
        let mut bytes = buf((rb.saturating_mul(img.height as usize) / 2).min(1 << 26))?;
        let ifd_at = frame(&mut bytes, base, img, o, rb)?;
        let end = base.checked_add(bytes.len()).ok_or(Error::TooBig)?;
        (bytes, ifd_at, end)
    };
    if end > u32::MAX as usize {
        return Err(Error::TooBig);
    }
    let local = ifd_at - base;
    let n = usize::from(u16::from_le_bytes([bytes[local], bytes[local + 1]]));
    Ok(Piece {
        bytes,
        rows_follow: raw,
        ifd: ifd_at,
        link: ifd_at + 2 + 12 * n,
        end,
    })
}

/// Rows of `fmt` in the sample order TIFF stores them (BGR(A) as RGB(A)), in place.
pub fn to_file_order(fmt: Fmt, rows: &mut [u8]) {
    let l = layout(fmt);
    if l.swap {
        for p in rows.chunks_exact_mut(usize::from(l.samples)) {
            p.swap(0, 2);
        }
    }
}

/// Appends one compressed frame's strips and IFD to `out`, which starts at file offset `base`;
/// returns the IFD's offset.
fn frame(
    out: &mut Vec<u8>,
    base: usize,
    img: &Image,
    o: &Options,
    rb: usize,
) -> Result<usize, Error> {
    let l = layout(img.fmt);
    let compression: u16 = match o.compression {
        4 | 7 => 5,
        5 => 32773,
        6 => 8,
        _ => 1,
    };
    let predictor = o.compression == 7 && l.bps >= 8;
    let rows = ((STRIP_BYTES / rb).max(1) as u32).min(img.height);
    let nstrips = img.height.div_ceil(rows) as usize;
    let mut offsets = Vec::new();
    let mut counts = Vec::new();
    offsets
        .try_reserve_exact(nstrips)
        .map_err(|_| Error::TooBig)?;
    counts
        .try_reserve_exact(nstrips)
        .map_err(|_| Error::TooBig)?;
    let level = if o.quality > 0.0 && o.quality.is_finite() {
        (o.quality.min(1.0) * 9.0).round().max(1.0) as u8
    } else {
        6
    };
    let work = |range: core::ops::Range<u32>| -> Part {
        let mut strip = buf(rb.checked_mul(rows as usize).ok_or(Error::TooBig)?)?;
        let mut lzw = if compression == 5 {
            Some(Lzw::new()?)
        } else {
            None
        };
        let mut data = Vec::new();
        let mut sizes = Vec::new();
        sizes
            .try_reserve_exact(range.len())
            .map_err(|_| Error::TooBig)?;
        for s in range {
            strip.clear();
            let y0 = s * rows;
            for y in y0..(y0 + rows).min(img.height) {
                let at = strip.len();
                strip.extend_from_slice(img.row(y, rb));
                let row = &mut strip[at..];
                if l.swap {
                    for p in row.chunks_exact_mut(l.samples as usize) {
                        p.swap(0, 2);
                    }
                }
                if predictor {
                    difference(row, l.samples as usize, l.bps);
                }
            }
            let start = data.len();
            match compression {
                5 => {
                    if let Some(z) = lzw.as_mut() {
                        z.encode(&strip, &mut data)?;
                    }
                }
                8 => zlib_into(&mut data, &strip, level)?,
                _ => {
                    for row in strip.chunks(rb) {
                        packbits(row, &mut data)?;
                    }
                }
            }
            sizes.push((data.len() - start) as u32);
        }
        Ok((data, sizes))
    };
    let threads = if rb.saturating_mul(img.height as usize) < PARALLEL_BYTES {
        1
    } else {
        super::threads().min(nstrips)
    };
    let per = nstrips.div_ceil(threads.max(1)) as u32;
    let ranges: Vec<core::ops::Range<u32>> = (0..threads as u32)
        .map(|i| i * per..((i + 1) * per).min(nstrips as u32))
        .filter(|r| !r.is_empty())
        .collect();
    let parts: Vec<Part> = std::thread::scope(|sc| {
        let spawned: Vec<_> = ranges
            .iter()
            .skip(1)
            .map(|r| {
                let r = r.clone();
                std::thread::Builder::new()
                    .spawn_scoped(sc, || work(r))
                    .map_err(|_| ())
            })
            .collect();
        let first = ranges
            .first()
            .cloned()
            .map_or_else(|| Ok((Vec::new(), Vec::new())), work);
        core::iter::once(first)
            .chain(
                spawned
                    .into_iter()
                    .zip(ranges.iter().skip(1))
                    .map(|(h, r)| match h {
                        Ok(h) => h.join().unwrap_or(Err(Error::TooBig)),
                        Err(()) => work(r.clone()),
                    }),
            )
            .collect()
    });
    for part in parts {
        let (data, sizes) = part?;
        room(out, data.len())?;
        let mut at = base.checked_add(out.len()).ok_or(Error::TooBig)?;
        out.extend_from_slice(&data);
        for n in sizes {
            offsets.push(u32::try_from(at).map_err(|_| Error::TooBig)?);
            counts.push(n);
            at = at.checked_add(n as usize).ok_or(Error::TooBig)?;
        }
    }
    ifd(
        out,
        base,
        img,
        &l,
        Strips {
            compression,
            predictor,
            rows,
            offsets,
            counts,
        },
    )
}

/// One frame's strip layout, as its IFD records it.
struct Strips {
    compression: u16,
    predictor: bool,
    rows: u32,
    offsets: Vec<u32>,
    counts: Vec<u32>,
}

/// Appends one frame's IFD (and the values it points to) to `out`, which starts at file offset
/// `base`; returns the IFD's file offset.
fn ifd(out: &mut Vec<u8>, base: usize, img: &Image, l: &Layout, s: Strips) -> Result<usize, Error> {
    let Strips {
        compression,
        predictor,
        rows,
        offsets,
        counts,
    } = s;
    let nstrips = offsets.len();
    let res =
        if img.dpi.0 > 0.0 && img.dpi.1 > 0.0 && img.dpi.0.is_finite() && img.dpi.1.is_finite() {
            Some((rational(img.dpi.0 as f32), rational(img.dpi.1 as f32)))
        } else {
            None
        };
    let cmap = match (l.photometric, img.palette) {
        (3, Some(p)) if !p.is_empty() => Some(p),
        _ => None,
    };
    let mut tags: Vec<(u16, u16, u32, Value)> = Vec::new();
    tags.try_reserve_exact(16).map_err(|_| Error::TooBig)?;
    tags.push((256, 4, 1, Value::One(img.width)));
    tags.push((257, 4, 1, Value::One(img.height)));
    tags.push((
        258,
        3,
        u32::from(l.samples),
        Value::Shorts(vec_of(l.samples as usize, |_| l.bps)),
    ));
    tags.push((259, 3, 1, Value::One(u32::from(compression))));
    tags.push((262, 3, 1, Value::One(u32::from(l.photometric))));
    tags.push((273, 4, nstrips as u32, Value::Longs(offsets)));
    tags.push((277, 3, 1, Value::One(u32::from(l.samples))));
    tags.push((278, 4, 1, Value::One(rows)));
    tags.push((279, 4, nstrips as u32, Value::Longs(counts)));
    if let Some((x, y)) = res {
        tags.push((282, 5, 1, Value::Longs(vec_of(2, |i| [x.0, x.1][i]))));
        tags.push((283, 5, 1, Value::Longs(vec_of(2, |i| [y.0, y.1][i]))));
    }
    tags.push((284, 3, 1, Value::One(1)));
    if res.is_some() {
        tags.push((296, 3, 1, Value::One(2)));
    }
    if predictor {
        tags.push((317, 3, 1, Value::One(2)));
    }
    if let Some(p) = cmap {
        let n = 1usize << l.bps;
        let entry =
            |i: usize, shift: u32| p.get(i).map_or(0, |&c| ((c >> shift) & 0xff) as u16) << 8;
        let v = vec_of(3 * n, |k| entry(k % n, 16 - 8 * (k / n) as u32));
        tags.push((320, 3, 3 * n as u32, Value::Shorts(v)));
    }
    if let Some(e) = l.extra {
        tags.push((338, 3, 1, Value::One(u32::from(e))));
    }

    if (base + out.len()) % 2 == 1 {
        room(out, 1)?;
        out.push(0);
    }
    let ifd = base + out.len();
    let mut extra_at = ifd + 2 + 12 * tags.len() + 4;
    let extra_len: usize = tags
        .iter()
        .map(|t| t.3.bytes())
        .filter(|&b| b > 4)
        .map(|b| b + b % 2)
        .sum();
    room(out, extra_at - ifd + extra_len)?;
    out.extend_from_slice(&(tags.len() as u16).to_le_bytes());
    for (tag, kind, count, v) in &tags {
        out.extend_from_slice(&tag.to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(&count.to_le_bytes());
        let b = v.bytes();
        if b > 4 {
            out.extend_from_slice(&(extra_at as u32).to_le_bytes());
            extra_at += b + b % 2;
        } else {
            let mut f = [0u8; 4];
            v.write(&mut f, *kind);
            out.extend_from_slice(&f);
        }
    }
    out.extend_from_slice(&[0; 4]);
    for (_, kind, _, v) in &tags {
        let b = v.bytes();
        if b > 4 {
            let at = out.len();
            out.resize(at + b + b % 2, 0);
            v.write(&mut out[at..at + b], *kind);
        }
    }
    if base + out.len() > u32::MAX as usize {
        return Err(Error::TooBig);
    }
    Ok(ifd)
}

enum Value {
    One(u32),
    Shorts(Vec<u16>),
    Longs(Vec<u32>),
}

impl Value {
    fn bytes(&self) -> usize {
        match self {
            Value::One(_) => 4,
            Value::Shorts(v) => 2 * v.len(),
            Value::Longs(v) => 4 * v.len(),
        }
    }

    fn write(&self, dst: &mut [u8], kind: u16) {
        match self {
            Value::One(x) if kind == 3 => dst[..2].copy_from_slice(&(*x as u16).to_le_bytes()),
            Value::One(x) => dst[..4].copy_from_slice(&x.to_le_bytes()),
            Value::Shorts(v) => {
                for (d, x) in dst.as_chunks_mut::<2>().0.iter_mut().zip(v) {
                    d.copy_from_slice(&x.to_le_bytes());
                }
            }
            Value::Longs(v) => {
                for (d, x) in dst.as_chunks_mut::<4>().0.iter_mut().zip(v) {
                    d.copy_from_slice(&x.to_le_bytes());
                }
            }
        }
    }
}

fn vec_of<T>(n: usize, f: impl Fn(usize) -> T) -> Vec<T> {
    (0..n).map(f).collect()
}

/// libtiff's float to RATIONAL.
fn rational(v: f32) -> (u32, u32) {
    if v == v.trunc() && f64::from(v) <= f64::from(u32::MAX) {
        (v as u32, 1)
    } else if v < 1.0 {
        ((v * 4_294_967_295.0) as u32, u32::MAX)
    } else {
        (u32::MAX, (4_294_967_295.0 / v) as u32)
    }
}

/// TIFF Predictor 2 on one row of 8- or 16-bit samples (16-bit little-endian).
fn difference(row: &mut [u8], spp: usize, bps: u16) {
    if bps == 16 {
        let n = row.len() / 2;
        for i in (spp..n).rev() {
            let a = u16::from_le_bytes([row[2 * i], row[2 * i + 1]]);
            let b = u16::from_le_bytes([row[2 * (i - spp)], row[2 * (i - spp) + 1]]);
            row[2 * i..2 * i + 2].copy_from_slice(&a.wrapping_sub(b).to_le_bytes());
        }
    } else {
        for i in (spp..row.len()).rev() {
            row[i] = row[i].wrapping_sub(row[i - spp]);
        }
    }
}

fn packbits(row: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
    room(out, row.len() + row.len().div_ceil(128) + 1)?;
    let n = row.len();
    let mut i = 0;
    while i < n {
        let mut r = 1;
        while i + r < n && r < 128 && row[i + r] == row[i] {
            r += 1;
        }
        if r >= 2 {
            out.push((1 - r as i32) as u8);
            out.push(row[i]);
            i += r;
            continue;
        }
        let start = i;
        i += 1;
        while i < n && i - start < 128 {
            if i + 2 < n && row[i] == row[i + 1] && row[i] == row[i + 2] {
                break;
            }
            if i + 1 == n - 1 && row[i] == row[i + 1] {
                break;
            }
            i += 1;
        }
        out.push((i - start - 1) as u8);
        out.extend_from_slice(&row[start..i]);
    }
    Ok(())
}

const CLEAR: u32 = 256;
const EOI: u32 = 257;
const FIRST: u32 = 258;
const CODE_MAX: u32 = 4095;

/// TIFF LZW (MSB-first, early change) with libtiff's code-width and table-reset rules. The
/// dictionary is an open-addressed hash small enough for L1: each entry holds
/// `(prefix << 8 | byte) << 12 | code`, `EMPTY` when free; a reset clears only the entries set
/// since the last one.
struct Lzw {
    table: Vec<u32>,
    used: Vec<u16>,
}

const HBITS: u32 = 13;
const EMPTY: u32 = u32::MAX;

impl Lzw {
    fn new() -> Result<Self, Error> {
        let mut table = Vec::new();
        table
            .try_reserve_exact(1 << HBITS)
            .map_err(|_| Error::TooBig)?;
        table.resize(1 << HBITS, EMPTY);
        let mut used = Vec::new();
        used.try_reserve_exact(4096).map_err(|_| Error::TooBig)?;
        Ok(Lzw { table, used })
    }

    fn reset(&mut self) {
        for &i in &self.used {
            if let Some(e) = self.table.get_mut(usize::from(i)) {
                *e = EMPTY;
            }
        }
        self.used.clear();
    }

    fn encode(&mut self, data: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        room(out, data.len() / 2 * 3 + data.len() / 1024 + 16)?;
        let mut acc = 0u64;
        let mut n = 0u32;
        let mut put = |out: &mut Vec<u8>, code: u32, bits: u32| {
            acc = (acc << bits) | u64::from(code);
            n += bits;
            while n >= 8 {
                n -= 8;
                out.push((acc >> n) as u8);
            }
        };
        let mut nbits = 9;
        let mut maxcode = (1 << 9) - 1;
        let mut free = FIRST;
        self.reset();
        put(out, CLEAR, nbits);
        let Some((&first, rest)) = data.split_first() else {
            put(out, EOI, nbits);
            if n > 0 {
                out.push((acc << (8 - n)) as u8);
            }
            return Ok(());
        };
        let mut ent = u32::from(first);
        let mask = (1usize << HBITS) - 1;
        for &c in rest {
            let key = ent << 8 | u32::from(c);
            let mut h = ((c as usize) << 5 ^ ent as usize) & mask;
            loop {
                let e = self.table[h];
                if e >> 12 == key {
                    ent = e & 0xfff;
                    break;
                }
                if e == EMPTY {
                    put(out, ent, nbits);
                    ent = u32::from(c);
                    self.table[h] = key << 12 | free;
                    self.used.push(h as u16);
                    free += 1;
                    if free == CODE_MAX - 1 {
                        self.reset();
                        free = FIRST;
                        put(out, CLEAR, nbits);
                        nbits = 9;
                        maxcode = (1 << 9) - 1;
                    } else if free > maxcode {
                        nbits += 1;
                        maxcode = (1 << nbits) - 1;
                    }
                    break;
                }
                h = (h + 1) & mask;
            }
        }
        put(out, ent, nbits);
        free += 1;
        if free == CODE_MAX - 1 {
            put(out, CLEAR, nbits);
            nbits = 9;
        } else if free > maxcode {
            nbits += 1;
        }
        put(out, EOI, nbits);
        if n > 0 {
            out.push((acc << (8 - n)) as u8);
        }
        Ok(())
    }
}
