//! The opt-in frame-rate HUD (`VMMATE_HUD=1`, docs/designs/frame-metrics.md): a small
//! box of text drawn on the CPU into a window frame's BGRX pixels. A 5x7 bitmap font
//! (digits, '.', ' ', 'F', 'P', 'S', 'M'; anything else draws as a space), scaled 2x.

/// Font scale (pixels per font dot).
const SCALE: usize = 2;
const GW: usize = 5;
const GH: usize = 7;
/// Advance per character and the box padding, in pixels.
const ADV: usize = (GW + 1) * SCALE;
const PAD: usize = 4;
const FG: u32 = 0xFFFF_FFFF;
const BG: u32 = 0xFF10_1010;

/// Rows of a glyph, top first; bit 4 is the leftmost dot.
fn glyph(c: char) -> [u8; GH] {
    match c {
        '0' => [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
        '1' => [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
        '2' => [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
        '3' => [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
        '4' => [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
        '5' => [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
        '6' => [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
        '7' => [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
        '8' => [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
        '9' => [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
        '.' => [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
        'F' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
        'P' => [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
        'S' => [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
        'M' => [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
        'E' => [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
        'R' => [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
        'T' => [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
        'I' => [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
        'D' => [0x1E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x1E],
        _ => [0; GH],
    }
}

/// Whether `c` has a glyph (anything else draws as a blank cell).
pub fn has_glyph(c: char) -> bool {
    glyph(c) != [0; GH]
}

/// The box's size for `text`.
pub fn size(text: &str) -> (usize, usize) {
    let n = text.chars().count();
    (
        n * ADV - if n > 0 { SCALE } else { 0 } + 2 * PAD,
        GH * SCALE + 2 * PAD,
    )
}

/// Draw `text` in a box whose top-left is pixel (`x`, `y`) of a `width` x `height` BGRX
/// image (`stride` bytes per row) in `px`, clipped to the image and to `px`. Returns the
/// rectangle written (left, top, right, bottom), or None when nothing of it is inside.
pub fn draw(
    px: &mut [u8],
    stride: usize,
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    text: &str,
) -> Option<[usize; 4]> {
    let (bw, bh) = size(text);
    let r = (x.saturating_add(bw)).min(width);
    let b = (y.saturating_add(bh)).min(height);
    if x >= r || y >= b || stride < width * 4 {
        return None;
    }
    // rows that fit in the buffer
    let b = b.min(px.len() / stride.max(1));
    if y >= b {
        return None;
    }
    let chars: Vec<[u8; GH]> = text.chars().map(glyph).collect();
    for row in y..b {
        let gy = row - y;
        for col in x..r {
            let gx = col - x;
            let mut on = false;
            if gy >= PAD && gx >= PAD {
                let (cx, cy) = (gx - PAD, gy - PAD);
                let (ci, dx, dy) = (cx / ADV, (cx % ADV) / SCALE, cy / SCALE);
                if ci < chars.len() && dx < GW && dy < GH {
                    on = chars[ci][dy] & (0x10 >> dx) != 0;
                }
            }
            let o = row * stride + col * 4;
            if o + 4 <= px.len() {
                px[o..o + 4].copy_from_slice(&(if on { FG } else { BG }).to_le_bytes());
            }
        }
    }
    Some([x, y, r, b])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn img(w: usize, h: usize) -> Vec<u8> {
        vec![0xAB; w * h * 4]
    }

    #[test]
    fn writes_only_inside_its_box() {
        let (w, h) = (200, 50);
        let mut px = img(w, h);
        let t = "60.0 FPS 16.7 MS";
        let rect = draw(&mut px, w * 4, w, h, 3, 2, t).unwrap();
        let (bw, bh) = size(t);
        assert_eq!(rect, [3, 2, (3 + bw).min(w), 2 + bh]);
        let mut fg = 0;
        for yy in 0..h {
            for xx in 0..w {
                let p = u32::from_le_bytes(px[(yy * w + xx) * 4..][..4].try_into().unwrap());
                let inside = xx >= rect[0] && xx < rect[2] && yy >= rect[1] && yy < rect[3];
                if inside {
                    assert!(p == FG || p == BG);
                    fg += (p == FG) as usize;
                } else {
                    assert_eq!(p, 0xABAB_ABAB, "({xx},{yy}) outside the box was written");
                }
            }
        }
        assert!(fg > 100, "{fg} lit pixels");
    }

    #[test]
    fn clipped_at_the_edges_and_to_the_buffer() {
        let (w, h) = (20, 10);
        let mut px = img(w, h);
        let r = draw(&mut px, w * 4, w, h, 15, 5, "88.8").unwrap();
        assert_eq!(r, [15, 5, 20, 10]);
        assert_eq!(draw(&mut px, w * 4, w, h, 20, 0, "1"), None);
        assert_eq!(draw(&mut px, w * 4, w, h, 0, 10, "1"), None);
        // a buffer shorter than the image: only whole rows inside it
        let mut short = vec![0u8; w * 4 * 3 + 7];
        let r = draw(&mut short, w * 4, w, h, 0, 0, "1").unwrap();
        assert_eq!(r[3], 3);
        // a stride too small for the width is refused
        assert_eq!(draw(&mut px, w * 4 - 1, w, h, 0, 0, "1"), None);
    }

    #[test]
    fn digits_are_distinct() {
        let all: Vec<[u8; GH]> = "0123456789.FPSM".chars().map(glyph).collect();
        for i in 0..all.len() {
            for j in i + 1..all.len() {
                assert_ne!(all[i], all[j], "glyphs {i} and {j}");
            }
        }
        assert_eq!(glyph('x'), [0; GH]);
    }
}
