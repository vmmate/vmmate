// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The glyph fuzz body (fuzz_targets/glyph.rs and tests/fuzz_regress.rs): draw_glyph (8 bpp
// coverage, any value, with 17 intensity ranges) and draw_subpixel_glyph (32 bpp per-channel
// alpha, with or without a gamma ramp) into a destination of any format, checked for writes
// outside the clipped glyph rectangle and, where the coverage is full, for the text pixel.

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let fmt = Fmt::pick(&mut inp);
    let d = Img::from_input(&mut inp, fmt, 200, 32, GUARD);
    let t = d.funcs();
    let mut calls = 0;
    while inp.more() && calls < 10 {
        let before = d.buf.clone();
        let mut allow = Allow::new(&d);
        let rc = d.rect_in(&mut inp);
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        allow.rect(&rc);
        let sub = inp.u8().is_multiple_of(3);
        let gf = if sub { F8888 } else { FIXED[8] };
        let gw = inp.range(w, w + 30);
        let gh = inp.range(h, h + 6);
        let mut rng = inp.rng();
        let mut g = Img::new(gf, gw, gh, Shape::PLAIN, 0, &mut rng);
        if !sub && inp.bool() {
            // GGO_GRAY4 levels, as the font rasteriser writes them
            for b in g.buf.iter_mut() {
                *b %= 17;
            }
        }
        let origin = Point {
            x: inp.range(0, gw - w),
            y: inp.range(0, gh - h),
        };
        let text = inp.u32() & d.pixel_mask();
        let what;
        if sub {
            what = "draw_subpixel_glyph";
            let mut ramp = FontGammaRamp {
                gamma: if inp.bool() { 1000 } else { inp.u32() },
                encode: [0; 256],
                decode: [0; 256],
            };
            for i in 0..256 {
                ramp.encode[i] = rng.byte();
                ramp.decode[i] = rng.byte();
            }
            let rp: *const FontGammaRamp = if inp.bool() { &ramp } else { core::ptr::null() };
            // SAFETY: the rectangle inside the destination, the glyph covers it.
            unsafe { (t.draw_subpixel_glyph)(&d.info, &rc, &g.info, &origin, text, rp) };
        } else {
            what = "draw_glyph";
            let ranges: [IntensityRange; 17] = core::array::from_fn(|_| IntensityRange {
                r_min: rng.byte(),
                r_max: rng.byte(),
                g_min: rng.byte(),
                g_max: rng.byte(),
                b_min: rng.byte(),
                b_max: rng.byte(),
            });
            // SAFETY: as above, 17 ranges.
            unsafe { (t.draw_glyph)(&d.info, &rc, &g.info, &origin, text, ranges.as_ptr()) };
            if fmt.bpp >= 8 {
                for y in 0..h {
                    for x in 0..w {
                        let cov = g.vpixel(origin.x + x, origin.y + y);
                        if cov >= 16 {
                            expect_px(&d, rc.left + x, rc.top + y, text, what);
                        } else if cov <= 1 {
                            let old = d.vpixel_in(&before, rc.left + x, rc.top + y);
                            expect_px(&d, rc.left + x, rc.top + y, old, what);
                        }
                    }
                }
            }
        }
        d.check(&before, &allow, what);
        calls += 1;
    }
    calls
}
