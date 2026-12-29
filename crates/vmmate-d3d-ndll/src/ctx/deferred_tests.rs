//! Deferred contexts and command lists end to end on an arena guest: a list executed on the immediate
//! context records the same stream as its calls made there between two ClearStates, Get* on a
//! deferred context answers from its snapshot, and the objects a list keeps are given back with it.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use vmmate_d3d_w64abi::{NdllCallV2, face_flags, methods::METHODS, ret_code};

use super::call::{self, Tails};
use crate::device::{Created, create_device, lock_of, parts, release_zero};
use crate::exec::Drain;
use crate::guest::{Arena, Guest};
use crate::slab::Slab;
use crate::table::{Handle, TABLE};

const BASE: u32 = 0x10_0000;
const TEB: u32 = BASE;
const ESP: u32 = BASE + 0x800;
pub(super) const SCRATCH: u32 = BASE + 0x4_0000;
pub(super) const OUT: u32 = SCRATCH + 0x800;
const TAILS: Tails = Tails {
    wait: 0x5000_0000,
    av: 0x5000_0010,
    wake: 0x5000_0020,
    tls: [1, 2],
    slots: BASE + 0x1000,
};
const DXGI_ERROR_INVALID_CALL: u32 = 0x887a_0001;

pub(super) struct Rig {
    pub(super) g: Arena,
    pub(super) dev: Created,
    lines: Arc<Mutex<Option<Vec<String>>>>,
}

impl Rig {
    pub(super) fn new() -> Rig {
        call::set_tails(TAILS);
        let g = Arena::new(BASE, 0x8_0000);
        let dir = (0..200).map(|i| 0x7000_0000 + 4 * i).collect();
        let slab = Arc::new(Mutex::new(Slab::new(BASE + 0x3000, 0x3_d000, dir).unwrap()));
        let dev = create_device(&TABLE, &g, &slab, &Drain, 0xb000, 0, true).unwrap();
        let lines: Arc<Mutex<Option<Vec<String>>>> = Arc::default();
        {
            let mut guard = lock_of(&TABLE, dev.device).unwrap().unwrap();
            let r = parts(&mut guard).unwrap().0.recorder.as_mut().unwrap();
            let sink = lines.clone();
            let kick = r
                .drain_kick_with(move |a, _| {
                    if let Some(l) = sink.lock().unwrap().as_mut() {
                        l.push(format!("{a:?}"));
                    }
                })
                .unwrap();
            r.set_kick(kick);
        }
        Rig { g, dev, lines }
    }

    pub(super) fn flush(&self) {
        let mut guard = lock_of(&TABLE, self.dev.device).unwrap().unwrap();
        parts(&mut guard)
            .unwrap()
            .0
            .recorder
            .as_mut()
            .unwrap()
            .flush();
    }

    /// Flushes what came before and captures what follows.
    pub(super) fn capture(&self) {
        self.flush();
        *self.lines.lock().unwrap() = Some(Vec::new());
    }

    pub(super) fn stream(&self) -> Vec<String> {
        self.flush();
        self.lines.lock().unwrap().take().unwrap()
    }

    pub(super) fn imm(&self) -> u32 {
        self.dev.context.unwrap().1
    }

    pub(super) fn deferred(&self) -> u32 {
        assert_eq!(
            crate::queries::create_deferred_context(&TABLE, &self.g, self.dev.device, 0, OUT),
            Ok(0)
        );
        self.g.peek_u32(OUT)
    }

    fn live_count(&self) -> usize {
        let mut guard = lock_of(&TABLE, self.dev.device).unwrap().unwrap();
        guard.objs().handles().len()
    }

    /// A buffer of size bytes bound as bind (D3D11_BIND_*).
    pub(super) fn buffer(&self, size: u32, bind: u32) -> u32 {
        self.words(SCRATCH, &[size, 0, bind, 0, 0, 0]);
        let h = crate::resource::create_buffer(&TABLE, &self.g, self.dev.device, SCRATCH, 0, OUT);
        assert_eq!(h, Ok(0));
        self.g.peek_u32(OUT)
    }

