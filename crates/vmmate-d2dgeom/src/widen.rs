//! ID2D1Geometry::Widen: the area a stroke of a flattened geometry covers, as non-overlapping
//! closed contours (the same output convention as [`crate::combine`]).
//!
//! D2D semantics: the world transform is applied to the geometry before widening (d2d1 flattens
//! with it), the stroke width is not transformed; hollow figures are stroked too; open figures get
//! the start and end caps, closed ones are joined all round; dashes (multiples of the stroke width,
//! shifted by the dash offset, also in stroke widths) get the dash cap at their inner ends; the
//! miter limit is in half stroke widths (D2D1_LINE_JOIN_MITER is approximated by miter-or-bevel).
//! Each piece is stroked with i_overlay's integer stroker on a fixed power-of-two grid, then
//! everything is unioned (NonZero).

use crate::{Error, Figures, MAX_POINTS, Output};
use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay::{Overlay, ShapeType};
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::i_float::int::angle::Angle;
use i_overlay::i_float::int::point::IntPoint;
use i_overlay::mesh::int::arc::ArcOptions;
use i_overlay::mesh::int::stroke::offset::IntStrokeOffset;
use i_overlay::mesh::int::style::{IntLineCap, IntLineJoin, IntStrokeStyle};
use std::rc::Rc;

/// D2D1_CAP_STYLE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cap {
    Flat,
    Square,
    Round,
    Triangle,
}

impl Cap {
    pub fn from_raw(v: u32) -> Self {
        match v {
            1 => Cap::Square,
            2 => Cap::Round,
            3 => Cap::Triangle,
            _ => Cap::Flat,
        }
    }
}

/// D2D1_LINE_JOIN.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Join {
    Miter,
    Bevel,
    Round,
    MiterOrBevel,
}

impl Join {
    pub fn from_raw(v: u32) -> Self {
        match v {
            1 => Join::Bevel,
            2 => Join::Round,
            3 => Join::MiterOrBevel,
            _ => Join::Miter,
        }
    }
}

/// A stroke style, D2D1_STROKE_STYLE_PROPERTIES plus the custom dashes.
#[derive(Debug, Clone, Copy)]
pub struct Stroke<'a> {
    pub width: f32,
    pub start_cap: Cap,
    pub end_cap: Cap,
    pub dash_cap: Cap,
    pub join: Join,
    pub miter_limit: f32,
    /// D2D1_DASH_STYLE: 0 solid, 1 dash, 2 dot, 3 dash-dot, 4 dash-dot-dot, 5 custom.
    pub dash_style: u32,
    pub dash_offset: f32,
    /// D2D1_DASH_STYLE_CUSTOM's pattern, in stroke widths.
    pub dashes: &'a [f32],
}

impl Stroke<'_> {
    /// D2D's default stroke (no ID2D1StrokeStyle): flat caps, miter joins with limit 10, solid.
    pub fn solid(width: f32) -> Stroke<'static> {
        Stroke {
            width,
            start_cap: Cap::Flat,
            end_cap: Cap::Flat,
            dash_cap: Cap::Flat,
            join: Join::Miter,
            miter_limit: 10.0,
            dash_style: 0,
            dash_offset: 0.0,
            dashes: &[],
        }
    }
}

/// Custom dash patterns longer than this are refused.
pub const MAX_DASHES: usize = 1024;
/// Stroked pieces (dashes) per call.
const MAX_PIECES: usize = 1 << 18;
/// Dash pattern entries walked per call (all figures together; dots with flat caps push no piece).
const MAX_STEPS: usize = MAX_PIECES * 4;
/// Stroker output edges per call (estimated before stroking): the stroker and the final union
/// cost about 0.7 us an edge on M2 release, so a call stays under about 0.3 s (fuzz d2d3: a
/// 4e6-long dashed line made 190k dashes, 570k edges). Applies to dashed strokes and to strokes
/// i_overlay's split cuts up; plain strokes are held to [`MAX_PLAIN_EDGES`] (review d2d-geom M2).
const MAX_WIDEN_EDGES: usize = 1 << 18;
/// Stroker output edges per call for plain (undashed) strokes: about 0.45 s on M2 release, which
/// a UI-thread Widen can afford; a 43k-point chart line (~260k edges) fits with room to spare.
const MAX_PLAIN_EDGES: usize = 1 << 20;
/// The stroker's grid bound (i32 coordinates, two bits of headroom for its own offsets). 2^28
/// would halve the radius rounding (below), but makes i_overlay's union of
/// `wide_decoy_group_does_not_hide_a_tall_one` take minutes instead of under a second.
const SLIMIT: f64 = (1u32 << 27) as f64;

