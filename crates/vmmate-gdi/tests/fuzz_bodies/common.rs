// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-gdi/LICENSE)
// The harness every vmmate-gdi fuzz body shares, include!d before the body by fuzz_targets/*.rs
// (libFuzzer) and tests/fuzz_regress.rs (the seeds and the regression cases under cargo test):
// input reading, DIB surfaces of every layout win32u's dibdrv makes, the primitive tables, and the
// write check.
//
// The bodies keep the dibdrv contract (rectangles clipped to the DIB, sources that cover the
// area) and fuzz everything the contract leaves to the app: formats and bit-field masks, sizes,
// strides both ways up, visible sub-rectangles, short colour tables, ROPs, brush origins,
// gradient vertices, line and stretch parameters, glyph coverage. Destinations carry guard bytes
// and are checked after every call: no byte outside the pixels the call may touch (its clip),
// the row padding or the guards may change. Sources and colour tables are allocated at their
// exact size, so AddressSanitizer reports any read past them.

use vmmate_gdi::types::c::*;
use vmmate_gdi::*;

/// The fuzz input as a stream; reads past the end return zeros, so every input is usable.
pub struct In<'a> {
    d: &'a [u8],
    i: usize,
}

impl<'a> In<'a> {
    pub fn new(d: &'a [u8]) -> Self {
        In { d, i: 0 }
    }
    pub fn more(&self) -> bool {
        self.i < self.d.len()
    }
    pub fn u8(&mut self) -> u8 {
        let v = self.d.get(self.i).copied().unwrap_or(0);
        self.i = self.i.saturating_add(1);
        v
    }
    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }
    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }
    pub fn i32(&mut self) -> i32 {
        self.u32() as i32
    }
    pub fn bool(&mut self) -> bool {
        self.u8() & 1 != 0
    }
    /// A value in lo..=hi.
    pub fn range(&mut self, lo: i32, hi: i32) -> i32 {
        if hi <= lo {
            return lo;
        }
        let span = (hi as i64 - lo as i64 + 1) as u64;
        let v = if span <= 256 {
            self.u8() as u64
        } else if span <= 65536 {
            self.u16() as u64
        } else {
            self.u32() as u64
        };
        (lo as i64 + (v % span) as i64) as i32
    }
    /// Any i32, weighted toward small values and both ends of the range.
    pub fn wild(&mut self) -> i32 {
        match self.u8() % 8 {
            0 => i32::MIN + self.range(0, 3),
            1 => i32::MAX - self.range(0, 3),
            2 | 3 => self.i32(),
            _ => self.range(-300, 300),
        }
    }
    /// A generator for bulk pixel data, seeded from the input.
    pub fn rng(&mut self) -> Rng {
        Rng((self.u32() as u64) << 1 | 0x9e37_79b9_0000_0001)
    }
}

pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn byte(&mut self) -> u8 {
        self.next() as u8
    }
}

/// A DIB layout: bits per pixel, the red/green/blue masks (Wine's init_dib_info sets them for
/// every direct-colour DIB) and the compression.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Fmt {
    pub bpp: i32,
    pub masks: [u32; 3],
    pub comp: i32,
}

pub const M888: [u32; 3] = [0xff0000, 0xff00, 0xff];
pub const M555: [u32; 3] = [0x7c00, 0x3e0, 0x1f];
pub const M565: [u32; 3] = [0xf800, 0x7e0, 0x1f];

pub const F8888: Fmt = Fmt {
    bpp: 32,
    masks: M888,
    comp: BI_RGB,
};

