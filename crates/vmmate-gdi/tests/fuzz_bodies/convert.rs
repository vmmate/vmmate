// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The convert fuzz body (fuzz_targets/convert.rs and tests/fuzz_regress.rs): convert_to from a
// source of any format, shape and colour table (short tables, DIBINDEX entries, app bit-field
// masks) into a fresh destination of any format as dibdrv makes them (the source rectangle's size,
// maybe wider), with and without dithering; checked for writes outside the destination rows (the
// row padding included: Wine zeroes it), and for 8.8.8.8 to 8.8.8.8 against the source pixels.

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let sf = Fmt::pick(&mut inp);
    let s = Img::from_input(&mut inp, sf, 200, 24, 0);
    let mut calls = 0;
    while inp.more() && calls < 6 {
        let sr = s.rect_in(&mut inp);
        let (w, h) = (sr.right - sr.left, sr.bottom - sr.top);
        let df = Fmt::pick(&mut inp);
        let dw = inp.range(w, w + 12);
        let mut shape = Shape::pick_whole(&mut inp, df);
        shape.bottom_up = inp.bool();
        let mut rng = inp.rng();
        let mut d = Img::new(df, dw, h, shape, GUARD, &mut rng);
        let before = d.buf.clone();
        let mut allow = Allow::new(&d);
        allow.padding = true;
        allow.rect(&Rect {
            left: 0,
            top: 0,
            right: dw,
            bottom: h,
        });
        let dither = inp.bool() as i32;
        let info: *mut DibInfo = &mut d.info;
        // SAFETY: the source rectangle inside the source, a destination of its size (or wider).
        unsafe { (d.funcs().convert_to)(info, &s.info, &sr, dither) };
        d.check(&before, &allow, "convert_to");
        if df == F8888 && sf.bpp == 32 && sf.masks == M888 {
            for y in 0..h {
                for x in 0..w {
                    // a.8.8.8 to a.8.8.8 is a row copy (alpha kept, as Wine's memcpy)
                    let want = s.vpixel(sr.left + x, sr.top + y);
                    expect_px(&d, x, y, want, "convert_to 8888");
                }
            }
        }
        calls += 1;
    }
    calls
}
