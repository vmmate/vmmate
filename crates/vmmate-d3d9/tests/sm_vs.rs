//! Translated D3D9 vertex shaders drawn on the Metal executor: vertex-only
//! instructions write oT0 (unclamped) and the pixel shader shows it.
#![cfg(target_os = "macos")]

mod common;
mod sm_common;

use sm_common::draw::*;
use vmmate_d3d9::abi::{Semantic, VsVariant, usage};

const SHOW_T0: &str = "ps_2_0; dcl t0; mov oC0, t0";

/// A vs_2_0 (or `ver`) passing position through, then `body`.
fn vs(ver: &str, body: &str) -> Case {
    Case::pair(
        &format!("{ver}; dcl_position v0; mov oPos, v0; {body}"),
        SHOW_T0,
    )
}

#[test]
fn slt_sge_lit_dst() {
    vmmate_gpulock::gpu_test_guard!();
    let c = vs(
        "vs_2_0",
        "slt r0.xy, c0, c1; sge r0.zw, c0, c1; mov oT0, r0",
    )
    .vc(0, [0.1, 0.5, 0.9, 0.5])
    .vc(1, [0.5; 4]);
    check(c.center(), [1.0, 0.0, 1.0, 1.0], 1);
    let lit = |v: [f32; 4]| vs("vs_2_0", "lit oT0, c0").vc(0, v).center();
    check(lit([0.5, 0.25, 0.0, 2.0]), [1.0, 0.5, 0.0625, 1.0], 1);
    check(lit([-1.0, 0.5, 0.0, 2.0]), [1.0, 0.0, 0.0, 1.0], 1);
    check(lit([0.5, -0.25, 0.0, 2.0]), [1.0, 0.5, 0.0, 1.0], 1);
    // power 0: y^0 = 1
    check(lit([0.5, 0.99, 0.0, 0.0]), [1.0, 0.5, 1.0, 1.0], 1);
    let c = vs("vs_2_0", "dst oT0, c0, c1")
        .vc(0, [9.0, 0.5, 0.25, 9.0])
        .vc(1, [9.0, 0.5, 9.0, 0.75]);
    check(c.center(), [1.0, 0.25, 0.25, 0.75], 1);
}

#[test]
fn expp_logp_vs1_and_vs2() {
    vmmate_gpulock::gpu_test_guard!();
    // vs_1_1 expp(-1.5) = (2^-2, frac, 2^-1.5, 1)
    let c = vs("vs_1_1", "expp oT0, c0.x").vc(0, [-1.5, 0.0, 0.0, 0.0]);
    check(c.center(), [0.25, 0.5, 2f32.powf(-1.5), 1.0], 1);
    // vs_1_1 logp(0.375) = (-2, 1.5, log2(.375), 1), mapped by * 0.25 + 0.5
    let c = vs("vs_1_1", "logp r0, c0.x; mad oT0, r0, c1, c2")
        .vc(0, [0.375, 0.0, 0.0, 0.0])
        .vc(1, [0.25; 4])
        .vc(2, [0.5; 4]);
    let l = 0.375f32.log2();
    check(c.center(), [0.0, 0.875, l * 0.25 + 0.5, 0.75], 1);
    // vs_2_0: plain exp2 / log2
    let c = vs(
        "vs_2_0",
        "expp r0.x, c0.x; logp r0.y, c0.y; mov r0.zw, c1; mad oT0, r0, c1, c1",
    )
    .vc(0, [-1.0, 0.5, 0.0, 0.0])
    .vc(1, [0.5; 4]);
    check(c.center(), [0.75, 0.0, 0.75, 0.75], 1);
}

