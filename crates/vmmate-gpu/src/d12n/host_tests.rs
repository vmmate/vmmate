//! Native12 through its handlers, ring-level: Cmd12 bytes written by the producer's Writer into
//! memory the test owns (read in place through RawRanges, as from the producer's arena), a mock
//! Submit12 that records the queue side, and the mock encoder.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use vmmate_d3d12::rootpack::RootPack;
use vmmate_d3d12::rootsig::{
    OFFSET_APPEND, Param, Range, RangeKind, RootParam, RootSignature, StaticSampler as DSampler,
    ViewKind, vis,
};
use vmmate_gpucmd::cmd::{
    ArenaRange, ListRef, Pso12Desc, RootParam12, RootRange12, StaticSampler12,
};
use vmmate_gpucmd::cmd12::{self, Bind, Cmd12, VbView, Viewport};
use vmmate_gpucmd::wire::List;

use super::{
    Ack12, Encode12, Fb12, FbQueue, Native12, PresentCheck, PresentOps12, PresentOut, PresentQueue,
    RawAck, Resid12, Retire12, Submit12, Wait12, encode_present_cmds, root_pack,
};
use crate::d12n::barrier::BarrierMode;
use crate::d12n::d3d::pass_flags;
use crate::d12n::enc::Raster;
use crate::d12n::list::NoHooks;
use crate::d12n::mock::{Call, M, MockB, MockEnc12};
use crate::d12n::reg::{
    Buf12, ComputePso12, GfxPso12, Obj12, RootSig12, RootSlot, Tex12, View12, ViewTarget,
};
use crate::d12n::root::{RecordPages, VecPages};

const DUMMY: u64 = 0xd000_0000;
const PAGES: u64 = 0x7000_0000;

const SIG: u32 = 1;
const PSO: u32 = 2;
const PPSO: u32 = 3; // a Pso12 (pending build)
const CPSO: u32 = 4; // a compute Pso12
const MPSO: u32 = 5; // a mesh Pso12
const FPSO: u32 = 6; // a Pso12 whose build fails
const HOLE: u32 = 7; // never created
const SIG2: u32 = 8;
const RT: u32 = 10;
const RTV: u32 = 11;
const BUF: u32 = 20;
const BUF2: u32 = 21;
const HEAP: u32 = 30;
const ALLOC: u32 = 50;
const ALLOC2: u32 = 51;
const L1: u32 = 100;
const L2: u32 = 101;
const VA: u64 = 0x5_0000_0000;
const VA2: u64 = 0x5_0001_0000;

#[derive(Clone, Debug, PartialEq)]
enum Ev {
    Classic(u64),
    Open,
    Drop,
    Wait(Wait12),
    ResCommit,
    Commit(u64),
    WaitDrawable,
    CommitPresent(u64),
    SignalDrawable,
    InCbFeedback,
    DrawablePresent,
    Signal(u64),
}

struct MockJob {
    enc: MockEnc12,
    pages: RecordPages<VecPages>,
    /// The pages of jobs committed with it (encoded ahead).
    more: Vec<RecordPages<VecPages>>,
    /// Metal refused something while encoding (never committed while set).
    error: bool,
}

/// What the executor stored in producer words (verdicts, PSO states), by address.
#[derive(Default)]
struct Words(BTreeMap<u64, u64>);

impl Ack12 for Words {
    fn store(&mut self, addr: u64, value: u64) {
        if addr != 0 {
            self.0.insert(addr, value);
        }
    }
}

impl Words {
    fn get(&self, addr: u64) -> u64 {
        self.0.get(&addr).copied().unwrap_or(0)
    }

    /// What the producer does when it reuses a word.
    fn set(&mut self, addr: u64, value: u64) {
        self.0.insert(addr, value);
    }
}

/// A throwaway word store.
fn nw() -> Words {
    Words::default()
}

/// List `list`'s verdict word address in the tests.
fn lw(list: u32) -> u64 {
    0x10_0000 + u64::from(list) * 8
}

/// The producer's device word in the tests.
const DEV_WORD: u64 = 0x20_0000;

#[derive(Default)]
struct MockSub {
    serial: u64,
    /// Classic work is waiting to be committed.
    classic: bool,
    ev: Vec<Ev>,
    fail_open: bool,
    fail_wait: Option<Wait12>,
    fail_commit: Option<String>,
    /// The encode call (0-based, across jobs) during which Metal refuses something the list
    /// encoder does not see.
    metal_error_on: Option<usize>,
    encodes: usize,
    /// job_discard cannot drop a list's buffers.
    fail_discard: bool,
    /// Counter heap entries of each job opened (`MockEnc12::stamp_cap`).
    stamps: u32,
    /// Serials something on the GPU timeline will signal (classic batches, groups, queue
    /// signals): a queue wait on any other serial would hang.
    signalled: BTreeSet<u64>,
    /// Residency refcounts by name (b<id>, t<id>, h<id>).
    resident: BTreeMap<String, i32>,
    committed: Vec<(u64, MockJob)>,
    /// Every `retired(safe)` call.
    retired: Vec<u64>,
}

impl MockSub {
    fn job(&self, serial: u64) -> &MockJob {
        &self
            .committed
            .iter()
            .find(|(s, _)| *s == serial)
            .expect("committed serial")
            .1
    }

    fn trace(&self, serial: u64) -> Vec<String> {
        self.job(serial).enc.trace()
    }

    fn res(&self, name: &str) -> i32 {
        self.resident.get(name).copied().unwrap_or(0)
    }
}

impl Submit12 for MockSub {
    type B = MockB;
    type Job = MockJob;
    type Mark = (usize, bool, u32);

    fn commit_classic(&mut self) -> u64 {
        if std::mem::take(&mut self.classic) {
            self.serial += 1;
            self.signalled.insert(self.serial);
        }
        self.ev.push(Ev::Classic(self.serial));
        self.serial
    }
    fn next_serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }
    fn open_job(&mut self) -> Result<MockJob, String> {
        if self.fail_open {
            return Err("no allocator".into());
        }
        self.ev.push(Ev::Open);
        let mut enc = MockEnc12::default();
        enc.stamp_cap = self.stamps;
        Ok(MockJob {
            enc,
            pages: RecordPages::new(VecPages::new(PAGES)),
            more: Vec::new(),
            error: false,
        })
    }
    fn encode<F: Encode12<MockB>>(&mut self, job: &mut MockJob, f: &mut F) -> F::Out {
        let out = f.run(&mut job.enc, &mut job.pages);
        if self.metal_error_on == Some(self.encodes) {
            job.error = true;
        }
        self.encodes += 1;
        out
    }
    fn job_mark(&self, job: &MockJob) -> (usize, bool, u32) {
        (job.enc.calls.len(), job.error, job.enc.stamps)
    }
    fn job_failed_since(&self, job: &MockJob, mark: (usize, bool, u32)) -> bool {
        job.error && !mark.1
    }
    fn job_discard(&mut self, job: &mut MockJob, mark: (usize, bool, u32)) -> bool {
        if self.fail_discard {
            job.error = true;
            return false;
        }
        job.enc.calls.truncate(mark.0);
        job.error = mark.1;
        job.enc.stamps = mark.2;
        true
    }
    fn drop_job(&mut self, _job: MockJob) {
        self.ev.push(Ev::Drop);
    }
    fn job_used(&self, job: &MockJob) -> bool {
        !job.enc.calls.is_empty()
    }
    fn start_waits(&mut self) {}
    fn wait(&mut self, w: Wait12) -> bool {
        if let Wait12::Serial(v) = w {
            assert!(
                v == 0 || self.signalled.contains(&v),
                "MTL4 wait on serial {v}, which nothing signals"
            );
        }
        self.ev.push(Ev::Wait(w));
        if self.fail_wait == Some(w) {
            self.fail_wait = None;
            return false;
        }
        true
    }
    fn commit_group(
        &mut self,
        jobs: Vec<MockJob>,
        serial: u64,
        _fb: &FbQueue,
    ) -> Result<(), String> {
        if let Some(e) = self.fail_commit.take() {
            return Err(e);
        }
        assert!(!jobs.is_empty(), "commit of no job");
        let mut it = jobs.into_iter();
        let mut job = it.next().expect("checked");
        for j in it {
            assert!(!j.error, "commit of a job Metal refused");
            job.enc.calls.extend(j.enc.calls);
            job.more.push(j.pages);
        }
        assert!(!job.error, "commit of a job Metal refused");
        self.ev.push(Ev::Commit(serial));
        self.signalled.insert(serial);
        self.committed.push((serial, job));
        Ok(())
    }
    fn signal(&mut self, serial: u64) {
        self.ev.push(Ev::Signal(serial));
        self.signalled.insert(serial);
    }
    fn residency(&mut self, r: Resid12<'_, MockB>, add: bool) {
        let name = match r {
            Resid12::Buffer(b) => format!("b{}", b.0),
            Resid12::Texture(t) => format!("t{}", t.0),
            Resid12::Heap(id) => format!("h{id}"),
        };
        let n = self.resident.entry(name).or_default();
        *n += if add { 1 } else { -1 };
        assert!(*n >= 0, "residency removed more often than added");
    }
    fn residency_commit(&mut self) {
        self.ev.push(Ev::ResCommit);
    }
    fn retired(&mut self, safe: u64) {
        self.retired.push(safe);
    }
}

/// Producer arena memory the test owns (4-aligned pages that live as long as the arena).
#[derive(Default)]
struct Arena(Vec<Vec<u32>>);

impl Arena {
    fn range(&mut self, cmds: &[Cmd12]) -> ArenaRange {
        let mut bytes = Vec::new();
        let mut w = cmd12::Writer::new(&mut bytes);
        for c in cmds {
            w.push(c).unwrap_or_else(|e| panic!("{c:?}: {e:?}"));
        }
        let words: Vec<u32> = bytes
            .chunks(4)
            .map(|c| u32::from_le_bytes(c.try_into().expect("records are 4-aligned")))
            .collect();
        let g = ArenaRange {
            addr: words.as_ptr().expose_provenance() as u64,
            len: bytes.len() as u32,
        };
        self.0.push(words);
        g
    }
}

fn gfx_pso(pso: u32) -> Obj12<MockB> {
    Obj12::Gfx(GfxPso12 {
        pso: M(pso),
        ds: None,
        raster: Raster::default(),
        root_sig: SIG,
        mesh: None,
        tess: false,
        samplers: Default::default(),
    })
}

fn desc(kind: u32) -> Pso12Desc {
    Pso12Desc {
        root_sig: SIG,
        kind,
        shaders: [0; 8],
        input_layout: 0,
        blend: 0,
        raster: 0,
        depth: 0,
        sample_mask: !0,
        topology: 3,
        rtv_count: 1,
        rtv_formats: [0; 8],
        dsv_format: 0,
        samples: 1,
        quality: 0,
        strip_cut: 0,
        flags: 0,
    }
}

fn root_wire() -> (Vec<RootParam12>, Vec<RootRange12>) {
    let p = |kind, offset, reg, first, num| RootParam12 {
        kind,
        visibility: 0,
        offset,
        reg,
        space: 0,
        first,
        num,
    };
    (
        vec![p(0, 0, 0, 0, 2), p(1, 8, 1, 0, 0), p(4, 16, 0, 0, 1)],
        vec![RootRange12 {
            class: 0,
            base: 0,
            count: 8,
            space: 0,
            table_offset: 0,
            flags: 0,
        }],
    )
}

/// A device with a root signature, a graphics PSO, a render target, two buffers placed at VA and
/// VA2, and a descriptor heap; the setup's queue events are cleared.
fn device() -> (Native12<MockB>, MockSub) {
    let mut sub = MockSub::default();
    let dummy = Buf12 {
        buf: M(0),
        addr: DUMMY,
        len: 64 << 10,
    };
    let mut n = Native12::new(&mut sub, dummy, BarrierMode::Full);
    let (params, ranges) = root_wire();
    n.root_sig12(SIG, 0, 24, &params, &ranges, &[])
        .expect("root sig");
    n.insert(&mut sub, PSO, gfx_pso(PSO));
    n.insert(
        &mut sub,
        RT,
        Obj12::Texture(Tex12 {
            tex: M(RT),
            width: 64,
            height: 32,
            depth: 1,
            layers: 1,
            mips: 1,
            samples: 1,
            block_h: 1,
            block_w: 1,
            block_bytes: 4,
            is_depth: false,
            has_stencil: false,
        }),
    );
    n.insert(
        &mut sub,
        RTV,
        Obj12::View(View12 {
            resource: RT,
            target: ViewTarget::Texture {
                tex: M(RT),
                level: 0,
                slice: 0,
                slices: 1,
                width: 64,
                height: 32,
                samples: 1,
                is_depth: false,
                has_stencil: false,
            },
        }),
    );
    for (id, addr, va) in [(BUF, 0x1000_0000, VA), (BUF2, 0x2000_0000, VA2)] {
        n.insert(
            &mut sub,
            id,
            Obj12::Buffer(Buf12 {
                buf: M(id),
                addr,
                len: 0x10000,
            }),
        );
        n.va12(va, 0x10000, id, 0).expect("va12");
    }
    n.insert(
        &mut sub,
        HEAP,
        Obj12::Heap(crate::d12n::reg::Heap12 {
            addr: 0x3000_0000,
            count: 64,
            version: 1,
            mirrored: true,
        }),
    );
    sub.ev.clear();
    (n, sub)
}

fn setup(bind: Bind, pso: u32) -> Vec<Cmd12<'static>> {
    vec![Cmd12::SetRootSig { bind, sig: SIG }, Cmd12::SetPso { pso }]
}

fn gfx_list(pso: u32) -> Vec<Cmd12<'static>> {
    let mut v = setup(Bind::Graphics, pso);
    v.extend([
        Cmd12::Topology(4),
        Cmd12::Viewports(List::Slice(&[Viewport {
            x: 0.0,
            y: 0.0,
            width: 64.0,
            height: 32.0,
            min_depth: 0.0,
            max_depth: 1.0,
        }])),
        Cmd12::Targets {
            rtvs: List::Slice(&[RTV]),
            dsv: 0,
            flags: 0,
        },
        Cmd12::Draw {
            vertices: 3,
            instances: 1,
            first_vertex: 0,
            first_instance: 0,
        },
    ]);
    v
}

fn compute_list(pso: u32) -> Vec<Cmd12<'static>> {
    let mut v = setup(Bind::Compute, pso);
    v.push(Cmd12::Dispatch { x: 2, y: 1, z: 1 });
    v
}

fn close(
    n: &mut Native12<MockB>,
    a: &mut Arena,
    list: u32,
    generation: u32,
    alloc: u32,
    cmds: &[Cmd12],
) {
    close_w(n, a, list, generation, alloc, cmds, 0, &mut nw());
}

/// A close with ListClosed `flags`, its verdict word at lw(list), stores into `w`.
#[allow(clippy::too_many_arguments, reason = "the record's fields")]
fn close_w(
    n: &mut Native12<MockB>,
    a: &mut Arena,
    list: u32,
    generation: u32,
    alloc: u32,
    cmds: &[Cmd12],
    flags: u32,
    w: &mut Words,
) {
    let g = a.range(cmds);
    // SAFETY: the range lies in the Arena the caller keeps alive.
    unsafe {
        n.list_closed(
            list,
            generation,
            alloc,
            cmds.len() as u32,
            flags,
            lw(list),
            DEV_WORD,
            [g],
            w,
        )
    }
    .expect("list_closed");
}

fn exec(n: &mut Native12<MockB>, sub: &mut MockSub, refs: &[(u32, u32)]) -> Option<u64> {
    exec_w(n, sub, &mut nw(), refs)
}

fn exec_w(
    n: &mut Native12<MockB>,
    sub: &mut MockSub,
    w: &mut Words,
    refs: &[(u32, u32)],
) -> Option<u64> {
    let refs: Vec<ListRef> = refs
        .iter()
        .map(|&(list, generation)| ListRef { list, generation })
        .collect();
    // SAFETY: every range was written into an Arena the caller keeps alive.
    unsafe { n.execute12(sub, &mut NoHooks, w, 0, refs) }.expect("execute12")
}

fn ok_fb(serial: u64) -> Fb12 {
    Fb12 {
        serial,
        error: None,
        gpu_start: 0.0,
        gpu_end: 0.0,
    }
}

fn pending_slot(n: &Native12<MockB>, id: u32) -> Arc<Obj12<MockB>> {
    let e = n.reg().get(id).expect("pso12 entry");
    assert!(matches!(&*e, Obj12::Pso(_)));
    e
}

fn fill(e: &Arc<Obj12<MockB>>, v: Result<Obj12<MockB>, &str>) {
    let Obj12::Pso(p) = &**e else {
        panic!("not a Pso12 entry")
    };
    assert!(
        p.slot
            .build_on_worker(|| v.map(Arc::new).map_err(Arc::from))
            .is_some()
    );
}

