//! Queue gates: `ID3D12CommandQueue::Wait` on one in-order stream (docs/designs/d3d12-progress.md).
//!
//! Every queue of a device replays through one worker in issue order, so a Wait for a signal
//! already issued is met by that order alone. A Wait for a value nobody has issued yet
//! (wait-before-signal) blocks only its own queue: later ops of that queue are held back
//! here, other queues go on, and the ops follow once the signal is issued on another queue
//! or the CPU sets the fence. No thread and no GPU command buffer ever waits on a gate.
//!
//! ```text
//!   op(q) ---- q blocked? --yes--> q.deferred (FIFO, may hold further waits)
//!                |no                    | gate opens (signal issued, CPU signal, limit)
//!                v                      v
//!            outbound FIFO <------------+
//!                | pop_outbound (one dispatcher thread at a time)
//!                v
//!         worker, or the caller's thread
//! ```
//!
//! This type is the state only. The caller holds it in a mutex and takes `pop_outbound` in
//! a loop; [`Gates::begin_dispatch`] keeps that loop to one thread, so a job that runs inline
//! and calls back here appends and returns instead of deadlocking or overtaking.
//!
//! The issue order of signals is what opens gates, so a Signal behind a closed gate counts
//! only once it reaches outbound: it must not satisfy another queue's Wait early.

use std::collections::{HashMap, VecDeque};

/// A device's queue (the caller's numbering).
pub type QueueId = u32;
/// A fence (the caller's numbering, unique per fence; never reused).
pub type FenceId = u64;

/// A closed gate: the fence value a queue waits for and when (milliseconds, caller's clock).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Gate {
    fence: FenceId,
    value: u64,
    since_ms: u64,
}

enum Op<J> {
    Job {
        job: J,
        signal: Option<(FenceId, u64)>,
        present: bool,
    },
    Wait {
        fence: FenceId,
        value: u64,
    },
}

struct Queue<J> {
    gate: Option<Gate>,
    deferred: VecDeque<Op<J>>,
}

impl<J> Default for Queue<J> {
    fn default() -> Self {
        Self {
            gate: None,
            deferred: VecDeque::new(),
        }
    }
}

/// A job leaving the gates, in the order the worker must run it.
#[derive(Debug, PartialEq, Eq)]
pub struct Released<J> {
    pub job: J,
    /// The signal this job issues: the caller records it on the fence.
    pub signal: Option<(FenceId, u64)>,
    pub present: bool,
}

/// What [`Gates::wait`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitOutcome {
    /// Nothing held back: the value was already reached.
    Met,
    /// The queue is (or stays) blocked: the caller must watch this fence, then re-read its
    /// value and call [`Gates::fence_reached`] (the CPU signal may have come before the
    /// watch; see the module docs of the COM layer).
    Blocked,
}

/// Hold no more than this behind gates: past it they open (a gate is an order guarantee, not
/// a licence to grow without bound).
pub const MAX_DEFERRED_OPS: usize = 1 << 14;
/// Presents held behind gates before they open: a gated title that keeps presenting is
/// frames behind, and the swap chain's buffers are all queued by then.
pub const MAX_DEFERRED_PRESENTS: usize = 16;

/// The device's gates (see the module docs).
pub struct Gates<J> {
    queues: HashMap<QueueId, Queue<J>>,
    outbound: VecDeque<Released<J>>,
    dispatching: bool,
    /// Signals in outbound or dispatched: (fence, value) of a Signal issued while the caller
    /// has not yet recorded it on the fence (see [`Gates::issued`]).
    issued: HashMap<FenceId, u64>,
    deferred_ops: usize,
    deferred_presents: usize,
    /// Gates opened by the limits, not by a signal (once-logging, tests).
    pub forced: u64,
}

impl<J> Default for Gates<J> {
    fn default() -> Self {
        Self {
            queues: HashMap::new(),
            outbound: VecDeque::new(),
            dispatching: false,
            issued: HashMap::new(),
            deferred_ops: 0,
            deferred_presents: 0,
            forced: 0,
        }
    }
}

