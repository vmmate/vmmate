//! The I420/IYUV Video for Windows decompressor's checks and conversion, apart from its
//! DriverProc (`com::vfw`): which BITMAPINFOHEADER pairs it takes, how many bytes of input and
//! output a frame needs, and the conversion itself. Platform-independent so the checks can be
//! fuzzed on the host: every header field comes from the calling application.

use crate::color::{self, Format, Frame, FrameMut, Options};

pub const ICERR_OK: isize = 0;
pub const ICERR_BADFORMAT: isize = -2;
pub const ICERR_BADSIZE: isize = -7;

pub const FOURCC_I420: u32 = u32::from_le_bytes(*b"I420");
pub const FOURCC_IYUV: u32 = u32::from_le_bytes(*b"IYUV");
const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;

/// The BITMAPINFOHEADER fields the codec reads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Bih {
    pub size: u32,
    pub width: i32,
    pub height: i32,
    pub bit_count: u16,
    pub compression: u32,
    pub size_image: u32,
}

impl Bih {
    /// From the structure's 40 bytes (None for a header shorter than biSize says it must be).
    pub fn parse(b: &[u8]) -> Option<Bih> {
        if b.len() < 40 {
            return None;
        }
        let u = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
        let h = Bih {
            size: u(0),
            width: u(4) as i32,
            height: u(8) as i32,
            bit_count: u16::from_le_bytes([b[14], b[15]]),
            compression: u(16),
            size_image: u(20),
        };
        (h.size >= 40).then_some(h)
    }
}

/// The input is a 4:2:0 frame this codec decodes: I420/IYUV, positive even sizes within the
/// colour converter's limits.
pub fn input_ok(i: &Bih) -> bool {
    matches!(i.compression, FOURCC_I420 | FOURCC_IYUV)
        && i.width > 0
        && i.height > 0
        && color::geometry_ok(
            Format::I420,
            i.width as usize,
            i.height as usize,
            i.width as isize,
        )
}

/// The layout written for an RGB DIB header.
pub fn output_format(o: &Bih) -> Option<Format> {
    match (o.compression, o.bit_count) {
        (BI_RGB, 32) | (BI_BITFIELDS, 32) => Some(Format::Rgb32),
        (BI_RGB, 24) => Some(Format::Rgb24),
        (BI_RGB, 16) => Some(Format::Rgb555),
        (BI_BITFIELDS, 16) => Some(Format::Rgb565),
        _ => None,
    }
}

pub fn pair_ok(i: &Bih, o: &Bih) -> bool {
    input_ok(i)
        && output_format(o).is_some()
        && o.width == i.width
        && o.height.unsigned_abs() == i.height as u32
}

/// What decoding one frame reads and writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub width: usize,
    pub height: usize,
    /// Input bytes read (never more than the input's biSizeImage).
    pub in_len: usize,
    pub format: Format,
    /// Output bytes written (never more than a non-zero output biSizeImage).
    pub out_len: usize,
    pub stride: usize,
    /// A positive output height: bottom-up rows.
    pub bottom_up: bool,
}

/// Checks a decompression request; Err is the ICERR code.
pub fn plan(i: &Bih, o: &Bih) -> Result<Plan, isize> {
    if !pair_ok(i, o) {
        return Err(ICERR_BADFORMAT);
    }
    let (w, h) = (i.width as usize, i.height as usize);
    let in_len = Format::I420.frame_size(w, h);
    // biSizeImage is the input's length (the AVI Decompressor sets it per sample)
    if (i.size_image as usize) < in_len {
        return Err(ICERR_BADSIZE);
    }
    let format = output_format(o).ok_or(ICERR_BADFORMAT)?;
    let stride = format.min_stride(w);
    let out_len = stride.checked_mul(h).ok_or(ICERR_BADSIZE)?;
    if o.size_image != 0 && (o.size_image as usize) < out_len {
        return Err(ICERR_BADSIZE);
    }
    Ok(Plan {
        width: w,
        height: h,
        in_len,
        format,
        out_len,
        stride,
        bottom_up: o.height > 0,
    })
}