pub const FIXED: [Fmt; 11] = [
    F8888,
    Fmt {
        bpp: 32,
        masks: M888,
        comp: BI_BITFIELDS,
    },
    Fmt {
        bpp: 32,
        masks: [0xff, 0xff00, 0xff0000],
        comp: BI_BITFIELDS,
    },
    Fmt {
        bpp: 32,
        masks: [0x3ff00000, 0xffc00, 0x3ff],
        comp: BI_BITFIELDS,
    },
    Fmt {
        bpp: 32,
        masks: M565,
        comp: BI_BITFIELDS,
    },
    Fmt {
        bpp: 24,
        masks: M888,
        comp: BI_RGB,
    },
    Fmt {
        bpp: 16,
        masks: M555,
        comp: BI_RGB,
    },
    Fmt {
        bpp: 16,
        masks: M565,
        comp: BI_BITFIELDS,
    },
    Fmt {
        bpp: 8,
        masks: [0; 3],
        comp: BI_RGB,
    },
    Fmt {
        bpp: 4,
        masks: [0; 3],
        comp: BI_RGB,
    },
    Fmt {
        bpp: 1,
        masks: [0; 3],
        comp: BI_RGB,
    },
];

/// Wine's calc_shift_and_len: the first set bit and the run of ones from there (0, 0 for 0).
pub fn shift_len(mask: u32) -> (i32, i32) {
    if mask == 0 {
        return (0, 0);
    }
    let s = mask.trailing_zeros();
    (s as i32, (mask >> s).trailing_ones() as i32)
}

impl Fmt {
    /// One of the fixed layouts, or 32/16 bpp bit fields with app-chosen masks (BI_BITFIELDS
    /// masks come from the app's BITMAPINFO unchecked: zero, overlapping, non-contiguous, or
    /// wider than 8 bits).
    pub fn pick(inp: &mut In) -> Fmt {
        let k = inp.u8() % 14;
        if (k as usize) < FIXED.len() {
            return FIXED[k as usize];
        }
        let bpp = if k == 11 { 16 } else { 32 };
        let mut masks = [0u32; 3];
        for m in masks.iter_mut() {
            *m = match inp.u8() % 4 {
                0 => inp.u32(),
                1 => 0,
                _ => {
                    let len = inp.range(1, bpp) as u32;
                    let shift = inp.range(0, bpp - len as i32) as u32;
                    (u32::MAX >> (32 - len)) << shift
                }
            };
        }
        Fmt {
            bpp,
            masks,
            comp: BI_BITFIELDS,
        }
    }

    pub fn pick_in(inp: &mut In, set: &[Fmt]) -> Fmt {
        set[inp.u8() as usize % set.len()]
    }

    /// The index of win32u's table for this layout (install::FORMATS order), as init_dib_info
    /// chooses it.
    pub fn table(&self) -> usize {
        match self.bpp {
            32 if self.masks == M888 => 0,
            32 => 1,
            24 => 2,
            16 if self.masks == M555 => 3,
            16 => 4,
            8 => 5,
            4 => 6,
            _ => 7,
        }
    }

    pub fn palette(&self) -> bool {
        self.bpp <= 8
    }

    /// get_dib_stride
    pub fn stride(&self, w: i32) -> i32 {
        ((w * self.bpp + 31) >> 3) & !3
    }
}

unsafe extern "C" fn stub() {
    std::process::abort();
}

/// win32u's eight tables with every slot vmmate-gdi implements replaced; the rest (the
/// direct-colour formats' create_dither_masks, a no-op in Wine) abort if called.
pub fn tables() -> &'static [PrimitiveFuncs; 8] {
    static T: std::sync::OnceLock<[PrimitiveFuncs; 8]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        // SAFETY: PrimitiveFuncs is 18 function pointers; the stub is never called by the bodies.
        let base: PrimitiveFuncs =
            unsafe { core::mem::transmute([stub as unsafe extern "C" fn() as usize; 18]) };
        core::array::from_fn(|i| overlay(i, &base, |_, _| false).0)
    })
}

/// Guard bytes on each side of a destination.
pub const GUARD: usize = 32;
const GUARD_BYTE: u8 = 0xa5;

/// A DIB and the memory behind it.
pub struct Img {
    pub fmt: Fmt,
    pub buf: Vec<u8>,
    pub info: DibInfo,
    pub pal: Vec<RgbQuad>,
    guard: usize,
}

/// How a surface is laid out (all but the format and size).
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub bottom_up: bool,
    /// the visible rectangle inside the bitmap (dib_info.rect)
    pub rect: Option<Rect>,
    /// own colour table entries (palette formats; None = the default table)
    pub table: Option<u32>,
    pub dibindex: bool,
}

