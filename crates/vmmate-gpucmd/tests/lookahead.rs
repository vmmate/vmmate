//! Compile lookahead (docs/designs/compile-lookahead.md): the ring peek never disturbs the consumer,
//! and the scan's shadow gives the state of each queued draw once.
use vmmate_gpucmd::cmd::{
    ColorAttachment, DepthAttachment, LoadAction, PipelineState, VertexBuffer,
};
use vmmate_gpucmd::lookahead::{Candidate, Found, Live, MAX_GONE, MAX_SEEN, Scan, created_ids};
use vmmate_gpucmd::ring::{PeekRing, RECORD_ALIGN};
use vmmate_gpucmd::{Any, Cmd, Consumer, Data, Ext, List, OwnedRing, Producer, encode_record};

const CAP: usize = 4096;
/// Offset of the consumer progress word in the ring header (ring.rs, the header table).
const PROGRESS: usize = 288;

fn pair(r: &mut OwnedRing) -> (Producer, Consumer) {
    // SAFETY: r outlives both ends in every test.
    unsafe {
        (
            Producer::attach(r.as_mut_ptr(), r.len()).unwrap(),
            Consumer::attach(r.as_mut_ptr(), r.len()).unwrap(),
        )
    }
}

fn peek_of(c: &Consumer) -> PeekRing {
    // SAFETY: the ring outlives the handle in every test, which runs on the consumer's thread.
    unsafe { c.peek_ring() }
}

fn state(vs: u32, ps: u32) -> PipelineState {
    PipelineState {
        vs,
        ps,
        input_layout: 3,
        blend: 4,
        rasterizer: 5,
        depth_stencil: 6,
        topology: 4,
        sample_mask: u32::MAX,
        ..Default::default()
    }
}

fn color(rtv: u32) -> ColorAttachment {
    ColorAttachment {
        rtv,
        load: LoadAction::Load,
        clear: [0.0; 4],
    }
}

fn depth(dsv: u32) -> DepthAttachment {
    DepthAttachment {
        dsv,
        ..Default::default()
    }
}

const DRAW: Cmd<'static> = Cmd::Draw {
    vertex_count: 3,
    instance_count: 1,
    start_vertex: 0,
    start_instance: 0,
};

fn core(s: &mut Scan, c: Cmd<'_>) -> Option<Found> {
    s.feed(&Any::Core(c))
}

fn ext(s: &mut Scan, e: Ext<'_>) -> Option<Found> {
    s.feed(&Any::Ext(e))
}

fn begin(s: &mut Scan, rtv: u32, dsv: u32) {
    let colors = [color(rtv)];
    assert_eq!(
        core(
            s,
            Cmd::BeginPass {
                colors: List::Slice(&colors),
                depth: depth(dsv),
            }
        ),
        None
    );
}

/// Everything the peek frames, as (opcode, record bytes), up to the committed end.
fn peek_all(p: &PeekRing) -> Vec<(u16, Vec<u8>)> {
    let Some((mut at, end)) = p.bounds() else {
        return Vec::new();
    };
    let (mut out, mut scratch) = (Vec::new(), Vec::new());
    while let Some(rec) = p.frame(at, end) {
        assert_eq!(rec.at, at);
        out.push((rec.opcode, p.payload(&rec, &mut scratch).to_vec()));
        at = rec.next;
    }
    assert_eq!(at, end, "the peek stops only at the committed end");
    out
}

