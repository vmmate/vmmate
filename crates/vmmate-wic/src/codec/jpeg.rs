// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/libjpeg.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//! JPEG on zune-jpeg (NEON IDCT, upsampling and colour conversion). Native formats as Wine's
//! libjpeg.c: YCbCr/RGB as 24bppBGR, gray as 8bppGray; CMYK/YCCK (32bppCMYK, Adobe inversion) are
//! left to Wine's copy. Resolution from the JFIF density as libjpeg reads it (unit 1: dpi, 2: dots
//! per cm, else 96; see `jfif`).

use super::{Decoder, Error, Info};
use crate::fmt::Fmt;
use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;

/// A hardware decoder the COM layer installs (macOS hosts: ImageIO's JPEG block through the media
/// gate, `com/hw.rs`): frame 0 of a sequential Huffman JPEG of `width` x `height` into `out` (rows
/// of `stride`) as 8bppGray (`gray`) or 24bppBGR; false: not taken (too small, no hardware, not
/// warm yet, ImageIO disagreed or failed), and zune-jpeg decodes it. It decides by size itself.
pub type Hw =
    fn(bytes: &[u8], width: u32, height: u32, gray: bool, out: &mut [u8], stride: usize) -> bool;

static HW: std::sync::OnceLock<Hw> = std::sync::OnceLock::new();

/// Installs the hardware decoder (once per process; later calls are ignored).
pub fn set_hw(f: Hw) {
    let _ = HW.set(f);
}

/// Which colour JPEGs the hardware path takes on a face (wic-rust.md §6, measured on M2 in the
/// engine, module-harness probe, ImageIO against zune-jpeg). The media engine's cost hardly depends
/// on the entropy-coded data, zune-jpeg's grows with it, and very large frames cost ImageIO more
/// in the engine's 4 KiB-page processes (its own surface is mapped per decode): so a size window
/// and a minimum of compressed bits per pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HwGate {
    pub min_pixels: u64,
    pub max_pixels: u64,
    /// compressed bits per pixel x 10 (file bytes x 80 / pixels)
    pub min_bits_x10: u64,
}

impl HwGate {
    /// This face's gate. Native faces (aarch64; ARM64EC, whose zune-jpeg has no NEON paths but
    /// measured alike): 2..20 MP at 1.2 bits per pixel or more (2048x1536 at 1.7: 26 ms against
    /// 33; at 0.5 and 0.7: 26 against 22 and 29 against 27; 36 MP photos: ties or losses).
    /// i386, where zune-jpeg runs emulated: from 64 K pixels, any content (320x240: 0.67 ms
    /// against 1.41; 4000x3000: 97 against 211).
    #[must_use]
    pub const fn for_face() -> HwGate {
        if cfg!(target_arch = "x86") {
            HwGate {
                min_pixels: 65_536,
                max_pixels: u64::MAX,
                min_bits_x10: 0,
            }
        } else {
            HwGate {
                min_pixels: 2_000_000,
                max_pixels: 20_000_000,
                min_bits_x10: 12,
            }
        }
    }

    /// Every size and content from `min_pixels` (the A/B switch VMMATE_WIC_IMAGEIO_MIN).
    #[must_use]
    pub const fn from(min_pixels: u64) -> HwGate {
        HwGate {
            min_pixels,
            max_pixels: u64::MAX,
            min_bits_x10: 0,
        }
    }

    /// Whether a `width` x `height` file of `len` bytes goes to the hardware path.
    #[must_use]
    pub fn takes(&self, width: u32, height: u32, len: usize) -> bool {
        let px = u64::from(width) * u64::from(height);
        px >= self.min_pixels
            && px <= self.max_pixels
            && (len as u64).saturating_mul(80) >= px.saturating_mul(self.min_bits_x10)
    }
}

pub struct Jpeg<'a> {
    bytes: &'a [u8],
    info: Info,
    out: ColorSpace,
    /// upper bound of the bytes zune-jpeg allocates (infallibly) for coefficient planes
    coeff_bytes: usize,
    /// baseline or extended sequential Huffman (SOF0/SOF1): the files the hardware path takes
    /// (progressive, arithmetic and lossless files stay with zune-jpeg or Wine)
    sequential: bool,
}

