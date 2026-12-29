//! Rasterizer states through the ring: culling with D3D winding, wireframe, scissor
//! enable semantics, malformed descs.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Data, List};

const CENTER: [u8; 4] = [51, 51, 153, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];

const REVERSED_VB: u32 = 40;
const CULL_NONE: u32 = 41;
const FRONT_CCW: u32 = 42;
const CULL_FRONT: u32 = 43;
const WIREFRAME: u32 = 44;
const SCISSOR: u32 = 45;

fn raster(fill: u32, cull: u32, front_ccw: bool, scissor: bool) -> RasterizerDesc {
    RasterizerDesc {
        fill,
        cull,
        front_ccw,
        depth_clip: true,
        scissor,
        ..Default::default()
    }
}

fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // The canned triangle with two vertices swapped: counter-clockwise as seen.
    #[rustfmt::skip]
    let reversed = floats(&[
        -0.5, -0.5,  0.4, 0.2, 0.5, 1.0,
         0.5, -0.5,  0.4, 0.2, 0.5, 1.0,
         0.0,  0.5,  0.4, 0.2, 0.5, 1.0,
    ]);
    rig.exec_cmds(&[
        Cmd::CreateBuffer {
            id: REVERSED_VB,
            desc: BufferDesc {
                size: reversed.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&reversed),
        },
        Cmd::CreateRasterizerState {
            id: CULL_NONE,
            desc: raster(3, 1, false, false),
        },
        Cmd::CreateRasterizerState {
            id: FRONT_CCW,
            desc: raster(3, 3, true, false),
        },
        Cmd::CreateRasterizerState {
            id: CULL_FRONT,
            desc: raster(3, 2, false, false),
        },
        Cmd::CreateRasterizerState {
            id: WIREFRAME,
            desc: raster(2, 1, false, false),
        },
        Cmd::CreateRasterizerState {
            id: SCISSOR,
            desc: raster(3, 1, false, true),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// The canned frame drawing vertex buffer `vb` with rasterizer `rs` and optional
/// scissor rects; returns the presented frame.
fn frame(rig: &mut Rig, vb: u32, rs: u32, scissor: Option<&[Rect]>) -> Presented {
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let vbs = [VertexBuffer {
        buffer: vb,
        stride: 24,
        offset: 0,
    }];
    let mut cmds = frame_cmds(&ps_cb);
    cmds[1] = Cmd::SetState {
        state: PipelineState {
            rasterizer: rs,
            ..state()
        },
    };
    cmds[3] = Cmd::SetVertexBuffers {
        start_slot: 0,
        buffers: List::Slice(&vbs),
    };
    if let Some(rects) = scissor {
        cmds.insert(
            2,
            Cmd::SetScissors {
                rects: List::Slice(rects),
            },
        );
    }
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.pop().unwrap()
}

#[test]
fn culling_follows_d3d_winding() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // id 0 = D3D11 default: cull back, clockwise (as seen) is front
    assert_eq!(frame(&mut rig, VB, 0, None).px(8, 8), CENTER, "front kept");
    assert_eq!(
        frame(&mut rig, REVERSED_VB, 0, None).px(8, 8),
        BLUE,
        "back culled"
    );
    assert_eq!(
        frame(&mut rig, REVERSED_VB, CULL_NONE, None).px(8, 8),
        CENTER
    );
    // FrontCounterClockwise flips which one is the back face
    assert_eq!(frame(&mut rig, VB, FRONT_CCW, None).px(8, 8), BLUE);
    assert_eq!(
        frame(&mut rig, REVERSED_VB, FRONT_CCW, None).px(8, 8),
        CENTER
    );
    assert_eq!(frame(&mut rig, VB, CULL_FRONT, None).px(8, 8), BLUE);
    assert_eq!(
        frame(&mut rig, REVERSED_VB, CULL_FRONT, None).px(8, 8),
        CENTER
    );
}

#[test]
fn wireframe_draws_edges_only() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let f = frame(&mut rig, VB, WIREFRAME, None);
    assert_eq!(f.px(8, 8), BLUE, "interior untouched");
    let edges = f.pixels.chunks(4).filter(|p| *p == CENTER).count();
    assert!(edges > 0 && edges < 40, "{edges} edge pixels");
}

#[test]
fn scissor_applies_only_when_enabled() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let left = [Rect {
        left: 0,
        top: 0,
        right: 8,
        bottom: 16,
    }];
    let f = frame(&mut rig, VB, SCISSOR, Some(&left));
    assert_eq!((f.px(6, 9), f.px(9, 9)), (CENTER, BLUE));
    // disabled: the rect is ignored
    let f = frame(&mut rig, VB, CULL_NONE, Some(&left));
    assert_eq!((f.px(6, 9), f.px(9, 9)), (CENTER, CENTER));
    // enabled with no rect (or an empty one): nothing is drawn, no error
    let f = frame(&mut rig, VB, SCISSOR, None);
    assert!(f.pixels.chunks(4).all(|p| p == BLUE));
    let outside = [Rect {
        left: 20,
        top: 0,
        right: 30,
        bottom: 16,
    }];
    let f = frame(&mut rig, VB, SCISSOR, Some(&outside));
    assert!(f.pixels.chunks(4).all(|p| p == BLUE));
}

