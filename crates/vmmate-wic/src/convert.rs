// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-wic/LICENSE)
// Follows these files of Wine (LGPL-2.1-or-later), whose notices are:
// - dlls/windowscodecs/converter.c
//   Copyright 2009 Vincent Povirk
//   Copyright 2016 Dmitry Timoshkov
//! Pixel-format conversion, row by row, with Wine's converter.c results (its tests are the oracle):
//! every source goes through 32bppBGRA except the direct paths Wine has (32-bit -> 24-bit drops
//! alpha without unpremultiplying; PBGRA -> PBGRA copies). Gray/indexed sources use their palette
//! (predefined for gray, as Wine's IWICPalette_InitializePredefined).
//!
//! The kernels are written for LLVM's loop vectorizer (fixed-size chunks, no early exits, u16 math
//! for the /255): NEON ld3/st4/umull on aarch64 and ARM64EC (where Rust has no NEON intrinsics
//! yet), SSE2 on i386. `tests::kernels_vectorize` keeps the scalar reference beside them.

use crate::fmt::Fmt;

/// Formats the converter writes itself (everything else goes to Wine's converter).
pub const TARGETS: [Fmt; 7] = [
    Fmt::Bgra32,
    Fmt::Bgr32,
    Fmt::Pbgra32,
    Fmt::Rgba32,
    Fmt::Prgba32,
    Fmt::Bgr24,
    Fmt::Rgb24,
];

/// `src` -> `dst` is done here.
#[must_use]
pub fn supported(src: Fmt, dst: Fmt) -> bool {
    TARGETS.contains(&dst) && (src == dst || !matches!(src, Fmt::Prgba32))
}

/// The palette a gray format converts through (Wine: WICBitmapPaletteTypeFixedBW/Gray4/Gray16).
#[must_use]
pub fn gray_palette(f: Fmt) -> Option<Vec<u32>> {
    let n: u32 = match f {
        Fmt::BlackWhite => 2,
        Fmt::Gray2 => 4,
        Fmt::Gray4 => 16,
        _ => return None,
    };
    Some(
        (0..n)
            .map(|i| 0xff00_0000 | ((i * 255 / (n - 1)) * 0x01_0101))
            .collect(),
    )
}