#[test]
fn the_peek_sees_what_the_consumer_takes_later_and_moves_nothing() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    let peek = peek_of(&c);
    let blob = [7u8; 300];
    // several laps, so records span the end of the data area
    for lap in 0..40u32 {
        let cmds = [
            Cmd::SetState {
                state: state(lap + 1, lap + 2),
            },
            Cmd::SetConstantBytes {
                stage: vmmate_gpucmd::cmd::ShaderStage::Vertex,
                slot: 0,
                bytes: &blob[..(lap as usize * 7) % 300],
            },
            DRAW,
            Cmd::Destroy { id: lap + 9 },
        ];
        for cmd in &cmds {
            p.try_push(cmd).unwrap();
        }
        // uncommitted records are not in the window
        let before = peek_all(&peek).len();
        assert!(before <= 1, "lap {lap}: only what the last lap left");
        p.commit();
        // the consumer takes one record; the peek then sees exactly the rest, in order
        let first = c.next_cmd().unwrap().unwrap();
        assert_eq!(first, cmds[0]);
        let seen = peek_all(&peek);
        assert_eq!(seen.len(), cmds.len() - 1, "lap {lap}");
        for ((opcode, payload), cmd) in seen.iter().zip(&cmds[1..]) {
            let rec = encode_record(cmd);
            assert_eq!(*opcode, cmd.opcode());
            assert_eq!(payload[..], rec[8..8 + payload.len()], "lap {lap}");
            assert_eq!(Cmd::decode(*opcode, 0, payload).unwrap(), *cmd);
        }
        // peeking twice gives the same, and the consumer still takes every record itself
        assert_eq!(peek_all(&peek), seen);
        for cmd in &cmds[1..] {
            assert_eq!(c.next_cmd().unwrap().unwrap(), *cmd);
        }
        assert!(c.next_cmd().is_none());
        assert!(
            peek_all(&peek).is_empty(),
            "nothing ahead of a drained consumer"
        );
    }
}

#[test]
fn the_window_starts_at_the_consumers_own_position() {
    let mut r = OwnedRing::new(CAP).unwrap();
    {
        let (mut p, mut c) = pair(&mut r);
        p.try_push(&DRAW).unwrap();
        p.try_push(&DRAW).unwrap();
        p.commit();
        assert_eq!(peek_all(&peek_of(&c)).len(), 2, "a fresh ring: both at 0");
        c.next_cmd().unwrap().unwrap();
        assert_eq!(peek_all(&peek_of(&c)).len(), 1);
        c.next_cmd().unwrap().unwrap();
        assert!(c.next_cmd().is_none()); // publishes the read cursor
        p.try_push(&DRAW).unwrap();
        p.commit();
    }
    // a second consumer attaches at the published cursor: that is its own position before it takes
    // anything, so the window is exact
    // SAFETY: r outlives it.
    let mut c = unsafe { Consumer::attach(r.as_mut_ptr(), r.len()).unwrap() };
    let peek = peek_of(&c);
    assert_eq!(peek_all(&peek).len(), 1);
    // a progress word behind the published read cursor (left by a consumer that predates the word,
    // offset 288 in the ring header) is not where this consumer is: the window is the same
    // SAFETY: inside the header; no concurrent access in this test.
    unsafe { (r.as_mut_ptr().add(PROGRESS) as *mut u64).write_volatile(0) };
    assert_eq!(peek_all(&peek).len(), 1);
    c.next_cmd().unwrap().unwrap();
    assert!(peek_all(&peek).is_empty(), "a handle follows its consumer");
}

#[test]
fn a_create_record_tells_its_ids_from_the_payloads_first_bytes() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, c) = pair(&mut r);
    p.try_push(&Cmd::Destroy { id: 5 }).unwrap();
    p.try_push(&Cmd::EndPass).unwrap();
    p.commit();
    let peek = peek_of(&c);
    let (at, end) = peek.bounds().unwrap();
    let first = peek.frame(at, end).unwrap();
    assert_eq!(
        peek.payload_head(&first),
        [5, 0, 0, 0, 0, 0, 0, 0],
        "zeros past the end"
    );
    assert_eq!(
        created_ids(first.opcode, peek.payload_head(&first)),
        [None, None]
    );
    // a buffer create keeps its id first (rewritten here in place: only the opcode changes)
    // SAFETY: the first record's header starts the data area
    unsafe {
        *r.as_mut_ptr()
            .add(vmmate_gpucmd::ring::HEADER_SIZE + at as usize + 4) = 0x01
    };
    let first = peek.frame(at, end).unwrap();
    assert_eq!(first.opcode, vmmate_gpucmd::cmd::op::CREATE_BUFFER);
    assert_eq!(
        created_ids(first.opcode, peek.payload_head(&first)),
        [Some(5), None]
    );
    let head = [1, 0, 0, 0, 2, 0, 0, 0];
    assert_eq!(
        created_ids(vmmate_gpucmd::cmd::op::IMPORT_SURFACE, head),
        [Some(1), Some(2)],
        "an import names two"
    );
    let empty = peek.frame(first.next, end).unwrap();
    assert_eq!(peek.payload_head(&empty), [0; 8]);
}

