//! Depth/stencil through the ring: depth attachments, D3D11 depth/stencil states (id 0 =
//! D3D11 default), stencil reference via SetDynamic, ClearDepthStencilView, depth-only
//! passes, and malformed depth commands.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Data, List};

const DVS: u32 = 90;
const DLAYOUT: u32 = 91;
const DVB: u32 = 92;
const DEPTH: u32 = 93;
const DSV: u32 = 94;
const NO_DEPTH: u32 = 95;
const STENCIL_WRITE: u32 = 96;
const STENCIL_EQUAL: u32 = 97;

// Triangles in DVB (3 vertices each).
const RED_NEAR: u32 = 0; // fullscreen, z 0.25
const GREEN_FAR: u32 = 1; // fullscreen, z 0.75
const BLUE_MID: u32 = 2; // fullscreen, z 0.5
const WHITE_CENTER: u32 = 3; // the canned center triangle, z 0.5

// BGRA
const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const CLEAR_BLUE: [u8; 4] = [255, 0, 0, 255];

fn stencil_state(func: u8, pass: u8) -> DepthStencilDesc {
    let face = StencilFace {
        fail: 1,
        depth_fail: 1,
        pass,
        func,
    };
    DepthStencilDesc {
        depth_enable: false,
        stencil_enable: true,
        stencil_read_mask: 0xff,
        stencil_write_mask: 0xff,
        front: face,
        back: face,
        ..Default::default()
    }
}

