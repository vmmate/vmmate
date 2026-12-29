//! The built-in Direct2D effects this renderer draws: their CLSIDs and the decoding of their
//! properties (by index, as ID2D1Properties::GetValue returns them) into an [`Op`].

use crate::graph::{Op, PixelOp, Unsupported};

/// A GUID laid out as Windows' (repr(C), so the ABI can pass it by pointer).
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Guid {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

const fn g(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Guid {
    Guid { d1, d2, d3, d4 }
}

pub const CLSID_D2D1_FLOOD: Guid = g(
    0x61c23c20,
    0xae69,
    0x4d8e,
    [0x94, 0xcf, 0x50, 0x07, 0x8d, 0xf6, 0x38, 0xf2],
);
pub const CLSID_D2D1_CROP: Guid = g(
    0xe23f7110,
    0x0e9a,
    0x4324,
    [0xaf, 0x47, 0x6a, 0x2c, 0x0c, 0x46, 0xf3, 0x5b],
);
pub const CLSID_D2D1_COLOR_MATRIX: Guid = g(
    0x921f03d6,
    0x641c,
    0x47df,
    [0x85, 0x2d, 0xb4, 0xbb, 0x61, 0x53, 0xae, 0x11],
);
pub const CLSID_D2D1_COMPOSITE: Guid = g(
    0x48fc9f51,
    0xf6ac,
    0x48f1,
    [0x8b, 0x58, 0x3b, 0x28, 0xac, 0x46, 0xf7, 0x6d],
);
pub const CLSID_D2D1_GAUSSIAN_BLUR: Guid = g(
    0x1feb6d69,
    0x2fe6,
    0x4ac9,
    [0x8c, 0x58, 0x1d, 0x7f, 0x93, 0xe7, 0xa6, 0xa5],
);
pub const CLSID_D2D1_2D_AFFINE_TRANSFORM: Guid = g(
    0x6aa97485,
    0x6354,
    0x4cfc,
    [0x90, 0x8c, 0xe4, 0xa7, 0x4f, 0x62, 0xc9, 0x6c],
);
pub const CLSID_D2D1_SCALE: Guid = g(
    0x9daf9369,
    0x3846,
    0x4d0e,
    [0xa4, 0x4e, 0x0c, 0x60, 0x79, 0x34, 0xa5, 0xd7],
);
pub const CLSID_D2D1_SATURATION: Guid = g(
    0x5cb2d9cf,
    0x327d,
    0x459f,
    [0xa0, 0xce, 0x40, 0xc0, 0xb2, 0x08, 0x6b, 0xf7],
);
pub const CLSID_D2D1_HUE_ROTATION: Guid = g(
    0x0f4458ec,
    0x4b32,
    0x491b,
    [0x9e, 0x85, 0xbd, 0x73, 0xf4, 0x4d, 0x3e, 0xb6],
);
pub const CLSID_D2D1_OPACITY_METADATA: Guid = g(
    0x6c53006a,
    0x4450,
    0x4199,
    [0xaa, 0x5b, 0xad, 0x16, 0x56, 0xfe, 0xce, 0x5e],
);

pub const CLSID_D2D1_OPACITY: Guid = g(
    0x811d79a4,
    0xde28,
    0x4454,
    [0x80, 0x94, 0xc6, 0x46, 0x85, 0xf8, 0xbd, 0x4c],
);
pub const CLSID_D2D1_PREMULTIPLY: Guid = g(
    0x06eab419,
    0xdeed,
    0x4018,
    [0x80, 0xd2, 0x3e, 0x1d, 0x47, 0x1a, 0xde, 0xb2],
);
pub const CLSID_D2D1_UNPREMULTIPLY: Guid = g(
    0xfb9ac489,
    0xad8d,
    0x41ed,
    [0x99, 0x99, 0xbb, 0x63, 0x47, 0xd1, 0x10, 0xf7],
);
/// Decoded by the ABI layer (its colour contexts are COM objects): [`color_management`].
pub const CLSID_D2D1_COLOR_MANAGEMENT: Guid = g(
    0x1a28524c,
    0xfdd6,
    0x4aa4,
    [0xae, 0x8f, 0x83, 0x7e, 0xb8, 0x26, 0x7b, 0x37],
);

/// D2D1_COLOR_SPACE of a colour context (0 custom, 1 sRGB, 2 scRGB), None without one.
pub type ColorSpace = Option<u32>;

/// ColorManagement between two colour spaces: sRGB <-> scRGB as the transfer function
/// (same primaries); the same space, a missing context or a custom (ICC) profile pass
/// through unchanged (the profile itself is not applied yet).
pub fn color_management(src: ColorSpace, dst: ColorSpace) -> Op {
    match (src, dst) {
        (Some(1), Some(2)) => Op::Pixel {
            op: PixelOp::SrgbToLinear,
        },
        (Some(2), Some(1)) => Op::Pixel {
            op: PixelOp::LinearToSrgb,
        },
        _ => Op::ColorMatrix {
            m: IDENTITY,
            premultiplied: false,
            clamp: false,
        },
    }
}

/// A colour matrix applying the 3x3 `a` (column vector: rgb' = a * rgb) to colour, alpha
/// kept: D2D's 5x4 layout is row vector times matrix, so m[row * 4 + col] = a[col][row].
fn rgb_matrix(a: [[f32; 3]; 3]) -> [f32; 20] {
    let mut m = [0f32; 20];
    for (i, row) in a.iter().enumerate() {
        for (j, v) in row.iter().enumerate() {
            m[j * 4 + i] = *v;
        }
    }
    m[15] = 1.0;
    m
}

/// The Saturation effect's matrix (SVG feColorMatrix "saturate"; D2D clamps s to 0..1).
pub fn saturation_matrix(s: f32) -> [f32; 20] {
    let s = s.clamp(0.0, 1.0);
    rgb_matrix([
        [0.213 + 0.787 * s, 0.715 - 0.715 * s, 0.072 - 0.072 * s],
        [0.213 - 0.213 * s, 0.715 + 0.285 * s, 0.072 - 0.072 * s],
        [0.213 - 0.213 * s, 0.715 - 0.715 * s, 0.072 + 0.928 * s],
    ])
}

/// The HueRotation effect's matrix (SVG feColorMatrix "hueRotate", angle in degrees).
pub fn hue_rotation_matrix(degrees: f32) -> [f32; 20] {
    let (sin, cos) = degrees.to_radians().sin_cos();
    rgb_matrix([
        [
            0.213 + cos * 0.787 - sin * 0.213,
            0.715 - cos * 0.715 - sin * 0.715,
            0.072 - cos * 0.072 + sin * 0.928,
        ],
        [
            0.213 - cos * 0.213 + sin * 0.143,
            0.715 + cos * 0.285 + sin * 0.140,
            0.072 - cos * 0.072 - sin * 0.283,
        ],
        [
            0.213 - cos * 0.213 - sin * 0.787,
            0.715 - cos * 0.715 + sin * 0.715,
            0.072 + cos * 0.928 + sin * 0.072,
        ],
    ])
}

const IDENTITY: [f32; 20] = [
    1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0,
    0.0,
];

/// Property getter: the raw bytes of property `index` (None when it cannot be read).
pub type Props<'a> = &'a dyn Fn(u32) -> Option<Vec<u8>>;

fn floats<const N: usize>(p: Props, index: u32) -> Result<[f32; N], Unsupported> {
    let b = p(index).ok_or_else(|| Unsupported::Effect(format!("property {index} unreadable")))?;
    if b.len() < N * 4 {
        return Err(Unsupported::Effect(format!(
            "property {index}: {} bytes",
            b.len()
        )));
    }
    let mut out = [0f32; N];
    for (i, v) in out.iter_mut().enumerate() {
        *v = f32::from_le_bytes([b[i * 4], b[i * 4 + 1], b[i * 4 + 2], b[i * 4 + 3]]);
    }
    Ok(out)
}

/// One finite float property: NaN or infinity (which `clamp` and the trigonometry would turn
/// into NaN matrix entries) is not drawn.
fn finite(p: Props, index: u32, what: &str) -> Result<f32, Unsupported> {
    let [v] = floats::<1>(p, index)?;
    if v.is_finite() {
        Ok(v)
    } else {
        Err(Unsupported::Effect(format!("{what}: non-finite {v}")))
    }
}

fn uint(p: Props, index: u32) -> Result<u32, Unsupported> {
    let b = p(index).ok_or_else(|| Unsupported::Effect(format!("property {index} unreadable")))?;
    if b.len() < 4 {
        return Err(Unsupported::Effect(format!(
            "property {index}: {} bytes",
            b.len()
        )));
    }
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// Whether this renderer knows the built-in effect `clsid`.
pub fn is_supported(clsid: &Guid) -> bool {
    [
        CLSID_D2D1_FLOOD,
        CLSID_D2D1_CROP,
        CLSID_D2D1_COLOR_MATRIX,
        CLSID_D2D1_COMPOSITE,
        CLSID_D2D1_GAUSSIAN_BLUR,
        CLSID_D2D1_2D_AFFINE_TRANSFORM,
        CLSID_D2D1_SCALE,
        CLSID_D2D1_SATURATION,
        CLSID_D2D1_HUE_ROTATION,
        CLSID_D2D1_OPACITY_METADATA,
        CLSID_D2D1_PREMULTIPLY,
        CLSID_D2D1_UNPREMULTIPLY,
        CLSID_D2D1_COLOR_MANAGEMENT,
        CLSID_D2D1_OPACITY,
    ]
    .contains(clsid)
}

/// Decode a built-in effect's properties (indices as in d2d1effects.h).
pub fn decode(clsid: &Guid, p: Props) -> Result<Op, Unsupported> {
    Ok(match *clsid {
        CLSID_D2D1_FLOOD => Op::Flood {
            color: floats::<4>(p, 0)?,
        },
        CLSID_D2D1_CROP => {
            // D2D1_CROP_PROP_BORDER_MODE (1): SOFT and HARD differ only at fractional edges
            Op::Crop {
                rect: floats::<4>(p, 0)?,
            }
        }
        CLSID_D2D1_COLOR_MATRIX => Op::ColorMatrix {
            m: floats::<20>(p, 0)?,
            // D2D1_COLORMATRIX_ALPHA_MODE: 1 premultiplied, 2 straight
            premultiplied: uint(p, 1)? != 2,
            clamp: uint(p, 2)? != 0,
        },
        CLSID_D2D1_COMPOSITE => Op::Composite { mode: uint(p, 0)? },
        CLSID_D2D1_GAUSSIAN_BLUR => {
            let [sigma] = floats::<1>(p, 0)?;
            // D2D1_BORDER_MODE (2): 0 soft, 1 hard; OPTIMIZATION (1) only trades quality
            Op::GaussianBlur {
                sigma,
                hard: uint(p, 2)? == 1,
            }
        }
        CLSID_D2D1_2D_AFFINE_TRANSFORM => {
            // INTERPOLATION_MODE (0): 0 nearest neighbour, 1 linear, others (cubic,
            // anisotropic, high quality) drawn linear for now; BORDER_MODE (1) soft only
            let interp = uint(p, 0)?;
            if uint(p, 1)? != 0 {
                return Err(Unsupported::Effect("affine hard border".into()));
            }
            Op::Affine {
                m: floats::<6>(p, 2)?,
                nearest: interp == 0,
            }
        }
        CLSID_D2D1_SCALE => {
            // SCALE (0) vec2, CENTER_POINT (1) vec2, INTERPOLATION_MODE (2): 0 nearest, others
            // linear for now, BORDER_MODE (3) soft only, SHARPNESS (4) cubic only
            let [sx, sy] = floats::<2>(p, 0)?;
            let [cx, cy] = floats::<2>(p, 1)?;
            if uint(p, 3)? != 0 {
                return Err(Unsupported::Effect("scale hard border".into()));
            }
            Op::Affine {
                m: [sx, 0.0, 0.0, sy, cx - sx * cx, cy - sy * cy],
                nearest: uint(p, 2)? == 0,
            }
        }
        CLSID_D2D1_SATURATION => Op::ColorMatrix {
            m: saturation_matrix(finite(p, 0, "saturation")?),
            premultiplied: true,
            clamp: true,
        },
        CLSID_D2D1_HUE_ROTATION => Op::ColorMatrix {
            m: hue_rotation_matrix(finite(p, 0, "hue rotation")?),
            premultiplied: true,
            clamp: true,
        },
        // INPUT_RECT (0) only tells D2D which part is opaque: pixels pass through unchanged
        CLSID_D2D1_OPACITY_METADATA => Op::ColorMatrix {
            m: IDENTITY,
            premultiplied: false,
            clamp: false,
        },
        // D2D1_OPACITY_PROP_OPACITY (0): premultiplied colour scaled by the opacity (0..1)
        CLSID_D2D1_OPACITY => {
            let o = finite(p, 0, "opacity")?.clamp(0.0, 1.0);
            let mut m = [0f32; 20];
            for i in 0..4 {
                m[i * 5] = o;
            }
            Op::ColorMatrix {
                m,
                premultiplied: false,
                clamp: false,
            }
        }
        CLSID_D2D1_PREMULTIPLY => Op::Pixel {
            op: PixelOp::Premultiply,
        },
        CLSID_D2D1_UNPREMULTIPLY => Op::Pixel {
            op: PixelOp::Unpremultiply,
        },
        _ => return Err(Unsupported::Effect(format!("built-in effect {clsid:?}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(v: &[f32]) -> Vec<u8> {
        v.iter().flat_map(|f| f.to_le_bytes()).collect()
    }

    #[test]
    fn decodes_blur_and_matrix() {
        let p = |i: u32| match i {
            0 => Some(bytes(&[2.5])),
            1 => Some(1u32.to_le_bytes().to_vec()),
            2 => Some(1u32.to_le_bytes().to_vec()),
            _ => None,
        };
        assert_eq!(
            decode(&CLSID_D2D1_GAUSSIAN_BLUR, &p).unwrap(),
            Op::GaussianBlur {
                sigma: 2.5,
                hard: true
            }
        );
        let mut m = [0f32; 20];
        m[0] = 1.0;
        let q = |i: u32| match i {
            0 => Some(bytes(&m)),
            1 => Some(2u32.to_le_bytes().to_vec()),
            2 => Some(0u32.to_le_bytes().to_vec()),
            _ => None,
        };
        assert_eq!(
            decode(&CLSID_D2D1_COLOR_MATRIX, &q).unwrap(),
            Op::ColorMatrix {
                m,
                premultiplied: false,
                clamp: false
            }
        );
        assert!(decode(&Guid::default(), &q).is_err());
        assert!(decode(&CLSID_D2D1_FLOOD, &|_| Some(vec![0; 3])).is_err());
    }

    fn apply(m: &[f32; 20], c: [f32; 4]) -> [f32; 4] {
        let mut o = [0f32; 4];
        for (j, v) in o.iter_mut().enumerate() {
            *v = c[0] * m[j] + c[1] * m[4 + j] + c[2] * m[8 + j] + c[3] * m[12 + j] + m[16 + j];
        }
        o
    }

    fn close(a: [f32; 4], b: [f32; 4]) -> bool {
        a.iter().zip(b).all(|(x, y)| (x - y).abs() < 1e-3)
    }

    #[test]
    fn colour_matrices_match_svg() {
        let c = [0.8, 0.3, 0.1, 1.0];
        // identity at full saturation and at zero rotation
        assert!(close(apply(&saturation_matrix(1.0), c), c));
        assert!(close(apply(&hue_rotation_matrix(0.0), c), c));
        assert!(close(apply(&hue_rotation_matrix(360.0), c), c));
        // zero saturation: grey of SVG luminance, alpha kept
        let l = 0.213 * 0.8 + 0.715 * 0.3 + 0.072 * 0.1;
        assert!(close(apply(&saturation_matrix(0.0), c), [l, l, l, 1.0]));
        assert_eq!(saturation_matrix(-3.0), saturation_matrix(0.0));
        // greys stay grey under any rotation
        let g = [0.5, 0.5, 0.5, 1.0];
        assert!(close(apply(&hue_rotation_matrix(77.0), g), g));
        // SVG's red row at 180 degrees: 0.213 - 0.787 = -0.574 of red
        assert!((hue_rotation_matrix(180.0)[0] - (0.213 - 0.787)).abs() < 1e-5);
        assert!(close(apply(&IDENTITY, c), c));
    }

    #[test]
    fn decodes_scale_about_its_centre() {
        let p = |i: u32| match i {
            0 => Some(bytes(&[2.0, 0.5])),
            1 => Some(bytes(&[10.0, 20.0])),
            2 => Some(1u32.to_le_bytes().to_vec()),
            3 => Some(0u32.to_le_bytes().to_vec()),
            _ => None,
        };
        assert_eq!(
            decode(&CLSID_D2D1_SCALE, &p).unwrap(),
            Op::Affine {
                m: [2.0, 0.0, 0.0, 0.5, -10.0, 10.0],
                nearest: false
            }
        );
        let hard = |i: u32| {
            if i == 3 {
                Some(1u32.to_le_bytes().to_vec())
            } else {
                p(i)
            }
        };
        assert!(decode(&CLSID_D2D1_SCALE, &hard).is_err());
        assert!(is_supported(&CLSID_D2D1_HUE_ROTATION));
    }

    #[test]
    fn colour_matrix_effects_reject_non_finite() {
        for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let p = move |i: u32| (i == 0).then(|| bytes(&[v]));
            assert!(decode(&CLSID_D2D1_SATURATION, &p).is_err());
            assert!(decode(&CLSID_D2D1_HUE_ROTATION, &p).is_err());
        }
        let ok = |i: u32| (i == 0).then(|| bytes(&[0.5]));
        assert!(decode(&CLSID_D2D1_SATURATION, &ok).is_ok());
        assert!(decode(&CLSID_D2D1_HUE_ROTATION, &ok).is_ok());
    }

    #[test]
    fn opacity_scales_premultiplied_colour() {
        let p = |i: u32| (i == 0).then(|| bytes(&[0.25]));
        let Op::ColorMatrix {
            m, premultiplied, ..
        } = decode(&CLSID_D2D1_OPACITY, &p).unwrap()
        else {
            panic!("not a matrix");
        };
        assert!(!premultiplied);
        let o = crate::cpu::color_matrix([0.8, 0.4, 0.0, 0.8], &m, false, false);
        assert_eq!(o, [0.2, 0.1, 0.0, 0.2]);
        assert!(
            decode(&CLSID_D2D1_OPACITY, &|i| (i == 0)
                .then(|| bytes(&[f32::NAN])))
            .is_err()
        );
    }
}
