// vmmate-media (GPL-3.0-or-later, see crates/vmmate-media)
// The colour conversion under arbitrary geometry: the direct row kernels (color::fast, NEON on
// aarch64) against the generic path. Input: a 16-byte header (formats, size, strides, buffer
// sizes, rectangles, matrix, range), then the source bytes. Whatever the geometry, nothing
// panics, nothing outside the destination rectangle changes, and where the kernels take a
// conversion the generic path takes it too, within 3 levels on every byte.

use vmmate_media::color::{self, Format, Frame, FrameMut, Matrix, Options};

const FORMATS: [Format; 8] = [
    Format::Nv12,
    Format::I420,
    Format::Yv12,
    Format::Yuy2,
    Format::Rgb32,
    Format::Argb32,
    Format::Uyvy,
    Format::Rgb24,
];

pub fn run(data: &[u8]) {
    let Some((h, src)) = data.split_first_chunk::<16>() else {
        return;
    };
    let (sf, df) = (FORMATS[h[0] as usize % 8], FORMATS[h[1] as usize % 8]);
    let (w, ht) = (1 + h[2] as usize % 96, 1 + h[3] as usize % 64);
    let stride = |f: Format, pad: u8| {
        let s = f.min_stride(w) as isize + (pad & 0x3f) as isize - 8;
        if pad & 0x80 != 0 { -s } else { s }
    };
    let (ss, ds) = (stride(sf, h[4]), stride(df, h[5]));
    let size = |f: Format, cut: u8| {
        let full = f.frame_size(w, ht) + f.min_stride(w) * 2;
        full.saturating_sub(cut as usize % 64 * 4)
    };
    let rect = |b: &[u8]| {
        (b[0] & 1 != 0).then(|| {
            let x = b[1] as usize % (w + 2);
            let y = b[2] as usize % (ht + 2);
            (x, y, 1 + b[3] as usize % (w + 1), 1 + b[0] as usize / 2 % (ht + 1))
        })
    };
    let o = Options {
        matrix: if h[6] & 1 != 0 { Matrix::Bt709 } else { Matrix::Bt601 },
        limited: h[6] & 2 == 0,
        src_rect: rect(&h[8..12]),
        dst_rect: if h[6] & 4 != 0 { rect(&h[8..12]) } else { rect(&h[12..16]) },
        bilinear: h[6] & 8 != 0,
    };
    let mut sbuf = vec![0u8; size(sf, h[7])];
    for (i, b) in sbuf.iter_mut().enumerate() {
        *b = src.get(i % src.len().max(1)).copied().unwrap_or(i as u8);
    }
    let dlen = size(df, h[7] >> 2);
    let s = Frame { data: &sbuf, format: sf, width: w, height: ht, stride: ss };
    // Each path runs over two fills: a byte that differs between them was not written.
    let out = |fill: u8, fast: bool| {
        let mut v = vec![fill; dlen];
        let mut d = FrameMut { data: &mut v, format: df, width: w, height: ht, stride: ds };
        let r = if fast {
            color::fast::convert(&s, &mut d, &o)
        } else {
            Some(color::convert(&s, &mut d, &o))
        };
        (r, v)
    };
    let (Some(r), fa) = out(0xa5, true) else {
        return;
    };
    let (_, fb) = out(0x5a, true);
    let (Some(rg), ga) = out(0xa5, false) else {
        unreachable!()
    };
    let (_, gb) = out(0x5a, false);
    let ctx = format!("{sf:?} -> {df:?} {w}x{ht} {o:?} strides {ss}/{ds}");
    assert_eq!(r.is_ok(), rg.is_ok(), "{ctx}: {r:?} vs {rg:?}");
    if r.is_err() {
        return;
    }
    let tol = if df.is_rgb() { 2 } else { 3 };
    for i in 0..dlen {
        let (fast_wrote, generic_wrote) = (fa[i] == fb[i], ga[i] == gb[i]);
        assert_eq!(fast_wrote, generic_wrote, "{ctx}: byte {i} written by one path only");
        assert!(
            (fa[i] as i32 - ga[i] as i32).abs() <= tol,
            "{ctx}: byte {i}: {} vs {}",
            fa[i],
            ga[i]
        );
    }
}
