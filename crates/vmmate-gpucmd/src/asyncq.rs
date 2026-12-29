//! Async compute policy (block AQ1, docs/designs/d3d12-async-compute.md): the host-testable half of
//! D3D12 compute queues on a second Metal queue, behind `VMMATE_D3D12_ASYNC_COMPUTE=1` (default off).
//!
//! The ring stays one ordered stream. A D3D12 COMPUTE queue's work travels in segments bracketed by
//! [`crate::Ext::QueueLane`]; the executor encodes them on a second `MTLCommandQueue` (lane 1).
//! Fences that cross lanes become [`crate::Ext::LaneSignal`] and [`crate::Ext::LaneWait`] records,
//! which the executor turns into a shared-event signal and a held CPU wait.
//!
//! - Front end: [`lane_for`] (a queue's lane), [`eager_priority`], [`FenceMap`] (D3D12 fence values to
//!   lane signal points, in stream order).
//! - Executor: [`LanePoints`] (points to event values), [`lane1_allows`] (what lane 1 may encode),
//!   [`commit_now`] (when a segment is committed: priority, GPU state, P/E-core class), [`Hazards`]
//!   (unfenced cross-lane access, a diagnostic: no synchronisation is added), [`Overlap`] (GPU time the
//!   two lanes ran at once).
//!
//! Invariant the design rests on (checked by the model test): every lane wait names a signal point
//! that is earlier in the stream, so the executor has committed it before it encodes the wait, and no
//! wait can deadlock. The bounded wait ([`WAIT_TIMEOUT_S`]) only covers a GPU hang.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

/// The protocol minor whose consumer runs the lane records (this lane's proposal; the train
/// numbers protocol minors).
pub const MINOR: u16 = 32;
/// Lanes: 0 runs everything as before, 1 runs D3D12 COMPUTE queues' work.
pub const LANES: usize = 2;
pub const DIRECT: u8 = 0;
pub const COMPUTE: u8 = 1;
/// [`crate::Ext::QueueLane`]'s lane byte: this segment is committed as soon as it ends
/// (a HIGH or GLOBAL_REALTIME priority queue, [`eager_priority`]).
pub const LANE_EAGER: u8 = 0x80;
/// The lane wait's requested limit, seconds (capped to 5 s by `vmmate-metal`'s held commits).
/// A wait names an already committed signal, so only a hung GPU reaches it.
pub const WAIT_TIMEOUT_S: u32 = 10;

/// The switch (default off; `=0` is the kill form).
pub const SWITCH: &str = "VMMATE_D3D12_ASYNC_COMPUTE";

/// [`SWITCH`]'s modes. `Force` is the stress arm (BET-GPU memo section 6): lanes on, and the
/// executor serialises nothing optional between them (every compute segment and the direct work
/// before it are committed at once, so unfenced work of the two queues overlaps as much as it can).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    Off,
    On,
    Force,
}

/// [`SWITCH`] unset (or any value but `0`, `1` and `force`). The default flip is this line.
pub const DEFAULT: Switch = Switch::On;

impl Switch {
    /// `0` off (the kill form), `1` on, `force` the stress arm, anything else [`DEFAULT`].
    pub fn parse(value: Option<&str>) -> Switch {
        match value {
            Some("0") => Switch::Off,
            Some("1") => Switch::On,
            Some("force") => Switch::Force,
            _ => DEFAULT,
        }
    }
}

/// Whether [`SWITCH`]'s value turns the lanes on (`1`, `force`, or unset once [`DEFAULT`] is on).
pub fn switch_on(value: Option<&str>) -> bool {
    Switch::parse(value) != Switch::Off
}

/// A D3D12 queue's type (`D3D12_COMMAND_LIST_TYPE`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueKind {
    Direct,
    Compute,
    Copy,
    /// Bundles and the video types (no queue of ours runs them on a lane).
    Other,
}

impl QueueKind {
    /// From `D3D12_COMMAND_QUEUE_DESC::Type`.
    pub fn from_d3d12(ty: i32) -> Self {
        match ty {
            0 => QueueKind::Direct,
            2 => QueueKind::Compute,
            3 => QueueKind::Copy,
            _ => QueueKind::Other,
        }
    }
}

/// The lane a queue of `kind` submits on: 1 for COMPUTE queues when the lanes are on (the switch
/// and the executor's hello bit), else 0.
pub fn lane_for(kind: QueueKind, on: bool) -> u8 {
    if on && kind == QueueKind::Compute {
        COMPUTE
    } else {
        DIRECT
    }
}

