// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/libjpeg.c
//   Copyright 2009 Vincent Povirk for CodeWeavers
//! Baseline JPEG encoder (Wine's libjpeg.c list: 24bppBGR as YCbCr, 8bppGray): JFIF APP0 with the
//! resolution, libjpeg's quality-scaled Annex K tables and standard Huffman tables, 4:2:0 unless
//! JpegYCrCbSubsampling says otherwise. Float AAN forward DCT over eight columns at a time,
//! written for the autovectorizer.

use super::{Error, Image, buf, room};
use crate::fmt::Fmt;

/// The pixel formats this encoder writes (Wine's list without 32bppCMYK; the first is its
/// fallback).
pub const FORMATS: &[Fmt] = &[Fmt::Bgr24, Fmt::Gray8];

/// The JPEG encoder's options (property bag: ImageQuality, JpegYCrCbSubsampling, SuppressApp0).
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// 0.0-1.0, libjpeg quality `round(100 * quality)` (1-100)
    pub quality: f32,
    /// WICJpegYCrCbSubsamplingOption: 0 default (4:2:0), 1 4:2:0, 2 4:2:2, 3 4:4:4, 4 4:4:0
    pub subsampling: u32,
    pub suppress_app0: bool,
}

impl Default for Options {
    /// Windows' defaults: ImageQuality 0.9, 4:2:0, a JFIF APP0.
    fn default() -> Self {
        Options {
            quality: 0.9,
            subsampling: 0,
            suppress_app0: false,
        }
    }
}

/// libjpeg's largest dimension (JPEG_MAX_DIMENSION).
const MAX_DIM: u32 = 65500;

const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// Where each zigzag coefficient sits in the transformed block (stored [horizontal][vertical]).
const ZIGZAG_T: [u8; 64] = {
    let mut t = [0u8; 64];
    let mut k = 0;
    while k < 64 {
        let n = ZIGZAG[k];
        t[k] = (n % 8) * 8 + n / 8;
        k += 1;
    }
    t
};

const STD_LUMA: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const STD_CHROMA: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];
const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

const AAN: [f32; 8] = [
    1.0,
    1.387_039_8,
    1.306_563,
    1.175_875_6,
    1.0,
    0.785_694_96,
    0.541_196_1,
    0.275_899_38,
];

/// Codes and sizes per symbol of one Huffman table.
struct Huff {
    code: [u16; 256],
    size: [u8; 256],
}

impl Huff {
    fn new(bits: &[u8; 16], vals: &[u8]) -> Huff {
        let mut h = Huff {
            code: [0; 256],
            size: [0; 256],
        };
        let mut code = 0u16;
        let mut k = 0;
        for (l, &n) in bits.iter().enumerate() {
            for _ in 0..n {
                if let Some(&v) = vals.get(k) {
                    h.code[v as usize] = code;
                    h.size[v as usize] = l as u8 + 1;
                }
                code = code.wrapping_add(1);
                k += 1;
            }
            code <<= 1;
        }
        h
    }
}

struct Bits<'a> {
    out: &'a mut Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits<'_> {
    #[inline(always)]
    fn put(&mut self, v: u32, size: u32) {
        self.acc = (self.acc << size) | u64::from(v & ((1u32 << size) - 1));
        self.n += size;
        if self.n >= 32 {
            self.n -= 32;
            let w = (self.acc >> self.n) as u32;
            let x = !w;
            if x.wrapping_sub(0x0101_0101) & !x & 0x8080_8080 == 0 {
                self.out.extend_from_slice(&w.to_be_bytes());
            } else {
                for b in w.to_be_bytes() {
                    self.out.push(b);
                    if b == 0xff {
                        self.out.push(0);
                    }
                }
            }
        }
    }

    fn finish(&mut self) {
        let pad = (8 - self.n % 8) % 8;
        self.put((1 << pad) - 1, pad);
        while self.n >= 8 {
            self.n -= 8;
            let b = (self.acc >> self.n) as u8;
            self.out.push(b);
            if b == 0xff {
                self.out.push(0);
            }
        }
    }
}