    pub(super) fn words(&self, at: u32, w: &[u32]) {
        let b: Vec<u8> = w.iter().flat_map(|x| x.to_le_bytes()).collect();
        self.g.poke(at, &b);
    }

    /// Context method name on the context behind face; returns eax.
    pub(super) fn call(&self, face: u32, name: &str, args: &[u32]) -> u32 {
        self.call_id(face, ctx_method(name), args)
    }

    /// [Rig::call] by method id.
    pub(super) fn call_id(&self, face: u32, id: u16, args: &[u32]) -> u32 {
        let mut words = vec![face];
        words.extend_from_slice(args);
        self.words(ESP + 4, &words);
        let mut c = NdllCallV2 {
            teb32: u64::from(TEB),
            esp: u64::from(ESP),
            ..Default::default()
        };
        let rc = super::methods::call(&self.g, id, &mut c, false).unwrap();
        assert_eq!(rc, ret_code::RETURN, "{}", METHODS[usize::from(id)].name);
        c.eax
    }

    /// The bench's call: the arguments written, then only the provider entry timed.
    pub(super) fn timed_call(&self, face: u32, id: u16, args: &[u32]) -> std::time::Duration {
        let mut words = vec![face];
        words.extend_from_slice(args);
        self.words(ESP + 4, &words);
        let mut c = NdllCallV2 {
            teb32: u64::from(TEB),
            esp: u64::from(ESP),
            ..Default::default()
        };
        let t0 = std::time::Instant::now();
        let rc = super::methods::call(&self.g, id, &mut c, false);
        let t = t0.elapsed();
        assert_eq!(rc, Some(ret_code::RETURN));
        t
    }

    pub(super) fn handle(&self, face: u32) -> Handle {
        Handle(self.g.peek_u32(face + 8))
    }

    pub(super) fn live(&self, face: u32) -> bool {
        TABLE.peek(self.handle(face)).is_some()
    }

    /// The public count behind face.
    pub(super) fn count(&self, face: u32) -> u32 {
        let addr = self.g.peek_u32(face + 4);
        // SAFETY: the face's count word is an arena word (Arena::host).
        let w = unsafe { &*(self.g.host(addr) as usize as *const AtomicU32) };
        w.load(Ordering::SeqCst)
    }

    /// The i686 thunk's Release.
    pub(super) fn release(&self, face: u32) -> u32 {
        self.release_and(face, || ())
    }

    /// [Rig::release] with pending run between the thunk's count and the crossing at 0.
    pub(super) fn release_and(&self, face: u32, pending: impl FnOnce()) -> u32 {
        let addr = self.g.peek_u32(face + 4);
        // SAFETY: the face's count word is an arena word (Arena::host).
        let w = unsafe { &*(self.g.host(addr) as usize as *const AtomicU32) };
        let n = w.fetch_sub(1, Ordering::SeqCst) - 1;
        if n != 0 {
            return n;
        }
        let h = self.handle(face);
        pending();
        release_zero(&TABLE, &self.g, h).unwrap()
    }
}

/// The objects a test binds: a vertex, an index and a constant buffer.
pub(super) struct Bufs {
    pub(super) vb: u32,
    pub(super) ib: u32,
    pub(super) cb: u32,
}

pub(super) fn bufs(r: &Rig) -> Bufs {
    Bufs {
        vb: r.buffer(256, 0x1),
        ib: r.buffer(64, 0x2),
        cb: r.buffer(256, 0x4),
    }
}

pub(super) const ARGS: u32 = SCRATCH + 0x100;

/// A frame's worth of state and draws on the context behind face.
fn frame(r: &Rig, face: u32, b: &Bufs) {
    r.words(ARGS, &[b.vb, 16, 4]);
    r.call(
        face,
        "IASetVertexBuffers",
        &[0, 1, ARGS, ARGS + 4, ARGS + 8],
    );
    r.call(face, "IASetIndexBuffer", &[b.ib, 57, 0]);
    r.call(face, "IASetPrimitiveTopology", &[4]);
    r.words(ARGS + 0x20, &[b.cb]);
    r.call(face, "VSSetConstantBuffers", &[1, 1, ARGS + 0x20]);
    let vp = [0.0f32, 0.0, 640.0, 480.0, 0.0, 1.0].map(f32::to_bits);
    r.words(ARGS + 0x40, &vp);
    r.call(face, "RSSetViewports", &[1, ARGS + 0x40]);
    r.call(face, "DrawIndexed", &[6, 0, 0]);
    r.call(face, "Draw", &[3, 0]);
}