/// Overlapping non-adjacent stroke pieces per call. Each overlap costs the stroker and the union
/// a few crossings of long offset edges: up to about 15 us a pair (measured on M2, release, a
/// fully overlapping zig-zag), so this caps a call at about 2 s. Pieces that only touch along a
/// smooth path (wide ink, big circles) do not overlap and cost nothing here.
const MAX_OVERLAP_PAIRS: usize = 1 << 17;

/// One piece of the stroke's outline for [`overlap_budget`]: the band of half width `r` around
/// the segment `a`-`b` (a segment's body, or a miter spike from its vertex along the bisector).
struct Band {
    a: [f64; 2],
    b: [f64; 2],
    piece: u32,
    /// segment index, or the vertex index for a spike
    k: u32,
    spike: bool,
}

/// Separating-axis test of two bands (rectangles: segment +- r across, not along).
fn bands_overlap(p: &Band, q: &Band, r: f64) -> bool {
    let corners = |s: &Band| -> [[f64; 2]; 4] {
        let (dx, dy) = (s.b[0] - s.a[0], s.b[1] - s.a[1]);
        let l = (dx * dx + dy * dy).sqrt().max(f64::MIN_POSITIVE);
        let (nx, ny) = (-dy / l * r, dx / l * r);
        [
            [s.a[0] + nx, s.a[1] + ny],
            [s.b[0] + nx, s.b[1] + ny],
            [s.b[0] - nx, s.b[1] - ny],
            [s.a[0] - nx, s.a[1] - ny],
        ]
    };
    let (cp, cq) = (corners(p), corners(q));
    for c in [&cp, &cq] {
        for e in 0..2 {
            let (ax, ay) = (c[e + 1][0] - c[e][0], c[e + 1][1] - c[e][1]);
            let proj = |pts: &[[f64; 2]; 4]| {
                pts.iter().fold((f64::MAX, f64::MIN), |(lo, hi), v| {
                    let t = v[0] * ax + v[1] * ay;
                    (lo.min(t), hi.max(t))
                })
            };
            let ((l1, h1), (l2, h2)) = (proj(&cp), proj(&cq));
            if h1 < l2 || h2 < l1 {
                return false;
            }
        }
    }
    true
}

