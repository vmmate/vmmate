// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
//! GIF and ICO decoders: round trips through a reference LZW encoder written here,
//! ungif's error rules, palettes and transparency as Wine reports them, ICO masks and PNG entries.

use vmmate_wic::codec::gif::Gif;
use vmmate_wic::codec::ico::Ico;
use vmmate_wic::codec::{Error, Kind};
use vmmate_wic::fmt::Fmt;

/// A plain GIF LZW encoder (variable width, clear when the table is full).
fn lzw(px: &[u8], min: u8) -> Vec<u8> {
    use std::collections::HashMap;
    let clear = 1u32 << min;
    let (mut out, mut acc, mut nbits) = (Vec::new(), 0u64, 0u32);
    let mut width = u32::from(min) + 1;
    let mut emit = |c: u32, w: u32, out: &mut Vec<u8>| {
        acc |= u64::from(c) << nbits;
        nbits += w;
        while nbits >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            nbits -= 8;
        }
    };
    let mut dict: HashMap<(u32, u8), u32> = HashMap::new();
    let mut next = clear + 2;
    emit(clear, width, &mut out);
    let mut cur: Option<u32> = None;
    for &p in px {
        match cur {
            None => cur = Some(u32::from(p)),
            Some(c) => {
                if let Some(&n) = dict.get(&(c, p)) {
                    cur = Some(n);
                } else {
                    emit(c, width, &mut out);
                    if next < 4096 {
                        dict.insert((c, p), next);
                        next += 1;
                        if next > (1 << width) && width < 12 {
                            width += 1;
                        }
                    } else {
                        emit(clear, width, &mut out);
                        dict.clear();
                        next = clear + 2;
                        width = u32::from(min) + 1;
                    }
                    cur = Some(u32::from(p));
                }
            }
        }
    }
    if let Some(c) = cur {
        emit(c, width, &mut out);
    }
    emit(clear + 1, width, &mut out);
    if nbits > 0 {
        out.push(acc as u8);
    }
    out
}

fn blocks(data: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    for c in data.chunks(255) {
        v.push(c.len() as u8);
        v.extend_from_slice(c);
    }
    v.push(0);
    v
}

struct F<'a> {
    w: u16,
    h: u16,
    px: &'a [u8],
    local: Option<&'a [[u8; 3]]>,
    trans: Option<u8>,
    interlace: bool,
}

fn gif(screen: (u16, u16), global: Option<&[[u8; 3]]>, aspect: u8, frames: &[F]) -> Vec<u8> {
    let mut v = b"GIF89a".to_vec();
    v.extend_from_slice(&screen.0.to_le_bytes());
    v.extend_from_slice(&screen.1.to_le_bytes());
    let gbits = global.map_or(0, |g| g.len().trailing_zeros() as u8 - 1);
    v.push(if global.is_some() { 0x80 | gbits } else { 0 });
    v.push(0);
    v.push(aspect);
    if let Some(g) = global {
        g.iter().for_each(|c| v.extend_from_slice(c));
    }
    for f in frames {
        if let Some(t) = f.trans {
            v.extend_from_slice(&[0x21, 0xf9, 4, 1, 0, 0, t, 0]);
        }
        v.push(b',');
        for x in [0u16, 0, f.w, f.h] {
            v.extend_from_slice(&x.to_le_bytes());
        }
        let lbits = f.local.map_or(0, |l| l.len().trailing_zeros() as u8 - 1);
        v.push(u8::from(f.local.is_some()) << 7 | u8::from(f.interlace) << 6 | lbits);
        if let Some(l) = f.local {
            l.iter().for_each(|c| v.extend_from_slice(c));
        }
        let stored: Vec<u8> = if f.interlace {
            let (w, h) = (f.w as usize, f.h as usize);
            let order = (0..h)
                .step_by(8)
                .chain((4..h).step_by(8))
                .chain((2..h).step_by(4))
                .chain((1..h).step_by(2));
            order
                .flat_map(|y| f.px[y * w..(y + 1) * w].to_vec())
                .collect()
        } else {
            f.px.to_vec()
        };
        v.push(8);
        v.extend_from_slice(&blocks(&lzw(&stored, 8)));
    }
    v.push(b';');
    v
}

