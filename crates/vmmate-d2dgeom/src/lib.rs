//! vmmate-d2dgeom: Direct2D geometry booleans (ID2D1Geometry::CombineWithGeometry and
//! ::Outline) on flattened figures, for Wine's d2d1 (docs/designs/d2d-effects.md section 9).
//!
//! d2d1 flattens both operands with ID2D1Geometry::Simplify(LINES) (the second operand with the
//! caller's transform; hollow figures dropped; open figures count as closed, as for filling) and
//! hands us flat arrays. We quantise both operands into one i32 grid (power-of-two scale around
//! the joint bounding box centre, so the inverse is exact), resolve each operand with its own fill
//! rule and run the boolean with i_overlay's exact integer predicates. The result is a set of
//! non-overlapping closed contours, holes wound opposite to their outer contour, so it fills the
//! same under ALTERNATE and WINDING.
//!
//! App data never panics this crate: non-finite coordinates, inconsistent counts and oversize
//! inputs are errors (the DLL is panic=abort).

use i_overlay::core::fill_rule::FillRule;
use i_overlay::core::overlay::{Overlay, ShapeType};
use i_overlay::core::overlay_rule::OverlayRule;
use i_overlay::i_float::int::point::IntPoint;

pub mod abi;
pub mod widen;

/// D2D1_FILL_MODE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FillMode {
    /// D2D1_FILL_MODE_ALTERNATE (0): even-odd.
    Alternate,
    /// D2D1_FILL_MODE_WINDING (1): non-zero.
    Winding,
}

impl FillMode {
    /// From the D2D1_FILL_MODE value; anything but 1 is ALTERNATE (d2d1's own default).
    pub fn from_raw(v: u32) -> Self {
        if v == 1 {
            FillMode::Winding
        } else {
            FillMode::Alternate
        }
    }

    fn rule(self) -> FillRule {
        match self {
            FillMode::Alternate => FillRule::EvenOdd,
            FillMode::Winding => FillRule::NonZero,
        }
    }
}

/// The operation: D2D1_COMBINE_MODE values 0-3, then Outline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    /// D2D1_COMBINE_MODE_UNION.
    Union,
    /// D2D1_COMBINE_MODE_INTERSECT.
    Intersect,
    /// D2D1_COMBINE_MODE_XOR.
    Xor,
    /// D2D1_COMBINE_MODE_EXCLUDE: the first operand minus the second.
    Exclude,
    /// ID2D1Geometry::Outline: the first operand alone, without self-overlap.
    Outline,
}

impl Op {
    /// From the ABI value (D2D1_COMBINE_MODE, or 4 for Outline).
    pub fn from_raw(v: u32) -> Option<Self> {
        Some(match v {
            0 => Op::Union,
            1 => Op::Intersect,
            2 => Op::Xor,
            3 => Op::Exclude,
            4 => Op::Outline,
            _ => return None,
        })
    }
}

/// One operand: figures as runs of points (`lens[i]` points each, in order).
#[derive(Debug, Clone, Copy)]
pub struct Figures<'a> {
    pub points: &'a [[f32; 2]],
    pub lens: &'a [u32],
    pub fill: FillMode,
}

/// The result: closed figures, `lens[i]` points each (the closing edge is implicit).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Output {
    pub points: Vec<[f32; 2]>,
    pub lens: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// Counts disagree, a coordinate is NaN or infinite, or the operation is unknown.
    InvalidArg,
    /// More than [`MAX_POINTS`] points in or out.
    TooLarge,
}

/// Input and output cap, points per call (each operand and the result): a flattened geometry of
/// this size is already far beyond what any app draws, and bounds the work and memory per call.
pub const MAX_POINTS: usize = 1 << 22;

/// CombineWithGeometry's budget, input points of both operands together: the sweep is
/// O((n + k) log n), and crossing edges k can grow as n^2 on adversarial figures, so the boolean
/// and Outline (self-crossings) take far fewer points than [`MAX_POINTS`].
pub const MAX_COMBINE_POINTS: usize = 1 << 19;

