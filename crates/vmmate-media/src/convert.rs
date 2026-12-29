//! Writes a decoded 4:2:0 picture (NV12 planes: Y + interleaved CbCr) into the frame layouts
//! Media Foundation's H.264 decoder offers: NV12, I420/IYUV, YV12 and YUY2.
//!
//! An output frame is `rows` lines of `pitch` bytes for its first plane (Media Foundation's
//! contiguous layout): NV12 = Y then CbCr (rows/2 lines of `pitch`); I420/IYUV = Y, Cb, Cr
//! (rows/2 lines of pitch/2 each); YV12 = Y, Cr, Cb; YUY2 = one plane of Y0 Cb Y1 Cr.

/// Output layouts, in the decoder's output type order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Layout {
    Nv12 = 0,
    Yv12 = 1,
    Iyuv = 2, // I420 and IYUV are the same bytes
    Yuy2 = 3,
}

impl Layout {
    pub fn from_u32(v: u32) -> Option<Layout> {
        Some(match v {
            0 => Layout::Nv12,
            1 => Layout::Yv12,
            2 => Layout::Iyuv,
            3 => Layout::Yuy2,
            _ => return None,
        })
    }

    /// The default (minimum) pitch for `width` pixels.
    pub fn min_pitch(self, width: usize) -> usize {
        if self == Layout::Yuy2 {
            width * 2
        } else {
            width
        }
    }

    /// Bytes of a frame of `rows` lines at `pitch`.
    pub fn frame_bytes(self, pitch: usize, rows: usize) -> usize {
        match self {
            Layout::Yuy2 => pitch * rows,
            _ => pitch * rows + pitch * rows.div_ceil(2),
        }
    }
}

/// A visible 4:2:0 picture: `width` x `height` (both even), Y rows of `y_stride` bytes, CbCr
/// rows of `uv_stride` bytes (`width` bytes used: Cb Cr pairs).
pub struct Planes<'a> {
    pub y: &'a [u8],
    pub y_stride: usize,
    pub uv: &'a [u8],
    pub uv_stride: usize,
    pub width: usize,
    pub height: usize,
}

/// Where the picture goes: `dst` holds a frame of `rows` lines at `pitch`; the picture's top-left
/// lands at (`x`, `y`) (the minimum display aperture's offset, even).
pub struct Target<'a> {
    pub dst: &'a mut [u8],
    pub layout: Layout,
    pub pitch: usize,
    pub rows: usize,
    pub x: usize,
    pub y: usize,
}