#[test]
fn matrix_macros() {
    vmmate_gpulock::gpu_test_guard!();
    let m = [
        [0.5, 0.0, 0.0, 0.0],
        [0.0, 0.5, 0.5, 0.0],
        [0.25, 0.25, 0.25, 0.25],
        [0.0, 0.0, 0.0, 1.0],
    ];
    let v = [1.0f32, 0.5, 0.25, 1.0];
    let dot = |r: [f32; 4], n: usize| (0..n).map(|k| r[k] * v[k]).sum::<f32>();
    let run = |op: &str| {
        let mut c = vs("vs_2_0", &format!("mov r0, c20; {op}; mov oT0, r0"))
            .vc(10, v)
            .vc(20, [0.1; 4]);
        for (k, r) in m.iter().enumerate() {
            c = c.vc(k as u32, *r);
        }
        c.center()
    };
    check(
        run("m4x4 r0, c10, c0"),
        [0, 1, 2, 3].map(|k| dot(m[k], 4)),
        1,
    );
    check(
        run("m4x3 r0.xyz, c10, c0"),
        [dot(m[0], 4), dot(m[1], 4), dot(m[2], 4), 0.1],
        1,
    );
    check(
        run("m3x4 r0, c10, c0"),
        [0, 1, 2, 3].map(|k| dot(m[k], 3)),
        1,
    );
    check(
        run("m3x3 r0.xyz, c10, c0"),
        [dot(m[0], 3), dot(m[1], 3), dot(m[2], 3), 0.1],
        1,
    );
    check(
        run("m3x2 r0.xy, c10, c0"),
        [dot(m[0], 3), dot(m[1], 3), 0.1, 0.1],
        1,
    );
}

#[test]
fn address_register_and_relative_constants() {
    vmmate_gpulock::gpu_test_guard!();
    let consts = |c: Case| {
        c.vc(1, [0.1; 4])
            .vc(2, [0.2; 4])
            .vc(3, [0.3; 4])
            .vc(4, [0.4; 4])
    };
    // vs_2_0 mova rounds to nearest: 1.6 -> 2
    let c = consts(vs("vs_2_0", "mova a0.x, c10.x; mov oT0, c[a0.x + 1]")).vc(10, [1.6; 4]);
    check(c.center(), [0.3; 4], 1);
    // vs_1_1 mov a0 floors: 1.6 -> 1
    let c = consts(vs("vs_1_1", "mov a0.x, c10.x; mov oT0, c[a0.x + 1]")).vc(10, [1.6; 4]);
    check(c.center(), [0.2; 4], 1);
    // a0.y as the index; a relatively addressed def (written into cb0 by the device)
    let c = vs(
        "vs_2_0",
        "def c3, 0.7, 0.6, 0.5, 0.4; mova a0.xy, c10; mov oT0, c[a0.y + 2]",
    )
    .vc(10, [0.0, 1.2, 0.0, 0.0]);
    check(c.center(), [0.7, 0.6, 0.5, 0.4], 1);
}

#[test]
fn sgn_and_sincos() {
    vmmate_gpulock::gpu_test_guard!();
    let c = vs("vs_2_0", "sgn r0, c0, r1, r2; mad oT0, r0, c1, c1")
        .vc(0, [-3.0, 0.0, 2.0, -0.1])
        .vc(1, [0.5; 4]);
    check(c.center(), [0.0, 0.5, 1.0, 0.0], 1);
    let c = vs(
        "vs_2_0",
        "mov r0, c2; sincos r0.xy, c0.x, c3, c4; mov oT0, r0",
    )
    .vc(0, [0.5; 4])
    .vc(2, [0.1, 0.2, 0.3, 0.4]);
    check(c.center(), [0.5f32.cos(), 0.5f32.sin(), 0.3, 0.4], 1);
    let c = Case::pair(
        "vs_3_0; dcl_position v0; dcl_position o0; dcl_texcoord0 o1
         mov o0, v0; mov r0, c2; sincos r0.x, c0.x; mov o1, r0",
        "ps_3_0; dcl_texcoord0 v0; mov oC0, v0",
    )
    .vc(0, [0.5; 4])
    .vc(2, [0.1, 0.2, 0.3, 0.4]);
    check(c.center(), [0.5f32.cos(), 0.2, 0.3, 0.4], 1);
}

