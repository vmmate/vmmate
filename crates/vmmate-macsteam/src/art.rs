//! Grid artwork for Mac Steam from the Windows client's cache. The cache is in the environment,
//! so its files came from the guest: they are never copied as they are. Each is decoded here
//! (a JPEG of at most 8 MiB and 4096 x 4096, zune-jpeg) and re-encoded as vmmate's own PNG
//! (vmmate-dockicon), so what Mac Steam decodes is a plain RGBA PNG vmmate wrote.

use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;

/// The largest cached file read.
pub const MAX_FILE: u64 = 8 << 20;
/// The largest side decoded (Steam's largest library image, the hero, is 3840 x 1240).
pub const MAX_SIDE: usize = 4096;

/// `jpeg` re-encoded as an RGBA PNG; None when it is not a JPEG within the limits or does not
/// decode.
pub fn jpeg_to_png(jpeg: &[u8]) -> Option<Vec<u8>> {
    if jpeg.len() as u64 > MAX_FILE || !jpeg.starts_with(&[0xff, 0xd8, 0xff]) {
        return None;
    }
    let opts = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(MAX_SIDE)
        .set_max_height(MAX_SIDE)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut d = zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(jpeg), opts);
    d.decode_headers().ok()?;
    let (w, h) = d.dimensions()?;
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
        return None;
    }
    let px = d.decode().ok()?;
    if px.len() != w * h * 4 {
        return None;
    }
    vmmate_dockicon::png_rgba(u32::try_from(w).ok()?, u32::try_from(h).ok()?, &px)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid 16x16 baseline JPEG (a colour gradient, written once with Pillow).
    pub(crate) const TINY_JPEG: &[u8] = include_bytes!("../testdata/tiny.jpg");

    #[test]
    fn a_jpeg_becomes_a_png_of_its_size() {
        let png = jpeg_to_png(TINY_JPEG).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(&png[12..16], b"IHDR");
        let w = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let h = u32::from_be_bytes(png[20..24].try_into().unwrap());
        assert_eq!((w, h), (16, 16));
    }

    #[test]
    fn anything_else_is_refused_without_panics() {
        assert_eq!(jpeg_to_png(b""), None);
        assert_eq!(jpeg_to_png(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(jpeg_to_png(&[0xff, 0xd8, 0xff, 0xe0]), None);
        for n in 0..TINY_JPEG.len() {
            let _ = jpeg_to_png(&TINY_JPEG[..n]);
        }
        let mut x: u32 = 7;
        for _ in 0..3000 {
            let mut b = TINY_JPEG.to_vec();
            x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let i = 3 + (x as usize >> 8) % (b.len() - 3);
            b[i] = (x >> 24) as u8;
            if let Some(p) = jpeg_to_png(&b) {
                assert!(p.starts_with(b"\x89PNG"));
            }
        }
    }
}