/// Box pairs the crossing sweeps ([`sweep_pairs`]) examine per call: x-overlapping boxes (or,
/// on the grid, boxes sharing a cell), a few ns each, so the check itself stays under about 0.3 s.
pub(crate) const MAX_SWEEP_STEPS: usize = 1 << 27;
/// Crossing segment pairs per CombineWithGeometry / Outline call (each about 1 us in i_overlay's
/// sweep, measured on M2 release).
pub(crate) const MAX_CROSSINGS: usize = 1 << 21;

/// Column fragments i_overlay's split may cut beyond the segments per call (see [`SweepCost`]):
/// about 90 ns each on M2 release (fuzz d2d3: 11M fragments took 1 s), so the excess over the
/// plain sweep stays near 0.2 s.
pub(crate) const MAX_FRAGMENTS: f64 = (1u32 << 21) as f64;

/// i_overlay's segment count above which its split cuts segments at column borders
/// (`Solver::MIN_FRAGMENT_COUNT`, i_overlay 9.1); below it the split is a tree sweep.
const FRAGMENT_SPLIT_MIN: f64 = 32_000.0;

/// The cost model of i_overlay 9.1's segment split (split/grid_layout.rs, solver_fragment.rs),
/// per sweep axis. Above [`FRAGMENT_SPLIT_MIN`] segments it bins them into columns of width
/// 2^(ilog2(extent) - ilog2(n) / 2) along x, i.e. between sqrt(n) and 2 sqrt(n) columns over the
/// joint extent, and cuts every segment into one fragment per column it spans. That is linear
/// when the geometry is wide (short edges, each in one column) and n * sqrt(n) when it is tall
/// and narrow with edges across its width (fuzz d2d3: the round caps of a vertically dashed line,
/// 11M fragments for 335k edges, while the same line horizontal makes 340k). Fragments along an
/// axis are at most n + sum(|edge extent|) / column width; the call sweeps along the cheaper axis
/// (callers transpose x and y for [`SweepCost::transpose`]) and is refused when the cuts add more
/// than [`MAX_FRAGMENTS`]. Units do not matter (the ratio of extents does).
#[derive(Debug, Clone, Copy)]
pub(crate) struct SweepCost {
    n: f64,
    ext: [f64; 2],
    lo: [f64; 2],
    hi: [f64; 2],
}

impl SweepCost {
    pub(crate) fn new() -> Self {
        SweepCost {
            n: 0.0,
            ext: [0.0; 2],
            lo: [f64::MAX; 2],
            hi: [f64::MIN; 2],
        }
    }

    fn cover(&mut self, p: [f64; 2], r: f64) {
        for ((lo, hi), v) in self.lo.iter_mut().zip(&mut self.hi).zip(p) {
            *lo = lo.min(v - r);
            *hi = hi.max(v + r);
        }
    }

    /// One straight edge.
    pub(crate) fn edge(&mut self, a: [f64; 2], b: [f64; 2]) {
        self.n += 1.0;
        for k in 0..2 {
            self.ext[k] += (b[k] - a[k]).abs();
        }
        self.cover(a, 0.0);
        self.cover(b, 0.0);
    }

    /// `edges` edges within `r` of `c` (a join or cap: an arc of at most half a circle, whose
    /// extent along either axis is at most 2r).
    pub(crate) fn blob(&mut self, c: [f64; 2], r: f64, edges: usize) {
        self.n += edges as f64;
        for k in 0..2 {
            self.ext[k] += 2.0 * r;
        }
        self.cover(c, r);
    }

    /// Edge extent along `axis` over the geometry's extent: the columns an edge spans on average,
    /// per column of the whole width.
    fn spread(&self, axis: usize) -> f64 {
        let d = self.hi[axis] - self.lo[axis];
        if d > 0.0 { self.ext[axis] / d } else { 0.0 }
    }

    /// Fragments when sweeping along `axis` (0 = x).
    fn fragments(&self, axis: usize) -> f64 {
        if self.n <= FRAGMENT_SPLIT_MIN {
            return self.n;
        }
        // i_overlay's column width is at least extent / 2^(ilog2(n) / 2 + 1).
        let k = (self.n as u64).ilog2() / 2 + 1;
        self.n + self.spread(axis) * 2f64.powi(k as i32)
    }

