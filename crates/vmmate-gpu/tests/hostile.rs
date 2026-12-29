//! Malformed and hostile streams: errors, never panics, never stale state; the executor
//! keeps rendering correctly afterwards.
#![cfg(target_os = "macos")]
mod common;

use common::*;
use vmmate_gpu::{ExecError, Executor};
use vmmate_gpucmd::cmd::{op, *};
use vmmate_gpucmd::{Cmd, Consumer, Data, DecodeError, List, OwnedRing, Producer, RingError};

const DRAW: Cmd<'static> = Cmd::Draw {
    vertex_count: 3,
    instance_count: 1,
    start_vertex: 0,
    start_instance: 0,
};

fn begin() -> Cmd<'static> {
    Cmd::BeginPass {
        colors: List::Slice(&COLORS),
        depth: DepthAttachment::default(),
    }
}

fn good_frame_still_renders(rig: &mut Rig) {
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let before = rig.frames.len();
    rig.exec_cmds(&frame_cmds(&cb));
    assert_eq!(rig.take_errors(), vec![]);
    let f = &rig.frames[before];
    assert_eq!(f.px(8, 8), [51, 51, 153, 255]);
    assert_eq!(f.px(0, 0), [255, 0, 0, 255]);
}

#[test]
fn executor_is_send() {
    vmmate_gpulock::gpu_test_guard!();
    fn send<T: Send>() {}
    send::<Executor>();
}

