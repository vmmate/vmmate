// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// The enc fuzz entry point, shared by fuzz_targets/enc.rs (libFuzzer) and tests/fuzz32.rs (the
// wine-hosted i686 driver), so both fuzz the same code.
use vmmate_wic::codec::{self, Kind};
use vmmate_wic::enc::{Error, Image, bmp, jpeg, png, tiff};
use vmmate_wic::fmt::{ALL, Fmt, row_bytes};

/// Rows equal on their first `w * bpp` bits (padding bits are the encoder's to drop).
fn same_rows(a: &[u8], sa: usize, b: &[u8], sb: usize, w: u32, h: u32, bpp: u32) -> bool {
    let bits = (w * bpp) as usize;
    (0..h as usize).all(|y| {
        let (ra, rb) = (&a[y * sa..], &b[y * sb..]);
        let full = bits / 8;
        if ra[..full] != rb[..full] {
            return false;
        }
        let rest = bits % 8;
        rest == 0 || (ra[full] ^ rb[full]) >> (8 - rest) == 0
    })
}

pub fn run(data: &[u8]) {
    let Some((head, body)) = data.split_first_chunk::<12>() else { return };
    let fmt = ALL[head[0] as usize % ALL.len()];
    let w = u32::from(head[1]) + 1;
    let h = u32::from(head[2]) + 1;
    let pad = usize::from(head[3] & 15);
    let npal = usize::from(head[4]) + usize::from(head[5] & 1) * 256;
    let opts = head[6];
    let short = head[7] == 0xff;
    let dpi = (f64::from(head[8]) * 1.7, f64::from(head[9]));
    let quality = f32::from(head[10]) / 255.0;
    let extra = head[11];
    let rb = row_bytes(w, fmt.bpp()).unwrap();
    let stride = rb + pad;
    let need = stride * (h as usize - 1) + rb - usize::from(short);
    let mut px = vec![0u8; need];
    if !body.is_empty() {
        for (d, s) in px.iter_mut().zip(body.iter().cycle()) {
            *d = *s;
        }
    }
    let pal: Vec<u32> = (0..npal as u32).map(|i| i.wrapping_mul(0x9e37_79b9) ^ u32::from(extra) << 24).collect();
    let img = Image { width: w, height: h, fmt, stride, pixels: &px, palette: (npal > 0).then_some(&pal[..]), dpi };

    let po = png::Options { interlace: opts & 1 != 0, filter: u32::from(opts >> 1 & 7) };
    match png::encode(&img, &po) {
        Ok(out) => {
            let f = codec::decode(Kind::Png, &out).expect("our PNG decodes");
            let (efmt, ebpp) = if fmt == Fmt::Bgr32 { (Fmt::Bgr24, 24) } else { (fmt, fmt.bpp()) };
            assert_eq!(f.info.fmt, efmt);
            if fmt == Fmt::Bgr32 {
                let flat: Vec<u8> = (0..h as usize).flat_map(|y| px[y * stride..y * stride + rb].chunks(4).flat_map(|p| p[..3].to_vec()).collect::<Vec<u8>>()).collect();
                assert!(same_rows(&f.pixels, f.stride, &flat, w as usize * 3, w, h, ebpp));
            } else {
                assert!(same_rows(&f.pixels, f.stride, &px, stride, w, h, ebpp));
            }
            if fmt.indexed() {
                let n = npal.min(1 << fmt.bpp());
                assert_eq!(f.info.palette.as_deref(), Some(&pal[..n]));
            }
        }
        Err(e) => assert!(short || !png::FORMATS.contains(&fmt) || (fmt.indexed() && npal == 0), "{fmt:?} {e:?}"),
    }

    let bo = bmp::Options { v5_header_32bpp_bgra: opts & 16 != 0 };
    match bmp::encode(&img, &bo) {
        Ok(out) => {
            if let Ok(f) = codec::decode(Kind::Bmp, &out) {
                assert!(same_rows(&f.pixels, f.stride, &px, stride, w, h, fmt.bpp()));
            } else {
                assert!(fmt.indexed() || fmt == Fmt::BlackWhite);
            }
            if npal > 0 && (fmt.indexed() || fmt == Fmt::BlackWhite) {
                let f = codec::decode(Kind::Bmp, &out).expect("our BMP with a palette decodes");
                let want: Vec<u32> = pal.iter().take(256).map(|c| c | 0xff00_0000).collect();
                let got = f.info.palette.unwrap_or_default();
                assert!(!got.is_empty() && want.starts_with(&got), "{got:x?}");
            }
        }
        Err(e) => assert!(short || !bmp::FORMATS.contains(&fmt), "{fmt:?} {e:?}"),
    }

    let jo = jpeg::Options { quality, subsampling: u32::from(opts >> 5), suppress_app0: extra & 1 != 0 };
    match jpeg::encode(&img, &jo) {
        Ok(out) => {
            let f = codec::decode(Kind::Jpeg, &out).expect("our JPEG decodes");
            assert_eq!((f.info.width, f.info.height, f.info.fmt), (w, h, fmt));
        }
        Err(e) => assert!(short || !jpeg::FORMATS.contains(&fmt), "{fmt:?} {e:?}"),
    }

    let to = tiff::Options { compression: u32::from(extra >> 4 & 7), quality };
    let second = Image { height: 1 + h / 2, ..img };
    match tiff::encode(&[(img, to), (second, tiff::Options::default())]) {
        Ok(out) => assert!(out.starts_with(b"II*\0")),
        Err(Error::Unsupported) => assert!(!tiff::FORMATS.contains(&fmt) || matches!(to.compression, 2 | 3)),
        Err(e) => assert!(short, "{fmt:?} {e:?}"),
    }
}