#[test]
fn color_outputs_saturate_and_unwritten_outputs_are_zero() {
    vmmate_gpulock::gpu_test_guard!();
    let c = Case::pair(
        "vs_2_0; dcl_position v0; mov oPos, v0; mov oD0, c0",
        "ps_2_0; dcl v0; def c0, 0.5, 0.5, 0.5, 0.5; mul r0, v0, c0; mov oC0, r0",
    )
    .vc(0, [2.0, -1.0, 0.5, 1.0]);
    check(c.center(), [0.5, 0.0, 0.25, 0.5], 1);
    let c = Case::pair(
        "vs_2_0; dcl_position v0; mov oPos, v0",
        "ps_2_0; dcl v1; dcl t3; def c0, 0.25, 0.25, 0.25, 0.25
         add r0, v1, t3; add r0, r0, c0; mov oC0, r0",
    );
    check(c.center(), [0.25; 4], 1);
}

#[test]
fn position_transform_vs1() {
    vmmate_gpulock::gpu_test_guard!();
    // scale the quad by 0.5: only the middle 8x8 pixels are covered
    let c = Case::pair(
        "vs_1_1; dcl_position v0; m4x4 oPos, v0, c0; mov oD0, c4",
        "ps_1_1; mov r0, v0",
    )
    .vc(0, [0.5, 0.0, 0.0, 0.0])
    .vc(1, [0.0, 0.5, 0.0, 0.0])
    .vc(2, [0.0, 0.0, 1.0, 0.0])
    .vc(3, [0.0, 0.0, 0.0, 1.0])
    .vc(4, [0.0, 1.0, 0.0, 1.0]);
    let img = c.run();
    check(img.px(8, 8), [0.0, 1.0, 0.0, 1.0], 1);
    check(img.px(4, 4), [0.0, 1.0, 0.0, 1.0], 1);
    check(img.px(3, 3), [0.0, 0.0, 0.0, 1.0], 1);
    check(img.px(12, 12), [0.0, 0.0, 0.0, 1.0], 1);
}

#[test]
fn vs3_linkage_by_semantic_and_half_pixel_centres() {
    vmmate_gpulock::gpu_test_guard!();
    let mut c = Case::pair(
        "vs_3_0; dcl_position v0; dcl_texcoord0 v1; dcl_texcoord0 o3; dcl_position o0
         mov o0, v0; mov o3, v1",
        "ps_3_0; dcl_texcoord0 v5; mov oC0, v5",
    );
    c.tc0 = UV;
    let img = c.run();
    // D3D9 pixel centres are integers: pixel 8 sits at u = 8 / 16
    check(img.px(8, 8), [0.5, 0.5, 0.0, 1.0], 1);
    check(img.px(0, 4), [0.0, 0.25, 0.0, 1.0], 1);
}

#[test]
fn vs3_extra_and_packed_outputs() {
    vmmate_gpulock::gpu_test_guard!();
    // the pixel shader reads TEXCOORD5, which the vertex shader does not write
    let mut c = Case::pair(
        "vs_3_0; dcl_position v0; dcl_position o0; mov o0, v0",
        "ps_3_0; dcl_texcoord5 v0; def c0, 0.25, 0.25, 0.25, 0.25; add oC0, v0, c0",
    );
    c.vsv = VsVariant {
        extra_outputs: vec![Semantic::new(usage::TEXCOORD, 5)],
        ..VsVariant::default()
    };
    check(c.center(), [0.25; 4], 1);
    // two semantics packed into one register on both sides
    let c = Case::pair(
        "vs_3_0; dcl_position v0; dcl_position o0; dcl_texcoord0 o1.xy; dcl_texcoord1 o1.zw
         mov o0, v0; mov o1, c0",
        "ps_3_0; dcl_texcoord1 v2.zw; dcl_texcoord0 v2.xy; mov oC0, v2",
    )
    .vc(0, [0.1, 0.2, 0.3, 0.4]);
    check(c.center(), [0.1, 0.2, 0.3, 0.4], 1);
}

