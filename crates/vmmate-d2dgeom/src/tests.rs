#![allow(
    clippy::cloned_ref_to_slice_refs,
    clippy::manual_is_multiple_of,
    reason = "test data reads plainer with clones and modulo"
)]

use super::*;

fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Vec<[f32; 2]> {
    vec![[x0, y0], [x1, y0], [x1, y1], [x0, y1]]
}

fn circle(cx: f32, cy: f32, r: f32, n: usize) -> Vec<[f32; 2]> {
    (0..n)
        .map(|i| {
            let t = i as f32 / n as f32 * core::f32::consts::TAU;
            [cx + r * t.cos(), cy + r * t.sin()]
        })
        .collect()
}

struct Op1 {
    pts: Vec<[f32; 2]>,
    lens: Vec<u32>,
    fill: FillMode,
}

impl Op1 {
    fn new(figs: &[Vec<[f32; 2]>], fill: FillMode) -> Self {
        Op1 {
            pts: figs.iter().flatten().copied().collect(),
            lens: figs.iter().map(|f| f.len() as u32).collect(),
            fill,
        }
    }
    fn f(&self) -> Figures<'_> {
        Figures {
            points: &self.pts,
            lens: &self.lens,
            fill: self.fill,
        }
    }
}

fn run(a: &Op1, b: &Op1, op: Op) -> Output {
    combine(&a.f(), &b.f(), op).expect("combine")
}

fn close(x: f64, y: f64, tol: f64) -> bool {
    (x - y).abs() <= tol * (1.0 + x.abs().max(y.abs()))
}

#[test]
fn rect_union_intersect_xor_exclude() {
    let a = Op1::new(&[rect(0.0, 0.0, 10.0, 10.0)], FillMode::Alternate);
    let b = Op1::new(&[rect(5.0, 5.0, 15.0, 15.0)], FillMode::Alternate);
    let u = run(&a, &b, Op::Union);
    assert_eq!(u.lens, vec![8]);
    assert!(close(area(&u), 175.0, 1e-6));
    let i = run(&a, &b, Op::Intersect);
    assert_eq!(i.lens, vec![4]);
    assert!(close(area(&i), 25.0, 1e-6));
    let mut xs: Vec<[f32; 2]> = i.points.clone();
    xs.sort_by(|p, q| p.partial_cmp(q).unwrap());
    assert_eq!(xs, vec![[5.0, 5.0], [5.0, 10.0], [10.0, 5.0], [10.0, 10.0]]);
    let x = run(&a, &b, Op::Xor);
    assert!(close(area(&x), 150.0, 1e-6));
    let e = run(&a, &b, Op::Exclude);
    assert_eq!(e.lens, vec![6]);
    assert!(close(area(&e), 75.0, 1e-6));
    // Exclude is not symmetric.
    let e2 = run(&b, &a, Op::Exclude);
    assert!(close(area(&e2), 75.0, 1e-6));
    assert_ne!(e.points, e2.points);
}

#[test]
fn disjoint_and_touching() {
    let a = Op1::new(&[rect(0.0, 0.0, 1.0, 1.0)], FillMode::Winding);
    let b = Op1::new(&[rect(2.0, 0.0, 3.0, 1.0)], FillMode::Winding);
    assert!(run(&a, &b, Op::Intersect).lens.is_empty());
    assert_eq!(run(&a, &b, Op::Union).lens.len(), 2);
    // Sharing an edge: union merges into one rectangle (collinear points dropped).
    let c = Op1::new(&[rect(1.0, 0.0, 2.0, 1.0)], FillMode::Winding);
    let u = run(&a, &c, Op::Union);
    assert_eq!(u.lens, vec![4]);
    assert!(close(area(&u), 2.0, 1e-9));
}

#[test]
fn circle_minus_rect_makes_a_hole() {
    let a = Op1::new(&[circle(0.0, 0.0, 10.0, 256)], FillMode::Alternate);
    let b = Op1::new(&[rect(-2.0, -2.0, 2.0, 2.0)], FillMode::Alternate);
    let e = run(&a, &b, Op::Exclude);
    assert_eq!(e.lens.len(), 2, "outer contour + hole");
    let disc = area(&run(&a, &a, Op::Outline));
    assert!(close(area(&e), disc - 16.0, 1e-5));
    // The hole winds opposite: both fill modes agree, so a WINDING re-resolve keeps the area.
    let back = Op1 {
        pts: e.points.clone(),
        lens: e.lens.clone(),
        fill: FillMode::Winding,
    };
    assert!(close(area(&run(&back, &back, Op::Outline)), area(&e), 1e-6));
}

#[test]
fn self_intersecting_and_fill_modes() {
    // A star (pentagram) drawn as one self-crossing figure: ALTERNATE leaves the centre empty,
    // WINDING fills it.
    let star: Vec<[f32; 2]> = (0..5)
        .map(|i| {
            let t = (i * 2) as f32 / 5.0 * core::f32::consts::TAU - core::f32::consts::FRAC_PI_2;
            [100.0 * t.cos(), 100.0 * t.sin()]
        })
        .collect();
    let alt = Op1::new(&[star.clone()], FillMode::Alternate);
    let win = Op1::new(&[star], FillMode::Winding);
    let oa = run(&alt, &alt, Op::Outline);
    let ow = run(&win, &win, Op::Outline);
    assert!(
        area(&ow) > area(&oa) * 1.2,
        "{} vs {}",
        area(&ow),
        area(&oa)
    );
    // Two overlapping copies of a square in one operand: ALTERNATE cancels, WINDING keeps.
    let sq = rect(0.0, 0.0, 4.0, 4.0);
    let dbl_alt = Op1::new(&[sq.clone(), sq.clone()], FillMode::Alternate);
    let dbl_win = Op1::new(&[sq.clone(), sq.clone()], FillMode::Winding);
    let other = Op1::new(&[rect(2.0, 0.0, 6.0, 4.0)], FillMode::Winding);
    assert!(close(area(&run(&dbl_alt, &other, Op::Union)), 16.0, 1e-9));
    assert!(close(area(&run(&dbl_win, &other, Op::Union)), 24.0, 1e-9));
    // Mixed modes take the resolve-first path; the other way round too.
    assert!(close(area(&run(&other, &dbl_alt, Op::Union)), 16.0, 1e-9));
    assert!(close(
        area(&run(&other, &dbl_win, Op::Intersect)),
        8.0,
        1e-9
    ));
}

#[test]
fn degenerate_inputs() {
    let empty = Op1::new(&[], FillMode::Alternate);
    let a = Op1::new(&[rect(0.0, 0.0, 1.0, 1.0)], FillMode::Alternate);
    assert!(run(&empty, &empty, Op::Union).lens.is_empty());
    assert!(close(area(&run(&a, &empty, Op::Union)), 1.0, 1e-9));
    assert!(run(&empty, &a, Op::Exclude).lens.is_empty());
    assert!(run(&a, &empty, Op::Intersect).lens.is_empty());
    // A point, a line, a zero-area sliver and repeated points.
    let junk = Op1::new(
        &[
            vec![[3.0, 3.0]],
            vec![[0.0, 0.0], [5.0, 5.0]],
            vec![[0.0, 0.0], [1.0, 1.0], [2.0, 2.0]],
            vec![[7.0, 7.0]; 9],
        ],
        FillMode::Winding,
    );
    assert!(run(&junk, &junk, Op::Outline).lens.is_empty());
    assert!(close(area(&run(&a, &junk, Op::Union)), 1.0, 1e-9));
    // Empty figures in the list.
    let gaps = Op1 {
        pts: rect(0.0, 0.0, 2.0, 2.0),
        lens: vec![0, 4, 0],
        fill: FillMode::Alternate,
    };
    assert!(close(area(&run(&gaps, &gaps, Op::Outline)), 4.0, 1e-9));
}

