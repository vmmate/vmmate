//! Stream output (protocol 1.7): a vertex shader's primitives passed through to a target,
//! a geometry shader's strips written as lists in draw order, appends across draws,
//! explicit offsets, the overflow cut, two targets, and a geometry shader whose output
//! count varies (invocations append through the target's counter), offsets past the end
//! (nothing written), counters that stop at an overflow (DrawAuto draws what was
//! written), and appends into two targets (one reservation for both). Exact words
//! through Readback.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_dxbc::ShaderKind::Geometry;
use vmmate_dxbc::asm::*;
use vmmate_dxbc::opcodes::reg;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Command, Data, Ext, List};

const GS_QUAD: u32 = 500;
const GS_VAR: u32 = 501;
const SO_VS: u32 = 502;
const SO_QUAD: u32 = 503;
const SO_QUAD_RAST: u32 = 504;
const SO_VAR: u32 = 505;
const SO_TWO: u32 = 506;
const PTS: u32 = 510;
const T0: u32 = 511;
const T1: u32 = 512;
const SMALL: u32 = 513;
const SO_VAR_TWO: u32 = 507;
const AUTO: u32 = 514;
const ONE: u32 = 515;
const GS_VAR2: u32 = 516;
const SO_VAR2: u32 = 517;
const OFF: u64 = 8192;

fn vin(vertex: u32, register: u32, swz: &str) -> Opnd {
    Opnd::src(reg::INPUT, &[vertex, register], swz)
}

fn io() -> [Sig<'static>; 2] {
    [
        Sig::f("SV_Position", 0, sv::POSITION, 0, 0xf),
        Sig::f("COLOR", 0, 0, 1, 0xf),
    ]
}

/// gs_4_0, point in, triangle strip out (4 vertices: 2 triangles): x + dx, y + dy.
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

/// gs_4_0, point in, point list out: emits the point only when its red is nonzero.
fn gs_variable() -> Vec<u8> {
    let mut a = Asm::new(Geometry, 4, 0);
    a.insc("dcl_gs_input_primitive", 1, &[])
        .insc("dcl_gs_output_primitive_topology", 1, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[1])
        .insc("if", 0x80, &[vin(0, 1, "xxxx")])
        .ins("mov", &[o(0, "xyzw"), vin(0, 0, "xyzw")])
        .ins("mov", &[o(1, "xyzw"), vin(0, 1, "xyzw")])
        .ins("emit", &[])
        .ins("endif", &[])
        .ins("ret", &[]);
    shader(&io(), &io(), &a)
}

/// gs_4_0, point in, point list out: emits the point twice when its red is nonzero
/// (two primitives from one invocation).
fn gs_variable_twice() -> Vec<u8> {
    let mut a = Asm::new(Geometry, 4, 0);
    a.insc("dcl_gs_input_primitive", 1, &[])
        .insc("dcl_gs_output_primitive_topology", 1, &[])
        .full("dcl_max_output_vertex_count", 0, &[], &[], &[2])
        .insc("if", 0x80, &[vin(0, 1, "xxxx")]);
    for _ in 0..2 {
        a.ins("mov", &[o(0, "xyzw"), vin(0, 0, "xyzw")])
            .ins("mov", &[o(1, "xyzw"), vin(0, 1, "xyzw")])
            .ins("emit", &[]);
    }
    a.ins("endif", &[]).ins("ret", &[]);
    shader(&io(), &io(), &a)
}

fn target(id: u32, size: u32) -> Cmd<'static> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size,
            bind_flags: 0x10, // STREAM_OUTPUT
            ..Default::default()
        },
        init: Data::None,
    }
}

