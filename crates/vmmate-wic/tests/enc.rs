// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! The encoders (src/enc): every format of each encoder's list and every option, re-decoded by
//! our decoders (PNG, BMP, JPEG) or a small reader here (TIFF), plus the header fields Wine's
//! encoders write and its tests check.

use vmmate_wic::codec::{self, Kind};
use vmmate_wic::enc::{Error, Image, bmp, deflate, jpeg, png, tiff};
use vmmate_wic::fmt::{Fmt, row_bytes};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn byte(&mut self) -> u8 {
        (self.next() >> 24) as u8
    }
}

/// Pixels with padding bits zero and a stride with `pad` spare bytes per row: smooth gradients
/// with noise (`noise` 0: none).
fn pixels(w: u32, h: u32, f: Fmt, pad: usize, noise: u8, seed: u64) -> (Vec<u8>, usize) {
    let rb = row_bytes(w, f.bpp()).unwrap();
    let stride = rb + pad;
    let mut r = Rng(seed | 1);
    let mut v = vec![0u8; stride * h as usize];
    for y in 0..h as usize {
        let row = &mut v[y * stride..y * stride + rb];
        for (i, b) in row.iter_mut().enumerate() {
            let base = (i * 3 + y * 5) as u8;
            *b = if noise == 0 {
                base
            } else {
                base.wrapping_add(r.byte() % noise)
            };
        }
        let bits = (w * f.bpp()) as usize;
        if !bits.is_multiple_of(8) {
            row[rb - 1] &= 0xffu8 << (8 - bits % 8);
        }
    }
    (v, stride)
}

fn palette(n: usize, alpha: bool) -> Vec<u32> {
    (0..n as u32)
        .map(|i| {
            let a = if alpha && i % 3 == 0 { 0x80 } else { 0xff };
            a << 24 | (i * 37 % 256) << 16 | (i * 91 % 256) << 8 | (i * 13 % 256)
        })
        .collect()
}

fn image<'a>(
    w: u32,
    h: u32,
    f: Fmt,
    px: &'a [u8],
    stride: usize,
    pal: Option<&'a [u32]>,
) -> Image<'a> {
    Image {
        width: w,
        height: h,
        fmt: f,
        stride,
        pixels: px,
        palette: pal,
        dpi: (96.0, 96.0),
    }
}

/// Rows of a decoded frame, packed.
fn rows(px: &[u8], stride: usize, rb: usize, h: u32) -> Vec<u8> {
    (0..h as usize)
        .flat_map(|y| px[y * stride..y * stride + rb].to_vec())
        .collect()
}

fn inflate(z: &[u8]) -> Vec<u8> {
    zune_inflate::DeflateDecoder::new(z)
        .decode_zlib()
        .expect("inflate")
}

#[test]
fn deflate_round_trips_every_level() {
    let mut r = Rng(7);
    let mut cases: Vec<Vec<u8>> = vec![vec![], vec![1], vec![1, 2, 3], vec![0; 100_000]];
    cases.push((0..200_000).map(|_| r.byte()).collect());
    cases.push(
        (0..300_000u32)
            .map(|i| (i % 251) as u8 ^ (i / 1000) as u8)
            .collect(),
    );
    cases.push(
        (0..150_000u32)
            .map(|i| {
                if r.next().is_multiple_of(7) {
                    r.byte()
                } else {
                    (i / 3) as u8
                }
            })
            .collect(),
    );
    let text: Vec<u8> = b"the quick brown fox jumps over the lazy dog; "
        .iter()
        .cycle()
        .take(70_000)
        .copied()
        .collect();
    cases.push(text);
    for data in &cases {
        for level in 0..=10 {
            let z = deflate::zlib(data, level).unwrap();
            assert_eq!(&inflate(&z), data, "level {level} len {}", data.len());
            assert_eq!(z[0], 0x78);
            assert_eq!((u16::from(z[0]) << 8 | u16::from(z[1])) % 31, 0);
        }
    }
}

#[test]
fn deflate_compresses() {
    let data: Vec<u8> = (0..100_000u32).map(|i| (i % 64) as u8).collect();
    assert!(deflate::zlib(&data, 6).unwrap().len() < 2000);
    assert_eq!(deflate::adler32(1, b"Wikipedia"), 0x11e6_0398);
    assert_eq!(png::crc32(b"IEND"), 0xae42_6082);
}

