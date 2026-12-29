//! vmmate-d2dgeom against a point-membership oracle. Wine's d2d1 has no
//! CombineWithGeometry (E_NOTIMPL), so there is no second implementation to diff against; the
//! oracle is the definition instead: a point is in `a op b` exactly when the operation of its
//! membership in `a` (under a's fill mode) and in `b` (under b's) says so, and the result's
//! contours do not overlap (winding 0 or +-1 everywhere: it fills the same under ALTERNATE and
//! WINDING, as the crate promises).
//!
//! Cases: 1-3 figures per operand, 3-12 points each, from shapes apps flatten (convex polygons,
//! stars that cross themselves, axis-aligned rectangles sharing edges, slivers, repeated and
//! collinear points), coordinates from -100..100 (sometimes snapped to a coarse grid so edges
//! coincide), both fill modes, all five operations. 300 sample points per case, skipped when
//! closer than 1e-3 of the extent to any edge (the integer grid moves vertices by far less).
//! A failure is minimised (figures, then points dropped while it still fails) and printed as a
//! literal for a regression test below.
//!
//! `DFZ_D2D_CASES` (default 3000) and `DFZ_D2D_SEED` (default 1) size a longer run:
//!   DFZ_D2D_CASES=200000 cargo test -p vmmate-difffuzz --release --test d2dgeom_oracle

use vmmate_d2dgeom::{Figures, FillMode, Op, combine};
use vmmate_difffuzz::{Rng, Shape, inside};

#[derive(Clone, Debug)]
struct Case {
    a: Shape,
    b: Shape,
    wa: bool,
    wb: bool,
    op: u32,
}

fn figure(r: &mut Rng, grid: bool, out: &mut Shape) {
    let n = 3 + r.below(10) as usize;
    let (cx, cy) = (r.f64_in(-60.0, 60.0), r.f64_in(-60.0, 60.0));
    let rad = r.f64_in(1.0, 50.0);
    let kind = r.below(5);
    let mut pts = Vec::with_capacity(n);
    for i in 0..n {
        let p = match kind {
            // convex, either orientation
            0 => {
                let t = i as f64 / n as f64 * std::f64::consts::TAU;
                [cx + rad * t.cos(), cy + rad * t.sin()]
            }
            // a star: crosses itself
            1 => {
                let t = (i * (n / 2).max(1)) as f64 / n as f64 * std::f64::consts::TAU;
                [cx + rad * t.cos(), cy + rad * t.sin()]
            }
            // an axis-aligned rectangle (4 points used)
            2 => {
                let (w, h) = (rad, r.f64_in(0.5, 40.0));
                [[cx, cy], [cx + w, cy], [cx + w, cy + h], [cx, cy + h]][i % 4]
            }
            // random points
            3 => [r.f64_in(-100.0, 100.0), r.f64_in(-100.0, 100.0)],
            // a sliver with a repeated point
            _ => {
                let t = i as f64 / n as f64;
                if i == 1 {
                    [cx, cy]
                } else {
                    [cx + rad * t, cy + rad * t * 0.01 * (i % 2) as f64]
                }
            }
        };
        let p = if grid {
            [(p[0] / 8.0).round() * 8.0, (p[1] / 8.0).round() * 8.0]
        } else {
            p
        };
        pts.push([p[0] as f32, p[1] as f32]);
    }
    if kind == 2 {
        pts.truncate(4);
    }
    if r.below(2) == 0 {
        pts.reverse();
    }
    out.lens.push(pts.len() as u32);
    out.points.extend(pts);
}

fn make_case(seed: u64, idx: u64) -> Case {
    let mut r = Rng::new(seed, idx);
    let grid = r.below(3) == 0;
    let mut a = Shape::default();
    let mut b = Shape::default();
    for _ in 0..1 + r.below(3) {
        figure(&mut r, grid, &mut a);
    }
    for _ in 0..1 + r.below(3) {
        figure(&mut r, grid, &mut b);
    }
    Case {
        a,
        b,
        wa: r.below(2) == 1,
        wb: r.below(2) == 1,
        op: r.below(5) as u32,
    }
}

fn want(c: &Case, p: [f64; 2]) -> bool {
    let ia = inside(c.a.winding(p), c.wa);
    let ib = inside(c.b.winding(p), c.wb);
    match c.op {
        0 => ia || ib,
        1 => ia && ib,
        2 => ia != ib,
        3 => ia && !ib,
        _ => ia,
    }
}

fn fill(w: bool) -> FillMode {
    if w {
        FillMode::Winding
    } else {
        FillMode::Alternate
    }
}

/// None when the case passes, else what failed.
fn check(c: &Case, seed: u64) -> Option<String> {
    check_as(c, c.op, seed)
}

