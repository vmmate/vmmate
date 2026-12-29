//! Geometry shaders as Metal mesh draws (vmmate-dxbc gs.rs): point -> quad expansion,
//! triangle strips from a list, layered rendering with SV_RenderTargetArrayIndex written
//! by the geometry shader, indexed and instanced draws. Exact bytes through Readback.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_dxbc::ShaderKind::Geometry;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

const GS_QUAD: u32 = 400;
const GS_LAYERS: u32 = 401;
const GS_PASS: u32 = 402;
const ARR: u32 = 403;
const ARR_RTV: u32 = 404;
const PTS: u32 = 405;
const IB: u32 = 406;
const OFF: u64 = 4096;
const GS_V1: u32 = 407;
const TRI3: u32 = 408;
const IB_CUT: u32 = 409;

fn vin(vertex: u32, register: u32, swz: &str) -> Opnd {
    Opnd::src(reg::INPUT, &[vertex, register], swz)
}

fn io() -> [Sig<'static>; 2] {
    [
        Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
        Sig::f("COLOR", 0, 0, 1, 0xf),
    ]
}

/// gs_4_0, point in, triangle strip out (maxvertexcount 4): a 0.5 x 0.5 (NDC) quad around
/// the point in its colour.
fn gs_point_quad() -> Vec<u8> {
    let mut a = Asm::new(Geometry, 4, 0);
    a.insc("dcl_gs_input_primitive", 1, &[])
        .insc("dcl_gs_output_primitive_topology", 5, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[4]);
    for (dx, dy) in [(-0.25, -0.25), (-0.25, 0.25), (0.25, -0.25), (0.25, 0.25)] {
        a.ins(
            "add",
            &[
                o(0, "xy"),
                vin(0, 0, "xyxx"),
                Opnd::immf([dx, dy, 0.0, 0.0]),
            ],
        )
        .ins("mov", &[o(0, "zw"), vin(0, 0, "xxzw")])
        .ins("mov", &[o(1, "xyzw"), vin(0, 1, "xyzw")])
        .ins("emit", &[]);
    }
    a.ins("cut", &[]).ins("ret", &[]);
    shader(&io(), &io(), &a)
}

/// gs_4_0, triangle in, triangle strip out (maxvertexcount 6): the triangle into layer 0
/// in its colour, then into layer 1 in green (SV_RenderTargetArrayIndex from the GS).
fn gs_layers() -> Vec<u8> {
    let mut a = Asm::new(Geometry, 4, 0);
    a.insc("dcl_gs_input_primitive", 3, &[])
        .insc("dcl_gs_output_primitive_topology", 5, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[6]);
    for layer in 0..2u32 {
        for i in 0..3 {
            a.ins("mov", &[o(0, "xyzw"), vin(i, 0, "xyzw")]);
            if layer == 0 {
                a.ins("mov", &[o(1, "xyzw"), vin(i, 1, "xyzw")]);
            } else {
                a.ins("mov", &[o(1, "xyzw"), Opnd::immf([0.0, 1.0, 0.0, 1.0])]);
            }
            a.ins("mov", &[o(2, "x"), Opnd::imm1(layer)])
                .ins("emit", &[]);
        }
        a.ins("cut", &[]);
    }
    a.ins("ret", &[]);
    let mut outs = io().to_vec();
    outs.push(Sig(
        "SV_RenderTargetArrayIndex",
        0,
        sv::RENDER_TARGET_ARRAY_INDEX,
        1,
        2,
        0x1,
    ));
    shader(&io(), &outs, &a)
}

/// gs_4_0, triangle in, triangle strip out (maxvertexcount 3): passes it through with
/// vPrim in red: colour = (prim id / 4, v.g, v.b, 1).
fn gs_passthrough() -> Vec<u8> {
    let mut a = Asm::new(Geometry, 4, 0);
    a.insc("dcl_gs_input_primitive", 3, &[])
        .insc("dcl_gs_output_primitive_topology", 5, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[3])
        .full("dcl_temps", 0, &[], &[], &[1])
        .ins(
            "utof",
            &[r(0, "x"), Opnd::scalar(reg::INPUT_PRIMITIVEID, &[])],
        )
        .ins(
            "mul",
            &[r(0, "x"), rs(0, "x"), Opnd::imm1(0.25f32.to_bits())],
        );
    for i in 0..3 {
        a.ins("mov", &[o(0, "xyzw"), vin(i, 0, "xyzw")])
            .ins("mov", &[o(1, "yzw"), vin(i, 1, "xyzw")])
            .ins("mov", &[o(1, "x"), rs(0, "x")])
            .ins("emit", &[]);
    }
    a.ins("ret", &[]);
    shader(&io(), &io(), &a)
}