#[test]
fn a_ring_the_consumer_fails_is_broken_for_the_producer() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (p, mut c) = pair(&mut r);
    assert_eq!(p.consumer_status(), None);
    c.fail(vmmate_gpucmd::ring::RingError::BadRecord);
    assert_eq!(
        p.consumer_status(),
        Some(vmmate_gpucmd::ring::RingError::BadRecord.code())
    );
    assert!(matches!(c.next_any(), Some(Err(_))), "and stays broken");
}

#[test]
fn the_consumers_position_is_where_the_window_starts() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    let peek = peek_of(&c);
    for _ in 0..3 {
        p.try_push(&DRAW).unwrap();
    }
    p.commit();
    assert_eq!(peek.bounds().map(|w| w.0), Some(c.position()));
    let first = peek.frame(c.position(), peek.bounds().unwrap().1).unwrap();
    c.next_cmd().unwrap().unwrap();
    assert_eq!(c.position(), first.next, "the record after the one taken");
    assert_eq!(peek.bounds().map(|w| w.0), Some(c.position()));
    assert_eq!(peek.id(), peek_of(&c).id(), "one ring");
    let mut other = OwnedRing::new(CAP).unwrap();
    let (_, c2) = pair(&mut other);
    assert_ne!(peek_of(&c2).id(), peek.id(), "another ring");
}

/// The consumer's progress word (offset 288 of the ring header) is shared memory the producer can
/// write. The peek's window starts at the consumer's own cursor, so a forged word moves nothing.
#[test]
fn a_forged_progress_word_does_not_move_the_window() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    for _ in 0..4 {
        p.try_push(&DRAW).unwrap();
    }
    p.commit();
    c.next_cmd().unwrap().unwrap();
    let peek = peek_of(&c);
    let honest = peek.bounds().unwrap();
    assert_eq!(peek_all(&peek).len(), 3);
    // behind the consumer (records it has taken, which the producer may overwrite), ahead of it
    // (queued draws would be skipped), past the write cursor, unaligned
    for forged in [
        0,
        honest.0 + 2 * RECORD_ALIGN as u64,
        honest.1 + 64,
        honest.0 + 3,
        u64::MAX,
    ] {
        // SAFETY: inside the header; no concurrent access in this test.
        unsafe { (r.as_mut_ptr().add(PROGRESS) as *mut u64).write_volatile(forged) };
        assert_eq!(peek.bounds(), Some(honest), "progress word {forged:#x}");
        assert_eq!(peek_all(&peek).len(), 3, "progress word {forged:#x}");
    }
    // the consumer goes on from its own cursor and the window follows it, record by record
    assert_eq!(c.next_cmd().unwrap().unwrap(), DRAW);
    let (at, end) = peek.bounds().unwrap();
    assert_eq!(
        (at, end),
        (peek.frame(honest.0, honest.1).unwrap().next, honest.1)
    );
    assert_eq!(peek_all(&peek).len(), 2);
}

