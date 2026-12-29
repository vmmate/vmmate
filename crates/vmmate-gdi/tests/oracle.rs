//! Differential tests: every Rust DIB primitive against Wine's own `primitives.c` (compiled
//! from the reference source tree by build.rs, same compiler and flags as win32u.so), on random
//! inputs, comparing every byte of the destination buffers including guard bytes around them.
//! Without the Wine tree (`cfg(wine_oracle)` unset) the tests are skipped.
//!
//! `VMMATE_GDI_ITERS=N` scales the iteration counts (default 1); `bench_vs_wine` (ignored) times
//! the hottest primitives against Wine's.

#![cfg(wine_oracle)]
#![allow(
    clippy::undocumented_unsafe_blocks,
    reason = "test harness: every unsafe call feeds both implementations the same well-formed DIBs"
)]

use std::time::Instant;
use vmmate_gdi::types::c::*;
use vmmate_gdi::*;

unsafe extern "C" {
    static funcs_8888: PrimitiveFuncs;
    static funcs_32: PrimitiveFuncs;
    static funcs_24: PrimitiveFuncs;
    static funcs_555: PrimitiveFuncs;
    static funcs_16: PrimitiveFuncs;
    static funcs_8: PrimitiveFuncs;
    static funcs_4: PrimitiveFuncs;
    static funcs_1: PrimitiveFuncs;
    fn oracle_layout(which: i32) -> i32;
}