#[test]
fn execute_follows_m1_order_and_keeps_what_its_lists_reach() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    sub.classic = true;
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(2));
    assert_eq!(
        sub.ev,
        vec![
            Ev::Classic(1),
            Ev::Open,
            Ev::Wait(Wait12::Serial(1)),
            Ev::Wait(Wait12::TileGate),
            Ev::Wait(Wait12::LayerCopies),
            Ev::Wait(Wait12::ComputeLane),
            Ev::ResCommit,
            Ev::Commit(2),
        ]
    );
    let t = sub.trace(2);
    assert_eq!(&t[..2], ["begin", "residency"]);
    assert!(
        t.contains(&"pso2".to_string()) && t.contains(&"draw".to_string()),
        "{t:?}"
    );
    assert_eq!(t.last().map(String::as_str), Some("endbuf"));
    // keepalive: the root signature, PSO and RTV (which holds its texture), with serial 2
    let (s, keep) = n.keeps.front().expect("keepalive held");
    assert_eq!((*s, keep.len()), (2, 3));
    for id in [SIG, PSO, RTV] {
        let e = n.reg().get(id).unwrap();
        assert!(keep.iter().any(|k| Arc::ptr_eq(k, &e)), "id {id} kept");
    }
    assert_eq!(n.last_mtl4_serial(), 2);
    let c = n.counters();
    assert_eq!((c.native, c.groups, c.records, c.switch), (1, 1, 6, 1));
    assert_eq!(c.stats.draws, 1);
    assert!(n.counters().line().contains("d12n_native=1"));
    assert!(n.counters().line().contains("d12n_unmapped_va=0"));
    // the classic side waits for serial 2 once
    assert_eq!(n.take_classic_wait(), Some(2));
    assert_eq!(n.take_classic_wait(), None);
    assert_eq!(n.counters().switch, 2);
    // again with no classic work: no switch, residency clean, waits for the last serial
    sub.ev.clear();
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1), (L1, 1)]), Some(3));
    assert_eq!(
        sub.ev,
        vec![
            Ev::Classic(2),
            Ev::Open,
            Ev::Wait(Wait12::Serial(2)),
            Ev::Wait(Wait12::TileGate),
            Ev::Wait(Wait12::LayerCopies),
            Ev::Wait(Wait12::ComputeLane),
            Ev::Commit(3),
        ]
    );
    assert_eq!(
        sub.trace(3).iter().filter(|c| *c == "begin").count(),
        2,
        "each list encoded again (H3)"
    );
    assert_eq!(n.keeps.back().map(|k| (k.0, k.1.len())), Some((3, 6)));
    assert_eq!(n.counters().switch, 2);
    // keepalives drop once their group completed with feedback
    let fb = n.feedback();
    fb.push(ok_fb(2));
    fb.push(ok_fb(3));
    n.retire(&mut sub, 2);
    assert_eq!(n.keeps.len(), 1);
    n.retire(&mut sub, 3);
    assert!(n.keeps.is_empty());
}

#[test]
fn stale_generations_and_unknown_lists_are_dropped() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 2), (L2, 1)]), None);
    assert!(sub.ev.is_empty(), "nothing committed: {:?}", sub.ev);
    assert_eq!(n.counters().stale, 2);
    // a stale reference beside a live one: only the live one is encoded
    close(&mut n, &mut a, L1, 2, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1), (L1, 2)]), Some(1));
    assert_eq!(n.counters().stale, 3);
    assert_eq!(n.counters().native, 1);
    // bad queue type
    // SAFETY: no list is read.
    assert!(unsafe { n.execute12(&mut sub, &mut NoHooks, &mut nw(), 1, []) }.is_err());
}

#[test]
fn alloc_reset_acks_and_makes_its_lists_stale() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    close(&mut n, &mut a, L2, 1, ALLOC2, &gfx_list(PSO));
    let ack = AtomicU64::new(0);
    let addr = (&raw const ack).expose_provenance() as u64;
    // SAFETY: `ack` outlives every store.
    let mut w = unsafe { RawAck::new() };
    n.alloc_reset(ALLOC, 1, addr, &mut w).expect("reset");
    assert_eq!(ack.load(Ordering::Acquire), 1);
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1), (L2, 1)]), Some(1));
    assert_eq!((n.counters().stale, n.counters().native), (1, 1));
    // a refused reset changes nothing: the epoch does not advance, a misaligned ack
    close(&mut n, &mut a, L1, 2, ALLOC, &gfx_list(PSO));
    assert!(n.alloc_reset(ALLOC, 1, addr, &mut w).is_err());
    assert!(n.alloc_reset(ALLOC, 2, addr + 4, &mut w).is_err());
    assert_eq!(ack.load(Ordering::Acquire), 1);
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 2)]), Some(2), "L1 still live");
    // the refused epoch 2 was not taken; 0 is no ack
    n.alloc_reset(ALLOC, 2, 0, &mut w).expect("no ack");
    assert_eq!(ack.load(Ordering::Acquire), 1);
    n.alloc_reset(ALLOC, 4, addr, &mut w).expect("ack");
    assert_eq!(ack.load(Ordering::Acquire), 4);
    // a list re-closed after the reset is live again
    close(&mut n, &mut a, L1, 3, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 3)]), Some(3));
}

#[test]
fn ack_writers_see_the_epoch_and_raw_acks_ignore_bad_addresses() {
    struct Rec(Vec<(u64, u64)>);
    impl Ack12 for Rec {
        fn store(&mut self, addr: u64, value: u64) {
            self.0.push((addr, value));
        }
    }
    let (mut n, _sub) = device();
    let mut w = Rec(Vec::new());
    n.alloc_reset(ALLOC, 7, 0x1000, &mut w).unwrap();
    assert_eq!(w.0, vec![(0x1000, 7)]);
    let ack = [AtomicU64::new(0), AtomicU64::new(0)];
    let base = (&raw const ack[0]).expose_provenance() as u64;
    // SAFETY: `ack` outlives the stores; the bad addresses are never written.
    let mut raw = unsafe { RawAck::new() };
    raw.store(0, 9);
    raw.store(base + 4, 9);
    assert_eq!(ack[0].load(Ordering::Acquire), 0);
    assert_eq!(ack[1].load(Ordering::Acquire), 0);
    raw.store(base + 8, 9);
    assert_eq!(ack[1].load(Ordering::Acquire), 9);
}

#[test]
fn pso_not_ready_within_the_budget_skips_the_list_before_the_queue_side() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    n.pso12(PPSO, 0, &desc(0), &mut nw()).unwrap();
    n.pso12(FPSO, 0, &desc(0), &mut nw()).unwrap();
    n.pso_budget = Duration::from_millis(30);
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PPSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), None);
    assert!(
        sub.ev.is_empty(),
        "no queue-side call around the wait: {:?}",
        sub.ev
    );
    assert_eq!(n.counters().lost.get("pso_timeout"), Some(&1));
    assert_eq!(n.counters().pso_wait, 1);
    // built on a worker while the list waits
    n.pso_budget = Duration::from_secs(5);
    let e = pending_slot(&n, PPSO);
    let t = std::thread::spawn(move || {
        // Timing: the build lands well inside the 5 s budget; the outcome is asserted
        std::thread::sleep(Duration::from_millis(50));
        fill(&e, Ok(gfx_pso(PPSO)));
    });
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    t.join().unwrap();
    assert!(sub.trace(1).contains(&"pso3".to_string()));
    assert_eq!(n.counters().pso_wait, 2);
    // a failed build
    fill(&pending_slot(&n, FPSO), Err("untranslatable"));
    close(&mut n, &mut a, L2, 1, ALLOC, &gfx_list(FPSO));
    sub.ev.clear();
    assert_eq!(exec(&mut n, &mut sub, &[(L2, 1)]), None);
    assert!(sub.ev.is_empty());
    assert_eq!(n.counters().lost.get("pso_failed:other"), Some(&1));
}

/// S5b: a COMPUTE queue's Execute12 is a group like a direct one: the classic commit
/// first (lane 1's open work is committed there), then every wait, the compute lane's included
/// (the executor makes it lane 1's tail inside a lane-1 bracket), before the group commits; each
/// job of a group split by its counter heap waits again before its own commit.
#[test]
fn a_compute_queue_group_waits_for_the_compute_lane_before_it_commits() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    n.pso12(CPSO, 0, &desc(1), &mut nw()).unwrap();
    fill(
        &pending_slot(&n, CPSO),
        Ok(Obj12::Compute(ComputePso12 {
            pso: M(CPSO),
            threads: [8, 1, 1],
            root_sig: SIG,
            samplers: Default::default(),
        })),
    );
    close(&mut n, &mut a, L1, 1, ALLOC, &compute_list(CPSO));
    sub.classic = true;
    let refs = [ListRef {
        list: L1,
        generation: 1,
    }];
    // SAFETY: the ranges were written into `a`, alive here.
    let s = unsafe { n.execute12(&mut sub, &mut NoHooks, &mut nw(), 2, refs) };
    assert_eq!(s, Ok(Some(2)));
    let commit = sub
        .ev
        .iter()
        .position(|e| *e == Ev::Commit(2))
        .expect("the group committed");
    let lane = sub
        .ev
        .iter()
        .position(|e| *e == Ev::Wait(Wait12::ComputeLane))
        .expect("the compute lane waited for");
    assert!(
        sub.ev[0] == Ev::Classic(1) && lane < commit,
        "classic commit, the lane wait, then the group: {:?}",
        sub.ev
    );
    assert!(sub.trace(2).contains(&"cpso4".to_string()));
    for q in [1, 4] {
        // SAFETY: as above.
        let r = unsafe { n.execute12(&mut sub, &mut NoHooks, &mut nw(), q, refs) };
        assert_eq!(r, Err("execute12 queue"), "queue type {q}");
    }
}

#[test]
fn compute_and_mesh_gates_each_have_their_flag() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    n.pso12(CPSO, 0, &desc(1), &mut nw()).unwrap();
    n.pso12(MPSO, 0, &desc(2), &mut nw()).unwrap();
    fill(
        &pending_slot(&n, CPSO),
        Ok(Obj12::Compute(ComputePso12 {
            pso: M(CPSO),
            threads: [8, 1, 1],
            root_sig: SIG,
            samplers: Default::default(),
        })),
    );
    fill(&pending_slot(&n, MPSO), Ok(gfx_pso(MPSO)));
    close(&mut n, &mut a, L1, 1, ALLOC, &compute_list(CPSO));
    close(&mut n, &mut a, L2, 1, ALLOC, &gfx_list(MPSO));
    assert!(n.compute && n.mesh, "defaults: compute and mesh on");
    n.mesh = false;
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1), (L2, 1)]), Some(1));
    let t = sub.trace(1);
    assert!(
        t.contains(&"cpso4".to_string()) && !t.contains(&"pso5".to_string()),
        "{t:?}"
    );
    assert_eq!(n.counters().lost.get("pso_kind"), Some(&1));
    n.compute = false;
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), None);
    assert_eq!(n.counters().lost.get("pso_kind"), Some(&2));
    n.mesh = true;
    assert_eq!(exec(&mut n, &mut sub, &[(L2, 1)]), Some(2));
    assert!(sub.trace(2).contains(&"pso5".to_string()));
    assert_eq!(n.counters().lost.get("pso_kind"), Some(&2));
    let mut d = desc(2);
    d.shaders[6] = 9;
    n.pso12(61, 0, &d, &mut nw()).unwrap();
    fill(&pending_slot(&n, 61), Ok(gfx_pso(61)));
    close(&mut n, &mut a, 62, 1, ALLOC, &gfx_list(61));
    assert_eq!(
        exec(&mut n, &mut sub, &[(62, 1)]),
        None,
        "a mesh PSO with an amplification stage falls back"
    );
    assert_eq!(n.counters().lost.get("pso_kind"), Some(&3));
}

#[test]
fn a_pso12_keeps_its_root_layout_after_the_root_signature_is_released() {
    let (mut n, mut sub) = device();
    let (params, ranges) = root_wire();
    n.root_sig12(SIG2, 0, 24, &params, &ranges, &[]).unwrap();
    let want = n.root_layout(SIG2).unwrap().clone().unwrap();
    let mut d = desc(0);
    d.root_sig = SIG2;
    let e = n.pso12(PPSO, 0, &d, &mut nw()).unwrap();
    assert!(n.destroy(SIG2, 1));
    assert!(n.root_layout(SIG2).is_some(), "until its reap");
    n.retire(&mut sub, 1);
    assert!(n.root_layout(SIG2).is_none() && n.reg().get(SIG2).is_none());
    let Obj12::Pso(p) = &*e else { panic!() };
    assert_eq!(
        p.layout.as_deref(),
        Ok(&*want),
        "the build still has the layout"
    );
    // a Pso12 naming no root signature gets an error layout (its build fails)
    d.root_sig = HOLE;
    let e = n.pso12(FPSO, 0, &d, &mut nw()).unwrap();
    let Obj12::Pso(p) = &*e else { panic!() };
    assert!(p.layout.is_err());
}

#[test]
fn a_skipped_list_leaves_nothing_in_the_group() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(HOLE));
    close(&mut n, &mut a, L2, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1), (L2, 1)]), Some(1));
    let t = sub.trace(1);
    assert_eq!(t.iter().filter(|c| *c == "begin").count(), 1, "{t:?}");
    assert_eq!(n.counters().lost.get("missing_id"), Some(&1));
    assert_eq!(n.counters().native, 1);
    // no job: every live list is skipped
    sub.fail_open = true;
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1), (L2, 1)]), None);
    assert_eq!(n.counters().lost.get("job"), Some(&2));
}

#[test]
fn a_refused_commit_signals_its_serial_on_the_queue() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    sub.fail_commit = Some("refused".into());
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    assert_eq!(sub.ev.last(), Some(&Ev::Signal(1)));
    let c = n.counters();
    assert_eq!((c.native, c.records, c.groups, c.stats.draws), (0, 0, 0, 0));
    assert!(n.keeps.is_empty(), "nothing of it reaches the GPU");
    // the next Execute12 (no classic work: S0 is the refused serial) waits on a signalled serial
    // (MockSub::wait asserts it)
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(2));
    assert!(sub.ev.contains(&Ev::Wait(Wait12::Serial(1))));
    // reported once as failed, never CPU-signalled
    assert_eq!(
        n.retire(&mut sub, 0),
        vec![Retire12::Failed {
            serial: 1,
            msg: "refused".into()
        }]
    );
    assert_eq!(n.retire(&mut sub, 5), vec![]);
    assert_eq!(n.counters().failed, 1);
}

#[test]
fn failed_wait_drops_group_signals_serial_and_lets_later_work_go_on() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    n.resident_changed();
    sub.fail_wait = Some(Wait12::TileGate);
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 1)]), Some(1));
    assert_eq!(
        sub.ev,
        [
            Ev::Classic(0),
            Ev::Open,
            Ev::Wait(Wait12::Serial(0)),
            Ev::Wait(Wait12::TileGate),
            Ev::ResCommit,
            Ev::Drop,
            Ev::Signal(1),
        ]
    );
    assert!(sub.committed.is_empty(), "nothing committed on failed wait");
    assert_eq!(code(&w, L1, 1), Some(verdict::FAILED));
    assert_eq!(n.last_mtl4_serial(), 1);
    assert_eq!(n.take_classic_wait(), Some(1));
    assert!(!n.awaiting_feedback());
    assert!(sub.signalled.contains(&1));
    let acts = n.retire(&mut sub, 1);
    assert!(
        acts.iter().any(|a| matches!(
            a,
            Retire12::Failed { serial: 1, msg } if msg.contains("TileGate")
        )),
        "retire reports which wait failed: {acts:?}"
    );
    assert_eq!(n.safe(1), 1);

    // Next classic batch (serial 2) and next native group (serial 3) go on cleanly.
    sub.ev.clear();
    sub.classic = true;
    close(&mut n, &mut a, L1, 2, ALLOC, &gfx_list(PSO));
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 2)]), Some(3));
    assert!(sub.ev.contains(&Ev::Classic(2)));
    assert!(sub.ev.contains(&Ev::Wait(Wait12::Serial(2))));
    assert!(sub.ev.contains(&Ev::Commit(3)));
    n.feedback().push(Fb12 {
        serial: 3,
        error: None,
        gpu_start: 0.0,
        gpu_end: 0.001,
    });
    let _ = n.retire(&mut sub, 3);
    assert_eq!(n.safe(3), 3);
    assert!(!n.awaiting_feedback());
}

#[test]
fn a_group_is_complete_only_with_its_feedback() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    assert!(n.destroy(BUF2, 1));
    assert!(n.destroy(SIG, 1));
    // a classic batch whose gate wait expired signals serial 2 while group 1 still runs
    n.retire(&mut sub, 2);
    assert!(n.reg().get(BUF2).is_some() && n.reg().get(SIG).is_some());
    assert_eq!(sub.res("b21"), 1);
    assert_eq!(n.keeps.len(), 1);
    assert!(n.root_layout(SIG).is_some());
    n.feedback().push(ok_fb(1));
    assert_eq!(
        n.retire(&mut sub, 2),
        vec![Retire12::Finished {
            serial: 1,
            gpu_s: 0.0
        }]
    );
    assert!(n.reg().get(BUF2).is_none() && n.reg().get(SIG).is_none());
    assert_eq!(sub.res("b21"), 0);
    assert!(n.keeps.is_empty() && n.root_layout(SIG).is_none());
}

