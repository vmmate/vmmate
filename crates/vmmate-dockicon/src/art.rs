//! Art mode (default on, `VMMATE_DOCK_ART=0` off; docs/designs/dock-art.md): the program's art drawn
//! big on a backplate made from its own colours, upscaled by a method chosen for what the art is.
//!
//! - **Fill.** The trimmed art's long side gets [`ART_FILL`] of the tile's safe area (the body
//!   less 6 % a side), about 77 % of the body for a square glyph instead of the classic 62.5 %,
//!   and it is never left small: a 16 or 32 px source is enlarged to the same size as a 256 px one.
//! - **Source.** On every canvas the image that needs the least enlarging (the smallest that is at
//!   least the drawn size, else the largest): the exe's 256 px entry before its 32 px one, the
//!   artist's 128 px before a shrunk 256 px when the drawn size is 128.
//! - **Upscaling by class** ([`classify`]): pixel art (hard alpha, at most 64 px) by
//!   Scale2x / Scale3x steps then an area-average shrink, so its edges stay sharp; flat logos
//!   (anti-aliased, a few colours cover most pixels) by Lanczos-3, then each pixel between two of
//!   the logo's own palette colours is pushed back towards one of them and the silhouette's alpha
//!   ramp is narrowed to about 1.5 output pixels (edge reconstruction: the soft edge of a plain
//!   resample becomes a crisp one); photographic art by Lanczos-3 with its unsharp mask, the
//!   silhouette narrowed the same way when the source's own alpha is crisp.
//! - **Backplate** ([`art_plate`]): a gradient of the art's dominant colour (top) and a second
//!   colour of its own (bottom), light or deep, whichever its outline stands out on, plus a glow
//!   (the art itself, blurred) and a soft shadow under the art.
//! - **Full bleed.** An opaque square icon of any size fills the whole body, clipped to the
//!   squircle, enlarged by its class method.
//! - The 16 and 32 px canvases keep the classic choice of the artist's own small image (legible
//!   before large) on the art backplate.

use crate::{
    CORE_ALPHA, CRISP_MAX, Canvas, FULL_TILE_COVERAGE, Fit, Image, LIGHT_TILE_MIN_CONTRAST,
    MAX_SIDE, OPTICAL_MAX, Rect, SQUARE_ASPECT, TRIM_ALPHA, blur, body_mask, choose, coverage,
    crop, dominant_colour, draw_glyph, draw_tile, edge_luma, grid, lanczos3, mix, rel_luma,
    resample, scale2x, srgb, trim,
};

/// What a source image is, which decides how it is enlarged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Hard alpha (at most [`PIXEL_ART_SOFT`] of it partly transparent), at most
    /// [`PIXEL_ART_SIDE`] px: a palette icon, a game's sprite, a small screenshot. Its pixels are
    /// the art, so they are enlarged as pixels (any colour count: EPX keeps a run's edges and
    /// leaves a many-coloured area as clean blocks rather than smearing it).
    PixelArt,
    /// Anti-aliased, but [`FLAT_LOGO_COLOURS`] colours cover [`FLAT_LOGO_COVER`] of its pixels.
    FlatLogo,
    /// Everything else: gradients, renders, photos.
    Photo,
}

/// The largest side of an image that may count as pixel art.
pub const PIXEL_ART_SIDE: u32 = 64;
/// Share of its visible pixels pixel art may have with partial alpha.
pub const PIXEL_ART_SOFT: f32 = 0.02;
/// How many palette colours a flat logo is made of at most.
pub const FLAT_LOGO_COLOURS: usize = 8;
/// Share of the opaque pixels those colours must cover.
pub const FLAT_LOGO_COVER: f32 = 0.80;
/// The safe area: the body less 6 % a side (the classic glyph margin).
pub const ART_SAFE: f32 = 0.88;
/// A square glyph's long side, as a share of the safe area.
pub const ART_FILL: f32 = 0.87;
/// A wide or tall glyph's long side, as a share of the safe area (its short side stays within
/// [`ART_FILL`]).
pub const ART_LONG_FILL: f32 = 0.94;
/// Share of the visible pixels a source may have as soft content ([`soft_content`]) for its
/// enlarged silhouette to be narrowed (more: soft shadows or glass, left as they are).
pub const CRISP_EDGE_SOFT: f32 = 0.10;
/// Most a pixel-art chain enlarges to (one side), before its area-average shrink.
const CHAIN_MAX_SIDE: u32 = 1536;

