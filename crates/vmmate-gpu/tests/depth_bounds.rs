//! D3D12 OMSetDepthBounds through the ring (`Ext::DepthBounds`, VMMATE_D3D12_RASTER,
//! docs/designs/d3d12-raster.md): fragments whose stored depth lies outside the range are
//! discarded, the range is reset per pass, and a pass without a depth attachment draws as
//! if the test were off.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const DVS: u32 = 90;
const DLAYOUT: u32 = 91;
const DVB: u32 = 92;
const DEPTH: u32 = 93;
const DSV: u32 = 94;
/// Depth test ALWAYS without writes: only the bounds test can reject.
const ALWAYS: u32 = 95;

const RED_NEAR: u32 = 0; // fullscreen, z 0.25
const GREEN_FAR: u32 = 1; // fullscreen, z 0.75

// BGRA
const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];

fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    if !supported() {
        return rig;
    }
    rig.exec.set_raster(true);
    let tri = |z: f32, rgba: [f32; 4]| -> Vec<f32> {
        [[-1.0, -1.0], [-1.0, 3.0], [3.0, -1.0]]
            .iter()
            .flat_map(|p: &[f32; 2]| [p[0], p[1], z].into_iter().chain(rgba))
            .collect()
    };
    let verts = floats(
        &[
            tri(0.25, [1.0, 0.0, 0.0, 1.0]),
            tri(0.75, [0.0, 1.0, 0.0, 1.0]),
        ]
        .concat(),
    );
    let vs = depth_vertex_shader();
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: DVS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        },
        Cmd::CreateInputLayout {
            id: DLAYOUT,
            elements: List::Slice(&ELEMENTS3),
            signature: Data::Inline(&vs),
        },
        Cmd::CreateBuffer {
            id: DVB,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&verts),
        },
        Cmd::CreateTexture2D {
            id: DEPTH,
            desc: Texture2DDesc {
                bind_flags: 0x40,
                ..tex_desc(44, SIZE, SIZE)
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: DSV,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: DEPTH,
                format: 45,
                dimension: 3,
                ..Default::default()
            },
        },
        Cmd::CreateDepthStencilState {
            id: ALWAYS,
            desc: DepthStencilDesc {
                depth_enable: true,
                depth_write: false,
                depth_func: 8,
                ..Default::default()
            },
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

static DVBS: [VertexBuffer; 1] = [VertexBuffer {
    buffer: DVB,
    stride: 28,
    offset: 0,
}];

/// How a pass of [`frame`] begins and ends.
#[derive(Clone, Copy, PartialEq)]
enum Pass {
    /// Clear colour and depth, present at the end.
    Fresh,
    /// Clear colour and depth, no present (the next pass may continue its encoder).
    Open,
    /// Load colour and depth of the previous `Open` pass (same attachments, so the executor
    /// may merge it into that encoder), present at the end.
    Merged,
}

/// One pass: RED_NEAR with the default state (stores depth 0.25 where there is a depth
/// attachment), then GREEN_FAR with depth test ALWAYS under `bounds` (None: no Ext).
/// Returns the presented centre pixel (None for an `Open` pass).
fn frame(
    rig: &mut Rig,
    with_depth: bool,
    bounds: Option<(f32, f32)>,
    pass: Pass,
) -> Option<[u8; 4]> {
    let zeros = [0u8; 16];
    let load = u8::from(pass != Pass::Merged);
    let colors = [ColorAttachment {
        load: if pass == Pass::Merged {
            LoadAction::Load
        } else {
            COLORS[0].load
        },
        ..COLORS[0]
    }];
    let depth = if with_depth {
        DepthAttachment {
            dsv: DSV,
            depth_load: load.into(),
            clear_depth: 1.0,
            stencil_load: load.into(),
            clear_stencil: 0,
        }
    } else {
        DepthAttachment::default()
    };
    let draw = |tri: u32| Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 3 * tri,
        start_instance: 0,
    };
    let pso = |dss: u32| Cmd::SetState {
        state: PipelineState {
            vs: DVS,
            input_layout: DLAYOUT,
            depth_stencil: dss,
            ..state()
        },
    };
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth,
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&DVBS),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &zeros,
        },
        pso(0),
        draw(RED_NEAR),
        pso(ALWAYS),
    ]);
    if let Some((min, max)) = bounds {
        rig.exec_cmds(&[Ext::DepthBounds { min, max }]);
    }
    rig.exec_cmds(&[draw(GREEN_FAR), Cmd::EndPass]);
    if pass == Pass::Open {
        assert_eq!(rig.take_errors(), vec![]);
        return None;
    }
    rig.exec_cmds(&[Cmd::Present {
        texture: RT,
        hwnd: HWND,
        sync_interval: 0,
        flags: 0,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    Some(rig.frames.last().expect("presented").px(8, 8))
}

#[test]
fn depth_bounds_discard_by_stored_depth() {
    vmmate_gpulock::gpu_test_guard!();
    if !supported() {
        eprintln!("skipped: setDepthTestMinBound:maxBound: needs macOS 26 and an Apple10 GPU");
        return;
    }
    let mut rig = rig();
    let f = Pass::Fresh;
    assert_eq!(
        frame(&mut rig, true, None, f),
        Some(GREEN),
        "no bounds: ALWAYS passes"
    );
    // the bound is the stored depth (0.25), not the fragment's 0.75
    assert_eq!(
        frame(&mut rig, true, Some((0.0, 0.5)), f),
        Some(GREEN),
        "inside"
    );
    // stored 0.25 is outside [0.5, 1]: the far triangle is discarded
    assert_eq!(
        frame(&mut rig, true, Some((0.5, 1.0)), f),
        Some(RED),
        "outside"
    );
    // a new pass starts at (0, 1)
    assert_eq!(
        frame(&mut rig, true, None, f),
        Some(GREEN),
        "reset per pass"
    );
    // ... also when it continues the previous pass's encoder
    assert_eq!(frame(&mut rig, true, Some((0.5, 1.0)), Pass::Open), None);
    assert_eq!(
        frame(&mut rig, true, None, Pass::Merged),
        Some(GREEN),
        "reset in a merged pass"
    );
    // no depth attachment: D3D12 turns the test off
    assert_eq!(
        frame(&mut rig, false, Some((0.5, 1.0)), f),
        Some(GREEN),
        "no depth buffer"
    );
    rig.exec.set_raster(false);
}

#[test]
fn depth_bounds_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    if !supported() {
        return;
    }
    passes_metal_validation(&["depth_bounds_discard_by_stored_depth"]);
}

fn supported() -> bool {
    vmmate_metal::Device::system_default()
        .is_some_and(|d| vmmate_metal::depth_test_bounds_supported(&d))
}