fn rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    #[rustfmt::skip]
    let pts = floats(&[
        -0.5,  0.5,  1.0, 0.0, 0.0, 1.0,
         0.5, -0.5,  0.0, 1.0, 0.0, 1.0,
         0.25, 0.25, 0.5, 0.0, 1.0, 1.0,
    ]);
    let (quad, var, var2) = (gs_point_quad(), gs_variable(), gs_variable_twice());
    // position xyzw, then COLOR.xyz
    let pos_color = [
        SoDecl {
            register: 0,
            lane: 0,
            count: 4,
            slot: 0,
        },
        SoDecl {
            register: 1,
            lane: 0,
            count: 3,
            slot: 0,
        },
    ];
    let pos_xy = [SoDecl {
        register: 0,
        lane: 0,
        count: 2,
        slot: 0,
    }];
    // position.xy to slot 0, COLOR.x to slot 1
    let var_two = [
        SoDecl {
            register: 0,
            lane: 0,
            count: 2,
            slot: 0,
        },
        SoDecl {
            register: 1,
            lane: 0,
            count: 1,
            slot: 1,
        },
    ];
    // COLOR.y to slot 0 (after a 1-word gap), position.xy to slot 1
    let two = [
        SoDecl {
            register: 0xff,
            lane: 0,
            count: 1,
            slot: 0,
        },
        SoDecl {
            register: 1,
            lane: 1,
            count: 1,
            slot: 0,
        },
        SoDecl {
            register: 0,
            lane: 0,
            count: 2,
            slot: 1,
        },
    ];
    rig.exec_cmds(&[
        Cmd::CreateShader {
            id: GS_QUAD,
            stage: ShaderStage::Geometry,
            dxbc: Data::Inline(&quad),
        },
        Cmd::CreateShader {
            id: GS_VAR,
            stage: ShaderStage::Geometry,
            dxbc: Data::Inline(&var),
        },
        Cmd::CreateShader {
            id: GS_VAR2,
            stage: ShaderStage::Geometry,
            dxbc: Data::Inline(&var2),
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
        target(T0, 1024),
        target(T1, 1024),
        target(SMALL, 5 * 8),
        // stream output and vertex buffer
        Cmd::CreateBuffer {
            id: AUTO,
            desc: BufferDesc {
                size: 5 * 8,
                bind_flags: 0x11,
                ..Default::default()
            },
            init: Data::None,
        },
        // room for one COLOR.x
        target(ONE, 4),
    ]);
    rig.exec_cmds(&[
        Ext::CreateStreamOutput {
            id: SO_VS,
            shader: VS,
            rasterize: false,
            strides: [0; 4],
            entries: List::Slice(&pos_color),
        },
        Ext::CreateStreamOutput {
            id: SO_QUAD,
            shader: GS_QUAD,
            rasterize: false,
            strides: [0; 4],
            entries: List::Slice(&pos_xy),
        },
        Ext::CreateStreamOutput {
            id: SO_QUAD_RAST,
            shader: GS_QUAD,
            rasterize: true,
            strides: [16, 0, 0, 0],
            entries: List::Slice(&pos_xy),
        },
        Ext::CreateStreamOutput {
            id: SO_VAR,
            shader: GS_VAR,
            rasterize: false,
            strides: [0; 4],
            entries: List::Slice(&pos_xy),
        },
        Ext::CreateStreamOutput {
            id: SO_VAR2,
            shader: GS_VAR2,
            rasterize: false,
            strides: [0; 4],
            entries: List::Slice(&pos_xy),
        },
        Ext::CreateStreamOutput {
            id: SO_VAR_TWO,
            shader: GS_VAR,
            rasterize: false,
            strides: [0; 4],
            entries: List::Slice(&var_two),
        },
        Ext::CreateStreamOutput {
            id: SO_TWO,
            shader: VS,
            rasterize: false,
            strides: [0; 4],
            entries: List::Slice(&two),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

fn words(rig: &mut Rig, buffer: u32, n: usize) -> Vec<f32> {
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
        .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
        .collect()
}

fn targets(rig: &mut Rig, buffers: [u32; 4], offsets: [u32; 4]) {
    rig.exec_cmds(&[Ext::SetStreamOutputTargets { buffers, offsets }]);
}

/// One pass: `so` bound as the geometry stage, vertex buffer `vb` (24-byte stride),
/// `topology`, `count` vertices from `start`.
fn draw(rig: &mut Rig, so: u32, vb: u32, topology: u32, start: u32, count: u32) {
    pass(
        rig,
        so,
        vb,
        24,
        topology,
        Cmd::Draw {
            vertex_count: count,
            instance_count: 1,
            start_vertex: start,
            start_instance: 0,
        },
    );
}

/// One pass of `draw` (a Cmd::Draw or Ext::DrawAuto) with `so`, `vb` (`stride`) and
/// `topology`.
fn pass<C: Command>(rig: &mut Rig, so: u32, vb: u32, stride: u32, topology: u32, draw: C) {
    let vbs = [VertexBuffer {
        buffer: vb,
        stride,
        offset: 0,
    }];
    let ones = floats(&[1.0; 4]);
    let zeros = floats(&[0.0; 4]);
    rig.exec_cmds(&[
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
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
    rig.exec_cmds(&[Ext::SetGeometryShader { shader: so }]);
    rig.exec_cmds(&[draw]);
    rig.exec_cmds(&[Cmd::EndPass]);
    assert_eq!(rig.take_errors(), vec![]);
}

#[test]
fn vertex_shader_primitives_stream_in_order() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    targets(&mut rig, [T0, 0, 0, 0], [0; 4]);
    draw(&mut rig, SO_VS, VB, 4, 0, 3);
    let w = words(&mut rig, T0, 7 * 3);
    // the canned triangle: (x, y, 0, 1) + colour (0.4, 0.2, 0.5) * vs cb (1, 1, 1)
    #[rustfmt::skip]
    let want = [
        -0.5, -0.5, 0.0, 1.0, 0.4, 0.2, 0.5,
         0.0,  0.5, 0.0, 1.0, 0.4, 0.2, 0.5,
         0.5, -0.5, 0.0, 1.0, 0.4, 0.2, 0.5,
    ];
    assert_eq!(w, want);
    assert!(rig.stats().so_draws >= 1);
}

#[test]
fn geometry_shader_strips_stream_as_lists_and_appends() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    targets(&mut rig, [T0, 0, 0, 0], [0; 4]);
    // points 0 and 1: 2 triangles each, 6 vertices of (x, y)
    draw(&mut rig, SO_QUAD, PTS, 1, 0, 2);
    // the next draw appends (point 2)
    draw(&mut rig, SO_QUAD, PTS, 1, 2, 1);
    let w = words(&mut rig, T0, 2 * 18 + 2);
    let quad = |x: f32, y: f32| {
        let c = [
            (x - 0.25, y - 0.25),
            (x - 0.25, y + 0.25),
            (x + 0.25, y - 0.25),
            (x + 0.25, y + 0.25),
        ];
        // strip (0, 1, 2), (1, 2, 3) as lists; the odd one keeps its winding: (1, 3, 2)
        [0, 1, 2, 1, 3, 2]
            .iter()
            .flat_map(|&i| [c[i].0, c[i].1])
            .collect::<Vec<f32>>()
    };
    let mut want = quad(-0.5, 0.5);
    want.extend(quad(0.5, -0.5));
    want.extend(quad(0.25, 0.25));
    want.extend([0.0, 0.0]);
    assert_eq!(w, want);
}

#[test]
fn explicit_offset_and_overflow() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // 40 bytes from offset 8: room for 4 points of 8 bytes, i.e. 1 of the 2-triangle quads
    // (6 vertices = 48 bytes) does not fit: nothing is written
    targets(&mut rig, [SMALL, 0, 0, 0], [8, 0, 0, 0]);
    draw(&mut rig, SO_VS, VB, 4, 0, 3);
    let w = words(&mut rig, SMALL, 10);
    assert_eq!(
        w, [0.0; 10],
        "a triangle of 3 x 28 bytes does not fit in 32"
    );
    // a quad's 2 triangles of 3 x 8 bytes from offset 16: the first fits, the second not
    targets(&mut rig, [SMALL, 0, 0, 0], [16, 0, 0, 0]);
    draw(&mut rig, SO_QUAD, PTS, 1, 0, 1);
    let w = words(&mut rig, SMALL, 10);
    #[rustfmt::skip]
    let want = [0.0, 0.0, 0.0, 0.0, -0.75, 0.25, -0.75, 0.75, -0.25, 0.25];
    assert_eq!(w, want);
}

#[test]
fn two_targets_and_gaps() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // a recognisable pattern where the gap is
    rig.exec_cmds(&[Cmd::UpdateSubresource {
        id: T0,
        subresource: 0,
        dst_box: Some(Box3 {
            left: 0,
            top: 0,
            front: 0,
            right: 32,
            bottom: 1,
            back: 1,
        }),
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(&floats(&[9.0; 8])),
    }]);
    targets(&mut rig, [T0, T1, 0, 0], [0; 4]);
    draw(&mut rig, SO_TWO, VB, 4, 0, 3);
    let a = words(&mut rig, T0, 6);
    assert_eq!(a, [9.0, 0.2, 9.0, 0.2, 9.0, 0.2]);
    let b = words(&mut rig, T1, 6);
    assert_eq!(b, [-0.5, -0.5, 0.0, 0.5, 0.5, -0.5]);
}

#[test]
fn variable_output_appends_through_the_counter() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    targets(&mut rig, [T0, 0, 0, 0], [0; 4]);
    // reds 1, 0, 0.5: points 0 and 2 are emitted (order within the draw may vary)
    draw(&mut rig, SO_VAR, PTS, 1, 0, 3);
    // then a fixed-count draw continues after them
    draw(&mut rig, SO_QUAD, PTS, 1, 1, 1);
    let w = words(&mut rig, T0, 4 + 12 + 2);
    let mut first: Vec<(f32, f32)> = w[..4].chunks(2).map(|c| (c[0], c[1])).collect();
    first.sort_by(|a, b| a.partial_cmp(b).unwrap());
    assert_eq!(first, [(-0.5, 0.5), (0.25, 0.25)]);
    assert_eq!(&w[4..6], &[0.25, -0.75], "the quad of point 1 follows");
    assert_eq!(&w[16..], &[0.0, 0.0]);
}

#[test]
fn rasterized_stream_draws_too() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    targets(&mut rig, [T0, 0, 0, 0], [0; 4]);
    draw(&mut rig, SO_QUAD_RAST, PTS, 1, 0, 1);
    let w = words(&mut rig, T0, 4);
    // 16-byte stride: x, y, then 2 words left alone
    assert_eq!(w, [-0.75, 0.25, 0.0, 0.0]);
    let len = u64::from(SIZE * SIZE * 4);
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
    let px = |x: u32, y: u32| {
        let i = OFF as usize + ((y * SIZE + x) * 4) as usize;
        [
            rig.heap[i],
            rig.heap[i + 1],
            rig.heap[i + 2],
            rig.heap[i + 3],
        ]
    };
    assert_eq!(px(4, 4), [255, 0, 0, 255], "the red quad");
    assert_eq!(px(12, 12), [0, 0, 255, 255], "clear colour elsewhere");
}