/// The opaque pixels' palette: (colour 0..1, share of the opaque pixels) from 4-bit buckets, most
/// common first.
fn palette(img: &Image) -> Vec<([f32; 3], f32)> {
    let mut buckets = vec![[0u64; 4]; 4096];
    let mut n = 0u64;
    for p in img.rgba.as_chunks::<4>().0 {
        if p[3] < 250 {
            continue;
        }
        let k = ((p[0] as usize >> 4) << 8) | ((p[1] as usize >> 4) << 4) | (p[2] as usize >> 4);
        let b = &mut buckets[k];
        b[0] += 1;
        b[1] += p[0] as u64;
        b[2] += p[1] as u64;
        b[3] += p[2] as u64;
        n += 1;
    }
    if n == 0 {
        return Vec::new();
    }
    let mut out: Vec<([f32; 3], f32)> = buckets
        .iter()
        .filter(|b| b[0] > 0)
        .map(|b| {
            let c = b[0] as f32;
            (
                [
                    b[1] as f32 / c / 255.0,
                    b[2] as f32 / c / 255.0,
                    b[3] as f32 / c / 255.0,
                ],
                c / n as f32,
            )
        })
        .collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    out
}

/// The art's distinct colours: the palette's most common colours at least [`PEAK_APART`] from
/// each other, each covering at least half a percent of the opaque pixels, at most
/// [`FLAT_LOGO_COLOURS`] (an anti-aliased edge's in-between colours are not among them).
fn peaks(img: &Image) -> Vec<[f32; 3]> {
    let mut out: Vec<[f32; 3]> = Vec::new();
    for (c, share) in palette(img) {
        if out.len() == FLAT_LOGO_COLOURS || share < 0.005 {
            break;
        }
        let near = out.iter().any(|p| {
            (p[0] - c[0]).powi(2) + (p[1] - c[1]).powi(2) + (p[2] - c[2]).powi(2)
                < PEAK_APART * PEAK_APART
        });
        if !near {
            out.push(c);
        }
    }
    // an anti-aliased edge's own in-between colour (on the line between two others) is not one
    let between = |k: usize| {
        let c = out[k];
        (0..out.len()).any(|i| {
            (i + 1..out.len()).any(|j| {
                if i == k || j == k {
                    return false;
                }
                let (a, b) = (out[i], out[j]);
                let s = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
                let l2 = s[0] * s[0] + s[1] * s[1] + s[2] * s[2];
                let t = ((c[0] - a[0]) * s[0] + (c[1] - a[1]) * s[1] + (c[2] - a[2]) * s[2]) / l2;
                let on = mix(a, b, t.clamp(0.0, 1.0));
                let r2 = (c[0] - on[0]).powi(2) + (c[1] - on[1]).powi(2) + (c[2] - on[2]).powi(2);
                l2 > 0.0 && (0.15..=0.85).contains(&t) && r2 < 0.06 * 0.06
            })
        })
    };
    let keep: Vec<bool> = (0..out.len()).map(|k| !between(k)).collect();
    out.into_iter()
        .zip(keep)
        .filter_map(|(c, k)| k.then_some(c))
        .collect()
}

/// The share of `img`'s visible pixels that are soft content: partly transparent and none of
/// its eight neighbours opaque (a drop shadow, a glow, glass; an anti-aliased rim is next to one).
fn soft_content(img: &Image) -> f32 {
    let (w, h) = (img.w as i64, img.h as i64);
    let a = |x: i64, y: i64| {
        if x < 0 || y < 0 || x >= w || y >= h {
            0
        } else {
            img.alpha(x as u32, y as u32)
        }
    };
    let (mut visible, mut soft) = (0u64, 0u64);
    for y in 0..h {
        for x in 0..w {
            let v = a(x, y);
            if v <= TRIM_ALPHA {
                continue;
            }
            visible += 1;
            let rim = (-1..=1).any(|dy| (-1..=1).any(|dx| a(x + dx, y + dy) >= 247));
            if v < 247 && !rim {
                soft += 1;
            }
        }
    }
    soft as f32 / visible.max(1) as f32
}

/// How far apart (RGB distance, 0..1 a channel) two of the art's distinct colours are at least.
pub const PEAK_APART: f32 = 0.2;

/// The share of `img`'s visible pixels (alpha above the trim threshold) that are partly
/// transparent.
fn soft_share(img: &Image) -> f32 {
    let (mut visible, mut soft) = (0u64, 0u64);
    for p in img.rgba.as_chunks::<4>().0 {
        if p[3] > TRIM_ALPHA {
            visible += 1;
            if p[3] < 247 {
                soft += 1;
            }
        }
    }
    soft as f32 / visible.max(1) as f32
}

