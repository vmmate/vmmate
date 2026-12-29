//! CB-PAD (`VMMATE_GPU_CB_GROW`, default on; tests/cbgrow_off.rs is the kill switch): a
//! constant buffer bound shorter than its shader reads is sent as a padded copy once, then
//! grown. Later draws bind it directly, read zeros past its end and see its updates, while
//! copies and readbacks still see its D3D size.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpucmd::cmd::*;
use vmmate_gpucmd::{Cmd, Data, Ext, List};

/// The short buffer: 32 bytes, cb0[0] = (0.4, 0, -0.3, 0), cb0[1] = 9s.
const SHORT: u32 = 70;
/// Declares 300 float4s (4800 bytes, past setBytes' 4 KiB) and reads cb0[0].
const PS_FIRST: u32 = 71;
/// Declares 300 float4s and reads cb0[299], far past the short buffer's end.
const PS_LAST: u32 = 72;
const FRESH: u32 = 73;
const COPY: u32 = 74;
const OFF: u64 = 512;

/// ps_4_0 declaring cb0 with `vec4s` float4s: o0 = v1 + cb0[`at`].
fn ps_reading(vec4s: u32, at: u32) -> Vec<u8> {
    #[rustfmt::skip]
    let prog = program(vec![
        0x0000_0040, 0,
        0x0400_0059, 0x0020_8e46, 0, vec4s,
        0x0800_0000, 0x0010_20f2, 0, 0x0010_1e46, 1, 0x0020_8e46, 0, at,
        0x0100_003e,
    ]);
    container(&[
        (
            b"ISGN",
            signature(&[
                ("SV_Position", 0, SV_POSITION, 0, 0xf),
                ("COLOR", 0, 0, 1, 0xf),
            ]),
        ),
        (b"OSGN", signature(&[("SV_Target", 0, SV_TARGET, 0, 0xf)])),
        (b"SHDR", prog),
    ])
}

fn cb(buffer: u32) -> Cmd<'static> {
    Cmd::SetConstantBuffer {
        stage: ShaderStage::Pixel,
        slot: 0,
        buffer,
        offset: 0,
        size: 0,
    }
}

fn buffer(id: u32, bytes: &[u8]) -> Cmd<'_> {
    Cmd::CreateBuffer {
        id,
        desc: BufferDesc {
            size: bytes.len() as u32,
            bind_flags: 4,
            ..Default::default()
        },
        init: Data::Inline(bytes),
    }
}

fn update(id: u32, bytes: &[u8]) -> Cmd<'_> {
    Cmd::UpdateSubresource {
        id,
        subresource: 0,
        dst_box: None,
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(bytes),
    }
}

/// The canned frame with pixel shader `ps` and pixel cb0 bound by `cb`: the center pixel.
fn frame_with(rig: &mut Rig, ps: u32, cb: Cmd<'_>) -> [u8; 4] {
    let zeros = [0u8; 16];
    let mut cmds = frame_cmds(&zeros);
    cmds[1] = Cmd::SetState {
        state: PipelineState { ps, ..state() },
    };
    cmds[5] = cb;
    let before = rig.frames.len();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    rig.frames[before].px(8, 8)
}

/// What the canned pixel shader draws with cb0[0] = `v`.
fn expected(rig: &mut Rig, v: [f32; 4]) -> [u8; 4] {
    let bytes = floats(&v);
    frame_with(
        rig,
        PS,
        Cmd::SetConstantBytes {
            stage: ShaderStage::Pixel,
            slot: 0,
            bytes: &bytes,
        },
    )
}

fn short_rig() -> Rig {
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    rig.heap = vec![0; 1 << 16];
    let short = floats(&[0.4, 0.0, -0.3, 0.0, 9.0, 9.0, 9.0, 9.0]);
    let (first, last) = (ps_reading(300, 0), ps_reading(300, 299));
    rig.exec_cmds(&[
        buffer(SHORT, &short),
        Cmd::CreateShader {
            id: PS_FIRST,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&first),
        },
        Cmd::CreateShader {
            id: PS_LAST,
            stage: ShaderStage::Pixel,
            dxbc: Data::Inline(&last),
        },
    ]);
    assert_eq!(rig.take_errors(), vec![]);
    rig
}

/// (padded sends, grows) since `before`.
fn pads(rig: &Rig, before: &vmmate_gpu::Stats) -> (u64, u64) {
    let s = rig.stats();
    (
        s.cb_pad_binds - before.cb_pad_binds,
        s.cb_grows - before.cb_grows,
    )
}