pub fn write(src: &Planes, t: Target) -> Result<(), &'static str> {
    let (w, h) = (src.width, src.height);
    let odd = |v: usize| !v.is_multiple_of(2);
    if w == 0 || h == 0 || odd(w) || odd(h) || odd(t.x) || odd(t.y) {
        return Err("odd picture geometry");
    }
    if t.y + h > t.rows || t.layout.min_pitch(t.x + w) > t.pitch || odd(t.rows) {
        return Err("picture larger than the frame");
    }
    if t.dst.len() < t.layout.frame_bytes(t.pitch, t.rows) {
        return Err("buffer smaller than the frame");
    }
    if src.y.len() < src.y_stride * (h - 1) + w || src.uv.len() < src.uv_stride * (h / 2 - 1) + w {
        return Err("source planes too small");
    }
    let (p, rows) = (t.pitch, t.rows);
    match t.layout {
        Layout::Nv12 => {
            let (yp, uvp) = t.dst.split_at_mut(p * rows);
            for r in 0..h {
                let d = (t.y + r) * p + t.x;
                yp[d..d + w].copy_from_slice(&src.y[r * src.y_stride..r * src.y_stride + w]);
            }
            for r in 0..h / 2 {
                let d = (t.y / 2 + r) * p + t.x;
                uvp[d..d + w].copy_from_slice(&src.uv[r * src.uv_stride..r * src.uv_stride + w]);
            }
        }
        Layout::Iyuv | Layout::Yv12 => {
            let cp = p / 2;
            let (yp, rest) = t.dst.split_at_mut(p * rows);
            let (first, second) = rest.split_at_mut(cp * (rows / 2));
            let (u, v) = if t.layout == Layout::Iyuv {
                (first, second)
            } else {
                (second, first)
            };
            for r in 0..h {
                let d = (t.y + r) * p + t.x;
                yp[d..d + w].copy_from_slice(&src.y[r * src.y_stride..r * src.y_stride + w]);
            }
            for r in 0..h / 2 {
                let s = &src.uv[r * src.uv_stride..r * src.uv_stride + w];
                let d = (t.y / 2 + r) * cp + t.x / 2;
                for (i, pair) in s.as_chunks::<2>().0.iter().enumerate() {
                    u[d + i] = pair[0];
                    v[d + i] = pair[1];
                }
            }
        }
        Layout::Yuy2 => {
            // 4:2:0 -> 4:2:2: each chroma row serves the two luma rows it covers.
            for r in 0..h {
                let ys = &src.y[r * src.y_stride..r * src.y_stride + w];
                let cs = &src.uv[(r / 2) * src.uv_stride..(r / 2) * src.uv_stride + w];
                let d = (t.y + r) * p + t.x * 2;
                let row = &mut t.dst[d..d + w * 2];
                for (i, out) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                    out[0] = ys[2 * i];
                    out[1] = cs[2 * i];
                    out[2] = ys[2 * i + 1];
                    out[3] = cs[2 * i + 1];
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture() -> (Vec<u8>, Vec<u8>) {
        // 4x2: Y 0..8, CbCr (10, 20) (11, 21)
        ((0..8).collect(), vec![10, 20, 11, 21])
    }

    fn planes<'a>(y: &'a [u8], uv: &'a [u8]) -> Planes<'a> {
        Planes {
            y,
            y_stride: 4,
            uv,
            uv_stride: 4,
            width: 4,
            height: 2,
        }
    }

    #[test]
    fn nv12_with_pitch_and_offset() {
        let (y, uv) = picture();
        let mut dst = vec![0xffu8; Layout::Nv12.frame_bytes(8, 4)];
        write(
            &planes(&y, &uv),
            Target {
                dst: &mut dst,
                layout: Layout::Nv12,
                pitch: 8,
                rows: 4,
                x: 2,
                y: 2,
            },
        )
        .unwrap();
        assert_eq!(&dst[2 * 8 + 2..2 * 8 + 6], &[0, 1, 2, 3]);
        assert_eq!(&dst[3 * 8 + 2..3 * 8 + 6], &[4, 5, 6, 7]);
        assert_eq!(&dst[32 + 8 + 2..32 + 8 + 6], &[10, 20, 11, 21]);
    }

    #[test]
    fn planar_orders() {
        let (y, uv) = picture();
        let mut i420 = vec![0u8; Layout::Iyuv.frame_bytes(4, 2)];
        write(
            &planes(&y, &uv),
            Target {
                dst: &mut i420,
                layout: Layout::Iyuv,
                pitch: 4,
                rows: 2,
                x: 0,
                y: 0,
            },
        )
        .unwrap();
        assert_eq!(&i420[8..], &[10, 11, 20, 21]);
        let mut yv12 = vec![0u8; Layout::Yv12.frame_bytes(4, 2)];
        write(
            &planes(&y, &uv),
            Target {
                dst: &mut yv12,
                layout: Layout::Yv12,
                pitch: 4,
                rows: 2,
                x: 0,
                y: 0,
            },
        )
        .unwrap();
        assert_eq!(&yv12[8..], &[20, 21, 10, 11]);
    }

    #[test]
    fn yuy2_packs_and_repeats_chroma() {
        let (y, uv) = picture();
        let mut d = vec![0u8; Layout::Yuy2.frame_bytes(8, 2)];
        write(
            &planes(&y, &uv),
            Target {
                dst: &mut d,
                layout: Layout::Yuy2,
                pitch: 8,
                rows: 2,
                x: 0,
                y: 0,
            },
        )
        .unwrap();
        assert_eq!(
            d,
            vec![0, 10, 1, 20, 2, 11, 3, 21, 4, 10, 5, 20, 6, 11, 7, 21]
        );
    }

    #[test]
    fn refuses_small_buffers() {
        let (y, uv) = picture();
        let mut d = vec![0u8; 5];
        assert!(
            write(
                &planes(&y, &uv),
                Target {
                    dst: &mut d,
                    layout: Layout::Nv12,
                    pitch: 4,
                    rows: 2,
                    x: 0,
                    y: 0
                }
            )
            .is_err()
        );
        let mut d = vec![0u8; 100];
        assert!(
            write(
                &planes(&y, &uv),
                Target {
                    dst: &mut d,
                    layout: Layout::Nv12,
                    pitch: 3,
                    rows: 2,
                    x: 0,
                    y: 0
                }
            )
            .is_err()
        );
        assert!(
            write(
                &planes(&y, &uv),
                Target {
                    dst: &mut d,
                    layout: Layout::Nv12,
                    pitch: 4,
                    rows: 2,
                    x: 0,
                    y: 2
                }
            )
            .is_err()
        );
    }
}