/// State the immediate context has before a list runs (ClearState before the list drops it).
fn before(r: &Rig, b: &Bufs) {
    r.call(r.imm(), "IASetPrimitiveTopology", &[5]);
    r.words(ARGS + 0x60, &[b.cb, b.cb]);
    r.call(r.imm(), "PSSetConstantBuffers", &[0, 2, ARGS + 0x60]);
}

fn finish(r: &Rig, d: u32, restore: bool) -> u32 {
    assert_eq!(
        r.call(d, "FinishCommandList", &[u32::from(restore), OUT]),
        0
    );
    let l = r.g.peek_u32(OUT);
    assert_ne!(l, 0);
    l
}

#[test]
fn an_executed_list_records_its_calls_between_two_clear_states() {
    let a = Rig::new();
    let ab = bufs(&a);
    let d = a.deferred();
    frame(&a, d, &ab);
    let l = finish(&a, d, false);
    before(&a, &ab);
    a.capture();
    a.call(a.imm(), "ExecuteCommandList", &[l, 0]);
    a.call(a.imm(), "Draw", &[3, 0]);
    let got = a.stream();

    let b = Rig::new();
    let bb = bufs(&b);
    before(&b, &bb);
    b.capture();
    b.call(b.imm(), "ClearState", &[]);
    frame(&b, b.imm(), &bb);
    b.call(b.imm(), "ClearState", &[]);
    b.call(b.imm(), "Draw", &[3, 0]);
    let want = b.stream();
    assert!(want.iter().any(|l| l.contains("DrawIndexed")), "{want:?}");
    assert_eq!(got, want);
}

#[test]
fn a_nested_list_replays_inside_its_parent() {
    let a = Rig::new();
    let ab = bufs(&a);
    let d1 = a.deferred();
    frame(&a, d1, &ab);
    let l1 = finish(&a, d1, false);
    let d2 = a.deferred();
    a.call(d2, "IASetPrimitiveTopology", &[2]);
    a.call(d2, "ExecuteCommandList", &[l1, 0]);
    a.call(d2, "Draw", &[1, 0]);
    let l2 = finish(&a, d2, false);
    a.capture();
    a.call(a.imm(), "ExecuteCommandList", &[l2, 0]);
    let got = a.stream();

    let b = Rig::new();
    let bb = bufs(&b);
    b.capture();
    let i = b.imm();
    b.call(i, "ClearState", &[]);
    b.call(i, "IASetPrimitiveTopology", &[2]);
    b.call(i, "ClearState", &[]);
    frame(&b, i, &bb);
    b.call(i, "ClearState", &[]);
    b.call(i, "Draw", &[1, 0]);
    b.call(i, "ClearState", &[]);
    assert_eq!(got, b.stream());
}

#[test]
fn a_restoring_execute_gives_the_context_its_state_back() {
    let r = Rig::new();
    let b = bufs(&r);
    let d = r.deferred();
    frame(&r, d, &b);
    let l = finish(&r, d, false);
    r.call(r.imm(), "IASetPrimitiveTopology", &[5]);
    r.capture();
    r.call(r.imm(), "ExecuteCommandList", &[l, 1]);
    let s = r.stream();
    assert!(s.iter().any(|l| l.contains("DrawIndexed")), "{s:?}");
    r.call(r.imm(), "IAGetPrimitiveTopology", &[OUT]);
    assert_eq!(r.g.peek_u32(OUT), 5);
    r.call(
        r.imm(),
        "IAGetVertexBuffers",
        &[0, 1, OUT, OUT + 4, OUT + 8],
    );
    assert_eq!(
        r.g.peek_u32(OUT),
        0,
        "the list's vertex buffer was given back"
    );
    // the list keeps the buffer; the immediate context no longer binds it
    assert_eq!(r.release(b.vb), 0);
    assert!(r.live(b.vb));
    assert_eq!(r.release(l), 0);
    assert!(!r.live(b.vb));
}