#[test]
fn a_bad_record_or_cursor_ends_the_peek_and_nothing_else() {
    let mut r = OwnedRing::new(CAP).unwrap();
    let (mut p, mut c) = pair(&mut r);
    for _ in 0..3 {
        p.try_push(&DRAW).unwrap();
    }
    p.commit();
    c.next_cmd().unwrap().unwrap();
    let peek = peek_of(&c);
    let (at, end) = peek.bounds().unwrap();
    // positions outside the window, unaligned, or a window larger than the ring
    assert!(peek.frame(end, end).is_none());
    assert!(peek.frame(at + 4, end).is_none());
    assert!(peek.frame(at, at + (2 * CAP) as u64).is_none());
    // a record whose length runs past the committed end
    let rec = peek.frame(at, end).unwrap();
    assert!(peek.frame(at, rec.next - RECORD_ALIGN as u64).is_none());
    // a corrupt length word in the second queued record: the peek stops there
    let off = vmmate_gpucmd::ring::HEADER_SIZE + (rec.next as usize & (CAP - 1));
    // SAFETY: inside the mapping; no concurrent access in this test.
    unsafe { (r.as_mut_ptr().add(off) as *mut u32).write_volatile(3) };
    assert!(peek.frame(rec.next, end).is_none());
    // the consumer is untouched by all of it: it takes the good record and reports the bad one itself
    assert_eq!(c.next_cmd().unwrap().unwrap(), DRAW);
    assert!(c.next_cmd().unwrap().is_err());
}

#[test]
fn a_draw_comes_out_once_per_state() {
    let mut s = Scan::new(true);
    s.start(&Live::default());
    // no pass, no state: nothing
    assert_eq!(core(&mut s, DRAW), None);
    assert_eq!(core(&mut s, Cmd::SetState { state: state(1, 2) }), None);
    assert_eq!(core(&mut s, DRAW), None, "outside a pass");
    begin(&mut s, 10, 11);
    assert_eq!(core(&mut s, DRAW), None, "BeginPass reset the state");
    core(&mut s, Cmd::SetState { state: state(1, 2) });
    let want = Candidate {
        rtv: [10, 0, 0, 0, 0, 0, 0, 0],
        dsv: 11,
        state: state(1, 2),
        strides: [0; 16],
        gs: 0,
        hs: 0,
        ds: 0,
    };
    let f = core(&mut s, DRAW).unwrap();
    assert_eq!(f, Found::Draw(want));
    // unchanged shadow: no second look; not remembered: comes out again after a change back
    assert_eq!(core(&mut s, DRAW), None);
    core(&mut s, Cmd::SetState { state: state(1, 2) });
    assert_eq!(core(&mut s, DRAW), Some(f));
    s.remember(&f);
    core(&mut s, Cmd::SetState { state: state(1, 2) });
    assert_eq!(core(&mut s, DRAW), None, "remembered");
    // every draw kind asks; geometry and tessellation ids are part of the state
    ext(&mut s, Ext::SetGeometryShader { shader: 20 });
    let g = ext(
        &mut s,
        Ext::DrawIndexedIndirect {
            buffer: 1,
            offset: 0,
        },
    )
    .unwrap();
    assert_eq!(g, Found::Draw(Candidate { gs: 20, ..want }));
    ext(&mut s, Ext::SetTessShaders { hs: 21, ds: 22 });
    assert_eq!(
        ext(&mut s, Ext::DrawAuto),
        Some(Found::Draw(Candidate {
            gs: 20,
            hs: 21,
            ds: 22,
            ..want
        }))
    );
    // the next pass starts clean, with its own views
    core(&mut s, Cmd::EndPass);
    begin(&mut s, 12, 0);
    core(&mut s, Cmd::SetState { state: state(1, 2) });
    assert_eq!(
        core(&mut s, DRAW),
        Some(Found::Draw(Candidate {
            rtv: [12, 0, 0, 0, 0, 0, 0, 0],
            dsv: 0,
            ..want
        }))
    );
}

