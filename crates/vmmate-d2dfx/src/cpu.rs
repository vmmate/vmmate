//! A CPU reference of the built-in operations, pixel for pixel what the D3D11 passes compute
//! (same kernels, same sampling points), in f32 premultiplied RGBA. Unit tests check the
//! semantics here; the GPU fixture compares its readback against this.

use crate::graph::{
    Node, NodeId, Op, PixelOp, Plan, Unsupported, blur_radius, blur_weights, composite_factors,
};
use crate::rect::{Rect, invert_3x2};

pub type Px = [f32; 4];
const CLEAR: Px = [0.0; 4];

/// Pixels of `rect` (row-major); outside reads as transparent.
#[derive(Clone, Debug, PartialEq)]
pub struct Image {
    pub rect: Rect,
    pub px: Vec<Px>,
}

impl Image {
    pub fn new(rect: Rect) -> Image {
        Image {
            rect,
            px: vec![CLEAR; (rect.width() * rect.height()) as usize],
        }
    }

    pub fn from_fn(rect: Rect, f: impl Fn(i64, i64) -> Px) -> Image {
        let mut im = Image::new(rect);
        for y in rect.t..rect.b {
            for x in rect.l..rect.r {
                let i = im.idx(x, y);
                im.px[i] = f(x, y);
            }
        }
        im
    }

    fn idx(&self, x: i64, y: i64) -> usize {
        ((y - self.rect.t) * self.rect.width() + (x - self.rect.l)) as usize
    }

    pub fn get(&self, x: i64, y: i64) -> Px {
        if self.rect.contains(x, y) {
            self.px[self.idx(x, y)]
        } else {
            CLEAR
        }
    }

    fn get_clamped(&self, x: i64, y: i64, clamp: Option<Rect>) -> Px {
        match clamp {
            Some(c) if !c.is_empty() => self.get(x.clamp(c.l, c.r - 1), y.clamp(c.t, c.b - 1)),
            _ => self.get(x, y),
        }
    }

    /// Bilinear sample at scene point (px, py) (pixel centres at +0.5).
    pub fn bilinear(&self, px: f32, py: f32) -> Px {
        let (fx, fy) = (px - 0.5, py - 0.5);
        let (x0, y0) = (fx.floor(), fy.floor());
        let (tx, ty) = (fx - x0, fy - y0);
        let (x0, y0) = (x0 as i64, y0 as i64);
        let mut o = CLEAR;
        for (dx, dy, w) in [
            (0, 0, (1.0 - tx) * (1.0 - ty)),
            (1, 0, tx * (1.0 - ty)),
            (0, 1, (1.0 - tx) * ty),
            (1, 1, tx * ty),
        ] {
            let p = self.get(x0 + dx, y0 + dy);
            for c in 0..4 {
                o[c] += p[c] * w;
            }
        }
        o
    }
}

/// sRGB transfer (IEC 61966-2-1) of one straight channel, both ways.
pub fn srgb_to_linear(v: f32) -> f32 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