impl<J> Gates<J> {
    /// The highest value issued on `fence` through these gates (0: none).
    pub fn issued(&self, fence: FenceId) -> u64 {
        self.issued.get(&fence).copied().unwrap_or(0)
    }

    /// Whether any gate is closed.
    pub fn any_gate(&self) -> bool {
        self.queues.values().any(|q| q.gate.is_some())
    }

    /// Whether `queue` holds ops behind a closed gate.
    pub fn is_blocked(&self, queue: QueueId) -> bool {
        self.queues.get(&queue).is_some_and(|q| q.gate.is_some())
    }

    /// The earliest closed gate's start (milliseconds), for the limit's timer.
    pub fn oldest_gate_ms(&self) -> Option<u64> {
        self.queues
            .values()
            .filter_map(|q| q.gate.map(|g| g.since_ms))
            .min()
    }

    /// A queue operation: `signal` is the fence value this job issues.
    pub fn op(
        &mut self,
        queue: QueueId,
        job: J,
        signal: Option<(FenceId, u64)>,
        present: bool,
        now_ms: u64,
    ) {
        let q = self.queues.entry(queue).or_default();
        if q.gate.is_some() {
            q.deferred.push_back(Op::Job {
                job,
                signal,
                present,
            });
            self.deferred_ops += 1;
            self.deferred_presents += usize::from(present);
            if self.deferred_ops > MAX_DEFERRED_OPS
                || self.deferred_presents > MAX_DEFERRED_PRESENTS
            {
                self.forced += 1;
                self.release_all(now_ms);
            }
            return;
        }
        self.send(job, signal, present);
        if signal.is_some() {
            self.open_gates(now_ms);
        }
    }

    /// `ID3D12CommandQueue::Wait`. `reached`: the fence's value now (completed, or issued as
    /// the caller's fence records it).
    pub fn wait(
        &mut self,
        queue: QueueId,
        fence: FenceId,
        value: u64,
        reached: u64,
        now_ms: u64,
    ) -> WaitOutcome {
        let issued = self.issued(fence);
        let q = self.queues.entry(queue).or_default();
        if q.gate.is_some() {
            // behind a closed gate: judged when it reaches the front
            q.deferred.push_back(Op::Wait { fence, value });
            self.deferred_ops += 1;
            return WaitOutcome::Blocked;
        }
        if reached >= value || issued >= value {
            return WaitOutcome::Met;
        }
        q.gate = Some(Gate {
            fence,
            value,
            since_ms: now_ms,
        });
        WaitOutcome::Blocked
    }

    /// The fence reached `value` outside these gates (a CPU signal, a signal completed by
    /// another device's queue). Lowers nothing: see [`Gates::fence_set`] for a reset.
    pub fn fence_reached(&mut self, fence: FenceId, value: u64, now_ms: u64) {
        let e = self.issued.entry(fence).or_insert(0);
        *e = (*e).max(value);
        self.open_gates(now_ms);
    }

    /// A CPU signal: the fence is now exactly `value` (it may go down, as on Windows).
    pub fn fence_set(&mut self, fence: FenceId, value: u64, now_ms: u64) {
        self.issued.insert(fence, value);
        self.open_gates(now_ms);
    }

