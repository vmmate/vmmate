//! The parallel replay pool (`VMMATE_D3D12_PARALLEL`, docs/designs/d3d12-parallel.md): a batch of
//! `n` jobs, some of which workers run while the submitting thread takes each job's result in
//! submission order.
//!
//! - Each job has one slot word: Pending, Claimed (a worker runs it), Direct (the submitter takes
//!   it itself, or it was never eligible), Done or Spoiled (the worker's result is ready, or the
//!   worker gave up on it). Workers claim the lowest pending job with a CAS; the submitter, when
//!   it reaches a job nobody claimed yet, claims it the same way and runs it itself, so it never
//!   waits for a job that has not started.
//! - The submitter's only wait is for a job a worker is running (bounded steps, counted).
//! - No lock is held while a job runs: the batch mutex only guards the condvars.
//! - [`Pool::run`] returns only after every worker has let go of the batch, so the job function
//!   may borrow from the submitter's stack.
//!
//! Generic over the per-worker state `W` (made on the worker's thread) and the job's result `R`,
//! so the ordering logic is host-tested (`pool_tests`).

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const PENDING: u8 = 0;
const CLAIMED: u8 = 1;
const DIRECT: u8 = 2;
const DONE: u8 = 3;
const SPOILED: u8 = 4;

/// One step of the submitter's wait for a running job.
const WAIT_STEP: Duration = Duration::from_millis(100);

/// What the submitter gets for job `i`, in submission order.
pub enum Taken<R> {
    /// Nobody ran it (not eligible, or no worker had started it): run it now, in order.
    Direct,
    /// A worker's result.
    Done(R),
    /// A worker gave up on it (or its job panicked, in test builds): run it now, in order.
    Spoiled,
}

/// What one [`Pool::run`] measured.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RunStats {
    /// Jobs whose result came from a worker.
    pub parallel: u32,
    /// Eligible jobs the submitter ran itself (no worker had started them).
    pub direct: u32,
    pub spoiled: u32,
    /// Jobs the submitter had to wait for, and the total time it waited.
    pub waits: u32,
    pub wait_ns: u64,
    /// Waits longer than one [`WAIT_STEP`].
    pub long_waits: u32,
}

/// The job function: runs job `i` on a worker's state; None gives the job up (Spoiled).
type JobFn<'a, W, R> = dyn Fn(&mut W, usize) -> Option<R> + Sync + 'a;

#[repr(align(128))]
struct Slot<R> {
    state: AtomicU8,
    out: UnsafeCell<Option<R>>,
}

struct Batch<W, R> {
    slots: Box<[Slot<R>]>,
    /// The next index a worker tries.
    next: AtomicUsize,
    /// The submitter's job function, lifetime erased: valid until [`Pool::run`] returns, which
    /// waits for `active` to reach 0 first.
    job: *const JobFn<'static, W, R>,
    /// Workers inside this batch.
    active: AtomicUsize,
    lock: Mutex<()>,
    /// A slot finished or a worker left.
    cv: Condvar,
}

// SAFETY: `out` of a slot is written only by the worker that won its CAS (PENDING -> CLAIMED)
// and read only by the submitter after an Acquire load saw DONE (the worker's Release store);
// `job` is a `Sync` function shared for calls only, valid while the batch is in use.
unsafe impl<W, R: Send> Sync for Batch<W, R> {}
// SAFETY: as above; the batch moves between threads inside an Arc.
unsafe impl<W, R: Send> Send for Batch<W, R> {}

impl<W, R> Batch<W, R> {
    fn finished(&self) {
        drop(self.lock.lock());
        self.cv.notify_all();
    }
}

struct State<W, R> {
    batch: Option<Arc<Batch<W, R>>>,
    /// Bumped per published batch (a worker joins each batch once).
    generation: u64,
    stop: bool,
}

struct Shared<W, R> {
    s: Mutex<State<W, R>>,
    work: Condvar,
}

