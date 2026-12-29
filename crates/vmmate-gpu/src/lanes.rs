//! Async compute lanes (block AQ1, docs/designs/d3d12-async-compute.md), behind
//! `VMMATE_D3D12_ASYNC_COMPUTE=1` (default off: no [`Lanes`], no hello bit, nothing here runs;
//! `=force` is the stress arm, [`Lanes`]' `force`).
//!
//! Lane 1 is a second `MTLCommandQueue` with its own shared event. While it is active, the
//! executor's `queue`, `cb` and `cb_used` hold lane 1's and [`Lanes`] parks lane 0's, so every
//! encode path (dispatches, UAV clears, copies, uploads) encodes into lane 1 unchanged.
//!
//! The CPU keeps one completion timeline: each lane-1 command buffer joins `early` with the batch
//! serial it belongs to, so `completed` still means "all GPU work up to here finished" and no
//! rename, pool, reaper or fence rule changes. Only GPU execution overlaps.
//!
//! Cross-lane waits are held on the CPU (bounded, capped at 5 s) and only ever name a value an
//! already committed command buffer signals: `LaneSignal` commits its lane, and the producer sends
//! a `LaneWait` only for a point it sent before (`vmmate_gpucmd::asyncq`). A held wait holds the
//! queue it is encoded on, later command buffers included, until the event arrives or the limit
//! expires.

use crate::{ExecError, Executor};
use std::collections::VecDeque;
use std::sync::Arc;
use vmmate_gpucmd::Ext;
use vmmate_gpucmd::asyncq::{
    self, COMPUTE, CoreClass, DIRECT, Hazards, LanePoints, Overlap, Resolve, WAIT_TIMEOUT_S,
};
use vmmate_metal::{CommandBuffer, Completion, Device, Queue, SharedEvent};

/// The second lane and the bookkeeping of both (see the module docs).
pub(crate) struct Lanes {
    /// The inactive lane's queue, command buffer and its "something encoded" flag (swapped with the
    /// executor's own at each switch).
    queue: Arc<Queue>,
    cb: Option<CommandBuffer>,
    cb_used: bool,
    /// Lane 1 is the executor's current lane.
    active: bool,
    /// Lane 1's completion event and the last value a lane-1 command buffer signals.
    event: SharedEvent,
    serial: u64,
    /// Lane 0's chain: every lane-0 buffer of a batch (prologue and the
    /// executor's own) ends by waiting for the previous link and signalling its own,
    /// in queue order, so "chain >= link" means every lane-0 buffer up to it finished (the
    /// executor's event alone may run ahead of prologue buffers). Lane 0's points and
    /// lane 1's waits on lane 0 use it.
    chain: SharedEvent,
    link: u64,
    /// Linking starts at the first lane record (an app without a compute
    /// queue keeps lane 0's buffers overlapping as before); the first link also waits for the
    /// executor event's serial at that moment (`first`), so it covers the work before it.
    linking: bool,
    first: Option<u64>,
    /// Lane-0 buffers that carry a link and the executor's serial: at retire, a completed one
    /// whose link the chain has not reached, or a chain that went down, means a link wait timed
    /// out.
    linked: VecDeque<(u64, u64)>,
    chain_seen: u64,
    /// The open lane-1 segment asks for an eager commit (a high-priority queue).
    eager: bool,
    /// The stress arm (`VMMATE_D3D12_ASYNC_COMPUTE=force`): nothing optional serialises the lanes.
    /// Every segment that encoded work is committed when it ends, and lane 0's open work is
    /// committed before a segment starts, so unfenced work of the two queues overlaps on the GPU
    /// as much as it can and a missing wait shows as a wrong result instead of hiding behind
    /// coalescing.
    force: bool,
    /// Dispatches encoded on lane 1 since its last commit.
    dispatches: u32,
    /// The open segment committed lane-1 work already (a LaneSignal or a demotion inside it):
    /// it counts as a segment even when nothing is left to commit at its end.
    seg_committed: bool,
    /// Lane-1 command buffers in `early`, in the same order (their GPU times feed `overlap`).
    pending: VecDeque<Completion>,
    /// Lane 1's value every lane-0 command buffer made before the next commit waits for.
    wait0: Option<u64>,
    /// The last compute segment ended on lane 0 (demoted): the next lane-1 segment first waits for
    /// lane 0, so a compute queue's work stays in order.
    owe: bool,
    /// The highest lane-1 value a lane-0 `LaneWait` named so far (never reset): native D3D12
    /// groups on the MTL4 queue wait for it too (a committed lane-1 signal, so the wait ends).
    direct_waited: u64,
    class: CoreClass,
    points: LanePoints,
    hazards: Hazards,
    overlap: Overlap,
    logged: u8,
}