fn noise(n: usize, seed: u32, modulo: u32) -> Vec<u8> {
    let mut s = seed;
    (0..n)
        .map(|i| {
            s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
            // runs, so the table and KwKwK codes get exercised
            (if (s >> 16).is_multiple_of(4) {
                (s >> 8) % modulo
            } else {
                (i as u32 / 7) % modulo
            }) as u8
        })
        .collect()
}

fn pal(n: usize) -> Vec<[u8; 3]> {
    (0..n)
        .map(|i| [i as u8, (i * 3) as u8, (255 - i) as u8])
        .collect()
}

#[test]
fn gif_round_trips_frames_palettes_and_interlace() {
    let g = pal(256);
    let l = pal(16);
    let a = noise(37 * 23, 1, 256);
    let b = noise(64 * 64, 2, 16);
    let c = noise(5 * 19, 3, 256);
    let file = gif(
        (64, 64),
        Some(&g),
        49,
        &[
            F {
                w: 37,
                h: 23,
                px: &a,
                local: None,
                trans: Some(7),
                interlace: false,
            },
            F {
                w: 64,
                h: 64,
                px: &b,
                local: Some(&l),
                trans: None,
                interlace: true,
            },
            F {
                w: 5,
                h: 19,
                px: &c,
                local: None,
                trans: None,
                interlace: true,
            },
        ],
    );
    assert_eq!(Kind::sniff(&file), Some(Kind::Gif));
    let d = Gif::parse(&file).unwrap();
    assert_eq!(d.frames.len(), 3);
    for (f, px) in d.frames.iter().zip([&a, &b, &c]) {
        assert_eq!(&f.pixels, px);
    }
    let i0 = d.info(0).unwrap();
    assert_eq!((i0.width, i0.height, i0.fmt), (37, 23, Fmt::Indexed8));
    assert_eq!(i0.dpi, (96.0 / ((49.0 + 15.0) / 64.0), 96.0));
    let p0 = i0.palette.unwrap();
    assert_eq!(p0.len(), 256);
    assert_eq!(p0[7], 0x0007_15f8);
    assert_eq!(p0[8], 0xff08_18f7);
    assert_eq!(d.frame_palette(1).unwrap().len(), 16);
    assert_eq!(d.global_palette(0)[7] >> 24, 0);
    assert_eq!(d.global_palette(2)[7] >> 24, 0xff);
}

#[test]
fn gif_without_tables_gets_wines_default_palette() {
    let px = noise(10 * 10, 4, 2);
    let file = gif(
        (10, 10),
        None,
        0,
        &[F {
            w: 10,
            h: 10,
            px: &px,
            local: None,
            trans: None,
            interlace: false,
        }],
    );
    let d = Gif::parse(&file).unwrap();
    let p = d.frame_palette(0).unwrap();
    assert_eq!(p.len(), 2);
    assert_eq!(p, vec![0xff00_0000, 0xffff_ffff]);
    assert_eq!(d.dpi(), (96.0, 96.0));
}

#[test]
fn gif_errors_follow_ungif() {
    let px = noise(16 * 16, 5, 256);
    let g = pal(256);
    let good = gif(
        (16, 16),
        Some(&g),
        0,
        &[F {
            w: 16,
            h: 16,
            px: &px,
            local: None,
            trans: None,
            interlace: false,
        }],
    );
    assert!(Gif::parse(&good).is_ok());
    // truncated inside the image data
    assert_eq!(
        Gif::parse(&good[..good.len() / 2]).err(),
        Some(Error::Corrupt)
    );
    // an unknown record type after the image
    let mut bad = good.clone();
    *bad.last_mut().unwrap() = b'x';
    assert_eq!(Gif::parse(&bad).err(), Some(Error::Corrupt));
    // the end of the file is a terminator
    assert!(Gif::parse(&good[..good.len() - 1]).is_ok());
    // a code past the table
    let mut v = good[..13 + 768].to_vec();
    v.extend_from_slice(&[b',', 0, 0, 0, 0, 2, 0, 2, 0, 0, 2, 2, 0x3f, 0x0f, 0]);
    assert_eq!(Gif::parse(&v).err(), Some(Error::Corrupt));
    // no image at all: Wine's decoder
    assert_eq!(
        Gif::parse(&good[..13 + 768]).err(),
        Some(Error::Unsupported)
    );
    // a huge frame claimed by a tiny file fails without allocating it
    let mut big = good[..13 + 768].to_vec();
    big.extend_from_slice(&[b',', 0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 8, 1, 0, 0]);
    assert!(Gif::parse_capped(&big, 1 << 20).is_err());
}

