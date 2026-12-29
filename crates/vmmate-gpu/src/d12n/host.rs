//! Native12: the executor side of native D3D12 lists (docs/designs/d3d12-mtl4.md
//! §5.3, §5.9, §13 H2-H4, M1-M3, L3; decisions in the lane's s3a-design.md).
//!
//! It owns [`Reg12`], the closed-list table, allocator epochs, root layouts, Pso12 build slots,
//! the commit-feedback queue, the keepalives and the counters, and handles the 1.39 Ext records as
//! plain methods. Everything Metal-specific goes through two traits: [`Enc12`] (one list's calls)
//! and [`Submit12`] (the queue side: classic commit, transient jobs, waits, the group commit,
//! signals, residency), so the CPU tests drive it with the mock. Single-threaded (S3a, WORKERS=0):
//! the executor thread calls every method.
//!
//! - **ListClosed** stores (generation, alloc, record count, arena ranges); the ranges are
//!   checked with the decoder's rule. **Execute12** encodes each live list at that point, every
//!   time (H3: a transient job per Execute12, never a recommit). A reference whose generation is
//!   not the list's latest ListClosed (or whose allocator was reset since) is stale: dropped,
//!   counted, logged once.
//! - **PSO readiness** (M3) is settled before any queue-side call: a pass over each live list's
//!   records waits (one deadline per Execute12, [`PSO_BUDGET`]) for the Pso12 builds it binds and
//!   applies the compute/mesh gates, so no wait happens inside a Submit12 call.
//! - **M1 order** per Execute12: commit the open classic batch (serial S0), take S = serial + 1,
//!   wait on the CPU (bounded) for S0, the tile gate, the layer copies and lane 1, commit
//!   residency when dirty, and commit the group with feedback (whose completion handler advances
//!   the gate and executor serials in order). A group whose wait times out or whose commit fails
//!   advances S on the CPU anyway, so no later wait stalls on an unsignalled serial. The classic
//!   side's next batch holds on the CPU for S via `encode_wait_timeout`
//!   ([`Native12::take_classic_wait`]).
//! - **Completion** of a group needs both the event at S and S's commit feedback: if a classic
//!   batch's bounded gate wait expired, its later serial can signal the event past a group still
//!   running. Reg12 reaps, residency removals and keepalive drops use the safe completed value
//!   (the event, capped below the lowest group serial without feedback).
//! - **Replay fallback** (M2/M3): the producer
//!   decides before Execute12 from words this side stores in its memory ([`Ack12`]): each
//!   Pso12's state ([`verdict::pso`], published once its build is ready or refused) and each
//!   list's verdict ([`verdict::list`]). A `ListClosed` with `list_flags::CHECK` is a dry run
//!   ([`super::check`]): the list is scanned and encoded against an encoder that makes no Metal
//!   call, the verdict is stored, and the producer replays that close. A list an Execute12 still
//!   cannot commit (a Metal refusal, a content change since its check) stores FAILED, so the
//!   producer replays it from then on; that one execution is lost (d12n_lost{cause}, logged once
//!   per cause), the lists after it in the group are kept in order.
//! - **AllocReset**: encode happens at Execute12 and nothing reads arena bytes later,
//!   so the allocator's lists are dropped and the ack stored at once (through [`Ack12`]).
//! - **Feedback** arrives on a Metal thread into [`FbQueue`];
//!   [`Native12::retire`] turns it into [`Retire12`] actions. A serial whose GPU work failed is
//!   CPU-signalled only once every earlier serial completed (the shared event is monotonic).
//! - **Residency**: every Reg12 buffer, texture and descriptor heap is added to
//!   the device set at insert and removed at its reap; the set is committed when dirty before
//!   each group commit.
//! - **H4**: [`Native12::switch_buffer`] runs between jobs only (it takes &mut self, so no job
//!   is open) and moves the buffer's VA placement to the new storage.

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt::Display;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vmmate_d3d12::rootpack::{Packed, PackedKind, PackedRange, RootPack, stage_mask};
use vmmate_d3d12::rootsig::{RangeKind, StaticSampler, ViewKind};
use vmmate_gpucmd::cmd::{
    ArenaRange, ListRef, Pso12Desc, RootParam12, RootRange12, StaticSampler12, arena_range_ok,
    limits, list_flags, root_sig12_ok, verdict,
};
use vmmate_gpucmd::cmd12::{Cmd12, Limits};

use super::ahead::{Ahead12, AheadClaim, Cfg12, Done12, EXEC_WAIT, Take, Workers12};
use super::barrier::BarrierMode;
use super::check::{Null12, NullPages};
use super::enc::{
    Backend12, ColorAtt, Enc12, LoadAction, PassDesc, Prim, Stages, StoreAction, Sub, Visibility,
};
use super::list::{
    Cause, Cmds, Hooks12, ListFail, ListOut, NoHooks, RawRanges, Scan, Stats12, encode_scanned,
    suspend::{self, ChainJobs, Ends, Link, PassShape},
};
use super::reg::{Buf12, Kernels12, Layout12, Obj12, PsoEntry12, Reg12, RootSig12, RootSlot, key};
use super::root::{DataPages, RecordPages};
use crate::IdMap;
use crate::prewarm::BuildSlot;

/// Why an Ext record was refused (the executor answers ExecError::BadValue).
pub(crate) type Bad12 = &'static str;

/// How long one Execute12 waits for its lists' Pso12 builds (M3, a backstop: the producer
/// replays lists whose pipelines are not ready) before losing them.
pub(crate) const PSO_BUDGET: Duration = Duration::from_secs(2);

/// Lists whose close an AllocReset dropped, kept with their words for a late Execute12.
const DROPPED_MAX: usize = 4096;

/// What the MTL4 queue waits for before a group (M1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wait12 {
    /// The executor event at this (committed or signalled) serial.
    Serial(u64),
    /// The tile gate event's last value (the vmmate-tiles thread always advances it).
    TileGate,
    /// The layer-copy event's last value.
    LayerCopies,
    /// The async-compute lane's highest value a direct-queue `LaneWait` named (a D3D12 queue
    /// Wait on a compute queue's fence: the classic batch carries it, the MTL4 queue needs it
    /// too) and, for an Execute12 inside a lane-1 bracket (a COMPUTE queue's lists with async
    /// lanes), lane 1's last committed value: the group runs after that queue's
    /// earlier work. The executor decides which from its current lane.
    ComputeLane,
}

/// A resource the device residency set holds for D3D12 work.
pub(crate) enum Resid12<'a, B: Backend12> {
    Buffer(&'a B::Buffer),
    Texture(&'a B::Texture),
    /// A descriptor heap: the executor adds that heap's own residency set (dheap.rs) to the
    /// MTL4 queue.
    Heap(u32),
}

/// One group commit's feedback (MTL4 commitFeedback).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Fb12 {
    pub serial: u64,
    pub error: Option<String>,
    pub gpu_start: f64,
    pub gpu_end: f64,
}

/// Where commit feedback lands: filled on a Metal thread, drained by [`Native12::retire`].
#[derive(Clone, Default)]
pub(crate) struct FbQueue(Arc<Mutex<Vec<Fb12>>>);

impl FbQueue {
    /// Holds the lock only to push and never panics (a Metal thread calls it).
    pub(crate) fn push(&self, fb: Fb12) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(fb);
    }

    fn drain(&self) -> Vec<Fb12> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// What the executor does for retired MTL4 commits.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Retire12 {
    /// cb_budget.finished(serial, gpu_s).
    Finished { serial: u64, gpu_s: f64 },
    /// note_cb_failed(serial, msg) and the hang latch.
    Failed { serial: u64, msg: String },
    /// Advances `completed` past a serial whose GPU work failed, once every earlier serial
    /// completed.
    CpuSignal(u64),
}

/// One encode step the queue side runs on a job's encoder and data pages.
pub(crate) trait Encode12<B: Backend12> {
    type Out;
    fn run<E: Enc12<B = B>, P: DataPages>(
        &mut self,
        enc: &mut E,
        pages: &mut RecordPages<P>,
    ) -> Self::Out;
}

/// The queue side of native lists, implemented by the executor (S3b glue) and recorded by the
/// tests' mock. No method may wait on the CPU for the GPU.
pub(crate) trait Submit12 {
    type B: Backend12;
    /// A transient job: an MTL4 allocator, its command buffers and data pages (H3).
    type Job: 'static;
    /// A position in a job ([`Submit12::job_mark`]).
    type Mark: Copy;

    /// Commits the open classic batch; returns the last committed serial (S0).
    fn commit_classic(&mut self) -> u64;
    /// Takes the next executor serial for an MTL4 group.
    fn next_serial(&mut self) -> u64;
    /// A job from the pool. Its data pages are in the device residency set before any list is
    /// encoded into it (the implementation adds every page it hands out). A committed job is
    /// recycled only once [`Submit12::retired`] passed its serial, never on the raw event value.
    fn open_job(&mut self) -> Result<Self::Job, String>;
    /// Runs `f` on the job's encoder and data pages.
    fn encode<F: Encode12<Self::B>>(&mut self, job: &mut Self::Job, f: &mut F) -> F::Out;
    /// The job's command buffers so far (and its encode error state).
    fn job_mark(&self, job: &Self::Job) -> Self::Mark;
    /// Whether Metal refused something while the list after `mark` encoded (an error the list
    /// encoder did not see): that list is dropped like a refused one.
    fn job_failed_since(&self, job: &Self::Job, mark: Self::Mark) -> bool;
    /// Drops the command buffers ended after `mark` uncommitted (a refused list's), and any
    /// encode error raised after it. False: they could not be dropped (no command-buffer
    /// boundary at `mark`), so the job is never committed.
    fn job_discard(&mut self, job: &mut Self::Job, mark: Self::Mark) -> bool;
    /// A job with nothing to commit goes back to the pool.
    fn drop_job(&mut self, job: Self::Job);
    /// The job holds command buffers to commit.
    fn job_used(&self, job: &Self::Job) -> bool;
    /// Starts the shared limit for the [`Self::wait`] calls of one native group or present.
    fn start_waits(&mut self);
    /// Waits on the CPU (bounded by the shared limit) for `w` before the next group or present.
    /// Returns `false` when the event did not reach its value in time.
    #[must_use]
    fn wait(&mut self, w: Wait12) -> bool;
    /// Commits the jobs' command buffers, in order, in one group with feedback into `fb`; the
    /// completion handler advances the gate and executor serials in order. Each job holds buffers:
    /// the group's own and the ones workers encoded ahead. On Err nothing was committed and no
    /// feedback will be pushed for `serial`; the jobs go back to the pool either way.
    fn commit_group(
        &mut self,
        jobs: Vec<Self::Job>,
        serial: u64,
        fb: &FbQueue,
    ) -> Result<(), String>;
    /// Signals `serial` for a group or present that was not committed (wait timed out or commit
    /// refused).
    fn signal(&mut self, serial: u64);
    /// Adds `r` to (or removes it from) the device residency set.
    fn residency(&mut self, r: Resid12<'_, Self::B>, add: bool);
    /// Commits the device residency set.
    fn residency_commit(&mut self);
    /// Every MTL4 group up to `safe` completed with its feedback (from [`Native12::retire`]): the
    /// pool may recycle jobs committed at or below it.
    fn retired(&mut self, safe: u64);
}

/// Stores a u64 in producer memory: an AllocReset acknowledgement, a list's verdict or a Pso12's
/// state.
pub(crate) trait Ack12 {
    /// `value` (u64, Release) at producer address `addr` (non-zero, 8-aligned).
    fn store(&mut self, addr: u64, value: u64);
}

/// The producer's memory in this process, written through the raw address.
pub(crate) struct RawAck(());

impl RawAck {
    /// # Safety
    /// Every non-zero, 8-aligned ack address an AllocReset names is a u64 in producer memory
    /// mapped in this process for the device's lifetime (the in-process producer:
    /// !foreign_producer).
    pub(crate) unsafe fn new() -> RawAck {
        RawAck(())
    }
}

impl Ack12 for RawAck {
    /// Ignores a zero or misaligned address.
    fn store(&mut self, addr: u64, value: u64) {
        if addr == 0 || !addr.is_multiple_of(8) {
            return;
        }
        let Ok(addr) = usize::try_from(addr) else {
            return;
        };
        let p = std::ptr::with_exposed_provenance::<AtomicU64>(addr);
        // SAFETY: RawAck::new's contract for a non-zero, 8-aligned address (checked above).
        unsafe { (*p).store(value, Ordering::Release) }
    }
}

/// A list's latest ListClosed.
struct Closed12<B: Backend12> {
    generation: u32,
    alloc: u32,
    n_cmds: u32,
    /// Where its verdict goes (0: none).
    word: u64,
    ranges: Vec<(u64, u32)>,
    /// Queued for a worker (S3b).
    claim: Option<Arc<AheadClaim<B>>>,
    /// Whether its last pass suspends ([`Native12::ends_suspending`], read once).
    suspends: Option<bool>,
}

/// An AllocReset whose ack waits for workers that still read the allocator's arena.
struct Deferred12<B: Backend12> {
    alloc: u32,
    /// (ack, epoch, claims at its reset) in order.
    acks: Vec<(u64, u64, usize)>,
    claims: Vec<Arc<AheadClaim<B>>>,
}

/// The compute and mesh gates (fixed per device; workers get a copy).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Gates {
    pub(crate) compute: bool,
    pub(crate) mesh: bool,
}