/// A lane-0 buffer's link in the chain ([`Lanes`]): encoded last, before its commit.
pub(crate) struct Link {
    event: SharedEvent,
    after: u64,
    value: u64,
    /// The first link: the executor's event and the serial it waits for too.
    first: Option<(SharedEvent, u64)>,
}

impl Link {
    /// Waits (bounded) for the previous link, then signals this one. False: a wait could not be
    /// encoded (the chain then signals early; counted as a lane error by the caller).
    pub(crate) fn encode(&self, cb: &mut CommandBuffer) -> bool {
        let mut ok =
            self.after == 0 || cb.encode_wait_timeout(&self.event, self.after, WAIT_TIMEOUT_S);
        if let Some((e, v)) = &self.first {
            ok &= cb.encode_wait_timeout(e, *v, WAIT_TIMEOUT_S);
        }
        cb.encode_signal(&self.event, self.value);
        ok
    }
}

/// The lane-1 value an MTL4 group waits for (S5b): the highest lane-1 value a direct
/// `LaneWait` named (a direct queue waited on a compute queue's fence), and inside a lane-1
/// bracket (`active`: the Execute12 of a COMPUTE queue) lane 1's last committed value too, so
/// the group runs after every lane-1 command before it, the lane-1 waits on lane 0 included
/// (they sit in those buffers). Execute12 commits the classic side first, so `serial` is
/// committed and the wait ends.
fn mtl4_lane1_value(active: bool, serial: u64, direct_waited: u64) -> u64 {
    if active {
        direct_waited.max(serial)
    } else {
        direct_waited
    }
}

/// The executor thread's core class (its QoS; `pthread_get_qos_class_np`).
fn thread_class() -> CoreClass {
    let mut qos = libc::qos_class_t::QOS_CLASS_UNSPECIFIED;
    let mut prio = 0;
    // SAFETY: the calling thread's own pthread handle and two valid out pointers.
    unsafe { libc::pthread_get_qos_class_np(libc::pthread_self(), &mut qos, &mut prio) };
    asyncq::core_class(qos as u32)
}

impl Lanes {
    /// Creates lane 1 for `device` when the GPU has a second queue and shared events.
    fn new(device: &Device, force: bool) -> Result<Box<Lanes>, String> {
        let queue = device.new_queue()?;
        let event = device.new_shared_event()?;
        let chain = device.new_shared_event()?;
        Ok(Box::new(Lanes {
            queue: Arc::new(queue),
            cb: None,
            cb_used: false,
            active: false,
            event,
            serial: 0,
            chain,
            link: 0,
            linking: false,
            first: None,
            linked: VecDeque::new(),
            chain_seen: 0,
            eager: false,
            force,
            dispatches: 0,
            seg_committed: false,
            pending: VecDeque::new(),
            wait0: None,
            direct_waited: 0,
            owe: false,
            class: thread_class(),
            points: LanePoints::default(),
            hazards: Hazards::default(),
            overlap: Overlap::default(),
            logged: 0,
        }))
    }