/// Refuses strokes whose outline pieces overlap too often (review d2d3 M1): each segment's band
/// and each miter spike longer than the band (a miter within `limit`, 1 for no miters) is swept
/// with [`crate::sweep_pairs`]; pieces that share a vertex are not counted. Returns the count;
/// `per_group[g]` gets the pairs within stroker group `g` (`group_of[piece]`).
fn overlap_budget(
    pieces: &[Piece],
    r: f64,
    limit: f64,
    group_of: &[u32],
    per_group: &mut [usize],
) -> Result<usize, Error> {
    let mut bands: Vec<Band> = Vec::new();
    for (pi, p) in pieces.iter().enumerate() {
        let n = p.pts.len();
        if n < 2 {
            continue;
        }
        let segs = if p.closed { n } else { n - 1 };
        let at = |i: usize| p.pts[i % n];
        for k in 0..segs {
            let (mut a, mut b) = (at(k), at(k + 1));
            // square and round caps reach r past an open end (review d2d4 N1: capped dashes)
            let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
            let l = (dx * dx + dy * dy).sqrt();
            if !p.closed && l > 0.0 {
                let (ux, uy) = (dx / l * r, dy / l * r);
                if k == 0 && p.start != Cap::Flat {
                    a = [a[0] - ux, a[1] - uy];
                }
                if k + 1 == segs && p.end != Cap::Flat {
                    b = [b[0] + ux, b[1] + uy];
                }
            }
            bands.push(Band {
                a,
                b,
                piece: pi as u32,
                k: k as u32,
                spike: false,
            });
        }
        if limit <= 1.0 {
            continue;
        }
        for v in 0..n {
            if !p.closed && (v == 0 || v == n - 1) {
                continue;
            }
            let (a, o, b) = (at(v + n - 1), at(v), at(v + 1));
            let (ux, uy) = (a[0] - o[0], a[1] - o[1]);
            let (wx, wy) = (b[0] - o[0], b[1] - o[1]);
            let (lu, lw) = ((ux * ux + uy * uy).sqrt(), (wx * wx + wy * wy).sqrt());
            if lu == 0.0 || lw == 0.0 {
                continue;
            }
            // interior angle theta; the miter tip is r / sin(theta / 2) out along the outer bisector
            let cos = ((ux * wx + uy * wy) / (lu * lw)).clamp(-1.0, 1.0);
            let sin_half = ((1.0 - cos) * 0.5).sqrt();
            if sin_half * limit < 1.0 || sin_half >= core::f64::consts::FRAC_1_SQRT_2 {
                continue; // bevelled, or a spike no longer than the band's half width
            }
            let (bx, by) = (-(ux / lu + wx / lw), -(uy / lu + wy / lw));
            let bl = (bx * bx + by * by).sqrt();
            if bl == 0.0 {
                continue;
            }
            let reach = r / sin_half;
            bands.push(Band {
                a: o,
                b: [o[0] + bx / bl * reach, o[1] + by / bl * reach],
                piece: pi as u32,
                k: v as u32,
                spike: true,
            });
        }
    }
    if bands.len() > u32::MAX as usize {
        return Err(Error::TooLarge);
    }
    let segs_of = |pi: u32| {
        let p = &pieces[pi as usize];
        if p.closed {
            p.pts.len()
        } else {
            p.pts.len().saturating_sub(1)
        }
    };
    // two elements of one piece touching at a shared vertex
    let shares_vertex = |p: &Band, q: &Band| -> bool {
        if p.piece != q.piece {
            return false;
        }
        let n = pieces[p.piece as usize].pts.len() as u32;
        let closed = pieces[p.piece as usize].closed;
        let m = segs_of(p.piece) as u32;
        let near = |i: u32, j: u32, len: u32| {
            i == j || (i + 1) % len.max(1) == j || (j + 1) % len.max(1) == i
        };
        match (p.spike, q.spike) {
            // segments k and k+1 share vertex k+1 (closed: m-1 and 0 share vertex 0)
            (false, false) => {
                let (lo, hi) = (p.k.min(q.k), p.k.max(q.k));
                hi == lo + 1 || (closed && lo == 0 && hi + 1 == m)
            }
            // spike at vertex v touches segments v-1 and v
            (true, false) | (false, true) => {
                let (v, s) = if p.spike { (p.k, q.k) } else { (q.k, p.k) };
                s == v || (s + 1) % n == v
            }
            (true, true) => near(p.k, q.k, n),
        }
    };
    let mut boxes: Vec<crate::SegBox> = bands
        .iter()
        .enumerate()
        .map(|(i, b)| {
            // the band's own bounding box: across-offsets r * |normal| per axis
            let (dx, dy) = (b.b[0] - b.a[0], b.b[1] - b.a[1]);
            let l = (dx * dx + dy * dy).sqrt().max(f64::MIN_POSITIVE);
            let (px, py) = (r * (dy / l).abs(), r * (dx / l).abs());
            crate::SegBox {
                x0: b.a[0].min(b.b[0]) - px,
                x1: b.a[0].max(b.b[0]) + px,
                y0: b.a[1].min(b.b[1]) - py,
                y1: b.a[1].max(b.b[1]) + py,
                id: i as u32,
            }
        })
        .collect();
    crate::sweep_pairs(&mut boxes, MAX_OVERLAP_PAIRS, |i, j| {
        let (p, q) = (&bands[i as usize], &bands[j as usize]);
        let hit = !shares_vertex(p, q) && bands_overlap(p, q, r);
        let g = group_of[p.piece as usize];
        if hit && g == group_of[q.piece as usize] {
            per_group[g as usize] += 1;
        }
        hit
    })
}

struct Piece {
    pts: Vec<[f64; 2]>,
    closed: bool,
    start: Cap,
    end: Cap,
}

fn pattern(s: &Stroke<'_>) -> Result<Option<Vec<f64>>, Error> {
    let w = s.width as f64;
    let base: &[f32] = match s.dash_style {
        1 => &[2.0, 2.0],
        2 => &[0.0, 2.0],
        3 => &[2.0, 2.0, 0.0, 2.0],
        4 => &[2.0, 2.0, 0.0, 2.0, 0.0, 2.0],
        5 => {
            if s.dashes.len() > MAX_DASHES {
                return Err(Error::TooLarge);
            }
            if s.dashes.iter().any(|d| !d.is_finite() || *d < 0.0) {
                return Err(Error::InvalidArg);
            }
            s.dashes
        }
        _ => return Ok(None),
    };
    let mut p: Vec<f64> = base.iter().map(|&d| d as f64 * w).collect();
    // An odd count repeats once more so on/off alternate (as SVG and D2D do).
    if p.len() % 2 == 1 {
        p.extend_from_within(..);
    }
    let total: f64 = p.iter().sum();
    if p.is_empty()
        || total.partial_cmp(&0.0) != Some(core::cmp::Ordering::Greater)
        || !total.is_finite()
    {
        return Ok(None);
    }
    Ok(Some(p))
}