#[test]
fn get_on_a_deferred_context_answers_what_it_set() {
    let r = Rig::new();
    let b = bufs(&r);
    let d = r.deferred();
    assert_eq!(r.call(d, "GetType", &[]), 1);
    assert_eq!(r.call(r.imm(), "GetType", &[]), 0);
    assert_eq!(r.call(d, "GetData", &[0, 0, 0, 0]), DXGI_ERROR_INVALID_CALL);
    assert_eq!(
        r.call(r.imm(), "FinishCommandList", &[0, OUT]),
        DXGI_ERROR_INVALID_CALL
    );
    frame(&r, d, &b);
    r.words(
        ARGS + 0x80,
        &[1.0f32.to_bits(), 0.5f32.to_bits(), 0, 1.0f32.to_bits()],
    );
    r.call(d, "OMSetBlendState", &[0, ARGS + 0x80, 0xff]);

    r.call(d, "IAGetPrimitiveTopology", &[OUT]);
    assert_eq!(r.g.peek_u32(OUT), 4);
    r.call(d, "IAGetVertexBuffers", &[0, 2, OUT, OUT + 8, OUT + 16]);
    let got: Vec<u32> = (0..6).map(|i| r.g.peek_u32(OUT + 4 * i)).collect();
    assert_eq!(got, [b.vb, 0, 16, 0, 4, 0]);
    r.call(d, "IAGetIndexBuffer", &[OUT, OUT + 4, OUT + 8]);
    let got: Vec<u32> = (0..3).map(|i| r.g.peek_u32(OUT + 4 * i)).collect();
    assert_eq!(got, [b.ib, 57, 0]);
    r.call(d, "VSGetConstantBuffers", &[0, 2, OUT]);
    assert_eq!((r.g.peek_u32(OUT), r.g.peek_u32(OUT + 4)), (0, b.cb));
    r.words(OUT, &[4]);
    r.call(d, "RSGetViewports", &[OUT, OUT + 4]);
    assert_eq!(r.g.peek_u32(OUT), 1);
    assert_eq!(r.g.peek_u32(OUT + 12), 640.0f32.to_bits());
    r.call(d, "OMGetBlendState", &[0, OUT, OUT + 16]);
    assert_eq!(r.g.peek_u32(OUT + 4), 0.5f32.to_bits());
    assert_eq!(r.g.peek_u32(OUT + 16), 0xff);
    // the Get*s' references are the app's
    for f in [b.vb, b.ib, b.cb] {
        r.release(f);
    }

    // restore: the next list starts from this one's state
    let l1 = finish(&r, d, true);
    r.call(d, "IAGetPrimitiveTopology", &[OUT]);
    assert_eq!(r.g.peek_u32(OUT), 4);
    // otherwise from the cleared state
    let l2 = finish(&r, d, false);
    r.call(d, "IAGetPrimitiveTopology", &[OUT]);
    assert_eq!(r.g.peek_u32(OUT), 0);
    r.call(d, "IAGetVertexBuffers", &[0, 1, OUT, OUT + 4, OUT + 8]);
    assert_eq!(r.g.peek_u32(OUT), 0);
    r.call(d, "OMGetBlendState", &[0, OUT, OUT + 16]);
    assert_eq!(
        (r.g.peek_u32(OUT + 4), r.g.peek_u32(OUT + 16)),
        (1.0f32.to_bits(), u32::MAX)
    );
    for l in [l1, l2] {
        assert_eq!(r.release(l), 0);
    }
}

#[test]
fn a_list_keeps_its_objects_until_it_is_released() {
    let r = Rig::new();
    let b = bufs(&r);
    let d = r.deferred();
    frame(&r, d, &b);
    let l = finish(&r, d, false);
    for f in [b.vb, b.ib, b.cb] {
        assert_eq!(r.release(f), 0);
        assert!(r.live(f), "held by the list");
    }
    // an unfinished list's objects go with its context
    let extra = r.buffer(64, 0x1);
    r.words(ARGS, &[extra, 4, 0]);
    r.call(d, "IASetVertexBuffers", &[3, 1, ARGS, ARGS + 4, ARGS + 8]);
    assert_eq!(r.release(extra), 0);
    assert!(r.live(extra));
    assert_eq!(r.release(d), 0);
    assert!(!r.live(extra));
    assert!(r.live(b.vb), "the finished list is not the context's");
    assert_eq!(r.release(l), 0);
    for f in [b.vb, b.ib, b.cb] {
        assert!(!r.live(f));
    }
}

