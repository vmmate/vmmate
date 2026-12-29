// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/palette.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//   Copyright 2012,2016 Dmitry Timoshkov
//   Copyright 2016 Sebastian Lackner
//! Palettes: predefined tables as Wine's palette.c builds them, and median cut against
//! a line-by-line port of Wine's (naive histogram scans) on random images.

use vmmate_wic::palette::{kind, median_cut, predefined};

#[test]
fn predefined_tables() {
    let p = predefined(kind::HALFTONE27, true).unwrap();
    assert_eq!(p.len(), 29);
    assert_eq!(
        (p[1], p[3], p[9], p[27], p[28]),
        (0xff00_0080, 0xff00_8000, 0xff80_0000, 0xffc0_c0c0, 0)
    );
    assert_eq!(
        predefined(kind::HALFTONE8, false).unwrap()[8..],
        [
            0xffc0c0c0, 0xff808080, 0xff800000, 0xff008000, 0xff000080, 0xff808000, 0xff800080,
            0xff008080
        ]
    );
    assert_eq!(predefined(kind::HALFTONE256, true).unwrap().len(), 256);
    assert_eq!(predefined(kind::HALFTONE256, true).unwrap()[255], 0);
    assert_eq!(
        predefined(kind::HALFTONE252, false).unwrap()[6],
        0xff00_2b00
    );
    assert_eq!(predefined(kind::HALFTONE216, true).unwrap().len(), 225);
    assert_eq!(predefined(kind::GRAY16, true).unwrap()[15], 0xffff_ffff);
    assert_eq!(predefined(kind::GRAY256, false).unwrap()[0x80], 0xff80_8080);
    assert_eq!(predefined(kind::FIXED_BW, true).unwrap().len(), 2);
    assert!(predefined(kind::CUSTOM, false).is_none());
    assert!(predefined(13, false).is_none());
}

/// Wine's median_cut, as written in palette.c.
fn wine_median_cut(img: &[u8], w: usize, h: usize, desired: usize) -> Vec<u32> {
    let mut hist = vec![0u32; 32 * 64 * 32];
    for y in 0..h {
        for x in 0..w {
            let p = &img[(y * w + x) * 3..];
            hist[((p[2] as usize >> 3) * 64 + (p[1] as usize >> 2)) * 32 + (p[0] as usize >> 3)] +=
                1;
        }
    }
    let hc = |b: [i32; 6]| {
        let mut c = 0;
        for r in b[0]..=b[1] {
            for g in b[2]..=b[3] {
                for bl in b[4]..=b[5] {
                    if hist[((r * 64 + g) * 32 + bl) as usize] != 0 {
                        c += 1;
                    }
                }
            }
        }
        c
    };
    let score = |b: &[i32; 6]| {
        let mut sum = 0u32;
        for (i, (sh, sc)) in [(3, 2), (2, 3), (3, 1)].into_iter().enumerate() {
            let t = (((b[2 * i + 1] - b[2 * i]) << sh) * sc) as u32;
            sum = sum.wrapping_add(t.wrapping_mul(t));
        }
        sum
    };
    let shrink = |b: &mut [i32; 6]| {
        for a in 0..3 {
            let sl = |b: &[i32; 6], i: i32| {
                let mut q = *b;
                q[2 * a] = i;
                q[2 * a + 1] = i;
                hc(q) != 0
            };
            let mut i = b[2 * a];
            while i <= b[2 * a + 1] {
                if sl(b, i) {
                    b[2 * a] = i;
                    break;
                }
                i += 1;
            }
            let mut i = b[2 * a + 1];
            while i >= b[2 * a] {
                if sl(b, i) {
                    b[2 * a + 1] = i;
                    break;
                }
                i -= 1;
            }
        }
    };
    let mut boxes: Vec<([i32; 6], u32, u32)> = Vec::new();
    let mut b0 = [0, 31, 0, 63, 0, 31];
    shrink(&mut b0);
    boxes.push((b0, hc(b0), score(&b0)));
    let split = |boxes: &mut Vec<([i32; 6], u32, u32)>, i: usize| {
        let b1 = &mut boxes[i].0;
        let r = ((b1[1] - b1[0]) << 3) * 2;
        let g = ((b1[3] - b1[2]) << 2) * 3;
        let b = (b1[5] - b1[4]) << 3;
        let mut b2 = *b1;
        let a = if r > g {
            if b > r { 2 } else { 0 }
        } else if b > g {
            2
        } else {
            1
        };
        let avg = (b1[2 * a] + b1[2 * a + 1]) / 2;
        b1[2 * a] = avg + 1;
        b2[2 * a + 1] = avg;
        shrink(b1);
        let b1v = *b1;
        boxes[i] = (b1v, hc(b1v), score(&b1v));
        shrink(&mut b2);
        boxes.push((b2, hc(b2), score(&b2)));
    };
    while boxes.len() <= desired / 2 {
        let mut best = None;
        for (i, b) in boxes.iter().enumerate() {
            if b.2 != 0 && best.is_none_or(|j: usize| b.1 > boxes[j].1) {
                best = Some(i);
            }
        }
        let Some(i) = best else { break };
        split(&mut boxes, i);
    }
    while boxes.len() < desired {
        let mut best = None;
        for (i, b) in boxes.iter().enumerate() {
            if b.2 != 0 && best.is_none_or(|j: usize| b.2 > boxes[j].2) {
                best = Some(i);
            }
        }
        let Some(i) = best else { break };
        split(&mut boxes, i);
    }
    boxes
        .iter()
        .map(|(b, _, _)| {
            let (mut rs, mut gs, mut bs, mut n) = (0u64, 0u64, 0u64, 0u64);
            for r in b[0]..=b[1] {
                for g in b[2]..=b[3] {
                    for bl in b[4]..=b[5] {
                        let t = u64::from(hist[((r * 64 + g) * 32 + bl) as usize]);
                        if t == 0 {
                            continue;
                        }
                        rs += ((r as u64) * 8 + 4) * t;
                        gs += ((g as u64) * 4 + 2) * t;
                        bs += ((bl as u64) * 8 + 4) * t;
                        n += t;
                    }
                }
            }
            (((bs + n / 2) / n) | ((gs + n / 2) / n) << 8 | ((rs + n / 2) / n) << 16 | 0xff00_0000)
                as u32
        })
        .collect()
}

#[test]
fn median_cut_matches_wines() {
    let mut s = 7u32;
    let mut rnd = || {
        s = s.wrapping_mul(1_103_515_245).wrapping_add(12345);
        s >> 8
    };
    for (w, h, spread, desired) in [
        (16, 16, 255, 16),
        (40, 30, 64, 256),
        (7, 5, 255, 2),
        (64, 64, 255, 255),
        (1, 1, 0, 256),
        (33, 20, 16, 37),
    ] {
        let img: Vec<u8> = (0..w * h * 3)
            .map(|_| (rnd() % (spread + 1)) as u8)
            .collect();
        let ours = median_cut(img.chunks(w * 3), w, desired);
        assert_eq!(
            ours,
            wine_median_cut(&img, w, h, desired),
            "{w}x{h} desired {desired}"
        );
    }
}