/// One pass: the left half drawn with `ps0` and pixel cb0 = `buf`, then `between`, then
/// the right half with `ps1`. Returns the (left, right) center pixels.
fn two_draws(
    rig: &mut Rig,
    (ps0, buf): (u32, u32),
    between: Option<Cmd<'_>>,
    ps1: u32,
) -> ([u8; 4], [u8; 4]) {
    let half = |x: f32| {
        [Viewport {
            x,
            y: 0.0,
            width: SIZE as f32 / 2.0,
            height: SIZE as f32,
            min_depth: 0.0,
            max_depth: 1.0,
        }]
    };
    let (left, right) = (half(0.0), half(SIZE as f32 / 2.0));
    let draw = Cmd::Draw {
        vertex_count: 3,
        instance_count: 1,
        start_vertex: 0,
        start_instance: 0,
    };
    let mut cmds = vec![
        Cmd::BeginPass {
            colors: List::Slice(&COLORS),
            depth: DepthAttachment::default(),
        },
        Cmd::SetState {
            state: PipelineState { ps: ps0, ..state() },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&left),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        Cmd::SetConstantBuffer {
            stage: ShaderStage::Vertex,
            slot: 0,
            buffer: VS_CB,
            offset: 0,
            size: 0,
        },
        cb(buf),
        draw,
    ];
    cmds.extend(between);
    cmds.extend([
        Cmd::SetState {
            state: PipelineState { ps: ps1, ..state() },
        },
        Cmd::SetViewports {
            viewports: List::Slice(&right),
        },
        draw,
        Cmd::EndPass,
        Cmd::Present {
            texture: RT,
            hwnd: HWND,
            sync_interval: 0,
            flags: 0,
        },
    ]);
    let before = rig.frames.len();
    rig.exec_cmds(&cmds);
    assert_eq!(rig.take_errors(), vec![]);
    let f = &rig.frames[before];
    (f.px(SIZE / 4, SIZE / 2), f.px(3 * SIZE / 4, SIZE / 2))
}

/// Readback + Fence of `len` bytes of `resource` (pre-filled with 0xcd).
fn readback(rig: &mut Rig, resource: u32, len: u64) -> Vec<u8> {
    let range = OFF as usize..(OFF + len) as usize;
    rig.heap[range.clone()].fill(0xcd);
    let fence = rig.p.completed_fence() + 1;
    rig.exec_cmds(&[Ext::Readback {
        resource,
        subresource: 0,
        src_box: None,
        offset: OFF,
        len,
        row_pitch: 0,
        depth_pitch: 0,
    }]);
    rig.exec_cmds(&[Cmd::Fence { value: fence }]);
    assert_eq!(rig.p.completed_fence(), fence, "fence after the readback");
    rig.heap[range].to_vec()
}

#[test]
fn a_short_buffer_is_padded_once_then_grown_and_reads_zeros_past_its_end() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = short_rig();
    let first = expected(&mut rig, [0.4, 0.0, -0.3, 0.0]);
    let zero = expected(&mut rig, [0.0; 4]);
    assert_ne!(first, zero);
    let s0 = rig.stats();
    assert_eq!(
        frame_with(&mut rig, PS_FIRST, cb(SHORT)),
        first,
        "padded send"
    );
    assert_eq!(pads(&rig, &s0), (1, 1), "one padded send, then grown");
    assert_eq!(
        frame_with(&mut rig, PS_LAST, cb(SHORT)),
        zero,
        "past the end"
    );
    assert_eq!(frame_with(&mut rig, PS_FIRST, cb(SHORT)), first, "grown");
    assert_eq!(pads(&rig, &s0), (1, 1), "no padded send after the grow");
}

#[test]
fn updates_after_the_grow_reach_the_next_draw_and_keep_the_tail_zero() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = short_rig();
    let zero = expected(&mut rig, [0.0; 4]);
    let second = expected(&mut rig, [0.0, 0.4, 0.0, 0.0]);
    let third = expected(&mut rig, [0.3, 0.3, 0.0, 0.0]);
    frame_with(&mut rig, PS_FIRST, cb(SHORT));
    let s0 = rig.stats();
    assert_eq!(s0.cb_grows, 1);
    // between frames: written in place or renamed, whichever the GPU's state allows
    let v2 = floats(&[0.0, 0.4, 0.0, 0.0, 7.0, 7.0, 7.0, 7.0]);
    rig.exec_cmds(&[update(SHORT, &v2)]);
    assert_eq!(frame_with(&mut rig, PS_FIRST, cb(SHORT)), second, "update");
    assert_eq!(
        frame_with(&mut rig, PS_LAST, cb(SHORT)),
        zero,
        "tail after it"
    );
    // between two draws of one pass (the GPU holds the first): renamed, tail zeroed
    let v3 = floats(&[0.3, 0.3, 0.0, 0.0, 5.0, 5.0, 5.0, 5.0]);
    let renamed = rig.stats().renamed_buffers;
    let p = two_draws(
        &mut rig,
        (PS_FIRST, SHORT),
        Some(update(SHORT, &v3)),
        PS_FIRST,
    );
    assert_eq!(p, (second, third), "busy update between draws");
    assert!(rig.stats().renamed_buffers > renamed, "renamed while busy");
    assert_eq!(
        frame_with(&mut rig, PS_LAST, cb(SHORT)),
        zero,
        "tail after the rename"
    );
    assert_eq!(pads(&rig, &s0), (0, 0), "no padded send after the grow");
}

