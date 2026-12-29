//! The fixed-function vertex shader generator.
//!
//! Inputs (v#): v0 POSITION or POSITIONT, v1 NORMAL, v2 COLOR0, v3 COLOR1,
//! v4 + n TEXCOORDn, v12 PSIZE, v13 BLENDWEIGHT0, v14 BLENDINDICES0, v15 POSITION1, v16
//! NORMAL1; only the ones [`FfVsKey::inputs`] lists are declared.
//! Outputs: o0 SV_Position, o1.. [`LEGACY_OUTPUTS`] (COLOR0, COLOR1, TEXCOORD0..7, FOG0).
//!
//! Math (D3D9 documentation, "Mathematics of Lighting", eye space):
//! - position: `p * WORLD_VIEW_PROJ`; with vertex blending (n = [`FfVsKey::blend`] weights,
//!   w_n = 1 - sum) the eye position `e = sum w_i * (p * WORLD_VIEW_i)` (4 components),
//!   `e * PROJECTION`, e not divided by its w (docs/specs/d3d9-tables.md K-9), and normals
//!   `sum w_i * (n * NORMAL_i)` (K-10); with indexed blending matrix i is the vertex's index i
//!   (K-12), read from the `INDEXED_MATRICES` slots; tweening blends the position and normal
//!   sets first, `p0 (1 - f) + p1 f` (K-13); transformed vertices `((xy * scale + offset) * w,
//!   z * w, w)` with `w = 1 / rhw` (rhw 0 = w 1); then `xy += POS_FIXUP.xy * w`.
//! - lighting: `diffuse = Ca * (Ga + sum(Atten * Spot * La)) + Cd * sum(Atten * Spot *
//!   saturate(N.L) * Ld) + Ce`, alpha `Cd.a`; `specular = Cs * sum(Atten * Spot *
//!   (N.H)^P * Ls)` where N.L > 0 and N.H > 0, `H = normalize(L - normalize(eye pos))`
//!   (LOCALVIEWER) or `normalize(L + (0, 0, -1))`; `Atten = 1 / (a0 + a1 d + a2 d^2)`, 0
//!   beyond the range; `Spot = 1` inside theta, 0 outside phi, else
//!   `((rho - cos(phi/2)) / (cos(theta/2) - cos(phi/2)))^falloff`. Without lighting
//!   COLOR0/1 pass through (white / (0, 0, 0, 1) when absent); colours are saturated.
//! - texture coordinates: source (set or generated) times the stage's texture matrix
//!   ([`super::texture_matrix`]), untransformed for XYZRHW vertices.
//! - vertex fog (docs/specs/d3d9-tables.md FG-6): the factor in FOG0.x, linear
//!   `(end - d) / (end - start)`, exp `e^-(d density)`, exp2 `e^-(d density)^2`, d = |eye z| or
//!   the eye distance (RANGEFOGENABLE), clamped (FG-3, FG-6a); or the specular alpha (FG-6b,
//!   FG-6c). COLOR1's alpha is the specular alpha with fog off, under vertex fog and under table
//!   fog (FG-9). FOG0.y and .z are the clip z and w (the device z of z-based table fog, FG-7b
//!   and FG-7c).

use super::d3d::fog;
use super::emit::*;
use super::{BlendIndices, FfVsKey, Position, TexSource, VsFog};
use crate::abi::{CB_FF, CB_VMM, LEGACY_OUTPUTS, ff_vs, usage_name, vs_vmm};
use crate::ff::d3d::mcs;
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::*;

const V_POS: u32 = 0;
const V_NORMAL: u32 = 1;
const V_DIFFUSE: u32 = 2;
const V_SPECULAR: u32 = 3;
const V_TEX0: u32 = 4;
const V_PSIZE: u32 = 12;
const V_BLEND: u32 = 13;
const V_INDICES: u32 = 14;
const V_POS1: u32 = 15;
const V_NORMAL1: u32 = 16;

/// Eye-space position (w = 1).
const R_EC: u32 = 0;
/// Eye-space normal.
const R_N: u32 = 1;
const R_DIFF: u32 = 2;
const R_SPEC: u32 = 3;
const R_AMB: u32 = 4;
const R_DACC: u32 = 5;
const R_SACC: u32 = 6;
/// Direction to the light (normalized).
const R_DIR: u32 = 7;
/// x: d^2, y: d, z: in-range mask, w: attenuation * spot.
const R_ATT: u32 = 8;
const R_T: u32 = 9;
const R_U: u32 = 10;
const R_POS: u32 = 11;
/// normalize(eye position): the eye-to-vertex direction.
const R_EYE: u32 = 12;
const R_TC: u32 = 13;
const TEMPS: u32 = 14;
/// Indexed blending: each index's first `INDEXED_MATRICES` register offset (declared only then).
const R_IDX: u32 = 14;
/// Floor for logarithm arguments (pow via exp2/log2 without infinities under fast math).
const TINY: f32 = 1e-30;

fn ff(i: u32, swz: &str) -> Opnd {
    cb(CB_FF, i, swz)
}

