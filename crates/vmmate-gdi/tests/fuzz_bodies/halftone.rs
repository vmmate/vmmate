// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The halftone fuzz body (fuzz_targets/halftone.rs and tests/fuzz_regress.rs): StretchBlt
// HALFTONE as stretch_bitmapinfo calls it, for every format (the source converted to the
// destination's first). The coordinates are the app's (any value, mirrored either way); the
// visible rectangles are what get_vis_rectangles / intersect_vis_rectangles leave: non-empty,
// inside the DIB and inside the coordinates' bounding rectangle. The destination DIB is the
// destination rectangle's size at 0,0 ("the destination rectangle is always stored at 0,0").
// Checked for writes outside the destination rectangle, and for 8.8.8.8 and 24 bpp the fast path
// against the reference port, byte for byte.

/// get_bounding_rect as win32u computes it (int arithmetic, wrapping): get_vis_rectangles clips
/// the same rectangle, so a visible rectangle always lies inside what the primitive computes.
fn bounding(x: i32, y: i32, w: i32, h: i32) -> [i64; 4] {
    let (mut l, mut t, mut r, mut b) = (x, y, x.wrapping_add(w), y.wrapping_add(h));
    if l > r {
        (l, r) = (r.wrapping_add(1), l.wrapping_add(1));
    }
    if t > b {
        (t, b) = (b.wrapping_add(1), t.wrapping_add(1));
    }
    [l, t, r, b].map(|v| v as i64)
}

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let fmt = Fmt::pick(&mut inp);
    let big = inp.u8().is_multiple_of(8);
    let lim = if big { 600 } else { 48 };
    let (sw, sh) = (inp.range(1, lim), inp.range(1, lim.min(200)));
    let shape = Shape::pick_whole(&mut inp, fmt);
    let mut rng = inp.rng();
    let s = Img::new(fmt, sw, sh, shape, 0, &mut rng);
    let (csx, csy, scw, sch) = if inp.u8().is_multiple_of(8) {
        (inp.wild(), inp.wild(), inp.wild(), inp.wild())
    } else {
        let (x, y) = (inp.range(-8, sw), inp.range(-8, sh));
        let (w, h) = (inp.range(1, sw + 8), inp.range(1, sh + 8));
        // mirrored: x + width is the far edge
        let (x, w) = if inp.bool() { (x + w - 1, -w) } else { (x, w) };
        let (y, h) = if inp.bool() { (y + h - 1, -h) } else { (y, h) };
        (x, y, w, h)
    };
    let b = bounding(csx, csy, scw, sch);
    let mut clip = [
        b[0].max(0),
        b[1].max(0),
        b[2].min(sw as i64),
        b[3].min(sh as i64),
    ];
    let (csx, csy, scw, sch) = if clip[0] >= clip[2] || clip[1] >= clip[3] {
        // nothing visible: get_vis_rectangles skips the blit; blit the whole source instead
        clip = [0, 0, sw as i64, sh as i64];
        (0, 0, sw, sh)
    } else {
        (csx, csy, scw, sch)
    };
    let [cl, ct, cr, cb] = clip.map(|v| v as i32);
    let vl = inp.range(cl, cr - 1);
    let vt = inp.range(ct, cb - 1);
    let vis = Rect {
        left: vl,
        top: vt,
        right: inp.range(vl + 1, cr),
        bottom: inp.range(vt + 1, cb),
    };
    let sc = BitbltCoords {
        x: csx,
        y: csy,
        width: scw,
        height: sch,
        visrect: vis,
        ..Default::default()
    };
    let (dw, dh) = (inp.range(1, lim), inp.range(1, lim.min(200)));
    let (mx, my) = (inp.u8().is_multiple_of(4), inp.u8().is_multiple_of(4));
    let dc = BitbltCoords {
        x: if mx { dw - 1 } else { 0 },
        y: if my { dh - 1 } else { 0 },
        width: if mx { -dw } else { dw },
        height: if my { -dh } else { dh },
        visrect: Rect {
            left: 0,
            top: 0,
            right: dw,
            bottom: dh,
        },
        ..Default::default()
    };
    // halftone_1/4 start each destination byte from zero (as Wine's do): past the rectangle's
    // width those bits are the row padding of stretch_bitmapinfo's DIB, so it is exactly as wide
    let sub = fmt.bpp < 8;
    let mut shape = Shape::pick_whole(&mut inp, fmt);
    shape.bottom_up = inp.bool();
    let (ew, eh) = if sub {
        (0, 0)
    } else {
        (inp.range(0, 2), inp.range(0, 2))
    };
    let d = Img::new(fmt, dw + ew, dh + eh, shape, GUARD, &mut rng);
    let before = d.buf.clone();
    let mut allow = Allow::new(&d);
    allow.padding = sub;
    allow.rect(&dc.visrect);
    // SAFETY: as dibdrv calls it (valid DIBs, the destination covers its rectangle).
    unsafe { (d.funcs().halftone)(&d.info, &dc, &s.info, &sc) };
    d.check(&before, &allow, "halftone");
    let reference = match fmt.table() {
        0 => {
            Some(halftone::halftone_888_ref as fn(&DibInfo, &BitbltCoords, &DibInfo, &BitbltCoords))
        }
        2 => {
            Some(halftone::halftone_24_ref as fn(&DibInfo, &BitbltCoords, &DibInfo, &BitbltCoords))
        }
        _ => None,
    };
    if let Some(f) = reference {
        let mut r = Img::new(fmt, dw + ew, dh + eh, shape, GUARD, &mut Rng(1));
        r.buf.copy_from_slice(&before);
        r.fix();
        f(&r.info, &dc, &s.info, &sc);
        if r.buf != d.buf {
            let i = r.buf.iter().zip(&d.buf).position(|(a, b)| a != b).unwrap();
            panic!(
                "halftone fast path differs from the reference port at byte {i}; fmt {fmt:?} src {sc:?} dst {dc:?}"
            );
        }
    }
    1
}
