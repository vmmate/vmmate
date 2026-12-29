// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/bmpdecode.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//! BMP, uncompressed: BITMAPINFOHEADER, V4 and V5 headers; BI_RGB at 1/2/4/8/16/24/32 bits and the
//! BI_BITFIELDS layouts Wine's bmpdecode.c maps to a native format (555, 565, 32bppBGR,
//! 32bppBGRA). BI_RLE8 at 8 bits and BI_RLE4 at 4 bits, bottom-up (`Rle`; the COM layer serves
//! them only with VMMATE_WIC2=1). Core (OS/2) headers, embedded JPEG/PNG, other masks and other
//! RLE layouts: Wine's copy.

use super::{Decoder, Error, Info, le16, le32};
use crate::fmt::Fmt;

pub struct Bmp<'a> {
    bytes: &'a [u8],
    info: Info,
    data: usize,
    file_stride: usize,
    topdown: bool,
}

impl<'a> Bmp<'a> {
    pub fn new(b: &'a [u8]) -> Result<Self, Error> {
        if !b.starts_with(b"BM") {
            return Err(Error::Unsupported);
        }
        let off = le32(b, 10).ok_or(Error::Corrupt)? as usize;
        Self::parse(b, 14, Some(off), false)
    }

    /// A packed DIB (header, palette, rows: no file header), as in an ICO/CUR entry; `ico`: the
    /// header's height counts the AND mask too (Wine's icoframe), the frame is half of it.
    pub fn packed(b: &'a [u8], ico: bool) -> Result<Self, Error> {
        Self::parse(b, 0, None, ico)
    }

    fn parse(b: &'a [u8], at: usize, off: Option<usize>, ico: bool) -> Result<Self, Error> {
        let hsize = le32(b, at).ok_or(Error::Corrupt)? as usize;
        if !matches!(hsize, 40 | 108 | 124) {
            return Err(Error::Unsupported);
        }
        let h = b.get(at..at + hsize).ok_or(Error::Corrupt)?;
        let width = le32(h, 4).ok_or(Error::Corrupt)? as i32;
        let mut height = le32(h, 8).ok_or(Error::Corrupt)? as i32;
        if ico {
            height /= 2;
        }
        let bits = le16(h, 14).ok_or(Error::Corrupt)?;
        let compression = le32(h, 16).ok_or(Error::Corrupt)?;
        let (xppm, yppm) = (
            le32(h, 24).unwrap_or(0) as i32,
            le32(h, 28).unwrap_or(0) as i32,
        );
        let clr_used = le32(h, 32).unwrap_or(0);
        if width <= 0 || height == 0 || height == i32::MIN {
            return Err(Error::Corrupt);
        }
        let mut pal_at = at + hsize;
        let fmt = match (compression, bits) {
            (0, 1) => Fmt::Indexed1,
            (0, 2) => Fmt::Indexed2,
            (0, 4) => Fmt::Indexed4,
            (0, 8) => Fmt::Indexed8,
            (0, 16) => Fmt::Bgr555,
            (0, 24) => Fmt::Bgr24,
            (0, 32) => Fmt::Bgr32,
            (3, 16 | 32) => {
                let m = if hsize == 40 {
                    pal_at += 12;
                    [
                        le32(b, at + 40).ok_or(Error::Corrupt)?,
                        le32(b, at + 44).ok_or(Error::Corrupt)?,
                        le32(b, at + 48).ok_or(Error::Corrupt)?,
                        0,
                    ]
                } else {
                    [
                        le32(h, 40).unwrap_or(0),
                        le32(h, 44).unwrap_or(0),
                        le32(h, 48).unwrap_or(0),
                        le32(h, 52).unwrap_or(0),
                    ]
                };
                match (bits, m) {
                    (16, [0x7c00, 0x3e0, 0x1f, 0]) => Fmt::Bgr555,
                    (16, [0xf800, 0x7e0, 0x1f, 0]) => Fmt::Bgr565,
                    (32, [0xff_0000, 0xff00, 0xff, 0]) => Fmt::Bgr32,
                    (32, [0xff_0000, 0xff00, 0xff, 0xff00_0000]) => Fmt::Bgra32,
                    _ => return Err(Error::Unsupported),
                }
            }
            _ => return Err(Error::Unsupported),
        };
        let palette = if bits <= 8 {
            let n = if clr_used == 0 {
                1u32 << bits
            } else {
                clr_used.min(1 << bits)
            } as usize;
            let t = b.get(pal_at..pal_at + 4 * n).ok_or(Error::Corrupt)?;
            Some(
                t.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| 0xff00_0000 | u32::from_le_bytes([c[0], c[1], c[2], 0]))
                    .collect(),
            )
        } else {
            None
        };
        let dpi = if xppm == 0 || yppm == 0 {
            (96.0, 96.0)
        } else {
            (f64::from(xppm) * 0.0254, f64::from(yppm) * 0.0254)
        };
        let (w, hh) = (width as u32, height.unsigned_abs());
        let info = Info {
            width: w,
            height: hh,
            fmt,
            dpi,
            palette,
            color_contexts: 0,
        };
        info.layout()?;
        // a packed DIB's rows follow its palette: ClrUsed entries when set (Wine reads that many
        // whatever the depth), else 1 << bits up to 8 bits
        let off = match off {
            Some(o) => o,
            None => {
                let n = match clr_used {
                    0 if bits <= 8 => 1usize << bits,
                    n => n as usize,
                };
                n.checked_mul(4)
                    .and_then(|p| p.checked_add(pal_at))
                    .ok_or(Error::Corrupt)?
            }
        };
        let file_stride = ((u64::from(bits) * u64::from(w)).div_ceil(32) * 4) as usize;
        let need = file_stride
            .checked_mul(hh as usize)
            .and_then(|n| n.checked_add(off))
            .ok_or(Error::TooBig)?;
        if need > b.len() {
            return Err(Error::Corrupt);
        }
        Ok(Bmp {
            bytes: b,
            info,
            data: off,
            file_stride,
            topdown: height < 0,
        })
    }
}