/// `r.xyz = r.xyz == 0 ? r.xyz : normalize(r.xyz)`, using scratch `s.xy`.
fn normalize(a: &mut Asm, reg: u32, s: u32) {
    a.ins("dp3", &[r(s, "x"), rs(reg, "xyzx"), rs(reg, "xyzx")])
        .ins("eq", &[r(s, "y"), rs(s, "x"), f1(0.0)])
        .ins("rsq", &[r(s, "x"), rs(s, "x")])
        .ins("movc", &[r(s, "x"), rs(s, "y"), f1(1.0), rs(s, "x")])
        .ins("mul", &[r(reg, "xyz"), rs(reg, "xyzx"), rs(s, "x")]);
}

/// `dst = x^p` for x > 0 (masked by the caller), with x floored at TINY.
fn pow(a: &mut Asm, dst: Opnd, x: Opnd, p: Opnd, tmp: (u32, &str)) {
    a.ins("max", &[r(tmp.0, tmp.1), x, f1(TINY)])
        .ins("log", &[r(tmp.0, tmp.1), rs(tmp.0, tmp.1)])
        .ins("mul", &[r(tmp.0, tmp.1), rs(tmp.0, tmp.1), p])
        .ins("exp", &[dst, rs(tmp.0, tmp.1)]);
}

fn material(key: &FfVsKey, which: usize, reg: u32, swz: &str) -> Opnd {
    match u32::from(key.mcs[which]) {
        mcs::COLOR1 => v(V_DIFFUSE, swz),
        mcs::COLOR2 => v(V_SPECULAR, swz),
        _ => ff(reg, swz),
    }
}

/// Weight `i` of an `n`-weight blend (docs/specs/d3d9-tables.md K-8): the vertex's blend
/// weight i for i < n, [`super::K8A_MISSING_WEIGHT`] for one past the `present` weights (K-8a);
/// for matrix n, 1 minus their sum, which this writes to `R_U.w` first. Weights are used as
/// given, without clamping.
fn blend_weight(a: &mut Asm, i: u32, n: u32, present: u32) -> Opnd {
    const W: [&str; 3] = ["xxxx", "yyyy", "zzzz"];
    let weight = |k: u32| {
        if k < present {
            v(V_BLEND, W[k as usize])
        } else {
            f1(super::K8A_MISSING_WEIGHT)
        }
    };
    if i < n {
        return weight(i);
    }
    a.ins("mov", &[r(R_U, "w"), f1(1.0)]);
    for k in 0..n {
        a.ins("add", &[r(R_U, "w"), rs(R_U, "w"), weight(k).negate()]);
    }
    rs(R_U, "wwww")
}

/// K-12c [NEEDS-SOURCE which w; retained: 1]: the w of an indexed blend's position that goes
/// through PROJECTION (VIEW is in each matrix, K-10a), instead of K-9's weighted sum of the
/// matrices' w; x, y and z stay K-9's.
const K12C_INDEXED_W: f32 = 1.0;

/// The blended eye position of `R_T` (x, y, z, 1) and its clip position (K-8, K-9): each of
/// WORLDMATRIX(0) to (n) times VIEW transforms the position, `R_EC` is the weighted sum (not
/// divided by its w, so the camera-space position is the sum's x, y and z), and `R_POS` is
/// that sum times PROJECTION, with [`K12C_INDEXED_W`] as its w when indexed.
fn blend_position(a: &mut Asm, n: u32, present: u32, indexed: bool) {
    for i in 0..=n {
        for (k, m) in ["x", "y", "z", "w"].iter().enumerate() {
            let column = if indexed {
                indexed_column(i, k as u32, "xyzw")
            } else if i == 0 {
                ff(ff_vs::WORLD_VIEW + k as u32, "xyzw")
            } else {
                ff(ff_vs::BLEND_WORLD_VIEW + 4 * (i - 1) + k as u32, "xyzw")
            };
            a.ins("dp4", &[r(R_ATT, m), rs(R_T, "xyzw"), column]);
        }
        let w = blend_weight(a, i, n, present);
        if i == 0 {
            a.ins("mul", &[r(R_EC, "xyzw"), rs(R_ATT, "xyzw"), w]);
        } else {
            a.ins(
                "mad",
                &[r(R_EC, "xyzw"), rs(R_ATT, "xyzw"), w, rs(R_EC, "xyzw")],
            );
        }
    }
    if indexed {
        a.ins("mov", &[r(R_EC, "w"), f1(K12C_INDEXED_W)]);
    }
    for (k, m) in ["x", "y", "z", "w"].iter().enumerate() {
        a.ins(
            "dp4",
            &[
                r(R_POS, m),
                rs(R_EC, "xyzw"),
                ff(ff_vs::PROJECTION + k as u32, "xyzw"),
            ],
        );
    }
    a.ins("mov", &[r(R_EC, "w"), f1(1.0)]);
}

