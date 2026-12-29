// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/palette.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//   Copyright 2012,2016 Dmitry Timoshkov
//   Copyright 2016 Sebastian Lackner
//! IWICPalette's data: the predefined palettes and the median-cut palette of an image,
//! with Wine's palette.c results (its tests are the oracle). Median cut answers histogram range
//! queries from prefix sums (O(1) each) where Wine rescans the 32x64x32 histogram for each one;
//! the arithmetic is the same integer arithmetic, so the colours are identical.

/// WICBitmapPaletteType values.
pub mod kind {
    pub const CUSTOM: u32 = 0;
    pub const FIXED_BW: u32 = 2;
    pub const HALFTONE8: u32 = 3;
    pub const HALFTONE27: u32 = 4;
    pub const HALFTONE64: u32 = 5;
    pub const HALFTONE125: u32 = 6;
    pub const HALFTONE216: u32 = 7;
    pub const HALFTONE252: u32 = 8;
    pub const HALFTONE256: u32 = 9;
    pub const GRAY4: u32 = 10;
    pub const GRAY16: u32 = 11;
    pub const GRAY256: u32 = 12;
}

const SYSTEM8: [u32; 8] = [
    0xc0c0c0, 0x808080, 0x800000, 0x008000, 0x000080, 0x808000, 0x800080, 0x008080,
];

/// A cube of `n` levels per channel (blue fastest), then Wine's extras.
fn cube(levels_b: &[u8], levels_g: &[u8], levels_r: &[u8]) -> Vec<u32> {
    let (nb, ng) = (levels_b.len(), levels_g.len());
    (0..nb * ng * levels_r.len())
        .map(|i| {
            0xff00_0000
                | u32::from(levels_b[i % nb])
                | u32::from(levels_g[(i / nb) % ng]) << 8
                | u32::from(levels_r[(i / (nb * ng)) % levels_r.len()]) << 16
        })
        .collect()
}

/// WICBitmapPaletteType `t`'s colours (InitializePredefined), None: not a fixed type
/// (E_INVALIDARG).
#[must_use]
pub fn predefined(t: u32, add_transparent: bool) -> Option<Vec<u32>> {
    let sys = || SYSTEM8.iter().map(|c| 0xff00_0000 | c);
    let mut v: Vec<u32> = match t {
        kind::FIXED_BW => return Some(vec![0xff00_0000, 0xffff_ffff]),
        kind::GRAY4 => return Some(vec![0xff00_0000, 0xff55_5555, 0xffaa_aaaa, 0xffff_ffff]),
        kind::GRAY16 => return Some((0..16).map(|i| 0xff00_0000 | (i * 0x11_1111)).collect()),
        kind::GRAY256 => return Some((0..256).map(|i| 0xff00_0000 | (i * 0x01_0101)).collect()),
        kind::HALFTONE8 => (0..8u32)
            .map(|i| {
                0xff00_0000
                    | if i & 1 != 0 { 0xff } else { 0 }
                    | if i & 2 != 0 { 0xff00 } else { 0 }
                    | if i & 4 != 0 { 0xff_0000 } else { 0 }
            })
            .chain(sys())
            .collect(),
        kind::HALFTONE27 => {
            let l = [0, 0x80, 0xff];
            let mut v = cube(&l, &l, &l);
            v.push(0xffc0_c0c0);
            v
        }
        kind::HALFTONE64 => {
            let l = [0, 0x55, 0xaa, 0xff];
            cube(&l, &l, &l).into_iter().chain(sys()).collect()
        }
        kind::HALFTONE125 => {
            let l = [0, 0x40, 0x80, 0xbf, 0xff];
            let mut v = cube(&l, &l, &l);
            v.push(0xffc0_c0c0);
            v
        }
        kind::HALFTONE216 => {
            let l = [0, 0x33, 0x66, 0x99, 0xcc, 0xff];
            cube(&l, &l, &l).into_iter().chain(sys()).collect()
        }
        kind::HALFTONE252 => {
            let rb = [0, 0x33, 0x66, 0x99, 0xcc, 0xff];
            cube(&rb, &[0, 0x2b, 0x55, 0x80, 0xaa, 0xd5, 0xff], &rb)
        }
        kind::HALFTONE256 => {
            let gr = [0, 0x24, 0x49, 0x6d, 0x92, 0xb6, 0xdb, 0xff];
            let mut v = cube(&[0, 0x55, 0xaa, 0xff], &gr, &gr);
            if add_transparent {
                v[255] = 0;
            }
            return Some(v);
        }
        _ => return None,
    };
    if add_transparent {
        v.push(0);
    }
    Some(v)
}

