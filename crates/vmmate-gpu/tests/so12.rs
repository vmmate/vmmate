//! D3D12 stream output on the executor (\`so12.rs\`, docs/designs/d3d12-streamout.md): the
//! command sequence vmmate-d3d's SO probes send (com/d3d12/so12_tests.rs), replayed on the
//! executor with the probes' DXIL shaders (crates/vmmate-dxil/tests/so). D3D12 has no
//! ScissorEnable (always on), and the probes set no viewport, scissor or render target: a draw
//! that rasterizes nothing must still stream.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const DVS: u32 = 600;
const GS_FIXED: u32 = 601;
const DLAYOUT: u32 = 602;
const RAST: u32 = 603;
const DVB: u32 = 604;
const TARGET: u32 = 605;
const WORD: u32 = 606;
const SO_VS: u32 = 607;
const SO_GS: u32 = 608;
const OFF: u64 = 8192;
const SIZE: u32 = 4096;

fn cso(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxil/tests/so/so-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// A declaration entry of \`count\` lanes of output \`semantic\` of \`code\`, as the front resolves
/// it (vmmate-d3d sodecl.rs: the output signature's register and first lane).
fn decl(code: &[u8], semantic: &str, count: u8) -> SoDecl {
    let c = vmmate_dxbc::Container::parse(code).expect("container");
    let e = c
        .output_signature()
        .expect("output signature")
        .into_iter()
        .find(|e| e.semantic.eq_ignore_ascii_case(semantic) && e.semantic_index == 0)
        .unwrap_or_else(|| panic!("no output {semantic}"));
    SoDecl {
        register: e.register as u8,
        lane: e.mask.trailing_zeros() as u8,
        count,
        slot: 0,
    }
}

static DELEMENTS: [InputElement<'static>; 2] = [
    InputElement {
        semantic: b"POSITION",
        semantic_index: 0,
        format: 6, // R32G32B32_FLOAT
        input_slot: 0,
        aligned_byte_offset: 0,
        per_instance: false,
        instance_step_rate: 0,
    },
    InputElement {
        semantic: b"TEXCOORD",
        semantic_index: 0,
        format: DXGI_R32G32_FLOAT,
        input_slot: 0,
        aligned_byte_offset: 12,
        per_instance: false,
        instance_step_rate: 0,
    },
];

/// The probes' vertex \`i\`: uv (i, 10 + i).
fn uv(i: u32) -> [f32; 2] {
    [i as f32, 10.0 + i as f32]
}

fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    let (vs, gs) = (cso("vs_main"), cso("gs_fixed"));
    let verts = floats(
        &(0..18u32)
            .flat_map(|i| [i as f32, 0.5, 0.0, uv(i)[0], uv(i)[1]])
            .collect::<Vec<f32>>(),
    );
    let zeros = [0u8; 256];
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: DVS,
            stage: ShaderStage::Vertex,
            dxbc: Data::Inline(&vs),
        },
        Cmd::CreateShader {
            id: GS_FIXED,
            stage: ShaderStage::Geometry,
            dxbc: Data::Inline(&gs),
        },
        Cmd::CreateInputLayout {
            id: DLAYOUT,
            elements: List::Slice(&DELEMENTS),
            signature: Data::Inline(&vs),
        },
        // D3D12's rasterizer: the scissor test is always on (vmmate-d3d objects.rs)
        Cmd::CreateRasterizerState {
            id: RAST,
            desc: RasterizerDesc {
                fill: 3,
                cull: 1,
                depth_clip: true,
                scissor: true,
                ..Default::default()
            },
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
        Cmd::CreateBuffer {
            id: TARGET,
            desc: BufferDesc {
                size: SIZE,
                bind_flags: 0x10,
                ..Default::default()
            },
            init: Data::None,
        },
        Cmd::CreateBuffer {
            id: WORD,
            desc: BufferDesc {
                size: 256,
                ..Default::default()
            },
            init: Data::Inline(&zeros),
        },
    ]);
    let vs_decl = [decl(&vs, "TEXCOORD", 2), decl(&vs, "VID", 1)];
    let gs_decl = [decl(&gs, "COLOR", 4), decl(&gs, "TEXCOORD", 2)];
    rig.exec_cmds(&[
        Ext::CreateStreamOutput {
            id: SO_VS,
            shader: DVS,
            rasterize: false,
            strides: [12, 0, 0, 0],
            entries: List::Slice(&vs_decl),
        },
        Ext::CreateStreamOutput {
            id: SO_GS,
            shader: GS_FIXED,
            rasterize: false,
            strides: [24, 0, 0, 0],
            entries: List::Slice(&gs_decl),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// \`n\` words of \`buffer\` from its start.
fn words(rig: &mut Rig, buffer: u32, n: usize) -> Vec<u32> {
    let len = (n * 4) as u64;
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource: buffer,
        subresource: 0,
        src_box: Some(Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: len as u32,
            bottom: 1,
            back: 1,
        }),
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    rig.heap[OFF as usize..(OFF + len) as usize]
        .chunks(4)
        .map(|c| u32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

/// One probe draw as the D3D12 front sends it: SOSetTargets (TARGET, its filled size in WORD),
/// an attachment-less pass, the pipeline with stream output \`so\`, 6 vertices of a triangle list.
/// \`view\`: a viewport and a scissor rect covering it, else none (the probes' case).
fn probe(rig: &mut Rig, so: u32, view: bool) {
    let vbs = [VertexBuffer {
        buffer: DVB,
        stride: 20,
        offset: 0,
    }];
    let ones = floats(&[1.0; 4]);
    let rects = [Rect {
        left: 0,
        top: 0,
        right: 64,
        bottom: 64,
    }];
    rig.exec_cmds(&[Ext::SetStreamOutputTargets12 {
        buffers: [TARGET, 0, 0, 0],
        offsets: [0; 4],
        sizes: [SIZE, 0, 0, 0],
        filled: [WORD, 0, 0, 0],
        filled_offsets: [0; 4],
    }]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&[]),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: DVS,
                ps: 0,
                input_layout: DLAYOUT,
                rasterizer: RAST,
                topology: 4, // TRIANGLELIST
                sample_mask: u32::MAX,
                ..Default::default()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &ones,
        },
    ]);
    if view {
        rig.exec_cmds(&[
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetScissors {
                rects: List::Slice(&rects),
            },
        ]);
    }
    rig.exec_cmds(&[Ext::SetGeometryShader { shader: so }]);
    rig.exec_cmds(&[
        Cmd::Draw {
            vertex_count: 6,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    rig.exec_cmds(&[Ext::SetGeometryShader { shader: 0 }]);
    assert_eq!(rig.take_errors(), vec![]);
}

/// The VS-only probe's two triangles: (uv, SV_VertexID) per vertex.
fn vs_expect() -> Vec<u32> {
    (0..6u32)
        .flat_map(|i| [uv(i)[0].to_bits(), uv(i)[1].to_bits(), i])
        .collect()
}

/// The GS fixed probe's two triangles: COLOR (uv, vertex id, primitive id), then uv.
fn gs_expect() -> Vec<u32> {
    (0..6u32)
        .flat_map(|i| {
            [
                uv(i)[0],
                uv(i)[1],
                i as f32,
                (i / 3) as f32,
                uv(i)[0],
                uv(i)[1],
            ]
            .map(f32::to_bits)
        })
        .collect()
}

/// \`so\`'s probe on a fresh rig: the target holds \`want\` and the filled size its bytes.
fn check(so: u32, view: bool, want: &[u32]) {
    let mut rig = rig();
    probe(&mut rig, so, view);
    let filled = (want.len() * 4) as u32;
    assert_eq!(
        words(&mut rig, WORD, 1),
        vec![filled],
        "BufferFilledSize (view {view})"
    );
    assert_eq!(
        words(&mut rig, TARGET, want.len()),
        want,
        "target words (view {view})"
    );
}

/// With a viewport and a scissor rect: the vertex and geometry stages stream into the D3D12
/// target and advance its BufferFilledSize word on the GPU.
#[test]
fn so12_streams_with_a_viewport_and_scissor() {
    vmmate_gpulock::gpu_test_guard!();
    check(SO_VS, true, &vs_expect());
    check(SO_GS, true, &gs_expect());
}

/// The probes' shape: no viewport, no scissor rect, no attachment, D3D12's scissor test on.
/// Nothing is rasterized (no rasterized stream), so the empty scissor must not drop the draw.
#[test]
fn so12_streams_without_a_scissor_rect() {
    vmmate_gpulock::gpu_test_guard!();
    check(SO_VS, false, &vs_expect());
    check(SO_GS, false, &gs_expect());
}

const DPS: u32 = 609;
const DVB2: u32 = 610;
const SO_VS_RAST: u32 = 611;

/// SO1: stream output that is also rasterized, into the scene's render target (cleared
/// blue) through ps_main, two triangles covering it. `view`: a viewport and a scissor rect, else
/// none (D3D12's scissor test then covers no pixel). Returns the pixels drawn (not blue) and the
/// filled size.
fn rasterized(view: bool) -> (usize, u32) {
    let mut rig = rig();
    let (vs, ps) = (cso("vs_main"), cso("ps_main"));
    let verts = floats(
        &(0..6u32)
            .flat_map(|i| {
                let p = [[-1.0, -1.0], [-1.0, 3.0], [3.0, -1.0]][i as usize % 3];
                [p[0], p[1], 0.0, uv(i)[0], uv(i)[1]]
            })
            .collect::<Vec<f32>>(),
    );
    let vs_decl = [decl(&vs, "TEXCOORD", 2), decl(&vs, "VID", 1)];
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: DPS,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&ps),
        },
        Cmd::CreateBuffer {
            id: DVB2,
            desc: BufferDesc {
                size: verts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&verts),
        },
    ]);
    rig.exec_cmds(&[Ext::CreateStreamOutput {
        id: SO_VS_RAST,
        shader: DVS,
        rasterize: true,
        strides: [12, 0, 0, 0],
        entries: List::Slice(&vs_decl),
    }]);
    rig.exec_cmds(&[Ext::SetStreamOutputTargets12 {
        buffers: [TARGET, 0, 0, 0],
        offsets: [0; 4],
        sizes: [SIZE, 0, 0, 0],
        filled: [WORD, 0, 0, 0],
        filled_offsets: [0; 4],
    }]);
    let vbs = [VertexBuffer {
        buffer: DVB2,
        stride: 20,
        offset: 0,
    }];
    let ones = floats(&[1.0; 4]);
    let rects = [Rect {
        left: 0,
        top: 0,
        right: 16,
        bottom: 16,
    }];
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: DVS,
                ps: DPS,
                input_layout: DLAYOUT,
                rasterizer: RAST,
                topology: 4, // TRIANGLELIST
                sample_mask: u32::MAX,
                rt_formats: [DXGI_R8G8B8A8_UNORM, 0, 0, 0, 0, 0, 0, 0],
                sample_count: 1,
                ..Default::default()
            },
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&vbs),
        },
        Cmd::SetConstantBytes {
            stage: ShaderStage::Vertex,
            slot: 0,
            bytes: &ones,
        },
    ]);
    if view {
        rig.exec_cmds(&[
            Cmd::SetViewports {
                viewports: List::Slice(&VIEWPORT),
            },
            Cmd::SetScissors {
                rects: List::Slice(&rects),
            },
        ]);
    }
    rig.exec_cmds(&[Ext::SetGeometryShader { shader: SO_VS_RAST }]);
    rig.exec_cmds(&[
        Cmd::Draw {
            vertex_count: 6,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        words(&mut rig, TARGET, 18),
        vs_expect(),
        "target words (view {view})"
    );
    let len = u64::from(common::SIZE * common::SIZE * 4);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource: RT,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    let drawn = rig.heap[OFF as usize..(OFF + len) as usize]
        .chunks(4)
        .filter(|p| *p != [0, 0, 255, 255])
        .count();
    (drawn, words(&mut rig, WORD, 1)[0])
}

/// SO1: D3D streams before the scissor test, so a rasterized stream with an empty scissor still
/// streams every primitive and draws no pixel; with a scissor rect it streams and draws.
#[test]
fn so12_rasterized_stream_with_an_empty_scissor_still_streams() {
    vmmate_gpulock::gpu_test_guard!();
    let (drawn, filled) = rasterized(true);
    assert!(drawn > 0, "the control draw rasterized nothing");
    assert_eq!(filled, 72);
    assert_eq!(rasterized(false), (0, 72), "(pixels drawn, filled size)");
}
