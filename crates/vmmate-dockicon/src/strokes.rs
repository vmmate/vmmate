//! A stroke font (capitals, digits and a little punctuation, drawn as round-capped polylines on
//! a 6-unit cap height) and the monogram a program without any icon gets: its initial in a
//! colour stable per name. The presenter draws the Dock's monogram letter with the system font
//! (any script) and takes [`monogram_letter`] and [`monogram_colour`] from here; the corpus sheet
//! (crates/vmmate-iconsheet) draws the letter and its labels with this font.

use crate::Image;

/// A glyph: its advance width (units) and its strokes (polylines; a one-point stroke is a dot).
type Glyph = (f32, Vec<Vec<(f32, f32)>>);

/// Points of an elliptic arc centred at (cx, cy) from angle `a0` to `a1` (degrees, 0 east, 90
/// south: y grows down).
fn arc(cx: f32, cy: f32, rx: f32, ry: f32, a0: f32, a1: f32) -> Vec<(f32, f32)> {
    let n = (((a1 - a0).abs() / 12.0).ceil() as usize).max(2);
    (0..=n)
        .map(|i| {
            let a = (a0 + (a1 - a0) * i as f32 / n as f32).to_radians();
            (cx + rx * a.cos(), cy + ry * a.sin())
        })
        .collect()
}

fn then(mut a: Vec<(f32, f32)>, b: &[(f32, f32)]) -> Vec<(f32, f32)> {
    a.extend_from_slice(b);
    a
}

