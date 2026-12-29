//! Encode-ahead (docs/designs/d3d12-mtl4.md §5.7, §13 H2, H3, M3, M9).
//!
//! Workers encode a closed native list into a job of their own (an MTL4 allocator, command
//! buffers, data pages) between its `ListClosed` and its `Execute12`; Execute12 adopts the
//! encoded jobs in submission order and commits them with the group. Workers are a cache: they
//! never store a producer word, count a loss or wait for a pipeline. Anything a worker refuses
//! (a fallback cause, a Pso12 not built yet, a suspending or resuming pass, a Metal refusal)
//! abandons the claim, and Execute12 encodes that list itself exactly as without workers, so
//! the verdicts and the committed work are the same with any worker count.
//!
//! - [`Claim12`]: one per ListClosed, its own 128-byte line; the state machine below. A later
//!   close of the list makes a new claim, so a claim is one generation.
//!
//! ```text
//! QUEUED --start--> ENCODING --finish(Some)--> ENCODED --take--> TAKEN
//!   |                  |  '--finish(None)--> DEAD
//!   | take (steal)     | cancel
//!   v                  v
//! TAKEN            CANCELLING --finish--> DEAD (the worker drops its result)
//! QUEUED, ENCODED --cancel--> DEAD (cancel hands an ENCODED result back)
//! ```
//!
//! - A worker reads the producer's arena only between `start` and `finish`, so an
//!   allocator's reset is acknowledged only once every cancelled claim of it is
//!   [`Claim12::settled`] (`Native12::poll`): the executor never blocks on a worker.
//! - [`Workers12`]: the threads (QoS user-initiated; count from the P-cores, see
//!   [`workers_from`]), a FIFO of tasks and one condvar each way. Dropping it stops and joins
//!   them, so no worker outlives the side that owns the arena's contract.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::{Arc, Condvar};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[cfg(loom)]
use loom::sync::Mutex;
#[cfg(loom)]
use loom::sync::atomic::{AtomicU32, Ordering};
#[cfg(not(loom))]
use std::sync::Mutex;
#[cfg(not(loom))]
use std::sync::atomic::{AtomicU32, Ordering};

use vmmate_gpucmd::cmd12::Limits;

use super::barrier::BarrierMode;
use super::enc::Backend12;
use super::host::{Encode12, EncodeOne, Gates, psos_ready, scan_causes};
use super::list::suspend::{self, Ends};
use super::list::{Hooks12, ListOut, RawRanges, Scan};
use super::reg::Reg12;

const QUEUED: u32 = 0;
const ENCODING: u32 = 1;
const ENCODED: u32 = 2;
const TAKEN: u32 = 3;
const DEAD: u32 = 4;
const CANCELLING: u32 = 5;

/// Lists shorter than this many records are encoded at Execute12 (the front's wake12 threshold:
/// a short list is cheaper to encode than to hand over).
pub(crate) const AHEAD_MIN: u32 = 64;

/// How long one Execute12 waits, in all, for lists workers are still encoding before it encodes
/// them itself (M3: bounded; such a claim is cancelled and the worker's job dropped).
pub(crate) const EXEC_WAIT: Duration = Duration::from_millis(4);

/// Encode-ahead outcomes per window: when more than a quarter of a window's were thrown away or
/// stolen, closes encode at Execute12 for the next [`PAUSE`] closes.
pub(crate) const WINDOW: u32 = 128;
pub(crate) const PAUSE: u32 = 1024;

/// Most workers, whatever the switch says.
const MAX_WORKERS: usize = 8;

/// One list close's claim (see the module docs).
#[repr(align(128))]
pub(crate) struct Claim12<T> {
    state: AtomicU32,
    out: Mutex<Option<T>>,
}

/// What Execute12 finds in a claim.
pub(crate) enum Take<T> {
    /// Encoded ahead: the result.
    Ready(T),
    /// Still queued: now the executor's (no worker will start it).
    Steal,
    /// A worker is encoding it.
    Busy,
    /// Taken before (`true`: an earlier Execute12 took it) or dead.
    Gone(bool),
}

impl<T> Default for Claim12<T> {
    fn default() -> Self {
        Claim12 {
            state: AtomicU32::new(QUEUED),
            out: Mutex::new(None),
        }
    }
}

