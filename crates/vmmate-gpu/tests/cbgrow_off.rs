//! CB-PAD kill switch: with `VMMATE_GPU_CB_GROW=0` a constant buffer bound shorter than its
//! shader reads is sent as a padded copy at every bind and never grown (main's path), with
//! the same pixels as tests/cbgrow.rs.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data};

/// ps_4_0 declaring cb0 with `vec4s` float4s: o0 = v1 + cb0[`at`].
fn ps_reading(vec4s: u32, at: u32) -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0400_0059, 0x0020_8e46, 0, vec4s,
        0x0800_0000, 0x0010_20f2, 0, 0x0010_1e46, 1, 0x0020_8e46, 0, at,
        0x0100_003e,
    ]);
    container(&[
        (
            b"ISGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"OSGN", signature(&[("SV_Target", 0, SV_TARGET, 0, 0xf)])),
        (b"SHDR", prog),
    ])
}

fn frame_with(rig: &mut Rig, ps: u32, cb: Cmd<'_>) -> [u8; 4] {
    let zeros = [0u8; 16];
    let mut cmds = frame_cmds(&zeros);
    cmds[1] = Cmd::SetState {
        state: PipelineState { ps, ..state() },
    };
    cmds[5] = cb;
    let before = rig.frames.len();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames[before].px(8, 8)
}

#[test]
fn switch_off_pads_at_every_bind_and_never_grows() {
    vmmate_gpulock::gpu_test_guard!();
    // SAFETY: the only test of this binary, before any thread reads the environment.
    unsafe { std::env::set_var("VMMATE_GPU_CB_GROW", "0") };
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let short = floats(&[0.4, 0.0, -0.3, 0.0, 9.0, 9.0, 9.0, 9.0]);
    let (first, last) = (ps_reading(300, 0), ps_reading(300, 299));
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: 70,
            desc: BufferDesc {
                size: 32,
                bind_flags: 4,
                ..Default::default()
            },
            init: Data::Inline(&short),
        },
        Cmd::CreateShader {
            id: 71,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&first),
        },
        Cmd::CreateShader {
            id: 72,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&last),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let (b_first, b_zero) = (floats(&[0.4, 0.0, -0.3, 0.0]), floats(&[0.0; 4]));
    let want_first = frame_with(
        &mut rig,
        PS,
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &b_first,
        },
    );
    let want_zero = frame_with(
        &mut rig,
        PS,
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &b_zero,
        },
    );
    let cb = Cmd::SetConstantBuffer {
        stage: ShaderStage::Pixel,
        slot: 0,
        buffer: 70,
        offset: 0,
        size: 0,
    };
    let before = rig.stats();
    assert_eq!(frame_with(&mut rig, 71, cb), want_first);
    assert_eq!(frame_with(&mut rig, 72, cb), want_zero);
    assert_eq!(frame_with(&mut rig, 71, cb), want_first);
    let s = rig.stats();
    assert_eq!(
        s.cb_pad_binds - before.cb_pad_binds,
        3,
        "a padded copy per bind"
    );
    assert_eq!(s.cb_grows, 0, "never grown");
}