#[test]
fn huge_and_tiny_coordinates() {
    let big = 1.0e30f32;
    let a = Op1::new(&[rect(-big, -big, big, big)], FillMode::Alternate);
    let b = Op1::new(&[rect(0.0, 0.0, big * 2.0, big * 2.0)], FillMode::Alternate);
    let i = run(&a, &b, Op::Intersect);
    assert_eq!(i.lens, vec![4]);
    assert!(close(area(&i), (big as f64) * (big as f64), 1e-6));
    let m = f32::MAX;
    let c = Op1::new(&[rect(-m, -m, m, m)], FillMode::Alternate);
    let u = run(&c, &a, Op::Union);
    assert!(
        u.points
            .iter()
            .all(|p| p[0].is_finite() && p[1].is_finite())
    );
    let t = 1.0e-30f32;
    let d = Op1::new(&[rect(0.0, 0.0, t, t)], FillMode::Alternate);
    let e = Op1::new(&[rect(t / 2.0, 0.0, t * 2.0, t)], FillMode::Alternate);
    let u = run(&d, &e, Op::Union);
    assert_eq!(u.lens, vec![4]);
    assert!(close(area(&u), 2.0 * (t as f64) * (t as f64), 1e-5));
    // Far from the origin with a small extent: the grid is centred, so precision holds.
    let f = Op1::new(
        &[rect(1.0e6, 1.0e6, 1.0e6 + 1.0, 1.0e6 + 1.0)],
        FillMode::Alternate,
    );
    let g = Op1::new(
        &[rect(1.0e6 + 0.5, 1.0e6, 1.0e6 + 2.0, 1.0e6 + 1.0)],
        FillMode::Alternate,
    );
    assert!(close(area(&run(&f, &g, Op::Intersect)), 0.5, 1e-3));
}

#[test]
fn bad_input_is_rejected() {
    let a = Op1::new(&[rect(0.0, 0.0, 1.0, 1.0)], FillMode::Alternate);
    for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        let b = Op1::new(
            &[vec![[0.0, 0.0], [bad, 1.0], [1.0, 1.0]]],
            FillMode::Alternate,
        );
        assert_eq!(combine(&a.f(), &b.f(), Op::Union), Err(Error::InvalidArg));
        assert_eq!(combine(&b.f(), &a.f(), Op::Outline), Err(Error::InvalidArg));
    }
    let short = Op1 {
        pts: rect(0.0, 0.0, 1.0, 1.0),
        lens: vec![5],
        fill: FillMode::Alternate,
    };
    assert_eq!(
        combine(&short.f(), &a.f(), Op::Union),
        Err(Error::InvalidArg)
    );
    let over = Op1 {
        pts: rect(0.0, 0.0, 1.0, 1.0),
        lens: vec![u32::MAX, 5],
        fill: FillMode::Alternate,
    };
    assert_eq!(
        combine(&over.f(), &a.f(), Op::Union),
        Err(Error::InvalidArg)
    );
    assert_eq!(Op::from_raw(5), None);
}

/// Review F3: the boolean's input is budgeted (crossings can grow as n^2) before the sweep.
#[test]
fn combine_input_is_budgeted() {
    let a = Op1::new(&[circle(0.0, 0.0, 10.0, 300_000)], FillMode::Alternate);
    let b = Op1::new(&[circle(1.0, 0.0, 10.0, 300_000)], FillMode::Alternate);
    assert_eq!(combine(&a.f(), &b.f(), Op::Union), Err(Error::TooLarge));
    let big = Op1::new(
        &[circle(0.0, 0.0, 10.0, MAX_COMBINE_POINTS + 1)],
        FillMode::Alternate,
    );
    assert_eq!(
        combine(&big.f(), &big.f(), Op::Outline),
        Err(Error::TooLarge)
    );
}

/// Review d2d4: two combs crossing everywhere (4M crossings from 8k points) are refused in
/// bounded time instead of building the whole crossing graph.
#[test]
fn crossing_combs_are_refused_in_bounded_time() {
    let n = 2000;
    let vert: Vec<[f32; 2]> = (0..n)
        .map(|i| [i as f32 * 0.5, if i % 2 == 0 { 0.0 } else { 1000.0 }])
        .collect();
    let horz: Vec<[f32; 2]> = (0..n)
        .map(|i| [if i % 2 == 0 { 0.0 } else { 1000.0 }, i as f32 * 0.5])
        .collect();
    let a = Op1::new(&[vert.clone()], FillMode::Alternate);
    let b = Op1::new(&[horz], FillMode::Alternate);
    let t0 = std::time::Instant::now();
    assert_eq!(combine(&a.f(), &b.f(), Op::Union), Err(Error::TooLarge));
    // Outline of one self-crossing figure: both combs in one figure
    let both: Vec<[f32; 2]> = vert.iter().chain(b.pts.iter()).copied().collect();
    let o = Op1::new(&[both], FillMode::Alternate);
    assert_eq!(combine(&o.f(), &o.f(), Op::Outline), Err(Error::TooLarge));
    assert!(t0.elapsed().as_secs() < 5, "{:?}", t0.elapsed());
    // ordinary operands still combine
    let a = Op1::new(&[circle(0.0, 0.0, 10.0, 20_000)], FillMode::Alternate);
    let b = Op1::new(&[circle(5.0, 0.0, 10.0, 20_000)], FillMode::Alternate);
    assert!(area(&run(&a, &b, Op::Union)) > 0.0);
}

/// i_overlay's split cuts edges at sqrt(n) column borders along x, so a tall
/// stack of capsules (167k points) was refused by the x-sweep budget or cost n * sqrt(n); the call
/// now sweeps along y. Same area as the transposed (wide) stack, contours keep their orientation.
#[test]
fn tall_stacks_sweep_along_y() {
    let capsule = |c: f32, tall: bool| -> Vec<[f32; 2]> {
        // a 400 x 80 stadium, 44 points
        let mut v = Vec::new();
        for (cx, a0) in [(180.0f32, -0.5f32), (-180.0, 0.5)] {
            for i in 0..=21 {
                let t = (a0 + i as f32 / 21.0) * core::f32::consts::PI;
                let (x, y) = (cx + 40.0 * t.cos(), 40.0 * t.sin());
                v.push(if tall { [y, c + x] } else { [c + x, y] });
            }
        }
        if tall {
            v.reverse(); // same orientation as the wide one
        }
        v
    };
    let n = 3800;
    let wide: Vec<Vec<[f32; 2]>> = (0..n).map(|i| capsule(i as f32 * 1000.0, false)).collect();
    let tall: Vec<Vec<[f32; 2]>> = (0..n).map(|i| capsule(i as f32 * 1000.0, true)).collect();
    let (w, t) = (
        Op1::new(&wide, FillMode::Winding),
        Op1::new(&tall, FillMode::Winding),
    );
    let t0 = std::time::Instant::now();
    let aw = area(&run(&w, &w, Op::Outline));
    let at = area(&run(&t, &t, Op::Outline));
    // the tall stack and itself shifted by half a capsule: each capsule overlaps its copy
    let shifted: Vec<Vec<[f32; 2]>> = tall
        .iter()
        .map(|f| f.iter().map(|p| [p[0], p[1] + 200.0]).collect())
        .collect();
    let s = Op1::new(&shifted, FillMode::Winding);
    let au = area(&run(&t, &s, Op::Union));
    eprintln!("tall stacks: {:?}", t0.elapsed());
    assert!(aw > 0.0 && close(aw, at, 1e-6), "{aw} {at}");
    assert!(au > aw && au < 2.0 * aw, "{au} {aw}");
    // flip-blockers (d2d-geom-crossing): a tall stack crossing a wide one, where every box
    // overlaps half the others along either axis (1.4e10 x-sweep steps), is counted on the grid
    // instead of refused; it crosses only where capsule 0 of each meets.
    let t0 = std::time::Instant::now();
    let au = area(&run(&t, &w, Op::Union));
    let ai = area(&run(&t, &w, Op::Intersect));
    eprintln!("tall x wide: {:?}", t0.elapsed());
    assert!(ai > 0.0 && ai < aw / n as f64, "{ai}");
    // (the grid quantises 3.8e6-wide coordinates: ~3e-6 relative)
    assert!(close(au, aw + at - ai, 1e-5), "{au} {aw} {at} {ai}");
}