impl Shape {
    pub const PLAIN: Shape = Shape {
        bottom_up: false,
        rect: None,
        table: None,
        dibindex: false,
    };

    pub fn pick(inp: &mut In, fmt: Fmt, w: i32, h: i32) -> Shape {
        let flags = inp.u8();
        let rect = (flags & 2 != 0).then(|| {
            let l = inp.range(0, w - 1);
            let t = inp.range(0, h - 1);
            Rect {
                left: l,
                top: t,
                right: inp.range(l + 1, w),
                bottom: inp.range(t + 1, h),
            }
        });
        Shape {
            bottom_up: flags & 1 != 0,
            rect,
            table: Self::pick_table(inp, fmt, flags),
            dibindex: flags & 16 != 0,
        }
    }

    fn pick_table(inp: &mut In, fmt: Fmt, flags: u8) -> Option<u32> {
        (fmt.palette() && flags & 4 != 0).then(|| {
            let full = 1 << fmt.bpp;
            if flags & 8 != 0 {
                inp.range(0, full) as u32
            } else {
                full as u32
            }
        })
    }

    /// No sub-rectangle (sources dibdrv converts, brushes, glyphs), any table.
    pub fn pick_whole(inp: &mut In, fmt: Fmt) -> Shape {
        let flags = inp.u8();
        Shape {
            bottom_up: false,
            rect: None,
            table: Self::pick_table(inp, fmt, flags),
            dibindex: flags & 16 != 0,
        }
    }
}

impl Img {
    pub fn new(fmt: Fmt, w: i32, h: i32, shape: Shape, guard: usize, rng: &mut Rng) -> Img {
        let stride = fmt.stride(w);
        let len = (stride * h) as usize;
        let mut buf = vec![GUARD_BYTE; len + 2 * guard];
        let fill = rng.byte() % 4;
        for b in buf[guard..guard + len].iter_mut() {
            *b = match fill {
                0 => 0,
                1 => 0xff,
                _ => rng.byte(),
            };
        }
        let pal: Vec<RgbQuad> = match shape.table {
            Some(n) => (0..n)
                .map(|_| {
                    let mut q = RgbQuad {
                        blue: rng.byte(),
                        green: rng.byte(),
                        red: rng.byte(),
                        reserved: 0,
                    };
                    if shape.dibindex && rng.byte().is_multiple_of(3) {
                        q.red = 0xff;
                        q.reserved = 0x10;
                    }
                    q
                })
                .collect(),
            None => Vec::new(),
        };
        let (rs, rl) = shift_len(fmt.masks[0]);
        let (gs, gl) = shift_len(fmt.masks[1]);
        let (bs, bl) = shift_len(fmt.masks[2]);
        let mut img = Img {
            fmt,
            buf,
            info: DibInfo {
                bit_count: fmt.bpp,
                width: w,
                height: h,
                compression: fmt.comp,
                rect: shape.rect.unwrap_or(Rect {
                    left: 0,
                    top: 0,
                    right: w,
                    bottom: h,
                }),
                stride: if shape.bottom_up { -stride } else { stride },
                bits: GdiImageBits {
                    ptr: core::ptr::null_mut(),
                    is_copy: 0,
                    free: None,
                    param: core::ptr::null_mut(),
                },
                red_mask: fmt.masks[0],
                green_mask: fmt.masks[1],
                blue_mask: fmt.masks[2],
                red_shift: rs,
                green_shift: gs,
                blue_shift: bs,
                red_len: rl,
                green_len: gl,
                blue_len: bl,
                color_table: core::ptr::null(),
                color_table_size: 0,
                funcs: &tables()[fmt.table()],
            },
            pal,
            guard,
        };
        if shape.table.is_some() {
            img.info.color_table_size = img.pal.len() as u32;
            img.info.color_table = img.pal.as_ptr();
        }
        img.fix();
        img
    }