#[test]
fn a_grow_in_the_middle_of_a_pass_keeps_both_draws_right() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = short_rig();
    let first = expected(&mut rig, [0.4, 0.0, -0.3, 0.0]);
    let second = expected(&mut rig, [0.0, 0.4, 0.0, 0.0]);
    let zero = expected(&mut rig, [0.0; 4]);
    let fresh = floats(&[0.4, 0.0, -0.3, 0.0]);
    rig.exec_cmds(&[buffer(FRESH, &fresh)]);
    let s0 = rig.stats();
    // the first draw pads it; the update (the next command) finds it grown, then renames it
    let v2 = floats(&[0.0, 0.4, 0.0, 0.0]);
    let p = two_draws(
        &mut rig,
        (PS_FIRST, FRESH),
        Some(update(FRESH, &v2)),
        PS_FIRST,
    );
    assert_eq!(p, (first, second));
    assert_eq!(pads(&rig, &s0), (1, 1));
    let p = two_draws(&mut rig, (PS_LAST, FRESH), None, PS_FIRST);
    assert_eq!(
        p,
        (zero, second),
        "grown: zeros past the end, the update kept"
    );
    assert_eq!(pads(&rig, &s0), (1, 1));
}

#[test]
fn copies_and_readbacks_of_a_grown_buffer_see_its_d3d_size() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = short_rig();
    let short = floats(&[0.4, 0.0, -0.3, 0.0, 9.0, 9.0, 9.0, 9.0]);
    let zero = expected(&mut rig, [0.0; 4]);
    let second = expected(&mut rig, [0.0, 0.4, 0.0, 0.0]);
    frame_with(&mut rig, PS_FIRST, cb(SHORT));
    assert_eq!(rig.stats().cb_grows, 1);
    assert_eq!(readback(&mut rig, SHORT, 32), short, "its 32 bytes");
    // CopyResource needs equal sizes: the grown buffer is still 32 bytes to it
    rig.exec_cmds(&[buffer(COPY, &[0; 32])]);
    rig.exec_cmds(&[Ext::CopyResource {
        dst: COPY,
        src: SHORT,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(readback(&mut rig, COPY, 32), short, "copied");
    rig.exec_cmds(&[buffer(COPY + 1, &[0; 64])]);
    rig.exec_cmds(&[Ext::CopyResource {
        dst: COPY + 1,
        src: SHORT,
    }]);
    assert_eq!(
        rig.take_errors().len(),
        1,
        "a 32-byte buffer into a 64-byte one"
    );
    // a copy into the grown buffer lands in its 32 bytes; its tail stays zero
    let other = floats(&[0.0, 0.4, 0.0, 0.0, 1.0, 1.0, 1.0, 1.0]);
    rig.exec_cmds(&[buffer(COPY + 2, &other)]);
    rig.exec_cmds(&[Ext::CopyResource {
        dst: SHORT,
        src: COPY + 2,
    }]);
    assert_eq!(rig.take_errors(), vec![]);
    assert_eq!(frame_with(&mut rig, PS_FIRST, cb(SHORT)), second);
    assert_eq!(frame_with(&mut rig, PS_LAST, cb(SHORT)), zero);
    assert_eq!(readback(&mut rig, SHORT, 32), other);
    assert_eq!(rig.stats().cb_grows, 1);
}

#[test]
fn a_buffer_larger_than_a_constant_buffer_is_never_grown() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = short_rig();
    let first = expected(&mut rig, [0.4, 0.0, -0.3, 0.0]);
    let zero = expected(&mut rig, [0.0; 4]);
    // a 69,888-byte constant ring bound 256 bytes before its end
    const RING: u32 = 80;
    const AT: u32 = 69632;
    let mut ring = vec![0u8; AT as usize + 256];
    ring[AT as usize..AT as usize + 16].copy_from_slice(&floats(&[0.4, 0.0, -0.3, 0.0]));
    rig.exec_cmds(&[buffer(RING, &ring)]);
    let at = Cmd::SetConstantBuffer {
        stage: ShaderStage::Pixel,
        slot: 0,
        buffer: RING,
        offset: AT,
        size: 0,
    };
    let s0 = rig.stats();
    assert_eq!(frame_with(&mut rig, PS_FIRST, at), first);
    assert_eq!(frame_with(&mut rig, PS_LAST, at), zero);
    assert_eq!(frame_with(&mut rig, PS_FIRST, at), first);
    assert_eq!(pads(&rig, &s0), (3, 0), "padded at every bind, never grown");
}