#[test]
fn buffer_switch_between_jobs_moves_vertex_and_root_vas() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut cmds = gfx_list(PSO);
    let draw = cmds.pop().unwrap();
    cmds.extend([
        Cmd12::RootView {
            bind: Bind::Graphics,
            param: 1,
            va: VA + 0x40,
        },
        Cmd12::VertexBuffers {
            first: 0,
            views: List::Slice(&[VbView {
                va: VA + 0x100,
                size: 256,
                stride: 16,
            }]),
        },
        draw,
    ]);
    close(&mut n, &mut a, L1, 1, ALLOC, &cmds);
    let addrs = |sub: &MockSub, s: u64| {
        let job = sub.job(s);
        let vb = job
            .enc
            .calls
            .iter()
            .find_map(|c| match c {
                Call::SetVb(_, addr, 16) => Some(*addr),
                _ => None,
            })
            .expect("vertex buffer bound");
        let rec = job
            .enc
            .calls
            .iter()
            .find_map(|c| match c {
                Call::SetAddress(0, addr) => Some(*addr),
                _ => None,
            })
            .expect("root record bound");
        let view = u64::from_le_bytes(job.pages.pages.read(rec + 8, 8).try_into().unwrap());
        (vb, view)
    };
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    assert_eq!(addrs(&sub, 1), (0x1000_0100, 0x1000_0040));
    let new = Buf12 {
        buf: M(BUF + 100),
        addr: 0x9000_0000,
        len: 0x10000,
    };
    assert!(n.switch_buffer(&mut sub, BUF, new, 2));
    assert_eq!(sub.res("b120"), 1);
    sub.ev.clear();
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(2));
    assert_eq!(addrs(&sub, 2), (0x9000_0100, 0x9000_0040));
    assert!(
        sub.ev.contains(&Ev::ResCommit),
        "the new storage is committed first"
    );
    // the old storage leaves the residency set once its epoch completed
    let fb = n.feedback();
    fb.push(ok_fb(1));
    fb.push(ok_fb(2));
    n.retire(&mut sub, 1);
    assert_eq!(sub.res("b20"), 1);
    n.retire(&mut sub, 2);
    assert_eq!((sub.res("b20"), sub.res("b120")), (0, 1));
    // a shorter buffer is refused and never made resident
    let short = Buf12 {
        buf: M(BUF + 200),
        addr: 0xa000_0000,
        len: 16,
    };
    assert!(!n.switch_buffer(&mut sub, BUF, short, 3));
    assert_eq!(sub.res("b220"), 0);
}

#[test]
fn destroy_is_reaped_at_its_epoch_once() {
    let (mut n, mut sub) = device();
    assert!(n.destroy(BUF2, 5));
    assert!(
        n.destroy(BUF2, 6),
        "a second Destroy before the reap changes nothing"
    );
    assert!(!n.destroy(HOLE, 5));
    assert!(n.reg().get(BUF2).is_some());
    assert!(n.reg().resolve_va(VA2).is_some());
    n.retire(&mut sub, 4);
    assert!(n.reg().get(BUF2).is_some());
    assert_eq!(sub.res("b21"), 1);
    n.retire(&mut sub, 5);
    assert!(n.reg().get(BUF2).is_none());
    assert!(n.reg().resolve_va(VA2).is_none());
    assert_eq!(sub.res("b21"), 0);
    n.retire(&mut sub, 6);
    assert_eq!(
        sub.res("b21"),
        0,
        "removed once (MockSub asserts it never goes below 0)"
    );
    // a texture and a heap leave the set too
    assert!(n.destroy(RT, 7) && n.destroy(HEAP, 7));
    n.retire(&mut sub, 7);
    assert_eq!((sub.res("t10"), sub.res("h30")), (0, 0));
}

#[test]
fn every_buffer_texture_and_heap_insert_is_resident() {
    let (_n, sub) = device();
    let names: Vec<&str> = sub
        .resident
        .iter()
        .filter(|(_, c)| **c == 1)
        .map(|(k, _)| k.as_str())
        .collect();
    assert_eq!(names, ["b0", "b20", "b21", "h30", "t10"]);
    assert!(sub.resident.values().all(|c| *c == 1));
}

#[test]
fn feedback_errors_cpu_signal_only_after_the_previous_serial() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    sub.classic = true;
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(2));
    sub.classic = true;
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(4));
    sub.classic = true;
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(6));
    let fb = n.feedback();
    fb.push(Fb12 {
        serial: 6,
        error: Some("hang".into()),
        gpu_start: 0.0,
        gpu_end: 0.0,
    });
    fb.push(Fb12 {
        serial: 4,
        error: Some("page fault".into()),
        gpu_start: 0.0,
        gpu_end: 0.0,
    });
    fb.push(Fb12 {
        serial: 2,
        error: None,
        gpu_start: 1.0,
        gpu_end: 1.25,
    });
    assert_eq!(
        n.retire(&mut sub, 1),
        vec![
            Retire12::Finished {
                serial: 2,
                gpu_s: 0.25
            },
            Retire12::Failed {
                serial: 4,
                msg: "page fault".into()
            },
            Retire12::Failed {
                serial: 6,
                msg: "hang".into()
            },
        ]
    );
    assert_eq!(n.counters().failed, 2);
    assert_eq!(n.retire(&mut sub, 2), vec![]);
    assert_eq!(n.retire(&mut sub, 3), vec![Retire12::CpuSignal(4)]);
    assert_eq!(n.retire(&mut sub, 4), vec![]);
    assert_eq!(n.retire(&mut sub, 5), vec![Retire12::CpuSignal(6)]);
    assert_eq!(n.retire(&mut sub, 6), vec![]);
    assert!(n.keeps.is_empty());
}

#[test]
fn consecutive_failed_serials_signal_in_order() {
    let (mut n, mut sub) = device();
    let fb = n.feedback();
    for s in [3, 2] {
        fb.push(Fb12 {
            serial: s,
            error: Some("x".into()),
            gpu_start: 0.0,
            gpu_end: 0.0,
        });
    }
    let r = n.retire(&mut sub, 1);
    assert_eq!(&r[2..], [Retire12::CpuSignal(2), Retire12::CpuSignal(3)]);
}

#[test]
fn root_sig12_rebuilds_the_producer_pack() {
    let sig = RootSignature {
        version: 2,
        flags: 1,
        params: vec![
            RootParam {
                param: Param::Constants {
                    reg: 0,
                    space: 0,
                    num: 3,
                },
                visibility: vis::ALL,
            },
            RootParam {
                param: Param::View {
                    kind: ViewKind::Srv,
                    reg: 2,
                    space: 1,
                    flags: 0,
                },
                visibility: vis::PIXEL,
            },
            RootParam {
                param: Param::Table(vec![
                    Range {
                        kind: RangeKind::Cbv,
                        count: 2,
                        base: 0,
                        space: 0,
                        flags: 0,
                        offset: 0,
                    },
                    Range {
                        kind: RangeKind::Srv,
                        count: u32::MAX,
                        base: 4,
                        space: 0,
                        flags: 2,
                        offset: OFFSET_APPEND,
                    },
                ]),
                visibility: vis::VERTEX,
            },
        ],
        samplers: vec![DSampler {
            filter: 0x15,
            address: [1, 3, 2],
            mip_lod_bias: 0.5f32.to_bits(),
            max_anisotropy: 4,
            comparison: 2,
            border: 1,
            min_lod: 0f32.to_bits(),
            max_lod: 1000f32.to_bits(),
            reg: 0,
            space: 0,
            visibility: vis::PIXEL,
            flags: 0,
        }],
    };
    let pack = RootPack::new(&sig).unwrap();
    // the producer's records (vmmate-d3d d12lists::root_sig_records)
    let params: Vec<RootParam12> = pack
        .params
        .iter()
        .map(|q| {
            use vmmate_d3d12::rootpack::PackedKind as K;
            let (kind, reg, space, first, num) = match q.kind {
                K::Constants { reg, space, num } => (0, reg, space, 0, num),
                K::View { kind, reg, space } => (
                    match kind {
                        ViewKind::Cbv => 1,
                        ViewKind::Srv => 2,
                        ViewKind::Uav => 3,
                    },
                    reg,
                    space,
                    0,
                    0,
                ),
                K::Table { first, count } => (4, 0, 0, first, count),
            };
            RootParam12 {
                kind,
                visibility: q.visibility,
                offset: q.offset,
                reg,
                space,
                first,
                num,
            }
        })
        .collect();
    let ranges: Vec<RootRange12> = pack
        .ranges
        .iter()
        .map(|g| RootRange12 {
            class: g.kind.raw(),
            base: g.base,
            count: g.count,
            space: g.space,
            table_offset: g.table_offset,
            flags: g.flags,
        })
        .collect();
    let samplers: Vec<StaticSampler12> = pack
        .samplers
        .iter()
        .map(|s| StaticSampler12 {
            filter: s.filter,
            address_u: s.address[0],
            address_v: s.address[1],
            address_w: s.address[2],
            mip_lod_bias: f32::from_bits(s.mip_lod_bias),
            max_anisotropy: s.max_anisotropy,
            comparison: s.comparison,
            border_color: s.border,
            min_lod: f32::from_bits(s.min_lod),
            max_lod: f32::from_bits(s.max_lod),
            reg: s.reg,
            space: s.space,
            visibility: s.visibility,
        })
        .collect();
    assert_eq!(
        root_pack(pack.flags, pack.size, &params, &ranges, &samplers),
        Ok(pack.clone())
    );
    let (mut n, _sub) = device();
    n.root_sig12(9, pack.flags, pack.size, &params, &ranges, &samplers)
        .unwrap();
    let want = vmmate_dxil::rootsig::from_pack(&pack).unwrap();
    assert_eq!(n.root_layout(9).unwrap().as_deref(), Ok(&want));
    let e = n.reg().get(9).unwrap();
    let Obj12::RootSig(rs) = &*e else {
        panic!("root sig entry")
    };
    assert_eq!(
        *rs,
        RootSig12 {
            len: pack.size,
            params: vec![
                RootSlot::Consts { offset: 0, num: 3 },
                RootSlot::View { offset: 16 },
                RootSlot::Table { offset: 24 },
            ],
        }
    );
    // a parameter past the record is refused
    let mut bad = params.clone();
    bad[1].offset = pack.size;
    assert!(
        n.root_sig12(9, 0, pack.size, &bad, &ranges, &samplers)
            .is_err()
    );
}

#[test]
fn root_records_are_8_aligned_and_their_slots_fit() {
    let c = |offset, num| RootParam12 {
        kind: 0,
        visibility: 0,
        offset,
        reg: 0,
        space: 0,
        first: 0,
        num,
    };
    // 3 constants take 12 bytes, rounded to a 16-byte slot pair
    assert!(root_pack(0, 16, &[c(0, 3)], &[], &[]).is_ok());
    assert!(
        root_pack(0, 12, &[c(0, 3)], &[], &[]).is_err(),
        "size not 8-aligned"
    );
    assert!(root_pack(0, 16, &[c(8, 1)], &[], &[]).is_ok());
    assert!(root_pack(0, 16, &[c(8, 3)], &[], &[]).is_err());
}

#[test]
fn va12_len_zero_removes_and_bad_records_are_refused() {
    let (mut n, _sub) = device();
    assert!(n.reg().resolve_va(VA + 8).is_some());
    n.va12(0, 0, BUF, 0).unwrap();
    assert!(n.reg().resolve_va(VA + 8).is_none());
    assert!(n.va12(VA, 0x20000, BUF, 0).is_err(), "past the buffer");
    assert!(n.va12(VA, 16, HOLE, 0).is_err());
    assert!(n.va12(VA, 16, RT, 0).is_err(), "not a buffer");
    // ListClosed ranges follow the decoder's rule
    for (addr, len) in [(0x1000, 0), (0x1002, 8), (0x1000, 6), (0x1000, 0x10004)] {
        // SAFETY: refused before any range is read.
        let r = unsafe {
            n.list_closed(
                L1,
                1,
                ALLOC,
                1,
                0,
                0,
                0,
                [ArenaRange { addr, len }],
                &mut nw(),
            )
        };
        assert!(r.is_err());
    }
    let g = ArenaRange {
        addr: 0x1000,
        len: 8,
    };
    // SAFETY: refused before the range is read (unknown flags, a misaligned word).
    assert!(unsafe { n.list_closed(L1, 1, ALLOC, 1, 2, 0, 0, [g], &mut nw()) }.is_err());
    // SAFETY: as above.
    assert!(unsafe { n.list_closed(L1, 1, ALLOC, 1, 0, 4, 0, [g], &mut nw()) }.is_err());
    assert!(n.pso12(PPSO, 0, &desc(3), &mut nw()).is_err());
}

/// Unmapped VA lookups accumulate into `Counters12::stats.unmapped_va` and appear in
/// `Counters12::line()` as `d12n_unmapped_va`.
#[test]
fn unmapped_va_is_counted_and_printed() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut cmds = gfx_list(PSO);
    let draw = cmds.pop().unwrap();
    cmds.extend([
        Cmd12::VertexBuffers {
            first: 0,
            views: List::Slice(&[VbView {
                va: 0x9_0000_0000,
                size: 256,
                stride: 16,
            }]),
        },
        draw,
    ]);
    close(&mut n, &mut a, L1, 1, ALLOC, &cmds);
    assert!(exec(&mut n, &mut sub, &[(L1, 1)]).is_some());
    let c = n.counters();
    assert_eq!(c.stats.unmapped_va, 1);
    assert!(c.line().contains("d12n_unmapped_va=1"), "{}", c.line());
}

#[test]
fn a_failed_group_is_cpu_signalled_only_after_every_earlier_group_has_feedback() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(2));
    n.feedback().push(Fb12 {
        serial: 2,
        error: Some("fault".into()),
        gpu_start: 0.0,
        gpu_end: 0.0,
    });
    // the event reads 1 (overtaken) while group 1 has no feedback: signalling 2 now would make
    // group 1 look complete
    assert_eq!(
        n.retire(&mut sub, 1),
        vec![Retire12::Failed {
            serial: 2,
            msg: "fault".into()
        }]
    );
    assert_eq!(sub.retired, [0]);
    n.feedback().push(ok_fb(1));
    assert_eq!(
        n.retire(&mut sub, 1),
        vec![
            Retire12::Finished {
                serial: 1,
                gpu_s: 0.0
            },
            Retire12::CpuSignal(2),
        ]
    );
    assert_eq!(sub.retired, [0, 1]);
}

#[test]
fn forget_feedback_lets_completion_follow_the_event() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    n.retire(&mut sub, 1);
    assert_eq!((n.keeps.len(), sub.retired.as_slice()), (1, &[0][..]));
    n.forget_feedback();
    n.retire(&mut sub, 1);
    assert!(n.keeps.is_empty());
    assert_eq!(sub.retired, [0, 1]);
}

/// After a latched hang the side forgets its feedback, so `safe` no longer holds a classic
/// serial past a running group below it: only the gate proves the group finished.
#[test]
fn a_group_after_forgotten_feedback_is_done_only_at_its_gate() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    let g = n.last_mtl4_serial();
    let completed = g + 3;
    assert!(
        n.safe(completed) < g,
        "feedback pending: safe holds below the group"
    );
    n.forget_feedback();
    assert!(
        n.safe(completed) >= g,
        "feedback forgotten: safe passes the group"
    );
    assert!(
        !crate::d12n::glue::last_group_done(g, g - 1),
        "gate below the group"
    );
    assert!(
        crate::d12n::glue::last_group_done(g, g),
        "gate at the group"
    );
}

#[test]
fn a_failed_last_group_signals_its_gate_past_completed() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    let g = n.last_mtl4_serial();
    let completed = g + 2;
    n.feedback().push(Fb12 {
        serial: g,
        error: Some("page fault".into()),
        gpu_start: 0.0,
        gpu_end: 0.0,
    });
    let r = n.retire(&mut sub, completed);
    assert!(r.contains(&Retire12::CpuSignal(g)), "{r:?}");
    assert!(
        crate::d12n::glue::last_group_done(g, g),
        "a second sync sees the group done at entry"
    );
    assert!(
        !n.retire(&mut sub, completed)
            .contains(&Retire12::CpuSignal(g)),
        "signalled once"
    );
}