impl<T> Claim12<T> {
    fn cas(&self, from: u32, to: u32) -> Result<u32, u32> {
        self.state
            .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
    }

    fn put(&self, v: Option<T>) {
        *self.out.lock().unwrap_or_else(|p| p.into_inner()) = v;
    }

    fn pull(&self) -> Option<T> {
        self.out.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// Worker: claims a queued list. False: taken or cancelled first (skip it).
    pub(crate) fn start(&self) -> bool {
        self.cas(QUEUED, ENCODING).is_ok()
    }

    /// Worker, after [`Claim12::start`]: the result (None: abandoned). Hands the result back
    /// when the claim was cancelled meanwhile (the worker then drops it).
    pub(crate) fn finish(&self, out: Option<T>) -> Option<T> {
        let to = if out.is_some() { ENCODED } else { DEAD };
        self.put(out);
        match self.cas(ENCODING, to) {
            Ok(_) if to == ENCODED => None,
            Ok(_) => self.pull(),
            Err(_) => {
                // CANCELLING: only cancel moves a started claim, and only there
                let back = self.pull();
                self.state.store(DEAD, Ordering::Release);
                back
            }
        }
    }

    /// Executor at Execute12.
    pub(crate) fn take(&self) -> Take<T> {
        loop {
            match self.state.load(Ordering::Acquire) {
                QUEUED => {
                    if self.cas(QUEUED, TAKEN).is_ok() {
                        return Take::Steal;
                    }
                }
                ENCODED => {
                    if self.cas(ENCODED, TAKEN).is_ok() {
                        return match self.pull() {
                            Some(v) => Take::Ready(v),
                            None => Take::Gone(false),
                        };
                    }
                }
                ENCODING => return Take::Busy,
                TAKEN => return Take::Gone(true),
                _ => return Take::Gone(false),
            }
        }
    }

    /// Executor: the close is gone (a later close, its allocator's reset, a steal past the
    /// wait). Returns an encoded result to drop, and whether a worker still reads the arena
    /// (the reset's ack waits for [`Claim12::settled`]).
    pub(crate) fn cancel(&self) -> (Option<T>, bool) {
        loop {
            match self.state.load(Ordering::Acquire) {
                QUEUED => {
                    if self.cas(QUEUED, DEAD).is_ok() {
                        return (None, false);
                    }
                }
                ENCODED => {
                    if self.cas(ENCODED, DEAD).is_ok() {
                        return (self.pull(), false);
                    }
                }
                ENCODING => {
                    if self.cas(ENCODING, CANCELLING).is_ok() {
                        return (None, true);
                    }
                }
                CANCELLING => return (None, true),
                _ => return (None, false),
            }
        }
    }

    /// Executor: drops an encoded result (ENCODED → DEAD; its job goes back to the pool). False:
    /// not encoded.
    pub(crate) fn evict(&self) -> bool {
        if self.cas(ENCODED, DEAD).is_err() {
            return false;
        }
        drop(self.pull());
        true
    }

    /// Executor: a worker is encoding the list now (ENCODING).
    pub(crate) fn busy(&self) -> bool {
        self.state.load(Ordering::Acquire) == ENCODING
    }

    /// Executor: a queued claim becomes the executor's (no worker will start it). False: not
    /// queued.
    pub(crate) fn steal(&self) -> bool {
        self.cas(QUEUED, TAKEN).is_ok()
    }

    /// The claim holds a worker or a worker's job (QUEUED, ENCODING, ENCODED or CANCELLING).
    pub(crate) fn live(&self) -> bool {
        !matches!(self.state.load(Ordering::Acquire), TAKEN | DEAD)
    }

    /// No worker reads the list's arena any more, nor will (any state but ENCODING and
    /// CANCELLING; a QUEUED claim is settled only once cancelled or taken, which callers do
    /// first).
    pub(crate) fn settled(&self) -> bool {
        !matches!(self.state.load(Ordering::Acquire), ENCODING | CANCELLING)
    }
}

/// The worker side of native lists (the executor's Metal 4 objects, or the tests' mock).
pub(crate) trait Ahead12: Send + Sync + 'static {
    type B: Backend12;
    type Job: Send + 'static;
    /// A worker's own state (its argument tables).
    type Local;
    fn local(&self) -> Result<Self::Local, String>;
    /// A job from the shared pool; with a counter heap when `stamps`.
    fn open_job(&self, stamps: bool) -> Result<Self::Job, String>;
    fn encode<F: Encode12<Self::B>>(
        &self,
        local: &mut Self::Local,
        job: &mut Self::Job,
        f: &mut F,
    ) -> F::Out;
    /// Metal refused something while the job encoded.
    fn job_failed(&self, job: &Self::Job) -> bool;
    /// A job never committed goes back to the pool.
    fn drop_job(&self, job: Self::Job);
}

