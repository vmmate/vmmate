//! The executor side of native D3D12 lists (docs/designs/d3d12-mtl4.md
//! §5.3-§5.9, the lane's s3a-design.md, docs/STATE-d3d12-mtl4-s3prep.md).
//!
//! - [`Probe12`]: the MTL4 queue (and an allocator, dropped) made at `Executor::new` only when
//!   [`wanted`] and opted in ([`hello_on`]); it decides the hello bit and costs classic apps
//!   nothing more. `forbid_producer_memory` drops it.
//! - [`Side12`]: the executor's [`Native12`] with its Metal 4 side (that queue, the device
//!   [`Residency12`], one [`Pool12`] of transient jobs, one [`Tables12`]), made from the probe at
//!   the first 1.39 record, when Reg12 and the residency set are backfilled from the executor's
//!   objects ([`Fill12`]). Until then every n12 hook is one branch on `Executor::n12`.
//! - [`Sub`]: [`Submit12`] over the executor and that side: the classic commit is
//!   `Executor::commit`, serials are the executor's, waits are bounded CPU waits against the
//!   executor event, the tile gate, the layer-copy event and lane 1, and completion feedback
//!   advances the gate and executor serials in order.
//! - [`ClassicGate`]: after an MTL4 group, every new classic command buffer (the main buffer, a
//!   prologue) holds on the CPU for the group's serial via `encode_wait_timeout`; it lives in
//!   `present::LayerCopies` beside the tile gate, so it is encoded wherever those waits are.
//!   Native12's switch count and gate timeouts take its outcome at the next retire.
//! - Executor hooks: the 1.39 Ext records, Reg12 population at the creates, Destroy, buffer
//!   storage switches, retire (feedback, CPU signals, the hang latch), the hello bit and the
//!   counter line.
//!
//! - Residency beyond Reg12: placement heaps (added at create, removed once their Destroy is
//!   safely complete; the front destroys a heap only after every resource placed in it) and the
//!   tile memory's residency set go on the MTL4 queue too.
//! - While a group's commit feedback is outstanding, the classic release paths use
//!   [`Native12::safe`] instead of the event (`Executor::release_serial`, [`Held12`]).
//!
//! PSO builds land through `Executor::queue_pso12` ([`PSO12_BUILDS`]).

use std::collections::{BTreeSet, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vmmate_gpucmd::asyncq::LANES;
use vmmate_gpucmd::cmd::{Ext, ListRef, Pso12Desc, ViewKind, list_flags, va12_flags, verdict};
use vmmate_metal as mtl;

use super::ahead::Ahead12;
use super::barrier::BarrierMode;
use super::host::{
    Ack12, Counters12, Encode12, Fb12, FbQueue, Native12, PRESENT_QUEUE_CAP, PresentCheck,
    PresentOps12, PresentOut, PresentQueue, RawAck, Resid12, Retire12, Submit12, Wait12,
    encode_present_cmds,
};
use super::list::Hooks12;
use super::list::query::ticks_ns;
use super::mtl4::{
    Done12, Feedback12, Job12, MAX_PAGES, Mark12, Mtl, Pool12, Residency12, Tables12,
    timestamp_heap,
};
use super::pso::Pso12Inputs;
use super::reg::{Buf12, Heap12, Kernels12, Layout12, Obj12, Tex12, View12, ViewTarget};
use crate::present::GATE_TIMEOUT_S;
use crate::{ExecError, Executor, IdMap, Object, View, bind, cbbudget, cmd_op};

/// Pso12 builds are wired (`Prewarm::queue_pso12`, `d12n::pso`). Without them advertising
/// `hello_flags::D3D12_MTL4` would skip every list (M3 skips are not replayed yet).
pub(crate) const PSO12_BUILDS: bool = true;

/// Free transient jobs the pool keeps.
const POOL_KEEP: usize = 4;

/// `VMMATE_D3D12_MTL4_COMPUTE`: compute Pso12s encode natively. On unless exactly `0`.
pub(crate) fn compute_on(v: Option<&str>) -> bool {
    crate::allon::on_value(v)
}

/// `VMMATE_D3D12_MTL4_CQUEUE`: with async compute lanes, an Execute12 inside a lane-1 bracket (a
/// D3D12 COMPUTE queue's lists) runs natively, ordered with lane 1 (S5b, M7; hello bit
/// `D3D12_MTL4_LANES`). On unless exactly `0`; without lanes compute queues are lane 0 and need
/// no bit.
pub(crate) fn cqueue_on(v: Option<&str>) -> bool {
    crate::allon::on_value(v)
}

/// `VMMATE_D3D12_MTL4_MESH`: mesh Pso12s without an amplification stage encode natively. On
/// unless exactly `0`.
pub(crate) fn mesh_on(v: Option<&str>) -> bool {
    crate::allon::on_value(v)
}

/// `VMMATE_D3D12_MTL4_PRESENT`: present eligible in-CB layer frames on the Metal 4 queue (PQ1,
/// default off: on only when exactly `1`).
pub(crate) fn present_on(v: Option<&str>) -> bool {
    v == Some("1")
}

/// MTL4 layer present shader (PQ1): draws the source texture 1:1 into the layer's drawable,
/// reading the source texture via its `MTLResourceID` in the root record at `buffer(0)`
/// (no `setTexture` on the argument table).
const LAYER_MTL4_MSL: &str = "#include <metal_stdlib>
using namespace metal;
struct V { float4 pos [[position]]; };
struct LayerRoot { texture2d<float> src; };
vertex V layer_vs(uint id [[vertex_id]]) {
    float2 p = float2((id << 1) & 2, id & 2);
    V v;
    v.pos = float4(p * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return v;
}
fragment float4 layer_fs(V in [[stage_in]], constant LayerRoot& root [[buffer(0)]]) {
    uint2 last = uint2(root.src.get_width() - 1, root.src.get_height() - 1);
    return root.src.read(min(uint2(in.pos.xy), last));
}
";

/// Whether record `cmd` may pass an Execute12 holding `held` (S6 coalescing): another
/// Execute12 (its arm decides), a ListClosed of a list it does not hold, and a Pso12 or RootSig12
/// (a new id changes no held list). Anything else runs the held Execute12 first.
fn passes_held(cmd: &Ext<'_>, held: &[ListRef]) -> bool {
    match cmd {
        Ext::Execute12 { .. } | Ext::Pso12 { .. } | Ext::RootSig12 { .. } => true,
        Ext::ListClosed { list, .. } => held.iter().all(|r| r.list != *list),
        _ => false,
    }
}

/// Whether Execute12 `lists` on `queue` joins the one held on `held_queue`: the same queue, no
/// list held twice (one encode-ahead claim per list and group), and the held group's last list
/// does not end suspended (a suspend/resume chain stays inside one ExecuteCommandLists).
fn joins(
    held_queue: u32,
    held: &[ListRef],
    queue: u32,
    lists: &[ListRef],
    last_suspends: bool,
) -> bool {
    held_queue == queue
        && !last_suspends
        && lists.iter().all(|r| held.iter().all(|h| h.list != r.list))
}

/// Whether the executor makes its native-list side: the kill switch, a Metal 4 GPU and the
/// in-process producer (arena ranges and acks are addresses in its memory).
pub(crate) fn wanted(mtl4_on: bool, metal4: bool, foreign_producer: bool) -> bool {
    mtl4_on && metal4 && !foreign_producer
}

/// `VMMATE_D3D12_MTL4_HELLO`: the executor offers `D3D12_MTL4`; off unless exactly `1`
/// (default off pending per-title native proof and an FPS A/B), with it off every list replays.
pub(crate) fn hello_on(v: Option<&str>) -> bool {
    v == Some("1")
}

/// `VMMATE_GPU_PROCESS=1`: the executor runs in the GPU process, whose producer is another
/// process (`forbid_producer_memory` comes only after `Executor::new`).
pub(crate) fn gpu_process(v: Option<&str>) -> bool {
    v == Some("1")
}

/// Values held until the safe completed serial ([`Native12::safe`]) reaches their epoch:
/// destroyed placement heaps (their residency) and classic releases made while an MTL4 group's
/// feedback is outstanding.
pub(crate) struct Held12<T>(VecDeque<(u64, T)>);

impl<T> Default for Held12<T> {
    fn default() -> Self {
        Held12(VecDeque::new())
    }
}

impl<T> Held12<T> {
    /// Holds `v` until `epoch` is safely complete (kept in epoch order).
    pub(crate) fn hold(&mut self, epoch: u64, v: T) {
        let i = self.0.partition_point(|h| h.0 <= epoch);
        self.0.insert(i, (epoch, v));
    }

    /// The values whose epoch is at most `safe`, oldest first.
    pub(crate) fn due(&mut self, safe: u64) -> Vec<T> {
        let n = self.0.partition_point(|h| h.0 <= safe);
        self.0.drain(..n).map(|h| h.1).collect()
    }

    /// Everything held, with its epoch.
    pub(crate) fn take_all(&mut self) -> Vec<(u64, T)> {
        self.0.drain(..).collect()
    }
}

/// An executor object the native side takes over when it is made, in the order its hooks need
/// (the derived order): resources before the views and UAVs naming them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Fill12 {
    Buffer(u32),
    Texture(u32),
    View {
        id: u32,
        resource: u32,
    },
    /// A placement heap (its residency).
    Placed(u32),
    /// A descriptor heap.
    Heap(u32),
}

/// Whether the hello offers `D3D12_MTL4`: the side can be made, Pso12s can be built and the
/// opt-in ([`hello_on`]) is set.
pub(crate) fn hello_bit(side: bool, builds: bool, opt_in: bool) -> bool {
    side && builds && opt_in
}

/// The hello's native-list flags when [`hello_bit`] says `on`: `D3D12_MTL4` with S5's
/// predication and suspend/resume (S5 part 2: their executor glue is in), and queries
/// (`D3D12_MTL4_QUERIES`, occlusion and timestamps together) only when `stamps`: the probe's
/// [`stamp_bracket`] passed; and encode-ahead (`D3D12_MTL4_EARLY`, S3b: the
/// front's Close wakes the executor) when `early`: the side starts workers ([`workers_n`]); and
/// native lists on async lane 1 (`D3D12_MTL4_LANES`, S5b) when `lane1`: lanes run and
/// [`cqueue_on`].
pub(crate) fn hello_flags12(on: bool, stamps: bool, early: bool, lane1: bool) -> u32 {
    use vmmate_gpucmd::hello_flags as f;
    if !on {
        return 0;
    }
    let mut v = f::D3D12_MTL4 | f::D3D12_MTL4_PREDICATION | f::D3D12_MTL4_SUSPEND;
    if stamps {
        v |= f::D3D12_MTL4_QUERIES;
    }
    if early {
        v |= f::D3D12_MTL4_EARLY;
    }
    if lane1 {
        v |= f::D3D12_MTL4_LANES;
    }
    v
}

/// The encode-ahead workers the side starts (`VMMATE_D3D12_MTL4_WORKERS`, see
/// [`super::ahead::workers_from`]; P-cores from vmmate-hostcaps).
pub(crate) fn workers_n() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| {
        super::ahead::workers_from(
            vmmate_brand::var("VMMATE_D3D12_MTL4_WORKERS")
                .ok()
                .as_deref(),
            vmmate_hostcaps::host().performance_cores(),
        )
    })
}

/// Failure of [`Executor::n12_wait_last_group`]: the last group's commit feedback reported a GPU
/// error, or the wait budget ran out with the group still running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GroupWaitErr {
    TimedOut(u64),
    Failed(String),
}

/// Remaining budget for the MTL4 group wait in `Executor::sync_wait`: stays within `wait`, rounds
/// sub-millisecond remainders up to 1 ms so `SharedEvent::wait`'s `as_millis` never truncates to
/// zero, and keeps a 1 ms floor whenever `wait` is non-zero (a hung-GPU zero wait stays zero).
pub(crate) fn n12_sync_budget(wait: Duration, elapsed: Duration) -> Duration {
    if wait.is_zero() {
        return Duration::ZERO;
    }
    let rem = wait.saturating_sub(elapsed);
    let ms = rem.as_nanos().div_ceil(1_000_000).max(1);
    Duration::from_millis(u64::try_from(ms).unwrap_or(u64::MAX))
}

/// Whether MTL4 group `g` finished: the gate event, which only the MTL4 queue signals (each
/// group its own serial, in commit order), reached it. Neither `completed` nor
/// `Native12::safe` proves it: `completed` may hold a classic serial past `g` (another queue,
/// or a gate wait that expired), and `safe` stops holding it below `g` once a latched hang made
/// the side forget its feedback.
pub(crate) fn last_group_done(g: u64, gate: u64) -> bool {
    gate >= g
}

/// Poll slice inside [`wait_group_loop`]: short enough that a failed group without a gate signal
/// is reported via commit feedback instead of waiting out the full `GPU_WAIT` budget.
const WAIT_POLL: Duration = Duration::from_millis(50);

/// State-machine step for [`wait_group_loop`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum GroupState {
    Done,
    Failed(String),
    Running,
}

