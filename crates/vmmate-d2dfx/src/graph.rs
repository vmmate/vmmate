//! The effect graph as the renderer sees it, and its planning: the forward pass computes
//! each node's output bounds (D2D's MapInputRectsToOutputRect), the backward pass the
//! region each node must produce (MapOutputRectToInputRects), both as Direct2D defines them
//! for the built-in effects and the transform nodes; app draw transforms answer through a
//! [`Mapper`] (on Windows their ID2D1DrawTransform).
//!
//! Coordinates: every node's output lives in one image space; a node's output pixel (x, y)
//! is the scene point (x + 0.5, y + 0.5) and reads its inputs at the same scene point (the
//! D2D effect-shader contract), so a texture covering rect R holds the pixels of R.

use crate::rect::{Rect, invert_3x2};

pub type NodeId = usize;

/// Why a graph cannot be drawn here (the caller falls back to Wine's d2d1).
#[derive(Clone, Debug, PartialEq)]
pub enum Unsupported {
    Graph(&'static str),
    Effect(String),
    Mapper(i32),
    TooLarge(Rect),
    Backend(String),
}

/// Composite modes (D2D1_COMPOSITE_MODE) as Porter-Duff factors:
/// result = src * (a0 + a1 * dst.a) + dst * (b0 + b1 * src.a), PLUS saturates.
pub fn composite_factors(mode: u32) -> Option<[f32; 4]> {
    Some(match mode {
        0 => [1.0, 0.0, 1.0, -1.0],  // SOURCE_OVER
        1 => [1.0, -1.0, 1.0, 0.0],  // DESTINATION_OVER
        2 => [0.0, 1.0, 0.0, 0.0],   // SOURCE_IN
        3 => [0.0, 0.0, 0.0, 1.0],   // DESTINATION_IN
        4 => [1.0, -1.0, 0.0, 0.0],  // SOURCE_OUT
        5 => [0.0, 0.0, 1.0, -1.0],  // DESTINATION_OUT
        6 => [0.0, 1.0, 1.0, -1.0],  // SOURCE_ATOP
        7 => [1.0, -1.0, 0.0, 1.0],  // DESTINATION_ATOP
        8 => [1.0, -1.0, 1.0, -1.0], // XOR
        9 => [1.0, 0.0, 1.0, 0.0],   // PLUS
        10 => [1.0, 0.0, 0.0, 0.0],  // SOURCE_COPY
        _ => return None,            // BOUNDED_SOURCE_COPY, MASK_INVERT: not yet
    })
}

/// Largest Gaussian radius drawn in one pass pair (taps = 2r + 1 weights in the constant
/// buffer); larger sigmas need the downscaled path D2D uses (not yet: fallback).
pub const MAX_BLUR_RADIUS: i64 = 127;

/// One node's operation. Built-in effects carry their decoded properties.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    /// A bitmap leaf of `w` x `h` pixels at the origin (the backend owns its texture).
    Bitmap { w: u32, h: u32 },
    /// A leaf drawn on request for the region the graph needs (a command list): `bounds`
    /// may be infinite.
    Source { bounds: Rect },
    /// A per-pixel alpha/transfer step (Premultiply, UnPremultiply, ColorManagement).
    Pixel { op: PixelOp },
    /// CLSID_D2D1Flood: infinite constant premultiplied colour.
    Flood { color: [f32; 4] },
    /// CLSID_D2D1Crop: the input inside `rect` (l, t, r, b; pixel centres decide).
    Crop { rect: [f32; 4] },
    /// CLSID_D2D1ColorMatrix: row vector [r g b a 1] times the 5x4 matrix.
    ColorMatrix {
        m: [f32; 20],
        premultiplied: bool,
        clamp: bool,
    },
    /// CLSID_D2D1Composite: inputs folded bottom (input 0) to top with one mode.
    Composite { mode: u32 },
    /// CLSID_D2D1GaussianBlur (separable; `hard` = D2D1_BORDER_MODE_HARD).
    GaussianBlur { sigma: f32, hard: bool },
    /// CLSID_D2D12DAffineTransform (bilinear unless `nearest`).
    Affine { m: [f32; 6], nearest: bool },
    /// ID2D1OffsetTransform.
    Offset { dx: i64, dy: i64 },
    /// ID2D1BoundsAdjustmentTransform: the input, bounds declared as `rect`.
    BoundsAdjust { rect: Rect },
    /// An app ID2D1DrawTransform with its pixel shader (`draw` indexes the caller's table).
    Draw { draw: usize },
}