#[test]
fn finish_with_a_null_out_ends_the_list() {
    let r = Rig::new();
    let b = bufs(&r);
    let d = r.deferred();
    frame(&r, d, &b);
    assert_eq!(r.call(d, "FinishCommandList", &[0, 0]), 0x8000_4003);
    assert_eq!(r.release(b.vb), 0);
    assert!(!r.live(b.vb), "the dropped list gave its holds back");
}

#[test]
fn create_deferred_context_records_and_executes_draws() {
    let r = Rig::new();
    let b = bufs(&r);
    assert_eq!(
        crate::queries::create_deferred_context(&TABLE, &r.g, r.dev.device, 0, OUT),
        Ok(0)
    );
    let d = r.g.peek_u32(OUT);
    assert_ne!(d, 0);
    frame(&r, d, &b);
    assert_eq!(r.call(d, "FinishCommandList", &[0, OUT]), 0);
    let l = r.g.peek_u32(OUT);
    assert_ne!(l, 0);
    r.capture();
    r.call(r.imm(), "ExecuteCommandList", &[l, 0]);
    let s = r.stream();
    assert!(s.iter().any(|l| l.contains("DrawIndexed")), "{s:?}");
    assert!(s.iter().any(|l| l.contains("Draw {")), "{s:?}");
}

#[test]
fn second_list_after_failed_finish_replays_only_its_own_calls() {
    let r = Rig::new();
    let b = bufs(&r);
    let d = r.deferred();
    frame(&r, d, &b);
    assert_eq!(r.call(d, "FinishCommandList", &[0, 0]), 0x8000_4003);

    r.call(d, "IASetPrimitiveTopology", &[4]);
    r.call(d, "Draw", &[3, 0]);
    assert_eq!(r.call(d, "FinishCommandList", &[0, OUT]), 0);
    let l = r.g.peek_u32(OUT);
    assert_ne!(l, 0);

    r.capture();
    r.call(r.imm(), "ExecuteCommandList", &[l, 0]);
    let got = r.stream();
    assert!(got.iter().any(|l| l.contains("Draw {")), "{got:?}");
    assert!(!got.iter().any(|l| l.contains("DrawIndexed")), "{got:?}");

    let want = Rig::new();
    want.capture();
    want.call(want.imm(), "ClearState", &[]);
    want.call(want.imm(), "IASetPrimitiveTopology", &[4]);
    want.call(want.imm(), "Draw", &[3, 0]);
    want.call(want.imm(), "ClearState", &[]);
    assert_eq!(got, want.stream());
}

#[test]
fn releasing_deferred_context_returns_unfinished_holds_and_leaves_finished_list_executable() {
    let r = Rig::new();
    let base_live = r.live_count();

    let d1 = r.deferred();
    let b1 = bufs(&r);
    frame(&r, d1, &b1);
    for f in [b1.vb, b1.ib, b1.cb] {
        assert_eq!(r.release(f), 0);
        assert!(r.live(f));
    }
    assert!(r.live_count() > base_live);
    assert_eq!(r.release(d1), 0);
    assert!(!r.live(d1));
    for f in [b1.vb, b1.ib, b1.cb] {
        assert!(!r.live(f));
    }
    assert_eq!(r.live_count(), base_live);

    let d2 = r.deferred();
    let b2 = bufs(&r);
    frame(&r, d2, &b2);
    let l = finish(&r, d2, false);
    assert_eq!(r.release(d2), 0);
    assert!(!r.live(d2));
    for f in [b2.vb, b2.ib, b2.cb] {
        assert_eq!(r.release(f), 0);
        assert!(r.live(f));
    }

    r.capture();
    r.call(r.imm(), "ExecuteCommandList", &[l, 0]);
    let s = r.stream();
    assert!(s.iter().any(|l| l.contains("DrawIndexed")), "{s:?}");
    assert!(s.iter().any(|l| l.contains("Draw {")), "{s:?}");

    assert_eq!(r.release(l), 0);
    assert_eq!(r.live_count(), base_live);
}