#[test]
fn bad_rasterizer_descs_are_rejected() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let nan = RasterizerDesc {
        slope_scaled_depth_bias: f32::NAN,
        ..raster(3, 3, false, false)
    };
    rig.exec_cmds(&[
        Cmd::CreateRasterizerState {
            id: 60,
            desc: raster(1, 3, false, false),
        },
        Cmd::CreateRasterizerState {
            id: 61,
            desc: raster(3, 0, false, false),
        },
        Cmd::CreateRasterizerState { id: 62, desc: nan },
    ]);
    let bad = |what| ExecError::BadValue {
        op: op::CREATE_RASTERIZER_STATE,
        what,
    };
    assert_eq!(
        rig.take_errors(),
        vec![bad("fill mode"), bad("cull mode"), bad("depth bias")]
    );
}

/// Point lists draw exactly one pixel per point (the vertex variant writing
/// `[[point_size]]` = 1, picked by topology); triangles keep the plain variant, and both
/// pipelines live side by side.
#[test]
fn point_lists_draw_one_pixel_points_with_their_own_vertex_variant() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = classic_scene(DXGI_R8G8B8A8_UNORM);
    // Pixel centers (3, 4) and (10, 13) in NDC.
    let ndc = |x: f32, y: f32| [2.0 * (x + 0.5) / 16.0 - 1.0, 1.0 - 2.0 * (y + 0.5) / 16.0];
    let (a, b) = (ndc(3.0, 4.0), ndc(10.0, 13.0));
    #[rustfmt::skip]
    let points = floats(&[
        a[0], a[1],  0.4, 0.2, 0.5, 1.0,
        b[0], b[1],  0.4, 0.2, 0.5, 1.0,
    ]);
    const POINTS_VB: u32 = 50;
    let vbs = [VertexBuffer {
        buffer: POINTS_VB,
        stride: 24,
        offset: 0,
    }];
    rig.exec_cmds(&[Cmd::CreateBuffer {
        id: POINTS_VB,
        desc: BufferDesc {
            size: points.len() as u32,
            bind_flags: 1,
            ..Default::default()
        },
        init: Data::Inline(&points),
    }]);
    let ps_cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&ps_cb);
    let present = cmds.pop().unwrap();
    let end = cmds.pop().unwrap();
    cmds.pop(); // the triangle draw
    cmds.extend([
        Cmd::SetState {
            state: PipelineState {
                topology: 1, // POINTLIST
                ..state()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
        },
        Cmd::Draw {
            vertex_count: 2,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        end,
        present,
    ]);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let f = rig.frames.pop().unwrap();
    let lit: Vec<(u32, u32)> = (0..16)
        .flat_map(|y| (0..16).map(move |x| (x, y)))
        .filter(|&(x, y)| f.px(x, y) != BLUE)
        .collect();
    assert_eq!(lit, vec![(3, 4), (10, 13)]);
    assert_eq!((f.px(3, 4), f.px(10, 13)), (CENTER, CENTER));
    // the triangle frame still renders through the plain variant
    rig.exec_cmds(&frame_cmds(&ps_cb));
    assert_eq!(rig.frames.pop().unwrap().px(8, 8), CENTER);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.stats().pipelines_built, 2);
}
