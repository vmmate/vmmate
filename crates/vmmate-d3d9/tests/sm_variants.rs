//! PsVariant: alpha test and pixel fog (vertex, linear, exp, exp2), and flat shading,
//! drawn on the Metal executor.
#![cfg(target_os = "macos")]

mod common;
mod sm_common;

use sm_common::draw::*;
use vmmate_d3d9::abi::{Fog, PsVariant, cmp, ps_vmm};

const CLEAR: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

#[test]
fn alpha_test_functions() {
    vmmate_gpulock::gpu_test_guard!();
    // alpha 0.25 (64 / 255 after quantization) against references 0x80 and 0x40
    let color = [0.0, 1.0, 0.0, 0.25];
    let run = |func: u8, reference: f32| {
        let mut c = Case::ps("ps_2_0; mov oC0, c0").c(0, color);
        c.psv = PsVariant {
            alpha_test: func,
            ..Default::default()
        };
        c.ps_vmm
            .push((ps_vmm::ALPHA_REF, [reference, 0.0, 0.0, 0.0]));
        c.center()
    };
    let (r80, r40) = (128.0 / 255.0, 64.0 / 255.0);
    for (func, reference, pass) in [
        (cmp::NEVER, r80, false),
        (cmp::LESS, r80, true),
        (cmp::LESS, r40, false),
        (cmp::EQUAL, r40, true),
        (cmp::EQUAL, r80, false),
        (cmp::LESSEQUAL, r40, true),
        (cmp::GREATER, r80, false),
        (cmp::GREATER, 32.0 / 255.0, true),
        (cmp::NOTEQUAL, r40, false),
        (cmp::GREATEREQUAL, r40, true),
        (cmp::GREATEREQUAL, r80, false),
        (cmp::ALWAYS, r80, true),
        (0, r80, true),
    ] {
        let got = run(func, reference);
        let want = if pass { color } else { CLEAR };
        assert!(
            common::near(got, common::unorm(want), 1),
            "func {func} ref {reference}: {got:?}"
        );
    }
    // ps_1_x output (r0) is tested too
    let mut c = Case::ps("ps_1_1; mov r0, c0").c(0, color);
    c.psv.alpha_test = cmp::GREATER;
    c.ps_vmm.push((ps_vmm::ALPHA_REF, [r80, 0.0, 0.0, 0.0]));
    check(c.center(), CLEAR, 0);
}

fn fogged(ps: &str, vs: Option<&str>, fog: Fog) -> Case {
    let mut c = match vs {
        Some(v) => Case::pair(v, ps),
        None => Case::ps(ps),
    }
    .c(0, [1.0, 0.0, 0.0, 1.0]);
    c.psv.fog = fog;
    c.ps_vmm.push((ps_vmm::FOG_COLOR, [0.0, 0.0, 1.0, 1.0]));
    // start 0, end 1, density 1
    c.ps_vmm.push((ps_vmm::FOG_PARAMS, [0.0, 1.0, 1.0, 1.0]));
    c
}

fn mix(f: f32) -> [f32; 4] {
    [f, 0.0, 1.0 - f, 1.0]
}

#[test]
fn pixel_fog() {
    vmmate_gpulock::gpu_test_guard!();
    // vertex fog: the vertex shader's oFog
    let c = fogged(
        "ps_1_1; mov r0, c0",
        Some("vs_1_1; dcl_position v0; mov oPos, v0; mov oFog, c0.x"),
        Fog::Vertex,
    )
    .vc(0, [0.25, 0.0, 0.0, 0.0]);
    check(c.center(), mix(0.25), 1);
    // table fog from the depth (the quad is at z = 0.5)
    check(
        fogged("ps_2_0; mov oC0, c0", None, Fog::Linear).center(),
        mix(0.5),
        1,
    );
    check(
        fogged("ps_2_0; mov oC0, c0", None, Fog::Exp).center(),
        mix((-0.5f32).exp()),
        1,
    );
    check(
        fogged("ps_2_0; mov oC0, c0", None, Fog::Exp2).center(),
        mix((-0.25f32).exp()),
        1,
    );
    // never after ps_3_0
    check(
        fogged(
            "ps_3_0; mov oC0, c0",
            Some("vs_3_0; dcl_position v0; dcl_position o0; mov o0, v0"),
            Fog::Linear,
        )
        .center(),
        [1.0, 0.0, 0.0, 1.0],
        1,
    );
}

#[test]
fn flat_colors() {
    vmmate_gpulock::gpu_test_guard!();
    // COLOR0 differs per corner; flat shading takes one vertex's value (the provoking
    // vertex), so the left and right halves of a triangle match
    let mut c = Case::ps("ps_2_0; dcl v0; mov oC0, v0");
    c.col0 = [
        [1.0, 0.0, 0.0, 1.0],
        [0.0, 1.0, 0.0, 1.0],
        [0.0, 0.0, 1.0, 1.0],
        [1.0, 1.0, 1.0, 1.0],
    ];
    c.psv.flat = true;
    let img = c.run();
    let a = img.px(1, 1);
    assert_eq!(a, img.px(6, 1), "flat: constant over the first triangle");
    assert!(
        a == [255, 0, 0, 255] || a == [0, 255, 0, 255] || a == [0, 0, 255, 255],
        "{a:?}"
    );
    c.psv.flat = false;
    let img = c.run();
    assert_ne!(img.px(1, 1), img.px(6, 1), "smooth: interpolated");
}

#[test]
fn shadow_samplers_compare() {
    // a sampler bound to a depth texture compares (texld: z, texldp: z / w), others sample
    let src = "ps_2_0; dcl t0; dcl_2d s0; dcl_2d s1; texld r0, t0, s0; texldp r1, t0, s0; \
               texld r2, t0, s1; add r0, r0, r1; add r0, r0, r2; mov oC0, r0";
    let msl = |shadow: u8| {
        let (dxbc, _) = ps(
            src,
            &PsVariant {
                shadow,
                ..Default::default()
            },
        );
        vmmate_dxbc::msl::translate(&dxbc).unwrap().source
    };
    let on = msl(1);
    assert_eq!(on.matches("sample_compare").count(), 2, "{on}");
    assert!(on.contains("depth2d"), "{on}");
    let off = msl(0);
    assert!(!off.contains("sample_compare"), "{off}");
}