/// Whether `b` is a BMP file whose BITMAPINFOHEADER (or V4/V5) header says BI_RLE8 or BI_RLE4.
#[must_use]
pub fn rle(b: &[u8]) -> bool {
    b.starts_with(b"BM")
        && le32(b, 14).is_some_and(|h| matches!(h, 40 | 108 | 124))
        && le32(b, 30).is_some_and(|c| matches!(c, 1 | 2))
}

/// An RLE file's frame, decoded whole at open as Wine's BmpFrameDecode_ReadRLE8/ReadRLE4 read it
/// (bmpdecode.c): 32bppBGR pixels, each the palette's 32-bit entry as stored (its fourth byte
/// too); the walk stops at end of bitmap or once the row passes the last, and data that ends
/// before either is an error (Wine's E_FAIL). Where Wine leaves memory it never wrote (pixels a
/// delta, end of line or end of bitmap skips: malloc'd; an index past the palette's entries:
/// its stack array) ours answers 0. Windows' value there is unverified.
pub struct Rle {
    info: Info,
    px: Vec<u8>,
}

impl Rle {
    pub fn new(b: &[u8]) -> Result<Rle, Error> {
        if !rle(b) {
            return Err(Error::Unsupported);
        }
        let off = le32(b, 10).ok_or(Error::Corrupt)? as usize;
        let hsize = le32(b, 14).ok_or(Error::Corrupt)? as usize;
        let h = b.get(14..14 + hsize).ok_or(Error::Corrupt)?;
        let width = le32(h, 4).ok_or(Error::Corrupt)? as i32;
        let height = le32(h, 8).ok_or(Error::Corrupt)? as i32;
        let bits = le16(h, 14).ok_or(Error::Corrupt)?;
        let four = match (le32(h, 16).ok_or(Error::Corrupt)?, bits) {
            (1, 8) => false,
            (2, 4) => true,
            _ => return Err(Error::Unsupported),
        };
        // top-down RLE is not a valid DIB (Wine reads it bottom-up anyway): Wine's
        if width <= 0 || height <= 0 {
            return Err(Error::Unsupported);
        }
        let clr_used = le32(h, 32).unwrap_or(0) as usize;
        let full = 1usize << bits;
        let n = if clr_used == 0 {
            full
        } else {
            clr_used.min(full)
        };
        let table = b
            .get(14 + hsize..14 + hsize + 4 * n)
            .ok_or(Error::Corrupt)?;
        let entries: Vec<u32> = table
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        let (xppm, yppm) = (
            le32(h, 24).unwrap_or(0) as i32,
            le32(h, 28).unwrap_or(0) as i32,
        );
        let info = Info {
            width: width as u32,
            height: height as u32,
            fmt: Fmt::Bgr32,
            dpi: if xppm == 0 || yppm == 0 {
                (96.0, 96.0)
            } else {
                (f64::from(xppm) * 0.0254, f64::from(yppm) * 0.0254)
            },
            palette: Some(
                entries
                    .iter()
                    .map(|&c| 0xff00_0000 | c & 0xff_ffff)
                    .collect(),
            ),
            color_contexts: 0,
        };
        let (_, size) = info.layout()?;
        let mut px = Vec::new();
        px.try_reserve_exact(size).map_err(|_| Error::TooBig)?;
        px.resize(size, 0);
        let mut data = b.get(off..).ok_or(Error::Corrupt)?.iter().copied();
        let mut rd = || data.next().ok_or(Error::Corrupt);
        let (w, rows) = (u64::from(info.width), u64::from(info.height));
        let (mut x, mut y) = (0u64, 0u64);
        let mut put = |x: &mut u64, y: u64, i: u8| {
            let at = ((rows - 1 - y) * w + *x) as usize * 4;
            let c = entries.get(usize::from(i)).copied().unwrap_or(0);
            px[at..at + 4].copy_from_slice(&c.to_le_bytes());
            *x += 1;
        };
        while y < rows {
            let mut len = rd()?;
            if len != 0 {
                let c = rd()?;
                let (c1, c2) = if four { (c >> 4, c & 15) } else { (c, c) };
                while len > 0 && x < w {
                    len -= 1;
                    put(&mut x, y, c1);
                    if !four {
                        continue;
                    }
                    if len == 0 || x >= w {
                        break;
                    }
                    len -= 1;
                    put(&mut x, y, c2);
                }
                continue;
            }
            match rd()? {
                0 => {
                    x = 0;
                    y += 1;
                }
                1 => break,
                2 => {
                    x += u64::from(rd()?);
                    y += u64::from(rd()?);
                }
                escape => {
                    // ReadRLE8 skips a pad byte after an odd run, ReadRLE4 after an odd count of
                    // bytes it read; both stop reading the run at the row's end
                    let (mut len, mut read) = (escape, 0u8);
                    while len > 0 && x < w {
                        len -= 1;
                        let c = rd()?;
                        read += 1;
                        if !four {
                            put(&mut x, y, c);
                            continue;
                        }
                        put(&mut x, y, c >> 4);
                        if len == 0 || x >= w {
                            break;
                        }
                        len -= 1;
                        put(&mut x, y, c & 15);
                    }
                    if (if four { read } else { escape }) & 1 != 0 {
                        rd()?;
                    }
                }
            }
        }
        Ok(Rle { info, px })
    }
}

impl Decoder for Rle {
    fn info(&self) -> &Info {
        &self.info
    }

    fn decode_into(&self, out: &mut [u8]) -> Result<(), Error> {
        out.get_mut(..self.px.len())
            .ok_or(Error::Corrupt)?
            .copy_from_slice(&self.px);
        Ok(())
    }
}

impl Bmp<'_> {
    /// Where the rows are in the file: (offset of the first stored row, bytes between stored rows,
    /// top-down); the header parse checked that every row is inside the file.
    #[must_use]
    pub fn rows_in_file(&self) -> (usize, usize, bool) {
        (self.data, self.file_stride, self.topdown)
    }
}

impl Decoder for Bmp<'_> {
    fn info(&self) -> &Info {
        &self.info
    }

    fn decode_into(&self, out: &mut [u8]) -> Result<(), Error> {
        let (stride, size) = self.info.layout()?;
        if out.len() < size {
            return Err(Error::Corrupt);
        }
        let h = self.info.height as usize;
        for y in 0..h {
            let fy = if self.topdown { y } else { h - 1 - y };
            let src = &self.bytes[self.data + fy * self.file_stride..][..stride];
            out[y * stride..(y + 1) * stride].copy_from_slice(src);
        }
        Ok(())
    }
}
