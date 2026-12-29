//! Render target views of 3D textures (a mip level's depth planes FirstWSlice..+WSize)
//! and of texture array ranges, cleared and drawn; layered rendering with the vertex
//! shader's SV_RenderTargetArrayIndex. Exact bytes through Readback.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_dxbc::ShaderKind::Vertex;
use vmmate_dxbc::asm::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const VOL: u32 = 300;
const ARR: u32 = 301;
const QUAD: u32 = 302;
const LAYER_VS: u32 = 303;
const OFF: u64 = 2048;

/// vs_4_0 drawing instance i into layer i: o0 = (v0.xy, 0, 1),
/// COLOR = (0.25 * (i + 1), 0, 0, 1), SV_RenderTargetArrayIndex = i.
fn layer_vs() -> Vec<u8> {
    let mut a = Asm::new(Vertex, 4, 0);
    a.full("dcl_temps", 0, &[], &[], &[1]);
    a.ins("mov", &[o(0, "xy"), v(0, "xyxx")])
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
        .ins("utof", &[r(0, "x"), v(2, "x")])
        .ins("add", &[r(0, "x"), rs(0, "x"), Opnd::imm1(1f32.to_bits())])
        .ins(
            "mul",
            &[o(1, "x"), rs(0, "x"), Opnd::imm1(0.25f32.to_bits())],
        )
        .ins("mov", &[o(1, "yzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
        .ins("mov", &[o(2, "x"), v(2, "x")])
        .ins("ret", &[]);
    shader(
        &[
            Sig::f("POSITION", 0, 0, 0, 0x3),
            Sig("SV_InstanceID", 0, sv::INSTANCE_ID, 1, 2, 0x1),
        ],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
            Sig(
                "SV_RenderTargetArrayIndex",
                0,
                sv::RENDER_TARGET_ARRAY_INDEX,
                1,
                2,
                0x1,
            ),
        ],
        &a,
    )
}

/// The canned scene plus a 4x4x4 RGBA8 volume with 2 levels, a 4x4 RGBA8 array of 3
/// slices, a full-screen quad (canned colour (0.2, 0.2, 0.5, 1)) and the layer shader.
fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    #[rustfmt::skip]
    // Two clockwise triangles (front faces under the default rasterizer state).
    let quad = floats(&[
        -1.0, -1.0, 0.4, 0.2, 0.5, 1.0,   1.0,  1.0, 0.4, 0.2, 0.5, 1.0,
         1.0, -1.0, 0.4, 0.2, 0.5, 1.0,  -1.0, -1.0, 0.4, 0.2, 0.5, 1.0,
        -1.0,  1.0, 0.4, 0.2, 0.5, 1.0,   1.0,  1.0, 0.4, 0.2, 0.5, 1.0,
    ]);
    let vs = layer_vs();
    rig.exec_cmds(&[
        Cmd::CreateTexture2D {
            id: ARR,
            desc: Texture2DDesc {
                array_size: 3,
                ..tex_desc(DXGI_R8G8B8A8_UNORM, 4, 4)
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateBuffer {
            id: QUAD,
            desc: BufferDesc {
                size: quad.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&quad),
        },
        Cmd::CreateShader {
            id: LAYER_VS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        },
    ]);
    rig.exec_cmds(&[Ext::CreateTexture3D {
        id: VOL,
        desc: Texture3DDesc {
            width: 4,
            height: 4,
            depth: 4,
            mip_levels: 2,
            format: DXGI_R8G8B8A8_UNORM,
            bind_flags: 0x20 | 0x8,
            ..Default::default()
        },
        row_pitch: 0,
        depth_pitch: 0,
        init: Data::None,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn rtv(id: u32, resource: u32, dimension: u32, mip: u32, first: u32, n: u32) -> Cmd<'static> {
    Cmd::CreateView {
        id,
        kind: ViewKind::RenderTarget,
        desc: ViewDesc {
            resource,
            dimension,
            mip,
            first_slice: first,
            slices: n,
            ..Default::default()
        },
    }
}

fn clear(rtv: u32, color: [f32; 4]) -> Cmd<'static> {
    Cmd::ClearRenderTargetView { rtv, color }
}

/// RGBA of pixel (1, 1) of each depth plane / slice of `resource`'s `sub`
/// (`w`x`w` pixels, `n` planes or 1).
fn layer_px(rig: &mut Rig, resource: u32, sub: u32, w: u32, n: u32) -> Vec<[u8; 4]> {
    let len = u64::from(w * w * n * 4);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource,
        subresource: sub,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    let b = &rig.heap[OFF as usize..(OFF + len) as usize];
    (0..n)
        .map(|z| {
            let i = ((z * w * w + w + 1) * 4) as usize;
            b[i..i + 4].try_into().unwrap()
        })
        .collect()
}

/// Array slices 0..3 (one readback each).
fn slices(rig: &mut Rig) -> Vec<[u8; 4]> {
    (0..3).map(|s| layer_px(rig, ARR, s, 4, 1)[0]).collect()
}

/// Draws `instances` of the full-screen quad into `rtvs` (loaded) with vertex shader
/// `vs`.
fn draw(rig: &mut Rig, rtvs: &[u32], vs: u32, instances: u32) {
    let colors: Vec<ColorAttachment> = rtvs
        .iter()
        .map(|&rtv| ColorAttachment {
            rtv,
            load: LoadAction::Load,
            clear: [0.0; 4],
        })
        .collect();
    let vbs = [VertexBuffer {
        buffer: QUAD,
        stride: 24,
        offset: 0,
    }];
    let vp = [Viewport {
        width: 4.0,
        height: 4.0,
        ..VIEWPORT[0]
    }];
    let zeros = floats(&[0.0; 4]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState { vs, ..state() },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&vp),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &zeros,
        },
        Cmd::Draw {
            vertex_count: 6,
            instance_count: instances,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
}

const RED: [f32; 4] = [1.0, 0.0, 0.0, 1.0];
const GREEN: [f32; 4] = [0.0, 1.0, 0.0, 1.0];
const BLUE: [f32; 4] = [0.0, 0.0, 1.0, 1.0];
const CANNED: [u8; 4] = [51, 51, 128, 255];

/// 3D RTVs: FirstWSlice/WSize pick depth planes of the mip level (WSize -1 = to the
/// end); clears cover every plane of the view, draws the first.
#[test]
fn three_d_render_target_views_select_depth_planes() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&[
        rtv(310, VOL, 8, 0, 0, u32::MAX), // planes 0..4
        rtv(311, VOL, 8, 0, 2, 1),        // plane 2
        rtv(312, VOL, 8, 0, 1, u32::MAX), // planes 1..4
        rtv(313, VOL, 8, 1, 1, 1),        // mip 1 (2x2x2), plane 1
        rtv(314, VOL, 8, 0, 3, 2),        // past the last plane
        rtv(315, VOL, 8, 1, 0, 3),        // mip 1 has 2 planes
    ]);
    let bad = |what| ExecError::BadValue {
        op: op::CREATE_VIEW,
        what,
    };
    assert_eq!(
        rig.take_errors(),
        vec![bad("view range"), bad("view range")]
    );
    rig.exec_cmds(&[clear(310, [0.0; 4]), clear(312, BLUE), clear(311, GREEN)]);
    let b = [0, 0, 255, 255];
    assert_eq!(
        layer_px(&mut rig, VOL, 0, 4, 4),
        [[0; 4], b, [0, 255, 0, 255], b]
    );
    draw(&mut rig, &[311], VS, 1);
    assert_eq!(layer_px(&mut rig, VOL, 0, 4, 4)[2], CANNED);
    rig.exec_cmds(&[clear(313, RED)]);
    assert_eq!(
        layer_px(&mut rig, VOL, 1, 2, 2),
        [[0; 4], [255, 0, 0, 255]],
        "mip 1"
    );
    assert_eq!(
        layer_px(&mut rig, VOL, 0, 4, 4),
        [[0; 4], b, CANNED, b],
        "mip 0 untouched"
    );
}

/// Layered rendering: an array RTV of slices 1..3 (or a 3D RTV of planes 1..3) with a
/// vertex shader writing SV_RenderTargetArrayIndex = instance id draws instance i into
/// layer i of the view; without that output only its first layer is drawn. Passes mixing
/// layer counts are refused.
#[test]
fn layered_rendering_follows_sv_render_target_array_index() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    rig.exec_cmds(&[
        rtv(320, ARR, 5, 0, 0, 3), // all slices
        rtv(321, ARR, 5, 0, 1, 2), // slices 1..3
        rtv(322, VOL, 8, 0, 1, 2), // planes 1..3
        rtv(323, VOL, 8, 0, 0, 4),
    ]);
    rig.exec_cmds(&[clear(320, BLUE), clear(323, BLUE)]);
    assert_eq!(rig.take_errors(), vec![]);
    let b = [0, 0, 255, 255];
    assert_eq!(slices(&mut rig), [b; 3], "clear covers every slice");

    draw(&mut rig, &[321], LAYER_VS, 2);
    assert_eq!(rig.take_errors(), vec![]);
    // 0.25 * 255 = 63.75, 0.5 * 255 = 127.5: rounded to nearest
    assert_eq!(slices(&mut rig), [b, [64, 0, 0, 255], [128, 0, 0, 255]]);

    draw(&mut rig, &[322], LAYER_VS, 2);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        layer_px(&mut rig, VOL, 0, 4, 4),
        [b, [64, 0, 0, 255], [128, 0, 0, 255], b],
        "3D planes 1 and 2"
    );

    // no SV_RenderTargetArrayIndex: the view's first layer
    rig.exec_cmds(&[clear(320, BLUE)]);
    draw(&mut rig, &[321], VS, 1);
    assert_eq!(slices(&mut rig), [b, CANNED, b]);

    let one = 324;
    rig.exec_cmds(&[rtv(one, ARR, 4, 0, 0, 1)]);
    draw(&mut rig, &[321, one], VS, 1);
    assert_eq!(
        rig.take_errors(),
        vec![
            ExecError::BadValue {
                op: op::BEGIN_PASS,
                what: "render targets of different array sizes"
            },
            ExecError::NoPass { op: op::DRAW },
            ExecError::NoPass { op: op::END_PASS },
        ]
    );
}

const VP_VS: u32 = 304;

/// `layer_vs` writing SV_ViewportArrayIndex = instance id instead of the layer.
fn viewport_vs() -> Vec<u8> {
    let mut a = Asm::new(Vertex, 4, 0);
    a.full("dcl_temps", 0, &[], &[], &[1]);
    a.ins("mov", &[o(0, "xy"), v(0, "xyxx")])
        .ins("mov", &[o(0, "zw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
        .ins("utof", &[r(0, "x"), v(2, "x")])
        .ins("add", &[r(0, "x"), rs(0, "x"), Opnd::imm1(1f32.to_bits())])
        .ins(
            "mul",
            &[o(1, "x"), rs(0, "x"), Opnd::imm1(0.25f32.to_bits())],
        )
        .ins("mov", &[o(1, "yzw"), Opnd::immf([0.0, 0.0, 0.0, 1.0])])
        .ins("mov", &[o(2, "x"), v(2, "x")])
        .ins("ret", &[]);
    shader(
        &[
            Sig::f("POSITION", 0, 0, 0, 0x3),
            Sig("SV_InstanceID", 0, sv::INSTANCE_ID, 1, 2, 0x1),
        ],
        &[
            Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
            Sig(
                "SV_ViewportArrayIndex",
                0,
                sv::VIEWPORT_ARRAY_INDEX,
                1,
                2,
                0x1,
            ),
        ],
        &a,
    )
}

/// Row 1 of array slice 0 (4 pixels).
fn row1(rig: &mut Rig) -> Vec<[u8; 4]> {
    let len = 4 * 4 * 4;
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource: ARR,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    let b = &rig.heap[OFF as usize + 16..OFF as usize + 32];
    b.chunks(4).map(|p| p.try_into().unwrap()).collect()
}

/// Two viewports (left and right half of a 4x4 slice) and a vertex shader writing
/// SV_ViewportArrayIndex = instance id: with VMMATE_D3D12_RASTER (`set_raster`) instance i
/// lands in viewport i; off, only viewport 0 exists (today's behaviour).
fn viewport_array_frame(rig: &mut Rig, rtv: u32) {
    let colors = [ColorAttachment {
        rtv,
        load: LoadAction::Load,
        clear: [0.0; 4],
    }];
    let vbs = [VertexBuffer {
        buffer: QUAD,
        stride: 24,
        offset: 0,
    }];
    let half = Viewport {
        width: 2.0,
        height: 4.0,
        ..VIEWPORT[0]
    };
    let vps = [half, Viewport { x: 2.0, ..half }];
    let rects = [
        Rect {
            left: 0,
            top: 0,
            right: 2,
            bottom: 4,
        },
        Rect {
            left: 2,
            top: 0,
            right: 4,
            bottom: 4,
        },
    ];
    let zeros = floats(&[0.0; 4]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: VP_VS,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&vps),
        },
        Cmd::SetScissors {
            rects: List::Slice(&rects),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &zeros,
        },
        Cmd::Draw {
            vertex_count: 6,
            instance_count: 2,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
}

#[test]
fn viewport_array_index_picks_from_the_viewport_array() {
    vmmate_gpulock::gpu_test_guard!();
    let b = [0, 0, 255, 255];
    let (one, two) = ([64, 0, 0, 255], [128, 0, 0, 255]);
    for raster in [false, true] {
        let mut rig = rig();
        rig.exec.set_raster(raster);
        let vs = viewport_vs();
        let slice = 326;
        rig.exec_cmds(&[
            Cmd::CreateShader {
                id: VP_VS,
                stage: ShaderStage::Vertex,
                dxbc: Data::Inline(&vs),
            },
            rtv(slice, ARR, 4, 0, 0, 1),
        ]);
        rig.exec_cmds(&[clear(slice, BLUE)]);
        viewport_array_frame(&mut rig, slice);
        let row = row1(&mut rig);
        if raster {
            assert_eq!(row, [one, one, two, two], "instance i in viewport i");
        } else {
            // one viewport: both instances in the left half, the later one on top
            assert_eq!(row, [two, two, b, b], "only viewport 0");
        }
        // (raster order is process-wide: later tests in this binary see the default)
        rig.exec.set_raster(false);
    }
}

/// Metal's API validation accepts the viewport array draw. A vertex function writing only
/// [[viewport_array_index]] gets no input primitive topology class; if Metal wants one, this
/// fails and `writes_layer` must cover the viewport index too.
#[test]
fn viewport_array_passes_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&["viewport_array_index_picks_from_the_viewport_array"]);
}