/// The glyph of `c` (upper case), None outside the font.
fn glyph(c: char) -> Option<Glyph> {
    let l = |p: &[(f32, f32)]| p.to_vec();
    Some(match c {
        'A' => (
            4.2,
            vec![
                l(&[(0.0, 6.0), (2.1, 0.0), (4.2, 6.0)]),
                l(&[(0.75, 4.0), (3.45, 4.0)]),
            ],
        ),
        'B' => (
            4.0,
            vec![
                then(
                    l(&[(0.0, 3.0), (0.0, 0.0), (2.4, 0.0)]),
                    &arc(2.4, 1.5, 1.3, 1.5, -90.0, 90.0),
                ),
                then(
                    l(&[(0.0, 3.0), (2.6, 3.0)]),
                    &then(
                        arc(2.6, 4.5, 1.4, 1.5, -90.0, 90.0),
                        &[(0.0, 6.0), (0.0, 3.0)],
                    ),
                ),
            ],
        ),
        'C' => (4.2, vec![arc(2.3, 3.0, 2.3, 3.0, -45.0, -315.0)]),
        'D' => (
            4.2,
            vec![then(
                l(&[(1.4, 0.0), (0.0, 0.0), (0.0, 6.0), (1.4, 6.0)]),
                &arc(1.4, 3.0, 2.8, 3.0, 90.0, -90.0),
            )],
        ),
        'E' => (
            3.6,
            vec![
                l(&[(3.6, 0.0), (0.0, 0.0), (0.0, 6.0), (3.6, 6.0)]),
                l(&[(0.0, 3.0), (3.0, 3.0)]),
            ],
        ),
        'F' => (
            3.6,
            vec![
                l(&[(3.6, 0.0), (0.0, 0.0), (0.0, 6.0)]),
                l(&[(0.0, 3.0), (3.0, 3.0)]),
            ],
        ),
        'G' => (
            4.4,
            vec![then(
                arc(2.3, 3.0, 2.3, 3.0, -45.0, -360.0),
                &[(4.6, 3.2), (2.6, 3.2)],
            )],
        ),
        'H' => (
            4.0,
            vec![
                l(&[(0.0, 0.0), (0.0, 6.0)]),
                l(&[(4.0, 0.0), (4.0, 6.0)]),
                l(&[(0.0, 3.0), (4.0, 3.0)]),
            ],
        ),
        'I' => (0.0, vec![l(&[(0.0, 0.0), (0.0, 6.0)])]),
        'J' => (
            3.2,
            vec![then(l(&[(3.2, 0.0)]), &arc(1.6, 4.4, 1.6, 1.6, 0.0, 180.0))],
        ),
        'K' => (
            3.8,
            vec![
                l(&[(0.0, 0.0), (0.0, 6.0)]),
                l(&[(3.6, 0.0), (0.0, 3.8)]),
                l(&[(1.3, 2.6), (3.8, 6.0)]),
            ],
        ),
        'L' => (3.4, vec![l(&[(0.0, 0.0), (0.0, 6.0), (3.4, 6.0)])]),
        'M' => (
            5.0,
            vec![l(&[
                (0.0, 6.0),
                (0.0, 0.0),
                (2.5, 4.4),
                (5.0, 0.0),
                (5.0, 6.0),
            ])],
        ),
        'N' => (
            4.0,
            vec![l(&[(0.0, 6.0), (0.0, 0.0), (4.0, 6.0), (4.0, 0.0)])],
        ),
        'O' => (4.8, vec![arc(2.4, 3.0, 2.4, 3.0, 0.0, 360.0)]),
        'P' => (
            3.8,
            vec![then(
                l(&[(0.0, 6.0), (0.0, 0.0), (2.1, 0.0)]),
                &then(arc(2.1, 1.7, 1.7, 1.7, -90.0, 90.0), &[(0.0, 3.4)]),
            )],
        ),
        'Q' => (
            4.8,
            vec![
                arc(2.4, 3.0, 2.4, 3.0, 0.0, 360.0),
                l(&[(2.9, 4.3), (4.8, 6.4)]),
            ],
        ),
        'R' => (
            3.9,
            vec![
                then(
                    l(&[(0.0, 6.0), (0.0, 0.0), (2.1, 0.0)]),
                    &then(arc(2.1, 1.7, 1.7, 1.7, -90.0, 90.0), &[(0.0, 3.4)]),
                ),
                l(&[(1.9, 3.4), (3.9, 6.0)]),
            ],
        ),
        'S' => (
            4.0,
            vec![then(
                arc(2.0, 1.55, 1.8, 1.55, -20.0, -270.0),
                &arc(2.0, 4.5, 2.0, 1.5, -90.0, 160.0),
            )],
        ),
        'T' => (
            4.0,
            vec![l(&[(0.0, 0.0), (4.0, 0.0)]), l(&[(2.0, 0.0), (2.0, 6.0)])],
        ),
        'U' => (
            4.0,
            vec![then(
                then(l(&[(0.0, 0.0)]), &arc(2.0, 4.0, 2.0, 2.0, 180.0, 0.0)),
                &[(4.0, 0.0)],
            )],
        ),
        'V' => (4.2, vec![l(&[(0.0, 0.0), (2.1, 6.0), (4.2, 0.0)])]),
        'W' => (
            5.6,
            vec![l(&[
                (0.0, 0.0),
                (1.4, 6.0),
                (2.8, 1.4),
                (4.2, 6.0),
                (5.6, 0.0),
            ])],
        ),
        'X' => (
            4.0,
            vec![l(&[(0.0, 0.0), (4.0, 6.0)]), l(&[(4.0, 0.0), (0.0, 6.0)])],
        ),
        'Y' => (
            4.2,
            vec![
                l(&[(0.0, 0.0), (2.1, 3.2), (4.2, 0.0)]),
                l(&[(2.1, 3.2), (2.1, 6.0)]),
            ],
        ),
        'Z' => (
            4.0,
            vec![l(&[(0.0, 0.0), (4.0, 0.0), (0.0, 6.0), (4.0, 6.0)])],
        ),
        '0' => (4.0, vec![arc(2.0, 3.0, 2.0, 3.0, 0.0, 360.0)]),
        '1' => (1.6, vec![l(&[(0.0, 1.2), (1.6, 0.0), (1.6, 6.0)])]),
        '2' => (
            4.0,
            vec![then(
                arc(2.0, 1.9, 1.9, 1.9, -165.0, 30.0),
                &[(0.0, 6.0), (4.0, 6.0)],
            )],
        ),
        '3' => (
            4.0,
            vec![then(
                arc(1.9, 1.5, 1.8, 1.5, -160.0, 90.0),
                &arc(1.9, 4.5, 2.1, 1.5, -90.0, 160.0),
            )],
        ),
        '4' => (
            4.2,
            vec![l(&[(3.1, 6.0), (3.1, 0.0), (0.0, 4.2), (4.2, 4.2)])],
        ),
        '5' => (
            4.0,
            vec![then(
                l(&[(3.7, 0.0), (0.5, 0.0), (0.2, 2.9)]),
                &arc(1.9, 4.05, 2.05, 1.95, -140.0, 150.0),
            )],
        ),
        '6' => (
            4.0,
            vec![
                arc(2.0, 4.1, 2.0, 1.9, 0.0, 360.0),
                l(&[(3.2, 0.0), (0.25, 3.5)]),
            ],
        ),
        '7' => (4.0, vec![l(&[(0.0, 0.0), (4.0, 0.0), (1.4, 6.0)])]),
        '8' => (
            4.0,
            vec![
                arc(2.0, 1.5, 1.7, 1.5, 0.0, 360.0),
                arc(2.0, 4.5, 2.0, 1.5, 0.0, 360.0),
            ],
        ),
        '9' => (
            4.0,
            vec![
                arc(2.0, 1.9, 2.0, 1.9, 0.0, 360.0),
                l(&[(3.75, 2.6), (0.8, 6.0)]),
            ],
        ),
        '-' => (2.2, vec![l(&[(0.0, 3.4), (2.2, 3.4)])]),
        '+' => (
            3.2,
            vec![l(&[(0.0, 3.4), (3.2, 3.4)]), l(&[(1.6, 1.8), (1.6, 5.0)])],
        ),
        '.' => (0.0, vec![l(&[(0.0, 6.0)])]),
        ',' => (0.4, vec![l(&[(0.4, 5.8), (0.0, 7.0)])]),
        ':' => (0.0, vec![l(&[(0.0, 2.2)]), l(&[(0.0, 6.0)])]),
        '\'' => (0.0, vec![l(&[(0.0, 0.0), (0.0, 1.6)])]),
        '_' => (3.4, vec![l(&[(0.0, 6.6), (3.4, 6.6)])]),
        '/' => (3.0, vec![l(&[(0.0, 6.0), (3.0, 0.0)])]),
        '(' => (1.4, vec![arc(3.0, 3.0, 3.0, 3.6, -125.0, -235.0)]),
        ')' => (1.4, vec![arc(-1.6, 3.0, 3.0, 3.6, -55.0, 55.0)]),
        '%' => (
            4.4,
            vec![
                l(&[(0.2, 6.0), (4.2, 0.0)]),
                arc(0.9, 1.0, 0.9, 1.0, 0.0, 360.0),
                arc(3.5, 5.0, 0.9, 1.0, 0.0, 360.0),
            ],
        ),
        '?' => (
            3.6,
            vec![
                then(arc(1.8, 1.7, 1.8, 1.7, -165.0, 60.0), &[(1.8, 4.3)]),
                l(&[(1.8, 6.0)]),
            ],
        ),
        _ => return None,
    })
}