/// The blended eye normal (K-8, K-10): each matrix's normal matrix (the transpose of its
/// world-view matrix's inverse) transforms (x, y, z, 0), and `R_N.xyz` is the weighted sum of
/// the results' x, y and z (normalized afterwards only with D3DRS_NORMALIZENORMALS).
fn blend_normal(a: &mut Asm, n: u32, present: u32, indexed: bool) {
    for i in 0..=n {
        for (k, m) in ["x", "y", "z"].iter().enumerate() {
            let column = if indexed {
                indexed_column(i, 4 + k as u32, "xyzx")
            } else if i == 0 {
                ff(ff_vs::NORMAL_MATRIX + k as u32, "xyzx")
            } else {
                ff(ff_vs::BLEND_NORMAL + 3 * (i - 1) + k as u32, "xyzx")
            };
            a.ins("dp3", &[r(R_ATT, m), v(V_NORMAL, "xyzx"), column]);
        }
        let w = blend_weight(a, i, n, present);
        if i == 0 {
            a.ins("mul", &[r(R_N, "xyz"), rs(R_ATT, "xyzx"), w]);
        } else {
            a.ins(
                "mad",
                &[r(R_N, "xyz"), rs(R_ATT, "xyzx"), w, rs(R_N, "xyzx")],
            );
        }
    }
    a.ins("mov", &[r(R_N, "w"), f1(0.0)]);
}

/// The clip position `R_POS` of a pre-transformed vertex (docs/specs/d3d9-tables.md K-16, K-17).
/// It lands at its x and y, its attributes interpolated with rhw as the perspective weight:
/// w = 1 / rhw, an rhw of 0 counting as 1, and the clip position is (ndc.xy * w, z * w, w)
/// (K-16, settled). K-17 [TODAY; NEEDS-SOURCE: WARP draws the whole screen triangle and
/// interpolates with the negative weight; a GPU record decides]: that makes each vertex the
/// homogeneous (x / rhw, y / rhw, z / rhw, 1 / rhw) in pixels, so a triangle with a negative rhw
/// at one vertex is clipped where w is not positive and the rest drawn, and a point with a
/// negative rhw is not drawn.
fn pretransformed_position(a: &mut Asm) {
    // K-16: an rhw of 0 (either sign; IEEE eq matches -0) is weighted as rhw 1, so w is 1
    a.ins("eq", &[r(R_POS, "w"), v(V_POS, "w"), f1(0.0)])
        .ins(
            "movc",
            &[r(R_POS, "w"), rs(R_POS, "w"), f1(1.0), v(V_POS, "w")],
        )
        .ins("div", &[r(R_POS, "w"), f1(1.0), rs(R_POS, "w")])
        .ins(
            "mad",
            &[
                r(R_POS, "xy"),
                v(V_POS, "xyxx"),
                ff(ff_vs::VIEWPORT, "xyxx"),
                ff(ff_vs::VIEWPORT, "zwzz"),
            ],
        )
        .ins("mov", &[r(R_POS, "z"), v(V_POS, "z")])
        .ins("mul", &[r(R_POS, "xyz"), rs(R_POS, "xyzx"), rs(R_POS, "w")]);
}

/// Register `k` of the `INDEXED_MATRICES` slot of matrix `i` (K-12): the slot offset
/// [`indices`] left in `R_IDX` lane i.
fn indexed_column(i: u32, k: u32, swz: &str) -> Opnd {
    let lane = &"xyzw"[i as usize..=i as usize];
    let swizzle = swz
        .bytes()
        .enumerate()
        .map(|(n, c)| {
            let lane = match c {
                b'x' => 0,
                b'y' => 1,
                b'z' => 2,
                _ => 3,
            };
            lane << (2 * n)
        })
        .sum();
    Opnd::new(
        vmmate_dxbc::opcodes::reg::CONSTANT_BUFFER,
        4,
        (1, swizzle),
        &[
            Idx::Imm(CB_FF),
            Idx::Rel(
                ff_vs::INDEXED_MATRICES + k,
                Opnd::sel1(vmmate_dxbc::opcodes::reg::TEMP, &[R_IDX], lane),
            ),
        ],
    )
}

/// The vertex's matrix indices as `INDEXED_MATRICES` offsets in `R_IDX` (K-12): one per lane,
/// in the order [`BlendIndices`] says, every index past the last filled slot reading that
/// slot (the identity), times [`ff_vs::INDEXED_STRIDE`].
fn indices(a: &mut Asm, delivery: BlendIndices) {
    match delivery {
        BlendIndices::Color => {
            a.ins(
                "mad",
                // K-12d: fetched as (bits 16-23, 8-15, 0-7, 24-31), i0 to i3 are bits 24-31,
                // 0-7, 8-15 and 16-23
                &[r(R_IDX, "xyzw"), v(V_INDICES, "wzyx"), f1(255.0), f1(0.5)],
            )
            .ins("ftou", &[r(R_IDX, "xyzw"), rs(R_IDX, "xyzw")]);
        }
        BlendIndices::Zero => {
            // the bits of 0.0 are the integer 0
            a.ins("mov", &[r(R_IDX, "xyzw"), f1(0.0)]);
        }
        BlendIndices::Float => {
            a.ins("ftou", &[r(R_IDX, "xyzw"), v(V_INDICES, "xyzw")]);
        }
        BlendIndices::Integer | BlendIndices::None => {
            a.ins("mov", &[r(R_IDX, "xyzw"), v(V_INDICES, "xyzw")]);
        }
    }
    a.ins(
        "umin",
        &[
            r(R_IDX, "xyzw"),
            rs(R_IDX, "xyzw"),
            ff(ff_vs::INDEXED, "xxxx"),
        ],
    )
    .ins(
        "ishl",
        &[
            r(R_IDX, "xyzw"),
            rs(R_IDX, "xyzw"),
            Opnd::imm1(ff_vs::INDEXED_STRIDE.trailing_zeros()),
        ],
    );
}