#[test]
fn offset_past_the_end_writes_nothing() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // an offset near 2^32: positions computed from it must not wrap (two points of 8
    // bytes from one invocation: the second's position wraps to the buffer's start in
    // 32 bits), with appending invocations and with fixed placement alike
    targets(&mut rig, [SMALL, 0, 0, 0], [0xFFFF_FFF8, 0, 0, 0]);
    draw(&mut rig, SO_VAR2, PTS, 1, 0, 3);
    targets(&mut rig, [SMALL, 0, 0, 0], [0xFFFF_FFF8, 0, 0, 0]);
    draw(&mut rig, SO_QUAD, PTS, 1, 0, 3);
    assert_eq!(words(&mut rig, SMALL, 10), [0.0; 10]);
}

#[test]
fn draw_auto_counts_only_what_was_written() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // one target, 8 bytes of room from offset 32: one of the two emitted points fits
    // (filled 40); DrawAuto with 16-byte vertices draws 2, whose quads stream to T0
    targets(&mut rig, [AUTO, 0, 0, 0], [32, 0, 0, 0]);
    draw(&mut rig, SO_VAR, PTS, 1, 0, 3);
    let w = words(&mut rig, AUTO, 10);
    assert_eq!(&w[..8], &[0.0; 8]);
    assert!(
        w[8..] == [-0.5, 0.5] || w[8..] == [0.25, 0.25],
        "one emitted point: {w:?}"
    );
    targets(&mut rig, [T0, 0, 0, 0], [0; 4]);
    pass(&mut rig, SO_QUAD, AUTO, 16, 1, Ext::DrawAuto);
    let w = words(&mut rig, T0, 36);
    assert!(w[..24].iter().all(|&x| x != 0.0), "two quads: {w:?}");
    assert_eq!(&w[24..], &[0.0; 12], "no third vertex");
    // two targets, the second with room for one COLOR.x: one point is written to both,
    // and the first target's filled size is 8 (the second point's reservation that did
    // not fit the other target does not count): DrawAuto with 16-byte vertices draws none
    targets(&mut rig, [AUTO, ONE, 0, 0], [0; 4]);
    draw(&mut rig, SO_VAR_TWO, PTS, 1, 0, 3);
    targets(&mut rig, [T1, 0, 0, 0], [0; 4]);
    pass(&mut rig, SO_QUAD, AUTO, 16, 1, Ext::DrawAuto);
    assert_eq!(words(&mut rig, T1, 12), [0.0; 12], "8 bytes are no vertex");
}