    /// `k` more segments anywhere in the geometry (the pieces crossings cut edges into).
    pub(crate) fn segments(&mut self, k: usize) {
        self.n += k as f64;
    }

    /// The joint cost of two parts swept together (the joint extent).
    pub(crate) fn merge(&mut self, o: &SweepCost) {
        self.n += o.n;
        for k in 0..2 {
            self.ext[k] += o.ext[k];
            self.lo[k] = self.lo[k].min(o.lo[k]);
            self.hi[k] = self.hi[k].max(o.hi[k]);
        }
    }

    /// Whether to sweep along y (transpose the coordinates): the axis whose edges span fewer
    /// columns (also the shorter crossing sweep: fewer boxes overlap along it).
    pub(crate) fn axis(&self) -> bool {
        self.spread(1) < self.spread(0)
    }

    /// Fragments along the axis `swap` names (false = x).
    pub(crate) fn fragments_on(&self, swap: bool) -> f64 {
        self.fragments(usize::from(swap))
    }

    /// `TooLarge` when the split along `swap` cuts more than [`MAX_FRAGMENTS`] fragments beyond
    /// the segments themselves (their volume is the callers' budget: point and edge caps).
    pub(crate) fn check(&self, swap: bool) -> Result<(), Error> {
        if self.excess(swap) > MAX_FRAGMENTS {
            return Err(Error::TooLarge);
        }
        Ok(())
    }

    /// [`Self::axis`], refused by [`Self::check`].
    pub(crate) fn transpose(&self) -> Result<bool, Error> {
        let swap = self.axis();
        self.check(swap)?;
        Ok(swap)
    }

    /// Fragments the split along `swap` cuts beyond the segments.
    pub(crate) fn excess(&self, swap: bool) -> f64 {
        self.fragments_on(swap) - self.n
    }

    /// Segments in the model.
    pub(crate) fn count(&self) -> f64 {
        self.n
    }
}

/// A segment's bounding box for [`sweep_pairs`]; `id` indexes the caller's element table.
#[derive(Clone, Copy)]
pub(crate) struct SegBox {
    pub x0: f64,
    pub x1: f64,
    pub y0: f64,
    pub y1: f64,
    pub id: u32,
}

/// Counts the box pairs for which `hit` holds (boxes overlapping on both axes, closed
/// intervals); `TooLarge` once more than `max_pairs` hit or the enumeration would examine more
/// than [`MAX_SWEEP_STEPS`] pairs. Bounded by both budgets plus the sort, whatever the input.
/// Returns the count.
///
/// Two strategies, chosen before `hit` is first called (callers' `hit` has side effects, so a
/// call never restarts): the x-overlapping pairs are counted exactly first (sorted by x0, one
/// binary search per box). Within [`MAX_SWEEP_STEPS`]: the sort-and-sweep along x, as before
/// flip-blockers. Above: a uniform grid ([`grid_pairs`]), which only pairs boxes sharing a cell,
/// so a tall stack crossing a wide one (every box overlaps half the others along either axis, but
/// few on both) is counted instead of refused.
pub(crate) fn sweep_pairs(
    boxes: &mut [SegBox],
    max_pairs: usize,
    mut hit: impl FnMut(u32, u32) -> bool,
) -> Result<usize, Error> {
    boxes.sort_unstable_by(|a, b| a.x0.total_cmp(&b.x0));
    if x_overlaps(boxes) > MAX_SWEEP_STEPS {
        return grid_pairs(boxes, max_pairs, hit);
    }
    // the step count stays as a backstop (x_overlaps is exact for NaN-free boxes)
    let (mut steps, mut pairs) = (0usize, 0usize);
    for i in 0..boxes.len() {
        let bi = boxes[i];
        for bj in &boxes[i + 1..] {
            if bj.x0 > bi.x1 {
                break;
            }
            steps += 1;
            if steps > MAX_SWEEP_STEPS {
                return Err(Error::TooLarge);
            }
            if bj.y0 <= bi.y1 && bi.y0 <= bj.y1 && hit(bi.id, bj.id) {
                pairs += 1;
                if pairs > max_pairs {
                    return Err(Error::TooLarge);
                }
            }
        }
    }
    Ok(pairs)
}