/// Whether a queue of `D3D12_COMMAND_QUEUE_DESC::Priority` gets eager commits (HIGH = 100 and
/// GLOBAL_REALTIME = 10000; Metal has no queue priority on macOS).
pub fn eager_priority(priority: i32) -> bool {
    priority >= 100
}

/// [`crate::Ext::QueueLane`]'s byte for `lane`.
pub fn lane_byte(lane: u8, eager: bool) -> u8 {
    lane | if eager { LANE_EAGER } else { 0 }
}

/// A lane byte's lane and eager flag; None for a lane that does not exist.
pub fn split_lane_byte(b: u8) -> Option<(u8, bool)> {
    let lane = b & !LANE_EAGER;
    (usize::from(lane) < LANES).then_some((lane, b & LANE_EAGER != 0))
}

// ------------------------------------------------------------------ front end: fence map

/// Signals kept per fence; past it the oldest go into the fence's floor (a later wait for one of
/// them waits for the newest dropped point of every other lane: more waiting, never less).
pub const MAX_SIGNALS_PER_FENCE: usize = 64;
/// Fences kept; past it the map forgets the fence with the fewest signals into a global floor.
pub const MAX_FENCES: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sig {
    value: u64,
    lane: u8,
    point: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Floor {
    /// The highest value among the dropped signals (0: none dropped).
    value: u64,
    /// The newest dropped point per lane (0: none).
    points: [u64; LANES],
}

impl Floor {
    fn add(&mut self, s: Sig) {
        self.value = self.value.max(s.value);
        let p = &mut self.points[usize::from(s.lane)];
        *p = (*p).max(s.point);
    }
}

#[derive(Default)]
struct FenceSigs {
    sigs: VecDeque<Sig>,
    floor: Floor,
}

/// What a queue Wait needs on the GPU: per lane, the signal point to wait for (None: nothing).
pub type WaitPlan = [Option<u64>; LANES];

/// D3D12 fence values to lane signal points (front end). Every call happens in stream order (the
/// queue thread's jobs, under the replay lock), so a point in the map is already in the stream.
#[derive(Default)]
pub struct FenceMap {
    /// The last point issued per lane.
    last: [u64; LANES],
    fences: BTreeMap<u64, FenceSigs>,
    /// Forgotten fences ([`MAX_FENCES`]): a wait on a fence the map does not know then waits for
    /// these points (it may have been forgotten).
    forgotten: Floor,
}

impl FenceMap {
    /// A Signal of `fence` to `value` on `lane` enters the stream: its new point on that lane.
    pub fn signal(&mut self, fence: u64, value: u64, lane: u8) -> u64 {
        let l = usize::from(lane).min(LANES - 1);
        self.last[l] += 1;
        let point = self.last[l];
        if !self.fences.contains_key(&fence) && self.fences.len() >= MAX_FENCES {
            self.forget_one();
        }
        let f = self.fences.entry(fence).or_default();
        if f.sigs.len() >= MAX_SIGNALS_PER_FENCE
            && let Some(old) = f.sigs.pop_front()
        {
            f.floor.add(old);
        }
        f.sigs.push_back(Sig {
            value,
            lane: l as u8,
            point,
        });
        point
    }

    /// A queue on `waiter` waits for `fence` >= `value`: the points to wait for on the other lanes.
    /// The earliest signal (in stream order) that reaches the value is the one waited for; one on
    /// the waiter's own lane needs nothing (the lane runs in order).
    pub fn wait(&self, fence: u64, value: u64, waiter: u8) -> WaitPlan {
        let mut plan: WaitPlan = [None; LANES];
        let mut need = |lane: u8, point: u64| {
            if lane != waiter && point > 0 {
                let p = &mut plan[usize::from(lane)];
                *p = Some(p.map_or(point, |q| q.max(point)));
            }
        };
        let Some(f) = self.fences.get(&fence) else {
            if self.forgotten.value > 0 {
                for (l, &p) in self.forgotten.points.iter().enumerate() {
                    need(l as u8, p);
                }
            }
            return plan;
        };
        if value <= f.floor.value {
            for (l, &p) in f.floor.points.iter().enumerate() {
                need(l as u8, p);
            }
        }
        if let Some(s) = f.sigs.iter().find(|s| s.value >= value) {
            need(s.lane, s.point);
        }
        plan
    }

    /// The fence completed `value` (its GPU work is done): signals up to it need no GPU wait.
    pub fn reached(&mut self, fence: u64, value: u64) {
        let Some(f) = self.fences.get_mut(&fence) else {
            return;
        };
        f.sigs.retain(|s| s.value > value);
        if f.floor.value <= value {
            f.floor = Floor::default();
        }
        if f.sigs.is_empty() && f.floor.value == 0 {
            self.fences.remove(&fence);
        }
    }

    /// The CPU set the fence (it may go down) or the app released it: nothing on the GPU orders it.
    pub fn reset(&mut self, fence: u64) {
        self.fences.remove(&fence);
    }

    /// `ID3D12Fence::Signal` on the CPU set `fence` from `before` to `value`. Raised: the signals up
    /// to it are reached, later ones still order what waits for them. Lowered (a fence reused):
    /// every signal kept is from before the reuse, so a wait must not pick one.
    pub fn cpu_set(&mut self, fence: u64, before: u64, value: u64) {
        if value < before {
            self.reset(fence);
        } else {
            self.reached(fence, value);
        }
    }

    /// Fences kept (tests, the once-log).
    pub fn len(&self) -> usize {
        self.fences.len()
    }

    pub fn is_empty(&self) -> bool {
        self.fences.is_empty()
    }

    fn forget_one(&mut self) {
        let Some(id) = self
            .fences
            .iter()
            .min_by_key(|(_, f)| f.sigs.len())
            .map(|(id, _)| *id)
        else {
            return;
        };
        if let Some(f) = self.fences.remove(&id) {
            let mut fl = f.floor;
            for s in f.sigs {
                fl.add(s);
            }
            self.forgotten.value = self.forgotten.value.max(fl.value.max(1));
            for l in 0..LANES {
                self.forgotten.points[l] = self.forgotten.points[l].max(fl.points[l]);
            }
        }
    }
}

// ------------------------------------------------------------------ executor: points

/// Points kept per lane before the oldest are dropped (a wait on a dropped point waits for the
/// oldest kept one: later on the same lane, so it covers it).
pub const MAX_POINTS: usize = 1024;

/// What [`LanePoints::resolve`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolve {
    /// The point's work is known complete: no GPU wait.
    Done,
    /// Wait until the lane's event reaches this value.
    Wait(u64),
    /// A point the lane never signalled (a broken or hostile stream): an error, no wait.
    Unknown,
}

