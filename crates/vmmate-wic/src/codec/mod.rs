// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! The decoders: encoded bytes in, one frame in WIC's native pixel format out (the format Wine's
//! windowscodecs reports for the same file, so callers see the same frames). Portable Rust,
//! host-tested; the COM layer (`com`) wraps them.

use crate::fmt::{Fmt, Guid, MAX_FRAME_BYTES, container, row_bytes};

pub mod bmp;
pub mod gif;
pub mod heif;
pub mod ico;
pub mod jpeg;
pub mod jpegscan;
pub mod png;
pub mod tiff;

/// A container format this module decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Png,
    Jpeg,
    Bmp,
    /// HEVC-coded HEIF (HEIC): pixels only through the installed hardware decoder (`heif::set_hw`)
    Heif,
    /// every frame (the COM layer serves it only with VMMATE_WIC2=1)
    Gif,
    /// every entry, as 32bppBGRA (VMMATE_WIC2=1)
    Ico,
    /// every page (VMMATE_WIC2=1)
    Tiff,
}

impl Kind {
    #[must_use]
    pub const fn container(self) -> Guid {
        match self {
            Kind::Png => container::PNG,
            Kind::Jpeg => container::JPEG,
            Kind::Bmp => container::BMP,
            Kind::Heif => container::HEIF,
            Kind::Gif => container::GIF,
            Kind::Ico => container::ICO,
            Kind::Tiff => container::TIFF,
        }
    }

    #[must_use]
    pub fn from_container(g: &Guid) -> Option<Kind> {
        [
            Kind::Png,
            Kind::Jpeg,
            Kind::Bmp,
            Kind::Heif,
            Kind::Gif,
            Kind::Ico,
            Kind::Tiff,
        ]
        .into_iter()
        .find(|k| k.container() == *g)
        .filter(|&k| k != Kind::Heif || heif::has_hw())
    }

    /// The decoder for these bytes, by signature (the patterns Wine registers for each decoder;
    /// HEIF: `ftyp` + a HEIF brand, 12 bytes, and only while a HEIF decoder is installed).
    #[must_use]
    pub fn sniff(b: &[u8]) -> Option<Kind> {
        if b.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Kind::Png)
        } else if b.starts_with(&[0xff, 0xd8]) {
            Some(Kind::Jpeg)
        } else if b.starts_with(b"BM") {
            Some(Kind::Bmp)
        } else if gif::sniff(b) {
            Some(Kind::Gif)
        } else if ico::sniff(b) {
            Some(Kind::Ico)
        } else if tiff::sniff(b) {
            Some(Kind::Tiff)
        } else if heif::sniff(b) && heif::has_hw() {
            Some(Kind::Heif)
        } else {
            None
        }
    }
}

impl Kind {
    /// Multi-frame image kinds (several frames each; the COM layer's `multi` decoder, VMMATE_WIC2=1).
    #[must_use]
    pub const fn multi(self) -> bool {
        matches!(self, Kind::Gif | Kind::Ico | Kind::Tiff)
    }
}

/// Header facts known before any pixel is decoded.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    pub width: u32,
    pub height: u32,
    pub fmt: Fmt,
    pub dpi: (f64, f64),
    /// ARGB (WICColor), for indexed formats; `None`: WINCODEC_ERR_PALETTEUNAVAILABLE
    pub palette: Option<Vec<u32>>,
    /// The file has colour profiles (ICC) or other things only Wine's copy serves.
    pub color_contexts: u32,
}

impl Info {
    /// WIC's minimal stride of a frame row, and the frame's size in bytes (checked).
    pub fn layout(&self) -> Result<(usize, usize), Error> {
        let stride = row_bytes(self.width, self.fmt.bpp()).ok_or(Error::TooBig)?;
        let size = stride
            .checked_mul(self.height as usize)
            .ok_or(Error::TooBig)?;
        if size > MAX_FRAME_BYTES || self.width == 0 || self.height == 0 {
            return Err(Error::TooBig);
        }
        Ok((stride, size))
    }
}

/// A decoded frame: rows of `stride` bytes, top-down.
#[derive(Debug)]
pub struct Frame {
    pub info: Info,
    pub stride: usize,
    pub pixels: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// Not this format, or a variant we leave to Wine's copy (CMYK JPEG, RLE BMP, ...).
    Unsupported,
    /// Malformed or truncated data.
    Corrupt,
    /// Dimensions over our limits.
    TooBig,
}