impl Gates {
    /// Whether this side refuses to draw with Pso12 entry `p` (its kind is off).
    pub(crate) fn gated<B: Backend12>(self, p: &PsoEntry12<B>) -> bool {
        (p.kind == 1 && !self.compute) || (p.kind == 2 && (!self.mesh || p.amp))
    }
}

/// The data-independent fallback causes of a list (the scan's first walk).
pub(crate) fn scan_causes(cmds: &mut RawRanges) -> Result<Scan, ListFail> {
    let mut scan = Scan::default();
    cmds.each(&mut |c| match scan.record(c) {
        Some(cause) => Err(ListFail::Fallback(cause)),
        None => Ok(()),
    })?;
    Ok(scan)
}

/// The scan's second walk: every Pso12 the list binds passes the gates and is built by
/// `deadline`; and whether it had to wait.
pub(crate) fn psos_ready<B: Backend12>(
    reg: &Reg12<B>,
    gates: Gates,
    cmds: &mut RawRanges,
    deadline: Instant,
) -> (Result<(), ListFail>, bool) {
    let mut waited = false;
    let r = cmds.each(&mut |c| {
        let Cmd12::SetPso { pso } = *c else {
            return Ok(());
        };
        let Some(o) = reg.get(pso) else {
            return Ok(());
        };
        let Obj12::Pso(p) = &*o else {
            return Ok(());
        };
        if gates.gated(p) {
            return Err(ListFail::Fallback(Cause::PsoKind));
        }
        if p.slot.get().is_none() {
            waited = true;
        }
        match p
            .slot
            .wait_for(deadline.saturating_duration_since(Instant::now()))
        {
            None => Err(ListFail::PsoNotReady(pso)),
            Some(Err(_)) => Err(ListFail::PsoFailed(pso)),
            Some(Ok(_)) => Ok(()),
        }
    });
    (r, waited)
}

/// The native-list counters (with the merged per-list [`Stats12`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counters12 {
    /// Lists encoded into committed groups (d12n_native).
    pub native: u64,
    /// Their Cmd12 records.
    pub records: u64,
    /// MTL4 groups committed.
    pub groups: u64,
    /// Execute12 references to a stale or unknown list (d12n_stale).
    pub stale: u64,
    /// Classic to MTL4 changes and back (d12n_switch).
    pub switch: u64,
    /// Lists that had to wait for a Pso12 build (d12n_pso_wait).
    pub pso_wait: u64,
    /// Groups that failed: refused at commit or failed on the GPU.
    pub failed: u64,
    /// Classic batches whose bounded wait for an MTL4 serial could not be encoded.
    pub gate_timeouts: u64,
    /// Groups a later serial passed on the event while the gate event (MTL4 groups only) was
    /// still below them: a classic gate wait that expired on the GPU (d12n_gate_expired).
    pub gate_expired: u64,
    /// Lists checked (d12n_checks), and those that failed, by cause (d12n_check_fail{cause}).
    pub checks: u64,
    pub check_fail: BTreeMap<&'static str, u64>,
    /// Executions of a list that committed nothing of it, by cause (d12n_lost{cause}): the
    /// producer replays the list from then on. 0 in the steady state.
    pub lost: BTreeMap<&'static str, u64>,
    /// The lists of committed groups.
    pub stats: Stats12,
    /// S3b: lists committed from a worker's encode (d12n_early), lists Execute12 took from the
    /// queue before a worker started them or past the wait (d12n_stolen), executions of a list
    /// taken before (d12n_reencode), worker encodes thrown away (d12n_wasted: the Reg12 version
    /// or the stamp policy moved, or the job type did not match), the time Execute12 waited for
    /// workers (d12n_exec_wait_us) and allocator resets whose ack waited (d12n_deferred_acks).
    pub early: u64,
    pub stolen: u64,
    pub reencode: u64,
    pub wasted: u64,
    pub exec_wait_us: u64,
    pub deferred_acks: u64,
    /// Windows that paused encode-ahead (d12n_ahead_paused).
    pub ahead_paused: u64,
    /// Closes that found the live-claim cap full (d12n_ahead_full): the oldest encoded claim
    /// was dropped for it, or, with none encoded, the close encodes at Execute12.
    pub ahead_full: u64,
    /// S6: Execute12 records that joined the one held before them on the same queue (one MTL4
    /// group fewer each; d12n_coalesced).
    pub coalesced: u64,
    /// Activations of the native D3D12 side while TB2 speculation had live state
    /// (open memoryless/speculated attachments or transient/purged textures; d12n_spec_late).
    pub spec_late: u64,
    /// PQ1: in-CB layer presents committed on the MTL4 queue (d12n_present).
    pub present: u64,
    /// PQ1: in-CB layer presents that fell back to the classic queue while the switch was on
    /// (d12n_present_fb).
    pub present_fb: u64,
    /// PQ1: MTL4 layer presents whose commit failed (d12n_present_failed).
    pub present_failed: u64,
    /// PQ1: MTL4 layer presents that fell back to inline `[drawable present]` on the executor
    /// thread because the `vmm-mtl4-present` backlog was full or unavailable
    /// (d12n_present_inline).
    pub present_inline: u64,
}

impl Counters12 {
    /// The d3d12-mtl4 log line.
    pub(crate) fn line(&self) -> String {
        let mut s = format!(
            "d3d12-mtl4: d12n_native={} d12n_records={} d12n_groups={} d12n_stale={}",
            self.native, self.records, self.groups, self.stale
        );
        s.push_str(&format!(
            " d12n_switch={} d12n_pso_wait={} d12n_failed={} d12n_gate_timeout={}",
            self.switch, self.pso_wait, self.failed, self.gate_timeouts
        ));
        s.push_str(&format!(" d12n_gate_expired={}", self.gate_expired));
        s.push_str(&format!(" d12n_checks={}", self.checks));
        s.push_str(&format!(
            " d12n_early={} d12n_stolen={} d12n_reencode={} d12n_wasted={} d12n_exec_wait_us={} d12n_deferred_acks={}",
            self.early, self.stolen, self.reencode, self.wasted, self.exec_wait_us, self.deferred_acks
        ));
        s.push_str(&format!(
            " d12n_ahead_paused={} d12n_ahead_full={}",
            self.ahead_paused, self.ahead_full
        ));
        let st = &self.stats;
        s.push_str(&format!(
            " d12n_coalesced={} d12n_qbar={} d12n_ebar={} d12n_bar_elided={}",
            self.coalesced, st.queue_barriers, st.encoder_barriers, st.bar_elided
        ));
        s.push_str(&format!(
            " d12n_unmapped_va={} d12n_spec_late={} d12n_unbounded_clamped={}",
            st.unmapped_va,
            self.spec_late,
            super::pso::UNBOUNDED_CLAMPED.load(Ordering::Relaxed)
        ));
        s.push_str(&format!(
            " d12n_present={} d12n_present_fb={} d12n_present_failed={} d12n_present_inline={}",
            self.present, self.present_fb, self.present_failed, self.present_inline
        ));
        for (cause, n) in &self.check_fail {
            s.push_str(&format!(" d12n_check_fail{{{cause}}}={n}"));
        }
        for (cause, n) in &self.lost {
            s.push_str(&format!(" d12n_lost{{{cause}}}={n}"));
        }
        s
    }
}

/// The d12n_lost / d12n_check_fail cause of a list the encoder refused.
fn fail_name(f: &ListFail) -> &'static str {
    match f {
        ListFail::Missing(_) => "missing_id",
        ListFail::Malformed(_) => "malformed",
        ListFail::Decode(_) => "decode",
        ListFail::Metal(_) => "metal",
        ListFail::Fallback(c) => c.name(),
        ListFail::PsoNotReady(_) => "pso_timeout",
        ListFail::PsoFailed(_) => "pso_failed",
    }
}

/// What the device residency set holds for an entry.
fn resid_of<B: Backend12>(id: u32, o: &Obj12<B>) -> Option<Resid12<'_, B>> {
    match o {
        Obj12::Buffer(b) => Some(Resid12::Buffer(&b.buf)),
        Obj12::Texture(t) => Some(Resid12::Texture(&t.tex)),
        Obj12::Heap(_) => Some(Resid12::Heap(id)),
        _ => None,
    }
}