/// Encodes `img` (24bppBGR or 8bppGray) as a baseline JFIF file.
pub fn encode(img: &Image, o: &Options) -> Result<Vec<u8>, Error> {
    let rb = img.check(FORMATS)?;
    if img.width > MAX_DIM || img.height > MAX_DIM {
        return Err(Error::TooBig);
    }
    let color = img.fmt == Fmt::Bgr24;
    let (h, v) = if !color {
        (1, 1)
    } else {
        match o.subsampling {
            2 => (2, 1),
            3 => (1, 1),
            4 => (1, 2),
            _ => (2, 2),
        }
    };
    let q = (o.quality * 100.0).round();
    let q = if q.is_nan() {
        90
    } else {
        q.clamp(1.0, 100.0) as u32
    };
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let mut qt = [[0u8; 64]; 2];
    let mut recip = [[0f32; 64]; 2];
    for (t, base) in [STD_LUMA, STD_CHROMA].iter().enumerate() {
        for i in 0..64 {
            let x = ((u32::from(base[i]) * scale + 50) / 100).clamp(1, 255);
            qt[t][i] = x as u8;
            let z = ZIGZAG.iter().position(|&n| n as usize == i).unwrap_or(0);
            recip[t][z] = 1.0 / (x as f32 * AAN[i / 8] * AAN[i % 8] * 8.0);
        }
    }

    let (w, ht) = (img.width as usize, img.height as usize);
    let est = w
        .saturating_mul(ht)
        .saturating_mul(if color { 3 } else { 1 })
        / 2
        + 1024;
    let mut out = buf(est.min(rb.saturating_mul(ht) + 4096))?;
    out.extend_from_slice(&[0xff, 0xd8]);
    if !o.suppress_app0 {
        let (unit, dx, dy) = if img.dpi.0 != 0.0 && img.dpi.1 != 0.0 {
            (1, density(img.dpi.0), density(img.dpi.1))
        } else {
            (0, 1, 1)
        };
        out.extend_from_slice(&[0xff, 0xe0, 0, 16, b'J', b'F', b'I', b'F', 0, 1, 1, unit]);
        out.extend_from_slice(&dx.to_be_bytes());
        out.extend_from_slice(&dy.to_be_bytes());
        out.extend_from_slice(&[0, 0]);
    }
    let ncomp = if color { 3 } else { 1 };
    for (t, table) in qt.iter().enumerate().take(if color { 2 } else { 1 }) {
        out.extend_from_slice(&[0xff, 0xdb, 0, 67, t as u8]);
        out.extend(ZIGZAG.iter().map(|&z| table[z as usize]));
    }
    out.extend_from_slice(&[0xff, 0xc0, 0, 8 + 3 * ncomp, 8]);
    out.extend_from_slice(&(img.height as u16).to_be_bytes());
    out.extend_from_slice(&(img.width as u16).to_be_bytes());
    out.push(ncomp);
    out.extend_from_slice(&[1, (h << 4 | v) as u8, 0]);
    if color {
        out.extend_from_slice(&[2, 0x11, 1, 3, 0x11, 1]);
    }
    let tables: [(u8, &[u8; 16], &[u8]); 4] = [
        (0x00, &DC_LUMA_BITS, &DC_VALS),
        (0x10, &AC_LUMA_BITS, &AC_LUMA_VALS),
        (0x01, &DC_CHROMA_BITS, &DC_VALS),
        (0x11, &AC_CHROMA_BITS, &AC_CHROMA_VALS),
    ];
    for &(id, bits, vals) in tables.iter().take(if color { 4 } else { 2 }) {
        let len = 3 + 16 + vals.len();
        out.extend_from_slice(&[0xff, 0xc4, (len >> 8) as u8, len as u8, id]);
        out.extend_from_slice(bits);
        out.extend_from_slice(vals);
    }
    out.extend_from_slice(&[0xff, 0xda, 0, 6 + 2 * ncomp, ncomp, 1, 0x00]);
    if color {
        out.extend_from_slice(&[2, 0x11, 3, 0x11]);
    }
    out.extend_from_slice(&[0, 63, 0]);

    let huff = [
        (
            Huff::new(&DC_LUMA_BITS, &DC_VALS),
            Huff::new(&AC_LUMA_BITS, &AC_LUMA_VALS),
        ),
        (
            Huff::new(&DC_CHROMA_BITS, &DC_VALS),
            Huff::new(&AC_CHROMA_BITS, &AC_CHROMA_VALS),
        ),
    ];
    let (mw, mh) = (8 * h, 8 * v);
    let mcus_x = w.div_ceil(mw);
    let pw = mcus_x * mw;
    let cw = pw / h;
    let plane = pw * mh;
    let mut strips = alloc_f32(if color { 3 * plane + 2 * cw * 8 } else { plane })?;
    let mut bits = Bits {
        out: &mut out,
        acc: 0,
        n: 0,
    };
    let mut dc = [0i32; 3];
    let mut blk = [[0f32; 8]; 8];
    for my in 0..ht.div_ceil(mh) {
        let (y_plane, rest) = strips.split_at_mut(plane);
        for r in 0..mh {
            let sy = (my * mh + r).min(ht - 1);
            let src = img.row(sy as u32, rb);
            let yrow = &mut y_plane[r * pw..(r + 1) * pw];
            if color {
                let (cb, cr) = rest[..2 * plane].split_at_mut(plane);
                ycc_row(
                    src,
                    yrow,
                    &mut cb[r * pw..(r + 1) * pw],
                    &mut cr[r * pw..(r + 1) * pw],
                    w,
                );
            } else {
                for (d, &s) in yrow.iter_mut().zip(src) {
                    *d = f32::from(s) - 128.0;
                }
                let last = yrow[w - 1];
                yrow[w..].fill(last);
            }
        }
        if color {
            let (full, sub) = rest.split_at_mut(2 * plane);
            if h > 1 || v > 1 {
                for c in 0..2 {
                    downsample(
                        &full[c * plane..(c + 1) * plane],
                        &mut sub[c * cw * 8..(c + 1) * cw * 8],
                        pw,
                        h,
                        v,
                    );
                }
            } else {
                sub[..cw * 8].copy_from_slice(&full[..plane]);
                sub[cw * 8..2 * cw * 8].copy_from_slice(&full[plane..2 * plane]);
            }
        }
        room(bits.out, mcus_x * (h * v + 2) * 512 + 64)?;
        for mx in 0..mcus_x {
            for by in 0..v {
                for bx in 0..h {
                    load(&strips[..plane], pw, mx * mw + bx * 8, by * 8, &mut blk);
                    block(&mut bits, &mut blk, &recip[0], &huff[0], &mut dc[0]);
                }
            }
            if color {
                for c in 0..2 {
                    let s = &strips[3 * plane + c * cw * 8..3 * plane + (c + 1) * cw * 8];
                    load(s, cw, mx * 8, 0, &mut blk);
                    block(&mut bits, &mut blk, &recip[1], &huff[1], &mut dc[1 + c]);
                }
            }
        }
    }
    bits.finish();
    room(&mut out, 2)?;
    out.extend_from_slice(&[0xff, 0xd9]);
    Ok(out)
}