    /// A surface from the input: size in 1..=wmax x 1..=hmax and any shape.
    pub fn from_input(inp: &mut In, fmt: Fmt, wmax: i32, hmax: i32, guard: usize) -> Img {
        let w = inp.range(1, wmax);
        let h = inp.range(1, hmax);
        let shape = Shape::pick(inp, fmt, w, h);
        let mut rng = inp.rng();
        Img::new(fmt, w, h, shape, guard, &mut rng)
    }

    /// Points bits.ptr (the top-left corner) and an own color_table at this image's memory.
    pub fn fix(&mut self) {
        let abs = self.info.stride.unsigned_abs() as usize;
        let top = if self.info.stride < 0 {
            abs * (self.info.height as usize - 1)
        } else {
            0
        };
        self.info.bits.ptr = self.buf[self.guard + top..].as_mut_ptr();
        if !self.info.color_table.is_null() {
            self.info.color_table = self.pal.as_ptr();
        }
    }

    pub fn has_own_table(&self) -> bool {
        !self.info.color_table.is_null()
    }

    /// Visible width and height (primitive coordinates are relative to rect).
    pub fn vw(&self) -> i32 {
        self.info.rect.right - self.info.rect.left
    }
    pub fn vh(&self) -> i32 {
        self.info.rect.bottom - self.info.rect.top
    }

    pub fn funcs(&self) -> &'static PrimitiveFuncs {
        &tables()[self.fmt.table()]
    }

    fn row_start(&self, y: i32) -> usize {
        let abs = self.info.stride.unsigned_abs() as usize;
        let mr = if self.info.stride < 0 {
            self.info.height - 1 - y
        } else {
            y
        };
        self.guard + mr as usize * abs
    }

    /// The pixel at bitmap coordinates (x, y) of bytes (this image's buffer or a snapshot).
    pub fn pixel_in(&self, bytes: &[u8], x: i32, y: i32) -> u32 {
        let row = self.row_start(y);
        let bpp = self.fmt.bpp as usize;
        let bit = x as usize * bpp;
        let p = row + bit / 8;
        match bpp {
            32 => u32::from_le_bytes(bytes[p..p + 4].try_into().unwrap()),
            24 => u32::from_le_bytes([bytes[p], bytes[p + 1], bytes[p + 2], 0]),
            16 => u16::from_le_bytes([bytes[p], bytes[p + 1]]) as u32,
            8 => bytes[p] as u32,
            _ => ((bytes[p] >> (8 - bpp - bit % 8)) as u32) & ((1 << bpp) - 1),
        }
    }

    /// The pixel at visible coordinates (x, y) of bytes.
    pub fn vpixel_in(&self, bytes: &[u8], x: i32, y: i32) -> u32 {
        self.pixel_in(bytes, self.info.rect.left + x, self.info.rect.top + y)
    }

    pub fn vpixel(&self, x: i32, y: i32) -> u32 {
        self.vpixel_in(&self.buf, x, y)
    }

    pub fn pixel_mask(&self) -> u32 {
        if self.fmt.bpp == 32 {
            u32::MAX
        } else {
            (1u32 << self.fmt.bpp) - 1
        }
    }

    /// A non-empty rectangle in visible coordinates inside the visible area (dibdrv's
    /// get_clipped_rects drops empty ones; the primitives assert !IsRectEmpty).
    pub fn rect_in(&self, inp: &mut In) -> Rect {
        let (w, h) = (self.vw(), self.vh());
        let l = inp.range(0, w - 1);
        let t = inp.range(0, h - 1);
        Rect {
            left: l,
            top: t,
            right: inp.range(l + 1, w),
            bottom: inp.range(t + 1, h),
        }
    }

    /// Fails unless every changed byte of the buffer, against before, lies in pixels allow
    /// permits: guard bytes, row padding and the pixels outside the call's area must not change.
    #[track_caller]
    pub fn check(&self, before: &[u8], allow: &Allow, what: &str) {
        assert_eq!(before.len(), self.buf.len());
        let g = self.guard;
        let abs = self.info.stride.unsigned_abs() as usize;
        let (w, h) = (self.info.width, self.info.height);
        let body = abs * h as usize;
        let fail = |detail: String| -> ! {
            panic!(
                "{what}: {detail}; fmt {:?} {}x{} stride {} rect {:?} table {}",
                self.fmt, w, h, self.info.stride, self.info.rect, self.info.color_table_size
            )
        };
        if let Some(i) = (0..g)
            .chain(g + body..2 * g + body)
            .find(|&i| self.buf[i] != before[i])
        {
            fail(format!(
                "guard byte {} (of {g} each side) written",
                i as isize - g as isize
            ));
        }
        let bpp = self.fmt.bpp as usize;
        for y in 0..h {
            let s = self.row_start(y);
            let (new, old) = (&self.buf[s..s + abs], &before[s..s + abs]);
            if new == old {
                continue;
            }
            for c in 0..abs {
                let diff = new[c] ^ old[c];
                if diff == 0 {
                    continue;
                }
                let xs: Vec<i32> = if bpp >= 8 {
                    vec![(c / (bpp / 8)) as i32]
                } else {
                    let per = 8 / bpp;
                    (0..per)
                        .filter(|k| {
                            diff & ((((1u16 << bpp) - 1) << (8 - bpp * (k + 1))) as u8) != 0
                        })
                        .map(|k| (c * per + k) as i32)
                        .collect()
                };
                for x in xs {
                    if x >= w {
                        if allow.padding {
                            continue;
                        }
                        fail(format!("row padding written at byte {c} of row {y}"));
                    }
                    if !allow.get(x, y) {
                        fail(format!("pixel ({x}, {y}) written outside the call's area"));
                    }
                }
            }
        }
    }
}

