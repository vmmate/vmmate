//! Translated ps_1_x texture-addressing instructions drawn on the Metal executor.
#![cfg(target_os = "macos")]

mod common;
mod sm_common;

use sm_common::draw::*;
use vmmate_d3d9::abi::{PsVariant, ps_vmm};
use vmmate_d3d9::sm;

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const WHITE: [u8; 4] = [255, 255, 255, 255];

fn f(c: [u8; 4]) -> [f32; 4] {
    c.map(|v| f32::from(v) / 255.0)
}

/// 2x2: red, green / blue, white at `slot`.
fn quads(slot: u32) -> common::Tex {
    rgba_tex(slot, 2, 2, &[RED, GREEN, BLUE, WHITE])
}

/// oT0 = TEXCOORD0, oT1..oT3 = c1..c3 (constant rows for the matrix ops).
const ROWS_VS: &str = "vs_2_0; dcl_position v0; dcl_texcoord0 v1; dcl_color0 v3
    mov oPos, v0; mov oT0, v1; mov oT1, c1; mov oT2, c2; mov oT3, c3; mov oD0, v3";

fn rows(ps: &str) -> Case {
    Case::pair(ROWS_VS, ps)
}

#[test]
fn tex_texcoord_texkill() {
    vmmate_gpulock::gpu_test_guard!();
    let img = Case::ps("ps_1_1; tex t0; mul r0, t0, v0")
        .tex(quads(0))
        .run();
    check(img.px(2, 2), f(RED), 1);
    check(img.px(13, 13), f(WHITE), 1);
    // texcoord: (u, v, w, 1) clamped
    let c = Case::ps("ps_1_1; texcoord t0; mov r0, t0");
    check(c.center(), [0.5, 0.5, 0.0, 1.0], 1);
    // texkill on texture coordinate set 1 (x < 0 on the left half)
    let mut c = Case::ps("ps_1_1; def c0, 0, 1, 0, 1; texkill t1; mov r0, c0");
    c.tc1 = UV.map(|v| [v[0] - 0.5, 0.0, 0.0, 1.0]);
    let img = c.run();
    check(img.px(2, 8), [0.0, 0.0, 0.0, 1.0], 0);
    check(img.px(13, 8), [0.0, 1.0, 0.0, 1.0], 0);
}

#[test]
fn texbem_and_texbeml() {
    vmmate_gpulock::gpu_test_guard!();
    // stage 0: du = 0.25 everywhere; stage 1: four columns
    let cols = rgba_tex(1, 4, 1, &[RED, GREEN, BLUE, WHITE]);
    let bump = rgba_tex(0, 1, 1, &[[64, 0, 255, 255]]);
    let mut c = Case::ps("ps_1_1; tex t0; texbem t1, t0; mov r0, t1")
        .tex(bump)
        .tex(cols);
    c.tc1 = UV;
    c.ps_vmm
        .push((ps_vmm::BUMP_MATRIX + 1, [1.0, 0.0, 0.0, 1.0]));
    let img = c.run();
    // u = 2/16 + 0.25 -> column 1
    check(img.px(2, 8), f(GREEN), 1);
    check(img.px(6, 8), f(BLUE), 1);
    // luminance: b * 0.5 + 0
    let bump = rgba_tex(0, 1, 1, &[[64, 0, 255, 255]]);
    let cols = rgba_tex(1, 4, 1, &[RED, GREEN, BLUE, WHITE]);
    let mut c = Case::ps("ps_1_1; tex t0; texbeml t1, t0; mov r0, t1")
        .tex(bump)
        .tex(cols);
    c.tc1 = UV;
    c.ps_vmm
        .push((ps_vmm::BUMP_MATRIX + 1, [1.0, 0.0, 0.0, 1.0]));
    c.ps_vmm
        .push((ps_vmm::BUMP_LUMINANCE + 1, [0.5, 0.0, 0.0, 0.0]));
    check(c.run().px(2, 8), [0.0, 0.5, 0.0, 0.5], 1);
}

#[test]
fn texreg2ar_gb() {
    vmmate_gpulock::gpu_test_guard!();
    let src = [191, 191, 64, 64];
    let run = |op: &str| {
        let mut c = Case::ps(&format!("ps_1_1; tex t0; {op} t1, t0; mov r0, t1"))
            .tex(rgba_tex(0, 1, 1, &[src]))
            .tex(quads(1));
        c.tc1 = UV;
        c.center()
    };
    // (a, r) = (0.25, 0.75): bottom-left; (g, b) = (0.75, 0.25): top-right
    check(run("texreg2ar"), f(BLUE), 1);
    check(run("texreg2gb"), f(GREEN), 1);
}