/// A RootSig12 record as the producer's RootPack, field for field (the producer built the record
/// from it: vmmate-d3d d12lists::root_sig_records). Refused when the decoder's rule fails, the
/// record size is not 8-aligned, or a parameter's 8-byte slots pass the record.
pub(crate) fn root_pack(
    flags: u32,
    size: u32,
    params: &[RootParam12],
    ranges: &[RootRange12],
    samplers: &[StaticSampler12],
) -> Result<RootPack, Bad12> {
    let n_ranges = u32::try_from(ranges.len()).map_err(|_| "root ranges")?;
    if params.len() > limits::ROOT_PARAMS as usize
        || !size.is_multiple_of(8)
        || !root_sig12_ok(
            size,
            n_ranges,
            params.iter().copied(),
            ranges.iter().copied(),
            samplers.iter().copied(),
        )
    {
        return Err("root signature");
    }
    let params = params
        .iter()
        .map(|p| {
            let (kind, bytes) = match p.kind {
                0 => (
                    PackedKind::Constants {
                        reg: p.reg,
                        space: p.space,
                        num: p.num,
                    },
                    p.num
                        .checked_mul(4)
                        .and_then(|b| b.checked_next_multiple_of(8))
                        .ok_or("root constants")?,
                ),
                1..=3 => (
                    PackedKind::View {
                        kind: [ViewKind::Cbv, ViewKind::Srv, ViewKind::Uav][p.kind as usize - 1],
                        reg: p.reg,
                        space: p.space,
                    },
                    8,
                ),
                _ => (
                    PackedKind::Table {
                        first: p.first,
                        count: p.num,
                    },
                    8,
                ),
            };
            if p.offset.checked_add(bytes).is_none_or(|end| end > size) {
                return Err("root parameter past the record");
            }
            Ok(Packed {
                kind,
                offset: p.offset,
                bytes,
                visibility: p.visibility,
                stages: stage_mask(p.visibility),
            })
        })
        .collect::<Result<Vec<_>, Bad12>>()?;
    let ranges = ranges
        .iter()
        .map(|g| {
            Some(PackedRange {
                kind: RangeKind::from_raw(g.class)?,
                base: g.base,
                count: g.count,
                space: g.space,
                table_offset: g.table_offset,
                flags: g.flags,
            })
        })
        .collect::<Option<Vec<_>>>()
        .ok_or("root range class")?;
    let samplers = samplers
        .iter()
        .map(|s| StaticSampler {
            filter: s.filter,
            address: [s.address_u, s.address_v, s.address_w],
            mip_lod_bias: s.mip_lod_bias.to_bits(),
            max_anisotropy: s.max_anisotropy,
            comparison: s.comparison,
            border: s.border_color,
            min_lod: s.min_lod.to_bits(),
            max_lod: s.max_lod.to_bits(),
            reg: s.reg,
            space: s.space,
            visibility: s.visibility,
            flags: 0,
        })
        .collect();
    Ok(RootPack {
        flags,
        size,
        params,
        ranges,
        samplers,
    })
}

/// The list encoder's view of a root signature (the record layout RootRec matches).
fn reg_sig(p: &RootPack) -> RootSig12 {
    RootSig12 {
        len: p.size,
        params: p
            .params
            .iter()
            .map(|q| match q.kind {
                PackedKind::Constants { num, .. } => RootSlot::Consts {
                    offset: q.offset,
                    num,
                },
                PackedKind::View { .. } => RootSlot::View { offset: q.offset },
                PackedKind::Table { .. } => RootSlot::Table { offset: q.offset },
            })
            .collect(),
    }
}

/// One list's encode on a job (its PSOs are ready: settled before the job was opened), with
/// its chain's link and the suspended pass's shape.
pub(crate) struct EncodeOne<'h, B: Backend12, H: Hooks12> {
    pub(crate) reg: &'h Reg12<B>,
    pub(crate) cmds: &'h mut RawRanges,
    pub(crate) scan: Scan,
    pub(crate) hooks: &'h mut H,
    pub(crate) mode: BarrierMode,
    pub(crate) link: Link,
    pub(crate) shape: &'h mut Option<PassShape>,
}

impl<B: Backend12, H: Hooks12> Encode12<B> for EncodeOne<'_, B, H> {
    type Out = Result<ListOut<B>, ListFail>;

    fn run<E: Enc12<B = B>, P: DataPages>(
        &mut self,
        enc: &mut E,
        pages: &mut RecordPages<P>,
    ) -> Self::Out {
        encode_scanned(
            self.reg, self.cmds, self.scan, self.link, self.shape, enc, pages, self.hooks,
            self.mode,
        )
    }
}

/// A live list of an Execute12, scanned (or encoded ahead: `ahead`).
struct Live12<B: Backend12> {
    r: ListRef,
    n_cmds: u32,
    word: u64,
    cmds: RawRanges,
    scan: Scan,
    ahead: Option<Done12<B>>,
}

/// One chain of an Execute12 group on the group's job ([`suspend::encode_chain`]): its members
/// encode one after another into the job, the group commits them together, and a failed chain
/// is cut off the job at its first member's mark.
struct ChainOnJob<'a, S: Submit12, H: Hooks12> {
    sub: &'a mut S,
    job: &'a mut S::Job,
    reg: &'a Reg12<S::B>,
    members: &'a mut [Live12<S::B>],
    hooks: &'a mut H,
    mode: BarrierMode,
    start: Option<S::Mark>,
    /// The work the hooks had noted before the chain (the cut gives the rest back).
    work: u64,
    /// The cut failed: the job is never committed.
    poisoned: bool,
}

impl<S: Submit12, H: Hooks12> ChainJobs<S::B> for ChainOnJob<'_, S, H> {
    fn encode(
        &mut self,
        i: usize,
        link: Link,
        shape: &mut Option<PassShape>,
    ) -> Result<ListOut<S::B>, ListFail> {
        let mark = self.sub.job_mark(self.job);
        if i == 0 {
            self.start = Some(mark);
            self.work = self.hooks.work();
        }
        let m = &mut self.members[i];
        let mut one = EncodeOne {
            reg: self.reg,
            cmds: &mut m.cmds,
            scan: m.scan,
            hooks: &mut *self.hooks,
            mode: self.mode,
            link,
            shape,
        };
        match self.sub.encode(self.job, &mut one) {
            Ok(_) if self.sub.job_failed_since(self.job, mark) => {
                Err(ListFail::Metal("refused while the list encoded"))
            }
            out => out,
        }
    }

    /// The group's commit carries the chain (one job, one `commit:count:`).
    fn commit(&mut self, _outs: &[ListOut<S::B>]) -> Result<(), String> {
        Ok(())
    }

    fn discard(&mut self, i: usize) {
        if i == 0
            && let Some(mark) = self.start
        {
            self.poisoned |= !self.sub.job_discard(self.job, mark);
            self.hooks.cut_work(self.work);
        }
    }
}

/// What the chains encoded into one job of an Execute12 bring to its commit.
struct OnJob12<B: Backend12> {
    keep: Vec<Arc<Obj12<B>>>,
    stats: Stats12,
    done: Vec<(ListRef, u64)>,
    records: u64,
    /// Counter heap entries its lists take.
    stamps: u32,
}

impl<B: Backend12> Default for OnJob12<B> {
    fn default() -> Self {
        OnJob12 {
            keep: Vec::new(),
            stats: Stats12::default(),
            done: Vec::new(),
            records: 0,
            stamps: 0,
        }
    }
}

/// See the module docs.
pub(crate) struct Native12<B: Backend12> {
    reg: Arc<Reg12<B>>,
    lists: IdMap<Closed12<B>>,
    /// The encode-ahead workers (S3b; None: every list encodes at Execute12).
    workers: Option<Workers12<B>>,
    /// Lists with fewer records encode at Execute12 (`ahead::AHEAD_MIN`).
    pub(crate) ahead_min: u32,
    /// Cancelled claims of closes no longer in `lists` whose worker may still read the arena:
    /// (allocator, claim).
    reading: Vec<(u32, Arc<AheadClaim<B>>)>,
    /// Every claim made, oldest first, until it is seen no longer live (pruned at each close,
    /// so it never holds more than the cap).
    live: VecDeque<Arc<AheadClaim<B>>>,
    /// AllocReset acks waiting for those workers.
    deferred: Vec<Deferred12<B>>,
    /// Encode-ahead outcomes in this window (all, thrown away or stolen) and the closes left
    /// in a pause ([`Native12::note_outcome`]).
    window: (u32, u32),
    paused: u32,
    /// The command-buffer budget the workers split by (0: none; [`Native12::set_budget`]).
    budget: Arc<AtomicU64>,
    /// Allocator id to its latest AllocReset epoch.
    allocs: IdMap<u64>,
    roots: IdMap<Layout12>,
    /// The largest id created: the arena reader's id limit (every id a list names was created by
    /// an earlier record).
    max_id: u32,
    mode: BarrierMode,
    /// The M3 wait for the Pso12 builds of one Execute12's lists (one deadline for all of them,
    /// so the executor thread stalls at most this long per Execute12).
    pub(crate) pso_budget: Duration,
    /// Compute Pso12s (kind 1) encode natively. Evidence: the lane lead's report of the s3mtl
    /// adapter probe, where a classic compute pipeline dispatches through an argument table on an
    /// MTL4 compute encoder and passes under Metal validation. False: their lists are skipped as
    /// pso_kind. The env kill switch is wired in phase B.
    pub(crate) compute: bool,
    /// Mesh Pso12s (kind 2) without an amplification stage encode natively (the lane lead's GPU
    /// probes of 26 Nov: classic mesh pipelines draw on MTL4 encoders). False, or a PSO with an
    /// amplification stage: their lists are skipped as pso_kind.
    pub(crate) mesh: bool,
    /// Timestamp entries in each job's counter heap (0: jobs get none, timestamps replay): what
    /// a check's dry run may use (S5 glue item 2, set by the executor).
    pub(crate) stamps: u32,
    /// PQ1 (`VMMATE_D3D12_MTL4_PRESENT=1`, default off): present eligible in-CB layer frames on
    /// the MTL4 queue and skip `Wait12::Serial(s0)` when `s0 == last_mtl4`.
    pub(crate) present: bool,
    /// Pso12s whose state word waits for their build: (id, word).
    pending_pso: Vec<(u32, u64)>,
    /// Pending Pso12s destroyed since the last publish: their words get the terminal state.
    dead_pso: Vec<(u32, u64)>,
    /// Native lists are off (the cause): every check fails and every execution is lost.
    off: Option<&'static str>,
    /// The producer's device word (`ListClosed::device`; 0: none yet) and whether `off` was
    /// stored there.
    device_word: u64,
    off_stored: bool,
    /// Lists whose close an AllocReset dropped: (generation, word), for a stale Execute12.
    dropped: IdMap<(u32, u64)>,
    /// Entries destroyed or switched away, (epoch, id, entry): residency removal and root
    /// layouts at their reap.
    doomed: Vec<(u64, u32, Arc<Obj12<B>>)>,
    /// (id, entry address) of every `doomed` entry (the double-Destroy check).
    doomed_keys: HashSet<(u32, usize)>,
    resid_dirty: bool,
    fb: FbQueue,
    /// Committed groups whose feedback has not arrived: until it does, nothing at or past the
    /// lowest of them counts as complete.
    awaiting: BTreeSet<u64>,
    /// What each committed group's lists reach, dropped once the group is safely complete.
    keeps: VecDeque<(u64, Vec<Arc<Obj12<B>>>)>,
    /// Groups the queue refused at commit (signalled on the queue, reported at the next retire).
    refused: Vec<(u64, String)>,
    /// GPU-failed group serials not CPU-signalled yet, ascending.
    failed: Vec<u64>,
    last_mtl4: u64,
    classic_wait: bool,
    counters: Counters12,
    logged: HashSet<&'static str>,
}