pub(super) fn generate(key: &FfVsKey) -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    let transformed = key.position == Position::Transformed;

    // signatures and declarations
    let mut ins = Vec::new();
    match key.position {
        Position::Xyz => ins.push(Sig::f("POSITION", 0, 0, V_POS, 0xf)),
        Position::Transformed => ins.push(Sig::f("POSITIONT", 0, 0, V_POS, 0xf)),
        Position::None => {}
    }
    if key.normal {
        ins.push(Sig::f("NORMAL", 0, 0, V_NORMAL, 0xf));
    }
    if key.diffuse {
        ins.push(Sig::f("COLOR", 0, 0, V_DIFFUSE, 0xf));
    }
    if key.specular {
        ins.push(Sig::f("COLOR", 1, 0, V_SPECULAR, 0xf));
    }
    if key.points && key.psize_input {
        ins.push(Sig::f("PSIZE", 0, 0, V_PSIZE, 0x1));
    }
    for n in 0..8u8 {
        if key.tex.contains(&TexSource::Set(n)) {
            ins.push(Sig::f(
                "TEXCOORD",
                u32::from(n),
                0,
                V_TEX0 + u32::from(n),
                0xf,
            ));
        }
    }
    if key.blend > 0 {
        ins.push(Sig::f("BLENDWEIGHT", 0, 0, V_BLEND, 0xf));
    }
    let indexed = key.indices != BlendIndices::None;
    if indexed {
        ins.push(Sig::f("BLENDINDICES", 0, 0, V_INDICES, 0xf));
    }
    if key.tween_position {
        ins.push(Sig::f("POSITION", 1, 0, V_POS1, 0xf));
    }
    if key.tween_normal {
        ins.push(Sig::f("NORMAL", 1, 0, V_NORMAL1, 0xf));
    }
    let mut outs = vec![Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf)];
    for (k, s) in LEGACY_OUTPUTS.iter().enumerate() {
        outs.push(Sig::f(
            usage_name(s.usage),
            u32::from(s.index),
            0,
            k as u32 + 1,
            0xf,
        ));
    }
    dcl_cb(&mut a, CB_VMM, vs_vmm::SIZE);
    let blend = u32::from(key.blend.min(3));
    let blending = blend > 0 || indexed;
    dcl_cb(
        &mut a,
        CB_FF,
        if indexed {
            ff_vs::SIZE_INDEXED
        } else if key.tween {
            ff_vs::SIZE_TWEEN
        } else if blending {
            ff_vs::SIZE_BLEND
        } else {
            ff_vs::SIZE
        },
    );
    for s in &ins {
        dcl_input(&mut a, s.4);
    }
    dcl_output_position(&mut a, 0);
    for k in 1..=LEGACY_OUTPUTS.len() as u32 {
        dcl_output(&mut a, k);
    }
    if key.points {
        outs.push(Sig::f("PSIZE", 0, 0, crate::abi::PSIZE_OUTPUT, 0x1));
        a.ins(
            "dcl_output",
            &[Opnd::dst(
                vmmate_dxbc::opcodes::reg::OUTPUT,
                &[crate::abi::PSIZE_OUTPUT],
                "x",
            )],
        );
    }
    for (r, index, mask) in crate::abi::clip_outputs(key.clip_planes) {
        outs.push(Sig::f("SV_ClipDistance", index, sv::CLIP_DISTANCE, r, mask));
        a.full(
            "dcl_output_siv",
            0,
            &[],
            &[Opnd::dst(
                vmmate_dxbc::opcodes::reg::OUTPUT,
                &[r],
                &"xyzw"[..mask.count_ones() as usize],
            )],
            &[sv::CLIP_DISTANCE],
        );
    }
    dcl_temps(&mut a, if indexed { R_IDX + 1 } else { TEMPS });

    let tex_eye = key.tex.iter().any(|t| {
        matches!(
            t,
            TexSource::Position | TexSource::Reflection | TexSource::SphereMap
        )
    });
    let reflect = key
        .tex
        .iter()
        .any(|t| matches!(t, TexSource::Reflection | TexSource::SphereMap));
    let fog_eye = matches!(key.fog, VsFog::Linear | VsFog::Exp | VsFog::Exp2);
    let need_eye = key.lighting || tex_eye || fog_eye || key.points;

    // position
    match key.position {
        Position::Xyz | Position::None => {
            if key.tween_position {
                a.ins(
                    "mul",
                    &[r(R_T, "xyz"), v(V_POS, "xyzx"), ff(ff_vs::TWEEN, "yyyy")],
                )
                .ins(
                    "mad",
                    &[
                        r(R_T, "xyz"),
                        v(V_POS1, "xyzx"),
                        ff(ff_vs::TWEEN, "xxxx"),
                        rs(R_T, "xyzx"),
                    ],
                );
            } else if key.position == Position::Xyz {
                a.ins("mov", &[r(R_T, "xyz"), v(V_POS, "xyzx")]);
            } else {
                a.ins("mov", &[r(R_T, "xyz"), f1(0.0)]);
            }
            a.ins("mov", &[r(R_T, "w"), f1(1.0)]);
            if indexed {
                indices(&mut a, key.indices);
            }
            if blending {
                blend_position(&mut a, blend, u32::from(key.weights), indexed);
            } else {
                for (k, m) in ["x", "y", "z", "w"].iter().enumerate() {
                    a.ins(
                        "dp4",
                        &[
                            r(R_POS, m),
                            rs(R_T, "xyzw"),
                            ff(ff_vs::WORLD_VIEW_PROJ + k as u32, "xyzw"),
                        ],
                    );
                }
            }
            if need_eye && !blending {
                for (k, m) in ["x", "y", "z"].iter().enumerate() {
                    a.ins(
                        "dp4",
                        &[
                            r(R_EC, m),
                            rs(R_T, "xyzw"),
                            ff(ff_vs::WORLD_VIEW + k as u32, "xyzw"),
                        ],
                    );
                }
                a.ins("mov", &[r(R_EC, "w"), f1(1.0)]);
            }
        }
        // it has no eye position or normal
        Position::Transformed => {
            pretransformed_position(&mut a);
            a.ins("mov", &[r(R_EC, "xyzw"), f4([0.0, 0.0, 0.0, 1.0])]);
        }
    }
    // point size: the vertex's or D3DRS_POINTSIZE; with POINTSCALEENABLE scaled as
    // vp_height * size * sqrt(1 / (A + B d + C d^2)), d the eye distance; then clamped
    // to [POINTSIZE_MIN, POINTSIZE_MAX]
    if key.points {
        let size = if key.psize_input {
            v(V_PSIZE, "xxxx")
        } else {
            ff(ff_vs::POINT_SIZE, "xxxx")
        };
        a.ins("mov", &[r(R_T, "x"), size])
            .ins("dp3", &[r(R_T, "y"), rs(R_EC, "xyzx"), rs(R_EC, "xyzx")])
            .ins("sqrt", &[r(R_T, "y"), rs(R_T, "y")])
            // A + d (B + C d)
            .ins(
                "mad",
                &[
                    r(R_T, "z"),
                    rs(R_T, "y"),
                    ff(ff_vs::POINT_SCALE, "zzzz"),
                    ff(ff_vs::POINT_SCALE, "yyyy"),
                ],
            )
            .ins(
                "mad",
                &[
                    r(R_T, "z"),
                    rs(R_T, "z"),
                    rs(R_T, "y"),
                    ff(ff_vs::POINT_SCALE, "xxxx"),
                ],
            )
            .ins("rsq", &[r(R_T, "z"), rs(R_T, "z")])
            .ins("mul", &[r(R_T, "z"), rs(R_T, "z"), rs(R_T, "x")])
            .ins(
                "mul",
                &[r(R_T, "z"), rs(R_T, "z"), ff(ff_vs::POINT_SIZE, "wwww")],
            )
            .ins(
                "ne",
                &[r(R_T, "w"), ff(ff_vs::POINT_SCALE, "wwww"), f1(0.0)],
            )
            .ins(
                "movc",
                &[r(R_T, "x"), rs(R_T, "w"), rs(R_T, "z"), rs(R_T, "x")],
            )
            .ins(
                "max",
                &[r(R_T, "x"), rs(R_T, "x"), ff(ff_vs::POINT_SIZE, "yyyy")],
            )
            .ins(
                "min",
                &[
                    o(crate::abi::PSIZE_OUTPUT, "x"),
                    rs(R_T, "x"),
                    ff(ff_vs::POINT_SIZE, "zzzz"),
                ],
            );
    }
    // user clip planes (clip space, before the half-pixel shift)
    for i in 0..u32::from(key.clip_planes.min(6)) {
        a.ins(
            "dp4",
            &[
                o(
                    crate::abi::CLIP_OUTPUT + i / 4,
                    &"xyzw"[(i % 4) as usize..=(i % 4) as usize],
                ),
                rs(R_POS, "xyzw"),
                cb(CB_VMM, vs_vmm::CLIP_PLANES + i, "xyzw"),
            ],
        );
    }
    // D3D9 pixel centres are at integer coordinates: shift by half a pixel
    a.ins(
        "mad",
        &[
            r(R_POS, "xy"),
            cb(CB_VMM, vs_vmm::POS_FIXUP, "xyxx"),
            rs(R_POS, "w"),
            rs(R_POS, "xyxx"),
        ],
    )
    .ins("mov", &[o(0, "xyzw"), rs(R_POS, "xyzw")]);

    // normal
    if key.normal {
        if blending {
            blend_normal(&mut a, blend, u32::from(key.weights), indexed);
        } else {
            let normal = if key.tween_normal {
                a.ins(
                    "mul",
                    &[r(R_U, "xyz"), v(V_NORMAL, "xyzx"), ff(ff_vs::TWEEN, "yyyy")],
                )
                .ins(
                    "mad",
                    &[
                        r(R_U, "xyz"),
                        v(V_NORMAL1, "xyzx"),
                        ff(ff_vs::TWEEN, "xxxx"),
                        rs(R_U, "xyzx"),
                    ],
                );
                rs(R_U, "xyzx")
            } else {
                v(V_NORMAL, "xyzx")
            };
            for (k, m) in ["x", "y", "z"].iter().enumerate() {
                a.ins(
                    "dp3",
                    &[
                        r(R_N, m),
                        normal.clone(),
                        ff(ff_vs::NORMAL_MATRIX + k as u32, "xyzx"),
                    ],
                );
            }
        }
        if key.normalize {
            normalize(&mut a, R_N, R_T);
        }
    } else {
        a.ins("mov", &[r(R_N, "xyzw"), f1(0.0)]);
    }
    if key.local_viewer || reflect {
        a.ins("mov", &[r(R_EYE, "xyz"), rs(R_EC, "xyzx")]);
        normalize(&mut a, R_EYE, R_T);
    }

    // colours
    let spec_in = |swz: &str| {
        if key.specular {
            v(V_SPECULAR, swz)
        } else {
            f4([0.0, 0.0, 0.0, 1.0])
        }
    };
    if key.lighting {
        lighting(&mut a, key);
    } else {
        if key.diffuse {
            a.insc("mov", SAT, &[o(1, "xyzw"), v(V_DIFFUSE, "xyzw")]);
        } else {
            a.ins("mov", &[o(1, "xyzw"), f1(1.0)]);
        }
        a.ins("mov", &[r(R_SPEC, "xyzw"), spec_in("xyzw")]);
    }

    // texture coordinates
    for (s, src) in key.tex.iter().enumerate() {
        let out = 3 + s as u32;
        let source = match *src {
            TexSource::Zero => {
                a.ins("mov", &[o(out, "xyzw"), f1(0.0)]);
                continue;
            }
            TexSource::Set(n) => v(V_TEX0 + u32::from(n), "xyzw"),
            TexSource::Position => rs(R_EC, "xyzw"),
            TexSource::Normal => {
                a.ins("mov", &[r(R_TC, "xyz"), rs(R_N, "xyzx")])
                    .ins("mov", &[r(R_TC, "w"), f1(1.0)]);
                rs(R_TC, "xyzw")
            }
            TexSource::Reflection | TexSource::SphereMap => {
                // r = I - 2 (N.I) N, I = normalize(eye position)
                a.ins("dp3", &[r(R_T, "x"), rs(R_N, "xyzx"), rs(R_EYE, "xyzx")])
                    .ins("add", &[r(R_T, "x"), rs(R_T, "x"), rs(R_T, "x")])
                    .ins(
                        "mad",
                        &[
                            r(R_TC, "xyz"),
                            rs(R_T, "x").negate(),
                            rs(R_N, "xyzx"),
                            rs(R_EYE, "xyzx"),
                        ],
                    )
                    .ins("mov", &[r(R_TC, "w"), f1(1.0)]);
                if *src == TexSource::SphereMap {
                    // (r.xy / m + 0.5, 0, 1), m = 2 |r + (0, 0, 1)|
                    a.ins(
                        "add",
                        &[r(R_T, "xyz"), rs(R_TC, "xyzx"), f4([0.0, 0.0, 1.0, 0.0])],
                    )
                    .ins("dp3", &[r(R_T, "x"), rs(R_T, "xyzx"), rs(R_T, "xyzx")])
                    .ins("sqrt", &[r(R_T, "x"), rs(R_T, "x")])
                    .ins("add", &[r(R_T, "x"), rs(R_T, "x"), rs(R_T, "x")])
                    .ins("div", &[r(R_TC, "xy"), rs(R_TC, "xyxx"), rs(R_T, "x")])
                    .ins("add", &[r(R_TC, "xy"), rs(R_TC, "xyxx"), f1(0.5)])
                    .ins("mov", &[r(R_TC, "zw"), f4([0.0, 0.0, 0.0, 1.0])]);
                }
                rs(R_TC, "xyzw")
            }
        };
        // TT-4: the texture matrix applies to untransformed vertices only
        if transformed {
            a.ins("mov", &[o(out, "xyzw"), source]);
            continue;
        }
        for (k, m) in ["x", "y", "z", "w"].iter().enumerate() {
            a.ins(
                "dp4",
                &[
                    o(out, m),
                    source.clone(),
                    ff(ff_vs::TEXTURE_MATRICES + 4 * s as u32 + k as u32, "xyzw"),
                ],
            );
        }
    }

    // FOG0 (o11): x the vertex fog factor, y and z the clip z and w, w 0
    let mode = match key.fog {
        VsFog::None => None,
        VsFog::SpecularAlpha => Some(fog::NONE),
        VsFog::Exp => Some(fog::EXP),
        VsFog::Exp2 => Some(fog::EXP2),
        VsFog::Linear => Some(fog::LINEAR),
    };
    match mode {
        None => {
            a.ins("mov", &[r(R_U, "x"), f1(0.0)]);
        }
        // FG-6b, FG-6c: the specular alpha
        Some(fog::NONE) => {
            a.insc("mov", SAT, &[r(R_U, "x"), rs(R_SPEC, "w")]);
        }
        // FG-6a: d is |eye z|, or with RANGEFOGENABLE the eye distance
        Some(m) => {
            if key.range_fog {
                a.ins("dp3", &[r(R_U, "w"), rs(R_EC, "xyzx"), rs(R_EC, "xyzx")])
                    .ins("sqrt", &[r(R_U, "w"), rs(R_U, "w")]);
            } else {
                a.ins("mov", &[r(R_U, "w"), rs(R_EC, "z").abs()]);
            }
            fog_factor(
                &mut a,
                m,
                false,
                rs(R_U, "w"),
                &|s| ff(ff_vs::FOG_PARAMS, s),
                R_U,
            );
            // FG-9: the specular colour's alpha stays the specular alpha under vertex fog
        }
    }
    a.insc("mov", SAT, &[o(2, "xyzw"), rs(R_SPEC, "xyzw")])
        .ins("mov", &[o(11, "x"), rs(R_U, "x")])
        .ins("mov", &[o(11, "yz"), rs(R_POS, "xzwx")])
        .ins("mov", &[o(11, "w"), f1(0.0)]);
    a.ins("ret", &[]);
    shader(&ins, &outs, &a)
}

