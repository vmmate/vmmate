//! DXIL geometry shaders (Direct3D 12) as Metal mesh draws (vmmate-dxil gs.rs, d3d12.md
//! 12.17): the DXBC geometry tests' shapes from HLSL (crates/vmmate-dxil/tests/gs/gpu.hlsl,
//! built by DXC): point -> quad expansion, SV_RenderTargetArrayIndex from the geometry
//! shader, SV_PrimitiveID / SV_GSInstanceID / integer outputs through the payload with
//! start vertex, base vertex and indices. Exact bytes through Readback.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const DVS: u32 = 500;
const DPS: u32 = 501;
const DLAYOUT: u32 = 502;
const GS_QUAD: u32 = 503;
const GS_LAYERS: u32 = 504;
const GS_PASS: u32 = 505;
const ARR: u32 = 506;
const ARR_RTV: u32 = 507;
const PTS: u32 = 508;
const IB: u32 = 509;
const TRI2: u32 = 510;
const OFF: u64 = 4096;

fn cso(name: &str) -> Vec<u8> {
    let p = format!(
        "{}/../vmmate-dxil/tests/gs/gpu-{name}.cso",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

fn buffer(id: u32, bytes: &[u8], bind_flags: u32) -> Cmd<'_> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: bytes.len() as u32,
            bind_flags,
            ..Default::default()
        },
        init: Data::Inline(bytes),
    }
}

fn shader(id: u32, stage: ShaderStage, bytes: &[u8]) -> Cmd<'_> {
    Cmd::CreateShader {
        id,
        stage,
        dxbc: Data::Inline(bytes),
    }
}

fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    #[rustfmt::skip]
    let pts = floats(&[
        -0.5,  0.5,  1.0, 0.0, 0.0, 1.0,
         0.5, -0.5,  0.0, 1.0, 0.0, 1.0,
    ]);
    // three dummies, then the canned triangle (vertices 3..5)
    let mut tri2 = floats(&[9.0; 18]);
    tri2.extend_from_slice(&triangle());
    let idx: Vec<u8> = [0u16, 1, 2, 0, 1, 2]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let (vs, ps) = (cso("vs"), cso("ps"));
    let (quad, layers, pass) = (cso("gs_quad"), cso("gs_layers"), cso("gs_pass"));
    rig.exec_cmds(&[
        shader(DVS, ShaderStage::Vertex, &vs),
        shader(DPS, ShaderStage::Pixel, &ps),
        shader(GS_QUAD, ShaderStage::Geometry, &quad),
        shader(GS_LAYERS, ShaderStage::Geometry, &layers),
        shader(GS_PASS, ShaderStage::Geometry, &pass),
        Cmd::CreateInputLayout {
            id: DLAYOUT,
            elements: List::Slice(&ELEMENTS),
            signature: Data::Inline(&vs),
        },
        buffer(PTS, &pts, 1),
        buffer(TRI2, &tri2, 1),
        buffer(IB, &idx, 2),
        Cmd::CreateTexture2D {
            id: ARR,
            desc: Texture2DDesc {
                array_size: 2,
                ..tex_desc(DXGI_R8G8B8A8_UNORM, SIZE, SIZE)
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: ARR_RTV,
            kind: ViewKind::RenderTarget,
            desc: ViewDesc {
                resource: ARR,
                dimension: 5, // TEXTURE2DARRAY
                slices: 2,
                ..Default::default()
            },
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// RGBA8 pixels of `resource`'s subresource `sub` (SIZE x SIZE).
fn pixels(rig: &mut Rig, resource: u32, sub: u32) -> Vec<[u8; 4]> {
    let len = u64::from(SIZE * SIZE * 4);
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
    rig.heap[OFF as usize..(OFF + len) as usize]
        .chunks(4)
        .map(|c| c.try_into().unwrap())
        .collect()
}

fn at(p: &[[u8; 4]], x: u32, y: u32) -> [u8; 4] {
    p[(y * SIZE + x) as usize]
}

/// One pass on `rtv` (cleared blue): the DXIL shaders with `gs`, vertex buffer `vb`, `draw`.
fn pass(rig: &mut Rig, rtv: u32, gs: u32, vb: u32, topology: u32, draw: Cmd<'_>, indexed: bool) {
    let colors = [ColorAttachment {
        rtv,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    let vbs = [VertexBuffer {
        buffer: vb,
        stride: 24,
        offset: 0,
    }];
    let ones = floats(&[1.0; 4]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: DVS,
                ps: DPS,
                input_layout: DLAYOUT,
                topology,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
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
    if indexed {
        rig.exec_cmds(&[Cmd::SetIndexBuffer {
            buffer: IB,
            format: 57, // R16_UINT
            offset: 0,
        }]);
    }
    rig.exec_cmds(&[Ext::SetGeometryShader { shader: gs }]);
    rig.exec_cmds(&[draw, Cmd::EndPass]);
}

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

#[test]
fn dxil_points_expand_to_quads() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let draw = Cmd::Draw {
        vertex_count: 2,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    pass(&mut rig, RTV, GS_QUAD, PTS, 1, draw, false);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig, RT, 0);
    // (-0.5, 0.5) +- 0.25 -> pixels 2..6 x 2..6; (0.5, -0.5) -> 10..14 x 10..14
    for (x, y, want) in [
        (2, 2, RED),
        (5, 5, RED),
        (4, 3, RED),
        (10, 10, GREEN),
        (13, 13, GREEN),
        (1, 1, BLUE),
        (6, 6, BLUE),
        (8, 8, BLUE),
        (12, 4, BLUE),
        (4, 12, BLUE),
        (14, 14, BLUE),
    ] {
        assert_eq!(at(&p, x, y), want, "pixel ({x}, {y})");
    }
    assert!(rig.stats().gs_draws >= 1);
}

#[test]
fn dxil_geometry_shader_writes_the_render_target_array_index() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    pass(&mut rig, ARR_RTV, GS_LAYERS, VB, 4, draw, false);
    assert_eq!(rig.take_errors(), vec![]);
    let canned = [102, 51, 128, 255];
    let s0 = pixels(&mut rig, ARR, 0);
    let s1 = pixels(&mut rig, ARR, 1);
    assert_eq!(at(&s0, 8, 8), canned, "layer 0: the triangle");
    assert_eq!(at(&s1, 8, 8), GREEN, "layer 1: the green copy");
    assert_eq!(at(&s0, 1, 1), BLUE);
    assert_eq!(at(&s1, 1, 1), BLUE);
}

/// SV_PrimitiveID, SV_GSInstanceID (instance 1 shifted right by 1 NDC) and SV_VertexID
/// through the payload (a uint output: its bits must survive): start vertex 3, then indices
/// with base vertex 3 (two primitives on the same triangle, the second wins).
#[test]
fn dxil_primitive_instance_and_vertex_ids() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 3,
        start_instance: 0,
    };
    pass(&mut rig, RTV, GS_PASS, TRI2, 4, draw, false);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig, RT, 0);
    // prim 0 -> red 0; green 0.2; first vertex id 3 -> blue 3/8
    let first = [0, 51, 96, 255];
    assert_eq!(at(&p, 8, 8), first, "GS instance 0");
    assert_eq!(at(&p, 14, 10), first, "GS instance 1, shifted");
    assert_eq!(at(&p, 1, 1), BLUE);
    let draw = Cmd::DrawIndexed {
        index_count: 6,
        instance_count: 1,
        start_index: 0,
        base_vertex: 3,
        start_instance: 0,
    };
    pass(&mut rig, RTV, GS_PASS, TRI2, 4, draw, true);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig, RT, 0);
    assert_eq!(at(&p, 8, 8), [64, 51, 96, 255], "primitive 1 over 0");
}