fn png_expect(f: Fmt, px: &[u8], stride: usize, w: u32, h: u32) -> (Fmt, Vec<u8>) {
    let rb = row_bytes(w, f.bpp()).unwrap();
    let packed = rows(px, stride, rb, h);
    if f == Fmt::Bgr32 {
        (
            Fmt::Bgr24,
            packed.chunks(4).flat_map(|p| p[..3].to_vec()).collect(),
        )
    } else {
        (f, packed)
    }
}

#[test]
fn png_every_format_filter_and_interlace() {
    for &f in png::FORMATS {
        for (w, h) in [(1, 1), (7, 5), (33, 17), (64, 9)] {
            let (px, stride) = pixels(w, h, f, 3, 50, u64::from(w * h));
            let pal = palette(1 << f.bpp().min(8), true);
            let img = image(w, h, f, &px, stride, f.indexed().then_some(&pal[..]));
            let (efmt, expect) = png_expect(f, &px, stride, w, h);
            for filter in 0..=7 {
                for interlace in [false, true] {
                    let out = png::encode(&img, &png::Options { interlace, filter }).unwrap();
                    assert_eq!(&out[..8], b"\x89PNG\r\n\x1a\n");
                    assert_eq!(out[12 + 4 + 12], u8::from(interlace));
                    let fr = codec::decode(Kind::Png, &out).unwrap();
                    assert_eq!(fr.info.fmt, efmt, "{f:?}");
                    let erb = row_bytes(w, efmt.bpp()).unwrap();
                    assert_eq!(
                        rows(&fr.pixels, fr.stride, erb, h),
                        expect,
                        "{f:?} {w}x{h} filter {filter} interlace {interlace}"
                    );
                    if f.indexed() {
                        assert_eq!(fr.info.palette.as_deref(), Some(&pal[..]));
                    }
                    assert!((fr.info.dpi.0 - 96.0).abs() < 0.05, "{:?}", fr.info.dpi);
                }
            }
        }
    }
}

fn chunks(png: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut v = vec![];
    let mut at = 8;
    while at + 12 <= png.len() {
        let n = u32::from_be_bytes(png[at..at + 4].try_into().unwrap()) as usize;
        let kind = String::from_utf8_lossy(&png[at + 4..at + 8]).into_owned();
        v.push((kind, png[at + 8..at + 8 + n].to_vec()));
        at += 12 + n;
    }
    v
}

#[test]
fn png_chunks_as_wine_writes_them() {
    let (px, stride) = pixels(32, 2, Fmt::Indexed8, 0, 0, 1);
    let pal = palette(300, true);
    let mut img = image(32, 2, Fmt::Indexed8, &px, stride, Some(&pal));
    let c = chunks(&png::encode(&img, &png::Options::default()).unwrap());
    let names: Vec<&str> = c.iter().map(|c| c.0.as_str()).collect();
    assert_eq!(names, ["IHDR", "PLTE", "tRNS", "pHYs", "IDAT", "IEND"]);
    assert_eq!(c[0].1, [0, 0, 0, 32, 0, 0, 0, 2, 8, 3, 0, 0, 0]);
    assert_eq!(c[1].1.len(), 768);
    assert_eq!(c[2].1.len(), 256);
    assert_eq!(c[3].1, [0, 0, 0x0e, 0xc4, 0, 0, 0x0e, 0xc4, 1]);
    // palette alphas all opaque: no tRNS; no resolution: no pHYs
    let opaque: Vec<u32> = pal.iter().map(|c| c | 0xff00_0000).collect();
    img.palette = Some(&opaque[..4]);
    img.dpi = (0.0, 72.0);
    let names: Vec<String> = chunks(&png::encode(&img, &png::Options::default()).unwrap())
        .into_iter()
        .map(|c| c.0)
        .collect();
    assert_eq!(names, ["IHDR", "PLTE", "IDAT", "IEND"]);
    // indexed without a palette: libpng's "Valid palette required" (E_FAIL)
    img.palette = None;
    assert_eq!(
        png::encode(&img, &png::Options::default()).unwrap_err(),
        Error::Corrupt
    );
    // 8 KiB IDAT chunks
    let (px, stride) = pixels(512, 512, Fmt::Bgra32, 0, 255, 3);
    let img = image(512, 512, Fmt::Bgra32, &px, stride, None);
    let c = chunks(&png::encode(&img, &png::Options::default()).unwrap());
    let idat: Vec<usize> = c
        .iter()
        .filter(|c| c.0 == "IDAT")
        .map(|c| c.1.len())
        .collect();
    assert!(idat.len() > 2 && idat[..idat.len() - 1].iter().all(|&n| n == 8192));
    for (f, depth, ctype) in [
        (Fmt::Bgr32, 8, 2),
        (Fmt::Rgba64, 16, 6),
        (Fmt::BlackWhite, 1, 0),
        (Fmt::Gray16, 16, 0),
    ] {
        let (px, stride) = pixels(32, 2, f, 0, 0, 1);
        let c = chunks(
            &png::encode(
                &image(32, 2, f, &px, stride, None),
                &png::Options::default(),
            )
            .unwrap(),
        );
        assert_eq!((c[0].1[8], c[0].1[9]), (depth, ctype), "{f:?}");
    }
}