/// Waits for MTL4 group `g` up to `wait` in slices of at most `poll`, calling `check` before and
/// after each slice (to drain native feedback and check completion or gate state). When `wait` is
/// non-zero, at least one slice of at least 1 ms runs before timing out.
fn wait_group_loop<C>(
    ctx: &mut C,
    g: u64,
    wait: Duration,
    poll: Duration,
    mut check: impl FnMut(&mut C) -> GroupState,
    mut gate_wait: impl FnMut(&mut C, Duration) -> bool,
) -> Result<(), GroupWaitErr> {
    let mut tried = false;
    let deadline = Instant::now() + wait;
    loop {
        match check(ctx) {
            GroupState::Done => return Ok(()),
            GroupState::Failed(msg) => return Err(GroupWaitErr::Failed(msg)),
            GroupState::Running => {}
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() || (tried && left.is_zero()) {
            return Err(GroupWaitErr::TimedOut(g));
        }
        tried = true;
        let slice = poll.min(left).max(Duration::from_millis(1));
        if gate_wait(ctx, slice) {
            return match check(ctx) {
                GroupState::Failed(msg) => Err(GroupWaitErr::Failed(msg)),
                GroupState::Done | GroupState::Running => Ok(()),
            };
        }
    }
}

/// Whether a fence after the last commit watches the executor event alone: that commit was an
/// MTL4 group, which has no Metal completion to watch (`inflight.back()` is an older serial).
pub(crate) fn fence_event_only(last_mtl4: Option<u64>, serial: u64) -> bool {
    serial != 0 && last_mtl4 == Some(serial)
}

/// A Va12 with [`va12_flags::GPU_READ_ONLY`]: the executor's buffer `buffer` is a D3D12 upload
/// heap, whose CPU reads skip the native horizon ([`bind::Buf::set_gpu_read_only`]).
fn va12_mark(objects: &IdMap<Object>, buffer: u32, flags: u32) {
    if flags & va12_flags::GPU_READ_ONLY != 0
        && let Some(Object::Buffer(b)) = objects.get(&buffer)
    {
        b.set_gpu_read_only();
    }
}

/// The classic side's bounded wait for the last MTL4 group (M1, §5.9), per queue lane.
#[derive(Default)]
pub(crate) struct ClassicGate {
    event: Option<mtl::SharedEvent>,
    want: u64,
    waited: [u64; LANES],
    /// A classic buffer waited since the last retire (the MTL4 to classic switch).
    pub(crate) fired: bool,
    /// Waits that could not be encoded since the last retire.
    pub(crate) failed: u64,
}

impl ClassicGate {
    /// New classic buffers wait for `serial` of `event` (the executor event).
    pub(crate) fn arm(&mut self, event: &mtl::SharedEvent, serial: u64) {
        if self.event.is_none() {
            self.event = Some(event.retained());
        }
        self.want = self.want.max(serial);
    }

    fn encode(&mut self, cb: &mut mtl::CommandBuffer) {
        let Some(e) = &self.event else {
            return;
        };
        self.fired = true;
        if !cb.encode_wait_timeout(e, self.want, GATE_TIMEOUT_S) {
            self.failed += 1;
            // no GPU-side wait: the CPU waits for the group before this buffer is committed
            let _ = e.wait(self.want, Duration::from_secs(u64::from(GATE_TIMEOUT_S)));
        }
    }

    /// Queue `lane`'s buffers have not waited for the last group yet and it may still run: a
    /// signal point of that lane taken now would not cover it (S5b, `Ext::LaneSignal`). A group
    /// already signalled needs no buffer (the gate is shared by both lanes, so a
    /// direct Signal after a finished compute group would pay one otherwise).
    pub(crate) fn owes(&self, lane: usize) -> bool {
        self.owes_at(
            lane,
            self.event.as_ref().map_or(u64::MAX, |e| e.signaled_value()),
        )
    }

    /// Tests: queue `lane`'s buffers waited for the last group.
    #[cfg(test)]
    pub(crate) fn waited_on(&self, lane: usize) -> bool {
        self.waited[lane.min(LANES - 1)] >= self.want
    }

    /// [`ClassicGate::owes`] with the gate event at `signaled`.
    fn owes_at(&self, lane: usize, signaled: u64) -> bool {
        self.want > self.waited[lane.min(LANES - 1)] && signaled < self.want
    }

    /// `cb`, a new executor buffer of queue `lane`, waits for the group unless an earlier
    /// buffer of that queue did.
    pub(crate) fn wait_in(&mut self, cb: &mut mtl::CommandBuffer, lane: usize) {
        let l = lane.min(LANES - 1);
        if self.want > self.waited[l] {
            self.waited[l] = self.want;
            self.encode(cb);
        }
    }

    /// `cb` is committed before a buffer that already waited (the upload prologue): it waits
    /// while the group may still run.
    pub(crate) fn wait_pending_in(&mut self, cb: &mut mtl::CommandBuffer) {
        if self
            .event
            .as_ref()
            .is_some_and(|e| e.signaled_value() < self.want)
        {
            self.waited[0] = self.want;
            self.encode(cb);
        }
    }
}

/// PQ1 test-only per-phase nanosecond accumulators for MTL4 layer presents on the executor
/// thread (`waitForDrawable`, `commit`, `signalDrawable` + `in_cb_feedback`, and `present`
/// channel hand-off or inline fallback).
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PresentPhases {
    pub(crate) wait_drw_ns: u64,
    pub(crate) commit_ns: u64,
    pub(crate) sig_drw_ns: u64,
    pub(crate) present_handoff_ns: u64,
}

/// One offloaded present handed from the executor thread to `Mtl12::present_worker`.
///
/// `PresentKeep` is `Send + Sync` without any `unsafe` wrapper (`mtl::Drawable`,
/// `mtl::Texture`, and `mtl::ResidencySet` are thread-safe retained objects via `owned!`).
/// `signalDrawable:` and `addPresentedHandler:` complete on the executor thread before
/// `try_send`, so the serial `vmm-mtl4-present` thread calls `-[CAMetalDrawable present]`
/// strictly after both, in FIFO submission order, while holding `keep` alive until `-present`
/// (and optional `CATransaction::flush`) returns.
struct PresentMsg {
    keep: Arc<PresentKeep>,
    flushes: bool,
}

/// The Metal 4 objects behind [`Sub`].
pub(crate) struct Mtl12 {
    /// PQ1: dedicated FIFO serial thread (`vmm-mtl4-present`) for `-[CAMetalDrawable present]`,
    /// lazily spawned on the first MTL4 present (so switch-off spawns no thread). Declared first
    /// so `Drop` drains and joins it before releasing `queue` and `res`.
    present_worker: Option<PresentQueue<PresentMsg>>,
    queue: mtl::Mtl4Queue,
    res: Arc<Residency12>,
    /// Shared with the encode-ahead workers ([`Ahead`]).
    pool: Arc<Mutex<Pool12>>,
    tables: Tables12,
    /// Each descriptor heap's own residency set on the MTL4 queue, oldest first (a destroyed
    /// heap's set leaves at its reap, after a recreation under the same id was added).
    heap_sets: IdMap<VecDeque<Arc<mtl::ResidencySet>>>,
    /// The last value the MTL4 queue waited for: executor event, tile gate, layer copies, the
    /// compute lane.
    waited: [u64; 4],
    /// The safe completed serial ([`Submit12::retired`]): jobs recycle by it only (the workers
    /// read it too).
    retired: Arc<AtomicU64>,
    /// The tile memory's residency set is on the MTL4 queue (`Executor::n12_tiles`).
    tiles: bool,
    /// The gate event: each committed (or refused) group advances its serial here from the CPU via
    /// [`Self::order`] in commit order, and nothing else does; the classic gate waits on it, and
    /// an executor event past a group while it is below shows an expired gate wait
    /// (`Native12::note_gate`).
    pub(crate) gate: mtl::SharedEvent,
    /// Orders CPU-side gate and executor-serial signals across groups and presents.
    order: Arc<mtl::hold::EndOrder>,
    /// Last serial pushed onto `order` (prevents `Sub::signal` from pushing a second entry after a
    /// failed `commit_group` / `commit_present` already pushed and ended it).
    last_ordered: u64,
    /// The work handed over before the waits of the current native group or present: they share it,
    /// and so their limit.
    wait_mark: Option<Arc<mtl::hold::Mark>>,
    /// Per event, like [`Self::waited`]: what a wait ran out on.
    stuck: StuckWaits,
    /// The native write horizon: the serial of the last group committed. A group may read or
    /// write any buffer it can address (root records, descriptor heaps, GPU addresses) without
    /// the executor recording it per buffer, so every Reg12 buffer follows this one value
    /// ([`bind::Buf::follow_native`]): classic CPU paths wait for, or order after, a group that
    /// is still running (CPU reads of an upload-heap buffer excepted, `va12_flags`).
    horizon: Arc<AtomicU64>,
    /// Jobs get timestamp heaps ([`Mtl12::stamps_on`]; None: not decided yet; Some(false) from
    /// the start when [`stamp_bracket`] failed).
    stamps: Option<bool>,
    /// PQ1: MTL4 layer present render pipelines by drawable pixel format, compiled lazily only
    /// when `VMMATE_D3D12_MTL4_PRESENT=1` takes a present.
    present_pipelines: Vec<(mtl::PixelFormat, Arc<mtl::RenderPipeline>)>,
    /// PQ1: test-only per-phase executor timing accumulators.
    #[cfg(test)]
    present_phases: PresentPhases,
    logged: HashSet<&'static str>,
}

/// Timestamp entries in each job's counter heap (S5 glue item 2, shared with the producer): a
/// job's lists share them, a group past them goes on in a new job, a chain past them is replayed
/// by the producer.
pub(crate) const STAMPS_PER_JOB: u32 = vmmate_gpucmd::cmd12::STAMPS_PER_JOB;

/// Values native groups waited for in vain, one per event, and when that was last counted as a
/// miss. Until the event gets there, no later value of it can come either, so the next group
/// doesn't wait for it again.
#[derive(Default)]
struct StuckWaits([Option<(u64, Instant)>; 4]);

impl StuckWaits {
    fn timed_out(&mut self, slot: usize, value: u64) {
        self.0[slot].get_or_insert_with(|| (value, Instant::now()));
    }

    /// Whether the event is still stuck a whole `limit` after the last miss: another miss, though
    /// nobody blocked for it. Counts it.
    fn missed_again(&mut self, slot: usize, limit: Duration) -> bool {
        match &mut self.0[slot] {
            Some((_, at)) if at.elapsed() >= limit => {
                *at = Instant::now();
                true
            }
            _ => false,
        }
    }

    /// How long a wait on `slot`'s event, now at `signaled`, may take: `left`, or nothing while it
    /// is stuck.
    fn limit(&mut self, slot: usize, signaled: u64, left: Duration) -> Duration {
        if self.0[slot].is_some_and(|(value, _)| signaled < value) {
            return Duration::ZERO;
        }
        self.0[slot] = None;
        left
    }
}

impl Mtl12 {
    /// Whether jobs get timestamp heaps, decided once the GPU clock's rate is fixed: the front
    /// reports that rate through GetTimestampFrequency and its GetClockCalibration pairs come
    /// from `sampleTimestamps` (tsquery_exec), so the counter heap's ticks must scale to it by a
    /// 32-bit ratio (`list::query::TICKS_ENTRY`) with 8-byte entries (`mtl4::timestamp_heap`; the
    /// domain itself: probe
    /// `gpu_s5::timestamps_resolve_in_order`, and on each device with the probe:
    /// [`stamp_bracket`]). Off (`VMMATE_GPU_TIMESTAMPS=0`, not measured yet, or the bracket
    /// failed): no heaps, timestamps replay.
    fn stamps_on(&mut self, dev: &mtl::Device) -> bool {
        if let Some(on) = self.stamps {
            return on;
        }
        // the front's GPU times are decided (its rate measured); the unit is fixed apart from it
        if crate::tsquery_exec::rate_hz() == 0 {
            return false;
        }
        let on = timestamp_heap(dev, 1).is_some();
        self.stamps = Some(on);
        on
    }

    fn present_pipeline(
        &mut self,
        dev: &mtl::Device,
        format: mtl::PixelFormat,
    ) -> Result<Arc<mtl::RenderPipeline>, String> {
        if let Some((_, p)) = self.present_pipelines.iter().find(|(f, _)| *f == format) {
            return Ok(p.clone());
        }
        let lib = dev.compile(LAYER_MTL4_MSL)?;
        let (vs, fs) = (lib.function("layer_vs")?, lib.function("layer_fs")?);
        let pso = Arc::new(dev.new_render_pipeline(&mtl::PipelineDesc {
            vertex: &vs,
            fragment: Some(&fs),
            colors: &[Some(format)],
            depth: None,
            blend: &[],
            alpha_to_coverage: false,
            samples: 1,
            input_primitive: None,
            attributes: &[],
            layouts: &[],
        })?);
        self.present_pipelines.push((format, pso.clone()));
        Ok(pso)
    }

    fn enqueue_present(&mut self, msg: PresentMsg) -> Result<(), PresentMsg> {
        if self.present_worker.is_none() {
            match PresentQueue::spawn(PRESENT_QUEUE_CAP, |msg: PresentMsg| {
                let _pool = mtl::Pool::new();
                msg.keep.drawable.present();
                if msg.flushes {
                    mtl::remote::flush_transactions();
                }
                drop(msg.keep);
            }) {
                Ok(w) => self.present_worker = Some(w),
                Err(e) => {
                    self.log_once(
                        "present_worker",
                        format_args!("vmm-mtl4-present spawn failed: {e}; presenting inline"),
                    );
                    return Err(msg);
                }
            }
        }
        match self.present_worker.as_ref() {
            Some(w) => w.try_send(msg),
            None => Err(msg),
        }
    }

    fn log_once(&mut self, key: &'static str, what: impl std::fmt::Display) {
        if self.logged.insert(key) {
            eprintln!("vmmate-gpu: d3d12-mtl4: {what} ({key}; logged once)");
        }
    }

    /// Pushes an [`mtl::hold::EndOrder`] entry that raises the gate event to `serial` and then
    /// finishes `serial` on `serials`, returning its id.
    fn push_order(&mut self, serials: &mtl::hold::SerialEvent, serial: u64) -> u64 {
        self.last_ordered = serial;
        let gate = self.gate.retained();
        let serials = serials.clone();
        self.order.push(vec![Box::new(move || {
            gate.signal(serial);
            serials.finish(serial);
        })])
    }

    /// Records that `serial` was handed to the GPU (or ended without reaching it) on the gate
    /// event and `serials`.
    fn hand_over(&self, serials: &mtl::hold::SerialEvent, serial: u64) {
        self.gate.hand(serial);
        serials.hand(serial);
    }
}

/// See the module docs.
pub(crate) struct Side12 {
    pub(crate) native: Native12<Mtl>,
    m: Mtl12,
    /// The counters last printed and when.
    printed: Option<(Instant, Counters12)>,
    /// Buffer id to the buffer UAVs made on it (remade when its storage moves; a UAV leaves at
    /// its Destroy).
    buf_uavs: IdMap<BTreeSet<u32>>,
    /// Destroyed placement heaps, by Destroy epoch: they leave the residency set once it is
    /// safely complete.
    placed: Held12<Arc<bind::PlacedHeap>>,
    /// `release_after_gpu` values made while a group's feedback was outstanding, by serial.
    held: Held12<Box<dyn Send>>,
    /// The probe's [`stamp_bracket`] passed: the hello's queries bit, the same before and after
    /// activation.
    bracket: bool,
    /// S6 Execute coalescing (`VMMATE_D3D12_MTL4_COALESCE`, on unless `0`): the Execute12 held
    /// for the next record, (op, queue, lists). A later Execute12 on the same queue joins it (one
    /// MTL4 group); any other record but a ListClosed of a list it does not hold, and the drain's
    /// end, run it first ([`Executor::flush_exec12`]).
    coalesce: bool,
    exec_held: Option<(u16, u32, Vec<ListRef>)>,
}

/// The MTL4 queue made at `Executor::new` (see the module docs); [`Side12`] is made from it.
pub(crate) struct Probe12 {
    queue: mtl::Mtl4Queue,
    /// [`stamp_bracket`] passed on the queue.
    stamps: bool,
}

impl Probe12 {
    /// The probe, when [`wanted`] (the GPU process counts as a foreign producer), opted in
    /// ([`hello_on`]) and Metal 4 makes a queue and an allocator (a refusal is logged).
    pub(crate) fn new(ex: &Executor) -> Option<Probe12> {
        let var = |k| vmmate_brand::var(k).ok();
        let foreign = ex.foreign_producer || gpu_process(var("VMMATE_GPU_PROCESS").as_deref());
        if !hello_on(var("VMMATE_D3D12_MTL4_HELLO").as_deref())
            || !wanted(super::mtl4_on(), ex.device.gpu_caps().metal4, foreign)
        {
            return None;
        }
        let made = (|| -> Result<mtl::Mtl4Queue, String> {
            if let Some(why) = ex.device.mtl4_commands_unavailable() {
                return Err(why);
            }
            let queue = ex.device.new_mtl4_queue("vmmate d3d12 lists")?;
            // a device that cannot make an allocator never offers the path
            ex.device.new_mtl4_allocator()?;
            Ok(queue)
        })();
        match made {
            Ok(queue) => match stamp_bracket(&ex.device, &queue) {
                Ok(()) => Some(Probe12 {
                    queue,
                    stamps: true,
                }),
                Err(BracketFail::Stamps(e)) => {
                    eprintln!("vmmate-gpu: d3d12-mtl4: native timestamps and queries off: {e}");
                    Some(Probe12 {
                        queue,
                        stamps: false,
                    })
                }
                Err(BracketFail::Wedged(e)) => {
                    eprintln!("vmmate-gpu: d3d12-mtl4: native lists off: {e}");
                    None
                }
            },
            Err(e) => {
                eprintln!("vmmate-gpu: d3d12-mtl4: native lists off: {e}");
                None
            }
        }
    }
}

/// The queue side of native lists over the executor ([`Submit12`]).
pub(crate) struct Sub<'a> {
    ex: &'a mut Executor,
    m: &'a mut Mtl12,
}