/// Lane signal points to the lane event's value (executor).
#[derive(Default)]
pub struct LanePoints {
    kept: [VecDeque<(u64, u64)>; LANES],
    /// Every point up to this one is complete.
    done: [u64; LANES],
    /// Every point up to this one was dropped while possibly incomplete (resolved to the oldest kept).
    dropped: [u64; LANES],
}

impl LanePoints {
    /// Point `point` of `lane` is the lane's event reaching `value`. False (ignored) for a lane that
    /// does not exist or a point that does not move forward.
    pub fn record(&mut self, lane: u8, point: u64, value: u64) -> bool {
        let Some(k) = self.kept.get_mut(usize::from(lane)) else {
            return false;
        };
        let l = usize::from(lane);
        let newest = k
            .back()
            .map_or(self.done[l].max(self.dropped[l]), |&(p, _)| p);
        if point <= newest {
            return false;
        }
        if k.len() >= MAX_POINTS
            && let Some((p, _)) = k.pop_front()
        {
            self.dropped[l] = self.dropped[l].max(p);
        }
        k.push_back((point, value));
        true
    }

    /// The value to wait for so that `point` of `lane` is complete.
    pub fn resolve(&self, lane: u8, point: u64) -> Resolve {
        let Some(k) = self.kept.get(usize::from(lane)) else {
            return Resolve::Unknown;
        };
        let l = usize::from(lane);
        if point == 0 || point <= self.done[l] {
            return Resolve::Done;
        }
        if let Some(&(_, v)) = k.iter().find(|&&(p, _)| p >= point) {
            return Resolve::Wait(v);
        }
        Resolve::Unknown
    }

    /// The lane's event reached `value`: its points up to it are complete.
    pub fn completed(&mut self, lane: u8, value: u64) {
        let Some(k) = self.kept.get_mut(usize::from(lane)) else {
            return;
        };
        let l = usize::from(lane);
        while let Some(&(p, v)) = k.front() {
            if v > value {
                break;
            }
            k.pop_front();
            self.done[l] = self.done[l].max(p);
        }
    }
}

