//! Draws that read past a vertex buffer's end (`VMMATE_ROBUST_VERTEX`, default on). D3D11
//! draws them and reads 0 there: "Any calculated address that would fall out of bounds for
//! a Buffer being accessed results in out-of-bounds behavior being invoked, where the return
//! is 0 in all non-missing components of the format (defined in the Input Layout), and the
//! default for missing components" (D3D11.3 functional spec 8.19.2, "Addressing Bounds"; the
//! defaults are (0, 0, 0, 1), 19.1.3.3). The executor draws such a slot from a zero-padded
//! copy; with the switch off it refuses the draw (ExecError::OutOfRange) as before.
//! Wine's d3d11 conformance tests have no input-assembler bounds case to compare with.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::ExecError;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Any, Cmd, Data, Ext, List};

const POS_VB: u32 = 70;
const COLOR_VB: u32 = 71;
const IB: u32 = 72;
const LAYOUT_RGBA8: u32 = 73;
const LAYOUT_RGB32F: u32 = 74;
const LAYOUT_INSTANCE: u32 = 75;
const DXGI_R32G32B32_FLOAT: u32 = 6;
/// The clear colour, BGRA readback.
const CLEAR: [u8; 4] = [255, 0, 0, 255];

const fn elements(format: u32, per_instance: bool) -> [InputElement<'static>; 2] {
    [
        InputElement {
            semantic: b"POSITION",
            semantic_index: 0,
            format: DXGI_R32G32_FLOAT,
            input_slot: 0,
            aligned_byte_offset: 0,
            per_instance: false,
            instance_step_rate: 0,
        },
        InputElement {
            semantic: b"COLOR",
            semantic_index: 0,
            format,
            input_slot: 1,
            aligned_byte_offset: 0,
            per_instance,
            instance_step_rate: per_instance as u32,
        },
    ]
}

static RGBA8: [InputElement<'static>; 2] = elements(DXGI_R8G8B8A8_UNORM, false);
static RGB32F: [InputElement<'static>; 2] = elements(DXGI_R32G32B32_FLOAT, false);
static INSTANCE: [InputElement<'static>; 2] = elements(DXGI_R8G8B8A8_UNORM, true);
/// COLOR 4 bytes into an 8-byte vertex (`layout_change_rebuilds_the_short_copy`).
static RGBA8_AT_4: [InputElement<'static>; 2] = {
    let mut e = elements(DXGI_R8G8B8A8_UNORM, false);
    e[1].aligned_byte_offset = 4;
    e
};

fn buffer(id: u32, bind_flags: u32, data: &[u8]) -> Cmd<'_> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: data.len() as u32,
            bind_flags,
            ..Default::default()
        },
        init: Data::Inline(data),
    }
}

fn half(x: f32) -> [Viewport; 1] {
    [Viewport {
        x,
        y: 0.0,
        width: 8.0,
        height: 16.0,
        min_depth: 0.0,
        max_depth: 1.0,
    }]
}

fn indexed(start_index: u32, start_instance: u32) -> Cmd<'static> {
    Cmd::DrawIndexed {
        index_count: 3,
        instance_count: 1,
        start_index,
        base_vertex: 0,
        start_instance,
    }
}