/// flip-blockers: the grid strategy of sweep_pairs counts exactly the pairs of boxes that
/// overlap on both axes, each once, as the x-sweep does (random boxes, touching edges, flat and
/// point boxes, duplicates).
#[test]
fn grid_pairs_match_brute_force() {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = |m: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % m
    };
    for round in 0..40 {
        let n = 1 + rnd(400) as usize;
        let span = [1, 4, 50, 1000][round % 4];
        let mut boxes: Vec<SegBox> = (0..n)
            .map(|i| {
                let (x, y) = (rnd(1000) as f64, rnd(1000) as f64);
                let (w, h) = (rnd(span) as f64, rnd(span) as f64);
                SegBox {
                    x0: x,
                    x1: x + w,
                    y0: y,
                    y1: y + h,
                    id: i as u32,
                }
            })
            .collect();
        if n > 2 {
            boxes[1] = SegBox { id: 1, ..boxes[0] };
        }
        let both =
            |a: &SegBox, b: &SegBox| b.x0 <= a.x1 && a.x0 <= b.x1 && b.y0 <= a.y1 && a.y0 <= b.y1;
        let mut want = std::collections::BTreeSet::new();
        for i in 0..n {
            for j in i + 1..n {
                if both(&boxes[i], &boxes[j]) {
                    want.insert((i as u32, j as u32));
                }
            }
        }
        let mut got = std::collections::BTreeSet::new();
        let k = grid_pairs(&boxes, usize::MAX, |i, j| {
            assert!(got.insert((i.min(j), i.max(j))), "pair twice: {i} {j}");
            true
        })
        .unwrap();
        assert_eq!(k, want.len());
        assert_eq!(got, want, "round {round}");
        let mut sorted = boxes.clone();
        let k = sweep_pairs(&mut sorted, usize::MAX, |_, _| true).unwrap();
        assert_eq!(k, want.len());
    }
    // a pair budget still refuses on the grid
    let boxes: Vec<SegBox> = (0..10)
        .map(|i| SegBox {
            x0: 0.0,
            x1: 1.0,
            y0: 0.0,
            y1: 1.0,
            id: i,
        })
        .collect();
    assert_eq!(grid_pairs(&boxes, 44, |_, _| true), Err(Error::TooLarge));
    assert_eq!(grid_pairs(&boxes, 45, |_, _| true), Ok(45));
}

/// flip-blockers: the grid's own budgets refuse in bounded time (all boxes in one cell: n^2
/// pairs; long diagonals covering every cell: entries) and `hit` is never called first.
#[test]
fn grid_budgets_refuse_before_hit() {
    let n = 40_000u32;
    // unit boxes at one spot span every column of the 200 x 200 grid: the entries cap
    let same: Vec<SegBox> = (0..n)
        .map(|i| SegBox {
            x0: 0.0,
            x1: 1.0,
            y0: 0.0,
            y1: 1.0,
            id: i,
        })
        .collect();
    let t0 = std::time::Instant::now();
    let mut calls = 0;
    assert_eq!(
        grid_pairs(&same, usize::MAX, |_, _| {
            calls += 1;
            true
        }),
        Err(Error::TooLarge)
    );
    let full: Vec<SegBox> = (0..n)
        .map(|i| {
            let o = f64::from(i);
            SegBox {
                x0: o,
                x1: o + 1.0e6,
                y0: o,
                y1: o + 1.0e6,
                id: i,
            }
        })
        .collect();
    assert_eq!(
        grid_pairs(&full, usize::MAX, |_, _| {
            calls += 1;
            true
        }),
        Err(Error::TooLarge)
    );
    // point boxes at one spot: a flat extent is one cell, so n entries (far under the entries
    // cap) but n (n - 1) / 2 pairs in that cell, over the 2^27 in-cell pair cap
    let m = 17_000u32;
    assert!((m as usize) < crate::MAX_GRID_ENTRIES);
    assert!(u64::from(m) * u64::from(m - 1) / 2 > crate::MAX_SWEEP_STEPS as u64);
    let point: Vec<SegBox> = (0..m)
        .map(|i| SegBox {
            x0: 3.0,
            x1: 3.0,
            y0: -2.0,
            y1: -2.0,
            id: i,
        })
        .collect();
    assert_eq!(
        grid_pairs(&point, usize::MAX, |_, _| {
            calls += 1;
            true
        }),
        Err(Error::TooLarge)
    );
    // work counts, not wall time: no budgeted call reached `hit`
    assert_eq!(calls, 0);
    eprintln!("grid budgets: {:?}", t0.elapsed());
}

/// Edges that span a square extent in both axes (a fan of 50k thin parallel
/// diagonal strips) would make n * sqrt(n) column fragments either way: refused in bounded time.
#[test]
fn fragment_budget_refuses_in_bounded_time() {
    let figs: Vec<Vec<[f32; 2]>> = (0..50_000)
        .map(|i| {
            let o = i as f32 * 4.0;
            vec![
                [o, 0.0],
                [o + 1.0, 0.0],
                [o + 1.0e6 + 1.0, 1.0e6],
                [o + 1.0e6, 1.0e6],
            ]
        })
        .collect();
    let o = Op1::new(&figs, FillMode::Alternate);
    let t0 = std::time::Instant::now();
    assert_eq!(combine(&o.f(), &o.f(), Op::Outline), Err(Error::TooLarge));
    assert!(t0.elapsed().as_secs() < 2, "{:?}", t0.elapsed());
}

#[test]
fn abi_round_trip() {
    let a = rect(0.0, 0.0, 10.0, 10.0);
    let b = rect(5.0, 5.0, 15.0, 15.0);
    let la = [4u32];
    let fa = abi::GeomFigures {
        points: a.as_ptr(),
        point_count: 4,
        figure_lens: la.as_ptr(),
        figure_count: 1,
        fill_mode: 0,
    };
    let fb = abi::GeomFigures {
        points: b.as_ptr(),
        point_count: 4,
        figure_lens: la.as_ptr(),
        figure_count: 1,
        fill_mode: 1,
    };
    let mut out = core::mem::MaybeUninit::<abi::GeomResult>::uninit();
    // SAFETY: valid figures and output.
    let hr = unsafe { abi::combine(&fa, &fb, 0, out.as_mut_ptr()) };
    assert_eq!(hr, abi::S_OK);
    // SAFETY: combine initialised it.
    let mut out = unsafe { out.assume_init() };
    assert_eq!((out.point_count, out.figure_count), (8, 1));
    // SAFETY: filled by combine.
    unsafe { abi::free(&mut out) };
    assert!(out.owner.is_null());
    // SAFETY: freeing twice is a no-op; null pointers are errors.
    unsafe {
        abi::free(&mut out);
        assert_eq!(
            abi::combine(core::ptr::null(), &fb, 0, &mut out),
            abi::E_INVALIDARG
        );
        assert_eq!(
            abi::combine(&fa, core::ptr::null(), 0, &mut out),
            abi::E_INVALIDARG
        );
        assert_eq!(abi::combine(&fa, core::ptr::null(), 4, &mut out), abi::S_OK);
        assert_eq!(out.point_count, 4);
        abi::free(&mut out);
        assert_eq!(abi::combine(&fa, &fb, 9, &mut out), abi::E_INVALIDARG);
        let bad = abi::GeomFigures {
            points: core::ptr::null(),
            point_count: 3,
            figure_lens: la.as_ptr(),
            figure_count: 1,
            fill_mode: 0,
        };
        assert_eq!(abi::combine(&bad, &fb, 0, &mut out), abi::E_INVALIDARG);
        assert!(out.owner.is_null());
    }
}

