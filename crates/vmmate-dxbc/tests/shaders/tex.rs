//! Pixel shaders exercising texture instructions, driven by cb0 (so one shader covers
//! several cases) and SV_Position (v0). Every shader writes SV_Target0.

use super::probe::{RET_FLOAT, RET_UINT, dcl_sampler, dcl_tex, dim};
use super::{dcl_cb, pos_in, temps};
use vmmate_dxbc::ShaderKind::Pixel;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;

/// A ps_5_0 with v0 = SV_Position, cb0[2], 4 temps and o0 = SV_Target0.
fn ps(decl: impl FnOnce(&mut Asm), body: impl FnOnce(&mut Asm)) -> Vec<u8> {
    let mut a = Asm::new(Pixel, 5, 0);
    temps(&mut a, 4);
    dcl_cb(&mut a, 0, 2);
    decl(&mut a);
    body(&mut a);
    a.ins("ret", &[]);
    shader(&[pos_in()], &[Sig::f("SV_Target", 0, 0, 0, 0xf)], &a)
}

fn samp(n: u32, lane: &str) -> Opnd {
    Opnd::src(reg::SAMPLER, &[n], lane)
}

/// aoffimmi extended token.
fn offset(u: i32, v: i32, w: i32) -> u32 {
    1 | ((u as u32 & 0xf) << 9) | ((v as u32 & 0xf) << 13) | ((w as u32 & 0xf) << 17)
}

/// o0 = ld_aoffimmi(1, 0)(t0 2D, int(pos.xy), mip cb0[0].x (int)).
pub fn ld_2d() -> Vec<u8> {
    ps(
        |a| dcl_tex(a, 0, dim::TEX2D, RET_FLOAT),
        |a| {
            a.ins("ftoi", &[r(0, "xy"), v(0, "xyxx")])
                .ins("mov", &[r(0, "zw"), cb(0, 0, "xxxx")])
                .full(
                    "ld",
                    0,
                    &[offset(1, 0, 0)],
                    &[r(1, "xyzw"), rs(0, "xyzw"), t(0, "xyzw")],
                    &[],
                )
                .ins("mov", &[o(0, "xyzw"), rs(1, "xyzw")]);
        },
    )
}

/// o0 = ld(t0 2D array, (int(pos.xy), slice cb0[0].y, mip 0)).wzyx (resource swizzle).
pub fn ld_2d_array() -> Vec<u8> {
    ps(
        |a| dcl_tex(a, 0, dim::TEX2DARRAY, RET_FLOAT),
        |a| {
            a.ins("ftoi", &[r(0, "xy"), v(0, "xyxx")])
                .ins("mov", &[r(0, "z"), cb(0, 0, "y")])
                .ins("mov", &[r(0, "w"), Opnd::imm1(0)])
                .ins("ld", &[o(0, "xyzw"), rs(0, "xyzw"), t(0, "wzyx")]);
        },
    )
}

/// o0 = ld(t0 1D (bound as a height-1 2D texture), int(pos.x), mip cb0[0].x).
pub fn ld_1d() -> Vec<u8> {
    ps(
        |a| dcl_tex(a, 0, dim::TEX1D, RET_FLOAT),
        |a| {
            a.ins("ftoi", &[r(0, "x"), v(0, "x")])
                .ins("mov", &[r(0, "w"), cb(0, 0, "x")])
                .ins("ld", &[o(0, "xyzw"), rs(0, "xyzw"), t(0, "xyzw")]);
        },
    )
}

/// o0 = ld(t0 typed buffer (uint), int(pos.x)) as float.
pub fn ld_buffer() -> Vec<u8> {
    ps(
        |a| dcl_tex(a, 0, dim::BUFFER, RET_UINT),
        |a| {
            a.ins("ftoi", &[r(0, "x"), v(0, "x")])
                .ins("ld", &[r(1, "xyzw"), rs(0, "x"), t(0, "xyzw")])
                .ins("utof", &[o(0, "xyzw"), rs(1, "xyzw")]);
        },
    )
}

