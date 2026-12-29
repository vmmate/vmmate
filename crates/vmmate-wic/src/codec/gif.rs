// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/ungif.c
//   Portions Copyright 2006 Mike McCormack
// - dlls/windowscodecs/gifformat.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//   Copyright 2012,2016 Dmitry Timoshkov
//
// ungif.c also carries this notice (the Rust version here is modified):
//
// Original copyright notice:
//
// The GIFLIB distribution is Copyright (c) 1997  Eric S. Raymond
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//! GIF (87a/89a), every frame, as Wine's gifformat.c over its ungif.c reports them: 8bppIndexed
//! frames of the image descriptor's size (not the logical screen's), the local colour table or the
//! global one (`1 << bits` entries even without one: black, white, black...), the graphic control
//! extension's transparent index with alpha 0, x resolution from the pixel aspect ratio.
//!
//! The whole file is decoded at open, as Wine's DGifSlurp does, with ungif's rules for what is an
//! error (codes outside the table, an empty sub-block or the end of the file before the last
//! pixel, an unknown record type), so a file fails here where it fails in Wine; anything that
//! decodes in Wine but not here goes to Wine's decoder (`Error`).

use super::{Error, Info};
use crate::fmt::{Fmt, MAX_FRAME_BYTES};

/// The two patterns Wine registers for its GIF decoder.
#[must_use]
pub fn sniff(b: &[u8]) -> bool {
    b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a")
}

/// Largest code (12 bits) and ungif's "no such code".
const MAX_CODE: usize = 4095;
const NO_CODE: u16 = 4098;

/// One extension block as ungif keeps it, for the transparent-colour lookup.
struct Ext {
    function: u8,
    /// ungif's `Bytes`: 0x21, function, first length, data, next length, data, ..., 0
    bytes: Vec<u8>,
}

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub left: u16,
    pub top: u16,
    pub interlaced: bool,
    /// the local colour table (RGB triples), if any
    pub local: Option<Vec<[u8; 3]>>,
    /// rows top-down (interlaced frames already in display order), `width` bytes each
    pub pixels: Vec<u8>,
    exts: Vec<Ext>,
}

pub struct Gif {
    pub screen: (u16, u16),
    pub aspect: u8,
    /// ungif's SColorTableSize: `1 << bits` from the screen descriptor, global table or not
    pub global_size: usize,
    pub global: Option<Vec<[u8; 3]>>,
    pub frames: Vec<Frame>,
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.at)?;
        self.at += 1;
        Some(v)
    }

    fn u16(&mut self) -> Option<u16> {
        let v = super::le16(self.b, self.at)?;
        self.at += 2;
        Some(v)
    }

    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let v = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(v)
    }

    fn table(&mut self, n: usize) -> Option<Vec<[u8; 3]>> {
        Some(self.take(3 * n)?.as_chunks::<3>().0.to_vec())
    }
}

impl Gif {
    /// Parse and decode every frame, together at most `cap` decoded bytes (above it `TooBig`:
    /// Wine's decoder takes the file).
    pub fn parse_capped(b: &[u8], cap: usize) -> Result<Gif, Error> {
        if !sniff(b) {
            return Err(Error::Unsupported);
        }
        let mut r = Reader { b, at: 6 };
        let sw = r.u16().ok_or(Error::Corrupt)?;
        let sh = r.u16().ok_or(Error::Corrupt)?;
        let &[flags, _bg, aspect] = r.take(3).ok_or(Error::Corrupt)? else {
            return Err(Error::Corrupt);
        };
        let global_size = 1usize << ((flags & 7) + 1);
        let global = if flags & 0x80 != 0 {
            Some(r.table(global_size).ok_or(Error::Corrupt)?)
        } else {
            None
        };
        let mut gif = Gif {
            screen: (sw, sh),
            aspect,
            global_size,
            global,
            frames: Vec::new(),
        };
        let mut pending: Vec<Ext> = Vec::new();
        let mut total = 0usize;
        let mut lzw = Lzw::new();
        // ungif: the end of the file is a terminator too
        while let Some(rec) = r.u8() {
            match rec {
                b';' => break,
                b'!' => {
                    let function = r.u8().ok_or(Error::Corrupt)?;
                    let mut bytes = vec![0x21, function];
                    loop {
                        let n = r.u8().ok_or(Error::Corrupt)?;
                        bytes.push(n);
                        if n == 0 {
                            break;
                        }
                        bytes.extend_from_slice(r.take(usize::from(n)).ok_or(Error::Corrupt)?);
                    }
                    // before the first image only the graphic control extension is the next
                    // frame's; the others belong to the file (Wine's decoder-level readers)
                    if !gif.frames.is_empty() || function == 0xf9 {
                        pending.push(Ext { function, bytes });
                    }
                }
                b',' => {
                    let left = r.u16().ok_or(Error::Corrupt)?;
                    let top = r.u16().ok_or(Error::Corrupt)?;
                    let w = r.u16().ok_or(Error::Corrupt)?;
                    let h = r.u16().ok_or(Error::Corrupt)?;
                    let f = r.u8().ok_or(Error::Corrupt)?;
                    let local = if f & 0x80 != 0 {
                        Some(r.table(1 << ((f & 7) + 1)).ok_or(Error::Corrupt)?)
                    } else {
                        None
                    };
                    if w == 0 || h == 0 {
                        // ungif decodes width-many pixels for an empty frame: Wine's business
                        return Err(Error::Unsupported);
                    }
                    let n = usize::from(w) * usize::from(h);
                    total = total.checked_add(n).ok_or(Error::TooBig)?;
                    if total > cap.min(MAX_FRAME_BYTES) {
                        return Err(Error::TooBig);
                    }
                    let mut raster = Vec::new();
                    raster.try_reserve_exact(n).map_err(|_| Error::TooBig)?;
                    lzw.decode(&mut r, &mut raster, n)?;
                    let interlaced = f & 0x40 != 0;
                    let pixels = if interlaced {
                        deinterlace(&raster, usize::from(w), usize::from(h))?
                    } else {
                        raster
                    };
                    gif.frames.push(Frame {
                        width: u32::from(w),
                        height: u32::from(h),
                        left,
                        top,
                        interlaced,
                        local,
                        pixels,
                        exts: core::mem::take(&mut pending),
                    });
                }
                _ => return Err(Error::Corrupt),
            }
        }
        if gif.frames.is_empty() {
            // Wine opens it with no frames; nothing of ours to serve
            return Err(Error::Unsupported);
        }
        Ok(gif)
    }