/// Units between two glyphs (beside their own widths), and a space's width.
const GAP: f32 = 1.8;
const SPACE: f32 = 2.6;

/// Whether `c` (upper-cased) is in the font.
pub fn in_font(c: char) -> bool {
    c.to_uppercase().all(|u| u == ' ' || glyph(u).is_some())
}

/// The width in pixels of `text` drawn with cap height `cap` and stroke `weight` (see
/// [`draw_text`]).
pub fn text_width(text: &str, cap: f32, weight: f32) -> f32 {
    let mut w = 0.0;
    for c in text.chars().flat_map(char::to_uppercase) {
        w += if c == ' ' {
            SPACE + GAP
        } else {
            glyph(c).or_else(|| glyph('?')).map_or(0.0, |g| g.0) + GAP
        };
    }
    (w - GAP).max(0.0) * cap / 6.0 + cap * weight
}

/// Where and how [`draw_text`] draws: the start `x` and cap line `y` (pixels), cap height
/// `cap` pixels, a stroke of `weight` x the cap height, `colour`, and at most `max_w` pixels
/// wide (glyphs past it are left out).
#[derive(Debug, Clone, Copy)]
pub struct Text {
    pub x: f32,
    pub y: f32,
    pub cap: f32,
    pub weight: f32,
    pub colour: [u8; 3],
    pub max_w: f32,
}

/// Draws `text` (upper-cased; a character outside the font is a question mark) onto the `w` x
/// `h` straight-alpha RGBA pixels `rgba` as `t` says, anti-aliased and clipped to the image.
/// Nothing when `rgba` is not w x h x 4 bytes.
pub fn draw_text(rgba: &mut [u8], w: u32, h: u32, text: &str, t: &Text) {
    if rgba.len() as u64 != w as u64 * h as u64 * 4 {
        return;
    }
    let u = t.cap / 6.0;
    let r = (t.cap * t.weight / 2.0).max(0.5);
    let mut pen = t.x + r;
    for c in text.chars().flat_map(char::to_uppercase) {
        if c == ' ' {
            pen += (SPACE + GAP) * u;
            continue;
        }
        let Some((gw, strokes)) = glyph(c).or_else(|| glyph('?')) else {
            continue;
        };
        if pen + gw * u + r > t.x + t.max_w {
            break;
        }
        for s in &strokes {
            let pts: Vec<(f32, f32)> = s
                .iter()
                .map(|&(px, py)| (pen + px * u, t.y + r + py * u))
                .collect();
            stroke(rgba, w, h, &pts, r, t.colour);
        }
        pen += (gw + GAP) * u;
    }
}

