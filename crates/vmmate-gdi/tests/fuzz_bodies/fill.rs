// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The fill fuzz body (fuzz_targets/fill.rs and tests/fuzz_regress.rs): solid_rects,
// pattern_rects, solid_line, create_rop_masks, create_dither_masks and the pixel/colour maps on
// one destination of any format, a sequence of calls per input. Every call is checked against a
// per-pixel model (the ROP of the pen, brush or hatch) and for writes outside its area.

/// The pixel at (x, y) of a raw pixel array (brush and/xor bits) in format fmt.
fn raw_px(bytes: &[u8], stride: usize, bpp: i32, x: i32, y: i32) -> u32 {
    let row = y as usize * stride;
    let bit = x as usize * bpp as usize;
    let p = row + bit / 8;
    match bpp {
        32 => u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap()),
        24 => u32::from_le_bytes([bytes[p], bytes[p + 1], bytes[p + 2], 0]),
        16 => u16::from_le_bytes([bytes[p], bytes[p + 1]]) as u32,
        8 => bytes[p] as u32,
        _ => ((bytes[p] >> (8 - bpp as usize - bit % 8)) as u32) & ((1 << bpp) - 1),
    }
}

fn bytes_of(v: &[u32]) -> &[u8] {
    // SAFETY: plain integers viewed as bytes.
    unsafe { core::slice::from_raw_parts(v.as_ptr().cast(), v.len() * 4) }
}

/// The visible pixels of img as a model grid (row-major, vw wide).
fn grid(img: &Img, bytes: &[u8]) -> Vec<u32> {
    let (w, h) = (img.vw(), img.vh());
    let mut g = Vec::with_capacity((w * h) as usize);
    for y in 0..h {
        for x in 0..w {
            g.push(img.vpixel_in(bytes, x, y));
        }
    }
    g
}

#[track_caller]
fn expect_grid(img: &Img, want: &[u32], allow: &Allow, what: &str) {
    let w = img.vw();
    for y in 0..img.vh() {
        for x in 0..w {
            if allow.get(x + img.info.rect.left, y + img.info.rect.top) {
                expect_px(img, x, y, want[(y * w + x) as usize], what);
            }
        }
    }
}