#[test]
fn appends_into_two_targets_reserve_together() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // ONE has room for one COLOR.x: of the two emitted points only one is written, to
    // both targets (the same point), and T0 gets nothing else
    targets(&mut rig, [T0, ONE, 0, 0], [0; 4]);
    draw(&mut rig, SO_VAR_TWO, PTS, 1, 0, 3);
    let pos = words(&mut rig, T0, 4);
    let red = words(&mut rig, ONE, 1);
    let pair = (pos[0], pos[1], red[0]);
    assert!(
        pair == (-0.5, 0.5, 1.0) || pair == (0.25, 0.25, 0.5),
        "one point in both targets: {pos:?} {red:?}"
    );
    assert_eq!(&pos[2..], &[0.0, 0.0], "nothing past the overflow");
    // T0 keeps appending (offset -1) with a roomy second target: its next points follow
    // the one written, with no hole where the reservation that did not fit was
    targets(&mut rig, [T0, T1, 0, 0], [u32::MAX, 0, 0, 0]);
    draw(&mut rig, SO_VAR_TWO, PTS, 1, 0, 3);
    let pos = words(&mut rig, T0, 8);
    let red = words(&mut rig, T1, 3);
    for i in 0..2 {
        let pair = (pos[2 + 2 * i], pos[3 + 2 * i], red[i]);
        assert!(
            pair == (-0.5, 0.5, 1.0) || pair == (0.25, 0.25, 0.5),
            "point {i} of the second draw in both targets: {pos:?} {red:?}"
        );
    }
    assert_eq!(&pos[6..], &[0.0, 0.0]);
    // two appending draws into two roomy targets: the second continues where the first
    // ended in each (filled sizes read back between them)
    targets(&mut rig, [T0, T1, 0, 0], [0; 4]);
    draw(&mut rig, SO_VAR_TWO, PTS, 1, 0, 3);
    draw(&mut rig, SO_VAR_TWO, PTS, 1, 0, 3);
    let pos = words(&mut rig, T0, 10);
    let red = words(&mut rig, T1, 5);
    for i in 0..4 {
        let pair = (pos[2 * i], pos[2 * i + 1], red[i]);
        assert!(
            pair == (-0.5, 0.5, 1.0) || pair == (0.25, 0.25, 0.5),
            "point {i} in both targets: {pos:?} {red:?}"
        );
    }
    assert_eq!(&pos[8..], &[0.0, 0.0]);
    assert_eq!(red[4], 0.0);
}