/// Split one figure (at least two points) into dashes.
fn dash(
    pts: &[[f64; 2]],
    closed: bool,
    pat: &[f64],
    offset: f64,
    s: &Stroke<'_>,
    out: &mut Vec<Piece>,
    steps: &mut usize,
) -> Result<(), Error> {
    let total: f64 = pat.iter().sum();
    // Where the figure starts in the pattern: entry `idx`, `left` of it to go.
    let mut phase = offset.rem_euclid(total);
    let mut idx = 0usize;
    for _ in 0..pat.len() * 2 {
        // At an entry boundary the entry starting there applies (a dot at the figure's start).
        if phase < pat[idx] || phase == 0.0 {
            break;
        }
        phase -= pat[idx];
        idx = (idx + 1) % pat.len();
    }
    let mut left = (pat[idx] - phase).max(0.0);
    let mut on = idx.is_multiple_of(2);
    // The dash being built, and whether it began at the figure's first point (start cap).
    let mut cur: Vec<[f64; 2]> = Vec::new();
    let mut at_origin = on;
    if on {
        cur.push(pts[0]);
    }
    let mut emit = |cur: &mut Vec<[f64; 2]>, at_origin: bool, last: bool| -> Result<(), Error> {
        let start = if at_origin && !closed {
            s.start_cap
        } else {
            s.dash_cap
        };
        let end = if last && !closed {
            s.end_cap
        } else {
            s.dash_cap
        };
        let mut pts = core::mem::take(cur);
        pts.dedup();
        if pts.len() == 1 {
            if start == Cap::Flat && end == Cap::Flat {
                return Ok(());
            }
            // A zero-length dash (a dot): its caps only.
            let p = pts[0];
            pts.push([p[0] + s.width as f64 * 1e-4, p[1]]);
        }
        if out.len() >= MAX_PIECES {
            return Err(Error::TooLarge);
        }
        out.push(Piece {
            pts,
            closed: false,
            start,
            end,
        });
        Ok(())
    };
    let n = pts.len();
    let segs = if closed { n } else { n - 1 };
    for i in 0..segs {
        let a = pts[i];
        let b = pts[(i + 1) % n];
        let len = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
        let mut t = 0.0;
        while len - t > left {
            // Bounds the walk when the dashes are tiny next to the figures (one step per entry).
            *steps += 1;
            if *steps > MAX_STEPS {
                return Err(Error::TooLarge);
            }
            t += left;
            let f = t / len;
            let p = [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f];
            if on {
                cur.push(p);
                emit(&mut cur, at_origin, false)?;
            } else {
                cur.clear();
                cur.push(p);
            }
            at_origin = false;
            on = !on;
            idx = (idx + 1) % pat.len();
            left = pat[idx];
        }
        left -= len - t;
        if on {
            cur.push(b);
        }
    }
    if on && !cur.is_empty() {
        emit(&mut cur, at_origin, true)?;
    }
    Ok(())
}

/// An angle for i_overlay's integer stroker, clamped as its float styles clamp (0.01 pi ..).
fn angle(radians: f64, max: f64) -> Angle {
    let a = radians.clamp(0.01 * core::f64::consts::PI, max);
    Angle::from_radians(a).unwrap_or(Angle::from_bits(1 << 22))
}

/// Arc steps of `arc` radians (round caps and joins; at most 45 degrees a step).
fn arc_options(arc: f64) -> ArcOptions {
    ArcOptions {
        max_step: angle(arc, 0.25 * core::f64::consts::PI),
        ..ArcOptions::default()
    }
}

/// `ir`: the stroke's radius in grid units (a triangle cap's tip is one radius out).
fn cap(c: Cap, arc: f64, ir: i32) -> IntLineCap<i32> {
    match c {
        Cap::Flat => IntLineCap::Butt,
        Cap::Square => IntLineCap::Square,
        Cap::Round => IntLineCap::Round(arc_options(arc)),
        Cap::Triangle => IntLineCap::Custom(Rc::from(vec![IntPoint::new(ir, 0)])),
    }
}