impl Submit12 for Sub<'_> {
    type B = Mtl;
    type Job = Job12;
    type Mark = Option<Mark12>;

    fn commit_classic(&mut self) -> u64 {
        self.ex.commit();
        self.ex.serial
    }

    fn next_serial(&mut self) -> u64 {
        self.ex.serial += 1;
        self.ex.serial
    }

    /// A recycled or new job, with a timestamp heap once jobs get them (a recycled job keeps
    /// its heap).
    fn open_job(&mut self) -> Result<Job12, String> {
        let retired = self.m.retired.load(Ordering::Acquire);
        let free = lock(&self.m.pool).take_free(retired)?;
        let mut job = match free {
            Some(j) => j,
            None => Job12::new(&self.ex.device, &self.m.res, MAX_PAGES)?,
        };
        if !job.has_stamps() && self.m.stamps_on(&self.ex.device) {
            let heap = timestamp_heap(&self.ex.device, STAMPS_PER_JOB);
            if let Err(e) = job.set_stamps(heap) {
                self.m
                    .log_once("stamps", format_args!("job timestamp heap: {e}"));
            }
        }
        Ok(job)
    }

    fn encode<F: Encode12<Mtl>>(&mut self, job: &mut Job12, f: &mut F) -> F::Out {
        let (mut enc, pages) = job.encoder(&self.ex.device, &self.m.res, &mut self.m.tables);
        f.run(&mut enc, pages)
    }

    fn job_mark(&self, job: &Job12) -> Option<Mark12> {
        job.mark()
    }

    fn job_failed_since(&self, job: &Job12, mark: Option<Mark12>) -> bool {
        mark.is_none_or(|m| job.failed_since(m))
    }

    fn job_discard(&mut self, job: &mut Job12, mark: Option<Mark12>) -> bool {
        let r = mark.ok_or_else(|| "no mark (a buffer was recording)".to_string());
        match r.and_then(|m| job.truncate(m)) {
            Ok(()) => true,
            Err(e) => {
                job.poison(&e);
                self.m
                    .log_once("truncate", format_args!("a refused list's buffers: {e}"));
                false
            }
        }
    }

    fn drop_job(&mut self, job: Job12) {
        let r = lock(&self.m.pool).give(job);
        if let Err(e) = r {
            self.m.log_once("recycle", format_args!("job recycle: {e}"));
        }
    }

    fn job_used(&self, job: &Job12) -> bool {
        job.buffers() > 0
    }

    fn start_waits(&mut self) {
        self.m.wait_mark = Some(mtl::hold::progress().mark());
    }

    fn wait(&mut self, w: Wait12) -> bool {
        let (event, value, slot) = match w {
            Wait12::Serial(s) => (Some(&self.ex.event), s, 0),
            Wait12::TileGate => match self.ex.copies.tiles.last() {
                Some((e, v)) => (Some(e), v, 1),
                None => (None, 0, 1),
            },
            Wait12::LayerCopies => match self.ex.copies.last() {
                Some((e, v)) => (Some(e), v, 2),
                None => (None, 0, 2),
            },
            Wait12::ComputeLane => match self.ex.mtl4_lane1_wait() {
                Some((e, v)) => (Some(e), v, 3),
                None => (None, 0, 3),
            },
        };
        let Some(event) = event else {
            return true;
        };
        if value <= self.m.waited[slot] || event.signaled_value() >= value {
            return true;
        }
        let limit = self
            .m
            .stuck
            .limit(slot, event.signaled_value(), mtl::hold::SETTLE)
            .min(self.ex.gpu_wait());
        if limit.is_zero() {
            // no time to show anything, so by itself no sign of a hang
            if self.m.stuck.missed_again(slot, mtl::hold::SETTLE) {
                self.ex.note_hang();
            }
            return false;
        }
        let mark = self.m.wait_mark.clone();
        let mark = mark.unwrap_or_else(|| mtl::hold::progress().mark());
        let t0 = vmmate_bstats::enabled().then(vmmate_bstats::unix::mono_ns);
        let reached = mtl::hold::wait_event_since(mark, event, value, limit);
        if let Some(t0) = t0 {
            let ns = vmmate_bstats::unix::mono_ns().saturating_sub(t0);
            vmmate_bstats::unix::add(vmmate_bstats::col::FW_EXEC_NS, ns);
        }
        if reached {
            self.m.waited[slot] = value;
            true
        } else {
            self.m.stuck.timed_out(slot, value);
            self.m.log_once(
                "held_wait",
                format_args!("a native group wait timed out for {w:?} value {value}"),
            );
            self.ex.note_hang();
            false
        }
    }

    fn commit_group(
        &mut self,
        mut jobs: Vec<Job12>,
        serial: u64,
        fb: &FbQueue,
    ) -> Result<(), String> {
        self.m.horizon.fetch_max(serial, Ordering::Relaxed);
        // the heaps' residency changes since their last classic draw
        for h in self.ex.heaps.map.values_mut() {
            h.commit();
        }
        let order_id = self.m.push_order(&self.ex.serials, serial);
        let work = mtl::hold::progress().begin();
        let q = fb.clone();
        let order = self.m.order.clone();
        let feedback: Feedback12 = Arc::new(move |d: Done12| {
            q.push(Fb12 {
                serial: d.serial,
                error: d.error.map(|(code, text)| format!("{text} (code {code})")),
                gpu_start: d.gpu_start,
                gpu_end: d.gpu_end,
            });
            mtl::hold::progress().ended(work);
            order.end(order_id);
        });
        mtl::hold::progress().committed(work);
        let r = Job12::commit_chain(
            &mut jobs.iter_mut().collect::<Vec<_>>(),
            &self.m.queue,
            &self.m.res,
            serial,
            Some(&feedback),
        );
        if r.is_err() {
            mtl::hold::progress().dropped(work);
            self.m.order.end(order_id);
        }
        self.m.hand_over(&self.ex.serials, serial);
        for job in jobs {
            self.drop_job(job);
        }
        r
    }

    fn signal(&mut self, serial: u64) {
        if self.m.last_ordered != serial {
            let id = self.m.push_order(&self.ex.serials, serial);
            self.m.order.end(id);
            self.m.hand_over(&self.ex.serials, serial);
        }
    }

    fn residency(&mut self, r: Resid12<'_, Mtl>, add: bool) {
        match (r, add) {
            (Resid12::Buffer(b), true) => self.m.res.add_buffer(b),
            (Resid12::Buffer(b), false) => self.m.res.remove_buffer(b),
            (Resid12::Texture(t), true) => self.m.res.add_texture(t),
            (Resid12::Texture(t), false) => self.m.res.remove_texture(t),
            (Resid12::Heap(id), true) => {
                let Some(set) = self.ex.heaps.map.get(&id).and_then(|h| h.residency()) else {
                    return;
                };
                self.m.queue.add_residency_set(set);
                self.m
                    .heap_sets
                    .entry(id)
                    .or_default()
                    .push_back(set.clone());
            }
            (Resid12::Heap(id), false) => {
                let Some(sets) = self.m.heap_sets.get_mut(&id) else {
                    return;
                };
                if let Some(set) = sets.pop_front() {
                    self.m.queue.remove_residency_set(&set);
                }
                if sets.is_empty() {
                    self.m.heap_sets.remove(&id);
                }
            }
        }
    }

    fn residency_commit(&mut self) {
        self.m.res.commit();
    }

    fn retired(&mut self, safe: u64) {
        let retired = self.m.retired.fetch_max(safe, Ordering::AcqRel).max(safe);
        let r = lock(&self.m.pool).retire(retired);
        if let Err(e) = r {
            self.m.log_once("recycle", format_args!("job recycle: {e}"));
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The encode-ahead workers' side ([`Ahead12`], S3b): jobs from the executor's pool (recycled
/// by the safe serial the executor publishes), each worker with its own argument tables.
struct Ahead {
    dev: mtl::Device,
    res: Arc<Residency12>,
    pool: Arc<Mutex<Pool12>>,
    retired: Arc<AtomicU64>,
}

impl Ahead12 for Ahead {
    type B = Mtl;
    type Job = Job12;
    type Local = Tables12;

    fn local(&self) -> Result<Tables12, String> {
        Tables12::new(&self.dev)
    }

    fn open_job(&self, stamps: bool) -> Result<Job12, String> {
        let retired = self.retired.load(Ordering::Acquire);
        let free = lock(&self.pool).take_free(retired)?;
        let mut job = match free {
            Some(j) => j,
            None => Job12::new(&self.dev, &self.res, MAX_PAGES)?,
        };
        if stamps && !job.has_stamps() {
            let heap = timestamp_heap(&self.dev, STAMPS_PER_JOB);
            if heap.is_none() || job.set_stamps(heap).is_err() {
                self.drop_job(job);
                return Err("no timestamp heap".into());
            }
        }
        Ok(job)
    }

    fn encode<F: Encode12<Mtl>>(&self, local: &mut Tables12, job: &mut Job12, f: &mut F) -> F::Out {
        let (mut enc, pages) = job.encoder(&self.dev, &self.res, local);
        f.run(&mut enc, pages)
    }

    fn job_failed(&self, job: &Job12) -> bool {
        job.failed()
    }

    fn drop_job(&self, job: Job12) {
        let _ = lock(&self.pool).give(job);
    }
}

/// The command-buffer budget for an Execute12's lists (`cbbudget`, `VMMATE_GPU_PROGRESS=1`): a
/// split ends an MTL4 command buffer between encoders; the work is booked on the group's serial
/// once it is committed.
struct Work12 {
    limit: Option<u64>,
    open: u64,
    total: u64,
}

impl Hooks12 for Work12 {
    fn note_work(&mut self, cost: u64) {
        self.open = self.open.saturating_add(cost);
        self.total = self.total.saturating_add(cost);
    }

    fn work(&self) -> u64 {
        self.total
    }

    fn book_work(&mut self, cost: u64) {
        self.total = self.total.saturating_add(cost);
    }

    fn cut_work(&mut self, to: u64) {
        self.total = self.total.min(to);
    }

    fn split_due(&mut self) -> bool {
        if self.limit.is_some_and(|l| self.open >= l) {
            self.open = 0;
            return true;
        }
        false
    }
}

/// An RTV, DSV or texture UAV as the list encoder sees it. None for views of 3D textures: their
/// layers are W planes, which ViewTarget cannot say (their lists skip as missing_id).
fn view_target(v: &View) -> Option<ViewTarget<Mtl>> {
    if v.parent.texture_type() == mtl::TextureType::D3 {
        return None;
    }
    let pf = v.texture.format();
    Some(ViewTarget::Texture {
        tex: v.texture.clone(),
        level: 0,
        slice: v.layers.first,
        slices: v.layers.count.max(1),
        width: v.texture.width(),
        height: v.texture.height(),
        samples: v.texture.samples(),
        is_depth: pf.is_depth(),
        has_stencil: pf.has_stencil(),
    })
}

/// How long [`stamp_bracket`] waits for its one command buffer.
const BRACKET_WAIT: Duration = Duration::from_secs(2);

/// Why [`stamp_bracket`] failed.
#[derive(Debug)]
enum BracketFail {
    /// The timestamps are not comparable, or could not be measured: jobs get no counter heaps
    /// and the hello offers no queries.
    Stamps(String),
    /// The queue did not finish one command buffer: the probe fails, native lists stay off
    /// (never activate on a wedged queue).
    Wedged(String),
}

/// Counter heap ticks [`stamp_bracket`] lets a tick lie outside its bracket by (the two
/// clocks are read apart).
const BRACKET_SLACK_TICKS: u64 = 4;

/// The one-job bracket self-test, run with the probe so the hello can depend on
/// it: a command-buffer timestamp committed on the side's queue, converted to ns
/// ([`ticks_ns`] at `Device::timestamp_frequency`), must lie between the GPU values
/// `sampleTimestamps` gives just before the commit and just after it completed, give or take
/// [`BRACKET_SLACK_TICKS`], since GetClockCalibration's GPU value comes from `sampleTimestamps`
/// and D3D12 timestamps must be comparable with it (probe 2026-11-27, M2: one epoch, the heap in
/// 24 MHz ticks, `sampleTimestamps` in ns). Err: why not ([`BracketFail`]).
fn stamp_bracket(dev: &mtl::Device, queue: &mtl::Mtl4Queue) -> Result<(), BracketFail> {
    let off = BracketFail::Stamps;
    let hz = dev.timestamp_frequency();
    let Some(slack) = ticks_ns(BRACKET_SLACK_TICKS, hz) else {
        return Err(off(format!("no 32-bit scale from {hz} Hz to ns")));
    };
    let heap = dev.new_timestamp_heap(1).map_err(off)?;
    let alloc = dev.new_mtl4_allocator().map_err(off)?;
    let mut cb = dev.new_mtl4_command_buffer().map_err(off)?;
    let event = dev.new_shared_event().map_err(off)?;
    let before = dev.sample_timestamps().1;
    let t0 = Instant::now();
    cb.begin(&alloc).map_err(off)?;
    cb.write_timestamp(&heap, 0).map_err(off)?;
    cb.end().map_err(off)?;
    queue.commit(&[&cb]).map_err(off)?;
    queue.signal_event(&event, 1);
    if !event.wait(1, BRACKET_WAIT) {
        // MTL4 command buffers retain neither the heap nor the allocator: still in flight,
        // they must outlive it
        std::mem::forget((heap, alloc, cb));
        return Err(BracketFail::Wedged(format!(
            "the bracket's command buffer did not finish in {:?}",
            t0.elapsed()
        )));
    }
    let after = dev.sample_timestamps().1;
    let tick = heap
        .resolve(0, 1)
        .map_err(off)?
        .first()
        .copied()
        .unwrap_or(0);
    let ns = ticks_ns(tick, hz).unwrap_or(0);
    if before.saturating_sub(slack) <= ns && ns <= after.saturating_add(slack) {
        Ok(())
    } else {
        Err(off(format!(
            "counter heap tick {tick} at {hz} Hz ({ns} ns) outside sampleTimestamps {before}..{after}"
        )))
    }
}

/// S5's kernels (`list::predicate::PREDICATE_MSL`, `list::query::QUERY_MSL`) on `dev`.
fn kernels12(dev: &mtl::Device) -> Result<Kernels12<Mtl>, String> {
    use super::list::{predicate, query};
    let kernel = |src: &str, entry: &str| {
        dev.compile(src)
            .and_then(|lib| lib.function(entry))
            .and_then(|f| dev.new_compute_pipeline(&f))
    };
    Ok(Kernels12 {
        predicate: kernel(predicate::PREDICATE_MSL, predicate::PREDICATE_ENTRY)?,
        binary: kernel(query::QUERY_MSL, query::BINARY_ENTRY)?,
        ticks: kernel(query::QUERY_MSL, query::TICKS_ENTRY)?,
    })
}

impl Side12 {
    /// The native-list side on the probe's queue: its residency set, argument tables, a job and
    /// the dummy buffer (an error leaves the path off). Reg12 starts empty: see
    /// `Executor::n12_backfill`.
    fn activate(ex: &mut Executor, probe: Probe12) -> Result<Box<Side12>, String> {
        let Probe12 { queue, stamps } = probe;
        let made = (|| -> Result<(Mtl12, Buf12<Mtl>), String> {
            let res = Arc::new(Residency12::new(&ex.device, &queue)?);
            let tables = Tables12::new(&ex.device)?;
            let mut pool = Pool12::new(POOL_KEEP + workers_n());
            // an allocator now: a device that cannot make one never offers the path
            let job = pool.take(&ex.device, &res, 0)?;
            pool.give(job)?;
            let pool = Arc::new(Mutex::new(pool));
            let buf = ex.device.new_buffer(crate::bind::DUMMY_BYTES)?;
            let dummy = Buf12 {
                addr: buf.gpu_address(),
                len: crate::bind::DUMMY_BYTES as u64,
                buf,
            };
            let m = Mtl12 {
                present_worker: None,
                queue,
                res,
                pool,
                tables,
                heap_sets: IdMap::default(),
                waited: [0; 4],
                stuck: StuckWaits::default(),
                retired: Arc::new(AtomicU64::new(0)),
                stamps: (!stamps).then_some(false),
                present_pipelines: Vec::new(),
                #[cfg(test)]
                present_phases: PresentPhases::default(),
                tiles: false,
                gate: ex.device.new_shared_event()?,
                order: Arc::new(mtl::hold::EndOrder::default()),
                last_ordered: 0,
                wait_mark: None,
                horizon: Arc::new(AtomicU64::new(0)),
                logged: HashSet::new(),
            };
            Ok((m, dummy))
        })();
        let (mut m, dummy) = made?;
        let mut native = Native12::new(&mut Sub { ex, m: &mut m }, dummy, BarrierMode::from_env());
        native.compute = compute_on(
            vmmate_brand::var("VMMATE_D3D12_MTL4_COMPUTE")
                .ok()
                .as_deref(),
        );
        native.mesh = mesh_on(vmmate_brand::var("VMMATE_D3D12_MTL4_MESH").ok().as_deref());
        native.present = ex.n12_present_on();
        // S5's kernels, once per device; without them predication and binary-query resolves
        // go to the replay
        if let Err(e) = kernels12(&ex.device).map(|k| native.set_kernels(k)) {
            eprintln!("vmmate-gpu: d3d12-mtl4: S5 kernels not built: {e}");
        }
        // encode-ahead (S3b), after the gates are final: the workers copy them
        let n = workers_n();
        if n > 0 {
            let a = Arc::new(Ahead {
                dev: ex.device.clone(),
                res: m.res.clone(),
                pool: m.pool.clone(),
                retired: m.retired.clone(),
            });
            if let Err(e) = native.start_workers(a, n) {
                eprintln!("vmmate-gpu: d3d12-mtl4: no encode-ahead workers: {e}");
            }
        }
        Ok(Box::new(Side12 {
            native,
            m,
            printed: None,
            buf_uavs: IdMap::default(),
            placed: Held12::default(),
            held: Held12::default(),
            bracket: stamps,
            coalesce: crate::allon::on_value(
                vmmate_brand::var("VMMATE_D3D12_MTL4_COALESCE")
                    .ok()
                    .as_deref(),
            ),
            exec_held: None,
        }))
    }
}

impl Executor {
    /// Runs `f` on the native side with the executor as its [`Submit12`] (the side is out of
    /// the executor meanwhile). None without the side.
    fn with_n12<R>(&mut self, f: impl FnOnce(&mut Native12<Mtl>, &mut Sub<'_>) -> R) -> Option<R> {
        let mut side = self.n12.take()?;
        self.n12_open = Some(side.native.safe(self.completed));
        let r = {
            let Side12 { native, m, .. } = &mut *side;
            // the check refuses timestamps without the kernel that scales their ticks
            native.stamps = if m.stamps_on(&self.device) && native.reg().kernels().is_some() {
                STAMPS_PER_JOB
            } else {
                0
            };
            native.set_budget(self.n12_budget());
            f(native, &mut Sub { ex: self, m })
        };
        self.n12_open = None;
        self.n12 = Some(side);
        Some(r)
    }

    /// The command-buffer budget an Execute12's lists split by, on the executor ([`Work12`]) and
    /// on the encode-ahead workers alike (one value: an encode made under another is redone).
    fn n12_budget(&self) -> Option<u64> {
        self.cb_budget.limit()
    }

    /// Whether the native side exists (one branch for the classic paths). A hook reached while
    /// the side is out for a Native12 call would be lost: a bug.
    fn n12_ready(&self) -> bool {
        debug_assert!(
            self.n12_open.is_none(),
            "an n12 hook inside a Native12 call"
        );
        self.n12.is_some()
    }

    /// Whether the native side exists, including while it is taken out for a Native12 call.
    pub(crate) fn n12_active(&self) -> bool {
        self.n12.is_some() || self.n12_open.is_some()
    }

    /// The serial of the last MTL4 group, if the native side exists.
    pub(crate) fn n12_last_group(&self) -> Option<u64> {
        self.n12.as_ref().map(|s| s.native.last_mtl4_serial())
    }

    /// PQ1: whether `VMMATE_D3D12_MTL4_PRESENT=1` (or test override) is enabled.
    pub(crate) fn n12_present_on(&self) -> bool {
        self.n12_present.unwrap_or_else(|| {
            present_on(
                vmmate_brand::var("VMMATE_D3D12_MTL4_PRESENT")
                    .ok()
                    .as_deref(),
            )
        })
    }

    /// PQ1: whether the native side is live and the MTL4 present switch is enabled.
    pub(crate) fn n12_present_on_live(&self) -> bool {
        self.n12.as_ref().is_some_and(|s| s.native.present)
    }

    /// PQ1: attempts to encode and present an in-CB layer frame (`take`) on the Metal 4 queue
    /// instead of opening a classic command buffer.
    ///
    /// Returns `Err(take)` when the switch is off, the native side is inactive, or any
    /// eligibility/setup/encode/pre-check refused before queue submission — the caller then runs
    /// classic `present_layer_in_cb` with the exact same `take`.
    pub(crate) fn try_present_layer_mtl4(
        &mut self,
        tex_id: u32,
        tex: &Arc<mtl::Texture>,
        feed: &Arc<crate::LayerFeed>,
        take: crate::feed::InCb,
        sharp: f32,
    ) -> Result<(), crate::feed::InCb> {
        if !self.n12_present_on_live() {
            return Err(take);
        }
        let check = PresentCheck {
            serial: self.serial,
            classic_open: self.cb_used
                || self.batch_used
                || self.cb.is_some()
                || self.batch.prologue.is_some()
                || self.pass.is_some(),
            lane1: self.lane1_active() || self.lanes.as_ref().is_some_and(|l| l.parked_cb_used()),
            dump: self.dump.is_some(),
            pending_draws: self.copies.has_pending_draws(),
            held_clears: !self.held_clears.is_empty(),
            pending_occlusion: self.occl.as_ref().is_some_and(|o| o.tracker.busy()),
            so_marked: self.so_marked,
            gpu_hung: self.gpu_hung(),
            sharpen: sharp > 0.0,
            capture: take.capture,
        };
        let take_n = take.n;
        let mut ops = MtlPresentOps {
            tex,
            feed,
            format: take.format,
            posted_ns: take.posted_ns,
            flushes: feed.flushes(),
            take: Some(take),
            pso: None,
            layer_res: None,
            target: None,
            keep: None,
        };
        let out = self
            .with_n12(|n, sub| n.present_layer(sub, &mut ops, tex_id, check))
            .unwrap_or(PresentOut::Off);
        match out {
            PresentOut::Off | PresentOut::Fallback(_) => {
                Err(ops.take.take().expect("unconsumed spare drawable"))
            }
            PresentOut::Committed(s) => {
                if cbbudget::progress_on() {
                    self.cb_budget.committed(s, false);
                }
                if let Some(w) = &self.warm {
                    w.note_commit(s);
                }
                if let Some(side) = self.n12.as_ref() {
                    self.copies.d12n.arm(&side.m.gate, s);
                }
                feed.in_cb_committed_n(take_n, tex, None, (&self.event, s));
                self.zc_waits(feed, Some(tex));
                if !self.layer_incb.logged && crate::shader::profiling() {
                    self.layer_incb.logged = true;
                    eprintln!(
                        "vmmate-gpu: texture {}x{} presents on the Metal 4 queue (in-CB)",
                        tex.width(),
                        tex.height()
                    );
                }
                self.stats.layer_incb_presents += 1;
                self.stats.layer_zero_copies += 1;
                Ok(())
            }
            PresentOut::Failed(s) => {
                if let Some(side) = self.n12.as_ref() {
                    self.copies.d12n.arm(&side.m.gate, s);
                }
                feed.in_cb_committed_n(take_n, tex, None, (&self.event, s));
                self.zc_waits(feed, Some(tex));
                self.stats.layer_incb_misses += 1;
                Ok(())
            }
        }
    }

    /// Waits up to `wait` for the last MTL4 group until the gate reaches it ([`last_group_done`]), on the gate
    /// event (only the MTL4 queue signals it, in group order; the executor event takes classic
    /// signals too), draining native feedback before and during the wait so a failed group that
    /// never signalled the gate returns its GPU error instead of timing out.
    pub(crate) fn n12_wait_last_group(&mut self, wait: Duration) -> Result<(), GroupWaitErr> {
        let Some(side) = self.n12.as_ref() else {
            return Ok(());
        };
        let g = side.native.last_mtl4_serial();
        if last_group_done(g, side.m.gate.signaled_value()) {
            return Ok(());
        }
        wait_group_loop(
            self,
            g,
            wait,
            WAIT_POLL,
            |ex| {
                if let Some(msg) = ex.n12_retire_for(Some(g), None) {
                    return GroupState::Failed(msg);
                }
                let Some(side) = ex.n12.as_ref() else {
                    return GroupState::Done;
                };
                if last_group_done(g, side.m.gate.signaled_value()) {
                    GroupState::Done
                } else {
                    GroupState::Running
                }
            },
            |ex, slice| {
                ex.n12
                    .as_ref()
                    .is_none_or(|side| side.m.gate.wait(g, slice))
            },
        )
    }

    /// Whether the probe's [`stamp_bracket`] passed (the hello's queries bit).
    pub(crate) fn n12_stamps_ok(&self) -> bool {
        match (&self.n12_probe, &self.n12) {
            (Some(p), _) => p.stamps,
            (None, Some(side)) => side.bracket,
            (None, None) => false,
        }
    }

    /// Tests: per-phase nanosecond accumulators for MTL4 layer presents on the executor thread.
    #[cfg(test)]
    pub(crate) fn n12_present_phases(&self) -> PresentPhases {
        self.n12
            .as_ref()
            .map_or(PresentPhases::default(), |s| s.m.present_phases)
    }

    /// Tests: the compute-lane value the MTL4 queue last waited for (`Sub::wait`'s slot 3) and the
    /// gate event's value (the last group that finished).
    #[cfg(test)]
    pub(crate) fn n12_lane_waited(&self) -> Option<(u64, u64)> {
        let s = self.n12.as_ref()?;
        Some((s.m.waited[3], s.m.gate.signaled_value()))
    }

    /// The first 1.39 record: the side is made from the probe and takes over the executor's
    /// objects (a failure is logged once; the records are then Unsupported).
    fn n12_activate(&mut self) {
        let Some(probe) = self.n12_probe.take() else {
            return;
        };
        match Side12::activate(self, probe) {
            Ok(side) => {
                self.n12 = Some(side);
                self.spec_stop_n12();
                self.n12_backfill();
            }
            Err(e) => {
                eprintln!("vmmate-gpu: d3d12-mtl4: native lists off (they replay): {e}");
                self.n12_failed = true;
            }
        }
    }

    /// Reg12 entries and residency for what the executor made before the side existed, through
    /// the same hooks as at create ([`Fill12`] order), and the tile memory's residency set.
    fn n12_backfill(&mut self) {
        let mut fill: Vec<Fill12> = self
            .objects
            .iter()
            .filter_map(|(&id, o)| match o {
                Object::Buffer(_) => Some(Fill12::Buffer(id)),
                Object::Texture(..) => Some(Fill12::Texture(id)),
                Object::View(v) => Some(Fill12::View {
                    id,
                    resource: v.resource,
                }),
                Object::Uav(u) => Some(Fill12::View {
                    id,
                    resource: u.resource,
                }),
                Object::Heap(Some(_)) => Some(Fill12::Placed(id)),
                _ => None,
            })
            .chain(self.heaps.map.keys().map(|&id| Fill12::Heap(id)))
            .collect();
        fill.sort_unstable();
        for f in fill {
            match f {
                Fill12::Buffer(id) => self.n12_buffer(id),
                Fill12::Texture(id) => self.n12_texture(id),
                Fill12::View { id, resource } => self.n12_view(id, resource),
                Fill12::Placed(id) => self.n12_placed(id),
                Fill12::Heap(id) => self.n12_heap(id),
            }
        }
        self.n12_tiles();
    }

    /// A placement heap was created: its MTLHeap joins the residency set (resources placed in
    /// it are resident through it).
    pub(crate) fn n12_placed(&mut self, id: u32) {
        if !self.n12_ready() {
            return;
        }
        let (Some(side), Some(Object::Heap(Some(h)))) = (self.n12.as_mut(), self.objects.get(&id))
        else {
            return;
        };
        side.m.res.add_heap(&h.heap);
        side.native.resident_changed();
    }

    /// A placement heap was destroyed: it leaves the residency set once its Destroy is safely
    /// complete (the front destroys it only after every resource placed in it).
    pub(crate) fn n12_placed_gone(&mut self, h: Arc<bind::PlacedHeap>) {
        if !self.n12_ready() {
            return;
        }
        let epoch = self.encoding_serial();
        if let Some(s) = self.n12.as_mut() {
            s.placed.hold(epoch, h);
        }
    }

    /// The tile memory's residency set joins the MTL4 queue (once; it may be made after the
    /// side).
    pub(crate) fn n12_tiles(&mut self) {
        if !self.n12_ready() {
            return;
        }
        let Some(side) = self.n12.as_mut() else {
            return;
        };
        if side.m.tiles {
            return;
        }
        let Some(set) = self.tiles.residency() else {
            return;
        };
        let set = set.lock().unwrap_or_else(|e| e.into_inner());
        side.m.queue.add_residency_set(&set);
        side.m.tiles = true;
    }

    /// The completed serial the classic release paths may use (pool, descriptor heap graves):
    /// `completed`, clamped below a group whose commit feedback is outstanding.
    pub(crate) fn release_serial(&self) -> u64 {
        match (&self.n12, self.n12_open) {
            (Some(s), _) => s.native.safe(self.completed),
            (None, Some(safe)) => safe.min(self.completed),
            (None, None) => self.completed,
        }
    }

    /// `release_after_gpu` of `value` after `serial`: held by the native side while a group at
    /// or before `serial` has no feedback (the event may pass a running group); else handed back.
    pub(crate) fn n12_hold(&mut self, serial: u64, value: Box<dyn Send>) -> Option<Box<dyn Send>> {
        debug_assert!(
            self.n12_open.is_none(),
            "a held release inside a Native12 call"
        );
        let Some(side) = self.n12.as_mut() else {
            return Some(value);
        };
        if side.native.safe(serial) == serial {
            return Some(value);
        }
        side.held.hold(serial, value);
        None
    }

    /// Hands every held release to the reaper (bounded waits on the event: the hang latch,
    /// shutdown).
    pub(crate) fn n12_unhold(&mut self) {
        let Some(side) = self.n12.as_mut() else {
            return;
        };
        for (serial, v) in side.held.take_all() {
            self.reaper
                .release_after(self.event.retained(), serial, Vec::new(), v);
        }
    }

    /// The 1.39 Ext records.
    pub(crate) fn exec_ext12(&mut self, op: u16, cmd: Ext<'_>) -> Result<(), ExecError> {
        let bad = |what| ExecError::BadValue { op, what };
        if matches!(
            cmd,
            Ext::ListClosed { .. } | Ext::AllocReset { .. } | Ext::Pso12 { .. }
        ) && self.foreign_producer
        {
            return Err(bad("producer memory of another process"));
        }
        if self.n12.is_none() {
            self.n12_activate();
        }
        // a held Execute12 runs before any record that could change what it reads (S6); its
        // failure is reported and this record still runs (its ack or verdict is stored)
        if self
            .n12
            .as_deref()
            .and_then(|s| s.exec_held.as_ref())
            .is_some_and(|(_, _, held)| !passes_held(&cmd, held))
            && let Err(e) = self.flush_exec12()
        {
            self.report(e);
        }
        let Some(side) = self.n12.as_mut() else {
            // the side could not be made after the hello offered native lists: every list and
            // pipeline is refused in its word, so the producer replays them, and allocator resets are
            // still acknowledged so their arena pages come back
            if self.n12_failed {
                // SAFETY: the in-process producer (word-carrying records from a foreign one were
                // refused above), whose words live as long as the device.
                let mut w = unsafe { RawAck::new() };
                match cmd {
                    Ext::ListClosed {
                        list,
                        generation,
                        flags,
                        word,
                        device,
                        ..
                    } => {
                        let code = if flags & list_flags::CHECK != 0 {
                            verdict::CHECK_FAIL
                        } else {
                            verdict::FAILED
                        };
                        w.store(word, verdict::list(list, generation, code));
                        w.store(device, verdict::DEVICE_OFF);
                    }
                    Ext::Execute12 { lists, .. } => {
                        if self.n12_failed_lost == 0 {
                            eprintln!(
                                "vmmate-gpu: d3d12-mtl4: Execute12 without the native side: its lists are lost (d12n_lost)"
                            );
                        }
                        self.n12_failed_lost += lists.len() as u64;
                    }
                    Ext::Pso12 { id, word, .. } => {
                        w.store(word, verdict::pso(id, verdict::PSO_REFUSED));
                    }
                    Ext::AllocReset { epoch, ack, .. } if ack != 0 => {
                        if !ack.is_multiple_of(8) {
                            return Err(bad("alloc_reset ack"));
                        }
                        w.store(ack, epoch);
                    }
                    _ => {}
                }
                return Ok(());
            }
            return Err(ExecError::Unsupported {
                op,
                what: "D3D12 native lists (hello bit D3D12_MTL4 not set)",
            });
        };
        let native = &mut side.native;
        match cmd {
            Ext::ListClosed {
                list,
                generation,
                alloc,
                n_cmds,
                flags,
                word,
                device,
                ranges,
            } => {
                // SAFETY: the side exists only for the in-process producer (`wanted`;
                // `forbid_producer_memory` drops it): its verdict words live as long as the device
                // and its arena pages stay mapped until their allocator's reset is acknowledged.
                let mut w = unsafe { RawAck::new() };
                // SAFETY: as for the words: the in-process producer's ranges stay mapped until
                // their allocator's next AllocReset is acknowledged.
                unsafe {
                    native.list_closed(
                        list,
                        generation,
                        alloc,
                        n_cmds,
                        flags,
                        word,
                        device,
                        ranges.iter(),
                        &mut w,
                    )
                }
                .map_err(bad)
            }
            Ext::AllocReset { alloc, epoch, ack } => {
                // SAFETY: the side exists only for the in-process producer (`wanted`;
                // `forbid_producer_memory` drops it), whose ack words live as long as the device.
                let mut w = unsafe { RawAck::new() };
                native.alloc_reset(alloc, epoch, ack, &mut w).map_err(bad)
            }
            Ext::RootSig12 {
                id,
                flags,
                size,
                params,
                ranges,
                samplers,
            } => {
                let params: Vec<_> = params.iter().collect();
                let ranges: Vec<_> = ranges.iter().collect();
                let samplers: Vec<_> = samplers.iter().collect();
                native
                    .root_sig12(id, flags, size, &params, &ranges, &samplers)
                    .map_err(bad)
            }
            Ext::Va12 {
                va,
                len,
                buffer,
                offset,
                flags,
            } => {
                native.va12(va, len, buffer, offset).map_err(bad)?;
                va12_mark(&self.objects, buffer, flags);
                Ok(())
            }
            Ext::Pso12 { id, word, desc } => {
                // SAFETY: as for ListClosed (the producer's words live as long as the device).
                let mut w = unsafe { RawAck::new() };
                let entry = native.pso12(id, word, &desc, &mut w).map_err(bad)?;
                let layout = match &*entry {
                    Obj12::Pso(p) => p.layout.clone(),
                    _ => Err(Arc::from("not a Pso12 entry")),
                };
                let inputs = self.pso12_inputs(desc, layout);
                self.queue_pso12(inputs, entry);
                Ok(())
            }
            Ext::Execute12 { queue, lists } => {
                if !side.coalesce {
                    return self.execute12(op, queue, lists.iter().collect());
                }
                let incoming: Vec<ListRef> = lists.iter().collect();
                let last = side
                    .exec_held
                    .as_ref()
                    .filter(|(_, q, _)| *q == queue)
                    .and_then(|(_, _, held)| held.last().copied());
                // SAFETY: as for execute12 below (the held list's ranges stay mapped until its
                // allocator's reset, which would have run the held Execute12 first).
                let last_suspends = last.is_some_and(|r| unsafe { side.native.ends_suspending(r) });
                if let Some((_, q, held)) = side.exec_held.as_mut()
                    && joins(*q, held, queue, &incoming, last_suspends)
                {
                    held.extend(incoming);
                    side.native.note_coalesced();
                    return Ok(());
                }
                match side.exec_held.replace((op, queue, incoming)) {
                    Some((op, queue, lists)) => self.execute12(op, queue, lists),
                    None => Ok(()),
                }
            }
            _ => Err(ExecError::Unsupported {
                op,
                what: "not a 1.39 record",
            }),
        }
    }

    /// Runs the Execute12 held for coalescing, if any (S6): before any record that may not pass
    /// it, at the drain's end and on the drain's errors. An error of a merged group names the op
    /// of its first Execute12 only (every member's lists are in the one call).
    pub(crate) fn flush_exec12(&mut self) -> Result<(), ExecError> {
        match self.n12.as_mut().and_then(|s| s.exec_held.take()) {
            Some((op, queue, lists)) => self.execute12(op, queue, lists),
            None => Ok(()),
        }
    }

    /// Execute12: the M1 order (classic commit, MTL4 waits, the group, its signal), then the
    /// classic gate and the budget's booking of the group.
    fn execute12(&mut self, op: u16, queue: u32, lists: Vec<ListRef>) -> Result<(), ExecError> {
        let mut work = Work12 {
            limit: self.n12_budget(),
            open: 0,
            total: 0,
        };
        // SAFETY: the side exists only for the in-process producer, whose arena pages stay
        // mapped until their allocator's reset is acknowledged (Native12::execute12's contract).
        // SAFETY (the words): as for ListClosed.
        let mut w = unsafe { RawAck::new() };
        let r = self.with_n12(|n, sub| {
            // SAFETY: as above.
            unsafe { n.execute12(sub, &mut work, &mut w, queue, lists) }
        });
        match r {
            Some(Ok(Some(s))) => {
                if cbbudget::progress_on() {
                    self.cb_budget.note_work(work.total);
                    self.cb_budget.committed(s, false);
                }
                if let Some(side) = self.n12.as_ref() {
                    self.copies.d12n.arm(&side.m.gate, s);
                }
                Ok(())
            }
            Some(Ok(None)) | None => Ok(()),
            Some(Err(what)) => Err(ExecError::BadValue { op, what }),
        }
    }

    /// The executor objects a Pso12Desc names (0: none), or why the build cannot run (an id
    /// that is not of its kind, a shader whose translation failed): the build then fails, so
    /// the lists binding it replay, not the record.
    fn pso12_inputs(&self, desc: Pso12Desc, layout: Layout12) -> Result<Pso12Inputs, Arc<str>> {
        let wrong =
            |id: u32, kind: &str| Arc::from(format!("Pso12 {kind} {id}: unknown or another kind"));
        let mut created: [Option<crate::shader::Created>; 8] = Default::default();
        for (slot, &id) in created.iter_mut().zip(&desc.shaders) {
            if id == 0 {
                continue;
            }
            *slot = match self.objects.get(&id) {
                Some(Object::Shader(c)) => Some(c.clone()),
                _ => return Err(wrong(id, "shader")),
            };
        }
        let get = |id: u32| (id != 0).then(|| self.objects.get(&id));
        let input_layout = match get(desc.input_layout) {
            None => None,
            Some(Some(Object::InputLayout(l))) => Some(l.clone()),
            Some(_) => return Err(wrong(desc.input_layout, "input layout")),
        };
        let blend = match get(desc.blend) {
            None => None,
            Some(Some(Object::Blend(b))) => Some(**b),
            Some(_) => return Err(wrong(desc.blend, "blend state")),
        };
        let raster = match get(desc.raster) {
            None => None,
            Some(Some(Object::Rasterizer(r))) => Some(*r),
            Some(_) => return Err(wrong(desc.raster, "rasterizer state")),
        };
        let depth = match get(desc.depth) {
            None => None,
            Some(Some(Object::DepthStencil(d))) => Some(d.clone()),
            Some(_) => return Err(wrong(desc.depth, "depth-stencil state")),
        };
        Ok(Pso12Inputs {
            desc,
            layout,
            shaders: Default::default(),
            created,
            input_layout,
            blend,
            raster,
            depth,
        })
    }

    /// Hands a Pso12 build to the prewarm workers (`entry`: the Arc owning the build slot).
    /// Inputs that could not be resolved fail the slot at once (lists binding it replay as
    /// pso_failed without the M3 wait); without prewarm workers it is built here.
    fn queue_pso12(&mut self, inputs: Result<Pso12Inputs, Arc<str>>, entry: Arc<Obj12<Mtl>>) {
        let Obj12::Pso(p) = &*entry else {
            return;
        };
        let inputs = match inputs {
            Ok(i) => i,
            Err(e) => {
                p.slot.build_on_worker(|| Err(e));
                return;
            }
        };
        match self.prewarm.as_mut() {
            Some(pw) => {
                pw.queue_pso12(&self.device, inputs, entry.clone());
            }
            None => {
                let mut inputs = inputs;
                p.slot
                    .build_on_worker(|| match inputs.resolve(super::pso::SHADER_WAIT) {
                        Err(e) => Err(e),
                        Ok(()) => super::pso::build_pso12(&self.device, &inputs),
                    });
            }
        }
    }

    /// The Reg12 entry of buffer object `id`; from now on the buffer follows the native write
    /// horizon.
    fn n12_buf(&self, id: u32) -> Option<Buf12<Mtl>> {
        let Object::Buffer(b) = self.objects.get(&id)? else {
            return None;
        };
        if let Some(s) = &self.n12 {
            b.follow_native(&s.m.horizon);
        }
        Some(Buf12 {
            buf: b.buffer.clone(),
            addr: b.buffer.gpu_address(),
            len: b.len,
        })
    }

    /// A buffer was created: its Reg12 entry (resident from now on).
    pub(crate) fn n12_buffer(&mut self, id: u32) {
        if !self.n12_ready() {
            return;
        }
        if let Some(b) = self.n12_buf(id) {
            self.with_n12(|n, sub| n.insert(sub, id, Obj12::Buffer(b)));
        }
    }

    /// Buffer `id`'s storage moved (BufferMemory, an update's rename, a CB grow). H4: Native12
    /// takes `&mut self` for the switch, so no job is open. Va12 placements name the id, so they
    /// follow the switch; the producer sends Va12 again only after its own BufferMemory, and
    /// `buffer_moved` hands the upload flag to the new storage.
    pub(crate) fn n12_buffer_moved(&mut self, id: u32) {
        if !self.n12_ready() {
            return;
        }
        let Some(b) = self.n12_buf(id) else {
            return;
        };
        let epoch = self.encoding_serial();
        self.with_n12(|n, sub| {
            if n.reg().get(id).is_none() {
                n.insert(sub, id, Obj12::Buffer(b));
            } else if !n.switch_buffer(sub, id, b, epoch) {
                sub.m.log_once(
                    "switch",
                    format_args!("buffer {id} moved; Reg12 kept the old storage"),
                );
            }
        });
        // buffer UAVs name the buffer entry: made again on the new one
        let uavs = self
            .n12
            .as_mut()
            .and_then(|s| s.buf_uavs.get(&id).cloned())
            .unwrap_or_default();
        for u in uavs {
            self.n12_remade(u);
        }
    }

    /// A texture was created: its Reg12 entry.
    pub(crate) fn n12_texture(&mut self, id: u32) {
        if !self.n12_ready() {
            return;
        }
        // Native D3D12 PSOs pre-compile `Depth32FloatStencil8` from `d.dsv_format`: promote any
        // pre-existing lazy `Depth32Float` texture before registering it in `Reg12`.
        if !self.tbdr.lazy_depth.is_empty()
            && let Some(Object::Texture(t, _)) = self.objects.get(&id)
            && self.tbdr.lazy_depth.is_lazy(crate::tbdr::spec_id(t))
        {
            let t = t.clone();
            if let Err(e) = self.upgrade_depth_stencil_arc(
                0,
                t,
                vmmate_gpucmd::lazydepth::UpgradeReason::N12,
                false,
            ) {
                self.report(e);
                return;
            }
        }
        let Some(Object::Texture(t, _)) = self.objects.get(&id) else {
            return;
        };
        let pf = t.format();
        let tex = Tex12 {
            tex: t.clone(),
            width: t.width(),
            height: t.height(),
            depth: t.depth(),
            layers: t.slices().max(1),
            mips: t.levels().max(1),
            samples: t.samples().max(1),
            block_h: pf.block_dim(),
            block_w: pf.block_dim(),
            block_bytes: pf.bytes_per_pixel() as u32,
            is_depth: pf.is_depth(),
            has_stencil: pf.has_stencil(),
        };
        self.with_n12(|n, sub| n.insert(sub, id, Obj12::Texture(tex)));
    }

    /// A view was created: RTVs, DSVs and UAVs get their Reg12 entry (`resource`: the viewed
    /// resource's id).
    pub(crate) fn n12_view(&mut self, id: u32, resource: u32) {
        if !self.n12_ready() {
            return;
        }
        // Promote any orphaned live view (DSV, UAV, or depth SRV whose parent texture object was
        // destroyed before `n12_activate()` backfilled `Reg12`) so `Reg12` never caches
        // `Depth32Float` and `lazy_depth` drains cleanly once `n12` activates (L2).
        if !self.tbdr.lazy_depth.is_empty() {
            let lazy_parent = match self.objects.get(&id) {
                Some(Object::View(v))
                    if self
                        .tbdr
                        .lazy_depth
                        .is_lazy(crate::tbdr::spec_id(&v.parent)) =>
                {
                    Some(v.parent.clone())
                }
                Some(Object::Uav(u)) => match &u.target {
                    crate::compute::UavTarget::Texture(v)
                        if self
                            .tbdr
                            .lazy_depth
                            .is_lazy(crate::tbdr::spec_id(&v.parent)) =>
                    {
                        Some(v.parent.clone())
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some(parent) = lazy_parent
                && let Err(e) = self.upgrade_depth_stencil_arc(
                    0,
                    parent,
                    vmmate_gpucmd::lazydepth::UpgradeReason::N12,
                    false,
                )
            {
                self.report(e);
                return;
            }
        }
        let Some(side) = self.n12.as_ref() else {
            return;
        };
        let target = match self.objects.get(&id) {
            Some(Object::View(v)) if v.kind != ViewKind::ShaderResource => view_target(v),
            Some(Object::Uav(u)) => match &u.target {
                crate::compute::UavTarget::Texture(v) => view_target(v),
                crate::compute::UavTarget::Buffer { offset, size, .. } => {
                    let Some(buf) = side.native.reg().get(resource) else {
                        return;
                    };
                    if !matches!(*buf, Obj12::Buffer(_)) {
                        return;
                    }
                    Some(ViewTarget::Buffer {
                        buf,
                        offset: *offset,
                        len: *size,
                    })
                }
            },
            _ => None,
        };
        let Some(target) = target else {
            return;
        };
        if let (ViewTarget::Buffer { .. }, Some(s)) = (&target, self.n12.as_mut()) {
            s.buf_uavs.entry(resource).or_default().insert(id);
        }
        self.with_n12(|n, sub| n.insert(sub, id, Obj12::View(View12 { resource, target })));
    }

    /// Object `id` changed storage in place (a texture upgrade, `views`): its Reg12 entry is
    /// made again (the old one resolves until its reap).
    pub(crate) fn n12_remade(&mut self, id: u32) {
        if !self.n12_ready() {
            return;
        }
        let Some(old) = self.n12.as_ref().and_then(|s| s.native.reg().get(id)) else {
            return;
        };
        let resource = match &*old {
            Obj12::View(v) => Some(v.resource),
            Obj12::Texture(_) => None,
            _ => return,
        };
        self.n12_destroy(id);
        match resource {
            Some(r) => self.n12_view(id, r),
            None => self.n12_texture(id),
        }
    }

    /// A descriptor heap was created: its Reg12 entry, and its residency set on the MTL4 queue
    /// (a heap Metal gave no set gets no entry: lists naming it fail their check as missing_id and replay).
    pub(crate) fn n12_heap(&mut self, id: u32) {
        if !self.n12_ready() {
            return;
        }
        let Some(h) = self.heaps.map.get(&id) else {
            return;
        };
        if h.residency().is_none() {
            return;
        }
        let heap = Heap12 {
            addr: h.address(),
            count: h.count,
            version: h.uid(),
            mirrored: true,
        };
        self.with_n12(|n, sub| n.insert(sub, id, Obj12::Heap(heap)));
    }

    /// Destroy of `id`: its Reg12 entry resolves until the encoding serial completed. True if
    /// Reg12 knew it (Pso12 and RootSig12 ids live only there).
    pub(crate) fn n12_destroy(&mut self, id: u32) -> bool {
        if !self.n12_ready() {
            return false;
        }
        let epoch = self.encoding_serial();
        self.n12.as_mut().is_some_and(|s| {
            s.buf_uavs.remove(&id);
            if let Some(Obj12::View(v)) = s.native.reg().get(id).as_deref()
                && let Some(uavs) = s.buf_uavs.get_mut(&v.resource)
            {
                uavs.remove(&id);
            }
            s.native.destroy(id, epoch)
        })
    }

    /// At the end of `retire`: the classic gate's outcome, then the native side's retire
    /// (feedback, reaps, job recycling) and its actions.
    pub(crate) fn n12_retire(&mut self) {
        let _ = self.n12_retire_for(None, Some(Duration::from_secs(u64::from(GATE_TIMEOUT_S))));
    }

    /// Native retire shared by [`Self::n12_retire`] and [`Self::n12_wait_last_group`]. When
    /// `wait_group` matches a failed group's serial, returns its GPU error to the waiting sync
    /// instead of reporting it twice; when `gate_drain` is None, skips the separate gate-timeout
    /// drain wait because the caller is already waiting on the gate within its own budget.
    fn n12_retire_for(
        &mut self,
        wait_group: Option<u64>,
        gate_drain: Option<Duration>,
    ) -> Option<String> {
        let hung = self.gpu_hung();
        let side = self.n12.as_mut()?;
        if std::mem::take(&mut self.copies.d12n.fired) {
            let _ = side.native.take_classic_wait();
        }
        // a classic batch that could not wait runs beside the group: native lists go to the
        // replay from here on (not the hang latch: completion keeps needing the group's
        // feedback, so nothing the group reads is reaped early)
        let failed = std::mem::take(&mut self.copies.d12n.failed);
        for _ in 0..failed {
            side.native.classic_wait_failed();
        }
        // the event was read first (retire's start): an expired gate wait is seen exactly, and
        // the groups still running drain before any more classic work (the replays from now on)
        // can go out beside them
        // once the hang latch is set the drain would only add a second timeout
        if side
            .native
            .note_gate(self.completed, side.m.gate.signaled_value())
            && !hung
            && let Some(wait) = gate_drain
        {
            let last = side.native.last_mtl4_serial();
            if !side.m.gate.wait(last, wait) {
                side.m.log_once(
                    "drain",
                    format_args!("groups up to {last} did not finish within the gate timeout"),
                );
            }
        }
        // a hang a real wait latched: completion follows the event alone, and what the side
        // holds for its groups is leaked (a hung group may still read it; MTL4 buffers retain
        // nothing)
        if self.gpu_hung()
            && let Some(s) = self.n12.as_mut()
        {
            s.native.forget_feedback();
            std::mem::forget(s.held.take_all());
        }
        let completed = self.completed;
        let acts = self
            .with_n12(|n, sub| n.retire(sub, completed))
            .unwrap_or_default();
        let mut waited_err = None;
        for a in acts {
            match a {
                Retire12::Finished { serial, gpu_s } => {
                    self.stats.gpu_us += (gpu_s * 1e6) as u64;
                    if cbbudget::progress_on() {
                        self.cb_budget.finished(serial, gpu_s);
                    }
                }
                Retire12::Failed { serial, msg } => {
                    self.note_cb_failed(serial, &msg);
                    if wait_group == Some(serial) {
                        waited_err = Some(msg);
                    } else {
                        self.report(ExecError::Metal {
                            op: cmd_op::FENCE,
                            msg,
                        });
                    }
                }
                Retire12::CpuSignal(s) => {
                    self.completed = self.completed.max(s);
                }
            }
        }
        if let Some(side) = self.n12.as_mut() {
            // SAFETY: as for ListClosed (the producer's words live as long as the device).
            side.native.publish(&mut unsafe { RawAck::new() });
            let safe = side.m.retired.load(Ordering::Acquire);
            for h in side.placed.due(safe) {
                side.m.res.remove_heap(&h.heap);
                side.native.resident_changed();
            }
            drop(side.held.due(safe));
        }
        waited_err
    }

    /// The native-list counter line: at most once a second while profiling and when it
    /// changed, and at release (`last`) when anything was counted.
    pub(crate) fn n12_log(&mut self, last: bool) {
        let Some(side) = self.n12.as_mut() else {
            return;
        };
        let c = side.native.counters();
        if c == &Counters12::default() || side.printed.as_ref().is_some_and(|(_, p)| p == c) {
            return;
        }
        let due = last
            || (crate::shader::profiling()
                && side
                    .printed
                    .as_ref()
                    .is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(1)));
        if !due {
            return;
        }
        eprintln!("vmmate-gpu: {}", c.line());
        side.printed = Some((Instant::now(), c.clone()));
    }
}

/// Keeps the drawable, its render-target texture, and the layer's residency set alive until the
/// MTL4 commit feedback fires on Metal's thread (PQ1 H3: never held to `Executor::retire()`).
struct PresentKeep {
    drawable: mtl::Drawable,
    _target: Arc<mtl::Texture>,
    _layer_res: mtl::ResidencySet,
}

struct MtlPresentOps<'a> {
    tex: &'a Arc<mtl::Texture>,
    feed: &'a Arc<crate::LayerFeed>,
    format: mtl::PixelFormat,
    posted_ns: u64,
    flushes: bool,
    take: Option<crate::feed::InCb>,
    pso: Option<Arc<mtl::RenderPipeline>>,
    layer_res: Option<mtl::ResidencySet>,
    target: Option<Arc<mtl::Texture>>,
    keep: Option<Arc<PresentKeep>>,
}

impl<'a> PresentOps12<Sub<'_>> for MtlPresentOps<'a> {
    fn tex_matches(&self, obj: &Obj12<Mtl>) -> bool {
        matches!(obj, Obj12::Texture(t) if Arc::ptr_eq(&t.tex, self.tex))
    }

    fn prepare(&mut self, sub: &mut Sub<'_>) -> bool {
        let Some(res) = self.feed.layer_residency_set() else {
            return false;
        };
        let Ok(pso) = sub.m.present_pipeline(&sub.ex.device, self.format) else {
            return false;
        };
        self.layer_res = Some(res);
        self.pso = Some(pso);
        true
    }

    fn encode_present(&mut self, sub: &mut Sub<'_>, job: &mut Job12) -> bool {
        let (Some(take), Some(pso), Some(layer_res)) = (&self.take, &self.pso, &self.layer_res)
        else {
            return false;
        };
        let size = take.drawable.size();
        let target = Arc::new(take.drawable.texture(size, self.format));
        self.target = Some(target.clone());
        let (mut enc, pages) = job.encoder(&sub.ex.device, &sub.m.res, &mut sub.m.tables);
        let ok = encode_present_cmds(
            &mut enc,
            pages,
            &target,
            size,
            pso,
            self.tex.gpu_resource_id(),
            |enc| enc.use_extra_residency(layer_res),
        );
        ok && enc.error().is_none()
    }

    fn can_commit(&self, sub: &Sub<'_>, job: &Job12) -> bool {
        job.can_commit(&sub.m.queue).is_ok()
    }

    fn wait_for_drawable(&mut self, sub: &mut Sub<'_>) {
        if let Some(take) = &self.take {
            #[cfg(test)]
            let t = Instant::now();
            sub.m.queue.wait_for_drawable(&take.drawable);
            #[cfg(test)]
            {
                sub.m.present_phases.wait_drw_ns = sub
                    .m
                    .present_phases
                    .wait_drw_ns
                    .saturating_add(t.elapsed().as_nanos() as u64);
            }
        }
    }

    fn commit_present(
        &mut self,
        sub: &mut Sub<'_>,
        mut job: Job12,
        serial: u64,
        fb: &FbQueue,
    ) -> Result<(), String> {
        let Some(take) = self.take.take() else {
            sub.drop_job(job);
            return Err("missing drawable".into());
        };
        let (Some(target), Some(layer_res)) = (self.target.take(), self.layer_res.take()) else {
            sub.drop_job(job);
            return Err("missing present target or residency set".into());
        };
        let keep = Arc::new(PresentKeep {
            drawable: take.drawable,
            _target: target,
            _layer_res: layer_res,
        });
        sub.m.horizon.fetch_max(serial, Ordering::Relaxed);
        let order_id = sub.m.push_order(&sub.ex.serials, serial);
        let work = mtl::hold::progress().begin();
        let keep_fb = Arc::new(Mutex::new(Some(keep.clone())));
        let q = fb.clone();
        let order = sub.m.order.clone();
        let feedback: Feedback12 = Arc::new(move |d: Done12| {
            // H3: release the drawable immediately on Metal's feedback thread so the layer's
            // 3 drawables recycle without waiting for Executor::retire().
            drop(keep_fb.lock().unwrap_or_else(|e| e.into_inner()).take());
            q.push(Fb12 {
                serial: d.serial,
                error: d.error.map(|(code, text)| format!("{text} (code {code})")),
                gpu_start: d.gpu_start,
                gpu_end: d.gpu_end,
            });
            mtl::hold::progress().ended(work);
            order.end(order_id);
        });
        #[cfg(test)]
        let t = Instant::now();
        mtl::hold::progress().committed(work);
        let r = job.commit_no_signal(&sub.m.queue, &sub.m.res, serial, feedback);
        #[cfg(test)]
        {
            sub.m.present_phases.commit_ns = sub
                .m
                .present_phases
                .commit_ns
                .saturating_add(t.elapsed().as_nanos() as u64);
        }
        if r.is_err() {
            mtl::hold::progress().dropped(work);
            sub.m.order.end(order_id);
        }
        sub.m.hand_over(&sub.ex.serials, serial);
        sub.drop_job(job);
        if r.is_ok() {
            self.keep = Some(keep);
        }
        r
    }

    fn signal_drawable(&mut self, sub: &mut Sub<'_>) {
        let Some(keep) = self.keep.as_ref() else {
            return;
        };
        #[cfg(test)]
        let t = Instant::now();
        sub.m.queue.signal_drawable(&keep.drawable);
        self.feed
            .in_cb_feedback_drawable(self.posted_ns, &keep.drawable);
        #[cfg(test)]
        {
            sub.m.present_phases.sig_drw_ns = sub
                .m
                .present_phases
                .sig_drw_ns
                .saturating_add(t.elapsed().as_nanos() as u64);
            if sub.ex.test_capture_drawable {
                sub.ex.test_last_drawable =
                    Some(keep.drawable.texture(keep.drawable.size(), self.format));
            }
        }
    }

    fn present_drawable(&mut self, sub: &mut Sub<'_>) -> bool {
        let Some(keep) = self.keep.take() else {
            return false;
        };
        #[cfg(test)]
        let t = Instant::now();
        let inline = match sub.m.enqueue_present(PresentMsg {
            keep,
            flushes: self.flushes,
        }) {
            Ok(()) => false,
            Err(msg) => {
                msg.keep.drawable.present();
                if msg.flushes {
                    mtl::remote::flush_transactions();
                }
                drop(msg.keep);
                true
            }
        };
        #[cfg(test)]
        {
            sub.m.present_phases.present_handoff_ns = sub
                .m
                .present_phases
                .present_handoff_ns
                .saturating_add(t.elapsed().as_nanos() as u64);
        }
        inline
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// S6: what may pass a held Execute12, and when an Execute12 joins it.
    #[test]
    fn coalescing_rules() {
        use vmmate_gpucmd::List;
        let r = |list| ListRef {
            list,
            generation: 1,
        };
        let held = [r(1), r(2)];
        let closed = |list| Ext::ListClosed {
            list,
            generation: 2,
            alloc: 1,
            n_cmds: 0,
            flags: 0,
            word: 0,
            device: 0,
            ranges: List::Slice(&[]),
        };
        assert!(passes_held(&closed(3), &held), "an unrelated ListClosed");
        assert!(!passes_held(&closed(2), &held), "a held list closed again");
        let root = Ext::RootSig12 {
            id: 9,
            flags: 0,
            size: 0,
            params: List::Slice(&[]),
            ranges: List::Slice(&[]),
            samplers: List::Slice(&[]),
        };
        assert!(passes_held(&root, &held), "a RootSig12 (LOW 4)");
        let pso = Ext::Pso12 {
            id: 9,
            word: 0,
            desc: Pso12Desc::default(),
        };
        assert!(passes_held(&pso, &held), "a Pso12 (LOW 4)");
        let reset = Ext::AllocReset {
            alloc: 1,
            epoch: 2,
            ack: 0,
        };
        assert!(
            !passes_held(&reset, &held),
            "an AllocReset frees arena pages"
        );
        let va = Ext::Va12 {
            va: 0x1000,
            len: 64,
            buffer: 1,
            offset: 0,
            flags: 0,
        };
        assert!(!passes_held(&va, &held));
        let unmap = Ext::Va12 {
            va: 0x1000,
            len: 0,
            buffer: 1,
            offset: 0,
            flags: 0,
        };
        assert!(!passes_held(&unmap, &held));
        assert!(joins(0, &held, 0, &[r(3)], false));
        assert!(!joins(0, &held, 2, &[r(3)], false), "another queue");
        assert!(!joins(0, &held, 0, &[r(2)], false), "a list held twice");
        assert!(
            !joins(0, &held, 0, &[r(3)], true),
            "a held list ends suspended: no chain across two Executes (LOW 3)"
        );
    }

    /// A Va12 with GPU_READ_ONLY marks the executor's buffer: its CPU reads skip the native
    /// horizon, its writes still wait; a Va12 without the flag, or for an unknown id, marks nothing.
    #[test]
    fn a_flagged_va12_marks_the_buffer_read_only() {
        vmmate_gpulock::gpu_test_guard!();
        let dev = mtl::Device::system_default().expect("Metal device");
        let buf = || Arc::new(bind::Buf::new(dev.new_buffer(64).expect("buffer"), 64, 0));
        let (upload, default) = (buf(), buf());
        let horizon = Arc::new(AtomicU64::new(9));
        let mut objects: IdMap<Object> = IdMap::default();
        for (id, b) in [(1, &upload), (2, &default)] {
            b.follow_native(&horizon);
            objects.insert(id, Object::Buffer(b.clone()));
        }
        va12_mark(&objects, 1, va12_flags::GPU_READ_ONLY);
        va12_mark(&objects, 2, 0);
        va12_mark(&objects, 3, va12_flags::GPU_READ_ONLY);
        assert_eq!(
            upload.last_gpu_write_for_read(),
            0,
            "the upload buffer's reads: no wait"
        );
        assert_eq!(upload.last_gpu_write(), 9, "its writes: after the group");
        assert_eq!(
            default.last_gpu_write_for_read(),
            9,
            "unflagged: reads wait"
        );
        assert!(upload.is_gpu_read_only() && !default.is_gpu_read_only());
    }

    #[test]
    fn the_side_needs_the_switch_metal4_and_the_in_process_producer() {
        assert!(wanted(true, true, false));
        assert!(!wanted(false, true, false));
        assert!(!wanted(true, false, false));
        assert!(!wanted(true, true, true));
    }

    #[test]
    fn the_hello_bit_needs_the_side_pso_builds_and_the_opt_in() {
        assert!(hello_bit(true, true, true));
        assert!(!hello_bit(true, false, true));
        assert!(!hello_bit(false, true, true));
        assert!(!hello_bit(true, true, false));
        assert!(hello_bit(true, PSO12_BUILDS, true));
    }

    #[test]
    fn a_lane_owes_the_gate_until_one_of_its_buffers_waited() {
        let mut g = ClassicGate::default();
        assert!(!g.owes(0) && !g.owes(1), "no group yet");
        g.want = 5;
        assert!(g.owes_at(0, 4) && g.owes_at(1, 4));
        assert!(!g.owes(0), "no gate event: nothing armed it");
        assert!(
            !g.owes_at(0, 5) && !g.owes_at(1, 9),
            "the group already signalled: no buffer (review LOW)"
        );
        g.waited[1] = 5;
        assert!(g.owes_at(0, 4) && !g.owes_at(1, 4), "per queue lane");
        g.waited[0] = 5;
        assert!(!g.owes_at(0, 4));
        g.want = 6;
        assert!(g.owes_at(0, 5) && g.owes_at(1, 5), "a later group");
    }

    #[test]
    fn the_s5_hello_bits_come_with_d3d12_mtl4_only() {
        use vmmate_gpucmd::hello_flags as f;
        assert_eq!(hello_flags12(false, true, true, true), 0);
        let on = hello_flags12(true, false, false, false);
        for bit in [
            f::D3D12_MTL4,
            f::D3D12_MTL4_PREDICATION,
            f::D3D12_MTL4_SUSPEND,
        ] {
            assert_ne!(on & bit, 0, "{bit:#x}");
        }
        assert_eq!(
            on & f::D3D12_MTL4_QUERIES,
            0,
            "queries wait for the bracket self-test (review MEDIUM 3)"
        );
        assert_eq!(
            hello_flags12(true, true, false, false),
            on | f::D3D12_MTL4_QUERIES,
            "the bracket passed"
        );
        assert_eq!(on & f::D3D12_MTL4_EARLY, 0, "no workers, no encode-ahead");
        assert_eq!(
            hello_flags12(true, false, true, false),
            on | f::D3D12_MTL4_EARLY,
            "workers: Close wakes the executor"
        );
        assert_eq!(
            on & f::D3D12_MTL4_LANES,
            0,
            "no lanes, no lane-1 Execute12 (M7)"
        );
        assert_eq!(
            hello_flags12(true, false, false, true),
            on | f::D3D12_MTL4_LANES,
            "lanes and VMMATE_D3D12_MTL4_CQUEUE: compute queues go native on lane 1"
        );
        assert!(cqueue_on(None) && cqueue_on(Some("1")) && !cqueue_on(Some("0")));
        // the opt-in gates them all (off without VMMATE_D3D12_MTL4_HELLO=1)
        assert_eq!(
            hello_flags12(hello_bit(true, true, hello_on(Some("0"))), true, true, true),
            0
        );
    }

    #[test]
    fn the_hello_is_off_unless_exactly_one() {
        assert!(hello_on(Some("1")));
        assert!(present_on(Some("1")));
        for v in [
            None,
            Some(""),
            Some("0"),
            Some(" 1"),
            Some("2"),
            Some("on"),
            Some("true"),
        ] {
            assert!(!hello_on(v), "{v:?}");
            assert!(!present_on(v), "{v:?}");
        }
    }

    #[test]
    fn the_gpu_process_counts_only_when_exactly_one() {
        assert!(gpu_process(Some("1")));
        for v in [None, Some(""), Some("0"), Some("true")] {
            assert!(!gpu_process(v), "{v:?}");
        }
    }

    #[test]
    fn held_values_go_once_their_epoch_is_safe_in_epoch_order() {
        let mut h = Held12::default();
        h.hold(7, "b");
        h.hold(5, "a");
        h.hold(7, "c");
        h.hold(9, "d");
        assert!(h.due(4).is_empty());
        assert_eq!(h.due(5), ["a"]);
        assert_eq!(h.due(8), ["b", "c"], "same epoch: in hold order");
        assert_eq!(h.take_all(), [(9, "d")]);
        assert!(h.due(u64::MAX).is_empty());
    }

    #[test]
    fn the_backfill_makes_resources_before_the_views_naming_them() {
        let mut fill = vec![
            Fill12::Heap(1),
            Fill12::View { id: 9, resource: 4 },
            Fill12::Placed(2),
            Fill12::Texture(5),
            Fill12::View { id: 3, resource: 8 },
            Fill12::Buffer(8),
            Fill12::Buffer(4),
        ];
        fill.sort_unstable();
        assert_eq!(
            fill,
            [
                Fill12::Buffer(4),
                Fill12::Buffer(8),
                Fill12::Texture(5),
                Fill12::View { id: 3, resource: 8 },
                Fill12::View { id: 9, resource: 4 },
                Fill12::Placed(2),
                Fill12::Heap(1),
            ]
        );
    }

    #[test]
    fn compute_and_mesh_are_on_unless_zero() {
        for on in [compute_on, mesh_on] {
            assert!(on(None));
            assert!(on(Some("1")));
            assert!(on(Some("")));
            assert!(!on(Some("0")));
        }
    }

    #[test]
    fn a_group_does_not_wait_again_for_a_stuck_event() {
        let left = Duration::from_secs(6);
        let mut s = StuckWaits::default();
        assert_eq!(s.limit(0, 4, left), left);
        s.timed_out(0, 7);
        assert_eq!(s.limit(0, 6, left), Duration::ZERO);
        s.timed_out(0, 9);
        assert_eq!(s.limit(1, 0, left), left, "other events are not affected");
        assert_eq!(s.limit(0, 7, left), left, "it moved on: waits block again");
        assert_eq!(s.limit(0, 7, left), left);
    }

    #[test]
    fn a_stuck_event_is_missed_once_per_limit() {
        let limit = Duration::from_millis(300);
        let mut s = StuckWaits::default();
        assert!(!s.missed_again(0, Duration::ZERO), "nothing is stuck");
        s.timed_out(0, 7);
        assert!(!s.missed_again(0, Duration::from_secs(60)));
        std::thread::sleep(limit);
        assert!(s.missed_again(0, limit), "a real hang is counted again");
        assert!(!s.missed_again(0, Duration::from_secs(60)));
        assert_eq!(s.limit(0, 7, limit), limit);
        assert!(!s.missed_again(0, Duration::ZERO), "it moved on");
    }

    #[test]
    fn a_fence_after_a_group_watches_the_event_alone() {
        assert!(fence_event_only(Some(7), 7));
        assert!(!fence_event_only(Some(6), 7));
        assert!(!fence_event_only(None, 7));
        assert!(!fence_event_only(Some(0), 0));
    }

    #[test]
    fn the_budget_splits_between_encoders_and_books_all_work() {
        let mut w = Work12 {
            limit: Some(3),
            open: 0,
            total: 0,
        };
        w.note_work(2);
        assert!(!w.split_due());
        w.note_work(2);
        assert!(w.split_due());
        assert!(!w.split_due());
        w.note_work(1);
        assert_eq!(w.total, 5);
        let mut none = Work12 {
            limit: None,
            open: 0,
            total: 0,
        };
        none.note_work(1 << 40);
        assert!(!none.split_due());
    }

    #[test]
    fn sync_budget_rounds_up_and_keeps_a_floor_when_not_hung() {
        let ten = Duration::from_secs(10);
        assert_eq!(
            n12_sync_budget(Duration::ZERO, Duration::ZERO),
            Duration::ZERO
        );
        assert_eq!(
            n12_sync_budget(Duration::ZERO, Duration::from_secs(1)),
            Duration::ZERO
        );
        assert_eq!(n12_sync_budget(ten, Duration::ZERO), ten);
        assert_eq!(
            n12_sync_budget(
                ten,
                Duration::from_millis(9_999) + Duration::from_micros(500)
            ),
            Duration::from_millis(1)
        );
        assert_eq!(
            n12_sync_budget(
                ten,
                Duration::from_millis(9_998) + Duration::from_micros(500)
            ),
            Duration::from_millis(2)
        );
        assert_eq!(n12_sync_budget(ten, ten), Duration::from_millis(1));
        assert_eq!(
            n12_sync_budget(ten, Duration::from_secs(12)),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn wait_group_loop_reports_feedback_failure_and_honors_floor() {
        let mut checks = 0usize;
        let mut waits = Vec::new();
        let mut ctx = (&mut checks, &mut waits);
        let r = wait_group_loop(
            &mut ctx,
            7,
            Duration::from_secs(10),
            Duration::from_millis(5),
            |(checks, _)| {
                **checks += 1;
                if **checks == 1 {
                    GroupState::Running
                } else {
                    GroupState::Failed("gpu fault".into())
                }
            },
            |(_, waits), slice| {
                waits.push(slice);
                false
            },
        );
        assert_eq!(r, Err(GroupWaitErr::Failed("gpu fault".into())));
        assert_eq!(checks, 2);
        assert_eq!(waits, [Duration::from_millis(5)]);

        let mut polled = 0usize;
        let mut slices = Vec::new();
        let mut ctx = (&mut polled, &mut slices);
        let r = wait_group_loop(
            &mut ctx,
            9,
            Duration::ZERO,
            Duration::from_millis(5),
            |(polled, _)| {
                **polled += 1;
                GroupState::Running
            },
            |(_, slices), slice| {
                slices.push(slice);
                false
            },
        );
        assert_eq!(r, Err(GroupWaitErr::TimedOut(9)));
        assert_eq!(polled, 1);
        assert!(slices.is_empty());

        let mut slices = Vec::new();
        let r = wait_group_loop(
            &mut slices,
            11,
            Duration::from_millis(1),
            Duration::from_millis(50),
            |_| GroupState::Running,
            |slices, slice| {
                slices.push(slice);
                std::thread::sleep(Duration::from_millis(2));
                false
            },
        );
        assert_eq!(r, Err(GroupWaitErr::TimedOut(11)));
        assert_eq!(slices, [Duration::from_millis(1)]);

        let mut checks = 0usize;
        let r = wait_group_loop(
            &mut checks,
            12,
            Duration::from_secs(1),
            Duration::from_millis(5),
            |checks| {
                *checks += 1;
                if *checks == 1 {
                    GroupState::Running
                } else {
                    GroupState::Failed("late error".into())
                }
            },
            |_, _| true,
        );
        assert_eq!(r, Err(GroupWaitErr::Failed("late error".into())));
    }
}