/// The scene plus six vertices (the canned triangle twice) and indices 0..=5; `colors` is the
/// COLOR slot's buffer, `stride` apart.
fn rig(colors: &[u8], stride: u32) -> (Rig, [VertexBuffer; 2]) {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let pos: Vec<u8> = [(-0.5f32, -0.5f32), (0.0, 0.5), (0.5, -0.5)]
        .repeat(2)
        .iter()
        .flat_map(|(x, y)| [x.to_le_bytes(), y.to_le_bytes()].concat())
        .collect();
    let idx: Vec<u8> = (0u16..6).flat_map(|i| i.to_le_bytes()).collect();
    let vs = vertex_shader();
    let layout = |id, elements: &'static [InputElement<'static>]| Cmd::CreateInputLayout {
        id,
        elements: List::Slice(elements),
        signature: Data::Inline(&vs),
    };
    rig.exec_cmds(&[
        buffer(POS_VB, 1, &pos),
        buffer(COLOR_VB, 1, colors),
        buffer(IB, 2, &idx),
        layout(LAYOUT_RGBA8, &RGBA8),
        layout(LAYOUT_RGB32F, &RGB32F),
        layout(LAYOUT_INSTANCE, &INSTANCE),
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    let vbs = [
        VertexBuffer {
            buffer: POS_VB,
            stride: 8,
            offset: 0,
        },
        VertexBuffer {
            buffer: COLOR_VB,
            stride,
            offset: 0,
        },
    ];
    (rig, vbs)
}

/// One frame: `first` in the left half, `second` (if any) in the right half. The (left,
/// right) pixels, BGRA.
fn frame(
    rig: &mut Rig,
    vbs: &[VertexBuffer; 2],
    layout: u32,
    first: Cmd<'static>,
    second: Option<Cmd<'static>>,
) -> ([u8; 4], [u8; 4]) {
    frame_ext(rig, vbs, layout, first, second, None)
}

/// [`frame`] with `extra` sent after the vertex buffers.
fn frame_ext(
    rig: &mut Rig,
    vbs: &[VertexBuffer; 2],
    layout: u32,
    first: Cmd<'static>,
    second: Option<Cmd<'static>>,
    extra: Option<Ext<'_>>,
) -> ([u8; 4], [u8; 4]) {
    let zero = floats(&[0.0; 4]);
    let (left, right) = (half(0.0), half(8.0));
    let mut cmds = frame_cmds(&zero);
    let present = cmds.pop().unwrap();
    let end = cmds.pop().unwrap();
    cmds.pop(); // the draw
    let mut st = state();
    st.input_layout = layout;
    cmds[1] = Cmd::SetState { state: st };
    cmds[3] = Cmd::SetVertexBuffers {
        start_slot: 0,
        buffers: List::Slice(vbs),
    };
    cmds.extend([
        Cmd::SetIndexBuffer {
            buffer: IB,
            format: 57,
            offset: 0,
        },
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        first,
    ]);
    if let Some(second) = second {
        cmds.extend([
            Cmd::SetViewports {
                viewports: List::Slice(&right),
            },
            second,
        ]);
    }
    cmds.extend([end, present]);
    let mut all: Vec<Any<'_>> = cmds.into_iter().map(Any::from).collect();
    if let Some(e) = extra {
        all.insert(4, Any::Ext(e));
    }
    rig.exec_cmds(&all);
    let f = rig.frames.pop().unwrap();
    (f.px(4, 8), f.px(12, 8))
}

fn close(a: [u8; 4], b: [u8; 4]) -> bool {
    a.iter().zip(b).all(|(x, y)| x.abs_diff(y) <= 1)
}

/// RGBA8 colours for vertices 0..=2, then two bytes of vertex 3: its COLOR element (bytes
/// 12..16) is cut by the end and reads 0 whole, as vertices 4 and 5 past it do.
fn rgba8_colors() -> Vec<u8> {
    let mut c = [200u8, 100, 50, 255].repeat(3);
    c.extend([255, 255]);
    c
}

/// vs: colour * (0.5, 1, 1, 1); BGRA readback.
const RGBA8_LEFT: [u8; 4] = [50, 100, 100, 255];

/// Indices 3..=5 reach past the COLOR buffer: the triangle is drawn and its colour is 0 in
/// every component (RGBA8 has no missing component). Non-indexed and in-range draws too.
#[test]
fn indexed_draw_past_the_vertex_buffer_reads_zeros() {
    vmmate_gpulock::gpu_test_guard!();
    let (mut rig, vbs) = rig(&rgba8_colors(), 4);
    // in range: no copy (the common path is untouched)
    let (l, _) = frame(&mut rig, &vbs, LAYOUT_RGBA8, indexed(0, 0), None);
    assert_eq!(rig.take_errors(), vec![]);
    assert!(close(l, RGBA8_LEFT), "{l:?}");
    assert_eq!(rig.stats().restrides.copies, 0);

    let (l, r) = frame(
        &mut rig,
        &vbs,
        LAYOUT_RGBA8,
        indexed(0, 0),
        Some(indexed(3, 0)),
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert!(close(l, RGBA8_LEFT), "{l:?}");
    assert_eq!(
        r,
        [0, 0, 0, 0],
        "zeros past the end (the clear is {CLEAR:?})"
    );
    let s = rig.stats().restrides;
    assert!(s.oob >= 1, "{s:?}");
    assert_eq!(s.copies, s.oob, "{s:?}");
    assert_eq!(
        s.per_draw_off + s.per_draw_stride0 + s.per_draw_no_range + s.per_draw_window,
        0,
        "{s:?}"
    );

    // the same vertices without indices, then in range again (the slot binds its buffer back)
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 3,
        start_instance: 0,
    };
    let (l, r) = frame(&mut rig, &vbs, LAYOUT_RGBA8, indexed(0, 0), Some(draw));
    assert_eq!(rig.take_errors(), vec![]);
    assert!(close(l, RGBA8_LEFT), "{l:?}");
    assert_eq!(r, [0, 0, 0, 0]);
    let (l, r) = frame(
        &mut rig,
        &vbs,
        LAYOUT_RGBA8,
        indexed(3, 0),
        Some(indexed(0, 0)),
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(l, [0, 0, 0, 0]);
    assert!(close(r, RGBA8_LEFT), "{r:?}");
}

/// A three-component format past the end reads (0, 0, 0, 1): zeros in the format's components,
/// the default for the missing one (D3D11.3 19.1.3.3).
#[test]
fn missing_components_past_the_end_take_their_defaults() {
    vmmate_gpulock::gpu_test_guard!();
    let mut colors: Vec<u8> = [0.8f32, 0.4, 0.2]
        .repeat(3)
        .iter()
        .flat_map(|f| f.to_le_bytes())
        .collect();
    colors.extend(1.0f32.to_le_bytes());
    colors.extend(&1.0f32.to_le_bytes()[..2]);
    let (mut rig, vbs) = rig(&colors, 12);
    let (l, r) = frame(
        &mut rig,
        &vbs,
        LAYOUT_RGB32F,
        indexed(0, 0),
        Some(indexed(3, 0)),
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert!(close(l, [51, 102, 102, 255]), "{l:?}");
    assert_eq!(r, [0, 0, 0, 255]);
}

/// A per-instance slot past its end: instance 3 of a buffer holding three reads zeros.
#[test]
fn instance_data_past_the_end_reads_zeros() {
    vmmate_gpulock::gpu_test_guard!();
    let (mut rig, vbs) = rig(&rgba8_colors(), 4);
    let (l, r) = frame(
        &mut rig,
        &vbs,
        LAYOUT_INSTANCE,
        indexed(0, 2),
        Some(indexed(0, 3)),
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert!(close(l, RGBA8_LEFT), "{l:?}");
    assert_eq!(r, [0, 0, 0, 0]);
}

/// The same buffer, offset, stride and vertex count under two input layouts:
/// the buffer ends 6 bytes into vertex 3 of an 8-byte stride. With COLOR at offset 0 that
/// vertex's element (24..28) is inside and keeps its bytes; with COLOR at offset 4 it (28..32)
/// is cut and reads 0, so the copy made for the first layout must not serve the second.
#[test]
fn layout_change_rebuilds_the_short_copy() {
    vmmate_gpulock::gpu_test_guard!();
    let mut colors = [200u8, 100, 50, 255].repeat(6);
    colors.extend([255u8; 6]);
    let (mut rig, vbs) = rig(&colors, 8);
    let vs = vertex_shader();
    rig.exec_cmds(&[Cmd::CreateInputLayout {
        id: 76,
        elements: List::Slice(&RGBA8_AT_4),
        signature: Data::Inline(&vs),
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    let (_, inside) = frame(
        &mut rig,
        &vbs,
        LAYOUT_RGBA8,
        indexed(0, 0),
        Some(indexed(3, 0)),
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert_ne!(
        inside,
        [0, 0, 0, 0],
        "vertex 3's COLOR at offset 0 is inside"
    );
    let (l, cut) = frame(&mut rig, &vbs, 76, indexed(0, 0), Some(indexed(3, 0)));
    assert_eq!(rig.take_errors(), vec![]);
    assert!(close(l, RGBA8_LEFT), "{l:?}");
    assert_eq!(cut, [0, 0, 0, 0], "vertex 3's COLOR at offset 4 is cut");
    assert_eq!(rig.stats().restrides.oob, 2, "one copy per layout");
}

/// A D3D12 view smaller than its buffer (`Ext::VertexBufferSizes`): the COLOR buffer holds six
/// vertices, the view three, so indices 3..=5 read 0 as past a buffer's end; a SetVertexBuffers
/// of the slot gives it the whole buffer again.
#[test]
fn view_size_bounds_reads_like_a_buffer_end() {
    vmmate_gpulock::gpu_test_guard!();
    let (mut rig, vbs) = rig(&[200u8, 100, 50, 255].repeat(6), 4);
    let sizes = [12u32];
    let view = Ext::VertexBufferSizes {
        start_slot: 1,
        sizes: List::Slice(&sizes),
    };
    let (l, r) = frame_ext(
        &mut rig,
        &vbs,
        LAYOUT_RGBA8,
        indexed(0, 0),
        Some(indexed(3, 0)),
        Some(view),
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert!(close(l, RGBA8_LEFT), "{l:?}");
    assert_eq!(r, [0, 0, 0, 0], "past the view's end");
    assert_eq!(rig.stats().restrides.oob, 1);
    let (l, r) = frame(
        &mut rig,
        &vbs,
        LAYOUT_RGBA8,
        indexed(0, 0),
        Some(indexed(3, 0)),
    );
    assert_eq!(rig.take_errors(), vec![]);
    assert!(close(l, RGBA8_LEFT), "{l:?}");
    assert!(close(r, RGBA8_LEFT), "the whole buffer again: {r:?}");
}

/// `VMMATE_ROBUST_VERTEX=0`: refused as before, nothing drawn.
#[test]
fn kill_switch_refuses_draws_past_the_end() {
    vmmate_gpulock::gpu_test_guard!();
    let (mut rig, vbs) = rig(&rgba8_colors(), 4);
    rig.exec.set_robust_vertex(false);
    let (l, r) = frame(
        &mut rig,
        &vbs,
        LAYOUT_RGBA8,
        indexed(0, 0),
        Some(indexed(3, 0)),
    );
    assert_eq!(
        rig.take_errors(),
        vec![ExecError::OutOfRange {
            op: op::DRAW_INDEXED,
            what: "vertex buffer",
            slot: 1,
        }]
    );
    assert!(close(l, RGBA8_LEFT), "{l:?}");
    assert_eq!(r, CLEAR);
    assert_eq!(rig.stats().restrides.oob, 0);
}

/// hostile.rs's index set with zero reads on: the draws past the end draw; a negative vertex
/// (index + base vertex below 0) is still refused (a gap: D3D11 reads 0 there too), and so is
/// a copy past 64 MiB.
#[test]
fn hostile_indices_draw_except_negative_vertices() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let idx: Vec<u8> = [0u16, 1, 2, 3, 0xffff, 0]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&cb);
    cmds.truncate(6);
    cmds.insert(0, buffer(30, 2, &idx));
    let draw = |start_index, index_count, base_vertex| Cmd::DrawIndexed {
        index_count,
        instance_count: 1,
        start_index,
        base_vertex,
        start_instance: 0,
    };
    cmds.extend([
        Cmd::SetIndexBuffer {
            buffer: 30,
            format: 57,
            offset: 0,
        },
        draw(0, 3, 0),
        draw(0, 4, 0),
        draw(0, 3, 1),
        draw(0, 3, -1),
        draw(2, 4, 0),
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: u32::MAX,
            start_instance: 0,
        },
        Cmd::EndPass,
    ]);
    rig.exec_cmds(&cmds);
    let oob = |op| ExecError::OutOfRange {
        op,
        what: "vertex buffer",
        slot: 0,
    };
    assert_eq!(
        rig.take_errors(),
        vec![oob(op::DRAW_INDEXED), oob(op::DRAW)]
    );
    assert_eq!(rig.stats().draws, 4);
}