#[test]
fn bad_ids_wrong_kinds_and_missing_state_are_errors() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // the refusal of draws past a vertex buffer's end (tests/robust_vertex.rs: zero reads)
    rig.exec.set_robust_vertex(false);
    let bad_vbs = [VertexBuffer {
        buffer: RT, // a texture, not a buffer
        stride: 24,
        offset: 0,
    }];
    let missing_vbs = [VertexBuffer {
        buffer: 777,
        stride: 24,
        offset: 0,
    }];
    let bad_rt = [ColorAttachment {
        rtv: VB,
        load: LoadAction::Clear,
        clear: [0.0; 4],
    }];
    let vs_as_ps = PipelineState { ps: VS, ..state() };
    // not a D3D11 topology (33..=64 are patch lists, valid since tessellation, protocol 1.20)
    let bad_topology = PipelineState {
        topology: 99,
        ..state()
    };
    let cmds = [
        DRAW,         // no pass
        Cmd::EndPass, // no pass
        begin(),      //
        DRAW,         // no state
        Cmd::SetState { state: vs_as_ps },
        DRAW, // still no state: the bad SetState left none
        Cmd::SetState { state: state() },
        DRAW, // no vertex buffer bound
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&bad_vbs),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&missing_vbs),
        },
        Cmd::SetVertexBuffers {
            start_slot: 0,
            buffers: List::Slice(&VBS),
        },
        DRAW, // constant buffers unbound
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
            bytes: &[0; 16],
        },
        Cmd::Draw {
            vertex_count: 4, // the buffer holds 3 vertices
            instance_count: 1,
            start_vertex: 0,
            start_instance: 0,
        },
        Cmd::Draw {
            vertex_count: 3,
            instance_count: 1,
            start_vertex: u32::MAX, // overflow attempt
            start_instance: 0,
        },
        Cmd::DrawIndexed {
            index_count: 3,
            instance_count: 1,
            start_index: 0,
            base_vertex: 0,
            start_instance: 0,
        }, // no index buffer
        Cmd::SetIndexBuffer {
            buffer: VB,
            format: 57,
            offset: 0,
        },
        Cmd::DrawIndexed {
            index_count: 1000, // 2000 bytes of indices from a 72-byte buffer
            instance_count: 1,
            start_index: 0,
            base_vertex: 0,
            start_instance: 0,
        },
        Cmd::SetState {
            state: bad_topology,
        },
        DRAW, // no state again
        Cmd::BeginPass {
            colors: List::Slice(&bad_rt),
            depth: DepthAttachment::default(),
        },
        DRAW, // the failed BeginPass left no pass
        Cmd::Present {
            texture: VS,
            hwnd: 1,
            sync_interval: 0,
            flags: 0,
        },
        Cmd::Present {
            texture: 4242,
            hwnd: 1,
            sync_interval: 0,
            flags: 0,
        },
        Cmd::CreateView {
            id: 90,
            kind: ViewKind::RenderTarget,
            desc: rtv_desc(VB),
        },
        Cmd::UpdateSubresource {
            id: VS,
            subresource: 0,
            dst_box: None,
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&[0; 16]),
        },
        Cmd::UpdateSubresource {
            id: VS_CB,
            subresource: 0,
            dst_box: Some(Box3 {
                left: 8,
                right: 32,
                bottom: 1,
                back: 1,
                ..Default::default()
            }),
            row_pitch: 0,
            depth_pitch: 0,
            data: Data::Inline(&[0; 24]),
        },
    ];
    rig.exec_cmds(&cmds);
    let (draw, idx) = (op::DRAW, op::DRAW_INDEXED);
    let expected = vec![
        ExecError::NoPass { op: draw },
        ExecError::NoPass { op: op::END_PASS },
        ExecError::NoState { op: draw },
        ExecError::WrongKind {
            op: op::SET_STATE,
            id: VS,
            expected: "pixel shader",
        },
        ExecError::NoState { op: draw },
        ExecError::Unbound {
            op: draw,
            what: "vertex buffer",
            slot: 0,
        },
        ExecError::WrongKind {
            op: op::SET_VERTEX_BUFFERS,
            id: RT,
            expected: "buffer",
        },
        ExecError::UnknownId {
            op: op::SET_VERTEX_BUFFERS,
            id: 777,
        },
        ExecError::Unbound {
            op: draw,
            what: "constant buffer",
            slot: 0,
        },
        ExecError::OutOfRange {
            op: draw,
            what: "vertex buffer",
            slot: 0,
        },
        ExecError::OutOfRange {
            op: draw,
            what: "vertex buffer",
            slot: 0,
        },
        ExecError::Unbound {
            op: idx,
            what: "index buffer",
            slot: 0,
        },
        ExecError::OutOfRange {
            op: idx,
            what: "index buffer",
            slot: 0,
        },
        ExecError::Unsupported {
            op: op::SET_STATE,
            what: "primitive topology",
        },
        ExecError::NoState { op: draw },
        ExecError::WrongKind {
            op: op::BEGIN_PASS,
            id: VB,
            expected: "render target view",
        },
        ExecError::NoPass { op: draw },
        ExecError::WrongKind {
            op: op::PRESENT,
            id: VS,
            expected: "texture or view",
        },
        ExecError::UnknownId {
            op: op::PRESENT,
            id: 4242,
        },
        ExecError::WrongKind {
            op: op::CREATE_VIEW,
            id: VB,
            expected: "texture",
        },
        ExecError::WrongKind {
            op: op::UPDATE_SUBRESOURCE,
            id: VS,
            expected: "buffer or texture",
        },
        ExecError::BadValue {
            op: op::UPDATE_SUBRESOURCE,
            what: "buffer update range",
        },
    ];
    let errors = rig.take_errors();
    for (i, (got, want)) in errors.iter().zip(&expected).enumerate() {
        assert_eq!(got, want, "error {i}");
    }
    assert_eq!(errors.len(), expected.len(), "{errors:#?}");
    let s = rig.stats();
    assert_eq!(s.errors, expected.len() as u64);
    assert_eq!(s.draws, 0, "no hostile draw reached the GPU");
    assert_eq!(rig.frames.len(), 0);
    good_frame_still_renders(&mut rig);
}

/// xorshift64* (deterministic).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u32 {
        (self.next() % n) as u32
    }
}