/// The canned scene plus a float3-position vertex shader, a 16x16 D24S8 depth texture
/// (+ DSV) and three depth/stencil states.
fn depth_rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let tri = |pts: [[f32; 2]; 3], z: f32, rgba: [f32; 4]| -> Vec<f32> {
        pts.iter()
            .flat_map(|p| [p[0], p[1], z].into_iter().chain(rgba))
            .collect()
    };
    // Clockwise as seen: front faces under D3D11's default rasterizer state.
    let full = [[-1.0, -1.0], [-1.0, 3.0], [3.0, -1.0]];
    let center = [[-0.5, -0.5], [0.0, 0.5], [0.5, -0.5]];
    let verts: Vec<f32> = [
        tri(full, 0.25, [1.0, 0.0, 0.0, 1.0]),
        tri(full, 0.75, [0.0, 1.0, 0.0, 1.0]),
        tri(full, 0.5, [0.0, 0.0, 1.0, 1.0]),
        tri(center, 0.5, [1.0, 1.0, 1.0, 1.0]),
    ]
    .concat();
    let verts = floats(&verts);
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
                bind_flags: 0x40,           // DEPTH_STENCIL
                ..tex_desc(44, SIZE, SIZE)  // R24G8_TYPELESS
            },
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: DSV,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: DEPTH,
                format: 45, // D24_UNORM_S8_UINT
                dimension: 3,
                ..Default::default()
            },
        },
        Cmd::CreateDepthStencilState {
            id: NO_DEPTH,
            desc: DepthStencilDesc::default(), // depth and stencil disabled
        },
        Cmd::CreateDepthStencilState {
            id: STENCIL_WRITE,
            desc: stencil_state(8, 3), // ALWAYS, REPLACE
        },
        Cmd::CreateDepthStencilState {
            id: STENCIL_EQUAL,
            desc: stencil_state(3, 1), // EQUAL, KEEP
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

/// A depth attachment: clear (depth 1, stencil 0) or load.
fn dsv(clear: bool) -> DepthAttachment {
    let load = if clear { 1 } else { 0 };
    DepthAttachment {
        dsv: DSV,
        depth_load: load,
        clear_depth: 1.0,
        stencil_load: load,
        clear_stencil: 0,
    }
}

/// One frame: clear colour blue, `depth` attachment, then each (depth/stencil state,
/// triangle, stencil ref) draw; returns the presented frame index.
fn frame(rig: &mut Rig, depth: DepthAttachment, draws: &[(u32, u32, u32)]) -> usize {
    let zeros = [0u8; 16];
    let mut cmds = vec![
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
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
    ];
    for &(dss, tri, stencil_ref) in draws {
        cmds.extend([
            Cmd::SetState {
                state: PipelineState {
                    vs: DVS,
                    input_layout: DLAYOUT,
                    depth_stencil: dss,
                    ..state()
                },
            },
            Cmd::SetDynamic {
                state: DynamicState {
                    blend_factor: [1.0; 4],
                    stencil_ref,
                },
            },
            Cmd::Draw {
                vertex_count: 3,
                instance_count: 1,
                start_vertex: 3 * tri,
                start_instance: 0,
            },
        ]);
    }
    cmds.extend([
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames.len() - 1
}

#[test]
fn default_depth_state_occludes_far_triangles() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = depth_rig();
    // id 0 = D3D11 default: depth test LESS with writes
    let i = frame(
        &mut rig,
        dsv(true),
        &[(0, RED_NEAR, 0), (0, GREEN_FAR, 0), (0, BLUE_MID, 0)],
    );
    let f = &rig.frames[i];
    assert_eq!(f.px(8, 8), RED);
    assert_eq!(f.px(0, 0), RED);
    // depth disabled: later draws win
    let i = frame(
        &mut rig,
        dsv(true),
        &[(NO_DEPTH, RED_NEAR, 0), (NO_DEPTH, GREEN_FAR, 0)],
    );
    assert_eq!(rig.frames[i].px(8, 8), GREEN);
    // no depth attachment: the default (depth-testing) state passes everything
    let i = frame(
        &mut rig,
        DepthAttachment::default(),
        &[(0, RED_NEAR, 0), (0, GREEN_FAR, 0)],
    );
    assert_eq!(rig.frames[i].px(8, 8), GREEN);
    assert_eq!(rig.stats().draws, 7);
}

#[test]
fn stencil_reference_comes_from_set_dynamic() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = depth_rig();
    let i = frame(
        &mut rig,
        dsv(true),
        &[
            (STENCIL_WRITE, WHITE_CENTER, 7), // stencil 7 under the center triangle
            (STENCIL_EQUAL, GREEN_FAR, 7),    // only where stencil == 7
            (STENCIL_EQUAL, RED_NEAR, 0),     // only where stencil == 0 (the clear)
        ],
    );
    let f = &rig.frames[i];
    assert_eq!(f.px(8, 8), GREEN, "center");
    assert_eq!(f.px(0, 0), RED, "corner");
    assert_eq!(f.px(15, 15), RED, "corner");
}

#[test]
fn depth_survives_passes_and_clear_depth_stencil_view_applies() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = depth_rig();
    // Out-of-pass clear to 0.5, then a pass that loads it: z 0.75 fails, z 0.25 passes.
    rig.exec_cmds(&[Cmd::ClearDepthStencilView {
        dsv: DSV,
        flags: 1,
        depth: 0.5,
        stencil: 0,
    }]);
    let i = frame(&mut rig, dsv(false), &[(0, GREEN_FAR, 0)]);
    assert_eq!(rig.frames[i].px(8, 8), CLEAR_BLUE);
    let i = frame(&mut rig, dsv(false), &[(0, RED_NEAR, 0)]);
    assert_eq!(rig.frames[i].px(8, 8), RED);

    // A depth-only pass (no colour targets, no pixel shader) writes z 0.25; a colour
    // pass loading it rejects z 0.5.
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&[]),
            depth: dsv(true),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: DVS,
                ps: 0,
                input_layout: DLAYOUT,
                ..state()
            },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&DVBS),
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 3 * RED_NEAR,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let i = frame(&mut rig, dsv(false), &[(0, BLUE_MID, 0)]);
    assert_eq!(rig.frames[i].px(8, 8), CLEAR_BLUE);
}

