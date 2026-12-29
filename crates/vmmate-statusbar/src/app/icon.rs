//! Menu-bar icon images for the 2A states: template images (the system tints them for light,
//! dark and highlighted menu bars). The vmmate mark (docs/designs/branding-v1.md "Icons"; the
//! default is g1, the graphite "VM" ligature) is drawn as vectors from `assets/brand/menubar-mark.txt`,
//! which scripts/build-icons.sh writes for the chosen icon (the same paths as its
//! `menubar-template.svg`), so it is sharp at every backing scale (1x..3x) and follows the icon pick
//! without code changes; SF Symbols only for the error state. Nothing animates (no
//! CPU while idle or working; Reduce Motion has nothing to stop).

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::Bool;
use objc2_app_kit::{
    NSBezierPath, NSColor, NSImage, NSLineCapStyle, NSLineJoinStyle, NSWindingRule,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use std::sync::OnceLock;

use crate::view::Icon;

const W: f64 = 18.0;
const H: f64 = 18.0;

fn symbol(name: &str) -> Option<Retained<NSImage>> {
    NSImage::imageWithSystemSymbolName_accessibilityDescription(&NSString::from_str(name), None)
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

/// Draw `name` scaled into `r`, keeping its aspect ratio.
fn draw_symbol(name: &str, r: NSRect) {
    if let Some(img) = symbol(name) {
        let s = img.size();
        let k = (r.size.width / s.width).min(r.size.height / s.height);
        let (w, h) = (s.width * k, s.height * k);
        img.drawInRect(rect(
            r.origin.x + (r.size.width - w) / 2.0,
            r.origin.y + (r.size.height - h) / 2.0,
            w,
            h,
        ));
    }
}

fn dot(cx: f64, cy: f64, r: f64) {
    NSBezierPath::bezierPathWithOvalInRect(rect(cx - r, cy - r, 2.0 * r, 2.0 * r)).fill();
}

/// The mark's source, checked in and rewritten by scripts/build-icons.sh for the chosen icon.
const MARK_SRC: &str = include_str!("../../../../assets/brand/menubar-mark.txt");

/// One path command of the mark, in the 18-unit SVG grid (y down).
#[derive(Clone, Copy, Debug, PartialEq)]
enum Cmd {
    Move(f64, f64),
    Line(f64, f64),
    Curve([f64; 6]),
    Close,
}

/// One shape of the mark: a round-capped stroke of the given width, or an even-odd fill.
#[derive(Clone, Debug, PartialEq)]
struct Shape {
    stroke: Option<f64>,
    cmds: Vec<Cmd>,
}

/// Parse menubar-mark.txt: one shape per line, `w <width> <cmds>` (stroke) or `f <cmds>` (fill),
/// cmds `M x y`, `L x y`, `C x1 y1 x2 y2 x y`, `Z`; `#` lines are comments. A malformed line is
/// skipped whole (never a panic, never a half shape); coordinates must be finite and inside a
/// generous box around the grid.
fn parse_mark(src: &str) -> Vec<Shape> {
    fn shape(line: &str) -> Option<Shape> {
        let mut t = line.split_ascii_whitespace();
        let num = |t: &mut std::str::SplitAsciiWhitespace<'_>| -> Option<f64> {
            let v: f64 = t.next()?.parse().ok()?;
            (v.is_finite() && (-18.0..=36.0).contains(&v)).then_some(v)
        };
        let stroke = match t.next()? {
            "w" => Some(num(&mut t).filter(|w| *w > 0.0 && *w <= 6.0)?),
            "f" => None,
            _ => return None,
        };
        let mut cmds = Vec::new();
        while let Some(op) = t.next() {
            cmds.push(match op {
                "M" => Cmd::Move(num(&mut t)?, num(&mut t)?),
                "L" => Cmd::Line(num(&mut t)?, num(&mut t)?),
                "C" => {
                    let mut c = [0.0; 6];
                    for v in &mut c {
                        *v = num(&mut t)?;
                    }
                    Cmd::Curve(c)
                }
                "Z" => Cmd::Close,
                _ => return None,
            });
        }
        // Every path starts with a move (AppKit raises on a line without a current point).
        matches!(cmds.first(), Some(Cmd::Move(..))).then_some(Shape { stroke, cmds })
    }
    src.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(shape)
        .collect()
}

/// The built-in mark (g1, the "VM" ligature), used when the checked-in file yields no shape, so a
/// bad edit of menubar-mark.txt never leaves an invisible status item.
const FALLBACK_MARK: &str = "w 1.6 M 4.975 13.726 L 8.351 4.274
w 1.6 M 1.6 4.274 L 4.975 13.726
w 1.6 M 8.351 13.726 L 8.351 4.274 L 12.375 10.512 L 16.4 4.274 L 16.4 13.726";

fn shapes_or_fallback(src: &str) -> Vec<Shape> {
    let s = parse_mark(src);
    if s.is_empty() {
        parse_mark(FALLBACK_MARK)
    } else {
        s
    }
}

fn mark_shapes() -> &'static [Shape] {
    static SHAPES: OnceLock<Vec<Shape>> = OnceLock::new();
    SHAPES.get_or_init(|| shapes_or_fallback(MARK_SRC))
}