#[test]
fn random_command_soup_never_panics_and_leaves_a_working_executor() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let bytes: Vec<u8> = (0..512u32).map(|i| (i * 37) as u8).collect();
    let vs = vertex_shader();
    let vbs: Vec<VertexBuffer> = (0..4)
        .map(|i| VertexBuffer {
            buffer: if i == 0 { VB } else { 100 + i },
            stride: [0, 3, 24, 4096][i as usize],
            offset: [0, 1, 4, u32::MAX][i as usize],
        })
        .collect();
    let colors: Vec<ColorAttachment> = [RTV, 0, 101, RTV]
        .iter()
        .map(|&rtv| ColorAttachment {
            rtv,
            load: LoadAction::Clear,
            clear: [0.5; 4],
        })
        .collect();
    let views: Vec<u32> = vec![0, 101, 102, RTV, RT];
    let mut total = 0;
    for _round in 0..40 {
        let mut cmds = Vec::new();
        for _ in 0..100 {
            // ids: scene objects (1..=7) or fuzz-owned ones (100..=107)
            let id = if rng.below(2) == 0 {
                1 + rng.below(7)
            } else {
                100 + rng.below(8)
            };
            let n = rng.below(5) as usize;
            let cmd = match rng.below(17) {
                0 => Cmd::CreateBuffer {
                    id,
                    desc: BufferDesc {
                        size: rng.below(600),
                        ..Default::default()
                    },
                    init: if rng.below(2) == 0 {
                        Data::Inline(&bytes[..rng.below(512) as usize])
                    } else {
                        Data::Heap {
                            offset: rng.next(),
                            len: rng.next() >> 40,
                        }
                    },
                },
                1 => Cmd::CreateTexture2D {
                    id,
                    desc: tex_desc(
                        [DXGI_R8G8B8A8_UNORM, 99, DXGI_B8G8R8A8_UNORM][rng.below(3) as usize],
                        rng.below(40),
                        rng.below(40),
                    ),
                    row_pitch: rng.below(200),
                    init: Data::Inline(&bytes[..rng.below(512) as usize]),
                },
                2 => Cmd::CreateView {
                    id,
                    kind: [ViewKind::RenderTarget, ViewKind::ShaderResource][rng.below(2) as usize],
                    desc: rtv_desc(1 + rng.below(8) + 99 * rng.below(2)),
                },
                3 => Cmd::CreateShader {
                    id,
                    stage: ShaderStage::Vertex,
                    dxbc: Data::Inline(if rng.below(2) == 0 { &vs } else { &bytes }),
                },
                4 if id >= 100 => Cmd::Destroy { id },
                5 => begin(),
                6 => Cmd::BeginPass {
                    colors: List::Slice(&colors[..n.min(4)]),
                    depth: DepthAttachment::default(),
                },
                7 => Cmd::EndPass,
                8 => Cmd::SetState {
                    state: PipelineState {
                        vs: [VS, PS, id][rng.below(3) as usize],
                        ps: [PS, 0, id][rng.below(3) as usize],
                        input_layout: [LAYOUT, 0, id][rng.below(3) as usize],
                        topology: rng.below(7),
                        ..Default::default()
                    },
                },
                9 => Cmd::SetVertexBuffers {
                    start_slot: rng.below(13),
                    buffers: List::Slice(&vbs[..n.min(3)]),
                },
                10 => Cmd::SetConstantBuffer {
                    stage: [
                        ShaderStage::Vertex,
                        ShaderStage::Pixel,
                        ShaderStage::Compute,
                    ][rng.below(3) as usize],
                    slot: rng.below(14),
                    buffer: [VS_CB, VB, id, 0][rng.below(4) as usize],
                    offset: rng.below(64),
                    size: 0,
                },
                11 => Cmd::SetConstantBytes {
                    stage: ShaderStage::Pixel,
                    slot: rng.below(14),
                    bytes: &bytes[..rng.below(65) as usize],
                },
                12 => Cmd::SetShaderResources {
                    stage: ShaderStage::Pixel,
                    start_slot: rng.below(100),
                    views: List::Slice(&views[..n]),
                },
                13 => Cmd::Draw {
                    vertex_count: rng.below(5),
                    instance_count: rng.below(3),
                    start_vertex: rng.below(3),
                    start_instance: rng.below(3),
                },
                14 => Cmd::DrawIndexed {
                    index_count: rng.below(5),
                    instance_count: 1,
                    start_index: rng.below(3),
                    base_vertex: rng.below(5) as i32 - 2,
                    start_instance: 0,
                },
                15 => Cmd::SetIndexBuffer {
                    buffer: [VB, id, 0][rng.below(3) as usize],
                    format: [57, 42, 3][rng.below(3) as usize],
                    offset: rng.below(8),
                },
                _ => Cmd::Present {
                    texture: [RT, RTV, id][rng.below(3) as usize],
                    hwnd: 9,
                    sync_interval: 0,
                    flags: 0,
                },
            };
            cmds.push(cmd);
            if rng.below(8) == 0 {
                // Now and then a sane state block, so later draws can reach the GPU.
                cmds.extend([
                    Cmd::SetState { state: state() },
                    Cmd::SetVertexBuffers {
                        start_slot: 0,
                        buffers: List::Slice(&VBS),
                    },
                    Cmd::SetConstantBytes {
                        stage: ShaderStage::Vertex,
                        slot: 0,
                        bytes: &bytes[..16],
                    },
                    Cmd::SetConstantBytes {
                        stage: ShaderStage::Pixel,
                        slot: 0,
                        bytes: &bytes[..16],
                    },
                ]);
            }
        }
        total += rig.exec_cmds(&cmds);
    }
    assert!(total > 4000);
    let s = rig.stats();
    assert!(s.errors > 0 && s.errors == rig.take_errors().len() as u64);
    assert!(s.draws > 0, "some soup draws are valid: {s:?}");
    eprintln!("command soup: {s:?}");
    good_frame_still_renders(&mut rig);
}