#[test]
fn bad_images_are_refused() {
    let px = vec![0u8; 100];
    let ok = image(5, 5, Fmt::Bgr24, &px, 15, None);
    let o = png::Options::default();
    assert!(png::encode(&ok, &o).is_ok());
    let short = Image {
        stride: 15,
        height: 7,
        ..ok
    };
    assert_eq!(png::encode(&short, &o).unwrap_err(), Error::Corrupt);
    assert_eq!(
        bmp::encode(&short, &bmp::Options::default()).unwrap_err(),
        Error::Corrupt
    );
    assert_eq!(
        jpeg::encode(&short, &jpeg::Options::default()).unwrap_err(),
        Error::Corrupt
    );
    assert_eq!(
        tiff::encode(&[(short, tiff::Options::default())]).unwrap_err(),
        Error::Corrupt
    );
    let narrow = Image { stride: 14, ..ok };
    assert_eq!(png::encode(&narrow, &o).unwrap_err(), Error::Corrupt);
    let empty = Image { width: 0, ..ok };
    assert_eq!(png::encode(&empty, &o).unwrap_err(), Error::Corrupt);
    let rgb = Image {
        fmt: Fmt::Rgb24,
        ..ok
    };
    assert_eq!(png::encode(&rgb, &o).unwrap_err(), Error::Unsupported);
    assert_eq!(
        bmp::encode(&rgb, &bmp::Options::default()).unwrap_err(),
        Error::Unsupported
    );
    assert_eq!(
        jpeg::encode(&rgb, &jpeg::Options::default()).unwrap_err(),
        Error::Unsupported
    );
    let huge = Image {
        width: u32::MAX,
        height: u32::MAX,
        stride: usize::MAX,
        ..ok
    };
    assert_eq!(png::encode(&huge, &o).unwrap_err(), Error::TooBig);
    let wide = Image {
        width: 70_000,
        height: 1,
        stride: 210_000,
        pixels: &[],
        ..ok
    };
    assert_eq!(
        jpeg::encode(&wide, &jpeg::Options::default()).unwrap_err(),
        Error::Corrupt
    );
    let big = vec![0u8; 210_000];
    let wide = Image {
        pixels: &big,
        ..wide
    };
    assert_eq!(
        jpeg::encode(&wide, &jpeg::Options::default()).unwrap_err(),
        Error::TooBig
    );
    assert_eq!(tiff::encode(&[]).unwrap_err(), Error::Corrupt);
    for c in [2, 3, 8, 99] {
        let o = tiff::Options {
            compression: c,
            quality: 0.0,
        };
        assert_eq!(tiff::encode(&[(ok, o)]).unwrap_err(), Error::Unsupported);
    }
}

fn le32(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}