/// Ext::ReadStreamOutputStatistics (1.8): (primitives needed, primitives written) of the
/// stream-output draws so far.
fn so_stats(rig: &mut Rig) -> (u32, u32) {
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::ReadStreamOutputStatistics { offset: OFF }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.take_errors(), vec![]);
    let w = &rig.heap[OFF as usize..OFF as usize + 8];
    (
        u32::from_le_bytes(w[..4].try_into().unwrap()),
        u32::from_le_bytes(w[4..].try_into().unwrap()),
    )
}

#[test]
fn a_declared_slot_without_a_buffer_counts_as_full() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // SO_TWO writes slots 0 and 1; only slot 0 has a buffer: nothing is written
    targets(&mut rig, [T0, 0, 0, 0], [0; 4]);
    draw(&mut rig, SO_TWO, VB, 4, 0, 3);
    assert_eq!(words(&mut rig, T0, 6), [0.0; 6]);
    // the same with appending invocations, which still count what they needed
    targets(&mut rig, [T0, 0, 0, 0], [0; 4]);
    draw(&mut rig, SO_VAR_TWO, PTS, 1, 0, 3);
    assert_eq!(words(&mut rig, T0, 4), [0.0; 4]);
    // the fixed-output triangle and the 2 points: needed, none written
    assert_eq!(so_stats(&mut rig), (3, 0));
    // a fixed-output draw with no target and nothing rasterized still counts (1 point:
    // 2 triangles of its quad)
    targets(&mut rig, [0; 4], [0; 4]);
    draw(&mut rig, SO_QUAD, PTS, 1, 0, 1);
    assert_eq!(so_stats(&mut rig), (5, 0));
    // and what it writes
    targets(&mut rig, [T0, 0, 0, 0], [0; 4]);
    draw(&mut rig, SO_QUAD, PTS, 1, 0, 1);
    assert_eq!(so_stats(&mut rig), (7, 2));
}

