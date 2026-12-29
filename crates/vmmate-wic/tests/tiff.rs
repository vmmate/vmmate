// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! TIFF decoder (codec::tiff) against hand-built files: Wine's native formats (libtiff.c
//! tiff_get_decode_info), compressions, predictor, tiles, pages, resolution, declines, and
//! hostile headers.

use vmmate_wic::codec::tiff::{Tiff, sniff};
use vmmate_wic::codec::{Decoder, Error};
use vmmate_wic::fmt::Fmt;

#[derive(Clone, Default)]
struct Page {
    tags: Vec<(u16, u16, Vec<u32>)>,
    chunks: Vec<Vec<u8>>,
    tiled: bool,
}

fn page(w: u32, h: u32, photometric: u32, bps: &[u32], chunks: Vec<Vec<u8>>) -> Page {
    let mut tags = vec![
        (256, 4, vec![w]),
        (257, 4, vec![h]),
        (258, 3, bps.to_vec()),
        (262, 3, vec![photometric]),
    ];
    if bps.len() > 1 {
        tags.push((277, 3, vec![bps.len() as u32]));
    }
    Page {
        tags,
        chunks,
        tiled: false,
    }
}

impl Page {
    fn tag(mut self, tag: u16, ty: u16, v: &[u32]) -> Self {
        self.tags.retain(|t| t.0 != tag);
        self.tags.push((tag, ty, v.to_vec()));
        self
    }
}

fn enc(le: bool, ty: u16, v: &[u32]) -> Vec<u8> {
    let mut b = Vec::new();
    for &x in v {
        match ty {
            1 | 2 | 6 | 7 => b.push(x as u8),
            3 | 8 => b.extend(if le {
                (x as u16).to_le_bytes()
            } else {
                (x as u16).to_be_bytes()
            }),
            _ => b.extend(if le { x.to_le_bytes() } else { x.to_be_bytes() }),
        }
    }
    b
}

fn tiff(le: bool, pages: &[Page]) -> Vec<u8> {
    let mut b = if le {
        b"II*\0".to_vec()
    } else {
        b"MM\0*".to_vec()
    };
    b.extend([0; 4]);
    let mut link = 4;
    for p in pages {
        let mut offs = Vec::new();
        for c in &p.chunks {
            offs.push(b.len() as u32);
            b.extend(c);
            if b.len() % 2 == 1 {
                b.push(0);
            }
        }
        let mut tags = p.tags.clone();
        let (to, tc) = if p.tiled { (324, 325) } else { (273, 279) };
        if !tags.iter().any(|t| t.0 == to) {
            tags.push((to, 4, offs));
        }
        if !tags.iter().any(|t| t.0 == tc) {
            tags.push((tc, 4, p.chunks.iter().map(|c| c.len() as u32).collect()));
        }
        tags.sort_by_key(|t| t.0);
        let mut vals = Vec::new();
        for (_, ty, v) in &tags {
            let mut d = enc(le, *ty, v);
            if d.len() <= 4 {
                d.resize(4, 0);
                vals.push(d);
            } else {
                vals.push(enc(le, 4, &[b.len() as u32]));
                b.extend(d);
                if b.len() % 2 == 1 {
                    b.push(0);
                }
            }
        }
        let at = enc(le, 4, &[b.len() as u32]);
        b[link..link + 4].copy_from_slice(&at);
        b.extend(enc(le, 3, &[tags.len() as u32]));
        for ((tag, ty, v), val) in tags.iter().zip(vals) {
            let n = if *ty == 5 || *ty == 10 {
                v.len() / 2
            } else {
                v.len()
            };
            b.extend(enc(le, 3, &[u32::from(*tag), u32::from(*ty)]));
            b.extend(enc(le, 4, &[n as u32]));
            b.extend(val);
        }
        link = b.len();
        b.extend([0; 4]);
    }
    b
}

fn decode(t: &Tiff, i: u32) -> Result<(Fmt, Vec<u8>), Error> {
    let f = t.frame(i)?;
    let (_, size) = f.info().layout()?;
    let mut out = vec![0xcd; size];
    f.decode_into(&mut out)?;
    Ok((f.info().fmt, out))
}

fn one(b: &[u8]) -> Result<(Fmt, Vec<u8>), Error> {
    decode(&Tiff::new(b)?, 0)
}