#[test]
fn malformed_depth_commands_are_errors() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = depth_rig();
    let bad_func = DepthStencilDesc {
        depth_enable: true,
        depth_func: 9,
        ..Default::default()
    };
    let bad_op = stencil_state(8, 0);
    let small = [ColorAttachment {
        rtv: RTV,
        load: LoadAction::Load,
        clear: [0.0; 4],
    }];
    rig.exec_cmds(&[
        Cmd::CreateView {
            id: 100,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: RT,
                dimension: 3,
                ..Default::default()
            },
        },
        Cmd::CreateView {
            id: 101,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(DEPTH),
        },
        Cmd::CreateDepthStencilState {
            id: 102,
            desc: bad_func,
        },
        Cmd::CreateDepthStencilState {
            id: 103,
            desc: bad_op,
        },
        Cmd::CreateTexture2D {
            id: 104,
            desc: tex_desc(40, 2, 2), // D32_FLOAT with too little data
            row_pitch: 0,
            init: Data::Inline(&[0; 15]),
        },
        Cmd::CreateTexture2D {
            id: 105,
            desc: tex_desc(40, 8, 8),
            row_pitch: 0,
            init: Data::None,
        },
        Cmd::CreateView {
            id: 106,
            kind: ViewKind::DepthStencil,
            desc: ViewDesc {
                resource: 105,
                dimension: 3,
                ..Default::default()
            },
        },
        Cmd::BeginPass {
            colors: List::Slice(&small),
            depth: DepthAttachment {
                dsv: 106, // 8x8 depth with a 16x16 target: accepted
                ..DepthAttachment::default()
            },
        },
        Cmd::BeginPass {
            colors: List::Slice(&[]),
            depth: DepthAttachment::default(),
        },
        Cmd::ClearDepthStencilView {
            dsv: RTV,
            flags: 1,
            depth: 0.0,
            stencil: 0,
        },
        Cmd::ClearDepthStencilView {
            dsv: DSV,
            flags: 1,
            depth: f32::NAN,
            stencil: 0,
        },
    ]);
    let bad = |op, what| ExecError::BadValue { op, what };
    assert_eq!(
        rig.take_errors(),
        vec![
            bad(op::CREATE_VIEW, "depth stencil view of a color texture"),
            bad(op::CREATE_VIEW, "render target view of a depth texture"),
            bad(op::CREATE_DEPTH_STENCIL_STATE, "depth function"),
            bad(op::CREATE_DEPTH_STENCIL_STATE, "stencil face"),
            bad(op::CREATE_TEXTURE2D, "update data shorter than the box"),
            // (an 8x8 depth with a 16x16 target is accepted: D3D9/D3D11 rasterize the
            // smallest attachment's area)
            // (a pass without attachments is D3D11's UAV-only rendering: accepted)
            ExecError::WrongKind {
                op: op::CLEAR_DSV,
                id: RTV,
                expected: "depth stencil view",
            },
            bad(op::CLEAR_DSV, "depth stencil clear"),
        ]
    );
    // still renders
    let i = frame(&mut rig, dsv(true), &[(0, RED_NEAR, 0)]);
    assert_eq!(rig.frames[i].px(8, 8), RED);
}

/// D3D11 pixel shader writing both SV_Target0 (from v1) and SV_Depth (fixed 0.25):
/// - With no DSV bound, D3D11 ignores SV_Depth and still writes colour; classic Metal would
///   reject `[[depth(...)]]` with `depthAttachmentPixelFormat = Invalid` without `drop_depth`.
/// - Drawing with the same PS when a DSV IS bound must still write SV_Depth = 0.25 (so a later
///   triangle at z = 0.5 is occluded even though the first draw's interpolated vertex z was 0.75),
///   proving the no-DSV variant / Metal 4 base is never reused with a DSV.
#[test]
fn pixel_shader_writing_depth_renders_without_dsv_and_still_writes_depth_with_dsv() {
    vmmate_gpulock::gpu_test_guard!();
    use vmmate_dxbc::ShaderKind::Pixel;
    use vmmate_dxbc::asm::{Asm, Opnd, Sig, o, shader, v};
    use vmmate_dxbc::opcodes::reg;

    const DEPTH_PS: u32 = 98;
    let mut a = Asm::new(Pixel, 5, 0);
    a.ins("mov", &[o(0, "xyzw"), v(1, "xyzw")])
        .ins(
            "mov",
            &[
                Opnd::scalar(reg::OUTPUT_DEPTH, &[]),
                Opnd::imm1(0.25f32.to_bits()),
            ],
        )
        .ins("ret", &[]);
    let ps = shader(
        &[
            Sig::f("SV_Position", 0, 1, 0, 0xf),
            Sig::f("COLOR", 0, 0, 1, 0xf),
        ],
        &[
            Sig::f("SV_Target", 0, 0, 0, 0xf),
            Sig::f("SV_Depth", 0, 0, 0xffff_ffff, 0x1),
        ],
        &a,
    );

    let mut rig = depth_rig();
    rig.exec_cmds(&[Cmd::CreateShader {
        id: DEPTH_PS,
        stage: ShaderStage::Pixel,
        dxbc: Data::Inline(&ps),
    }]);
    assert_eq!(rig.take_errors(), vec![]);

    let zeros = [0u8; 16];
    // 1. No DSV bound: colour output (GREEN) is still rendered with zero pipeline errors.
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetViewports {
            viewports: List::Slice(&VIEWPORT),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&DVBS),
        },
        Cmd::SetState {
            state: PipelineState {
                vs: DVS,
                ps: DEPTH_PS,
                input_layout: DLAYOUT,
                depth_stencil: NO_DEPTH,
                ..state()
            },
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 3 * GREEN_FAR,
            start_instance: 0,
        },
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(rig.frames[rig.frames.len() - 1].px(8, 8), GREEN);

    // 2. With DSV bound: GREEN_FAR has vertex z = 0.75, but DEPTH_PS writes SV_Depth = 0.25.
    // A subsequent WHITE_CENTER triangle at z = 0.5 must be occluded (LESS fails 0.5 < 0.25).
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: dsv(true),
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
        Cmd::SetState {
            state: PipelineState {
                vs: DVS,
                ps: DEPTH_PS,
                input_layout: DLAYOUT,
                depth_stencil: 0,
                ..state()
            },
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 3 * GREEN_FAR,
            start_instance: 0,
        },
        Cmd::SetState {
            state: PipelineState {
                vs: DVS,
                input_layout: DLAYOUT,
                depth_stencil: 0,
                ..state()
            },
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 3 * WHITE_CENTER,
            start_instance: 0,
        },
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        rig.frames[rig.frames.len() - 1].px(8, 8),
        GREEN,
        "SV_Depth = 0.25 must occlude z = 0.5 WHITE_CENTER"
    );
}