#[test]
fn finish_restore_keeps_or_clears_state_for_the_next_list() {
    let r = Rig::new();
    let b = bufs(&r);
    let d = r.deferred();
    frame(&r, d, &b);

    let l1 = finish(&r, d, true);
    r.call(d, "IAGetPrimitiveTopology", &[OUT]);
    assert_eq!(r.g.peek_u32(OUT), 4);
    r.call(d, "IAGetVertexBuffers", &[0, 1, OUT, OUT + 4, OUT + 8]);
    assert_eq!(r.g.peek_u32(OUT), b.vb);
    r.release(b.vb);
    r.words(OUT, &[4]);
    r.call(d, "RSGetViewports", &[OUT, OUT + 4]);
    assert_eq!(r.g.peek_u32(OUT), 1);
    assert_eq!(r.g.peek_u32(OUT + 12), 640.0f32.to_bits());

    r.call(d, "Draw", &[3, 0]);
    let l2 = finish(&r, d, false);
    r.call(d, "IAGetPrimitiveTopology", &[OUT]);
    assert_eq!(r.g.peek_u32(OUT), 0);
    r.call(d, "IAGetVertexBuffers", &[0, 1, OUT, OUT + 4, OUT + 8]);
    assert_eq!(r.g.peek_u32(OUT), 0);
    r.words(OUT, &[4]);
    r.call(d, "RSGetViewports", &[OUT, OUT + 4]);
    assert_eq!(r.g.peek_u32(OUT), 0);

    r.call(d, "Draw", &[3, 0]);
    let l3 = finish(&r, d, false);

    r.capture();
    r.call(r.imm(), "ExecuteCommandList", &[l2, 0]);
    let restored = r.stream();
    assert!(restored.iter().any(|l| l.contains("640.0")), "{restored:?}");
    assert!(
        restored.iter().any(|l| l.contains("Draw {")),
        "{restored:?}"
    );

    r.capture();
    r.call(r.imm(), "ExecuteCommandList", &[l3, 0]);
    let cleared = r.stream();
    assert!(!cleared.iter().any(|l| l.contains("640.0")), "{cleared:?}");

    let want_cleared = Rig::new();
    want_cleared.capture();
    want_cleared.call(want_cleared.imm(), "ClearState", &[]);
    want_cleared.call(want_cleared.imm(), "Draw", &[3, 0]);
    want_cleared.call(want_cleared.imm(), "ClearState", &[]);
    assert_eq!(cleared, want_cleared.stream());

    for l in [l1, l2, l3] {
        assert_eq!(r.release(l), 0);
    }
}

#[test]
fn finish_command_list_returns_buried_faces_to_the_slab() {
    let r = Rig::new();
    let d = r.deferred();
    let b = bufs(&r);
    frame(&r, r.imm(), &b);
    for f in [b.vb, b.ib, b.cb] {
        assert_eq!(r.release(f), 0);
        assert!(r.live(f));
    }
    r.call(r.imm(), "ClearState", &[]);
    for f in [b.vb, b.ib, b.cb] {
        assert!(!r.live(f));
        assert_eq!(r.g.peek_u32(f + 12) & face_flags::DEAD, 0);
    }
    let l = finish(&r, d, false);
    let buried = {
        let mut guard = lock_of(&TABLE, r.dev.device).unwrap().unwrap();
        guard.objs().take_buried()
    };
    assert!(buried.is_empty(), "buried faces left: {}", buried.len());
    for f in [b.vb, b.ib, b.cb] {
        assert_ne!(r.g.peek_u32(f + 12) & face_flags::DEAD, 0);
    }
    assert_eq!(r.release(l), 0);
}

/// The id of ID3D11DeviceContext method name.
pub(super) fn ctx_method(name: &str) -> u16 {
    METHODS
        .iter()
        .position(|m| m.iface.starts_with("ID3D11DeviceContext") && m.name == name)
        .unwrap() as u16
}