type DropFn = Arc<dyn Fn(Box<dyn Any + Send>) + Send + Sync>;

/// A worker's job, handed back to the pool on drop unless Execute12 adopts it.
pub(crate) struct AheadJob {
    job: Option<Box<dyn Any + Send>>,
    drop: DropFn,
}

impl AheadJob {
    /// The job as the queue side's type (None, and the job dropped, on a type mismatch).
    pub(crate) fn into_job<J: 'static>(mut self) -> Option<J> {
        let j = self.job.take()?;
        match j.downcast::<J>() {
            Ok(j) => Some(*j),
            Err(j) => {
                (self.drop)(j);
                None
            }
        }
    }
}

impl Drop for AheadJob {
    fn drop(&mut self) {
        if let Some(j) = self.job.take() {
            (self.drop)(j);
        }
    }
}

/// A list a worker encoded.
pub(crate) struct Done12<B: Backend12> {
    pub(crate) job: AheadJob,
    pub(crate) out: ListOut<B>,
    pub(crate) scan: Scan,
    pub(crate) ends: Ends,
    /// The work its hooks noted (booked on the group at adoption).
    pub(crate) work: u64,
    /// [`Reg12::version`] before the scan.
    pub(crate) version: u64,
    /// The counter heap entries jobs had (`Native12::stamps`).
    pub(crate) stamps: u32,
    /// The command-buffer budget it split by (0: none).
    pub(crate) budget: u64,
}

pub(crate) type AheadClaim<B> = Claim12<Done12<B>>;

/// What every worker encodes with (fixed per device).
#[derive(Clone)]
pub(crate) struct Cfg12 {
    pub(crate) gates: Gates,
    pub(crate) mode: BarrierMode,
    /// The command-buffer budget (`cbbudget`, learned after an overrun or a kill; 0: none),
    /// applied per list from zero and compared at Execute12.
    pub(crate) budget: Arc<std::sync::atomic::AtomicU64>,
}

struct Task<B: Backend12> {
    claim: Arc<AheadClaim<B>>,
    ranges: Vec<(u64, u32)>,
    lim: Limits,
    stamps: u32,
}

struct Queue<B: Backend12> {
    tasks: VecDeque<Task<B>>,
    stop: bool,
}

#[repr(align(128))]
struct Shared<B: Backend12> {
    q: std::sync::Mutex<Queue<B>>,
    work: Condvar,
    done: Condvar,
}

/// The worker pool (see the module docs).
pub(crate) struct Workers12<B: Backend12> {
    shared: Arc<Shared<B>>,
    threads: Vec<JoinHandle<()>>,
}

/// `VMMATE_D3D12_MTL4_WORKERS`: unset, `0` or not a number = none (every list encodes at
/// Execute12; default since S6b: with workers DGS PredicationQueries draws only its clear although
/// none of its lists is encoded ahead); `auto` (any case) = 1 on 5 P-cores or fewer (M1-M5
/// base: the executor and the app's render and worker threads need the others), 2 on 6-8, else
/// P-cores - 4 (at most 4); `n` = n (at most 8).
pub(crate) fn workers_from(v: Option<&str>, p_cores: u32) -> usize {
    match v.map(str::trim) {
        Some(a) if a.eq_ignore_ascii_case("auto") => match p_cores {
            ..=5 => 1,
            6..=8 => 2,
            p => (p.saturating_sub(4) as usize).min(4),
        },
        Some(v) => v.parse::<usize>().map_or(0, |n| n.min(MAX_WORKERS)),
        None => 0,
    }
}

/// The work a worker's list notes, split per list at the budget.
struct Work {
    limit: Option<u64>,
    open: u64,
    total: u64,
}

impl Hooks12 for Work {
    fn note_work(&mut self, cost: u64) {
        self.open = self.open.saturating_add(cost);
        self.total = self.total.saturating_add(cost);
    }