#[test]
fn strides_count_only_without_dynamic_strides() {
    let vbs = [
        VertexBuffer {
            buffer: 30,
            stride: 24,
            offset: 0,
        },
        VertexBuffer {
            buffer: 0,
            stride: 16,
            offset: 0,
        },
    ];
    let set = Cmd::SetVertexBuffers {
        start_slot: 2,
        buffers: List::Slice(&vbs),
    };
    let mut s = Scan::new(false);
    assert!(s.wants(set.opcode()));
    s.start(&Live::default());
    begin(&mut s, 10, 0);
    core(&mut s, Cmd::SetState { state: state(1, 2) });
    let Some(Found::Draw(a)) = core(&mut s, DRAW) else {
        panic!("a draw")
    };
    assert_eq!(a.strides, [0; 16]);
    core(&mut s, set);
    let Some(Found::Draw(b)) = core(&mut s, DRAW) else {
        panic!("the strides changed the state")
    };
    assert_eq!(
        (b.strides[2], b.strides[3]),
        (24, 0),
        "an unbound slot has no stride"
    );
    // the same bindings again change nothing
    let set = Cmd::SetVertexBuffers {
        start_slot: 2,
        buffers: List::Slice(&vbs),
    };
    core(&mut s, set);
    assert_eq!(core(&mut s, DRAW), None);
    // dynamic strides: the command is not read at all
    let mut d = Scan::new(true);
    assert!(!d.wants(vmmate_gpucmd::cmd::op::SET_VERTEX_BUFFERS));
    d.start(&Live {
        strides: [8; 16],
        ..Default::default()
    });
    begin(&mut d, 10, 0);
    core(&mut d, Cmd::SetState { state: state(1, 2) });
    let Some(Found::Draw(c)) = core(&mut d, DRAW) else {
        panic!("a draw")
    };
    assert_eq!(c.strides, [0; 16]);
}

#[test]
fn a_scan_starts_from_the_executors_bindings_mid_pass() {
    let mut s = Scan::new(false);
    let mut strides = [0; 16];
    strides[0] = 32;
    s.start(&Live {
        pass: Some(([10, 13, 0, 0, 0, 0, 0, 0], 11)),
        state: Some(state(1, 2)),
        strides,
        gs: 7,
        hs: 0,
        ds: 0,
    });
    assert_eq!(
        core(&mut s, DRAW),
        Some(Found::Draw(Candidate {
            rtv: [10, 13, 0, 0, 0, 0, 0, 0],
            dsv: 11,
            state: state(1, 2),
            strides,
            gs: 7,
            hs: 0,
            ds: 0,
        }))
    );
}

#[test]
fn an_id_destroyed_in_the_window_is_never_looked_up() {
    let mut s = Scan::new(true);
    s.start(&Live::default());
    begin(&mut s, 10, 11);
    core(&mut s, Cmd::SetState { state: state(1, 2) });
    assert!(matches!(core(&mut s, DRAW), Some(Found::Draw(_))));
    // the pixel shader's id goes (and may come back as another shader before the next draw)
    core(&mut s, Cmd::Destroy { id: 2 });
    core(&mut s, Cmd::SetState { state: state(1, 2) });
    assert_eq!(core(&mut s, DRAW), Some(Found::Unresolved));
    // so does a view's, and a compute shader's
    core(&mut s, Cmd::Destroy { id: 11 });
    core(&mut s, Cmd::SetState { state: state(1, 8) });
    assert_eq!(core(&mut s, DRAW), Some(Found::Unresolved));
    core(&mut s, Cmd::Destroy { id: 40 });
    assert_eq!(
        ext(&mut s, Ext::SetComputeShader { shader: 40 }),
        Some(Found::Unresolved)
    );
    // other ids are unaffected; a restart at the executor's position forgets the destroyed ids
    let f = ext(&mut s, Ext::SetComputeShader { shader: 41 });
    assert_eq!(f, Some(Found::Compute(41)));
    s.remember(&f.unwrap());
    assert_eq!(ext(&mut s, Ext::SetComputeShader { shader: 41 }), None);
    assert_eq!(ext(&mut s, Ext::SetComputeShader { shader: 0 }), None);
    s.start(&Live {
        pass: Some(([10, 0, 0, 0, 0, 0, 0, 0], 11)),
        state: Some(state(1, 2)),
        ..Default::default()
    });
    assert!(matches!(core(&mut s, DRAW), Some(Found::Draw(_))));
    assert_eq!(
        ext(&mut s, Ext::SetComputeShader { shader: 41 }),
        Some(Found::Compute(41))
    );
}