/// A pool of worker threads (see the module docs).
pub struct Pool<W, R> {
    shared: Arc<Shared<W, R>>,
    workers: usize,
}

/// Starts a thread running the closure (`std::thread` in tests, a pinned Win32 thread in the
/// DLL); false when it could not.
pub type Spawn = fn(&str, Box<dyn FnOnce() + Send>) -> bool;

impl<W: 'static, R: Send + 'static> Pool<W, R> {
    /// Starts up to `workers` threads; each makes its state with `make` on its own thread (None:
    /// that worker ends). A pool whose threads could not start runs every job on the submitter.
    pub fn new(
        workers: usize,
        spawn: Spawn,
        make: Arc<dyn Fn() -> Option<W> + Send + Sync>,
    ) -> Pool<W, R> {
        let shared = Arc::new(Shared {
            s: Mutex::new(State {
                batch: None,
                generation: 0,
                stop: false,
            }),
            work: Condvar::new(),
        });
        let mut started = 0;
        for i in 0..workers {
            let (sh, mk) = (shared.clone(), make.clone());
            if spawn(
                &format!("vmmate-d3d12-replay{i}"),
                Box::new(move || worker(&sh, &*mk)),
            ) {
                started += 1;
            }
        }
        Pool {
            shared,
            workers: started,
        }
    }

    /// Worker threads started.
    pub fn workers(&self) -> usize {
        self.workers
    }

    /// Runs a batch of `n` jobs: workers run the eligible ones (`eligible(i)`) through `job`;
    /// `take(i, ..)` gets every job's outcome on this thread, in order 0..n.
    pub fn run(
        &self,
        n: usize,
        eligible: impl Fn(usize) -> bool,
        job: &JobFn<'_, W, R>,
        mut take: impl FnMut(usize, Taken<R>),
    ) -> RunStats {
        let mut st = RunStats::default();
        let slots: Box<[Slot<R>]> = (0..n)
            .map(|i| Slot {
                state: AtomicU8::new(if eligible(i) { PENDING } else { DIRECT }),
                out: UnsafeCell::new(None),
            })
            .collect();
        // SAFETY: only the lifetime is erased; `Leave` below keeps `job` alive until no worker
        // is inside the batch.
        let job: *const JobFn<'static, W, R> = unsafe { std::mem::transmute(job) };
        let batch = Arc::new(Batch {
            slots,
            next: AtomicUsize::new(0),
            job,
            active: AtomicUsize::new(0),
            lock: Mutex::new(()),
            cv: Condvar::new(),
        });
        let leave = Leave {
            shared: &self.shared,
            batch: &batch,
        };
        if self.workers > 0
            && batch
                .slots
                .iter()
                .any(|s| s.state.load(Ordering::Relaxed) == PENDING)
            && let Ok(mut s) = self.shared.s.lock()
        {
            s.batch = Some(batch.clone());
            s.generation = s.generation.wrapping_add(1);
            drop(s);
            self.shared.work.notify_all();
        }
        for (i, slot) in batch.slots.iter().enumerate() {
            let was = match slot.state.compare_exchange(
                PENDING,
                DIRECT,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    st.direct += 1;
                    take(i, Taken::Direct);
                    continue;
                }
                Err(was) => was,
            };
            if was == DIRECT {
                take(i, Taken::Direct);
                continue;
            }
            let state = wait_slot(&batch, slot, &mut st);
            if state == DONE {
                // SAFETY: DONE was stored (Release) after the worker wrote `out`; the worker no
                // longer touches this slot.
                match unsafe { (*slot.out.get()).take() } {
                    Some(r) => {
                        st.parallel += 1;
                        take(i, Taken::Done(r));
                    }
                    None => {
                        st.spoiled += 1;
                        take(i, Taken::Spoiled);
                    }
                }
            } else {
                st.spoiled += 1;
                take(i, Taken::Spoiled);
            }
        }
        drop(leave);
        st
    }
}