/// Widen `f` (closed[i]: figure i ends D2D1_FIGURE_END_CLOSED) with stroke `s`; `tolerance` sets
/// the arc segments of round caps and joins.
pub fn widen(
    f: &Figures<'_>,
    closed: &[bool],
    s: &Stroke<'_>,
    tolerance: f32,
) -> Result<Output, Error> {
    crate::validate(f)?;
    if closed.len() != f.lens.len() {
        return Err(Error::InvalidArg);
    }
    if !s.width.is_finite() || !s.dash_offset.is_finite() || s.miter_limit.is_nan() {
        return Err(Error::InvalidArg);
    }
    let mut pat = pattern(s)?;
    if s.width.partial_cmp(&0.0) != Some(core::cmp::Ordering::Greater) || f.points.is_empty() {
        return Ok(Output::default());
    }
    let w = s.width as f64;
    let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for p in f.points {
        x0 = x0.min(p[0] as f64);
        y0 = y0.min(p[1] as f64);
        x1 = x1.max(p[0] as f64);
        y1 = y1.max(p[1] as f64);
    }
    let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
    let limit = (s.miter_limit as f64).clamp(1.0, 1.0e4);
    let pad = w * 0.5 * limit.max(1.5) + w;
    let half = ((x1 - x0) * 0.5).max((y1 - y0) * 0.5) + pad;
    let k = (SLIMIT / half).log2().floor().clamp(-1000.0, 1000.0) as i32;
    let mut scale = 2f64.powi(k);
    while half * scale > SLIMIT {
        scale *= 0.5;
    }
    // A stroke under a few grid units next to the geometry's extent covers no measurable area.
    if w * 0.5 * scale < 2.0 {
        return Ok(Output::default());
    }

    // A dash period under one grid unit is not resolvable on the grid: it strokes as solid.
    if pat
        .as_ref()
        .is_some_and(|p| p.iter().sum::<f64>() * scale < 1.0)
    {
        pat = None;
    }

    // Figures, centred, without repeated points.
    let mut steps = 0usize;
    let mut pieces: Vec<Piece> = Vec::new();
    let mut at = 0usize;
    for (fi, &n) in f.lens.iter().enumerate() {
        let run = &f.points[at..at + n as usize];
        at += n as usize;
        let mut pts: Vec<[f64; 2]> = run
            .iter()
            .map(|p| [p[0] as f64 - cx, p[1] as f64 - cy])
            .collect();
        pts.dedup();
        let mut is_closed = closed[fi];
        if is_closed {
            while pts.len() > 1 && pts.first() == pts.last() {
                pts.pop();
            }
            if pts.len() < 3 {
                // A closed figure of one or two points strokes like the open segment back and forth.
                is_closed = false;
            }
        }
        if pts.is_empty() {
            continue;
        }
        match &pat {
            Some(p) if pts.len() >= 2 => dash(
                &pts,
                is_closed,
                p,
                s.dash_offset as f64 * w,
                s,
                &mut pieces,
                &mut steps,
            )?,
            _ => {
                if pts.len() == 1 {
                    if s.start_cap == Cap::Flat && s.end_cap == Cap::Flat {
                        continue;
                    }
                    let p = pts[0];
                    pts.push([p[0] + w * 1e-4, p[1]]);
                }
                if pieces.len() >= MAX_PIECES {
                    return Err(Error::TooLarge);
                }
                pieces.push(Piece {
                    pts,
                    closed: is_closed,
                    start: s.start_cap,
                    end: s.end_cap,
                });
            }
        }
    }

    // Round caps and joins: segments within the flattening tolerance of the arc.
    let r = w * 0.5;
    let tol = if tolerance > 0.0 && tolerance.is_finite() {
        tolerance as f64
    } else {
        0.25
    };
    let arc = (2.0 * (1.0 - (tol / r).min(1.0)).acos()).clamp(0.02, 0.5);
    let join = match s.join {
        Join::Bevel => IntLineJoin::Bevel,
        Join::Round => IntLineJoin::Round(arc_options(arc)),
        // Miters: bevelled by the stroker, the corner beyond the bevel added by [`miter_corner`]
        // (i_overlay only clips, and caps the limit at about 23 through its 5-degree minimum).
        _ => IntLineJoin::Bevel,
    };

    // The stroker's output, bounded before it runs (it allocates it whole, and it and the union
    // cost about 0.7 us an edge on M2): each segment gives its two offset sides, each vertex a
    // join (round: up to half a circle of `arc` steps; plus the inner side's points), each open
    // end a cap. The same pass models i_overlay's split ([`crate::SweepCost`]) to pick the sweep
    // axis: a tall stroke (a vertical dashed line with round caps) is swept along y.
    let round = (core::f64::consts::PI / arc).ceil() as usize + 1;
    let miter = matches!(s.join, Join::Miter | Join::MiterOrBevel) && limit > 1.0;
    // A join's edges and reach: i_overlay's stroker joins the two offset sides on the outer side
    // (a round join: about one edge per `arc` of the turn, so one or two on smooth ink; a miter:
    // its spike, up to r / sin(theta / 2) out) and adds two edges across the stroke, from the
    // inner offset points to the vertex (mesh/int/stroke/builder_join.rs).
    let join_edges = |a: [f64; 2], o: [f64; 2], b: [f64; 2]| -> (usize, f64) {
        let (u, w) = ([o[0] - a[0], o[1] - a[1]], [b[0] - o[0], b[1] - o[1]]);
        let l = ((u[0] * u[0] + u[1] * u[1]) * (w[0] * w[0] + w[1] * w[1])).sqrt();
        // the turn: 0 straight on, pi straight back
        let turn = if l > 0.0 {
            ((u[0] * w[0] + u[1] * w[1]) / l).clamp(-1.0, 1.0).acos()
        } else {
            core::f64::consts::PI
        };
        match s.join {
            Join::Round => (2 + (turn / arc).ceil() as usize + 1, r),
            _ if miter => {
                // interior angle pi - turn; the spike is cut at the limit (bevel)
                let sin_half = ((core::f64::consts::PI - turn) * 0.5).sin();
                let reach = if sin_half * limit >= 1.0 {
                    r / sin_half
                } else {
                    r
                };
                (2 + 3, reach)
            }
            _ => (2 + 2, r),
        }
    };
    let cap_edges = |c: Cap| match c {
        Cap::Round => round,
        Cap::Square => 3,
        Cap::Triangle => 2,
        Cap::Flat => 1,
    };
    // i_overlay's stroker unions each (closed, start cap, end cap) group on its own, with that
    // group's extent (review d2d-geom M1: a wide decoy group must not hide a tall one): one cost
    // model, and one sweep axis, per group; the final union of all groups has its own.
    pieces.sort_by_key(|p| (p.closed, p.start as u8, p.end as u8));
    let key_of = |p: &Piece| (p.closed, p.start, p.end);
    // (first piece, end, cost) per group
    let mut groups: Vec<(usize, usize, crate::SweepCost)> = Vec::new();
    let mut all = crate::SweepCost::new();
    let mut estimate = 0usize;
    let mut i = 0;
    while i < pieces.len() {
        let first = i;
        let mut cost = crate::SweepCost::new();
        while i < pieces.len() && key_of(&pieces[i]) == key_of(&pieces[first]) {
            let p = &pieces[i];
            i += 1;
            let n = p.pts.len();
            let segs = if p.closed { n } else { n - 1 };
            for k in 0..segs {
                let (a, b) = (p.pts[k], p.pts[(k + 1) % n]);
                cost.edge(a, b);
                cost.edge(a, b);
            }
            estimate = estimate.saturating_add(segs * 2);
            for (v, &c) in p.pts.iter().enumerate() {
                let e = if !p.closed && (v == 0 || v + 1 == n) {
                    let e = cap_edges(if v == 0 { p.start } else { p.end });
                    cost.blob(c, r * 1.5, e);
                    e
                } else {
                    let (e, reach) = join_edges(p.pts[(v + n - 1) % n], c, p.pts[(v + 1) % n]);
                    cost.blob(c, reach, e);
                    e
                };
                estimate = estimate.saturating_add(e);
            }
            // the stroker allocates its whole output; plain strokes' volume cap
            if estimate > MAX_PLAIN_EDGES {
                return Err(Error::TooLarge);
            }
        }
        all.merge(&cost);
        groups.push((first, i, cost));
    }
    let swap = all.transpose()?;
    let mut heavy = all.fragments_on(swap) > 2.0 * all.count();
    let mut axes: Vec<bool> = Vec::with_capacity(groups.len());
    for (_, _, cost) in &groups {
        let gs = cost.transpose()?;
        heavy |= cost.fragments_on(gs) > 2.0 * cost.count();
        axes.push(gs);
    }
    // Volume (review d2d-geom M2): plain strokes get 2^20 edges (a 43k-point chart line widens,
    // as on Windows) and rely on the split model and the overlap budget for time; dashed strokes
    // and strokes the split cuts up are held to the stricter edge cap.
    if (pat.is_some() || heavy) && estimate > MAX_WIDEN_EDGES {
        return Err(Error::TooLarge);
    }
    if swap {
        for p in &mut pieces {
            for q in &mut p.pts {
                *q = [q[1], q[0]];
            }
        }
    }
    // The stroker and the final union sweep every crossing of the offset outlines: bound the
    // overlapping segment pairs first (review d2d3 M1, a 500k-point zig-zag at width 1000).
    let mut group_of = vec![0u32; pieces.len()];
    for (g, &(first, end, _)) in groups.iter().enumerate() {
        group_of[first..end].fill(g as u32);
    }
    let mut per_group = vec![0usize; groups.len()];
    let overlaps = overlap_budget(
        &pieces,
        r,
        if miter { limit } else { 1.0 },
        &group_of,
        &mut per_group,
    )?;
    // two offset sides crossing two: a union's split sees about four more segments a pair (the
    // group's own stroker union for pairs within a group, the final union for all of them); the
    // groups' cuts share one budget (review d2d-geom2 L: each alone made (groups + 1) x 2^21)
    let mut excess = 0.0;
    for ((_, _, cost), (&gs, &k)) in groups.iter_mut().zip(axes.iter().zip(&per_group)) {
        cost.segments(4 * k);
        excess += cost.excess(gs);
    }
    if excess > crate::MAX_FRAGMENTS {
        return Err(Error::TooLarge);
    }
    all.segments(4 * overlaps);
    all.check(swap)?;

    let mut quantised: Vec<Vec<IntPoint<i32>>> = Vec::new();
    let mut total = 0usize;
    // The pieces go to i_overlay's integer stroker on our grid (scale `scale`, origin the centre):
    // its float front end builds its own grid from the float width with a 10% margin, which the
    // integer radius it strokes with (3.5 rounds to 4) and a clipped miter (limit x radius) can
    // overrun at a few grid units of radius (fuzz d2dgeom_abi crash-eeeab513).
    // `half * scale` <= SLIMIT keeps every coordinate two bits inside the stroker's range.
    let ir = (r * scale).round() as i32;
    let qs = |v: f64| (v * scale).round() as i32;
    if miter {
        // in the final union's orientation, counter-clockwise like the stroker's outer contours
        let clip = s.join == Join::Miter;
        let mut poly: Vec<[f64; 2]> = Vec::with_capacity(5);
        for p in &pieces {
            let n = p.pts.len();
            if n < 3 {
                continue;
            }
            for v in 0..n {
                if !p.closed && (v == 0 || v + 1 == n) {
                    continue;
                }
                let (a, o, b) = (p.pts[(v + n - 1) % n], p.pts[v], p.pts[(v + 1) % n]);
                if !miter_corner(a, o, b, r, limit, clip, &mut poly) {
                    continue;
                }
                total += poly.len();
                if total > MAX_POINTS {
                    return Err(Error::TooLarge);
                }
                quantised.push(
                    poly.iter()
                        .map(|q| IntPoint::new(qs(q[0]), qs(q[1])))
                        .collect(),
                );
            }
        }
    }
    let style = IntStrokeStyle::new(ir.saturating_mul(2)).line_join(join);
    let mut group: Vec<Vec<IntPoint<i32>>> = Vec::new();
    for (&(first, end, _), &gs) in groups.iter().zip(&axes) {
        // pieces are in the final union's orientation; `flip`: this group sweeps the other way
        let flip = gs != swap;
        let key = key_of(&pieces[first]);
        group.clear();
        for p in &mut pieces[first..end] {
            let pts = core::mem::take(&mut p.pts);
            group.push(
                pts.iter()
                    .map(|q| {
                        if flip {
                            IntPoint::new(qs(q[1]), qs(q[0]))
                        } else {
                            IntPoint::new(qs(q[0]), qs(q[1]))
                        }
                    })
                    .collect(),
            );
        }
        let style = style
            .clone()
            .start_cap(cap(key.1, arc, ir))
            .end_cap(cap(key.2, arc, ir));
        group.validate_stroke(&style).map_err(|_| Error::TooLarge)?;
        let shapes = group.stroke(&style, key.0).map_err(|_| Error::InvalidArg)?;
        for shape in shapes {
            for c in shape {
                total += c.len();
                if total > MAX_POINTS {
                    return Err(Error::TooLarge);
                }
                let to_final = |p: &IntPoint<i32>| {
                    if flip { IntPoint::new(p.y, p.x) } else { *p }
                };
                // a flipped group is mirrored back: reversed, its contours keep their orientation
                quantised.push(if flip {
                    c.iter().rev().map(to_final).collect()
                } else {
                    c.iter().map(to_final).collect()
                });
            }
        }
    }
    let mut ov = Overlay::<i32>::new(total);
    for c in &quantised {
        ov.add_contour(c, ShapeType::Subject);
    }
    let shapes = ov.overlay(OverlayRule::Subject, FillRule::NonZero);
    let mut out = Output::default();
    let mut exact: Vec<[f64; 2]> = Vec::new();
    for shape in &shapes {
        for (ci, c) in shape.iter().enumerate() {
            if out.points.len() + c.len() > MAX_POINTS {
                return Err(Error::TooLarge);
            }
            out.lens.push(c.len() as u32);
            let back = |q: &IntPoint<i32>| {
                let (x, y) = if swap { (q.y, q.x) } else { (q.x, q.y) };
                [cx + x as f64 / scale, cy + y as f64 / scale]
            };
            // transposed pieces are mirrored: reversed, the contours keep their orientation
            exact.clear();
            if swap {
                exact.extend(c.iter().rev().map(back));
            } else {
                exact.extend(c.iter().map(back));
            }
            // shape[0] is the outer contour, the rest are its holes
            to_f32(&exact, ci == 0, &mut out.points);
        }
    }
    Ok(out)
}