fn ico(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut v = vec![0, 0, 1, 0];
    v.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut off = 6 + 16 * entries.len();
    for e in entries {
        v.extend_from_slice(&[0, 0, 0, 0, 1, 0, 32, 0]);
        v.extend_from_slice(&(e.len() as u32).to_le_bytes());
        v.extend_from_slice(&(off as u32).to_le_bytes());
        off += e.len();
    }
    entries.iter().for_each(|e| v.extend_from_slice(e));
    v
}

fn dib(w: u32, h: u32, bits: u16, palette: &[u32], rows: &[u8], mask: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&40u32.to_le_bytes());
    v.extend_from_slice(&w.to_le_bytes());
    v.extend_from_slice(&(2 * h).to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&bits.to_le_bytes());
    v.extend_from_slice(&[0; 24]);
    palette
        .iter()
        .for_each(|c| v.extend_from_slice(&c.to_le_bytes()));
    v.extend_from_slice(rows);
    v.extend_from_slice(mask);
    v
}

#[test]
fn ico_dibs_with_and_without_alpha() {
    // 2x2, 32-bit, bottom-up rows, real alpha: the mask is ignored
    let rows32 = [1, 2, 3, 0x80, 4, 5, 6, 0, 7, 8, 9, 0xff, 10, 11, 12, 0x10];
    let mask = [0xc0, 0, 0, 0, 0xc0, 0, 0, 0];
    // 32-bit, alpha all zero: opaque, then the mask's set bits make pixels transparent black
    let rows0 = [1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0];
    let mask2 = [0x40, 0, 0, 0, 0x80, 0, 0, 0];
    // 4-bit indexed, 3x1
    let rows4 = [0x12, 0x30, 0, 0];
    let pal4: Vec<u32> = (0..16).map(|i| 0x0001_0101 * i).collect();
    let mask4 = [0x20, 0, 0, 0];
    let file = ico(&[
        dib(2, 2, 32, &[], &rows32, &mask),
        dib(2, 2, 32, &[], &rows0, &mask2),
        dib(3, 1, 4, &pal4, &rows4, &mask4),
    ]);
    assert_eq!(Kind::sniff(&file), Some(Kind::Ico));
    let d = Ico::new(&file).unwrap();
    assert_eq!(d.entries.len(), 3);
    let (i, px) = d.frame(&file, 0).unwrap();
    assert_eq!((i.width, i.height, i.fmt), (2, 2, Fmt::Bgra32));
    assert_eq!(
        px,
        [7, 8, 9, 0xff, 10, 11, 12, 0x10, 1, 2, 3, 0x80, 4, 5, 6, 0]
    );
    let (_, px) = d.frame(&file, 1).unwrap();
    // top row is the file's second row (mask 0x80: x=0 transparent), bottom row mask 0x40: x=1
    assert_eq!(
        px,
        [0, 0, 0, 0, 10, 11, 12, 0xff, 1, 2, 3, 0xff, 0, 0, 0, 0]
    );
    let (i, px) = d.frame(&file, 2).unwrap();
    assert_eq!((i.width, i.height), (3, 1));
    assert_eq!(px, [1, 1, 1, 0xff, 2, 2, 2, 0xff, 0, 0, 0, 0]);
}