/// Waits until a claimed slot is DONE or SPOILED; returns which.
fn wait_slot<W, R>(batch: &Batch<W, R>, slot: &Slot<R>, st: &mut RunStats) -> u8 {
    let s = slot.state.load(Ordering::Acquire);
    if s == DONE || s == SPOILED {
        return s;
    }
    let t = std::time::Instant::now();
    let mut long = false;
    let mut g = batch.lock.lock().unwrap_or_else(|e| e.into_inner());
    let s = loop {
        let s = slot.state.load(Ordering::Acquire);
        if s == DONE || s == SPOILED {
            break s;
        }
        g = match batch.cv.wait_timeout(g, WAIT_STEP) {
            Ok((g, _)) => g,
            Err(e) => e.into_inner().0,
        };
        if !long && t.elapsed() >= Duration::from_secs(1) {
            long = true;
            eprintln!("vmmate-d3d: parallel replay: a list on a worker runs for more than 1 s");
        }
    };
    drop(g);
    st.waits += 1;
    st.wait_ns += t.elapsed().as_nanos() as u64;
    if long {
        st.long_waits += 1;
    }
    s
}

/// Unpublishes a batch and waits until no worker is inside it (also on unwind).
struct Leave<'a, W, R> {
    shared: &'a Shared<W, R>,
    batch: &'a Arc<Batch<W, R>>,
}

impl<W, R> Drop for Leave<'_, W, R> {
    fn drop(&mut self) {
        // no worker claims a new job of this batch from here on
        self.batch.next.store(usize::MAX / 2, Ordering::SeqCst);
        if let Ok(mut s) = self.shared.s.lock()
            && s.batch.as_ref().is_some_and(|b| Arc::ptr_eq(b, self.batch))
        {
            s.batch = None;
        }
        let mut g = self.batch.lock.lock().unwrap_or_else(|e| e.into_inner());
        while self.batch.active.load(Ordering::Acquire) != 0 {
            g = match self.batch.cv.wait_timeout(g, WAIT_STEP) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }
}

fn worker<W, R: Send>(shared: &Shared<W, R>, make: &(dyn Fn() -> Option<W> + Send + Sync)) {
    let Some(mut w) = make() else { return };
    let mut seen = 0u64;
    loop {
        let batch = {
            let Ok(mut s) = shared.s.lock() else { return };
            loop {
                if s.stop {
                    return;
                }
                if s.generation != seen
                    && let Some(b) = &s.batch
                {
                    seen = s.generation;
                    // joined under the pool lock: `Leave` unpublishes under it first, so it
                    // sees every worker that can still claim
                    b.active.fetch_add(1, Ordering::AcqRel);
                    break b.clone();
                }
                s = match shared.work.wait(s) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
        };
        run_batch(&batch, &mut w);
        batch.active.fetch_sub(1, Ordering::AcqRel);
        batch.finished();
    }
}

fn run_batch<W, R: Send>(batch: &Batch<W, R>, w: &mut W) {
    loop {
        let i = batch.next.fetch_add(1, Ordering::AcqRel);
        let Some(slot) = batch.slots.get(i) else {
            return;
        };
        if slot
            .state
            .compare_exchange(PENDING, CLAIMED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        // SAFETY: the submitter keeps `job` alive while this worker is counted in `active`.
        let job = unsafe { &*batch.job };
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(w, i)))
            .ok()
            .flatten();
        let state = if out.is_some() { DONE } else { SPOILED };
        // SAFETY: this worker won the slot's CAS; the submitter reads `out` only after the
        // Release store below.
        unsafe { *slot.out.get() = out };
        slot.state.store(state, Ordering::Release);
        batch.finished();
    }
}

impl<W, R> Drop for Pool<W, R> {
    fn drop(&mut self) {
        if let Ok(mut s) = self.shared.s.lock() {
            s.stop = true;
        }
        self.shared.work.notify_all();
    }
}

#[cfg(test)]
#[path = "pool_tests.rs"]
mod pool_tests;