pub fn linear_to_srgb(v: f32) -> f32 {
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// One [`PixelOp`] (the Matrix pass with an identity matrix and the op's flags).
pub fn pixel(p: Px, op: PixelOp) -> Px {
    let (unpremul, premul, transfer) = op.flags();
    let mut s = p;
    if unpremul && p[3] > 0.0 {
        for c in s.iter_mut().take(3) {
            *c /= p[3];
        }
    }
    let f: fn(f32) -> f32 = match transfer {
        1 => srgb_to_linear,
        2 => linear_to_srgb,
        _ => |v| v,
    };
    for c in s.iter_mut().take(3) {
        // the shader's transfer works on non-negative values (sign kept)
        *c = c.signum() * f(c.abs());
    }
    if premul {
        s[3] = s[3].clamp(0.0, 1.0);
        for c in 0..3 {
            s[c] *= s[3];
        }
    }
    s
}

pub fn color_matrix(p: Px, m: &[f32; 20], premultiplied: bool, clamp: bool) -> Px {
    let mut s = p;
    if premultiplied && s[3] > 0.0 {
        for c in s.iter_mut().take(3) {
            *c /= p[3];
        }
    }
    let mut o = [0f32; 4];
    for (c, v) in o.iter_mut().enumerate() {
        *v = s[0] * m[c] + s[1] * m[4 + c] + s[2] * m[8 + c] + s[3] * m[12 + c] + m[16 + c];
    }
    if clamp {
        for v in o.iter_mut() {
            *v = v.clamp(0.0, 1.0);
        }
    }
    if premultiplied {
        o[3] = o[3].clamp(0.0, 1.0);
        for c in 0..3 {
            o[c] *= o[3];
        }
    }
    o
}

pub fn composite(src: Px, dst: Px, f: &[f32; 4], plus: bool) -> Px {
    let fa = f[0] + f[1] * dst[3];
    let fb = f[2] + f[3] * src[3];
    let mut o = [0f32; 4];
    for c in 0..4 {
        o[c] = src[c] * fa + dst[c] * fb;
        if plus {
            o[c] = o[c].min(1.0);
        }
    }
    o
}

/// One separable blur pass over `out` from `inp` along x (`horizontal`) or y.
pub fn blur_pass(
    inp: &Image,
    out: Rect,
    weights: &[f32],
    horizontal: bool,
    clamp: Option<Rect>,
) -> Image {
    let r = (weights.len() / 2) as i64;
    Image::from_fn(out, |x, y| {
        let mut o = CLEAR;
        for (k, w) in weights.iter().enumerate() {
            let d = k as i64 - r;
            let p = if horizontal {
                inp.get_clamped(x + d, y, clamp)
            } else {
                inp.get_clamped(x, y + d, clamp)
            };
            for c in 0..4 {
                o[c] += p[c] * w;
            }
        }
        o
    })
}

/// The region of the horizontal pass of a blur producing `out` (input bounds `ib`).
pub fn blur_mid_rect(out: Rect, sigma: f32, hard: bool, ib: Rect) -> Rect {
    let r = blur_radius(sigma);
    let mid = Rect::new(out.l, out.t - r, out.r, out.b + r);
    if hard {
        mid.intersect(&Rect::new(out.l, ib.t, out.r, ib.b))
    } else {
        mid
    }
}

/// Evaluate the planned graph; `leaf(i)` gives bitmap node i's pixels.
pub fn eval(
    nodes: &[Node],
    plan: &Plan,
    leaf: &dyn Fn(NodeId) -> Option<Image>,
) -> Result<Image, Unsupported> {
    let mut done: Vec<Option<Image>> = vec![None; nodes.len()];
    for i in 0..nodes.len() {
        let Some(out) = plan.need[i] else { continue };
        let inp = |k: usize| -> Image {
            nodes[i]
                .inputs
                .get(k)
                .copied()
                .flatten()
                .and_then(|j| done[j].clone())
                .unwrap_or(Image::new(Rect::EMPTY))
        };
        let img = match &nodes[i].op {
            Op::Bitmap { .. } | Op::Source { .. } => {
                let b = leaf(i).ok_or(Unsupported::Graph("bitmap without pixels"))?;
                Image::from_fn(out, |x, y| b.get(x, y))
            }
            Op::Pixel { op } => {
                let a = inp(0);
                Image::from_fn(out, |x, y| pixel(a.get(x, y), *op))
            }
            Op::Flood { color } => Image::from_fn(out, |_, _| *color),
            Op::Crop { rect } => {
                let a = inp(0);
                Image::from_fn(out, |x, y| {
                    let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
                    if cx >= rect[0] && cx < rect[2] && cy >= rect[1] && cy < rect[3] {
                        a.get(x, y)
                    } else {
                        CLEAR
                    }
                })
            }
            Op::ColorMatrix {
                m,
                premultiplied,
                clamp,
            } => {
                let a = inp(0);
                Image::from_fn(out, |x, y| {
                    color_matrix(a.get(x, y), m, *premultiplied, *clamp)
                })
            }
            Op::Composite { mode } => {
                let f =
                    composite_factors(*mode).ok_or(Unsupported::Effect("composite mode".into()))?;
                let n = nodes[i].inputs.len();
                let ins: Vec<Image> = (0..n).map(inp).collect();
                Image::from_fn(out, |x, y| {
                    let mut acc = ins.first().map_or(CLEAR, |im| im.get(x, y));
                    for im in ins.iter().skip(1) {
                        acc = composite(im.get(x, y), acc, &f, *mode == 9);
                    }
                    acc
                })
            }
            Op::GaussianBlur { sigma, hard } => {
                let a = inp(0);
                let ib = nodes[i].inputs[0].map_or(Rect::EMPTY, |j| plan.bounds[j]);
                let w = blur_weights(*sigma);
                let mid = blur_mid_rect(out, *sigma, *hard, ib);
                let h = blur_pass(&a, mid, &w, true, hard.then_some(ib));
                blur_pass(&h, out, &w, false, hard.then_some(mid))
            }
            Op::Affine { m, nearest } => {
                let a = inp(0);
                let inv = invert_3x2(m).ok_or(Unsupported::Effect("singular affine".into()))?;
                Image::from_fn(out, |x, y| {
                    let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                    let qx = px * inv[0] + py * inv[2] + inv[4];
                    let qy = px * inv[1] + py * inv[3] + inv[5];
                    if *nearest {
                        a.get(qx.floor() as i64, qy.floor() as i64)
                    } else {
                        a.bilinear(qx, qy)
                    }
                })
            }
            Op::Offset { dx, dy } => {
                let a = inp(0);
                Image::from_fn(out, |x, y| a.get(x - dx, y - dy))
            }
            Op::BoundsAdjust { rect } => {
                let a = inp(0);
                Image::from_fn(out, |x, y| {
                    if rect.contains(x, y) {
                        a.get(x, y)
                    } else {
                        CLEAR
                    }
                })
            }
            Op::Draw { .. } => return Err(Unsupported::Graph("app shaders run on the GPU only")),
        };
        done[i] = Some(img);
    }
    done[plan.output]
        .take()
        .ok_or(Unsupported::Graph("nothing to draw"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{NoDraw, plan};

    fn node(op: Op, inputs: &[usize]) -> Node {
        Node {
            op,
            inputs: inputs.iter().map(|&i| Some(i)).collect(),
        }
    }

    fn square() -> Image {
        // 8x8 bitmap: opaque white 4x4 square at (2,2)
        Image::from_fn(Rect::new(0, 0, 8, 8), |x, y| {
            if (2..6).contains(&x) && (2..6).contains(&y) {
                [1.0; 4]
            } else {
                CLEAR
            }
        })
    }

    #[test]
    fn blur_preserves_mass_and_is_symmetric() {
        let g = vec![
            node(Op::Bitmap { w: 8, h: 8 }, &[]),
            node(
                Op::GaussianBlur {
                    sigma: 1.0,
                    hard: false,
                },
                &[0],
            ),
        ];
        let p = plan(&g, 1, Rect::INFINITE, &NoDraw).unwrap();
        let out = eval(&g, &p, &|_| Some(square())).unwrap();
        assert_eq!(out.rect, Rect::new(-3, -3, 11, 11));
        let mass: f32 = out.px.iter().map(|p| p[3]).sum();
        assert!((mass - 16.0).abs() < 1e-3, "{mass}");
        assert!((out.get(1, 4)[3] - out.get(6, 4)[3]).abs() < 1e-6);
        assert!(out.get(3, 3)[3] < 1.0 && out.get(3, 3)[3] > 0.5);
    }

    #[test]
    fn hard_blur_keeps_bounds_and_opaque_flood_stays_opaque() {
        let g = vec![
            node(
                Op::Flood {
                    color: [0.0, 1.0, 0.0, 1.0],
                },
                &[],
            ),
            node(
                Op::Crop {
                    rect: [0.0, 0.0, 6.0, 6.0],
                },
                &[0],
            ),
            node(
                Op::GaussianBlur {
                    sigma: 1.5,
                    hard: true,
                },
                &[1],
            ),
        ];
        let p = plan(&g, 2, Rect::INFINITE, &NoDraw).unwrap();
        let out = eval(&g, &p, &|_| None).unwrap();
        assert_eq!(out.rect, Rect::new(0, 0, 6, 6));
        assert!(
            out.px
                .iter()
                .all(|q| (q[1] - 1.0).abs() < 1e-5 && (q[3] - 1.0).abs() < 1e-5)
        );
    }

    #[test]
    fn color_matrix_swaps_channels_in_premultiplied_space() {
        // r <- b, b <- r on a half-transparent red pixel
        let mut m = [0f32; 20];
        m[2] = 1.0; // r -> b
        m[4 + 1] = 1.0; // g -> g
        m[8] = 1.0; // b -> r
        m[12 + 3] = 1.0; // a -> a
        let o = color_matrix([0.5, 0.0, 0.0, 0.5], &m, true, false);
        assert_eq!(o, [0.0, 0.0, 0.5, 0.5]);
        // an alpha offset in premultiplied mode makes transparent pixels opaque black + offset
        let mut k = [0f32; 20];
        k[16 + 3] = 1.0;
        k[16] = 0.25;
        assert_eq!(color_matrix(CLEAR, &k, true, false), [0.25, 0.0, 0.0, 1.0]);
    }

    #[test]
    fn composite_modes() {
        let src = [0.5, 0.0, 0.0, 0.5];
        let dst = [0.0, 0.0, 1.0, 1.0];
        let over = composite(src, dst, &composite_factors(0).unwrap(), false);
        assert_eq!(over, [0.5, 0.0, 0.5, 1.0]);
        let s_in = composite(
            src,
            [0.0, 0.0, 0.0, 0.0],
            &composite_factors(2).unwrap(),
            false,
        );
        assert_eq!(s_in, CLEAR);
        let plus = composite(dst, dst, &composite_factors(9).unwrap(), true);
        assert_eq!(plus, [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn chain_over_flood_with_offset_and_affine() {
        // flood blue under (square offset by 1,0) under (square translated by affine 0,1)
        let g = vec![
            node(
                Op::Flood {
                    color: [0.0, 0.0, 1.0, 1.0],
                },
                &[],
            ),
            node(Op::Bitmap { w: 8, h: 8 }, &[]),
            node(Op::Offset { dx: 1, dy: 0 }, &[1]),
            node(
                Op::Affine {
                    m: [1.0, 0.0, 0.0, 1.0, 0.0, 1.0],
                    nearest: false,
                },
                &[1],
            ),
            node(Op::Composite { mode: 0 }, &[0, 2, 3]),
        ];
        let p = plan(&g, 4, Rect::new(0, 0, 8, 8), &NoDraw).unwrap();
        let out = eval(&g, &p, &|_| Some(square())).unwrap();
        assert_eq!(out.get(0, 0), [0.0, 0.0, 1.0, 1.0]);
        assert_eq!(out.get(6, 2), [1.0; 4]); // offset square covers x 3..7
        assert_eq!(out.get(2, 6), [1.0; 4]); // translated square covers y 3..7
        assert_eq!(out.get(2, 2), [0.0, 0.0, 1.0, 1.0]);
    }

    #[test]
    fn pixel_ops_premultiply_and_transfer() {
        let straight = [1.0, 0.5, 0.0, 0.5];
        assert_eq!(pixel(straight, PixelOp::Premultiply), [0.5, 0.25, 0.0, 0.5]);
        assert_eq!(
            pixel([0.5, 0.25, 0.0, 0.5], PixelOp::Unpremultiply),
            straight
        );
        // sRGB 0.5 is linear ~0.214; round trip, alpha kept, premultiplied in and out
        let l = pixel([0.25, 0.25, 0.25, 0.5], PixelOp::SrgbToLinear);
        assert!((l[0] - 0.214 * 0.5).abs() < 1e-3, "{l:?}");
        assert_eq!(l[3], 0.5);
        let back = pixel(l, PixelOp::LinearToSrgb);
        assert!((back[0] - 0.25).abs() < 1e-5, "{back:?}");
        // transparent stays transparent
        assert_eq!(pixel(CLEAR, PixelOp::SrgbToLinear), CLEAR);
    }
}