// ------------------------------------------------------------------ executor: what lane 1 runs

/// Whether lane 1 may encode a record of `opcode`. A deny list: records that
/// other threads push between a compute queue's records (pipeline prewarm, object creation) and
/// timestamps inside compute lists must not demote a segment. Denied: passes and draws (raster
/// work), presents, gamma and HDR output, fences and readbacks (the CPU timeline), queries, upscales, tile
/// mappings (the tile gate) and cross-process texture sharing; they demote the rest of the
/// segment to lane 0. A new opcode that encodes raster or present work belongs here.
pub fn lane1_allows(opcode: u16) -> bool {
    use crate::cmd::op;
    !matches!(
        opcode,
        op::BEGIN_PASS
            | op::END_PASS
            | op::CLEAR_RTV
            | op::CLEAR_DSV
            | op::DRAW
            | op::DRAW_INDEXED
            | op::DRAW_AUTO
            | op::DRAW_INDIRECT
            | op::DRAW_INDEXED_INDIRECT
            | op::DISPATCH_MESH
            | op::RESOLVE_SUBRESOURCE
            | op::GENERATE_MIPS
            | op::READBACK
            | op::READBACK_MEMORY
            | op::READ_SO_STATISTICS
            | op::SO_QUERY
            | op::RESOLVE_SO_QUERIES
            | op::PRESENT
            | op::PRESENT_REGION
            | op::FENCE
            | op::GAMMA_RAMP
            | op::HDR_OUTPUT
            | op::OCCLUSION
            | op::UPSCALE
            | op::TILE_MAPPINGS
            | op::SHARE_TEXTURE
            | op::OPEN_SHARED_TEXTURE
            | op::IMPORT_SURFACE
    )
}

// ------------------------------------------------------------------ executor: commit policy

/// Where macOS may run the executor's thread (from its QoS class; there is no core pinning).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreClass {
    /// User-interactive or user-initiated QoS: P cores (spilling to E only when they are busy).
    Performance,
    /// Default QoS or lower: E cores are likely, a commit costs 2-3x.
    MaybeEfficiency,
}

/// QOS_CLASS_USER_INITIATED (Darwin `qos_class_t`).
pub const QOS_USER_INITIATED: u32 = 0x19;

/// The core class of a thread at Darwin QoS class `qos` (`pthread_get_qos_class_np`).
pub fn core_class(qos: u32) -> CoreClass {
    if qos >= QOS_USER_INITIATED {
        CoreClass::Performance
    } else {
        CoreClass::MaybeEfficiency
    }
}

/// Dispatches a NORMAL-priority segment needs before it is worth its own command buffer.
pub fn min_dispatches(class: CoreClass) -> u32 {
    match class {
        CoreClass::Performance => 1,
        CoreClass::MaybeEfficiency => 4,
    }
}

/// Whether a lane-1 segment that just ended is committed now (else it rides the next commit). An
/// eager (high priority) segment with work goes at once. A normal one goes only when lane 0 has work
/// in flight on the GPU (only then does an early start buy overlap) and it carries enough work.
pub fn commit_now(eager: bool, dispatches: u32, lane0_busy: bool, class: CoreClass) -> bool {
    if dispatches == 0 {
        return false;
    }
    eager || (lane0_busy && dispatches >= min_dispatches(class))
}

// ------------------------------------------------------------------ executor: hazards

/// Resources tracked before the tracker starts over (counted in [`Hazards::resets`]).
pub const MAX_HAZARD_KEYS: usize = 8192;

#[derive(Clone, Copy, Default)]
struct Use {
    /// Per lane: the epoch of the last write / read, plus one (0: none).
    write: [u64; LANES],
    read: [u64; LANES],
}

/// Unfenced cross-lane access (a diagnostic). D3D12 orders queues only by fences; this counts
/// accesses to a resource the other lane wrote (or read, for a write) since the last wait that
/// ordered the two. It never adds synchronisation. Keys are resource identities (the executor's
/// object addresses).
#[derive(Default)]
pub struct Hazards {
    uses: BTreeMap<u64, Use>,
    /// Signals per lane so far: accesses after the n-th signal have epoch n.
    epoch: [u64; LANES],
    /// `seen[a][b]`: lane `a` waited for lane `b`'s point `seen`: `b`'s accesses at epochs below
    /// it are ordered before `a`'s later ones.
    seen: [[u64; LANES]; LANES],
    pub conflicts: u64,
    pub resets: u64,
}