/// gs_4_0, triangle in, triangle strip out (maxvertexcount 3): the triangle in input
/// vertex 1's colour (which vertex the input assembler made v[1] shows its order).
fn gs_v1_colour() -> Vec<u8> {
    let mut a = Asm::new(Geometry, 4, 0);
    a.insc("dcl_gs_input_primitive", 3, &[])
        .insc("dcl_gs_output_primitive_topology", 5, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[3]);
    for i in 0..3 {
        a.ins("mov", &[o(0, "xyzw"), vin(i, 0, "xyzw")])
            .ins("mov", &[o(1, "xyzw"), vin(1, 1, "xyzw")])
            .ins("emit", &[]);
    }
    a.ins("ret", &[]);
    shader(&io(), &io(), &a)
}

fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    #[rustfmt::skip]
    let pts = floats(&[
        -0.5,  0.5,  1.0, 0.0, 0.0, 1.0,
         0.5, -0.5,  0.0, 1.0, 0.0, 1.0,
    ]);
    // indices 0, 1, 2 after two dummies (bound at a 2-byte offset, start index 1)
    let idx: Vec<u8> = [7u16, 7, 0, 1, 2, 0]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let (quad, layers, pass) = (gs_point_quad(), gs_layers(), gs_passthrough());
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: GS_QUAD,
            stage: ShaderStage::Geometry,
            dxbc: Data::Inline(&quad),
        },
        Cmd::CreateShader {
            id: GS_LAYERS,
            stage: ShaderStage::Geometry,
            dxbc: Data::Inline(&layers),
        },
        Cmd::CreateShader {
            id: GS_PASS,
            stage: ShaderStage::Geometry,
            dxbc: Data::Inline(&pass),
        },
        Cmd::CreateBuffer {
            id: PTS,
            desc: BufferDesc {
                size: pts.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&pts),
        },
        Cmd::CreateBuffer {
            id: IB,
            desc: BufferDesc {
                size: idx.len() as u32,
                bind_flags: 2,
                ..Default::default()
            },
            init: Data::Inline(&idx),
        },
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

/// One pass on `rtv` (cleared blue): `gs` bound, vertex buffer `vb`, `draw`.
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
    let zeros = floats(&[0.0; 4]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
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
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &zeros,
        },
    ]);
    if indexed {
        rig.exec_cmds(&[Cmd::SetIndexBuffer {
            buffer: IB,
            format: 57, // R16_UINT
            offset: 2,
        }]);
    }
    rig.exec_cmds(&[Ext::SetGeometryShader { shader: gs }]);
    rig.exec_cmds(&[draw, Cmd::EndPass]);
}

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];

/// With the xlate pool on, a geometry pipeline from the manifest is built before its first draw.
#[test]
fn a_geometry_pipeline_prewarms_with_the_xlate_pool() {
    vmmate_gpulock::gpu_test_guard!();
    prewarms_at_first_draw_with_the_pool("gs", &rig, &|r| {
        let draw = Cmd::Draw {
            vertex_count: 2,
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        };
        pass(r, RTV, GS_QUAD, PTS, 1, draw, false);
    });
}

#[test]
fn points_expand_to_quads() {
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
fn geometry_shader_writes_the_render_target_array_index() {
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
    // canned triangle colour (0.4, 0.2, 0.5) * cb (1, 1, 1, 1)
    let canned = [102, 51, 128, 255];
    let s0 = pixels(&mut rig, ARR, 0);
    let s1 = pixels(&mut rig, ARR, 1);
    assert_eq!(at(&s0, 8, 8), canned, "layer 0: the triangle");
    assert_eq!(at(&s1, 8, 8), GREEN, "layer 1: the green copy");
    assert_eq!(at(&s0, 1, 1), BLUE);
    assert_eq!(at(&s1, 1, 1), BLUE);
}

/// Indexed (16-bit indices at a 2-byte offset), base vertex, instancing and SV_PrimitiveID:
/// primitive 0 = vertices (0, 1, 2) of the strip buffer, both instances drawn on top.
#[test]
fn indexed_instanced_draws_through_a_geometry_shader() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    let draw = Cmd::DrawIndexed {
        index_count: 3,
        instance_count: 2,
        start_index: 1,
        base_vertex: 0,
        start_instance: 0,
    };
    pass(&mut rig, RTV, GS_PASS, VB, 4, draw, true);
    assert_eq!(rig.take_errors(), vec![]);
    let p = pixels(&mut rig, RT, 0);
    // prim id 0 -> red 0; green / blue from the canned colour
    assert_eq!(at(&p, 8, 8), [0, 51, 128, 255]);
    assert_eq!(at(&p, 1, 1), BLUE);
    // a triangle-strip draw of the same three vertices (one primitive)
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    pass(&mut rig, RTV, GS_PASS, VB, 5, draw, false);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(at(&pixels(&mut rig, RT, 0), 8, 8), [0, 51, 128, 255]);
}