/// D2D's miter at vertex `o` (from `a`, on to `b`) beyond the bevel, as a counter-clockwise
/// polygon in `out`: the full corner when its tip is within `limit` half widths of `o`; past it,
/// clipped square to the bisector at `limit * r` (`clip`, D2D1_LINE_JOIN_MITER) or nothing
/// (D2D1_LINE_JOIN_MITER_OR_BEVEL). False when there is no corner (straight on, straight back,
/// a zero-length side, or bevelled).
fn miter_corner(
    a: [f64; 2],
    o: [f64; 2],
    b: [f64; 2],
    r: f64,
    limit: f64,
    clip: bool,
    out: &mut Vec<[f64; 2]>,
) -> bool {
    out.clear();
    let (ux, uy) = (o[0] - a[0], o[1] - a[1]);
    let (wx, wy) = (b[0] - o[0], b[1] - o[1]);
    let (lu, lw) = ((ux * ux + uy * uy).sqrt(), (wx * wx + wy * wy).sqrt());
    if lu == 0.0 || lw == 0.0 {
        return false;
    }
    let (u, w) = ([ux / lu, uy / lu], [wx / lw, wy / lw]);
    let cross = u[0] * w[1] - u[1] * w[0];
    if cross.abs() < 1e-12 {
        return false;
    }
    // the outer side: right of the path on a left turn, left on a right turn
    let side = if cross > 0.0 { 1.0 } else { -1.0 };
    let n1 = [u[1] * side, -u[0] * side];
    let n2 = [w[1] * side, -w[0] * side];
    let pa = [o[0] + n1[0] * r, o[1] + n1[1] * r];
    let pb = [o[0] + n2[0] * r, o[1] + n2[1] * r];
    // cos(phi / 2) for the turn phi between the normals; the tip is r / cos(phi / 2) out
    let (bx, by) = (n1[0] + n2[0], n1[1] + n2[1]);
    let bl = (bx * bx + by * by).sqrt();
    if bl == 0.0 {
        return false;
    }
    let c = bl * 0.5;
    let bis = [bx / bl, by / bl];
    let reach = 1.0 / c;
    if reach <= limit {
        let t = [o[0] + bis[0] * r * reach, o[1] + bis[1] * r * reach];
        out.extend_from_slice(&[o, pa, t, pb]);
    } else if clip && limit > c {
        // pa and pb are r * c along the bisector; the tip is at r / c
        let f = (limit - c) / (reach - c);
        let t = [o[0] + bis[0] * r * reach, o[1] + bis[1] * r * reach];
        let qa = [pa[0] + (t[0] - pa[0]) * f, pa[1] + (t[1] - pa[1]) * f];
        let qb = [pb[0] + (t[0] - pb[0]) * f, pb[1] + (t[1] - pb[1]) * f];
        out.extend_from_slice(&[o, pa, qa, qb, pb]);
    } else {
        return false;
    }
    if area2(out) < 0.0 {
        out.reverse();
    }
    true
}