    /// The app released the fence, so no new Signal or Wait can name it. Its entry goes, so
    /// every held Wait on it is settled now, or it could re-close on a value already issued:
    /// a Wait already reached, or above anything still held, is met (nothing can ever signal
    /// it). A Wait a held Signal will meet stays: that Signal still runs and re-creates the
    /// entry (at most one per fence; ids are not reused, so it can meet nothing else).
    pub fn fence_gone(&mut self, fence: FenceId, now_ms: u64) {
        let reached = self.issued.remove(&fence).unwrap_or(0);
        let held = self
            .queues
            .values()
            .flat_map(|q| &q.deferred)
            .filter_map(|op| match op {
                Op::Job {
                    signal: Some((f, v)),
                    ..
                } if *f == fence => Some(*v),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        let met = |value: u64| value <= reached || value > held;
        let mut open = Vec::new();
        for (id, q) in &mut self.queues {
            let before = q.deferred.len();
            q.deferred.retain(
                |op| !matches!(op, Op::Wait { fence: f, value } if *f == fence && met(*value)),
            );
            self.deferred_ops = self.deferred_ops.saturating_sub(before - q.deferred.len());
            if q.gate.is_some_and(|g| g.fence == fence && met(g.value)) {
                q.gate = None;
                open.push(*id);
            }
        }
        for id in open {
            self.advance(id, now_ms);
        }
        self.open_gates(now_ms);
    }

    /// Opens every gate older than `limit_ms` (the limit's timer). Returns how many.
    pub fn release_expired(&mut self, now_ms: u64, limit_ms: u64) -> usize {
        let mut opened = 0;
        let ids: Vec<QueueId> = self.queues.keys().copied().collect();
        for id in ids {
            let Some(q) = self.queues.get_mut(&id) else {
                continue;
            };
            if q.gate
                .is_some_and(|g| now_ms.saturating_sub(g.since_ms) >= limit_ms)
            {
                q.gate = None;
                opened += 1;
                self.forced += 1;
                self.advance(id, now_ms);
            }
        }
        if opened > 0 {
            self.open_gates(now_ms);
        }
        opened
    }

    /// Opens every gate of `queue` and sends its ops in order (the queue is going away).
    /// Further waits among its ops are dropped: nothing can follow them.
    pub fn release_queue(&mut self, queue: QueueId, now_ms: u64) {
        let Some(q) = self.queues.get_mut(&queue) else {
            return;
        };
        if q.gate.take().is_some() {
            self.forced += 1;
        }
        let ops: Vec<Op<J>> = q.deferred.drain(..).collect();
        for op in ops {
            match op {
                Op::Job {
                    job,
                    signal,
                    present,
                } => {
                    self.deferred_ops = self.deferred_ops.saturating_sub(1);
                    self.deferred_presents =
                        self.deferred_presents.saturating_sub(usize::from(present));
                    self.send(job, signal, present);
                }
                Op::Wait { .. } => self.deferred_ops = self.deferred_ops.saturating_sub(1),
            }
        }
        self.queues.remove(&queue);
        self.open_gates(now_ms);
    }

    /// Opens every gate and sends every held op, queue by queue in order, ignoring further
    /// waits (a removed device, a drain out of time). The order between queues is then the
    /// order Wait would have ignored: today's behaviour without gates.
    pub fn release_all(&mut self, now_ms: u64) {
        let ids: Vec<QueueId> = self.queues.keys().copied().collect();
        for id in ids {
            self.release_queue(id, now_ms);
        }
    }

    /// Becomes the dispatcher if none is active: true means the caller loops on
    /// [`Gates::pop_outbound`] (dropping its lock around each job) until it returns None.
    /// False means another thread is, and it will take whatever this thread appended.
    pub fn begin_dispatch(&mut self) -> bool {
        if self.dispatching || self.outbound.is_empty() {
            return false;
        }
        self.dispatching = true;
        true
    }

    /// The next job to hand to the worker; None ends the dispatcher's turn.
    pub fn pop_outbound(&mut self) -> Option<Released<J>> {
        let r = self.outbound.pop_front();
        if r.is_none() {
            self.dispatching = false;
        }
        r
    }

    /// Whether jobs wait to be dispatched or a dispatcher is running.
    pub fn outbound_busy(&self) -> bool {
        self.dispatching || !self.outbound.is_empty()
    }

    fn send(&mut self, job: J, signal: Option<(FenceId, u64)>, present: bool) {
        if let Some((f, v)) = signal {
            let e = self.issued.entry(f).or_insert(0);
            *e = (*e).max(v);
        }
        self.outbound.push_back(Released {
            job,
            signal,
            present,
        });
    }

    /// Opens gates whose value was reached until nothing changes (a released Signal may open
    /// another queue's gate).
    fn open_gates(&mut self, now_ms: u64) {
        loop {
            let mut moved = false;
            let ids: Vec<QueueId> = self.queues.keys().copied().collect();
            for id in ids {
                let Some(g) = self.queues.get(&id).and_then(|q| q.gate) else {
                    continue;
                };
                if self.issued.get(&g.fence).copied().unwrap_or(0) >= g.value {
                    if let Some(q) = self.queues.get_mut(&id) {
                        q.gate = None;
                    }
                    self.advance(id, now_ms);
                    moved = true;
                }
            }
            if !moved {
                return;
            }
        }
    }

    /// Sends `queue`'s held ops up to the next Wait not yet met, which closes its gate again.
    fn advance(&mut self, queue: QueueId, now_ms: u64) {
        loop {
            let Some(q) = self.queues.get_mut(&queue) else {
                return;
            };
            match q.deferred.pop_front() {
                None => return,
                Some(Op::Job {
                    job,
                    signal,
                    present,
                }) => {
                    self.deferred_ops = self.deferred_ops.saturating_sub(1);
                    self.deferred_presents =
                        self.deferred_presents.saturating_sub(usize::from(present));
                    self.send(job, signal, present);
                }
                Some(Op::Wait { fence, value }) => {
                    self.deferred_ops = self.deferred_ops.saturating_sub(1);
                    if self.issued.get(&fence).copied().unwrap_or(0) < value {
                        if let Some(q) = self.queues.get_mut(&queue) {
                            q.gate = Some(Gate {
                                fence,
                                value,
                                since_ms: now_ms,
                            });
                        }
                        return;
                    }
                }
            }
        }
    }
}

/// `SetEventOnMultipleFenceCompletion`'s condition: all fences or any one reached.
#[derive(Debug)]
pub struct MultiWait {
    remaining: u32,
    any: bool,
    fired: bool,
}

impl MultiWait {
    /// A wait on `fences` fences, of which `already` have reached their value. None when it
    /// is met now (`any` with one reached, or all reached; zero fences are met, as nothing
    /// is outstanding).
    pub fn new(fences: u32, already: u32, any: bool) -> Option<Self> {
        let left = fences.saturating_sub(already);
        if left == 0 || (any && already > 0) {
            return None;
        }
        Some(Self {
            remaining: left,
            any,
            fired: false,
        })
    }

    /// One fence reached its value: true once, the time the wait is met.
    pub fn one_reached(&mut self) -> bool {
        if self.fired {
            return false;
        }
        self.remaining = self.remaining.saturating_sub(1);
        if self.any || self.remaining == 0 {
            self.fired = true;
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A script step for the exhaustive model below.
    #[derive(Clone, Copy, Debug)]
    enum Step {
        Exec(QueueId, u32),
        Signal(QueueId, FenceId, u64, u32),
        Wait(QueueId, FenceId, u64),
        CpuSignal(FenceId, u64),
        Gone(FenceId),
    }

    fn run_script(g: &mut Gates<u32>, steps: &[Step], out: &mut Vec<Released<u32>>) {
        for s in steps {
            match *s {
                Step::Exec(q, j) => g.op(q, j, None, false, 0),
                Step::Signal(q, f, v, j) => g.op(q, j, Some((f, v)), false, 0),
                Step::Wait(q, f, v) => {
                    let _ = g.wait(q, f, v, 0, 0);
                }
                Step::CpuSignal(f, v) => g.fence_reached(f, v, 0),
                Step::Gone(f) => g.fence_gone(f, 0),
            }
            pump(g, out);
        }
    }

    fn pump(g: &mut Gates<u32>, out: &mut Vec<Released<u32>>) {
        if g.begin_dispatch() {
            while let Some(r) = g.pop_outbound() {
                out.push(r);
            }
        }
    }

    fn jobs(out: &[Released<u32>]) -> Vec<u32> {
        out.iter().map(|r| r.job).collect()
    }

    /// Every interleaving of the threads' scripts, each thread's own order kept.
    fn interleavings(threads: &[Vec<Step>]) -> Vec<Vec<Step>> {
        fn rec(
            threads: &[Vec<Step>],
            at: &mut Vec<usize>,
            cur: &mut Vec<Step>,
            all: &mut Vec<Vec<Step>>,
        ) {
            let mut done = true;
            for t in 0..threads.len() {
                if at[t] < threads[t].len() {
                    done = false;
                    cur.push(threads[t][at[t]]);
                    at[t] += 1;
                    rec(threads, at, cur, all);
                    at[t] -= 1;
                    cur.pop();
                }
            }
            if done {
                all.push(cur.clone());
            }
        }
        let mut all = Vec::new();
        rec(
            threads,
            &mut vec![0; threads.len()],
            &mut Vec::new(),
            &mut all,
        );
        all
    }

    #[test]
    fn wait_with_the_signal_already_issued_holds_nothing() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        run_script(
            &mut g,
            &[
                Step::Signal(1, 7, 1, 10),
                Step::Wait(2, 7, 1),
                Step::Exec(2, 20),
            ],
            &mut out,
        );
        assert_eq!(jobs(&out), [10, 20]);
        assert!(!g.any_gate());
    }

    #[test]
    fn wait_before_signal_runs_the_signals_work_first_and_others_go_on() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        run_script(
            &mut g,
            &[
                Step::Wait(2, 7, 1),
                Step::Exec(2, 20),
                Step::Exec(3, 30),
                Step::Exec(1, 10),
                Step::Signal(1, 7, 1, 11),
            ],
            &mut out,
        );
        assert_eq!(jobs(&out), [30, 10, 11, 20]);
    }

    /// A Signal behind a closed gate does not satisfy another queue's Wait: Windows would run
    /// C after B's signal, which runs after A's.
    #[test]
    fn a_gated_signal_does_not_satisfy_a_wait_and_cascades_when_it_is_released() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        run_script(
            &mut g,
            &[
                Step::Wait(2, 7, 1),
                Step::Signal(2, 8, 1, 20),
                Step::Wait(3, 8, 1),
                Step::Exec(3, 30),
                Step::Signal(1, 7, 1, 10),
            ],
            &mut out,
        );
        assert_eq!(jobs(&out), [10, 20, 30]);
    }

    #[test]
    fn a_second_wait_in_the_deferred_ops_closes_the_gate_again() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        run_script(
            &mut g,
            &[
                Step::Wait(2, 7, 1),
                Step::Exec(2, 20),
                Step::Wait(2, 7, 2),
                Step::Exec(2, 21),
                Step::CpuSignal(7, 1),
            ],
            &mut out,
        );
        assert_eq!(jobs(&out), [20]);
        assert!(g.is_blocked(2));
        run_script(&mut g, &[Step::CpuSignal(7, 2)], &mut out);
        assert_eq!(jobs(&out), [20, 21]);
    }