/// Upper bound of zune-jpeg's coefficient planes: one i16 per sample of every component at full
/// resolution, each side padded to whole MCUs of the frame's largest sampling factors (`max`,
/// 1..=4; vertical 3 is legal, so not always a power of two); subsampled components need less.
fn coeff_bytes(width: u16, height: u16, components: usize, max: (u8, u8)) -> usize {
    let (mw, mh) = (8 * usize::from(max.0.max(1)), 8 * usize::from(max.1.max(1)));
    let w = (usize::from(width)).div_ceil(mw) * mw;
    let h = (usize::from(height)).div_ceil(mh) * mh;
    // saturating: on 32-bit a 65535-pixel side squared does not fit usize (the cap then refuses it)
    w.saturating_mul(h)
        .saturating_mul(components)
        .saturating_mul(2)
}

/// Whether the frame zune-jpeg parsed (`width` x `height`, `comps` components) has a sampling
/// layout zune-jpeg 0.5.15 lays out correctly, and that layout's largest factors (horizontal,
/// vertical; the largest over all matching segments): the first component holds the largest
/// horizontal and vertical sampling factors, and every component's factors divide them (zune-jpeg
/// accepts a vertical factor of 3, so Y 1x3 with Cb 1x2 would upsample by 3/2 = 1 into slices
/// sized for 3; libjpeg refuses such fractional ratios). zune-jpeg's `setup_component_params` derives each component's
/// row stride from the MCU count of the running maximum of the factors seen so far, so when a
/// later component raises the maximum (Y 2x2, Cb 4x1: fuzz case wic3 f56a7eea) the earlier ones
/// get a stride for more MCUs than their coefficient rows were allocated with, and the IDCT
/// writes past them: a slice-index panic, an abort in the panic=abort DLL. (Fixed upstream in
/// 0.5.16-rc*, which takes the maxima first.) Such files are rare and legal, so they go to Wine's
/// libjpeg decoder (`Error::Unsupported`), not to an error.
///
/// zune-jpeg does not expose its components, so this reads them itself, conservatively: every
/// well-formed SOF0..SOF2 segment anywhere in the file whose size and component count are the
/// frame zune-jpeg reported (the one it used is among them, wherever its marker walk found it)
/// must have the layout; none found: refused too (`None`).
fn sampling(b: &[u8], width: u16, height: u16, comps: u8) -> Option<(u8, u8)> {
    let mut found: Option<(u8, u8)> = None;
    let mut i = 0;
    while i < b.len() {
        if b[i] != 0xff {
            i += 1;
            continue;
        }
        // zune-jpeg's marker walk skips fill bytes (0xff) and stuffed zeroes between the 0xff
        // and the marker code (FF FF C0 and FF 00 FF C0 are SOF0s to it; scanning every run is a
        // superset of its walk)
        let mut m = i + 1;
        while m < b.len() && (b[m] == 0xff || b[m] == 0) {
            m += 1;
        }
        // every byte of the run was looked at: linear in the file however long the run is
        i = m;
        if m >= b.len() || !(0xc0..=0xc2).contains(&b[m]) {
            continue;
        }
        let p = m - 1; // the segment's length field is at p + 2, as after a plain FF Cn
        let Some(hdr) = b.get(p + 2..p + 10) else {
            break;
        };
        let len = usize::from(u16::from_be_bytes([hdr[0], hdr[1]]));
        let (h, w, n) = (
            u16::from_be_bytes([hdr[3], hdr[4]]),
            u16::from_be_bytes([hdr[5], hdr[6]]),
            hdr[7],
        );
        if n != comps || w != width || h != height || len != 8 + 3 * usize::from(n) {
            continue;
        }
        let Some(list) = b.get(p + 10..p + 10 + 3 * usize::from(n)) else {
            continue;
        };
        let list = list.as_chunks::<3>().0;
        let Some(first) = list.first() else {
            continue;
        };
        let (h0, v0) = (first[1] >> 4, first[1] & 0xf);
        if h0 == 0 || v0 == 0 {
            return None;
        }
        // h0 and v0 are maxima exactly when every factor divides them (a factor 0 never does)
        if list.iter().any(|c| {
            let (h, v) = (c[1] >> 4, c[1] & 0xf);
            h == 0 || v == 0 || h0 % h != 0 || v0 % v != 0
        }) {
            return None;
        }
        let (fh, fv) = found.unwrap_or((1, 1));
        found = Some((fh.max(h0), fv.max(v0)));
    }
    found
}

