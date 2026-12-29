// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! Decoder tests against images built here with known pixels: every PNG colour type and depth,
//! all five filters, Adam7, transparency keys; BMP layouts; and a no-panic sweep over truncated and
//! mutated files (the DLL is panic=abort: a panic on app data is a crash).

use vmmate_wic::codec::{self, Error, Kind};
use vmmate_wic::fmt::Fmt;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) as u32
    }
}

fn crc32(d: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in d {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn chunk(out: &mut Vec<u8>, ty: &[u8], d: &[u8]) {
    out.extend_from_slice(&(d.len() as u32).to_be_bytes());
    let mut c = ty.to_vec();
    c.extend_from_slice(d);
    out.extend_from_slice(&c);
    out.extend_from_slice(&crc32(&c).to_be_bytes());
}

/// zlib with stored blocks (no compression: the inflater's stored path and the framing)
fn zlib_stored(d: &[u8]) -> Vec<u8> {
    let mut z = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = if d.is_empty() {
        vec![&[][..]]
    } else {
        d.chunks(65535).collect()
    };
    for (i, b) in blocks.iter().enumerate() {
        z.push(u8::from(i == blocks.len() - 1));
        z.extend_from_slice(&(b.len() as u16).to_le_bytes());
        z.extend_from_slice(&(!(b.len() as u16)).to_le_bytes());
        z.extend_from_slice(b);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in d {
        a = (a + x as u32) % 65521;
        b = (b + a) % 65521;
    }
    z.extend_from_slice(&(b << 16 | a).to_be_bytes());
    z
}

fn filter(ft: u8, row: &[u8], prev: &[u8], bpp: usize) -> Vec<u8> {
    (0..row.len())
        .map(|i| {
            let a = if i >= bpp { row[i - bpp] as i16 } else { 0 };
            let b = prev[i] as i16;
            let c = if i >= bpp { prev[i - bpp] as i16 } else { 0 };
            let p = match ft {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) / 2,
                _ => {
                    let p = a + b - c;
                    let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
            };
            row[i].wrapping_sub(p as u8)
        })
        .collect()
}

/// rows of raw PNG samples (packed) -> a PNG file
fn png(
    w: u32,
    h: u32,
    ctype: u8,
    depth: u8,
    rows: &[Vec<u8>],
    interlace: bool,
    extra: &[(&[u8], Vec<u8>)],
) -> Vec<u8> {
    let ch = match ctype {
        2 => 3,
        4 => 2,
        6 => 4,
        _ => 1,
    };
    let bits = ch * depth as usize;
    let bpp = (bits / 8).max(1);
    let mut raw = Vec::new();
    let mut rng = Rng(7);
    let mut emit = |sub: &[Vec<u8>]| {
        let mut prev = vec![0u8; sub.first().map_or(0, Vec::len)];
        for r in sub {
            let ft = (rng.next() % 5) as u8;
            raw.push(ft);
            raw.extend_from_slice(&filter(ft, r, &prev, bpp));
            prev = r.clone();
        }
    };
    if !interlace {
        emit(rows);
    } else {
        for (x0, y0, dx, dy) in [
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ] {
            let xs: Vec<usize> = (x0..w as usize).step_by(dx).collect();
            if xs.is_empty() || y0 >= h as usize {
                continue;
            }
            let sub: Vec<Vec<u8>> = (y0..h as usize)
                .step_by(dy)
                .map(|y| {
                    let mut out = vec![0u8; (xs.len() * bits).div_ceil(8)];
                    for (i, &x) in xs.iter().enumerate() {
                        for k in 0..bits {
                            let sb = x * bits + k;
                            let bit = (rows[y][sb / 8] >> (7 - sb % 8)) & 1;
                            let db = i * bits + k;
                            out[db / 8] |= bit << (7 - db % 8);
                        }
                    }
                    out
                })
                .collect();
            emit(&sub);
        }
    }
    let mut f = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[depth, ctype, 0, 0, u8::from(interlace)]);
    chunk(&mut f, b"IHDR", &ihdr);
    for (t, d) in extra {
        chunk(&mut f, t, d);
    }
    let z = zlib_stored(&raw);
    let half = z.len() / 2;
    chunk(&mut f, b"IDAT", &z[..half]);
    chunk(&mut f, b"IDAT", &z[half..]);
    chunk(&mut f, b"IEND", &[]);
    f
}

fn random_rows(w: u32, h: u32, bits: usize, seed: u64) -> Vec<Vec<u8>> {
    let mut r = Rng(seed);
    (0..h)
        .map(|_| {
            (0..(w as usize * bits).div_ceil(8))
                .map(|_| r.next() as u8)
                .collect()
        })
        .collect()
}

/// clear the pad bits at the end of each packed row (what a decoder may leave as anything)
fn mask_pad(rows: &mut [Vec<u8>], w: u32, bits: usize) {
    let used = w as usize * bits;
    if !used.is_multiple_of(8) {
        for r in rows {
            let last = r.len() - 1;
            r[last] &= 0xffu8 << (8 - used % 8);
        }
    }
}

fn decode(b: &[u8]) -> codec::Frame {
    codec::decode(Kind::sniff(b).expect("sniff"), b).expect("decode")
}

#[test]
fn png_every_type_depth_filter() {
    let (w, h) = (37u32, 11u32);
    for (ctype, depths, ch) in [
        (0u8, &[1u8, 2, 4, 8, 16][..], 1usize),
        (2, &[8, 16], 3),
        (3, &[1, 2, 4, 8], 1),
        (4, &[8, 16], 2),
        (6, &[8, 16], 4),
    ] {
        for &d in depths {
            let bits = ch * d as usize;
            let mut rows = random_rows(w, h, bits, u64::from(ctype) * 100 + u64::from(d));
            mask_pad(&mut rows, w, bits);
            let plte: Vec<u8> = (0..(1u32 << d.min(8)) * 3).map(|i| (i * 7) as u8).collect();
            let extra: Vec<(&[u8], Vec<u8>)> = if ctype == 3 {
                vec![(b"PLTE", plte)]
            } else {
                vec![]
            };
            for interlace in [false, true] {
                let f = decode(&png(w, h, ctype, d, &rows, interlace, &extra));
                let fmt = f.info.fmt;
                assert_eq!((f.info.width, f.info.height), (w, h));
                let want_fmt = match (ctype, d) {
                    (0, 1) => Fmt::BlackWhite,
                    (0, 2) => Fmt::Gray2,
                    (0, 4) => Fmt::Gray4,
                    (0, 8) => Fmt::Gray8,
                    (0, _) => Fmt::Gray16,
                    (2, 8) => Fmt::Bgr24,
                    (2, _) => Fmt::Rgb48,
                    (3, 1) => Fmt::Indexed1,
                    (3, 2) => Fmt::Indexed2,
                    (3, 4) => Fmt::Indexed4,
                    (3, _) => Fmt::Indexed8,
                    (4 | 6, 8) => Fmt::Bgra32,
                    _ => Fmt::Rgba64,
                };
                assert_eq!(fmt, want_fmt, "ctype {ctype} depth {d}");
                for (y, src) in rows.iter().enumerate() {
                    let got = &f.pixels[y * f.stride..(y + 1) * f.stride];
                    let want: Vec<u8> = match (ctype, d) {
                        (0 | 3, 1..=8) => src.clone(),
                        (2, 8) => src.chunks(3).flat_map(|p| [p[2], p[1], p[0]]).collect(),
                        (6, 8) => src
                            .chunks(4)
                            .flat_map(|p| [p[2], p[1], p[0], p[3]])
                            .collect(),
                        (4, 8) => src
                            .chunks(2)
                            .flat_map(|p| [p[0], p[0], p[0], p[1]])
                            .collect(),
                        (4, 16) => src
                            .chunks(4)
                            .flat_map(|p| [p[1], p[0], p[1], p[0], p[1], p[0], p[3], p[2]])
                            .collect(),
                        _ => src.chunks(2).flat_map(|p| [p[1], p[0]]).collect(),
                    };
                    assert_eq!(
                        got,
                        &want[..],
                        "ctype {ctype} depth {d} interlace {interlace} row {y}"
                    );
                }
            }
        }
    }
}

#[test]
fn png_transparency_and_resolution() {
    let (w, h) = (5u32, 3u32);
    // RGB8 with a colour key: alpha 0 exactly where the pixel matches (low bytes of the key)
    let mut rows = random_rows(w, h, 24, 3);
    rows[1][3..6].copy_from_slice(&[9, 8, 7]);
    let key = vec![0, 9, 0, 8, 0, 7];
    let mut phys = 3780u32.to_be_bytes().to_vec();
    phys.extend_from_slice(&2835u32.to_be_bytes());
    phys.push(1);
    let f = decode(&png(
        w,
        h,
        2,
        8,
        &rows,
        false,
        &[(b"tRNS", key), (b"pHYs", phys)],
    ));
    assert_eq!(f.info.fmt, Fmt::Bgra32);
    assert_eq!(&f.pixels[f.stride + 4..f.stride + 8], &[7, 8, 9, 0]);
    assert!((f.info.dpi.0 - 96.012).abs() < 1e-9 && (f.info.dpi.1 - 72.009).abs() < 1e-9);
    // gray 4-bit with a key: indexed with Wine's computed palette
    let rows = random_rows(w, h, 4, 4);
    let f = decode(&png(w, h, 0, 4, &rows, false, &[(b"tRNS", vec![0, 5])]));
    assert_eq!(f.info.fmt, Fmt::Indexed4);
    let p = f.info.palette.unwrap();
    assert_eq!(p.len(), 16);
    assert_eq!(p[5], 0x0055_5555);
    assert_eq!(p[15], 0xffff_ffff);
    // palette with partial tRNS: alpha for the first entries, 255 after
    let rows = random_rows(w, h, 8, 5);
    let plte: Vec<u8> = (0..256 * 3).map(|i| i as u8).collect();
    let f = decode(&png(
        w,
        h,
        3,
        8,
        &rows,
        false,
        &[(b"PLTE", plte), (b"tRNS", vec![1, 2])],
    ));
    let p = f.info.palette.unwrap();
    assert_eq!(p[0] >> 24, 1);
    assert_eq!(p[1] >> 24, 2);
    assert_eq!(p[2], 0xff06_0708);
    assert_eq!(f.info.dpi, (96.0, 96.0));
}

fn bmp(
    w: i32,
    h: i32,
    bits: u16,
    compression: u32,
    masks: Option<[u32; 4]>,
    pal: &[u32],
    data: &[u8],
) -> Vec<u8> {
    let hsize: u32 = if masks.is_some_and(|m| m[3] != 0) {
        124
    } else {
        40
    };
    let mut info = Vec::new();
    for v in [hsize, w as u32, h as u32] {
        info.extend_from_slice(&v.to_le_bytes());
    }
    info.extend_from_slice(&1u16.to_le_bytes());
    info.extend_from_slice(&bits.to_le_bytes());
    for v in [compression, data.len() as u32, 2835, 0, pal.len() as u32, 0] {
        info.extend_from_slice(&v.to_le_bytes());
    }
    let mut extra = Vec::new();
    if let Some(m) = masks {
        if hsize == 124 {
            for v in m {
                info.extend_from_slice(&v.to_le_bytes());
            }
            info.resize(124, 0);
        } else {
            for v in &m[..3] {
                extra.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    let off = 14 + info.len() + extra.len() + 4 * pal.len();
    let mut f = b"BM".to_vec();
    f.extend_from_slice(&((off + data.len()) as u32).to_le_bytes());
    f.extend_from_slice(&[0; 4]);
    f.extend_from_slice(&(off as u32).to_le_bytes());
    f.extend_from_slice(&info);
    f.extend_from_slice(&extra);
    for c in pal {
        f.extend_from_slice(&c.to_le_bytes());
    }
    f.extend_from_slice(data);
    f
}

#[test]
fn bmp_layouts() {
    // 24-bit bottom-up, 3x2: file rows padded to 4 bytes, output top-down, tight
    let data = [
        1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0, 0, 11, 12, 13, 14, 15, 16, 17, 18, 19, 0, 0, 0,
    ];
    let f = decode(&bmp(3, 2, 24, 0, None, &[], &data));
    assert_eq!(f.info.fmt, Fmt::Bgr24);
    assert_eq!(
        f.pixels,
        [
            11, 12, 13, 14, 15, 16, 17, 18, 19, 1, 2, 3, 4, 5, 6, 7, 8, 9
        ]
    );
    assert_eq!(f.info.dpi.1, 96.0, "yppm 0 means 96 dpi for both");
    // top-down
    let f = decode(&bmp(3, -2, 24, 0, None, &[], &data));
    assert_eq!(&f.pixels[..9], &[1, 2, 3, 4, 5, 6, 7, 8, 9]);
    // 4-bit with a short palette: alpha forced to 255
    let f = decode(&bmp(
        3,
        1,
        4,
        0,
        None,
        &[0x0011_2233, 0x0044_5566],
        &[0x10, 0x10, 0, 0],
    ));
    assert_eq!(f.info.fmt, Fmt::Indexed4);
    assert_eq!(f.info.palette.unwrap(), vec![0xff11_2233, 0xff44_5566]);
    assert_eq!(f.pixels, [0x10, 0x10]);
    // bitfields: 565 (40-byte header + masks), BGRA (V5 with alpha mask), unknown masks declined
    let f = decode(&bmp(
        2,
        1,
        16,
        3,
        Some([0xf800, 0x7e0, 0x1f, 0]),
        &[],
        &[1, 2, 3, 4],
    ));
    assert_eq!(f.info.fmt, Fmt::Bgr565);
    let f = decode(&bmp(
        1,
        1,
        32,
        3,
        Some([0xff_0000, 0xff00, 0xff, 0xff00_0000]),
        &[],
        &[1, 2, 3, 4],
    ));
    assert_eq!(
        (f.info.fmt, &f.pixels[..]),
        (Fmt::Bgra32, &[1u8, 2, 3, 4][..])
    );
    let b = bmp(
        1,
        1,
        32,
        3,
        Some([0xff, 0xff00, 0xff_0000, 0]),
        &[],
        &[1, 2, 3, 4],
    );
    assert_eq!(codec::decode(Kind::Bmp, &b).err(), Some(Error::Unsupported));
    // RLE8: the codec decodes it (codec/bmp.rs Rle; the COM layer serves it only with
    // VMMATE_WIC2=1, else it is Wine's)
    let b = bmp(1, 1, 8, 1, None, &[0], &[1, 0, 0, 1]);
    assert_eq!(
        codec::decode(Kind::Bmp, &b).map(|f| f.info.fmt),
        Ok(Fmt::Bgr32)
    );
}

#[test]
fn damaged_files_never_panic() {
    let mut files = vec![
        png(17, 9, 6, 8, &random_rows(17, 9, 32, 1), true, &[]),
        png(
            17,
            9,
            3,
            2,
            &random_rows(17, 9, 2, 2),
            false,
            &[(b"PLTE", vec![1; 12])],
        ),
        png(
            17,
            9,
            0,
            16,
            &random_rows(17, 9, 16, 3),
            false,
            &[(b"tRNS", vec![0, 1])],
        ),
        bmp(5, 3, 8, 0, None, &[0; 256], &[7; 24]),
    ];
    if let Ok(dir) = std::env::var("VMMATE_WIC_CORPUS") {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if let Ok(b) = std::fs::read(e.path())
                && b.len() < 200_000
            {
                files.push(b);
            }
        }
    }
    let mut r = Rng(99);
    for f in &files {
        let kind = Kind::sniff(f).unwrap_or(Kind::Png);
        for cut in (0..f.len()).step_by((f.len() / 64).max(1)) {
            let _ = codec::decode(kind, &f[..cut]);
        }
        for _ in 0..300 {
            let mut m = f.clone();
            for _ in 0..1 + r.next() % 4 {
                let i = r.next() as usize % m.len();
                m[i] = r.next() as u8;
            }
            let _ = codec::decode(Kind::sniff(&m).unwrap_or(kind), &m);
        }
    }
}

#[test]
fn absurd_sizes_are_declined_before_allocating() {
    let mut ihdr = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut h = Vec::new();
    h.extend_from_slice(&0x7fff_ffffu32.to_be_bytes());
    h.extend_from_slice(&0x7fff_ffffu32.to_be_bytes());
    h.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut ihdr, b"IHDR", &h);
    chunk(&mut ihdr, b"IDAT", &zlib_stored(&[0; 16]));
    assert_eq!(codec::decode(Kind::Png, &ihdr).err(), Some(Error::TooBig));
    // within the cap, but 16 bytes of IDAT cannot inflate to 4000x4000 RGBA rows (deflate's
    // ratio is at most 1032:1): refused before the 64 MB frame is allocated
    let mut p = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut h = Vec::new();
    h.extend_from_slice(&4000u32.to_be_bytes());
    h.extend_from_slice(&4000u32.to_be_bytes());
    h.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut p, b"IHDR", &h);
    chunk(&mut p, b"IDAT", &zlib_stored(&[0; 16]));
    assert_eq!(codec::decode(Kind::Png, &p).err(), Some(Error::Corrupt));
    // a chunk length near 4 GiB (wraps the offset on the 32-bit face)
    let mut q = p[..33].to_vec();
    q.extend_from_slice(&0xffff_fff0u32.to_be_bytes());
    q.extend_from_slice(b"IDAT\0\0\0\0");
    assert_eq!(codec::decode(Kind::Png, &q).err(), Some(Error::Corrupt));
}

/// Many IDAT chunks are joined (fallibly) and inflated into a buffer sized past the limit: a few
/// bytes of surplus data decode, surplus past the limit (+64 KiB) is refused, never grown into.
#[test]
fn idat_pieces_and_surplus_data() {
    let (w, h) = (16u32, 16u32);
    let rows: Vec<u8> = (0..h)
        .flat_map(|y| std::iter::once(0u8).chain((0..w * 3).map(move |x| (x * 7 + y * 13) as u8)))
        .collect();
    let file = |surplus: usize, pieces: usize| {
        let mut raw = rows.clone();
        raw.resize(rows.len() + surplus, 0x55);
        let z = zlib_stored(&raw);
        let mut f = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
        chunk(&mut f, b"IHDR", &ihdr);
        for c in z.chunks(z.len().div_ceil(pieces)) {
            chunk(&mut f, b"IDAT", c);
        }
        chunk(&mut f, b"IEND", &[]);
        f
    };
    for pieces in [1, 2, 7, 40] {
        let fr = decode(&file(100, pieces));
        // 24bppBGR: PNG's RGB swapped
        let want: Vec<u8> = rows
            .chunks(1 + 3 * w as usize)
            .flat_map(|r| {
                r[1..]
                    .chunks(3)
                    .flat_map(|p| [p[2], p[1], p[0]])
                    .collect::<Vec<_>>()
            })
            .collect();
        let got: Vec<u8> = (0..h as usize)
            .flat_map(|y| fr.pixels[y * fr.stride..][..3 * w as usize].to_vec())
            .collect();
        assert_eq!(got, want, "{pieces} pieces");
        assert_eq!(
            codec::decode(Kind::Png, &file(200_000, pieces)).err(),
            Some(Error::Corrupt),
            "{pieces} pieces, surplus past the limit"
        );
    }
}

/// A JPEG (SOI, DQT, DHT, SOFn, SOS, scan data, EOI) of `w` x `h`, 3 components 4:4:4. One-symbol
/// tables (DC category 0, AC EOB, one-bit codes) and all-zero bits: a flat frame, every block two
/// bits, so a sequential file's scan reads cleanly (codec/jpegscan.rs).
fn jpeg_header(sof: u8, w: u16, h: u16) -> Vec<u8> {
    let mut j = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
    j.extend_from_slice(&[1u8; 64]);
    for class in [0x00u8, 0x10] {
        j.extend_from_slice(&[0xff, 0xc4, 0, 20, class, 1]);
        j.extend_from_slice(&[0u8; 16]);
    }
    j.extend_from_slice(&[0xff, sof, 0, 17, 8]);
    j.extend_from_slice(&h.to_be_bytes());
    j.extend_from_slice(&w.to_be_bytes());
    j.extend_from_slice(&[3, 1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0]);
    // a progressive frame's first scan is a DC scan (Ss 0 needs Se 0, else JERR_BAD_PROGRESSION)
    let se = if sof == 0xc2 { 0 } else { 63 };
    j.extend_from_slice(&[0xff, 0xda, 0, 12, 3, 1, 0, 2, 0, 3, 0, 0, se, 0]);
    let blocks = usize::from(w).div_ceil(8) * usize::from(h).div_ceil(8) * 3;
    j.resize(j.len() + (blocks * 2).div_ceil(8), 0);
    j.extend_from_slice(&[0xff, 0xd9]);
    j
}

/// A progressive JPEG's coefficient planes (zune-jpeg allocates them infallibly) count against
/// the frame cap with the frame: a size whose frame fits alone is declined when progressive.
#[test]
fn progressive_jpeg_coefficients_count_against_the_cap() {
    let cap = vmmate_wic::fmt::MAX_FRAME_BYTES;
    // 24bppBGR frame within the cap, frame + 2 bytes per sample per component past it
    let side = ((cap / 3) as f64).sqrt() as u16 - 64;
    let side = side.min(65000);
    let (size, coeff) = (
        3 * side as usize * side as usize,
        6 * side as usize * side as usize,
    );
    assert!(size <= cap && size + coeff > cap, "{side}");
    let (hb, hp) = (jpeg_header(0xc0, side, side), jpeg_header(0xc2, side, side));
    let base = codec::open(Kind::Jpeg, &hb);
    assert!(base.is_ok(), "baseline {side}x{side}: {:?}", base.err());
    let prog = codec::open(Kind::Jpeg, &hp);
    assert_eq!(prog.err(), Some(Error::TooBig));
    // small progressive files still open
    assert!(codec::open(Kind::Jpeg, &jpeg_header(0xc2, 640, 480)).is_ok());
}

/// `VMMATE_WIC_BENCH=a.png,b.jpg cargo test --release -p vmmate-wic --test decode bench -- --ignored --nocapture`
#[test]
#[ignore = "timing, run by hand"]
fn bench() {
    let Ok(list) = std::env::var("VMMATE_WIC_BENCH") else {
        return;
    };
    for p in list.split(',') {
        let b = std::fs::read(p).expect("bench file");
        let kind = Kind::sniff(&b).expect("kind");
        let mut best = f64::MAX;
        for _ in 0..10 {
            let t = std::time::Instant::now();
            let f = codec::decode(kind, &b).expect("decode");
            best = best.min(t.elapsed().as_secs_f64());
            std::hint::black_box(f);
        }
        println!("bench {p}: {:.3} ms", best * 1e3);
    }
}

/// libpng's chunk header rule (png_read_chunk_header, PNG_CHUNK_NAME_VALID): a type that is not four
/// letters with an upper-case third one breaks the stream, and a file without IEND is cut short;
/// both are Wine's decoder's (diff-fuzz seed 2 cases 171, 388, 1458). Private and
/// ancillary chunks with valid types stay ours.
#[test]
fn png_chunk_types_and_iend_follow_libpng() {
    let rows = vec![vec![10u8, 20, 30]];
    let ok = |extra: &[(&[u8], Vec<u8>)]| png(1, 1, 2, 8, &rows, false, extra);
    for ty in [&b"prVt"[..], b"zzZz", b"tEXt"] {
        assert!(
            codec::decode(Kind::Png, &ok(&[(ty, vec![1, 2, 3])])).is_ok(),
            "{ty:?} stays ours"
        );
    }
    for ty in [
        &b"p\xffYs"[..],
        b"\tHYs",
        b"phys",
        b"pH1s",
        b"pH s",
        b"pHY\x80",
    ] {
        assert_eq!(
            codec::decode(Kind::Png, &ok(&[(ty, vec![1, 2, 3])])).err(),
            Some(Error::Corrupt),
            "{ty:?}"
        );
    }
    let f = ok(&[]);
    let iend = f.len() - 12;
    assert_eq!(&f[iend + 4..iend + 8], b"IEND");
    let mut bad = f.clone();
    bad[iend + 7] = 0xf2;
    assert_eq!(
        codec::decode(Kind::Png, &bad).err(),
        Some(Error::Corrupt),
        "mangled IEND"
    );
    for cut in [iend, iend + 4, iend + 7] {
        assert_eq!(
            codec::decode(Kind::Png, &f[..cut]).err(),
            Some(Error::Corrupt),
            "cut at {cut}"
        );
    }
    // Wine's walk reads the 8-byte header only: IEND's CRC cut short or missing is still an IEND
    for cut in [iend + 8, f.len() - 1] {
        assert!(codec::decode(Kind::Png, &f[..cut]).is_ok(), "cut at {cut}");
    }
    let mut trailing = f.clone();
    trailing.extend_from_slice(b"junk after IEND");
    assert!(
        codec::decode(Kind::Png, &trailing).is_ok(),
        "bytes after IEND are not read"
    );
}

/// libpng's chunk rules as Wine's decoder meets them (png_read_info, then png_read_image; no
/// png_read_end): an unknown critical chunk before the image data is an error, chunks after the
/// first run of IDATs are never read, and the ancillary chunks it does read keep libpng's first
/// valid one (block PP1: every answer here is Linux Wine 9.0's, libpng 1.6.40).
#[test]
fn png_chunk_order_follows_libpng() {
    let rows = vec![vec![10u8, 20, 30, 40, 50, 60]];
    let rgb = |extra: &[(&[u8], Vec<u8>)]| png(2, 1, 2, 8, &rows, false, extra);
    let corrupt = |b: &[u8], what: &str| {
        assert_eq!(
            codec::decode(Kind::Png, b).err(),
            Some(Error::Corrupt),
            "{what}"
        );
    };
    // png_handle_unknown: "unhandled critical chunk"; ancillary and private ones are skipped
    corrupt(&rgb(&[(b"ABCD", vec![1, 2, 3, 4])]), "critical before IDAT");
    corrupt(&rgb(&[(b"CgBI", vec![0x50, 0, 0x20, 6])]), "Apple's CgBI");
    assert!(codec::decode(Kind::Png, &rgb(&[(b"abCd", vec![1])])).is_ok());
    // chunks after the image data are never read: a critical one, a pHYs, a second IHDR
    let plain = rgb(&[]);
    let iend = plain.len() - 12;
    for (ty, d) in [
        (&b"ABCD"[..], vec![1u8, 2, 3, 4]),
        (
            b"pHYs",
            [&2835u32.to_be_bytes()[..], &2835u32.to_be_bytes(), &[1]].concat(),
        ),
        (b"IHDR", vec![0; 13]),
    ] {
        let mut f = plain[..iend].to_vec();
        chunk(&mut f, ty, &d);
        f.extend_from_slice(&plain[iend..]);
        let fr = decode(&f);
        assert_eq!(fr.info.dpi, (96.0, 96.0), "{ty:?} after IDAT");
        assert_eq!(fr.pixels, decode(&plain).pixels, "{ty:?} after IDAT");
    }
    // pHYs: the first one of 9 bytes
    let phys =
        |ppm: u32, extra: &[u8]| [&ppm.to_be_bytes()[..], &ppm.to_be_bytes(), &[1], extra].concat();
    let dpi = |f: &[u8]| decode(f).info.dpi.0.round();
    assert_eq!(
        dpi(&rgb(&[
            (b"pHYs", phys(2835, &[])),
            (b"pHYs", phys(11811, &[]))
        ])),
        72.0
    );
    assert_eq!(dpi(&rgb(&[(b"pHYs", phys(2835, &[0]))])), 96.0);
    assert_eq!(
        dpi(&rgb(&[
            (b"pHYs", phys(2835, &[0])),
            (b"pHYs", phys(11811, &[]))
        ])),
        300.0
    );
    // IHDR: once, 13 bytes
    let mut ihdr = plain[..8].to_vec();
    chunk(&mut ihdr, b"IHDR", &[&plain[16..29], &[0][..]].concat());
    ihdr.extend_from_slice(&plain[33..]);
    corrupt(&ihdr, "IHDR of 14 bytes");
    let mut two = plain[..33].to_vec();
    two.extend_from_slice(&plain[8..]);
    corrupt(&two, "second IHDR");
}

/// The image data is the first run of IDATs (png_read_IDAT_data): a zlib stream that does not end
/// there (its last bytes or its Adler-32 in an IDAT after another chunk) is "Not enough image data"
/// in Wine's decoder; a complete stream ignores IDATs after another chunk.
#[test]
fn png_split_idat_follows_libpng() {
    let rows: Vec<u8> = (0..4u8).flat_map(|y| [0, y, y + 1, y + 2]).collect();
    let z = zlib_stored(&rows);
    let file = |first: &[u8], second: &[u8]| {
        let mut f = b"\x89PNG\r\n\x1a\n".to_vec();
        chunk(&mut f, b"IHDR", &[0, 0, 0, 3, 0, 0, 0, 4, 8, 0, 0, 0, 0]);
        chunk(&mut f, b"IDAT", first);
        chunk(&mut f, b"tEXt", b"Comment\0x");
        chunk(&mut f, b"IDAT", second);
        chunk(&mut f, b"IEND", &[]);
        f
    };
    for cut in [z.len() / 2, z.len() - 6, z.len() - 4, z.len() - 1] {
        assert_eq!(
            codec::decode(Kind::Png, &file(&z[..cut], &z[cut..])).err(),
            Some(Error::Corrupt),
            "stream cut at {cut} of {}",
            z.len()
        );
    }
    let f = decode(&file(&z, b"\x01\x02garbage"));
    assert_eq!(&f.pixels[..3], &[0, 1, 2]);
    assert_eq!(&f.pixels[3 * f.stride..][..3], &[3, 4, 5]);
    // the stream position Wine's decoder leaves: after the first run
    let b = file(&z, b"x");
    assert_eq!(codec::png::data_end(&b), Some(33 + 12 + z.len()));
}

/// PLTE and tRNS as libpng 1.6.40 handles them before the image data (Linux Wine 9.0's answers;
/// libpng 1.6.51, CrossOver 26.3's, errors on fewer of them, and those files are Wine's anyway).
#[test]
fn png_palette_and_key_follow_libpng() {
    let (w, h) = (4u32, 2u32);
    let rows = random_rows(w, h, 4, 9);
    let pal = |extra: &[(&[u8], Vec<u8>)]| png(w, h, 3, 4, &rows, false, extra);
    let plte = |n: usize| (0..3 * n).map(|i| i as u8).collect::<Vec<u8>>();
    let corrupt = |b: &[u8], what: &str| {
        assert_eq!(
            codec::decode(Kind::Png, b).err(),
            Some(Error::Corrupt),
            "{what}"
        );
    };
    // a 4-bit image keeps 16 entries of a longer palette; alphas for more than that are ignored
    let f = decode(&pal(&[(b"PLTE", plte(20))]));
    assert_eq!(f.info.palette.as_ref().map(Vec::len), Some(16));
    let f = decode(&pal(&[(b"PLTE", plte(20)), (b"tRNS", vec![7; 18])]));
    assert!(f.info.palette.unwrap().iter().all(|c| c >> 24 == 0xff));
    let f = decode(&pal(&[(b"PLTE", plte(16)), (b"tRNS", vec![7; 16])]));
    assert!(f.info.palette.unwrap().iter().all(|c| c >> 24 == 7));
    // tRNS before PLTE, or empty: ignored
    for extra in [
        &[(&b"tRNS"[..], vec![7u8; 4]), (b"PLTE", plte(16))][..],
        &[(b"PLTE", plte(16)), (b"tRNS", vec![])],
    ] {
        assert!(
            decode(&pal(extra))
                .info
                .palette
                .unwrap()
                .iter()
                .all(|c| c >> 24 == 0xff)
        );
    }
    corrupt(
        &pal(&[(b"PLTE", plte(16)), (b"PLTE", plte(16))]),
        "second PLTE",
    );
    corrupt(&pal(&[(b"PLTE", vec![0; 31])]), "PLTE of 31 bytes");
    corrupt(&pal(&[(b"PLTE", vec![])]), "empty PLTE");
    corrupt(&pal(&[]), "no PLTE before IDAT");
    // RGB: an empty PLTE fails png_set_PLTE, a ragged one is ignored, one after a key is Wine's
    let rgb_rows = random_rows(w, h, 24, 10);
    let rgb = |extra: &[(&[u8], Vec<u8>)]| png(w, h, 2, 8, &rgb_rows, false, extra);
    corrupt(&rgb(&[(b"PLTE", vec![])]), "RGB with an empty PLTE");
    assert_eq!(decode(&rgb(&[(b"PLTE", vec![0; 31])])).info.fmt, Fmt::Bgr24);
    corrupt(
        &rgb(&[(b"tRNS", vec![0; 6]), (b"PLTE", plte(4))]),
        "key before PLTE",
    );
    assert_eq!(decode(&rgb(&[(b"tRNS", vec![0; 7])])).info.fmt, Fmt::Bgr24);
    // gray: PLTE ignored (twice: an error up to libpng 1.6.46, a benign error from 1.6.47; Wine's
    // decoder answers it either way), a key of 2 bytes only, the first one
    let g_rows = random_rows(w, h, 8, 11);
    let gray = |extra: &[(&[u8], Vec<u8>)]| png(w, h, 0, 8, &g_rows, false, extra);
    assert_eq!(decode(&gray(&[(b"PLTE", vec![])])).info.fmt, Fmt::Gray8);
    corrupt(
        &gray(&[(b"PLTE", plte(2)), (b"PLTE", plte(2))]),
        "gray, second PLTE",
    );
    assert_eq!(
        decode(&gray(&[(b"tRNS", vec![0, 5, 0])])).info.fmt,
        Fmt::Gray8
    );
    let f = decode(&gray(&[(b"tRNS", vec![0, 5]), (b"tRNS", vec![0, 9])]));
    let p = f.info.palette.unwrap();
    assert_eq!((p[5] >> 24, p[9] >> 24), (0, 0xff));
}

/// png_check_IHDR's default user limits: a side over 1000000 pixels is an error in Wine's decoder.
#[test]
fn png_sides_past_libpngs_limit_are_wines() {
    let side = |w: u32, h: u32| {
        let rows = vec![vec![0u8; (w as usize).div_ceil(8)]; h as usize];
        codec::decode(Kind::Png, &png(w, h, 0, 1, &rows, false, &[])).map(|f| f.info.width)
    };
    assert_eq!(side(1_000_000, 1), Ok(1_000_000));
    assert_eq!(side(1_000_001, 1), Err(Error::TooBig));
    assert_eq!(side(1, 1_000_001), Err(Error::TooBig));
}

/// JPEG resolution from the JFIF APP0 as libjpeg reads it (zune-jpeg 0.5.15 reports the SOF
/// precision as the density unit, so ours answered 96 for every file), and a file without an EOI
/// after its scan is Wine's decoder's (libjpeg.c suspends at the end of the stream: E_FAIL).
#[test]
fn jpeg_jfif_density_and_eoi_follow_libjpeg() {
    let base = include_bytes!("difffuzz_regress/jpeg-case4.jpg");
    assert_eq!(&base[6..11], b"JFIF\0");
    let with = |unit: u8, x: u16, y: u16| {
        let mut b = base.to_vec();
        b[13] = unit;
        b[14..16].copy_from_slice(&x.to_be_bytes());
        b[16..18].copy_from_slice(&y.to_be_bytes());
        codec::decode(Kind::Jpeg, &b).expect("decodes").info.dpi
    };
    assert_eq!(with(0, 72, 72), (96.0, 96.0));
    assert_eq!(with(1, 300, 150), (300.0, 150.0));
    assert_eq!(with(1, 0, 0), (0.0, 0.0));
    assert!((with(2, 28, 40).0 - 71.12).abs() < 1e-9);
    assert_eq!(with(3, 72, 72), (96.0, 96.0));
    // the last JFIF APP0 before the scan wins; an APP0 of 13 data bytes is not JFIF to libjpeg
    let app0 = |unit: u8, d: u16, len: u16| {
        let mut s = vec![0xff, 0xe0];
        s.extend_from_slice(&len.to_be_bytes());
        let mut body = b"JFIF\0\x01\x01".to_vec();
        body.push(unit);
        body.extend_from_slice(&d.to_be_bytes());
        body.extend_from_slice(&d.to_be_bytes());
        body.extend_from_slice(&[0, 0]);
        body.resize(usize::from(len) - 2, 0);
        s.extend_from_slice(&body);
        s
    };
    let insert = |seg: &[u8]| {
        let mut b = base[..20].to_vec();
        b.extend_from_slice(seg);
        b.extend_from_slice(&base[20..]);
        codec::decode(Kind::Jpeg, &b).expect("decodes").info.dpi.0
    };
    assert_eq!(insert(&app0(1, 300, 16)), 300.0);
    assert_eq!(insert(&app0(1, 300, 15)), 96.0);
    assert_eq!(insert(&app0(1, 200, 20)), 200.0);
    // no EOI after the scan, or an APP0 after the first SOS: Wine's
    for cut in [1, 2, 3, 20] {
        assert_eq!(
            codec::decode(Kind::Jpeg, &base[..base.len() - cut]).err(),
            Some(Error::Corrupt),
            "cut {cut}"
        );
    }
    let mut late = base[..base.len() - 2].to_vec();
    late.extend_from_slice(&app0(1, 300, 16));
    late.extend_from_slice(&[0xff, 0xd9]);
    assert_eq!(codec::decode(Kind::Jpeg, &late).err(), Some(Error::Corrupt));
    let mut trailing = base.to_vec();
    trailing.extend_from_slice(b"after EOI");
    assert!(codec::decode(Kind::Jpeg, &trailing).is_ok());
}

/// Entropy-coded bits as an encoder writes them: MSB first, the last byte padded with ones, an FF
/// byte followed by a stuffed 0.
fn ecs(bits: &[(u32, u8)]) -> Vec<u8> {
    let (mut acc, mut n, mut out) = (0u64, 0u32, Vec::new());
    let put = |b: u8, out: &mut Vec<u8>| {
        out.push(b);
        if b == 0xff {
            out.push(0);
        }
    };
    for &(v, len) in bits {
        acc = acc << len | u64::from(v);
        n += u32::from(len);
        while n >= 8 {
            n -= 8;
            put((acc >> n) as u8, &mut out);
            acc &= (1 << n) - 1;
        }
    }
    if n > 0 {
        put(((acc << (8 - n)) as u8) | ((1u8 << (8 - n)) - 1), &mut out);
    }
    out
}

/// A flat block: DC difference 0 ("0"), EOB ("0").
const FLAT: [(u32, u8); 2] = [(0, 1), (0, 1)];

/// `n` flat blocks.
fn flat(n: usize) -> Vec<(u32, u8)> {
    FLAT.repeat(n)
}

/// A sequential JPEG for the entropy walk (codec/jpegscan.rs): `w` x `h`, components 1..=`comps`
/// at 1x1 sampling, every DQT step `q`, restart interval `dri` (0: none), and `scans` as (the
/// component ids, the scan's entropy-coded data). Huffman tables 0: DC "0" category 0, "10"
/// category 4, "110" category 11; AC "0" EOB, "10" ZRL, "110" run 0 size 1.
fn scan_jpeg(comps: u8, w: u16, h: u16, q: u8, dri: u16, scans: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
    let mut j = vec![0xff, 0xd8, 0xff, 0xdb, 0, 67, 0];
    j.extend_from_slice(&[q; 64]);
    for (class, vals) in [(0u8, [0u8, 4, 11]), (0x10, [0x00, 0xf0, 0x01])] {
        j.extend_from_slice(&[0xff, 0xc4, 0, 22, class, 1, 1, 1]);
        j.extend_from_slice(&[0; 13]);
        j.extend_from_slice(&vals);
    }
    if dri > 0 {
        j.extend_from_slice(&[0xff, 0xdd, 0, 4]);
        j.extend_from_slice(&dri.to_be_bytes());
    }
    j.extend_from_slice(&[0xff, 0xc0, 0, 8 + 3 * comps, 8]);
    j.extend_from_slice(&h.to_be_bytes());
    j.extend_from_slice(&w.to_be_bytes());
    j.push(comps);
    for c in 1..=comps {
        j.extend_from_slice(&[c, 0x11, 0]);
    }
    for (ids, data) in scans {
        let n = ids.len() as u8;
        j.extend_from_slice(&[0xff, 0xda, 0, 6 + 2 * n, n]);
        for &c in *ids {
            j.extend_from_slice(&[c, 0]);
        }
        j.extend_from_slice(&[0, 63, 0]);
        j.extend_from_slice(data);
    }
    j.extend_from_slice(&[0xff, 0xd9]);
    j
}

/// libjpeg's read_markers fails every SOF type it does not implement (SOF3, SOF5-7, SOF11, SOF13-15)
/// and a second frame header of any type, wherever they stand before the first SOS; zune-jpeg skips
/// the first kind and decodes by the frame it takes. Those files are Wine's decoder's (wic seed 7
/// case 8941: an APP13 mutated into an SOF13 before the SOF0; Wine E_FAIL at create).
#[test]
fn jpeg_frame_headers_libjpeg_refuses_are_wines() {
    use vmmate_wic::codec::jpegscan::wines;
    let clean = scan_jpeg(3, 16, 8, 1, 0, &[(&[1, 2, 3], ecs(&flat(6)))]);
    assert!(!wines(&clean));
    let with = |seg: &[u8]| {
        let mut b = clean[..2].to_vec();
        b.extend_from_slice(seg);
        b.extend_from_slice(&clean[2..]);
        b
    };
    for m in [0xc3u8, 0xc5, 0xc6, 0xc7, 0xcb, 0xcd, 0xce, 0xcf] {
        let b = with(&[0xff, m, 0x00, 0x04, 0x00, 0x00]);
        assert!(wines(&b), "{m:#x}");
    }
    let sof = clean
        .windows(2)
        .position(|w| w == [0xff, 0xc0])
        .expect("SOF0");
    let len = usize::from(u16::from_be_bytes([clean[sof + 2], clean[sof + 3]]));
    for m in [0xc0u8, 0xc1, 0xc2, 0xc9, 0xca] {
        let mut dup = clean[sof..sof + 2 + len].to_vec();
        dup[1] = m;
        assert!(wines(&with(&dup)), "a second frame header {m:#x}");
    }
    let case8941 = include_bytes!("difffuzz_regress/jpeg-case8941.jpg");
    assert!(wines(case8941));
    assert!(codec::decode(Kind::Jpeg, case8941).is_err());
    // The same headers after the real frame header (before its SOS), and after an
    // SOF2; a lone SOF2 stays not Wine's
    let sos = clean
        .windows(2)
        .position(|w| w == [0xff, 0xda])
        .expect("SOS");
    let at = |base: &[u8], at: usize, seg: &[u8]| {
        let mut b = base[..at].to_vec();
        b.extend_from_slice(seg);
        b.extend_from_slice(&base[at..]);
        b
    };
    assert!(wines(&at(
        &clean,
        sos,
        &[0xff, 0xcd, 0x00, 0x04, 0x00, 0x00]
    )));
    assert!(
        wines(&at(&clean, sos, &clean[sof..sof + 2 + len])),
        "a real header, then a second"
    );
    let mut prog = clean.clone();
    prog[sof + 1] = 0xc2;
    // a progressive scan with Ss 0 and Se 63 is JERR_BAD_PROGRESSION; as a DC
    // scan (Se 0) it is ours
    assert!(wines(&prog));
    let s = prog.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    let se = s + 6 + 2 * usize::from(prog[s + 4]);
    prog[se] = 0;
    assert!(!wines(&prog));
    assert!(wines(&at(
        &prog,
        sos,
        &[0xff, 0xcd, 0x00, 0x04, 0x00, 0x00]
    )));
}

/// Libjpeg reads every scan of a progressive file at create (jpeg_start_decompress)
/// and refuses the same markers between scans as before the first; zune-jpeg skips them. The
/// reviewer's three files (an SOF13, a second frame header as SOF9 and a reserved FF02 before the
/// second SOS) are Wine's; the clean base is not, and still decodes.
#[test]
fn progressive_markers_libjpeg_refuses_between_scans_are_wines() {
    use vmmate_wic::codec::jpegscan::wines;
    let base = include_bytes!("difffuzz_regress/jpeg-prog-base.jpg");
    assert!(!wines(base));
    assert!(codec::decode(Kind::Jpeg, base).is_ok());
    for (name, f) in [
        (
            "sof13",
            &include_bytes!("difffuzz_regress/jpeg-prog-sof13-between-scans.jpg")[..],
        ),
        (
            "sof9",
            &include_bytes!("difffuzz_regress/jpeg-prog-sof9-between-scans.jpg")[..],
        ),
        (
            "res02",
            &include_bytes!("difffuzz_regress/jpeg-prog-res02-between-scans.jpg")[..],
        ),
    ] {
        assert!(wines(f), "{name}");
        assert!(codec::decode(Kind::Jpeg, f).is_err(), "{name}");
    }
    // a COM between scans, which libjpeg takes, stays ours
    let second = base
        .windows(2)
        .enumerate()
        .filter(|(_, w)| *w == [0xff, 0xda])
        .nth(1)
        .expect("second SOS")
        .0;
    let mut ok = base[..second].to_vec();
    ok.extend_from_slice(&[0xff, 0xfe, 0x00, 0x04, b'h', b'i']);
    ok.extend_from_slice(&base[second..]);
    assert!(!wines(&ok));
    // A DRI before a scan and an RSTn in its data, and fill bytes before a
    // marker, stay ours; a second SOI between scans and a missing EOI are Wine's
    let at = |b: &[u8], at: usize, seg: &[u8]| [&b[..at], seg, &b[at..]].concat();
    let sos440 = 440;
    assert_eq!(base[sos440..sos440 + 2], [0xff, 0xda]);
    assert_eq!(base[490..492], [0xff, 0xc4]);
    let rst = at(
        &at(base, 490, &[0xff, 0xd0]),
        sos440,
        &[0xff, 0xdd, 0x00, 0x04, 0x00, 0x01],
    );
    assert!(!wines(&rst));
    assert!(!wines(&at(base, sos440, &[0xff, 0xff])));
    assert!(wines(&at(base, sos440, &[0xff, 0xd8])));
    assert_eq!(base[base.len() - 2..], [0xff, 0xd9]);
    assert!(wines(&base[..base.len() - 2]));
}

/// Libjpeg judges each scan header of a progressive file when the scan's pass
/// starts (in jpeg_start_decompress, at create): get_sos, start_pass_huff_decoder's progression
/// parameters and tables, per_scan_setup's MCU size and latch_quant_tables. A refused one is
/// Wine's; zune-jpeg decoded the reviewer's four files. A progression that is only inconsistent
/// with the earlier scans (JWRN_BOGUS_PROGRESSION) and a DC refinement's unused table number stay
/// ours.
#[test]
fn progressive_scan_headers_libjpeg_refuses_are_wines() {
    use vmmate_wic::codec::jpegscan::wines;
    let base = include_bytes!("difffuzz_regress/jpeg-prog-base.jpg");
    assert!(!wines(base));
    for (name, f) in [
        (
            "Ah 9 Al 9",
            &include_bytes!("difffuzz_regress/jpeg-prog-sos-ahal.jpg")[..],
        ),
        (
            "Ss 3 Se 0",
            &include_bytes!("difffuzz_regress/jpeg-prog-sos-ss.jpg")[..],
        ),
        (
            "Ah 8 Al 13",
            &include_bytes!("difffuzz_regress/jpeg-prog-sos-ahal-refine.jpg")[..],
        ),
        (
            "gray, DC table 4",
            &include_bytes!("difffuzz_regress/jpeg-proggray-sos-table4.jpg")[..],
        ),
    ] {
        assert!(wines(f), "{name}");
        assert!(codec::decode(Kind::Jpeg, f).is_err(), "{name}");
    }
    // the SOF2 at 158 (components 1 2x2 Tq0, 2 and 3 1x1 Tq1), the DC first scan at 229
    // (components 1, 2, 3), the AC scan of component 2 at 440 (Ss 1 Se 63 Ah 0 Al 1), the DC
    // refinement at 608
    let set = |at: usize, v: u8| {
        let mut b = base.to_vec();
        b[at] = v;
        b
    };
    assert_eq!(base[158..160], [0xff, 0xc2]);
    assert_eq!(base[229..231], [0xff, 0xda]);
    assert_eq!(base[440..450], [0xff, 0xda, 0, 8, 1, 2, 0x01, 1, 63, 0x01]);
    assert_eq!(base[608..610], [0xff, 0xda]);
    for (name, at, v) in [
        ("Se 64", 448, 64),
        ("Se before Ss", 448, 0),
        ("AC table 4", 446, 0x04),
        ("AC table 3, undefined", 446, 0x03),
        ("Al 14", 449, 0x0e),
        ("a component twice in a scan (get_sos renames it)", 236, 1),
        ("a component the frame lacks", 445, 9),
        ("Tq 2, undefined", 176, 2),
        ("Tq 4", 176, 4),
        ("11 blocks in an MCU", 169, 0x33),
        ("DC refinement, Al not Ah - 1", 617, 0x12),
    ] {
        assert!(wines(&set(at, v)), "{name}");
    }
    // Al 2 with no refinement of Al 1 later: JWRN_BOGUS_PROGRESSION only
    assert!(!wines(&set(449, 0x02)));
    // a DC refinement reads no table
    assert!(!wines(&set(614, 0x44)));
    // An SOF2 that repeats a component id (01 42 00 | 01 41 01 | 02 11 01; the
    // first SOS names ids 1 and 2): get_sof renames the second 1 to 2, so libjpeg's first scan is
    // components 0 and 1 (12 blocks, JERR_BAD_MCU_SIZE) and zune-jpeg's 0 and 2; the cjpeg file it
    // came from is ours
    let dup = include_bytes!("difffuzz_regress/jpeg-prog-dup-ids-mcu.jpg");
    assert_eq!(dup[167..177], [3, 1, 0x42, 0, 1, 0x41, 1, 2, 0x11, 1]);
    assert!(wines(dup));
    assert!(codec::decode(Kind::Jpeg, dup).is_err());
    let mut src = dup.to_vec();
    for (at, v) in [(171, 2), (174, 3), (229, 3), (380, 3)] {
        src[at] = v;
    }
    assert!(!wines(&src));
}

/// Sequential Huffman JPEGs whose entropy-coded data IJG libjpeg 9e/9f reads with a warning or a
/// recovery are Wine's decoder's (codec/jpegscan.rs); clean ones, and data bytes libjpeg never
/// reads, stay ours. Each case below covers one damaged-stream class.
#[test]
fn jpeg_entropy_walk_follows_libjpeg() {
    use vmmate_wic::codec::jpegscan::wines;
    let one = |data: Vec<u8>| scan_jpeg(3, 16, 8, 1, 0, &[(&[1, 2, 3], data)]);
    // 16x8, 4:4:4: two MCUs of three blocks
    let clean = one(ecs(&flat(6)));
    assert!(!wines(&clean));
    let f = codec::decode(Kind::Jpeg, &clean).expect("clean decodes");
    assert!(f.pixels.iter().all(|&p| p.abs_diff(128) <= 1));
    // premature end of data segment (the EOI arrives while blocks are left)
    let short = one(ecs(&flat(5)));
    assert!(wines(&short));
    assert_eq!(
        codec::decode(Kind::Jpeg, &short).err(),
        Some(Error::Corrupt)
    );
    // a marker inside the data (an APP1 after the first byte)
    let mut cut = ecs(&flat(6));
    cut.splice(1..1, [0xff, 0xe1, 0, 2]);
    assert!(wines(&one(cut)));
    // single-scan mode: libjpeg (as Wine drives it) reads nothing after the last MCU, so bytes
    // there stay ours; a second SOS there is Wine's (zune-jpeg would read it)
    let mut pad = ecs(&flat(6));
    pad.extend_from_slice(&[0, 0, 0x12]);
    assert!(!wines(&one(pad)));
    let mut twice = clean[..clean.len() - 2].to_vec();
    twice.extend_from_slice(&[0xff, 0xda, 0, 8, 1, 1, 0, 0, 63, 0]);
    twice.extend_from_slice(&ecs(&flat(2)));
    twice.extend_from_slice(&[0xff, 0xd9]);
    assert!(wines(&twice));
    // restart markers: one MCU per interval, RST0 then RST1; a wrong number (resync) or a data byte
    // left before the marker (extraneous bytes) is Wine's
    let rst = |m: u8, extra: &[u8]| {
        let mut d = ecs(&flat(3));
        d.extend_from_slice(extra);
        d.extend_from_slice(&[0xff, m]);
        d.extend_from_slice(&ecs(&flat(3)));
        scan_jpeg(3, 16, 8, 1, 1, &[(&[1, 2, 3], d)])
    };
    assert!(!wines(&rst(0xd0, &[])));
    assert!(
        !wines(&rst(0xd0, &[0xff, 0xff])),
        "fill bytes before a marker"
    );
    assert!(wines(&rst(0xd1, &[])));
    assert!(wines(&rst(0xd0, &[0x00])));
    assert!(wines(&rst(0xd0, &[0xff, 0x00])));
    // non-interleaved scans (libjpeg reads them all to the EOI): clean, a data byte left before the
    // next marker, a component never scanned, one scanned twice
    let multi = |scans: &[(&[u8], Vec<u8>)]| scan_jpeg(3, 16, 8, 1, 0, scans);
    let s = |id: &'static [u8]| (id, ecs(&flat(2)));
    assert!(!wines(&multi(&[s(&[1]), s(&[2]), s(&[3])])));
    let mut left = ecs(&flat(2));
    left.push(0x55);
    assert!(wines(&multi(&[(&[1], left), s(&[2]), s(&[3])])));
    assert!(wines(&multi(&[s(&[1]), s(&[2])])));
    assert!(wines(&multi(&[s(&[1]), s(&[2]), s(&[2]), s(&[3])])));
    // a code no table holds: libjpeg's "bad Huffman code" (16 one bits)
    assert!(wines(&one(ecs(&[(0xffff, 16)]))));
    // zero runs past the 64th coefficient: three ZRLs and an EOB fit, a fourth ZRL does not
    let zrl = |n: usize| {
        let mut b = vec![(0, 1)];
        b.extend(std::iter::repeat_n((0b10, 2), n));
        if n < 4 {
            b.push((0, 1));
        }
        b.extend(flat(5));
        one(ecs(&b))
    };
    assert!(!wines(&zrl(3)));
    assert!(wines(&zrl(4)));
    // DC values: +2047 (category 11) fits an 8-bit frame, two of them in one component do not
    let dc11 = [(0b110, 3), ((1 << 11) - 1, 11), (0, 1)];
    assert!(!wines(&one(ecs(&[&dc11[..], &flat(5)].concat()))));
    let dc_twice = [&dc11[..], &flat(2), &dc11, &flat(2)].concat();
    assert!(wines(&one(ecs(&dc_twice))));
    // a dequantised value no 8-bit encoder writes (DC 15 at step 255: a mutated DQT)
    let dc15 = |q: u8| {
        let b = [&[(0b10, 2), (15, 4), (0, 1)][..], &flat(5)].concat();
        scan_jpeg(3, 16, 8, q, 0, &[(&[1, 2, 3], ecs(&b))])
    };
    assert!(!wines(&dc15(100)));
    assert!(wines(&dc15(255)));
    // scan parameters that are not sequential (Se 0: JWRN_NOT_SEQUENTIAL), an undefined table
    let mut se0 = clean.clone();
    let sos = se0.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    se0[sos + 12] = 0;
    assert!(wines(&se0));
    let mut tbl = clean.clone();
    tbl[sos + 6] = 0x11;
    assert!(wines(&tbl));
    // a table whose codes overflow their length (JERR_BAD_HUFF_TABLE; fuzz jpegscan found the lookup
    // table filled past its end before the check): three one-bit codes, or a full set of one-bit ones
    for counts in [[3u8, 0], [2, 0], [1, 2]] {
        let mut bad = clean.clone();
        let dht = bad.windows(2).position(|w| w == [0xff, 0xc4]).unwrap();
        bad[dht + 5..dht + 7].copy_from_slice(&counts);
        assert!(wines(&bad), "{counts:?}");
    }
    // progressive files keep their route (the walk does not judge their data), once their scan
    // header is one libjpeg takes (a DC scan: Se 0)
    let mut prog = short.clone();
    let sof = prog.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    prog[sof + 1] = 0xc2;
    assert!(wines(&prog));
    let s = prog.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    let se = s + 6 + 2 * usize::from(prog[s + 4]);
    prog[se] = 0;
    assert!(!wines(&prog));
}

/// A PNG without an IEND chunk is Wine's decoder's under WICDecodeMetadataCacheOnLoad
/// (Wine's GetFrame walks to IEND and fails) and ours under WICDecodeMetadataCacheOnDemand (Wine's
/// decoder serves it there). A chunk header cut short stays Wine's in both modes.
#[test]
fn png_without_iend_follows_the_cache_mode() {
    let rows = vec![vec![10u8, 20, 30, 40, 50, 60]];
    let f = png(2, 1, 2, 8, &rows, false, &[]);
    let iend = f.len() - 12;
    assert_eq!(&f[iend + 4..iend + 8], b"IEND");
    let whole = codec::decode(Kind::Png, &f).expect("whole file");
    assert_eq!(
        codec::decode_on_demand(Kind::Png, &f)
            .expect("on demand")
            .pixels,
        whole.pixels
    );
    let cut = &f[..iend];
    assert_eq!(codec::decode(Kind::Png, cut).err(), Some(Error::Corrupt));
    let ours = codec::decode_on_demand(Kind::Png, cut).expect("on demand: ours");
    assert_eq!(ours.pixels, whole.pixels);
    for at in [iend + 4, iend + 7] {
        assert_eq!(
            codec::decode_on_demand(Kind::Png, &f[..at]).err(),
            Some(Error::Corrupt),
            "cut at {at}"
        );
    }
    // an invalid chunk type is Wine's in both modes; other formats take the same route as decode
    let mut bad = f.clone();
    bad[iend + 7] = 0xf2;
    assert_eq!(
        codec::decode_on_demand(Kind::Png, &bad).err(),
        Some(Error::Corrupt)
    );
    let j = include_bytes!("difffuzz_regress/jpeg-case4.jpg");
    assert!(codec::decode_on_demand(Kind::Jpeg, j).is_ok());
    assert_eq!(
        codec::decode_on_demand(Kind::Jpeg, &j[..j.len() - 2]).err(),
        Some(Error::Corrupt)
    );
}
