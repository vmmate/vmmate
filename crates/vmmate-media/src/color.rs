//! Uncompressed video frame conversion (the colour converter and the CPU video processor):
//! any of the common YUV and RGB layouts Media Foundation names, to any other, with optional
//! source rectangle (aperture), nearest-neighbour or bilinear scaling and vertical flip.
//!
//! Conversion goes through one planar 4:4:4 working picture (Y, Cb, Cr or R, G, B, 8 bits per
//! sample). YUV <-> RGB uses ITU-R BT.601 or BT.709 coefficients in limited or full range.
//! Written from the formats' definitions (Microsoft's "Recommended 8-Bit YUV Formats for Video
//! Rendering" and the RGB subtype documentation) and the ITU-R recommendations.

/// Frame layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Nv12,
    Nv11,
    Yv12,
    I420,
    Yuy2,
    Uyvy,
    Yvyu,
    Ayuv,
    /// B, G, R, X (MFVideoFormat_RGB32)
    Rgb32,
    /// B, G, R, A (MFVideoFormat_ARGB32)
    Argb32,
    /// B, G, R
    Rgb24,
    /// 5:6:5, little-endian words
    Rgb565,
    /// 1:5:5:5, little-endian words
    Rgb555,
}

impl Format {
    pub fn is_rgb(self) -> bool {
        matches!(
            self,
            Format::Rgb32 | Format::Argb32 | Format::Rgb24 | Format::Rgb565 | Format::Rgb555
        )
    }

    /// Bytes per pixel of the first plane.
    pub fn bpp(self) -> usize {
        match self {
            Format::Nv12 | Format::Nv11 | Format::Yv12 | Format::I420 => 1,
            Format::Yuy2 | Format::Uyvy | Format::Yvyu | Format::Rgb565 | Format::Rgb555 => 2,
            Format::Rgb24 => 3,
            Format::Ayuv | Format::Rgb32 | Format::Argb32 => 4,
        }
    }

    /// The default (minimum) stride for a width, as MF_MT_DEFAULT_STRIDE reports it (RGB rows
    /// padded to 4 bytes).
    pub fn min_stride(self, width: usize) -> usize {
        let s = self.bpp() * width;
        if self.is_rgb() { s.div_ceil(4) * 4 } else { s }
    }

    /// Bytes of a frame.
    pub fn frame_size(self, width: usize, height: usize) -> usize {
        let s = self.min_stride(width);
        match self {
            Format::Nv12 | Format::Yv12 | Format::I420 => {
                s * height + 2 * (s.div_ceil(2) * height.div_ceil(2))
            }
            Format::Nv11 => s * height + 2 * (s.div_ceil(4) * height),
            _ => s * height,
        }
    }

    /// Horizontal and vertical chroma subsampling.
    fn subsampling(self) -> (usize, usize) {
        match self {
            Format::Nv12 | Format::Yv12 | Format::I420 => (2, 2),
            Format::Nv11 => (4, 1),
            Format::Yuy2 | Format::Uyvy | Format::Yvyu => (2, 1),
            _ => (1, 1),
        }
    }
}

/// YUV <-> RGB coefficients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Matrix {
    Bt601,
    Bt709,
}

/// A frame in memory: `stride` bytes per row of the first plane (negative: bottom-up rows, as
/// RGB frames are by default in DirectShow).
pub struct Frame<'a> {
    pub data: &'a [u8],
    pub format: Format,
    pub width: usize,
    pub height: usize,
    pub stride: isize,
}

pub struct FrameMut<'a> {
    pub data: &'a mut [u8],
    pub format: Format,
    pub width: usize,
    pub height: usize,
    pub stride: isize,
}

/// A rectangle (x, y, width, height).
pub type Rect = (usize, usize, usize, usize);

/// Conversion options.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub matrix: Matrix,
    /// Limited (16-235) YUV range; false: full range.
    pub limited: bool,
    /// Source rectangle (default: the whole frame).
    pub src_rect: Option<Rect>,
    /// Destination rectangle (default: the whole frame); the rest is left as it is.
    pub dst_rect: Option<Rect>,
    pub bilinear: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            matrix: Matrix::Bt601,
            limited: true,
            src_rect: None,
            dst_rect: None,
            bilinear: false,
        }
    }
}