/// t0 2D + s0; coord = pos.xy * cb0[0].xy; `op` in sample_l (lod cb0[0].z), sample_b
/// (bias cb0[0].z), sample_d (ddx = (cb0[0].z, 0), ddy = (0, cb0[0].z)), sample.
pub fn sample_2d(op: &str) -> Vec<u8> {
    let op = op.to_string();
    ps(
        |a| {
            dcl_tex(a, 0, dim::TEX2D, RET_FLOAT);
            dcl_sampler(a, 0, false);
        },
        |a| {
            a.ins("mul", &[r(0, "xy"), v(0, "xyxx"), cb(0, 0, "xyxx")]);
            let mut ops = vec![o(0, "xyzw"), rs(0, "xyxx"), t(0, "xyzw"), samp(0, "x")];
            match op.as_str() {
                "sample_l" | "sample_b" => ops.push(cb(0, 0, "z")),
                "sample_d" => {
                    a.ins("mov", &[r(1, "xyzw"), Opnd::imm([0; 4])])
                        .ins("mov", &[r(1, "x"), cb(0, 0, "z")])
                        .ins("mov", &[r(2, "xyzw"), Opnd::imm([0; 4])])
                        .ins("mov", &[r(2, "y"), cb(0, 0, "z")]);
                    ops.push(rs(1, "xyzw"));
                    ops.push(rs(2, "xyzw"));
                }
                _ => {}
            }
            a.ins(&op, &ops);
        },
    )
}

/// t0 2D array: sample_l at (cb0[0].xy, slice cb0[0].z), lod 0.
pub fn sample_2d_array() -> Vec<u8> {
    ps(
        |a| {
            dcl_tex(a, 0, dim::TEX2DARRAY, RET_FLOAT);
            dcl_sampler(a, 0, false);
        },
        |a| {
            a.ins(
                "sample_l",
                &[
                    o(0, "xyzw"),
                    cb(0, 0, "xyzw"),
                    t(0, "xyzw"),
                    samp(0, "x"),
                    Opnd::imm1(0),
                ],
            );
        },
    )
}

/// t0 1D (height-1 2D): sample_l at u = cb0[0].x, lod cb0[0].z.
pub fn sample_1d() -> Vec<u8> {
    ps(
        |a| {
            dcl_tex(a, 0, dim::TEX1D, RET_FLOAT);
            dcl_sampler(a, 0, false);
        },
        |a| {
            a.ins(
                "sample_l",
                &[
                    o(0, "xyzw"),
                    cb(0, 0, "xxxx"),
                    t(0, "xyzw"),
                    samp(0, "x"),
                    cb(0, 0, "z"),
                ],
            );
        },
    )
}

/// t0 cube: sample_l in direction cb0[0].xyz, lod 0.
pub fn sample_cube() -> Vec<u8> {
    ps(
        |a| {
            dcl_tex(a, 0, dim::CUBE, RET_FLOAT);
            dcl_sampler(a, 0, false);
        },
        |a| {
            a.ins(
                "sample_l",
                &[
                    o(0, "xyzw"),
                    cb(0, 0, "xyzw"),
                    t(0, "xyzw"),
                    samp(0, "x"),
                    Opnd::imm1(0),
                ],
            );
        },
    )
}

/// sample_c (`lz` = sample_c_lz) of depth t0 at pos.xy * cb0[0].xy against cb0[0].z.
pub fn sample_c(lz: bool) -> Vec<u8> {
    ps(
        |a| {
            dcl_tex(a, 0, dim::TEX2D, RET_FLOAT);
            dcl_sampler(a, 0, true);
        },
        |a| {
            a.ins("mul", &[r(0, "xy"), v(0, "xyxx"), cb(0, 0, "xyxx")])
                .ins(
                    if lz { "sample_c_lz" } else { "sample_c" },
                    &[
                        o(0, "xyzw"),
                        rs(0, "xyxx"),
                        t(0, "x"),
                        samp(0, "x"),
                        cb(0, 0, "z"),
                    ],
                );
        },
    )
}

/// gather4 of channel `lane` at cb0[0].xy (t0 2D).
pub fn gather(lane: &str) -> Vec<u8> {
    let lane = lane.to_string();
    ps(
        |a| {
            dcl_tex(a, 0, dim::TEX2D, RET_FLOAT);
            dcl_sampler(a, 0, false);
        },
        |a| {
            a.ins(
                "gather4",
                &[o(0, "xyzw"), cb(0, 0, "xyxx"), t(0, "xyzw"), samp(0, &lane)],
            );
        },
    )
}

/// gather4_po of channel x at cb0[0].xy with integer offset cb0[1].xy.
pub fn gather_po() -> Vec<u8> {
    ps(
        |a| {
            dcl_tex(a, 0, dim::TEX2D, RET_FLOAT);
            dcl_sampler(a, 0, false);
        },
        |a| {
            a.ins(
                "gather4_po",
                &[
                    o(0, "xyzw"),
                    cb(0, 0, "xyxx"),
                    cb(0, 1, "xyxx"),
                    t(0, "xyzw"),
                    samp(0, "x"),
                ],
            );
        },
    )
}