#[test]
fn a_failed_last_group_then_two_syncs() {
    // Group g fails on the GPU (injected commit feedback) and a classic batch committed after it
    // moves completed past g, then two syncs. Each sync runs n12_wait_last_group's host steps on
    // a fake gate: last_group_done at entry, then Native12::retire with the executor's completed,
    // polled in 50 ms slices up to the budget. note_gate runs first in each pass as in
    // n12_retire_for, so retire still produces Failed and CpuSignal after native lists went off.
    use crate::d12n::glue::last_group_done;
    use std::time::Instant;
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    let g = n.last_mtl4_serial();
    let serial = g + 1;
    let mut completed = serial;
    let mut gate = g - 1;
    n.feedback().push(Fb12 {
        serial: g,
        error: Some("page fault".into()),
        gpu_start: 0.0,
        gpu_end: 0.0,
    });
    let mut noted = Vec::new();
    let mut sync = |n: &mut Native12<MockB>,
                    sub: &mut MockSub,
                    gate: &mut u64,
                    completed: &mut u64|
     -> (Result<(), String>, Duration) {
        let t = Instant::now();
        let end = t + Duration::from_millis(500);
        loop {
            if last_group_done(g, *gate) {
                return (Ok(()), t.elapsed());
            }
            noted.push(n.note_gate(*completed, *gate));
            let mut err = None;
            for r in n.retire(sub, *completed) {
                match r {
                    Retire12::Failed { serial: s, msg } if s == g => err = Some(msg),
                    Retire12::CpuSignal(s) => {
                        if s >= n.last_mtl4_serial() {
                            *gate = (*gate).max(s);
                        }
                        *completed = (*completed).max(s);
                    }
                    _ => {}
                }
            }
            if let Some(msg) = err {
                return (Err(msg), t.elapsed());
            }
            if last_group_done(g, *gate) {
                return (Ok(()), t.elapsed());
            }
            if Instant::now() >= end {
                return (Err("timed out".into()), t.elapsed());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let (first, t1) = sync(&mut n, &mut sub, &mut gate, &mut completed);
    assert_eq!(
        first,
        Err("page fault".to_string()),
        "the first sync reports the failure"
    );
    assert!(
        gate >= g,
        "the gate reached the failed group: gate {gate}, group {g}"
    );
    let (second, t2) = sync(&mut n, &mut sub, &mut gate, &mut completed);
    assert_eq!(second, Ok(()), "the second sync succeeds");
    assert!(
        t2 < Duration::from_millis(50),
        "the second sync does not wait: {t2:?}"
    );
    assert_eq!(noted, [true], "note_gate fires once");
    let expired = n.counters().gate_expired;
    assert_eq!(expired, 1, "gate_expired counted once");
    println!(
        "FACT d12n-s6d host failed last group: group {g}, classic serial {serial} after it; gate_expired {expired}; first sync {first:?} in {t1:?}; gate {gate}; second sync {second:?} in {t2:?}"
    );
}

#[test]
fn safe_stays_below_a_group_without_feedback() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    assert_eq!((n.safe(9), n.awaiting_feedback()), (9, false));
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    assert!(n.awaiting_feedback());
    assert_eq!(
        (n.safe(0), n.safe(1), n.safe(5)),
        (0, 0, 0),
        "classic releases past the group wait for its feedback"
    );
    n.feedback().push(ok_fb(1));
    n.retire(&mut sub, 1);
    assert_eq!((n.safe(5), n.awaiting_feedback()), (5, false));
}

#[test]
fn a_root_layout_is_dropped_unless_its_id_is_a_root_signature_again() {
    let (mut n, mut sub) = device();
    let (params, ranges) = root_wire();
    n.root_sig12(SIG2, 0, 24, &params, &ranges, &[]).unwrap();
    assert!(n.destroy(SIG2, 1));
    n.insert(
        &mut sub,
        SIG2,
        Obj12::Buffer(Buf12 {
            buf: M(SIG2),
            addr: 0x4000_0000,
            len: 64,
        }),
    );
    n.retire(&mut sub, 1);
    assert!(n.root_layout(SIG2).is_none(), "the id is a buffer now");
    n.root_sig12(SIG2, 0, 24, &params, &ranges, &[]).unwrap();
    assert!(n.destroy(SIG2, 2));
    n.root_sig12(SIG2, 0, 24, &params, &ranges, &[]).unwrap();
    n.retire(&mut sub, 2);
    assert!(n.root_layout(SIG2).is_some(), "re-created before the reap");
}

#[test]
fn a_fallback_list_is_skipped_before_any_pso_wait_or_queue_call() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    n.pso12(PPSO, 0, &desc(0), &mut nw()).unwrap();
    let mut cmds = vec![Cmd12::BeginPass {
        flags: pass_flags::SUSPENDING,
    }];
    cmds.extend(gfx_list(PPSO));
    close(&mut n, &mut a, L1, 1, ALLOC, &cmds);
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), None);
    assert!(sub.ev.is_empty());
    // a suspending pass left open: its chain is broken before any pipeline wait
    assert_eq!(n.counters().lost.get("suspend_work"), Some(&1));
    assert_eq!(
        n.counters().pso_wait,
        0,
        "the unbuilt PSO was never waited for"
    );
}

// ---- replay fallback (c-fallback.md): verdict words, checks, lost lists ----

use vmmate_gpucmd::cmd::{list_flags, verdict};

fn code(w: &Words, list: u32, generation: u32) -> Option<u8> {
    verdict::list_code(w.get(lw(list)), list, generation)
}

#[test]
fn a_check_names_why_the_pso_build_failed() {
    // D3D12DynamicIndexing's lists were all refused as pso_failed with the
    // reason dropped; the cause now names the build error's gap (expected) or other (silent)
    let (mut n, _sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    n.pso12(FPSO, 0, &desc(0), &mut nw()).unwrap();
    fill(
        &pending_slot(&n, FPSO),
        Err(
            "pso12: translate: Unsupported(\"SM 5.1 resource arrays (Srv registers 1..=4294967295 space 0)\")",
        ),
    );
    let check = list_flags::CHECK;
    close_w(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(FPSO), check, &mut w);
    close_w(&mut n, &mut a, L2, 1, ALLOC, &gfx_list(FPSO), check, &mut w);
    assert_eq!(code(&w, L1, 1), Some(verdict::CHECK_FAIL));
    assert_eq!(
        n.counters().check_fail.get("pso_failed:sm51_array"),
        Some(&2)
    );
    assert!(
        n.counters()
            .line()
            .contains("d12n_check_fail{pso_failed:sm51_array}=2")
    );
    for (e, want) in [
        (
            "Pso12 stage 1: translate: Unsupported(\"SM 5.1 dynamic indexing of Srv id 1\")",
            "pso_failed:sm51_array",
        ),
        (
            "pso12: dxil translate: unsupported: ps: Srv register 1 space 0 spans non-contiguous root table ranges",
            "pso_failed:split_range",
        ),
        (
            "pso12: dxil translate: unsupported: ps: Srv register 1 space 0 is not in the root signature",
            "pso_failed:not_in_root",
        ),
        ("tessellation/geometry in root mode", "pso_failed:tess_gs"),
        (
            "Pso12 stage 0: translation wait ran out",
            "pso_failed:shader_wait",
        ),
        (
            "Pso12 shader 9: unknown or another kind",
            "pso_failed:inputs",
        ),
        ("pso12: dxil translate: x", "pso_failed:dxil"),
        ("pso12: translate: x", "pso_failed:dxbc"),
        ("pso12: render target format 7", "pso_failed:pipeline"),
        ("untranslatable", "pso_failed:other"),
    ] {
        assert_eq!(crate::d12n::pso::fail_reason(e), want, "{e}");
    }
}

#[test]
fn a_check_close_stores_its_verdict_and_never_reaches_the_queue() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    let check = list_flags::CHECK;
    close_w(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO), check, &mut w);
    assert_eq!(code(&w, L1, 1), Some(verdict::CHECK_OK));
    close_w(&mut n, &mut a, L2, 4, ALLOC, &gfx_list(HOLE), check, &mut w);
    assert_eq!(code(&w, L2, 4), Some(verdict::CHECK_FAIL), "missing id");
    let mut cmds = vec![Cmd12::BeginPass {
        flags: pass_flags::SUSPENDING,
    }];
    cmds.extend(gfx_list(PSO));
    close_w(&mut n, &mut a, L1, 2, ALLOC, &cmds, check, &mut w);
    assert_eq!(
        code(&w, L1, 2),
        Some(verdict::CHECK_FAIL),
        "a fallback cause"
    );
    n.pso12(PPSO, 0, &desc(0), &mut w).unwrap();
    close_w(&mut n, &mut a, L1, 3, ALLOC, &gfx_list(PPSO), check, &mut w);
    assert_eq!(
        code(&w, L1, 3),
        Some(verdict::CHECK_PENDING),
        "an unbuilt PSO: no wait, check again"
    );
    fill(&pending_slot(&n, PPSO), Ok(gfx_pso(PPSO)));
    close_w(&mut n, &mut a, L1, 4, ALLOC, &gfx_list(PPSO), check, &mut w);
    assert_eq!(code(&w, L1, 4), Some(verdict::CHECK_OK));
    let c = n.counters();
    assert_eq!(c.checks, 5);
    assert_eq!(c.check_fail.get("missing_id"), Some(&1));
    assert_eq!(c.check_fail.get("suspend_work"), Some(&1));
    assert!(
        sub.ev.is_empty(),
        "a check makes no queue call: {:?}",
        sub.ev
    );
    // a failed check is not kept: an Execute12 naming it is stale and commits nothing
    assert_eq!(exec(&mut n, &mut sub, &[(L2, 4)]), None);
    assert_eq!((n.counters().stale, n.counters().pso_wait), (1, 0));
    assert!(n.counters().lost.is_empty());
    // a passed one is: the producer runs it natively once it saw CHECK_OK
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 4)]), Some(1));
    assert_eq!(n.counters().native, 1);
}

#[test]
fn a_list_that_cannot_be_committed_is_marked_failed_and_the_others_keep_their_order() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    let l3 = L2 + 1;
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    close(&mut n, &mut a, L2, 1, ALLOC, &gfx_list(HOLE));
    n.insert(
        &mut sub,
        CPSO,
        Obj12::Compute(ComputePso12 {
            pso: M(CPSO),
            threads: [8, 1, 1],
            root_sig: SIG,
            samplers: Default::default(),
        }),
    );
    close(&mut n, &mut a, l3, 1, ALLOC, &compute_list(CPSO));
    assert_eq!(
        exec_w(&mut n, &mut sub, &mut w, &[(L1, 1), (L2, 1), (l3, 1)]),
        Some(1)
    );
    assert_eq!(code(&w, L2, 1), Some(verdict::FAILED));
    assert_eq!((code(&w, L1, 1), code(&w, l3, 1)), (None, None));
    let t = sub.trace(1);
    let begins: Vec<usize> = t
        .iter()
        .enumerate()
        .filter(|(_, c)| *c == "begin")
        .map(|(i, _)| i)
        .collect();
    assert_eq!(begins.len(), 2, "L1 and L3 in one group: {t:?}");
    let draw = t
        .iter()
        .position(|c| c.starts_with("draw"))
        .expect("L1's draw");
    let dispatch = t
        .iter()
        .position(|c| c.starts_with("dispatch"))
        .expect("L3's dispatch");
    assert!(
        draw < begins[1] && begins[1] < dispatch,
        "submission order: {t:?}"
    );
    let c = n.counters();
    assert_eq!((c.native, c.lost.get("missing_id")), (2, Some(&1)));
}

#[test]
fn a_metal_refusal_inside_one_list_drops_only_that_list() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    let l3 = L2 + 1;
    for l in [L1, L2, l3] {
        close(&mut n, &mut a, l, 1, ALLOC, &gfx_list(PSO));
    }
    sub.metal_error_on = Some(1);
    assert_eq!(
        exec_w(&mut n, &mut sub, &mut w, &[(L1, 1), (L2, 1), (l3, 1)]),
        Some(1)
    );
    assert_eq!(code(&w, L2, 1), Some(verdict::FAILED));
    let t = sub.trace(1);
    assert_eq!(t.iter().filter(|c| *c == "begin").count(), 2, "{t:?}");
    let c = n.counters();
    assert_eq!((c.native, c.groups, c.lost.get("metal")), (2, 1, Some(&1)));
}

#[test]
fn buffers_that_cannot_be_dropped_lose_the_whole_job_and_commit_nothing() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    let l3 = L2 + 1;
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    close(&mut n, &mut a, L2, 1, ALLOC, &gfx_list(HOLE));
    close(&mut n, &mut a, l3, 1, ALLOC, &gfx_list(PSO));
    sub.fail_discard = true;
    assert_eq!(
        exec_w(&mut n, &mut sub, &mut w, &[(L1, 1), (L2, 1), (l3, 1)]),
        None
    );
    for l in [L1, L2, l3] {
        assert_eq!(code(&w, l, 1), Some(verdict::FAILED), "list {l}");
    }
    assert_eq!(sub.ev.last(), Some(&Ev::Drop), "{:?}", sub.ev);
    assert!(sub.committed.is_empty());
    let c = n.counters();
    assert_eq!(
        (c.native, c.lost.get("job"), c.lost.get("missing_id")),
        (0, Some(&2), Some(&1))
    );
}

#[test]
fn a_refused_group_commit_marks_each_of_its_lists_failed() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    close(&mut n, &mut a, L2, 1, ALLOC, &gfx_list(PSO));
    sub.fail_commit = Some("refused".into());
    assert_eq!(
        exec_w(&mut n, &mut sub, &mut w, &[(L1, 1), (L2, 1)]),
        Some(1)
    );
    assert_eq!(code(&w, L1, 1), Some(verdict::FAILED));
    assert_eq!(code(&w, L2, 1), Some(verdict::FAILED));
    assert_eq!(n.counters().lost.get("commit"), Some(&2));
}

#[test]
fn pso_words_say_ready_or_refused_once_known() {
    let (mut n, _sub) = device();
    let mut w = Words::default();
    let (pw, fw, mw) = (0x20_0000, 0x20_0008, 0x20_0010);
    n.pso12(PPSO, pw, &desc(0), &mut w).unwrap();
    n.pso12(FPSO, fw, &desc(0), &mut w).unwrap();
    n.mesh = false;
    n.pso12(MPSO, mw, &desc(2), &mut w).unwrap();
    assert_eq!(
        verdict::pso_state(w.get(mw), MPSO),
        verdict::PSO_REFUSED,
        "a kind this side does not draw: at once"
    );
    n.publish(&mut w);
    assert_eq!((w.get(pw), w.get(fw)), (0, 0), "builds pending");
    fill(&pending_slot(&n, PPSO), Ok(gfx_pso(PPSO)));
    fill(&pending_slot(&n, FPSO), Err("untranslatable"));
    n.publish(&mut w);
    assert_eq!(verdict::pso_state(w.get(pw), PPSO), verdict::PSO_READY);
    assert_eq!(verdict::pso_state(w.get(fw), FPSO), verdict::PSO_REFUSED);
    assert_eq!(
        verdict::pso_state(w.get(pw), FPSO),
        0,
        "tagged with its own id"
    );
    // published once
    w.0.clear();
    n.publish(&mut w);
    assert!(w.0.is_empty());
}

#[test]
fn a_classic_gate_that_could_not_be_encoded_turns_native_lists_off() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    n.classic_wait_failed();
    assert_eq!(n.off(), Some("gate_timeout"));
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 1)]), None);
    assert!(sub.ev.is_empty(), "{:?}", sub.ev);
    assert_eq!(code(&w, L1, 1), Some(verdict::FAILED));
    close_w(
        &mut n,
        &mut a,
        L2,
        1,
        ALLOC,
        &gfx_list(PSO),
        list_flags::CHECK,
        &mut w,
    );
    assert_eq!(code(&w, L2, 1), Some(verdict::CHECK_FAIL));
    close_w(&mut n, &mut a, L1, 2, ALLOC, &gfx_list(PSO), 0, &mut w);
    assert_eq!(
        code(&w, L1, 2),
        Some(verdict::FAILED),
        "at its close already"
    );
    assert_eq!(n.counters().gate_timeouts, 1);
    assert!(!n.awaiting_feedback(), "no hang latch: nothing forgotten");
}

#[test]
fn verdict_words_are_tagged_with_their_owner() {
    let v = verdict::list(7, 0x0123_4567, verdict::FAILED);
    assert_eq!(verdict::list_code(v, 7, 0x0123_4567), Some(verdict::FAILED));
    assert_eq!(
        verdict::list_code(v, 7, 0x0023_4567),
        Some(verdict::FAILED),
        "24 bits"
    );
    assert_eq!(verdict::list_code(v, 8, 0x0123_4567), None, "another list");
    assert_eq!(
        verdict::list_code(v, 7, 0x0123_4568),
        None,
        "another generation"
    );
    assert_eq!(
        verdict::list_latest(v, 7),
        Some((0x23_4567, verdict::FAILED))
    );
    assert_eq!(verdict::list_latest(0, 7), None);
    assert_eq!(verdict::pso_state(verdict::pso(9, 1), 9), 1);
    assert_eq!(verdict::pso_state(verdict::pso(9, 1), 10), 0);
}

#[test]
fn a_gate_wait_that_expired_on_the_gpu_is_seen_exactly_and_turns_native_lists_off() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    assert!(
        !n.note_gate(1, 0),
        "the event at the group's own serial passes nothing"
    );
    assert!(
        !n.note_gate(2, 1),
        "the group signalled the gate first: the classic serial waited"
    );
    assert_eq!(n.off(), None);
    assert!(n.note_gate(2, 0), "past the group with the gate below it");
    assert_eq!(n.off(), Some("gate_expired"));
    assert!(!n.note_gate(3, 0), "it went off once");
    assert_eq!(n.counters().gate_expired, 1);
    assert_eq!(
        n.safe(2),
        0,
        "completion still waits for the group's feedback"
    );
    n.feedback().push(ok_fb(1));
    n.retire(&mut sub, 2);
    assert_eq!(n.safe(2), 2);
    assert!(!n.note_gate(5, 0), "no group without feedback");
}

#[test]
fn off_is_stored_in_the_device_word_once() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    close_w(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO), 0, &mut w);
    assert_eq!(w.get(DEV_WORD), 0);
    n.classic_wait_failed();
    n.publish(&mut w);
    assert_eq!(w.get(DEV_WORD), verdict::DEVICE_OFF);
    w.0.clear();
    n.publish(&mut w);
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 1)]), None);
    assert_eq!(w.get(DEV_WORD), 0, "stored once");
    assert_eq!(code(&w, L1, 1), Some(verdict::FAILED), "in flight: lost");
}

#[test]
fn refused_and_stale_closes_store_failed() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    let bad = ArenaRange {
        addr: 0x1002,
        len: 8,
    };
    // SAFETY: refused before the range is read.
    let r = unsafe { n.list_closed(L1, 2, ALLOC, 1, 0, lw(L1), 0, [bad], &mut w) };
    assert!(r.is_err());
    assert_eq!(code(&w, L1, 2), Some(verdict::FAILED));
    let check = list_flags::CHECK;
    // SAFETY: as above.
    let r = unsafe { n.list_closed(L1, 3, ALLOC, 1, check, lw(L1), 0, [bad], &mut w) };
    assert!(r.is_err());
    assert_eq!(code(&w, L1, 3), Some(verdict::CHECK_FAIL));
    close_w(&mut n, &mut a, L2, 1, ALLOC, &gfx_list(PSO), 0, &mut w);
    n.alloc_reset(ALLOC, 2, 0, &mut w).unwrap();
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L2, 1)]), None);
    assert_eq!(
        code(&w, L2, 1),
        Some(verdict::FAILED),
        "dropped by its reset"
    );
    assert_eq!(n.counters().stale, 1);
}