// ---------------------------------------------------------------- occlusion queries
// (docs/designs/gpu-occlusion.md; Ext::Occlusion)

use vmmate_gpucmd::Ext;
use vmmate_gpucmd::occlusion::{Dst, Occlusion};

const CELL_PAGE: usize = 16 << 10;

/// Page-aligned producer memory for occlusion cells or a copy's destination (leaked: the
/// executor keeps the cell region for its lifetime).
fn page() -> &'static mut [u64] {
    let layout = std::alloc::Layout::from_size_align(CELL_PAGE, CELL_PAGE).unwrap();
    // SAFETY: a fresh zeroed allocation of CELL_PAGE bytes, leaked.
    unsafe {
        let p = std::alloc::alloc_zeroed(layout);
        assert!(!p.is_null());
        std::slice::from_raw_parts_mut(p.cast::<u64>(), CELL_PAGE / 8)
    }
}

fn read(cells: &[u64], i: usize) -> u64 {
    // SAFETY: inside the slice; the GPU wrote it before the fence the test waited for.
    unsafe { std::ptr::read_volatile(&cells[i]) }
}

fn oq(rig: &mut Rig, o: Occlusion) {
    rig.push(&[Ext::Occlusion(o)]);
}

fn begin_pass(rig: &mut Rig, depth: DepthAttachment) {
    let zeros = [0u8; 16];
    rig.push(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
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
    ]);
}

fn draw(rig: &mut Rig, dss: u32, tri: u32) {
    rig.push(&[
        Cmd::SetState {
            state: PipelineState {
                vs: DVS,
                input_layout: DLAYOUT,
                depth_stencil: dss,
                ..state()
            },
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: 3 * tri,
            start_instance: 0,
        },
    ]);
}

/// Ends the frame with a Fence and waits for the GPU.
fn finish(rig: &mut Rig, fence: u64) {
    rig.push(&[Cmd::EndPass, Cmd::Fence { value: fence }]);
    rig.run();
    rig.exec.wait_idle(&rig.c);
    assert_eq!(rig.take_errors(), vec![]);
}

fn cells(rig: &mut Rig) -> &'static mut [u64] {
    let c = page();
    oq(
        rig,
        Occlusion::Cells {
            addr: c.as_ptr() as u64,
            len: CELL_PAGE as u64,
        },
    );
    c
}