/// gather4_c at cb0[0].xy against cb0[0].z (depth t0).
pub fn gather_c() -> Vec<u8> {
    ps(
        |a| {
            dcl_tex(a, 0, dim::TEX2D, RET_FLOAT);
            dcl_sampler(a, 0, true);
        },
        |a| {
            a.ins(
                "gather4_c",
                &[
                    o(0, "xyzw"),
                    cb(0, 0, "xyxx"),
                    t(0, "xyzw"),
                    samp(0, "x"),
                    cb(0, 0, "z"),
                ],
            );
        },
    )
}

/// resinfo (return type `ret`: 0 float, 1 rcp float, 2 uint -> utof) of t0 2D array at
/// mip cb0[0].x.
pub fn resinfo(ret: u32) -> Vec<u8> {
    ps(
        |a| dcl_tex(a, 0, dim::TEX2DARRAY, RET_FLOAT),
        |a| {
            if ret == 2 {
                a.insc("resinfo", 2, &[r(0, "xyzw"), cb(0, 0, "x"), t(0, "xyzw")])
                    .ins("utof", &[o(0, "xyzw"), rs(0, "xyzw")]);
            } else {
                a.insc("resinfo", ret, &[o(0, "xyzw"), cb(0, 0, "x"), t(0, "xyzw")]);
            }
        },
    )
}

/// lod of t0 2D at pos.xy * cb0[0].xy.
pub fn lod() -> Vec<u8> {
    ps(
        |a| {
            dcl_tex(a, 0, dim::TEX2D, RET_FLOAT);
            dcl_sampler(a, 0, false);
        },
        |a| {
            a.ins("mul", &[r(0, "xy"), v(0, "xyxx"), cb(0, 0, "xyxx")])
                .ins(
                    "lod",
                    &[o(0, "xyzw"), rs(0, "xyxx"), t(0, "xyzw"), samp(0, "x")],
                );
        },
    )
}

/// One sampler serving two textures and a texture read through two samplers: sample t0 and
/// t1 with s0 (t0 twice), gather4 t1 with s1, lod of t2 with s1 and ld of t3 (no sampler).
/// o0 = their sum.
pub fn sample_pairs() -> Vec<u8> {
    ps(
        |a| {
            for n in 0..4 {
                dcl_tex(a, n, dim::TEX2D, RET_FLOAT);
            }
            dcl_sampler(a, 0, false);
            dcl_sampler(a, 1, false);
        },
        |a| {
            a.ins("mul", &[r(0, "xy"), v(0, "xyxx"), cb(0, 0, "xyxx")])
                .ins(
                    "sample",
                    &[r(1, "xyzw"), rs(0, "xyxx"), t(0, "xyzw"), samp(0, "x")],
                )
                .ins(
                    "sample",
                    &[r(2, "xyzw"), rs(0, "xyxx"), t(1, "xyzw"), samp(0, "x")],
                )
                .ins("add", &[r(1, "xyzw"), rs(1, "xyzw"), rs(2, "xyzw")])
                .ins(
                    "sample",
                    &[r(2, "xyzw"), rs(0, "xyxx"), t(0, "xyzw"), samp(0, "x")],
                )
                .ins("add", &[r(1, "xyzw"), rs(1, "xyzw"), rs(2, "xyzw")])
                .ins(
                    "gather4",
                    &[r(2, "xyzw"), rs(0, "xyxx"), t(1, "xyzw"), samp(1, "x")],
                )
                .ins("add", &[r(1, "xyzw"), rs(1, "xyzw"), rs(2, "xyzw")])
                .ins(
                    "lod",
                    &[r(2, "xyzw"), rs(0, "xyxx"), t(2, "xyzw"), samp(1, "x")],
                )
                .ins("add", &[r(1, "xyzw"), rs(1, "xyzw"), rs(2, "xyzw")])
                .ins("ftoi", &[r(3, "xy"), v(0, "xyxx")])
                .ins("mov", &[r(3, "zw"), Opnd::imm([0; 4])])
                .ins("ld", &[r(2, "xyzw"), rs(3, "xyzw"), t(3, "xyzw")])
                .ins("add", &[o(0, "xyzw"), rs(1, "xyzw"), rs(2, "xyzw")]);
        },
    )
}