    /// Lane 1 for `device`, when `VMMATE_D3D12_ASYNC_COMPUTE=1` (or `=force`, the stress arm) and
    /// the GPU has a second queue, an event and the bounded event wait. None: one queue, as before.
    pub(crate) fn from_env(device: &Device) -> Option<Box<Lanes>> {
        let switch = asyncq::Switch::parse(vmmate_brand::var(asyncq::SWITCH).ok().as_deref());
        if switch == asyncq::Switch::Off {
            return None;
        }
        let force = switch == asyncq::Switch::Force;
        match Self::new(device, force) {
            Ok(lanes) => {
                eprintln!(
                    "vmmate-gpu: async compute lanes on ({}={})",
                    asyncq::SWITCH,
                    if force {
                        "force: stress arm, every compute segment and the direct work before it committed at once"
                    } else {
                        "1"
                    }
                );
                Some(lanes)
            }
            Err(e) => {
                eprintln!("vmmate-gpu: {} on but one queue only: {e}", asyncq::SWITCH);
                None
            }
        }
    }

    /// The queue that is not the executor's current one (residency sets go on both).
    pub(crate) fn parked_queue(&self) -> &Queue {
        &self.queue
    }

    /// The parked lane has work encoded and not committed, or lane 1 has work not finished.
    pub(crate) fn busy(&self) -> bool {
        self.cb_used || self.event.signaled_value() < self.serial
    }

    /// Whether the parked lane has uncommitted work encoded in its command buffer (PQ1 H4).
    pub(crate) fn parked_cb_used(&self) -> bool {
        self.cb_used
    }
}

impl Executor {
    /// Lane 1 is the current lane.
    pub(crate) fn lane1_active(&self) -> bool {
        self.lanes.as_ref().is_some_and(|l| l.active)
    }

    /// Work may be hoisted into the batch prologue: the prologue is a lane-0
    /// buffer committed before the executor's own, so not while lane 1 is current (its queue is
    /// the executor's then) nor while lane 0 owes a wait for lane 1 (the prologue would run
    /// before it).
    pub(crate) fn lanes_hoist_ok(&self) -> bool {
        self.lanes
            .as_ref()
            .is_none_or(|l| !l.active && l.wait0.is_none())
    }

    /// The next lane-0 buffer's link (in queue order: take it where the buffer is committed).
    /// None without lanes, before the first lane record, or while lane 1 is current.
    pub(crate) fn lane0_link(&mut self) -> Option<Link> {
        let first = self
            .lanes
            .as_ref()
            .and_then(|l| l.first)
            .map(|v| (self.event.retained(), v));
        let l = self.lanes.as_mut().filter(|l| !l.active && l.linking)?;
        l.link += 1;
        l.first = None;
        Some(Link {
            event: l.chain.retained(),
            after: l.link - 1,
            value: l.link,
            first,
        })
    }

    /// Encodes a lane-0 buffer's link into `cb` (see [`Self::lane0_link`]); `serial`: the
    /// executor's serial the buffer completes with, for the retire check.
    pub(crate) fn lane0_link_in(&mut self, cb: &mut CommandBuffer, serial: u64) {
        let Some(k) = self.lane0_link() else {
            return;
        };
        if !k.encode(cb) {
            self.stats.lane_errors += 1;
        }
        self.lane0_linked(serial, &k);
    }

    /// Remembers link `k` of a lane-0 buffer completing with `serial` (the retire check).
    pub(crate) fn lane0_linked(&mut self, serial: u64, k: &Link) {
        if let Some(l) = self.lanes.as_mut()
            && l.linked.len() < 4096
        {
            l.linked.push_back((serial, k.value));
        }
    }

    /// Makes `lane` the current lane: ends what the current one has open (held clears, the
    /// encoder) and swaps the queues and command buffers.
    fn lane_switch(&mut self, lane: u8) {
        if self
            .lanes
            .as_ref()
            .is_none_or(|l| l.active == (lane == COMPUTE))
        {
            return;
        }
        if !self.held_clears.is_empty() {
            self.flush_clears();
        }
        self.note_break(crate::tbdr::BreakCause::Other);
        self.end_encoder();
        let Some(l) = self.lanes.as_mut() else {
            return;
        };
        std::mem::swap(&mut self.queue, &mut l.queue);
        std::mem::swap(&mut self.cb, &mut l.cb);
        std::mem::swap(&mut self.cb_used, &mut l.cb_used);
        l.active = !l.active;
        self.compute.all_dirty();
        self.bind.encoder_changed();
    }