#[test]
fn bmp_every_format() {
    for &f in bmp::FORMATS {
        for (w, h) in [(1, 1), (7, 5), (33, 3)] {
            let (px, stride) = pixels(w, h, f, 2, 40, 9);
            let pal = palette(1 << f.bpp().min(8), false);
            let indexed = f.indexed() || f == Fmt::BlackWhite;
            let img = image(w, h, f, &px, stride, indexed.then_some(&pal[..]));
            for v5 in [false, true] {
                let out = bmp::encode(
                    &img,
                    &bmp::Options {
                        v5_header_32bpp_bgra: v5,
                    },
                )
                .unwrap();
                let rb = row_bytes(w, f.bpp()).unwrap();
                let fst = rb.next_multiple_of(4);
                assert_eq!(le32(&out, 2) as usize, out.len());
                assert_eq!(le32(&out, 34) as usize, fst * h as usize);
                let fr = codec::decode(Kind::Bmp, &out).unwrap();
                let efmt = if f == Fmt::BlackWhite {
                    Fmt::Indexed1
                } else {
                    f
                };
                assert_eq!(fr.info.fmt, efmt, "{f:?}");
                assert_eq!(
                    rows(&fr.pixels, fr.stride, rb, h),
                    rows(&px, stride, rb, h),
                    "{f:?} {w}x{h}"
                );
                if indexed {
                    assert_eq!(fr.info.palette.as_deref(), Some(&pal[..]));
                }
                assert!((fr.info.dpi.0 - 96.0).abs() < 0.05);
                let hsize = le32(&out, 14);
                let expect = match f {
                    Fmt::Bgra32 if v5 => 124,
                    Fmt::Bgra32 => 108,
                    _ => 40,
                };
                assert_eq!(hsize, expect);
            }
        }
    }
}

#[test]
fn bmp_headers_match_wine_tests() {
    // converter.c check_bmp_format: 32x2, a 256-entry palette
    let pal = palette(256, true);
    for (f, off, bits) in [
        (Fmt::Indexed1, 0x436, 1),
        (Fmt::Indexed4, 0x436, 4),
        (Fmt::Indexed8, 0x436, 8),
        (Fmt::Bgr32, 0x36, 32),
    ] {
        let (px, stride) = pixels(32, 2, f, 0, 0, 1);
        let out = bmp::encode(
            &image(32, 2, f, &px, stride, f.indexed().then_some(&pal[..])),
            &bmp::Options::default(),
        )
        .unwrap();
        assert_eq!(&out[..2], b"BM");
        assert_eq!(le32(&out, 6), 0);
        assert_eq!(le32(&out, 10), off, "{f:?}");
        assert_eq!((le32(&out, 18), le32(&out, 22)), (32, 2));
        assert_eq!(u16::from_le_bytes([out[26], out[27]]), 1);
        assert_eq!(u16::from_le_bytes([out[28], out[29]]), bits);
        let used = if f.indexed() { 256 } else { 0 };
        assert_eq!((le32(&out, 46), le32(&out, 50)), (used, used));
        assert_eq!((le32(&out, 38), le32(&out, 42)), (3780, 3780));
        if f.indexed() {
            assert_eq!(le32(&out, 54), pal[0] | 0xff00_0000);
        }
    }
    let (px, stride) = pixels(4, 2, Fmt::Bgr565, 0, 0, 1);
    let out = bmp::encode(
        &image(4, 2, Fmt::Bgr565, &px, stride, None),
        &bmp::Options::default(),
    )
    .unwrap();
    assert_eq!(
        (le32(&out, 10), le32(&out, 14), le32(&out, 30)),
        (14 + 52, 40, 3)
    );
    assert_eq!(
        (le32(&out, 54), le32(&out, 58), le32(&out, 62)),
        (0xf800, 0x7e0, 0x1f)
    );
    let (px, stride) = pixels(4, 2, Fmt::Bgra32, 0, 0, 1);
    let out = bmp::encode(
        &image(4, 2, Fmt::Bgra32, &px, stride, None),
        &bmp::Options {
            v5_header_32bpp_bgra: true,
        },
    )
    .unwrap();
    assert_eq!((le32(&out, 66), le32(&out, 70)), (0xff00_0000, 0x7352_4742));
    // BlackWhite without a palette: ClrUsed 0, no palette
    let (px, stride) = pixels(8, 1, Fmt::BlackWhite, 0, 0, 1);
    let out = bmp::encode(
        &image(8, 1, Fmt::BlackWhite, &px, stride, None),
        &bmp::Options::default(),
    )
    .unwrap();
    assert_eq!((le32(&out, 10), le32(&out, 46)), (54, 0));
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mse: f64 = a
        .iter()
        .zip(b)
        .map(|(&x, &y)| (f64::from(x) - f64::from(y)).powi(2))
        .sum::<f64>()
        / a.len() as f64;
    10.0 * (255.0f64 * 255.0 / mse.max(1e-9)).log10()
}