impl<B: Backend12> Native12<B> {
    /// `dummy`: the zeroed buffer for unmapped VAs (L4), made resident here.
    pub(crate) fn new<S: Submit12<B = B>>(sub: &mut S, dummy: Buf12<B>, mode: BarrierMode) -> Self {
        sub.residency(Resid12::Buffer(&dummy.buf), true);
        Native12 {
            reg: Arc::new(Reg12::new(dummy)),
            lists: IdMap::default(),
            workers: None,
            ahead_min: super::ahead::AHEAD_MIN,
            reading: Vec::new(),
            live: VecDeque::new(),
            deferred: Vec::new(),
            window: (0, 0),
            paused: 0,
            budget: Arc::new(AtomicU64::new(0)),
            allocs: IdMap::default(),
            roots: IdMap::default(),
            max_id: 0,
            mode,
            pso_budget: PSO_BUDGET,
            compute: true,
            mesh: true,
            stamps: 0,
            present: false,
            pending_pso: Vec::new(),
            dead_pso: Vec::new(),
            off: None,
            device_word: 0,
            off_stored: false,
            dropped: IdMap::default(),
            doomed: Vec::new(),
            doomed_keys: HashSet::new(),
            resid_dirty: true,
            fb: FbQueue::default(),
            awaiting: BTreeSet::new(),
            keeps: VecDeque::new(),
            refused: Vec::new(),
            failed: Vec::new(),
            last_mtl4: 0,
            classic_wait: false,
            counters: Counters12::default(),
            logged: HashSet::new(),
        }
    }

    pub(crate) fn reg(&self) -> &Reg12<B> {
        &self.reg
    }

    /// Whether list `r` has a suspending pass (an Execute12 group would chain it to the next
    /// list), read from its ListClosed ranges once per close; false for a stale or unknown list
    /// (it is lost at its Execute12 either way).
    ///
    /// # Safety
    /// As [`Native12::execute12`]: the list's ranges are mapped and readable until its
    /// allocator's next AllocReset is acknowledged.
    pub(crate) unsafe fn ends_suspending(&mut self, r: ListRef) -> bool {
        let lim = Limits {
            max_id: self.max_id,
        };
        let Some(c) = self
            .lists
            .get_mut(&r.list)
            .filter(|c| c.generation == r.generation)
        else {
            return false;
        };
        if let Some(s) = c.suspends {
            return s;
        }
        // SAFETY: this function's contract.
        let mut cmds = unsafe { RawRanges::new(c.ranges.clone(), lim) };
        let s = suspend::ends(&self.reg, &mut cmds).suspending();
        c.suspends = Some(s);
        s
    }

    /// An Execute12 joined the held one (glue's coalescing).
    pub(crate) fn note_coalesced(&mut self) {
        self.counters.coalesced += 1;
        vmmate_bstats::unix::add(vmmate_bstats::col::D12N_COALESCED, 1);
    }

    pub(crate) fn counters(&self) -> &Counters12 {
        &self.counters
    }

    /// Records activations of the native side while TB2 speculation had live state.
    pub(crate) fn note_spec_late(&mut self, n: u64) {
        self.counters.spec_late += n;
    }

    /// The queue the commit feedback handler pushes to.
    pub(crate) fn feedback(&self) -> FbQueue {
        self.fb.clone()
    }

    /// The serial of the last MTL4 group (0: none yet).
    /// S5's kernels for this device (once; false if already set).
    pub(crate) fn set_kernels(&self, k: Kernels12<B>) -> bool {
        self.reg.set_kernels(k)
    }

    pub(crate) fn last_mtl4_serial(&self) -> u64 {
        self.last_mtl4
    }

    /// The MTL4 serial the next classic batch holds for on the CPU (`encode_wait_timeout`), once
    /// per MTL4 to classic change.
    pub(crate) fn take_classic_wait(&mut self) -> Option<u64> {
        if !std::mem::take(&mut self.classic_wait) {
            return None;
        }
        self.counters.switch += 1;
        Some(self.last_mtl4)
    }

    /// The classic batch's bounded wait could not be encoded (counted, logged once): it runs
    /// beside the group, so native lists are off from here on and go to the replay.
    pub(crate) fn classic_wait_failed(&mut self) {
        self.counters.gate_timeouts += 1;
        self.log_once(
            "gate_timeout",
            "a classic batch could not wait for an MTL4 serial: native lists off",
        );
        self.off = Some("gate_timeout");
    }