    /// Commits lane 1's command buffer (current or parked) if anything was encoded into it: it
    /// signals lane 1's event with the next value and joins `early` with the batch serial.
    fn lane1_commit(&mut self) {
        let enc = self.encoding_serial();
        let Some(l) = self.lanes.as_mut() else {
            return;
        };
        let (cb, used) = if l.active {
            (self.cb.take(), std::mem::take(&mut self.cb_used))
        } else {
            (l.cb.take(), std::mem::take(&mut l.cb_used))
        };
        l.dispatches = 0;
        let Some(mut cb) = cb.filter(|_| used) else {
            return;
        };
        if l.active {
            self.compute.all_dirty();
            l.seg_committed = true;
        }
        l.serial += 1;
        cb.encode_signal(&l.event, l.serial);
        cb.commit();
        self.stats.lane_cbs += 1;
        if let Ok(c) = cb.completion() {
            l.pending.push_back(c.retained());
            self.early.push_back((c, enc));
        }
    }

    /// `commit`'s first step: lane 1 committed and lane 0 current. True if lane 1 was current
    /// (`lanes_after_commit` makes it current again).
    pub(crate) fn lanes_before_commit(&mut self) -> bool {
        let Some(l) = self.lanes.as_ref() else {
            return false;
        };
        let was = l.active;
        self.lane1_commit();
        self.lane_switch(DIRECT);
        was
    }

    /// `commit`'s last step: everything is committed, so lane 0's waits are in its committed
    /// buffers; lane 1 is current again if it was.
    pub(crate) fn lanes_after_commit(&mut self, was_active: bool) {
        if let Some(l) = self.lanes.as_mut() {
            l.wait0 = None;
        }
        if was_active {
            self.lane_switch(COMPUTE);
        }
    }

    /// What the MTL4 queue waits for on lane 1 before a native group: lane 1's event and
    /// [`mtl4_lane1_value`] (None: no lanes, or nothing to wait for).
    pub(crate) fn mtl4_lane1_wait(&self) -> Option<(&SharedEvent, u64)> {
        let l = self.lanes.as_ref()?;
        let v = mtl4_lane1_value(l.active, l.serial, l.direct_waited);
        (v != 0).then_some((&l.event, v))
    }

    /// Lane 0's pending waits into a new lane-0 command buffer (`main_buffer`).
    pub(crate) fn lane_waits_in(&self, cb: &mut CommandBuffer) {
        if let Some(l) = self.lanes.as_ref()
            && !l.active
            && let Some(v) = l.wait0
        {
            let _ = cb.encode_wait_timeout(&l.event, v, WAIT_TIMEOUT_S);
        }
    }

    /// A record lane 1 cannot run arrived while it is current: lane 1's work so far is committed,
    /// lane 0 waits for it, and the rest of the segment runs on lane 0 in order.
    pub(crate) fn lane_check(&mut self, opcode: u16) {
        if !self.lane1_active() || asyncq::lane1_allows(opcode) {
            return;
        }
        self.lane1_commit();
        self.lane_switch(DIRECT);
        self.stats.lane_demotions += 1;
        let Some(l) = self.lanes.as_mut() else {
            return;
        };
        l.owe = true;
        let v = l.serial;
        if l.logged & 1 == 0 {
            l.logged |= 1;
            eprintln!(
                "vmmate-gpu: async compute: opcode {opcode:#x} inside a compute segment, the rest of it runs on the direct queue (counted as lane_demotions)"
            );
        }
        if v > 0 {
            l.wait0 = Some(v);
            let ev = l.event.retained();
            self.note_break(crate::tbdr::BreakCause::Other);
            self.end_encoder();
            let cb = self.main_buffer();
            if !cb.encode_wait_timeout(&ev, v, WAIT_TIMEOUT_S) {
                self.stats.lane_errors += 1;
            }
        }
    }