fn packbits(d: &[u8]) -> Vec<u8> {
    let mut o = Vec::new();
    let mut i = 0;
    while i < d.len() {
        let mut run = 1;
        while i + run < d.len() && d[i + run] == d[i] && run < 128 {
            run += 1;
        }
        if run >= 2 {
            o.push((1 - run as i32) as u8);
            o.push(d[i]);
            i += run;
        } else {
            let mut j = i + 1;
            while j < d.len() && j - i < 128 && !(j + 1 < d.len() && d[j] == d[j + 1]) {
                j += 1;
            }
            o.push((j - i - 1) as u8);
            o.extend(&d[i..j]);
            i = j;
        }
    }
    o.push(0x80);
    o
}

struct Bits {
    o: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits {
    fn put(&mut self, v: u32, bits: u32) {
        self.acc = (self.acc << bits) | u64::from(v);
        self.n += bits;
        while self.n >= 8 {
            self.n -= 8;
            self.o.push((self.acc >> self.n) as u8);
        }
    }
}

/// TIFF LZW as libtiff writes it (early change, a clear when the table fills).
fn lzw(d: &[u8]) -> Vec<u8> {
    use std::collections::HashMap;
    let mut w = Bits {
        o: Vec::new(),
        acc: 0,
        n: 0,
    };
    let mut nbits = 9;
    let mut dict: HashMap<(u32, u8), u32> = HashMap::new();
    let mut next = 258u32;
    w.put(256, nbits);
    let mut cur: Option<u32> = None;
    let bump = |next: &mut u32, nbits: &mut u32, w: &mut Bits, dict: &mut HashMap<_, _>| {
        *next += 1;
        if *next == 4094 {
            w.put(256, *nbits);
            dict.clear();
            *next = 258;
            *nbits = 9;
        } else if *next == 1 << *nbits {
            *nbits += 1;
        }
    };
    for &c in d {
        cur = Some(match cur {
            None => u32::from(c),
            Some(p) => match dict.get(&(p, c)) {
                Some(&e) => e,
                None => {
                    w.put(p, nbits);
                    dict.insert((p, c), next);
                    bump(&mut next, &mut nbits, &mut w, &mut dict);
                    u32::from(c)
                }
            },
        });
    }
    if let Some(p) = cur {
        w.put(p, nbits);
        bump(&mut next, &mut nbits, &mut w, &mut dict);
    }
    w.put(257, nbits);
    w.put(0, 7);
    w.o
}

/// zlib with stored blocks.
fn zlib(d: &[u8]) -> Vec<u8> {
    let mut o = vec![0x78, 0x01];
    let blocks: Vec<&[u8]> = if d.is_empty() {
        vec![&[]]
    } else {
        d.chunks(1000).collect()
    };
    for (i, c) in blocks.iter().enumerate() {
        o.push(u8::from(i + 1 == blocks.len()));
        o.extend((c.len() as u16).to_le_bytes());
        o.extend((!(c.len() as u16)).to_le_bytes());
        o.extend(*c);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &x in d {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    o.extend(((b << 16) | a).to_be_bytes());
    o
}

fn ramp(n: usize, seed: u32) -> Vec<u8> {
    (0..n)
        .map(|i| ((i as u32).wrapping_mul(2_654_435_761).wrapping_add(seed) >> 13) as u8)
        .collect()
}

#[test]
fn sniffs_classic_tiff_only() {
    assert!(sniff(b"II*\0\x08\0\0\0"));
    assert!(sniff(b"MM\0*\0\0\0\x08"));
    assert!(!sniff(b"II+\0\x08\0\0\0"));
    assert!(!sniff(b"MM\0+"));
    assert!(!sniff(b"II"));
    assert_eq!(
        Tiff::new(b"II+\0\x08\0\x08\0\0\0\0\0\0\0\0\0").err(),
        Some(Error::Unsupported)
    );
}

#[test]
fn gray8_strips_both_byte_orders() {
    let px = ramp(7 * 5, 1);
    for le in [true, false] {
        let chunks = px.chunks(7 * 2).map(<[u8]>::to_vec).collect();
        let b = tiff(le, &[page(7, 5, 1, &[8], chunks).tag(278, 3, &[2])]);
        let t = Tiff::new(&b).unwrap();
        assert_eq!(t.frame_count(), 1);
        let f = t.frame(0).unwrap();
        assert_eq!(f.little_endian(), le);
        assert_eq!((f.info().width, f.info().height), (7, 5));
        assert_eq!(f.info().dpi, (96.0, 96.0));
        assert_eq!(f.info().palette, None);
        assert_eq!(decode(&t, 0).unwrap(), (Fmt::Gray8, px.clone()));
    }
}

#[test]
fn gray_bits_and_white_is_zero() {
    let bw = vec![0b1010_0000, 0b0101_0000];
    assert_eq!(
        one(&tiff(true, &[page(4, 2, 1, &[1], vec![bw.clone()])])).unwrap(),
        (Fmt::BlackWhite, bw.clone())
    );
    assert_eq!(
        one(&tiff(true, &[page(4, 2, 0, &[1], vec![bw.clone()])])).unwrap(),
        (Fmt::BlackWhite, vec![0b0101_1111, 0b1010_1111])
    );
    let g4 = vec![0x12, 0x34];
    assert_eq!(
        one(&tiff(true, &[page(3, 1, 1, &[4], vec![g4.clone()])])).unwrap(),
        (Fmt::Gray4, g4)
    );
    let g16 = vec![0x12, 0x34, 0xab, 0xcd];
    assert_eq!(
        one(&tiff(false, &[page(2, 1, 1, &[16], vec![g16.clone()])])).unwrap(),
        (Fmt::Gray16, vec![0x34, 0x12, 0xcd, 0xab])
    );
    assert_eq!(
        one(&tiff(true, &[page(2, 1, 0, &[16], vec![g16])])).unwrap(),
        (Fmt::Gray16, vec![0xed, 0xcb, 0x54, 0x32])
    );
    assert_eq!(
        one(&tiff(true, &[page(1, 1, 1, &[2], vec![vec![0]])])).err(),
        Some(Error::Unsupported)
    );
}

#[test]
fn rgb_and_alpha_formats() {
    let rgb = vec![1, 2, 3, 4, 5, 6];
    assert_eq!(
        one(&tiff(true, &[page(2, 1, 2, &[8, 8, 8], vec![rgb])])).unwrap(),
        (Fmt::Bgr24, vec![3, 2, 1, 6, 5, 4])
    );
    let rgba = vec![1, 2, 3, 4, 5, 6, 7, 8];
    for (extra, fmt) in [
        (None, Fmt::Bgra32),
        (Some(0), Fmt::Bgra32),
        (Some(1), Fmt::Pbgra32),
        (Some(2), Fmt::Bgra32),
    ] {
        let mut p = page(2, 1, 2, &[8, 8, 8, 8], vec![rgba.clone()]);
        if let Some(e) = extra {
            p = p.tag(338, 3, &[e]);
        }
        assert_eq!(
            one(&tiff(true, &[p])).unwrap(),
            (fmt, vec![3, 2, 1, 4, 7, 6, 5, 8])
        );
    }
    let p = page(2, 1, 2, &[8, 8, 8, 8], vec![rgba]).tag(338, 3, &[3]);
    assert_eq!(one(&tiff(true, &[p])).err(), Some(Error::Unsupported));
    let ga = vec![10, 200, 20, 100];
    assert_eq!(
        one(&tiff(true, &[page(2, 1, 1, &[8, 8], vec![ga.clone()])])).unwrap(),
        (Fmt::Bgra32, vec![10, 10, 10, 200, 20, 20, 20, 100])
    );
    let p = page(2, 1, 1, &[8, 8], vec![ga.clone()]).tag(338, 3, &[1]);
    assert_eq!(one(&tiff(true, &[p])).unwrap().0, Fmt::Pbgra32);
    assert_eq!(
        one(&tiff(true, &[page(2, 1, 0, &[8, 8], vec![ga])])).err(),
        Some(Error::Unsupported)
    );
    let rgb16 = vec![0, 1, 0, 2, 0, 3];
    assert_eq!(
        one(&tiff(false, &[page(1, 1, 2, &[16, 16, 16], vec![rgb16])])).unwrap(),
        (Fmt::Rgb48, vec![1, 0, 2, 0, 3, 0])
    );
    let rgba16 = vec![0, 1, 0, 2, 0, 3, 0, 4];
    assert_eq!(
        one(&tiff(
            false,
            &[page(1, 1, 2, &[16; 4], vec![rgba16.clone()])]
        ))
        .unwrap(),
        (Fmt::Rgba64, vec![1, 0, 2, 0, 3, 0, 4, 0])
    );
    let p = page(1, 1, 2, &[16; 4], vec![rgba16]).tag(338, 3, &[1]);
    assert_eq!(one(&tiff(true, &[p])).err(), Some(Error::Unsupported));
}

#[test]
fn low_bit_rgb_expands_like_wine() {
    // 1-bit RGB, 3 pixels: (1,0,1) (0,1,1) (1,1,0) -> 101 011 110 = 1010_1111 0...
    let b = tiff(
        true,
        &[page(
            3,
            1,
            2,
            &[1, 1, 1],
            vec![vec![0b1010_1111, 0b0000_0000]],
        )],
    );
    assert_eq!(
        one(&b).unwrap(),
        (Fmt::Bgr24, vec![255, 0, 255, 255, 255, 0, 0, 255, 255])
    );
    // 4-bit RGB, 2 pixels: (1,2,3) (4,5,6)
    let b = tiff(
        true,
        &[page(2, 1, 2, &[4, 4, 4], vec![vec![0x12, 0x34, 0x56]])],
    );
    assert_eq!(
        one(&b).unwrap(),
        (Fmt::Bgr24, vec![51, 34, 17, 102, 85, 68])
    );
    for bps in [1, 4] {
        let b = tiff(true, &[page(2, 1, 2, &[bps; 4], vec![vec![0; 4]])]);
        assert_eq!(one(&b).err(), Some(Error::Unsupported));
    }
}

#[test]
fn palette_scales_the_colormap_like_wine() {
    let mut map = vec![0u32; 48];
    for i in 0..16 {
        map[i] = i as u32 * 0x1111;
        map[16 + i] = 0xff00 - i as u32;
        map[32 + i] = 0x00ff + (i as u32) * 0x100;
    }
    let px = vec![0x01, 0x23, 0xf0];
    let b = tiff(
        true,
        &[page(5, 1, 3, &[4], vec![px.clone()]).tag(320, 3, &map)],
    );
    let t = Tiff::new(&b).unwrap();
    let pal = t.frame(0).unwrap().info().palette.clone().unwrap();
    assert_eq!(pal.len(), 16);
    for (i, &c) in pal.iter().enumerate() {
        let r = (i as u32 * 0x1111) >> 8;
        let g = (0xff00 - i as u32) >> 8;
        let bl = (0x00ff + i as u32 * 0x100) >> 8;
        assert_eq!(c, 0xff00_0000 | (r << 16) | (g << 8) | bl);
    }
    assert_eq!(decode(&t, 0).unwrap(), (Fmt::Indexed4, px));
    for (bps, fmt) in [(1, Fmt::Indexed1), (2, Fmt::Indexed2), (8, Fmt::Indexed8)] {
        let n = 3 << bps;
        let b = tiff(
            true,
            &[page(8, 1, 3, &[bps], vec![vec![7; 8]]).tag(320, 3, &vec![0x8000; n])],
        );
        assert_eq!(one(&b).unwrap().0, fmt);
    }
    let b = tiff(true, &[page(8, 1, 3, &[8], vec![vec![7; 8]])]);
    assert_eq!(one(&b).err(), Some(Error::Unsupported));
    let b = tiff(
        true,
        &[page(8, 1, 3, &[8], vec![vec![7; 8]]).tag(320, 3, &[0; 12])],
    );
    assert_eq!(one(&b).err(), Some(Error::Unsupported));
}

#[test]
fn compressions_and_predictor() {
    let (w, h) = (37usize, 9usize);
    let px: Vec<u8> = (0..w * h * 3)
        .map(|i| if i % 50 < 30 { 9 } else { (i * 7) as u8 })
        .collect();
    let expect: Vec<u8> = px.chunks(3).flat_map(|p| [p[2], p[1], p[0]]).collect();
    let mut diff = px.clone();
    for row in diff.chunks_mut(w * 3) {
        for i in (3..row.len()).rev() {
            row[i] = row[i].wrapping_sub(row[i - 3]);
        }
    }
    let rows = 4;
    let strips =
        |d: &[u8], f: fn(&[u8]) -> Vec<u8>| d.chunks(w * 3 * rows).map(f).collect::<Vec<_>>();
    for (comp, pred, chunks) in [
        (32773, 1, strips(&px, packbits)),
        (32773, 2, strips(&px, packbits)),
        (5, 1, strips(&px, lzw)),
        (5, 2, strips(&diff, lzw)),
        (8, 1, strips(&px, zlib)),
        (32946, 2, strips(&diff, zlib)),
    ] {
        for le in [true, false] {
            let p = page(w as u32, h as u32, 2, &[8, 8, 8], chunks.clone())
                .tag(259, 3, &[comp])
                .tag(278, 4, &[rows as u32])
                .tag(317, 3, &[pred]);
            assert_eq!(
                one(&tiff(le, &[p])).unwrap(),
                (Fmt::Bgr24, expect.clone()),
                "compression {comp} predictor {pred}"
            );
        }
    }
    let g16: Vec<u16> = (0..w * h).map(|i| (i * 1031) as u16).collect();
    for le in [true, false] {
        let mut d = Vec::new();
        for row in g16.chunks(w) {
            let mut prev = 0u16;
            for &v in row {
                let delta = v.wrapping_sub(prev);
                prev = v;
                d.extend(if le {
                    delta.to_le_bytes()
                } else {
                    delta.to_be_bytes()
                });
            }
        }
        let p = page(w as u32, h as u32, 1, &[16], vec![lzw(&d)])
            .tag(259, 3, &[5])
            .tag(317, 3, &[2]);
        let exp: Vec<u8> = g16.iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(one(&tiff(le, &[p])).unwrap(), (Fmt::Gray16, exp));
    }
    let p = page(4, 1, 1, &[8], vec![lzw(&[1, 2, 3, 4])])
        .tag(259, 3, &[5])
        .tag(317, 3, &[3]);
    assert_eq!(one(&tiff(true, &[p])).err(), Some(Error::Unsupported));
    let p = page(8, 1, 1, &[1], vec![lzw(&[1])])
        .tag(259, 3, &[5])
        .tag(317, 3, &[2]);
    assert_eq!(one(&tiff(true, &[p])).err(), Some(Error::Unsupported));
}

#[test]
fn lzw_long_runs_widen_and_clear() {
    let px = ramp(300 * 200, 7);
    let p = page(300, 200, 1, &[8], vec![lzw(&px)]).tag(259, 3, &[5]);
    assert_eq!(one(&tiff(true, &[p])).unwrap(), (Fmt::Gray8, px));
    let px = vec![5u8; 100_000];
    let p = page(1000, 100, 1, &[8], vec![lzw(&px)]).tag(259, 3, &[5]);
    assert_eq!(one(&tiff(true, &[p])).unwrap(), (Fmt::Gray8, px));
    let mut old = lzw(&[1, 2, 3]);
    old[0] = 0;
    old[1] = 1;
    let p = page(3, 1, 1, &[8], vec![old]).tag(259, 3, &[5]);
    assert_eq!(one(&tiff(true, &[p])).err(), Some(Error::Unsupported));
}

#[test]
fn tiles_crop_at_the_edges() {
    let (w, h, tw, th) = (40usize, 18usize, 16usize, 16usize);
    let px = ramp(w * h, 3);
    for (comp, f) in [
        (1u32, (|d: &[u8]| d.to_vec()) as fn(&[u8]) -> Vec<u8>),
        (5, lzw),
    ] {
        let mut chunks = Vec::new();
        for ty in 0..h.div_ceil(th) {
            for tx in 0..w.div_ceil(tw) {
                let mut t = vec![0xee; tw * th];
                for y in 0..th {
                    for x in 0..tw {
                        let (sx, sy) = (tx * tw + x, ty * th + y);
                        if sx < w && sy < h {
                            t[y * tw + x] = px[sy * w + sx];
                        }
                    }
                }
                chunks.push(f(&t));
            }
        }
        let mut p = page(w as u32, h as u32, 1, &[8], chunks)
            .tag(259, 3, &[comp])
            .tag(322, 3, &[tw as u32])
            .tag(323, 3, &[th as u32]);
        p.tiled = true;
        assert_eq!(one(&tiff(true, &[p])).unwrap(), (Fmt::Gray8, px.clone()));
    }
    let mut p = page(20, 1, 1, &[1], vec![vec![0; 3], vec![0; 3]])
        .tag(322, 3, &[12])
        .tag(323, 3, &[1]);
    p.tiled = true;
    assert_eq!(one(&tiff(true, &[p])).err(), Some(Error::Unsupported));
}

#[test]
fn pages_and_chain_loops() {
    let pages = [
        page(2, 1, 1, &[8], vec![vec![1, 2]]),
        page(1, 1, 2, &[8, 8, 8], vec![vec![1, 2, 3]]),
        page(3, 1, 1, &[1], vec![vec![0xff]]),
    ];
    let b = tiff(false, &pages);
    let t = Tiff::new(&b).unwrap();
    assert_eq!(t.frame_count(), 3);
    assert_eq!(decode(&t, 0).unwrap(), (Fmt::Gray8, vec![1, 2]));
    assert_eq!(decode(&t, 1).unwrap(), (Fmt::Bgr24, vec![3, 2, 1]));
    assert_eq!(decode(&t, 2).unwrap(), (Fmt::BlackWhite, vec![0xff]));
    let offs: Vec<u32> = (0..3).map(|i| t.frame(i).unwrap().ifd_offset()).collect();
    assert!(offs[0] < offs[1] && offs[1] < offs[2]);
    assert!(t.frame(3).is_err());

    let mut b = tiff(true, &pages[..2]);
    let first = u32::from_le_bytes(b[4..8].try_into().unwrap()) as usize;
    let n = u16::from_le_bytes([b[first], b[first + 1]]) as usize;
    let at = first + 2 + 12 * n;
    let next = b[at..at + 4].to_vec();
    let second = u32::from_le_bytes(next.clone().try_into().unwrap()) as usize;
    let n2 = u16::from_le_bytes([b[second], b[second + 1]]) as usize;
    let at2 = second + 2 + 12 * n2;
    b[at2..at2 + 4].copy_from_slice(&(first as u32).to_le_bytes());
    assert_eq!(Tiff::new(&b).unwrap().frame_count(), 2);
    b[at..at + 4].copy_from_slice(&(first as u32).to_le_bytes());
    assert_eq!(Tiff::new(&b).unwrap().frame_count(), 1);
    b[at..at + 4].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
    assert_eq!(Tiff::new(&b).unwrap().frame_count(), 1);
}

#[test]
fn resolution_as_wine_computes_it() {
    let base = || page(1, 1, 1, &[8], vec![vec![0]]);
    let dpi = |p: Page| {
        Tiff::new(&tiff(true, &[p]))
            .unwrap()
            .frame(0)
            .unwrap()
            .info()
            .dpi
    };
    assert_eq!(dpi(base()), (96.0, 96.0));
    assert_eq!(
        dpi(base().tag(282, 5, &[300, 1]).tag(283, 5, &[150, 2])),
        (300.0, 75.0)
    );
    assert_eq!(
        dpi(base()
            .tag(282, 5, &[300, 1])
            .tag(283, 5, &[150, 2])
            .tag(296, 3, &[1])),
        (300.0, 75.0)
    );
    let (x, y) = dpi(base()
        .tag(282, 5, &[100, 1])
        .tag(283, 5, &[1, 3])
        .tag(296, 3, &[3]));
    assert_eq!(x, 100.0 * 2.54);
    assert_eq!(y, f64::from((1.0f64 / 3.0) as f32) * 2.54);
    assert_eq!(
        dpi(base().tag(282, 5, &[300, 0]).tag(283, 5, &[300, 1])),
        (96.0, 96.0)
    );
    assert_eq!(dpi(base().tag(282, 5, &[300, 1])), (96.0, 96.0));
    assert_eq!(
        dpi(base().tag(282, 3, &[72]).tag(283, 4, &[72])),
        (72.0, 72.0)
    );
}

#[test]
fn icc_profile_counts_as_a_color_context() {
    let p = page(1, 1, 1, &[8], vec![vec![0]]).tag(34675, 7, &[0; 16]);
    let b = tiff(true, &[p]);
    assert_eq!(
        Tiff::new(&b)
            .unwrap()
            .frame(0)
            .unwrap()
            .info()
            .color_contexts,
        1
    );
}

#[test]
fn declines_what_wine_decodes_differently() {
    let base = || page(2, 1, 2, &[8, 8, 8], vec![vec![0; 6]]);
    for p in [
        page(1, 1, 5, &[8, 8, 8, 8], vec![vec![0; 4]]),
        page(1, 1, 6, &[8, 8, 8], vec![vec![0; 3]]),
        base().tag(259, 3, &[7]),
        base().tag(259, 3, &[6]),
        base().tag(259, 3, &[2]),
        base().tag(284, 3, &[2]),
        base().tag(266, 3, &[2]),
        base().tag(339, 3, &[3, 3, 3]),
        base().tag(339, 3, &[2, 2, 2]),
        base().tag(258, 3, &[8, 8, 16]),
        page(1, 1, 1, &[32], vec![vec![0; 4]]),
        page(1, 1, 4, &[8], vec![vec![0]]),
    ] {
        assert_eq!(one(&tiff(true, &[p])).err(), Some(Error::Unsupported));
    }
    let mut no_photometric = base();
    no_photometric.tags.retain(|t| t.0 != 262);
    assert_eq!(
        one(&tiff(true, &[no_photometric])).err(),
        Some(Error::Unsupported)
    );
}

#[test]
fn hostile_headers_fail_cleanly() {
    let base = || page(4, 4, 1, &[8], vec![vec![1; 16]]);
    let mut no_width = base();
    no_width.tags.retain(|t| t.0 != 256);
    assert_eq!(one(&tiff(true, &[no_width])).err(), Some(Error::Corrupt));
    assert_eq!(
        one(&tiff(true, &[base().tag(256, 4, &[0])])).err(),
        Some(Error::TooBig)
    );
    assert_eq!(
        one(&tiff(
            true,
            &[base().tag(256, 4, &[1 << 20]).tag(257, 4, &[1 << 20])]
        ))
        .err(),
        Some(Error::TooBig)
    );
    assert_eq!(
        one(&tiff(true, &[base().tag(278, 4, &[0])])).err(),
        Some(Error::Corrupt)
    );
    assert_eq!(
        one(&tiff(true, &[base().tag(273, 4, &[0xffff_fff0])])).err(),
        Some(Error::Corrupt)
    );
    assert_eq!(
        one(&tiff(true, &[base().tag(279, 4, &[0xffff_ffff])])).err(),
        Some(Error::Corrupt)
    );
    assert_eq!(
        one(&tiff(true, &[base().tag(279, 4, &[3])])).err(),
        Some(Error::Corrupt)
    );
    assert_eq!(
        one(&tiff(true, &[base().tag(278, 4, &[1]).tag(279, 4, &[16])])).err(),
        Some(Error::Corrupt)
    );
    let mut t = base()
        .tag(322, 4, &[0x8000_0000])
        .tag(323, 4, &[0x8000_0000]);
    t.tiled = true;
    assert_eq!(one(&tiff(true, &[t])).err(), Some(Error::TooBig));
    let mut t = base().tag(322, 4, &[1]).tag(323, 4, &[1 << 24]);
    t.tiled = true;
    assert!(one(&tiff(true, &[t])).is_err());
    let p = base().tag(259, 3, &[32773]);
    assert_eq!(one(&tiff(true, &[p])).err(), Some(Error::Corrupt));
    let p = page(4, 4, 1, &[8], vec![vec![0xff, 0xff, 0xff]]).tag(259, 3, &[5]);
    assert!(one(&tiff(true, &[p])).is_err());
    let p = page(4, 4, 1, &[8], vec![vec![0x78, 0x01, 0, 0]]).tag(259, 3, &[8]);
    assert_eq!(one(&tiff(true, &[p])).err(), Some(Error::Corrupt));
}

#[test]
fn every_truncation_and_byte_flip_returns() {
    let mut p = page(20, 18, 2, &[8, 8, 8], Vec::new());
    p.chunks = ramp(20 * 18 * 3, 5).chunks(20 * 3 * 5).map(lzw).collect();
    let b = tiff(
        false,
        &[p.tag(259, 3, &[5]).tag(278, 4, &[5]).tag(317, 3, &[2])],
    );
    assert!(one(&b).is_ok());
    for n in 0..b.len() {
        let _ = Tiff::new(&b[..n]).and_then(|t| decode(&t, 0));
    }
    for i in 0..b.len() {
        for x in [0x01, 0x80, 0xff] {
            let mut c = b.clone();
            c[i] ^= x;
            if let Ok(t) = Tiff::new(&c) {
                for f in 0..t.frame_count() {
                    let _ = decode(&t, f);
                }
            }
        }
    }
}

#[test]
fn bands_match_the_whole_page() {
    let px = ramp(5 * 3 * 40, 7);
    let one_strip = tiff(true, &[page(5, 40, 2, &[8, 8, 8], vec![px.clone()])]);
    let strips: Vec<Vec<u8>> = px.chunks(5 * 3 * 7).map(<[u8]>::to_vec).collect();
    let lzw_strips = tiff(
        true,
        &[page(
            5,
            40,
            2,
            &[8, 8, 8],
            strips.iter().map(|s| lzw(s)).collect(),
        )
        .tag(278, 4, &[7])
        .tag(259, 3, &[5])],
    );
    for b in [one_strip, lzw_strips] {
        let t = Tiff::new(&b).unwrap();
        let f = t.frame(0).unwrap();
        let (_, whole) = decode(&t, 0).unwrap();
        let stride = 15;
        let bh = f.band_height();
        let mut buf = Vec::new();
        for i in (0..f.bands()).rev() {
            let y0 = i * bh;
            let n = bh.min(40 - y0);
            let mut out = vec![0; n * stride];
            f.decode_band(i, &mut buf, &mut out).unwrap();
            assert_eq!(out, whole[y0 * stride..(y0 + n) * stride]);
        }
        assert!(f.decode_band(f.bands(), &mut buf, &mut []).is_err());
        let bgr: Vec<u8> = px.chunks(3).flat_map(|p| [p[2], p[1], p[0]]).collect();
        assert_eq!(whole, bgr);
    }
}

/// A 114-byte file claiming a 16000x16000 LZW page fails at open, before any
/// frame-sized buffer exists. 16000x16000 (244 MiB) stays under the 32-bit MAX_FRAME_BYTES, so the
/// plausibility check, not the frame cap, rejects it on i686 too (wic2-fuzz32).
#[test]
fn tiny_file_never_claims_a_huge_page() {
    let b = tiff(
        true,
        &[page(16000, 16000, 1, &[8], vec![vec![0x80, 0x00, 0x40, 0x01]]).tag(259, 3, &[5])],
    );
    assert!(b.len() < 200, "{}", b.len());
    let t = std::time::Instant::now();
    assert_eq!(Tiff::new(&b).err(), Some(Error::Corrupt));
    assert!(t.elapsed().as_millis() < 50, "{:?}", t.elapsed());
}

/// 65536 pages are walked once; each page then opens from its offset.
#[test]
fn many_pages_open_in_linear_time() {
    let pages: Vec<Page> = (0..1u32 << 16)
        .map(|_| page(1, 1, 1, &[8], vec![vec![7]]))
        .collect();
    let b = tiff(true, &pages);
    let t = std::time::Instant::now();
    let (le, ifds) = vmmate_wic::codec::tiff::pages(&b).unwrap();
    assert_eq!(ifds.len(), 1 << 16);
    for &at in &ifds {
        vmmate_wic::codec::tiff::page_at(&b, le, at).unwrap();
    }
    assert!(t.elapsed().as_secs() < 5, "{:?}", t.elapsed());
}

/// A strip count past the file's end does not pass the plausibility check (a
/// 16000x16000 page claimed by a 0xFFFFFFFF StripByteCounts), nor does a strip offset past it.
#[test]
fn strip_counts_are_bounded_by_the_file() {
    let huge = page(16000, 16000, 1, &[8], vec![vec![0x80, 0x00, 0x40, 0x01]])
        .tag(259, 3, &[5])
        .tag(279, 4, &[0xFFFF_FFFF]);
    let b = tiff(true, &[huge]);
    assert!(b.len() < 200, "{}", b.len());
    assert_eq!(Tiff::new(&b).err(), Some(Error::Corrupt));
    let past = page(4, 4, 1, &[8], vec![vec![1; 16]]).tag(273, 4, &[1 << 30]);
    assert_eq!(Tiff::new(&tiff(true, &[past])).err(), Some(Error::Corrupt));
    let ok = page(4, 4, 1, &[8], vec![vec![1; 16]]);
    assert!(Tiff::new(&tiff(true, &[ok])).is_ok());
}

/// A page opened again (CopyPixels, per call) does not walk its chunk table:
/// 200000 one-row strips cost the same as one.
#[test]
fn page_again_is_independent_of_the_strip_count() {
    let n = 200_000u32;
    let p = page(1, n, 1, &[8], (0..n).map(|i| vec![i as u8]).collect()).tag(278, 4, &[1]);
    let b = tiff(true, &[p]);
    let (le, ifds) = vmmate_wic::codec::tiff::pages(&b).unwrap();
    let first = vmmate_wic::codec::tiff::page_at(&b, le, ifds[0]).unwrap();
    assert_eq!(first.bands(), n as usize);
    let t = std::time::Instant::now();
    let mut buf = Vec::new();
    let mut out = [0u8; 1];
    for y in 0..10_000usize {
        let f = vmmate_wic::codec::tiff::page_again(&b, le, ifds[0]).unwrap();
        f.decode_band(y * 7, &mut buf, &mut out).unwrap();
        assert_eq!(out[0], (y * 7) as u8);
    }
    assert!(t.elapsed().as_millis() < 1000, "{:?}", t.elapsed());
}