    /// Why native lists are off on this device (every later list replays), if they are.
    pub(crate) fn off(&self) -> Option<&'static str> {
        self.off
    }

    fn log_once(&mut self, key: &'static str, what: impl Display) {
        if self.logged.insert(key) {
            eprintln!("vmmate-gpu: d3d12-mtl4: {what} ({key}; logged once, counted)");
        }
    }

    /// The d12n_lost / d12n_check_fail cause of a list the encoder refused, and the detail
    /// logged once for it: a failed Pso12 is named by why its build failed
    /// ([`super::pso::fail_reason`]), so a screen tells an expected refusal from a silent one.
    fn fail_cause(&self, f: &ListFail) -> (&'static str, String) {
        if let ListFail::PsoFailed(id) = *f
            && let Some(o) = self.reg.get(id)
            && let Obj12::Pso(p) = &*o
            && let Some(Err(e)) = p.slot.get()
        {
            return (super::pso::fail_reason(e), format!("Pso12 {id}: {e}"));
        }
        (fail_name(f), format!("{f:?}"))
    }

    /// An execution of list `r` that commits nothing of it: counted, logged once per cause, and
    /// its verdict word says FAILED (the producer replays it from then on).
    fn lost(
        &mut self,
        w: &mut impl Ack12,
        r: ListRef,
        word: u64,
        cause: &'static str,
        detail: impl Display,
    ) {
        *self.counters.lost.entry(cause).or_default() += 1;
        self.log_once(
            cause,
            format_args!("native list {} lost, replays from now on: {detail}", r.list),
        );
        w.store(word, verdict::list(r.list, r.generation, verdict::FAILED));
    }

    fn gates(&self) -> Gates {
        Gates {
            compute: self.compute,
            mesh: self.mesh,
        }
    }

    /// Whether this side refuses to draw with Pso12 entry `p` (its kind is off).
    fn gated(&self, p: &PsoEntry12<B>) -> bool {
        self.gates().gated(p)
    }

    /// Starts `n` encode-ahead workers on `a` (S3b), with the device's gates, barrier mode
    /// and command-buffer budget. False: none could be made (lists keep encoding at Execute12).
    pub(crate) fn start_workers<A: Ahead12<B = B>>(
        &mut self,
        a: Arc<A>,
        n: usize,
    ) -> Result<usize, String> {
        let cfg = Cfg12 {
            gates: self.gates(),
            mode: self.mode,
            budget: self.budget.clone(),
        };
        let w = Workers12::start(a, n, self.reg.clone(), cfg)?;
        let len = w.len();
        self.workers = Some(w);
        Ok(len)
    }

    /// The executor's learned command-buffer budget (`cbbudget`, after an overrun or a kill;
    /// None: none). While there is one no close is encoded ahead, and an encode made under
    /// another budget is encoded again at Execute12.
    pub(crate) fn set_budget(&self, limit: Option<u64>) {
        self.budget.store(limit.unwrap_or(0), Ordering::Release);
    }

    /// Whether a close may be queued under the cap of 2 x workers + 8 claims holding a worker
    /// or a worker's job. A full cap drops the oldest encoded claim (a list
    /// closed and not executed yet: its job goes back to the pool) to make room; with none
    /// encoded the close is not queued. Either way it is counted (d12n_ahead_full).
    fn claim_room(&mut self) -> bool {
        let Some(wk) = &self.workers else {
            return false;
        };
        let cap = 2 * wk.len() + 8;
        self.live.retain(|c| c.live());
        if self.live.len() < cap {
            return true;
        }
        self.counters.ahead_full += 1;
        self.log_once(
            "ahead_full",
            "encode-ahead claims are at their cap (lists closed and not executed): the oldest encoded one is dropped",
        );
        match self.live.iter().position(|c| c.evict()) {
            Some(i) => {
                self.live.remove(i);
                true
            }
            None => false,
        }
    }

    /// Whether encode-ahead workers run.
    pub(crate) fn workers(&self) -> usize {
        self.workers.as_ref().map_or(0, Workers12::len)
    }

    /// A close gone from `lists` (a later close, its allocator's reset): its claim is
    /// cancelled; true when a worker may still read the arena (the claim joins `reading`).
    fn cancel_claim(&mut self, alloc: u32, claim: Option<Arc<AheadClaim<B>>>) {
        let Some(claim) = claim else {
            return;
        };
        let (done, reading) = claim.cancel();
        drop(done);
        if reading {
            self.reading.push((alloc, claim));
        }
    }

    /// Stores every deferred AllocReset ack whose workers left the arena (each record, and
    /// at retire through [`Native12::publish`]).
    pub(crate) fn poll(&mut self, w: &mut impl Ack12) {
        if self.reading.is_empty() && self.deferred.is_empty() {
            return;
        }
        self.reading.retain(|(_, c)| !c.settled());
        self.deferred.retain_mut(|d| {
            // each ack waits only for the claims that existed at its reset, in order
            while let Some(&(ack, epoch, n)) = d.acks.first() {
                if !d.claims[..n].iter().all(|c| c.settled()) {
                    return true;
                }
                w.store(ack, epoch);
                d.acks.remove(0);
            }
            !d.claims.iter().all(|c| c.settled())
        });
    }

    /// Tests: waits until the workers finished every queued list.
    #[cfg(any(test, fuzzing))]
    pub(crate) fn settle_ahead(&self) -> bool {
        let Some(w) = &self.workers else {
            return true;
        };
        let claims: Vec<_> = self
            .lists
            .values()
            .flat_map(|c| c.claim.clone())
            .chain(self.reading.iter().map(|r| r.1.clone()))
            .chain(self.deferred.iter().flat_map(|d| d.claims.iter().cloned()))
            .collect();
        w.settle(&claims, Duration::from_secs(10))
    }

    /// An object's Create: residency for buffers (query heaps' results buffers too), textures
    /// and heaps, then its Reg12 entry (reg.rs contract: an entry a list can name is resident).
    /// Ids are unique while live (executor ids).
    pub(crate) fn insert<S: Submit12<B = B>>(
        &mut self,
        sub: &mut S,
        id: u32,
        obj: Obj12<B>,
    ) -> Arc<Obj12<B>> {
        self.max_id = self.max_id.max(id);
        if let Some(r) = resid_of(id, &obj) {
            sub.residency(r, true);
            self.resid_dirty = true;
        }
        self.reg.insert(id, obj)
    }

    /// Destroy at encode epoch `epoch` (the serial that would include it): the entry resolves
    /// until retire passes it. False if Reg12 does not know `id`; a second Destroy of the same
    /// entry before its reap changes nothing.
    pub(crate) fn destroy(&mut self, id: u32, epoch: u64) -> bool {
        let Some(o) = self.reg.get(id) else {
            return false;
        };
        if !self.doomed_keys.insert(key(id, &o)) {
            return true;
        }
        // a pending word holds no final state, so the producer still keeps it (it frees a
        // pipeline's word only once final): the next publish stores the terminal state there,
        // the last store to it
        let dead = &mut self.dead_pso;
        self.pending_pso.retain(|&(p, word)| {
            if p == id {
                dead.push((p, word));
            }
            p != id
        });
        self.reg.remove(id, epoch);
        self.doomed.push((epoch, id, o));
        true
    }

    /// A BufferMemory switch (H4, between jobs): buffer `id` now lives in `buf`; the old storage
    /// leaves the residency set once `epoch` completed. False, and nothing changes, if Reg12
    /// refused the switch (`id` not a buffer, `buf` shorter).
    pub(crate) fn switch_buffer<S: Submit12<B = B>>(
        &mut self,
        sub: &mut S,
        id: u32,
        buf: Buf12<B>,
        epoch: u64,
    ) -> bool {
        let Some(old) = self.reg.get(id) else {
            return false;
        };
        if !self.reg.switch_buffer(id, buf) {
            return false;
        }
        let Some(new) = self.reg.get(id) else {
            return false;
        };
        if let Some(r) = resid_of(id, &new) {
            sub.residency(r, true);
        }
        if self.doomed_keys.remove(&key(id, &old)) {
            for d in self
                .doomed
                .iter_mut()
                .filter(|d| d.1 == id && Arc::ptr_eq(&d.2, &old))
            {
                d.2 = new.clone();
            }
            self.doomed_keys.insert(key(id, &new));
        }
        self.resid_dirty = true;
        self.doomed_keys.insert(key(id, &old));
        self.doomed.push((epoch, id, old));
        true
    }

    /// Va12: places buffer `buffer` at `va`; `len` 0 removes its placement.
    pub(crate) fn va12(
        &mut self,
        va: u64,
        len: u64,
        buffer: u32,
        offset: u64,
    ) -> Result<(), Bad12> {
        if len == 0 {
            self.reg.unmap_va(buffer);
            return Ok(());
        }
        if self.reg.map_va(buffer, va, len, offset) {
            Ok(())
        } else {
            Err("va12")
        }
    }

    /// RootSig12: the Reg12 entry the list encoder matches and the msl RootLayout the PSO builds
    /// translate with (a layout from_pack refuses fails those builds, not the record).
    pub(crate) fn root_sig12(
        &mut self,
        id: u32,
        flags: u32,
        size: u32,
        params: &[RootParam12],
        ranges: &[RootRange12],
        samplers: &[StaticSampler12],
    ) -> Result<(), Bad12> {
        let pack = root_pack(flags, size, params, ranges, samplers)?;
        let layout = vmmate_dxil::rootsig::from_pack(&pack)
            .map(Arc::new)
            .map_err(|e| Arc::from(format!("{e}")));
        self.max_id = self.max_id.max(id);
        self.reg.insert(id, Obj12::RootSig(reg_sig(&pack)));
        self.roots.insert(id, layout);
        Ok(())
    }

    /// The root layout of RootSig12 `id` (until the root signature is reaped).
    pub(crate) fn root_layout(&self, id: u32) -> Option<&Layout12> {
        self.roots.get(&id)
    }

    /// Pso12: a pending entry with its root layout, resolved now (the app may release the root
    /// signature right after CreatePipelineState), whose build slot the executor fills (prewarm
    /// workers). Its state word says refused at once for a kind this side does not draw, else
    /// once the build is ready or failed ([`Native12::publish`]). Lists that bind it before
    /// that replay in the producer; the wait (at most pso_budget) is a backstop.
    pub(crate) fn pso12(
        &mut self,
        id: u32,
        word: u64,
        desc: &Pso12Desc,
        w: &mut impl Ack12,
    ) -> Result<Arc<Obj12<B>>, Bad12> {
        if desc.kind > 2 {
            return Err("pso12 kind");
        }
        let layout = self
            .roots
            .get(&desc.root_sig)
            .cloned()
            .unwrap_or_else(|| Err(Arc::from("unknown root signature")));
        self.max_id = self.max_id.max(id);
        let entry = PsoEntry12 {
            kind: desc.kind,
            root_sig: desc.root_sig,
            amp: desc.shaders[6] != 0,
            layout,
            slot: BuildSlot::new(),
        };
        if self.gated(&entry) {
            w.store(word, verdict::pso(id, verdict::PSO_REFUSED));
        } else if word != 0 {
            self.pending_pso.retain(|p| p.0 != id);
            self.pending_pso.push((id, word));
        }
        Ok(self.reg.insert(id, Obj12::Pso(entry)))
    }

    /// Stores the state word of every Pso12 whose build finished since the last call (the
    /// executor thread, at retire): ready, or refused for a failed build. A Pso12 destroyed
    /// before its state was stored gets refused, the terminal state that lets the producer
    /// reuse the word.
    pub(crate) fn publish(&mut self, w: &mut impl Ack12) {
        self.flush_off(w);
        self.poll(w);
        for (id, word) in self.dead_pso.drain(..) {
            w.store(word, verdict::pso(id, verdict::PSO_REFUSED));
        }
        let reg = &self.reg;
        self.pending_pso.retain(|&(id, word)| {
            // gone (or its id reused) before its build was final: the word gets the terminal
            // state, so the producer can reuse it
            let refused = verdict::pso(id, verdict::PSO_REFUSED);
            let Some(o) = reg.get(id) else {
                w.store(word, refused);
                return false;
            };
            let Obj12::Pso(p) = &*o else {
                w.store(word, refused);
                return false;
            };
            let state = match p.slot.get() {
                None => return true,
                Some(Ok(_)) => verdict::PSO_READY,
                Some(Err(_)) => verdict::PSO_REFUSED,
            };
            w.store(word, verdict::pso(id, state));
            false
        });
    }

    /// ListClosed: the list's latest close. With `list_flags::CHECK` the list is checked now
    /// (see the module docs) and kept only when it passed (the producer then runs it natively
    /// at its next Execute). A refused record stores FAILED (CHECK_FAIL for a check) in its
    /// word; `device` is the producer's device word ([`verdict::DEVICE_OFF`] once off).
    ///
    /// # Safety
    /// As for [`Native12::execute12`]: a CHECK close's ranges lie in producer memory mapped and
    /// readable in this process until its allocator's next AllocReset is acknowledged.
    #[allow(clippy::too_many_arguments, reason = "one argument per record field")]
    pub(crate) unsafe fn list_closed(
        &mut self,
        list: u32,
        generation: u32,
        alloc: u32,
        n_cmds: u32,
        flags: u32,
        word: u64,
        device: u64,
        ranges: impl IntoIterator<Item = ArenaRange>,
        w: &mut impl Ack12,
    ) -> Result<(), Bad12> {
        if device != 0 && device.is_multiple_of(8) {
            self.device_word = device;
            self.flush_off(w);
        }
        self.poll(w);
        if let Some(old) = self.lists.remove(&list) {
            self.cancel_claim(old.alloc, old.claim);
        }
        self.dropped.remove(&list);
        let refused = if flags & list_flags::CHECK != 0 {
            verdict::CHECK_FAIL
        } else {
            verdict::FAILED
        };
        if flags & !list_flags::ALL != 0 || !word.is_multiple_of(8) {
            w.store(word, verdict::list(list, generation, refused));
            return Err("list_closed flags");
        }
        let mut v = Vec::new();
        for g in ranges {
            if v.len() >= limits::ARENA_RANGES as usize || !arena_range_ok(&g) {
                w.store(word, verdict::list(list, generation, refused));
                return Err("list_closed range");
            }
            v.push((g.addr, g.len));
        }
        if flags & list_flags::CHECK != 0 {
            let code = match self.off {
                Some(cause) => {
                    self.counters.checks += 1;
                    *self.counters.check_fail.entry(cause).or_default() += 1;
                    verdict::CHECK_FAIL
                }
                // SAFETY: this function's contract.
                None => unsafe { self.check(&v) },
            };
            w.store(word, verdict::list(list, generation, code));
            if code != verdict::CHECK_OK {
                return Ok(());
            }
        }
        if self.off.is_some() {
            w.store(word, verdict::list(list, generation, verdict::FAILED));
        }
        self.paused = self.paused.saturating_sub(1);
        let ahead = self.workers.is_some()
            && self.off.is_none()
            && self.paused == 0
            && self.budget.load(Ordering::Acquire) == 0
            && n_cmds >= self.ahead_min
            && self.claim_room();
        let claim = match &self.workers {
            Some(wk) if ahead => {
                let c = Arc::new(AheadClaim::default());
                let lim = Limits {
                    max_id: self.max_id,
                };
                wk.push(c.clone(), v.clone(), lim, self.stamps);
                self.live.push_back(c.clone());
                Some(c)
            }
            _ => None,
        };
        self.lists.insert(
            list,
            Closed12 {
                generation,
                alloc,
                n_cmds,
                word,
                ranges: v,
                claim,
                suspends: None,
            },
        );
        Ok(())
    }

    /// The dry run of one list (no wait for a Pso12 build, no Metal call): its verdict code.
    ///
    /// # Safety
    /// [`Native12::list_closed`]'s contract for `ranges`.
    unsafe fn check(&mut self, ranges: &[(u64, u32)]) -> u8 {
        let lim = Limits {
            max_id: self.max_id,
        };
        // SAFETY: the caller's contract.
        let mut cmds = unsafe { RawRanges::new(ranges.to_vec(), lim) };
        let (r, _) = self.scan(&mut cmds, Instant::now());
        let r = r.and_then(|scan| {
            // a chained list is checked as if its neighbours matched: the group is checked
            // again at each Execute12
            let link = suspend::ends(&self.reg, &mut cmds)
                .own_link()
                .map_err(ListFail::Fallback)?;
            let mut enc = Null12::<B>::with_stamps(self.stamps);
            let mut pages = RecordPages::new(NullPages::new());
            encode_scanned(
                &self.reg,
                &mut cmds,
                scan,
                link,
                &mut None,
                &mut enc,
                &mut pages,
                &mut NoHooks,
                self.mode,
            )
            .map(drop)
        });
        self.counters.checks += 1;
        match r {
            Ok(()) => verdict::CHECK_OK,
            Err(ListFail::PsoNotReady(_)) => verdict::CHECK_PENDING,
            Err(f) => {
                let (cause, detail) = self.fail_cause(&f);
                *self.counters.check_fail.entry(cause).or_default() += 1;
                self.log_once(
                    cause,
                    format_args!("list refused at its check, replays: {detail}"),
                );
                verdict::CHECK_FAIL
            }
        }
    }

    /// AllocReset: the allocator's closed lists are dropped (later references are
    /// stale) and the ack stored at once. A misaligned ack or an epoch that does not advance is
    /// refused before anything changes.
    pub(crate) fn alloc_reset(
        &mut self,
        alloc: u32,
        epoch: u64,
        ack: u64,
        w: &mut impl Ack12,
    ) -> Result<(), Bad12> {
        if ack != 0 && !ack.is_multiple_of(8) {
            return Err("alloc_reset ack");
        }
        if epoch <= self.allocs.get(&alloc).copied().unwrap_or(0) {
            return Err("alloc_reset epoch");
        }
        self.allocs.insert(alloc, epoch);
        if self.dropped.len() >= DROPPED_MAX {
            self.dropped.clear();
        }
        self.poll(w);
        let dropped = &mut self.dropped;
        let mut claims = Vec::new();
        self.lists.retain(|&id, c| {
            let keep = c.alloc != alloc;
            if !keep {
                dropped.insert(id, (c.generation, c.word));
                claims.extend(c.claim.take());
            }
            keep
        });
        // workers still reading this allocator's arena hold its ack back (H2: never block)
        let mut busy: Vec<Arc<AheadClaim<B>>> = claims
            .into_iter()
            .filter(|c| {
                let (done, reading) = c.cancel();
                drop(done);
                reading
            })
            .collect();
        busy.extend(
            self.reading
                .iter()
                .filter(|r| r.0 == alloc)
                .map(|r| r.1.clone()),
        );
        let earlier = self.deferred.iter().position(|d| d.alloc == alloc);
        if busy.is_empty() && earlier.is_none() {
            if ack != 0 {
                w.store(ack, epoch);
            }
            return Ok(());
        }
        self.counters.deferred_acks += 1;
        let d = match earlier {
            Some(i) => &mut self.deferred[i],
            None => {
                self.deferred.push(Deferred12 {
                    alloc,
                    acks: Vec::new(),
                    claims: Vec::new(),
                });
                self.deferred.last_mut().expect("just pushed")
            }
        };
        d.claims.extend(busy);
        if ack != 0 {
            d.acks.push((ack, epoch, d.claims.len()));
        }
        self.poll(w);
        Ok(())
    }

    /// The scan before any queue-side call (it replaces encode_list's own): no data-independent
    /// fallback cause, and every Pso12 the list binds passes the compute/mesh gates and is built
    /// by `deadline`. Returns the scan and whether it had to wait. A list's suspending or resuming
    /// passes are checked against its group afterwards ([`suspend::links`]). The causes come from
    /// a first walk, so no fallback list waits for a pipeline.
    fn scan(&self, cmds: &mut RawRanges, deadline: Instant) -> (Result<Scan, ListFail>, bool) {
        match self.scan_causes(cmds) {
            Err(f) => (Err(f), false),
            Ok(scan) => {
                let (r, waited) = self.psos_ready(cmds, deadline);
                (r.map(|()| scan), waited)
            }
        }
    }

    /// [`Native12::scan`]'s first walk: the data-independent fallback causes.
    fn scan_causes(&self, cmds: &mut RawRanges) -> Result<Scan, ListFail> {
        scan_causes(cmds)
    }

    /// [`Native12::scan`]'s second walk: every Pso12 the list binds passes the gates and is
    /// built by `deadline`; and whether it had to wait.
    fn psos_ready(&self, cmds: &mut RawRanges, deadline: Instant) -> (Result<(), ListFail>, bool) {
        psos_ready(&self.reg, self.gates(), cmds, deadline)
    }

    /// Execute12's look at a list's claim: the worker's encode when it is still valid (the
    /// Reg12 version and the stamp policy unchanged), else None and the list encodes here.
    fn take_ahead(&mut self, claim: &AheadClaim<B>, end: Instant) -> Option<Done12<B>> {
        let wk = self.workers.as_ref()?;
        let t0 = Instant::now();
        let t = wk.take(claim, end);
        self.counters.exec_wait_us += t0.elapsed().as_micros() as u64;
        let (out, bad) = match t {
            Take::Ready(d)
                if d.stamps == self.stamps
                    && d.budget == self.budget.load(Ordering::Acquire)
                    && !self.reg.changed_since(
                        d.version,
                        &d.out.keep,
                        d.out.stats.unmapped_va > 0,
                    ) =>
            {
                (Some(d), false)
            }
            Take::Ready(_) => {
                self.counters.wasted += 1;
                (None, true)
            }
            Take::Steal => {
                self.counters.stolen += 1;
                (None, true)
            }
            Take::Busy => {
                // past the wait: the list encodes here; the claim stays in `lists`, so the
                // allocator's reset still waits for the worker
                drop(claim.cancel().0);
                self.counters.stolen += 1;
                (None, true)
            }
            Take::Gone(taken) => {
                self.counters.reencode += u64::from(taken);
                return None;
            }
        };
        self.note_outcome(bad);
        out
    }

    /// One encode-ahead outcome (S3b): a window with more than a quarter thrown
    /// away or stolen pauses encode-ahead for [`super::ahead::PAUSE`] closes.
    fn note_outcome(&mut self, bad: bool) {
        use super::ahead::{PAUSE, WINDOW};
        self.window.0 += 1;
        self.window.1 += u32::from(bad);
        if self.window.0 < WINDOW {
            return;
        }
        if self.window.1 * 4 > WINDOW {
            self.paused = PAUSE;
            self.counters.ahead_paused += 1;
            self.log_once(
                "ahead_paused",
                "encode-ahead pays less than it costs here (over a quarter thrown away or stolen): paused",
            );
        }
        self.window = (0, 0);
    }

    /// Execute12 (see the module docs): the group's serial, or None when nothing was committed.
    ///
    /// # Safety
    /// Every range a live list's ListClosed named lies in producer memory mapped and readable in
    /// this process until its allocator's next AllocReset is acknowledged (the in-process
    /// producer; the executor refuses these records from a foreign producer).
    pub(crate) unsafe fn execute12<S: Submit12<B = B>, H: Hooks12>(
        &mut self,
        sub: &mut S,
        hooks: &mut H,
        w: &mut impl Ack12,
        queue: u32,
        lists: impl IntoIterator<Item = ListRef>,
    ) -> Result<Option<u64>, Bad12> {
        if !matches!(queue, 0 | 2 | 3) {
            return Err("execute12 queue");
        }
        let lim = Limits {
            max_id: self.max_id,
        };
        self.flush_off(w);
        self.poll(w);
        let deadline = Instant::now() + self.pso_budget;
        let ahead_end = Instant::now() + EXEC_WAIT;
        let lists: Vec<ListRef> = lists.into_iter().collect();
        // lists of the group taken from the queue at its first busy claim
        let mut stolen: HashSet<u32> = HashSet::new();
        let mut busy_seen = false;
        // every list of the group in order: None once lost (a chain through it breaks)
        let mut group: Vec<Option<Live12<B>>> = Vec::new();
        for (i, &r) in lists.iter().enumerate() {
            let (n_cmds, word, mut cmds, claim) = match self.lists.get(&r.list) {
                Some(c) if c.generation == r.generation => {
                    // SAFETY: this function's contract.
                    (
                        c.n_cmds,
                        c.word,
                        unsafe { RawRanges::new(c.ranges.clone(), lim) },
                        c.claim.clone(),
                    )
                }
                c => {
                    // the producer's own liveness check makes this a front bug: lost, and its
                    // word says so unless it holds a newer close's verdict
                    let word = match c {
                        Some(c) => {
                            ((c.generation.wrapping_sub(r.generation) as i32) < 0).then_some(c.word)
                        }
                        None => self
                            .dropped
                            .get(&r.list)
                            .filter(|d| d.0 == r.generation)
                            .map(|d| d.1),
                    };
                    self.counters.stale += 1;
                    self.log_once("stale", format_args!("list {} is stale", r.list));
                    if let Some(word) = word {
                        w.store(word, verdict::list(r.list, r.generation, verdict::FAILED));
                    }
                    group.push(None);
                    continue;
                }
            };
            if let Some(cause) = self.off {
                self.lost(w, r, word, cause, "native lists are off");
                group.push(None);
                continue;
            }
            let claim = claim.filter(|_| !stolen.remove(&r.list));
            if !busy_seen && claim.as_ref().is_some_and(|c| c.busy()) {
                // this one is waited for: the group's lists still queued are the executor's
                busy_seen = true;
                for later in &lists[i + 1..] {
                    let took = self
                        .lists
                        .get(&later.list)
                        .filter(|c| c.generation == later.generation)
                        .and_then(|c| c.claim.as_ref())
                        .is_some_and(|cl| cl.steal());
                    if took {
                        stolen.insert(later.list);
                        self.counters.stolen += 1;
                        self.note_outcome(true);
                    }
                }
            }
            if let Some(d) = claim.and_then(|c| self.take_ahead(&c, ahead_end)) {
                group.push(Some(Live12 {
                    r,
                    n_cmds,
                    word,
                    cmds,
                    scan: d.scan,
                    ahead: Some(d),
                }));
                continue;
            }
            match self.scan_causes(&mut cmds) {
                Ok(scan) => group.push(Some(Live12 {
                    r,
                    n_cmds,
                    word,
                    cmds,
                    scan,
                    ahead: None,
                })),
                Err(f) => {
                    {
                        let (cause, detail) = self.fail_cause(&f);
                        self.lost(w, r, word, cause, detail);
                    }
                    group.push(None);
                }
            }
        }
        // suspend/resume chains (M5): each chain encodes all or nothing; a broken one is lost
        // whole (before any pipeline wait), so the producer replays every member from then on
        let ends: Vec<Ends> = group
            .iter_mut()
            .map(|l| match l {
                Some(Live12 { ahead: Some(d), .. }) => d.ends.clone(),
                Some(l) => suspend::ends(&self.reg, &mut l.cmds),
                None => Ends::lost(),
            })
            .collect();
        let links = suspend::link_ends(&ends);
        let mut chains = Vec::new();
        for range in suspend::chains(&ends) {
            let members: Vec<Live12<B>> = group[range.clone()]
                .iter_mut()
                .flat_map(Option::take)
                .collect();
            match links[range.start] {
                Ok(_) => {
                    let mut members = members;
                    let mut failed = None;
                    // a worker's list was checked there; a chain of several is encoded here
                    let multi = members.len() > 1;
                    for m in members.iter_mut().filter(|m| multi || m.ahead.is_none()) {
                        let (ready, waited) = self.psos_ready(&mut m.cmds, deadline);
                        self.counters.pso_wait += u64::from(waited);
                        if let Err(f) = ready {
                            failed = Some(f);
                            break;
                        }
                    }
                    if let Some(f) = failed {
                        for m in &members {
                            {
                                let (cause, detail) = self.fail_cause(&f);
                                self.lost(w, m.r, m.word, cause, detail);
                            }
                        }
                        continue;
                    }
                    let l: Vec<Link> = links[range]
                        .iter()
                        .flat_map(|l| l.as_ref().ok().copied())
                        .collect();
                    chains.push((l, members));
                }
                Err(c) => {
                    for m in members {
                        self.lost(
                            w,
                            m.r,
                            m.word,
                            c.name(),
                            "its suspend/resume chain is broken",
                        );
                    }
                }
            }
        }
        if chains.is_empty() {
            return Ok(None);
        }
        let mut s0 = sub.commit_classic();
        // the group's jobs in commit order: the executor's own and the workers' adopted ones
        let mut jobs: Vec<S::Job> = Vec::new();
        let mut job: Option<S::Job> = None;
        let mut on_job = OnJob12::default();
        let mut last = None;
        let mut poisoned = false;
        for (links, mut members) in chains {
            // a list a worker encoded: its job joins the group after what came before it
            if !poisoned
                && let [m] = members.as_mut_slice()
                && let Some(d) = m.ahead.take()
            {
                let Done12 {
                    job: aj, out, work, ..
                } = d;
                match aj.into_job::<S::Job>() {
                    Some(aj) => {
                        if let Some(j) = job.take() {
                            if sub.job_used(&j) {
                                jobs.push(j);
                            } else {
                                sub.drop_job(j);
                            }
                        }
                        jobs.push(aj);
                        hooks.book_work(work);
                        on_job.keep.extend(out.keep);
                        on_job.stats.merge(&out.stats);
                        on_job.done.push((m.r, m.word));
                        on_job.records += u64::from(m.n_cmds);
                        self.counters.early += 1;
                        continue;
                    }
                    None => {
                        self.counters.wasted += 1;
                        let (ready, waited) = self.psos_ready(&mut m.cmds, deadline);
                        self.counters.pso_wait += u64::from(waited);
                        if let Err(f) = ready {
                            {
                                let (cause, detail) = self.fail_cause(&f);
                                self.lost(w, m.r, m.word, cause, detail);
                            }
                            continue;
                        }
                    }
                }
            }
            // the lists of a job share its counter heap: a chain that would pass it goes into a
            // job of its own, committed after this one
            let stamps = members
                .iter()
                .fold(0u32, |n, m| n.saturating_add(m.scan.stamps));
            if !poisoned && on_job.stamps > 0 && on_job.stamps.saturating_add(stamps) > self.stamps
            {
                let mut all = std::mem::take(&mut jobs);
                all.extend(job.take());
                last = self
                    .commit_job(sub, w, all, s0, std::mem::take(&mut on_job), false)
                    .or(last);
                s0 = sub.commit_classic();
            }
            if poisoned {
                for m in &members {
                    self.lost(
                        w,
                        m.r,
                        m.word,
                        "job",
                        "an earlier list's buffers could not be dropped",
                    );
                }
                continue;
            }
            if job.is_none() {
                match sub.open_job() {
                    Ok(j) => job = Some(j),
                    Err(e) => {
                        for m in &members {
                            self.lost(w, m.r, m.word, "job", &e);
                        }
                        continue;
                    }
                }
            }
            let Some(j) = job.as_mut() else {
                continue;
            };
            let mut on = ChainOnJob {
                sub: &mut *sub,
                job: j,
                reg: &self.reg,
                members: &mut members,
                hooks: &mut *hooks,
                mode: self.mode,
                start: None,
                work: 0,
                poisoned: false,
            };
            let r = suspend::encode_chain(&links, &mut on);
            poisoned = on.poisoned;
            match r {
                Ok(outs) => {
                    for (m, out) in members.iter().zip(outs) {
                        on_job.keep.extend(out.keep);
                        on_job.stats.merge(&out.stats);
                        on_job.done.push((m.r, m.word));
                        on_job.records += u64::from(m.n_cmds);
                    }
                    on_job.stamps = on_job.stamps.saturating_add(stamps);
                }
                Err(e) => {
                    let (cause, detail) = self.fail_cause(&e.fail);
                    for (i, m) in members.iter().enumerate() {
                        if i == e.member {
                            self.lost(w, m.r, m.word, cause, &detail);
                        } else {
                            self.lost(w, m.r, m.word, cause, "a list of its chain failed");
                        }
                    }
                }
            }
        }
        jobs.extend(job);
        if !jobs.is_empty() {
            last = self.commit_job(sub, w, jobs, s0, on_job, poisoned).or(last);
        }
        Ok(last)
    }

    /// The group commit of one job of an Execute12 (the M1 order after the classic commit at
    /// `s0`): its serial, or None when nothing was committed (the job is dropped, its lists
    /// lost, when `poisoned`).
    fn commit_job<S: Submit12<B = B>>(
        &mut self,
        sub: &mut S,
        w: &mut impl Ack12,
        jobs: Vec<S::Job>,
        s0: u64,
        on: OnJob12<B>,
        poisoned: bool,
    ) -> Option<u64> {
        let (jobs, empty): (Vec<S::Job>, Vec<S::Job>) =
            jobs.into_iter().partition(|j| sub.job_used(j));
        for j in empty {
            sub.drop_job(j);
        }
        if poisoned || on.done.is_empty() || jobs.is_empty() {
            for &(r, word) in &on.done {
                self.lost(
                    w,
                    r,
                    word,
                    "job",
                    "a later list's buffers could not be dropped",
                );
            }
            for j in jobs {
                sub.drop_job(j);
            }
            return None;
        }
        let s = sub.next_serial();
        sub.start_waits();
        let mut waited = Ok(());
        let mut try_wait = |w: Wait12| {
            if waited.is_ok() && !sub.wait(w) {
                waited = Err(format!("wait for {w:?} timed out"));
            }
        };
        if !self.present || s0 != self.last_mtl4 {
            try_wait(Wait12::Serial(s0));
        }
        try_wait(Wait12::TileGate);
        try_wait(Wait12::LayerCopies);
        try_wait(Wait12::ComputeLane);
        if s0 != self.last_mtl4 {
            self.counters.switch += 1;
        }
        if std::mem::take(&mut self.resid_dirty) {
            sub.residency_commit();
        }
        let committed = match waited {
            Ok(()) => sub.commit_group(jobs, s, &self.fb),
            Err(e) => {
                for job in jobs {
                    sub.drop_job(job);
                }
                Err(e)
            }
        };
        match committed {
            Ok(()) => {
                {
                    use vmmate_bstats::{col, unix::add};
                    add(col::D12N_GROUPS, 1);
                    add(col::D12N_LISTS, on.done.len() as u64);
                    add(col::D12N_QBAR, on.stats.queue_barriers);
                    add(col::D12N_EBAR, on.stats.encoder_barriers);
                    add(col::D12N_BAR_ELIDED, on.stats.bar_elided);
                }
                self.counters.groups += 1;
                self.counters.native += on.done.len() as u64;
                self.counters.records += on.records;
                self.counters.stats.merge(&on.stats);
                self.awaiting.insert(s);
                self.keeps.push_back((s, on.keep));
            }
            Err(e) => {
                sub.signal(s);
                self.log_once(
                    "commit",
                    format_args!("group commit at serial {s} failed: {e}"),
                );
                for &(r, word) in &on.done {
                    self.lost(w, r, word, "commit", &e);
                }
                self.refused.push((s, e));
            }
        }
        self.last_mtl4 = s;
        self.classic_wait = true;
        Some(s)
    }

    /// Why an in-CB layer present cannot run on the MTL4 queue while the switch is on
    /// (PQ1: plan-v2.md §3, §7 H1/H4), or None when eligible.
    pub(crate) fn present_ineligible(&self, c: &PresentCheck) -> Option<&'static str> {
        if self.off.is_some() {
            return Some("off");
        }
        if self.last_mtl4 == 0 {
            return Some("no_mtl4_group");
        }
        if c.serial != self.last_mtl4 {
            return Some("classic_serial");
        }
        if c.classic_open {
            return Some("classic_open");
        }
        if c.lane1 {
            return Some("lane1");
        }
        if c.dump {
            return Some("dump");
        }
        if c.pending_draws {
            return Some("pending_draws");
        }
        if c.held_clears {
            return Some("held_clears");
        }
        if c.pending_occlusion {
            return Some("pending_occlusion");
        }
        if c.so_marked {
            return Some("so_marked");
        }
        if c.gpu_hung {
            return Some("gpu_hung");
        }
        if c.sharpen {
            return Some("sharpen");
        }
        if c.capture {
            return Some("capture");
        }
        None
    }

    /// PQ1: presents an in-CB layer frame on the MTL4 queue (`VMMATE_D3D12_MTL4_PRESENT=1`).
    /// When the switch is off, returns [`PresentOut::Off`] before touching anything (no
    /// `d12n_present_fb` increment). Any eligibility, setup, job, encode or pre-check refusal
    /// returns [`PresentOut::Fallback`] with `d12n_present_fb += 1` so the caller falls back to
    /// classic `present_layer_in_cb` with the same spare drawable.
    pub(crate) fn present_layer<S: Submit12<B = B>, P: PresentOps12<S>>(
        &mut self,
        sub: &mut S,
        ops: &mut P,
        tex_id: u32,
        check: PresentCheck,
    ) -> PresentOut {
        if !self.present {
            return PresentOut::Off;
        }
        if let Some(why) = self.present_ineligible(&check) {
            self.counters.present_fb += 1;
            return PresentOut::Fallback(why);
        }
        let Some(tex_obj) = self.reg.get(tex_id).filter(|o| ops.tex_matches(o)) else {
            self.counters.present_fb += 1;
            return PresentOut::Fallback("missing_tex");
        };
        if !ops.prepare(sub) {
            self.counters.present_fb += 1;
            return PresentOut::Fallback("prepare");
        }
        let Ok(mut job) = sub.open_job() else {
            self.counters.present_fb += 1;
            return PresentOut::Fallback("job");
        };
        let mark = sub.job_mark(&job);
        let encoded = ops.encode_present(sub, &mut job);
        if !encoded || sub.job_failed_since(&job, mark) || !sub.job_used(&job) {
            sub.drop_job(job);
            self.counters.present_fb += 1;
            return PresentOut::Fallback("encode");
        }
        if !ops.can_commit(sub, &job) {
            sub.drop_job(job);
            self.counters.present_fb += 1;
            return PresentOut::Fallback("precheck");
        }
        let s = sub.next_serial();
        sub.start_waits();
        let mut waited = Ok(());
        let mut try_wait = |w: Wait12| {
            if waited.is_ok() && !sub.wait(w) {
                waited = Err(format!("wait for {w:?} timed out"));
            }
        };
        try_wait(Wait12::TileGate);
        try_wait(Wait12::LayerCopies);
        try_wait(Wait12::ComputeLane);
        if std::mem::take(&mut self.resid_dirty) {
            sub.residency_commit();
        }
        let committed = match waited {
            Ok(()) => {
                ops.wait_for_drawable(sub);
                ops.commit_present(sub, job, s, &self.fb)
            }
            Err(e) => {
                sub.drop_job(job);
                Err(e)
            }
        };
        match committed {
            Ok(()) => {
                ops.signal_drawable(sub);
                if ops.present_drawable(sub) {
                    self.counters.present_inline += 1;
                }
                self.counters.present += 1;
                self.awaiting.insert(s);
                self.keeps.push_back((s, vec![tex_obj]));
                self.last_mtl4 = s;
                self.classic_wait = true;
                PresentOut::Committed(s)
            }
            Err(e) => {
                sub.signal(s);
                self.counters.present_failed += 1;
                self.log_once(
                    "present_commit",
                    format_args!("present commit at serial {s} failed: {e}"),
                );
                self.refused.push((s, e));
                self.last_mtl4 = s;
                self.classic_wait = true;
                PresentOut::Failed(s)
            }
        }
    }

    /// `completed` clamped below the lowest committed group whose feedback has not arrived: a
    /// classic batch past an expired gate wait can signal the event past a running group, so
    /// this is what is safely complete (Reg12 reaps here; the classic release paths use it too).
    pub(crate) fn safe(&self, completed: u64) -> u64 {
        self.awaiting
            .first()
            .map_or(completed, |&s| completed.min(s.saturating_sub(1)))
    }

    /// A classic gate wait that expired on the GPU, seen exactly: the executor event (read
    /// first) passed the lowest group without feedback while the gate event, which only MTL4
    /// groups signal (each its own serial, in commit order), is still below it. Every classic
    /// serial past a group runs after a gate wait for it on its queue, so the event can pass the
    /// group first only when such a wait did not hold. Counted, and native lists go off; true
    /// when they just went off (the caller drains the groups before more classic work).
    pub(crate) fn note_gate(&mut self, completed: u64, gate: u64) -> bool {
        let Some(&s) = self.awaiting.first() else {
            return false;
        };
        if completed <= s || gate >= s || self.off.is_some() {
            return false;
        }
        self.counters.gate_expired += 1;
        self.log_once(
            "gate_expired",
            format_args!(
                "serial {completed} passed group {s} still running (gate {gate}): a classic gate wait expired; native lists off"
            ),
        );
        self.off = Some("gate_expired");
        true
    }

    /// Stores the device word once native lists are off (the producer then replays every list
    /// without asking).
    fn flush_off(&mut self, w: &mut impl Ack12) {
        if self.off.is_some() && !self.off_stored && self.device_word != 0 {
            w.store(self.device_word, verdict::DEVICE_OFF);
            self.off_stored = true;
        }
    }

    /// Something joined or left the device residency set outside Reg12 (a placement heap): it
    /// is committed before the next group.
    pub(crate) fn resident_changed(&mut self) {
        self.resid_dirty = true;
    }

    /// Whether a committed group's feedback is outstanding.
    pub(crate) fn awaiting_feedback(&self) -> bool {
        !self.awaiting.is_empty()
    }

    /// The device was lost or the hang latch gave up on the GPU: no outstanding commit feedback
    /// will arrive, so completion follows the event alone from now on.
    pub(crate) fn forget_feedback(&mut self) {
        self.awaiting.clear();
    }

    /// The executor event reached `completed`: drains the commit feedback, then reaps Reg12, the
    /// residency set, root layouts and keepalives up to the safe completed value (no group without
    /// feedback counts as complete), and returns what the executor does, in serial order.
    pub(crate) fn retire<S: Submit12<B = B>>(
        &mut self,
        sub: &mut S,
        completed: u64,
    ) -> Vec<Retire12> {
        let mut out: Vec<Retire12> = Vec::new();
        for (serial, msg) in std::mem::take(&mut self.refused) {
            self.counters.failed += 1;
            out.push(Retire12::Failed { serial, msg });
        }
        for f in self.fb.drain() {
            self.awaiting.remove(&f.serial);
            match f.error {
                None => out.push(Retire12::Finished {
                    serial: f.serial,
                    gpu_s: (f.gpu_end - f.gpu_start).max(0.0),
                }),
                Some(msg) => {
                    self.counters.failed += 1;
                    out.push(Retire12::Failed {
                        serial: f.serial,
                        msg,
                    });
                    let i = self.failed.partition_point(|&s| s < f.serial);
                    self.failed.insert(i, f.serial);
                }
            }
        }
        out.sort_by_key(|r| match r {
            Retire12::Finished { serial, .. } | Retire12::Failed { serial, .. } => *serial,
            Retire12::CpuSignal(s) => *s,
        });
        let safe = self.safe(completed);
        self.reg.reap(safe);
        let mut due = Vec::new();
        self.doomed.retain(|d| {
            let keep = d.0 > safe;
            if !keep {
                due.push((d.1, d.2.clone()));
            }
            keep
        });
        for (id, o) in &due {
            self.doomed_keys.remove(&key(*id, o));
            if let Some(r) = resid_of(*id, o) {
                sub.residency(r, false);
                self.resid_dirty = true;
            }
            if matches!(**o, Obj12::RootSig(_))
                && !matches!(self.reg.get(*id).as_deref(), Some(Obj12::RootSig(_)))
            {
                self.roots.remove(id);
            }
        }
        while self.keeps.front().is_some_and(|k| k.0 <= safe) {
            self.keeps.pop_front();
        }
        sub.retired(safe);
        let mut done = safe;
        while let Some(&s) = self.failed.first() {
            if s > done.saturating_add(1) {
                break;
            }
            self.failed.remove(0);
            // the last group's gate is signalled even when completed already passed it (classic
            // work committed after it): nothing else ever signals it
            if s > done || s == self.last_mtl4 {
                out.push(Retire12::CpuSignal(s));
                done = done.max(s);
            }
        }
        out
    }
}