    /// `Ext::QueueLane`, `Ext::LaneSignal` and `Ext::LaneWait`.
    pub(crate) fn exec_lane(&mut self, cmd: Ext<'_>) -> Result<(), ExecError> {
        let op = cmd.opcode();
        if self.lanes.is_none() {
            // sent only to a consumer whose hello has the bit
            return Err(ExecError::Unsupported {
                op,
                what: "async compute lanes (VMMATE_D3D12_ASYNC_COMPUTE off)",
            });
        }
        let serial = self.serial;
        if let Some(l) = self.lanes.as_mut()
            && !l.linking
        {
            l.linking = true;
            l.first = (serial > 0).then_some(serial);
        }
        match cmd {
            Ext::QueueLane { lane } => {
                let Some((lane, eager)) = asyncq::split_lane_byte(lane) else {
                    return Ok(()); // (refused by the decoder)
                };
                if lane == COMPUTE {
                    self.lane_enter(eager);
                } else {
                    self.lane_leave();
                }
            }
            Ext::LaneSignal { lane, point } => {
                // the producer brackets every signal in its lane; one outside it is taken on its
                // lane, as a LaneWait is
                self.lane_switch(lane);
                // a native group since this lane's last buffer, still running: a buffer of its
                // own carries the gate wait, so the point covers the group (S5b; a cross-queue
                // wait on it would not otherwise)
                if self.copies.d12n.owes(usize::from(lane)) {
                    self.main_buffer();
                }
                let value = if lane == COMPUTE {
                    self.lane1_commit();
                    self.lanes.as_ref().map_or(0, |l| l.serial)
                } else {
                    self.commit();
                    if self.lanes.as_ref().is_some_and(|l| l.first.is_some()) {
                        // lane 0 has pre-linking buffers (`first`) and nothing newly encoded here,
                        // so `commit()` submitted nothing and `link` stayed 0: commit a lane-0
                        // buffer to carry the link (bounded wait on `event >= first`, signal
                        // `chain`) so this point orders later lane-1 waits after those buffers
                        self.main_buffer();
                        self.commit();
                    }
                    self.lanes.as_ref().map_or(0, |l| l.link)
                };
                self.stats.lane_signals += 1;
                if let Some(l) = self.lanes.as_mut() {
                    l.hazards.signal(lane);
                    if !l.points.record(lane, point, value) {
                        self.stats.lane_errors += 1;
                    }
                }
            }
            Ext::LaneWait { lane, on, point } => self.lane_wait(lane, on, point),
            _ => {}
        }
        Ok(())
    }

    /// A compute segment starts: lane 1 becomes current (after a wait for lane 0 when the last
    /// segment was demoted to it).
    fn lane_enter(&mut self, eager: bool) {
        if self.lane1_active() {
            return;
        }
        let owe = self.lanes.as_ref().is_some_and(|l| l.owe);
        let force = self.lanes.as_ref().is_some_and(|l| l.force);
        if owe || (force && (self.cb_used || self.batch_used)) {
            self.commit();
        }
        self.lane_switch(COMPUTE);
        let Some(l) = self.lanes.as_mut() else {
            return;
        };
        let (ev, link) = (l.chain.retained(), l.link);
        l.eager = eager;
        l.owe = false;
        l.seg_committed = false;
        if owe && link > 0 {
            let cb = self.main_buffer();
            if !cb.encode_wait_timeout(&ev, link, WAIT_TIMEOUT_S) {
                self.stats.lane_errors += 1;
            }
        }
    }