/// Ring offsets (crates/vmmate-gpucmd/src/ring.rs layout table).
const OFF_WRITE: usize = 128;
const DATA: usize = 384;

#[test]
fn decode_errors_are_skipped_and_ring_errors_stop_the_executor() {
    vmmate_gpulock::gpu_test_guard!();
    let mut ring = OwnedRing::new(4096).unwrap();
    let base = ring.as_mut_ptr();
    // A well-framed record with an unknown opcode, written by hand at data offset 0.
    let rec: [u8; 8] = [8, 0, 0, 0, 0x77, 0x77, 0, 0];
    // SAFETY: the ring owns 384 + 4096 bytes at `base`; no producer/consumer attached yet.
    unsafe {
        std::ptr::copy_nonoverlapping(rec.as_ptr(), base.add(DATA), 8);
        (base.add(OFF_WRITE) as *mut u64).write(8);
    }
    // SAFETY: `ring` outlives both ends.
    let mut c = unsafe { Consumer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
    // SAFETY: as above; the producer continues after the hand-written record.
    let mut p = unsafe { Producer::attach(ring.as_mut_ptr(), ring.len()).unwrap() };
    p.try_push(&Cmd::Fence { value: 3 }).unwrap();
    p.commit();

    let mut exec = Executor::system_default().unwrap();
    let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = errors.clone();
    exec.set_error_hook(Box::new(move |e| sink.lock().unwrap().push(e.clone())));
    let mut no_frames = |_: &vmmate_gpu::Frame<'_>| panic!("no Present was sent");
    assert_eq!(exec.drain(&mut c, &[], &mut no_frames), Ok(1));
    assert_eq!(p.completed_fence(), 3, "the record after the bad one ran");
    assert_eq!(
        *errors.lock().unwrap(),
        vec![ExecError::Decode(DecodeError::UnknownOpcode(0x7777))]
    );
    assert_eq!(exec.stats().decode_errors, 1);

    // Corrupt the write cursor (unaligned): framing is gone, the executor stops for good.
    // SAFETY: in bounds and 8-aligned; the consumer only reads it (no other thread).
    unsafe { (base.add(OFF_WRITE) as *mut u64).write(8 + 16 + 3) };
    let bad = Err(RingError::BadCursor);
    assert_eq!(exec.drain(&mut c, &[], &mut no_frames), bad);
    assert_eq!(exec.drain(&mut c, &[], &mut no_frames), bad);
    assert_eq!(exec.stopped(), Some(RingError::BadCursor));
    assert_eq!(p.consumer_status(), Some(RingError::BadCursor.code()));
    assert_eq!(exec.stats().errors, 2);
}

#[test]
fn indexed_draws_cannot_reach_past_the_vertex_buffer() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // the kill switch (VMMATE_ROBUST_VERTEX=0); on, these draws read zeros past the end
    // (tests/robust_vertex.rs)
    rig.exec.set_robust_vertex(false);
    let idx: Vec<u8> = [0u16, 1, 2, 3, 0xffff, 0]
        .iter()
        .flat_map(|i| i.to_le_bytes())
        .collect();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&cb);
    cmds.truncate(6); // pass + all state, no draw
    let ib = Cmd::CreateBuffer {
        id: 30,
        desc: BufferDesc {
            size: idx.len() as u32,
            ..Default::default()
        },
        init: Data::Inline(&idx),
    };
    let set_ib = Cmd::SetIndexBuffer {
        buffer: 30,
        format: 57,
        offset: 0,
    };
    let draw = |start_index, index_count, base_vertex| Cmd::DrawIndexed {
        index_count,
        instance_count: 1,
        start_index,
        base_vertex,
        start_instance: 0,
    };
    cmds.insert(0, ib);
    cmds.extend([
        set_ib,         // bindings live inside the pass
        draw(0, 3, 0),  // ok: 0..=2
        draw(0, 4, 0),  // index 3: past the 3 vertices
        draw(0, 3, 1),  // 1..=3
        draw(0, 3, -1), // -1..=1
        draw(2, 4, 0),  // 2, 3, 0xffff (a list: not a restart), 0
        Cmd::EndPass,
    ]);
    rig.exec_cmds(&cmds);
    let oob = ExecError::OutOfRange {
        op: op::DRAW_INDEXED,
        what: "vertex buffer",
        slot: 0,
    };
    assert_eq!(
        rig.take_errors(),
        vec![oob.clone(), oob.clone(), oob.clone(), oob]
    );
    assert_eq!(rig.stats().draws, 1);
}