/// Executor-side state checked before an in-CB layer present runs on the MTL4 queue
/// (PQ1: plan-v2.md §3, §7 H1/H4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PresentCheck {
    /// The executor's current committed serial (must equal `last_mtl4`).
    pub serial: u64,
    /// Open classic batch has work (`cb_used || batch_used || cb.is_some() || prologue || job || pass`).
    pub classic_open: bool,
    /// Inside a lane-1 bracket (`lane1_active()`) or parked lane-1 has `cb_used`.
    pub lane1: bool,
    /// Debug frame dump active (`dump.is_some()`).
    pub dump: bool,
    /// LayerCopies still has pending feed fallback draws (`copies.has_pending_draws()`, H1).
    pub pending_draws: bool,
    /// Out-of-pass clears held back for the next classic pass (`!held_clears.is_empty()`).
    pub held_clears: bool,
    /// Pending classic occlusion flush (`occl.tracker.busy()`).
    pub pending_occlusion: bool,
    /// Open batch marked for SO serialization (`so_marked`).
    pub so_marked: bool,
    /// GPU hang latch set (`gpu_hung()`).
    pub gpu_hung: bool,
    /// RCAS sharpening requested (`sharp > 0.0`, stays classic for now).
    pub sharpen: bool,
    /// Feed requested test capture (`take.capture`, stays classic).
    pub capture: bool,
}

