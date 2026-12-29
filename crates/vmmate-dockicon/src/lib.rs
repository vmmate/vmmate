//! A Windows program's icon as a macOS 26 style app icon (docs/designs/dock-names.md).
//!
//! Since macOS 26 the Dock puts an icon that is not the system's rounded square into a grey
//! tile of its own. A Windows icon is any shape, so vmmate draws its own tile and puts the
//! program's icon on it:
//! - **Apple's grid.** On a 1024 px canvas the tile (the "body") is 824 px with a 100 px
//!   margin, the same size and optical weight as Finder or Safari next to it. Smaller canvases
//!   use Apple's per-size template insets ([`grid`]). The outline is a superellipse (the
//!   continuous-curvature corner, not a plain rounded rectangle); [`SQUIRCLE_N`] was fitted
//!   to the system icons' own alpha (dock-names.md, "Shape").
//! - **A soft drop shadow** under the tile and a faint light rim at its top edge, after Apple's
//!   production templates (black 30 %, 10/1024 down, 10/1024 blur).
//! - **The glyph by optical size.** Transparent padding is trimmed first; a square glyph's
//!   longer side gets [`SQUARE_FILL`] of the body, a wide or tall one's long side gets
//!   [`LONG_FILL`] with its short side at most [`SQUARE_FILL`]. The aspect ratio is always kept.
//!   The glyph is centred on its opaque core across, and on its core's top to its bottom
//!   down, so a glyph that carries its own drop shadow sits slightly higher (by half its
//!   shadow).
//! - **Native sharpness.** Every size is rendered from the best of the icon's own images
//!   ([`choose`]): a hand-drawn 32 px image on a 64 px canvas is used pixel for pixel. Images
//!   larger than 48 px are only ever scaled down (area average); images of 48 px or less may
//!   be enlarged by powers of two, each doubling by [`scale2x`]: at most 2x (as v1), up to 8x
//!   for [`flat_art`] (opaque-or-clear pixels, few colours), so a 32 px palette icon fills a
//!   Retina Dock tile with sharp edges and anti-aliased art never turns blocky.
//! - **Full tiles.** An icon that is already an opaque square or rounded square ([`full_tile`])
//!   fills the tile's body at Apple's inset, clipped to the squircle (no tile on a tile); like
//!   any image larger than 48 px it is only shrunk, so a body larger than the art shows it at
//!   its own size.
//! - **Light and dark.** [`auto_tile`] for the light appearance, [`auto_dark_tile`] (graphite
//!   unless the glyph is too dark for it) for the dark one; colours are sRGB throughout.
//! - **Every size rendered.** [`icns`] renders 16 to 1024 px including the @2x entries, each at
//!   its own size from the best source image, never one image scaled down.
//!
//! The shipped app's presenter (`NSApplication.applicationIconImage`) and the per-program app
//! bundles use the same [`render_tile`] / [`icns`], so the Dock shows the same icon either way.
//!
//! **Art mode** ([`render_art`] / [`icns_art`], the controller's art mode, default on (`VMMATE_DOCK_ART=0` off);
//! docs/designs/dock-art.md): the art drawn big on a backplate of its own colours, enlarged by a
//! method chosen per kind of art (pixel art, flat logo, photographic).

use std::ffi::{c_int, c_ulong};

mod art;
pub use art::{
    ART_FILL, ART_LONG_FILL, ART_SAFE, Class, art_fill, art_plate, art_scale, classify, full_bleed,
    icns_art, render_art, scale3x, upscale, wine_stock_icon,
};
mod strokes;
pub use strokes::{
    MONOGRAM_COLOURS, Text, draw_text, in_font, monogram_colour, monogram_glyph, monogram_letter,
    text_width,
};

/// RGBA pixels with straight (not premultiplied) alpha, row-major, top row first. The fields
/// are private: every Image has w x h x 4 bytes and no zero side (the renderer indexes by
/// them; review of dock-names L4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    w: u32,
    h: u32,
    rgba: Vec<u8>,
}

impl Image {
    pub fn w(&self) -> u32 {
        self.w
    }

    pub fn h(&self) -> u32 {
        self.h
    }

    /// Its w x h x 4 bytes.
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// A transparent image (crate-internal: sides are the renderer's own, never zero).
    pub(crate) fn new(w: u32, h: u32) -> Image {
        Image {
            w,
            h,
            rgba: vec![0; w as usize * h as usize * 4],
        }
    }

    /// From RGBA bytes (straight alpha); None when the size does not match or is zero.
    pub fn from_rgba(w: u32, h: u32, rgba: Vec<u8>) -> Option<Image> {
        (w > 0
            && h > 0
            && w <= MAX_SIDE
            && h <= MAX_SIDE
            && rgba.len() == w as usize * h as usize * 4)
            .then_some(Image { w, h, rgba })
    }

    /// From BGRA bytes (straight alpha), the layout the presenter's window icons come in.
    pub fn from_bgra(w: u32, h: u32, bgra: &[u8]) -> Option<Image> {
        let n = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        let px = bgra.get(..n)?;
        let mut rgba = Vec::with_capacity(n);
        for p in px.as_chunks::<4>().0.iter() {
            rgba.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
        }
        Image::from_rgba(w, h, rgba)
    }

    fn alpha(&self, x: u32, y: u32) -> u8 {
        self.rgba[(y as usize * self.w as usize + x as usize) * 4 + 3]
    }
}