/// The JFIF density (unit, X, Y) libjpeg reports for `b` (unit 0 when there is no JFIF APP0) and
/// where the first SOS segment ends (its entropy-coded data starts there); None: Wine's decoder
/// answers the file. zune-jpeg 0.5.15 does not parse the JFIF density (its `pixel_density` is the
/// SOF precision), so this walks the markers before the first SOS as IJG libjpeg 9e/9f's
/// read_markers does: every APP0 of at least 14 data bytes starting "JFIF\0" sets the density (the
/// last one wins; any version, as examine_app0 only warns). Bytes between segments, a second SOI,
/// an EOI before the scan, a length under 2 or a segment past the end are left to Wine (IJG skips
/// or fails them differently from zune-jpeg).
fn jfif(b: &[u8]) -> Option<((u8, u16, u16), usize)> {
    let mut density = (0, 0, 0);
    let mut i = 2;
    loop {
        if *b.get(i)? != 0xff {
            return None;
        }
        while *b.get(i)? == 0xff {
            i += 1;
        }
        let m = b[i];
        i += 1;
        if matches!(m, 0xd0..=0xd7 | 0x01) {
            continue;
        }
        if matches!(m, 0x00 | 0xd8 | 0xd9) {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([*b.get(i)?, *b.get(i + 1)?]));
        let seg = b.get(i + 2..i.checked_add(len)?).filter(|_| len >= 2)?;
        if m == 0xda {
            return Some((density, i + len));
        }
        if m == 0xe0 && seg.len() >= 14 && seg.starts_with(b"JFIF\0") {
            density = (
                seg[7],
                u16::from_be_bytes([seg[8], seg[9]]),
                u16::from_be_bytes([seg[10], seg[11]]),
            );
        }
        i += len;
    }
}

/// Whether libjpeg in Wine's decoder reads the data after the first SOS segment (from `scan`, its
/// entropy-coded data) as zune-jpeg does. libjpeg.c's source manager suspends at the end of the
/// stream instead of inserting an EOI, and Wine fails the suspended decode (E_FAIL in Initialize),
/// so a file with no EOI after its first SOS (cut short anywhere in or after the scans: the
/// "Premature end of JPEG file" cases, which zune-jpeg strict can still decode) is Wine's; so is
/// one with an APP0 before that EOI (libjpeg reads it between scans and may take its density).
/// Data after the EOI (an MPO's or a gain map's second image) is never read. In the entropy-coded
/// data 0xff is followed by a stuffed 0 or a restart marker, so the two-byte patterns are markers
/// there.
fn read_to_eoi(b: &[u8], scan: usize) -> bool {
    let rest = b.get(scan..).unwrap_or_default();
    rest.windows(2)
        .position(|w| w == [0xff, 0xd9])
        .is_some_and(|e| !rest[..e].windows(2).any(|w| w == [0xff, 0xe0]))
}

/// `strict` (the decode): a damaged file (bytes between segments, a truncated scan, a marker
/// inside the entropy-coded data, a bad Huffman code) fails the decode, so it goes to Wine's
/// libjpeg decoder like every damaged file (wic-rust.md §5 item 3) instead of zune-jpeg's own
/// recovery, which differs from libjpeg's (diff-fuzz wic regress cases 1 and 3: Wine fails the
/// truncated scan in Initialize; on a segment overrun libjpeg and libjpeg-turbo agree with each
/// other, not with zune-jpeg). The header parse in `Jpeg::new` stays lenient, so its refusals
/// (sampling layouts, colour spaces) keep their own reason.
fn options(out: ColorSpace, strict: bool) -> DecoderOptions {
    DecoderOptions::default()
        .set_strict_mode(strict)
        .set_max_width(65535)
        .set_max_height(65535)
        .jpeg_set_out_colorspace(out)
}