/// Lighting into o1 (COLOR0) and o2 (COLOR1). Light constants are packed point, spot,
/// directional (see [`super::vs_constants`]).
fn lighting(a: &mut Asm, key: &FfVsKey) {
    a.ins("mov", &[r(R_AMB, "xyz"), ff(ff_vs::GLOBAL_AMBIENT, "xyzx")])
        .ins("mov", &[r(R_DACC, "xyzw"), f1(0.0)])
        .ins("mov", &[r(R_SACC, "xyzw"), f1(0.0)]);
    let [points, spots, dirs] = key.lights.map(u32::from);
    for n in 0..points + spots + dirs {
        let l = ff_vs::LIGHTS + n * ff_vs::LIGHT_REGISTERS;
        if n < points + spots {
            // dir = position - eye position, d^2, d
            a.ins(
                "add",
                &[
                    r(R_DIR, "xyz"),
                    ff(l + 3, "xyzx"),
                    rs(R_EC, "xyzx").negate(),
                ],
            )
            .ins(
                "dp3",
                &[r(R_ATT, "x"), rs(R_DIR, "xyzx"), rs(R_DIR, "xyzx")],
            )
            .ins("sqrt", &[r(R_ATT, "y"), rs(R_ATT, "x")])
            // in range: range >= d
            .ins("ge", &[r(R_ATT, "z"), ff(l + 5, "x"), rs(R_ATT, "y")])
            // att = 1 / dot((1, d, d^2), (a0, a1, a2))
            .ins("mov", &[r(R_T, "x"), f1(1.0)])
            .ins("mov", &[r(R_T, "y"), rs(R_ATT, "y")])
            .ins("mov", &[r(R_T, "z"), rs(R_ATT, "x")])
            .ins("dp3", &[r(R_T, "w"), rs(R_T, "xyzx"), ff(l + 5, "yzwy")])
            .ins("div", &[r(R_ATT, "w"), f1(1.0), rs(R_T, "w")])
            .ins("and", &[r(R_ATT, "w"), rs(R_ATT, "w"), rs(R_ATT, "z")]);
            normalize(a, R_DIR, R_T);
            if n >= points {
                // rho = dot(-dir, light direction)
                a.ins(
                    "dp3",
                    &[r(R_T, "x"), rs(R_DIR, "xyzx").negate(), ff(l + 4, "xyzx")],
                )
                // f = saturate((rho - cos(phi/2)) / (cos(theta/2) - cos(phi/2)))
                .ins("add", &[r(R_T, "y"), rs(R_T, "x"), ff(l + 6, "z").negate()])
                .ins(
                    "add",
                    &[r(R_T, "z"), ff(l + 6, "y"), ff(l + 6, "z").negate()],
                )
                .insc("div", SAT, &[r(R_T, "y"), rs(R_T, "y"), rs(R_T, "z")]);
                pow(a, r(R_T, "y"), rs(R_T, "y"), ff(l + 6, "x"), (R_T, "z"));
                // 0 outside phi, 1 inside theta
                a.ins("lt", &[r(R_T, "z"), ff(l + 6, "z"), rs(R_T, "x")])
                    .ins("and", &[r(R_T, "y"), rs(R_T, "y"), rs(R_T, "z")])
                    .ins("lt", &[r(R_T, "w"), ff(l + 6, "y"), rs(R_T, "x")])
                    .ins("movc", &[r(R_T, "y"), rs(R_T, "w"), f1(1.0), rs(R_T, "y")])
                    .ins("mul", &[r(R_ATT, "w"), rs(R_ATT, "w"), rs(R_T, "y")]);
            }
            a.ins(
                "mad",
                &[
                    r(R_AMB, "xyz"),
                    ff(l + 2, "xyzx"),
                    rs(R_ATT, "w"),
                    rs(R_AMB, "xyzx"),
                ],
            );
        } else {
            a.ins(
                "add",
                &[r(R_AMB, "xyz"), rs(R_AMB, "xyzx"), ff(l + 2, "xyzx")],
            );
            if key.normal {
                a.ins("mov", &[r(R_DIR, "xyz"), ff(l + 4, "xyzx").negate()])
                    .ins("mov", &[r(R_ATT, "w"), f1(1.0)]);
            }
        }
        if key.normal {
            footer(a, key, l);
        }
    }
    // COLOR0 = Ca * ambient + Cd * diffuse + Ce, alpha Cd.a
    a.ins(
        "mul",
        &[
            r(R_DIFF, "xyz"),
            material(key, 1, ff_vs::MATERIAL_AMBIENT, "xyzx"),
            rs(R_AMB, "xyzx"),
        ],
    )
    .ins(
        "mad",
        &[
            r(R_DIFF, "xyz"),
            material(key, 0, ff_vs::MATERIAL_DIFFUSE, "xyzx"),
            rs(R_DACC, "xyzx"),
            rs(R_DIFF, "xyzx"),
        ],
    )
    .ins(
        "add",
        &[
            r(R_DIFF, "xyz"),
            rs(R_DIFF, "xyzx"),
            material(key, 3, ff_vs::MATERIAL_EMISSIVE, "xyzx"),
        ],
    )
    .ins(
        "mov",
        &[
            r(R_DIFF, "w"),
            material(key, 0, ff_vs::MATERIAL_DIFFUSE, "w"),
        ],
    )
    .insc("mov", SAT, &[o(1, "xyzw"), rs(R_DIFF, "xyzw")]);
    if key.specular_enable {
        a.ins(
            "mul",
            &[
                r(R_SPEC, "xyzw"),
                material(key, 2, ff_vs::MATERIAL_SPECULAR, "xyzw"),
                rs(R_SACC, "xyzw"),
            ],
        );
    } else if key.specular {
        a.ins("mov", &[r(R_SPEC, "xyzw"), v(V_SPECULAR, "xyzw")]);
    } else {
        a.ins("mov", &[r(R_SPEC, "xyzw"), f4([0.0, 0.0, 0.0, 1.0])]);
    }
}

