// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The blend fuzz body (fuzz_targets/blend.rs and tests/fuzz_regress.rs): blend_rects (AlphaBlend
// from a 32 bpp source, any BLENDFUNCTION) and gradient_rect (GradientFill rectangles both ways
// and triangles, vertices anywhere in the int range as the app's TRIVERTEX allows), on a
// destination of any format, each checked for writes outside its clipped rectangles.

fn vertex(inp: &mut In, w: i32, h: i32) -> TriVertex {
    let near = !inp.u8().is_multiple_of(4);
    TriVertex {
        x: if near {
            inp.range(-20, w + 20)
        } else {
            inp.wild()
        },
        y: if near {
            inp.range(-20, h + 20)
        } else {
            inp.wild()
        },
        red: inp.u16(),
        green: inp.u16(),
        blue: inp.u16(),
        alpha: inp.u16(),
    }
}

fn intersect(a: &Rect, b: &Rect) -> Option<Rect> {
    let r = Rect {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (r.left < r.right && r.top < r.bottom).then_some(r)
}

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let fmt = Fmt::pick(&mut inp);
    let d = Img::from_input(&mut inp, fmt, 200, 32, GUARD);
    let t = d.funcs();
    let (vw, vh) = (d.vw(), d.vh());
    let mut calls = 0;
    while inp.more() && calls < 10 {
        let before = d.buf.clone();
        let mut allow = Allow::new(&d);
        let what;
        if inp.bool() {
            what = "blend_rects";
            // dibdrv's AlphaBlend source: 32 bpp, BI_RGB or bit fields
            let sf = Fmt {
                comp: if inp.bool() { BI_RGB } else { BI_BITFIELDS },
                ..F8888
            };
            let sw = inp.range(1, vw + 40);
            let sh = inp.range(1, vh + 8);
            let shape = Shape::pick(&mut inp, sf, sw, sh);
            let mut rng = inp.rng();
            let s = Img::new(sf, sw, sh, shape, 0, &mut rng);
            // the destination rectangle and the source offset; the clipped rectangles lie in both
            let off = Point {
                x: inp.range(-vw, s.vw() - 1),
                y: inp.range(-vh, s.vh() - 1),
            };
            let span = Rect {
                left: (-off.x).max(0),
                top: (-off.y).max(0),
                right: (s.vw() - off.x).min(vw),
                bottom: (s.vh() - off.y).min(vh),
            };
            let Some(span) = intersect(
                &span,
                &Rect {
                    left: 0,
                    top: 0,
                    right: vw,
                    bottom: vh,
                },
            ) else {
                continue;
            };
            let rects: Vec<Rect> = (0..inp.range(1, 4))
                .filter_map(|_| intersect(&d.rect_in(&mut inp), &span))
                .collect();
            let blend = BlendFunction {
                blend_op: 0,
                blend_flags: 0,
                source_constant_alpha: inp.u8(),
                alpha_format: if inp.bool() { AC_SRC_ALPHA } else { 0 },
            };
            // SAFETY: every rectangle is inside the destination and, offset, inside the source.
            unsafe {
                (t.blend_rects)(
                    &d.info,
                    rects.len() as i32,
                    rects.as_ptr(),
                    &s.info,
                    &off,
                    blend,
                )
            };
            for r in &rects {
                allow.rect(r);
            }
        } else {
            what = "gradient_rect";
            let mode = inp.range(0, 2);
            let mut v = [
                vertex(&mut inp, vw, vh),
                vertex(&mut inp, vw, vh),
                vertex(&mut inp, vw, vh),
            ];
            // dibdrv's get_gradient_*_vertices order them and bound the area
            let bounds = if mode == GRADIENT_FILL_TRIANGLE {
                v.sort_by_key(|p| p.y);
                let xs = v.iter().map(|p| p.x);
                Rect {
                    left: xs.clone().min().unwrap(),
                    top: v[0].y,
                    right: xs.max().unwrap(),
                    bottom: v[2].y,
                }
            } else {
                if v[0].x > v[1].x {
                    v.swap(0, 1);
                }
                let (a, b) = (v[0], v[1]);
                if mode == GRADIENT_FILL_RECT_H {
                    Rect {
                        left: a.x,
                        top: a.y.min(b.y),
                        right: b.x,
                        bottom: a.y.max(b.y),
                    }
                } else {
                    if v[0].y > v[1].y {
                        v.swap(0, 1);
                    }
                    Rect {
                        left: v[0].x.min(v[1].x),
                        top: v[0].y,
                        right: v[0].x.max(v[1].x),
                        bottom: v[1].y,
                    }
                }
            };
            let Some(rc) = intersect(&d.rect_in(&mut inp), &bounds) else {
                continue;
            };
            // SAFETY: the rectangle is inside the destination; three vertices (two used for rects).
            unsafe { (t.gradient_rect)(&d.info, &rc, v.as_ptr(), mode) };
            allow.rect(&rc);
        }
        d.check(&before, &allow, what);
        calls += 1;
    }
    calls
}