#[test]
fn ico_directory_checks_and_png_entries() {
    let file = ico(&[dib(1, 1, 32, &[], &[1, 2, 3, 4], &[0, 0, 0, 0])]);
    let mut bad = file.clone();
    bad[14] = 0xff;
    assert_eq!(Ico::new(&bad).err(), Some(Error::Corrupt));
    assert_eq!(Ico::new(&file[..10]).err(), Some(Error::Corrupt));
    // a PNG entry: 1x1 gray 8-bit
    let png: &[u8] = &[
        0x89, b'P', b'N', b'G', 13, 10, 26, 10, 0, 0, 0, 13, b'I', b'H', b'D', b'R', 0, 0, 0, 1, 0,
        0, 0, 1, 8, 0, 0, 0, 0, 0x3a, 0x7e, 0x9b, 0x55, 0, 0, 0, 10, b'I', b'D', b'A', b'T', 0x78,
        0x9c, 0x63, 0x68, 0x00, 0x00, 0x00, 0x82, 0x00, 0x81, 0x77, 0xcd, 0x72, 0xb6, 0, 0, 0, 0,
        b'I', b'E', b'N', b'D', 0xae, 0x42, 0x60, 0x82,
    ];
    let file = ico(&[png.to_vec()]);
    let d = Ico::new(&file).unwrap();
    let (i, px) = d.frame(&file, 0).unwrap();
    assert_eq!((i.width, i.height, i.fmt), (1, 1, Fmt::Bgra32));
    assert_eq!(px, [0x80, 0x80, 0x80, 0xff]);
}

/// Every GIF and ICO of the probe corpus (tests/engine/wic/gen-corpus.py <dir>) opens here:
/// VMMATE_WIC_CORPUS=<dir> (skipped without it).
#[test]
fn corpus_gif_and_ico_open() {
    let Ok(dir) = std::env::var("VMMATE_WIC_CORPUS") else {
        eprintln!("skipped: VMMATE_WIC_CORPUS unset");
        return;
    };
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let b = std::fs::read(&p).unwrap();
        match Kind::sniff(&b) {
            Some(Kind::Gif) => {
                let g = Gif::parse(&b);
                assert!(g.is_ok(), "{}: {:?}", p.display(), g.err());
                n += 1;
            }
            Some(Kind::Ico) => {
                let i = Ico::new(&b).unwrap_or_else(|e| panic!("{}: {e:?}", p.display()));
                for k in 0..i.entries.len() {
                    if let Err(e) = i.frame(&b, k) {
                        eprintln!("{} frame {k}: {e:?} (Wine's frame)", p.display());
                    }
                }
                n += 1;
            }
            _ => {}
        }
    }
    assert!(n > 0);
}

/// Many entries aliasing one DIB. The header gives each frame's decoded
/// size before decoding (the COM decoder budgets on it; frames own their pixels).
#[test]
fn aliased_ico_entries_size_from_the_header() {
    let (w, h, n) = (64u32, 64u32, 1000usize);
    let row = (w / 8).div_ceil(4) * 4;
    let mut dib = Vec::new();
    for v in [40u32, w, 2 * h] {
        dib.extend_from_slice(&v.to_le_bytes());
    }
    dib.extend_from_slice(&1u16.to_le_bytes());
    dib.extend_from_slice(&1u16.to_le_bytes());
    for v in [0u32, 2 * row * h, 0, 0, 2, 0, 0x000000, 0xffffff] {
        dib.extend_from_slice(&v.to_le_bytes());
    }
    dib.resize(dib.len() + 2 * (row * h) as usize, 0x55);
    let off = 6 + 16 * n as u32;
    let mut b = vec![0, 0, 1, 0];
    b.extend_from_slice(&(n as u16).to_le_bytes());
    for _ in 0..n {
        b.extend_from_slice(&[64, 64, 2, 0, 1, 0, 1, 0]);
        b.extend_from_slice(&(dib.len() as u32).to_le_bytes());
        b.extend_from_slice(&off.to_le_bytes());
    }
    b.extend_from_slice(&dib);
    let ico = Ico::new(&b).unwrap();
    assert_eq!(ico.entries.len(), n);
    for i in [0, n / 2, n - 1] {
        let (_, px) = ico.frame(&b, i).unwrap();
        assert_eq!(ico.frame_bytes(&b, i), Some(px.len() as u64));
    }
    assert_eq!(ico.frame_bytes(&b, n), None);
}