    pub fn parse(b: &[u8]) -> Result<Gif, Error> {
        Self::parse_capped(b, MAX_FRAME_BYTES)
    }

    /// Every frame's resolution (Wine: 96 / ((aspect + 15) / 64) across, 96 down).
    #[must_use]
    pub fn dpi(&self) -> (f64, f64) {
        let a = if self.aspect > 0 {
            (f64::from(self.aspect) + 15.0) / 64.0
        } else {
            1.0
        };
        (96.0 / a, 96.0)
    }

    /// Frame `i`'s palette (Wine's GifFrameDecode_CopyPalette).
    #[must_use]
    pub fn frame_palette(&self, i: usize) -> Option<Vec<u32>> {
        let f = self.frames.get(i)?;
        Some(match &f.local {
            Some(t) => palette(Some(t), t.len(), &f.exts),
            None => palette(self.global.as_deref(), self.global_size, &f.exts),
        })
    }

    /// The decoder's palette (Wine's GifDecoder_CopyPalette): the global table with the
    /// transparency of `current`, the frame the decoder handed out last.
    #[must_use]
    pub fn global_palette(&self, current: usize) -> Vec<u32> {
        let exts = self.frames.get(current).map_or(&[][..], |f| &f.exts[..]);
        palette(self.global.as_deref(), self.global_size, exts)
    }

    #[must_use]
    pub fn info(&self, i: usize) -> Option<Info> {
        let f = self.frames.get(i)?;
        Some(Info {
            width: f.width,
            height: f.height,
            fmt: Fmt::Indexed8,
            dpi: self.dpi(),
            palette: self.frame_palette(i),
            color_contexts: 0,
        })
    }
}

/// ungif's copy_palette: the table (or black, white, black...), then the first graphic control
/// extension of exactly one 4-byte sub-block with the transparency flag gives its index alpha 0.
fn palette(t: Option<&[[u8; 3]]>, count: usize, exts: &[Ext]) -> Vec<u32> {
    let mut c: Vec<u32> = match t {
        Some(t) => t
            .iter()
            .take(count)
            .map(|&[r, g, b]| 0xff00_0000 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b))
            .collect(),
        None => (0..count)
            .map(|i| if i == 1 { 0xffff_ffff } else { 0xff00_0000 })
            .collect(),
    };
    if let Some(e) = exts
        .iter()
        .find(|e| e.function == 0xf9 && e.bytes.len() == 8 && e.bytes[3] & 1 != 0)
        && let Some(p) = c.get_mut(usize::from(e.bytes[6]))
    {
        *p &= 0x00ff_ffff;
    }
    c
}

/// Rows of an interlaced frame in display order (the rows Wine's copy_interlaced_pixels reads).
fn deinterlace(src: &[u8], w: usize, h: usize) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    out.try_reserve_exact(src.len())
        .map_err(|_| Error::TooBig)?;
    for y in 0..h {
        let r = if y % 8 == 0 {
            y / 8
        } else if y % 4 == 0 {
            h.div_ceil(8) + y / 8
        } else if y % 2 == 0 {
            h.div_ceil(4) + y / 4
        } else {
            h.div_ceil(2) + y / 2
        };
        out.extend_from_slice(src.get(r * w..(r + 1) * w).ok_or(Error::Corrupt)?);
    }
    Ok(out)
}

