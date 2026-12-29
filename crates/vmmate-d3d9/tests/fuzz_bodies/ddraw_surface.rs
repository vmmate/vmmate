// SPDX-License-Identifier: GPL-3.0-or-later (the workspace licence)
// The ddraw_surface fuzz entry point, shared by fuzz_targets/ddraw_surface.rs (libFuzzer) and
// tests/fuzz32.rs (the wine-hosted i686 driver). App-supplied surface descriptions: DirectDraw's
// DDPIXELFORMAT, sizes, pitches (app-owned memory), mip and cube requests, colour-keyed row
// conversion and blit rectangle clipping with raw RECTs; and the D3D9/D3D8 layout of a texture of
// any format and any size CreateTexture/CreateVolumeTexture accept (16384 x 16384 x 2048), whose
// byte counts must not wrap a 32-bit usize. Input: raw little-endian fields (see the reads).
use vmmate_d3d9::ddraw::{self, Key, PixelFormat, Rect};
use vmmate_d3d9::{d3d8, format};

struct R<'a>(&'a [u8]);

impl R<'_> {
    fn u8(&mut self) -> u8 {
        let Some((&b, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        b
    }
    fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }
    fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }
    fn i32(&mut self) -> i32 {
        self.u32() as i32
    }
    fn rect(&mut self) -> Rect {
        Rect {
            l: self.i32(),
            t: self.i32(),
            r: self.i32(),
            b: self.i32(),
        }
    }
}

const FOURCC: [&[u8; 4]; 12] = [
    b"DXT1", b"DXT2", b"DXT3", b"DXT4", b"DXT5", b"YUY2", b"UYVY", b"ATI1", b"ATI2", b"INTZ",
    b"NULL", b"DF24",
];

fn d3d9_layout(r: &mut R<'_>) {
    let d3d = match r.u8() % 4 {
        0 => u32::from_le_bytes(*FOURCC[usize::from(r.u8()) % FOURCC.len()]),
        _ => u32::from(r.u8()),
    };
    let Some(f) = format::info(d3d) else {
        return;
    };
    // create_image's limits
    let w = 1 + u32::from(r.u16()) % 16384;
    let h = 1 + u32::from(r.u16()) % 16384;
    let depth = 1 + u32::from(r.u16()) % 2048;
    let pitch = f.pitch(w);
    assert!(pitch >= f.row_bytes(w) && pitch.is_multiple_of(4));
    let want = u64::from(pitch) * u64::from(f.rows(h));
    let got = f.surface_bytes(w, h);
    assert_eq!(
        got as u64,
        want.min(usize::MAX as u64),
        "surface_bytes of {d3d:#x} {w}x{h}"
    );
    let size8 = d3d8::level_size(d3d, w, h, depth);
    assert_eq!(
        u64::from(size8),
        (want * u64::from(depth)).min(u64::from(u32::MAX)),
        "D3D8 level size of {d3d:#x} {w}x{h}x{depth}"
    );
}

pub fn run(data: &[u8]) {
    let mut r = R(data);
    d3d9_layout(&mut r);

    let pf = PixelFormat {
        size: 32,
        flags: r.u32(),
        fourcc: r.u32(),
        bits: r.u32(),
        m1: r.u32(),
        m2: r.u32(),
        m3: r.u32(),
        m4: r.u32(),
    };
    let (w, h) = (r.u32(), r.u32());
    let (flags, caps, caps2, count) = (r.u32(), r.u32(), r.u32(), r.u32());
    let app_pitch = i64::from(r.i32());
    if let Some(f) = ddraw::fmt_of(&pf) {
        let _ = f.d3d9();
        let _ = f.pixel_format();
        let p = ddraw::pitch(f, w);
        let rows = ddraw::rows(f, h);
        if ddraw::client_ok(w, h, app_pitch, f) {
            assert!(app_pitch as u64 * u64::from(rows) <= i32::MAX as u64);
        }
        if !f.is_dxt() {
            assert!(
                u64::from(p) >= (u64::from(w) * u64::from(f.bytes())).min(u64::from(u32::MAX - 7))
            );
        }
        if let Some(n) = ddraw::mip_levels(flags, caps, count, w, h) {
            assert!(n >= 1 && n <= ddraw::full_chain(w, h).max(1));
            let (lw, lh) = ddraw::mip_size(w, h, n - 1);
            assert!(lw >= 1 && lh >= 1);
        }
        let _ = ddraw::cube_check(caps, caps2, w, h);
        let _ = ddraw::kind(caps);
        let _ = ddraw::mem_caps(caps);
        if !f.is_dxt() && !f.is_depth() {
            let b = f.bytes() as usize;
            let px = usize::from(r.u8() % 64);
            let mut pal = [0u32; 256];
            for (i, e) in pal.iter_mut().enumerate().take(usize::from(r.u8())) {
                *e = (i as u32).wrapping_mul(0x0101_0101) ^ r.u32();
            }
            let key = (r.u8() & 1 != 0).then(|| Key {
                lo: r.u32(),
                hi: r.u32(),
            });
            let src: Vec<u8> = (0..px * b).map(|_| r.u8()).collect();
            let mut dst = vec![0u8; px * 4];
            ddraw::convert_row(f, &src, &mut dst, px, key, &pal);
            let v = r.u32();
            let _ = ddraw::fill_argb(f, v, &pal);
            let raw = ddraw::from_argb(f, v);
            let mut one = [0u8; 4];
            ddraw::put_raw(f.bytes(), &mut one, raw);
            let _ = ddraw::raw(f, &one);
        }
    }

    let (src, dst, clip) = (r.rect(), r.rect(), r.rect());
    if let Some((s, d)) = ddraw::clip_blit(src, dst, clip) {
        assert!(!s.empty() && !d.empty());
        assert!(d.l >= clip.l && d.t >= clip.t && d.r <= clip.r && d.b <= clip.b);
    }
    let (sw, sh) = (r.u32(), r.u32());
    if src.inside(sw, sh) {
        assert!(src.w() >= 0 && src.h() >= 0);
    }

    let (dl, sl) = (usize::from(r.u8()), usize::from(r.u8()));
    let lf = r.u8();
    let faces = r.u32();
    let (df, sf) = (
        if lf & 1 != 0 { faces } else { 0 },
        if lf & 2 != 0 { faces << 6 } else { 0 },
    );
    if let Some(pairs) = ddraw::load_pairs(df, sf, dl, sl, lf & 4 != 0, r.u32()) {
        for (d, s, _) in pairs {
            assert!(d.is_none_or(|d| d < dl) && s.is_none_or(|s| s < sl));
        }
    }
    let _ = ddraw::coop_ok(r.u32());
    let _ = ddraw::transform(r.u32());
    let _ = ddraw::render_state(r.u32(), r.u32());
    let _ = ddraw::stage_state(r.u32(), r.u32());
}