/// A photo-like test card: smooth colour fields, edges and mild noise.
fn photo(w: u32, h: u32, bpp: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng(seed);
    let mut v = Vec::with_capacity((w * h) as usize * bpp);
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            let edge = if (x / 37 + y / 23) % 5 == 0 {
                50.0
            } else {
                0.0
            };
            let c = [
                (100.0 + 80.0 * (fx * 6.0).sin() * (fy * 3.0).cos()) + edge,
                (100.0 + 70.0 * (fy * 5.0 + fx).sin()) + edge,
                (90.0 + 100.0 * fx * fy) + edge,
            ];
            for &cc in c.iter().take(bpp) {
                v.push((cc + f32::from(r.byte() % 6)).clamp(0.0, 255.0) as u8);
            }
        }
    }
    v
}

#[test]
fn jpeg_quality_and_options() {
    for (w, h) in [(1, 1), (17, 9), (64, 48), (301, 203)] {
        for &f in jpeg::FORMATS {
            let bpp = (f.bpp() / 8) as usize;
            let px = photo(w, h, bpp, 5);
            let img = Image {
                dpi: (0.0, 0.0),
                ..image(w, h, f, &px, w as usize * bpp, None)
            };
            for sub in 0..=5 {
                for q in [0.0, 0.5, 0.9, 1.0] {
                    let o = jpeg::Options {
                        quality: q,
                        subsampling: sub,
                        suppress_app0: false,
                    };
                    let out = jpeg::encode(&img, &o).unwrap();
                    let fr = codec::decode(Kind::Jpeg, &out).unwrap();
                    assert_eq!(fr.info.fmt, f);
                    let got = rows(&fr.pixels, fr.stride, w as usize * bpp, h);
                    let p = psnr(&got, &px);
                    let need: f64 = match (q, sub, w) {
                        (q, _, _) if q < 0.1 => 10.0,
                        (_, _, 1) => 20.0,
                        (q, _, _) if q < 0.6 => 23.0,
                        (_, _, w) if w < 64 => 28.0,
                        (q, 3, _) if q >= 0.9 => 38.0,
                        _ => 33.0,
                    };
                    assert!(p >= need, "{f:?} {w}x{h} sub {sub} q {q}: {p:.1} dB");
                }
            }
        }
    }
}

#[test]
fn jpeg_psnr_at_quality_0_9() {
    let (w, h) = (256, 256);
    let px = photo(w, h, 3, 11);
    let img = image(w, h, Fmt::Bgr24, &px, w as usize * 3, None);
    for sub in [1, 2, 3, 4] {
        let out = jpeg::encode(
            &img,
            &jpeg::Options {
                subsampling: sub,
                ..jpeg::Options::default()
            },
        )
        .unwrap();
        let fr = codec::decode(Kind::Jpeg, &out).unwrap();
        let p = psnr(&fr.pixels, &px);
        assert!(p >= 35.0, "subsampling {sub}: {p:.1} dB");
    }
}

#[test]
fn jpeg_markers() {
    let px = photo(16, 16, 3, 1);
    let mut img = image(16, 16, Fmt::Bgr24, &px, 48, None);
    let out = jpeg::encode(&img, &jpeg::Options::default()).unwrap();
    assert_eq!(&out[..4], [0xff, 0xd8, 0xff, 0xe0]);
    assert_eq!(&out[6..11], b"JFIF\0");
    assert_eq!(&out[11..18], [1, 1, 1, 0, 96, 0, 96]);
    assert_eq!(&out[out.len() - 2..], [0xff, 0xd9]);
    let fr = codec::decode(Kind::Jpeg, &out).unwrap();
    assert_eq!(fr.info.dpi, (96.0, 96.0));
    img.dpi = (0.0, 0.0);
    let out = jpeg::encode(&img, &jpeg::Options::default()).unwrap();
    assert_eq!(&out[11..18], [1, 1, 0, 0, 1, 0, 1]);
    let out = jpeg::encode(
        &img,
        &jpeg::Options {
            suppress_app0: true,
            ..jpeg::Options::default()
        },
    )
    .unwrap();
    assert_eq!(&out[..4], [0xff, 0xd8, 0xff, 0xdb]);
    assert!(codec::decode(Kind::Jpeg, &out).is_ok());
    // DQT at quality 0.75 is libjpeg's quality 75 table
    let out = jpeg::encode(
        &img,
        &jpeg::Options {
            quality: 0.75,
            suppress_app0: true,
            ..jpeg::Options::default()
        },
    )
    .unwrap();
    assert_eq!(&out[2..10], [0xff, 0xdb, 0, 67, 0, 8, 6, 6]);
    let gray = vec![200u8; 64];
    let out = jpeg::encode(
        &image(8, 8, Fmt::Gray8, &gray, 8, None),
        &jpeg::Options::default(),
    )
    .unwrap();
    let fr = codec::decode(Kind::Jpeg, &out).unwrap();
    assert!(fr.pixels.iter().all(|&p| p.abs_diff(200) <= 1));
}