/// What `img` is (see [`Class`]); decide it on the trimmed art.
pub fn classify(img: &Image) -> Class {
    let opaque = img.rgba.as_chunks::<4>().0.iter().any(|p| p[3] == 255);
    if opaque && img.w.max(img.h) <= PIXEL_ART_SIDE && soft_share(img) <= PIXEL_ART_SOFT {
        return Class::PixelArt;
    }
    let pal = palette(img);
    let top: f32 = pal.iter().take(FLAT_LOGO_COLOURS).map(|p| p.1).sum();
    if !pal.is_empty() && top >= FLAT_LOGO_COVER {
        Class::FlatLogo
    } else {
        Class::Photo
    }
}

/// `img` at three times its size by Scale3x (EPX's 3x form, A. Mazzoleni): each pixel becomes
/// nine, edges and corners taking a neighbour's colour where the neighbours agree.
pub fn scale3x(img: &Image) -> Image {
    let (w, h) = (img.w as i64, img.h as i64);
    let px = |x: i64, y: i64| -> [u8; 4] {
        let (x, y) = (x.clamp(0, w - 1), y.clamp(0, h - 1));
        let o = ((y * w + x) * 4) as usize;
        img.rgba[o..o + 4].try_into().unwrap_or([0; 4])
    };
    let mut out = Image::new(img.w * 3, img.h * 3);
    let ow = (w * 3) as usize;
    for y in 0..h {
        for x in 0..w {
            let (a, b, c) = (px(x - 1, y - 1), px(x, y - 1), px(x + 1, y - 1));
            let (d, e, f) = (px(x - 1, y), px(x, y), px(x + 1, y));
            let (g, hh, i) = (px(x - 1, y + 1), px(x, y + 1), px(x + 1, y + 1));
            let q = if b != hh && d != f {
                [
                    if d == b { d } else { e },
                    if (d == b && e != c) || (b == f && e != a) {
                        b
                    } else {
                        e
                    },
                    if b == f { f } else { e },
                    if (d == b && e != g) || (d == hh && e != a) {
                        d
                    } else {
                        e
                    },
                    e,
                    if (b == f && e != i) || (hh == f && e != c) {
                        f
                    } else {
                        e
                    },
                    if d == hh { d } else { e },
                    if (d == hh && e != i) || (hh == f && e != g) {
                        hh
                    } else {
                        e
                    },
                    if hh == f { f } else { e },
                ]
            } else {
                [e; 9]
            };
            for (k, col) in q.iter().enumerate() {
                let (dx, dy) = ((x * 3) as usize + k % 3, (y * 3) as usize + k / 3);
                let o = (dy * ow + dx) * 4;
                out.rgba[o..o + 4].copy_from_slice(col);
            }
        }
    }
    out
}

/// The Scale2x / Scale3x steps for an enlargement of at least `need` of an image whose longer
/// side is `side`: the smallest product of 2s and 3s that reaches it (fewer steps on a tie), 3s
/// first, the side kept within [`CHAIN_MAX_SIDE`] (then the largest product that fits).
fn chain(need: f32, side: u32) -> Vec<u32> {
    let mut best: Option<(u32, u32, u32)> = None; // (product, twos, threes)
    let mut fits: Option<(u32, u32, u32)> = None; // the largest product within the side cap
    for twos in 0..6u32 {
        for threes in 0..5u32 {
            let p = 2u32.pow(twos) * 3u32.pow(threes);
            if side.saturating_mul(p) > CHAIN_MAX_SIDE {
                continue;
            }
            if fits.is_none_or(|(fp, ..)| p > fp) {
                fits = Some((p, twos, threes));
            }
            if (p as f32) < need {
                continue;
            }
            if best.is_none_or(|(bp, bt, bh)| p < bp || (p == bp && twos + threes < bt + bh)) {
                best = Some((p, twos, threes));
            }
        }
    }
    let Some((_, twos, threes)) = best.or(fits) else {
        return Vec::new();
    };
    let mut steps = vec![3; threes as usize];
    steps.extend(std::iter::repeat_n(2, twos as usize));
    steps
}