/// `check` with the result of operation `run` held against `c.op`'s expectation (the oracle's own test).
fn check_as(c: &Case, run: u32, seed: u64) -> Option<String> {
    let fa = Figures {
        points: &c.a.points,
        lens: &c.a.lens,
        fill: fill(c.wa),
    };
    let fb = Figures {
        points: &c.b.points,
        lens: &c.b.lens,
        fill: fill(c.wb),
    };
    let out = match combine(&fa, &fb, Op::from_raw(run)?) {
        Ok(o) => o,
        Err(e) => return Some(format!("combine failed: {e:?}")),
    };
    if out.lens.iter().map(|&n| n as usize).sum::<usize>() != out.points.len() {
        return Some("output counts disagree".into());
    }
    let res = Shape {
        points: out.points,
        lens: out.lens,
    };
    let mut bb = c.a.bounds()?;
    if c.op != 4 {
        let o = c.b.bounds()?;
        bb = [
            bb[0].min(o[0]),
            bb[1].min(o[1]),
            bb[2].max(o[2]),
            bb[3].max(o[3]),
        ];
    }
    let ext = (bb[2] - bb[0]).max(bb[3] - bb[1]).max(1e-6);
    let eps = ext * 1e-3;
    let mut r = Rng::new(seed ^ 0x5eed, res.points.len() as u64);
    for _ in 0..300 {
        let p = [
            r.f64_in(bb[0] - 1.0, bb[2] + 1.0),
            r.f64_in(bb[1] - 1.0, bb[3] + 1.0),
        ];
        if c.a.edge_distance(p) < eps || c.b.edge_distance(p) < eps || res.edge_distance(p) < eps {
            continue;
        }
        let w = res.winding(p);
        if w.abs() > 1 {
            return Some(format!("result overlaps itself at {p:?}: winding {w}"));
        }
        let (got, exp) = (w != 0, want(c, p));
        if got != exp {
            return Some(format!("point {p:?}: in result {got}, expected {exp}"));
        }
    }
    None
}

/// Drops figures, then single points, while the case still fails.
fn minimise(mut c: Case, seed: u64) -> Case {
    fn without_figure(s: &Shape, f: usize) -> Shape {
        let start: usize = s.lens[..f].iter().map(|&n| n as usize).sum();
        let n = s.lens[f] as usize;
        let mut o = s.clone();
        o.points.drain(start..start + n);
        o.lens.remove(f);
        o
    }
    fn without_point(s: &Shape, i: usize) -> Option<Shape> {
        let mut at = 0usize;
        for (f, &n) in s.lens.iter().enumerate() {
            if i < at + n as usize {
                if n <= 3 {
                    return None;
                }
                let mut o = s.clone();
                o.points.remove(i);
                o.lens[f] -= 1;
                return Some(o);
            }
            at += n as usize;
        }
        None
    }
    let mut progress = true;
    while progress {
        progress = false;
        for side in 0..2 {
            let s = if side == 0 { &c.a } else { &c.b };
            let mut cands: Vec<Shape> = Vec::new();
            if s.lens.len() > 1 {
                cands.extend((0..s.lens.len()).map(|f| without_figure(s, f)));
            }
            cands.extend((0..s.points.len()).filter_map(|i| without_point(s, i)));
            for cand in cands {
                let mut t = c.clone();
                if side == 0 {
                    t.a = cand;
                } else {
                    t.b = cand;
                }
                if check(&t, seed).is_some() {
                    c = t;
                    progress = true;
                    break;
                }
            }
        }
    }
    c
}

fn env_u64(name: &str, d: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(d)
}

#[test]
fn combine_matches_point_membership() {
    let seed = env_u64("DFZ_D2D_SEED", 1);
    let cases = env_u64("DFZ_D2D_CASES", 3000);
    let mut failures = Vec::new();
    for i in 0..cases {
        let c = make_case(seed, i);
        if let Some(why) = check(&c, seed) {
            let m = minimise(c, seed);
            let why2 = check(&m, seed).unwrap_or(why);
            failures.push(format!("seed {seed} case {i}: {why2}\n  minimised: {m:?}"));
            if failures.len() >= 5 {
                break;
            }
        }
    }
    println!(
        "DIFF-FUZZ SUMMARY target=d2dgeom cases={cases} seed={seed} failures={}",
        failures.len()
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Regression cases (minimised counterexamples, kept passing after their fix).
#[test]
fn regressions() {
    let sq = |x: f32, y: f32, s: f32| Shape {
        points: vec![[x, y], [x + s, y], [x + s, y + s], [x, y + s]],
        lens: vec![4],
    };
    // two squares sharing an edge: union is one rectangle, intersection empty (coincident edges)
    for op in 0..5 {
        let c = Case {
            a: sq(0.0, 0.0, 8.0),
            b: sq(8.0, 0.0, 8.0),
            wa: false,
            wb: true,
            op,
        };
        assert_eq!(check(&c, 1), None, "op {op}");
    }
}

/// The oracle itself: a wrong answer (another operation's result) must be caught on overlapping operands.
#[test]
fn oracle_catches_a_wrong_operation() {
    let sq = |x: f32, y: f32, s: f32| Shape {
        points: vec![[x, y], [x + s, y], [x + s, y + s], [x, y + s]],
        lens: vec![4],
    };
    for (want, run) in [(0, 1), (1, 0), (2, 0), (3, 1), (0, 3)] {
        let c = Case {
            a: sq(0.0, 0.0, 10.0),
            b: sq(5.0, 5.0, 10.0),
            wa: false,
            wb: false,
            op: want,
        };
        assert!(check_as(&c, run, 1).is_some(), "op {run} passed as {want}");
    }
    let mut caught = 0;
    for i in 0..500 {
        let c = make_case(3, i);
        if c.op < 4 && check_as(&c, (c.op + 1) % 4, 3).is_some() {
            caught += 1;
        }
    }
    assert!(caught > 300, "only {caught} of 500 wrong answers caught");
}
