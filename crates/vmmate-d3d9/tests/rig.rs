//! The pixel-test rig itself works: a hand-assembled pass-through pair draws a colored
//! full-viewport quad on the Metal executor.
#![cfg(target_os = "macos")]

mod common;

use common::*;
use vmmate_dxbc::ShaderKind;
use vmmate_dxbc::asm::*;

fn passthrough_vs() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Vertex, 5, 0);
    a.ins("mov", &[o(0, "xyzw"), v(0, "xyzw")])
        .ins("mov", &[o(1, "xyzw"), v(1, "xyzw")])
        .ins("ret", &[]);
    shader(
        &[
            Sig::f("POSITION", 0, 0, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
        ],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
        ],
        &a,
    )
}

fn passthrough_ps() -> Vec<u8> {
    let mut a = Asm::new(ShaderKind::Pixel, 5, 0);
    a.ins("mov", &[o(0, "xyzw"), v(1, "xyzw")]).ins("ret", &[]);
    shader(
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
        ],
        &[Sig::f("SV_Target", 0, sv::TARGET, 0, 0xf)],
        &a,
    )
}

#[test]
fn rig_draws_a_quad() {
    vmmate_gpulock::gpu_test_guard!();
    let c = [0.2, 0.4, 0.6, 1.0];
    let (img, errors) = Draw::new(passthrough_vs(), passthrough_ps())
        .quad(&[("COLOR", 0, [c; 4])])
        .run();
    assert_eq!(errors, vec![]);
    assert_eq!(img.width, 16);
    for (x, y) in [(0, 0), (8, 8), (15, 15)] {
        assert!(
            near(img.px(x, y), unorm(c), 1),
            "({x},{y}) {:?} {:?}",
            img.px(x, y),
            &img.pixels[..64]
        );
    }
}
