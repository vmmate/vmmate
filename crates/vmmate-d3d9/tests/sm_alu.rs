//! Translated D3D9 pixel-shader arithmetic, drawn on the Metal executor: each case
//! writes known values to oC0 and checks the centre pixel (tolerance 1 level).
#![cfg(target_os = "macos")]

mod common;
mod sm_common;

use sm_common::draw::*;

fn ps(src: &str) -> Case {
    Case::ps(src)
}

#[test]
fn mov_add_sub_mul_mad() {
    vmmate_gpulock::gpu_test_guard!();
    let a = [0.5, 0.75, 0.25, 1.0];
    let defs = "def c1, 0.25, 0.5, 0.125, 0.5; def c2, 0.1, 0.1, 0.1, 0.1";
    check(ps("ps_2_0; mov oC0, c0").c(0, a).center(), a, 1);
    let run = |op: &str| {
        ps(&format!("ps_2_0; {defs}; {op}; mov oC0, r0"))
            .c(0, a)
            .center()
    };
    check(run("add r0, c0, c1"), [0.75, 1.0, 0.375, 1.0], 1);
    check(run("sub r0, c0, c1"), [0.25, 0.25, 0.125, 0.5], 1);
    check(run("mul r0, c0, c1"), [0.125, 0.375, 0.03125, 0.5], 1);
    check(run("mad r0, c0, c1, c2"), [0.225, 0.475, 0.13125, 0.6], 1);
}