    fn work(&self) -> u64 {
        self.total
    }

    fn split_due(&mut self) -> bool {
        if self.limit.is_some_and(|l| self.open >= l) {
            self.open = 0;
            return true;
        }
        false
    }
}

/// One task on a worker: the encoded list, or None (abandoned; Execute12 does it).
fn encode_task<A: Ahead12>(
    a: &A,
    local: &mut A::Local,
    reg: &Reg12<A::B>,
    cfg: &Cfg12,
    t: &Task<A::B>,
    drop: &DropFn,
) -> Option<Done12<A::B>> {
    let version = reg.version();
    let budget = cfg.budget.load(std::sync::atomic::Ordering::Acquire);
    // SAFETY: the claim is ENCODING until `finish`, which follows this function: the list's
    // allocator reset is not acknowledged before that (`Native12::poll`), so the producer keeps
    // the ranges mapped (the ListClosed contract).
    let mut cmds = unsafe { RawRanges::new(t.ranges.clone(), t.lim) };
    let scan = scan_causes(&mut cmds).ok()?;
    if scan.stamps > t.stamps {
        return None;
    }
    let mut held = Vec::new();
    let ends = suspend::ends_held(reg, &mut cmds, &mut held);
    let link = ends.own_link().ok()?;
    if link.resumes || link.suspends {
        return None;
    }
    psos_ready(reg, cfg.gates, &mut cmds, Instant::now())
        .0
        .ok()?;
    // held as an AheadJob from here: dropped (a refusal, an unwind) it goes back to the pool
    let mut held_job = AheadJob {
        job: Some(Box::new(a.open_job(t.stamps > 0 && scan.stamps > 0).ok()?)),
        drop: drop.clone(),
    };
    let job = held_job.job.as_mut()?.downcast_mut::<A::Job>()?;
    let mut hooks = Work {
        limit: (budget != 0).then_some(budget),
        open: 0,
        total: 0,
    };
    let mut shape = None;
    let mut one = EncodeOne {
        reg,
        cmds: &mut cmds,
        scan,
        hooks: &mut hooks,
        mode: cfg.mode,
        link,
        shape: &mut shape,
    };
    let mut out = a.encode(local, job, &mut one);
    if let Ok(o) = &mut out {
        // what the ends walk read is checked at Execute12 like what the encode read
        for h in held {
            if !o.keep.iter().any(|k| Arc::ptr_eq(k, &h)) {
                o.keep.push(h);
            }
        }
    }
    match out {
        Ok(out) if !a.job_failed(job) => Some(Done12 {
            job: held_job,
            out,
            scan,
            ends,
            work: hooks.total,
            version,
            stamps: t.stamps,
            budget,
        }),
        _ => None,
    }
}

/// User-initiated: P-cores while they are free, below the executor's and the app's
/// user-interactive threads when they are not.
#[cfg(target_os = "macos")]
fn qos() {
    // SAFETY: sets the calling thread's own QoS class; no pointers.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0);
    }
}

#[cfg(not(target_os = "macos"))]
fn qos() {}

impl<B: Backend12> Workers12<B> {
    /// `n` workers (at least one) encoding with `a` against `reg`. Err: no thread could be made.
    pub(crate) fn start<A: Ahead12<B = B>>(
        a: Arc<A>,
        n: usize,
        reg: Arc<Reg12<B>>,
        cfg: Cfg12,
    ) -> Result<Workers12<B>, String> {
        let shared = Arc::new(Shared {
            q: std::sync::Mutex::new(Queue {
                tasks: VecDeque::new(),
                stop: false,
            }),
            work: Condvar::new(),
            done: Condvar::new(),
        });
        let a2 = a.clone();
        let dropf: DropFn = Arc::new(move |j: Box<dyn Any + Send>| {
            if let Ok(j) = j.downcast::<A::Job>() {
                a2.drop_job(*j);
            }
        });
        let mut threads = Vec::new();
        for i in 0..n.clamp(1, MAX_WORKERS) {
            let (a, reg, sh, dropf) = (a.clone(), reg.clone(), shared.clone(), dropf.clone());
            let cfg = cfg.clone();
            let t = std::thread::Builder::new()
                .name(format!("vmmate-d12enc{i}"))
                .spawn(move || {
                    qos();
                    let mut local = a.local();
                    while let Some(t) = next(&sh) {
                        if !t.claim.start() {
                            continue;
                        }
                        // an unwinding encode still finishes the claim (the ack waits for it)
                        let guard = Unwind(&t.claim);
                        let out = match &mut local {
                            Ok(l) => encode_task(&*a, l, &reg, &cfg, &t, &dropf),
                            Err(_) => None,
                        };
                        std::mem::forget(guard);
                        // a cancelled claim's result goes back to the pool here
                        drop(t.claim.finish(out));
                        let _q = sh.q.lock().unwrap_or_else(|p| p.into_inner());
                        sh.done.notify_all();
                    }
                });
            match t {
                Ok(t) => threads.push(t),
                Err(e) if threads.is_empty() => return Err(format!("encode worker: {e}")),
                Err(_) => break,
            }
        }
        Ok(Workers12 { shared, threads })
    }