#[test]
fn occlusion_counts_visible_and_occluded_samples() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = depth_rig();
    let c = cells(&mut rig);
    c.fill(0xdead);
    begin_pass(&mut rig, dsv(true));
    draw(&mut rig, 0, RED_NEAR); // depth 0.25 everywhere
    // 0: behind the red: nothing passes
    oq(
        &mut rig,
        Occlusion::Begin {
            cell: 0,
            binary: false,
        },
    );
    draw(&mut rig, 0, GREEN_FAR);
    oq(&mut rig, Occlusion::End { cell: 0 });
    // 1: no depth test: every sample of the 16x16 target
    oq(
        &mut rig,
        Occlusion::Begin {
            cell: 1,
            binary: false,
        },
    );
    draw(&mut rig, NO_DEPTH, GREEN_FAR);
    oq(&mut rig, Occlusion::End { cell: 1 });
    // 2: binary
    oq(
        &mut rig,
        Occlusion::Begin {
            cell: 2,
            binary: true,
        },
    );
    draw(&mut rig, NO_DEPTH, WHITE_CENTER);
    oq(&mut rig, Occlusion::End { cell: 2 });
    // 5: one center triangle; 3: two of them, across a pass break
    oq(
        &mut rig,
        Occlusion::Begin {
            cell: 5,
            binary: false,
        },
    );
    draw(&mut rig, NO_DEPTH, WHITE_CENTER);
    oq(&mut rig, Occlusion::End { cell: 5 });
    oq(
        &mut rig,
        Occlusion::Begin {
            cell: 3,
            binary: false,
        },
    );
    draw(&mut rig, NO_DEPTH, WHITE_CENTER);
    rig.push(&[Cmd::EndPass]);
    begin_pass(&mut rig, dsv(false));
    draw(&mut rig, NO_DEPTH, WHITE_CENTER);
    oq(&mut rig, Occlusion::End { cell: 3 });
    // 4: open over a pass break, nothing drawn
    oq(
        &mut rig,
        Occlusion::Begin {
            cell: 4,
            binary: false,
        },
    );
    oq(&mut rig, Occlusion::End { cell: 4 });
    finish(&mut rig, 1);
    let n = read(c, 5);
    assert!(n > 0 && n < 256, "center triangle samples: {n}");
    assert_eq!(read(c, 0), 0, "occluded");
    assert_eq!(read(c, 1), 256, "16x16, one sample each");
    assert_eq!(read(c, 2), 1, "binary");
    assert_eq!(read(c, 3), 2 * n, "a query across two encoders sums both");
    assert_eq!(read(c, 4), 0, "nothing drawn");
    assert_eq!(read(c, 6), 0xdead, "untouched cell");
    let s = rig.stats();
    assert!(
        s.occl_passes >= 2 && s.occl_sums >= 6,
        "{} {}",
        s.occl_passes,
        s.occl_sums
    );

    // D3D12 ResolveQueryData into producer memory, in stream order after the sums
    let dst = page();
    rig.exec_cmds(&[Ext::Occlusion(Occlusion::Copy {
        first: 0,
        count: 6,
        dst: Dst::Memory {
            addr: dst.as_ptr() as u64,
            len: CELL_PAGE as u64,
        },
    })]);
    rig.exec_cmds(&[Cmd::Fence { value: 2 }]);
    rig.exec.wait_idle(&rig.c);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(
        (0..6).map(|i| read(dst, i)).collect::<Vec<_>>(),
        (0..6).map(|i| read(c, i)).collect::<Vec<_>>()
    );
}

/// Metal resets the visibility slots an encoder uses when it begins: a slot an earlier
/// encoder of the same command buffer wrote must survive later encoders using other slots
/// (docs/designs/gpu-occlusion.md section 5; else run with VMMATE_GPU_OCCLUSION=2).
#[test]
fn occlusion_slots_survive_later_encoders() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = depth_rig();
    let c = cells(&mut rig);
    begin_pass(&mut rig, dsv(true));
    oq(
        &mut rig,
        Occlusion::Begin {
            cell: 0,
            binary: false,
        },
    );
    draw(&mut rig, NO_DEPTH, GREEN_FAR);
    oq(&mut rig, Occlusion::End { cell: 0 });
    rig.push(&[Cmd::EndPass]);
    begin_pass(&mut rig, dsv(false));
    draw(&mut rig, NO_DEPTH, RED_NEAR); // an encoder without a query
    rig.push(&[Cmd::EndPass]);
    begin_pass(&mut rig, dsv(false));
    oq(
        &mut rig,
        Occlusion::Begin {
            cell: 1,
            binary: false,
        },
    );
    draw(&mut rig, NO_DEPTH, GREEN_FAR);
    oq(&mut rig, Occlusion::End { cell: 1 });
    finish(&mut rig, 1);
    assert_eq!((read(c, 0), read(c, 1)), (256, 256));
}

#[test]
fn occlusion_rejects_bad_commands() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = depth_rig();
    rig.exec_cmds(&[Ext::Occlusion(Occlusion::Begin {
        cell: 0,
        binary: false,
    })]);
    assert_eq!(rig.take_errors().len(), 1, "no cell region yet");
    let c = cells(&mut rig);
    rig.run();
    rig.exec_cmds(&[Ext::Occlusion(Occlusion::Cells {
        addr: c.as_ptr() as u64,
        len: CELL_PAGE as u64,
    })]);
    assert_eq!(rig.take_errors().len(), 1, "a second region");
    rig.exec_cmds(&[Ext::Occlusion(Occlusion::Copy {
        first: (CELL_PAGE / 8) as u32 - 1,
        count: 2,
        dst: Dst::Buffer { id: DVB, offset: 0 },
    })]);
    assert_eq!(rig.take_errors().len(), 1, "past the region");
    // still renders
    let i = frame(&mut rig, dsv(true), &[(0, RED_NEAR, 0)]);
    assert_eq!(rig.frames[i].px(8, 8), RED);
}