/// Bounded fuzz: random polygons (self-crossing, collinear, duplicate and snapped points, mixed
/// fill modes) never panic, and the four operations agree by inclusion-exclusion on areas.
#[test]
fn fuzz_inclusion_exclusion() {
    let mut s: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    for iter in 0..3000 {
        let make = |next: &mut dyn FnMut() -> u64| {
            let nfig = 1 + (next() % 3) as usize;
            let grid = [1.0f32, 0.1, 37.5, 1.0e5][(next() % 4) as usize];
            let figs: Vec<Vec<[f32; 2]>> = (0..nfig)
                .map(|_| {
                    let n = 1 + (next() % 9) as usize;
                    (0..n)
                        .map(|_| {
                            [
                                ((next() % 21) as f32 - 10.0) * grid,
                                ((next() % 21) as f32 - 10.0) * grid,
                            ]
                        })
                        .collect()
                })
                .collect();
            let fill = if next() % 2 == 0 {
                FillMode::Alternate
            } else {
                FillMode::Winding
            };
            (Op1::new(&figs, fill), grid)
        };
        let (a, ga) = make(&mut next);
        let (b, gb) = make(&mut next);
        let u = area(&run(&a, &b, Op::Union));
        let i = area(&run(&a, &b, Op::Intersect));
        let x = area(&run(&a, &b, Op::Xor));
        let e = area(&run(&a, &b, Op::Exclude));
        let aa = area(&run(&a, &a, Op::Outline));
        let bb = area(&run(&b, &b, Op::Outline));
        let scale = (ga.max(gb) as f64 * 20.0).powi(2);
        let tol = 1e-4 * scale;
        assert!(
            u >= -tol && i >= -tol && x >= -tol && e >= -tol,
            "iter {iter}: negative area"
        );
        assert!(
            (u - (aa + bb - i)).abs() <= tol,
            "iter {iter}: union {u} vs {aa}+{bb}-{i}"
        );
        assert!(
            (x - (u - i)).abs() <= tol,
            "iter {iter}: xor {x} vs {u}-{i}"
        );
        assert!(
            (e - (aa - i)).abs() <= tol,
            "iter {iter}: exclude {e} vs {aa}-{i}"
        );
    }
}

/// Bounded fuzz with arbitrary float coordinates (near-coincident points and edges, spans of
/// many magnitudes): never panics, never returns a non-finite point, areas stay consistent.
#[test]
fn fuzz_float_coordinates() {
    let mut s: u64 = 0xD1B5_4A32_D192_ED03;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    for iter in 0..2000 {
        let mag = [1.0e-3f32, 1.0, 1.0e4, 1.0e20][(next() % 4) as usize];
        let mut make = || {
            let nfig = 1 + (next() % 4) as usize;
            let figs: Vec<Vec<[f32; 2]>> = (0..nfig)
                .map(|_| {
                    let n = 3 + (next() % 12) as usize;
                    (0..n)
                        .map(|_| {
                            let u = (next() >> 40) as f32 / (1u64 << 24) as f32 - 0.5;
                            let v = (next() >> 40) as f32 / (1u64 << 24) as f32 - 0.5;
                            [u * mag, v * mag]
                        })
                        .collect()
                })
                .collect();
            let fill = if next() % 2 == 0 {
                FillMode::Alternate
            } else {
                FillMode::Winding
            };
            Op1::new(&figs, fill)
        };
        let a = make();
        let b = make();
        let tol = 1e-3 * (mag as f64).powi(2);
        let mut areas = [0.0f64; 4];
        for (k, op) in [Op::Union, Op::Intersect, Op::Exclude, Op::Outline]
            .into_iter()
            .enumerate()
        {
            let o = run(&a, &b, op);
            assert!(
                o.points
                    .iter()
                    .all(|p| p[0].is_finite() && p[1].is_finite()),
                "iter {iter}"
            );
            assert_eq!(
                o.lens.iter().map(|&n| n as usize).sum::<usize>(),
                o.points.len()
            );
            areas[k] = area(&o);
            assert!(areas[k] >= -tol, "iter {iter}: {op:?} area {}", areas[k]);
        }
        let [u, i, e, aa] = areas;
        let bb = area(&run(&b, &b, Op::Outline));
        assert!(
            (u - (aa + bb - i)).abs() <= tol,
            "iter {iter}: union {u} vs {aa}+{bb}-{i}"
        );
        assert!(
            (e - (aa - i)).abs() <= tol,
            "iter {iter}: exclude {e} vs {aa}-{i}"
        );
    }
}

mod widen_tests {
    use super::*;
    use crate::widen::{Cap, Join, Stroke, widen};

    fn w(figs: &[Vec<[f32; 2]>], closed: &[bool], s: &Stroke<'_>) -> Output {
        let o = Op1::new(figs, FillMode::Alternate);
        widen(&o.f(), closed, s, 0.25).expect("widen")
    }

    #[test]
    fn line_with_caps() {
        let line = vec![[0.0f32, 0.0], [10.0, 0.0]];
        let mut s = Stroke::solid(2.0);
        assert!(close(area(&w(&[line.clone()], &[false], &s)), 20.0, 1e-4));
        s.start_cap = Cap::Square;
        s.end_cap = Cap::Square;
        assert!(close(area(&w(&[line.clone()], &[false], &s)), 24.0, 1e-4));
        s.start_cap = Cap::Round;
        s.end_cap = Cap::Round;
        let r = area(&w(&[line.clone()], &[false], &s));
        assert!(close(r, 20.0 + core::f64::consts::PI, 2e-2), "{r}");
        s.start_cap = Cap::Triangle;
        s.end_cap = Cap::Triangle;
        assert!(close(area(&w(&[line.clone()], &[false], &s)), 22.0, 1e-3));
        // Only the start cap.
        s.start_cap = Cap::Square;
        s.end_cap = Cap::Flat;
        assert!(close(area(&w(&[line], &[false], &s)), 22.0, 1e-4));
    }

    #[test]
    fn closed_square_is_a_ring() {
        let sq = rect(0.0, 0.0, 10.0, 10.0);
        let s = Stroke::solid(2.0);
        let o = w(&[sq.clone()], &[true], &s);
        assert_eq!(o.lens.len(), 2, "outer + hole");
        assert!(close(area(&o), 144.0 - 64.0, 1e-4));
        // Bevel joins cut each outer corner by half a unit square.
        let mut b = s;
        b.join = Join::Bevel;
        assert!(close(
            area(&w(&[sq.clone()], &[true], &b)),
            80.0 - 4.0 * 0.5,
            1e-4
        ));
        // The same figure open: no closing segment, flat ends.
        let open = w(&[sq], &[false], &s);
        assert!(area(&open) < 80.0 && area(&open) > 50.0);
    }

    #[test]
    fn dashes() {
        let line = vec![[0.0f32, 0.0], [16.0, 0.0]];
        let mut s = Stroke::solid(1.0);
        s.dash_style = 1; // 2 on, 2 off (in widths)
        let o = w(&[line.clone()], &[false], &s);
        assert_eq!(o.lens.len(), 4);
        assert!(close(area(&o), 8.0, 1e-4));
        // Offset by one width: the first dash is half as long.
        s.dash_offset = 1.0;
        assert!(close(area(&w(&[line.clone()], &[false], &s)), 8.0, 1e-4));
        assert_eq!(w(&[line.clone()], &[false], &s).lens.len(), 5);
        // Dots need a cap to show.
        s.dash_style = 2;
        s.dash_offset = 0.0;
        assert!(w(&[line.clone()], &[false], &s).lens.is_empty());
        s.dash_cap = Cap::Square;
        s.start_cap = Cap::Square;
        s.end_cap = Cap::Square;
        let dots = w(&[line.clone()], &[false], &s);
        assert_eq!(dots.lens.len(), 8, "{:?}", dots.points);
        assert!(close(area(&dots), 8.0, 1e-3));
        // Custom pattern [1, 3] with an odd-length repeat ([1] = 1 on 1 off).
        s.dash_style = 5;
        s.dash_cap = Cap::Flat;
        s.start_cap = Cap::Flat;
        s.end_cap = Cap::Flat;
        s.dashes = &[1.0];
        assert!(close(area(&w(&[line.clone()], &[false], &s)), 8.0, 1e-4));
        s.dashes = &[f32::NAN];
        let o = Op1::new(&[line], FillMode::Alternate);
        assert_eq!(widen(&o.f(), &[false], &s, 0.25), Err(Error::InvalidArg));
    }