/// The pairs the x-sweep of `boxes` (sorted by x0, `total_cmp`) examines: for each box, the
/// later boxes whose x0 is at most its x1 (saturating).
fn x_overlaps(boxes: &[SegBox]) -> usize {
    let mut steps = 0usize;
    for (i, b) in boxes.iter().enumerate() {
        // the sweep breaks at the first later box with x0 > x1 (a NaN only misleads the choice:
        // both strategies keep their own step budget)
        let rest = &boxes[i + 1..];
        #[allow(
            clippy::neg_cmp_op_on_partial_ord,
            reason = "the sweep's own break test"
        )]
        let k = rest.partition_point(|o| !(o.x0 > b.x1));
        steps = steps.saturating_add(k);
    }
    steps
}

/// Cells per axis of [`grid_pairs`] at most (a million cells, 4 MiB of offsets).
const GRID_MAX_SIDE: usize = 1 << 10;
/// Box-in-cell entries of [`grid_pairs`] per call at most (32 MiB of indexes): a box spanning
/// many cells (a long diagonal) costs its cell count.
pub(crate) const MAX_GRID_ENTRIES: usize = 1 << 23;

/// [`sweep_pairs`] on a uniform grid of about sqrt(n) x sqrt(n) cells over the boxes' joint extent:
/// each box is listed in every cell it covers, the boxes of each cell are paired, and a pair is
/// counted only in the cell holding the lower corner of its overlap (max x0, max y0), which lies
/// in both boxes, so exactly once. Entries and in-cell pairs are counted before `hit` is first
/// called; above [`MAX_GRID_ENTRIES`] or [`MAX_SWEEP_STEPS`]: `TooLarge`.
fn grid_pairs(
    boxes: &[SegBox],
    max_pairs: usize,
    mut hit: impl FnMut(u32, u32) -> bool,
) -> Result<usize, Error> {
    let (mut lo, mut hi) = ([f64::MAX; 2], [f64::MIN; 2]);
    for b in boxes {
        for (k, (a, z)) in [(b.x0, b.x1), (b.y0, b.y1)].into_iter().enumerate() {
            if !a.is_finite() || !z.is_finite() || a > z {
                return Err(Error::TooLarge);
            }
            lo[k] = lo[k].min(a);
            hi[k] = hi[k].max(z);
        }
    }
    let n = boxes.len();
    let side = (n as f64).sqrt().ceil().clamp(1.0, GRID_MAX_SIDE as f64) as usize;
    // per axis: cells and the scale from coordinate to cell (one cell for a flat extent)
    let axis = |k: usize| -> (usize, f64, f64) {
        let d = hi[k] - lo[k];
        if d > 0.0 && d.is_finite() {
            (side, lo[k], side as f64 / d)
        } else {
            (1, lo[k], 0.0)
        }
    };
    let (ax, ay) = (axis(0), axis(1));
    // monotone in v (so a box's cells are the range of its ends' cells) and inside 0..cells
    let cell = |a: (usize, f64, f64), v: f64| -> usize {
        let c = ((v - a.1) * a.2).floor();
        if c > 0.0 {
            (c as usize).min(a.0 - 1)
        } else {
            0
        }
    };
    let span = |b: &SegBox| {
        (
            cell(ax, b.x0),
            cell(ax, b.x1),
            cell(ay, b.y0),
            cell(ay, b.y1),
        )
    };
    let cells = ax.0 * ay.0;
    let mut count = vec![0u32; cells + 1];
    let mut entries = 0usize;
    for b in boxes {
        let (cx0, cx1, cy0, cy1) = span(b);
        entries = entries.saturating_add((cx1 - cx0 + 1).saturating_mul(cy1 - cy0 + 1));
        if entries > MAX_GRID_ENTRIES {
            return Err(Error::TooLarge);
        }
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                count[cy * ax.0 + cx] += 1;
            }
        }
    }
    // u64: a cell's pair count overflows a 32-bit usize
    let mut steps = 0u64;
    for &c in &count {
        let c = u64::from(c);
        steps = steps.saturating_add(c * c.saturating_sub(1) / 2);
    }
    if steps > MAX_SWEEP_STEPS as u64 {
        return Err(Error::TooLarge);
    }
    // offsets (exclusive prefix sums), then the entries (box indexes into `boxes`)
    let mut at = 0u32;
    for c in &mut count {
        let k = *c;
        *c = at;
        at += k;
    }
    let mut fill = count.clone();
    let mut list = vec![0u32; entries];
    for (i, b) in boxes.iter().enumerate() {
        let (cx0, cx1, cy0, cy1) = span(b);
        for cy in cy0..=cy1 {
            for cx in cx0..=cx1 {
                let c = cy * ax.0 + cx;
                list[fill[c] as usize] = i as u32;
                fill[c] += 1;
            }
        }
    }
    let mut pairs = 0usize;
    for c in 0..cells {
        let here = &list[count[c] as usize..count[c + 1] as usize];
        for (k, &i) in here.iter().enumerate() {
            let bi = &boxes[i as usize];
            for &j in &here[k + 1..] {
                let bj = &boxes[j as usize];
                if !(bj.x0 <= bi.x1 && bi.x0 <= bj.x1 && bj.y0 <= bi.y1 && bi.y0 <= bj.y1) {
                    continue;
                }
                let corner = cell(ay, bi.y0.max(bj.y0)) * ax.0 + cell(ax, bi.x0.max(bj.x0));
                if corner != c {
                    continue;
                }
                if hit(bi.id, bj.id) {
                    pairs += 1;
                    if pairs > max_pairs {
                        return Err(Error::TooLarge);
                    }
                }
            }
        }
    }
    Ok(pairs)
}

