// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The stretch fuzz body (fuzz_targets/stretch.rs and tests/fuzz_regress.rs): stretch_row and
// shrink_row (StretchBlt's row walkers, any Bresenham parameters, all four modes, both
// directions) between two DIBs of one format, the walk clipped as dibdrv clips it; checked for
// writes outside the walked destination pixels and, for a plain stretch, that each written pixel
// is the source pixel the walk names.

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let fmt = Fmt::pick(&mut inp);
    let d = Img::from_input(&mut inp, fmt, 260, 16, GUARD);
    let s = Img::from_input(&mut inp, fmt, 260, 16, 0);
    let t = d.funcs();
    let mut calls = 0;
    while inp.more() && calls < 10 {
        let before = d.buf.clone();
        let mut allow = Allow::new(&d);
        let ds = Point {
            x: inp.range(0, d.vw() - 1),
            y: inp.range(0, d.vh() - 1),
        };
        let ss = Point {
            x: inp.range(0, s.vw() - 1),
            y: inp.range(0, s.vh() - 1),
        };
        let mut p = StretchParams {
            err_start: inp.wild(),
            err_add_1: inp.wild(),
            err_add_2: inp.wild(),
            length: inp.range(0, 600) as u32,
            dst_inc: if inp.bool() { 1 } else { -1 },
            src_inc: if inp.bool() { 1 } else { -1 },
        };
        let mode = inp.range(1, 4);
        let keep = inp.bool() as i32;
        let shrink = inp.bool();
        // walk the row as the primitive does and stop where either side leaves its DIB
        let (mut dx, mut sx, mut err) = (ds.x, ss.x, p.err_start);
        let mut pts = Vec::new();
        for _ in 0..p.length {
            if dx < 0 || dx >= d.vw() || sx < 0 || sx >= s.vw() {
                break;
            }
            pts.push((dx, sx));
            let step = err > 0;
            err = if step {
                err.wrapping_add(p.err_add_1)
            } else {
                err.wrapping_add(p.err_add_2)
            };
            if shrink {
                sx += p.src_inc;
                dx += if step { p.dst_inc } else { 0 };
            } else {
                dx += p.dst_inc;
                sx += if step { p.src_inc } else { 0 };
            }
        }
        p.length = pts.len() as u32;
        let what = if shrink { "shrink_row" } else { "stretch_row" };
        // SAFETY: every step of the walk is inside both rows; same format.
        unsafe {
            if shrink {
                (t.shrink_row)(&d.info, &ds, &s.info, &ss, &p, mode, keep);
            } else {
                (t.stretch_row)(&d.info, &ds, &s.info, &ss, &p, mode, keep);
            }
        }
        for &(dx, _) in &pts {
            allow.point(dx, ds.y);
        }
        if !shrink && (mode == STRETCH_DELETESCANS || keep == 0) {
            for &(dx, sx) in &pts {
                expect_px(&d, dx, ds.y, s.vpixel(sx, ss.y), what);
            }
        }
        d.check(&before, &allow, what);
        calls += 1;
    }
    calls
}