#[test]
fn the_sets_are_bounded_and_the_id_set_fails_closed() {
    let mut s = Scan::new(true);
    s.start(&Live::default());
    begin(&mut s, 10, 11);
    // more distinct states than the state set holds: every one still comes out exactly once
    for i in 0..(MAX_SEEN as u32 * 3) {
        core(
            &mut s,
            Cmd::SetState {
                state: state(1000 + i, 2),
            },
        );
        let f = core(&mut s, DRAW).expect("a new state");
        assert!(matches!(f, Found::Draw(_)));
        s.remember(&f);
        core(
            &mut s,
            Cmd::SetState {
                state: state(1000 + i, 2),
            },
        );
        assert_eq!(core(&mut s, DRAW), None, "state {i} remembered");
    }
    // the id set: full is still exact, one more fails closed
    for id in 0..MAX_GONE as u32 {
        core(&mut s, Cmd::Destroy { id: 100_000 + id });
    }
    assert!(!s.saturated());
    core(&mut s, Cmd::Destroy { id: 100_000 }); // already in it
    assert!(!s.saturated());
    core(&mut s, Cmd::SetState { state: state(1, 2) });
    assert!(matches!(core(&mut s, DRAW), Some(Found::Draw(_))));
    core(&mut s, Cmd::Destroy { id: 999_999 });
    assert!(s.saturated());
    core(&mut s, Cmd::SetState { state: state(1, 3) });
    assert_eq!(core(&mut s, DRAW), Some(Found::Unresolved));
    assert_eq!(
        ext(&mut s, Ext::SetComputeShader { shader: 5 }),
        Some(Found::Unresolved)
    );
    s.start(&Live::default());
    assert!(!s.saturated());
}

#[test]
fn only_small_state_commands_are_read() {
    let s = Scan::new(true);
    let dxbc = [0u8; 64];
    let unread = [
        Cmd::CreateShader {
            id: 1,
            stage: vmmate_gpucmd::cmd::ShaderStage::Vertex,
            dxbc: Data::Inline(&dxbc),
        }
        .opcode(),
        Cmd::SetConstantBytes {
            stage: vmmate_gpucmd::cmd::ShaderStage::Vertex,
            slot: 0,
            bytes: &dxbc,
        }
        .opcode(),
        vmmate_gpucmd::cmd::op::UPDATE_SUBRESOURCE,
        vmmate_gpucmd::cmd::op::CREATE_TEXTURE2D,
        vmmate_gpucmd::cmd::op::CREATE_BUFFER,
        vmmate_gpucmd::cmd::op::PRESENT,
    ];
    for op in unread {
        assert!(!s.wants(op), "opcode {op:#x}");
    }
    for cmd in [
        DRAW,
        Cmd::EndPass,
        Cmd::Destroy { id: 1 },
        Cmd::SetState { state: state(1, 2) },
    ] {
        assert!(s.wants(cmd.opcode()));
    }
}

#[test]
fn creates_and_destroys_of_what_a_candidate_names_are_told_from_the_header() {
    use vmmate_gpucmd::cmd::op;
    use vmmate_gpucmd::lookahead::changes_objects;
    let s = Scan::new(false);
    let creates = [
        op::CREATE_VIEW,
        op::CREATE_SHADER,
        op::CREATE_INPUT_LAYOUT,
        op::CREATE_BLEND_STATE,
        op::CREATE_RASTERIZER_STATE,
        op::CREATE_DEPTH_STENCIL_STATE,
        op::CREATE_STREAM_OUTPUT,
    ];
    for o in creates {
        assert!(changes_objects(o), "opcode {o:#x}");
        assert!(
            !s.wants(o),
            "opcode {o:#x}: a create record is never copied"
        );
    }
    assert!(changes_objects(op::DESTROY) && s.wants(op::DESTROY));
    // what no candidate names, and every state command
    for o in [
        op::CREATE_BUFFER,
        op::CREATE_TEXTURE2D,
        op::CREATE_SAMPLER,
        op::CREATE_UAV,
        op::CREATE_HEAP,
        op::UPDATE_SUBRESOURCE,
        op::BEGIN_PASS,
        op::SET_STATE,
        op::SET_VERTEX_BUFFERS,
        op::DRAW,
        op::DRAW_INDEXED,
        op::SET_GEOMETRY_SHADER,
        op::SET_TESS_SHADERS,
        op::SET_COMPUTE_SHADER,
        op::PRESENT,
    ] {
        assert!(!changes_objects(o), "opcode {o:#x}");
    }
}