    pub(crate) fn len(&self) -> usize {
        self.threads.len()
    }

    /// Queues one list close.
    pub(crate) fn push(
        &self,
        claim: Arc<AheadClaim<B>>,
        ranges: Vec<(u64, u32)>,
        lim: Limits,
        stamps: u32,
    ) {
        let mut q = self.shared.q.lock().unwrap_or_else(|p| p.into_inner());
        q.tasks.push_back(Task {
            claim,
            ranges,
            lim,
            stamps,
        });
        drop(q);
        self.shared.work.notify_one();
    }

    /// Executor: [`Claim12::take`], waiting until `end` while a worker encodes it.
    pub(crate) fn take(&self, claim: &AheadClaim<B>, end: Instant) -> Take<Done12<B>> {
        let t = claim.take();
        if !matches!(t, Take::Busy) {
            return t;
        }
        let mut q = self.shared.q.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            let t = claim.take();
            let left = end.saturating_duration_since(Instant::now());
            if !matches!(t, Take::Busy) || left.is_zero() {
                return t;
            }
            q = match self.shared.done.wait_timeout(q, left) {
                Ok((q, _)) => q,
                Err(p) => p.into_inner().0,
            };
        }
    }

    /// Tests: waits (at most `budget`) until no task is queued and `claims` are settled.
    #[cfg(any(test, fuzzing))]
    pub(crate) fn settle(&self, claims: &[Arc<AheadClaim<B>>], budget: Duration) -> bool {
        let end = Instant::now() + budget;
        let mut q = self.shared.q.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            let idle = q.tasks.is_empty()
                && claims.iter().all(|c| {
                    !matches!(
                        c.state.load(Ordering::Acquire),
                        QUEUED | ENCODING | CANCELLING
                    )
                });
            let left = end.saturating_duration_since(Instant::now());
            if idle || left.is_zero() {
                return idle;
            }
            q = match self
                .shared
                .done
                .wait_timeout(q, left.min(Duration::from_millis(5)))
            {
                Ok((q, _)) => q,
                Err(p) => p.into_inner().0,
            };
        }
    }
}

/// Finishes a started claim as abandoned if the encode unwinds (a panic in a worker); the
/// encode's job goes back to the pool as its [`AheadJob`] drops. Only the test harness unwinds:
/// the workspace's dev and release profiles are `panic = "abort"`.
struct Unwind<'a, B: Backend12>(&'a AheadClaim<B>);

impl<B: Backend12> Drop for Unwind<'_, B> {
    fn drop(&mut self) {
        drop(self.0.finish(None));
    }
}

/// A worker's next task; None once the pool stops.
fn next<B: Backend12>(sh: &Shared<B>) -> Option<Task<B>> {
    let mut q = sh.q.lock().unwrap_or_else(|p| p.into_inner());
    loop {
        if q.stop {
            return None;
        }
        if let Some(t) = q.tasks.pop_front() {
            return Some(t);
        }
        q = sh.work.wait(q).unwrap_or_else(|p| p.into_inner());
    }
}

impl<B: Backend12> Drop for Workers12<B> {
    /// Stops the workers and joins them: each finishes the list it encodes (bounded by the
    /// list), the queued tasks are dropped with their claims still QUEUED.
    fn drop(&mut self) {
        {
            let mut q = self.shared.q.lock().unwrap_or_else(|p| p.into_inner());
            q.stop = true;
            q.tasks.clear();
        }
        self.shared.work.notify_all();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

#[cfg(all(test, loom))]
mod loom_tests;