/// The vmmate mark (18-unit design grid) scaled by `k` with its grid origin at (`ox`, `oy`) in
/// the image's y-up space.
fn mark(ox: f64, oy: f64, k: f64) {
    let p = |x: f64, y: f64| NSPoint::new(ox + x * k, oy + (H - y) * k);
    for sh in mark_shapes() {
        let path = NSBezierPath::bezierPath();
        for c in &sh.cmds {
            match *c {
                Cmd::Move(x, y) => path.moveToPoint(p(x, y)),
                Cmd::Line(x, y) => path.lineToPoint(p(x, y)),
                Cmd::Curve([x1, y1, x2, y2, x, y]) => {
                    path.curveToPoint_controlPoint1_controlPoint2(p(x, y), p(x1, y1), p(x2, y2))
                }
                Cmd::Close => path.closePath(),
            }
        }
        match sh.stroke {
            Some(w) => {
                path.setLineWidth(w * k);
                path.setLineCapStyle(NSLineCapStyle::Round);
                path.setLineJoinStyle(NSLineJoinStyle::Round);
                path.stroke();
            }
            None => {
                path.setWindingRule(NSWindingRule::EvenOdd);
                path.fill();
            }
        }
    }
}

fn ring(fraction: Option<f64>) {
    let c = NSPoint::new(W / 2.0, H / 2.0);
    let r = 7.5;
    // Faint full track, then the done part (12 o'clock, clockwise). Indeterminate: a fixed
    // quarter, never spinning.
    let track = NSBezierPath::bezierPath();
    track.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle_clockwise(
        c, r, 0.0, 360.0, false,
    );
    track.setLineWidth(1.0);
    NSColor::blackColor().colorWithAlphaComponent(0.35).set();
    track.stroke();
    let f = fraction.unwrap_or(0.25).clamp(0.02, 1.0);
    let arc = NSBezierPath::bezierPath();
    arc.appendBezierPathWithArcWithCenter_radius_startAngle_endAngle_clockwise(
        c,
        r,
        90.0,
        90.0 - 360.0 * f,
        true,
    );
    arc.setLineWidth(2.0);
    NSColor::blackColor().set();
    arc.stroke();
}

pub fn image(icon: Icon) -> Retained<NSImage> {
    let handler = RcBlock::new(move |_r: NSRect| -> Bool {
        NSColor::blackColor().set();
        match icon {
            Icon::Idle => mark(0.0, 0.0, 1.0),
            Icon::Progress(f) => {
                ring(f);
                NSColor::blackColor().set();
                // inside the ring (radius 7.5): the mark at half size, centred
                mark(4.5, 4.5, 0.5);
            }
            Icon::Attention => {
                mark(-1.0, -1.0, 0.8);
                dot(14.5, 13.5, 3.0);
            }
            Icon::Update => {
                mark(-1.0, -1.0, 0.8);
                dot(15.0, 14.0, 2.0);
            }
            Icon::Error => draw_symbol("exclamationmark.triangle.fill", rect(1.0, 1.0, 16.0, 16.0)),
        }
        Bool::YES
    });
    let img = NSImage::imageWithSize_flipped_drawingHandler(NSSize::new(W, H), false, &handler);
    img.setTemplate(true);
    img.setAccessibilityDescription(Some(&NSString::from_str(icon.a11y())));
    img
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_in_mark_parses() {
        let shapes = parse_mark(MARK_SRC);
        assert!(
            !shapes.is_empty(),
            "assets/brand/menubar-mark.txt has no shapes"
        );
        assert_eq!(
            shapes.len(),
            MARK_SRC
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
                .count()
        );
    }

    #[test]
    fn every_variant_mark_parses() {
        for src in [
            include_str!("../../../../docs/designs/branding-v1/src/b-vm/b1-menubar.txt"),
            include_str!("../../../../docs/designs/branding-v1/src/b-vm/b2-menubar.txt"),
            include_str!("../../../../docs/designs/branding-v1/src/b-vm/b3-menubar.txt"),
            include_str!("../../../../docs/designs/branding-v1/src/b-vm/g1-menubar.txt"),
            include_str!("../../../../docs/designs/branding-v1/src/b-vm/g2-menubar.txt"),
            include_str!("../../../../docs/designs/branding-v1/src/b-vm/g3-menubar.txt"),
            include_str!("../../../../docs/designs/branding-v1/src/menubar-mark-a.txt"),
        ] {
            let n = src
                .lines()
                .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
                .count();
            assert_eq!(parse_mark(src).len(), n);
        }
    }

    #[test]
    fn unusable_mark_falls_back_to_built_in() {
        assert_eq!(parse_mark(FALLBACK_MARK).len(), 3);
        assert_eq!(
            shapes_or_fallback("# nothing\nbogus 1 2\n"),
            parse_mark(FALLBACK_MARK)
        );
        assert_eq!(shapes_or_fallback(MARK_SRC), parse_mark(MARK_SRC));
    }

    #[test]
    fn malformed_lines_are_skipped() {
        let src = "w 1.5 M 1 1 L 2 2\nw nan M 1 1\nw 1 L 1 1\nf M 1 1 C 1 2 3\nx M 1 1\nw 1 M 1e9 1\nw 99 M 1 1\n\
                   f M 1 1 L 2 2 Z\n# c\n";
        let s = parse_mark(src);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].stroke, Some(1.5));
        assert_eq!(s[1].cmds.last(), Some(&Cmd::Close));
    }
}