/// Geometry shader draws, non-indexed and indexed, under Metal's API validation: the
/// object function declares the index buffer (`vmm_ib`) on every draw, so non-indexed
/// draws bind a dummy there (an unbound slot aborted with "missing Buffer binding at
/// index 1 for vmm_ib[0]", 2026-10-30).
#[test]
fn geometry_draws_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&[
        "points_expand_to_quads",
        "geometry_shader_writes_the_render_target_array_index",
        "indexed_instanced_draws_through_a_geometry_shader",
        "strip_cuts_drop_primitives_through_a_geometry_shader",
        "long_strip_after_a_cut_keeps_its_winding",
    ]);
}

/// Indexed triangle strips with the cut index through a geometry shader (D3D's strip
/// cut): primitives holding 0xffff are dropped, never fetched as vertex 65535 (the
/// executor's CPU range check skips cut indices, so the object function read
/// 65535 x stride bytes past the vertex buffer before), and the strip after the cut
/// starts with even winding parity (v[1] = its second vertex).
#[test]
fn strip_cuts_drop_primitives_through_a_geometry_shader() {
    vmmate_gpulock::gpu_test_guard!();
    // a cut at place 2: primitives 0..2 hold it, primitive 3 = (0, 1, 2) starts a strip
    // at an odd place of the draw
    let p = cut_strip(&[0u16, 1, 0xffff, 0, 1, 2]);
    assert_eq!(
        at(&p, 8, 8),
        GREEN,
        "the strip after the cut, vertex 1 as v[1]"
    );
    assert_eq!(at(&p, 1, 1), BLUE);
    assert_eq!(at(&p, 8, 1), BLUE);
}

/// A strip longer than 4096 indices after its cut keeps D3D's winding: 5000 degenerate
/// triangles (vertex 0 repeated), then (0, 1, 2) at an even place of the strip but an odd
/// place of the draw (32-bit indices; the parity comes from the host's cut table).
#[test]
fn long_strip_after_a_cut_keeps_its_winding() {
    vmmate_gpulock::gpu_test_guard!();
    let mut idx = vec![0u32, 0, 0xffff_ffff];
    idx.extend(std::iter::repeat_n(0u32, 5000));
    idx.extend([0, 1, 2]);
    let bytes: Vec<u8> = idx.iter().flat_map(|i| i.to_le_bytes()).collect();
    let p = cut_strip_with(&bytes, 42); // R32_UINT
    assert_eq!(at(&p, 8, 8), GREEN, "the last triangle, vertex 1 as v[1]");
    assert_eq!(at(&p, 1, 1), BLUE);
}

/// [`cut_strip_with`] for 16-bit indices.
fn cut_strip(idx: &[u16]) -> Vec<[u8; 4]> {
    let bytes: Vec<u8> = idx.iter().flat_map(|i| i.to_le_bytes()).collect();
    cut_strip_with(&bytes, 57) // R16_UINT
}

/// One indexed triangle-strip draw of `idx` (DXGI index `format`) through `gs_v1_colour`
/// over a red / green / white triangle: the render target's pixels.
fn cut_strip_with(idx: &[u8], format: u32) -> Vec<[u8; 4]> {
    let mut rig = rig();
    #[rustfmt::skip]
    let tri = floats(&[
        -0.5, -0.5,  1.0, 0.0, 0.0, 1.0,
         0.0,  0.5,  0.0, 1.0, 0.0, 1.0,
         0.5, -0.5,  1.0, 1.0, 1.0, 1.0,
    ]);
    let index_count = (idx.len() / if format == 42 { 4 } else { 2 }) as u32;
    let gs = gs_v1_colour();
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: GS_V1,
            stage: ShaderStage::Geometry,
            dxbc: Data::Inline(&gs),
        },
        Cmd::CreateBuffer {
            id: TRI3,
            desc: BufferDesc {
                size: tri.len() as u32,
                bind_flags: 1,
                ..Default::default()
            },
            init: Data::Inline(&tri),
        },
        Cmd::CreateBuffer {
            id: IB_CUT,
            desc: BufferDesc {
                size: idx.len() as u32,
                bind_flags: 2,
                ..Default::default()
            },
            init: Data::Inline(idx),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let colors = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Clear,
        clear: [0.0, 0.0, 1.0, 1.0],
    }];
    let vbs = [VertexBuffer {
        buffer: TRI3,
        stride: 24,
        offset: 0,
    }];
    let ones = floats(&[1.0; 4]);
    let zeros = floats(&[0.0; 4]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&colors),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState {
                topology: 5,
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
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &zeros,
        },
        Cmd::SetIndexBuffer {
            buffer: IB_CUT,
            format,
            offset: 0,
        },
    ]);
    rig.exec_cmds(&[Ext::SetGeometryShader { shader: GS_V1 }]);
    rig.exec_cmds(&[
        Cmd::DrawIndexed {
            index_count,
            instance_count: 1,
            start_index: 0,
            base_vertex: 0,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    pixels(&mut rig, RT, 0)
}