/// Twice the signed area of a closed contour, taken about its first point (absolute cross
/// products at 1e9 are ~1e18, where f64 steps by 128: the area of a dot would be noise).
fn area2<T: Copy + Into<f64>>(c: &[[T; 2]]) -> f64 {
    let Some(&o) = c.first() else {
        return 0.0;
    };
    let (ox, oy) = (o[0].into(), o[1].into());
    let rel = |p: [T; 2]| (p[0].into() - ox, p[1].into() - oy);
    let n = c.len();
    let mut a = 0.0;
    for i in 1..n.saturating_sub(1) {
        let ((px, py), (qx, qy)) = (rel(c[i]), rel(c[i + 1]));
        a += px * qy - qx * py;
    }
    a
}

/// Append contour `c` (exact, f64) as f32 points. Far from the origin the f32 spacing can reach a
/// stroke's width (4 at 5e7, 64 at 1e9): nearest rounding then folds a dot or a thin cap onto
/// one lattice line and it vanishes (d2d-dot-bigcoord). An outer contour that loses more than
/// half its area that way is rounded away from its centre instead, to the enclosing f32 cell,
/// so the ink stays visible; holes keep nearest rounding (a collapsed hole only adds ink).
/// Contours that survive nearest rounding (every ordinary coordinate) are unchanged.
fn to_f32(c: &[[f64; 2]], outer: bool, out: &mut Vec<[f32; 2]>) {
    // A stroke wider than the f32 range reaches past it (fuzz d2dgeom_abi crash-a37d8a16: width
    // 6.7e37, miter limit 18.5): saturate at f32::MAX, not infinity.
    let lim = f32::MAX as f64;
    let sat = |v: f64| v.clamp(-lim, lim);
    let at = out.len();
    out.extend(c.iter().map(|p| [sat(p[0]) as f32, sat(p[1]) as f32]));
    if !outer || c.is_empty() {
        return;
    }
    let want = area2(c).abs();
    if want == 0.0 || area2(&out[at..]).abs() >= 0.5 * want {
        return;
    }
    let n = c.len() as f64;
    let m = c
        .iter()
        .fold([0.0f64; 2], |s, p| [s[0] + p[0] / n, s[1] + p[1] / n]);
    // f32 nearest-rounded, then stepped one ulp outward when it landed on the inner side
    let away = |v: f64, centre: f64| -> f32 {
        let v = sat(v);
        let f = v as f32;
        if v > centre && (f as f64) < v {
            f.next_up()
        } else if v < centre && (f as f64) > v {
            f.next_down()
        } else {
            f
        }
    };
    for (d, p) in out[at..].iter_mut().zip(c) {
        *d = [away(p[0], m[0]), away(p[1], m[1])];
    }
}