/// Largest side of a source image looked at (an `.ico` image is at most 1024).
pub const MAX_SIDE: u32 = 1024;
/// A square glyph's longer side, as a fraction of the tile body (60-65 % per the design).
pub const SQUARE_FILL: f32 = 0.625;
/// A wide or tall glyph's long side, as a fraction of the body (its short side stays within
/// [`SQUARE_FILL`]).
pub const LONG_FILL: f32 = 0.72;
/// Longer side / shorter side up to which a glyph counts as square.
pub const SQUARE_ASPECT: f32 = 1.25;
/// On the 16 px canvas glyphs get more of the body (Apple's smallest template draws its
/// artwork larger).
pub const SMALL_FILL: f32 = 0.72;
/// How far past its ideal size a glyph may be drawn to keep native pixels (whole-pixel
/// scale): 12 % (the margin then still exceeds Apple's minimum).
pub const SNAP_SLACK: f32 = 1.12;
/// Sources at most this large may be enlarged, only by powers of two, each doubling by Scale2x:
/// at most 2x (v1's rule), or up to [`PIXEL_ART_UP_MAX`] for [`flat_art`].
pub const PIXEL_ART_MAX: u32 = 48;
/// The most flat art is enlarged (a 32 px palette icon fills a 256 px canvas's glyph box at 4x).
pub const PIXEL_ART_UP_MAX: f32 = 8.0;
/// Canvases up to this size (the Dock's 16 and 32 px entries) keep whole-pixel doubling only
/// (crisp before large); larger ones enlarge small art to at least [`MIN_FILL`].
pub const CRISP_MAX: u32 = 32;
/// The least a glyph's long side covers of the body on canvases above [`CRISP_MAX`]: art too
/// small for that by doubling is enlarged smoothly ([`lanczos3`], or Scale2x then shrunk for
/// flat art) instead of sitting as a small island on the tile.
pub const MIN_FILL: f32 = 0.56;
/// The superellipse exponent of the tile outline (|x|^n + |y|^n = 1), fitted to macOS 26's
/// own app icons (Finder and Notes: 824 px body at 100 px, best n = 4.4, IoU 0.995 of the
/// alpha mask; dock-names.md "Shape").
pub const SQUIRCLE_N: f32 = 4.4;