const RB: usize = 32;
const GB: usize = 64;
const BB: usize = 32;
const R_SHIFT: u32 = 3;
const G_SHIFT: u32 = 2;
const B_SHIFT: u32 = 3;

/// 3-D prefix sums over the histogram: nonzero cells, and count-weighted channel centres.
struct Sums {
    /// [nonzero, count, r_sum, g_sum, b_sum] per (r+1, g+1, b+1)
    t: Vec<[u64; 5]>,
}

impl Sums {
    const fn at(r: usize, g: usize, b: usize) -> usize {
        (r * (GB + 1) + g) * (BB + 1) + b
    }

    fn new(h: &[u32]) -> Sums {
        let mut t = vec![[0u64; 5]; (RB + 1) * (GB + 1) * (BB + 1)];
        for r in 0..RB {
            for g in 0..GB {
                for b in 0..BB {
                    let c = u64::from(h[(r * GB + g) * BB + b]);
                    let cell = [
                        u64::from(c != 0),
                        c,
                        ((r as u64) << R_SHIFT) + (1 << R_SHIFT) / 2,
                        ((g as u64) << G_SHIFT) + (1 << G_SHIFT) / 2,
                        ((b as u64) << B_SHIFT) + (1 << B_SHIFT) / 2,
                    ];
                    let v = [cell[0], c, cell[2] * c, cell[3] * c, cell[4] * c];
                    let mut s = [0u64; 5];
                    for (k, sk) in s.iter_mut().enumerate() {
                        // inclusion-exclusion over the 7 lower neighbours
                        *sk = v[k]
                            .wrapping_add(t[Self::at(r, g + 1, b + 1)][k])
                            .wrapping_add(t[Self::at(r + 1, g, b + 1)][k])
                            .wrapping_add(t[Self::at(r + 1, g + 1, b)][k])
                            .wrapping_sub(t[Self::at(r, g, b + 1)][k])
                            .wrapping_sub(t[Self::at(r, g + 1, b)][k])
                            .wrapping_sub(t[Self::at(r + 1, g, b)][k])
                            .wrapping_add(t[Self::at(r, g, b)][k]);
                    }
                    t[Self::at(r + 1, g + 1, b + 1)] = s;
                }
            }
        }
        Sums { t }
    }

    /// Sums over [r0, r1] x [g0, g1] x [b0, b1] (empty when a min passes its max).
    fn range(&self, bx: &[i32; 6]) -> [u64; 5] {
        let [r0, r1, g0, g1, b0, b1] = *bx;
        if r0 > r1 || g0 > g1 || b0 > b1 {
            return [0; 5];
        }
        let (r0, r1, g0, g1, b0, b1) = (
            r0 as usize,
            r1 as usize + 1,
            g0 as usize,
            g1 as usize + 1,
            b0 as usize,
            b1 as usize + 1,
        );
        let mut s = [0u64; 5];
        for (k, sk) in s.iter_mut().enumerate() {
            let t = |r, g, b| self.t[Self::at(r, g, b)][k];
            *sk = t(r1, g1, b1)
                .wrapping_sub(t(r0, g1, b1))
                .wrapping_sub(t(r1, g0, b1))
                .wrapping_sub(t(r1, g1, b0))
                .wrapping_add(t(r0, g0, b1))
                .wrapping_add(t(r0, g1, b0))
                .wrapping_add(t(r1, g0, b0))
                .wrapping_sub(t(r0, g0, b0));
        }
        s
    }

    fn count(&self, bx: &[i32; 6]) -> u64 {
        self.range(bx)[0]
    }
}

#[derive(Clone, Copy)]
struct Box3 {
    /// r_min, r_max, g_min, g_max, b_min, b_max
    b: [i32; 6],
    count: u64,
    score: u32,
}