impl Hazards {
    /// `lane` accesses `key`; true if that conflicts with an unordered access of another lane.
    pub fn access(&mut self, lane: u8, key: u64, write: bool) -> bool {
        let l = usize::from(lane);
        if l >= LANES {
            return false;
        }
        if !self.uses.contains_key(&key) && self.uses.len() >= MAX_HAZARD_KEYS {
            self.uses.clear();
            self.resets += 1;
        }
        let u = self.uses.entry(key).or_default();
        let mut conflict = false;
        for o in (0..LANES).filter(|&o| o != l) {
            // (stored as epoch + 1: unordered when the epoch is at or past what `l` waited for)
            let unordered = |e: u64| e > self.seen[l][o];
            if unordered(u.write[o]) || (write && unordered(u.read[o])) {
                conflict = true;
            }
        }
        let e = self.epoch[l] + 1;
        if write {
            u.write[l] = e;
        } else {
            u.read[l] = e;
        }
        self.conflicts += u64::from(conflict);
        conflict
    }

    /// `lane` issued its next signal point.
    pub fn signal(&mut self, lane: u8) {
        if let Some(e) = self.epoch.get_mut(usize::from(lane)) {
            *e += 1;
        }
    }

    /// `lane` waits for `on`'s `point`.
    pub fn wait(&mut self, lane: u8, on: u8, point: u64) {
        let (l, o) = (usize::from(lane), usize::from(on));
        if l < LANES && o < LANES {
            self.seen[l][o] = self.seen[l][o].max(point);
        }
    }
}

// ------------------------------------------------------------------ executor: overlap

/// GPU intervals kept per lane (oldest dropped first).
pub const MAX_INTERVALS: usize = 256;
/// Intervals ending this long (seconds) before the newest end are dropped.
pub const HORIZON_S: f64 = 2.0;

/// GPU time two lanes ran at once, exact over the kept window: each lane's finished command
/// buffers as a disjoint union of (GPUStartTime, GPUEndTime); a new interval adds the part of it
/// that its own lane did not cover yet, intersected with the other lane's union.
#[derive(Default)]
pub struct Overlap {
    u: [Vec<(f64, f64)>; LANES],
    newest: f64,
    /// Seconds both lanes ran (sum over all intervals added).
    pub total: f64,
}

impl Overlap {
    /// A finished command buffer of `lane` ran on the GPU from `start` to `end` (seconds, one
    /// clock for both lanes). Returns the overlap it added.
    pub fn add(&mut self, lane: u8, start: f64, end: f64) -> f64 {
        let l = usize::from(lane);
        // (NaN fails the comparison too)
        if l >= LANES || end.partial_cmp(&start) != Some(core::cmp::Ordering::Greater) {
            return 0.0;
        }
        let mut fresh = Vec::new();
        let mut at = start;
        for &(s, e) in &self.u[l] {
            if e <= at {
                continue;
            }
            if s >= end {
                break;
            }
            if s > at {
                fresh.push((at, s));
            }
            at = at.max(e);
            if at >= end {
                break;
            }
        }
        if at < end {
            fresh.push((at, end));
        }
        let mut delta = 0.0;
        for (o, other) in self.u.iter().enumerate() {
            if o == l {
                continue;
            }
            for &(fs, fe) in &fresh {
                for &(s, e) in other {
                    let (a, b) = (fs.max(s), fe.min(e));
                    if b > a {
                        delta += b - a;
                    }
                }
            }
        }
        insert(&mut self.u[l], start, end);
        self.newest = self.newest.max(end);
        let cut = self.newest - HORIZON_S;
        for u in &mut self.u {
            u.retain(|&(_, e)| e >= cut);
            if u.len() > MAX_INTERVALS {
                let n = u.len() - MAX_INTERVALS;
                u.drain(..n);
            }
        }
        self.total += delta;
        delta
    }
}

/// Merges (s, e) into a sorted disjoint union.
fn insert(u: &mut Vec<(f64, f64)>, mut s: f64, mut e: f64) {
    let first = u.partition_point(|&(_, ue)| ue < s);
    let mut last = first;
    while last < u.len() && u[last].0 <= e {
        s = s.min(u[last].0);
        e = e.max(u[last].1);
        last += 1;
    }
    u.splice(first..last, [(s, e)]);
}

#[cfg(test)]
mod tests;