/// The pixels a call may write, in bitmap coordinates.
pub struct Allow {
    /// the row padding past the width may be written (convert_to zeroes it, as Wine's does)
    pub padding: bool,
    w: i32,
    h: i32,
    ox: i32,
    oy: i32,
    bits: Vec<bool>,
}

impl Allow {
    pub fn new(img: &Img) -> Allow {
        Allow {
            padding: false,
            w: img.info.width,
            h: img.info.height,
            ox: img.info.rect.left,
            oy: img.info.rect.top,
            bits: vec![false; (img.info.width * img.info.height) as usize],
        }
    }
    pub fn get(&self, x: i32, y: i32) -> bool {
        x >= 0 && y >= 0 && x < self.w && y < self.h && self.bits[(y * self.w + x) as usize]
    }
    /// A pixel in visible coordinates.
    pub fn point(&mut self, x: i32, y: i32) {
        let (x, y) = (x + self.ox, y + self.oy);
        if x >= 0 && y >= 0 && x < self.w && y < self.h {
            self.bits[(y * self.w + x) as usize] = true;
        }
    }
    /// A rectangle in visible coordinates.
    pub fn rect(&mut self, r: &Rect) {
        for y in r.top..r.bottom {
            for x in r.left..r.right {
                self.point(x, y);
            }
        }
    }
}

/// Wine's ROP2 on pixel values (1..=16; R2_NOP 11 and anything else keep the destination).
pub fn rop2(rop: i32, d: u32, s: u32) -> u32 {
    match rop {
        1 => 0,
        2 => !(d | s),
        3 => d & !s,
        4 => !s,
        5 => !d & s,
        6 => !d,
        7 => d ^ s,
        8 => !(d & s),
        9 => d & s,
        10 => !(d ^ s),
        12 => d | !s,
        13 => s,
        14 => !d | s,
        15 => d | s,
        16 => !0,
        _ => d,
    }
}

/// A ROP2 as dibdrv passes them (1..=16).
pub fn pick_rop2(inp: &mut In) -> i32 {
    inp.range(1, 16)
}

/// Fails unless pixel (x, y) (visible coordinates) holds want.
#[track_caller]
pub fn expect_px(img: &Img, x: i32, y: i32, want: u32, what: &str) {
    let got = img.vpixel(x, y);
    let want = want & img.pixel_mask();
    if got != want {
        panic!(
            "{what}: pixel ({x}, {y}) is {got:#x}, want {want:#x}; fmt {:?} {}x{} stride {} rect {:?}",
            img.fmt, img.info.width, img.info.height, img.info.stride, img.info.rect
        );
    }
}