    #[test]
    fn degenerate_and_bad() {
        let s = Stroke::solid(1.0);
        let pt = vec![[1.0f32, 1.0]];
        assert!(w(&[pt.clone()], &[false], &s).lens.is_empty());
        let mut r = s;
        r.start_cap = Cap::Round;
        r.end_cap = Cap::Round;
        let dot = area(&w(&[pt], &[false], &r));
        assert!(close(dot, core::f64::consts::PI * 0.25, 5e-2), "{dot}");
        // Zero, negative, NaN and infinite widths.
        let line = vec![[0.0f32, 0.0], [10.0, 0.0]];
        for bad in [0.0f32, -1.0] {
            assert!(
                w(&[line.clone()], &[false], &Stroke::solid(bad))
                    .lens
                    .is_empty()
            );
        }
        let o = Op1::new(&[line.clone()], FillMode::Alternate);
        for bad in [f32::NAN, f32::INFINITY] {
            assert_eq!(
                widen(&o.f(), &[false], &Stroke::solid(bad), 0.25),
                Err(Error::InvalidArg)
            );
        }
        assert_eq!(widen(&o.f(), &[], &s, 0.25), Err(Error::InvalidArg));
        // A hairline next to a huge extent: nothing measurable, no panic.
        let far = vec![[-1.0e30f32, 0.0], [1.0e30, 0.0]];
        assert!(w(&[far], &[false], &Stroke::solid(1.0)).lens.is_empty());
        // Tiny dashes over a long path: refused, not a hang.
        let mut d = Stroke::solid(0.05);
        d.dash_style = 1;
        let long = Op1::new(&[vec![[0.0, 0.0], [1.0e5, 0.0]]], FillMode::Alternate);
        assert_eq!(widen(&long.f(), &[false], &d, 0.25), Err(Error::TooLarge));
    }

    /// d2d-dot-bigcoord: a round-capped dot far from the origin, where the f32 spacing (4 at 5e7,
    /// 64 at 1e9) is at or above the stroke width, used to round onto one lattice line and vanish.
    /// It keeps its ink now (the enclosing f32 cells), centred on the dot; near the origin the
    /// output is unchanged.
    #[test]
    fn round_dot_survives_huge_coordinates() {
        let mut s = Stroke::solid(1.0);
        s.start_cap = Cap::Round;
        s.end_cap = Cap::Round;
        for c in [5.0e7f32, -5.0e7, 1.0e9] {
            let ulp = (c.abs().next_up() - c.abs()) as f64;
            for wd in [1.0f32, 10.0] {
                s.width = wd;
                let o = w(&[vec![[c, c]]], &[false], &s);
                let a = area(&o);
                assert_eq!(o.lens.len(), 1, "{c} {wd}: {:?}", o.points);
                assert!(a > 0.0, "{c} {wd}: {:?}", o.points);
                // within one f32 step of the dot's exact extent on every side
                let reach = wd as f64 * 0.5 + ulp;
                for p in &o.points {
                    for v in p {
                        assert!((*v as f64 - c as f64).abs() <= reach, "{c} {wd}: {p:?}");
                    }
                }
                let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
                for p in &o.points {
                    for k in 0..2 {
                        lo[k] = lo[k].min(p[k]);
                        hi[k] = hi[k].max(p[k]);
                    }
                }
                assert!(
                    lo[0] < c && c < hi[0] && lo[1] < c && c < hi[1],
                    "{lo:?} {hi:?}"
                );
            }
        }
        // a dot near the origin and at 1e5: the exact disc, as before
        for c in [1.0f32, 1.0e5] {
            s.width = 1.0;
            let a = area(&w(&[vec![[c, c]]], &[false], &s));
            assert!(close(a, core::f64::consts::PI * 0.25, 5e-2), "{c}: {a}");
        }
    }

    /// Review F1: round joins on a huge zig-zag are refused before the stroker allocates.
    #[test]
    fn round_join_output_is_bounded_before_stroking() {
        let zig: Vec<[f32; 2]> = (0..100_000)
            .map(|i| [i as f32, if i % 2 == 0 { 0.0 } else { 50.0 }])
            .collect();
        let o = Op1::new(&[zig], FillMode::Alternate);
        let mut s = Stroke::solid(10.0);
        s.join = Join::Round;
        let t0 = std::time::Instant::now();
        assert_eq!(widen(&o.f(), &[false], &s, 0.001), Err(Error::TooLarge));
        assert!(t0.elapsed().as_secs() < 2, "{:?}", t0.elapsed());
    }

    /// Review d2d3 M1: miter joins are bounded before stroking too (the F1 test covers round).
    #[test]
    fn miter_join_output_is_bounded_before_stroking() {
        let zig: Vec<[f32; 2]> = (0..700_000)
            .map(|i| [i as f32, if i % 2 == 0 { 0.0 } else { 50.0 }])
            .collect();
        let o = Op1::new(&[zig], FillMode::Alternate);
        let s = Stroke::solid(10.0);
        assert_eq!(s.join, Join::Miter);
        let t0 = std::time::Instant::now();
        assert_eq!(widen(&o.f(), &[false], &s, 0.25), Err(Error::TooLarge));
        assert!(t0.elapsed().as_secs() < 2, "{:?}", t0.elapsed());
    }

    /// Review d2d3 M1: a 500k-point zig-zag at width 1000 passes the output estimate but crosses
    /// itself ~10^9 times in the stroker; refused in bounded time by the overlap budget.
    #[test]
    fn overlapping_zigzag_is_refused_in_bounded_time() {
        let zig: Vec<[f32; 2]> = (0..500_000)
            .map(|i| [i as f32, if i % 2 == 0 { 0.0 } else { 50.0 }])
            .collect();
        let o = Op1::new(&[zig], FillMode::Alternate);
        for join in [Join::Miter, Join::Bevel, Join::MiterOrBevel] {
            let mut s = Stroke::solid(1000.0);
            s.join = join;
            let t0 = std::time::Instant::now();
            assert_eq!(widen(&o.f(), &[false], &s, 0.25), Err(Error::TooLarge));
            assert!(t0.elapsed().as_secs() < 5, "{join:?} {:?}", t0.elapsed());
        }
        // Few points but each overlapping all others: refused too (2000^2 / 2 pairs).
        let short: Vec<[f32; 2]> = (0..2000)
            .map(|i| [i as f32, if i % 2 == 0 { 0.0 } else { 50.0 }])
            .collect();
        let o = Op1::new(&[short], FillMode::Alternate);
        let t0 = std::time::Instant::now();
        assert_eq!(
            widen(&o.f(), &[false], &Stroke::solid(1000.0), 0.25),
            Err(Error::TooLarge)
        );
        assert!(t0.elapsed().as_secs() < 2, "{:?}", t0.elapsed());
    }