#[test]
fn an_invocation_writes_the_primitives_that_fit() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = rig();
    // room for one 8-byte point from offset 32: of an invocation's two points the first
    // is written and the stream stops (the counter at the end, nothing else written)
    targets(&mut rig, [SMALL, 0, 0, 0], [32, 0, 0, 0]);
    draw(&mut rig, SO_VAR2, PTS, 1, 0, 3);
    let w = words(&mut rig, SMALL, 10);
    assert_eq!(&w[..8], &[0.0; 8]);
    assert!(
        w[8..] == [-0.5, 0.5] || w[8..] == [0.25, 0.25],
        "one point: {w:?}"
    );
    // 2 invocations x 2 points needed, 1 written
    assert_eq!(so_stats(&mut rig), (4, 1));
    // a stream with no target and nothing rasterized still counts what it needed
    targets(&mut rig, [0; 4], [0; 4]);
    draw(&mut rig, SO_VAR2, PTS, 1, 0, 3);
    assert_eq!(so_stats(&mut rig), (8, 1));
}

/// Every stream-output draw above under Metal's API validation (DrawAuto and Draw are
/// non-indexed: the object function's index buffer slot gets a dummy; 2026-10-30
/// "missing Buffer binding at index 1 for vmm_ib[0]").
#[test]
fn stream_output_draws_pass_metal_validation() {
    vmmate_gpulock::gpu_test_guard!();
    passes_metal_validation(&[
        "vertex_shader_primitives_stream_in_order",
        "geometry_shader_strips_stream_as_lists_and_appends",
        "explicit_offset_and_overflow",
        "two_targets_and_gaps",
        "variable_output_appends_through_the_counter",
        "rasterized_stream_draws_too",
        "offset_past_the_end_writes_nothing",
        "draw_auto_counts_only_what_was_written",
        "appends_into_two_targets_reserve_together",
        "a_declared_slot_without_a_buffer_counts_as_full",
        "an_invocation_writes_the_primitives_that_fit",
    ]);
}

// ------------------------------------------------- the host-wide GS/stream-output token

/// Set in a child process to the one test it runs ([`in_child`]).
const CHILD: &str = "VMMATE_TEST_SO_SERIAL_CHILD";

/// Whether this process is `test`'s child.
fn is_child(test: &str) -> bool {
    std::env::var(CHILD).as_deref() == Ok(test)
}

/// Reruns `test` (an exact name in this binary) in a child process with `set` in its
/// environment and `unset` removed (the switch is read once per process, soserial.rs `on`),
/// and fails unless the child ran that one test and it passed. The child inherits the
/// gpu-tests lock token, as `passes_metal_validation`'s does, so it runs only while the caller
/// holds the lock; the caller opens no GPU client of its own meanwhile.
fn in_child(test: &str, set: &[(&str, &str)], unset: &[&str]) {
    let mut cmd = std::process::Command::new(std::env::current_exe().expect("test binary"));
    cmd.args([
        test,
        "--exact",
        "--include-ignored",
        "--test-threads=1",
        "--nocapture",
    ])
    .env(CHILD, test)
    .env(vmmate_gpulock::HELD_BY_VAR, std::process::id().to_string());
    for k in unset {
        cmd.env_remove(k);
    }
    for (k, v) in set {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("run the test binary");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "child {test} ({}):\n{text}",
        out.status
    );
    assert_eq!(
        text.matches("... ok").count(),
        1,
        "the child ran {test}:\n{text}"
    );
}