    /// A compute segment ends: committed now when the policy says the GPU gains from an early
    /// start, then lane 0 is current again.
    fn lane_leave(&mut self) {
        if !self.lane1_active() {
            return;
        }
        let used = self.cb_used;
        let lane0_busy = self.event.signaled_value() < self.serial;
        let Some(l) = self.lanes.as_mut() else {
            return;
        };
        // (a bracket around a signal alone encodes nothing: not a segment; one whose work a
        // LaneSignal already committed is, and so is one holding only a LaneWait, which leaves
        // the wait in lane 1's buffer: design 4.3)
        if used || l.seg_committed {
            self.stats.lane_segments += 1;
        }
        l.class = thread_class();
        if (l.force && used) || asyncq::commit_now(l.eager, l.dispatches, lane0_busy, l.class) {
            self.lane1_commit();
        }
        self.lane_switch(DIRECT);
    }

    /// Lane `lane`'s later work waits on the CPU (bounded) for lane `on`'s point `point`.
    fn lane_wait(&mut self, lane: u8, on: u8, point: u64) {
        let Some(l) = self.lanes.as_mut() else {
            return;
        };
        let event = if on == COMPUTE {
            l.event.retained()
        } else {
            l.chain.retained()
        };
        let v = match l.points.resolve(on, point) {
            Resolve::Done => return,
            Resolve::Unknown => {
                self.stats.lane_errors += 1;
                return;
            }
            Resolve::Wait(v) => v,
        };
        l.hazards.wait(lane, on, point);
        // the encoder holds work from before the wait: ended first
        self.lane_switch(lane);
        self.note_break(crate::tbdr::BreakCause::Other);
        self.end_encoder();
        if lane == DIRECT
            && on == COMPUTE
            && let Some(l) = self.lanes.as_mut()
        {
            l.wait0 = Some(l.wait0.map_or(v, |w| w.max(v)));
            l.direct_waited = l.direct_waited.max(v);
        }
        let cb = self.main_buffer();
        if cb.encode_wait_timeout(&event, v, WAIT_TIMEOUT_S) {
            self.stats.lane_waits += 1;
        } else {
            self.stats.lane_errors += 1;
        }
        self.compute.all_dirty();
        self.bind.encoder_changed();
    }

    /// Tests: lane 1's last committed value and lane 0's pending wait for lane 1.
    #[cfg(test)]
    pub(crate) fn lane_state(&self) -> Option<(u64, Option<u64>)> {
        self.lanes.as_ref().map(|l| (l.serial, l.wait0))
    }

    /// Lanes exist and a lane record arrived (`linking`): from then on the per-dispatch hazard
    /// map, the lane-0 timings and the fence's early-buffer watch run; before it (and for an app
    /// that never makes a compute queue, D3D11 included) none of them does.
    pub(crate) fn lanes_linked(&self) -> bool {
        self.lanes.as_ref().is_some_and(|l| l.linking)
    }

    /// After a dispatch was encoded: the segment's work count and the hazard tracker.
    pub(crate) fn lane_dispatched(&mut self) {
        let Some(l) = self.lanes.as_mut().filter(|l| l.linking) else {
            return;
        };
        self.stats.lane_tracked += 1;
        let lane = if l.active { COMPUTE } else { DIRECT };
        if l.active {
            l.dispatches += 1;
        }
        let mut hit = false;
        self.compute
            .for_each_resource(|key, write| hit |= l.hazards.access(lane, key, write));
        if hit {
            self.stats.lane_hazards += 1;
            if l.logged & 2 == 0 {
                l.logged |= 2;
                eprintln!(
                    "vmmate-gpu: async compute: a dispatch touches a resource the other queue used with no fence between them (D3D12 leaves that undefined; counted as lane_hazards, nothing added)"
                );
            }
        }
    }

    /// A lane-0 command buffer finished at GPU times `(start, end)` (`retire`).
    pub(crate) fn lane0_ran(&mut self, (start, end): (f64, f64)) {
        if let Some(l) = self.lanes.as_mut().filter(|l| l.linking) {
            self.stats.lane_tracked += 1;
            let d = l.overlap.add(DIRECT, start, end);
            self.stats.lane_overlap_us += (d * 1e6) as u64;
        }
    }