/// A TIFF reader for what the encoder writes: classic little-endian, strips, compression 1, 5,
/// 8 and 32773, predictor 2.
struct Tiff {
    w: u32,
    h: u32,
    tags: std::collections::BTreeMap<u16, Vec<u32>>,
    data: Vec<u8>,
}

fn read_tiff(b: &[u8]) -> Vec<Tiff> {
    assert_eq!(&b[..4], b"II*\0");
    let mut at = le32(b, 4) as usize;
    let mut frames = vec![];
    while at != 0 {
        let n = u16::from_le_bytes([b[at], b[at + 1]]) as usize;
        let mut tags = std::collections::BTreeMap::new();
        let mut last = 0;
        for e in 0..n {
            let p = at + 2 + 12 * e;
            let tag = u16::from_le_bytes([b[p], b[p + 1]]);
            assert!(tag > last, "tags sorted");
            last = tag;
            let kind = u16::from_le_bytes([b[p + 2], b[p + 3]]);
            let count = le32(b, p + 4) as usize;
            let size = match kind {
                3 => 2,
                4 => 4,
                5 => 8,
                _ => panic!("type {kind}"),
            };
            let off = if size * count > 4 {
                le32(b, p + 8) as usize
            } else {
                p + 8
            };
            let vals: Vec<u32> = match kind {
                3 => (0..count)
                    .map(|i| u32::from(u16::from_le_bytes([b[off + 2 * i], b[off + 2 * i + 1]])))
                    .collect(),
                _ => (0..count * size / 4)
                    .map(|i| le32(b, off + 4 * i))
                    .collect(),
            };
            tags.insert(tag, vals);
        }
        let w = tags[&256][0];
        let h = tags[&257][0];
        let spp = tags[&277][0] as usize;
        let bps = tags[&258][0] as usize;
        let rb = (w as usize * spp * bps).div_ceil(8);
        let rps = tags[&278][0] as usize;
        let mut data = vec![];
        for (s, (&o, &c)) in tags[&273].iter().zip(&tags[&279]).enumerate() {
            let raw = &b[o as usize..(o + c) as usize];
            let rows = rps.min(h as usize - s * rps);
            let mut strip = match tags[&259][0] {
                1 => raw.to_vec(),
                5 => lzw_decode(raw),
                8 => inflate(raw),
                32773 => unpack(raw),
                c => panic!("compression {c}"),
            };
            assert_eq!(strip.len(), rows * rb, "strip {s}");
            if tags.get(&317).is_some_and(|p| p[0] == 2) {
                for row in strip.chunks_mut(rb) {
                    if bps == 16 {
                        for i in spp..rb / 2 {
                            let a = u16::from_le_bytes([row[2 * i], row[2 * i + 1]]);
                            let b =
                                u16::from_le_bytes([row[2 * (i - spp)], row[2 * (i - spp) + 1]]);
                            row[2 * i..2 * i + 2].copy_from_slice(&a.wrapping_add(b).to_le_bytes());
                        }
                    } else {
                        for i in spp..rb {
                            row[i] = row[i].wrapping_add(row[i - spp]);
                        }
                    }
                }
            }
            data.extend(strip);
        }
        let next = at + 2 + 12 * n;
        frames.push(Tiff { w, h, tags, data });
        at = le32(b, next) as usize;
    }
    frames
}