pub fn run(data: &[u8]) -> usize {
    let mut inp = In::new(data);
    let fmt = Fmt::pick(&mut inp);
    let d = Img::from_input(&mut inp, fmt, 260, 40, GUARD);
    let t = d.funcs();
    let mask = d.pixel_mask();
    let mut calls = 0;
    while inp.more() && calls < 12 {
        let before = d.buf.clone();
        let mut allow = Allow::new(&d);
        let vw = d.vw();
        let op = inp.u8() % 6;
        let what;
        match op {
            0 => {
                what = "solid_rects";
                let rects: Vec<Rect> = (0..inp.range(0, 5)).map(|_| d.rect_in(&mut inp)).collect();
                let and = if inp.bool() { 0 } else { inp.u32() };
                let xor = inp.u32();
                // SAFETY: rectangles inside the visible area (dibdrv contract).
                unsafe { (t.solid_rects)(&d.info, rects.len() as i32, rects.as_ptr(), and, xor) };
                let mut want = grid(&d, &before);
                for r in &rects {
                    allow.rect(r);
                    for y in r.top..r.bottom {
                        for x in r.left..r.right {
                            let p = &mut want[(y * vw + x) as usize];
                            *p = ((*p & and) ^ xor) & mask;
                        }
                    }
                }
                expect_grid(&d, &want, &allow, what);
            }
            1 => {
                what = "pattern_rects";
                let bw = if inp.u8().is_multiple_of(8) {
                    inp.range(1, 300)
                } else {
                    inp.range(1, 24)
                };
                let bh = inp.range(1, 24);
                let mut rng = inp.rng();
                let brush = Img::new(fmt, bw, bh, Shape::PLAIN, 0, &mut rng);
                let n = (brush.info.stride * bh) as usize / 4;
                let and: Vec<u32> = (0..n).map(|_| rng.next() as u32).collect();
                let xor: Vec<u32> = (0..n).map(|_| rng.next() as u32).collect();
                let use_and = inp.bool();
                let bits = RopMaskBits {
                    and: if use_and {
                        and.as_ptr() as *mut _
                    } else {
                        core::ptr::null_mut()
                    },
                    xor: xor.as_ptr() as *mut _,
                };
                let origin = Point {
                    x: inp.wild(),
                    y: inp.wild(),
                };
                let rects: Vec<Rect> = (0..inp.range(0, 4)).map(|_| d.rect_in(&mut inp)).collect();
                // SAFETY: rectangles inside the visible area, brush-sized and/xor arrays in the
                // destination's format (dibdrv contract).
                unsafe {
                    (t.pattern_rects)(
                        &d.info,
                        rects.len() as i32,
                        rects.as_ptr(),
                        &origin,
                        &brush.info,
                        &bits,
                    )
                };
                let bs = brush.info.stride as usize;
                let mut want = grid(&d, &before);
                for r in &rects {
                    allow.rect(r);
                    for y in r.top..r.bottom {
                        let by = (y as i64 - origin.y as i64).rem_euclid(bh as i64) as i32;
                        for x in r.left..r.right {
                            let bx = (x as i64 - origin.x as i64).rem_euclid(bw as i64) as i32;
                            let xp = raw_px(bytes_of(&xor), bs, fmt.bpp, bx, by);
                            let p = &mut want[(y * vw + x) as usize];
                            *p = if use_and {
                                (*p & raw_px(bytes_of(&and), bs, fmt.bpp, bx, by)) ^ xp
                            } else {
                                xp
                            } & mask;
                        }
                    }
                }
                expect_grid(&d, &want, &allow, what);
            }
            2 => {
                what = "solid_line";
                let start = Point {
                    x: inp.range(0, vw - 1),
                    y: inp.range(0, d.vh() - 1),
                };
                let mut p = LineParams {
                    err_start: inp.wild(),
                    err_add_1: inp.wild(),
                    err_add_2: inp.wild(),
                    bias: inp.range(0, 1),
                    length: inp.range(0, 400) as u32,
                    x_inc: if inp.bool() { 1 } else { -1 },
                    y_inc: if inp.bool() { 1 } else { -1 },
                    x_major: inp.bool() as i32,
                };
                // dibdrv clips the line: keep the steps that stay inside the visible area
                let (mut x, mut y, mut err) = (start.x, start.y, p.err_start);
                let mut pts = Vec::new();
                for _ in 0..p.length {
                    if x < 0 || y < 0 || x >= vw || y >= d.vh() {
                        break;
                    }
                    pts.push((x, y));
                    let minor = err.wrapping_add(p.bias) > 0;
                    err = if minor {
                        err.wrapping_add(p.err_add_1)
                    } else {
                        err.wrapping_add(p.err_add_2)
                    };
                    if p.x_major != 0 {
                        x += p.x_inc;
                        y += if minor { p.y_inc } else { 0 };
                    } else {
                        y += p.y_inc;
                        x += if minor { p.x_inc } else { 0 };
                    }
                }
                p.length = pts.len() as u32;
                let (and, xor) = (inp.u32(), inp.u32());
                // SAFETY: every step of the line is inside the visible area (dibdrv contract).
                unsafe { (t.solid_line)(&d.info, &start, &p, and, xor) };
                let mut want = grid(&d, &before);
                for &(x, y) in &pts {
                    allow.point(x, y);
                    let q = &mut want[(y * vw + x) as usize];
                    *q = ((*q & and) ^ xor) & mask;
                }
                expect_grid(&d, &want, &allow, what);
            }
            3 | 4 => {
                // the 8x8 hatch or dither brush in the destination's format
                let mut rng = inp.rng();
                let and = Img::new(fmt, 8, 8, Shape::PLAIN, GUARD, &mut rng);
                let xor = Img::new(fmt, 8, 8, Shape::PLAIN, GUARD, &mut rng);
                // dibdrv's brush DIB: the destination's format and colour table, 8x8
                let mut binfo = d.info;
                binfo.width = 8;
                binfo.height = 8;
                binfo.rect = and.info.rect;
                binfo.stride = and.info.stride;
                binfo.bits = and.info.bits;
                let (ab, xb) = (and.buf.clone(), xor.buf.clone());
                let mut bits = RopMaskBits {
                    and: and.info.bits.ptr.cast(),
                    xor: xor.info.bits.ptr.cast(),
                };
                let mut all = Allow::new(&and);
                all.rect(&Rect {
                    left: 0,
                    top: 0,
                    right: 8,
                    bottom: 8,
                });
                if op == 3 {
                    what = "create_rop_masks";
                    let hatch: [u8; 8] = core::array::from_fn(|_| inp.u8());
                    let fg = RopMask {
                        and: inp.u32(),
                        xor: inp.u32(),
                    };
                    let bg = RopMask {
                        and: inp.u32(),
                        xor: inp.u32(),
                    };
                    // SAFETY: an 8x8 brush DIB and its two 8x8 buffers (dibdrv contract).
                    unsafe { (t.create_rop_masks)(&binfo, hatch.as_ptr(), &fg, &bg, &mut bits) };
                    for y in 0..8 {
                        for x in 0..8 {
                            let m = if hatch[y as usize] & (0x80 >> x) != 0 {
                                fg
                            } else {
                                bg
                            };
                            expect_px(&and, x, y, m.and, what);
                            expect_px(&xor, x, y, m.xor, what);
                        }
                    }
                } else {
                    what = "create_dither_masks";
                    if !fmt.palette() {
                        continue; // a no-op left to Wine for the direct-colour formats
                    }
                    let rop = pick_rop2(&mut inp);
                    let color = inp.u32();
                    // SAFETY: as above.
                    unsafe { (t.create_dither_masks)(&binfo, rop, color, &mut bits) };
                }
                and.check(&ab, &all, what);
                xor.check(&xb, &all, what);
            }
            _ => {
                what = "pixel maps";
                let (x, y) = (inp.range(0, vw - 1), inp.range(0, d.vh() - 1));
                let c = inp.u32();
                let px = inp.u32();
                // SAFETY: a visible pixel; the maps take any value.
                let (got, _, _) = unsafe {
                    (
                        (t.get_pixel)(&d.info, x, y),
                        (t.colorref_to_pixel)(&d.info, c),
                        (t.pixel_to_colorref)(&d.info, px),
                    )
                };
                assert_eq!(got, d.vpixel(x, y), "get_pixel ({x}, {y}) fmt {:?}", d.fmt);
            }
        }
        d.check(&before, &allow, what);
        calls += 1;
    }
    calls
}