/// One row of `w` pixels from `src` (in format `sf`) to `dst` (in `df`); `pal` is the source's
/// palette for indexed and low-bit gray formats (indexes past its end read black, as an
/// uninitialized WIC palette entry). False, nothing written: `src` or `dst` is shorter than a
/// row (a caller's bug; the DLL is panic=abort, so it is checked here once per row).
#[must_use]
pub fn convert_row(
    sf: Fmt,
    src: &[u8],
    df: Fmt,
    dst: &mut [u8],
    w: usize,
    pal: &[u32],
    tmp: &mut Vec<u8>,
) -> bool {
    let row = |f: Fmt| (w as u64 * u64::from(f.bpp())).div_ceil(8);
    if row(sf) > src.len() as u64 || row(df) > dst.len() as u64 || (sf != df && !supported(sf, df))
    {
        return false;
    }
    if sf == df {
        let n = (w * sf.bpp() as usize).div_ceil(8);
        dst[..n].copy_from_slice(&src[..n]);
        return true;
    }
    // Wine's direct 32 -> 24 paths (no unpremultiply)
    if matches!(df, Fmt::Bgr24 | Fmt::Rgb24)
        && matches!(sf, Fmt::Bgr32 | Fmt::Bgra32 | Fmt::Pbgra32 | Fmt::Rgba32)
    {
        let swap = (sf == Fmt::Rgba32) != (df == Fmt::Rgb24);
        drop_alpha(&src[..4 * w], &mut dst[..3 * w], swap);
        return true;
    }
    if matches!(df, Fmt::Bgr24 | Fmt::Rgb24) && matches!(sf, Fmt::Bgr24 | Fmt::Rgb24) {
        swap_rb24(&src[..3 * w], &mut dst[..3 * w], w);
        return true;
    }
    // to BGRA (in dst when it is 32-bit, else in tmp)
    let direct = matches!(
        df,
        Fmt::Bgra32 | Fmt::Bgr32 | Fmt::Pbgra32 | Fmt::Rgba32 | Fmt::Prgba32
    );
    if direct
        && matches!(
            sf,
            Fmt::Indexed1
                | Fmt::Indexed2
                | Fmt::Indexed4
                | Fmt::Indexed8
                | Fmt::BlackWhite
                | Fmt::Gray2
                | Fmt::Gray4
        )
    {
        let bits = sf.bpp() as usize;
        let mut lut = [[0u8; 4]; 256];
        for (i, l) in lut.iter_mut().take(1 << bits).enumerate() {
            *l = pal.get(i).copied().unwrap_or(0).to_le_bytes();
            match df {
                Fmt::Pbgra32 => premultiply(l),
                Fmt::Rgba32 => swap_rb32_inplace(l),
                Fmt::Prgba32 => {
                    premultiply(l);
                    swap_rb32_inplace(l);
                }
                _ => {}
            }
        }
        let d = dst[..4 * w].as_chunks_mut::<4>().0;
        if bits == 8 {
            for (o, &i) in d.iter_mut().zip(src) {
                *o = lut[i as usize];
            }
        } else {
            let mask = (1usize << bits) - 1;
            for (x, o) in d.iter_mut().enumerate() {
                let b = x * bits;
                *o = lut[(usize::from(src.get(b / 8).copied().unwrap_or(0)) >> (8 - bits - b % 8))
                    & mask];
            }
        }
        return true;
    }
    if !direct {
        tmp.resize(4 * w, 0);
    }
    {
        let bgra: &mut [u8] = if direct {
            &mut dst[..4 * w]
        } else {
            &mut tmp[..4 * w]
        };
        to_bgra(sf, src, bgra, w, pal);
        let alpha = matches!(sf, Fmt::Bgra32 | Fmt::Rgba32 | Fmt::Rgba64 | Fmt::Pbgra32);
        match df {
            Fmt::Pbgra32 if alpha => premultiply(bgra),
            Fmt::Rgba32 => swap_rb32_inplace(bgra),
            Fmt::Prgba32 => {
                if alpha {
                    premultiply(bgra);
                }
                swap_rb32_inplace(bgra);
            }
            _ => {}
        }
    }
    if !direct {
        drop_alpha(&tmp[..4 * w], &mut dst[..3 * w], df == Fmt::Rgb24);
    }
    true
}

fn to_bgra(sf: Fmt, s: &[u8], d: &mut [u8], w: usize, pal: &[u32]) {
    let px = |i: usize| -> u32 { pal.get(i).copied().unwrap_or(0) };
    match sf {
        Fmt::Indexed1
        | Fmt::Indexed2
        | Fmt::Indexed4
        | Fmt::Indexed8
        | Fmt::BlackWhite
        | Fmt::Gray2
        | Fmt::Gray4 => {
            let bits = sf.bpp() as usize;
            let mask = (1usize << bits) - 1;
            for (x, o) in d.as_chunks_mut::<4>().0.iter_mut().take(w).enumerate() {
                let b = x * bits;
                let i = (s[b / 8] as usize >> (8 - bits - b % 8)) & mask;
                o.copy_from_slice(&px(i).to_le_bytes());
            }
        }
        Fmt::Gray8 => {
            for (o, &g) in d.as_chunks_mut::<4>().0.iter_mut().zip(s).take(w) {
                o.copy_from_slice(&[g, g, g, 0xff]);
            }
        }
        Fmt::Gray16 => {
            for (o, g) in d
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(s.as_chunks::<2>().0.iter())
                .take(w)
            {
                o.copy_from_slice(&[g[1], g[1], g[1], 0xff]);
            }
        }
        Fmt::Bgr555 | Fmt::Bgr565 => {
            for (o, v) in d
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(s.as_chunks::<2>().0.iter())
                .take(w)
            {
                let v = u16::from_le_bytes([v[0], v[1]]) as u32;
                let (r, g, b) = if sf == Fmt::Bgr555 {
                    let (r, g, b) = ((v >> 10) & 31, (v >> 5) & 31, v & 31);
                    (r << 3 | r >> 2, g << 3 | g >> 2, b << 3 | b >> 2)
                } else {
                    let (r, g, b) = ((v >> 11) & 31, (v >> 5) & 63, v & 31);
                    (r << 3 | r >> 2, g << 2 | g >> 4, b << 3 | b >> 2)
                };
                o.copy_from_slice(&[b as u8, g as u8, r as u8, 0xff]);
            }
        }
        Fmt::Bgr24 => bgr24_to_bgra(&s[..3 * w], &mut d[..4 * w], false),
        Fmt::Rgb24 => bgr24_to_bgra(&s[..3 * w], &mut d[..4 * w], true),
        Fmt::Bgr32 => {
            for (o, i) in d
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(s.as_chunks::<4>().0.iter())
                .take(w)
            {
                o.copy_from_slice(&[i[0], i[1], i[2], 0xff]);
            }
        }
        Fmt::Bgra32 => d[..4 * w].copy_from_slice(&s[..4 * w]),
        Fmt::Rgba32 => swap_rb32(&s[..4 * w], &mut d[..4 * w], w),
        Fmt::Pbgra32 => {
            d[..4 * w].copy_from_slice(&s[..4 * w]);
            for o in d.as_chunks_mut::<4>().0.iter_mut().take(w) {
                let a = o[3] as u32;
                if a != 0 && a != 255 {
                    for c in &mut o[..3] {
                        *c = (*c as u32 * 255 / a) as u8;
                    }
                }
            }
        }
        Fmt::Rgb48 => {
            for (o, i) in d
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(s.as_chunks::<6>().0.iter())
                .take(w)
            {
                o.copy_from_slice(&[i[5], i[3], i[1], 0xff]);
            }
        }
        Fmt::Rgba64 => {
            for (o, i) in d
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(s.as_chunks::<8>().0.iter())
                .take(w)
            {
                o.copy_from_slice(&[i[5], i[3], i[1], i[7]]);
            }
        }
        Fmt::Prgba32 => {}
    }
}