/// A pipeline destroyed before its build finished gets the terminal state (refused)
/// at the next publish, so the producer can reuse its word; nothing is stored after it.
#[test]
fn a_destroyed_pending_pipeline_gets_the_terminal_state_and_nothing_after() {
    let (mut n, _sub) = device();
    let mut w = Words::default();
    n.pso12(PPSO, 0x30_0000, &desc(0), &mut w).unwrap();
    assert!(n.destroy(PPSO, 1));
    fill(&pending_slot(&n, PPSO), Ok(gfx_pso(PPSO)));
    n.publish(&mut w);
    let refused = verdict::pso(PPSO, verdict::PSO_REFUSED);
    assert_eq!(w.get(0x30_0000), refused, "the terminal state");
    // the producer reuses the word now: no later publish may store to it
    w.set(0x30_0000, 0);
    n.publish(&mut w);
    assert_eq!(w.get(0x30_0000), 0, "the word may be another's by now");
    // a pipeline whose state was stored before its Destroy gets nothing more
    n.pso12(PSO + 40, 0x30_0008, &desc(0), &mut w).unwrap();
    fill(&pending_slot(&n, PSO + 40), Ok(gfx_pso(PSO + 40)));
    n.publish(&mut w);
    let ready = verdict::pso(PSO + 40, verdict::PSO_READY);
    assert_eq!(w.get(0x30_0008), ready);
    assert!(n.destroy(PSO + 40, 2));
    w.set(0x30_0008, 0);
    n.publish(&mut w);
    assert_eq!(w.get(0x30_0008), 0);
}

#[test]
fn a_placement_heap_residency_change_is_committed_on_the_next_group() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(&mut n, &mut a, L1, 1, ALLOC, &gfx_list(PSO));
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(1));
    assert!(sub.ev.contains(&Ev::ResCommit), "the first group commits");
    sub.ev.clear();
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(2));
    assert!(!sub.ev.contains(&Ev::ResCommit), "nothing changed");
    n.resident_changed();
    sub.ev.clear();
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), Some(3));
    assert!(sub.ev.contains(&Ev::ResCommit), "{:?}", sub.ev);
}

/// A check with zero instances fails on a layered RTV as the live draw
/// does, so the shape is never trusted and an execute with one instance is not lost.
#[test]
fn a_zero_count_check_fails_where_the_live_execute_would() {
    let (mut n, mut sub) = device();
    const LAYERED: u32 = 90;
    n.insert(
        &mut sub,
        LAYERED,
        Obj12::View(View12 {
            resource: RT,
            target: ViewTarget::Texture {
                tex: M(RT),
                level: 0,
                slice: 0,
                slices: 2,
                width: 64,
                height: 32,
                samples: 1,
                is_depth: false,
                has_stencil: false,
            },
        }),
    );
    let list = |instances: u32| {
        let mut v = setup(Bind::Graphics, PSO);
        v.extend([
            Cmd12::Topology(4),
            Cmd12::Targets {
                rtvs: List::Slice(&[LAYERED]),
                dsv: 0,
                flags: 0,
            },
            Cmd12::Draw {
                vertices: 3,
                instances,
                first_vertex: 0,
                first_instance: 0,
            },
        ]);
        v
    };
    let mut a = Arena::default();
    let mut w = Words::default();
    close_w(
        &mut n,
        &mut a,
        L1,
        1,
        ALLOC,
        &list(0),
        list_flags::CHECK,
        &mut w,
    );
    assert_eq!(code(&w, L1, 1), Some(verdict::CHECK_FAIL));
    assert_eq!(n.counters().check_fail.get("layered_view"), Some(&1));
    close_w(&mut n, &mut a, L1, 2, ALLOC, &list(1), 0, &mut w);
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 2)]), None);
    assert_eq!(
        n.counters().lost.get("layered_view"),
        Some(&1),
        "an unchecked close is lost as before; the producer never sends one after CHECK_FAIL"
    );
}

/// A check at the full target passes, the same list clearing a
/// partial rect fails with clear_rects, and the two have different shapes, so a verdict the
/// producer remembers for the full-rect list is never reused for the partial one.
#[test]
fn a_full_rect_check_never_vouches_for_a_partial_rect_execute() {
    static FULL: [cmd12::Rect; 1] = [cmd12::Rect {
        left: 0,
        top: 0,
        right: 64,
        bottom: 32,
    }];
    static PART: [cmd12::Rect; 1] = [cmd12::Rect {
        left: 0,
        top: 0,
        right: 48,
        bottom: 24,
    }];
    let list = |rects: &'static [cmd12::Rect]| {
        let mut v = vec![Cmd12::ClearRtv {
            view: RTV,
            color: [0.0; 4],
            rects: List::Slice(rects),
        }];
        v.extend(gfx_list(PSO));
        v
    };
    let shape = |cmds: &[Cmd12<'_>]| {
        let mut s = cmd12::Shape::default();
        cmds.iter().for_each(|c| c.shape(&mut s));
        s.0
    };
    assert_ne!(shape(&list(&FULL)), shape(&list(&PART)));
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    let check = list_flags::CHECK;
    close_w(&mut n, &mut a, L1, 1, ALLOC, &list(&FULL), check, &mut w);
    assert_eq!(code(&w, L1, 1), Some(verdict::CHECK_OK));
    close_w(&mut n, &mut a, L1, 2, ALLOC, &list(&PART), check, &mut w);
    assert_eq!(code(&w, L1, 2), Some(verdict::CHECK_FAIL));
    assert_eq!(n.counters().check_fail.get("clear_rects"), Some(&1));
    close_w(&mut n, &mut a, L1, 3, ALLOC, &list(&PART), 0, &mut w);
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 3)]), None);
    assert_eq!(n.counters().lost.get("clear_rects"), Some(&1));
    close_w(&mut n, &mut a, L1, 4, ALLOC, &list(&FULL), 0, &mut w);
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 4)]), Some(1));
}

/// Review (S5 port) MEDIUM: an ExecuteIndirect whose arguments do not fit (the offset is not in
/// the shape) runs no command, yet its check still opens what one live command would, so a
/// layered RTV fails the check as the same shape at a valid offset would fail live.
#[test]
fn an_execute_indirect_that_fits_nothing_checks_the_targets_a_live_one_opens() {
    static SIG: [cmd12::IndirectArg; 1] = [cmd12::IndirectArg {
        kind: crate::d12n::d3d::indirect_arg::DRAW,
        a: 0,
        b: 0,
        c: 0,
    }];
    let (mut n, mut sub) = device();
    const LAYERED: u32 = 90;
    n.insert(
        &mut sub,
        LAYERED,
        Obj12::View(View12 {
            resource: RT,
            target: ViewTarget::Texture {
                tex: M(RT),
                level: 0,
                slice: 0,
                slices: 2,
                width: 64,
                height: 32,
                samples: 1,
                is_depth: false,
                has_stencil: false,
            },
        }),
    );
    let mut cmds = setup(Bind::Graphics, PSO);
    cmds.extend([
        Cmd12::Topology(4),
        Cmd12::Targets {
            rtvs: List::Slice(&[LAYERED]),
            dsv: 0,
            flags: 0,
        },
        Cmd12::ExecuteIndirect {
            stride: 16,
            max: 1,
            args: BUF,
            args_offset: 0xfffc,
            count: 0,
            count_offset: 0,
            sig: List::Slice(&SIG),
        },
    ]);
    let mut a = Arena::default();
    let mut w = Words::default();
    close_w(
        &mut n,
        &mut a,
        L1,
        1,
        ALLOC,
        &cmds,
        list_flags::CHECK,
        &mut w,
    );
    assert_eq!(code(&w, L1, 1), Some(verdict::CHECK_FAIL));
    assert_eq!(n.counters().check_fail.get("layered_view"), Some(&1));
}

/// Review (S5 port) LOW: a pipeline bound before a suspending pass is never waited for; the
/// list goes to the replay for the pass alone.
#[test]
fn a_pipeline_bound_before_a_suspending_pass_is_never_waited_for() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    n.pso12(PPSO, 0, &desc(0), &mut nw()).unwrap();
    let mut cmds = gfx_list(PPSO);
    cmds.push(Cmd12::BeginPass {
        flags: pass_flags::SUSPENDING,
    });
    close(&mut n, &mut a, L1, 1, ALLOC, &cmds);
    assert_eq!(exec(&mut n, &mut sub, &[(L1, 1)]), None);
    assert_eq!(n.counters().lost.get("suspend_work"), Some(&1));
    assert_eq!(n.counters().pso_wait, 0);
}

// ---- S5 part 2 glue: suspend/resume chains per Execute12, timestamp heaps in checks ----

/// A render pass on RTV with `flags` (SUSPENDING / RESUMING), ended.
fn pass_list(pso: u32, flags: u32) -> Vec<Cmd12<'static>> {
    let mut v = vec![Cmd12::BeginPass { flags }];
    v.extend(gfx_list(pso));
    v.push(Cmd12::EndPass);
    v
}

/// S6: coalescing asks whether a held list ends suspended before it joins a later
/// Execute12, so a chain never spans two ExecuteCommandLists calls.
#[test]
fn ends_suspending_reads_a_lists_suspending_pass() {
    let (mut n, _sub) = device();
    let mut a = Arena::default();
    close(
        &mut n,
        &mut a,
        L1,
        1,
        ALLOC,
        &pass_list(PSO, pass_flags::SUSPENDING),
    );
    close(
        &mut n,
        &mut a,
        L2,
        1,
        ALLOC,
        &pass_list(PSO, pass_flags::RESUMING),
    );
    let r = |list, generation| ListRef { list, generation };
    // SAFETY: the ranges lie in the Arena kept alive here.
    unsafe {
        assert!(n.ends_suspending(r(L1, 1)));
        assert!(n.ends_suspending(r(L1, 1)), "read once, then cached");
        assert!(!n.ends_suspending(r(L2, 1)), "a resuming pass only");
        assert!(!n.ends_suspending(r(L1, 2)), "a stale generation");
        assert!(!n.ends_suspending(r(99, 1)), "an unknown list");
    }
}

#[test]
fn a_pass_suspended_in_one_list_and_resumed_in_the_next_runs_natively() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    close(
        &mut n,
        &mut a,
        L1,
        1,
        ALLOC,
        &pass_list(PSO, pass_flags::SUSPENDING),
    );
    close(
        &mut n,
        &mut a,
        L2,
        1,
        ALLOC,
        &pass_list(PSO, pass_flags::RESUMING),
    );
    assert!(exec(&mut n, &mut sub, &[(L1, 1), (L2, 1)]).is_some());
    assert_eq!(n.counters().native, 2);
    assert!(n.counters().lost.is_empty(), "{:?}", n.counters().lost);
}

#[test]
fn a_broken_chain_loses_every_member_before_any_queue_call() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    close_w(
        &mut n,
        &mut a,
        L1,
        1,
        ALLOC,
        &pass_list(PSO, pass_flags::SUSPENDING),
        0,
        &mut w,
    );
    close_w(&mut n, &mut a, L2, 1, ALLOC, &gfx_list(PSO), 0, &mut w);
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 1), (L2, 1)]), None);
    assert!(sub.ev.is_empty(), "{:?}", sub.ev);
    assert_eq!(n.counters().lost.get("suspend_unmatched"), Some(&2));
    assert_eq!(
        code(&w, L1, 1),
        Some(verdict::FAILED),
        "replays from now on"
    );
    assert_eq!(
        code(&w, L2, 1),
        Some(verdict::FAILED),
        "its whole chain replays"
    );
    // a stale member breaks its chain too
    close_w(
        &mut n,
        &mut a,
        L1,
        2,
        ALLOC,
        &pass_list(PSO, pass_flags::SUSPENDING),
        0,
        &mut w,
    );
    assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 2), (L2, 9)]), None);
    assert_eq!(code(&w, L1, 2), Some(verdict::FAILED));
}

#[test]
fn a_chain_member_that_fails_mid_encode_takes_the_chain_off_the_group() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    let l3 = L2 + 1;
    close_w(&mut n, &mut a, l3, 1, ALLOC, &gfx_list(PSO), 0, &mut w);
    close_w(
        &mut n,
        &mut a,
        L1,
        1,
        ALLOC,
        &pass_list(PSO, pass_flags::SUSPENDING),
        0,
        &mut w,
    );
    close_w(
        &mut n,
        &mut a,
        L2,
        1,
        ALLOC,
        &pass_list(HOLE, pass_flags::RESUMING),
        0,
        &mut w,
    );
    assert!(exec_w(&mut n, &mut sub, &mut w, &[(l3, 1), (L1, 1), (L2, 1)]).is_some());
    let c = n.counters();
    assert_eq!(c.native, 1, "the list before the chain still runs");
    assert_eq!(c.lost.get("missing_id"), Some(&2), "{:?}", c.lost);
    assert_eq!(code(&w, L1, 1), Some(verdict::FAILED));
    assert_eq!(code(&w, L2, 1), Some(verdict::FAILED));
    assert_eq!(code(&w, l3, 1), None);
}