fn orient(a: [f64; 2], b: [f64; 2], c: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])
}

/// Segments ab and cd cross or touch (collinear overlaps count: they cost the sweep too).
fn segments_meet(a: [f64; 2], b: [f64; 2], c: [f64; 2], d: [f64; 2]) -> bool {
    let (d1, d2) = (orient(a, b, c), orient(a, b, d));
    let (d3, d4) = (orient(c, d, a), orient(c, d, b));
    if d1 == 0.0 && d2 == 0.0 {
        // collinear: their boxes already overlap (sweep_pairs checked)
        return true;
    }
    d1 * d2 <= 0.0 && d3 * d4 <= 0.0
}

/// Review d2d3: the boolean sweep's crossings grow as n^2 on adversarial figures (two combs):
/// count the crossing segment pairs of all operands first, bounded by [`MAX_CROSSINGS`].
/// Consecutive segments of one figure meet at their shared point and are not counted.
/// Also picks the sweep axis ([`SweepCost`]): returns whether the call transposes x and y; the
/// crossing sweep runs along that axis too.
fn crossing_budget(ops: &[Figures<'_>]) -> Result<bool, Error> {
    // (a, b, figure, segment index, segments in the figure)
    type Seg = ([f64; 2], [f64; 2], u32, u32, u32);
    let mut segs: Vec<Seg> = Vec::new();
    let mut fig = 0u32;
    for f in ops {
        let mut at = 0usize;
        for &n in f.lens {
            let run = &f.points[at..at + n as usize];
            at += n as usize;
            let m = run.len();
            if m >= 2 {
                // figures are closed for filling: m segments, the last back to the start
                for k in 0..m {
                    let p = run[k];
                    let q = run[(k + 1) % m];
                    segs.push((
                        [p[0] as f64, p[1] as f64],
                        [q[0] as f64, q[1] as f64],
                        fig,
                        k as u32,
                        m as u32,
                    ));
                }
            }
            fig += 1;
        }
    }
    let mut cost = SweepCost::new();
    for s in &segs {
        cost.edge(s.0, s.1);
    }
    let swap = cost.transpose()?;
    let (u, v) = if swap { (1, 0) } else { (0, 1) };
    let mut boxes: Vec<SegBox> = segs
        .iter()
        .enumerate()
        .map(|(i, s)| SegBox {
            x0: s.0[u].min(s.1[u]),
            x1: s.0[u].max(s.1[u]),
            y0: s.0[v].min(s.1[v]),
            y1: s.0[v].max(s.1[v]),
            id: i as u32,
        })
        .collect();
    let crossings = sweep_pairs(&mut boxes, MAX_CROSSINGS, |i, j| {
        let (p, q) = (&segs[i as usize], &segs[j as usize]);
        if p.2 == q.2 {
            let (lo, hi) = (p.3.min(q.3), p.3.max(q.3));
            if hi == lo + 1 || (lo == 0 && hi + 1 == p.4) {
                return false;
            }
        }
        segments_meet(p.0, p.1, q.0, q.1)
    })?;
    // each crossing cuts both of its segments in two (review d2d-geom L1): the split sees them
    cost.segments(2 * crossings);
    cost.check(swap)?;
    Ok(swap)
}

/// The quantised coordinate bound. i_overlay's i32 range is -2^30..2^30-1; one more bit of
/// headroom keeps rounding of the scaled centre offsets inside it.
const QLIMIT: f64 = ((1u32 << 29) - 1) as f64;

/// The common grid of both operands: q = round((p - centre) * scale), scale a power of two;
/// `swap`: x and y exchanged on the grid (the sweep runs along the geometry's y, see
/// [`SweepCost`]); the grid is square, so either orientation fits.
#[derive(Debug, Clone, Copy)]
struct Grid {
    cx: f64,
    cy: f64,
    scale: f64,
    swap: bool,
}

impl Grid {
    fn new(ops: &[Figures<'_>], swap: bool) -> Option<Self> {
        let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
        for f in ops {
            for p in f.points {
                let (x, y) = (p[0] as f64, p[1] as f64);
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
        if x0 > x1 {
            return None;
        }
        let (cx, cy) = ((x0 + x1) * 0.5, (y0 + y1) * 0.5);
        // f32 inputs: the extent is finite in f64 (at most 2 * f32::MAX).
        let half = ((x1 - x0) * 0.5).max((y1 - y0) * 0.5);
        let scale = if half > 0.0 {
            // Largest power of two with half * scale <= QLIMIT; clamped to f64's normal range.
            let k = (QLIMIT / half).log2().floor().clamp(-1000.0, 1000.0) as i32;
            let mut s = 2f64.powi(k);
            while half * s > QLIMIT {
                s *= 0.5;
            }
            s
        } else {
            1.0
        };
        Some(Grid {
            cx,
            cy,
            scale,
            swap,
        })
    }

    fn quantise(&self, p: [f32; 2]) -> IntPoint<i32> {
        let qx = ((p[0] as f64 - self.cx) * self.scale)
            .round()
            .clamp(-QLIMIT, QLIMIT);
        let qy = ((p[1] as f64 - self.cy) * self.scale)
            .round()
            .clamp(-QLIMIT, QLIMIT);
        if self.swap {
            IntPoint::new(qy as i32, qx as i32)
        } else {
            IntPoint::new(qx as i32, qy as i32)
        }
    }

    fn back(&self, q: IntPoint<i32>) -> [f32; 2] {
        let (x, y) = if self.swap { (q.y, q.x) } else { (q.x, q.y) };
        [
            (self.cx + x as f64 / self.scale) as f32,
            (self.cy + y as f64 / self.scale) as f32,
        ]
    }
}

pub(crate) fn validate(f: &Figures<'_>) -> Result<(), Error> {
    if f.points.len() > MAX_POINTS {
        return Err(Error::TooLarge);
    }
    let mut total: usize = 0;
    for &n in f.lens {
        total = total.checked_add(n as usize).ok_or(Error::InvalidArg)?;
    }
    if total != f.points.len() {
        return Err(Error::InvalidArg);
    }
    if f.points
        .iter()
        .any(|p| !p[0].is_finite() || !p[1].is_finite())
    {
        return Err(Error::InvalidArg);
    }
    Ok(())
}

/// The figures of one operand on the grid; figures under 3 distinct points have no area.
fn contours(f: &Figures<'_>, g: &Grid) -> Vec<Vec<IntPoint<i32>>> {
    let mut out = Vec::with_capacity(f.lens.len());
    let mut at = 0usize;
    for &n in f.lens {
        let run = &f.points[at..at + n as usize];
        at += n as usize;
        let mut c: Vec<IntPoint<i32>> = Vec::with_capacity(run.len());
        for &p in run {
            let q = g.quantise(p);
            if c.last() != Some(&q) {
                c.push(q);
            }
        }
        while c.len() > 1 && c.first() == c.last() {
            c.pop();
        }
        if c.len() >= 3 {
            out.push(c);
        }
    }
    out
}

fn add(ov: &mut Overlay<i32>, cs: &[Vec<IntPoint<i32>>], t: ShapeType) {
    for c in cs {
        ov.add_contour(c, t);
    }
}

/// One operand resolved with its own fill rule: non-overlapping contours.
fn resolve(cs: &[Vec<IntPoint<i32>>], fill: FillMode) -> Vec<Vec<IntPoint<i32>>> {
    let mut ov = Overlay::<i32>::new(cs.iter().map(Vec::len).sum());
    add(&mut ov, cs, ShapeType::Subject);
    ov.overlay(OverlayRule::Subject, fill.rule())
        .into_iter()
        .flatten()
        .collect()
}

/// Combine `a` with `b` (`b` ignored for [`Op::Outline`]).
pub fn combine(a: &Figures<'_>, b: &Figures<'_>, op: Op) -> Result<Output, Error> {
    validate(a)?;
    let ops: &[Figures<'_>] = if op == Op::Outline {
        core::slice::from_ref(a)
    } else {
        validate(b)?;
        &[*a, *b]
    };
    if ops.iter().map(|f| f.points.len()).sum::<usize>() > MAX_COMBINE_POINTS {
        return Err(Error::TooLarge);
    }
    let swap = crossing_budget(ops)?;
    let Some(grid) = Grid::new(ops, swap) else {
        return Ok(Output::default());
    };
    let ca = contours(a, &grid);
    let shapes = if op == Op::Outline {
        let mut ov = Overlay::<i32>::new(ca.iter().map(Vec::len).sum());
        add(&mut ov, &ca, ShapeType::Subject);
        ov.overlay(OverlayRule::Subject, a.fill.rule())
    } else {
        let cb = contours(b, &grid);
        // One pass when both operands share a fill rule (i_overlay counts subject and clip
        // windings separately); else resolve the operands first and combine the
        // non-overlapping results, where every rule agrees.
        let (ca, cb, rule) = if a.fill == b.fill {
            (ca, cb, a.fill.rule())
        } else {
            (
                resolve(&ca, a.fill),
                resolve(&cb, b.fill),
                FillRule::NonZero,
            )
        };
        let mut ov = Overlay::<i32>::new(ca.iter().chain(cb.iter()).map(Vec::len).sum());
        add(&mut ov, &ca, ShapeType::Subject);
        add(&mut ov, &cb, ShapeType::Clip);
        let r = match op {
            Op::Union => OverlayRule::Union,
            Op::Intersect => OverlayRule::Intersect,
            Op::Xor => OverlayRule::Xor,
            Op::Exclude => OverlayRule::Difference,
            Op::Outline => OverlayRule::Subject,
        };
        ov.overlay(r, rule)
    };
    let mut out = Output::default();
    for shape in &shapes {
        for c in shape {
            if out.points.len() + c.len() > MAX_POINTS {
                return Err(Error::TooLarge);
            }
            out.lens.push(c.len() as u32);
            // a transposed grid mirrors the contours: reversed, they keep their orientation
            if grid.swap {
                out.points.extend(c.iter().rev().map(|&q| grid.back(q)));
            } else {
                out.points.extend(c.iter().map(|&q| grid.back(q)));
            }
        }
    }
    Ok(out)
}

/// Signed area of the output (shoelace, f64): outer contours and holes cancel correctly.
pub fn area(o: &Output) -> f64 {
    let mut at = 0usize;
    let mut sum = 0.0;
    for &n in &o.lens {
        let run = &o.points[at..at + n as usize];
        at += n as usize;
        for i in 0..run.len() {
            let p = run[i];
            let q = run[(i + 1) % run.len()];
            sum += p[0] as f64 * q[1] as f64 - q[0] as f64 * p[1] as f64;
        }
    }
    sum * 0.5
}

#[cfg(test)]
mod tests;