fn score(b: &[i32; 6]) -> u32 {
    let r = (((b[1] - b[0]) as u32) << R_SHIFT).wrapping_mul(2);
    let g = (((b[3] - b[2]) as u32) << G_SHIFT).wrapping_mul(3);
    let bl = ((b[5] - b[4]) as u32) << B_SHIFT;
    r.wrapping_mul(r)
        .wrapping_add(g.wrapping_mul(g))
        .wrapping_add(bl.wrapping_mul(bl))
}

/// Wine's shrink_box: each bound moves in to the first slice with a nonzero cell.
fn shrink(s: &Sums, bx: &mut Box3) {
    for axis in 0..3 {
        let (lo, hi) = (2 * axis, 2 * axis + 1);
        let slice = |b: &[i32; 6], i: i32| {
            let mut q = *b;
            q[lo] = i;
            q[hi] = i;
            s.count(&q) != 0
        };
        if let Some(i) = (bx.b[lo]..=bx.b[hi]).find(|&i| slice(&bx.b, i)) {
            bx.b[lo] = i;
        }
        if let Some(i) = (bx.b[lo]..=bx.b[hi]).rev().find(|&i| slice(&bx.b, i)) {
            bx.b[hi] = i;
        }
    }
    bx.count = s.count(&bx.b);
    bx.score = score(&bx.b);
}

fn split(s: &Sums, b1: &mut Box3) -> Box3 {
    let r = ((b1.b[1] - b1.b[0]) << R_SHIFT) * 2;
    let g = ((b1.b[3] - b1.b[2]) << G_SHIFT) * 3;
    let b = (b1.b[5] - b1.b[4]) << B_SHIFT;
    let mut b2 = *b1;
    let axis = if r > g {
        if b > r { 2 } else { 0 }
    } else if b > g {
        2
    } else {
        1
    };
    let avg = (b1.b[2 * axis] + b1.b[2 * axis + 1]) / 2;
    b1.b[2 * axis] = avg + 1;
    b2.b[2 * axis + 1] = avg;
    shrink(s, b1);
    shrink(s, &mut b2);
    b2
}

/// Wine's median_cut over 24bppBGR rows: at most `desired` (≤ 256) colours, 0xAARRGGBB.
#[must_use]
pub fn median_cut<'a>(
    rows: impl Iterator<Item = &'a [u8]>,
    width: usize,
    desired: usize,
) -> Vec<u32> {
    let mut h = vec![0u32; RB * GB * BB];
    for row in rows {
        for p in row.as_chunks::<3>().0.iter().take(width) {
            let i = ((usize::from(p[2]) >> R_SHIFT) * GB + (usize::from(p[1]) >> G_SHIFT)) * BB
                + (usize::from(p[0]) >> B_SHIFT);
            h[i] = h[i].wrapping_add(1);
        }
    }
    let s = Sums::new(&h);
    let desired = desired.min(256);
    let mut boxes = vec![Box3 {
        b: [0, RB as i32 - 1, 0, GB as i32 - 1, 0, BB as i32 - 1],
        count: 0,
        score: 0,
    }];
    shrink(&s, &mut boxes[0]);
    let pick = |boxes: &[Box3], by_count: bool| {
        let mut best: Option<usize> = None;
        for (i, b) in boxes.iter().enumerate() {
            let better = match best {
                None => true,
                Some(j) if by_count => b.count > boxes[j].count,
                Some(j) => b.score > boxes[j].score,
            };
            if b.score != 0 && better {
                best = Some(i);
            }
        }
        best
    };
    while boxes.len() <= desired / 2 {
        let Some(i) = pick(&boxes, true) else { break };
        let b2 = split(&s, &mut boxes[i]);
        boxes.push(b2);
    }
    while boxes.len() < desired {
        let Some(i) = pick(&boxes, false) else { break };
        let b2 = split(&s, &mut boxes[i]);
        boxes.push(b2);
    }
    boxes
        .iter()
        .map(|b| {
            let [_, n, r, g, bl] = s.range(&b.b);
            // Wine divides by the box's pixel count (an empty box: its C divides by zero; never
            // reached from a non-empty image, refused here)
            let n = n.max(1);
            let avg = |v: u64| ((v + n / 2) / n) as u32;
            0xff00_0000 | avg(bl) | avg(g) << 8 | avg(r) << 16
        })
        .collect()
}