/// ungif's LZW decoder, with its bookkeeping kept as is (RunningCode counts every code read, the
/// table grows at RunningCode - 2, the code width grows when RunningCode passes 1 << width).
struct Lzw {
    prefix: Vec<u16>,
    suffix: Vec<u8>,
    stack: Vec<u8>,
}

impl Lzw {
    fn new() -> Self {
        Lzw {
            prefix: vec![NO_CODE; MAX_CODE + 1],
            suffix: vec![0; MAX_CODE + 1],
            stack: Vec::with_capacity(MAX_CODE + 2),
        }
    }

    /// ungif's DGifGetPrefixChar.
    fn first(&self, mut code: usize, clear: usize) -> u8 {
        let mut i = 0;
        while code > clear && code <= MAX_CODE && i <= MAX_CODE {
            code = usize::from(self.prefix[code]);
            i += 1;
        }
        code as u8
    }

    /// Decode exactly `n` pixels from the image data at `r` (code size, sub-blocks) onto `out`
    /// (reserved, so a short file never touches the whole frame), then skip the rest of the data up
    /// to its terminator (ungif's flush: a truncated rest is only a warning there).
    fn decode(&mut self, r: &mut Reader, out: &mut Vec<u8>, n: usize) -> Result<(), Error> {
        // a code size above 11 makes the first code wider than 12 bits, which ungif refuses
        let bits = usize::from(r.u8().ok_or(Error::Corrupt)?);
        if bits > 11 {
            return Err(Error::Corrupt);
        }
        let clear = 1usize << bits;
        let eof = clear + 1;
        let mut running = eof + 1;
        let mut width = bits + 1;
        let mut max1 = 1usize << width;
        let mut last = usize::from(NO_CODE);
        self.prefix.fill(NO_CODE);
        let (mut shift, mut acc) = (0usize, 0u32);
        let mut block = 0usize;
        while out.len() < n {
            while shift < width {
                if block == 0 {
                    block = usize::from(r.u8().ok_or(Error::Corrupt)?);
                    if block == 0 {
                        return Err(Error::Corrupt);
                    }
                }
                let byte = r.u8().ok_or(Error::Corrupt)?;
                block -= 1;
                acc |= u32::from(byte) << shift;
                shift += 8;
            }
            let code = (acc & ((1 << width) - 1)) as usize;
            acc >>= width;
            shift -= width;
            if running < MAX_CODE + 2 {
                running += 1;
                if running > max1 && width < 12 {
                    max1 <<= 1;
                    width += 1;
                }
            }
            if code == eof {
                // only as the very last pixel (whose value ungif leaves as it was)
                if out.len() != n - 1 {
                    return Err(Error::Corrupt);
                }
                out.push(0);
                continue;
            }
            if code == clear {
                self.prefix.fill(NO_CODE);
                running = eof + 1;
                width = bits + 1;
                max1 = 1 << width;
                last = usize::from(NO_CODE);
                continue;
            }
            if code < clear {
                out.push(code as u8);
            } else {
                self.stack.clear();
                let mut p = if self.prefix[code] == NO_CODE {
                    if code != running - 2 || last == usize::from(NO_CODE) {
                        return Err(Error::Corrupt);
                    }
                    let c = self.first(last, clear);
                    self.suffix[running - 2] = c;
                    self.stack.push(c);
                    last
                } else {
                    code
                };
                let mut j = 0;
                while j <= MAX_CODE && p > clear && p <= MAX_CODE {
                    j += 1;
                    self.stack.push(self.suffix[p]);
                    p = usize::from(self.prefix[p]);
                }
                // ungif counts the failing loop test too
                if j + 1 >= MAX_CODE || p > MAX_CODE {
                    return Err(Error::Corrupt);
                }
                self.stack.push(p as u8);
                let k = self.stack.len().min(n - out.len());
                out.extend(self.stack.iter().rev().take(k));
            }
            if last != usize::from(NO_CODE) {
                let at = running - 2;
                self.prefix[at] = last as u16;
                self.suffix[at] = if code == at {
                    self.first(last, clear)
                } else {
                    self.first(code, clear)
                };
            }
            last = code;
        }
        // the rest of this sub-block, then sub-blocks up to the terminator
        if r.take(block).is_none() {
            r.at = r.b.len();
            return Ok(());
        }
        loop {
            match r.u8() {
                None | Some(0) => return Ok(()),
                Some(k) => {
                    if r.take(usize::from(k)).is_none() {
                        r.at = r.b.len();
                        return Ok(());
                    }
                }
            }
        }
    }
}