/// A private token page for one test (`VMMATE_GPU_SO_SERIAL_PAGE`, under the sandbox's
/// `/mvgso.` names), never the host's `/mvgso.v1`; unlinked before and after.
struct Page(String);

impl Page {
    fn new(tag: &str) -> Page {
        let p = Page(format!("/mvgso.t{tag}{}", std::process::id()));
        p.unlink();
        p
    }

    fn c(&self) -> std::ffi::CString {
        std::ffi::CString::new(self.0.as_str()).unwrap()
    }

    fn exists(&self) -> bool {
        let name = self.c();
        // SAFETY: NUL-terminated name; read-only open, no creation.
        let fd = unsafe { libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0 as libc::c_uint) };
        if fd >= 0 {
            // SAFETY: our descriptor.
            unsafe { libc::close(fd) };
            return true;
        }
        let e = std::io::Error::last_os_error();
        assert_eq!(
            e.raw_os_error(),
            Some(libc::ENOENT),
            "shm_open {}: {e}",
            self.0
        );
        false
    }

    fn unlink(&self) {
        let name = self.c();
        // SAFETY: NUL-terminated name of this test's own object.
        unsafe { libc::shm_unlink(name.as_ptr()) };
    }
}

impl Drop for Page {
    fn drop(&mut self) {
        self.unlink();
    }
}

/// One batch with a geometry-shader stream-output draw, then one batch with a plain draw
/// (no geometry shader, no targets), each ended by a fence; returns the counters.
fn marked_then_plain(rig: &mut Rig) -> vmmate_gpu::Stats {
    targets(rig, [T0, 0, 0, 0], [0; 4]);
    draw(rig, SO_QUAD, PTS, 1, 0, 1);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    targets(rig, [0; 4], [0; 4]);
    rig.exec_cmds(&[Ext::SetGeometryShader { shader: 0 }]);
    let ps_cb = floats(&[0.0; 4]);
    rig.exec_cmds(&frame_cmds(&ps_cb));
    rig.exec_cmds(&[Cmd::Fence { value: fence + 1 }]);
    rig.exec.wait_idle(&rig.c);
    assert_eq!(rig.take_errors(), vec![]);
    let s = rig.stats();
    assert_eq!((s.gs_draws, s.so_draws), (1, 1), "one marked draw");
    s
}

/// With the switch on, the batch with the geometry-shader stream-output draw claims the
/// token once and the plain draw's batch does not. In a child process, on a
/// private page.
#[test]
fn so_serial_claims_only_for_the_marked_batch() {
    vmmate_gpulock::gpu_test_guard!();
    const NAME: &str = "so_serial_claims_only_for_the_marked_batch";
    if !is_child(NAME) {
        let page = Page::new("a");
        in_child(
            NAME,
            &[
                ("VMMATE_GPU_SO_SERIAL", "1"),
                ("VMMATE_GPU_SO_SERIAL_PAGE", &page.0),
            ],
            &[],
        );
        assert!(page.exists(), "the claim used the private page");
        return;
    }
    let s = marked_then_plain(&mut rig());
    assert_eq!(s.so_serial_commits, 1);
    assert_eq!(
        (
            s.so_serial_waits,
            s.so_serial_wait_us,
            s.so_serial_takeovers,
            s.so_serial_timeout,
            s.so_serial_bypass
        ),
        (0, 0, 0, 0, 0)
    );
}

