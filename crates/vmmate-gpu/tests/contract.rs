//! The producer contract (vmmate-d3d recorder.rs): self-contained passes, id 0 =
//! default, Create/Destroy/UpdateSubresource ordered inside passes, buffer SRVs.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Data, List};

const CENTER: [u8; 4] = [51, 51, 153, 255];
const DRAW: Cmd<'static> = Cmd::Draw {
    vertex_count: 3,
    instance_count: 1,
    start_vertex: 0,
    start_instance: 0,
};

fn present() -> Cmd<'static> {
    Cmd::Present {
        texture: RT,
        hwnd: HWND,
        sync_interval: 0,
        flags: 0,
    }
}

/// Each BeginPass starts with nothing bound: a second pass that relies on the first
/// pass's bindings draws nothing (errors), and works once it re-sends them.
#[test]
fn passes_start_with_nothing_bound() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.exec_cmds(&frame_cmds(&cb));
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames[0].px(8, 8), CENTER);

    let begin = Cmd::BeginPass {
        colors: List::Slice(&COLORS),
        depth: DepthAttachment::default(),
    };
    rig.exec_cmds(&[
        begin,
        DRAW, // state was not re-sent
        Cmd::SetState { state: state() },
        DRAW, // vertex buffers were not re-sent
        Cmd::EndPass,
    ]);
    assert_eq!(
        rig.take_errors(),
        vec![
            ExecError::NoState { op: op::DRAW },
            ExecError::Unbound {
                op: op::DRAW,
                what: "vertex buffer",
                slot: 0,
            },
        ]
    );
    assert_eq!(rig.stats().draws, 1);
    rig.exec_cmds(&frame_cmds(&cb));
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames[1].px(8, 8), CENTER);
}

/// Create, Destroy and UpdateSubresource inside a pass take effect in stream order
/// relative to the draws around them.
#[test]
fn creates_destroys_and_updates_inside_a_pass_are_ordered() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let ones = floats(&[1.0, 1.0, 1.0, 1.0]);
    let zeros = floats(&[0.0, 0.0, 0.0, 0.0]);
    let third = |x: f32| {
        [Viewport {
            x,
            y: 0.0,
            width: 4.0,
            height: 16.0,
            min_depth: 0.0,
            max_depth: 1.0,
        }]
    };
    let (a, b, c) = (third(0.0), third(6.0), third(12.0));
    let mut cmds = frame_cmds(&cb);
    let present = cmds.pop().unwrap();
    let end = cmds.pop().unwrap();
    cmds.pop(); // the draw
    cmds.extend([
        Cmd::SetViewports {
            viewports: List::Slice(&a),
        },
        DRAW, // vs cb0 = (0.5, 1, 1, 1)
        Cmd::CreateBuffer {
            id: 70,
            desc: BufferDesc {
                size: 16,
                bind_flags: 4,
                ..Default::default()
            },
            init: Data::Inline(&ones),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: 70,
            offset: 0,
            size: 0,
        },
        Cmd::Destroy { id: 70 }, // still bound: the binding keeps it alive
        Cmd::Destroy { id: VS_CB },
        Cmd::SetViewports {
            viewports: List::Slice(&b),
        },
        DRAW, // vs cb0 = (1, 1, 1, 1)
        Cmd::UpdateSubresource {
            id: VB,
            subresource: 0,
            dst_box: Some(Box3 {
                left: 8, // COLOR of vertex 0
                right: 24,
                bottom: 1,
                back: 1,
                ..Default::default()
            }),
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&zeros),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&c),
        },
        DRAW,
        end,
        present,
    ]);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let f = &rig.frames[0];
    assert_eq!(f.px(2, 8), CENTER, "before the create");
    // (0.4, 0.2, 0.5) + (0.4, 0, -0.3) = (0.8, 0.2, 0.2)
    assert_eq!(f.px(8, 8), [51, 51, 204, 255], "after the create");
    // vertex 0 now black: the center of the third triangle is a mix, not the old colour
    assert_ne!(f.px(14, 8), [51, 51, 204, 255], "after the update");
    assert_eq!(f.px(5, 0), [255, 0, 0, 255], "clear kept");
    assert_eq!(rig.exec.object_count(), 6);
}

/// Buffer SRVs (FirstElement/NumElements in mip/mip_levels) become texture buffers, never
/// misread as texture views; bad ranges and dimensions are reported.
#[test]
fn buffer_shader_resource_views_are_texture_buffers() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let view = |id, dimension, mip, mip_levels| Cmd::CreateView {
        id,
        kind: ViewKind::ShaderResource,
        desc: ViewDesc {
            resource: VB,
            format: DXGI_R32G32B32A32_FLOAT,
            dimension,
            mip,
            mip_levels,
            ..Default::default()
        },
    };
    // VB is 72 bytes: 4 float4 elements fit, 5 do not; element 1 starts at byte 16.
    rig.exec_cmds(&[view(80, 1, 0, 4), view(81, 11, 1, 3)]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.exec_cmds(&[view(82, 1, 0, 5), view(83, 4, 0, 1), view(84, 1, 0, 0)]);
    let bad = |what| ExecError::BadValue {
        op: op::CREATE_VIEW,
        what,
    };
    assert_eq!(
        rig.take_errors(),
        vec![
            bad("buffer view range"),
            bad("view dimension of a buffer"),
            bad("buffer view range"),
        ]
    );
    rig.exec_cmds(&[present()]);
    assert_eq!(rig.frames.len(), 1);
}