#[test]
fn scalar_ops_use_the_w_lane_and_d3d9_rules() {
    vmmate_gpulock::gpu_test_guard!();
    // rcp of an unswizzled source reads .w
    let c = ps("ps_2_0; def c1, 4, 2, 8, 1.25
        rcp r0.x, c1.x; rcp r0.y, c1; rcp r0.z, c1.z; rcp r0.w, c1.y; mov oC0, r0");
    check(c.center(), [0.25, 0.8, 0.125, 0.5], 1);
    // rsq of |x|
    let c = ps("ps_2_0; def c1, -4, 16, -64, 1
        rsq r0.x, c1.x; rsq r0.y, c1.y; rsq r0.z, c1.z; rsq r0.w, c1.w; mov oC0, r0");
    check(c.center(), [0.5, 0.25, 0.125, 1.0], 1);
    // exp: 2^x
    let c = ps("ps_2_0; def c1, -1, -2, 0, -3
        exp r0.x, c1.x; exp r0.y, c1.y; exp r0.z, c1.z; exp r0.w, c1.w; mov oC0, r0");
    check(c.center(), [0.5, 0.25, 1.0, 0.125], 1);
    // log2(|x|), scaled into range: 0.25 * log + 0.25
    let c = ps(
        "ps_2_0; def c1, 8, 0.5, -2, 1; def c2, 0.25, 0.25, 0.25, 0.25
        log r0.x, c1.x; log r0.y, c1.y; log r0.z, c1.z; log r0.w, c1.w
        mad r0, r0, c2, c2; mov oC0, r0",
    );
    check(c.center(), [1.0, 0.0, 0.5, 0.25], 1);
    // pow(|x|, y)
    let c = ps("ps_2_0; def c1, -0.5, 0.25, 4, 1; def c2, 2, 0.5, -1, 7
        pow r0.x, c1.x, c2.x; pow r0.y, c1.y, c2.y; pow r0.z, c1.z, c2.z; pow r0.w, c1.w, c2.w
        mov oC0, r0");
    check(c.center(), [0.25, 0.5, 0.25, 1.0], 1);
}

#[test]
fn frc_min_max_abs() {
    vmmate_gpulock::gpu_test_guard!();
    let c = ps("ps_2_0; def c1, 1.25, -0.25, 2.5, 0.125; frc r0, c1; mov oC0, r0");
    check(c.center(), [0.25, 0.75, 0.5, 0.125], 1);
    let c = ps(
        "ps_2_0; def c1, 0.2, 0.8, 0.4, 0.6; def c2, 0.5, 0.5, 0.5, 0.5
        min r0.xy, c1, c2; max r0.zw, c1, c2; mov oC0, r0",
    );
    check(c.center(), [0.2, 0.5, 0.5, 0.6], 1);
    let c = ps("ps_2_0; def c1, -0.2, 0.4, -0.6, -1; abs r0, c1; mov oC0, r0");
    check(c.center(), [0.2, 0.4, 0.6, 1.0], 1);
}

#[test]
fn dot_products_lrp_cmp() {
    vmmate_gpulock::gpu_test_guard!();
    let c = ps(
        "ps_2_0; def c1, 0.5, 0.25, 0.25, 2; def c2, 0.5, 0.5, 1, 0.1
        dp3 r0.x, c1, c2; dp4 r0.y, c1, c2; dp2add r0.z, c1, c2, c2.w; mov r0.w, c2.w
        mov oC0, r0",
    );
    // dp3 = .25 + .125 + .25 = .625; dp4 = .625 + .2 = .825; dp2add = .375 + .1
    check(c.center(), [0.625, 0.825, 0.475, 0.1], 1);
    let c = ps(
        "ps_2_0; def c1, 0, 0.25, 0.5, 1; def c2, 1, 1, 1, 1; def c3, 0.2, 0.2, 0.2, 0.2
        lrp r0, c1, c2, c3; mov oC0, r0",
    );
    check(c.center(), [0.2, 0.4, 0.6, 1.0], 1);
    let c = ps(
        "ps_2_0; def c1, -1, 0, 1, -0.5; def c2, 0.9, 0.9, 0.9, 0.9; def c3, 0.3, 0.3, 0.3, 0.3
        cmp r0, c1, c2, c3; mov oC0, r0",
    );
    check(c.center(), [0.3, 0.9, 0.9, 0.3], 1);
}

#[test]
fn nrm_crs_sincos() {
    vmmate_gpulock::gpu_test_guard!();
    let c = ps("ps_2_0; def c1, 3, 0, 4, 2; nrm r0, c1; mov oC0, r0");
    check(c.center(), [0.6, 0.0, 0.8, 0.4], 1);
    // (0.5, 0.25, 0) x (0, 0.5, 0.5) = (0.125, -0.25, 0.25), + 0.5
    let c = ps(
        "ps_2_0; def c1, 0.5, 0.25, 0, 0; def c2, 0, 0.5, 0.5, 0; def c3, 0.5, 0.5, 0.5, 1
        mov r0, c3; crs r1.xyz, c1, c2; add r0.xyz, r1, c3; mov oC0, r0",
    );
    check(c.center(), [0.625, 0.25, 0.75, 1.0], 1);
    // ps_2_0 sincos takes the D3DSINCOSCONST registers; x = cos, y = sin
    let c = ps("ps_2_0; def c1, 1, 0, 0, 0; def c2, 0.1, 0.2, 0.3, 0.4
        def c3, -1.5500992e-006, -2.1701389e-005, 0.0026041667, 0.00026041668
        def c4, -0.020833334, -0.12500000, 1, 0.5
        mov r0, c2; sincos r0.xy, c1.x, c3, c4; mov oC0, r0");
    check(c.center(), [1f32.cos(), 1f32.sin(), 0.3, 0.4], 1);
    // write mask: only sin
    let c = ps("ps_3_0; def c1, 1, 0, 0, 0; def c2, 0.1, 0.2, 0.3, 0.4
        mov r0, c2; sincos r0.y, c1.x; mov oC0, r0");
    check(c.center(), [0.1, 1f32.sin(), 0.3, 0.4], 1);
}

#[test]
fn derivatives() {
    vmmate_gpulock::gpu_test_guard!();
    // texcoord 0..1 across 16 pixels: d/dx u = 1/16
    let c = ps("ps_2_x; dcl t0.xy; def c1, 16, 16, 0, 1
        dsx r0, t0; dsy r1, t0; mov r0.y, r1.y; mul r0, r0, c1; mov r0.w, c1.w; mov oC0, r0");
    check(c.center(), [1.0, 1.0, 0.0, 1.0], 2);
}

#[test]
fn neg_abs_saturate() {
    vmmate_gpulock::gpu_test_guard!();
    let c = ps("ps_3_0; def c1, -0.25, 0.5, -0.75, -1; def c2, 1, 1, 1, 1
        add r0, -c1, c1_abs; mul r0, r0, c2; mov r0.w, -c1_abs.y; add r0.w, r0.w, c2.w
        mov oC0, r0");
    // -c1 + |c1| = (.5, 0, 1.5 -> 1, 2 -> 1); w = 1 - .5
    check(c.center(), [0.5, 0.0, 1.0, 0.5], 1);
    // _sat on an intermediate
    let c = ps(
        "ps_2_0; def c1, 0.75, -0.5, 0.25, 1; def c2, 0.5, 0.5, 0.5, 0.5
        add_sat r1, c1, c1; mul r0, r1, c2; mov oC0, r0",
    );
    check(c.center(), [0.5, 0.0, 0.25, 0.5], 1);
}

/// ps_1_x source modifiers (bias, bx2, complement, x2 and their negations), applied to
/// (0.25, 0.5, 0.75, 0) and offset by 0.5.
#[test]
fn ps1_source_modifiers() {
    vmmate_gpulock::gpu_test_guard!();
    let x = [0.25f32, 0.5, 0.75, 0.0];
    type Case1 = (&'static str, fn(f32) -> f32);
    let cases: [Case1; 9] = [
        ("c0", |v| v),
        ("-c0", |v| -v),
        ("c0_bias", |v| v - 0.5),
        ("-c0_bias", |v| 0.5 - v),
        ("c0_bx2", |v| 2.0 * v - 1.0),
        ("-c0_bx2", |v| 1.0 - 2.0 * v),
        ("1-c0", |v| 1.0 - v),
        ("c0_x2", |v| 2.0 * v),
        ("-c0_x2", |v| -2.0 * v),
    ];
    for (s, f) in cases {
        let c = ps(&format!(
            "ps_1_4; def c1, 0.5, 0.5, 0.5, 0.5; add r0, {s}, c1"
        ))
        .c(0, [0.25, 0.5, 0.75, 0.0]);
        check(c.center(), x.map(|v| f(v) + 0.5), 1);
    }
    // the same on a temp (not folded at translation time)
    let c = ps("ps_1_4; def c1, 0.5, 0.5, 0.5, 0.5; mov r1, c0; add r0, r1_bx2, c1")
        .c(0, [0.25, 0.5, 0.75, 0.0]);
    check(c.center(), x.map(|v| 2.0 * v - 0.5), 1);
}

#[test]
fn ps1_shifts_and_constant_clamp() {
    vmmate_gpulock::gpu_test_guard!();
    let c0 = [0.25, 0.125, 0.5, 0.2];
    let run = |op: &str| {
        ps(&format!("ps_1_1; def c1, 1, 1, 1, 1; {op}"))
            .c(0, c0)
            .center()
    };
    check(run("mul_x2 r0, c0, c1"), [0.5, 0.25, 1.0, 0.4], 1);
    check(run("mul_x4 r0, c0, c1"), [1.0, 0.5, 1.0, 0.8], 1);
    check(run("mul_d2 r0, c0, c1"), [0.125, 0.0625, 0.25, 0.1], 1);
    // ps_1_x constants are clamped to [-1, 1]
    let c = ps("ps_1_1; def c1, 0.5, 0.5, 0.5, 0.5; mul r0, c0, c1").c(0, [2.0, 0.4, 0.5, 1.5]);
    check(c.center(), [0.5, 0.2, 0.25, 0.5], 1);
    // r0 is the output, saturated
    let c = ps("ps_1_1; def c1, 1, 1, 1, 1; add r0, c1, c1");
    check(c.center(), [1.0, 1.0, 1.0, 1.0], 1);
}

#[test]
fn ps1_cnd_and_coissue() {
    vmmate_gpulock::gpu_test_guard!();
    // ps_1_1: cnd selects on r0.a > 0.5
    let src = "ps_1_1; def c0, 0.2, 0.4, 0.6, 0.8; def c1, 0.9, 0.7, 0.5, 0.3
        mov r0, c2; cnd r0, r0.a, c0, c1";
    check(
        ps(src).c(2, [0.0, 0.0, 0.0, 0.6]).center(),
        [0.2, 0.4, 0.6, 0.8],
        1,
    );
    check(
        ps(src).c(2, [0.0, 0.0, 0.0, 0.4]).center(),
        [0.9, 0.7, 0.5, 0.3],
        1,
    );
    // ps_1_4: per component
    let c = ps(
        "ps_1_4; def c0, 0.2, 0.4, 0.6, 0.8; def c1, 0.9, 0.7, 0.5, 0.3
        def c2, 0.6, 0.4, 0.6, 0.4; cnd r0, c2, c0, c1",
    );
    check(c.center(), [0.2, 0.7, 0.6, 0.3], 1);
    // co-issued color/alpha pair
    let c = ps(
        "ps_1_1; def c0, 0.5, 0.5, 0.5, 0.5; def c1, 0.4, 0.6, 0.8, 1
        mul r0.rgb, c0, c1
        +add r0.a, c1, c0",
    );
    check(c.center(), [0.2, 0.3, 0.4, 1.0], 1);
}

#[test]
fn zero_sources_stay_finite() {
    vmmate_gpulock::gpu_test_guard!();
    // 0 * {rsq, rcp, log, logp}(0) + 0.5 = 0.5 (infinity would produce NaN -> 0)
    let c = ps("ps_2_0
        rsq r0.x, c0.x; rcp r0.y, c0.y; log r0.z, c0.x; logp r0.w, c0.x
        mad r0, r0, c0.x, c0.w
        mov oC0, r0")
    .c(0, [0.0, -0.0, 0.0, 0.5]);
    check(c.center(), [0.5, 0.5, 0.5, 0.5], 1);
    // rsq(0) and rcp(0) are large and positive; log(0) is large and negative
    let c = ps("ps_3_0
        rsq r0.x, c0.x; min r0.x, r0.x, c1.x
        rcp r0.y, c0.x; min r0.y, r0.y, c1.x
        log r0.z, c0.x; max r0.z, r0.z, c1.y; mad r0.z, r0.z, c1.z, c1.w
        mov r0.w, c1.x
        mov oC0, r0")
    .c(0, [0.0; 4])
    .c(1, [1.0, -1.0, 0.5, 0.75]);
    check(c.center(), [1.0, 1.0, 0.25, 1.0], 1);
    // _sat on zero sources gives 1, and in-place rcp r0.x, r0.x preserves its source
    let c = ps("ps_2_0
        mov r0, c0
        rcp r0.x, r0.x; mul r0.x, r0.x, c0.x; add r0.x, r0.x, c1.x
        rcp_sat r0.y, c0.x
        rsq_sat r0.z, c0.x
        mov r0.w, c0.y; rcp r0.w, r0.w
        mov oC0, r0")
    .c(0, [0.0, 4.0, 0.0, 0.0])
    .c(1, [0.5, 0.0, 0.0, 0.0]);
    check(c.center(), [0.5, 1.0, 1.0, 0.25], 1);
    // pow(0, 0) = 1, pow(0, 2) = 0 (offset so NaN -> 0 is distinguishable)
    let c = ps("ps_2_0
        pow r0.x, c0.x, c0.x
        pow r0.y, c0.x, c0.y; add r0.y, r0.y, c0.z
        pow r0.z, c0.w, c0.y
        mov r0.w, c0.z
        mov oC0, r0")
    .c(0, [0.0, 2.0, 0.25, 0.5]);
    check(c.center(), [1.0, 0.25, 0.25, 0.25], 1);
    // non-zero values unchanged
    let c = ps("ps_2_0
        rcp r0.x, c0.x
        rcp r0.y, c0.y; add r0.y, r0.y, c1.x
        rsq r0.z, c0.z
        log r0.w, c0.w; mad r0.w, r0.w, c1.y, c1.y
        mov oC0, r0")
    .c(0, [4.0, -4.0, 16.0, 2.0])
    .c(1, [1.0, 0.25, 0.0, 0.0]);
    check(c.center(), [0.25, 0.75, 0.25, 0.5], 1);
}