#[test]
fn a_chained_list_passes_its_check_on_its_own_ends() {
    let (mut n, _sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    let check = list_flags::CHECK;
    close_w(
        &mut n,
        &mut a,
        L1,
        1,
        ALLOC,
        &pass_list(PSO, pass_flags::SUSPENDING),
        check,
        &mut w,
    );
    assert_eq!(code(&w, L1, 1), Some(verdict::CHECK_OK));
    close_w(
        &mut n,
        &mut a,
        L2,
        1,
        ALLOC,
        &pass_list(PSO, pass_flags::RESUMING),
        check,
        &mut w,
    );
    assert_eq!(
        code(&w, L2, 1),
        Some(verdict::CHECK_OK),
        "a resume without a previous list"
    );
    let both = pass_flags::SUSPENDING | pass_flags::RESUMING;
    close_w(
        &mut n,
        &mut a,
        L1,
        2,
        ALLOC,
        &pass_list(PSO, both),
        check,
        &mut w,
    );
    assert_eq!(code(&w, L1, 2), Some(verdict::CHECK_OK), "a middle member");
}

#[test]
fn a_check_counts_timestamps_against_the_job_heaps_the_executor_gives() {
    let (mut n, _sub) = device();
    let mut a = Arena::default();
    let mut w = Words::default();
    let check = list_flags::CHECK;
    let stamp = |index: u32| Cmd12::EndQuery {
        heap: BUF,
        kind: crate::d12n::d3d::query_kind::TIMESTAMP,
        index,
    };
    let mut cmds = gfx_list(PSO);
    cmds.extend([stamp(0), stamp(1)]);
    close_w(&mut n, &mut a, L1, 1, ALLOC, &cmds, check, &mut w);
    assert_eq!(code(&w, L1, 1), Some(verdict::CHECK_FAIL), "no heaps yet");
    assert_eq!(n.counters().check_fail.get("timestamp_heap"), Some(&1));
    n.stamps = 1;
    close_w(&mut n, &mut a, L1, 2, ALLOC, &cmds, check, &mut w);
    assert_eq!(
        code(&w, L1, 2),
        Some(verdict::CHECK_FAIL),
        "two stamps, one entry"
    );
    n.stamps = 2;
    close_w(&mut n, &mut a, L1, 3, ALLOC, &cmds, check, &mut w);
    assert_eq!(code(&w, L1, 3), Some(verdict::CHECK_OK));
}

#[test]
fn a_query_heap_is_resident_before_lists_can_name_it() {
    let (mut n, mut sub) = device();
    n.insert(
        &mut sub,
        BUF2 + 1,
        Obj12::Buffer(Buf12 {
            buf: M(BUF2 + 1),
            addr: 0x4100_0000,
            len: 64,
        }),
    );
    assert_eq!(sub.resident.get(&format!("b{}", BUF2 + 1)), Some(&1));
    assert!(n.reg().get(BUF2 + 1).is_some());
}

/// The lists of an Execute12 share their job's counter heap, so a list whose
/// timestamps would pass it goes into a new job with its own heap, committed after the first
/// one; a chain cut off its job gives its entries back (`Mark12` keeps the entries used).
#[test]
fn a_group_past_its_jobs_counter_heap_goes_on_in_a_new_job_in_order() {
    let (mut n, mut sub) = device();
    let mut a = Arena::default();
    n.stamps = 4;
    sub.stamps = 4;
    let stamp = |index: u32| Cmd12::EndQuery {
        heap: BUF,
        kind: crate::d12n::d3d::query_kind::TIMESTAMP,
        index,
    };
    let mut two = gfx_list(PSO);
    two.extend([stamp(0), stamp(1)]);
    const L3: u32 = 102;
    for l in [L1, L2, L3] {
        close(&mut n, &mut a, l, 1, ALLOC, &two);
    }
    let lists = [(L1, 1), (L2, 1), (L3, 1)];
    assert_eq!(exec(&mut n, &mut sub, &lists), Some(2));
    let opens = |sub: &MockSub| sub.ev.iter().filter(|e| matches!(e, Ev::Open)).count();
    let commits = |sub: &MockSub| -> Vec<u64> {
        sub.ev
            .iter()
            .filter_map(|e| match e {
                Ev::Commit(s) => Some(*s),
                _ => None,
            })
            .collect()
    };
    assert_eq!(
        (opens(&sub), commits(&sub)),
        (2, vec![1, 2]),
        "{:?}",
        sub.ev
    );
    let stamps = |t: Vec<String>| t.iter().filter(|c| c.starts_with("stamp")).count();
    assert_eq!(stamps(sub.trace(1)), 4, "L1 and L2 fill the first heap");
    assert_eq!(stamps(sub.trace(2)), 2, "L3 has a heap of its own");
    assert_eq!(n.counters().native, 3);
    assert!(n.counters().lost.is_empty(), "{:?}", n.counters().lost);

    // L2 is cut off the job after its timestamps were written: L3 takes their entries
    sub.ev.clear();
    let mut bad = two.clone();
    bad.push(Cmd12::SetPso { pso: HOLE });
    close(&mut n, &mut a, L2, 2, ALLOC, &bad);
    let lists = [(L1, 1), (L2, 2), (L3, 1)];
    let s = exec(&mut n, &mut sub, &lists).expect("a group");
    assert_eq!((opens(&sub), commits(&sub)), (1, vec![s]), "{:?}", sub.ev);
    assert_eq!(stamps(sub.trace(s)), 4, "L1's and L3's");
    assert_eq!(n.counters().native, 5);
    assert_eq!(n.counters().lost.get("missing_id"), Some(&1));
}

/// S3b: encode-ahead against the same scenarios with and without workers (M9 trace equality),
/// and the claim paths Execute12 and AllocReset take.
mod ahead {
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, Mutex};
    use std::time::Instant;

    use super::*;
    use crate::d12n::ahead::Ahead12;
    use crate::d12n::host::Counters12;

    const L3: u32 = 102;
    const ACK: u64 = 0x30_0000;

    /// Workers' jobs for the mock: a MockJob each; `hold` keeps every encode waiting until
    /// it is cleared (a worker caught mid-encode).
    #[derive(Default)]
    struct MockAhead {
        stamps: u32,
        opened: AtomicUsize,
        dropped: AtomicUsize,
        hold: Mutex<bool>,
        cv: Condvar,
        /// Encodes that started.
        started: AtomicUsize,
        /// Every encode panics (a worker unwinding).
        panics: std::sync::atomic::AtomicBool,
    }

    impl MockAhead {
        fn release(&self) {
            *self.hold.lock().unwrap() = false;
            self.cv.notify_all();
        }
    }

    impl Ahead12 for MockAhead {
        type B = MockB;
        type Job = MockJob;
        type Local = ();

        fn local(&self) -> Result<(), String> {
            Ok(())
        }

        fn open_job(&self, _stamps: bool) -> Result<MockJob, String> {
            self.opened.fetch_add(1, Ordering::Relaxed);
            let mut enc = MockEnc12::default();
            enc.stamp_cap = self.stamps;
            Ok(MockJob {
                enc,
                pages: RecordPages::new(VecPages::new(PAGES)),
                more: Vec::new(),
                error: false,
            })
        }

        fn encode<F: Encode12<MockB>>(&self, _: &mut (), job: &mut MockJob, f: &mut F) -> F::Out {
            self.started.fetch_add(1, Ordering::AcqRel);
            assert!(
                !self.panics.load(Ordering::Acquire),
                "test: the encode panics"
            );
            let mut h = self.hold.lock().unwrap();
            while *h {
                h = self.cv.wait(h).unwrap();
            }
            drop(h);
            f.run(&mut job.enc, &mut job.pages)
        }

        fn job_failed(&self, job: &MockJob) -> bool {
            job.error
        }

        fn drop_job(&self, _job: MockJob) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A device with `workers` encode-ahead workers (every list goes ahead: ahead_min 0).
    fn device_n(workers: usize) -> (Native12<MockB>, MockSub, Arc<MockAhead>) {
        let (mut n, sub) = device();
        let a = Arc::new(MockAhead {
            stamps: sub.stamps,
            ..MockAhead::default()
        });
        n.pso12(CPSO, 0, &desc(1), &mut nw()).unwrap();
        fill(
            &pending_slot(&n, CPSO),
            Ok(Obj12::Compute(ComputePso12 {
                pso: M(CPSO),
                threads: [8, 1, 1],
                root_sig: SIG,
                samplers: Default::default(),
            })),
        );
        if workers > 0 {
            n.ahead_min = 0;
            assert_eq!(n.start_workers(a.clone(), workers), Ok(workers));
        }
        (n, sub, a)
    }

    /// What must not depend on the worker count.
    #[derive(Debug, PartialEq)]
    struct Seen {
        ev: Vec<Ev>,
        groups: Vec<(u64, Vec<String>)>,
        words: BTreeMap<u64, u64>,
        counters: Counters12,
        outs: Vec<Option<u64>>,
    }

    type Scenario =
        fn(&mut Native12<MockB>, &mut MockSub, &mut Arena, &mut Words) -> Vec<Option<u64>>;

    fn run(workers: usize, s: Scenario) -> (Seen, Counters12) {
        let (mut n, mut sub, _a) = device_n(workers);
        let mut arena = Arena::default();
        let mut w = nw();
        let outs = s(&mut n, &mut sub, &mut arena, &mut w);
        let mut c = n.counters().clone();
        let ahead = c.clone();
        (
            c.early,
            c.stolen,
            c.reencode,
            c.wasted,
            c.exec_wait_us,
            c.deferred_acks,
            c.ahead_paused,
            c.ahead_full,
        ) = (0, 0, 0, 0, 0, 0, 0, 0);
        let seen = Seen {
            ev: sub
                .ev
                .iter()
                .filter(|e| !matches!(e, Ev::Open | Ev::Drop))
                .cloned()
                .collect(),
            groups: sub
                .committed
                .iter()
                .map(|(s, j)| (*s, j.enc.trace()))
                .collect(),
            words: w.0.clone(),
            counters: c,
            outs,
        };
        (seen, ahead)
    }

    /// Settles the workers (so Execute12 adopts their encodes), then executes.
    fn ex(
        n: &mut Native12<MockB>,
        sub: &mut MockSub,
        w: &mut Words,
        refs: &[(u32, u32)],
    ) -> Option<u64> {
        assert!(n.settle_ahead(), "workers did not finish");
        exec_w(n, sub, w, refs)
    }

    fn cl(
        n: &mut Native12<MockB>,
        a: &mut Arena,
        w: &mut Words,
        list: u32,
        generation: u32,
        alloc: u32,
        cmds: &[Cmd12],
    ) {
        close_w(n, a, list, generation, alloc, cmds, 0, w);
    }

    /// S6b probe: a predicated list and a bundle-shaped one (root signature and PSO set again
    /// mid-list, as a bundle inlined by the front does).
    fn pred_list() -> Vec<Cmd12<'static>> {
        let mut v = gfx_list(PSO);
        v.push(Cmd12::Predicate {
            buffer: BUF,
            offset: 8,
            op: 0,
        });
        v.extend(gfx_list(PSO));
        v.push(Cmd12::Predicate {
            buffer: 0,
            offset: 0,
            op: 0,
        });
        v.extend(gfx_list(PSO));
        v
    }

    fn bundle_list() -> Vec<Cmd12<'static>> {
        let mut v = gfx_list(PSO);
        for _ in 0..4 {
            v.extend(gfx_list(PSO));
        }
        v
    }

    fn scenarios() -> Vec<(&'static str, Scenario)> {
        vec![
            ("s6b: a predicated list", |n, sub, a, w| {
                n.set_kernels(crate::d12n::reg::Kernels12 {
                    predicate: M(9001),
                    binary: M(9002),
                    ticks: M(9003),
                });
                cl(n, a, w, L1, 1, ALLOC, &pred_list());
                let x = ex(n, sub, w, &[(L1, 1)]);
                assert_eq!(n.counters().native, 1, "{:?}", n.counters().lost);
                vec![x]
            }),
            ("s6b: a bundle-shaped list", |n, sub, a, w| {
                cl(n, a, w, L1, 1, ALLOC, &bundle_list());
                let x = ex(n, sub, w, &[(L1, 1)]);
                assert_eq!(n.counters().native, 1, "{:?}", n.counters().lost);
                vec![x]
            }),
            ("three lists, then the same group again", |n, sub, a, w| {
                cl(n, a, w, L1, 1, ALLOC, &gfx_list(PSO));
                cl(n, a, w, L2, 1, ALLOC, &compute_list(CPSO));
                cl(n, a, w, L3, 1, ALLOC2, &gfx_list(PSO));
                let x = ex(n, sub, w, &[(L1, 1), (L2, 1), (L3, 1)]);
                let y = ex(n, sub, w, &[(L1, 1), (L2, 1), (L3, 1)]);
                vec![x, y]
            }),
            (
                "a list twice in one group, then a re-close",
                |n, sub, a, w| {
                    cl(n, a, w, L1, 1, ALLOC, &gfx_list(PSO));
                    cl(n, a, w, L2, 1, ALLOC, &gfx_list(PSO));
                    let x = ex(n, sub, w, &[(L1, 1), (L2, 1), (L1, 1)]);
                    cl(n, a, w, L1, 2, ALLOC, &compute_list(CPSO));
                    let y = ex(n, sub, w, &[(L1, 2), (L1, 1)]);
                    vec![x, y]
                },
            ),
            (
                "stale and reset lists, a reset between close and execute",
                |n, sub, a, w| {
                    cl(n, a, w, L1, 1, ALLOC, &gfx_list(PSO));
                    cl(n, a, w, L2, 1, ALLOC2, &gfx_list(PSO));
                    assert!(n.settle_ahead());
                    n.alloc_reset(ALLOC, 1, ACK, w).expect("reset");
                    let x = ex(n, sub, w, &[(L1, 1), (L2, 1), (L3, 9)]);
                    vec![x]
                },
            ),
            (
                "a buffer switch and a VA change between close and execute",
                |n, sub, a, w| {
                    cl(n, a, w, L1, 1, ALLOC, &gfx_list(PSO));
                    cl(n, a, w, L2, 1, ALLOC, &compute_list(CPSO));
                    assert!(n.settle_ahead());
                    let buf = Buf12 {
                        buf: M(BUF + 100),
                        addr: 0x4000_0000,
                        len: 0x20000,
                    };
                    assert!(n.switch_buffer(sub, BUF, buf, 1));
                    n.va12(VA2 + 0x10000, 0x1000, BUF2, 0).expect("va12");
                    let x = ex(n, sub, w, &[(L1, 1), (L2, 1)]);
                    vec![x]
                },
            ),
            ("a pipeline not built yet, then built", |n, sub, a, w| {
                n.pso12(PPSO, 0, &desc(0), &mut nw()).unwrap();
                n.pso_budget = Duration::from_millis(1);
                cl(n, a, w, L1, 1, ALLOC, &gfx_list(PPSO));
                cl(n, a, w, L2, 1, ALLOC, &gfx_list(PSO));
                let x = ex(n, sub, w, &[(L1, 1), (L2, 1)]);
                fill(&pending_slot(n, PPSO), Ok(gfx_pso(PPSO)));
                cl(n, a, w, L1, 2, ALLOC, &gfx_list(PPSO));
                let y = ex(n, sub, w, &[(L2, 1), (L1, 2)]);
                vec![x, y]
            }),
            (
                "a Pso12 re-created between close and execute",
                |n, sub, a, w| {
                    cl(n, a, w, L1, 1, ALLOC, &compute_list(CPSO));
                    cl(n, a, w, L2, 1, ALLOC, &gfx_list(PSO));
                    assert!(n.settle_ahead());
                    recreate_cpso(n);
                    let x = ex(n, sub, w, &[(L1, 1), (L2, 1)]);
                    vec![x]
                },
            ),
            ("native lists off", |n, sub, a, w| {
                cl(n, a, w, L1, 1, ALLOC, &gfx_list(PSO));
                n.classic_wait_failed();
                let x = ex(n, sub, w, &[(L1, 1)]);
                vec![x]
            }),
        ]
    }

    #[test]
    fn traces_are_the_same_with_any_worker_count() {
        for (name, s) in scenarios() {
            let (zero, z) = run(0, s);
            assert_eq!(
                (z.early, z.stolen, z.wasted),
                (0, 0, 0),
                "{name}: no workers"
            );
            for workers in [1, 3] {
                let (n, c) = run(workers, s);
                assert_eq!(zero, n, "{name}: WORKERS=0 vs {workers}");
                assert!(
                    c.early + c.wasted + c.reencode + c.stolen > 0 || zero.counters.native == 0,
                    "{name}: the workers took no part ({c:?})"
                );
            }
        }
    }

    #[test]
    fn execute12_adopts_ahead_encodes_in_order_and_reencodes_later_executions() {
        let (mut n, mut sub, a) = device_n(2);
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        cl(
            &mut n,
            &mut arena,
            &mut w,
            L2,
            1,
            ALLOC,
            &compute_list(CPSO),
        );
        assert_eq!(
            ex(&mut n, &mut sub, &mut w, &[(L2, 1), (L1, 1), (L2, 1)]),
            Some(1)
        );
        let c = n.counters();
        assert_eq!((c.early, c.reencode, c.native, c.groups), (2, 1, 3, 1));
        assert_eq!(
            a.opened.load(Ordering::Relaxed),
            2,
            "one job per list ahead"
        );
        // the second L2 went into the group's own job, after the adopted ones
        let ev: Vec<_> = sub
            .ev
            .iter()
            .filter(|e| matches!(e, Ev::Open | Ev::Commit(_)))
            .cloned()
            .collect();
        assert_eq!(ev, vec![Ev::Open, Ev::Commit(1)]);
        let t = sub.trace(1);
        let dispatch = |t: &[String]| t.iter().filter(|c| c.starts_with("dispatch")).count();
        assert_eq!(dispatch(&t), 2, "{t:?}");
        // executed again next frame: re-encoded on the executor (H3), never recommitted
        assert_eq!(ex(&mut n, &mut sub, &mut w, &[(L1, 1)]), Some(2));
        assert_eq!(n.counters().reencode, 2);
    }

    #[test]
    fn a_mixed_group_commits_its_buffers_in_submission_order() {
        let (mut n, mut sub, _a) = device_n(2);
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        cl(
            &mut n,
            &mut arena,
            &mut w,
            L2,
            1,
            ALLOC,
            &compute_list(CPSO),
        );
        cl(&mut n, &mut arena, &mut w, L3, 1, ALLOC, &gfx_list(PSO));
        // L1 ahead, L2 ahead, L1 again (the executor's job), L3 ahead, L2 again (the executor's)
        let refs = [(L1, 1), (L2, 1), (L1, 1), (L3, 1), (L2, 1)];
        assert_eq!(ex(&mut n, &mut sub, &mut w, &refs), Some(1));
        assert_eq!((n.counters().early, n.counters().reencode), (3, 2));
        let kinds: Vec<char> = sub
            .trace(1)
            .iter()
            .filter_map(|c| {
                if c.starts_with("draw") {
                    Some('d')
                } else if c.starts_with("dispatch") {
                    Some('c')
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(kinds, vec!['d', 'c', 'd', 'd', 'c'], "{:?}", sub.trace(1));
    }

    #[test]
    fn the_first_busy_claim_takes_the_groups_queued_lists() {
        let (mut n, mut sub, a) = device_n(1);
        *a.hold.lock().unwrap() = true;
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        cl(&mut n, &mut arena, &mut w, L2, 1, ALLOC, &gfx_list(PSO));
        cl(
            &mut n,
            &mut arena,
            &mut w,
            L3,
            1,
            ALLOC,
            &compute_list(CPSO),
        );
        let t0 = Instant::now();
        while a.started.load(Ordering::Acquire) == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "the worker never started"
            );
            std::thread::yield_now();
        }
        assert_eq!(
            exec_w(&mut n, &mut sub, &mut w, &[(L1, 1), (L2, 1), (L3, 1)]),
            Some(1)
        );
        let c = n.counters();
        assert_eq!((c.stolen, c.early, c.reencode, c.native), (3, 0, 0, 3));
        a.release();
        assert!(n.settle_ahead());
        assert_eq!(
            a.started.load(Ordering::Acquire),
            1,
            "L2 and L3 were never encoded twice"
        );
    }

    #[test]
    fn a_learned_budget_stops_queueing_and_voids_encodes_made_without_it() {
        let (mut n, mut sub, a) = device_n(1);
        let mut arena = Arena::default();
        let mut w = nw();
        // encoded without a budget, then the executor learned one (an overrun or a kill)
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        assert!(n.settle_ahead());
        n.set_budget(Some(1000));
        assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 1)]), Some(1));
        assert_eq!((n.counters().early, n.counters().wasted), (0, 1));
        // while there is a budget no close goes ahead
        cl(&mut n, &mut arena, &mut w, L2, 1, ALLOC, &gfx_list(PSO));
        assert!(n.settle_ahead());
        assert_eq!(a.opened.load(Ordering::Relaxed), 1);
        assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L2, 1)]), Some(2));
        assert_eq!(n.counters().early, 0);
        // without one again
        n.set_budget(None);
        cl(&mut n, &mut arena, &mut w, L3, 1, ALLOC, &gfx_list(PSO));
        assert_eq!(ex(&mut n, &mut sub, &mut w, &[(L3, 1)]), Some(3));
        assert_eq!(n.counters().early, 1);
    }

    #[test]
    fn live_claims_are_capped_at_twice_the_workers_plus_eight() {
        let (mut n, mut sub, a) = device_n(1);
        *a.hold.lock().unwrap() = true;
        let mut arena = Arena::default();
        let mut w = nw();
        let lists: Vec<u32> = (0..14).map(|i| 200 + i).collect();
        for &l in &lists {
            cl(&mut n, &mut arena, &mut w, l, 1, ALLOC, &gfx_list(PSO));
        }
        a.release();
        let refs: Vec<(u32, u32)> = lists.iter().map(|&l| (l, 1)).collect();
        assert_eq!(ex(&mut n, &mut sub, &mut w, &refs), Some(1));
        let c = n.counters();
        assert_eq!((c.early, c.native), (10, 14), "2 x 1 + 8 went ahead");
    }

    #[test]
    fn an_unrelated_change_keeps_an_ahead_encode_a_related_one_voids_it() {
        let (mut n, mut sub, _a) = device_n(1);
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        assert!(n.settle_ahead());
        // a view the list does not use is rewritten, a new buffer gets a VA of its own
        n.insert(
            &mut sub,
            BUF2,
            Obj12::Buffer(Buf12 {
                buf: M(BUF2),
                addr: 0x2000_0000,
                len: 0x10000,
            }),
        );
        n.insert(
            &mut sub,
            40,
            Obj12::Buffer(Buf12 {
                buf: M(40),
                addr: 0x4400_0000,
                len: 0x1000,
            }),
        );
        n.va12(0x6_0000_0000, 0x1000, 40, 0).expect("va12");
        assert_eq!(ex(&mut n, &mut sub, &mut w, &[(L1, 1)]), Some(1));
        assert_eq!((n.counters().early, n.counters().wasted), (1, 0));
        // the PSO the list binds is replaced
        cl(&mut n, &mut arena, &mut w, L1, 2, ALLOC, &gfx_list(PSO));
        assert!(n.settle_ahead());
        n.insert(&mut sub, PSO, gfx_pso(PSO));
        assert_eq!(ex(&mut n, &mut sub, &mut w, &[(L1, 2)]), Some(2));
        assert_eq!((n.counters().early, n.counters().wasted), (1, 1));
    }

    #[test]
    fn a_short_list_stays_on_the_executor() {
        let (mut n, mut sub, a) = device_n(1);
        n.ahead_min = 64;
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        assert_eq!(ex(&mut n, &mut sub, &mut w, &[(L1, 1)]), Some(1));
        assert_eq!(n.counters().early, 0);
        assert_eq!(a.opened.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_reset_while_a_worker_reads_the_arena_defers_its_ack() {
        let (mut n, mut sub, a) = device_n(1);
        *a.hold.lock().unwrap() = true;
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        let t0 = Instant::now();
        while a.started.load(Ordering::Acquire) == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "the worker never started"
            );
            std::thread::yield_now();
        }
        n.alloc_reset(ALLOC, 1, ACK, &mut w).expect("reset");
        assert_eq!(w.get(ACK), 0, "the worker still reads the arena");
        // a second reset of the same allocator waits behind it, in order
        n.alloc_reset(ALLOC, 2, ACK, &mut w).expect("reset");
        n.publish(&mut w);
        assert_eq!(w.get(ACK), 0);
        assert_eq!(n.counters().deferred_acks, 2);
        a.release();
        assert!(n.settle_ahead());
        n.publish(&mut w);
        assert_eq!(w.get(ACK), 2, "both acks once the worker left");
        assert_eq!(
            a.dropped.load(Ordering::Relaxed),
            1,
            "the cancelled encode's job"
        );
        // the list is stale now; another allocator's reset acks at once
        assert_eq!(ex(&mut n, &mut sub, &mut w, &[(L1, 1)]), None);
        n.alloc_reset(ALLOC2, 1, ACK + 8, &mut w).expect("reset");
        assert_eq!(w.get(ACK + 8), 1);
    }

    #[test]
    fn execute12_steals_a_list_a_worker_holds_past_the_wait() {
        let (mut n, mut sub, a) = device_n(1);
        *a.hold.lock().unwrap() = true;
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        let t0 = Instant::now();
        while a.started.load(Ordering::Acquire) == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "the worker never started"
            );
            std::thread::yield_now();
        }
        assert_eq!(exec_w(&mut n, &mut sub, &mut w, &[(L1, 1)]), Some(1));
        let c = n.counters();
        assert_eq!((c.stolen, c.early, c.native), (1, 0, 1));
        assert!(
            c.exec_wait_us >= 3_000,
            "the bounded wait ({} µs)",
            c.exec_wait_us
        );
        // the reset waits for the worker the steal left behind
        n.alloc_reset(ALLOC, 1, ACK, &mut w).expect("reset");
        assert_eq!(w.get(ACK), 0);
        a.release();
        assert!(n.settle_ahead());
        n.publish(&mut w);
        assert_eq!(w.get(ACK), 1);
    }

    #[test]
    fn dropping_the_side_joins_a_worker_caught_mid_encode() {
        let (mut n, _sub, a) = device_n(2);
        *a.hold.lock().unwrap() = true;
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        cl(&mut n, &mut arena, &mut w, L2, 1, ALLOC, &gfx_list(PSO));
        let t0 = Instant::now();
        while a.started.load(Ordering::Acquire) == 0 {
            assert!(
                t0.elapsed() < Duration::from_secs(10),
                "the worker never started"
            );
            std::thread::yield_now();
        }
        let a2 = a.clone();
        let t = std::thread::spawn(move || {
            // Timing: the drop below must block until this release; asserted after
            std::thread::sleep(Duration::from_millis(30));
            a2.release();
        });
        drop(n);
        t.join().unwrap();
        // every job a worker opened went back (the arena is no longer read after the drop)
        assert_eq!(
            a.opened.load(Ordering::Relaxed),
            a.dropped.load(Ordering::Relaxed)
        );
        drop(arena);
    }

    /// CPSO's Pso12 entry again, built to another pipeline (M(CPSO + 50)).
    fn recreate_cpso(n: &mut Native12<MockB>) {
        n.pso12(CPSO, 0, &desc(1), &mut nw()).unwrap();
        fill(
            &pending_slot(n, CPSO),
            Ok(Obj12::Compute(ComputePso12 {
                pso: M(CPSO + 50),
                threads: [8, 1, 1],
                root_sig: SIG,
                samplers: Default::default(),
            })),
        );
    }

    /// The encode keeps the Pso12 entry beside its built pipeline, so a
    /// re-created entry voids the encode made ahead (the old pipeline is never committed).
    #[test]
    fn a_recreated_pso12_voids_the_encode_made_ahead() {
        let (mut n, mut sub, _a) = device_n(1);
        let mut arena = Arena::default();
        let mut w = nw();
        cl(
            &mut n,
            &mut arena,
            &mut w,
            L1,
            1,
            ALLOC,
            &compute_list(CPSO),
        );
        assert!(n.settle_ahead());
        recreate_cpso(&mut n);
        assert!(ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).is_some());
        let c = n.counters();
        assert_eq!((c.early, c.wasted, c.native), (0, 1, 1), "{c:?}");
        let t = sub.committed.last().unwrap().1.enc.trace().join("\n");
        assert!(t.contains(&format!("cpso{}", CPSO + 50)), "{t}");
    }

    /// Closes never executed fill the live-claim cap; a full cap is counted,
    /// refuses the close while nothing is encoded, and otherwise drops the oldest encoded claim
    /// (its job goes back to the pool) to queue the new one.
    #[test]
    fn a_full_claim_cap_drops_the_oldest_encoded_claim() {
        let (mut n, mut sub, a) = device_n(1);
        let cap = 2 + 8;
        let mut arena = Arena::default();
        let mut w = nw();
        *a.hold.lock().unwrap() = true;
        for i in 0..cap {
            cl(
                &mut n,
                &mut arena,
                &mut w,
                200 + i,
                1,
                ALLOC,
                &gfx_list(PSO),
            );
        }
        assert_eq!(n.counters().ahead_full, 0);
        cl(
            &mut n,
            &mut arena,
            &mut w,
            200 + cap,
            1,
            ALLOC,
            &gfx_list(PSO),
        );
        assert_eq!(n.counters().ahead_full, 1);
        assert!(
            n.lists.get(&(200 + cap)).unwrap().claim.is_none(),
            "refused"
        );
        a.release();
        assert!(n.settle_ahead());
        let dropped = a.dropped.load(Ordering::Relaxed);
        cl(&mut n, &mut arena, &mut w, 300, 1, ALLOC, &gfx_list(PSO));
        assert_eq!(n.counters().ahead_full, 2);
        assert_eq!(
            a.dropped.load(Ordering::Relaxed),
            dropped + 1,
            "the oldest encoded job went back to the pool"
        );
        assert!(n.lists.get(&300).unwrap().claim.is_some(), "queued");
        assert!(n.counters().line().contains("d12n_ahead_full=2"));
        let refs: Vec<(u32, u32)> = (0..=cap).map(|i| (200 + i, 1)).chain([(300, 1)]).collect();
        assert!(ex(&mut n, &mut sub, &mut w, &refs).is_some());
        let c = n.counters();
        assert_eq!(c.native, refs.len() as u64, "{c:?}");
        assert_eq!(
            c.early,
            u64::from(cap),
            "{c:?}: the dropped list encoded at Execute12"
        );
    }

    /// LOW: a worker's encode that unwinds still finishes its claim, and its job goes back to
    /// the pool through drop_job; Execute12 then encodes the list itself.
    #[test]
    fn an_unwinding_encode_finishes_its_claim_and_returns_its_job() {
        let (mut n, mut sub, a) = device_n(1);
        a.panics.store(true, Ordering::Release);
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        assert!(n.settle_ahead(), "the claim was finished");
        assert_eq!(a.opened.load(Ordering::Relaxed), 1);
        assert_eq!(a.dropped.load(Ordering::Relaxed), 1);
        assert!(ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).is_some());
        let c = n.counters();
        assert_eq!((c.early, c.native), (0, 1), "{c:?}");
    }

    #[test]
    fn the_worker_switch_defaults_to_none_and_auto_sizes_by_p_cores() {
        use crate::d12n::ahead::workers_from;
        for p in [1, 4, 8, 16] {
            assert_eq!(workers_from(None, p), 0, "default off");
        }
        assert_eq!(workers_from(Some("x"), 4), 0);
        assert_eq!(workers_from(Some("0"), 4), 0);
        assert_eq!(workers_from(Some("auto"), 4), 1, "M1-M5 base");
        assert_eq!(workers_from(Some("auto"), 5), 1);
        assert_eq!(workers_from(Some(" auto "), 6), 2, "Pro");
        assert_eq!(workers_from(Some("auto"), 8), 2);
        assert_eq!(workers_from(Some("auto"), 10), 4, "Max");
        assert_eq!(workers_from(Some("auto"), 16), 4);
        assert_eq!(workers_from(Some("auto"), 1), 1);
        assert_eq!(workers_from(Some("AUTO"), 4), 1, "any case");
        assert_eq!(workers_from(Some("Auto"), 8), 2);
        assert_eq!(workers_from(Some("2"), 4), 2);
        assert_eq!(workers_from(Some("99"), 4), 8);
    }
}