    /// An `early` command buffer finished (`retire`): lane 1's own (in order) or lane 0's.
    pub(crate) fn early_ran(&mut self, c: &Completion) {
        let Some(l) = self.lanes.as_mut().filter(|l| l.linking) else {
            return;
        };
        let (start, end) = c.gpu_times();
        let lane = if l.pending.front().is_some_and(|p| p.is(c)) {
            l.pending.pop_front();
            self.stats.lane_gpu_us += ((end - start).max(0.0) * 1e6) as u64;
            COMPUTE
        } else {
            DIRECT
        };
        let d = l.overlap.add(lane, start, end);
        self.stats.lane_overlap_us += (d * 1e6) as u64;
    }

    /// Lane 1's points the GPU has passed (`retire`).
    pub(crate) fn lanes_retired(&mut self) {
        let completed = self.completed;
        let Some(l) = self.lanes.as_mut() else {
            return;
        };
        let chain = l.chain.signaled_value();
        let mut late = chain < l.chain_seen;
        l.chain_seen = chain;
        while let Some(&(s, link)) = l.linked.front() {
            if s > completed {
                break;
            }
            l.linked.pop_front();
            late |= chain < link;
        }
        if late {
            self.stats.lane_errors += 1;
            if l.logged & 4 == 0 {
                l.logged |= 4;
                eprintln!(
                    "vmmate-gpu: async compute: a lane-0 chain wait timed out (a GPU stall over {WAIT_TIMEOUT_S} s; counted as lane_errors)"
                );
            }
        }
        l.points.completed(COMPUTE, l.event.signaled_value());
        l.points.completed(DIRECT, chain);
    }
}

#[cfg(test)]
mod tests {
    use super::{Lanes, mtl4_lane1_value};
    use crate::Executor;
    use std::time::{Duration, Instant};
    use vmmate_gpucmd::Ext;
    use vmmate_gpucmd::asyncq::{COMPUTE, DIRECT, Resolve, WAIT_TIMEOUT_S};
    use vmmate_metal::{Device, Pool, SharedEvent};

    struct SignalOnDrop(SharedEvent, u64);

    impl Drop for SignalOnDrop {
        fn drop(&mut self) {
            self.0.signal(self.1);
        }
    }

    fn lanes_executor() -> (Device, Executor) {
        let dev = Device::system_default().expect("Metal device");
        let mut ex = Executor::new(dev.clone()).expect("executor");
        ex.lanes = Some(Lanes::new(&dev, false).expect("async compute lanes"));
        ex.untracked = false;
        (dev, ex)
    }

    #[test]
    fn an_mtl4_group_on_lane_1_waits_for_its_tail() {
        assert_eq!(mtl4_lane1_value(false, 0, 0), 0, "no lane work: no wait");
        assert_eq!(
            mtl4_lane1_value(false, 7, 3),
            3,
            "a direct group waits only for what a direct LaneWait named"
        );
        assert_eq!(
            mtl4_lane1_value(true, 7, 3),
            7,
            "a compute queue's group waits for lane 1's last committed value (M7)"
        );
        assert_eq!(mtl4_lane1_value(true, 2, 3), 3, "never below a named wait");
    }

    /// A DIRECT LaneSignal with pre-linking lane-0 work in flight and nothing newly encoded must
    /// commit a link buffer (bounded wait on `event >= first`, signal `chain`) so the recorded
    /// point value is > 0 and orders later lane-1 waits after the pre-linking buffer.
    #[test]
    fn direct_lane_signal_links_pre_linking_serial() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let (dev, mut ex) = lanes_executor();
        let gate = dev.new_shared_event().expect("shared event");
        let release = SignalOnDrop(gate.retained(), 1);

        // Commit a lane-0 buffer before any lane record; hold it via a bounded gate.
        {
            let cb = ex.main_buffer();
            assert!(cb.encode_wait_timeout(&gate, 1, WAIT_TIMEOUT_S));
        }
        ex.commit();
        assert_eq!(ex.serial, 1);
        assert!(!ex.cb_used && !ex.batch_used && ex.cb.is_none());
        let cbs_before = ex.stats.command_buffers;

