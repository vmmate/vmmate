// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/bmpencode.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//   Copyright 2016 Dmitry Timoshkov
//! BMP encoder as Wine's bmpencode.c writes it: BITMAPFILEHEADER, a BITMAPINFOHEADER (565: plus
//! its three masks; 32bppBGRA: BITMAPV4HEADER, or BITMAPV5HEADER with EnableV5Header32bppBGRA),
//! the palette as given (opaque, up to 256 entries), rows bottom-up padded to 4 bytes.

use super::{Error, Image, buf, per_metre};
use crate::fmt::{Fmt, row_bytes};

/// The pixel formats Wine's BMP encoder writes, in its order (the first is its fallback).
pub const FORMATS: &[Fmt] = &[
    Fmt::Bgr24,
    Fmt::BlackWhite,
    Fmt::Indexed1,
    Fmt::Indexed2,
    Fmt::Indexed4,
    Fmt::Indexed8,
    Fmt::Bgr555,
    Fmt::Bgr565,
    Fmt::Bgr32,
    Fmt::Bgra32,
];

/// The BMP encoder's options (property bag: EnableV5Header32bppBGRA).
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    pub v5_header_32bpp_bgra: bool,
}

const LCS_DEVICE_RGB: u32 = 1;
const LCS_SRGB: u32 = 0x7352_4742;
const LCS_GM_IMAGES: u32 = 4;

/// Encodes `img` (a format of `FORMATS`) as a BMP file.
pub fn encode(img: &Image, o: &Options) -> Result<Vec<u8>, Error> {
    let rb = img.check(FORMATS)?;
    let (head, stride) = header(img, o)?;
    let mut out = buf(head.len() + stride * img.height as usize)?;
    out.extend_from_slice(&head);
    for y in (0..img.height).rev() {
        out.extend_from_slice(img.row(y, rb));
        out.resize(out.len() + stride - rb, 0);
    }
    Ok(out)
}

/// The file up to its pixels (headers and palette) and the size of a pixel row; the pixels
/// follow: rows bottom-up, each padded with zeros to that size.
pub fn header(img: &Image, o: &Options) -> Result<(Vec<u8>, usize), Error> {
    img.check(FORMATS)?;
    let bpp = img.fmt.bpp();
    let stride = row_bytes(img.width, bpp)
        .and_then(|b| b.checked_next_multiple_of(4))
        .ok_or(Error::TooBig)?;
    let size = stride
        .checked_mul(img.height as usize)
        .filter(|&s| s <= u32::MAX as usize - 1024)
        .ok_or(Error::TooBig)?;
    let colors: &[u32] = match (img.fmt.indexed() || img.fmt == Fmt::BlackWhite, img.palette) {
        (true, Some(p)) => &p[..p.len().min(256)],
        _ => &[],
    };
    let masks = match img.fmt {
        Fmt::Bgr565 => Some([0xf800, 0x7e0, 0x1f, 0]),
        Fmt::Bgra32 => Some([0xff_0000, 0xff00, 0xff, 0xff00_0000]),
        _ => None,
    };
    let (hsize, info) = match (img.fmt, masks) {
        (Fmt::Bgra32, _) if o.v5_header_32bpp_bgra => (124, 124),
        (Fmt::Bgra32, _) => (108, 108),
        (_, Some(_)) => (40, 52),
        _ => (40, 40),
    };
    let off = 14 + info + 4 * colors.len();
    let total = off + size;
    let mut out = buf(off)?;
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(off as u32).to_le_bytes());
    let mut h = [0u8; 124];
    let mut put = |at: usize, v: u32| h[at..at + 4].copy_from_slice(&v.to_le_bytes());
    put(0, hsize as u32);
    put(4, img.width);
    put(8, img.height);
    put(12, 1 | (bpp << 16));
    put(16, if masks.is_some() { 3 } else { 0 });
    put(20, size as u32);
    put(24, per_metre(img.dpi.0));
    put(28, per_metre(img.dpi.1));
    put(32, colors.len() as u32);
    put(36, colors.len() as u32);
    if let Some(m) = masks {
        for (i, v) in m.into_iter().enumerate() {
            put(40 + 4 * i, v);
        }
        if hsize > 40 {
            put(
                56,
                if hsize == 124 {
                    LCS_SRGB
                } else {
                    LCS_DEVICE_RGB
                },
            );
        }
        if hsize == 124 {
            put(108, LCS_GM_IMAGES);
        }
    }
    out.extend_from_slice(&h[..info]);
    for &c in colors {
        out.extend_from_slice(&(c | 0xff00_0000).to_le_bytes());
    }
    Ok((out, stride))
}