    /// The overlap budget leaves ordinary dense strokes alone: a thin 20k-point zig-zag and a
    /// many-sided closed polygon with sharp miters still widen.
    #[test]
    fn overlap_budget_keeps_ordinary_strokes() {
        let zig: Vec<[f32; 2]> = (0..20_000)
            .map(|i| [i as f32, if i % 2 == 0 { 0.0 } else { 50.0 }])
            .collect();
        let o = w(&[zig], &[false], &Stroke::solid(2.0));
        assert!(!o.lens.is_empty());
        let star: Vec<[f32; 2]> = (0..2000)
            .map(|i| {
                let t = i as f32 / 2000.0 * core::f32::consts::TAU;
                let r = if i % 2 == 0 { 100.0 } else { 90.0 };
                [r * t.cos(), r * t.sin()]
            })
            .collect();
        let o = w(&[star], &[true], &Stroke::solid(1.0));
        assert!(area(&o) > 0.0);
        // Review d2d4: wide pens on dense smooth paths (ink at 1-unit steps, a finely flattened
        // circle) overlap their neighbours' boxes but not their bands: accepted.
        let ink: Vec<[f32; 2]> = (0..10_000)
            .map(|i| {
                let x = i as f32;
                [x, 40.0 * (x / 300.0).sin()]
            })
            .collect();
        for width in [50.0f32, 200.0] {
            let mut s = Stroke::solid(width);
            s.join = Join::Round;
            assert!(
                !w(&[ink.clone()], &[false], &s).lens.is_empty(),
                "ink {width}"
            );
        }
        let o = w(
            &[circle(0.0, 0.0, 1000.0, 20_000)],
            &[true],
            &Stroke::solid(200.0),
        );
        assert!(area(&o) > 0.0);
    }

    /// Review d2d4 N1: 1-unit dashes with 1-unit gaps at width 1000 and square or round caps:
    /// each capped dash overlaps ~1000 neighbours (~10^8 pairs); refused in bounded time.
    #[test]
    fn capped_dashes_are_refused_in_bounded_time() {
        let o = Op1::new(&[vec![[0.0, 0.0], [300_000.0, 0.0]]], FillMode::Alternate);
        let pat = [0.001f32, 0.001];
        for cap in [Cap::Square, Cap::Round] {
            let mut s = Stroke::solid(1000.0);
            s.dash_style = 5;
            s.dashes = &pat;
            s.start_cap = cap;
            s.end_cap = cap;
            s.dash_cap = cap;
            let t0 = std::time::Instant::now();
            assert_eq!(
                widen(&o.f(), &[false], &s, 0.25),
                Err(Error::TooLarge),
                "{cap:?}"
            );
            assert!(t0.elapsed().as_secs() < 5, "{cap:?} {:?}", t0.elapsed());
        }
    }

    /// Review F2: the dash walk is bounded per call, not per figure (flat-cap dots push no piece).
    #[test]
    fn dash_steps_are_bounded_per_call() {
        let figs: Vec<Vec<[f32; 2]>> = (0..4000)
            .map(|i| vec![[0.0f32, i as f32 * 0.5], [1000.0, i as f32 * 0.5]])
            .collect();
        let closed = vec![false; figs.len()];
        let o = Op1::new(&figs, FillMode::Alternate);
        let dots = [0.0f32, 1.0];
        let mut s = Stroke::solid(1.0);
        s.dash_style = 5;
        s.dashes = &dots;
        let t0 = std::time::Instant::now();
        assert_eq!(widen(&o.f(), &closed, &s, 0.25), Err(Error::TooLarge));
        assert!(t0.elapsed().as_secs() < 2, "{:?}", t0.elapsed());
    }

    /// Review F2: a dash period under one grid unit strokes as solid instead of walking 1e10 steps.
    #[test]
    fn sub_grid_dash_period_is_solid() {
        let tiny = [1.0e-9f32, 1.0e-9];
        let mut s = Stroke::solid(1.0);
        s.dash_style = 5;
        s.dashes = &tiny;
        let o = w(&[vec![[0.0, 0.0], [10.0, 0.0]]], &[false], &s);
        assert!(close(area(&o).abs(), 10.0, 1e-3), "{}", area(&o));
    }

    /// Fuzz d2d3 (queue 3b3da422a1): one 23 s timeout and five 10-27 s slow units (ASan), all a
    /// 4e6 to 1e7 long figure dashed at width 5-175: 7.6k-190k dashes, 0.35-0.95 s release.
    /// Refused by the edge budget now (fast), with the shorter variants still drawn.
    #[test]
    fn fuzz_d2d3_long_dashed_lines_are_bounded() {
        let st = |width: f32, sc: u32, ec: u32, dc: u32, join: u32, miter: f32, doff: f32| Stroke {
            width,
            start_cap: Cap::from_raw(sc),
            end_cap: Cap::from_raw(ec),
            dash_cap: Cap::from_raw(dc),
            join: Join::from_raw(join),
            miter_limit: miter,
            dash_style: 3,
            dash_offset: doff,
            dashes: &[],
        };
        let line = vec![[45.0f32, 5.0], [4.0e6, 0.0]];
        let zig = vec![
            [63.5f32, 0.5],
            [-18.5, 2.5],
            [61.5, 61.5],
            [-15.5, 0.0],
            [1.0e7, -59.5],
        ];
        let tall = vec![[45.0f32, 45.0], [5.0, 4.0e6]];
        let mut dash = st(24.5, 4, 4, 4, 0, 5.0, -0.5);
        dash.dash_style = 1;
        type Case<'a> = (&'a str, Vec<Vec<[f32; 2]>>, Vec<bool>, Stroke<'a>, f32);
        let cases: [Case<'_>; 6] = [
            (
                "1b15",
                vec![line.clone(), vec![]],
                vec![false; 2],
                st(7.0, 0, 4, 3, 0, -0.5, -0.5),
                -0.5,
            ),
            (
                "5275",
                vec![line.clone(), vec![]],
                vec![true; 2],
                st(5.0, 3, 0, 0, 0, 5e-28, -5.5),
                23.0,
            ),
            (
                "6bd3",
                vec![line.clone(), vec![]],
                vec![true; 2],
                st(5.0, 3, 0, 0, 0, 3e-29, 5.0),
                5.0,
            ),
            (
                "a457",
                vec![line.clone(), vec![]],
                vec![true; 2],
                st(5.0, 3, 0, 0, 0, 2e-32, 5.0),
                5.0,
            ),
            ("7178", vec![zig], vec![false], dash, -0.5),
            (
                "dc73",
                vec![tall.clone(), vec![[0.0, 0.0]]],
                vec![false; 2],
                st(175.0, 3, 0, 2, 4, -6.0, -8.0),
                0.0,
            ),
        ];
        for (name, figs, closed, s, tol) in cases {
            let o = Op1::new(&figs, FillMode::Alternate);
            let t0 = std::time::Instant::now();
            let r = widen(&o.f(), &closed, &s, tol);
            assert_eq!(r, Err(Error::TooLarge), "{name}");
            assert!(t0.elapsed().as_millis() < 2000, "{name} {:?}", t0.elapsed());
        }
        // a tenth of the length is drawn: one dash per period
        let mut s = st(5.0, 3, 0, 0, 0, 1.0, 0.0);
        s.dash_style = 1; // 10 on, 10 off
        let o = Op1::new(&[vec![[0.0, 0.0], [4.0e5, 0.0]]], FillMode::Alternate);
        let out = widen(&o.f(), &[false], &s, 0.25).expect("widen");
        assert!(close(area(&out), 4.0e5 * 0.5 * 5.0, 1e-3), "{}", area(&out));
    }

    /// A vertical dashed line with round caps is swept along y (i_overlay's split
    /// cut every cap edge at ~sqrt(n) column borders: 10x the horizontal line's time). Same area
    /// as the horizontal line, positive orientation kept.
    #[test]
    fn tall_round_dashes_match_wide_ones() {
        let mut s = Stroke::solid(175.0);
        s.dash_style = 3;
        s.dash_cap = Cap::Round;
        s.start_cap = Cap::Triangle;
        let v = Op1::new(&[vec![[45.0, 45.0], [5.0, 2.0e6]]], FillMode::Alternate);
        let h = Op1::new(&[vec![[45.0, 45.0], [2.0e6, 5.0]]], FillMode::Alternate);
        let t0 = std::time::Instant::now();
        let av = area(&widen(&v.f(), &[false], &s, 0.25).expect("vertical"));
        let ah = area(&widen(&h.f(), &[false], &s, 0.25).expect("horizontal"));
        assert!(t0.elapsed().as_secs() < 5, "{:?}", t0.elapsed());
        assert!(ah > 0.0 && close(av, ah, 1e-4), "{av} {ah}");
    }