/// One decoder over a complete file.
pub trait Decoder {
    fn info(&self) -> &Info;
    /// Decode the whole frame into `out` (exactly `layout().1` bytes, rows of `layout().0`).
    fn decode_into(&self, out: &mut [u8]) -> Result<(), Error>;
}

/// The decoder for `bytes` of `kind` (headers parsed, nothing decoded yet).
pub fn open(kind: Kind, bytes: &[u8]) -> Result<Box<dyn Decoder + Send + Sync + '_>, Error> {
    Ok(match kind {
        Kind::Png => Box::new(png::Png::new(bytes)?),
        Kind::Jpeg => Box::new(jpeg::Jpeg::new(bytes)?),
        Kind::Bmp if bmp::rle(bytes) => Box::new(bmp::Rle::new(bytes)?),
        Kind::Bmp => Box::new(bmp::Bmp::new(bytes)?),
        Kind::Heif => Box::new(heif::Heif::new(bytes)?),
        Kind::Gif => {
            let mut g = gif::Gif::parse(bytes)?;
            let info = g.info(0).ok_or(Error::Corrupt)?;
            Box::new(Owned {
                info,
                px: g.frames.swap_remove(0).pixels,
            })
        }
        Kind::Ico => {
            let (info, px) = ico::Ico::new(bytes)?.frame(bytes, 0)?;
            Box::new(Owned { info, px })
        }
        Kind::Tiff => Box::new(tiff::Tiff::new(bytes)?.frame(0)?),
    })
}

/// A frame decoded whole at open (GIF, ICO: frame 0 for `open`/`decode`).
struct Owned {
    info: Info,
    px: Vec<u8>,
}

impl Decoder for Owned {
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

/// Decode a whole file (tests and the COM layer's one-shot path).
pub fn decode(kind: Kind, bytes: &[u8]) -> Result<Frame, Error> {
    decode_capped(kind, bytes, MAX_FRAME_BYTES)
}

/// The frame cap the fuzz targets decode with (crates/vmmate-wic/fuzz): a legitimately huge header
/// would otherwise spend each run on a gigabyte of zeroes.
pub const FUZZ_CAP: usize = 64 << 20;

/// `decode` for a decoder initialised with WICDecodeMetadataCacheOnDemand: a PNG without an IEND
/// chunk is ours there (`png::Png::new_on_demand`); every other file as `decode`.
pub fn decode_on_demand(kind: Kind, bytes: &[u8]) -> Result<Frame, Error> {
    if kind != Kind::Png {
        return decode(kind, bytes);
    }
    frame(&png::Png::new_on_demand(bytes)?, MAX_FRAME_BYTES)
}

/// `decode` with a lower frame cap (bytes; above it: `Error::TooBig`, before anything is allocated).
pub fn decode_capped(kind: Kind, bytes: &[u8], cap: usize) -> Result<Frame, Error> {
    frame(open(kind, bytes)?.as_ref(), cap)
}

fn frame(d: &dyn Decoder, cap: usize) -> Result<Frame, Error> {
    let (stride, size) = d.info().layout()?;
    if size > cap {
        return Err(Error::TooBig);
    }
    let mut pixels = Vec::new();
    pixels.try_reserve_exact(size).map_err(|_| Error::TooBig)?;
    pixels.resize(size, 0);
    d.decode_into(&mut pixels)?;
    Ok(Frame {
        info: d.info().clone(),
        stride,
        pixels,
    })
}

/// Whether `n` more bytes can be allocated right now, asked before a third-party decoder's own
/// allocations (zune-inflate's output, zune-jpeg's progressive coefficients), which are infallible:
/// a failure there aborts the process. Only 32-bit processes run short of address space; on 64-bit
/// the frame cap bounds them and this is always true.
pub(crate) fn room_for(n: usize) -> bool {
    if cfg!(target_pointer_width = "64") {
        return true;
    }
    let mut v: Vec<u8> = Vec::new();
    v.try_reserve_exact(n).is_ok()
}

pub(crate) fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

pub(crate) fn le32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

pub(crate) fn le16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