        // First lane record: DIRECT LaneSignal while lane 0 is idle.
        ex.exec_lane(Ext::LaneSignal {
            lane: DIRECT,
            point: 1,
        })
        .expect("direct lane signal");
        ex.retire();

        {
            let l = ex.lanes.as_ref().expect("lanes");
            assert!(l.linking);
            assert_eq!(l.first, None, "pre-linking serial must be consumed");
            assert_eq!(l.link, 1, "chain link must advance to cover serial 1");
            assert_eq!(ex.serial, 2, "link buffer commits on lane 0");
            assert_eq!(ex.stats.command_buffers, cbs_before + 1);
            assert_eq!(
                l.chain.signaled_value(),
                0,
                "chain must not signal while pre-linking buffer is still held"
            );
            assert_eq!(
                l.points.resolve(DIRECT, 1),
                Resolve::Wait(1),
                "point 1 must resolve to chain >= 1 while serial 1 is in flight"
            );
        }

        // A second DIRECT LaneSignal with nothing new encoded submits no extra buffer.
        assert_eq!(ex.lanes.as_ref().expect("lanes").first, None);
        let cbs_after_first = ex.stats.command_buffers;
        ex.exec_lane(Ext::LaneSignal {
            lane: DIRECT,
            point: 2,
        })
        .expect("second direct lane signal");
        assert_eq!(
            ex.stats.command_buffers, cbs_after_first,
            "already-covered serial must not commit an extra buffer"
        );
        {
            let l = ex.lanes.as_ref().expect("lanes");
            assert_eq!(l.link, 1);
            assert_eq!(l.points.resolve(DIRECT, 2), Resolve::Wait(1));
        }

        // A lane-1 wait on point 1 encodes a GPU wait instead of resolving immediately.
        ex.exec_lane(Ext::QueueLane { lane: COMPUTE })
            .expect("enter lane 1");
        ex.exec_lane(Ext::LaneWait {
            lane: COMPUTE,
            on: DIRECT,
            point: 1,
        })
        .expect("lane 1 wait");
        assert_eq!(ex.stats.lane_waits, 1);
        ex.exec_lane(Ext::QueueLane { lane: DIRECT })
            .expect("leave lane 1");

        // Release the pre-linking buffer and drain to completion.
        drop(release);
        let deadline = Instant::now() + Duration::from_secs(5);
        while ex.completed < ex.serial || !ex.early.is_empty() {
            assert!(Instant::now() < deadline, "link buffer did not complete");
            ex.retire();
            std::thread::sleep(Duration::from_millis(1));
        }
        let l = ex.lanes.as_ref().expect("lanes");
        assert!(l.chain.signaled_value() >= 1);
        assert_eq!(l.points.resolve(DIRECT, 1), Resolve::Done);
        assert_eq!(l.points.resolve(DIRECT, 2), Resolve::Done);
        assert_eq!(ex.stats.lane_errors, 0);
    }

    /// With no lane-0 work ever committed (`serial == 0`), an idle DIRECT LaneSignal commits
    /// nothing and keeps `link == 0`.
    #[test]
    fn direct_lane_signal_with_serial_zero_submits_nothing() {
        vmmate_gpulock::gpu_test_guard!();
        let _pool = Pool::new();
        let (_dev, mut ex) = lanes_executor();
        assert_eq!(ex.serial, 0);
        ex.exec_lane(Ext::LaneSignal {
            lane: DIRECT,
            point: 1,
        })
        .expect("direct lane signal");
        let l = ex.lanes.as_ref().expect("lanes");
        assert!(l.linking);
        assert_eq!(l.first, None);
        assert_eq!(l.link, 0);
        assert_eq!(ex.serial, 0);
        assert_eq!(ex.stats.command_buffers, 0);
        assert_eq!(ex.stats.lane_errors, 0);
    }
}