    /// Review d2d-geom M1: the stroker unions each (closed, start cap, end cap) group of pieces on
    /// its own, with that group's extent, so each group picks its own sweep axis: a huge closed
    /// rectangle (a decoy whose extent makes the joint model pick x) must not hide a tall stack of
    /// short round-capped open figures (its own split along x: ~2^24 fragments). The stack sweeps
    /// along y, the decoy and the final union along x; the flipped group's contours keep their
    /// orientation (an overlap with the other group would cancel under NonZero otherwise).
    #[test]
    fn wide_decoy_group_does_not_hide_a_tall_one() {
        let n = 14_000;
        let stack = |x: f32| -> Vec<Vec<[f32; 2]>> {
            (0..n)
                .map(|i| {
                    let y = i as f32 * 12.0;
                    vec![[x - 4.0, y], [x + 4.0, y]]
                })
                .collect()
        };
        let mut s = Stroke::solid(10.0);
        s.start_cap = Cap::Round;
        s.end_cap = Cap::Round;
        // the decoy's long sides make the joint extent favour x (its y sides, as tall as the
        // stack, add to the y spread)
        let decoy = rect(-5.0e7, -1000.0, 5.0e7, 4.0e5);
        let ring = area(&w(&[decoy.clone()], &[true], &s));
        let caps = area(&w(&stack(0.0), &vec![false; n], &s));
        // 8 x 10 plus round ends: 158.5 each
        assert!(caps > n as f64 * 150.0 && caps < n as f64 * 165.0, "{caps}");
        let mut closed = vec![false; n];
        closed.push(true);
        // apart, and across the decoy's left side (f32 steps of 4 there; the band covers 10 of
        // each capsule's 18)
        for (x, lo, hi) in [
            (0.0, ring + caps, ring + caps),
            (-5.0e7, ring + 0.2 * caps, ring + 0.6 * caps),
        ] {
            let mut figs = stack(x);
            figs.push(decoy.clone());
            let o = Op1::new(&figs, FillMode::Alternate);
            let t0 = std::time::Instant::now();
            let r = widen(&o.f(), &closed, &s, 0.25);
            let dt = t0.elapsed();
            assert!(dt.as_secs() < 3, "{dt:?}");
            let a = area(&r.expect("decoy"));
            eprintln!("decoy x {x}: {dt:?}, area {a} (ring {ring} caps {caps})");
            assert!(
                a > lo - 0.01 * caps && a < hi + 0.01 * caps,
                "{x}: {a} {ring} {caps}"
            );
        }
    }

    /// Review d2d-geom M2: an undashed 50k-point chart/GIS polyline widens (Windows does); the
    /// stricter dashed-stroke edge cap does not apply to it.
    #[test]
    fn long_solid_polyline_widens() {
        let line: Vec<[f32; 2]> = (0..50_000)
            .map(|i| {
                let x = i as f32 * 2.0;
                [x, 300.0 * (x * 0.003).sin() + 7.0 * ((i % 7) as f32)]
            })
            .collect();
        let mut s = Stroke::solid(1.0);
        s.join = Join::Round;
        let t0 = std::time::Instant::now();
        let a = area(&w(&[line], &[false], &s));
        let dt = t0.elapsed();
        assert!(dt.as_secs() < 5, "{dt:?}");
        eprintln!("long_solid_polyline_widens: {dt:?} area {a}");
        assert!(a > 1.0e5, "{a}");
        // Review d2d-geom2 M: plain strokes stop at 2^20 edges (~0.45 s on M2): the largest
        // accepted bevel line (~170k points) completes, a 200k-point one is refused at once.
        for (np, ok) in [(170_000usize, true), (200_000, false)] {
            let line: Vec<[f32; 2]> = (0..np)
                .map(|i| {
                    let x = i as f32 * 2.0;
                    [x, 300.0 * (x * 0.003).sin() + 7.0 * ((i % 7) as f32)]
                })
                .collect();
            let mut s = Stroke::solid(1.0);
            s.join = Join::Bevel;
            let o = Op1::new(&[line], FillMode::Alternate);
            let t0 = std::time::Instant::now();
            let r = widen(&o.f(), &[false], &s, 0.25);
            let dt = t0.elapsed();
            eprintln!("plain bevel line {np}: ok {} in {dt:?}", r.is_ok());
            assert_eq!(r.is_ok(), ok, "{np}");
            assert!(dt.as_secs() < 3, "{dt:?}");
        }
    }

    /// Fuzz d2d-geom2 slow unit (slow-unit-3d57436d): a dashed widen of two ~62e6-long legs 1-7
    /// units apart, width 39, dashes [39] (~41k near-coincident flat dashes, triangle ends):
    /// i_overlay's union of the overlapping dash rectangles dominates. Bounded (or refused) fast.
    #[test]
    fn fuzz_d2dgeom2_coincident_dashed_legs_are_bounded() {
        let pts: Vec<[f32; 2]> = vec![
            [45.5, 22.0],
            [6.5, 6.5],
            [-21.5, 31.0],
            [31.0, -63.5],
            [39.0, 39.0],
            [39.0, 39.0],
            [39.0, 39.0],
            [-21.5, 0.417_353_3],
            [31.0, 31.0],
            [62.0e6, 32.0],
            [39.0, 39.0],
            [39.0, 39.0],
            [39.0, 0.0],
        ];
        let figs = vec![pts, vec![], vec![], vec![]];
        let dashes = [39.0f32];
        let mut s = Stroke::solid(39.0);
        s.start_cap = Cap::Triangle;
        s.end_cap = Cap::Triangle;
        s.dash_cap = Cap::Flat;
        s.join = Join::Miter;
        s.miter_limit = 0.0;
        s.dash_style = 5;
        s.dash_offset = 31.0;
        s.dashes = &dashes;
        let o = Op1::new(&figs, FillMode::Alternate);
        let t0 = std::time::Instant::now();
        let r = widen(&o.f(), &[false; 4], &s, 31.0);
        let dt = t0.elapsed();
        eprintln!(
            "coincident dashed legs: {:?} in {dt:?}",
            r.as_ref().map(|o| o.points.len())
        );
        assert!(dt.as_millis() < 1500, "{dt:?}");
    }

    /// Fuzz d2dgeom_abi crash-eeeab513: an open figure that runs 2.09e8 down and turns back up
    /// for 43.5 (a near-180-degree hairpin), width 7, miter join with limit 7 (a clipped miter):
    /// debug builds hit i_float's "Integer point [-104500050, 16] is outside the adapter grid".
    #[test]
    fn fuzz_d2dgeom_abi_hairpin_stays_on_the_stroker_grid() {
        let pts: Vec<[f32; 2]> = vec![[-23.5, 209_000_000.0], [0.0, -43.5], [0.0, -3.037_57e-13]];
        let mut s = Stroke::solid(7.0);
        s.join = Join::Miter;
        s.miter_limit = 7.0;
        s.dash_offset = 7.0;
        let o = Op1::new(&[pts], FillMode::Alternate);
        let out = widen(&o.f(), &[false], &s, 7.0).expect("widen");
        assert!(
            out.points
                .iter()
                .all(|p| p[0].is_finite() && p[1].is_finite()),
            "non-finite output"
        );
        // the long leg's stroke; the short leg and the clipped miter lie within it or add
        // nothing measurable. At this extent the grid unit is 1 (SLIMIT 2^27), so the radius 3.5
        // strokes as 4: 8 wide, not 7 (the float stroker before rounded the same way). A grid
        // limit, not this crash; pinned so a change in the rounding shows.
        let len = (23.5f64 * 23.5 + 209_000_043.5f64 * 209_000_043.5).sqrt();
        let a = area(&out).abs();
        assert!((a / (8.0 * len) - 1.0).abs() < 0.01, "{a}");
        assert!((a / (7.0 * len) - 1.0).abs() > 0.1, "{a}");
    }