/// Diffuse and specular of light `l` (direction to the light in R_DIR, attenuation
/// times spot factor in R_ATT.w).
fn footer(a: &mut Asm, key: &FfVsKey, l: u32) {
    a.ins("dp3", &[r(R_T, "x"), rs(R_DIR, "xyzx"), rs(R_N, "xyzx")])
        .insc("mov", SAT, &[r(R_T, "y"), rs(R_T, "x")])
        .ins("mul", &[r(R_T, "y"), rs(R_T, "y"), rs(R_ATT, "w")])
        .ins(
            "mad",
            &[
                r(R_DACC, "xyz"),
                ff(l, "xyzx"),
                rs(R_T, "y"),
                rs(R_DACC, "xyzx"),
            ],
        );
    if !key.specular_enable {
        return;
    }
    if key.local_viewer {
        a.ins(
            "add",
            &[r(R_U, "xyz"), rs(R_DIR, "xyzx"), rs(R_EYE, "xyzx").negate()],
        );
    } else {
        a.ins(
            "add",
            &[r(R_U, "xyz"), rs(R_DIR, "xyzx"), f4([0.0, 0.0, -1.0, 0.0])],
        );
    }
    // R_T.x keeps N.L; normalize H with R_T.zw as scratch
    a.ins("dp3", &[r(R_T, "z"), rs(R_U, "xyzx"), rs(R_U, "xyzx")])
        .ins("eq", &[r(R_T, "w"), rs(R_T, "z"), f1(0.0)])
        .ins("rsq", &[r(R_T, "z"), rs(R_T, "z")])
        .ins("movc", &[r(R_T, "z"), rs(R_T, "w"), f1(1.0), rs(R_T, "z")])
        .ins("mul", &[r(R_U, "xyz"), rs(R_U, "xyzx"), rs(R_T, "z")])
        .ins("dp3", &[r(R_T, "z"), rs(R_N, "xyzx"), rs(R_U, "xyzx")])
        // N.L > 0 and N.H > 0
        .ins("lt", &[r(R_T, "w"), f1(0.0), rs(R_T, "x")])
        .ins("lt", &[r(R_U, "w"), f1(0.0), rs(R_T, "z")])
        .ins("and", &[r(R_T, "w"), rs(R_T, "w"), rs(R_U, "w")]);
    pow(
        a,
        r(R_T, "z"),
        rs(R_T, "z"),
        ff(ff_vs::MATERIAL_POWER, "x"),
        (R_U, "x"),
    );
    a.ins("mul", &[r(R_T, "z"), rs(R_T, "z"), rs(R_ATT, "w")])
        .ins("and", &[r(R_T, "z"), rs(R_T, "z"), rs(R_T, "w")])
        .ins(
            "mad",
            &[
                r(R_SACC, "xyzw"),
                ff(l + 1, "xyzw"),
                rs(R_T, "z"),
                rs(R_SACC, "xyzw"),
            ],
        );
}