fn iters(n: usize) -> usize {
    n * std::env::var("VMMATE_GDI_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1)
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn u32(&mut self) -> u32 {
        self.next() as u32
    }
    fn range(&mut self, lo: i32, hi: i32) -> i32 {
        // [lo, hi)
        if hi <= lo {
            lo
        } else {
            lo + (self.next() % (hi - lo) as u64) as i32
        }
    }
    fn bool(&mut self) -> bool {
        self.next() & 1 != 0
    }
    fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fmt {
    F8888,
    Bgr32,
    F101010,
    F565in32,
    F24,
    F555,
    F565,
    F8,
    F4,
    F1,
}

/// Destinations: since WX-4e every raster format has every slot in Rust (but
/// `create_dither_masks` of the direct-colour formats, a no-op there).
const DST_ALL: [Fmt; 10] = ALL;
const ALL: [Fmt; 10] = [
    Fmt::F8888,
    Fmt::Bgr32,
    Fmt::F101010,
    Fmt::F565in32,
    Fmt::F24,
    Fmt::F555,
    Fmt::F565,
    Fmt::F8,
    Fmt::F4,
    Fmt::F1,
];

fn shift_len(mask: u32) -> (i32, i32) {
    if mask == 0 {
        return (0, 0);
    }
    (
        mask.trailing_zeros() as i32,
        (mask >> mask.trailing_zeros()).trailing_ones() as i32,
    )
}

const GUARD: usize = 64;

enum Sub {
    No,
    Rand,
}

struct Img {
    fmt: Fmt,
    buf: Vec<u8>,
    off: usize,
    info: DibInfo,
    pal: Vec<RgbQuad>,
}

impl Img {
    fn new(f: Fmt, w: i32, h: i32, r: &mut Rng, bottom_up: bool, sub_rect: bool) -> Img {
        let (bpp, masks, comp) = match f {
            Fmt::F8888 => (
                32,
                [0xff0000, 0xff00, 0xff],
                if r.bool() { BI_RGB } else { BI_BITFIELDS },
            ),
            Fmt::Bgr32 => (32, [0xff, 0xff00, 0xff0000], BI_BITFIELDS),
            Fmt::F101010 => (32, [0x3ff00000, 0xffc00, 0x3ff], BI_BITFIELDS),
            Fmt::F565in32 => (32, [0xf800, 0x7e0, 0x1f], BI_BITFIELDS),
            Fmt::F24 => (24, [0, 0, 0], BI_RGB),
            Fmt::F555 => (16, [0x7c00, 0x3e0, 0x1f], BI_RGB),
            Fmt::F565 => (16, [0xf800, 0x7e0, 0x1f], BI_BITFIELDS),
            Fmt::F8 => (8, [0, 0, 0], BI_RGB),
            Fmt::F4 => (4, [0, 0, 0], BI_RGB),
            Fmt::F1 => (1, [0, 0, 0], BI_RGB),
        };
        let stride = ((w * bpp + 31) >> 3) & !3;
        let size = GUARD * 2 + (stride * h) as usize;
        let mut buf = vec![0u8; size];
        for b in buf.iter_mut() {
            *b = r.byte();
        }
        let funcs: *const PrimitiveFuncs = match f {
            Fmt::F8888 => &raw const funcs_8888,
            Fmt::Bgr32 | Fmt::F101010 | Fmt::F565in32 => &raw const funcs_32,
            Fmt::F24 => &raw const funcs_24,
            Fmt::F555 => &raw const funcs_555,
            Fmt::F565 => &raw const funcs_16,
            Fmt::F8 => &raw const funcs_8,
            Fmt::F4 => &raw const funcs_4,
            Fmt::F1 => &raw const funcs_1,
        };
        let pal: Vec<RgbQuad> = if bpp <= 8 && r.range(0, 4) != 0 {
            (0..256)
                .map(|_| RgbQuad {
                    blue: r.byte(),
                    green: r.byte(),
                    red: r.byte(),
                    reserved: 0,
                })
                .collect()
        } else {
            Vec::new()
        };
        let rect = if sub_rect {
            let l = r.range(0, w / 4 + 1);
            let t = r.range(0, h / 4 + 1);
            Rect {
                left: l,
                top: t,
                right: r.range(l + 1, w + 1),
                bottom: r.range(t + 1, h + 1),
            }
        } else {
            Rect {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            }
        };
        let (rs, rl) = shift_len(masks[0]);
        let (gs, gl) = shift_len(masks[1]);
        let (bs, bl) = shift_len(masks[2]);
        let mut img = Img {
            fmt: f,
            buf,
            off: 0,
            info: DibInfo {
                bit_count: bpp,
                width: w,
                height: h,
                compression: comp,
                rect,
                stride: if bottom_up { -stride } else { stride },
                bits: GdiImageBits {
                    ptr: core::ptr::null_mut(),
                    is_copy: 0,
                    free: None,
                    param: core::ptr::null_mut(),
                },
                red_mask: masks[0],
                green_mask: masks[1],
                blue_mask: masks[2],
                red_shift: rs,
                green_shift: gs,
                blue_shift: bs,
                red_len: rl,
                green_len: gl,
                blue_len: bl,
                color_table: core::ptr::null(),
                color_table_size: 0,
                funcs,
            },
            pal,
        };
        img.off = if bottom_up {
            GUARD + (stride * (h - 1)) as usize
        } else {
            GUARD
        };
        img.fix();
        img
    }

    fn rnd(f: Fmt, w: i32, h: i32, r: &mut Rng, sub: Sub) -> Img {
        let bu = r.bool();
        let sr = match sub {
            Sub::No => false,
            Sub::Rand => r.bool(),
        };
        Img::new(f, w, h, r, bu, sr)
    }

    fn fix(&mut self) {
        self.info.bits.ptr = unsafe { self.buf.as_mut_ptr().add(self.off) };
        if !self.pal.is_empty() {
            self.info.color_table = self.pal.as_ptr();
            if self.info.color_table_size == 0 {
                self.info.color_table_size = 1 << self.info.bit_count.min(8);
            }
        }
    }

    /// For a palette DIB with its own table: maybe a shorter `color_table_size` (Wine's
    /// `biClrUsed`) and maybe DIBINDEX entries (`0x10ff` high word). Entries past a shortened
    /// size are zeroed: Wine reads a destination table past its size in `blend_rects_8/4/1`
    /// (indexed by whatever the pixels hold) and `color_tables_match` (1 << bpp entries), heap
    /// over-reads vmmate-gdi defines as black; everywhere else only `color_table_size` entries
    /// are read (`convert_to_short_color_table` checks that for sources).
    fn vary_table(&mut self, r: &mut Rng) {
        if self.pal.is_empty() {
            return;
        }
        if r.range(0, 3) == 0 {
            let full = 1 << self.info.bit_count.min(8);
            self.info.color_table_size = r.range(1, full + 1) as u32;
        }
        if r.range(0, 4) == 0 {
            for q in self.pal.iter_mut() {
                if r.range(0, 3) == 0 {
                    q.red = 0xff;
                    q.reserved = 0x10;
                }
            }
        }
        let size = self.info.color_table_size as usize;
        for q in self.pal.iter_mut().skip(size) {
            *q = RgbQuad::default();
        }
    }

    fn dup(&self) -> Img {
        let mut i = Img {
            fmt: self.fmt,
            buf: self.buf.clone(),
            off: self.off,
            info: self.info,
            pal: self.pal.clone(),
        };
        i.fix();
        i
    }

    /// visible width/height (primitive coordinates are relative to `rect`)
    fn vw(&self) -> i32 {
        self.info.rect.right - self.info.rect.left
    }
    fn vh(&self) -> i32 {
        self.info.rect.bottom - self.info.rect.top
    }
}

fn rand_rect(r: &mut Rng, w: i32, h: i32) -> Rect {
    let l = r.range(0, w);
    let t = r.range(0, h);
    Rect {
        left: l,
        top: t,
        right: r.range(l + 1, w + 1),
        bottom: r.range(t + 1, h + 1),
    }
}

fn table(f: &PrimitiveFuncs, fmt: usize) -> PrimitiveFuncs {
    overlay(fmt, f, |_, _| false).0
}

fn wine_table(img: &Img) -> (PrimitiveFuncs, PrimitiveFuncs) {
    let w = unsafe { *img.info.funcs };
    let tables: [*const PrimitiveFuncs; 8] = [
        &raw const funcs_8888,
        &raw const funcs_32,
        &raw const funcs_24,
        &raw const funcs_555,
        &raw const funcs_16,
        &raw const funcs_8,
        &raw const funcs_4,
        &raw const funcs_1,
    ];
    let idx = tables
        .iter()
        .position(|&t| t == img.info.funcs)
        .expect("a known table");
    (w, table(&w, idx))
}

/// Fails unless the Rust table really replaced Wine's slot (so a comparison can't pass by
/// running Wine's function twice).
#[track_caller]
fn replaced(wine: usize, rust: usize, what: &str) {
    assert_ne!(wine, rust, "{what}: slot still Wine's");
}

fn new_dst(r: &mut Rng) -> Img {
    new_dst_in(r, &DST_ALL)
}

/// A random destination of one of `fmts`: random size, both ways up, maybe a sub-rectangle,
/// palette formats maybe with a short or DIBINDEX-carrying own table.
fn new_dst_in(r: &mut Rng, fmts: &[Fmt]) -> Img {
    let f = fmts[r.range(0, fmts.len() as i32) as usize];
    let (w, h) = (r.range(1, 70), r.range(1, 40));
    let bu = r.bool();
    let sr = r.bool();
    let mut img = Img::new(f, w, h, r, bu, sr);
    img.vary_table(r);
    img
}

#[track_caller]
fn same(a: &Img, b: &Img, what: &str, case: usize) {
    if a.buf != b.buf {
        let i = a.buf.iter().zip(&b.buf).position(|(x, y)| x != y).unwrap();
        panic!(
            "{what}: case {case}: byte {i} differs (wine {:#x}, rust {:#x}); dib {:?}",
            a.buf[i], b.buf[i], a.info
        );
    }
}

#[test]
fn layout_matches_wine() {
    let want = [
        (0, core::mem::size_of::<DibInfo>()),
        (1, core::mem::offset_of!(DibInfo, bits)),
        (2, core::mem::offset_of!(DibInfo, red_mask)),
        (3, core::mem::offset_of!(DibInfo, color_table)),
        (4, core::mem::offset_of!(DibInfo, funcs)),
        (5, core::mem::size_of::<PrimitiveFuncs>()),
        (6, core::mem::size_of::<BitbltCoords>()),
        (7, core::mem::size_of::<LineParams>()),
        (8, core::mem::size_of::<StretchParams>()),
        (9, core::mem::size_of::<IntensityRange>()),
        (10, core::mem::size_of::<FontGammaRamp>()),
        (11, core::mem::size_of::<TriVertex>()),
        (12, core::mem::size_of::<BlendFunction>()),
        (13, core::mem::offset_of!(PrimitiveFuncs, halftone)),
    ];
    for (k, v) in want {
        assert_eq!(unsafe { oracle_layout(k) }, v as i32, "layout probe {k}");
    }
}

#[test]
fn solid_rects() {
    let mut r = Rng(0x5eed_0001);
    for case in 0..iters(3000) {
        let a = new_dst(&mut r);
        let mut b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(
            wt.solid_rects as usize,
            rt.solid_rects as usize,
            "solid_rects",
        );
        let rects: Vec<Rect> = (0..r.range(1, 5))
            .map(|_| rand_rect(&mut r, a.vw(), a.vh()))
            .collect();
        let and = if r.bool() { 0 } else { r.u32() };
        let xor = r.u32();
        let mut a = a;
        unsafe {
            (wt.solid_rects)(&a.info, rects.len() as i32, rects.as_ptr(), and, xor);
            (rt.solid_rects)(&b.info, rects.len() as i32, rects.as_ptr(), and, xor);
        }
        a.fix();
        b.fix();
        same(&a, &b, "solid_rects", case);
    }
}

#[test]
fn solid_line() {
    let mut r = Rng(0x5eed_0002);
    for case in 0..iters(3000) {
        let a = new_dst(&mut r);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(wt.solid_line as usize, rt.solid_line as usize, "solid_line");
        let (vw, vh) = (a.vw(), a.vh());
        let start = Point {
            x: r.range(0, vw),
            y: r.range(0, vh),
        };
        let x_inc = if r.bool() { 1 } else { -1 };
        let y_inc = if r.bool() { 1 } else { -1 };
        let room_x = if x_inc > 0 { vw - start.x } else { start.x + 1 };
        let room_y = if y_inc > 0 { vh - start.y } else { start.y + 1 };
        let p = LineParams {
            err_start: r.range(-20, 20),
            err_add_1: r.range(-30, 0),
            err_add_2: r.range(0, 30),
            bias: r.range(0, 2),
            length: r.range(0, room_x.min(room_y) + 1) as u32,
            x_inc,
            y_inc,
            x_major: r.bool() as i32,
        };
        let (and, xor) = (r.u32(), r.u32());
        unsafe {
            (wt.solid_line)(&a.info, &start, &p, and, xor);
            (rt.solid_line)(&b.info, &start, &p, and, xor);
        }
        same(&a, &b, "solid_line", case);
    }
}

#[test]
fn pattern_rects() {
    let mut r = Rng(0x5eed_0003);
    for case in 0..iters(2000) {
        let a = new_dst(&mut r);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(
            wt.pattern_rects as usize,
            rt.pattern_rects as usize,
            "pattern_rects",
        );
        let (bw, bh) = (r.range(1, 17), r.range(1, 17));
        let bf = match a.info.bit_count {
            32 => Fmt::F8888,
            _ => a.fmt,
        };
        let brush = Img::new(bf, bw, bh, &mut r, false, false);
        let n = (brush.info.stride * bh) as usize / 4;
        let and: Vec<u32> = (0..n).map(|_| r.u32()).collect();
        let xor: Vec<u32> = (0..n).map(|_| r.u32()).collect();
        let bits = RopMaskBits {
            and: if r.bool() {
                core::ptr::null_mut()
            } else {
                and.as_ptr() as *mut _
            },
            xor: xor.as_ptr() as *mut _,
        };
        let origin = Point {
            x: r.range(-40, 40),
            y: r.range(-40, 40),
        };
        let rects: Vec<Rect> = (0..r.range(1, 4))
            .map(|_| rand_rect(&mut r, a.vw(), a.vh()))
            .collect();
        unsafe {
            (wt.pattern_rects)(
                &a.info,
                rects.len() as i32,
                rects.as_ptr(),
                &origin,
                &brush.info,
                &bits,
            );
            (rt.pattern_rects)(
                &b.info,
                rects.len() as i32,
                rects.as_ptr(),
                &origin,
                &brush.info,
                &bits,
            );
        }
        same(&a, &b, "pattern_rects", case);
    }
}

#[test]
fn copy_rect() {
    let mut r = Rng(0x5eed_0004);
    for case in 0..iters(4000) {
        let mut a = new_dst(&mut r);
        let shared = r.range(0, 3) == 0;
        let (vw, vh) = (a.vw(), a.vh());
        let rc = rand_rect(&mut r, vw, vh);
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let rop = r.range(1, 17);
        let overlap = r.range(0, 16);
        let (wt, rt) = wine_table(&a);
        replaced(wt.copy_rect as usize, rt.copy_rect as usize, "copy_rect");
        let fmt = a.info.bit_count;
        if shared {
            let origin = Point {
                x: r.range(0, vw - w + 1),
                y: r.range(0, vh - h + 1),
            };
            if fmt == 1
                && (wine_rev_align_bug(&a.info, &rc, &a.info, &origin, rop, overlap)
                    || wine_rev_shr_bug(&a.info, &rc, &a.info, &origin, rop, overlap))
            {
                continue;
            }
            let mut b = a.dup();
            unsafe {
                (wt.copy_rect)(&a.info, &rc, &a.info, &origin, rop, overlap);
                (rt.copy_rect)(&b.info, &rc, &b.info, &origin, rop, overlap);
            }
            a.fix();
            b.fix();
            same(&a, &b, "copy_rect (same bitmap)", case);
        } else {
            let (sf, sub) = match fmt {
                32 => (Fmt::F8888, Sub::No),
                _ => (a.fmt, Sub::Rand),
            };
            let s = Img::rnd(sf, r.range(w, w + 20), r.range(h, h + 20), &mut r, sub);
            if s.vw() < w || s.vh() < h {
                continue;
            }
            let origin = Point {
                x: r.range(0, s.vw() - w + 1),
                y: r.range(0, s.vh() - h + 1),
            };
            if fmt == 1
                && (wine_rev_align_bug(&a.info, &rc, &s.info, &origin, rop, overlap)
                    || wine_rev_shr_bug(&a.info, &rc, &s.info, &origin, rop, overlap))
            {
                continue;
            }
            let b = a.dup();
            unsafe {
                (wt.copy_rect)(&a.info, &rc, &s.info, &origin, rop, overlap);
                (rt.copy_rect)(&b.info, &rc, &s.info, &origin, rop, overlap);
            }
            same(&a, &b, "copy_rect", case);
        }
    }
}

#[test]
fn blend_rects() {
    let mut r = Rng(0x5eed_0005);
    for case in 0..iters(3000) {
        let a = new_dst_in(&mut r, &ALL);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(
            wt.blend_rects as usize,
            rt.blend_rects as usize,
            "blend_rects",
        );
        let (vw, vh) = (a.vw(), a.vh());
        let s = Img::rnd(
            if r.bool() { Fmt::F8888 } else { Fmt::Bgr32 },
            vw + 8,
            vh + 8,
            &mut r,
            Sub::No,
        );
        let off = Point {
            x: r.range(0, 8),
            y: r.range(0, 8),
        };
        let rects: Vec<Rect> = (0..r.range(1, 4))
            .map(|_| rand_rect(&mut r, vw, vh))
            .collect();
        let sca = if r.range(0, 3) == 0 { 255 } else { r.byte() };
        let bf = BlendFunction {
            blend_op: 0,
            blend_flags: 0,
            source_constant_alpha: sca,
            alpha_format: r.range(0, 2) as u8,
        };
        unsafe {
            (wt.blend_rects)(
                &a.info,
                rects.len() as i32,
                rects.as_ptr(),
                &s.info,
                &off,
                bf,
            );
            (rt.blend_rects)(
                &b.info,
                rects.len() as i32,
                rects.as_ptr(),
                &s.info,
                &off,
                bf,
            );
        }
        same(&a, &b, "blend_rects", case);
    }
}

fn vertex(r: &mut Rng, w: i32, h: i32) -> TriVertex {
    TriVertex {
        x: r.range(-10, w + 10),
        y: r.range(-10, h + 10),
        red: r.next() as u16,
        green: r.next() as u16,
        blue: r.next() as u16,
        alpha: r.next() as u16,
    }
}

#[test]
fn gradient_rect() {
    let mut r = Rng(0x5eed_0006);
    for case in 0..iters(3000) {
        let a = new_dst_in(&mut r, &ALL);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(
            wt.gradient_rect as usize,
            rt.gradient_rect as usize,
            "gradient_rect",
        );
        let (vw, vh) = (a.vw(), a.vh());
        let mode = r.range(0, 3);
        let mut v = [
            vertex(&mut r, vw, vh),
            vertex(&mut r, vw, vh),
            vertex(&mut r, vw, vh),
        ];
        let rc = if mode == GRADIENT_FILL_TRIANGLE {
            v.sort_by_key(|t| t.y);
            let bb = Rect {
                left: v.iter().map(|t| t.x).min().unwrap(),
                top: v[0].y,
                right: v.iter().map(|t| t.x).max().unwrap(),
                bottom: v[2].y,
            };
            let rc = Rect {
                left: bb.left.max(0),
                top: bb.top.max(0),
                right: bb.right.min(vw),
                bottom: bb.bottom.min(vh),
            };
            if rc.left >= rc.right || rc.top >= rc.bottom {
                continue;
            }
            rc
        } else {
            rand_rect(&mut r, vw, vh)
        };
        // Out of contract (get_gradient_*rect_vertices give such a rect empty bounds, so dibdrv never calls
        // it): Wine divides by the zero length, which traps on x86 and gives 0 on aarch64, as the Rust does.
        if cfg!(not(target_arch = "aarch64"))
            && (mode == GRADIENT_FILL_RECT_H && v[0].x == v[1].x
                || mode == GRADIENT_FILL_RECT_V && v[0].y == v[1].y)
        {
            continue;
        }
        let (ra, rb) = unsafe {
            (
                (wt.gradient_rect)(&a.info, &rc, v.as_ptr(), mode),
                (rt.gradient_rect)(&b.info, &rc, v.as_ptr(), mode),
            )
        };
        assert_eq!(ra, rb, "gradient_rect result, case {case}");
        same(&a, &b, "gradient_rect", case);
    }
}

#[test]
fn mask_rect() {
    let mut r = Rng(0x5eed_0007);
    for case in 0..iters(3000) {
        let a = new_dst(&mut r);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(wt.mask_rect as usize, rt.mask_rect as usize, "mask_rect");
        let rc = rand_rect(&mut r, a.vw(), a.vh());
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let s = Img::rnd(
            Fmt::F1,
            w + r.range(0, 20),
            h + r.range(0, 5),
            &mut r,
            Sub::No,
        );
        let origin = Point {
            x: r.range(0, s.vw() - w + 1),
            y: r.range(0, s.vh() - h + 1),
        };
        let rop = r.range(1, 17);
        unsafe {
            (wt.mask_rect)(&a.info, &rc, &s.info, &origin, rop);
            (rt.mask_rect)(&b.info, &rc, &s.info, &origin, rop);
        }
        same(&a, &b, "mask_rect", case);
    }
}

#[test]
fn draw_glyph() {
    let mut r = Rng(0x5eed_0008);
    for case in 0..iters(3000) {
        let a = new_dst(&mut r);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(wt.draw_glyph as usize, rt.draw_glyph as usize, "draw_glyph");
        let rc = rand_rect(&mut r, a.vw(), a.vh());
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let mut g = Img::new(Fmt::F8, w + 4, h + 4, &mut r, false, false);
        for v in g.buf.iter_mut() {
            *v %= 20;
        }
        g.fix();
        let origin = Point {
            x: r.range(0, 5),
            y: r.range(0, 5),
        };
        let ranges: Vec<IntensityRange> = (0..17)
            .map(|_| IntensityRange {
                r_min: r.byte(),
                r_max: r.byte(),
                g_min: r.byte(),
                g_max: r.byte(),
                b_min: r.byte(),
                b_max: r.byte(),
            })
            .collect();
        let text = r.u32();
        unsafe {
            (wt.draw_glyph)(&a.info, &rc, &g.info, &origin, text, ranges.as_ptr());
            (rt.draw_glyph)(&b.info, &rc, &g.info, &origin, text, ranges.as_ptr());
        }
        same(&a, &b, "draw_glyph", case);
    }
}

#[test]
fn draw_subpixel_glyph() {
    let mut r = Rng(0x5eed_0009);
    for case in 0..iters(3000) {
        let a = new_dst_in(&mut r, &ALL);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(
            wt.draw_subpixel_glyph as usize,
            rt.draw_subpixel_glyph as usize,
            "draw_subpixel_glyph",
        );
        let rc = rand_rect(&mut r, a.vw(), a.vh());
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let mut g = Img::new(Fmt::F8888, w + 4, h + 4, &mut r, false, false);
        for (i, v) in g.buf.iter_mut().enumerate() {
            if i % 7 == 0 {
                *v = 0;
            }
        }
        g.fix();
        let origin = Point {
            x: r.range(0, 5),
            y: r.range(0, 5),
        };
        let mut ramp = FontGammaRamp {
            gamma: [1000, 1400, 2200][r.range(0, 3) as usize],
            encode: [0; 256],
            decode: [0; 256],
        };
        for i in 0..256 {
            ramp.encode[i] = r.byte();
            ramp.decode[i] = r.byte();
        }
        let rp: *const FontGammaRamp = if r.bool() { core::ptr::null() } else { &ramp };
        let text = r.u32();
        unsafe {
            (wt.draw_subpixel_glyph)(&a.info, &rc, &g.info, &origin, text, rp);
            (rt.draw_subpixel_glyph)(&b.info, &rc, &g.info, &origin, text, rp);
        }
        same(&a, &b, "draw_subpixel_glyph", case);
    }
}

#[test]
fn pixels_and_colors() {
    let mut r = Rng(0x5eed_000a);
    for case in 0..iters(3000) {
        let a = new_dst_in(&mut r, &ALL);
        let (wt, rt) = wine_table(&a);
        replaced(wt.get_pixel as usize, rt.get_pixel as usize, "get_pixel");
        replaced(
            wt.colorref_to_pixel as usize,
            rt.colorref_to_pixel as usize,
            "colorref_to_pixel",
        );
        replaced(
            wt.pixel_to_colorref as usize,
            rt.pixel_to_colorref as usize,
            "pixel_to_colorref",
        );
        let (x, y) = (r.range(0, a.vw()), r.range(0, a.vh()));
        let mut v = r.u32();
        if a.info.bit_count <= 8 {
            // Wine indexes a default table unchecked: stay inside it there
            v %= if a.info.color_table.is_null() {
                1 << a.info.bit_count
            } else {
                300
            };
        }
        unsafe {
            assert_eq!(
                (wt.get_pixel)(&a.info, x, y),
                (rt.get_pixel)(&a.info, x, y),
                "get_pixel {case}"
            );
            assert_eq!(
                (wt.colorref_to_pixel)(&a.info, v),
                (rt.colorref_to_pixel)(&a.info, v),
                "colorref_to_pixel {case}"
            );
            assert_eq!(
                (wt.pixel_to_colorref)(&a.info, v),
                (rt.pixel_to_colorref)(&a.info, v),
                "pixel_to_colorref {case}"
            );
        }
    }
}

#[test]
fn create_rop_masks() {
    let mut r = Rng(0x5eed_000b);
    for case in 0..iters(1000) {
        let f = [
            Fmt::F8888,
            Fmt::Bgr32,
            Fmt::F24,
            Fmt::F555,
            Fmt::F565,
            Fmt::F8,
            Fmt::F4,
            Fmt::F1,
        ][r.range(0, 8) as usize];
        let mut brush = Img::new(f, 8, 8, &mut r, false, false);
        brush.info.stride += 4 * r.range(0, 4);
        let hatch: [u8; 8] = core::array::from_fn(|_| r.byte());
        let (fg, bg) = (
            RopMask {
                and: r.u32(),
                xor: r.u32(),
            },
            RopMask {
                and: r.u32(),
                xor: r.u32(),
            },
        );
        let mut out = [
            vec![0u32; 8 * 12],
            vec![0u32; 8 * 12],
            vec![0u32; 8 * 12],
            vec![0u32; 8 * 12],
        ];
        let (o1, o2) = out.split_at_mut(2);
        let mut wb = RopMaskBits {
            and: o1[0].as_mut_ptr() as *mut _,
            xor: o1[1].as_mut_ptr() as *mut _,
        };
        let mut rb = RopMaskBits {
            and: o2[0].as_mut_ptr() as *mut _,
            xor: o2[1].as_mut_ptr() as *mut _,
        };
        let (wt, rt) = wine_table(&brush);
        replaced(
            wt.create_rop_masks as usize,
            rt.create_rop_masks as usize,
            "create_rop_masks",
        );
        unsafe {
            (wt.create_rop_masks)(&brush.info, hatch.as_ptr(), &fg, &bg, &mut wb);
            (rt.create_rop_masks)(&brush.info, hatch.as_ptr(), &fg, &bg, &mut rb);
        }
        assert_eq!(out[0], out[2], "and {case}");
        assert_eq!(out[1], out[3], "xor {case}");
    }
}

/// `create_dither_masks` (8, 4 and 1 bpp: an ordered dither of the brush colour through the
/// default palette or the grey level, then the ROP2's and/xor).
#[test]
fn create_dither_masks() {
    let mut r = Rng(0x5eed_0012);
    for case in 0..iters(2000) {
        let f = [Fmt::F8, Fmt::F4, Fmt::F1][r.range(0, 3) as usize];
        let mut brush = Img::new(f, 8, 8, &mut r, false, false);
        brush.info.stride += 4 * r.range(0, 4);
        let color = r.u32() & if r.bool() { 0xffffff } else { !0 };
        let rop = r.range(1, 17);
        let fill: u32 = r.u32();
        let mut out: Vec<Vec<u32>> = (0..4).map(|_| vec![fill; 8 * 12]).collect();
        let (o1, o2) = out.split_at_mut(2);
        let mut wb = RopMaskBits {
            and: o1[0].as_mut_ptr() as *mut _,
            xor: o1[1].as_mut_ptr() as *mut _,
        };
        let mut rb = RopMaskBits {
            and: o2[0].as_mut_ptr() as *mut _,
            xor: o2[1].as_mut_ptr() as *mut _,
        };
        let (wt, rt) = wine_table(&brush);
        replaced(
            wt.create_dither_masks as usize,
            rt.create_dither_masks as usize,
            "create_dither_masks",
        );
        unsafe {
            (wt.create_dither_masks)(&brush.info, rop, color, &mut wb);
            (rt.create_dither_masks)(&brush.info, rop, color, &mut rb);
        }
        assert_eq!(
            out[0], out[2],
            "and {case} {f:?} rop {rop} color {color:#x}"
        );
        assert_eq!(
            out[1], out[3],
            "xor {case} {f:?} rop {rop} color {color:#x}"
        );
    }
}

/// The 16 bpp slots that stay Wine's: `create_dither_masks` (a no-op there, like 24/32 bpp).
#[test]
fn slot_counts() {
    let count = |f: &PrimitiveFuncs, i: usize| overlay(i, f, |_, _| false).1;
    unsafe {
        assert_eq!(count(&funcs_8888, 0), 17);
        assert_eq!(count(&funcs_32, 1), 17);
        assert_eq!(count(&funcs_24, 2), 17);
        assert_eq!(count(&funcs_555, 3), 17);
        assert_eq!(count(&funcs_16, 4), 17);
        assert_eq!(count(&funcs_8, 5), 18);
        assert_eq!(count(&funcs_4, 6), 18);
        assert_eq!(count(&funcs_1, 7), 18);
    }
}

#[test]
fn convert_to() {
    let mut r = Rng(0x5eed_000c);
    for case in 0..iters(4000) {
        let sf = ALL[r.range(0, ALL.len() as i32) as usize];
        let mut s = Img::rnd(sf, r.range(1, 60), r.range(1, 30), &mut r, Sub::Rand);
        let sr = rand_rect(&mut r, s.vw(), s.vh());
        let (w, h) = (sr.right - sr.left, sr.bottom - sr.top);
        let (a, df) = conv_dst(&mut r, w, h);
        if sf == df && a.info.bit_count <= 8 && r.range(0, 2) == 0 {
            // the same colour table (Wine's `color_tables_match` copies the indexes)
            s.pal = a.pal.clone();
            s.info.color_table = core::ptr::null();
            s.info.color_table_size = a.info.color_table_size;
            s.fix();
        }
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(wt.convert_to as usize, rt.convert_to as usize, "convert_to");
        let dither = r.bool() as i32;
        let (mut ai, mut bi) = (a.info, b.info);
        unsafe {
            (wt.convert_to)(&mut ai, &s.info, &sr, dither);
            (rt.convert_to)(&mut bi, &s.info, &sr, dither);
        }
        same(
            &a,
            &b,
            &format!("convert_to {sf:?} -> {df:?} dither {dither}"),
            case,
        );
    }
}

/// A fresh `convert_to` destination as dibdrv makes them (the size of the source rectangle, maybe
/// wider), of a format with a Rust `convert_to`.
fn conv_dst(r: &mut Rng, w: i32, h: i32) -> (Img, Fmt) {
    let df = DST_ALL[r.range(0, DST_ALL.len() as i32) as usize];
    let mut a = Img::new(df, w + r.range(0, 3), h, r, false, false);
    a.vary_table(r);
    (a, df)
}

/// A palette source with a short own colour table (`biClrUsed` < 1 << bpp, as Wine allocates it):
/// `(wine, rust)` copies of `s.info` with `size` entries. Wine's C reads every 1 << bpp entry, so
/// its copy is zero past `size` (what the Rust side defines those entries as); the Rust copy has
/// garbage there, so any read past `size` changes the output and fails the comparison.
fn short_table(s: &Img, r: &mut Rng) -> (DibInfo, DibInfo, Vec<RgbQuad>, Vec<RgbQuad>) {
    let full = 1usize << s.info.bit_count;
    let size = r.range(1, full as i32 + 1) as usize;
    let mut wine: Vec<RgbQuad> = (0..256)
        .map(|_| RgbQuad {
            blue: r.byte(),
            green: r.byte(),
            red: r.byte(),
            reserved: 0,
        })
        .collect();
    let mut rust = wine.clone();
    for i in size..256 {
        wine[i] = RgbQuad::default();
        rust[i] = RgbQuad {
            blue: 0xab,
            green: 0xcd,
            red: 0xef,
            reserved: 0x5a,
        };
    }
    let (mut wi, mut ri) = (s.info, s.info);
    wi.color_table = wine.as_ptr();
    ri.color_table = rust.as_ptr();
    wi.color_table_size = size as u32;
    ri.color_table_size = size as u32;
    (wi, ri, wine, rust)
}

#[test]
fn convert_to_short_color_table() {
    let mut r = Rng(0x5eed_0010);
    for case in 0..iters(3000) {
        let sf = [Fmt::F8, Fmt::F4, Fmt::F1][r.range(0, 3) as usize];
        let s = Img::rnd(sf, r.range(1, 60), r.range(1, 30), &mut r, Sub::Rand);
        let (wi, ri, _wt_keep, _rt_keep) = short_table(&s, &mut r);
        let sr = rand_rect(&mut r, s.vw(), s.vh());
        let (w, h) = (sr.right - sr.left, sr.bottom - sr.top);
        let (a, df) = conv_dst(&mut r, w, h);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(wt.convert_to as usize, rt.convert_to as usize, "convert_to");
        let dither = r.bool() as i32;
        let (mut ai, mut bi) = (a.info, b.info);
        unsafe {
            (wt.convert_to)(&mut ai, &wi, &sr, dither);
            (rt.convert_to)(&mut bi, &ri, &sr, dither);
        }
        same(
            &a,
            &b,
            &format!(
                "convert_to short table {sf:?} ({}) -> {df:?}",
                wi.color_table_size
            ),
            case,
        );
    }
}

#[test]
fn mask_rect_short_color_table() {
    let mut r = Rng(0x5eed_0011);
    for case in 0..iters(2000) {
        let a = new_dst(&mut r);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        let rc = rand_rect(&mut r, a.vw(), a.vh());
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        let s = Img::rnd(
            Fmt::F1,
            w + r.range(0, 20),
            h + r.range(0, 5),
            &mut r,
            Sub::No,
        );
        let (wi, ri, _wt_keep, _rt_keep) = short_table(&s, &mut r);
        let origin = Point {
            x: r.range(0, s.vw() - w + 1),
            y: r.range(0, s.vh() - h + 1),
        };
        let rop = r.range(1, 17);
        unsafe {
            (wt.mask_rect)(&a.info, &rc, &wi, &origin, rop);
            (rt.mask_rect)(&b.info, &rc, &ri, &origin, rop);
        }
        same(&a, &b, "mask_rect short table", case);
    }
}

#[test]
fn stretch_and_shrink_rows() {
    let mut r = Rng(0x5eed_000d);
    for case in 0..iters(4000) {
        let a = new_dst(&mut r);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(
            wt.stretch_row as usize,
            rt.stretch_row as usize,
            "stretch_row",
        );
        replaced(wt.shrink_row as usize, rt.shrink_row as usize, "shrink_row");
        let sf = match a.info.bit_count {
            32 => Fmt::F8888,
            _ => a.fmt,
        };
        let s = Img::rnd(sf, r.range(1, 80), r.range(1, 10), &mut r, Sub::Rand);
        let (vw, vh) = (a.vw(), a.vh());
        let dst_inc = if r.bool() { 1 } else { -1 };
        let src_inc = if r.bool() { 1 } else { -1 };
        let ds = Point {
            x: r.range(0, vw),
            y: r.range(0, vh),
        };
        let ss = Point {
            x: r.range(0, s.vw()),
            y: r.range(0, s.vh()),
        };
        let droom = if dst_inc > 0 { vw - ds.x } else { ds.x + 1 };
        let sroom = if src_inc > 0 { s.vw() - ss.x } else { ss.x + 1 };
        let p = StretchParams {
            err_start: r.range(-20, 20),
            err_add_1: r.range(-30, 0),
            err_add_2: r.range(0, 30),
            length: r.range(0, droom.min(sroom) + 1) as u32,
            dst_inc,
            src_inc,
        };
        let mode = r.range(1, 5);
        let keep = r.bool() as i32;
        let shrink = r.bool();
        unsafe {
            if shrink {
                (wt.shrink_row)(&a.info, &ds, &s.info, &ss, &p, mode, keep);
                (rt.shrink_row)(&b.info, &ds, &s.info, &ss, &p, mode, keep);
            } else {
                (wt.stretch_row)(&a.info, &ds, &s.info, &ss, &p, mode, keep);
                (rt.stretch_row)(&b.info, &ds, &s.info, &ss, &p, mode, keep);
            }
        }
        same(
            &a,
            &b,
            if shrink { "shrink_row" } else { "stretch_row" },
            case,
        );
    }
}

/// A HALFTONE case as dibdrv makes them: the destination DIB is the destination rectangle's size.
fn halftone_case(r: &mut Rng, df: Fmt, big: bool) -> (Img, Img, BitbltCoords, BitbltCoords) {
    let lim = if big { 400 } else { 50 };
    let (sw, sh) = (r.range(1, lim), r.range(1, lim));
    let s = Img::rnd(
        if df == Fmt::F8888 { Fmt::F8888 } else { df },
        sw,
        sh,
        r,
        Sub::No,
    );
    let sx = r.range(0, sw);
    let sy = r.range(0, sh);
    let mut scw = r.range(1, sw - sx + 1);
    let mut sch = r.range(1, sh - sy + 1);
    let (mut csx, mut csy) = (sx, sy);
    if r.range(0, 4) == 0 {
        // mirrored source: x + width is the far edge
        csx = sx + scw - 1;
        scw = -scw;
    }
    if r.range(0, 4) == 0 {
        csy = sy + sch - 1;
        sch = -sch;
    }
    let src = BitbltCoords {
        x: csx,
        y: csy,
        width: scw,
        height: sch,
        visrect: Rect {
            left: sx,
            top: sy,
            right: sx + scw.abs(),
            bottom: sy + sch.abs(),
        },
        ..Default::default()
    };
    let (dw, dh) = (r.range(1, lim), r.range(1, lim));
    let dst = BitbltCoords {
        x: 0,
        y: 0,
        width: if r.range(0, 5) == 0 { -dw } else { dw },
        height: dh,
        visrect: Rect {
            left: 0,
            top: 0,
            right: dw,
            bottom: dh,
        },
        ..Default::default()
    };
    let d = Img::rnd(df, dw + 1, dh + 1, r, Sub::No);
    (d, s, dst, src)
}

#[test]
fn halftone() {
    let mut r = Rng(0x5eed_000e);
    for case in 0..iters(3000) {
        let df = ALL[r.range(0, ALL.len() as i32) as usize];
        let (mut a, mut s, dc, sc) = halftone_case(&mut r, df, case % 10 == 0);
        a.vary_table(&mut r);
        s.vary_table(&mut r);
        let b = a.dup();
        let (wt, rt) = wine_table(&a);
        replaced(wt.halftone as usize, rt.halftone as usize, "halftone");
        unsafe {
            (wt.halftone)(&a.info, &dc, &s.info, &sc);
            (rt.halftone)(&b.info, &dc, &s.info, &sc);
        }
        same(&a, &b, &format!("halftone {df:?}"), case);
        if df == Fmt::F8888 {
            let c = a.dup();
            let mut c2 = c.dup();
            c2.buf.copy_from_slice(&b.buf);
            c2.fix();
            halftone::halftone_888_ref(&c2.info, &dc, &s.info, &sc);
            same(&a, &c2, "halftone_888 reference port", case);
            halftone::halftone_888_scalar(&c2.info, &dc, &s.info, &sc);
            same(&a, &c2, "halftone_888 scalar fast path", case);
        }
        if df == Fmt::F24 {
            let mut c2 = a.dup();
            c2.buf.copy_from_slice(&b.buf);
            c2.fix();
            halftone::halftone_24_ref(&c2.info, &dc, &s.info, &sc);
            same(&a, &c2, "halftone_24 reference port", case);
        }
    }
}

fn time(mut f: impl FnMut(), reps: usize) -> f64 {
    f();
    let t = Instant::now();
    for _ in 0..reps {
        f();
    }
    t.elapsed().as_secs_f64() / reps as f64
}

/// Rust vs Wine's C (same compiler and flags as win32u.so) on the census' hottest primitives.
/// `cargo test --release -p vmmate-gdi --test oracle bench_vs_wine -- --ignored --nocapture`
#[test]
#[ignore = "benchmark"]
fn bench_vs_wine() {
    let mut r = Rng(42);
    let report = |name: &str, wine: f64, rust: f64, px: f64| {
        println!(
            "{name:<44} wine {:8.3} ns/px  rust {:8.3} ns/px  x{:.2}",
            wine * 1e9 / px,
            rust * 1e9 / px,
            wine / rust
        );
    };
    let mk = |r: &mut Rng, f: Fmt, w: i32, h: i32| Img::new(f, w, h, r, false, false);

    // HALFTONE: a window surface scaled 1.5x up and 0.66x down, 8888
    for (name, sw, sh, dw, dh) in [
        ("halftone_888 up 640x400->960x600", 640, 400, 960, 600),
        ("halftone_888 down 960x600->640x400", 960, 600, 640, 400),
    ] {
        let s = mk(&mut r, Fmt::F8888, sw, sh);
        let a = mk(&mut r, Fmt::F8888, dw, dh);
        let b = a.dup();
        let sc = BitbltCoords {
            width: sw,
            height: sh,
            visrect: Rect {
                left: 0,
                top: 0,
                right: sw,
                bottom: sh,
            },
            ..Default::default()
        };
        let dc = BitbltCoords {
            width: dw,
            height: dh,
            visrect: Rect {
                left: 0,
                top: 0,
                right: dw,
                bottom: dh,
            },
            ..Default::default()
        };
        let (wt, rt) = wine_table(&a);
        let wv = time(|| unsafe { (wt.halftone)(&a.info, &dc, &s.info, &sc) }, 20);
        let rv = time(|| unsafe { (rt.halftone)(&b.info, &dc, &s.info, &sc) }, 20);
        report(name, wv, rv, (dw * dh) as f64);
    }
    // blits and fills on a 1920x1080 8888 surface
    let (w, h) = (1920, 1080);
    let a = mk(&mut r, Fmt::F8888, w, h);
    let b = a.dup();
    let s = mk(&mut r, Fmt::F8888, w, h);
    let (wt, rt) = wine_table(&a);
    let full = Rect {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    let o = Point::default();
    let px = (w * h) as f64;
    for (name, rop) in [
        ("copy_rect_32 SRCCOPY 1080p", R2_COPYPEN),
        ("copy_rect_32 R2_XORPEN 1080p", 7),
        ("copy_rect_32 R2_MASKPEN 1080p", 9),
    ] {
        let wv = time(
            || unsafe { (wt.copy_rect)(&a.info, &full, &s.info, &o, rop, 0) },
            20,
        );
        let rv = time(
            || unsafe { (rt.copy_rect)(&b.info, &full, &s.info, &o, rop, 0) },
            20,
        );
        report(name, wv, rv, px);
    }
    let wv = time(
        || unsafe { (wt.solid_rects)(&a.info, 1, &full, 0, 0x123456) },
        20,
    );
    let rv = time(
        || unsafe { (rt.solid_rects)(&b.info, 1, &full, 0, 0x123456) },
        20,
    );
    report("solid_rects_32 fill 1080p", wv, rv, px);
    let wv = time(
        || unsafe { (wt.solid_rects)(&a.info, 1, &full, 0xff00ff, 0x123456) },
        20,
    );
    let rv = time(
        || unsafe { (rt.solid_rects)(&b.info, 1, &full, 0xff00ff, 0x123456) },
        20,
    );
    report("solid_rects_32 rop 1080p", wv, rv, px);
    for (name, sca, af) in [
        (
            "blend_rects_8888 per-pixel alpha 1080p",
            255u8,
            AC_SRC_ALPHA,
        ),
        ("blend_rects_8888 const alpha 1080p", 128, 0),
    ] {
        let bf = BlendFunction {
            source_constant_alpha: sca,
            alpha_format: af,
            ..Default::default()
        };
        let wv = time(
            || unsafe { (wt.blend_rects)(&a.info, 1, &full, &s.info, &o, bf) },
            10,
        );
        let rv = time(
            || unsafe { (rt.blend_rects)(&b.info, 1, &full, &s.info, &o, bf) },
            10,
        );
        report(name, wv, rv, px);
    }
    // glyphs: 16x16 coverage maps over a text line
    let mut g = mk(&mut r, Fmt::F8, w, 16);
    for v in g.buf.iter_mut() {
        *v %= 20;
    }
    g.fix();
    let ranges = [IntensityRange {
        r_min: 10,
        r_max: 240,
        g_min: 10,
        g_max: 240,
        b_min: 10,
        b_max: 240,
    }; 17];
    let line = Rect {
        left: 0,
        top: 0,
        right: w,
        bottom: 16,
    };
    let wv = time(
        || unsafe { (wt.draw_glyph)(&a.info, &line, &g.info, &o, 0x202020, ranges.as_ptr()) },
        50,
    );
    let rv = time(
        || unsafe { (rt.draw_glyph)(&b.info, &line, &g.info, &o, 0x202020, ranges.as_ptr()) },
        50,
    );
    report("draw_glyph_8888 1920x16", wv, rv, (w * 16) as f64);
    let m = mk(&mut r, Fmt::F1, w, h);
    let wv = time(
        || unsafe { (wt.mask_rect)(&a.info, &full, &m.info, &o, R2_COPYPEN) },
        10,
    );
    let rv = time(
        || unsafe { (rt.mask_rect)(&b.info, &full, &m.info, &o, R2_COPYPEN) },
        10,
    );
    report("mask_rect_32 1bpp->8888 1080p", wv, rv, px);
    let s24 = mk(&mut r, Fmt::F24, w, h);
    let (mut ai, mut bi) = (a.info, b.info);
    let wv = time(
        || unsafe { (wt.convert_to)(&mut ai, &s24.info, &full, 0) },
        10,
    );
    let rv = time(
        || unsafe { (rt.convert_to)(&mut bi, &s24.info, &full, 0) },
        10,
    );
    report("convert_to_8888 from 24 bpp 1080p", wv, rv, px);
}

/// WX-4c: the 24 bpp and 1 bpp slots (solid_rects, copy_rect for 24, get_pixel, the 8.8.8 colour
/// maps), random rectangles, ROPs and overlaps, sub-rect DIBs both ways up.
#[test]
fn low_bpp_24_and_1() {
    let mut r = Rng(0x5eed_0024);
    for case in 0..iters(4000) {
        let (f, idx) = if r.bool() {
            (Fmt::F24, 2)
        } else {
            (Fmt::F1, 7)
        };
        let (w, h) = (r.range(1, 90), r.range(1, 40));
        let mut a = Img::rnd(f, w, h, &mut r, Sub::Rand);
        let wt = unsafe { *a.info.funcs };
        let rt = table(&wt, idx);
        assert!(
            rt.solid_rects as usize != wt.solid_rects as usize,
            "slot not replaced"
        );
        let (vw, vh) = (a.vw(), a.vh());
        // fills
        let mut b = a.dup();
        let rects: Vec<Rect> = (0..r.range(1, 5))
            .map(|_| rand_rect(&mut r, vw, vh))
            .collect();
        let and = if r.bool() { 0 } else { r.u32() };
        let xor = r.u32();
        unsafe {
            (wt.solid_rects)(&a.info, rects.len() as i32, rects.as_ptr(), and, xor);
            (rt.solid_rects)(&b.info, rects.len() as i32, rects.as_ptr(), and, xor);
        }
        a.fix();
        b.fix();
        same(&a, &b, "solid_rects (24/1)", case);
        // pixels and colours
        let (x, y) = (r.range(0, vw), r.range(0, vh));
        let v = r.u32();
        unsafe {
            assert_eq!(
                (wt.get_pixel)(&a.info, x, y),
                (rt.get_pixel)(&a.info, x, y),
                "get_pixel {case}"
            );
            if f == Fmt::F24 {
                assert_eq!(
                    (wt.colorref_to_pixel)(&a.info, v),
                    (rt.colorref_to_pixel)(&a.info, v)
                );
                assert_eq!(
                    (wt.pixel_to_colorref)(&a.info, v),
                    (rt.pixel_to_colorref)(&a.info, v)
                );
            }
        }
        if f != Fmt::F24 {
            continue;
        }
        // 24 bpp blits: same bitmap (overlap flags) or another 24 bpp source
        let rc = rand_rect(&mut r, vw, vh);
        let (cw, ch) = (rc.right - rc.left, rc.bottom - rc.top);
        let rop = r.range(1, 17);
        let overlap = r.range(0, 16);
        if r.range(0, 3) == 0 {
            let origin = Point {
                x: r.range(0, vw - cw + 1),
                y: r.range(0, vh - ch + 1),
            };
            let mut b = a.dup();
            unsafe {
                (wt.copy_rect)(&a.info, &rc, &a.info, &origin, rop, overlap);
                (rt.copy_rect)(&b.info, &rc, &b.info, &origin, rop, overlap);
            }
            a.fix();
            b.fix();
            same(&a, &b, "copy_rect 24 (same bitmap)", case);
        } else {
            let s = Img::rnd(
                Fmt::F24,
                r.range(cw, cw + 20),
                r.range(ch, ch + 20),
                &mut r,
                Sub::No,
            );
            let origin = Point {
                x: r.range(0, s.vw() - cw + 1),
                y: r.range(0, s.vh() - ch + 1),
            };
            let b = a.dup();
            unsafe {
                (wt.copy_rect)(&a.info, &rc, &s.info, &origin, rop, overlap);
                (rt.copy_rect)(&b.info, &rc, &s.info, &origin, rop, overlap);
            }
            same(&a, &b, "copy_rect 24", case);
        }
    }
}

/// Does this `copy_rect_1` call reach Wine's misplaced `memmove` in `copy_rect_bits_rev_align_1`
/// (R2_COPYPEN, OVERLAP_RIGHT, equal bit alignment, not aligned at both ends, two or more whole
/// bytes between the edges)? Wine then writes past the rectangle; vmmate-gdi moves the right
/// bytes instead, so the oracle comparison skips these and `copy_rect_1_rev_align_copypen`
/// checks them against a per-pixel model.
fn wine_rev_align_bug(
    d: &DibInfo,
    rc: &Rect,
    s: &DibInfo,
    o: &Point,
    rop: i32,
    overlap: i32,
) -> bool {
    let left = d.rect.left + rc.left;
    let right = d.rect.left + rc.right;
    let org_x = s.rect.left + o.x;
    if rop != R2_COPYPEN || overlap & OVERLAP_RIGHT == 0 {
        return false;
    }
    if left & 7 == 0 && org_x & 7 == 0 && right & 7 == 0 {
        return false;
    }
    if left & 7 != 0 && right & 7 != 0 && (left & !7) == (right & !7) {
        return false;
    }
    let off = ((org_x + right - left - 1) & 7) - ((right - 1) & 7);
    let dst_x = left & 7;
    let full = (dst_x + right - left - ((dst_x + 7) & !7)) / 8;
    off == 0 && full >= 2
}

/// Does this `copy_rect_1` call reach Wine's `copy_rect_bits_rev_shr_1` with its right edge
/// unaligned, where Wine masks the right edge byte with the left edge's mask (GZ1)? vmmate-gdi
/// masks it with its own, so the oracle comparison skips these; the per-pixel model of
/// `prim1::tests::copy_rect_1_right_to_left_matches_the_pixel_model` checks them on every host.
fn wine_rev_shr_bug(
    d: &DibInfo,
    rc: &Rect,
    s: &DibInfo,
    o: &Point,
    rop: i32,
    overlap: i32,
) -> bool {
    let left = d.rect.left + rc.left;
    let right = d.rect.left + rc.right;
    let org_x = s.rect.left + o.x;
    if overlap & OVERLAP_RIGHT == 0 || right & 7 == 0 {
        return false;
    }
    if rop == R2_COPYPEN && left & 7 == 0 && org_x & 7 == 0 {
        return false;
    }
    if left & 7 != 0 && (left & !7) == (right & !7) {
        return false;
    }
    ((org_x + right - left - 1) & 7) - ((right - 1) & 7) < 0
}

/// The pixel of a 1 bpp DIB at visible coordinates (x, y).
fn px1(i: &Img, x: i32, y: i32) -> bool {
    let p = vmmate_gdi::px::p1(&i.info, x, y);
    unsafe { *p & (0x80 >> ((i.info.rect.left + x) & 7)) != 0 }
}

/// The cases `wine_rev_align_bug` excludes from `copy_rect`: the Rust result is the per-pixel
/// copy (inside the rectangle the source, outside it untouched, guard bytes included), and Wine's
/// result differs from it (the bug is real, so the exclusion is not hiding a Rust mistake).
#[test]
fn copy_rect_1_rev_align_copypen() {
    let mut r = Rng(0x5eed_0101);
    let (mut n, mut wine_wrong) = (0, 0);
    for case in 0..iters(3000) {
        let a = Img::rnd(Fmt::F1, r.range(20, 120), r.range(1, 12), &mut r, Sub::Rand);
        let (vw, vh) = (a.vw(), a.vh());
        let rc = rand_rect(&mut r, vw, vh);
        let (w, h) = (rc.right - rc.left, rc.bottom - rc.top);
        // a source at the same bit alignment as the destination
        let s = Img::rnd(Fmt::F1, vw + 16, vh, &mut r, Sub::No);
        let want = (a.info.rect.left + rc.left) & 7;
        let mut ox = r.range(0, s.vw() - w + 1);
        ox -= ((ox & 7) - want).rem_euclid(8);
        if ox < 0 {
            ox += 8;
        }
        if ox + w > s.vw() {
            continue;
        }
        let origin = Point {
            x: ox,
            y: r.range(0, s.vh() - h + 1),
        };
        let overlap = OVERLAP_RIGHT | if r.bool() { OVERLAP_BELOW } else { 0 };
        if !wine_rev_align_bug(&a.info, &rc, &s.info, &origin, R2_COPYPEN, overlap) {
            continue;
        }
        n += 1;
        let (wt, rt) = wine_table(&a);
        let mut b = a.dup();
        let mut c = a.dup();
        unsafe {
            (rt.copy_rect)(&b.info, &rc, &s.info, &origin, R2_COPYPEN, overlap);
            (wt.copy_rect)(&c.info, &rc, &s.info, &origin, R2_COPYPEN, overlap);
        }
        b.fix();
        c.fix();
        // the model: a's bytes with the rectangle's pixels replaced from the source
        let mut m = a.dup();
        for y in 0..h {
            for x in 0..w {
                let v = px1(&s, origin.x + x, origin.y + y);
                let p = vmmate_gdi::px::p1(&m.info, rc.left + x, rc.top + y);
                let bit = 0x80u8 >> ((m.info.rect.left + rc.left + x) & 7);
                unsafe { *p = if v { *p | bit } else { *p & !bit } };
            }
        }
        m.fix();
        same(
            &m,
            &b,
            "copy_rect_1 rev_align R2_COPYPEN vs per-pixel model",
            case,
        );
        if c.buf != m.buf {
            wine_wrong += 1;
        }
    }
    assert!(
        n > 50,
        "only {n} cases reached the rev_align R2_COPYPEN path"
    );
    assert!(
        wine_wrong > 0,
        "Wine never differed from the model in {n} cases"
    );
}