/// Compile-only matrix: every sampling/load/query instruction on every dimension where
/// D3D allows it.
pub fn matrix() -> Vec<(String, Vec<u8>)> {
    let dims = [
        ("1d", dim::TEX1D),
        ("1darray", dim::TEX1DARRAY),
        ("2d", dim::TEX2D),
        ("2darray", dim::TEX2DARRAY),
        ("3d", dim::TEX3D),
        ("cube", dim::CUBE),
        ("cubearray", dim::CUBEARRAY),
        ("buffer", dim::BUFFER),
        ("2dms", dim::TEX2DMS),
        ("2dmsarray", dim::TEX2DMSARRAY),
    ];
    let mut out = Vec::new();
    for (dn, d) in dims {
        let ms = matches!(d, dim::TEX2DMS | dim::TEX2DMSARRAY);
        let sampled = !ms && d != dim::BUFFER;
        let mut ops: Vec<&str> = Vec::new();
        if sampled {
            ops.extend([
                "sample",
                "sample_b",
                "sample_l",
                "sample_d",
                "sample_c",
                "sample_c_lz",
                "lod",
                "resinfo",
            ]);
        }
        if !matches!(d, dim::CUBE | dim::CUBEARRAY) {
            ops.push(if ms { "ld_ms" } else { "ld" });
        }
        if matches!(d, dim::TEX2D | dim::TEX2DARRAY | dim::CUBE | dim::CUBEARRAY) {
            ops.extend(["gather4", "gather4_c"]);
        }
        if matches!(d, dim::TEX2D | dim::TEX2DARRAY) {
            ops.extend(["gather4_po", "gather4_po_c"]);
        }
        if ms {
            ops.extend(["sample_info", "resinfo"]);
        }
        if d == dim::BUFFER {
            ops.push("bufinfo");
        }
        for op in ops {
            let cmp = op.contains("_c");
            if cmp && d == dim::TEX3D {
                continue; // D3D has no comparison sampling of 3D textures
            }
            let shader = ps(
                |a| {
                    dcl_tex(a, 0, d, RET_FLOAT);
                    dcl_sampler(a, 0, cmp);
                },
                |a| {
                    let (d0, c, tt, s) = (r(0, "xyzw"), rs(1, "xyzw"), t(0, "xyzw"), samp(0, "x"));
                    let x2 = Opnd::sel1(reg::TEMP, &[2], "x");
                    let ops: Vec<Opnd> = match op {
                        "sample" | "lod" | "gather4" => vec![d0, c, tt, s],
                        "sample_b" | "sample_l" | "sample_c" | "sample_c_lz" | "gather4_c" => {
                            vec![d0, c, tt, s, x2]
                        }
                        "sample_d" => vec![d0, c, tt, s, rs(2, "xyzw"), rs(3, "xyzw")],
                        "gather4_po" => vec![d0, c, rs(2, "xyzw"), tt, s],
                        "gather4_po_c" => vec![d0, c, rs(2, "xyzw"), tt, s, rs(3, "x")],
                        "ld" => vec![d0, c, tt],
                        "ld_ms" => vec![d0, c, tt, x2],
                        "resinfo" => vec![d0, x2, tt],
                        _ => vec![d0, tt], // sample_info, bufinfo
                    };
                    a.ins("mov", &[r(1, "xyzw"), Opnd::immf([0.5, 0.5, 0.5, 1.0])])
                        .ins("mov", &[r(2, "xyzw"), Opnd::imm([1, 1, 0, 0])])
                        .ins("mov", &[r(3, "xyzw"), Opnd::imm([0; 4])])
                        .ins(op, &ops)
                        .ins("mov", &[o(0, "xyzw"), rs(0, "xyzw")]);
                },
            );
            out.push((format!("{op}_{dn}"), shader));
        }
    }
    out
}

/// The named texture shaders (also in the compile catalog).
pub fn all() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("tex_ld_2d", ld_2d()),
        ("tex_ld_2d_array", ld_2d_array()),
        ("tex_ld_1d", ld_1d()),
        ("tex_ld_buffer", ld_buffer()),
        ("tex_sample", sample_2d("sample")),
        ("tex_sample_lod", sample_2d("sample_l")),
        ("tex_sample_b", sample_2d("sample_b")),
        ("tex_sample_grad", sample_2d("sample_d")),
        ("tex_sample_2d_array", sample_2d_array()),
        ("tex_sample_1d", sample_1d()),
        ("tex_sample_cube", sample_cube()),
        ("tex_sample_c", sample_c(false)),
        ("tex_sample_c_lz", sample_c(true)),
        ("tex_gather_y", gather("y")),
        ("tex_gather_po", gather_po()),
        ("tex_gather_c", gather_c()),
        ("tex_resinfo_float", resinfo(0)),
        ("tex_resinfo_rcp", resinfo(1)),
        ("tex_resinfo_uint", resinfo(2)),
        ("tex_lod", lod()),
        ("tex_sample_pairs", sample_pairs()),
    ]
}