fn unpack(mut b: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    while let Some((&n, rest)) = b.split_first() {
        let n = n as i8;
        if n >= 0 {
            out.extend_from_slice(&rest[..n as usize + 1]);
            b = &rest[n as usize + 1..];
        } else if n != -128 {
            out.extend(std::iter::repeat_n(rest[0], (1 - n as isize) as usize));
            b = &rest[1..];
        } else {
            b = rest;
        }
    }
    out
}

fn lzw_decode(b: &[u8]) -> Vec<u8> {
    let mut pos = 0usize;
    let read = |pos: &mut usize, n: usize| -> Option<usize> {
        let mut v = 0;
        for _ in 0..n {
            let byte = *b.get(*pos / 8)?;
            v = v << 1 | ((byte >> (7 - *pos % 8)) & 1) as usize;
            *pos += 1;
        }
        Some(v)
    };
    let fresh = || (0..258).map(|i| vec![i as u8]).collect::<Vec<Vec<u8>>>();
    let mut table = fresh();
    let mut nbits = 9;
    let mut prev: Option<usize> = None;
    let mut out = vec![];
    while let Some(code) = read(&mut pos, nbits) {
        if code == 257 {
            return out;
        }
        if code == 256 {
            table = fresh();
            nbits = 9;
            prev = None;
            continue;
        }
        let entry = if code < table.len() {
            table[code].clone()
        } else {
            let p = &table[prev.expect("KwKwK after clear")];
            assert_eq!(code, table.len(), "code out of range");
            let mut e = p.clone();
            e.push(p[0]);
            e
        };
        out.extend_from_slice(&entry);
        if let Some(p) = prev {
            let mut e = table[p].clone();
            e.push(entry[0]);
            table.push(e);
        }
        prev = Some(code);
        if table.len() + 1 >= 1 << nbits && nbits < 12 {
            nbits += 1;
        }
    }
    panic!("no EOI");
}

fn tiff_expect(f: Fmt, px: &[u8], stride: usize, w: u32, h: u32) -> Vec<u8> {
    let rb = row_bytes(w, f.bpp()).unwrap();
    let mut v = rows(px, stride, rb, h);
    let spp = match f {
        Fmt::Bgr24 => 3,
        Fmt::Bgra32 | Fmt::Pbgra32 => 4,
        _ => return v,
    };
    for p in v.chunks_mut(spp) {
        p.swap(0, 2);
    }
    v
}

#[test]
fn tiff_every_format_and_compression() {
    for &f in tiff::FORMATS {
        for (w, h) in [(1, 1), (7, 5), (33, 17), (300, 400)] {
            let (px, stride) = pixels(w, h, f, 1, if w == 300 { 4 } else { 60 }, u64::from(w));
            let pal = palette(1 << f.bpp().min(8), true);
            let img = image(w, h, f, &px, stride, f.indexed().then_some(&pal[..]));
            let expect = tiff_expect(f, &px, stride, w, h);
            for compression in [0, 1, 4, 5, 6, 7] {
                for quality in [0.0, 0.3, 1.0] {
                    let out = tiff::encode(&[(
                        img,
                        tiff::Options {
                            compression,
                            quality,
                        },
                    )])
                    .unwrap();
                    let t = &read_tiff(&out)[0];
                    assert_eq!((t.w, t.h), (w, h));
                    assert_eq!(t.data, expect, "{f:?} {w}x{h} compression {compression}");
                    assert_eq!(t.tags[&284], [1]);
                    assert_eq!(t.tags[&296], [2]);
                    assert_eq!(t.tags[&282], [96, 1]);
                    let ct = [1, 1, 0, 0, 5, 32773, 8, 5][compression as usize];
                    assert_eq!(t.tags[&259], [ct]);
                    if f.indexed() {
                        let n = 1usize << f.bpp();
                        let map = &t.tags[&320];
                        assert_eq!(map.len(), 3 * n);
                        assert_eq!(map[1], (pal[1] >> 16 & 0xff) << 8);
                        assert_eq!(map[n + 1], (pal[1] >> 8 & 0xff) << 8);
                        assert_eq!(map[2 * n + 1], (pal[1] & 0xff) << 8);
                    }
                }
            }
        }
    }
}