/// Converts one frame; `src` and `dst` hold at least `in_len` / `out_len` bytes.
pub fn decode(p: &Plan, src: &[u8], dst: &mut [u8]) -> isize {
    if src.len() < p.in_len || dst.len() < p.out_len {
        return ICERR_BADSIZE;
    }
    let s = if p.bottom_up {
        -(p.stride as isize)
    } else {
        p.stride as isize
    };
    let r = color::convert(
        &Frame {
            data: &src[..p.in_len],
            format: Format::I420,
            width: p.width,
            height: p.height,
            stride: p.width as isize,
        },
        &mut FrameMut {
            data: &mut dst[..p.out_len],
            format: p.format,
            width: p.width,
            height: p.height,
            stride: s,
        },
        &Options::default(),
    );
    if r.is_ok() { ICERR_OK } else { ICERR_BADFORMAT }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bih(w: i32, h: i32, bits: u16, c: u32, size: u32) -> Bih {
        Bih {
            size: 40,
            width: w,
            height: h,
            bit_count: bits,
            compression: c,
            size_image: size,
        }
    }

    #[test]
    fn decodes_grey_to_rgb() {
        let i = bih(4, 2, 12, FOURCC_I420, 12);
        let o = bih(4, 2, 24, BI_RGB, 0);
        let p = plan(&i, &o).unwrap();
        assert_eq!((p.in_len, p.out_len, p.bottom_up), (12, 24, true));
        let src = [128u8; 12];
        let mut dst = [0u8; 24];
        assert_eq!(decode(&p, &src, &mut dst), ICERR_OK);
        assert!(dst.iter().all(|&v| (125..=131).contains(&v)));
    }

    #[test]
    fn refuses_bad_requests() {
        let o = bih(4, 2, 24, BI_RGB, 0);
        // odd sizes, short input, negative or zero sizes, huge sizes, wrong FOURCC
        assert!(plan(&bih(3, 2, 12, FOURCC_I420, 100), &bih(3, 2, 24, 0, 0)).is_err());
        assert!(plan(&bih(4, 3, 12, FOURCC_I420, 100), &bih(4, 3, 24, 0, 0)).is_err());
        assert_eq!(
            plan(&bih(4, 2, 12, FOURCC_I420, 11), &o),
            Err(ICERR_BADSIZE)
        );
        assert!(plan(&bih(4, -2, 12, FOURCC_I420, 12), &o).is_err());
        assert!(plan(&bih(0, 2, 12, FOURCC_I420, 12), &o).is_err());
        assert!(
            plan(
                &bih(1 << 20, 2, 12, FOURCC_I420, u32::MAX),
                &bih(1 << 20, 2, 24, 0, 0)
            )
            .is_err()
        );
        assert!(plan(&bih(4, 2, 12, u32::from_le_bytes(*b"YV12"), 12), &o).is_err());
        // an output header that admits a buffer smaller than the frame
        assert_eq!(
            plan(&bih(4, 2, 12, FOURCC_I420, 12), &bih(4, 2, 24, 0, 23)),
            Err(ICERR_BADSIZE)
        );
        // a too-short buffer is never written past
        let p = plan(&bih(4, 2, 12, FOURCC_I420, 12), &o).unwrap();
        assert_eq!(decode(&p, &[0; 11], &mut [0; 24]), ICERR_BADSIZE);
        assert_eq!(decode(&p, &[0; 12], &mut [0; 23]), ICERR_BADSIZE);
    }

    #[test]
    fn fuzzed_headers_stay_in_bounds() {
        let mut seed = 3u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            seed
        };
        for _ in 0..20000 {
            let pick = |r: u32| -> i32 {
                match r % 6 {
                    0 => (r >> 8) as i32,          // anything
                    1 => -((r >> 12) as i32 % 64), // negative
                    2 => 0,
                    3 => (r >> 12) as i32 % 64 + 1, // small, odd or even
                    4 => 8192 + (r >> 20) as i32,   // beyond the limit
                    _ => ((r >> 12) as i32 % 32 + 1) * 2,
                }
            };
            let (w, h, oh) = (pick(next()), pick(next()), pick(next()));
            let c = [FOURCC_I420, FOURCC_IYUV, 0, next()][next() as usize % 4];
            let i = bih(w, h, 12, c, next() % 20000);
            let bits = [16, 24, 32, 8, next() as u16][next() as usize % 5];
            let o = bih(
                w,
                oh,
                bits,
                [0, 3, next()][next() as usize % 3],
                next() % 30000,
            );
            if let Ok(p) = plan(&i, &o) {
                assert!(p.in_len <= i.size_image as usize);
                assert!(o.size_image == 0 || p.out_len <= o.size_image as usize);
                if p.in_len <= 1 << 16 && p.out_len <= 1 << 18 {
                    let src = vec![77u8; p.in_len];
                    let mut dst = vec![0u8; p.out_len];
                    assert_eq!(decode(&p, &src, &mut dst), ICERR_OK);
                }
            }
            // raw header bytes, short or long
            let mut raw = vec![0u8; (next() % 48) as usize];
            raw.iter_mut().for_each(|b| *b = next() as u8);
            let _ = Bih::parse(&raw);
        }
    }
}