fn density(dpi: f64) -> u16 {
    if dpi.is_nan() || dpi < 1.0 {
        1
    } else if dpi >= 65535.0 {
        65535
    } else {
        dpi as u16
    }
}

fn alloc_f32(n: usize) -> Result<Vec<f32>, Error> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::TooBig)?;
    v.resize(n, 0.0);
    Ok(v)
}

/// One BGR row to level-shifted Y, Cb, Cr (JFIF), the last pixel repeated to the padded width.
fn ycc_row(src: &[u8], y: &mut [f32], cb: &mut [f32], cr: &mut [f32], w: usize) {
    for (((p, y), cb), cr) in src
        .as_chunks::<3>()
        .0
        .iter()
        .take(w)
        .zip(y.iter_mut())
        .zip(cb.iter_mut())
        .zip(cr.iter_mut())
    {
        let (b, g, r) = (f32::from(p[0]), f32::from(p[1]), f32::from(p[2]));
        *y = 0.299 * r + 0.587 * g + 0.114 * b - 128.0;
        *cb = -0.168_735_9 * r - 0.331_264_1 * g + 0.5 * b;
        *cr = 0.5 * r - 0.418_687_6 * g - 0.081_312_4 * b;
    }
    for p in [y, cb, cr] {
        let last = p[w - 1];
        p[w..].fill(last);
    }
}

/// Averages `h` x `v` boxes of a strip `pw` wide into an 8-row strip `pw / h` wide.
fn downsample(src: &[f32], dst: &mut [f32], pw: usize, h: usize, v: usize) {
    let cw = pw / h;
    let k = 1.0 / (h * v) as f32;
    for (r, drow) in dst.chunks_exact_mut(cw).enumerate().take(8) {
        let s0 = &src[r * v * pw..][..pw];
        let s1 = &src[(r * v + v - 1) * pw..][..pw];
        if h == 2 {
            for ((d, a), b) in drow
                .iter_mut()
                .zip(s0.as_chunks::<2>().0.iter())
                .zip(s1.as_chunks::<2>().0.iter())
            {
                *d = if v == 2 {
                    (a[0] + a[1] + b[0] + b[1]) * k
                } else {
                    (a[0] + a[1]) * k
                };
            }
        } else {
            for ((d, &a), &b) in drow.iter_mut().zip(s0).zip(s1) {
                *d = (a + b) * k;
            }
        }
    }
}