/// The cubic B-spline (support 2): smooth, never negative.
fn bspline(x: f32) -> f32 {
    let x = x.abs();
    if x < 1.0 {
        (4.0 - 6.0 * x * x + 3.0 * x * x * x) / 6.0
    } else if x < 2.0 {
        (2.0 - x).powi(3) / 6.0
    } else {
        0.0
    }
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Edge reconstruction of an image `src` enlarged `scale` times into `up` (straight alpha):
/// the silhouette's alpha ramp narrowed to about 1.5 output pixels (when `src`'s own alpha is
/// crisp), and with `snap`, each opaque pixel that lies between two of `src`'s palette colours
/// pushed towards the nearer one the same way (a flat logo's inner edges).
fn reconstruct_edges(up: &mut Image, src: &Image, scale: f32, snap: bool) {
    let w = (0.6 / scale).clamp(0.02, 0.5);
    let alpha = soft_content(src) <= CRISP_EDGE_SOFT;
    let pal = if snap { peaks(src) } else { Vec::new() };
    let d2 = |a: [f32; 3], b: [f32; 3]| {
        (a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)
    };
    for p in up.rgba.as_chunks_mut::<4>().0 {
        if alpha {
            let a = p[3] as f32 / 255.0;
            p[3] = (smoothstep(0.5 - w, 0.5 + w, a) * 255.0).round() as u8;
        }
        if pal.len() < 2 || p[3] < 128 {
            continue;
        }
        let c = srgb([p[0], p[1], p[2]]);
        let (mut i1, mut i2) = (0usize, 1usize);
        if d2(c, pal[i2]) < d2(c, pal[i1]) {
            std::mem::swap(&mut i1, &mut i2);
        }
        for (k, q) in pal.iter().enumerate().skip(2) {
            let d = d2(c, *q);
            if d < d2(c, pal[i1]) {
                i2 = i1;
                i1 = k;
            } else if d < d2(c, pal[i2]) {
                i2 = k;
            }
        }
        let (c1, c2) = (pal[i1], pal[i2]);
        let seg = [c2[0] - c1[0], c2[1] - c1[1], c2[2] - c1[2]];
        let len2 = seg[0] * seg[0] + seg[1] * seg[1] + seg[2] * seg[2];
        if len2 < 0.0025 {
            continue;
        }
        let t = (((c[0] - c1[0]) * seg[0] + (c[1] - c1[1]) * seg[1] + (c[2] - c1[2]) * seg[2])
            / len2)
            .clamp(0.0, 1.0);
        if d2(c, mix(c1, c2, t)) > 0.01 {
            continue; // not between two palette colours (a gradient): kept
        }
        let s = mix(c1, c2, smoothstep(0.5 - w, 0.5 + w, t));
        for k in 0..3 {
            p[k] = (s[k].clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
}

/// `img` (trimmed art) prepared for drawing at `w` x `h` by the method of `class`: pixel
/// art through Scale2x / Scale3x steps (at least that large; the drawing shrinks it by area
/// average), flat logos and photographic art by Lanczos-3 and edge reconstruction (exactly that
/// size). An image already at least that large comes back as it is.
pub fn upscale(img: &Image, w: u32, h: u32, class: Class) -> Image {
    let need = (w as f32 / img.w.max(1) as f32).max(h as f32 / img.h.max(1) as f32);
    if need <= 1.0 {
        return img.clone();
    }
    match class {
        Class::PixelArt => {
            let mut out = img.clone();
            for k in chain(need, img.w.max(img.h)) {
                out = if k == 3 { scale3x(&out) } else { scale2x(&out) };
            }
            out
        }
        Class::FlatLogo => {
            // a smooth, overshoot-free interpolation whose level sets edge reconstruction then
            // turns into crisp contours (no ringing to turn into double lines)
            let mut up = resample(img, w, h, 2.0, &bspline, 0.0, need);
            reconstruct_edges(&mut up, img, need, true);
            up
        }
        Class::Photo => {
            let mut up = lanczos3(img, w, h, need);
            reconstruct_edges(&mut up, img, need, false);
            up
        }
    }
}

/// The scale at which art trimmed to `t` (opaque pixels covering `cov` of its box) is drawn
/// on a `px` canvas: [`ART_FILL`] of the safe area for a square glyph, [`ART_LONG_FILL`] for
/// a wide one (its short side within [`ART_FILL`]), up to [`OPTICAL_MAX`] more for a round or
/// sparse one.
pub fn art_scale(t: Rect, px: u32, cov: f32) -> f32 {
    let (_, body) = grid(px);
    let safe = body * ART_SAFE;
    let (tw, th) = (t.w.max(1) as f32, t.h.max(1) as f32);
    let (long, short) = (tw.max(th), tw.min(th));
    let optical = (0.85 / cov.max(0.05)).sqrt().clamp(1.0, OPTICAL_MAX);
    optical
        * if long / short <= SQUARE_ASPECT {
            ART_FILL * safe / long
        } else {
            (ART_LONG_FILL * safe / long).min(ART_FILL * safe / short)
        }
}

/// Whether the icon is an opaque square of any size (decided on its largest image): it then
/// fills the whole body ([`render_art`]). Its four sides must be straight and opaque too (each
/// side's line a little inside the box, its middle 80 %, at least 90 % opaque), so a glyph that
/// only covers most of its box (a monitor with a glass overflowing a corner) stays a glyph.
pub fn full_bleed(sources: &[Image]) -> bool {
    let Some(big) = sources.iter().max_by_key(|s| s.w as u64 * s.h as u64) else {
        return false;
    };
    let Some(t) = trim(big, TRIM_ALPHA) else {
        return false;
    };
    let (long, short) = (t.w.max(t.h) as f32, t.w.min(t.h) as f32);
    if long / short > 1.08
        || long < 0.85 * big.w.max(big.h) as f32
        || coverage(big, t) < FULL_TILE_COVERAGE
    {
        return false;
    }
    let d = (t.w.min(t.h) / 25).max(1);
    // the side lines lie d inside the box: a box too small for them (1x1, 2x2) is no square
    if t.w.min(t.h) < 2 * d + 2 {
        return false;
    }
    let side = |horizontal: bool, at: u32| {
        let (n, from) = if horizontal { (t.w, t.x) } else { (t.h, t.y) };
        let (lo, hi) = (from + n / 10, from + n - n / 10);
        let opaque = (lo..hi)
            .filter(|&i| {
                let (x, y) = if horizontal { (i, at) } else { (at, i) };
                big.alpha(x, y) > CORE_ALPHA
            })
            .count();
        opaque as f32 >= 0.9 * (hi - lo).max(1) as f32
    };
    side(true, t.y + d)
        && side(true, t.y + t.h - 1 - d)
        && side(false, t.x + d)
        && side(false, t.x + t.w - 1 - d)
}

/// The backplate's top and bottom colours for these sources: a gradient of the art's dominant
/// colour and a second colour of its own, light (`dark` false) or deep (`dark` true), each
/// swapped for the other when the art's outline would not stand out on it (contrast ratio below
/// [`LIGHT_TILE_MIN_CONTRAST`]).
pub fn art_plate(sources: &[Image], dark: bool) -> ([f32; 3], [f32; 3]) {
    let big = sources.iter().max_by_key(|s| s.w as u64 * s.h as u64);
    let tint = big
        .and_then(dominant_colour)
        .map(srgb)
        .unwrap_or([0.5, 0.5, 0.52]);
    // the second colour: the most common saturated palette colour of another hue
    let second = big
        .map(palette)
        .unwrap_or_default()
        .into_iter()
        .take(16)
        .map(|p| p.0)
        .find(|c| {
            let mx = c[0].max(c[1]).max(c[2]);
            let sat = if mx > 0.0 {
                (mx - c[0].min(c[1]).min(c[2])) / mx
            } else {
                0.0
            };
            let far = (c[0] - tint[0]).abs() + (c[1] - tint[1]).abs() + (c[2] - tint[2]).abs();
            sat >= 0.25 && mx >= 0.2 && far >= 0.35
        })
        .unwrap_or(tint);
    let light = (
        mix([1.0, 1.0, 1.0], tint, 0.18),
        mix([0.93, 0.93, 0.945], second, 0.38),
    );
    let deep = (
        mix([0.24, 0.24, 0.26], tint, 0.32),
        mix([0.07, 0.07, 0.08], second, 0.22),
    );
    let lum = |p: ([f32; 3], [f32; 3])| rel_luma(mix(p.0, p.1, 0.5));
    let edge = big.and_then(edge_luma);
    let light_ok = edge.is_none_or(|e| (lum(light) + 0.05) / (e + 0.05) >= LIGHT_TILE_MIN_CONTRAST);
    let deep_ok = edge.is_none_or(|e| (e + 0.05) / (lum(deep) + 0.05) >= LIGHT_TILE_MIN_CONTRAST);
    match (dark, light_ok, deep_ok) {
        (false, true, _) | (true, true, false) => light,
        _ => deep,
    }
}

/// The source to draw on a `px` canvas in art mode, its trim and its scale: the image that needs
/// the least enlarging (of those shrunk or at their own size the least shrunk, else the least
/// enlarged; the larger image on a tie). `full`: the art fills the body.
fn choose_art(sources: &[Image], px: u32, full: bool) -> Option<(usize, Rect, f32)> {
    let (_, body) = grid(px);
    let mut best: Option<(usize, Rect, f32, u32)> = None;
    for (i, s) in sources.iter().enumerate() {
        if s.w == 0 || s.h == 0 || s.w > MAX_SIDE || s.h > MAX_SIDE {
            continue;
        }
        let Some(t) = trim(s, TRIM_ALPHA) else {
            continue;
        };
        let sc = if full {
            body / t.w.max(t.h) as f32
        } else {
            art_scale(t, px, coverage(s, t))
        };
        let side = s.w.max(s.h);
        let better = match best {
            None => true,
            Some((_, _, b, bs)) => match (sc <= 1.0, b <= 1.0) {
                (true, false) => true,
                (false, true) => false,
                (true, true) => sc > b + 1e-4 || ((sc - b).abs() <= 1e-4 && side > bs),
                (false, false) => sc < b - 1e-4 || ((sc - b).abs() <= 1e-4 && side > bs),
            },
        };
        if better {
            best = Some((i, t, sc, side));
        }
    }
    best.map(|(i, t, sc, _)| (i, t, sc))
}

/// The program's icon as a `px` x `px` app icon in art mode (straight alpha RGBA): the art big
/// on a backplate of its own colours, `dark` for the dark appearance (see the module docs).
/// None when no source has any pixels or `px` is outside 16..=1024.
pub fn render_art(sources: &[Image], px: u32, dark: bool) -> Option<Image> {
    if !(16..=1024).contains(&px) {
        return None;
    }
    let full = full_bleed(sources);
    let (inset, body) = grid(px);
    let (glyph, f) = if px <= CRISP_MAX && !full {
        // the artist's own small image, as the classic renderer picks and sizes it
        let (i, t, f) = choose(sources, px)?;
        let mut img = crop(&sources[i], t);
        if f.nearest && f.scale >= 2.0 {
            let mut k = 1.0;
            while k < f.scale {
                img = scale2x(&img);
                k *= 2.0;
            }
        } else if f.scale > 1.0 {
            img = upscale(&img, f.w, f.h, classify(&img));
        }
        (img, f)
    } else {
        let (i, t, sc) = choose_art(sources, px, full)?;
        let c = crop(&sources[i], t);
        let w = ((t.w as f32 * sc).round() as u32).max(1);
        let h = ((t.h as f32 * sc).round() as u32).max(1);
        let img = upscale(&c, w, h, classify(&c));
        let (x, y) = if full {
            let off = |n: u32| (inset + (body - n as f32) / 2.0).round() as i32;
            (off(w), off(h))
        } else {
            // centred on the opaque core across, on the core's top to the art's bottom down (a
            // glyph's own drop shadow counts half), within the safe area
            let core = trim(&sources[i], CORE_ALPHA).unwrap_or(t);
            let ccx = (core.x as f32 + core.w as f32 / 2.0 - t.x as f32) * (w as f32 / t.w as f32);
            let ccy = (core.y as f32 - t.y as f32
                + (t.y + t.h).saturating_sub(core.y) as f32 / 2.0)
                * (h as f32 / t.h as f32);
            let margin = body * (1.0 - ART_SAFE) / 2.0;
            let place = |c: f32, n: u32| -> i32 {
                let lo = inset + margin;
                let hi = inset + body - margin - n as f32;
                let p = px as f32 / 2.0 - c;
                (if hi >= lo {
                    p.clamp(lo, hi)
                } else {
                    px as f32 / 2.0 - n as f32 / 2.0
                })
                .round() as i32
            };
            (place(ccx, w), place(ccy, h))
        };
        (
            img,
            Fit {
                scale: sc,
                w,
                h,
                x,
                y,
                nearest: false,
            },
        )
    };
    let whole = Rect {
        x: 0,
        y: 0,
        w: glyph.w,
        h: glyph.h,
    };
    let f = Fit {
        scale: f.w as f32 / glyph.w as f32,
        nearest: false,
        ..f
    };
    let (top, bottom) = art_plate(sources, dark);
    let mut cv = Canvas {
        px,
        c: vec![[0.0; 4]; (px * px) as usize],
    };
    let mask = body_mask(px, 0.0);
    draw_tile(
        &mut cv,
        &mask,
        top,
        bottom,
        rel_luma(mix(top, bottom, 0.5)) > 0.4,
    );
    if !full && px > CRISP_MAX {
        // the art on a layer of its own: blurred, a glow of its colours; its alpha, blurred and
        // a little lower, a soft shadow; both within the body
        let mut layer = Canvas {
            px,
            c: vec![[0.0; 4]; (px * px) as usize],
        };
        draw_glyph(&mut layer, &glyph, whole, f, &mask);
        let unit = px as f32 / 1024.0;
        let q = if px >= 256 { 4 } else { 1 };
        let qs = px / q;
        let small = |k: usize| -> Vec<f32> {
            let mut v = vec![0f32; (qs * qs) as usize];
            for y in 0..qs * q {
                for x in 0..qs * q {
                    v[((y / q) * qs + x / q) as usize] += layer.c[(y * px + x) as usize][k];
                }
            }
            v.iter_mut().for_each(|s| *s /= (q * q) as f32);
            v
        };
        let glow: Vec<Vec<f32>> = (0..4)
            .map(|k| blur(&small(k), qs, 36.0 * unit / q as f32))
            .collect();
        let at = |g: &[f32], x: u32, y: u32| -> f32 {
            let fx = ((x as f32 + 0.5) / q as f32 - 0.5).clamp(0.0, (qs - 1) as f32);
            let fy = ((y as f32 + 0.5) / q as f32 - 0.5).clamp(0.0, (qs - 1) as f32);
            let (x0, y0) = (fx as u32, fy as u32);
            let (x1, y1) = ((x0 + 1).min(qs - 1), (y0 + 1).min(qs - 1));
            let (tx, ty) = (fx - x0 as f32, fy - y0 as f32);
            let v = |x: u32, y: u32| g[(y * qs + x) as usize];
            (v(x0, y0) * (1.0 - tx) + v(x1, y0) * tx) * (1.0 - ty)
                + (v(x0, y1) * (1.0 - tx) + v(x1, y1) * tx) * ty
        };
        let alpha: Vec<f32> = layer.c.iter().map(|p| p[3]).collect();
        let shadow = blur(&alpha, px, 12.0 * unit);
        let dy = (14.0 * unit).round() as u32;
        for y in 0..px {
            for x in 0..px {
                let o = (y * px + x) as usize;
                let m = mask[o];
                if m <= 0.0 {
                    continue;
                }
                let g = 0.32 * m;
                let s: [f32; 4] = std::array::from_fn(|k| at(&glow[k], x, y) * g);
                cv.over(x, y, s);
                if y >= dy {
                    let a = shadow[((y - dy) * px + x) as usize] * 0.22 * m;
                    cv.over(x, y, [0.0, 0.0, 0.0, a]);
                }
            }
        }
    }
    draw_glyph(&mut cv, &glyph, whole, f, &mask);
    Some(cv.into_image())
}

/// How large art mode draws the art on a `px` canvas: the drawn art's long side over the body's
/// (1 for a full bleed). None when no source has any pixels.
pub fn art_fill(sources: &[Image], px: u32) -> Option<f32> {
    let full = full_bleed(sources);
    let (_, body) = grid(px);
    let (_, t, sc) = choose_art(sources, px, full)?;
    Some(t.w.max(t.h) as f32 * sc / body)
}

/// A coarse fingerprint of an icon: its 8 x 8 cells' mean premultiplied red, green, blue and
/// alpha, 4 bits each (row by row, cell by cell). None under 8 px.
fn fingerprint(img: &Image) -> Option<[u8; 256]> {
    if img.w < 8 || img.h < 8 {
        return None;
    }
    let mut out = [0u8; 256];
    for cy in 0..8u32 {
        for cx in 0..8u32 {
            let (x0, x1) = (cx * img.w / 8, (cx + 1) * img.w / 8);
            let (y0, y1) = (cy * img.h / 8, (cy + 1) * img.h / 8);
            let mut s = [0u64; 4];
            for y in y0..y1 {
                for x in x0..x1 {
                    let o = ((y * img.w + x) * 4) as usize;
                    let p = &img.rgba[o..o + 4];
                    let a = p[3] as u64;
                    for (v, &c) in s.iter_mut().zip(&p[..3]) {
                        *v += c as u64 * a / 255;
                    }
                    s[3] += a;
                }
            }
            let n = ((x1 - x0) * (y1 - y0)).max(1) as u64;
            let at = ((cy * 8 + cx) * 4) as usize;
            for (o, v) in out[at..at + 4].iter_mut().zip(s) {
                *o = (v / n / 16) as u8;
            }
        }
    }
    Some(out)
}

/// Fingerprints ([`fingerprint`], hex) of the icons Wine gives a window that names none: user32's
/// IDI_WINLOGO (win32u's fallback for a window without an icon) and IDI_APPLICATION (what
/// `LoadIcon(NULL, IDI_APPLICATION)` gives a window class), each image of the .ico.
const WINE_STOCK: [&str; 8] = [
    // oic_winlogo 16 px
    "000000002225555a555a2225000000000000000044467779555844470000000000000000644a844c600b644c0000000000000000644d933f900f855e00000000000000002224944fa55f2224000000000000000000003337333700000000000000000000111355595559111300000000000000006659999d9a9e665a00000000",
    // oic_winlogo 32 px
    "0000000022244447444722240000000000000000333466673335333500000000000000005338844c600b644a0000000000000000533c944f911f844c00000000000000001113833ea44e2223000000000000000000003335333500000000000000000000000155595559010100000000000000002223777a777b222300000000",
    // oic_winlogo 48 px
    "0000000011123336333611120000000000000000111366672224222400000000000000004337844c600b52280000000000000000422a944f911f633b00000000000000001002833da33d111200000000000000000000222522250000000000000000000000014436444711110000000000000000111233374448111300000000",
    // oic_winlogo 256 px
    "0000000022235557555722230000000000000000111255560003222400000000000000004338944d811c63390000000000000000422a833f800f633a00000000000000000001733c944c111100000000000000000000222422240000000000000000000011124437333911120000000000000000111233364447111200000000",
    // oic_sample 16 px
    "111255575557555755575557555711125557cdef8acf8acf8acf8acfcdef55575557cdef9acf9acf9acf9acfcdef55575557ffffffffffffffffffffffff55575557ffffeeefeeefeeefeeefffff55575557eeefeeefeeefeeefeeefeeef55575557eeefeeefeeefeeefeeefeeef555711125558555855595559555855581112",
    // oic_sample 32 px
    "44456667666766676667666766674445889b78bf78bf78bf78bf78bf78bf889baaabffffffffffffffffffffffffaaab999bffffffffffffffffffffffff999b999beeefeeefeeefeeefeeefeeef999b999beeefeeefeeefeeefeeefeeef999b999beeefeeefeeefeeefeeefeeef999b33365558555855585558555855583336",
    // oic_sample 48 px
    "44464557455745574557455745574446889d79bf79bf79bf79bf79bf79bf889dbbbdffffffffffffffffffffffffbbbdbbbdffffffffffffffffffffffffbbbdbbbdeeefeeefeeefeeefeeefeeefbbbdbbbdeeefeeefeeefeeefeeefeeefbbbdaaadeeefeeefeeefeeefeeefeeefaaad44466668666866686668666866684446",
    // oic_sample 256 px
    "22244457445744574457445744572224667989bf89bf89bf89bf89bf89bf66798889ffffffffffffffffffffffff88898889ffffffffffffffffffffffff88898889eeefeeefeeefeeefeeefeeef88898889eeefeeefeeefeeefeeefeeef88898889eeefeeefeeefeeefeeefeeef888900011113111311131113111311130001",
];

/// Whether `img` is one of Wine's stock window icons ([`WINE_STOCK`]) at any size: no icon of the
/// program's own, so art mode keeps the program's monogram instead.
pub fn wine_stock_icon(img: &Image) -> bool {
    let Some(f) = fingerprint(img) else {
        return false;
    };
    WINE_STOCK.iter().any(|hex| {
        let mut sum = 0u32;
        let mut most = 0u8;
        for (i, c) in hex.bytes().enumerate() {
            let v = (c as char).to_digit(16).unwrap_or(0) as u8;
            let d = v.abs_diff(f.get(i).copied().unwrap_or(0));
            sum += d as u32;
            most = most.max(d);
        }
        hex.len() == 256 && sum <= STOCK_SUM && most <= STOCK_MOST
    })
}

/// [`wine_stock_icon`]'s tolerance: the total and the largest fingerprint difference.
const STOCK_SUM: u32 = 64;
const STOCK_MOST: u8 = 3;

/// [`crate::icns`] in art mode: every size of [`crate::ICNS_SIZES`] by [`render_art`].
pub fn icns_art(sources: &[Image], dark: bool) -> Option<Vec<u8>> {
    crate::icns_with(|px| render_art(sources, px, dark))
}

#[cfg(test)]
#[path = "art_tests.rs"]
mod tests;