#[test]
fn tiff_tags_as_wine_sets_them() {
    let cases = [
        (Fmt::Bgr24, 2, 8, 3, None),
        (Fmt::Rgb24, 2, 8, 3, None),
        (Fmt::BlackWhite, 1, 1, 1, None),
        (Fmt::Gray4, 1, 4, 1, None),
        (Fmt::Gray8, 1, 8, 1, None),
        (Fmt::Bgra32, 2, 8, 4, Some(2)),
        (Fmt::Pbgra32, 2, 8, 4, Some(1)),
        (Fmt::Rgb48, 2, 16, 3, None),
        (Fmt::Rgba64, 2, 16, 4, Some(2)),
        (Fmt::Indexed1, 3, 1, 1, None),
        (Fmt::Indexed4, 3, 4, 1, None),
        (Fmt::Indexed8, 3, 8, 1, None),
    ];
    assert_eq!(cases.map(|c| c.0), tiff::FORMATS);
    let frames: Vec<(Vec<u8>, usize)> = cases.iter().map(|c| pixels(13, 4, c.0, 0, 9, 2)).collect();
    let imgs: Vec<(Image, tiff::Options)> = cases
        .iter()
        .zip(&frames)
        .enumerate()
        .map(|(i, (c, (px, stride)))| {
            let mut img = image(13, 4, c.0, px, *stride, None);
            img.dpi = if i == 0 { (0.0, 0.0) } else { (72.5, 300.0) };
            (
                img,
                tiff::Options {
                    compression: (i % 3) as u32 * 3 + 1,
                    quality: 0.0,
                },
            )
        })
        .collect();
    let out = tiff::encode(&imgs).unwrap();
    let t = read_tiff(&out);
    assert_eq!(t.len(), cases.len());
    for ((c, t), (img, _)) in cases.iter().zip(&t).zip(&imgs) {
        assert_eq!(t.tags[&262], [c.1]);
        assert_eq!(t.tags[&258], vec![c.2; c.3 as usize]);
        assert_eq!(t.tags[&277], [c.3]);
        assert_eq!(t.tags.get(&338).map(|v| v[0]), c.4);
        assert!(!t.tags.contains_key(&320));
        assert_eq!(
            t.data,
            tiff_expect(c.0, img.pixels, img.stride, 13, 4),
            "{:?}",
            c.0
        );
    }
    assert!(!t[0].tags.contains_key(&282) && !t[0].tags.contains_key(&296));
    let x = &t[1].tags[&282];
    assert!((f64::from(x[0]) / f64::from(x[1]) - 72.5).abs() < 1e-6);
    assert_eq!(t[1].tags[&283], [300, 1]);
}

#[test]
fn tiff_lzw_long_runs_reset_the_table() {
    let mut r = Rng(99);
    let px: Vec<u8> = (0..1 << 20)
        .map(|i| if i % 3 == 0 { r.byte() } else { (i / 7) as u8 })
        .collect();
    let img = image(1024, 1024, Fmt::Gray8, &px, 1024, None);
    for c in [4, 7] {
        let out = tiff::encode(&[(
            img,
            tiff::Options {
                compression: c,
                quality: 0.0,
            },
        )])
        .unwrap();
        assert_eq!(read_tiff(&out)[0].data, px);
    }
}
#[test]
fn tiff_large_frames_parallel_strips_and_raw_layout() {
    let mut r = Rng(7);
    let (w, h) = (700u32, 600u32);
    let px: Vec<u8> = (0..(w * h * 3) as usize)
        .map(|i| if i % 5 == 0 { r.byte() } else { (i / 11) as u8 })
        .collect();
    let img = image(w, h, Fmt::Bgr24, &px, w as usize * 3, None);
    let want = tiff_expect(Fmt::Bgr24, &px, w as usize * 3, w, h);
    for set in [[0, 1, 1], [5, 6, 4], [1, 7, 0]] {
        let frames: Vec<_> = set
            .iter()
            .map(|&c| {
                (
                    img,
                    tiff::Options {
                        compression: c,
                        quality: 0.0,
                    },
                )
            })
            .collect();
        let out = tiff::encode(&frames).unwrap();
        let pages = read_tiff(&out);
        assert_eq!(pages.len(), 3, "{set:?}");
        for p in &pages {
            assert_eq!(p.data, want, "{set:?}");
        }
    }
}