/// A planar 4:4:4 working picture: three planes of w*h samples (YUV or RGB).
struct Work {
    w: usize,
    h: usize,
    p: [Vec<u8>; 3],
    rgb: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConvertError {
    Geometry(&'static str),
    BufferTooSmall,
}

/// Plane layout of a frame: (offset, stride) of each plane in `data`, rows top-down.
fn planes(f: Format, h: usize, stride: usize) -> [(usize, usize); 3] {
    let y = stride * h;
    match f {
        Format::Nv12 => [(0, stride), (y, stride), (y, stride)],
        Format::Nv11 => [(0, stride), (y, stride / 2), (y, stride / 2)],
        Format::I420 => [
            (0, stride),
            (y, stride / 2),
            (y + stride / 2 * h.div_ceil(2), stride / 2),
        ],
        Format::Yv12 => [
            (0, stride),
            (y + stride / 2 * h.div_ceil(2), stride / 2),
            (y, stride / 2),
        ],
        _ => [(0, stride), (0, stride), (0, stride)],
    }
}

/// Bytes a frame of `h` rows at `stride` needs (None: it would not fit in memory).
fn needed(f: Format, h: usize, stride: usize) -> Option<usize> {
    let (_, sy) = f.subsampling();
    let rows_c = h.div_ceil(sy);
    let luma = stride.checked_mul(h)?;
    let chroma = match f {
        Format::Nv12 => stride.checked_mul(rows_c)?,
        Format::Nv11 => (stride / 2).checked_mul(rows_c)?,
        Format::I420 | Format::Yv12 => (stride / 2).checked_mul(rows_c)?.checked_mul(2)?,
        _ => 0,
    };
    luma.checked_add(chroma)
}

/// Largest frame side and row stride the conversion takes (8192 lines of 4-byte pixels).
pub const MAX_SIDE: usize = 8192;
pub const MAX_STRIDE: usize = 4 * MAX_SIDE + 4096;

/// Whether a frame's geometry suits its layout: subsampled formats need whole chroma samples
/// (even widths for 4:2:0 and 4:2:2, even heights for 4:2:0, widths of 4n for NV11), and sizes
/// and stride stay within the caps.
pub fn geometry_ok(f: Format, width: usize, height: usize, stride: isize) -> bool {
    let (sx, sy) = f.subsampling();
    let s = stride.unsigned_abs();
    width > 0
        && height > 0
        && width <= MAX_SIDE
        && height <= MAX_SIDE
        && width.is_multiple_of(sx)
        && height.is_multiple_of(sy)
        && s >= f.bpp() * width
        && s <= MAX_STRIDE
}

fn clamp8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// (Kr, Kb) in 1/65536 units.
fn coefficients(m: Matrix) -> (i64, i64) {
    match m {
        Matrix::Bt601 => (19595, 7471), // 0.299, 0.114
        Matrix::Bt709 => (13933, 4732), // 0.2126, 0.0722
    }
}

fn yuv_to_rgb(y: u8, u: u8, v: u8, m: Matrix, limited: bool) -> (u8, u8, u8) {
    let (kr, kb) = coefficients(m);
    let kg = 65536 - kr - kb;
    // normalised Y in [0, 1] and Cb, Cr in [-0.5, 0.5], scaled by 65536 * 255
    let (yn, cb, cr) = if limited {
        (
            ((y as i64 - 16) * 255 * 65536) / 219,
            ((u as i64 - 128) * 255 * 65536) / 224,
            ((v as i64 - 128) * 255 * 65536) / 224,
        )
    } else {
        (
            (y as i64) * 65536,
            (u as i64 - 128) * 65536,
            (v as i64 - 128) * 65536,
        )
    };
    // R = Y + 2(1-Kr) Cr; B = Y + 2(1-Kb) Cb; G = (Y - Kr R - Kb B) / Kg
    let r = yn + 2 * (65536 - kr) * cr / 65536;
    let b = yn + 2 * (65536 - kb) * cb / 65536;
    let g = (yn * 65536 - kr * r - kb * b) / kg;
    let to8 = |x: i64| clamp8(((x + 32768) >> 16) as i32);
    (to8(r), to8(g), to8(b))
}

fn rgb_to_yuv(r: u8, g: u8, b: u8, m: Matrix, limited: bool) -> (u8, u8, u8) {
    let (kr, kb) = coefficients(m);
    let kg = 65536 - kr - kb;
    let (r, g, b) = (r as i64, g as i64, b as i64);
    let y = kr * r + kg * g + kb * b; // * 65536, 0..255
    let cb = (b * 65536 - y) * 32768 / (65536 - kb); // * 65536, -127.5..127.5
    let cr = (r * 65536 - y) * 32768 / (65536 - kr);
    if limited {
        (
            clamp8(((16 * 65536 + y * 219 / 255 + 32768) >> 16) as i32),
            clamp8(((128 * 65536 + cb * 224 / 255 + 32768) >> 16) as i32),
            clamp8(((128 * 65536 + cr * 224 / 255 + 32768) >> 16) as i32),
        )
    } else {
        (
            clamp8(((y + 32768) >> 16) as i32),
            clamp8(((128 * 65536 + cb + 32768) >> 16) as i32),
            clamp8(((128 * 65536 + cr + 32768) >> 16) as i32),
        )
    }
}

/// Row `r` (top-down) of a frame's first plane starts at this byte.
fn row_start(len: usize, stride: isize, h: usize, r: usize) -> Option<usize> {
    if stride >= 0 {
        Some(r * stride as usize)
    } else {
        let s = (-stride) as usize;
        let _ = len;
        Some((h - 1 - r) * s)
    }
}

/// Reads a frame (its source rectangle) into a working picture.
fn read(f: &Frame, rect: Rect) -> Result<Work, ConvertError> {
    let (x0, y0, w, h) = rect;
    let s = f.stride.unsigned_abs();
    if needed(f.format, f.height, s).is_none_or(|n| f.data.len() < n) {
        return Err(ConvertError::BufferTooSmall);
    }
    let mut p = [vec![0u8; w * h], vec![0u8; w * h], vec![0u8; w * h]];
    let rgb = f.format.is_rgb();
    let pl = planes(f.format, f.height, s);
    let (sx, sy) = f.format.subsampling();
    let d = f.data;
    for r in 0..h {
        let sr = y0 + r;
        let base = row_start(d.len(), f.stride, f.height, sr).unwrap();
        for c in 0..w {
            let sc = x0 + c;
            let o = r * w + c;
            let (a, b, cc) = match f.format {
                Format::Nv12 | Format::Nv11 => {
                    let crow = pl[1].0 + (sr / sy) * pl[1].1;
                    let ci = crow + (sc / sx) * 2;
                    (d[base + sc], d[ci], d[ci + 1])
                }
                Format::I420 | Format::Yv12 => {
                    let ci = (sr / sy) * pl[1].1 + sc / sx;
                    (d[base + sc], d[pl[1].0 + ci], d[pl[2].0 + ci])
                }
                Format::Yuy2 | Format::Uyvy | Format::Yvyu => {
                    let px = base + (sc / 2) * 4;
                    let (y0b, u, y1b, v) = match f.format {
                        Format::Yuy2 => (d[px], d[px + 1], d[px + 2], d[px + 3]),
                        Format::Yvyu => (d[px], d[px + 3], d[px + 2], d[px + 1]),
                        _ => (d[px + 1], d[px], d[px + 3], d[px + 2]),
                    };
                    (if sc % 2 == 0 { y0b } else { y1b }, u, v)
                }
                Format::Ayuv => {
                    // V, U, Y, A
                    let px = base + sc * 4;
                    (d[px + 2], d[px + 1], d[px])
                }
                Format::Rgb32 | Format::Argb32 => {
                    let px = base + sc * 4;
                    (d[px + 2], d[px + 1], d[px])
                }
                Format::Rgb24 => {
                    let px = base + sc * 3;
                    (d[px + 2], d[px + 1], d[px])
                }
                Format::Rgb565 => {
                    let v = u16::from_le_bytes([d[base + sc * 2], d[base + sc * 2 + 1]]);
                    let (r5, g6, b5) = ((v >> 11) & 31, (v >> 5) & 63, v & 31);
                    (
                        ((r5 << 3) | (r5 >> 2)) as u8,
                        ((g6 << 2) | (g6 >> 4)) as u8,
                        ((b5 << 3) | (b5 >> 2)) as u8,
                    )
                }
                Format::Rgb555 => {
                    let v = u16::from_le_bytes([d[base + sc * 2], d[base + sc * 2 + 1]]);
                    let (r5, g5, b5) = ((v >> 10) & 31, (v >> 5) & 31, v & 31);
                    (
                        ((r5 << 3) | (r5 >> 2)) as u8,
                        ((g5 << 3) | (g5 >> 2)) as u8,
                        ((b5 << 3) | (b5 >> 2)) as u8,
                    )
                }
            };
            p[0][o] = a;
            p[1][o] = b;
            p[2][o] = cc;
        }
    }
    Ok(Work { w, h, p, rgb })
}

fn to_space(mut wk: Work, rgb: bool, o: &Options) -> Work {
    if wk.rgb == rgb {
        return wk;
    }
    for i in 0..wk.w * wk.h {
        let (a, b, c) = (wk.p[0][i], wk.p[1][i], wk.p[2][i]);
        let (x, y, z) = if rgb {
            yuv_to_rgb(a, b, c, o.matrix, o.limited)
        } else {
            rgb_to_yuv(a, b, c, o.matrix, o.limited)
        };
        wk.p[0][i] = x;
        wk.p[1][i] = y;
        wk.p[2][i] = z;
    }
    wk.rgb = rgb;
    wk
}

fn scale(wk: Work, w: usize, h: usize, bilinear: bool) -> Work {
    if wk.w == w && wk.h == h {
        return wk;
    }
    let mut p = [vec![0u8; w * h], vec![0u8; w * h], vec![0u8; w * h]];
    for (k, plane) in p.iter_mut().enumerate() {
        let src = &wk.p[k];
        for y in 0..h {
            for x in 0..w {
                plane[y * w + x] = if bilinear && wk.w > 1 && wk.h > 1 {
                    // centre-aligned sample positions, 8.8 fixed point
                    // u64: (2x+1)*w*128 overflows a 32-bit usize on large upscales
                    let fx = ((((2 * x + 1) as u64 * wk.w as u64 * 128) / w as u64)
                        .saturating_sub(128) as usize)
                        .min((wk.w - 1) * 256);
                    let fy = ((((2 * y + 1) as u64 * wk.h as u64 * 128) / h as u64)
                        .saturating_sub(128) as usize)
                        .min((wk.h - 1) * 256);
                    let (x0, y0) = (fx / 256, fy / 256);
                    let (x1, y1) = ((x0 + 1).min(wk.w - 1), (y0 + 1).min(wk.h - 1));
                    let (ax, ay) = (fx % 256, fy % 256);
                    let s = |xx: usize, yy: usize| src[yy * wk.w + xx] as usize;
                    let top = s(x0, y0) * (256 - ax) + s(x1, y0) * ax;
                    let bot = s(x0, y1) * (256 - ax) + s(x1, y1) * ax;
                    ((top * (256 - ay) + bot * ay + 32768) >> 16) as u8
                } else {
                    src[((y as u64 * wk.h as u64 / h as u64) as usize) * wk.w
                        + (x as u64 * wk.w as u64 / w as u64) as usize]
                };
            }
        }
    }
    Work {
        w,
        h,
        p,
        rgb: wk.rgb,
    }
}

fn write(wk: &Work, f: &mut FrameMut, rect: Rect) -> Result<(), ConvertError> {
    let (x0, y0, w, h) = rect;
    let s = f.stride.unsigned_abs();
    if needed(f.format, f.height, s).is_none_or(|n| f.data.len() < n) {
        return Err(ConvertError::BufferTooSmall);
    }
    let pl = planes(f.format, f.height, s);
    let (sx, sy) = f.format.subsampling();
    let len = f.data.len();
    let d = &mut *f.data;
    let at = |k: usize, x: usize, y: usize| wk.p[k][y * wk.w + x];
    // chroma of a subsampled position: the average of the samples it covers
    let avg = |k: usize, cx: usize, cy: usize| -> u8 {
        let (mut sum, mut n) = (0u32, 0u32);
        for yy in cy * sy..((cy + 1) * sy).min(h) {
            for xx in cx * sx..((cx + 1) * sx).min(w) {
                sum += at(k, xx, yy) as u32;
                n += 1;
            }
        }
        (sum + n / 2).checked_div(n).map_or(128, |v| v as u8)
    };
    for r in 0..h {
        let dr = y0 + r;
        let base = row_start(len, f.stride, f.height, dr).unwrap();
        for c in 0..w {
            let dc = x0 + c;
            let (a, b, cc) = (at(0, c, r), at(1, c, r), at(2, c, r));
            match f.format {
                Format::Nv12 | Format::Nv11 | Format::I420 | Format::Yv12 => d[base + dc] = a,
                Format::Yuy2 | Format::Uyvy | Format::Yvyu => {
                    let px = base + (dc / 2) * 4;
                    let yo = match f.format {
                        Format::Uyvy => 1,
                        _ => 0,
                    } + (dc % 2) * 2;
                    d[px + yo] = a;
                    if c % 2 == 0 {
                        let (u, v) = (avg(1, c / 2, r), avg(2, c / 2, r));
                        let (uo, vo) = match f.format {
                            Format::Yuy2 => (1, 3),
                            Format::Yvyu => (3, 1),
                            _ => (0, 2),
                        };
                        d[px + uo] = u;
                        d[px + vo] = v;
                    }
                }
                Format::Ayuv => {
                    let px = base + dc * 4;
                    d[px] = cc;
                    d[px + 1] = b;
                    d[px + 2] = a;
                    d[px + 3] = 0xff;
                }
                Format::Rgb32 | Format::Argb32 => {
                    let px = base + dc * 4;
                    d[px] = cc;
                    d[px + 1] = b;
                    d[px + 2] = a;
                    d[px + 3] = 0xff;
                }
                Format::Rgb24 => {
                    let px = base + dc * 3;
                    d[px] = cc;
                    d[px + 1] = b;
                    d[px + 2] = a;
                }
                Format::Rgb565 => {
                    let v = ((a as u16 >> 3) << 11) | ((b as u16 >> 2) << 5) | (cc as u16 >> 3);
                    d[base + dc * 2..base + dc * 2 + 2].copy_from_slice(&v.to_le_bytes());
                }
                Format::Rgb555 => {
                    let v = ((a as u16 >> 3) << 10) | ((b as u16 >> 3) << 5) | (cc as u16 >> 3);
                    d[base + dc * 2..base + dc * 2 + 2].copy_from_slice(&v.to_le_bytes());
                }
            }
        }
    }
    // the chroma planes of planar and semi-planar layouts
    if matches!(
        f.format,
        Format::Nv12 | Format::Nv11 | Format::I420 | Format::Yv12
    ) {
        // the destination rectangle's chroma (its origin must sit on the subsampling grid)
        if x0 % sx != 0 || y0 % sy != 0 {
            return Err(ConvertError::Geometry(
                "destination rectangle off the chroma grid",
            ));
        }
        for cy in 0..h.div_ceil(sy) {
            for cx in 0..w.div_ceil(sx) {
                let (u, v) = (avg(1, cx, cy), avg(2, cx, cy));
                let (dcx, dcy) = (x0 / sx + cx, y0 / sy + cy);
                match f.format {
                    Format::Nv12 | Format::Nv11 => {
                        let i = pl[1].0 + dcy * pl[1].1 + dcx * 2;
                        d[i] = u;
                        d[i + 1] = v;
                    }
                    _ => {
                        d[pl[1].0 + dcy * pl[1].1 + dcx] = u;
                        d[pl[2].0 + dcy * pl[2].1 + dcx] = v;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Converts `src` into `dst` (scaling the source rectangle onto the destination rectangle).
pub fn convert(src: &Frame, dst: &mut FrameMut, o: &Options) -> Result<(), ConvertError> {
    let sr = o.src_rect.unwrap_or((0, 0, src.width, src.height));
    let dr = o.dst_rect.unwrap_or((0, 0, dst.width, dst.height));
    if !geometry_ok(src.format, src.width, src.height, src.stride)
        || !geometry_ok(dst.format, dst.width, dst.height, dst.stride)
    {
        return Err(ConvertError::Geometry(
            "frame size or stride unsuitable for the layout",
        ));
    }
    let ok = |r: Rect, w: usize, h: usize| {
        r.2 > 0
            && r.3 > 0
            && r.0.checked_add(r.2).is_some_and(|e| e <= w)
            && r.1.checked_add(r.3).is_some_and(|e| e <= h)
    };
    if !ok(sr, src.width, src.height) || !ok(dr, dst.width, dst.height) {
        return Err(ConvertError::Geometry("rectangle outside the frame"));
    }
    let wk = read(src, sr)?;
    let wk = to_space(wk, dst.format.is_rgb(), o);
    let wk = scale(wk, dr.2, dr.3, o.bilinear);
    write(&wk, dst, dr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vproc2_is_on_unless_exactly_0() {
        assert!(vproc2_switch(None), "on since the all-on build");
        assert!(vproc2_switch(Some("1")));
        assert!(!vproc2_switch(Some("0")), "the kill switch");
    }

    const ALL: [Format; 13] = [
        Format::Nv12,
        Format::Nv11,
        Format::Yv12,
        Format::I420,
        Format::Yuy2,
        Format::Uyvy,
        Format::Yvyu,
        Format::Ayuv,
        Format::Rgb32,
        Format::Argb32,
        Format::Rgb24,
        Format::Rgb565,
        Format::Rgb555,
    ];

    #[test]
    fn primaries_round_trip() {
        for m in [Matrix::Bt601, Matrix::Bt709] {
            for limited in [true, false] {
                for (r, g, b) in [
                    (255, 0, 0),
                    (0, 255, 0),
                    (0, 0, 255),
                    (255, 255, 255),
                    (0, 0, 0),
                    (128, 64, 200),
                ] {
                    let (y, u, v) = rgb_to_yuv(r, g, b, m, limited);
                    let (r2, g2, b2) = yuv_to_rgb(y, u, v, m, limited);
                    let d = |a: u8, b: u8| (a as i32 - b as i32).abs();
                    assert!(
                        d(r, r2) <= 2 && d(g, g2) <= 2 && d(b, b2) <= 2,
                        "{m:?} {limited} {:?} -> {:?}",
                        (r, g, b),
                        (r2, g2, b2)
                    );
                }
            }
        }
        // limited-range white and black
        assert_eq!(
            rgb_to_yuv(255, 255, 255, Matrix::Bt601, true),
            (235, 128, 128)
        );
        assert_eq!(rgb_to_yuv(0, 0, 0, Matrix::Bt601, true), (16, 128, 128));
    }

    /// Every layout to every layout and back keeps a flat colour (within rounding).
    #[test]
    fn all_layouts_round_trip_flat_colour() {
        let (w, h) = (8, 4);
        let mut rgb = vec![0u8; Format::Rgb32.frame_size(w, h)];
        for px in rgb.chunks_mut(4) {
            px.copy_from_slice(&[40, 160, 220, 255]);
        }
        let src = Frame {
            data: &rgb,
            format: Format::Rgb32,
            width: w,
            height: h,
            stride: (w * 4) as isize,
        };
        for f in ALL {
            let mut mid = vec![0u8; f.frame_size(w, h)];
            let stride = f.min_stride(w) as isize;
            convert(
                &src,
                &mut FrameMut {
                    data: &mut mid,
                    format: f,
                    width: w,
                    height: h,
                    stride,
                },
                &Options::default(),
            )
            .unwrap();
            let mut back = vec![0u8; rgb.len()];
            let m = Frame {
                data: &mid,
                format: f,
                width: w,
                height: h,
                stride,
            };
            convert(
                &m,
                &mut FrameMut {
                    data: &mut back,
                    format: Format::Rgb32,
                    width: w,
                    height: h,
                    stride: (w * 4) as isize,
                },
                &Options::default(),
            )
            .unwrap();
            let tol = if matches!(f, Format::Rgb565 | Format::Rgb555) {
                10
            } else {
                3
            };
            for (a, b) in back.chunks(4).zip(rgb.chunks(4)) {
                for k in 0..3 {
                    assert!(
                        (a[k] as i32 - b[k] as i32).abs() <= tol,
                        "{f:?}: {a:?} vs {b:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn negative_stride_flips() {
        let (w, h) = (2, 2);
        // top row red, bottom row blue, top-down
        let src: Vec<u8> = [
            [0, 0, 255, 255],
            [0, 0, 255, 255],
            [255, 0, 0, 255],
            [255, 0, 0, 255],
        ]
        .concat();
        let f = Frame {
            data: &src,
            format: Format::Rgb32,
            width: w,
            height: h,
            stride: 8,
        };
        let mut out = vec![0u8; 16];
        convert(
            &f,
            &mut FrameMut {
                data: &mut out,
                format: Format::Rgb32,
                width: w,
                height: h,
                stride: -8,
            },
            &Options::default(),
        )
        .unwrap();
        // bottom-up: memory starts with the bottom (blue) row
        assert_eq!(&out[..4], &[255, 0, 0, 255]);
        assert_eq!(&out[8..12], &[0, 0, 255, 255]);
    }

    #[test]
    fn scaling_and_rectangles() {
        let (w, h) = (4, 4);
        let mut src = vec![0u8; Format::Rgb32.frame_size(w, h)];
        for (i, px) in src.chunks_mut(4).enumerate() {
            let v = if i % w < 2 { 0 } else { 200 };
            px.copy_from_slice(&[v, v, v, 255]);
        }
        let f = Frame {
            data: &src,
            format: Format::Rgb32,
            width: w,
            height: h,
            stride: 16,
        };
        let mut out = vec![0u8; Format::Rgb32.frame_size(2, 2)];
        let o = Options {
            src_rect: Some((2, 0, 2, 4)),
            ..Default::default()
        };
        convert(
            &f,
            &mut FrameMut {
                data: &mut out,
                format: Format::Rgb32,
                width: 2,
                height: 2,
                stride: 8,
            },
            &o,
        )
        .unwrap();
        assert!(out.chunks(4).all(|p| p[0] == 200), "{out:?}");
        let bad = Options {
            src_rect: Some((3, 0, 2, 4)),
            ..Default::default()
        };
        assert!(
            convert(
                &f,
                &mut FrameMut {
                    data: &mut out,
                    format: Format::Rgb32,
                    width: 2,
                    height: 2,
                    stride: 8
                },
                &bad
            )
            .is_err()
        );
        let mut small = vec![0u8; 3];
        assert_eq!(
            convert(
                &f,
                &mut FrameMut {
                    data: &mut small,
                    format: Format::Rgb32,
                    width: 2,
                    height: 2,
                    stride: 8
                },
                &Options::default()
            ),
            Err(ConvertError::BufferTooSmall)
        );
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    /// Review finding (2026-10-18): odd widths/heights on subsampled layouts indexed one byte
    /// past exactly-sized buffers (a panic, which aborts the process); they are now refused.
    #[test]
    fn odd_geometry_is_refused_not_a_panic() {
        let cases = [
            (Format::Nv12, 3, 2),
            (Format::I420, 3, 2),
            (Format::Yv12, 2, 3),
            (Format::Nv11, 5, 2),
            (Format::Yuy2, 3, 2),
        ];
        for (f, w, h) in cases {
            let stride = f.min_stride(w);
            let src = vec![0u8; f.frame_size(w, h)];
            let mut dst = vec![0u8; Format::Rgb32.frame_size(w, h)];
            let r = convert(
                &Frame {
                    data: &src,
                    format: f,
                    width: w,
                    height: h,
                    stride: stride as isize,
                },
                &mut FrameMut {
                    data: &mut dst,
                    format: Format::Rgb32,
                    width: w,
                    height: h,
                    stride: 4 * w as isize,
                },
                &Options::default(),
            );
            assert!(r.is_err(), "{f:?} {w}x{h}");
            let rgb = vec![0u8; Format::Rgb32.frame_size(w, h)];
            let mut out = vec![0u8; f.frame_size(w, h)];
            let r = convert(
                &Frame {
                    data: &rgb,
                    format: Format::Rgb32,
                    width: w,
                    height: h,
                    stride: 4 * w as isize,
                },
                &mut FrameMut {
                    data: &mut out,
                    format: f,
                    width: w,
                    height: h,
                    stride: stride as isize,
                },
                &Options::default(),
            );
            assert!(r.is_err(), "RGB32 -> {f:?} {w}x{h}");
        }
        assert!(!geometry_ok(Format::Rgb32, 16, 16, isize::MAX));
        assert!(geometry_ok(Format::Rgb32, 3, 3, 12));
    }
}

/// VMMATE_MEDIA_VPROC2 (on unless `0` since the all-on build): the video
/// processor's and colour converter's Windows answers (com/vproc.rs) and the direct row kernels
/// below (`convert_v2`). `0` keeps `convert` and the old answers.
pub fn vproc2() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| vproc2_switch(std::env::var("VMMATE_MEDIA_VPROC2").ok().as_deref()))
}

fn vproc2_switch(v: Option<&str>) -> bool {
    v != Some("0")
}

/// `convert` with the direct row kernels (`fast`) for the unscaled YUV <-> RGB32 cases: one pass
/// from the source rows into the destination rows, no working picture. Every other case, and
/// any frame the kernels do not take, goes through `convert`.
/// A YUV frame with a negative stride is refused: "YUV images should always be top-down"
/// (Microsoft, Media Foundation "Image Stride"), and a bottom-up reading of the luma rows alone
/// would pair them with the wrong chroma rows.
pub fn convert_v2(src: &Frame, dst: &mut FrameMut, o: &Options) -> Result<(), ConvertError> {
    if (src.stride < 0 && !src.format.is_rgb()) || (dst.stride < 0 && !dst.format.is_rgb()) {
        return Err(ConvertError::Geometry("YUV frames are top-down"));
    }
    match fast::convert(src, dst, o) {
        Some(r) => r,
        None => convert(src, dst, o),
    }
}

/// Direct row kernels: NV12, I420/IYUV, YV12, YUY2 <-> RGB32/ARGB32 without scaling, integer Q8
/// coefficients (Microsoft's "Recommended 8-Bit YUV Formats for Video Rendering" formulas for
/// BT.601 limited range; the same derivation for BT.709 and full range). Chroma is replicated on
/// upsampling and box-averaged (RGB, rounding half up) on downsampling. The scalar row functions
/// are the reference; the NEON ones (aarch64) are bit-exact with them.
pub mod fast {
    use super::{ConvertError, Format, Frame, FrameMut, Matrix, Options, Rect};

    /// YUV -> RGB in Q8: R = (m*(Y-off) + rv*E + 128) >> 8, G = (m*C - gu*D - gv*E + 128) >> 8,
    /// B = (m*C + bu*D + 128) >> 8, each clamped to 0..=255 (C = Y - off, D = U - 128, E = V - 128).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ToRgb {
        pub y_off: i32,
        pub y_mul: i32,
        pub rv: i32,
        pub gu: i32,
        pub gv: i32,
        pub bu: i32,
    }

    /// RGB -> YUV in Q8: Y = ((yr R + yg G + yb B + 128) >> 8) + y_off,
    /// U = ((ur R + ug G + ub B + 128) >> 8) + 128, V likewise, each clamped to 0..=255.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct ToYuv {
        pub y_off: i32,
        pub yr: i32,
        pub yg: i32,
        pub yb: i32,
        pub ur: i32,
        pub ug: i32,
        pub ub: i32,
        pub vr: i32,
        pub vg: i32,
        pub vb: i32,
    }

    fn kr_kb(m: Matrix) -> (f64, f64) {
        match m {
            Matrix::Bt601 => (0.299, 0.114),
            Matrix::Bt709 => (0.2126, 0.0722),
        }
    }

    fn q8(x: f64) -> i32 {
        (x * 256.0).round() as i32
    }

    pub fn to_rgb(m: Matrix, limited: bool) -> ToRgb {
        let (kr, kb) = kr_kb(m);
        let kg = 1.0 - kr - kb;
        let (ys, cs, y_off) = if limited {
            (255.0 / 219.0, 255.0 / 224.0, 16)
        } else {
            (1.0, 1.0, 0)
        };
        ToRgb {
            y_off,
            y_mul: q8(ys),
            rv: q8(2.0 * (1.0 - kr) * cs),
            gu: q8(2.0 * kb * (1.0 - kb) / kg * cs),
            gv: q8(2.0 * kr * (1.0 - kr) / kg * cs),
            bu: q8(2.0 * (1.0 - kb) * cs),
        }
    }

    pub fn to_yuv(m: Matrix, limited: bool) -> ToYuv {
        let (kr, kb) = kr_kb(m);
        let (ys, cs, y_off) = if limited {
            (219.0 / 255.0, 224.0 / 255.0, 16)
        } else {
            (1.0, 1.0, 0)
        };
        // the rows sum exactly, so grey stays grey: Y's coefficients to the range's scale, U's
        // and V's to zero
        let (yr, yb) = (q8(kr * ys), q8(kb * ys));
        let (ur, ub) = (q8(-kr / (2.0 * (1.0 - kb)) * cs), q8(0.5 * cs));
        let (vr, vb) = (q8(0.5 * cs), q8(-kb / (2.0 * (1.0 - kr)) * cs));
        ToYuv {
            y_off,
            yr,
            yg: q8(ys) - yr - yb,
            yb,
            ur,
            ug: -ur - ub,
            ub,
            vr,
            vg: -vr - vb,
            vb,
        }
    }

    #[inline(always)]
    fn sat(x: i32) -> u8 {
        ((x + 128) >> 8).clamp(0, 255) as u8
    }

    #[inline(always)]
    pub fn px_rgb(k: &ToRgb, y: u8, u: u8, v: u8) -> [u8; 3] {
        let c = (y as i32 - k.y_off) * k.y_mul;
        let (d, e) = (u as i32 - 128, v as i32 - 128);
        [
            sat(c + k.rv * e),
            sat(c - k.gu * d - k.gv * e),
            sat(c + k.bu * d),
        ]
    }

    #[inline(always)]
    pub fn px_y(k: &ToYuv, r: u8, g: u8, b: u8) -> u8 {
        sat(k.yr * r as i32 + k.yg * g as i32 + k.yb * b as i32 + (k.y_off << 8))
    }

    #[inline(always)]
    pub fn px_uv(k: &ToYuv, r: u8, g: u8, b: u8) -> (u8, u8) {
        let (r, g, b) = (r as i32, g as i32, b as i32);
        (
            sat(k.ur * r + k.ug * g + k.ub * b + (128 << 8)),
            sat(k.vr * r + k.vg * g + k.vb * b + (128 << 8)),
        )
    }

    /// Chroma of a YUV row for the row kernels.
    #[derive(Clone, Copy)]
    pub enum Chroma<'a> {
        /// Interleaved Cb, Cr per two pixels (NV12): n bytes.
        Nv(&'a [u8]),
        /// Separate Cb and Cr planes (I420, YV12): n / 2 bytes each.
        Planar(&'a [u8], &'a [u8]),
    }

    /// Mutable chroma of a YUV row.
    pub enum ChromaMut<'a> {
        Nv(&'a mut [u8]),
        Planar(&'a mut [u8], &'a mut [u8]),
    }

    /// One row of a 4:2:0 picture (`y`: n luma samples, n even) to BGRX (`out`: 4n bytes),
    /// from pixel `from` (even) on. Pixel pairs share their chroma.
    pub fn yuv420_row_scalar(k: &ToRgb, y: &[u8], c: Chroma, out: &mut [u8], from: usize) {
        let n = out.len() / 4;
        let pairs = out[from * 4..n * 4]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(y[from..n].as_chunks::<2>().0);
        match c {
            Chroma::Nv(uv) => {
                for ((o, y), c) in pairs.zip(uv[from..n].as_chunks::<2>().0) {
                    pair(k, o, y[0], y[1], c[0], c[1]);
                }
            }
            Chroma::Planar(u, v) => {
                let uv = u[from / 2..n / 2].iter().zip(&v[from / 2..n / 2]);
                for ((o, y), (u, v)) in pairs.zip(uv) {
                    pair(k, o, y[0], y[1], *u, *v);
                }
            }
        }
    }

    #[inline(always)]
    fn pair(k: &ToRgb, o: &mut [u8; 8], y0: u8, y1: u8, u: u8, v: u8) {
        let [r, g, b] = px_rgb(k, y0, u, v);
        let [r1, g1, b1] = px_rgb(k, y1, u, v);
        *o = [b, g, r, 0xff, b1, g1, r1, 0xff];
    }

    /// One YUY2 row (`src`: 2n bytes, n even) to BGRX (`out`: 4n bytes).
    pub fn yuy2_row_scalar(k: &ToRgb, src: &[u8], out: &mut [u8], from: usize) {
        let n = out.len() / 4;
        let src = src[from * 2..n * 2].as_chunks::<4>().0;
        for (o, s) in out[from * 4..n * 4]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(src)
        {
            pair(k, o, s[0], s[2], s[1], s[3]);
        }
    }

    /// Luma of one BGRX row (`rgb`: 4n bytes) into `y` (n bytes).
    pub fn y_row_scalar(k: &ToYuv, rgb: &[u8], y: &mut [u8], from: usize) {
        let n = y.len();
        let px = rgb[from * 4..n * 4].as_chunks::<4>().0;
        for (y, p) in y[from..].iter_mut().zip(px) {
            *y = px_y(k, p[2], p[1], p[0]);
        }
    }

    /// The rounded average of R, G, B over pixel pairs (each two BGRX pixels).
    #[inline(always)]
    fn avg_rgb(pairs: &[&[u8; 8]]) -> (u8, u8, u8) {
        let (mut s, n) = ([0u32; 3], pairs.len() as u32 * 2);
        for p in pairs {
            for (ch, s) in s.iter_mut().enumerate() {
                *s += p[ch] as u32 + p[4 + ch] as u32;
            }
        }
        let a = |v: u32| ((v + n / 2) / n) as u8;
        (a(s[2]), a(s[1]), a(s[0]))
    }

    /// 4:2:0 chroma of two BGRX rows (each 4n bytes, n even): the 2x2 box average of RGB.
    pub fn uv420_row_scalar(k: &ToYuv, r0: &[u8], r1: &[u8], c: &mut ChromaMut, from: usize) {
        let n = r0.len() / 4;
        let src = r0[from * 4..n * 4]
            .as_chunks::<8>()
            .0
            .iter()
            .zip(r1[from * 4..n * 4].as_chunks::<8>().0)
            .map(|(a, b)| {
                let (r, g, b) = avg_rgb(&[a, b]);
                px_uv(k, r, g, b)
            });
        match c {
            ChromaMut::Nv(uv) => {
                for (o, (u, v)) in uv[from..n].as_chunks_mut::<2>().0.iter_mut().zip(src) {
                    *o = [u, v];
                }
            }
            ChromaMut::Planar(pu, pv) => {
                for ((ou, ov), (u, v)) in pu[from / 2..n / 2]
                    .iter_mut()
                    .zip(&mut pv[from / 2..n / 2])
                    .zip(src)
                {
                    *ou = u;
                    *ov = v;
                }
            }
        }
    }

    /// One BGRX row (4n bytes, n even) to YUY2 (2n bytes): chroma the 2x1 average of RGB.
    pub fn yuy2_out_row_scalar(k: &ToYuv, rgb: &[u8], out: &mut [u8], from: usize) {
        let n = rgb.len() / 4;
        let src = rgb[from * 4..n * 4].as_chunks::<8>().0;
        for (o, a) in out[from * 2..n * 2]
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src)
        {
            let (r, g, b) = avg_rgb(&[a]);
            let (u, v) = px_uv(k, r, g, b);
            *o = [px_y(k, a[2], a[1], a[0]), u, px_y(k, a[6], a[5], a[4]), v];
        }
    }

    /// The row kernels: NEON where the target has it (aarch64, every Apple-silicon core), else
    /// the scalar ones. The slices are checked here; the NEON loops read and write only inside
    /// them (whole 16-pixel steps, the rest of the row by the scalar functions).
    pub mod rows {
        use super::*;

        pub fn yuv420(k: &ToRgb, y: &[u8], c: Chroma, out: &mut [u8]) {
            let n = out.len() / 4;
            assert!(out.len() == n * 4 && n.is_multiple_of(2) && y.len() >= n);
            match c {
                Chroma::Nv(uv) => assert!(uv.len() >= n),
                Chroma::Planar(u, v) => assert!(u.len() >= n / 2 && v.len() >= n / 2),
            }
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the lengths checked above.
            let from = unsafe { super::neon::yuv420(k, y, c, out) };
            #[cfg(not(target_arch = "aarch64"))]
            let from = 0;
            yuv420_row_scalar(k, y, c, out, from);
        }

        pub fn yuy2(k: &ToRgb, src: &[u8], out: &mut [u8]) {
            let n = out.len() / 4;
            assert!(out.len() == n * 4 && n.is_multiple_of(2) && src.len() >= n * 2);
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the lengths checked above.
            let from = unsafe { super::neon::yuy2(k, src, out) };
            #[cfg(not(target_arch = "aarch64"))]
            let from = 0;
            yuy2_row_scalar(k, src, out, from);
        }

        pub fn y(k: &ToYuv, rgb: &[u8], y: &mut [u8]) {
            assert!(rgb.len() >= y.len() * 4);
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the lengths checked above.
            let from = unsafe { super::neon::y(k, rgb, y) };
            #[cfg(not(target_arch = "aarch64"))]
            let from = 0;
            y_row_scalar(k, rgb, y, from);
        }

        pub fn uv420(k: &ToYuv, r0: &[u8], r1: &[u8], mut c: ChromaMut) {
            let n = r0.len() / 4;
            assert!(r0.len() == n * 4 && r1.len() >= n * 4 && n.is_multiple_of(2));
            match &c {
                ChromaMut::Nv(uv) => assert!(uv.len() >= n),
                ChromaMut::Planar(u, v) => assert!(u.len() >= n / 2 && v.len() >= n / 2),
            }
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the lengths checked above.
            let from = unsafe { super::neon::uv420(k, r0, r1, &mut c) };
            #[cfg(not(target_arch = "aarch64"))]
            let from = 0;
            uv420_row_scalar(k, r0, r1, &mut c, from);
        }

        pub fn yuy2_out(k: &ToYuv, rgb: &[u8], out: &mut [u8]) {
            let n = rgb.len() / 4;
            assert!(rgb.len() == n * 4 && n.is_multiple_of(2) && out.len() >= n * 2);
            #[cfg(target_arch = "aarch64")]
            // SAFETY: the lengths checked above.
            let from = unsafe { super::neon::yuy2_out(k, rgb, out) };
            #[cfg(not(target_arch = "aarch64"))]
            let from = 0;
            yuy2_out_row_scalar(k, rgb, out, from);
        }
    }

    /// NEON row kernels: 16 pixels a step; each returns the first pixel it did not convert (the
    /// scalar function finishes the row). Arithmetic in i32 lanes exactly as the scalar
    /// functions: `vqrshrun_n_s32::<8>` is (x + 128) >> 8 saturated to u16 and `vqmovn_u16`
    /// saturates to u8, together the scalar `sat`.
    #[cfg(target_arch = "aarch64")]
    mod neon {
        use super::{Chroma, ChromaMut, ToRgb, ToYuv};
        use core::arch::aarch64::*;

        /// 4 lanes of R, G, B from luma (minus offset) `c` and chroma differences `d`, `e`.
        #[inline(always)]
        unsafe fn rgb4(
            k: &ToRgb,
            c: int16x4_t,
            d: int16x4_t,
            e: int16x4_t,
        ) -> (uint16x4_t, uint16x4_t, uint16x4_t) {
            // SAFETY: NEON arithmetic on registers only (NEON is in every aarch64 core).
            unsafe {
                let cy = vmull_n_s16(c, k.y_mul as i16);
                let r = vmlal_n_s16(cy, e, k.rv as i16);
                let g = vmlsl_n_s16(vmlsl_n_s16(cy, d, k.gu as i16), e, k.gv as i16);
                let b = vmlal_n_s16(cy, d, k.bu as i16);
                (
                    vqrshrun_n_s32::<8>(r),
                    vqrshrun_n_s32::<8>(g),
                    vqrshrun_n_s32::<8>(b),
                )
            }
        }

        /// 8 pixels: luma `y`, chroma differences `d` (U-128) and `e` (V-128) per pixel.
        #[inline(always)]
        unsafe fn rgb8(
            k: &ToRgb,
            y: uint8x8_t,
            d: int16x8_t,
            e: int16x8_t,
        ) -> (uint8x8_t, uint8x8_t, uint8x8_t) {
            // SAFETY: NEON arithmetic on registers only (NEON is in every aarch64 core).
            unsafe {
                let c = vsubq_s16(
                    vreinterpretq_s16_u16(vmovl_u8(y)),
                    vdupq_n_s16(k.y_off as i16),
                );
                let (rl, gl, bl) = rgb4(k, vget_low_s16(c), vget_low_s16(d), vget_low_s16(e));
                let (rh, gh, bh) = rgb4(k, vget_high_s16(c), vget_high_s16(d), vget_high_s16(e));
                (
                    vqmovn_u16(vcombine_u16(rl, rh)),
                    vqmovn_u16(vcombine_u16(gl, gh)),
                    vqmovn_u16(vcombine_u16(bl, bh)),
                )
            }
        }

        #[inline(always)]
        unsafe fn centred(c: uint8x8_t) -> int16x8_t {
            // SAFETY: NEON arithmetic on registers only (NEON is in every aarch64 core).
            unsafe { vsubq_s16(vreinterpretq_s16_u16(vmovl_u8(c)), vdupq_n_s16(128)) }
        }

        /// # Safety
        /// The slices hold what `rows::yuv420` checked.
        pub unsafe fn yuv420(k: &ToRgb, y: &[u8], c: Chroma, out: &mut [u8]) -> usize {
            let n = out.len() / 4;
            let mut i = 0;
            // SAFETY: i + 16 <= n: 16 luma bytes, 16 interleaved or 8 + 8 planar chroma bytes
            // and 64 output bytes, all inside the checked slices.
            unsafe {
                while i + 16 <= n {
                    let yv = vld1q_u8(y.as_ptr().add(i));
                    let (u, v) = match c {
                        Chroma::Nv(uv) => {
                            let p = vld2_u8(uv.as_ptr().add(i));
                            (p.0, p.1)
                        }
                        Chroma::Planar(u, v) => (
                            vld1_u8(u.as_ptr().add(i / 2)),
                            vld1_u8(v.as_ptr().add(i / 2)),
                        ),
                    };
                    let (d, e) = (centred(u), centred(v));
                    let (r0, g0, b0) = rgb8(k, vget_low_u8(yv), vzip1q_s16(d, d), vzip1q_s16(e, e));
                    let (r1, g1, b1) =
                        rgb8(k, vget_high_u8(yv), vzip2q_s16(d, d), vzip2q_s16(e, e));
                    vst4q_u8(
                        out.as_mut_ptr().add(i * 4),
                        uint8x16x4_t(
                            vcombine_u8(b0, b1),
                            vcombine_u8(g0, g1),
                            vcombine_u8(r0, r1),
                            vdupq_n_u8(0xff),
                        ),
                    );
                    i += 16;
                }
            }
            i
        }

        /// # Safety
        /// The slices hold what `rows::yuy2` checked.
        pub unsafe fn yuy2(k: &ToRgb, src: &[u8], out: &mut [u8]) -> usize {
            let n = out.len() / 4;
            let mut i = 0;
            // SAFETY: i + 16 <= n: 32 source bytes and 64 output bytes inside the slices.
            unsafe {
                while i + 16 <= n {
                    let p = vld4_u8(src.as_ptr().add(i * 2));
                    let (d, e) = (centred(p.1), centred(p.3));
                    let (re, ge, be) = rgb8(k, p.0, d, e);
                    let (ro, go, bo) = rgb8(k, p.2, d, e);
                    let z =
                        |a: uint8x8_t, b: uint8x8_t| vcombine_u8(vzip1_u8(a, b), vzip2_u8(a, b));
                    vst4q_u8(
                        out.as_mut_ptr().add(i * 4),
                        uint8x16x4_t(z(be, bo), z(ge, go), z(re, ro), vdupq_n_u8(0xff)),
                    );
                    i += 16;
                }
            }
            i
        }

        /// Weighted sum of 4 lanes of R, G, B plus `bias`, as the scalar `sat` before its clamp
        /// to 255.
        #[inline(always)]
        unsafe fn dot4(
            r: int16x4_t,
            g: int16x4_t,
            b: int16x4_t,
            (cr, cg, cb): (i32, i32, i32),
            bias: i32,
        ) -> uint16x4_t {
            // SAFETY: NEON arithmetic on registers only (NEON is in every aarch64 core).
            unsafe {
                let a = vmlal_n_s16(vdupq_n_s32(bias), r, cr as i16);
                let a = vmlal_n_s16(a, g, cg as i16);
                vqrshrun_n_s32::<8>(vmlal_n_s16(a, b, cb as i16))
            }
        }

        /// 8 lanes (each at most 255) of R, G, B to 8 bytes.
        #[inline(always)]
        unsafe fn dot8(
            r: int16x8_t,
            g: int16x8_t,
            b: int16x8_t,
            c: (i32, i32, i32),
            bias: i32,
        ) -> uint8x8_t {
            // SAFETY: NEON arithmetic on registers only (NEON is in every aarch64 core).
            unsafe {
                let lo = dot4(vget_low_s16(r), vget_low_s16(g), vget_low_s16(b), c, bias);
                let hi = dot4(
                    vget_high_s16(r),
                    vget_high_s16(g),
                    vget_high_s16(b),
                    c,
                    bias,
                );
                vqmovn_u16(vcombine_u16(lo, hi))
            }
        }

        #[inline(always)]
        unsafe fn wide(v: uint8x16_t) -> (int16x8_t, int16x8_t) {
            // SAFETY: NEON arithmetic on registers only (NEON is in every aarch64 core).
            unsafe {
                (
                    vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(v))),
                    vreinterpretq_s16_u16(vmovl_high_u8(v)),
                )
            }
        }

        /// Luma of 16 BGRX pixels.
        #[inline(always)]
        unsafe fn y16(k: &ToYuv, p: &uint8x16x4_t) -> uint8x16_t {
            // SAFETY: NEON arithmetic on registers only (NEON is in every aarch64 core).
            unsafe {
                let ((bl, bh), (gl, gh), (rl, rh)) = (wide(p.0), wide(p.1), wide(p.2));
                let c = (k.yr, k.yg, k.yb);
                vcombine_u8(
                    dot8(rl, gl, bl, c, k.y_off << 8),
                    dot8(rh, gh, bh, c, k.y_off << 8),
                )
            }
        }

        /// # Safety
        /// The slices hold what `rows::y` checked.
        pub unsafe fn y(k: &ToYuv, rgb: &[u8], y: &mut [u8]) -> usize {
            let n = y.len();
            let mut i = 0;
            // SAFETY: i + 16 <= n: 64 source and 16 output bytes inside the slices.
            unsafe {
                while i + 16 <= n {
                    let p = vld4q_u8(rgb.as_ptr().add(i * 4));
                    vst1q_u8(y.as_mut_ptr().add(i), y16(k, &p));
                    i += 16;
                }
            }
            i
        }

        /// U and V of 8 averaged pixels (u16 lanes, each at most 255).
        #[inline(always)]
        unsafe fn uv8(
            k: &ToYuv,
            r: uint16x8_t,
            g: uint16x8_t,
            b: uint16x8_t,
        ) -> (uint8x8_t, uint8x8_t) {
            // SAFETY: NEON arithmetic on registers only (NEON is in every aarch64 core).
            unsafe {
                let (r, g, b) = (
                    vreinterpretq_s16_u16(r),
                    vreinterpretq_s16_u16(g),
                    vreinterpretq_s16_u16(b),
                );
                (
                    dot8(r, g, b, (k.ur, k.ug, k.ub), 128 << 8),
                    dot8(r, g, b, (k.vr, k.vg, k.vb), 128 << 8),
                )
            }
        }

        /// # Safety
        /// The slices hold what `rows::uv420` checked.
        pub unsafe fn uv420(k: &ToYuv, r0: &[u8], r1: &[u8], c: &mut ChromaMut) -> usize {
            let n = r0.len() / 4;
            let mut i = 0;
            // SAFETY: i + 16 <= n: 64 bytes of each source row and 16 interleaved or 8 + 8
            // planar chroma bytes inside the checked slices.
            unsafe {
                while i + 16 <= n {
                    let a = vld4q_u8(r0.as_ptr().add(i * 4));
                    let b = vld4q_u8(r1.as_ptr().add(i * 4));
                    let avg = |x: uint8x16_t, y: uint8x16_t| {
                        vrshrq_n_u16::<2>(vaddq_u16(vpaddlq_u8(x), vpaddlq_u8(y)))
                    };
                    let (u, v) = uv8(k, avg(a.2, b.2), avg(a.1, b.1), avg(a.0, b.0));
                    match c {
                        ChromaMut::Nv(uv) => vst2_u8(uv.as_mut_ptr().add(i), uint8x8x2_t(u, v)),
                        ChromaMut::Planar(pu, pv) => {
                            vst1_u8(pu.as_mut_ptr().add(i / 2), u);
                            vst1_u8(pv.as_mut_ptr().add(i / 2), v);
                        }
                    }
                    i += 16;
                }
            }
            i
        }

        /// # Safety
        /// The slices hold what `rows::yuy2_out` checked.
        pub unsafe fn yuy2_out(k: &ToYuv, rgb: &[u8], out: &mut [u8]) -> usize {
            let n = rgb.len() / 4;
            let mut i = 0;
            // SAFETY: i + 16 <= n: 64 source bytes and 32 output bytes inside the slices.
            unsafe {
                while i + 16 <= n {
                    let p = vld4q_u8(rgb.as_ptr().add(i * 4));
                    let y = y16(k, &p);
                    let avg = |x: uint8x16_t| vrshrq_n_u16::<1>(vpaddlq_u8(x));
                    let (u, v) = uv8(k, avg(p.2), avg(p.1), avg(p.0));
                    vst4_u8(
                        out.as_mut_ptr().add(i * 2),
                        uint8x8x4_t(
                            vget_low_u8(vuzp1q_u8(y, y)),
                            u,
                            vget_low_u8(vuzp2q_u8(y, y)),
                            v,
                        ),
                    );
                    i += 16;
                }
            }
            i
        }
    }

    /// Byte offset of row `r` (top-down) of a frame's first plane.
    fn row0(stride: isize, height: usize, r: usize) -> usize {
        let s = stride.unsigned_abs();
        if stride >= 0 {
            r * s
        } else {
            (height - 1 - r) * s
        }
    }

    fn yuv_kind(f: Format) -> bool {
        matches!(f, Format::Nv12 | Format::I420 | Format::Yv12 | Format::Yuy2)
    }

    fn rgb_kind(f: Format) -> bool {
        matches!(f, Format::Rgb32 | Format::Argb32)
    }

    /// Whether a YUV rectangle sits on the layout's chroma grid.
    fn on_grid(f: Format, r: Rect) -> bool {
        let (sx, sy) = f.subsampling();
        r.0.is_multiple_of(sx)
            && r.2.is_multiple_of(sx)
            && r.1.is_multiple_of(sy)
            && r.3.is_multiple_of(sy)
    }

    /// Converts with the row kernels; None when they do not take this conversion (the caller
    /// then uses the generic path, which also gives every refusal).
    pub fn convert(
        src: &Frame,
        dst: &mut FrameMut,
        o: &Options,
    ) -> Option<Result<(), ConvertError>> {
        let sr = o.src_rect.unwrap_or((0, 0, src.width, src.height));
        let dr = o.dst_rect.unwrap_or((0, 0, dst.width, dst.height));
        let yuv_in = yuv_kind(src.format) && rgb_kind(dst.format);
        let rgb_in = rgb_kind(src.format) && yuv_kind(dst.format);
        if !(yuv_in || rgb_in) || (sr.2, sr.3) != (dr.2, dr.3) {
            return None;
        }
        if !super::geometry_ok(src.format, src.width, src.height, src.stride)
            || !super::geometry_ok(dst.format, dst.width, dst.height, dst.stride)
        {
            return None;
        }
        let inside = |r: Rect, w: usize, h: usize| {
            r.2 > 0
                && r.3 > 0
                && r.0.checked_add(r.2).is_some_and(|e| e <= w)
                && r.1.checked_add(r.3).is_some_and(|e| e <= h)
        };
        if !inside(sr, src.width, src.height) || !inside(dr, dst.width, dst.height) {
            return None;
        }
        let (yuv_format, yuv_rect) = if yuv_in {
            (src.format, sr)
        } else {
            (dst.format, dr)
        };
        if !on_grid(yuv_format, yuv_rect) {
            return None;
        }
        let (ss, ds) = (src.stride.unsigned_abs(), dst.stride.unsigned_abs());
        if super::needed(src.format, src.height, ss).is_none_or(|n| src.data.len() < n)
            || super::needed(dst.format, dst.height, ds).is_none_or(|n| dst.data.len() < n)
        {
            return Some(Err(ConvertError::BufferTooSmall));
        }
        let (w, h) = (sr.2, sr.3);
        if yuv_in {
            let k = to_rgb(o.matrix, o.limited);
            let pl = super::planes(src.format, src.height, ss);
            for r in 0..h {
                let (sy, dy) = (sr.1 + r, dr.1 + r);
                let d0 = row0(dst.stride, dst.height, dy) + dr.0 * 4;
                let out = &mut dst.data[d0..d0 + w * 4];
                let y0 = row0(src.stride, src.height, sy);
                if src.format == Format::Yuy2 {
                    let s0 = y0 + sr.0 * 2;
                    rows::yuy2(&k, &src.data[s0..s0 + w * 2], out);
                    continue;
                }
                let y = &src.data[y0 + sr.0..y0 + sr.0 + w];
                let c = if src.format == Format::Nv12 {
                    let c0 = pl[1].0 + (sy / 2) * pl[1].1 + sr.0;
                    Chroma::Nv(&src.data[c0..c0 + w])
                } else {
                    let u0 = pl[1].0 + (sy / 2) * pl[1].1 + sr.0 / 2;
                    let v0 = pl[2].0 + (sy / 2) * pl[2].1 + sr.0 / 2;
                    Chroma::Planar(&src.data[u0..u0 + w / 2], &src.data[v0..v0 + w / 2])
                };
                rows::yuv420(&k, y, c, out);
            }
            return Some(Ok(()));
        }
        let k = to_yuv(o.matrix, o.limited);
        let pl = super::planes(dst.format, dst.height, ds);
        let rgb_row = |r: usize| {
            let s0 = row0(src.stride, src.height, sr.1 + r) + sr.0 * 4;
            &src.data[s0..s0 + w * 4]
        };
        for r in 0..h {
            let dy = dr.1 + r;
            let d0 = row0(dst.stride, dst.height, dy);
            if dst.format == Format::Yuy2 {
                let o0 = d0 + dr.0 * 2;
                rows::yuy2_out(&k, rgb_row(r), &mut dst.data[o0..o0 + w * 2]);
                continue;
            }
            rows::y(&k, rgb_row(r), &mut dst.data[d0 + dr.0..d0 + dr.0 + w]);
            if r % 2 == 0 {
                continue;
            }
            let cy = dy / 2;
            let c = if dst.format == Format::Nv12 {
                let c0 = pl[1].0 + cy * pl[1].1 + dr.0;
                ChromaMut::Nv(&mut dst.data[c0..c0 + w])
            } else {
                let u0 = pl[1].0 + cy * pl[1].1 + dr.0 / 2;
                let v0 = pl[2].0 + cy * pl[2].1 + dr.0 / 2;
                // Cb and Cr are separate planes (planes()), so the two rows are disjoint
                let (lo, hi) = (u0.min(v0), u0.max(v0));
                let (a, b) = dst.data.split_at_mut(hi);
                let (first, second) = (&mut a[lo..lo + w / 2], &mut b[..w / 2]);
                if u0 < v0 {
                    ChromaMut::Planar(first, second)
                } else {
                    ChromaMut::Planar(second, first)
                }
            };
            rows::uv420(&k, rgb_row(r - 1), rgb_row(r), c);
        }
        Some(Ok(()))
    }
}

#[cfg(test)]
mod fast_tests {
    use super::fast::{self, Chroma, ChromaMut, rows};
    use super::*;

    /// A small deterministic generator (xorshift) for the property tests.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
        fn bytes(&mut self, n: usize) -> Vec<u8> {
            (0..n).map(|_| self.next() as u8).collect()
        }
    }

    const SETS: [(Matrix, bool); 4] = [
        (Matrix::Bt601, true),
        (Matrix::Bt601, false),
        (Matrix::Bt709, true),
        (Matrix::Bt709, false),
    ];

    /// Microsoft's documented BT.601 limited-range integer formulas.
    #[test]
    fn bt601_limited_is_microsofts_formula() {
        let k = fast::to_rgb(Matrix::Bt601, true);
        assert_eq!(
            (k.y_off, k.y_mul, k.rv, k.gu, k.gv, k.bu),
            (16, 298, 409, 100, 208, 516)
        );
        let k = fast::to_yuv(Matrix::Bt601, true);
        assert_eq!((k.yr, k.yg, k.yb, k.y_off), (66, 129, 25, 16));
        assert_eq!((k.ur, k.ug, k.ub), (-38, -74, 112));
        assert_eq!((k.vr, k.vg, k.vb), (112, -94, -18));
        for (m, l) in SETS {
            let k = fast::to_yuv(m, l);
            assert_eq!(k.ur + k.ug + k.ub, 0);
            assert_eq!(k.vr + k.vg + k.vb, 0);
            assert_eq!(fast::px_uv(&k, 77, 77, 77), (128, 128), "{m:?} {l}");
        }
    }

    /// The Q8 pixel functions stay within 1 level of the exact (rational) generic ones, for every
    /// triple (every third value of each component in debug builds).
    #[test]
    fn q8_matches_the_generic_arithmetic() {
        let step = if cfg!(debug_assertions) { 3 } else { 1 };
        for (m, l) in SETS {
            let (kr, ky) = (fast::to_rgb(m, l), fast::to_yuv(m, l));
            let mut worst = 0;
            for a in (0..=255u8).step_by(step) {
                for b in (0..=255u8).step_by(step) {
                    for c in (0..=255u8).step_by(step) {
                        let (r, g, bb) = yuv_to_rgb(a, b, c, m, l);
                        let q = fast::px_rgb(&kr, a, b, c);
                        let (y, u, v) = rgb_to_yuv(a, b, c, m, l);
                        let qy = fast::px_y(&ky, a, b, c);
                        let (qu, qv) = fast::px_uv(&ky, a, b, c);
                        for (x, z) in [(r, q[0]), (g, q[1]), (bb, q[2]), (y, qy), (u, qu), (v, qv)]
                        {
                            worst = worst.max((x as i32 - z as i32).abs());
                        }
                    }
                }
            }
            assert!(worst <= 1, "{m:?} limited={l}: {worst}");
        }
    }

    fn scalar_yuv420(k: &fast::ToRgb, y: &[u8], c: Chroma, n: usize) -> Vec<u8> {
        let mut out = vec![0u8; n * 4];
        fast::yuv420_row_scalar(k, y, c, &mut out, 0);
        out
    }

    /// The row kernels (NEON on aarch64) are bit-exact with the scalar functions for every
    /// (Y, U, V) triple, through each chroma layout.
    #[test]
    fn rows_to_rgb_bit_exact_every_triple() {
        let y: Vec<u8> = (0..=255u8).collect();
        for (m, l) in SETS {
            let k = fast::to_rgb(m, l);
            for u in 0..=255u8 {
                for v in (0..=255u8).step_by(if cfg!(debug_assertions) { 5 } else { 1 }) {
                    let uv: Vec<u8> = [u, v].repeat(128);
                    let (pu, pv) = (vec![u; 128], vec![v; 128]);
                    let want = scalar_yuv420(&k, &y, Chroma::Nv(&uv), 256);
                    let mut out = vec![0u8; 1024];
                    rows::yuv420(&k, &y, Chroma::Nv(&uv), &mut out);
                    assert_eq!(out, want, "nv12 {m:?} {l} u={u} v={v}");
                    rows::yuv420(&k, &y, Chroma::Planar(&pu, &pv), &mut out);
                    assert_eq!(out, want, "i420 {m:?} {l} u={u} v={v}");
                    let yuy2: Vec<u8> = y.chunks(2).flat_map(|p| [p[0], u, p[1], v]).collect();
                    rows::yuy2(&k, &yuy2, &mut out);
                    assert_eq!(out, want, "yuy2 {m:?} {l} u={u} v={v}");
                }
            }
        }
    }

    #[test]
    fn rows_to_yuv_bit_exact_every_triple() {
        let b: Vec<u8> = (0..=255u8).collect();
        for (m, l) in SETS {
            let k = fast::to_yuv(m, l);
            for r in 0..=255u8 {
                for g in (0..=255u8).step_by(if cfg!(debug_assertions) { 5 } else { 1 }) {
                    let rgb: Vec<u8> = b.iter().flat_map(|&b| [b, g, r, 0]).collect();
                    let (mut y, mut ys) = (vec![0u8; 256], vec![0u8; 256]);
                    rows::y(&k, &rgb, &mut y);
                    fast::y_row_scalar(&k, &rgb, &mut ys, 0);
                    assert_eq!(y, ys, "y {m:?} {l} r={r} g={g}");
                    let (mut uv, mut uvs) = (vec![0u8; 256], vec![0u8; 256]);
                    rows::uv420(&k, &rgb, &rgb, ChromaMut::Nv(&mut uv));
                    fast::uv420_row_scalar(&k, &rgb, &rgb, &mut ChromaMut::Nv(&mut uvs), 0);
                    assert_eq!(uv, uvs, "uv {m:?} {l} r={r} g={g}");
                    let (mut o, mut os) = (vec![0u8; 512], vec![0u8; 512]);
                    rows::yuy2_out(&k, &rgb, &mut o);
                    fast::yuy2_out_row_scalar(&k, &rgb, &mut os, 0);
                    assert_eq!(o, os, "yuy2 {m:?} {l} r={r} g={g}");
                }
            }
        }
    }

    /// Random rows of every even width up to 130, at unaligned offsets, through every kernel:
    /// the averaging and per-pixel chroma paths the flat-colour rows above do not reach.
    #[test]
    fn rows_bit_exact_random_rows() {
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        for (m, l) in SETS {
            let (kr, ky) = (fast::to_rgb(m, l), fast::to_yuv(m, l));
            for n in (2..=130).step_by(2) {
                for _ in 0..8 {
                    let off = rng.below(7);
                    let buf = rng.bytes(off + n * 4 + 7);
                    let y = &buf[off..off + n];
                    let uv = &buf[off + 1..off + 1 + n];
                    let (pu, pv) = (
                        &buf[off + 2..off + 2 + n / 2],
                        &buf[off + 3..off + 3 + n / 2],
                    );
                    let want = scalar_yuv420(&kr, y, Chroma::Nv(uv), n);
                    let mut out = vec![0u8; n * 4];
                    rows::yuv420(&kr, y, Chroma::Nv(uv), &mut out);
                    assert_eq!(out, want);
                    let want = scalar_yuv420(&kr, y, Chroma::Planar(pu, pv), n);
                    rows::yuv420(&kr, y, Chroma::Planar(pu, pv), &mut out);
                    assert_eq!(out, want);
                    let src = &buf[off..off + n * 2];
                    let mut want = vec![0u8; n * 4];
                    fast::yuy2_row_scalar(&kr, src, &mut want, 0);
                    rows::yuy2(&kr, src, &mut out);
                    assert_eq!(out, want);

                    let r0 = &buf[off..off + n * 4];
                    let r1 = rng.bytes(n * 4);
                    let (mut a, mut b) = (vec![0u8; n], vec![0u8; n]);
                    rows::y(&ky, r0, &mut a);
                    fast::y_row_scalar(&ky, r0, &mut b, 0);
                    assert_eq!(a, b);
                    rows::uv420(&ky, r0, &r1, ChromaMut::Nv(&mut a));
                    fast::uv420_row_scalar(&ky, r0, &r1, &mut ChromaMut::Nv(&mut b), 0);
                    assert_eq!(a, b);
                    let (mut au, mut av, mut bu, mut bv) = (
                        vec![0u8; n / 2],
                        vec![0u8; n / 2],
                        vec![0u8; n / 2],
                        vec![0u8; n / 2],
                    );
                    rows::uv420(&ky, r0, &r1, ChromaMut::Planar(&mut au, &mut av));
                    fast::uv420_row_scalar(
                        &ky,
                        r0,
                        &r1,
                        &mut ChromaMut::Planar(&mut bu, &mut bv),
                        0,
                    );
                    assert_eq!((au, av), (bu, bv));
                    let (mut a, mut b) = (vec![0u8; n * 2], vec![0u8; n * 2]);
                    rows::yuy2_out(&ky, r0, &mut a);
                    fast::yuy2_out_row_scalar(&ky, r0, &mut b, 0);
                    assert_eq!(a, b);
                }
            }
        }
    }

    const YUV: [Format; 4] = [Format::Nv12, Format::I420, Format::Yv12, Format::Yuy2];
    const RGB: [Format; 2] = [Format::Rgb32, Format::Argb32];

    struct Case {
        sf: Format,
        df: Format,
        w: usize,
        h: usize,
        sstride: isize,
        dstride: isize,
        o: Options,
    }

    fn run(c: &Case, data: &[u8], v2: bool, guard: u8) -> (Result<(), ConvertError>, Vec<u8>) {
        let src = Frame {
            data,
            format: c.sf,
            width: c.w,
            height: c.h,
            stride: c.sstride,
        };
        let n = needed(c.df, c.h, c.dstride.unsigned_abs()).unwrap();
        let mut out = vec![guard; n + 64];
        let mut dst = FrameMut {
            data: &mut out[..n],
            format: c.df,
            width: c.w,
            height: c.h,
            stride: c.dstride,
        };
        let r = if v2 {
            convert_v2(&src, &mut dst, &c.o)
        } else {
            convert(&src, &mut dst, &c.o)
        };
        (r, out)
    }

    fn padded(f: Format, w: usize, extra: usize, neg: bool) -> isize {
        let s = (f.min_stride(w) + extra) as isize;
        if neg { -s } else { s }
    }

    /// Whole frames and rectangles, every kernel pair, both stride signs, padded strides: the
    /// direct path lands within 2 levels of the generic one, never writes past the frame (the
    /// guard bytes after it), and leaves the destination outside its rectangle as it was.
    #[test]
    fn convert_v2_matches_generic_frames() {
        let mut rng = Rng(7);
        for _ in 0..400 {
            let (yuv, rgb) = (YUV[rng.below(4)], RGB[rng.below(2)]);
            let (sf, df) = if rng.below(2) == 0 {
                (yuv, rgb)
            } else {
                (rgb, yuv)
            };
            let (w, h) = (2 * (1 + rng.below(40)), 2 * (1 + rng.below(20)));
            let (m, l) = SETS[rng.below(4)];
            let rect = if rng.below(2) == 0 {
                None
            } else {
                let (rw, rh) = (2 * (1 + rng.below(w / 2)), 2 * (1 + rng.below(h / 2)));
                Some((
                    2 * rng.below((w - rw) / 2 + 1),
                    2 * rng.below((h - rh) / 2 + 1),
                    rw,
                    rh,
                ))
            };
            let c = Case {
                sf,
                df,
                w,
                h,
                sstride: padded(sf, w, 2 * rng.below(5), sf.is_rgb() && rng.below(2) == 0),
                dstride: padded(df, w, 2 * rng.below(5), df.is_rgb() && rng.below(2) == 0),
                o: Options {
                    matrix: m,
                    limited: l,
                    src_rect: rect,
                    dst_rect: rect,
                    bilinear: true,
                },
            };
            let data = rng.bytes(needed(sf, h, c.sstride.unsigned_abs()).unwrap());
            let (ra, a) = run(&c, &data, true, 0xa5);
            let (rb, b) = run(&c, &data, false, 0xa5);
            assert_eq!(ra, rb, "{sf:?} -> {df:?} {w}x{h}");
            assert!(ra.is_ok());
            let n = a.len() - 64;
            assert!(a[n..].iter().all(|&x| x == 0xa5), "guard {sf:?} -> {df:?}");
            // RGB -> 4:2:x: the generic path averages chroma after converting, the kernels
            // before: allow 3 there, 2 elsewhere
            let tol = if df.is_rgb() { 2 } else { 3 };
            let worst = a
                .iter()
                .zip(&b)
                .map(|(x, y)| (*x as i32 - *y as i32).abs())
                .max();
            assert!(
                worst.unwrap() <= tol,
                "{sf:?} -> {df:?} {w}x{h} {rect:?}: {worst:?}"
            );
        }
    }

    /// Cases the kernels do not take (scaling, off-grid rectangles, other layouts) give exactly
    /// the generic result.
    #[test]
    fn convert_v2_falls_back_exactly() {
        let mut rng = Rng(11);
        let w = 16;
        let cases = [
            (
                Format::Nv12,
                Format::Rgb32,
                Some((1, 0, 8, 8)),
                Some((0, 0, 8, 8)),
            ),
            (
                Format::Nv12,
                Format::Rgb32,
                Some((0, 0, 8, 8)),
                Some((0, 0, 16, 16)),
            ),
            (
                Format::Rgb32,
                Format::Nv12,
                Some((0, 0, 8, 8)),
                Some((1, 1, 8, 8)),
            ),
            (Format::Uyvy, Format::Rgb32, None, None),
            (Format::Nv12, Format::Rgb24, None, None),
            (Format::Rgb32, Format::Rgb32, None, None),
        ];
        for (sf, df, sr, dr) in cases {
            let c = Case {
                sf,
                df,
                w,
                h: w,
                sstride: sf.min_stride(w) as isize,
                dstride: df.min_stride(w) as isize,
                o: Options {
                    src_rect: sr,
                    dst_rect: dr,
                    bilinear: true,
                    ..Default::default()
                },
            };
            let data = rng.bytes(needed(sf, w, c.sstride as usize).unwrap());
            assert_eq!(
                run(&c, &data, true, 0),
                run(&c, &data, false, 0),
                "{sf:?} {df:?}"
            );
        }
    }

    /// Fuzz of the geometry (debug assertions on): random sizes, strides, rectangles and buffer
    /// lengths, valid or not, never panic, and the direct path accepts exactly what the generic
    /// path accepts.
    #[test]
    fn fuzz_geometry() {
        let mut rng = Rng(0xdead_beef);
        let iters = if cfg!(debug_assertions) { 3000 } else { 30000 };
        for _ in 0..iters {
            let all = [
                YUV[rng.below(4)],
                RGB[rng.below(2)],
                Format::Uyvy,
                Format::Rgb24,
            ];
            let (sf, df) = (all[rng.below(4)], all[rng.below(4)]);
            let (w, h) = (1 + rng.below(70), 1 + rng.below(40));
            let stride = |rng: &mut Rng, f: Format| {
                let s = (f.bpp() * w) as isize + rng.below(9) as isize - 4;
                if rng.below(3) == 0 { -s } else { s }
            };
            let (ss, ds) = (stride(&mut rng, sf), stride(&mut rng, df));
            let rect = |rng: &mut Rng| {
                (rng.below(3) != 0).then(|| {
                    (
                        rng.below(w + 2),
                        rng.below(h + 2),
                        rng.below(w + 2),
                        rng.below(h + 2),
                    )
                })
            };
            let (sr, dr) = (rect(&mut rng), rect(&mut rng));
            let (sr, dr) = if rng.below(2) == 0 {
                (sr, sr)
            } else {
                (sr, dr)
            };
            let slen = needed(sf, h, ss.unsigned_abs()).unwrap_or(0);
            let slen = (slen + rng.below(9)).saturating_sub(4);
            let dlen = needed(df, h, ds.unsigned_abs()).unwrap_or(0);
            let dlen = (dlen + rng.below(9)).saturating_sub(4);
            let data = rng.bytes(slen);
            let o = Options {
                src_rect: sr,
                dst_rect: dr,
                ..Default::default()
            };
            let go = |v2: bool| {
                let mut out = vec![0u8; dlen];
                let src = Frame {
                    data: &data,
                    format: sf,
                    width: w,
                    height: h,
                    stride: ss,
                };
                let mut dst = FrameMut {
                    data: &mut out,
                    format: df,
                    width: w,
                    height: h,
                    stride: ds,
                };
                let r = if v2 {
                    convert_v2(&src, &mut dst, &o)
                } else {
                    convert(&src, &mut dst, &o)
                };
                r.is_ok()
            };
            let bottom_up_yuv = (ss < 0 && !sf.is_rgb()) || (ds < 0 && !df.is_rgb());
            assert_eq!(
                go(true),
                go(false) && !bottom_up_yuv,
                "{sf:?} {df:?} {w}x{h} {ss} {ds} {sr:?} {dr:?}"
            );
        }
    }

    /// Conversion cost per frame, direct kernels vs the generic path (not a gate: run with
    /// cargo test --release -p vmmate-media --lib color::fast_tests::bench -- --ignored --nocapture).
    #[test]
    #[ignore]
    fn bench() {
        for (w, h) in [(1920usize, 1080usize), (3840, 2160)] {
            for (sf, df) in [
                (Format::Nv12, Format::Rgb32),
                (Format::I420, Format::Rgb32),
                (Format::Yuy2, Format::Rgb32),
                (Format::Rgb32, Format::Nv12),
            ] {
                let mut rng = Rng(3);
                let data = rng.bytes(sf.frame_size(w, h));
                let mut out = vec![0u8; df.frame_size(w, h)];
                let src = Frame {
                    data: &data,
                    format: sf,
                    width: w,
                    height: h,
                    stride: sf.min_stride(w) as isize,
                };
                let mut time = |v2: bool, frames: u32| {
                    let t = std::time::Instant::now();
                    for _ in 0..frames {
                        let mut dst = FrameMut {
                            data: &mut out,
                            format: df,
                            width: w,
                            height: h,
                            stride: df.min_stride(w) as isize,
                        };
                        let o = Options::default();
                        let r = if v2 {
                            convert_v2(&src, &mut dst, &o)
                        } else {
                            convert(&src, &mut dst, &o)
                        };
                        r.unwrap();
                    }
                    t.elapsed().as_secs_f64() * 1e3 / frames as f64
                };
                let (generic, direct) = (time(false, 5), time(true, 50));
                println!(
                    "colorbench {w}x{h} {sf:?}->{df:?} generic_ms={generic:.2} direct_ms={direct:.3} speedup={:.1}x arch={}",
                    generic / direct,
                    std::env::consts::ARCH
                );
            }
        }
    }
}