/// A rectangle in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// The bounding box of the pixels with alpha above `min_alpha`, or None if there are none.
pub fn trim(img: &Image, min_alpha: u8) -> Option<Rect> {
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for y in 0..img.h {
        for x in 0..img.w {
            if img.alpha(x, y) > min_alpha {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    (x0 != u32::MAX).then(|| Rect {
        x: x0,
        y: y0,
        w: x1 - x0 + 1,
        h: y1 - y0 + 1,
    })
}

/// Alpha above which a pixel is glyph (the trimmed box).
const TRIM_ALPHA: u8 = 8;
/// Alpha from which a pixel is the glyph's opaque core (what is centred; a soft drop shadow
/// is not).
const CORE_ALPHA: u8 = 159;

/// Apple's macOS icon grid for a `px` canvas: (inset, body side) in pixels. From Apple's macOS
/// production templates: 1024 -> 100 / 824, 512 -> 50, 256 -> 25, 128 -> 12, 64 -> 6, 32 -> 2,
/// 16 -> 1; other sizes scale the 1024 grid.
pub fn grid(px: u32) -> (f32, f32) {
    let inset = match px {
        16 => 1.0,
        32 => 2.0,
        64 => 6.0,
        128 => 12.0,
        256 => 25.0,
        512 => 50.0,
        1024 => 100.0,
        _ => px as f32 * 100.0 / 1024.0,
    };
    (inset, px as f32 - 2.0 * inset)
}

/// Where a glyph goes on a canvas: drawn `w` x `h` at (`x`, `y`) (top-left, may be fractional
/// only through rounding), `scale` = drawn / trimmed size, by whole pixels when `nearest`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Fit {
    pub scale: f32,
    pub w: u32,
    pub h: u32,
    pub x: i32,
    pub y: i32,
    pub nearest: bool,
}

/// The fit of a glyph: `trim` is its trimmed box, `core` its opaque core (both in the source
/// image), `native` the source image's larger side, `px` the canvas. See the module docs for
/// the rules; the unit tests pin them.
pub fn fit(trim: Rect, core: Rect, native: u32, px: u32) -> Fit {
    fit_optical(trim, core, native, px, 1.0, false)
}

/// Most distinct colours a source may have to count as flat art.
pub const FLAT_ART_COLOURS: usize = 32;

/// Whether `img` is flat art: every pixel fully opaque or fully transparent and at most
/// [`FLAT_ART_COLOURS`] colours (palette icons, pixel art). Only flat art is enlarged past 2x:
/// Scale2x keeps its edges sharp, while anti-aliased art would just turn blocky.
pub fn flat_art(img: &Image) -> bool {
    let mut seen: Vec<[u8; 3]> = Vec::new();
    for p in img.rgba.as_chunks::<4>().0 {
        match p[3] {
            0 => {}
            255 => {
                let c = [p[0], p[1], p[2]];
                if !seen.contains(&c) {
                    if seen.len() == FLAT_ART_COLOURS {
                        return false;
                    }
                    seen.push(c);
                }
            }
            _ => return false,
        }
    }
    true
}

/// Optical size: a round or sparse glyph (its opaque pixels cover `coverage` of its box) looks
/// smaller than a square one of the same box, so it gets up to [`OPTICAL_MAX`] more
/// (sqrt(0.85 / coverage)): a disc (0.785) about 4 % more, 65 % of the body.
pub const OPTICAL_MAX: f32 = 1.06;

/// [`fit`] for a glyph whose opaque pixels cover `coverage` (0..1) of its trimmed box; `flat`:
/// it is [`flat_art`] (then enlarged up to [`PIXEL_ART_UP_MAX`], else at most 2x).
pub fn fit_optical(trim: Rect, core: Rect, native: u32, px: u32, coverage: f32, flat: bool) -> Fit {
    let (inset, body) = grid(px);
    let (tw, th) = (trim.w.max(1) as f32, trim.h.max(1) as f32);
    let long = tw.max(th);
    let short = tw.min(th);
    let square_fill = if px <= 16 { SMALL_FILL } else { SQUARE_FILL };
    let optical = (0.85 / coverage.max(0.05)).sqrt().clamp(1.0, OPTICAL_MAX);
    let ideal = optical
        * if long / short <= SQUARE_ASPECT {
            square_fill * body / long
        } else {
            (LONG_FILL * body / long).min(square_fill * body / short)
        };
    let max_up = match (native <= PIXEL_ART_MAX, flat) {
        (true, true) => PIXEL_ART_UP_MAX,
        (true, false) => 2.0,
        (false, _) => 1.0,
    };
    let (scale, nearest) = if ideal >= 1.0 {
        // Up (or exactly native): by a power of two only (each doubling is Scale2x, sharp
        // edges kept), at most max_up.
        let k = (ideal * SNAP_SLACK).floor().clamp(1.0, max_up);
        let k = 2f32.powi(k.log2().floor() as i32);
        if px > CRISP_MAX && k < ideal * MIN_FILL / SQUARE_FILL {
            (ideal, false)
        } else {
            (k, k > 1.0)
        }
    } else if ideal * SNAP_SLACK >= 1.0 {
        (1.0, false) // native pixels still fit within the slack
    } else {
        (ideal, false)
    };
    let w = ((tw * scale).round() as u32).max(1);
    let h = ((th * scale).round() as u32).max(1);
    // Across: the opaque core's centre. Down: the middle between the core's top and the
    // glyph's bottom, so a glyph's own drop shadow (soft pixels below its core) counts half:
    // the core sits slightly above the centre, by half its shadow.
    let ccx = (core.x as f32 + core.w as f32 / 2.0 - trim.x as f32) * (w as f32 / tw);
    let ccy =
        (core.y as f32 - trim.y as f32 + (trim.y + trim.h - core.y) as f32 / 2.0) * (h as f32 / th);
    let half = px as f32 / 2.0;
    let margin = body * 0.06;
    let place = |c: f32, size: u32| -> i32 {
        let lo = inset + margin;
        let hi = inset + body - margin - size as f32;
        let p = half - c;
        let p = if hi >= lo {
            p.clamp(lo, hi)
        } else {
            half - size as f32 / 2.0
        };
        p.round() as i32
    };
    Fit {
        scale,
        w,
        h,
        x: place(ccx, w),
        y: place(ccy, h),
        nearest,
    }
}

/// The share of `t`'s pixels that are the glyph's opaque core.
fn coverage(img: &Image, t: Rect) -> f32 {
    let mut n = 0u64;
    for y in t.y..t.y + t.h {
        for x in t.x..t.x + t.w {
            if img.alpha(x, y) > CORE_ALPHA {
                n += 1;
            }
        }
    }
    n as f32 / (t.w as u64 * t.h as u64).max(1) as f32
}

/// How a candidate fit scores (lower is better): its distance from the ideal optical size,
/// plus a cost for pixels that are not the artist's own (smooth scaling, whole-pixel doubling).
fn score(f: &Fit, trim: Rect, px: u32, optical: f32) -> f32 {
    let (_, body) = grid(px);
    let fill = if px <= 16 { SMALL_FILL } else { SQUARE_FILL };
    let (tw, th) = (trim.w.max(1) as f32, trim.h.max(1) as f32);
    let ideal = if tw.max(th) / tw.min(th) <= SQUARE_ASPECT {
        fill * body
    } else {
        // the same ideal long side fit() aims at
        (LONG_FILL * body).min(fill * body * tw.max(th) / tw.min(th))
    };
    let ideal = ideal * optical;
    let got = f.w.max(f.h) as f32;
    let err = (got / ideal - 1.0).abs();
    // doubled pixels cost the most; smooth shrinking costs more the more detail it averages
    // away (a 256 px image shrunk to 20 px loses to the artist's own 16 px one)
    let cost = if f.nearest {
        0.25
    } else if f.scale > 1.0 {
        // smooth enlarging invents pixels: a larger source shrunk wins, and more so the
        // further it goes
        0.2 + 0.1 * f.scale.log2()
    } else if f.scale < 1.0 {
        let tiny = if got <= 24.0 { 2.0 } else { 1.0 };
        0.08 * (1.0 / f.scale).log2() * tiny
    } else {
        0.0
    };
    err + cost
}

/// The source image to draw on a `px` canvas and its fit: the one closest to the ideal size
/// with the fewest non-native pixels (a larger image on a tie). None if no image has pixels.
pub fn choose(sources: &[Image], px: u32) -> Option<(usize, Rect, Fit)> {
    let mut best: Option<(f32, u32, usize, Rect, Fit)> = None;
    for (i, s) in sources.iter().enumerate() {
        if s.w == 0 || s.h == 0 || s.w > MAX_SIDE || s.h > MAX_SIDE {
            continue;
        }
        let Some(t) = trim(s, TRIM_ALPHA) else {
            continue;
        };
        let core = trim(s, CORE_ALPHA).unwrap_or(t);
        let cov = coverage(s, t);
        let f = fit_optical(t, core, s.w.max(s.h), px, cov, flat_art(s));
        let sc = score(
            &f,
            t,
            px,
            (0.85 / cov.max(0.05)).sqrt().clamp(1.0, OPTICAL_MAX),
        );
        let side = s.w.max(s.h);
        let better = match &best {
            None => true,
            Some((b, bs, ..)) => sc < *b - 1e-4 || ((sc - *b).abs() <= 1e-4 && side > *bs),
        };
        if better {
            best = Some((sc, side, i, t, f));
        }
    }
    best.map(|(_, _, i, t, f)| (i, t, f))
}

/// The tile's look.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Tile {
    /// vmmate's g1 graphite (the brand icon's gradient, #3A3A3D to #111113).
    Graphite,
    /// A light tile tinted with a colour (the glyph's dominant colour).
    Light([u8; 3]),
    /// Light, tinted with the glyph's dominant colour; graphite for a glyph that is itself
    /// mostly light (white on a light tile would vanish).
    Auto,
}

/// Premultiplied RGBA in f32, 0..1.
struct Canvas {
    px: u32,
    c: Vec<[f32; 4]>,
}

impl Canvas {
    /// As straight-alpha RGBA.
    fn into_image(self) -> Image {
        let mut out = Image::new(self.px, self.px);
        for (o, p) in out.rgba.as_chunks_mut::<4>().0.iter_mut().zip(&self.c) {
            let a = p[3].clamp(0.0, 1.0);
            if a > 0.0 {
                for k in 0..3 {
                    o[k] = ((p[k] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
                }
            }
            o[3] = (a * 255.0).round() as u8;
        }
        out
    }

    fn over(&mut self, x: u32, y: u32, s: [f32; 4]) {
        let d = &mut self.c[(y * self.px + x) as usize];
        let k = 1.0 - s[3];
        for i in 0..4 {
            d[i] = s[i] + d[i] * k;
        }
    }
}

fn srgb(c: [u8; 3]) -> [f32; 3] {
    [
        c[0] as f32 / 255.0,
        c[1] as f32 / 255.0,
        c[2] as f32 / 255.0,
    ]
}

fn mix(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// The coverage (0..1) of the tile's superellipse at every pixel of a `px` canvas, sampled 4x4
/// near the edge.
fn body_mask(px: u32, grow: f32) -> Vec<f32> {
    let (inset, body) = grid(px);
    let a = body / 2.0 + grow;
    let c = px as f32 / 2.0;
    let n = SQUIRCLE_N;
    let r = |x: f32, y: f32| ((x - c).abs() / a).powf(n) + ((y - c).abs() / a).powf(n);
    let _ = inset;
    let mut m = vec![0f32; (px * px) as usize];
    for y in 0..px {
        for x in 0..px {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let v = r(fx, fy).powf(1.0 / n);
            // band of about 1.5 px around the outline gets supersampled
            let d = (v - 1.0) * a;
            m[(y * px + x) as usize] = if d < -1.5 {
                1.0
            } else if d > 1.5 {
                0.0
            } else {
                let mut hit = 0u32;
                for sy in 0..4 {
                    for sx in 0..4 {
                        let (ux, uy) = (
                            x as f32 + (sx as f32 + 0.5) / 4.0,
                            y as f32 + (sy as f32 + 0.5) / 4.0,
                        );
                        if r(ux, uy) <= 1.0 {
                            hit += 1;
                        }
                    }
                }
                hit as f32 / 16.0
            };
        }
    }
    m
}

/// A separable box blur repeated 3 times (close to a Gaussian of the given sigma).
fn blur(m: &[f32], px: u32, sigma: f32) -> Vec<f32> {
    if sigma < 0.3 {
        return m.to_vec();
    }
    // box radius for 3 passes: sigma^2 = 3 * ((2r+1)^2 - 1) / 12
    let r = (((4.0 * sigma * sigma + 1.0).sqrt() - 1.0) / 2.0)
        .round()
        .max(1.0) as i32;
    let n = px as i32;
    let mut a = m.to_vec();
    let mut b = vec![0f32; a.len()];
    let norm = 1.0 / (2 * r + 1) as f32;
    for _ in 0..3 {
        for horizontal in [true, false] {
            for line in 0..n {
                let at = |i: i32| -> usize {
                    if horizontal {
                        (line * n + i) as usize
                    } else {
                        (i * n + line) as usize
                    }
                };
                let get = |v: &Vec<f32>, i: i32| if (0..n).contains(&i) { v[at(i)] } else { 0.0 };
                let mut acc: f32 = (-r..=r).map(|i| get(&a, i)).sum();
                for i in 0..n {
                    b[at(i)] = acc * norm;
                    acc += get(&a, i + r + 1) - get(&a, i - r);
                }
            }
            std::mem::swap(&mut a, &mut b);
        }
    }
    a
}

/// The glyph's dominant colour: the most weighted hue among its opaque, saturated pixels
/// (weight = saturation x value), averaged within that hue. None for a grey glyph.
pub fn dominant_colour(img: &Image) -> Option<[u8; 3]> {
    let mut bins = [[0f64; 4]; 36];
    let mut total = 0f64;
    for p in img.rgba.as_chunks::<4>().0.iter() {
        if p[3] < 200 {
            continue;
        }
        let [r, g, b] = srgb([p[0], p[1], p[2]]);
        let mx = r.max(g).max(b);
        let mn = r.min(g).min(b);
        let sat = if mx > 0.0 { (mx - mn) / mx } else { 0.0 };
        if sat < 0.25 || mx < 0.2 {
            total += 0.02;
            continue;
        }
        let d = mx - mn;
        let h = if mx == r {
            ((g - b) / d).rem_euclid(6.0)
        } else if mx == g {
            (b - r) / d + 2.0
        } else {
            (r - g) / d + 4.0
        } * 60.0;
        let w = (sat * mx) as f64;
        let bin = &mut bins[((h / 10.0) as usize).min(35)];
        bin[0] += w * r as f64;
        bin[1] += w * g as f64;
        bin[2] += w * b as f64;
        bin[3] += w;
        total += w;
    }
    let best = bins.iter().max_by(|a, b| a[3].total_cmp(&b[3]))?;
    (best[3] > 0.0 && best[3] > total * 0.12).then(|| {
        [
            (best[0] / best[3] * 255.0).round() as u8,
            (best[1] / best[3] * 255.0).round() as u8,
            (best[2] / best[3] * 255.0).round() as u8,
        ]
    })
}

/// Relative luminance (WCAG) of an sRGB colour.
fn rel_luma(c: [f32; 3]) -> f32 {
    let l = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * l(c[0]) + 0.7152 * l(c[1]) + 0.0722 * l(c[2])
}

/// The mean relative luminance of a glyph's outline: its opaque pixels next to a transparent
/// one (what has to stand out against the tile).
fn edge_luma(img: &Image) -> Option<f32> {
    let (w, h) = (img.w as i64, img.h as i64);
    let a = |x: i64, y: i64| {
        if x < 0 || y < 0 || x >= w || y >= h {
            0
        } else {
            img.alpha(x as u32, y as u32)
        }
    };
    let (mut s, mut n) = (0f64, 0f64);
    for y in 0..h {
        for x in 0..w {
            if a(x, y) < 128 {
                continue;
            }
            if a(x - 1, y) < 128 || a(x + 1, y) < 128 || a(x, y - 1) < 128 || a(x, y + 1) < 128 {
                let o = ((y * w + x) * 4) as usize;
                s += rel_luma(srgb([img.rgba[o], img.rgba[o + 1], img.rgba[o + 2]])) as f64;
                n += 1.0;
            }
        }
    }
    (n > 0.0).then(|| (s / n) as f32)
}

/// The tile style [`Tile::Auto`] picks for these sources (from their largest image): a light
/// tile tinted with the glyph's dominant colour, unless the glyph's outline would not stand out
/// on it (contrast ratio below [`LIGHT_TILE_MIN_CONTRAST`]: a white or pale glyph), then
/// graphite.
pub fn auto_tile(sources: &[Image]) -> Tile {
    let Some(big) = sources.iter().max_by_key(|s| s.w as u64 * s.h as u64) else {
        return Tile::Graphite;
    };
    let tint = dominant_colour(big).unwrap_or([128, 128, 132]);
    let (top, bottom) = gradient(Tile::Light(tint));
    let tile = rel_luma(mix(top, bottom, 0.5));
    let edge = edge_luma(big).unwrap_or(0.0);
    if (tile + 0.05) / (edge + 0.05) < LIGHT_TILE_MIN_CONTRAST {
        return Tile::Graphite;
    }
    Tile::Light(tint)
}

/// The contrast ratio a glyph's outline needs against the light tile (else graphite).
pub const LIGHT_TILE_MIN_CONTRAST: f32 = 1.6;

/// The body's top and bottom colours.
fn gradient(t: Tile) -> ([f32; 3], [f32; 3]) {
    match t {
        Tile::Graphite | Tile::Auto => (srgb([0x3a, 0x3a, 0x3d]), srgb([0x11, 0x11, 0x13])),
        Tile::Light(c) => {
            let c = srgb(c);
            (
                mix([1.0, 1.0, 1.0], c, 0.08),
                mix([0.93, 0.93, 0.945], c, 0.22),
            )
        }
    }
}

/// Draw `src` (its `trim` box) at `f` onto the canvas, clipped by `clip`.
fn draw_glyph(cv: &mut Canvas, src: &Image, trim: Rect, f: Fit, clip: &[f32]) {
    let px = cv.px;
    // Source spans of each destination column / row: (first source index, weights).
    let spans = |dst: u32, from: u32, len: u32| -> Vec<(u32, Vec<f32>)> {
        let k = len as f32 / dst as f32; // source pixels per destination pixel
        (0..dst)
            .map(|d| {
                if f.nearest || (k - 1.0).abs() < 1e-6 {
                    let s = from + ((d as f32 + 0.5) * k) as u32;
                    (s.min(from + len - 1), vec![1.0])
                } else {
                    let a = d as f32 * k;
                    let b = a + k;
                    let first = a.floor() as u32;
                    let last = (b.ceil() as u32).min(len);
                    let ws: Vec<f32> = (first..last)
                        .map(|i| ((i + 1) as f32).min(b) - (i as f32).max(a))
                        .map(|w| w / k)
                        .collect();
                    (from + first, ws)
                }
            })
            .collect()
    };
    let xs = spans(f.w, trim.x, trim.w);
    let ys = spans(f.h, trim.y, trim.h);
    for (dy, (sy0, wy)) in ys.iter().enumerate() {
        let cy = f.y + dy as i32;
        if cy < 0 || cy >= px as i32 {
            continue;
        }
        for (dx, (sx0, wx)) in xs.iter().enumerate() {
            let cx = f.x + dx as i32;
            if cx < 0 || cx >= px as i32 {
                continue;
            }
            let mut acc = [0f32; 4];
            for (j, wyj) in wy.iter().enumerate() {
                for (i, wxi) in wx.iter().enumerate() {
                    let o = (((sy0 + j as u32) * src.w + sx0 + i as u32) * 4) as usize;
                    let p = &src.rgba[o..o + 4];
                    let a = p[3] as f32 / 255.0;
                    let w = wxi * wyj;
                    acc[0] += w * a * p[0] as f32 / 255.0;
                    acc[1] += w * a * p[1] as f32 / 255.0;
                    acc[2] += w * a * p[2] as f32 / 255.0;
                    acc[3] += w * a;
                }
            }
            let m = clip[(cy as u32 * px + cx as u32) as usize];
            if m > 0.0 && acc[3] > 0.0 {
                cv.over(cx as u32, cy as u32, acc.map(|v| v * m));
            }
        }
    }
}

/// `img` resized to `w` x `h` by Lanczos-3 (separable, on premultiplied colour), then
/// sharpened by an unsharp mask (amount 0.35) whose radius follows the enlargement `scale`
/// (Lanczos alone leaves an enlarged anti-aliased edge soft).
pub fn lanczos3(img: &Image, w: u32, h: u32, scale: f32) -> Image {
    let sinc = |x: f32| {
        if x.abs() < 1e-6 {
            1.0
        } else {
            let p = std::f32::consts::PI * x;
            p.sin() / p
        }
    };
    let kern = |x: f32| {
        if x.abs() < 3.0 {
            sinc(x) * sinc(x / 3.0)
        } else {
            0.0
        }
    };
    resample(img, w, h, 3.0, &kern, 0.35, scale)
}

/// `img` resized to `w` x `h` by the separable filter `kern` of half-width `support` (source
/// pixels; widened when shrinking), on premultiplied colour, then sharpened by an unsharp mask of
/// `usm` (none at 0) whose radius follows the enlargement `scale`.
fn resample(
    img: &Image,
    w: u32,
    h: u32,
    support: f32,
    kern: &dyn Fn(f32) -> f32,
    usm: f32,
    scale: f32,
) -> Image {
    let (w, h) = (w.max(1), h.max(1));
    // (first source index, normalised weights) of each destination index
    let taps = |dst: u32, src: u32| -> Vec<(i64, Vec<f32>)> {
        let k = src as f32 / dst as f32;
        let fs = k.max(1.0);
        (0..dst)
            .map(|d| {
                let c = (d as f32 + 0.5) * k - 0.5;
                let first = (c - support * fs).ceil() as i64;
                let last = (c + support * fs).floor() as i64;
                let mut ws: Vec<f32> = (first..=last).map(|i| kern((i as f32 - c) / fs)).collect();
                let s: f32 = ws.iter().sum();
                if s.abs() > 1e-6 {
                    ws.iter_mut().for_each(|v| *v /= s);
                }
                (first, ws)
            })
            .collect()
    };
    let (sw, sh) = (img.w.max(1), img.h.max(1));
    let pm: Vec<[f32; 4]> = img
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|p| {
            let a = p[3] as f32 / 255.0;
            [
                p[0] as f32 / 255.0 * a,
                p[1] as f32 / 255.0 * a,
                p[2] as f32 / 255.0 * a,
                a,
            ]
        })
        .collect();
    let at = |v: &[[f32; 4]], stride: u32, n: u32, line: u32, i: i64| -> [f32; 4] {
        let i = i.clamp(0, n as i64 - 1) as u32;
        v[(line * stride + i) as usize]
    };
    let xs = taps(w, sw);
    let mut tmp = vec![[0f32; 4]; (w * sh) as usize];
    for y in 0..sh {
        for (x, (first, ws)) in xs.iter().enumerate() {
            let mut acc = [0f32; 4];
            for (j, wt) in ws.iter().enumerate() {
                let p = at(&pm, sw, sw, y, first + j as i64);
                (0..4).for_each(|c| acc[c] += wt * p[c]);
            }
            tmp[(y * w) as usize + x] = acc;
        }
    }
    let ys = taps(h, sh);
    let mut out = vec![[0f32; 4]; (w * h) as usize];
    for x in 0..w {
        for (y, (first, ws)) in ys.iter().enumerate() {
            let mut acc = [0f32; 4];
            for (j, wt) in ws.iter().enumerate() {
                let i = (first + j as i64).clamp(0, sh as i64 - 1) as u32;
                let p = tmp[(i * w + x) as usize];
                (0..4).for_each(|c| acc[c] += wt * p[c]);
            }
            out[y * w as usize + x as usize] = acc;
        }
    }
    // unsharp mask: p + 0.35 (p - box blur of radius ~scale / 2)
    let r = (scale / 2.0).round().clamp(1.0, 3.0) as i64;
    let blur1 = |v: &[[f32; 4]], horiz: bool| -> Vec<[f32; 4]> {
        let mut o = vec![[0f32; 4]; v.len()];
        for y in 0..h as i64 {
            for x in 0..w as i64 {
                let mut acc = [0f32; 4];
                for d in -r..=r {
                    let (sx, sy) = if horiz {
                        ((x + d).clamp(0, w as i64 - 1), y)
                    } else {
                        (x, (y + d).clamp(0, h as i64 - 1))
                    };
                    let p = v[(sy * w as i64 + sx) as usize];
                    (0..4).for_each(|c| acc[c] += p[c]);
                }
                o[(y * w as i64 + x) as usize] = acc.map(|s| s / (2 * r + 1) as f32);
            }
        }
        o
    };
    let blurred = if usm > 0.0 {
        blur1(&blur1(&out, true), false)
    } else {
        out.clone()
    };
    let mut img = Image::new(w, h);
    for ((o, p), b) in img
        .rgba
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(&out)
        .zip(&blurred)
    {
        let s: [f32; 4] = std::array::from_fn(|c| p[c] + usm * (p[c] - b[c]));
        let a = s[3].clamp(0.0, 1.0);
        if a > 0.0 {
            for c in 0..3 {
                o[c] = ((s[c].clamp(0.0, a) / a) * 255.0).round() as u8;
            }
        }
        o[3] = (a * 255.0).round() as u8;
    }
    img
}

/// `r` of `img` as an image of its own.
fn crop(img: &Image, r: Rect) -> Image {
    let mut out = Image::new(r.w.max(1), r.h.max(1));
    for y in 0..r.h {
        let s = (((r.y + y) * img.w + r.x) * 4) as usize;
        let d = (y * r.w * 4) as usize;
        out.rgba[d..d + (r.w * 4) as usize].copy_from_slice(&img.rgba[s..s + (r.w * 4) as usize]);
    }
    out
}

/// `img` at twice its size by Scale2x (EPX, A. Mazzoleni): each pixel becomes four, a corner
/// taking a neighbour's colour where two neighbours agree, so diagonal edges stay sharp
/// instead of turning into stairs or blur.
pub fn scale2x(img: &Image) -> Image {
    let (w, h) = (img.w as i64, img.h as i64);
    let px = |x: i64, y: i64| -> [u8; 4] {
        let (x, y) = (x.clamp(0, w - 1), y.clamp(0, h - 1));
        let o = ((y * w + x) * 4) as usize;
        img.rgba[o..o + 4].try_into().unwrap_or([0; 4])
    };
    let mut out = Image::new(img.w * 2, img.h * 2);
    let ow = (w * 2) as usize;
    for y in 0..h {
        for x in 0..w {
            let (b, d, e, f, hh) = (
                px(x, y - 1),
                px(x - 1, y),
                px(x, y),
                px(x + 1, y),
                px(x, y + 1),
            );
            let quad = if b != hh && d != f {
                [
                    if d == b { d } else { e },
                    if b == f { f } else { e },
                    if d == hh { d } else { e },
                    if hh == f { f } else { e },
                ]
            } else {
                [e; 4]
            };
            for (k, c) in quad.iter().enumerate() {
                let (dx, dy) = ((x * 2) as usize + (k & 1), (y * 2) as usize + (k >> 1));
                let o = (dy * ow + dx) * 4;
                out.rgba[o..o + 4].copy_from_slice(c);
            }
        }
    }
    out
}

/// Smallest side of an image that may count as a full tile.
pub const FULL_TILE_MIN: u32 = 128;
/// Smallest side of the opaque art in it (a square with a margin of its own counts too: the
/// app's tile drawn smaller than its canvas, 3DMark's).
pub const FULL_TILE_MIN_ART: u32 = 96;
/// Share of its box an image's opaque core must cover to count as a full tile (a rounded square
/// covers about 0.93-0.97, a disc 0.785).
pub const FULL_TILE_COVERAGE: f32 = 0.88;

/// Whether the program's icon is already a whole tile (an opaque square or rounded square that
/// is the whole artwork, the modern store style): it then fills the tile's body at Apple's inset,
/// clipped to the squircle, instead of standing as a glyph on a tile of ours (a tile on a tile).
/// Decided on the largest image, at least [`FULL_TILE_MIN`] px.
pub fn full_tile(sources: &[Image]) -> bool {
    let Some(big) = sources.iter().max_by_key(|s| s.w as u64 * s.h as u64) else {
        return false;
    };
    if big.w.min(big.h) < FULL_TILE_MIN {
        return false;
    }
    let Some(t) = trim(big, TRIM_ALPHA) else {
        return false;
    };
    let (long, short) = (t.w.max(t.h) as f32, t.w.min(t.h) as f32);
    long / short <= 1.08
        && long >= FULL_TILE_MIN_ART as f32
        && coverage(big, t) >= FULL_TILE_COVERAGE
}

/// [`choose`] for a full tile: the largest image, shrunk to the body by area average, or at its
/// own size when the body is larger (never enlarged).
fn choose_full(sources: &[Image], px: u32) -> Option<(usize, Rect, Fit)> {
    let (inset, body) = grid(px);
    let usable = |s: &Image| s.w > 0 && s.h > 0 && s.w <= MAX_SIDE && s.h <= MAX_SIDE;
    let mut largest: Option<(usize, Rect, u32)> = None;
    for (i, s) in sources.iter().enumerate() {
        if !usable(s) {
            continue;
        }
        let Some(t) = trim(s, TRIM_ALPHA) else {
            continue;
        };
        let side = t.w.max(t.h);
        if largest.is_none_or(|(_, _, l)| side > l) {
            largest = Some((i, t, side));
        }
    }
    let (i, t, _) = largest?;
    let side = body.round().max(1.0) as u32;
    let long = t.w.max(t.h) as f32;
    // only ever shrunk (area average): a canvas whose body is larger than the art shows it at
    // its own size, centred
    let scale = (body / long).min(1.0);
    let w = ((t.w as f32 * scale).round() as u32).max(1);
    let h = ((t.h as f32 * scale).round() as u32).max(1);
    let off = |n: u32| (inset + (side as f32 - n as f32) / 2.0).round() as i32;
    Some((
        i,
        t,
        Fit {
            scale,
            w,
            h,
            x: off(w),
            y: off(h),
            nearest: false,
        },
    ))
}

/// The tile for the Dock's dark appearance: vmmate's graphite, unless the glyph's outline is
/// itself too dark to stand out on it (then the light tile of [`auto_tile`], as Apple's own
/// dark icons keep a light document). A full tile keeps its own art either way.
pub fn auto_dark_tile(sources: &[Image]) -> Tile {
    let Some(big) = sources.iter().max_by_key(|s| s.w as u64 * s.h as u64) else {
        return Tile::Graphite;
    };
    let (top, bottom) = gradient(Tile::Graphite);
    let tile = rel_luma(mix(top, bottom, 0.5));
    let edge = edge_luma(big).unwrap_or(1.0);
    if (edge + 0.05) / (tile + 0.05) < LIGHT_TILE_MIN_CONTRAST {
        return auto_tile(sources);
    }
    Tile::Graphite
}

/// The program's icon as a `px` x `px` app icon (straight alpha RGBA): Apple's grid tile in the
/// given style with the best of `sources` on it (see the module docs). None when no source has
/// any pixels or `px` is outside 16..=1024.
pub fn render_tile(sources: &[Image], px: u32, tile: Tile) -> Option<Image> {
    if !(16..=1024).contains(&px) {
        return None;
    }
    let (i, t, f) = if full_tile(sources) {
        choose_full(sources, px)?
    } else {
        choose(sources, px)?
    };
    // pixel art enlarged: Scale2x per doubling, then drawn 1:1
    let up;
    let (src, t, f) = if f.nearest && f.scale >= 2.0 {
        let mut img = crop(&sources[i], t);
        let mut k = 1.0;
        while k < f.scale {
            img = scale2x(&img);
            k *= 2.0;
        }
        up = img;
        let r = Rect {
            x: 0,
            y: 0,
            w: up.w,
            h: up.h,
        };
        let f1 = Fit {
            scale: 1.0,
            w: up.w,
            h: up.h,
            nearest: false,
            ..f
        };
        (&up, r, f1)
    } else if f.scale > 1.0 {
        // enlarged to the minimum fill: flat art by Scale2x past the size, then shrunk (area
        // average, edges stay sharp); anti-aliased art by Lanczos-3 and a light unsharp mask
        let c = crop(&sources[i], t);
        up = if flat_art(&sources[i]) {
            let mut img = c;
            while img.w < f.w || img.h < f.h {
                img = scale2x(&img);
            }
            img
        } else {
            lanczos3(&c, f.w, f.h, f.scale)
        };
        let r = Rect {
            x: 0,
            y: 0,
            w: up.w,
            h: up.h,
        };
        let f1 = Fit {
            scale: f.w as f32 / up.w as f32,
            ..f
        };
        (&up, r, f1)
    } else {
        (&sources[i], t, f)
    };
    let tile = if tile == Tile::Auto {
        auto_tile(sources)
    } else {
        tile
    };
    let n = (px * px) as usize;
    let mut cv = Canvas {
        px,
        c: vec![[0.0; 4]; n],
    };
    let mask = body_mask(px, 0.0);
    let (top, bottom) = gradient(tile);
    draw_tile(&mut cv, &mask, top, bottom, matches!(tile, Tile::Light(_)));
    draw_glyph(&mut cv, src, t, f, &mask);
    Some(cv.into_image())
}

/// The tile on a canvas: its drop shadow and its body (`mask`, [`body_mask`]) as a vertical
/// gradient from `top` to `bottom` with a faint rim (dark on a `light` tile, else light).
fn draw_tile(cv: &mut Canvas, mask: &[f32], top: [f32; 3], bottom: [f32; 3], light_tile: bool) {
    let px = cv.px;
    let unit = px as f32 / 1024.0;
    // drop shadow: black 30 %, 10/1024 down, 10/1024 blur
    let sh = blur(mask, px, 10.0 * unit * 0.6);
    let dy = (10.0 * unit).round() as u32;
    for y in 0..px {
        for x in 0..px {
            let a = if y >= dy {
                sh[((y - dy) * px + x) as usize] * 0.30
            } else {
                0.0
            };
            if a > 0.0 {
                cv.over(x, y, [0.0, 0.0, 0.0, a]);
            }
        }
    }
    // body: vertical gradient over the tile
    let (inset, body) = grid(px);
    let rim = (2.0 * unit).max(0.75);
    let inner = body_mask(px, -rim);
    for y in 0..px {
        let v = ((y as f32 + 0.5 - inset) / body).clamp(0.0, 1.0);
        let c = mix(top, bottom, v);
        for x in 0..px {
            let o = (y * px + x) as usize;
            let a = mask[o];
            if a <= 0.0 {
                continue;
            }
            // a faint light rim along the top half's edge (the system icons' glass edge), a
            // faint dark one on light tiles so they keep an edge on a light Dock
            let edge = (a - inner[o]).max(0.0);
            let (rc, ra) = if light_tile {
                ([0.0, 0.0, 0.0], 0.10 * edge)
            } else {
                ([1.0, 1.0, 1.0], 0.22 * edge * (1.0 - v).powf(1.5))
            };
            let col = mix(c, rc, ra);
            cv.over(x, y, [col[0] * a, col[1] * a, col[2] * a, a]);
        }
    }
}

/// The `.icns` entries: (type, pixel side). Every point size 16-512 at 1x and 2x (1024).
pub const ICNS_SIZES: [(&[u8; 4], u32); 10] = [
    (b"icp4", 16),
    (b"ic11", 32),
    (b"icp5", 32),
    (b"ic12", 64),
    (b"ic07", 128),
    (b"ic13", 256),
    (b"ic08", 256),
    (b"ic14", 512),
    (b"ic09", 512),
    (b"ic10", 1024),
];

/// The program's app icon as an `.icns` (PNG entries, every size of [`ICNS_SIZES`] rendered at
/// its own size). None when no source has pixels.
pub fn icns(sources: &[Image], tile: Tile) -> Option<Vec<u8>> {
    let tile = if tile == Tile::Auto {
        auto_tile(sources)
    } else {
        tile
    };
    icns_with(|px| render_tile(sources, px, tile))
}

/// An `.icns` of every size of [`ICNS_SIZES`], each rendered once by `render`.
fn icns_with(render: impl Fn(u32) -> Option<Image>) -> Option<Vec<u8>> {
    let mut pngs: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut out = Vec::new();
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&[0; 4]);
    for (kind, px) in ICNS_SIZES {
        let png = match pngs.iter().find(|(p, _)| *p == px) {
            Some((_, b)) => b.clone(),
            None => {
                let b = png(&render(px)?)?;
                pngs.push((px, b.clone()));
                b
            }
        };
        out.extend_from_slice(kind);
        out.extend_from_slice(&((png.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(&png);
    }
    let len = (out.len() as u32).to_be_bytes();
    out[4..8].copy_from_slice(&len);
    Some(out)
}

#[link(name = "z")]
unsafe extern "C" {
    fn compress2(
        dest: *mut u8,
        dest_len: *mut c_ulong,
        source: *const u8,
        source_len: c_ulong,
        level: c_int,
    ) -> c_int;
    fn compressBound(source_len: c_ulong) -> c_ulong;
}

fn crc32(chunks: &[&[u8]]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for d in chunks {
        for &b in *d {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
        }
    }
    !c
}

/// An 8-bit RGBA PNG of `img` (per-row adaptive filter, zlib level 9). None if zlib fails.
pub fn png(img: &Image) -> Option<Vec<u8>> {
    png_rgba(img.w, img.h, &img.rgba)
}

/// [`png`] of `w` x `h` straight-alpha RGBA pixels of any size (a contact sheet); None when
/// `rgba` is not w x h x 4 bytes, a side is zero, or zlib fails.
pub fn png_rgba(w: u32, h: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || rgba.len() as u64 != w as u64 * h as u64 * 4 {
        return None;
    }
    let stride = w as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * h as usize);
    let mut prev = vec![0u8; stride];
    let mut cand = vec![0u8; stride];
    let mut best = vec![0u8; stride];
    for row in rgba.chunks_exact(stride) {
        let mut best_kind = 0u8;
        let mut best_cost = u64::MAX;
        for kind in 0u8..5 {
            for i in 0..stride {
                let a = if i >= 4 { row[i - 4] } else { 0 };
                let b = prev[i];
                let c = if i >= 4 { prev[i - 4] } else { 0 };
                let pred = match kind {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => ((a as u16 + b as u16) / 2) as u8,
                    _ => {
                        let p = a as i16 + b as i16 - c as i16;
                        let (pa, pb, pc) = (
                            (p - a as i16).abs(),
                            (p - b as i16).abs(),
                            (p - c as i16).abs(),
                        );
                        if pa <= pb && pa <= pc {
                            a
                        } else if pb <= pc {
                            b
                        } else {
                            c
                        }
                    }
                };
                cand[i] = row[i].wrapping_sub(pred);
            }
            let cost: u64 = cand.iter().map(|&v| (v as i8).unsigned_abs() as u64).sum();
            if cost < best_cost {
                best_cost = cost;
                best_kind = kind;
                best.copy_from_slice(&cand);
            }
        }
        raw.push(best_kind);
        raw.extend_from_slice(&best);
        prev.copy_from_slice(row);
    }
    // SAFETY: compressBound only computes a size.
    let mut n = unsafe { compressBound(raw.len() as c_ulong) };
    let mut z = vec![0u8; n as usize];
    // SAFETY: `z` has `n` writable bytes, `raw` is `raw.len()` readable bytes; zlib writes at
    // most `n` bytes and stores the length it wrote in `n`.
    let rc = unsafe {
        compress2(
            z.as_mut_ptr(),
            &mut n,
            raw.as_ptr(),
            raw.len() as c_ulong,
            9,
        )
    };
    if rc != 0 {
        return None;
    }
    z.truncate(n as usize);
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let chunk = |out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]| {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        out.extend_from_slice(&crc32(&[kind, data]).to_be_bytes());
    };
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(&mut out, b"IHDR", &ihdr);
    // sRGB, perceptual
    chunk(&mut out, b"sRGB", &[0]);
    chunk(&mut out, b"IDAT", &z);
    chunk(&mut out, b"IEND", &[]);
    Some(out)
}

#[cfg(test)]
mod tests;