/// A large index buffer (four index-summary blocks of 256): an index past the 3 vertices in a
/// block the summary keeps refuses every draw whose range covers it, ranges that miss it draw,
/// and rewriting it (a new contents version) is seen by the next draw both ways.
#[test]
fn indexed_draws_cannot_reach_past_the_vertex_buffer_through_the_index_summary() {
    vmmate_gpulock::gpu_test_guard!();
    let mut rig = scene(DXGI_R8G8B8A8_UNORM);
    // the kill switch (VMMATE_ROBUST_VERTEX=0), as above: the summary's bounds must still
    // refuse every draw that reaches past the end
    rig.exec.set_robust_vertex(false);
    let mut idx: Vec<u16> = (0..1024).map(|i| (i % 3) as u16).collect();
    idx[600] = 3;
    let idx: Vec<u8> = idx.iter().flat_map(|i| i.to_le_bytes()).collect();
    let cb = floats(&[0.4, 0.0, -0.3, 0.0]);
    let mut cmds = frame_cmds(&cb);
    cmds.truncate(6); // pass + all state, no draw
    let ib = Cmd::CreateBuffer {
        id: 30,
        desc: BufferDesc {
            size: idx.len() as u32,
            ..Default::default()
        },
        init: Data::Inline(&idx),
    };
    let draw = |start_index, index_count| Cmd::DrawIndexed {
        index_count,
        instance_count: 1,
        start_index,
        base_vertex: 0,
        start_instance: 0,
    };
    let index_600 = |v: u16| Cmd::UpdateSubresource {
        id: 30,
        subresource: 0,
        dst_box: Some(Box3 {
            left: 1200,
            right: 1202,
            bottom: 1,
            back: 1,
            ..Default::default()
        }),
        row_pitch: 0,
        depth_pitch: 0,
        data: Data::Inline(if v == 0 { &[0, 0] } else { &[3, 0] }),
    };
    cmds.insert(0, ib);
    cmds.extend([
        Cmd::SetIndexBuffer {
            buffer: 30,
            format: 57,
            offset: 0,
        },
        draw(0, 1023),  // every block: index 3 at 600
        draw(0, 510),   // block 0 from the summary, the rest scanned: ok
        draw(258, 297), // inside blocks 1 and 2, no whole block: scanned, ok
        draw(255, 600), // blocks 1 and 2 from the summary: index 3
        index_600(0),
        draw(255, 600), // the new version: ok
        draw(0, 1023),  // ok
        index_600(3),
        draw(0, 1023), // index 3 again
        Cmd::EndPass,
    ]);
    rig.exec_cmds(&cmds);
    let oob = ExecError::OutOfRange {
        op: op::DRAW_INDEXED,
        what: "vertex buffer",
        slot: 0,
    };
    assert_eq!(rig.take_errors(), vec![oob.clone(), oob.clone(), oob]);
    assert_eq!(rig.stats().draws, 4);
}