fn load(plane: &[f32], pw: usize, x: usize, y: usize, blk: &mut [[f32; 8]; 8]) {
    for (r, row) in blk.iter_mut().enumerate() {
        let at = (y + r) * pw + x;
        if let Some(s) = plane.get(at..at + 8) {
            row.copy_from_slice(s);
        }
    }
}

/// AAN forward DCT of eight vectors, lane by lane (the lanes are columns or, transposed, rows).
#[inline(always)]
#[allow(
    clippy::needless_range_loop,
    reason = "lane-indexed butterflies over eight rows vectorize as written"
)]
fn dct_pass(d: &mut [[f32; 8]; 8]) {
    for i in 0..8 {
        let t0 = d[0][i] + d[7][i];
        let t7 = d[0][i] - d[7][i];
        let t1 = d[1][i] + d[6][i];
        let t6 = d[1][i] - d[6][i];
        let t2 = d[2][i] + d[5][i];
        let t5 = d[2][i] - d[5][i];
        let t3 = d[3][i] + d[4][i];
        let t4 = d[3][i] - d[4][i];
        let t10 = t0 + t3;
        let t13 = t0 - t3;
        let t11 = t1 + t2;
        let t12 = t1 - t2;
        d[0][i] = t10 + t11;
        d[4][i] = t10 - t11;
        let z1 = (t12 + t13) * 0.707_106_77;
        d[2][i] = t13 + z1;
        d[6][i] = t13 - z1;
        let t10 = t4 + t5;
        let t11 = t5 + t6;
        let t12 = t6 + t7;
        let z5 = (t10 - t12) * 0.382_683_43;
        let z2 = 0.541_196_1 * t10 + z5;
        let z4 = 1.306_563 * t12 + z5;
        let z3 = t11 * 0.707_106_77;
        let z11 = t7 + z3;
        let z13 = t7 - z3;
        d[5][i] = z13 + z2;
        d[3][i] = z13 - z2;
        d[1][i] = z11 + z4;
        d[7][i] = z11 - z4;
    }
}

fn transpose(d: &mut [[f32; 8]; 8]) {
    let s = *d;
    for (r, row) in d.iter_mut().enumerate() {
        for (c, v) in row.iter_mut().enumerate() {
            *v = s[c][r];
        }
    }
}

fn block(
    bits: &mut Bits,
    d: &mut [[f32; 8]; 8],
    recip: &[f32; 64],
    huff: &(Huff, Huff),
    last: &mut i32,
) {
    dct_pass(d);
    transpose(d);
    dct_pass(d);
    let flat = d.as_flattened();
    let mut zz = [0i32; 64];
    for ((z, &at), &r) in zz.iter_mut().zip(ZIGZAG_T.iter()).zip(recip.iter()) {
        *z = ((flat[at as usize] * r + 16384.5) as i32 - 16384).clamp(-1023, 1023);
    }
    let (dch, ach) = huff;
    let diff = zz[0] - *last;
    *last = zz[0];
    let (val, n) = magnitude(diff);
    bits.put(
        u32::from(dch.code[n as usize]),
        u32::from(dch.size[n as usize]),
    );
    if n > 0 {
        bits.put(val, n);
    }
    let mut mask = 0u64;
    for (k, &z) in zz.iter().enumerate().skip(1) {
        mask |= u64::from(z != 0) << k;
    }
    let mut prev = 0u32;
    while mask != 0 {
        let k = mask.trailing_zeros();
        mask &= mask - 1;
        let mut run = k - prev - 1;
        while run > 15 {
            bits.put(u32::from(ach.code[0xf0]), u32::from(ach.size[0xf0]));
            run -= 16;
        }
        let (val, n) = magnitude(zz[k as usize]);
        let sym = ((run << 4) | n) as usize & 0xff;
        let size = u32::from(ach.size[sym]);
        bits.put(u32::from(ach.code[sym]) << n | val, size + n);
        prev = k;
    }
    if prev != 63 {
        bits.put(u32::from(ach.code[0]), u32::from(ach.size[0]));
    }
}

/// JPEG's (bits, category) of a coefficient: negative values as their ones' complement.
#[inline(always)]
fn magnitude(v: i32) -> (u32, u32) {
    let n = 32 - v.unsigned_abs().leading_zeros();
    let bits = if v < 0 { (v - 1) as u32 } else { v as u32 };
    (bits & ((1u32 << n) - 1), n.min(15))
}