#[test]
fn zero_sources_stay_finite() {
    vmmate_gpulock::gpu_test_guard!();
    let c = vs(
        "vs_2_0",
        "rsq r0.x, c0.x; rcp r0.y, c0.x; log r0.z, c0.x; logp r0.w, c0.x
         mad oT0, r0, c0.x, c0.w",
    )
    .vc(0, [0.0, 0.0, 0.0, 0.5]);
    check(c.center(), [0.5, 0.5, 0.5, 0.5], 1);
    let c = vs(
        "vs_2_0",
        "rsq r0.x, c0.x; min r0.x, r0.x, c1.x
         rcp r0.y, c0.x; min r0.y, r0.y, c1.x
         log r0.z, c0.x; max r0.z, r0.z, c1.y; mad r0.z, r0.z, c1.z, c1.w
         mov r0.w, c1.x
         mov oT0, r0",
    )
    .vc(0, [0.0; 4])
    .vc(1, [1.0, -1.0, 0.5, 0.75]);
    check(c.center(), [1.0, 1.0, 0.25, 1.0], 1);
    // vs_1_1 logp(0) = (-FLT_MAX, 1, -FLT_MAX, 1): finite and mapped into range
    let c = vs("vs_1_1", "logp r0, c0.x; mad oT0, r0, c0.x, c0.w").vc(0, [0.0, 0.0, 0.0, 0.5]);
    check(c.center(), [0.5, 0.5, 0.5, 0.5], 1);
    let c = vs(
        "vs_1_1",
        "logp r0, c0.x; max r0, r0, c1; mad oT0, r0, c2, c3",
    )
    .vc(0, [0.0; 4])
    .vc(1, [-1.0; 4])
    .vc(2, [0.25; 4])
    .vc(3, [0.5; 4]);
    check(c.center(), [0.25, 0.75, 0.25, 0.75], 1);
}

#[test]
fn normalize_of_a_zero_vector_keeps_the_vertex() {
    vmmate_gpulock::gpu_test_guard!();
    // Shape of Orbiter's OrthoVS: d + (-d) = 0, 2D dot (mul/add) + rsq + mul,
    // scaled, multiplied by a zero side factor, added to oPos.xy.
    let mut c = Case::pair(
        "vs_2_0
         dcl_position v0
         add r0.xy, c0, c1
         mul r1.xy, r0, r0
         add r1.x, r1.x, r1.y
         rsq r1.x, r1.x
         mul r0.xy, r0, r1.x
         mul r0.xy, r0, c2.x
         mul r0.xy, r0, c2.y
         add oPos.xy, v0, r0
         mov oPos.zw, v0",
        "ps_2_0; def c0, 0.1, 0.8, 0.2, 1.0; mov oC0, c0",
    )
    .vc(0, [0.6, 0.8, 0.0, 0.0])
    .vc(1, [-0.6, -0.8, 0.0, 0.0])
    .vc(2, [2.0, 0.0, 0.0, 0.0]);
    c.clear = [0.8, 0.1, 0.1, 1.0];
    check(c.center(), [0.1, 0.8, 0.2, 1.0], 1);
    // a literal scale, which fast math could regroup into FLT_MAX * 2
    let mut c = Case::pair(
        "vs_2_0
         def c2, 2.0, 0.0, 0.0, 0.0
         dcl_position v0
         add r0.xy, c0, c1
         mul r1.xy, r0, r0
         add r1.x, r1.x, r1.y
         rsq r1.x, r1.x
         mul r0.xy, r0, r1.x
         mul r0.xy, r0, c2.x
         add oPos.xy, v0, r0
         mov oPos.zw, v0",
        "ps_2_0; def c0, 0.1, 0.8, 0.2, 1.0; mov oC0, c0",
    )
    .vc(0, [0.6, 0.8, 0.0, 0.0])
    .vc(1, [-0.6, -0.8, 0.0, 0.0]);
    c.clear = [0.8, 0.1, 0.1, 1.0];
    check(c.center(), [0.1, 0.8, 0.2, 1.0], 1);
}
