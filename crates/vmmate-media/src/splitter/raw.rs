//! Uncompressed DirectShow video types (VIDEOINFOHEADER: YV12, YUY2, UYVY, RGB24, RGB32, RGB565,
//! RGB555) shared by the decoders that output them (`com::mpegdec`, the decoding parser in
//! `com::dsdecode`), and the picture layout a connected type describes.

use super::{
    FORMAT_VIDEOINFO, MEDIATYPE_VIDEO, MediaType, SUBTYPE_RGB24, SUBTYPE_RGB32, SUBTYPE_RGB555,
    SUBTYPE_RGB565, le32,
};
use crate::color::{self, Format};
use crate::mpegvideo;

const BI_RGB: u32 = 0;
const BI_BITFIELDS: u32 = 3;

/// The output layouts, in the order the output pin offers them: (subtype, colour layout, bits
/// per pixel, biCompression).
pub const OUTPUTS: [(u128, Format, u16, u32); 7] = [
    (
        0x32315659_0000_0010_8000_00aa00389b71,
        Format::Yv12,
        12,
        u32::from_le_bytes(*b"YV12"),
    ),
    (
        0x32595559_0000_0010_8000_00aa00389b71,
        Format::Yuy2,
        16,
        u32::from_le_bytes(*b"YUY2"),
    ),
    (
        0x59565955_0000_0010_8000_00aa00389b71,
        Format::Uyvy,
        16,
        u32::from_le_bytes(*b"UYVY"),
    ),
    (SUBTYPE_RGB24, Format::Rgb24, 24, BI_RGB),
    (SUBTYPE_RGB32, Format::Rgb32, 32, BI_RGB),
    (SUBTYPE_RGB565, Format::Rgb565, 16, BI_BITFIELDS),
    (SUBTYPE_RGB555, Format::Rgb555, 16, BI_RGB),
];

/// The uncompressed video types for a `width` x `height` picture (`avg` 100 ns per frame,
/// `ppm` pixels per metre), in offer order: only the layouts this size can be written in.
pub fn raw_video_types(width: u32, height: u32, avg: i64, ppm: (i32, i32)) -> Vec<MediaType> {
    let all: Vec<MediaType> = OUTPUTS
        .iter()
        .map(|&(sub, format, bits, compression)| {
            // biSizeImage: the frame as laid out (RGB rows padded to 4 bytes); sides are at most
            // mpegvideo::MAX_SIDE, so 32-bit RGB at 4096 x 4096 (64 MB) fits
            let size = u32::try_from(format.frame_size(width as usize, height as usize))
                .unwrap_or(u32::MAX);
            let rate =
                (size as u64 * 8 * 10_000_000 / avg.max(1) as u64).min(u32::MAX as u64) as u32;
            let mut f = Vec::with_capacity(88);
            for v in [0i32, 0, width as i32, height as i32, 0, 0, 0, 0] {
                f.extend_from_slice(&v.to_le_bytes());
            }
            f.extend_from_slice(&rate.to_le_bytes());
            f.extend_from_slice(&0u32.to_le_bytes());
            f.extend_from_slice(&avg.to_le_bytes());
            f.extend_from_slice(&40u32.to_le_bytes());
            f.extend_from_slice(&(width as i32).to_le_bytes());
            f.extend_from_slice(&(height as i32).to_le_bytes());
            f.extend_from_slice(&1u16.to_le_bytes());
            f.extend_from_slice(&bits.to_le_bytes());
            f.extend_from_slice(&compression.to_le_bytes());
            f.extend_from_slice(&size.to_le_bytes());
            f.extend_from_slice(&ppm.0.to_le_bytes());
            f.extend_from_slice(&ppm.1.to_le_bytes());
            f.extend_from_slice(&[0u8; 8]);
            MediaType {
                major: MEDIATYPE_VIDEO,
                sub,
                fixed: true,
                temporal: false,
                sample_size: size,
                format_type: FORMAT_VIDEOINFO,
                format: f,
            }
        })
        .collect();
    // only the layouts this size can be written in (no 4:2:0/4:2:2 at odd sizes)
    all.into_iter()
        .filter(|m| out_format(m).is_some())
        .collect()
}

/// An output picture layout from a video type: (layout, width, height, top-down, bytes).
#[derive(Clone, Copy)]
pub struct OutFormat {
    pub format: Format,
    pub width: usize,
    pub height: usize,
    /// RGB with a negative biHeight, or any YUV layout.
    pub top_down: bool,
    pub size: usize,
}

pub fn out_format(m: &MediaType) -> Option<OutFormat> {
    if m.major != MEDIATYPE_VIDEO || m.format_type != FORMAT_VIDEOINFO || m.format.len() < 88 {
        return None;
    }
    let (_, format, _, _) = *OUTPUTS.iter().find(|o| o.0 == m.sub)?;
    let w = le32(&m.format, 52) as i32;
    let h = le32(&m.format, 56) as i32;
    if w <= 0 || h == 0 || w as u32 > mpegvideo::MAX_SIDE || h.unsigned_abs() > mpegvideo::MAX_SIDE
    {
        return None;
    }
    let (width, height) = (w as usize, h.unsigned_abs() as usize);
    // the exact size: a subsampled layout of an odd size is not a type this decoder fills
    if !color::geometry_ok(format, width, height, format.min_stride(width) as isize) {
        return None;
    }
    Some(OutFormat {
        format,
        width,
        height,
        top_down: !format.is_rgb() || h < 0,
        size: format.frame_size(width, height),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// biSizeImage and the sample size are the frame as laid out: RGB rows padded to 4 bytes
    /// (an odd 853-pixel RGB24 row is 2560 bytes, not 2559), and they match what out_format
    /// reads back from the type.
    #[test]
    fn image_size_follows_the_layout() {
        let types = raw_video_types(853, 481, 400_000, (0, 0));
        // odd sides: only RGB layouts
        assert!(types.iter().all(|t| {
            let f = out_format(t).unwrap().format;
            f.is_rgb()
        }));
        for t in &types {
            let of = out_format(t).unwrap();
            let bi_size = le32(&t.format, 68) as usize;
            assert_eq!(bi_size, of.size);
            assert_eq!(t.sample_size as usize, of.size);
        }
        let rgb24 = types.iter().find(|t| t.sub == SUBTYPE_RGB24).unwrap();
        assert_eq!(le32(&rgb24.format, 68), 2560 * 481);
        // even sides keep the YUV layouts at width x height x bpp / 8
        let yv12 = &raw_video_types(640, 480, 400_000, (0, 0))[0];
        assert_eq!(le32(&yv12.format, 68), 640 * 480 * 3 / 2);
    }
}