mod present_tests {
    use super::*;
    use crate::d12n::enc::{LoadAction, Prim, Stages, StoreAction, Visibility};

    const DRAWABLE_TEX: u32 = 9001;
    const PRESENT_PSO: u32 = 9002;
    const SRC_RES_ID: u64 = 0x1234_5678_9abc_def0;

    struct MockPresentOps {
        tex_id: u32,
        prepare_ok: bool,
        refuse_render: bool,
        fail_precheck: bool,
        fail_commit: Option<String>,
        force_inline: bool,
        prepared: bool,
        drawable_alive: bool,
        feedback_attached: bool,
        presented: bool,
    }

    impl Default for MockPresentOps {
        fn default() -> Self {
            MockPresentOps {
                tex_id: RT,
                prepare_ok: true,
                refuse_render: false,
                fail_precheck: false,
                fail_commit: None,
                force_inline: false,
                prepared: false,
                drawable_alive: true,
                feedback_attached: false,
                presented: false,
            }
        }
    }

    impl PresentOps12<MockSub> for MockPresentOps {
        fn tex_matches(&self, obj: &Obj12<MockB>) -> bool {
            matches!(obj, Obj12::Texture(t) if t.tex.0 == self.tex_id)
        }

        fn prepare(&mut self, _sub: &mut MockSub) -> bool {
            self.prepared = true;
            self.prepare_ok
        }

        fn encode_present(&mut self, _sub: &mut MockSub, job: &mut MockJob) -> bool {
            if self.refuse_render {
                job.enc.refuse_render = true;
            }
            encode_present_cmds(
                &mut job.enc,
                &mut job.pages,
                &M(DRAWABLE_TEX),
                (64, 32),
                &M(PRESENT_PSO),
                SRC_RES_ID,
                |_| {},
            )
        }

        fn can_commit(&self, _sub: &MockSub, job: &MockJob) -> bool {
            !self.fail_precheck && !job.error && !job.enc.calls.is_empty()
        }

        fn wait_for_drawable(&mut self, sub: &mut MockSub) {
            sub.ev.push(Ev::WaitDrawable);
        }

        fn commit_present(
            &mut self,
            sub: &mut MockSub,
            job: MockJob,
            serial: u64,
            _fb: &FbQueue,
        ) -> Result<(), String> {
            if let Some(e) = self.fail_commit.take() {
                sub.drop_job(job);
                self.drawable_alive = false;
                return Err(e);
            }
            assert!(!job.error, "commit of a job Metal refused");
            sub.ev.push(Ev::CommitPresent(serial));
            sub.signalled.insert(serial);
            sub.committed.push((serial, job));
            Ok(())
        }

        fn signal_drawable(&mut self, sub: &mut MockSub) {
            sub.ev.push(Ev::SignalDrawable);
            sub.ev.push(Ev::InCbFeedback);
            self.feedback_attached = true;
        }

        fn present_drawable(&mut self, sub: &mut MockSub) -> bool {
            sub.ev.push(Ev::DrawablePresent);
            self.presented = true;
            self.force_inline
        }
    }

    fn eligible_check(serial: u64) -> PresentCheck {
        PresentCheck {
            serial,
            ..PresentCheck::default()
        }
    }

    fn cl(
        n: &mut Native12<MockB>,
        a: &mut Arena,
        w: &mut Words,
        list: u32,
        generation: u32,
        alloc: u32,
        cmds: &[Cmd12],
    ) {
        close_w(n, a, list, generation, alloc, cmds, 0, w);
    }

    fn ex(
        n: &mut Native12<MockB>,
        sub: &mut MockSub,
        w: &mut Words,
        refs: &[(u32, u32)],
    ) -> Option<u64> {
        exec_w(n, sub, w, refs)
    }