    /// Fuzz d2dgeom_abi crash-a37d8a16: a closed figure stroked 6.7e37 wide (triangle caps,
    /// miter limit 18.5) reaches past f32::MAX: the output saturates, never infinite.
    #[test]
    fn fuzz_d2dgeom_abi_stroke_past_f32_range_stays_finite() {
        let pts: Vec<[f32; 2]> = vec![
            [-46.5, -3_073_903_261_908_992.0],
            [0.0, 8.0],
            [225_000_000.0, 23.5],
            [-104_022_417_408.0, 3.5],
        ];
        let dashes: [f32; 0] = [];
        let mut s = Stroke::solid(6.679_500_5e37);
        s.start_cap = Cap::Triangle;
        s.end_cap = Cap::Triangle;
        s.dash_cap = Cap::Triangle;
        s.join = Join::Miter;
        s.miter_limit = 18.5;
        s.dash_style = 5;
        s.dash_offset = 37_000_000.0;
        s.dashes = &dashes;
        let o = Op1::new(&[pts], FillMode::Alternate);
        let out = widen(&o.f(), &[true], &s, 0.5).expect("widen");
        assert!(!out.points.is_empty());
        assert!(
            out.points
                .iter()
                .all(|p| p[0].is_finite() && p[1].is_finite()),
            "non-finite output"
        );
    }

    fn max_x(o: &Output) -> f64 {
        o.points.iter().fold(f64::MIN, |m, p| m.max(p[0] as f64))
    }

    /// Review d2dgeom-clamp L1: D2D1_LINE_JOIN_MITER clips a miter past the limit at limit half
    /// widths, MITER_OR_BEVEL bevels it; within the limit both give the full corner, at any limit
    /// (i_overlay's own miter capped the limit at about 23).
    #[test]
    fn miter_joins_clip_or_bevel_past_the_limit() {
        let run = |dy: f32, join: Join, limit: f32| {
            let pts = vec![[-1000.0f32, 0.0], [0.0, 0.0], [-1000.0, dy]];
            let mut s = Stroke::solid(2.0);
            s.join = join;
            s.miter_limit = limit;
            let o = Op1::new(&[pts], FillMode::Alternate);
            widen(&o.f(), &[false], &s, 0.25).expect("widen")
        };
        // dy 100: the tip is 1 / sin(atan(0.1) / 2) = 20.05 half widths out, along about +x
        let bevel = run(100.0, Join::Bevel, 10.0);
        let mob10 = run(100.0, Join::MiterOrBevel, 10.0);
        let mit10 = run(100.0, Join::Miter, 10.0);
        let mob30 = run(100.0, Join::MiterOrBevel, 30.0);
        let mit30 = run(100.0, Join::Miter, 30.0);
        assert!(max_x(&bevel) < 0.5, "{}", max_x(&bevel));
        assert!(max_x(&mob10) < 0.5, "{}", max_x(&mob10));
        assert!((max_x(&mit10) - 10.0).abs() < 0.3, "{}", max_x(&mit10));
        assert!((max_x(&mob30) - 20.0).abs() < 0.3, "{}", max_x(&mob30));
        assert!((max_x(&mit30) - 20.0).abs() < 0.3, "{}", max_x(&mit30));
        // the corner beyond the bevel: r^2 (tan(phi/2) - sin(phi/2) cos(phi/2)) = 19.99, so the
        // corner polygons add to the stroke (same orientation), not cut it
        let extra = area(&mob30).abs() - area(&bevel).abs();
        assert!((extra - 19.99).abs() < 0.5, "{extra}");
        assert!((area(&mob10).abs() - area(&bevel).abs()).abs() < 0.1);
        // dy 10: a 200-half-width tip; limits past 23 count
        assert!((max_x(&run(10.0, Join::Miter, 60.0)) - 60.0).abs() < 0.5);
        assert!((max_x(&run(10.0, Join::MiterOrBevel, 300.0)) - 200.0).abs() < 1.0);
        assert!(max_x(&run(10.0, Join::MiterOrBevel, 60.0)) < 0.5);
    }

    /// Review d2dgeom-clamp L3: the integer stroker keeps sub-unit and fractional widths and the
    /// triangle cap's tip one half width out.
    #[test]
    fn integer_stroker_widths_and_triangle_caps() {
        let line = |w: f32, cap: Cap| {
            let mut s = Stroke::solid(w);
            s.start_cap = cap;
            s.end_cap = cap;
            let o = Op1::new(&[vec![[0.0f32, 0.0], [10.0, 0.0]]], FillMode::Alternate);
            widen(&o.f(), &[false], &s, 0.25).expect("widen")
        };
        for (w, want) in [(0.3f32, 3.0f64), (2.5, 25.0), (7.0, 70.0)] {
            let a = area(&line(w, Cap::Flat)).abs();
            assert!((a / want - 1.0).abs() < 0.01, "width {w}: {a}");
        }
        // 10 x 2 plus two triangles of base 2 and height 1
        let t = line(2.0, Cap::Triangle);
        assert!((area(&t).abs() - 22.0).abs() < 0.1, "{}", area(&t));
        assert!((max_x(&t) - 11.0).abs() < 0.01, "{}", max_x(&t));
    }

    /// Bounded fuzz: random figures and styles never panic and give finite, non-negative areas.
    #[test]
    fn fuzz_widen() {
        let mut st: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = move || {
            st ^= st << 13;
            st ^= st >> 7;
            st ^= st << 17;
            st
        };
        let customs: [&[f32]; 3] = [&[1.0, 0.5], &[0.0, 1.0, 3.0], &[2.5]];
        for iter in 0..1500 {
            let mag = [1.0f32, 100.0, 1.0e5][(next() % 3) as usize];
            let nfig = 1 + (next() % 3) as usize;
            let figs: Vec<Vec<[f32; 2]>> = (0..nfig)
                .map(|_| {
                    let n = 1 + (next() % 8) as usize;
                    (0..n)
                        .map(|_| {
                            let u = (next() % 1000) as f32 / 1000.0 - 0.5;
                            let v = (next() % 1000) as f32 / 1000.0 - 0.5;
                            [u * mag, v * mag]
                        })
                        .collect()
                })
                .collect();
            let closed: Vec<bool> = (0..nfig).map(|_| next() % 2 == 0).collect();
            let s = Stroke {
                width: mag * [0.001f32, 0.02, 0.3][(next() % 3) as usize],
                start_cap: Cap::from_raw((next() % 4) as u32),
                end_cap: Cap::from_raw((next() % 4) as u32),
                dash_cap: Cap::from_raw((next() % 4) as u32),
                join: Join::from_raw((next() % 4) as u32),
                miter_limit: [0.5f32, 1.0, 4.0, 10.0][(next() % 4) as usize],
                dash_style: (next() % 6) as u32,
                dash_offset: (next() % 7) as f32 * 0.5,
                dashes: customs[(next() % 3) as usize],
            };
            let o = Op1::new(&figs, FillMode::Alternate);
            match widen(&o.f(), &closed, &s, 0.25) {
                Ok(out) => {
                    assert!(
                        out.points
                            .iter()
                            .all(|p| p[0].is_finite() && p[1].is_finite()),
                        "iter {iter}"
                    );
                    assert!(
                        area(&out) >= -1e-6 * (mag as f64).powi(2),
                        "iter {iter}: {}",
                        area(&out)
                    );
                }
                Err(Error::TooLarge) => {}
                Err(e) => panic!("iter {iter}: {e:?}"),
            }
        }
    }
}