#[test]
fn texm3x2_texm3x3_texdp3() {
    vmmate_gpulock::gpu_test_guard!();
    let t0 = || rgba_tex(0, 1, 1, &[[64, 191, 128, 255]]);
    let id = |c: Case| {
        c.vc(1, [1.0, 0.0, 0.0, 0.0])
            .vc(2, [0.0, 1.0, 0.0, 0.0])
            .vc(3, [0.0, 0.0, 1.0, 0.0])
    };
    // (t0.r, t0.g) = (0.25, 0.75): bottom-left of stage 2
    let c = id(rows(
        "ps_1_1; tex t0; texm3x2pad t1, t0; texm3x2tex t2, t0; mov r0, t2",
    ))
    .tex(t0())
    .tex(quads(2));
    check(c.center(), f(BLUE), 1);
    // texm3x3: (dot rows, 1)
    let c = id(rows(
        "ps_1_2; tex t0; texm3x3pad t1, t0; texm3x3pad t2, t0; texm3x3 t3, t0; mov r0, t3",
    ))
    .tex(t0());
    check(
        c.center(),
        [64.0 / 255.0, 191.0 / 255.0, 128.0 / 255.0, 1.0],
        1,
    );
    // texm3x3tex on a 2D texture samples (x, y)
    let c = id(rows(
        "ps_1_1; tex t0; texm3x3pad t1, t0; texm3x3pad t2, t0; texm3x3tex t3, t0; mov r0, t3",
    ))
    .tex(t0())
    .tex(quads(3));
    check(c.center(), f(BLUE), 1);
    // texdp3tex: u = dot(row1, t0) = 0.75 (green lane), v = 0 -> top-right
    let c = rows("ps_1_2; tex t0; texdp3tex t1, t0; mov r0, t1")
        .vc(1, [0.0, 1.0, 0.0, 0.0])
        .tex(t0())
        .tex(quads(1));
    check(c.center(), f(GREEN), 1);
    let c = rows("ps_1_2; tex t0; texdp3 t1, t0; mov r0, t1")
        .vc(1, [0.0, 1.0, 0.0, 0.0])
        .tex(t0());
    check(c.center(), [191.0 / 255.0; 4], 1);
}

#[test]
fn ps14_texld_texcrd_bem_phase() {
    vmmate_gpulock::gpu_test_guard!();
    let img = Case::ps("ps_1_4; texld r0, t0").tex(quads(0)).run();
    check(img.px(2, 2), f(RED), 1);
    check(img.px(13, 13), f(WHITE), 1);
    // projective: coordinates 0..2 with w = 2
    let mut c = Case::ps("ps_1_4; texld r0, t0_dw.xyw").tex(quads(0));
    c.tc0 = UV.map(|v| [v[0] * 2.0, v[1] * 2.0, 0.0, 2.0]);
    let img = c.run();
    check(img.px(2, 2), f(RED), 1);
    check(img.px(13, 13), f(WHITE), 1);
    let c =
        Case::ps("ps_1_4; def c0, 0, 0, 0, 1; texcrd r1.rgb, t0; mov r0, c0; add r0.rgb, r0, r1");
    check(c.center(), [0.5, 0.5, 0.0, 1.0], 1);
    // bem (stage 1 matrix = identity), then a dependent read in phase 2
    let mut c = Case::ps(
        "ps_1_4; def c0, 0.5, 0.25, 0, 0; def c1, 0.25, 0, 0, 0
         bem r1.rg, c0, c1; phase; texld r1, r1; mov r0, r1",
    )
    .tex(quads(1));
    c.ps_vmm
        .push((ps_vmm::BUMP_MATRIX + 1, [1.0, 0.0, 0.0, 1.0]));
    check(c.center(), f(GREEN), 1);
}

#[test]
fn depth_and_reflection_ops_translate() {
    vmmate_gpulock::gpu_test_guard!();
    for (src, depth) in [
        (
            "ps_1_4; def c0, 0.5, 1, 0, 0; mov r5, c0; texdepth r5; mov r0, c0",
            true,
        ),
        (
            "ps_1_3; tex t0; texm3x2pad t1, t0; texm3x2depth t2, t0; mov r0, t0",
            true,
        ),
        (
            "ps_1_1; tex t0; texm3x3pad t1, t0; texm3x3pad t2, t0; texm3x3spec t3, t0, c0; mov r0, t3",
            false,
        ),
        (
            "ps_1_1; tex t0; texm3x3pad t1, t0; texm3x3pad t2, t0; texm3x3vspec t3, t0; mov r0, t3",
            false,
        ),
    ] {
        let (_, info) = ps(src, &PsVariant::default());
        assert_eq!(info.depth, depth, "{src}");
    }
    let p = sm::parse(&sm_common::asm(
        "ps_1_1; tex t0; texm3x3pad t1, t0; texm3x3pad t2, t0; texm3x3diff t3, t0; mov r0, t3",
    ))
    .unwrap();
    assert!(matches!(
        sm::translate_ps(&p, &PsVariant::default()),
        Err(sm::Error::Unsupported(_))
    ));
}