    /// Eligible MTL4 present trace: no classic CB, no Wait12::Serial, QueueBarrier(ALL->FRAGMENT,
    /// DEVICE), waitForDrawable -> commit S+1 -> signalDrawable -> in_cb_feedback -> present;
    /// switch stays 0 across consecutive frames; resid_dirty commits before present.
    #[test]
    fn eligible_present_trace_and_zero_switch_next_group() {
        let (mut n, mut sub) = device();
        n.present = true;
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));

        let s1 = ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).expect("group 1");
        assert_eq!(s1, 1);
        assert!(
            !sub.ev
                .iter()
                .any(|e| matches!(e, Ev::Wait(Wait12::Serial(_)))),
            "switch on with s0 == last_mtl4 emits no Wait12::Serial: {:?}",
            sub.ev
        );
        assert_eq!(n.counters().switch, 0);

        // Dirty residency before present (H3: committed before present CB).
        n.resident_changed();
        sub.ev.clear();

        let mut ops = MockPresentOps::default();
        let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(s1));
        assert_eq!(out, PresentOut::Committed(2));
        assert!(ops.feedback_attached && ops.presented);
        assert_eq!(
            sub.ev,
            [
                Ev::Open,
                Ev::Wait(Wait12::TileGate),
                Ev::Wait(Wait12::LayerCopies),
                Ev::Wait(Wait12::ComputeLane),
                Ev::ResCommit,
                Ev::WaitDrawable,
                Ev::CommitPresent(2),
                Ev::SignalDrawable,
                Ev::InCbFeedback,
                Ev::DrawablePresent,
            ]
        );
        assert_eq!(n.last_mtl4_serial(), 2);
        assert!(n.awaiting_feedback());
        assert_eq!(n.counters().switch, 0);
        assert_eq!(n.counters().present, 1);
        assert_eq!(n.counters().present_fb, 0);
        assert_eq!(n.counters().present_failed, 0);
        assert_eq!(n.counters().present_inline, 0);
        assert!(
            n.counters().line().contains(
                "d12n_present=1 d12n_present_fb=0 d12n_present_failed=0 d12n_present_inline=0"
            ),
            "{}",
            n.counters().line()
        );

        // Verify the encoded render pass inside the committed present job.
        let calls = &sub.job(2).enc.calls;
        assert_eq!(calls[0], Call::BeginBuffer);
        assert_eq!(calls[1], Call::UseResidency);
        match &calls[2] {
            Call::OpenRender(p) => {
                assert_eq!(p.colors.len(), 1);
                assert_eq!(p.colors[0].tex, (DRAWABLE_TEX, 0, 0));
                assert_eq!(p.colors[0].load, LoadAction::DontCare);
                assert_eq!(p.colors[0].store, StoreAction::Store);
                assert_eq!((p.width, p.height), (64, 32));
            }
            other => panic!("expected OpenRender, got {other:?}"),
        }
        assert_eq!(
            calls[3],
            Call::QueueBarrier(Stages::ALL, Stages::FRAGMENT, Visibility::DEVICE)
        );
        assert_eq!(calls[4], Call::RenderPso(PRESENT_PSO));
        assert!(matches!(calls[5], Call::SetAddress(0, addr) if addr >= PAGES));
        assert_eq!(
            calls[6],
            Call::Draw {
                prim: Prim::Triangle,
                start: 0,
                count: 3,
                instances: 1,
                base_instance: 0,
            }
        );
        assert_eq!(calls[7], Call::EndEncoder);
        assert_eq!(calls[8], Call::EndBuffer);
        assert_eq!(calls.len(), 9);

        // Next Execute12 sees s0 == last_mtl4 == 2: no Wait12::Serial, switch stays 0.
        sub.ev.clear();
        let s3 = ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).expect("group 2");
        assert_eq!(s3, 3);
        assert!(
            !sub.ev
                .iter()
                .any(|e| matches!(e, Ev::Wait(Wait12::Serial(_)))),
            "second group after MTL4 present skips Wait12::Serial: {:?}",
            sub.ev
        );
        assert_eq!(n.counters().switch, 0);

        // Feedback retires serials 1..=3 cleanly.
        for serial in [1, 2, 3] {
            n.feedback().push(Fb12 {
                serial,
                error: None,
                gpu_start: 1.0,
                gpu_end: 1.0002,
            });
        }
        let acts = n.retire(&mut sub, 3);
        assert_eq!(acts.len(), 3);
        assert!(!n.awaiting_feedback());
        assert_eq!(sub.retired.last().copied(), Some(3));
    }

    /// Every ineligibility and pre-submit refusal reason falls back to the classic path without
    /// touching the queue, increments d12n_present_fb, and leaves last_mtl4 and serial unchanged.
    #[test]
    fn each_ineligibility_reason_falls_back_to_classic() {
        let mut arena = Arena::default();
        let mut w = nw();

        // 1. no_mtl4_group (last_mtl4 == 0)
        {
            let (mut n, mut sub) = device();
            n.present = true;
            let mut ops = MockPresentOps::default();
            let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(0));
            assert_eq!(out, PresentOut::Fallback("no_mtl4_group"));
            assert!(!ops.prepared);
            assert!(sub.ev.is_empty());
            assert_eq!((n.counters().present, n.counters().present_fb), (0, 1));
        }

        // Helper: device with one committed Execute12 at serial 1 and n.present = true.
        let setup = |arena: &mut Arena, w: &mut Words| {
            let (mut n, mut sub) = device();
            n.present = true;
            cl(&mut n, arena, w, L1, 1, ALLOC, &gfx_list(PSO));
            let s1 = ex(&mut n, &mut sub, w, &[(L1, 1)]).expect("group 1");
            assert_eq!(s1, 1);
            sub.ev.clear();
            (n, sub)
        };

        // 2. Native side off
        {
            let (mut n, mut sub) = setup(&mut arena, &mut w);
            n.classic_wait_failed();
            let mut ops = MockPresentOps::default();
            let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(1));
            assert_eq!(out, PresentOut::Fallback("off"));
            assert!(!ops.prepared && sub.ev.is_empty());
            assert_eq!((n.counters().present, n.counters().present_fb), (0, 1));
        }

        // 3. Every PresentCheck field
        type MutCheck = fn(&mut PresentCheck);
        let cases: [(&str, MutCheck); 11] = [
            ("classic_serial", |c| c.serial = 2),
            ("classic_open", |c| c.classic_open = true),
            ("lane1", |c| c.lane1 = true),
            ("dump", |c| c.dump = true),
            ("pending_draws", |c| c.pending_draws = true),
            ("held_clears", |c| c.held_clears = true),
            ("pending_occlusion", |c| c.pending_occlusion = true),
            ("so_marked", |c| c.so_marked = true),
            ("gpu_hung", |c| c.gpu_hung = true),
            ("sharpen", |c| c.sharpen = true),
            ("capture", |c| c.capture = true),
        ];
        for (why, mutate) in cases {
            let (mut n, mut sub) = setup(&mut arena, &mut w);
            let mut check = eligible_check(1);
            mutate(&mut check);
            let mut ops = MockPresentOps::default();
            let out = n.present_layer(&mut sub, &mut ops, RT, check);
            assert_eq!(out, PresentOut::Fallback(why), "case {why}");
            assert!(!ops.prepared, "case {why}: did not prepare");
            assert!(sub.ev.is_empty(), "case {why}: no queue events");
            assert_eq!(sub.serial, 1, "case {why}: serial unchanged");
            assert_eq!(n.last_mtl4_serial(), 1, "case {why}: last_mtl4 unchanged");
            assert_eq!((n.counters().present, n.counters().present_fb), (0, 1));
        }

        // 4. missing_tex (unknown id or mismatched texture)
        for (tex_id, ops_tex) in [(9999u32, RT), (RT, 9999u32)] {
            let (mut n, mut sub) = setup(&mut arena, &mut w);
            let mut ops = MockPresentOps {
                tex_id: ops_tex,
                ..MockPresentOps::default()
            };
            let out = n.present_layer(&mut sub, &mut ops, tex_id, eligible_check(1));
            assert_eq!(out, PresentOut::Fallback("missing_tex"));
            assert!(!ops.prepared && sub.ev.is_empty());
            assert_eq!((n.counters().present, n.counters().present_fb), (0, 1));
        }

        // 5. prepare refused (pipeline or layer residencySet unavailable)
        {
            let (mut n, mut sub) = setup(&mut arena, &mut w);
            let mut ops = MockPresentOps {
                prepare_ok: false,
                ..MockPresentOps::default()
            };
            let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(1));
            assert_eq!(out, PresentOut::Fallback("prepare"));
            assert!(sub.ev.is_empty());
            assert_eq!((n.counters().present, n.counters().present_fb), (0, 1));
        }

        // 6. open_job refused
        {
            let (mut n, mut sub) = setup(&mut arena, &mut w);
            sub.fail_open = true;
            let mut ops = MockPresentOps::default();
            let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(1));
            assert_eq!(out, PresentOut::Fallback("job"));
            assert!(sub.ev.is_empty());
            assert_eq!((n.counters().present, n.counters().present_fb), (0, 1));
        }

        // 7. encode refused (render pass returned false) -> job dropped, no queue wait/commit
        {
            let (mut n, mut sub) = setup(&mut arena, &mut w);
            let mut ops = MockPresentOps {
                refuse_render: true,
                ..MockPresentOps::default()
            };
            let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(1));
            assert_eq!(out, PresentOut::Fallback("encode"));
            assert_eq!(sub.ev, [Ev::Open, Ev::Drop]);
            assert_eq!(sub.serial, 1);
            assert_eq!((n.counters().present, n.counters().present_fb), (0, 1));
        }

        // 8. pre-check refused before waitForDrawable (M5)
        {
            let (mut n, mut sub) = setup(&mut arena, &mut w);
            let mut ops = MockPresentOps {
                fail_precheck: true,
                ..MockPresentOps::default()
            };
            let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(1));
            assert_eq!(out, PresentOut::Fallback("precheck"));
            assert_eq!(sub.ev, [Ev::Open, Ev::Drop]);
            assert!(
                !sub.ev.contains(&Ev::WaitDrawable),
                "precheck runs before waitForDrawable"
            );
            assert_eq!(sub.serial, 1);
            assert_eq!((n.counters().present, n.counters().present_fb), (0, 1));
        }
    }

    /// M5 commit failure order: on commit Err, S+1 is NOT in awaiting, last_mtl4 advances to S+1,
    /// classic_wait is armed, sub.signal(S+1) runs, no signalDrawable/in_cb_feedback/present,
    /// drawable is dropped unpresented, d12n_present_failed == 1, and retire reports Failed.
    #[test]
    fn commit_failure_signals_next_serial_and_never_freezes_awaiting() {
        let (mut n, mut sub) = device();
        n.present = true;
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        let s1 = ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).expect("group 1");
        assert_eq!(s1, 1);
        sub.ev.clear();

        let mut ops = MockPresentOps {
            fail_commit: Some("commit refused".into()),
            ..MockPresentOps::default()
        };
        let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(s1));
        assert_eq!(out, PresentOut::Failed(2));
        assert_eq!(
            sub.ev,
            [
                Ev::Open,
                Ev::Wait(Wait12::TileGate),
                Ev::Wait(Wait12::LayerCopies),
                Ev::Wait(Wait12::ComputeLane),
                Ev::WaitDrawable,
                Ev::Drop,
                Ev::Signal(2),
            ]
        );
        assert!(!ops.drawable_alive, "drawable dropped unpresented");
        assert!(!ops.feedback_attached, "no in_cb_feedback on Err");
        assert!(!ops.presented, "no drawable.present on Err");
        assert_eq!(n.last_mtl4_serial(), 2);
        assert_eq!(n.take_classic_wait(), Some(2), "classic wait armed for S+1");
        assert_eq!(n.counters().present, 0);
        assert_eq!(n.counters().present_fb, 0);
        assert_eq!(n.counters().present_failed, 1);
        assert!(sub.signalled.contains(&2), "S+1 signalled on queue");

        // Serial 1 feedback arrives -> safe() must reach 2 (S+1 is NOT in awaiting!).
        n.feedback().push(Fb12 {
            serial: 1,
            error: None,
            gpu_start: 0.0,
            gpu_end: 0.001,
        });
        let acts = n.retire(&mut sub, 2);
        assert_eq!(n.safe(2), 2, "failed S+1 not stuck in awaiting");
        assert!(!n.awaiting_feedback());
        assert!(
            acts.iter().any(|a| matches!(
                a,
                Retire12::Failed { serial: 2, msg } if msg == "commit refused"
            )),
            "retire reports Failed for serial 2: {acts:?}"
        );
    }

    /// A failed wait during present_layer commits nothing, keeps pending residency_commit,
    /// drops the job, signals S+1, arms classic_wait, and lets later classic + native work go on.
    #[test]
    fn failed_wait_aborts_present_signals_serial_and_lets_later_work_go_on() {
        let (mut n, mut sub) = device();
        n.present = true;
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        let s1 = ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).expect("group 1");
        assert_eq!(s1, 1);
        n.resident_changed();
        sub.ev.clear();
        sub.fail_wait = Some(Wait12::LayerCopies);

        let mut ops = MockPresentOps::default();
        let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(s1));
        assert_eq!(out, PresentOut::Failed(2));
        assert_eq!(
            sub.ev,
            [
                Ev::Open,
                Ev::Wait(Wait12::TileGate),
                Ev::Wait(Wait12::LayerCopies),
                Ev::ResCommit,
                Ev::Drop,
                Ev::Signal(2),
            ]
        );
        assert!(!ops.feedback_attached && !ops.presented);
        assert_eq!(n.last_mtl4_serial(), 2);
        assert_eq!(n.take_classic_wait(), Some(2));
        assert_eq!(n.counters().present, 0);
        assert_eq!(n.counters().present_failed, 1);
        assert!(sub.signalled.contains(&2));

        n.feedback().push(Fb12 {
            serial: 1,
            error: None,
            gpu_start: 0.0,
            gpu_end: 0.001,
        });
        let acts = n.retire(&mut sub, 2);
        assert_eq!(n.safe(2), 2);
        assert!(!n.awaiting_feedback());
        assert!(
            acts.iter().any(|a| matches!(
                a,
                Retire12::Failed { serial: 2, msg } if msg.contains("LayerCopies")
            )),
            "retire reports which present wait failed: {acts:?}"
        );

        // Next classic batch (serial 3) and next group (serial 4) proceed normally.
        sub.ev.clear();
        sub.classic = true;
        let s4 = ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).expect("group after failed present");
        assert_eq!(s4, 4);
        assert!(sub.ev.contains(&Ev::Classic(3)));
        assert!(sub.ev.contains(&Ev::Wait(Wait12::Serial(3))));
        assert!(sub.ev.contains(&Ev::Commit(4)));
        n.feedback().push(Fb12 {
            serial: 4,
            error: None,
            gpu_start: 0.0,
            gpu_end: 0.001,
        });
        let _ = n.retire(&mut sub, 4);
        assert_eq!(n.safe(4), 4);
        assert!(!n.awaiting_feedback());
    }

    /// Switch off (default): present_layer returns Off without preparing or incrementing
    /// d12n_present_fb, and Execute12 emits the byte-identical Wait12::Serial(s0) trace as today.
    #[test]
    fn switch_off_produces_identical_trace_and_zero_fb_increments() {
        let run = |call_present: bool| {
            let (mut n, mut sub) = device();
            assert!(!n.present, "default off");
            let mut arena = Arena::default();
            let mut w = nw();
            cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
            let s1 = ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).expect("group 1");
            if call_present {
                let mut ops = MockPresentOps::default();
                let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(s1));
                assert_eq!(out, PresentOut::Off);
                assert!(!ops.prepared, "nothing built when switch is off");
            }
            let s2 = ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).expect("group 2");
            assert_eq!((s1, s2), (1, 2));
            (sub.ev, n.counters().clone())
        };
        let (ev_base, c_base) = run(false);
        let (ev_with, c_with) = run(true);
        assert_eq!(ev_with, ev_base, "switch-off trace byte-identical");
        assert_eq!(c_with, c_base, "switch-off counters byte-identical");
        assert_eq!(c_with.present, 0);
        assert_eq!(c_with.present_fb, 0);
        assert_eq!(c_with.present_failed, 0);
        assert_eq!(c_with.present_inline, 0);
        assert!(
            ev_with.contains(&Ev::Wait(Wait12::Serial(0)))
                && ev_with.contains(&Ev::Wait(Wait12::Serial(1))),
            "switch-off preserves Wait12::Serial(s0) even when s0 == last_mtl4: {ev_with:?}"
        );
    }

    /// When the bounded present channel is full (or unavailable), `present_drawable` falls back
    /// inline and `d12n_present_inline` increments.
    #[test]
    fn inline_present_fallback_increments_present_inline_counter() {
        let (mut n, mut sub) = device();
        n.present = true;
        let mut arena = Arena::default();
        let mut w = nw();
        cl(&mut n, &mut arena, &mut w, L1, 1, ALLOC, &gfx_list(PSO));
        let s1 = ex(&mut n, &mut sub, &mut w, &[(L1, 1)]).expect("group 1");
        sub.ev.clear();

        let mut ops = MockPresentOps {
            force_inline: true,
            ..MockPresentOps::default()
        };
        let out = n.present_layer(&mut sub, &mut ops, RT, eligible_check(s1));
        assert_eq!(out, PresentOut::Committed(2));
        assert!(ops.feedback_attached && ops.presented);
        assert_eq!(
            sub.ev,
            [
                Ev::Open,
                Ev::Wait(Wait12::TileGate),
                Ev::Wait(Wait12::LayerCopies),
                Ev::Wait(Wait12::ComputeLane),
                Ev::WaitDrawable,
                Ev::CommitPresent(2),
                Ev::SignalDrawable,
                Ev::InCbFeedback,
                Ev::DrawablePresent,
            ]
        );
        assert_eq!(n.counters().present, 1);
        assert_eq!(n.counters().present_inline, 1);
        assert_eq!(n.counters().present_fb, 0);
        assert_eq!(n.counters().present_failed, 0);
        assert!(
            n.counters().line().contains(
                "d12n_present=1 d12n_present_fb=0 d12n_present_failed=0 d12n_present_inline=1"
            ),
            "{}",
            n.counters().line()
        );
    }

    /// `PresentQueue`: runs on a serial thread named `vmm-mtl4-present`, enforces FIFO ordering,
    /// rejects items non-blockingly when the bounded channel is full, and drains + joins on drop.
    #[test]
    fn present_queue_runs_fifo_bounds_backlog_and_joins_on_drop() {
        use std::sync::{Condvar, Mutex};

        let gate = Arc::new((Mutex::new(true), Condvar::new()));
        let started = Arc::new((Mutex::new(false), Condvar::new()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let thread_name = Arc::new(Mutex::new(None::<String>));

        let (g, st, sn, tn) = (
            gate.clone(),
            started.clone(),
            seen.clone(),
            thread_name.clone(),
        );
        let q = PresentQueue::spawn(2, move |v: u32| {
            if v == 1 {
                *tn.lock().unwrap() = std::thread::current().name().map(str::to_owned);
                *st.0.lock().unwrap() = true;
                st.1.notify_all();
                let mut hold = g.0.lock().unwrap();
                while *hold {
                    hold = g.1.wait(hold).unwrap();
                }
            }
            sn.lock().unwrap().push(v);
        })
        .expect("spawn vmm-mtl4-present");

        assert_eq!(q.try_send(1), Ok(()));
        {
            let s = started.0.lock().unwrap();
            let (s, timeout) = started
                .1
                .wait_timeout_while(s, Duration::from_secs(5), |&mut flag| !flag)
                .unwrap();
            assert!(!timeout.timed_out() && *s, "worker started item 1");
        }
        // Worker is blocked inside item 1; 2 slots fit items 2 and 3, item 4 overflows inline.
        assert_eq!(q.try_send(2), Ok(()));
        assert_eq!(q.try_send(3), Ok(()));
        assert_eq!(
            q.try_send(4),
            Err(4),
            "full channel returns item non-blocking"
        );

        *gate.0.lock().unwrap() = false;
        gate.1.notify_all();
        drop(q);

        assert_eq!(
            thread_name.lock().unwrap().as_deref(),
            Some("vmm-mtl4-present")
        );
        assert_eq!(*seen.lock().unwrap(), vec![1, 2, 3]);
    }
}
