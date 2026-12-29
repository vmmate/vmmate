// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The blit fuzz body (fuzz_targets/blit.rs and tests/fuzz_regress.rs): copy_rect between two DIBs
// of one format or within one DIB (any overlap, flags as dibdrv's get_overlap computes them),
// checked pixel by pixel against the ROP2 of the original source and destination, and mask_rect
// from a 1 bpp source, checked for writes outside its rectangle.

const OVERLAP_LEFT: i32 = 0x01;
const OVERLAP_ABOVE: i32 = 0x04;

/// dibdrv's get_overlap for a copy within one DIB (rectangles in visible coordinates).
fn overlap(dst: &Rect, src: &Rect) -> i32 {
    let (h, sh) = (dst.bottom - dst.top, src.bottom - src.top);
    if dst.right <= src.left || dst.left >= src.right {
        return 0;
    }
    if src.top >= dst.top + h || src.top + sh <= dst.top {
        return 0;
    }
    let mut ret = 0;
    if dst.top < src.top {
        ret |= OVERLAP_ABOVE;
    } else if dst.top > src.top {
        ret |= OVERLAP_BELOW;
    }
    if dst.left < src.left {
        ret |= OVERLAP_LEFT;
    } else if dst.left > src.left {
        ret |= OVERLAP_RIGHT;
    }
    ret
}

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let fmt = Fmt::pick(&mut inp);
    let d = Img::from_input(&mut inp, fmt, 260, 32, GUARD);
    let t = d.funcs();
    let mask = d.pixel_mask();
    let mut calls = 0;
    while inp.more() && calls < 10 {
        let before = d.buf.clone();
        let mut allow = Allow::new(&d);
        let rc = d.rect_in(&mut inp);
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        allow.rect(&rc);
        let what;
        if !inp.u8().is_multiple_of(3) {
            what = "copy_rect";
            let rop = pick_rop2(&mut inp);
            let shared = inp.u8().is_multiple_of(3);
            let src = (!shared).then(|| {
                let sw = inp.range(w.max(1), w.max(1) + 40);
                let sh = inp.range(h.max(1), h.max(1) + 8);
                let shape = Shape::pick(&mut inp, fmt, sw, sh);
                let mut rng = inp.rng();
                Img::new(fmt, sw, sh, shape, 0, &mut rng)
            });
            let (s_info, svw, svh) = match &src {
                Some(s) => (s.info, s.vw(), s.vh()),
                None => (d.info, d.vw(), d.vh()),
            };
            if svw < w || svh < h {
                continue; // a sub-rectangle too small for the copy: dibdrv clips it first
            }
            let origin = Point {
                x: inp.range(0, svw - w),
                y: inp.range(0, svh - h),
            };
            let srect = Rect {
                left: origin.x,
                top: origin.y,
                right: origin.x + w,
                bottom: origin.y + h,
            };
            let ov = if shared { overlap(&rc, &srect) } else { 0 };
            // SAFETY: rectangles inside both DIBs, same format, overlap flags as dibdrv sets them.
            unsafe { (t.copy_rect)(&d.info, &rc, &s_info, &origin, rop, ov) };
            for y in 0..h {
                for x in 0..w {
                    let sv = match &src {
                        Some(s) => s.vpixel(origin.x + x, origin.y + y),
                        None => d.vpixel_in(&before, origin.x + x, origin.y + y),
                    };
                    let dv = d.vpixel_in(&before, rc.left + x, rc.top + y);
                    expect_px(&d, rc.left + x, rc.top + y, rop2(rop, dv, sv) & mask, what);
                }
            }
        } else {
            what = "mask_rect";
            let rop = pick_rop2(&mut inp);
            let mf = FIXED[FIXED.len() - 1];
            let sw = inp.range(w.max(1), w.max(1) + 40);
            let sh = inp.range(h.max(1), h.max(1) + 8);
            let mut shape = Shape::pick(&mut inp, mf, sw, sh);
            shape.rect = None;
            let mut rng = inp.rng();
            let s = Img::new(mf, sw, sh, shape, 0, &mut rng);
            let origin = Point {
                x: inp.range(0, sw - w),
                y: inp.range(0, sh - h),
            };
            // SAFETY: the rectangle inside the destination, the 1 bpp source covers it.
            unsafe { (t.mask_rect)(&d.info, &rc, &s.info, &origin, rop) };
        }
        d.check(&before, &allow, what);
        calls += 1;
    }
    calls
}
