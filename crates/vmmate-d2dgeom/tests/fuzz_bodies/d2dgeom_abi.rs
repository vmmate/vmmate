// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// The d2dgeom_abi fuzz entry point, shared by fuzz_targets/d2dgeom_abi.rs (libFuzzer, with
// AddressSanitizer) and tests/fuzz32.rs (the wine-hosted i686 driver, no sanitizer). vmmate-d2dgeom's
// C ABI (what Wine's d2d1 calls from vmmate_d3d.dll): CombineWithGeometry / Outline and Widen on
// figures decoded from the input (raw f32 bits, so NaN, infinities and denormals too; inconsistent
// counts), then the result checked and freed.
use vmmate_d2dgeom::abi::{self, GeomFigures, GeomResult, GeomStroke};

struct R<'a>(&'a [u8]);

impl R<'_> {
    fn u8(&mut self) -> u8 {
        let Some((&b, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        b
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }
    /// Mostly small coordinates (to make crossings), sometimes raw bits.
    fn f32(&mut self) -> f32 {
        match self.u8() % 8 {
            0 => f32::from_bits(self.u32()),
            1 => self.u8() as f32 * 1.0e6,
            _ => (self.u8() as i8) as f32 * 0.5,
        }
    }
}

struct Op {
    pts: Vec<[f32; 2]>,
    lens: Vec<u32>,
    fill: u32,
}

fn operand(r: &mut R<'_>) -> Op {
    let nfig = (r.u8() % 6) as usize;
    let mut pts = Vec::new();
    let mut lens = Vec::new();
    for _ in 0..nfig {
        let n = (r.u8() % 40) as u32;
        for _ in 0..n {
            pts.push([r.f32(), r.f32()]);
        }
        lens.push(n);
    }
    // Occasionally lie about a figure length (the ABI must reject the mismatch).
    if r.u8() == 0xff && !lens.is_empty() {
        lens[0] = lens[0].wrapping_add(1);
    }
    Op {
        pts,
        lens,
        fill: r.u8() as u32 % 3,
    }
}

fn view(o: &Op) -> GeomFigures {
    GeomFigures {
        points: o.pts.as_ptr(),
        point_count: o.pts.len() as u32,
        figure_lens: o.lens.as_ptr(),
        figure_count: o.lens.len() as u32,
        fill_mode: o.fill,
    }
}

fn check(hr: i32, out: &mut GeomResult) {
    if hr == abi::S_OK {
        let sum: u64 = if out.figure_count == 0 {
            0
        } else {
            // SAFETY: a successful call publishes `figure_count` lens until free.
            unsafe { core::slice::from_raw_parts(out.figure_lens, out.figure_count as usize) }
                .iter()
                .map(|&n| n as u64)
                .sum()
        };
        assert_eq!(
            sum, out.point_count as u64,
            "figure lens disagree with the point count"
        );
        if out.point_count != 0 {
            // SAFETY: as above, `point_count` points.
            let p = unsafe { core::slice::from_raw_parts(out.points, out.point_count as usize) };
            assert!(
                p.iter().all(|q| q[0].is_finite() && q[1].is_finite()),
                "non-finite output"
            );
        }
    } else {
        assert!(
            out.owner.is_null() && out.point_count == 0,
            "failure left a result"
        );
    }
    // SAFETY: `out` came from the call above and is freed once.
    unsafe { abi::free(out) };
}

fn empty() -> GeomResult {
    GeomResult {
        points: core::ptr::null(),
        point_count: 0,
        figure_lens: core::ptr::null(),
        figure_count: 0,
        owner: core::ptr::null_mut(),
    }
}

pub fn run(data: &[u8]) {
    let mut r = R(data);
    let a = operand(&mut r);
    let b = operand(&mut r);
    let (fa, fb) = (view(&a), view(&b));
    let op = r.u32() % 6;
    let mut out = empty();
    // SAFETY: both views borrow live vectors with matching counts.
    let hr = unsafe {
        abi::combine(
            &fa,
            if op == 4 { core::ptr::null() } else { &fb },
            op,
            &mut out,
        )
    };
    check(hr, &mut out);

    let closed: Vec<u8> = (0..a.lens.len()).map(|_| r.u8() % 2).collect();
    let dashes: Vec<f32> = (0..r.u8() % 7).map(|_| r.f32()).collect();
    let stroke = GeomStroke {
        width: r.f32(),
        start_cap: r.u8() as u32 % 5,
        end_cap: r.u8() as u32 % 5,
        dash_cap: r.u8() as u32 % 5,
        line_join: r.u8() as u32 % 5,
        miter_limit: r.f32(),
        dash_style: r.u8() as u32 % 7,
        dash_offset: r.f32(),
        dashes: dashes.as_ptr(),
        dash_count: dashes.len() as u32,
    };
    let tolerance = r.f32();
    let mut out = empty();
    // SAFETY: `closed` has figure_count bytes; `dashes` dash_count floats.
    let hr = unsafe { abi::widen(&fa, closed.as_ptr(), &stroke, tolerance, &mut out) };
    check(hr, &mut out);
}