    /// A deferred Wait already met (its signal came while it was held) does not close again.
    #[test]
    fn a_deferred_wait_met_meanwhile_passes() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        run_script(
            &mut g,
            &[
                Step::Wait(2, 7, 1),
                Step::Wait(2, 8, 1),
                Step::Exec(2, 20),
                Step::CpuSignal(8, 1),
                Step::CpuSignal(7, 1),
            ],
            &mut out,
        );
        assert_eq!(jobs(&out), [20]);
    }

    /// Each gate has a value the fence's `reached` answers at the Wait call.
    #[test]
    fn a_fence_value_the_caller_reports_meets_the_wait() {
        let mut g = Gates::<u32>::default();
        assert_eq!(g.wait(1, 7, 3, 3, 0), WaitOutcome::Met);
        assert_eq!(g.wait(1, 7, 4, 3, 0), WaitOutcome::Blocked);
        assert!(g.is_blocked(1));
    }

    /// vkd3d's race (a CPU signal before the blocked op was written): the signal arrived before
    /// the Wait, the Wait sees the value through `issued` even when the caller's read was old.
    #[test]
    fn a_cpu_signal_just_before_the_wait_is_not_lost() {
        let mut g = Gates::<u32>::default();
        g.fence_reached(7, 1, 0);
        assert_eq!(g.wait(1, 7, 1, 0, 0), WaitOutcome::Met);
    }

    /// The other side of the race: the Wait closed its gate on a stale read and the caller,
    /// having registered its watch, re-reads the value and reports it.
    #[test]
    fn a_stale_read_is_repaired_by_the_callers_recheck() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        assert_eq!(g.wait(1, 7, 1, 0, 0), WaitOutcome::Blocked);
        g.op(1, 5u32, None, false, 0);
        g.fence_reached(7, 1, 0);
        pump(&mut g, &mut out);
        assert_eq!(jobs(&out), [5]);
    }

    #[test]
    fn a_cycle_opens_at_the_limit_and_not_before() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        assert_eq!(g.wait(1, 7, 1, 0, 100), WaitOutcome::Blocked);
        g.op(1, 10u32, Some((8, 1)), false, 0);
        assert_eq!(g.wait(2, 8, 1, 0, 100), WaitOutcome::Blocked);
        g.op(2, 20u32, Some((7, 1)), false, 0);
        pump(&mut g, &mut out);
        assert!(out.is_empty());
        assert_eq!(g.release_expired(100 + 9_999, 10_000), 0);
        assert_eq!(g.oldest_gate_ms(), Some(100));
        assert!(g.release_expired(100 + 10_000, 10_000) > 0);
        pump(&mut g, &mut out);
        let mut got = jobs(&out);
        got.sort_unstable();
        assert_eq!(got, [10, 20]);
        assert!(!g.any_gate());
        assert_eq!(g.forced, 2, "both queues' gates opened by the limit");
    }

    /// One expired gate releasing a Signal also opens the gate that Signal met, by the signal
    /// (counted once as forced).
    #[test]
    fn an_expired_gate_cascades_through_its_signal() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        assert_eq!(g.wait(1, 7, 1, 0, 0), WaitOutcome::Blocked);
        g.op(1, 10u32, Some((8, 1)), false, 0);
        assert_eq!(g.wait(2, 8, 1, 0, 5_000), WaitOutcome::Blocked);
        g.op(2, 20u32, None, false, 0);
        assert_eq!(g.release_expired(10_000, 10_000), 1);
        pump(&mut g, &mut out);
        assert_eq!(jobs(&out), [10, 20]);
        assert_eq!(g.forced, 1);
    }

    #[test]
    fn release_queue_sends_its_ops_in_order_and_drops_its_waits() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        assert_eq!(g.wait(1, 7, 1, 0, 0), WaitOutcome::Blocked);
        g.op(1, 10u32, None, false, 0);
        assert_eq!(g.wait(1, 7, 2, 0, 0), WaitOutcome::Blocked);
        g.op(1, 11u32, None, false, 0);
        g.op(2, 20u32, None, false, 0);
        g.release_queue(1, 0);
        pump(&mut g, &mut out);
        assert_eq!(jobs(&out), [20, 10, 11]);
        assert!(!g.is_blocked(1));
    }

    #[test]
    fn a_title_presenting_behind_a_gate_opens_it_at_the_cap() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        assert_eq!(g.wait(1, 7, 1, 0, 0), WaitOutcome::Blocked);
        for i in 0..=MAX_DEFERRED_PRESENTS as u32 {
            g.op(1, i, None, true, 0);
        }
        pump(&mut g, &mut out);
        assert_eq!(out.len(), MAX_DEFERRED_PRESENTS + 1);
        assert!(out.iter().all(|r| r.present));
        assert!(!g.any_gate());
    }

    /// Deferred ops are counted out exactly: a cap reached once does not stay reached.
    #[test]
    fn deferred_counts_return_to_zero() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        for round in 0..64u64 {
            assert_eq!(g.wait(1, 7, round + 1, round, 0), WaitOutcome::Blocked);
            g.op(1, 1u32, None, true, 0);
            g.fence_reached(7, round + 1, 0);
            pump(&mut g, &mut out);
        }
        assert_eq!(out.len(), 64);
        assert_eq!(g.forced, 0, "64 presents one at a time never reach the cap");
    }

    #[test]
    fn a_dispatcher_turn_takes_what_a_reentrant_job_appends() {
        let mut g = Gates::<u32>::default();
        g.op(1, 1, None, false, 0);
        assert!(g.begin_dispatch());
        assert_eq!(g.pop_outbound().map(|r| r.job), Some(1));
        // the job runs inline and queues another: this thread is the dispatcher already
        g.op(1, 2, None, false, 0);
        assert!(!g.begin_dispatch(), "only one dispatcher");
        assert!(g.outbound_busy());
        assert_eq!(g.pop_outbound().map(|r| r.job), Some(2));
        assert_eq!(g.pop_outbound().map(|r| r.job), None);
        assert!(!g.outbound_busy());
        assert!(!g.begin_dispatch(), "nothing to dispatch");
    }

    #[test]
    fn cpu_reset_lowers_what_a_later_wait_sees() {
        let mut g = Gates::<u32>::default();
        g.fence_reached(7, 5, 0);
        assert_eq!(g.wait(1, 7, 5, 0, 0), WaitOutcome::Met);
        g.fence_set(7, 0, 0);
        assert_eq!(g.wait(1, 7, 5, 0, 0), WaitOutcome::Blocked);
    }

    #[test]
    fn fence_gone_forgets_it() {
        let mut g = Gates::<u32>::default();
        g.fence_reached(7, 5, 0);
        g.fence_gone(7, 0);
        assert_eq!(g.issued(7), 0);
    }

    /// The review's stall: the fence's entry went while a Wait met by it was still held, so
    /// that Wait closed the gate again and cost the whole limit.
    #[test]
    fn a_held_wait_on_a_fence_released_after_its_signal_does_not_close_again() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        run_script(
            &mut g,
            &[
                Step::Signal(1, 7, 1, 100),
                Step::Wait(2, 10, 1),
                Step::Wait(2, 7, 1),
                Step::Exec(2, 200),
                Step::Gone(7),
                Step::CpuSignal(10, 1),
            ],
            &mut out,
        );
        assert_eq!(jobs(&out), [100, 200]);
        assert!(!g.any_gate());
        assert_eq!(g.forced, 0, "no limit involved");
        assert_eq!(g.deferred_ops, 0);
    }

    /// Nothing can signal a released fence, so waiting for the limit would only cost time.
    #[test]
    fn a_gate_on_a_released_fence_nothing_will_signal_opens() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        run_script(
            &mut g,
            &[
                Step::Wait(2, 7, 1),
                Step::Exec(2, 200),
                Step::Wait(3, 8, 1),
                Step::Wait(3, 7, 9),
                Step::Exec(3, 300),
                Step::Gone(7),
            ],
            &mut out,
        );
        assert_eq!(jobs(&out), [200]);
        assert!(!g.is_blocked(2));
        run_script(&mut g, &[Step::CpuSignal(8, 1)], &mut out);
        assert_eq!(jobs(&out), [200, 300]);
        assert!(!g.any_gate());
        assert_eq!(g.deferred_ops, 0);
    }

    /// A Signal still held runs after the release (its job holds the fence): the Wait it meets
    /// keeps its order; a Wait above it cannot be met and does not block.
    #[test]
    fn a_held_signal_still_orders_a_wait_on_a_released_fence() {
        let (mut g, mut out) = (Gates::default(), Vec::new());
        run_script(
            &mut g,
            &[
                Step::Wait(1, 10, 1),
                Step::Signal(1, 7, 1, 100),
                Step::Wait(2, 7, 1),
                Step::Exec(2, 200),
                Step::Wait(3, 7, 2),
                Step::Exec(3, 300),
                Step::Gone(7),
            ],
            &mut out,
        );
        assert_eq!(
            jobs(&out),
            [300],
            "only the Wait above the held Signal opens"
        );
        assert!(g.is_blocked(2));
        run_script(&mut g, &[Step::CpuSignal(10, 1)], &mut out);
        assert_eq!(jobs(&out), [300, 100, 200]);
        assert!(!g.any_gate());
    }

    /// The model: every interleaving of queues and a CPU thread, checked for per-queue FIFO,
    /// that work after a Wait follows its Signal's job, and that nothing stays held.
    #[test]
    fn model_every_interleaving_keeps_the_order_and_finishes() {
        // Jobs are numbered queue * 100 + position, so their queue order is their number.
        let threads = vec![
            vec![
                Step::Exec(1, 100),
                Step::Wait(1, 9, 1),
                Step::Exec(1, 101),
                Step::Signal(1, 7, 1, 102),
            ],
            vec![
                Step::Wait(2, 7, 1),
                Step::Exec(2, 200),
                Step::Signal(2, 8, 1, 201),
            ],
            vec![Step::Wait(3, 8, 1), Step::Exec(3, 300)],
            vec![Step::CpuSignal(9, 1)],
        ];
        let all = interleavings(&threads);
        assert!(all.len() > 1000, "{} interleavings", all.len());
        for script in all {
            let (mut g, mut out) = (Gates::default(), Vec::new());
            run_script(&mut g, &script, &mut out);
            let order = jobs(&out);
            assert_eq!(order.len(), 6, "held back: {script:?} -> {order:?}");
            assert!(!g.any_gate(), "{script:?}");
            let at = |j: u32| order.iter().position(|&x| x == j).unwrap_or(usize::MAX);
            for (a, b) in [(100, 101), (101, 102), (200, 201)] {
                assert!(at(a) < at(b), "queue FIFO {script:?} -> {order:?}");
            }
            for (signal, after) in [(102, 200), (201, 300)] {
                assert!(at(signal) < at(after), "wait order {script:?} -> {order:?}");
            }
        }
    }

    /// The model with the app releasing the fence, at any point after its last call naming
    /// it: no interleaving needs the limit (`forced` stays 0, every gate opens by itself),
    /// and work after a Wait still follows its Signal.
    #[test]
    fn model_releasing_a_fence_never_recloses_a_gate() {
        let threads = vec![
            vec![Step::Wait(1, 11, 1), Step::Signal(1, 7, 1, 100)],
            vec![
                Step::Wait(2, 10, 1),
                Step::Wait(2, 7, 1),
                Step::Exec(2, 200),
            ],
            vec![Step::CpuSignal(10, 1)],
            vec![Step::CpuSignal(11, 1)],
            vec![Step::Gone(7)],
        ];
        let mut runs = 0;
        for script in interleavings(&threads) {
            let at = |want: fn(&Step) -> bool| script.iter().position(want).unwrap_or(usize::MAX);
            let gone = at(|s| matches!(s, Step::Gone(_)));
            if gone < at(|s| matches!(s, Step::Signal(..)))
                || gone < at(|s| matches!(s, Step::Wait(_, 7, _)))
            {
                continue; // the app still holds the fence for those calls
            }
            runs += 1;
            let (mut g, mut out) = (Gates::default(), Vec::new());
            run_script(&mut g, &script, &mut out);
            assert_eq!(jobs(&out), [100, 200], "{script:?}");
            assert!(!g.any_gate(), "{script:?}");
            assert_eq!(g.forced, 0, "{script:?}");
            assert_eq!(g.deferred_ops, 0, "{script:?}");
        }
        assert!(runs > 100, "{runs} interleavings");
    }

    /// The model of Present back-pressure: an app thread presents behind a gate only it will
    /// open. With gated presents uncounted, the worker's Present count never blocks it.
    #[test]
    fn model_present_room_is_never_blocked_by_gated_work() {
        let frames = 2usize;
        let (mut g, mut out) = (Gates::default(), Vec::new());
        assert_eq!(g.wait(1, 7, 1, 0, 0), WaitOutcome::Blocked);
        let mut queued_presents = 0usize;
        for i in 0..8u32 {
            // the room check the app's Present runs first, counting what reached the worker
            assert!(queued_presents < frames, "Present would block before {i}");
            g.op(1, i, None, true, 0);
            pump(&mut g, &mut out);
            queued_presents += out.len();
            out.clear();
        }
        // the app's next step is the signal: everything flows
        g.fence_reached(7, 1, 0);
        pump(&mut g, &mut out);
        assert_eq!(out.len(), 8);
    }

    #[test]
    fn multi_wait_all_and_any() {
        assert!(MultiWait::new(0, 0, false).is_none());
        assert!(MultiWait::new(2, 2, false).is_none());
        assert!(MultiWait::new(2, 1, true).is_none());
        let mut all = MultiWait::new(3, 1, false).expect("two to go");
        assert!(!all.one_reached());
        assert!(all.one_reached());
        assert!(!all.one_reached(), "fires once");
        let mut any = MultiWait::new(2, 0, true).expect("none reached");
        assert!(any.one_reached());
        assert!(!any.one_reached(), "fires once");
    }
}