/// Outcome of [`Native12::present_layer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PresentOut {
    /// Switch off: caller takes classic path unchanged (no `d12n_present_fb` increment).
    Off,
    /// Switch on, ineligible or setup/encode refused before queue submission: caller takes
    /// classic path with the same `take` (`d12n_present_fb` incremented).
    Fallback(&'static str),
    /// Committed and presented on the MTL4 queue at serial `s` (`d12n_present` incremented).
    Committed(u64),
    /// Commit failed on the MTL4 queue at serial `s`: `s` signalled on the queue, not in
    /// `awaiting`, `last_mtl4 = s`, `classic_wait = true`, drawable dropped unpresented, no
    /// `in_cb_feedback` (`d12n_present_failed` incremented).
    Failed(u64),
}

/// Queue and drawable operations for [`Native12::present_layer`] (implemented by glue.rs for real
/// Metal 4 and by host_tests.rs for CPU mock tests).
pub(crate) trait PresentOps12<S: Submit12> {
    /// Whether `obj` from Reg12 is the texture being presented (ensures residency and keepalive).
    fn tex_matches(&self, obj: &Obj12<S::B>) -> bool;
    /// Prepares the MTL4 layer pipeline and layer residency set before touching the queue.
    fn prepare(&mut self, sub: &mut S) -> bool;
    /// Encodes the layer draw into `job` (via [`encode_present_cmds`]); returns true on success.
    fn encode_present(&mut self, sub: &mut S, job: &mut S::Job) -> bool;
    /// Pre-validates `job` before `wait_for_drawable` is issued (M5).
    fn can_commit(&self, sub: &S, job: &S::Job) -> bool;
    /// Schedules `waitForDrawable:` on the MTL4 queue.
    fn wait_for_drawable(&mut self, sub: &mut S);
    /// Commits `job` with feedback into `fb` (its feedback finishes `serial`; caller calls
    /// `signal_drawable`, then `present_drawable`). Drops/recycles
    /// `job` either way. On Ok, the drawable is kept alive until commit feedback fires (H3) and
    /// until `present_drawable` finishes presenting it; on Err, the drawable is dropped
    /// unpresented without calling `in_cb_feedback` (M5).
    fn commit_present(
        &mut self,
        sub: &mut S,
        job: S::Job,
        serial: u64,
        fb: &FbQueue,
    ) -> Result<(), String>;
    /// Schedules `signalDrawable:` on the MTL4 queue and attaches `in_cb_feedback`
    /// (`addPresentedHandler:`) before `present` is dispatched (M5 order).
    fn signal_drawable(&mut self, sub: &mut S);
    /// Hands `[drawable present]` (and `flush_transactions` when set) to the dedicated FIFO
    /// present thread without blocking the executor; returns `true` when the bounded channel was
    /// full or unavailable and the drawable was presented inline on the executor thread instead.
    fn present_drawable(&mut self, sub: &mut S) -> bool;
}