/// One polyline of radius `r` (round caps and joins) composited over the pixels.
fn stroke(rgba: &mut [u8], w: u32, h: u32, pts: &[(f32, f32)], r: f32, colour: [u8; 3]) {
    let Some(&first) = pts.first() else {
        return;
    };
    let segs: Vec<((f32, f32), (f32, f32))> = if pts.len() == 1 {
        vec![(first, first)]
    } else {
        pts.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for &(px, py) in pts {
        x0 = x0.min(px);
        y0 = y0.min(py);
        x1 = x1.max(px);
        y1 = y1.max(py);
    }
    let clamp = |v: f32, n: u32| (v.floor().max(0.0) as u32).min(n);
    let (xa, xb) = (clamp(x0 - r - 1.0, w), clamp(x1 + r + 2.0, w));
    let (ya, yb) = (clamp(y0 - r - 1.0, h), clamp(y1 + r + 2.0, h));
    for y in ya..yb {
        for x in xa..xb {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let d = segs
                .iter()
                .map(|&((ax, ay), (bx, by))| {
                    let (dx, dy) = (bx - ax, by - ay);
                    let l2 = dx * dx + dy * dy;
                    let t = if l2 > 0.0 {
                        (((fx - ax) * dx + (fy - ay) * dy) / l2).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    ((fx - ax - t * dx).powi(2) + (fy - ay - t * dy).powi(2)).sqrt()
                })
                .fold(f32::MAX, f32::min);
            let a = (r + 0.5 - d).clamp(0.0, 1.0);
            if a <= 0.0 {
                continue;
            }
            let o = ((y * w + x) * 4) as usize;
            let p = &mut rgba[o..o + 4];
            let da = p[3] as f32 / 255.0;
            let oa = a + da * (1.0 - a);
            for k in 0..3 {
                let v = (colour[k] as f32 * a + p[k] as f32 * da * (1.0 - a)) / oa;
                p[k] = v.round().clamp(0.0, 255.0) as u8;
            }
            p[3] = (oa * 255.0).round() as u8;
        }
    }
}

/// Colours of a monogram's letter (Apple's system colours), one picked by the name.
pub const MONOGRAM_COLOURS: [[u8; 3]; 8] = [
    [0x0a, 0x84, 0xff],
    [0x5e, 0x5c, 0xe6],
    [0xbf, 0x5a, 0xf2],
    [0xff, 0x37, 0x5f],
    [0xff, 0x45, 0x3a],
    [0xff, 0x9f, 0x0a],
    [0x30, 0xd1, 0x58],
    [0x40, 0xc8, 0xe0],
];

/// The letter a monogram shows: the name's first letter or digit, upper-cased (any script; a
/// name without one gets vmmate's "W" for Windows).
pub fn monogram_letter(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .and_then(|c| c.to_uppercase().next())
        .map(String::from)
        .unwrap_or_else(|| "W".into())
}

/// The colour of `name`'s monogram: stable per name (FNV-1a of its bytes).
pub fn monogram_colour(name: &str) -> [u8; 3] {
    let h = name.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    });
    MONOGRAM_COLOURS[(h % MONOGRAM_COLOURS.len() as u64) as usize]
}

/// A monogram glyph: `letter` in this font and `colour` on a transparent `side` px canvas, a
/// stand-in for the presenter's system-font glyph where AppKit is not at hand (the corpus sheet).
/// None when the letter is outside the font (a non-Latin initial, which the Dock draws) or
/// `side` is outside 16..=[`crate::MAX_SIDE`].
pub fn monogram_glyph(letter: &str, colour: [u8; 3], side: u32) -> Option<Image> {
    if !(16..=crate::MAX_SIDE).contains(&side) || letter.is_empty() || !letter.chars().all(in_font)
    {
        return None;
    }
    let mut img = Image::new(side, side);
    let (cap, weight) = (side as f32 * 0.56, 0.2);
    let w = text_width(letter, cap, weight);
    let t = Text {
        x: (side as f32 - w) / 2.0,
        y: (side as f32 - cap * (1.0 + weight)) / 2.0,
        cap,
        weight,
        colour,
        max_w: side as f32,
    };
    draw_text(&mut img.rgba, side, side, letter, &t);
    Some(img)
}