#[test]
fn a_draw_passed_over_comes_out_again_when_the_scan_starts_over() {
    let mut s = Scan::new(true);
    s.start(&Live::default());
    begin(&mut s, 10, 11);
    assert_eq!(core(&mut s, Cmd::SetState { state: state(1, 2) }), None);
    let Some(Found::Draw(c)) = core(&mut s, DRAW) else {
        panic!("a new state");
    };
    // the executor could not resolve it (its shader is created further back in the ring) and
    // did not remember it: the unchanged state still comes out once only
    assert_eq!(core(&mut s, DRAW), None);
    assert_eq!(
        ext(&mut s, Ext::SetComputeShader { shader: 30 }),
        Some(Found::Compute(30))
    );
    // the executor took the create and starts over where it is, inside the pass
    let mut rtv = [0; vmmate_gpucmd::lookahead::COLORS];
    rtv[0] = 10;
    s.start(&Live {
        pass: Some((rtv, 11)),
        state: Some(state(1, 2)),
        ..Default::default()
    });
    assert_eq!(core(&mut s, DRAW), Some(Found::Draw(c)));
    assert_eq!(
        ext(&mut s, Ext::SetComputeShader { shader: 30 }),
        Some(Found::Compute(30))
    );
}

#[test]
fn persist_pass_keeps_state_across_begin_pass() {
    let mut s = Scan::new(false);
    assert!(s.wants(vmmate_gpucmd::cmd::op::PERSIST_PASS));
    s.start(&Live::default());
    assert_eq!(ext(&mut s, Ext::PersistPass { persist: true }), None);
    begin(&mut s, 10, 0);
    let st = state(1, 2);
    assert_eq!(core(&mut s, Cmd::SetState { state: st }), None);
    let vb = [vmmate_gpucmd::cmd::VertexBuffer {
        buffer: 5,
        stride: 24,
        offset: 0,
    }];
    assert_eq!(
        core(
            &mut s,
            Cmd::SetVertexBuffers {
                start_slot: 0,
                buffers: vmmate_gpucmd::List::Slice(&vb),
            }
        ),
        None
    );
    let Some(Found::Draw(c1)) = core(&mut s, DRAW) else {
        panic!("expected draw candidate in pass 1");
    };
    s.remember(&Found::Draw(c1));

    // Pass 2 on a different RTV without re-sending SetState or SetVertexBuffers:
    // state and strides persist, yielding a new candidate for RTV 20.
    begin(&mut s, 20, 0);
    let Some(Found::Draw(c2)) = core(&mut s, DRAW) else {
        panic!("expected draw candidate in pass 2 using persisted state");
    };
    assert_eq!(c2.rtv[0], 20);
    assert_eq!(c2.state, st);
    assert_eq!(c2.strides[0], 24);

    // Mid-stream start preserves live persist_pass mode.
    s.start_with_persist(
        &Live {
            state: Some(st),
            strides: c2.strides,
            ..Default::default()
        },
        true,
    );
    begin(&mut s, 30, 0);
    let Some(Found::Draw(c3)) = core(&mut s, DRAW) else {
        panic!("expected draw candidate after mid-stream start with persist_pass");
    };
    assert_eq!(c3.rtv[0], 30);
    assert_eq!(c3.state, st);
    assert_eq!(c3.strides[0], 24);

    // PersistPass(false) resets state so a draw without SetState yields nothing.
    assert_eq!(ext(&mut s, Ext::PersistPass { persist: false }), None);
    begin(&mut s, 40, 0);
    assert_eq!(core(&mut s, DRAW), None);
}