/// Bounded FIFO backlog capacity for [`PresentQueue`] (PQ1). A `CAMetalLayer` holds at most 3
/// drawables, so 8 slots covers triple-buffering across multiple layers without allowing unbounded
/// queue growth.
pub(crate) const PRESENT_QUEUE_CAP: usize = 8;

/// Dedicated FIFO serial thread (`vmm-mtl4-present`) with a bounded `mpsc` channel, joined on
/// drop. Used by `Mtl12` to run `-[CAMetalDrawable present]` (and `CATransaction::flush` when
/// needed) off the executor thread so Core Animation's present lockstep never stalls submission.
pub(crate) struct PresentQueue<T: Send + 'static> {
    tx: Option<std::sync::mpsc::SyncSender<T>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl<T: Send + 'static> PresentQueue<T> {
    pub(crate) fn spawn(
        cap: usize,
        mut run: impl FnMut(T) + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = std::sync::mpsc::sync_channel::<T>(cap);
        let handle = std::thread::Builder::new()
            .name("vmm-mtl4-present".into())
            .spawn(move || {
                while let Ok(item) = rx.recv() {
                    run(item);
                }
            })?;
        Ok(Self {
            tx: Some(tx),
            handle: Some(handle),
        })
    }

    /// Non-blocking hand-off to the serial thread; returns `Err(item)` if the bounded channel is
    /// full or disconnected so the caller can fall back to presenting inline.
    pub(crate) fn try_send(&self, item: T) -> Result<(), T> {
        match &self.tx {
            Some(tx) => tx.try_send(item).map_err(|e| match e {
                std::sync::mpsc::TrySendError::Full(v)
                | std::sync::mpsc::TrySendError::Disconnected(v) => v,
            }),
            None => Err(item),
        }
    }
}

impl<T: Send + 'static> Drop for PresentQueue<T> {
    fn drop(&mut self) {
        drop(self.tx.take());
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Encodes the 1:1 layer present render pass into `enc`/`pages` (shared by glue.rs and CPU mock
/// tests): writes the source texture's `MTLResourceID` into a 16-byte root record in `pages`,
/// begins a command buffer, attaches device residency + `after_begin` (layer residency set on
/// Metal 4), opens a DontCare/Store render pass on `target`, issues
/// `barrierAfterQueueStages(ALL -> FRAGMENT, Visibility::DEVICE)`, binds `pso` and `buffer(0)`,
/// draws 3 vertices, ends encoder and command buffer.
pub(crate) fn encode_present_cmds<E: Enc12, P: DataPages>(
    enc: &mut E,
    pages: &mut RecordPages<P>,
    target: &<E::B as Backend12>::Texture,
    (width, height): (u32, u32),
    pso: &<E::B as Backend12>::RenderPso,
    src_resource_id: u64,
    after_begin: impl FnOnce(&mut E),
) -> bool {
    let mut rec = [0u8; 16];
    rec[..8].copy_from_slice(&src_resource_id.to_le_bytes());
    let Some(root_addr) = pages.pages.write(&rec, 16) else {
        return false;
    };
    enc.begin_buffer();
    enc.use_residency();
    after_begin(enc);
    let pass = PassDesc {
        colors: vec![ColorAtt {
            index: 0,
            target: Sub {
                tex: target,
                level: 0,
                slice: 0,
            },
            load: LoadAction::DontCare,
            store: StoreAction::Store,
            clear: [0.0; 4],
            resolve: None,
        }],
        depth: None,
        stencil: None,
        width,
        height,
        samples: 1,
        visibility: None,
        suspending: false,
        resuming: false,
    };
    if !enc.open_render(&pass) {
        enc.end_buffer();
        return false;
    }
    enc.queue_barrier(Stages::ALL, Stages::FRAGMENT, Visibility::DEVICE);
    enc.set_render_pso(pso);
    enc.set_address(0, root_addr);
    enc.draw(Prim::Triangle, 0, 3, 1, 0);
    enc.end_encoder();
    enc.end_buffer();
    true
}

#[cfg(test)]
#[path = "host_tests.rs"]
mod tests;