/// With the switch off (unset), the same batches move no so_serial counter
/// and open no page: the private page the switch would have used is never created.
#[test]
fn so_serial_off_counts_nothing_and_opens_no_page() {
    vmmate_gpulock::gpu_test_guard!();
    const NAME: &str = "so_serial_off_counts_nothing_and_opens_no_page";
    if !is_child(NAME) {
        let page = Page::new("b");
        in_child(
            NAME,
            &[("VMMATE_GPU_SO_SERIAL_PAGE", &page.0)],
            &["VMMATE_GPU_SO_SERIAL"],
        );
        assert!(!page.exists(), "no page with the switch off");
        return;
    }
    let s = marked_then_plain(&mut rig());
    assert_eq!(
        (
            s.so_serial_commits,
            s.so_serial_waits,
            s.so_serial_wait_us,
            s.so_serial_takeovers,
            s.so_serial_timeout,
            s.so_serial_bypass
        ),
        (0, 0, 0, 0, 0, 0)
    );
}

/// The run-time gate of [`so_serial_two_executors_never_overlap`] on top of its #[ignore].
const CONCURRENT: &str = "VMMATE_TEST_SO_SERIAL_CONCURRENT";

/// Two executors on two threads loop a stream-output draw with the switch on (a private
/// page), and the token's records show their holds never overlapped: each executor's every
/// marked commit was claimed (one per round), none timed out, bypassed or took over the
/// other's live lease (the token is one owner word that only its holder's release or a
/// counted takeover clears), and the token ends free with no ticket queued. Checked by
/// those records, not by timing.
///
/// Runs only on explicit authorization: two concurrent stream-output clients are
/// the suspected trigger of the 13 Nov kernel wedge. So it is #[ignore]d and, in case a
/// run passes --ignored or --include-ignored, it also returns at once unless
/// the explicit opt-in value is set in VMMATE_TEST_SO_SERIAL_CONCURRENT; no check.sh gate line sets that or runs ignored
/// tests, on any Mac.
#[test]
#[ignore = "two concurrent stream-output clients (kernel wedge risk): only on explicit authorization"]
fn so_serial_two_executors_never_overlap() {
    vmmate_gpulock::gpu_test_guard!();
    const NAME: &str = "so_serial_two_executors_never_overlap";
    if std::env::var(CONCURRENT).as_deref() != Ok("two-gpu-clients") {
        eprintln!(
            "{NAME}: skipped: runs only with {CONCURRENT}=two-gpu-clients, on explicit authorization"
        );
        return;
    }
    if !is_child(NAME) {
        let page = Page::new("c");
        in_child(
            NAME,
            &[
                ("VMMATE_GPU_SO_SERIAL", "1"),
                ("VMMATE_GPU_SO_SERIAL_PAGE", &page.0),
                ("VMMATE_GPU_SO_SERIAL_WAIT_MS", "1000"),
            ],
            &[],
        );
        return;
    }
    const ROUNDS: u64 = 200;
    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let start = start.clone();
            std::thread::spawn(move || {
                let mut rig = rig();
                start.wait();
                for _ in 0..ROUNDS {
                    targets(&mut rig, [T0, 0, 0, 0], [0; 4]);
                    draw(&mut rig, SO_QUAD, PTS, 1, 0, 3);
                    rig.exec.wait_idle(&rig.c);
                }
                assert_eq!(rig.take_errors(), vec![]);
                rig.stats()
            })
        })
        .collect();
    let stats: Vec<_> = threads
        .into_iter()
        .map(|t| t.join().expect("executor thread"))
        .collect();
    for s in &stats {
        assert_eq!(s.so_serial_commits, ROUNDS, "{s:?}");
        assert_eq!(
            (
                s.so_serial_takeovers,
                s.so_serial_timeout,
                s.so_serial_bypass
            ),
            (0, 0, 0),
            "{s:?}"
        );
    }
    eprintln!(
        "{NAME}: claims that waited: {} and {}",
        stats[0].so_serial_waits, stats[1].so_serial_waits
    );
    let name = std::ffi::CString::new(std::env::var("VMMATE_GPU_SO_SERIAL_PAGE").unwrap()).unwrap();
    let w = vmmate_gpuso::map(&name).expect("the private page");
    use std::sync::atomic::Ordering::Acquire;
    assert_eq!(w.owner.load(Acquire), 0, "the token ends free");
    assert_eq!(
        w.head.load(Acquire),
        w.tail.load(Acquire),
        "no ticket queued"
    );
}