/// Per-pixel steps on premultiplied colour (see [`Op::Pixel`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelOp {
    /// CLSID_D2D1Premultiply: rgb * a (the input holds straight colour).
    Premultiply,
    /// CLSID_D2D1UnPremultiply: rgb / a.
    Unpremultiply,
    /// ColorManagement sRGB -> scRGB (linear), on straight colour.
    SrgbToLinear,
    /// ColorManagement scRGB (linear) -> sRGB.
    LinearToSrgb,
}

impl PixelOp {
    /// The Matrix pass flags (unpremultiply input, premultiply output, transfer 0/1/2).
    pub fn flags(self) -> (bool, bool, u32) {
        match self {
            PixelOp::Premultiply => (false, true, 0),
            PixelOp::Unpremultiply => (true, false, 0),
            PixelOp::SrgbToLinear => (true, true, 1),
            PixelOp::LinearToSrgb => (true, true, 2),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub op: Op,
    /// Earlier nodes; `None` is an unset input (transparent, empty bounds).
    pub inputs: Vec<Option<NodeId>>,
}

/// Rect mapping of app draw transforms (ID2D1Transform's two Map* methods).
pub trait Mapper {
    fn inputs_to_output(&self, draw: usize, inputs: &[Rect]) -> Result<Rect, Unsupported>;
    fn output_to_inputs(
        &self,
        draw: usize,
        output: Rect,
        input_count: usize,
    ) -> Result<Vec<Rect>, Unsupported>;
}

/// A mapper for graphs without draw nodes.
pub struct NoDraw;
impl Mapper for NoDraw {
    fn inputs_to_output(&self, _: usize, _: &[Rect]) -> Result<Rect, Unsupported> {
        Err(Unsupported::Graph("draw node without a mapper"))
    }
    fn output_to_inputs(&self, _: usize, _: Rect, _: usize) -> Result<Vec<Rect>, Unsupported> {
        Err(Unsupported::Graph("draw node without a mapper"))
    }
}

pub fn blur_radius(sigma: f32) -> i64 {
    if sigma.is_nan() || sigma <= 0.0 {
        0
    } else {
        (3.0 * sigma as f64).ceil() as i64
    }
}

/// Normalised Gaussian weights for offsets -r..=r.
pub fn blur_weights(sigma: f32) -> Vec<f32> {
    let r = blur_radius(sigma);
    if r == 0 {
        return vec![1.0];
    }
    let s2 = 2.0 * (sigma as f64) * (sigma as f64);
    let w: Vec<f64> = (-r..=r).map(|k| (-((k * k) as f64) / s2).exp()).collect();
    let sum: f64 = w.iter().sum();
    w.iter().map(|v| (v / sum) as f32).collect()
}

/// The result of planning: per node its output bounds, and the region it must produce
/// (None: not needed for this draw).
#[derive(Clone, Debug, PartialEq)]
pub struct Plan {
    pub bounds: Vec<Rect>,
    pub need: Vec<Option<Rect>>,
    pub output: NodeId,
}

/// Largest intermediate side (D3D11's texture limit).
pub const MAX_SIDE: i64 = 16384;

pub fn validate(nodes: &[Node], output: NodeId) -> Result<(), Unsupported> {
    if output >= nodes.len() {
        return Err(Unsupported::Graph("output node out of range"));
    }
    for (i, n) in nodes.iter().enumerate() {
        if n.inputs.iter().flatten().any(|&j| j >= i) {
            return Err(Unsupported::Graph("inputs must precede their node"));
        }
        let want = match n.op {
            Op::Bitmap { .. } | Op::Flood { .. } | Op::Source { .. } => Some(0),
            Op::Pixel { .. }
            | Op::Crop { .. }
            | Op::ColorMatrix { .. }
            | Op::GaussianBlur { .. }
            | Op::Affine { .. }
            | Op::Offset { .. }
            | Op::BoundsAdjust { .. } => Some(1),
            Op::Composite { mode } => {
                if composite_factors(mode).is_none() {
                    return Err(Unsupported::Effect(format!("composite mode {mode}")));
                }
                None
            }
            Op::Draw { .. } => None,
        };
        if let Some(k) = want
            && n.inputs.len() != k
        {
            return Err(Unsupported::Graph("wrong input count"));
        }
        if let Op::GaussianBlur { sigma, .. } = n.op
            && blur_radius(sigma) > MAX_BLUR_RADIUS
        {
            return Err(Unsupported::Effect(format!("blur sigma {sigma}")));
        }
    }
    Ok(())
}

pub fn plan(
    nodes: &[Node],
    output: NodeId,
    request: Rect,
    mapper: &dyn Mapper,
) -> Result<Plan, Unsupported> {
    validate(nodes, output)?;
    let n = nodes.len();
    // forward: output bounds
    let mut bounds = vec![Rect::EMPTY; n];
    for i in 0..n {
        let ib: Vec<Rect> = nodes[i]
            .inputs
            .iter()
            .map(|o| o.map_or(Rect::EMPTY, |j| bounds[j]))
            .collect();
        bounds[i] = match &nodes[i].op {
            Op::Bitmap { w, h } => Rect::new(0, 0, *w as i64, *h as i64),
            Op::Source { bounds } => *bounds,
            Op::Pixel { .. } => ib[0],
            Op::Flood { .. } => Rect::INFINITE,
            Op::Crop { rect } => ib[0].intersect(&Rect::round_out(*rect)),
            Op::ColorMatrix { .. } => ib[0],
            Op::Composite { .. } => ib.iter().fold(Rect::EMPTY, |a, r| a.union(r)),
            Op::GaussianBlur { sigma, hard } => {
                if *hard {
                    ib[0]
                } else {
                    ib[0].inflate(blur_radius(*sigma))
                }
            }
            Op::Affine { m, nearest } => {
                let r = ib[0].transform_bbox(m);
                if *nearest { r } else { r.inflate(1) }
            }
            Op::Offset { dx, dy } => ib[0].offset(*dx, *dy),
            Op::BoundsAdjust { rect } => *rect,
            Op::Draw { draw } => mapper.inputs_to_output(*draw, &ib)?,
        };
    }
    // backward: needed regions, consumers after producers so walk down
    let mut need: Vec<Option<Rect>> = vec![None; n];
    let first = request.intersect(&bounds[output]);
    if first.is_empty() {
        return Ok(Plan {
            bounds,
            need,
            output,
        });
    }
    need[output] = Some(first);
    for i in (0..n).rev() {
        let Some(out) = need[i] else { continue };
        if out.is_infinite() || out.width() > MAX_SIDE || out.height() > MAX_SIDE {
            return Err(Unsupported::TooLarge(out));
        }
        let ins = &nodes[i].inputs;
        let want: Vec<Rect> = match &nodes[i].op {
            Op::Bitmap { .. } | Op::Flood { .. } | Op::Source { .. } => vec![],
            Op::Crop { rect } => vec![out.intersect(&Rect::round_out(*rect))],
            Op::ColorMatrix { .. } | Op::BoundsAdjust { .. } | Op::Pixel { .. } => vec![out],
            Op::Composite { .. } => vec![out; ins.len()],
            Op::GaussianBlur { sigma, .. } => vec![out.inflate(blur_radius(*sigma))],
            Op::Affine { m, nearest } => {
                let inv = invert_3x2(m).ok_or(Unsupported::Effect("singular affine".into()))?;
                let r = out.transform_bbox(&inv);
                vec![if *nearest { r } else { r.inflate(1) }]
            }
            Op::Offset { dx, dy } => vec![out.offset(-dx, -dy)],
            // a draw without inputs (a generator shader) reads nothing: no mapping to ask for
            Op::Draw { .. } if ins.is_empty() => vec![],
            Op::Draw { draw } => {
                let v = mapper.output_to_inputs(*draw, out, ins.len())?;
                if v.len() != ins.len() {
                    return Err(Unsupported::Graph("mapper returned a wrong rect count"));
                }
                v
            }
        };
        for (inp, w) in ins.iter().zip(want) {
            let Some(j) = *inp else { continue };
            let w = w.intersect(&bounds[j]);
            if w.is_empty() {
                continue;
            }
            need[j] = Some(need[j].map_or(w, |o| o.union(&w)));
        }
    }
    Ok(Plan {
        bounds,
        need,
        output,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(op: Op, inputs: &[usize]) -> Node {
        Node {
            op,
            inputs: inputs.iter().map(|&i| Some(i)).collect(),
        }
    }

    #[test]
    fn blur_of_bitmap_grows_by_three_sigma() {
        let g = vec![
            node(Op::Bitmap { w: 10, h: 10 }, &[]),
            node(
                Op::GaussianBlur {
                    sigma: 2.0,
                    hard: false,
                },
                &[0],
            ),
        ];
        let p = plan(&g, 1, Rect::INFINITE, &NoDraw).unwrap();
        assert_eq!(p.bounds[1], Rect::new(-6, -6, 16, 16));
        assert_eq!(p.need[1], Some(Rect::new(-6, -6, 16, 16)));
        assert_eq!(p.need[0], Some(Rect::new(0, 0, 10, 10)));
        let w = blur_weights(2.0);
        assert_eq!(w.len(), 13);
        assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-5);
        assert!(w[6] > w[5] && (w[5] - w[7]).abs() < 1e-7);
    }

    #[test]
    fn flood_is_bounded_by_the_request_and_unbounded_request_fails() {
        let g = vec![node(Op::Flood { color: [1.0; 4] }, &[])];
        assert!(matches!(
            plan(&g, 0, Rect::INFINITE, &NoDraw),
            Err(Unsupported::TooLarge(_))
        ));
        let p = plan(&g, 0, Rect::new(0, 0, 8, 8), &NoDraw).unwrap();
        assert_eq!(p.need[0], Some(Rect::new(0, 0, 8, 8)));
    }

    #[test]
    fn composite_over_flood_and_crop() {
        // flood (0) under a cropped bitmap (2)
        let g = vec![
            node(
                Op::Flood {
                    color: [0.0, 0.0, 1.0, 1.0],
                },
                &[],
            ),
            node(Op::Bitmap { w: 20, h: 20 }, &[]),
            node(
                Op::Crop {
                    rect: [5.0, 5.0, 15.0, 15.0],
                },
                &[1],
            ),
            node(Op::Composite { mode: 0 }, &[0, 2]),
        ];
        let p = plan(&g, 3, Rect::new(0, 0, 32, 32), &NoDraw).unwrap();
        assert!(p.bounds[3].is_infinite());
        assert_eq!(p.need[3], Some(Rect::new(0, 0, 32, 32)));
        assert_eq!(p.need[0], Some(Rect::new(0, 0, 32, 32)));
        assert_eq!(p.need[2], Some(Rect::new(5, 5, 15, 15)));
        assert_eq!(p.need[1], Some(Rect::new(5, 5, 15, 15)));
    }

    #[test]
    fn shared_input_needs_the_union_and_offsets_shift() {
        let g = vec![
            node(Op::Bitmap { w: 10, h: 10 }, &[]),
            node(Op::Offset { dx: 4, dy: 0 }, &[0]),
            node(Op::Composite { mode: 0 }, &[0, 1]),
        ];
        let p = plan(&g, 2, Rect::new(0, 0, 6, 10), &NoDraw).unwrap();
        assert_eq!(p.bounds[2], Rect::new(0, 0, 14, 10));
        assert_eq!(p.need[1], Some(Rect::new(4, 0, 6, 10)));
        assert_eq!(p.need[0], Some(Rect::new(0, 0, 6, 10)));
    }

    #[test]
    fn rejects_bad_graphs() {
        let cyc = vec![Node {
            op: Op::ColorMatrix {
                m: [0.0; 20],
                premultiplied: true,
                clamp: false,
            },
            inputs: vec![Some(0)],
        }];
        assert!(plan(&cyc, 0, Rect::INFINITE, &NoDraw).is_err());
        let g = vec![
            node(Op::Bitmap { w: 1, h: 1 }, &[]),
            node(Op::Composite { mode: 12 }, &[0]),
        ];
        assert!(matches!(
            plan(&g, 1, Rect::INFINITE, &NoDraw),
            Err(Unsupported::Effect(_))
        ));
        let g = vec![
            node(Op::Bitmap { w: 1, h: 1 }, &[]),
            node(
                Op::GaussianBlur {
                    sigma: 100.0,
                    hard: false,
                },
                &[0],
            ),
        ];
        assert!(plan(&g, 1, Rect::INFINITE, &NoDraw).is_err());
    }

    struct Grow;
    impl Mapper for Grow {
        fn inputs_to_output(&self, _: usize, i: &[Rect]) -> Result<Rect, Unsupported> {
            Ok(i[0].inflate(2))
        }
        fn output_to_inputs(&self, _: usize, o: Rect, n: usize) -> Result<Vec<Rect>, Unsupported> {
            Ok(vec![o.inflate(2); n])
        }
    }

    #[test]
    fn draw_nodes_use_the_mapper() {
        let g = vec![
            node(Op::Bitmap { w: 4, h: 4 }, &[]),
            node(Op::Draw { draw: 0 }, &[0]),
        ];
        let p = plan(&g, 1, Rect::INFINITE, &Grow).unwrap();
        assert_eq!(p.bounds[1], Rect::new(-2, -2, 6, 6));
        assert_eq!(p.need[0], Some(Rect::new(0, 0, 4, 4)));
    }

    #[test]
    fn unbounded_source_is_needed_only_where_requested() {
        // an unbounded command list under a per-pixel step and a blur: the source is drawn
        // for the request grown by the blur radius, never infinitely
        let g = vec![
            node(
                Op::Source {
                    bounds: Rect::INFINITE,
                },
                &[],
            ),
            node(
                Op::Pixel {
                    op: PixelOp::Premultiply,
                },
                &[0],
            ),
            node(
                Op::GaussianBlur {
                    sigma: 1.0,
                    hard: false,
                },
                &[1],
            ),
        ];
        let p = plan(&g, 2, Rect::new(0, 0, 10, 10), &NoDraw).unwrap();
        assert!(p.bounds[0].is_infinite());
        assert_eq!(p.need[0], Some(Rect::new(-3, -3, 13, 13)));
        // a bounded source clips what is asked of it
        let g = vec![node(
            Op::Source {
                bounds: Rect::new(5, 5, 8, 8),
            },
            &[],
        )];
        let p = plan(&g, 0, Rect::new(0, 0, 10, 10), &NoDraw).unwrap();
        assert_eq!(p.need[0], Some(Rect::new(5, 5, 8, 8)));
        // a source takes no inputs
        let bad = vec![
            node(Op::Bitmap { w: 1, h: 1 }, &[]),
            node(
                Op::Source {
                    bounds: Rect::EMPTY,
                },
                &[0],
            ),
        ];
        assert!(validate(&bad, 1).is_err());
    }
}