impl<'a> Jpeg<'a> {
    pub fn new(bytes: &'a [u8]) -> Result<Self, Error> {
        if !bytes.starts_with(&[0xff, 0xd8]) {
            return Err(Error::Unsupported);
        }
        let mut d = zune_jpeg::JpegDecoder::new_with_options(
            ZCursor::new(bytes),
            options(ColorSpace::BGR, false),
        );
        d.decode_headers().map_err(|_| Error::Corrupt)?;
        let i = d.info().ok_or(Error::Corrupt)?;
        // the component count must be the colour space's (zune-jpeg leaves a 2-component frame
        // labelled YCbCr): anything else is Wine's
        let (fmt, out) = match (d.input_colorspace().ok_or(Error::Corrupt)?, i.components) {
            (ColorSpace::Luma, 1) => (Fmt::Gray8, ColorSpace::Luma),
            (ColorSpace::YCbCr | ColorSpace::RGB, 3) => (Fmt::Bgr24, ColorSpace::BGR),
            _ => return Err(Error::Unsupported),
        };
        let Some(max) = sampling(bytes, i.width, i.height, i.components) else {
            return Err(Error::Unsupported);
        };
        // zune-jpeg 0.5.15 recomputes a gray frame's MCU counts as (side + 7) / 8 in u16 (mcu.rs,
        // "Grayscale image with down-sampled component"): a side past 65528 wraps (an overflow
        // panic under debug assertions, a wrong MCU count in release; fuzz32 i686, block F1).
        // Such frames are Wine's.
        if i.components == 1 && (i.width > 65528 || i.height > 65528) {
            return Err(Error::Unsupported);
        }
        let ((unit, x, y), scan) = jfif(bytes).ok_or(Error::Corrupt)?;
        let dpi = match unit {
            1 => (f64::from(x), f64::from(y)),
            2 => (f64::from(x) * 2.54, f64::from(y) * 2.54),
            _ => (96.0, 96.0),
        };
        let info = Info {
            width: u32::from(i.width),
            height: u32::from(i.height),
            fmt,
            dpi,
            palette: None,
            color_contexts: u32::from(d.icc_profile().is_some()),
        };
        let (_, size) = info.layout()?;
        // zune-jpeg keeps whole coefficient planes for a progressive file and for a sequential
        // one whose first scan lacks some components (non-interleaved scans); it allocates them
        // infallibly, so decode_into asks for the room first. Counted against the cap with the
        // frame for progressive files only (multi-scan sequential files are rare and cannot be
        // told apart before the scans are read).
        let comps = usize::from(i.components).max(1);
        let coeff = coeff_bytes(i.width, i.height, comps, max);
        // the frame plus a progressive file's coefficients must fit the frame cap (on 32-bit: a
        // 256 MiB budget; larger files are Wine's decoder's)
        if i.sof.is_progressive() && coeff.saturating_add(size) > crate::fmt::MAX_FRAME_BYTES {
            return Err(Error::TooBig);
        }
        // damaged files are Wine's (wic-rust.md §5 item 3): checked last, so the refusals above keep
        // their reasons, and before the frame is allocated or the hardware path is asked
        if !read_to_eoi(bytes, scan) || super::jpegscan::wines(bytes) {
            return Err(Error::Corrupt);
        }
        // zune-jpeg takes SOF0..SOF2 only (others are Wine's): not progressive = SOF0/SOF1
        let sequential = !i.sof.is_progressive();
        Ok(Jpeg {
            bytes,
            info,
            out,
            coeff_bytes: coeff,
            sequential,
        })
    }
}

impl Decoder for Jpeg<'_> {
    fn info(&self) -> &Info {
        &self.info
    }

    fn decode_into(&self, out: &mut [u8]) -> Result<(), Error> {
        let (stride, size) = self.info.layout()?;
        if out.len() < size {
            return Err(Error::Corrupt);
        }
        if self.sequential
            && let Some(hw) = HW.get()
            && hw(
                self.bytes,
                self.info.width,
                self.info.height,
                self.info.fmt == Fmt::Gray8,
                &mut out[..size],
                stride,
            )
        {
            return Ok(());
        }
        let mut d = zune_jpeg::JpegDecoder::new_with_options(
            ZCursor::new(self.bytes),
            options(self.out, true),
        );
        d.decode_headers().map_err(|_| Error::Corrupt)?;
        if d.output_buffer_size() != Some(size) || out.len() < size {
            return Err(Error::Corrupt);
        }
        if !super::room_for(self.coeff_bytes) {
            return Err(Error::TooBig);
        }
        d.decode_into(&mut out[..size]).map_err(|_| Error::Corrupt)
    }
}