/// `(c * a + 127) / 255` for every colour byte (Wine's premultiply), exact: for x < 65535,
/// x / 255 == (x + 1 + (x >> 8)) >> 8.
pub fn premultiply(p: &mut [u8]) {
    if p.as_chunks::<4>().0.iter().all(|o| o[3] == 255) {
        return;
    }
    for o in p.as_chunks_mut::<4>().0.iter_mut() {
        let a = o[3] as u16;
        for c in &mut o[..3] {
            let x = *c as u16 * a + 127;
            *c = ((x + 1 + (x >> 8)) >> 8) as u8;
        }
    }
}

fn bgr24_to_bgra(s: &[u8], d: &mut [u8], swap: bool) {
    if swap {
        for (o, i) in d
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(s.as_chunks::<3>().0.iter())
        {
            o.copy_from_slice(&[i[2], i[1], i[0], 0xff]);
        }
    } else {
        for (o, i) in d
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(s.as_chunks::<3>().0.iter())
        {
            o.copy_from_slice(&[i[0], i[1], i[2], 0xff]);
        }
    }
}

fn drop_alpha(s: &[u8], d: &mut [u8], swap: bool) {
    if swap {
        for (o, i) in d
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(s.as_chunks::<4>().0.iter())
        {
            o.copy_from_slice(&[i[2], i[1], i[0]]);
        }
    } else {
        for (o, i) in d
            .as_chunks_mut::<3>()
            .0
            .iter_mut()
            .zip(s.as_chunks::<4>().0.iter())
        {
            o.copy_from_slice(&[i[0], i[1], i[2]]);
        }
    }
}

/// RGB8 <-> BGR8, `w` pixels.
pub fn swap_rb24(s: &[u8], d: &mut [u8], w: usize) {
    for (o, i) in d
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(s.as_chunks::<3>().0.iter())
        .take(w)
    {
        o.copy_from_slice(&[i[2], i[1], i[0]]);
    }
}

/// RGBA8 <-> BGRA8, `w` pixels.
pub fn swap_rb32(s: &[u8], d: &mut [u8], w: usize) {
    for (o, i) in d
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(s.as_chunks::<4>().0.iter())
        .take(w)
    {
        o.copy_from_slice(&[i[2], i[1], i[0], i[3]]);
    }
}

fn swap_rb32_inplace(p: &mut [u8]) {
    for o in p.as_chunks_mut::<4>().0.iter_mut() {
        o.swap(0, 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiply_is_exact() {
        for c in 0..=255u32 {
            for a in 0..=255u32 {
                let mut p = [c as u8, c as u8, c as u8, a as u8];
                premultiply(&mut p);
                assert_eq!(p[0] as u32, (c * a + 127) / 255, "c {c} a {a}");
            }
        }
    }

    #[test]
    fn rows_match_wine_formulas() {
        let mut tmp = Vec::new();
        // 565 white/primary, 555, gray16 high byte, rgb48 high bytes
        let mut d = [0u8; 8];
        assert!(convert_row(
            Fmt::Bgr565,
            &[0xff, 0xff, 0x1f, 0x00],
            Fmt::Bgra32,
            &mut d,
            2,
            &[],
            &mut tmp
        ));
        assert_eq!(d, [255, 255, 255, 255, 255, 0, 0, 255]);
        assert!(convert_row(
            Fmt::Bgr555,
            &[0x00, 0x7c, 0xe0, 0x03],
            Fmt::Bgra32,
            &mut d,
            2,
            &[],
            &mut tmp
        ));
        assert_eq!(d, [0, 0, 255, 255, 0, 255, 0, 255]);
        let mut d1 = [0u8; 4];
        assert!(convert_row(
            Fmt::Gray16,
            &[0x12, 0x34],
            Fmt::Bgra32,
            &mut d1,
            1,
            &[],
            &mut tmp
        ));
        assert_eq!(d1, [0x34, 0x34, 0x34, 0xff]);
        assert!(convert_row(
            Fmt::Rgb48,
            &[1, 2, 3, 4, 5, 6],
            Fmt::Bgra32,
            &mut d1,
            1,
            &[],
            &mut tmp
        ));
        assert_eq!(d1, [6, 4, 2, 0xff]);
        // 32bppBGR alpha forced to 255 on the way to PBGRA (no premultiply by garbage alpha)
        assert!(convert_row(
            Fmt::Bgr32,
            &[10, 20, 30, 0],
            Fmt::Pbgra32,
            &mut d1,
            1,
            &[],
            &mut tmp
        ));
        assert_eq!(d1, [10, 20, 30, 255]);
        // BGRA -> 24 drops alpha without unpremultiplying; PBGRA -> BGRA unpremultiplies
        let mut d3 = [0u8; 3];
        assert!(convert_row(
            Fmt::Pbgra32,
            &[50, 60, 70, 128],
            Fmt::Bgr24,
            &mut d3,
            1,
            &[],
            &mut tmp
        ));
        assert_eq!(d3, [50, 60, 70]);
        assert!(convert_row(
            Fmt::Pbgra32,
            &[50, 60, 70, 128],
            Fmt::Bgra32,
            &mut d1,
            1,
            &[],
            &mut tmp
        ));
        assert_eq!(d1, [99, 119, 139, 128]);
        // 4bpp gray through the Gray16 palette, odd width
        let pal = gray_palette(Fmt::Gray4).unwrap();
        let mut d2 = [0u8; 12];
        assert!(convert_row(
            Fmt::Gray4,
            &[0x1f, 0x80],
            Fmt::Bgra32,
            &mut d2,
            3,
            &pal,
            &mut tmp
        ));
        assert_eq!(
            d2,
            [
                0x11, 0x11, 0x11, 255, 255, 255, 255, 255, 0x88, 0x88, 0x88, 255
            ]
        );
        // 8bpp indexed -> RGB24 through BGRA
        let mut d4 = [0u8; 3];
        assert!(convert_row(
            Fmt::Indexed8,
            &[1],
            Fmt::Rgb24,
            &mut d4,
            1,
            &[0, 0xff11_2233],
            &mut tmp
        ));
        assert_eq!(d4, [0x11, 0x22, 0x33]);
    }

    #[test]
    fn premultiply_alpha_paths() {
        let mut tmp = Vec::new();
        let mut d = [0u8; 4];
        assert!(convert_row(
            Fmt::Bgra32,
            &[200, 100, 50, 128],
            Fmt::Pbgra32,
            &mut d,
            1,
            &[],
            &mut tmp
        ));
        assert_eq!(d, [100, 50, 25, 128]);
        assert!(convert_row(
            Fmt::Bgra32,
            &[200, 100, 50, 128],
            Fmt::Prgba32,
            &mut d,
            1,
            &[],
            &mut tmp
        ));
        assert_eq!(d, [25, 50, 100, 128]);
    }
}
