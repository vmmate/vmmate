//! Pipeline-manifest recording and prewarm (format and trust model in
//! `vmmate_gpucmd::manifest`).
//!
//! - **Record:** every render pipeline the executor builds and every compute shader it
//!   makes a pipeline for goes into a per-process manifest (identifiers and bound-state
//!   keys only), written to `<VMMATE_PIPELINES>/<pid>-<n>.vpm` at most every
//!   [`FLUSH_EVERY`] and when the executor goes. The controller merges these into the
//!   app's manifest outside the environment (`vmmate::shadercache`).
//! - **Prewarm:** at start the executor reads `<VMMATE_PIPELINES>/seed.vpm` (the merged
//!   manifest the controller put there). Nothing is compiled from the manifest alone: an
//!   entry becomes a background job only once the app has created every shader it names
//!   (by bytecode hash and length) and an input layout with exactly its elements. The job
//!   builds the pipeline from the app's own shaders on a utility-QoS worker thread, so the
//!   Metal compiles happen between the app's CreateShader and its first draw instead of
//!   inside that draw. A draw that needs a pipeline still being built waits for that one
//!   build (never builds it twice); one whose job has not started builds it itself.
//! - **Create-time compiles (`VMMATE_PREWARM_CREATE=1`, zero-stutter.md block 3):** with no
//!   manifest either, a created compute shader builds its pipeline (its key has no state, so
//!   this is the exact pipeline) and a created vertex or pixel shader compiles its base
//!   function, in a queue lane below everything else, so the first draw only pays the link.
//!
//! Every manifest field is validated twice: by the parser (ranges) and here (a pixel
//! format the executor can produce, a blend factor Metal has, a sample count the device
//! supports); an entry that fails is dropped. A prewarmed pipeline is built from exactly
//! the key the live draw computes, so it is the pipeline that draw would have built.
//! `VMMATE_PIPELINE_PREWARM=0` keeps recording but turns prewarm off (A/B runs).

use crate::pipeline::{BlendState, COLOR_SLOTS, InputLayout, Key, Pipeline, VERTEX_SLOTS};
use crate::shader::{Created, Shader};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use vmmate_gpucmd::cmd::ShaderStage;
use vmmate_gpucmd::coldcompile;
use vmmate_gpucmd::manifest::{self, Element, Manifest, ShaderRef};
use vmmate_metal::{AttachmentBlend, Blend, BlendFactor, BlendOp, Device, PixelFormat};

/// Shortest time between two writes of the process's manifest.
pub const FLUSH_EVERY: Duration = Duration::from_secs(5);
/// Background build threads (Metal compiles in MTLCompilerService; these mostly wait).
const WORKERS: usize = 2;
/// More workers start while the queue is deeper than this per worker (the app creates
/// shaders faster than the workers build them: a cold run had 2 workers
/// fall ~3 s behind), up to [`max_workers`].
const QUEUE_PER_WORKER: usize = 2;

/// Most build threads: `VMMATE_PREWARM_WORKERS` (2..=8, a measurement knob), else the P-core
/// count (`hw.perflevel0.logicalcpu`, vmmate-hostcaps), 2..=6: 4 on an M1/M2/M3/M4 base chip,
/// as half the CPUs gave on the 8-CPU M2 this was tuned on, but not 5 E-core-heavy threads on a
/// 4P+6E M4 or only 4 on a 12P M4 Max. Cap 6 built more pipelines ahead in the
/// synthetic A/B, but on Heaven (load-gated, interleaved) it was not better and possibly slower
/// than 4, so the conservative cap stays. The pool only grows while the
/// queue is deep, so the extra threads exist only during shader bursts.
fn max_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        vmmate_brand::var("VMMATE_PREWARM_WORKERS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| (WORKERS..=8).contains(n))
            .unwrap_or_else(|| {
                (vmmate_hostcaps::host().performance_cores() as usize).clamp(WORKERS, 6)
            })
    })
}
/// Most build threads while lookahead jobs are queued or building with `VMMATE_CREATE_AHEAD=1`:
/// every CPU of the chip but one, at most 7 (compile-lookahead.md "PLA2 plan", item 2), never
/// fewer than [`max_workers`]. Metal ran 8 pipeline compiles at once on the M2 (4.76x one thread's
/// rate, probe a9e552e5), so 7 workers and the executor's own build fill it and a draw the
/// lookahead did not predict is not the ninth request. The threads past [`max_workers`] take
/// only urgent and lookahead jobs ([`JobQueue::pop`]).
fn wide_workers() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        let h = vmmate_hostcaps::host();
        wide_of(h.performance_cores(), h.efficiency_cores(), max_workers())
    })
}

/// [`wide_workers`] of a chip with `p` performance and `e` efficiency CPUs and a `base` cap.
fn wide_of(p: u32, e: u32, base: usize) -> usize {
    ((p + e) as usize)
        .min(METAL_TASKS)
        .saturating_sub(1)
        .max(base)
}

/// Pipeline compiles Metal runs at once (`max_tasks`, probe a9e552e5).
const METAL_TASKS: usize = 8;

/// Workers that may take create-time compiles (the pool grows to this + 1 for them, unless
/// [`max_workers`] is lower): enough to get through a game's load, few enough to leave cores.
const IDLE_WORKERS: usize = 2;
/// Most create-time compiles per executor; shaders past it compile at first use as before.
const MAX_CREATE_JOBS: usize = 16384;
/// The seed file the controller writes.
pub const SEED: &str = "seed.vpm";

/// A built pipeline or why it failed.
pub(crate) type Built = Result<Arc<Pipeline>, Arc<str>>;

/// A pipeline build shared by its background job and the draw that needs it.
pub(crate) type Slot = BuildSlot<Built>;

/// One build shared by the threads that need its result (zero-stutter.md, eng review 2 and
/// block 3): built once, by whichever thread claims it first; everyone else waits on a condvar,
/// with a time budget if it may give up. A draw-side thread that has to wait raises the workers'
/// QoS for the wait (`pthread_override_qos_class_start_np`). Pipeline jobs use it, and so do a
/// shader's own compiles (`Shader`), since a blocking `OnceLock` or a compile under a `Mutex`
/// would leave the executor waiting on a utility-class thread with no override at all.
pub(crate) struct BuildSlot<T> {
    cell: OnceLock<T>,
    /// A thread is building it, or has built it.
    claimed: std::sync::atomic::AtomicBool,
    /// The claim is a prewarm job's, not a draw's, and a job has counted a draw's take-over
    /// (both written and read under `done`, by jobs only).
    by_job: std::sync::atomic::AtomicBool,
    told: std::sync::atomic::AtomicBool,
    done: Mutex<()>,
    cv: std::sync::Condvar,
    /// FC1 (`vmmate_metal::timing` on): when the slot was made (its build asked for) and when its
    /// value was set.
    asked: Option<Instant>,
    ready: OnceLock<Instant>,
}

// The QoS override calls (<pthread/qos.h>, macOS 10.10+; not in the libc crate).
unsafe extern "C" {
    fn pthread_override_qos_class_start_np(
        thread: libc::pthread_t,
        class: libc::qos_class_t,
        relpri: libc::c_int,
    ) -> *mut libc::c_void;
    fn pthread_override_qos_class_end_np(o: *mut libc::c_void) -> libc::c_int;
}

/// Counters of draw-side waits (cumulative, all slots).
pub(crate) static BOOSTS: AtomicU64 = AtomicU64::new(0);

impl<T> Default for BuildSlot<T> {
    fn default() -> Self {
        BuildSlot {
            cell: OnceLock::new(),
            claimed: std::sync::atomic::AtomicBool::new(false),
            by_job: std::sync::atomic::AtomicBool::new(false),
            told: std::sync::atomic::AtomicBool::new(false),
            done: Mutex::new(()),
            cv: std::sync::Condvar::new(),
            asked: vmmate_metal::timing::start(),
            ready: OnceLock::new(),
        }
    }
}

/// Gives a claim back if the build unwinds, so waiters do not sleep forever (test builds
/// unwind; release builds abort).
struct Claim<'a, T> {
    slot: &'a BuildSlot<T>,
}

impl<T> Drop for Claim<'_, T> {
    fn drop(&mut self) {
        if self.slot.cell.get().is_none() {
            self.slot.by_job.store(false, Ordering::Release);
            self.slot.claimed.store(false, Ordering::Release);
        }
        let _g = self.slot.done.lock();
        self.slot.cv.notify_all();
    }
}

impl<T> BuildSlot<T> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get(&self) -> Option<&T> {
        self.cell.get()
    }

    /// A thread is building it or has built it (a job that has not started has not).
    pub(crate) fn claimed(&self) -> bool {
        self.claimed.load(Ordering::Acquire)
    }

    fn try_claim(&self) -> bool {
        self.claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Runs the build under a claim this thread holds.
    fn build_claimed(&self, f: impl FnOnce() -> T) -> &T {
        let _claim = Claim { slot: self };
        self.cell.get_or_init(|| {
            let v = f();
            if vmmate_metal::timing::on() {
                let _ = self.ready.set(Instant::now());
            }
            v
        })
    }

    /// When the slot was made (FC1; None while `vmmate_metal::timing` was off).
    pub(crate) fn asked(&self) -> Option<Instant> {
        self.asked
    }

    /// When its build finished (FC1; None before, or while `vmmate_metal::timing` was off).
    pub(crate) fn ready_at(&self) -> Option<Instant> {
        self.ready.get().copied()
    }

    /// Builds it unless another thread has claimed it (None: a job then has nothing to do;
    /// it never waits for a build it does not need the result of).
    pub(crate) fn build_on_worker(&self, f: impl FnOnce() -> T) -> Option<&T> {
        // claimed under the lock, so a job that loses the claim reads whose it is
        // (`taken_over_by_draw`)
        self.claim_on_worker().then(|| self.build_claimed(f))
    }

    /// Claims it for a build this worker runs later ([`fill_claimed`](Self::fill_claimed) or
    /// [`release_claim`](Self::release_claim)); false when another thread has claimed it. A
    /// library batch claims all its members before its one compile (`shader::BatchMember`).
    pub(crate) fn claim_on_worker(&self) -> bool {
        let _g = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if !self.try_claim() {
            return false;
        }
        self.by_job.store(true, Ordering::Release);
        true
    }

    /// Sets the value under a claim [`claim_on_worker`](Self::claim_on_worker) took.
    pub(crate) fn fill_claimed(&self, f: impl FnOnce() -> T) -> &T {
        self.build_claimed(f)
    }

    /// Gives a [`claim_on_worker`](Self::claim_on_worker) claim back unfilled: a waiting draw
    /// then builds it itself.
    pub(crate) fn release_claim(&self) {
        drop(Claim { slot: self });
    }

    /// Whether a draw took the build over, told once per slot: what a job asks once
    /// [`build_on_worker`](Self::build_on_worker) gave it nothing. Two jobs share a slot the
    /// compile lookahead raised (`Executor::queue_pipeline_build`): a claim that is the other
    /// job's is no take-over, and a draw's is one take-over, not one per job.
    pub(crate) fn taken_over_by_draw(&self) -> bool {
        let _g = self.done.lock().unwrap_or_else(|e| e.into_inner());
        !self.by_job.load(Ordering::Acquire) && !self.told.swap(true, Ordering::AcqRel)
    }

    /// The value if it is ready within `budget` (the workers' QoS raised for the wait), else
    /// None. Never builds.
    pub(crate) fn wait_for(&self, budget: Duration) -> Option<&T> {
        if let Some(v) = self.cell.get() {
            return Some(v);
        }
        if budget.is_zero() {
            return None;
        }
        let _boost = Boost::workers();
        let end = Instant::now() + budget;
        let mut g = self.done.lock().ok()?;
        loop {
            if let Some(v) = self.cell.get() {
                return Some(v);
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            g = self.cv.wait_timeout(g, left).ok()?.0;
        }
    }

    /// The value: ready, waited for (the workers' QoS raised for the wait when a draw-side
    /// thread waits) or built here when nobody has claimed it.
    pub(crate) fn get_or_build(&self, f: impl FnOnce() -> T) -> &T {
        if let Some(v) = self.cell.get() {
            return v;
        }
        if self.try_claim() {
            return self.build_claimed(f);
        }
        let _boost = Boost::workers();
        let mut f = Some(f);
        loop {
            {
                let mut tw = None;
                // A poisoned lock guards no data: the wait still means the same.
                let mut g = self.done.lock().unwrap_or_else(|e| e.into_inner());
                while self.cell.get().is_none() && self.claimed.load(Ordering::Acquire) {
                    if tw.is_none() {
                        tw = vmmate_metal::timing::start();
                    }
                    g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                vmmate_metal::timing::build_waited(tw);
            }
            if let Some(v) = self.cell.get() {
                return v;
            }
            // the builder unwound and gave its claim back
            if self.try_claim()
                && let Some(f) = f.take()
            {
                return self.build_claimed(f);
            }
        }
    }
}

/// The prewarm workers alive in this process, across all its executors.
///
/// A draw-side wait boosts all of them, not just the one it waits for: the worker holding a
/// pipeline slot is often blocked on a shader another worker is compiling (a vertex shader
/// shared by many pipelines), so a precise override would miss the thread doing the work. Each
/// executor has at most P-core-count workers (`max_workers`); a slot does not know its executor,
/// so with several executors a wait also raises the other executors' workers. Its own executor
/// is stalled meanwhile, and the raise lasts only as long as the wait.
///
/// One override per worker, shared by the waits in progress: the first wait starts them, a
/// worker that registers during a wait starts its own, the last wait ends them. Overrides only
/// start and end under the lock, and a worker removes its entry before its thread ends, so an
/// entry's thread is alive for every call on it and a leaving worker never waits for a wait.
struct WorkerSet {
    state: Mutex<WorkerState>,
}

struct WorkerState {
    /// Draw-side waits in progress: while nonzero every worker holds an override.
    waits: u32,
    workers: Vec<WorkerEntry>,
}

struct WorkerEntry {
    thread: usize,
    /// Its override (`pthread_override_t`), 0 for none. A start that failed is 0 too, and the
    /// next wait tries again.
    over: usize,
}

static WORKER_SET: WorkerSet = WorkerSet::new();

std::thread_local! {
    /// This thread is a prewarm worker: its waits raise nobody.
    static IS_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether this thread is a prewarm worker (shader.rs splits library compile time by it).
pub(crate) fn on_worker() -> bool {
    IS_WORKER.with(std::cell::Cell::get)
}

/// Starts an override on `thread` (0: it failed).
///
/// `thread` must be alive: a registered worker, under the [`WorkerSet`] lock.
fn start_override(thread: usize) -> usize {
    // SAFETY: the caller's contract above; the class and relative priority are valid.
    (unsafe {
        pthread_override_qos_class_start_np(
            thread as libc::pthread_t,
            libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
            0,
        )
    }) as usize
}

/// Ends an override [`start_override`] returned, once (any thread may end one: <pthread/qos.h>).
fn end_override(over: usize) {
    if over != 0 {
        // SAFETY: a live override object from `start_override`; the entry holding it was
        // cleared or removed, so it is not ended twice.
        unsafe { pthread_override_qos_class_end_np(over as *mut libc::c_void) };
    }
}

#[cfg(test)]
/// Threads that took an armed boost: tests tell their own wait from a parallel test's.
static BOOSTED: Mutex<Vec<std::thread::ThreadId>> = Mutex::new(Vec::new());

impl WorkerSet {
    const fn new() -> WorkerSet {
        WorkerSet {
            state: Mutex::new(WorkerState {
                waits: 0,
                workers: Vec::new(),
            }),
        }
    }

    /// (Nothing under this lock panics short of an allocation abort; a poisoned state is intact.)
    fn lock(&self) -> std::sync::MutexGuard<'_, WorkerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Registers this thread as a worker until the guard drops.
    fn enter(&'static self) -> WorkerGuard {
        IS_WORKER.with(|w| w.set(true));
        // SAFETY: pthread_self has no preconditions.
        let thread = unsafe { libc::pthread_self() } as usize;
        let mut s = self.lock();
        // a wait in progress may need this worker's next job
        let over = if s.waits > 0 {
            start_override(thread)
        } else {
            0
        };
        s.workers.push(WorkerEntry { thread, over });
        WorkerGuard { set: self, thread }
    }

    /// Raises the workers until the returned value drops (a worker's own wait raises nobody).
    fn boost(&'static self) -> Boost {
        if IS_WORKER.with(std::cell::Cell::get) {
            return Boost(None);
        }
        let mut s = self.lock();
        s.waits += 1;
        for e in s.workers.iter_mut().filter(|e| e.over == 0) {
            e.over = start_override(e.thread);
        }
        if !s.workers.is_empty() {
            BOOSTS.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(test)]
        BOOSTED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(std::thread::current().id());
        Boost(Some(self))
    }
}

/// A worker's membership in a [`WorkerSet`]; dropped as the thread ends.
struct WorkerGuard {
    set: &'static WorkerSet,
    thread: usize,
}

impl WorkerGuard {
    fn enter() -> WorkerGuard {
        WORKER_SET.enter()
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        IS_WORKER.with(|w| w.set(false));
        let entry = {
            let mut s = self.set.lock();
            let at = s.workers.iter().position(|e| e.thread == self.thread);
            at.map(|i| s.workers.swap_remove(i))
        };
        // On this thread, which builds nothing more and is about to end.
        if let Some(e) = entry {
            end_override(e.over);
        }
    }
}

/// One draw-side wait's hold on the workers' overrides, ended on drop.
struct Boost(Option<&'static WorkerSet>);

impl Boost {
    fn workers() -> Boost {
        WORKER_SET.boost()
    }
}

impl Drop for Boost {
    fn drop(&mut self) {
        let Some(set) = self.0 else {
            return;
        };
        let mut s = set.lock();
        s.waits -= 1;
        if s.waits == 0 {
            for e in &mut s.workers {
                end_override(std::mem::take(&mut e.over));
            }
        }
    }
}

/// `VMMATE_PREWARM_QOS`: unset or "1" utility, "0" the old default class; anything else the
/// old default class with a warning (fails safe to what was measured before).
fn qos_utility(v: Option<&str>) -> bool {
    match v.map(str::trim) {
        None | Some("1") => true,
        Some("0") => false,
        Some(o) => {
            eprintln!("vmmate-gpu: VMMATE_PREWARM_QOS={o:?} is not 0 or 1: default QoS class");
            false
        }
    }
}

/// The prewarm workers' QoS class: UTILITY (E-cores first; a draw that waits boosts the
/// workers, `WorkerSet`), `VMMATE_PREWARM_QOS=0` the default class as before (A/B).
fn worker_qos() -> libc::qos_class_t {
    static UTILITY: OnceLock<bool> = OnceLock::new();
    if *UTILITY.get_or_init(|| qos_utility(vmmate_brand::var("VMMATE_PREWARM_QOS").ok().as_deref()))
    {
        libc::qos_class_t::QOS_CLASS_UTILITY
    } else {
        libc::qos_class_t::QOS_CLASS_DEFAULT
    }
}

/// `VMMATE_PIPELINES`: the manifest directory (None: no recording, no prewarm).
fn dir_from_env() -> Option<PathBuf> {
    let d = vmmate_brand::var_os("VMMATE_PIPELINES")?;
    let d = PathBuf::from(d);
    d.is_absolute().then_some(d)
}

fn prewarm_on() -> bool {
    vmmate_brand::var("VMMATE_PIPELINE_PREWARM").map_or(true, |v| v != "0")
}

/// Whether the app's hints (protocol 1.10: D3D12 pipeline state objects) are taken:
/// `VMMATE_PIPELINE_PREWARM=0` turns them off with the manifest's prewarm,
/// `VMMATE_PIPELINE_HINTS=0` alone (A/B: pipelines built at the first draw again).
pub(crate) fn hints_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        prewarm_on() && vmmate_brand::var("VMMATE_PIPELINE_HINTS").map_or(true, |v| v != "0")
    })
}

/// Whether created shaders start compiling at once (`VMMATE_PREWARM_CREATE=1`; off by default
/// until the cold A/B: it spends compile time on shaders an app may never draw with).
pub(crate) fn create_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_PREWARM_CREATE").ok();
        prewarm_on() && (parse_create(v.as_deref()) || startup_enabled() || cold_enabled())
    })
}

/// `VMMATE_COLD_QUIET_MS` (measurement knob, default `coldcompile::QUIET_MS`): how long no shader
/// may be created before a present ends the cold phase.
pub(crate) fn cold_quiet_ms() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_COLD_QUIET_MS").ok();
        coldcompile::parse_quiet_ms(v.as_deref()).unwrap_or_else(|| {
            eprintln!(
                "vmmate-gpu: VMMATE_COLD_QUIET_MS={v:?} is not a number of milliseconds in {:?}: {}",
                coldcompile::QUIET_MS_RANGE,
                coldcompile::QUIET_MS
            );
            coldcompile::QUIET_MS
        })
    })
}

/// `VMMATE_COLD_COMPILE` (on by default, `0` off; docs/designs/cold-compile.md):
/// every created vertex, pixel and compute shader's library is queued at its create (in order or
/// run ahead) on the library lane. In the executor's cold phase every worker but the first takes
/// it, wide ones included, at the default class while one is outstanding; after the phase only
/// the idle lane's threads do, at the workers' own class. The job never waits for a library
/// another thread compiles, and a shader the app destroyed is dropped. Needs prewarm on.
pub(crate) fn cold_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_COLD_COMPILE").ok();
        prewarm_on() && parse_cold(v.as_deref())
    })
}

/// `VMMATE_COLD_COMPILE`: as [`parse_default_on`].
fn parse_cold(v: Option<&str>) -> bool {
    parse_default_on("VMMATE_COLD_COMPILE", v)
}

/// `VMMATE_PREWARM_CREATE`: as [`parse_default_on`].
fn parse_create(v: Option<&str>) -> bool {
    parse_default_on("VMMATE_PREWARM_CREATE", v)
}

/// `VMMATE_STARTUP_COMPILE=1` (default off, docs/designs/startup-compile.md): create-time
/// compiles, and until the executor's start-up phase ends the workers run at the default QoS
/// class and create-time compiles may use every worker but the first.
pub(crate) fn startup_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_STARTUP_COMPILE").ok();
        prewarm_on() && (parse_startup(v.as_deref()) || pipelines_enabled())
    })
}

/// `VMMATE_STARTUP_PIPELINES=1` (default off, docs/designs/startup-pipelines.md): during the start-up
/// phase D3D11 pipelines are guessed at create time and built on the workers, Metal 4 bases are built
/// from a shader part's first pairing, and a worker's failed build is rebuilt by the draw (for every
/// job and the executor's whole life: a worker's failure is never the key's). Implies
/// `VMMATE_STARTUP_COMPILE=1`.
pub(crate) fn pipelines_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_STARTUP_PIPELINES").ok();
        prewarm_on() && parse_pipelines(v.as_deref())
    })
}

/// `VMMATE_STARTUP_PIPELINES`: as [`parse_default_on`].
fn parse_pipelines(v: Option<&str>) -> bool {
    parse_default_on("VMMATE_STARTUP_PIPELINES", v)
}

/// `VMMATE_COMPILE_LOOKAHEAD=1` (default off, docs/designs/compile-lookahead.md): the pipelines of
/// the draws queued in the ring ahead of the executor are built on the workers before the executor
/// reaches them (`crate::lookahead`). Needs prewarm on (`VMMATE_PIPELINE_PREWARM` not 0).
pub(crate) fn lookahead_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_COMPILE_LOOKAHEAD").ok();
        prewarm_on() && parse_lookahead(v.as_deref())
    })
}

/// `VMMATE_COMPILE_LOOKAHEAD`: as [`parse_default_on`].
fn parse_lookahead(v: Option<&str>) -> bool {
    parse_default_on("VMMATE_COMPILE_LOOKAHEAD", v)
}

/// `VMMATE_CREATE_AHEAD=1` (default off, compile-lookahead.md "PLA2 plan"): a lookahead scan runs
/// the shader and state creates queued ahead of the executor early, so it can key the draws behind
/// them, and the pool may grow past [`max_workers`] for lookahead jobs ([`wide_workers`]). Needs
/// the lookahead on.
pub(crate) fn create_ahead_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_CREATE_AHEAD").ok();
        lookahead_enabled() && parse_create_ahead(v.as_deref())
    })
}

/// `VMMATE_CREATE_AHEAD`: as [`parse_lookahead`].
fn parse_create_ahead(v: Option<&str>) -> bool {
    parse_default_on("VMMATE_CREATE_AHEAD", v)
}

/// A switch `name` on by default since the all-on build (docs/release/all-on-switches.md):
/// "0" off (the kill switch); unset or "1" on; anything else on, with a warning.
fn parse_default_on(name: &str, v: Option<&str>) -> bool {
    match v {
        Some("0") => false,
        None | Some("1") => true,
        Some(o) => {
            eprintln!("vmmate-gpu: {name}={o:?} is not 0 or 1: on");
            true
        }
    }
}

/// `VMMATE_STARTUP_COMPILE`: as [`parse_default_on`].
fn parse_startup(v: Option<&str>) -> bool {
    parse_default_on("VMMATE_STARTUP_COMPILE", v)
}

/// A worker's QoS class: the default class while `raised` (the start-up phase, or lookahead jobs
/// queued or building: `JobQueue::raised`), else `after`.
fn class_for(raised: bool, after: libc::qos_class_t) -> libc::qos_class_t {
    if raised {
        libc::qos_class_t::QOS_CLASS_DEFAULT
    } else {
        after
    }
}

/// Whether worker `n` takes create-time compiles: never the first (one worker stays free for
/// what a draw waits on). With `VMMATE_STARTUP_COMPILE=1` (`limited`) the next
/// [`IDLE_WORKERS`] always and the others only in the start-up phase; without it every other
/// worker, as before (the `VMMATE_PREWARM_CREATE=1` arm is main's).
fn takes_idle(n: usize, limited: bool, startup: bool) -> bool {
    n != 0 && (!limited || n <= IDLE_WORKERS || startup)
}

/// Threads the pool grows to for create-time compiles (at most `max`, [`max_workers`]).
fn idle_cap(startup: bool, max: usize) -> usize {
    if startup {
        max
    } else {
        (IDLE_WORKERS + 1).min(max)
    }
}

/// Whether tessellation pipelines are recorded, replayed and skippable (on by default;
/// `VMMATE_PREWARM_TESS=0`: first use of one builds at the draw, as before block 3). A seed that
/// already names hull and domain shaders is read but those entries are left out.
pub(crate) fn tess_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| parse_tess(vmmate_brand::var("VMMATE_PREWARM_TESS").ok().as_deref()))
}

/// `VMMATE_PREWARM_TESS`: unset or "1" on, "0" off; anything else off, with a warning (fails
/// safe to the behaviour without tessellation prewarm).
fn parse_tess(v: Option<&str>) -> bool {
    match v {
        None | Some("1") => true,
        Some("0") => false,
        Some(o) => {
            eprintln!("vmmate-gpu: VMMATE_PREWARM_TESS={o:?} is not 0 or 1: off");
            false
        }
    }
}

/// Whether a seed's entry is replayed.
fn seed_entry_wanted(e: &manifest::Pipeline, tess_on: bool) -> bool {
    tess_on || (e.hs.is_none() && e.ds.is_none())
}

/// Whether any stage of a draw writes memory through UAVs: such a draw must not be skipped.
/// (Vertex and hull shaders write in the tessellation pre-pass, `Executor::tess_prepass`.)
pub(crate) fn draw_writes_uavs(
    vs: &Shader,
    ps: Option<&Shader>,
    gs: Option<&Shader>,
    tess: Option<(&Shader, &Shader)>,
) -> bool {
    let (hs, ds) = tess.unzip();
    [Some(vs), ps, gs, hs, ds]
        .into_iter()
        .flatten()
        .any(|s| s.heap_uavs || !s.uavs.is_empty())
}

// --- conversions between the executor's key and the manifest's records ---------------

const FACTORS: [BlendFactor; 19] = {
    use BlendFactor::*;
    [
        Zero,
        One,
        SourceColor,
        OneMinusSourceColor,
        SourceAlpha,
        OneMinusSourceAlpha,
        DestinationColor,
        OneMinusDestinationColor,
        DestinationAlpha,
        OneMinusDestinationAlpha,
        SourceAlphaSaturated,
        BlendColor,
        OneMinusBlendColor,
        BlendAlpha,
        OneMinusBlendAlpha,
        Source1Color,
        OneMinusSource1Color,
        Source1Alpha,
        OneMinusSource1Alpha,
    ]
};
const OPS: [BlendOp; 5] = [
    BlendOp::Add,
    BlendOp::Subtract,
    BlendOp::ReverseSubtract,
    BlendOp::Min,
    BlendOp::Max,
];

fn factor(v: u8) -> Option<BlendFactor> {
    FACTORS.get(usize::from(v)).copied()
}

fn op(v: u8) -> Option<BlendOp> {
    OPS.get(usize::from(v)).copied()
}

pub(crate) fn blend_to(b: &AttachmentBlend) -> manifest::Blend {
    match b.blend {
        None => manifest::Blend {
            on: false,
            factors: [0; 6],
            write_mask: b.write_mask,
        },
        Some(x) => manifest::Blend {
            on: true,
            factors: [
                x.src as u8,
                x.dst as u8,
                x.op as u8,
                x.src_alpha as u8,
                x.dst_alpha as u8,
                x.op_alpha as u8,
            ],
            write_mask: b.write_mask,
        },
    }
}

fn blend_from(b: &manifest::Blend) -> Option<AttachmentBlend> {
    let f = &b.factors;
    Some(AttachmentBlend {
        blend: match b.on {
            false => None,
            true => Some(Blend {
                src: factor(f[0])?,
                dst: factor(f[1])?,
                op: op(f[2])?,
                src_alpha: factor(f[3])?,
                dst_alpha: factor(f[4])?,
                op_alpha: op(f[5])?,
            }),
        },
        write_mask: (b.write_mask <= (0xf | vmmate_gpucmd::cmd::blend_ext::ALPHA_TO_RED))
            .then_some(b.write_mask)?,
    })
}

/// The Metal pixel formats the executor's views and attachments can have (from every
/// DXGI format it maps), as a colour attachment (renderable, not depth) or as the depth
/// attachment: a manifest's attachment format must be one of these, for its role.
fn color_format(raw: u16) -> Option<PixelFormat> {
    known_format(raw).filter(|f| f.is_renderable() && !f.is_depth())
}

fn depth_format(raw: u16) -> Option<PixelFormat> {
    known_format(raw).filter(|f| f.is_depth())
}

fn known_format(raw: u16) -> Option<PixelFormat> {
    static ALL: OnceLock<HashMap<u16, PixelFormat>> = OnceLock::new();
    let all = ALL.get_or_init(|| {
        let mut m = HashMap::new();
        for d in 0..256u32 {
            for f in [
                crate::formats::pixel_format(d),
                crate::formats::texture_format(d, 0x40), // DEPTH_STENCIL
                crate::formats::texture_format(d, 0x20), // RENDER_TARGET
            ]
            .into_iter()
            .flatten()
            {
                m.insert(f as u16, f);
            }
        }
        m
    });
    all.get(&raw).copied()
}

/// The manifest record of a built pipeline, or None when it cannot be named stably (a
/// stream-output object, a shader or layout without a recordable description).
pub(crate) fn record_of(
    key: &Key,
    vs: &Shader,
    ps: Option<&Shader>,
    gs: Option<&Shader>,
    tess: Option<(&Shader, &Shader)>,
    layout: Option<&InputLayout>,
    stream_output: bool,
) -> Option<manifest::Pipeline> {
    if stream_output {
        return None;
    }
    let layout = match layout {
        None => None,
        Some(l) => {
            if l.desc.is_empty()
                || !l
                    .desc
                    .iter()
                    .all(|e| manifest::valid_semantic(e.semantic.as_bytes()))
            {
                return None;
            }
            Some(Arc::new(l.desc.clone()))
        }
    };
    let p = manifest::Pipeline {
        vs: vs.sref,
        ps: ps.map(|s| s.sref),
        gs: gs.map(|s| s.sref),
        hs: tess.map(|(h, _)| h.sref),
        ds: tess.map(|(_, d)| d.sref),
        layout,
        strides: key.strides,
        colors: key.colors,
        depth: key.depth,
        blend: key.blend.targets.map(|b| blend_to(&b)),
        alpha_to_coverage: key.blend.alpha_to_coverage,
        points: key.points,
        zbias: key.zbias,
        samples: key.samples,
        sample_mask: key.sample_mask,
        layer_class: key.layer_class,
        gs_topology: key.gs_topology,
    };
    manifest::valid_pipeline(&p).then_some(p)
}

/// The parts of a pipeline key a manifest entry fixes (shaders and layout come from the
/// app's objects when they exist).
#[derive(Clone)]
struct Rest {
    strides: [u32; VERTEX_SLOTS],
    colors: [Option<PixelFormat>; COLOR_SLOTS],
    depth: Option<PixelFormat>,
    blend: BlendState,
    points: bool,
    zbias: bool,
    samples: u8,
    sample_mask: u32,
    layer_class: u8,
    gs_topology: u8,
}

fn rest_of(p: &manifest::Pipeline, dev: &Device) -> Option<Rest> {
    let mut colors = [None; COLOR_SLOTS];
    for (c, &raw) in colors.iter_mut().zip(&p.colors) {
        *c = match raw {
            0 => None,
            r => Some(color_format(r)?),
        };
    }
    let depth = match p.depth {
        0 => None,
        r => Some(depth_format(r)?),
    };
    let mut targets = [AttachmentBlend::default(); COLOR_SLOTS];
    for (t, b) in targets.iter_mut().zip(&p.blend) {
        *t = blend_from(b)?;
    }
    if !dev.supports_sample_count(u32::from(p.samples)) {
        return None;
    }
    if let Some(l) = &p.layout
        && !l
            .iter()
            .all(|e| crate::formats::vertex_format(e.format).is_some())
    {
        return None;
    }
    Some(Rest {
        strides: p.strides,
        colors,
        depth,
        blend: BlendState {
            targets,
            alpha_to_coverage: p.alpha_to_coverage,
        },
        points: p.points,
        zbias: p.zbias,
        samples: p.samples,
        sample_mask: p.sample_mask,
        layer_class: p.layer_class,
        gs_topology: p.gs_topology,
    })
}

// --- recording ------------------------------------------------------------------------

/// `VMMATE_SHADER_REPLAY=1` (default off, docs/designs/shader-replay.md): the manifest records
/// first-use ordinals (version 3) and every shader an entry names goes into the process's shader
/// pack (`<pid>-<n>.vpb`), for the controller's pre-launch replay. Exactly "1" (the controller
/// forwards it only when its own switch is on); anything else off.
pub(crate) fn replay_record_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| vmmate_brand::var("VMMATE_SHADER_REPLAY").is_ok_and(|v| v == "1"))
}

/// The process's own manifest and where it goes.
pub(crate) struct Recorder {
    path: PathBuf,
    manifest: Manifest,
    dirty: bool,
    written: Option<Instant>,
    /// The shader pack beside the manifest (`VMMATE_SHADER_REPLAY=1`; None: off).
    pack: Option<PackRec>,
}

/// The shader pack a [`Recorder`] appends to: records not written yet, and which shaders it has.
struct PackRec {
    path: PathBuf,
    next_ordinal: u32,
    have: std::collections::HashSet<ShaderRef>,
    pending: Vec<u8>,
    /// Bytes in the file (header included); 0: not created yet.
    written: usize,
    /// A write failed part-way: nothing more is appended (what is there still reads, its torn
    /// tail dropped).
    failed: bool,
}

impl PackRec {
    /// Queues `s` unless the pack has it or is full.
    fn add(&mut self, s: &Shader) {
        use vmmate_gpucmd::shaderpack::{HEADER_BYTES, MAX_BYTES, MAX_RECORDS, RECORD_HEADER};
        if self.failed || self.have.len() >= MAX_RECORDS || self.have.contains(&s.sref) {
            return;
        }
        let bytes = s.dxbc();
        let total =
            self.written.max(HEADER_BYTES) + self.pending.len() + RECORD_HEADER + bytes.len();
        if total > MAX_BYTES {
            return;
        }
        if vmmate_gpucmd::shaderpack::push_record(&mut self.pending, s.stage, bytes) {
            self.have.insert(s.sref);
        }
    }

    /// Appends what is queued (creating the file with its header first).
    fn flush(&mut self) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if self.failed || self.pending.is_empty() {
            return;
        }
        let mut bytes = Vec::new();
        if self.written == 0 {
            bytes.extend_from_slice(&vmmate_gpucmd::shaderpack::header());
        }
        bytes.append(&mut self.pending);
        let f = std::fs::OpenOptions::new()
            .create(self.written == 0)
            .truncate(self.written == 0)
            .write(true)
            .append(self.written != 0)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.path);
        match f.and_then(|mut f| f.write_all(&bytes)) {
            Ok(()) => self.written += bytes.len(),
            // Best effort, as the manifest: a part-written record cannot be followed by more.
            Err(_) => self.failed = true,
        }
    }
}

impl Recorder {
    pub(crate) fn for_dir(dir: &Path) -> Recorder {
        Recorder::new(dir)
    }

    /// The manifest directory it records into.
    pub(crate) fn dir(&self) -> Option<&Path> {
        self.path.parent()
    }

    fn new(dir: &Path) -> Recorder {
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let stem = format!("{}-{n}", std::process::id());
        Recorder {
            path: dir.join(format!("{stem}.vpm")),
            manifest: Manifest::default(),
            dirty: false,
            written: None,
            pack: replay_record_enabled().then(|| PackRec {
                path: dir.join(format!("{stem}.{}", vmmate_gpucmd::shaderpack::EXT)),
                next_ordinal: 0,
                have: std::collections::HashSet::new(),
                pending: Vec::new(),
                written: 0,
                failed: false,
            }),
        }
    }

    /// A built pipeline's entry and the shaders it names (`shaders`: for the shader pack).
    pub(crate) fn pipeline(&mut self, p: manifest::Pipeline, shaders: &[Option<&Shader>]) {
        if self.manifest.pipelines.len() >= manifest::MAX_PIPELINES
            || self.manifest.pipelines.contains(&p)
        {
            return;
        }
        if let Some(pk) = self.pack.as_mut() {
            self.manifest.first_use.insert(p.clone(), pk.next_ordinal);
            pk.next_ordinal = pk.next_ordinal.saturating_add(1);
            for s in shaders.iter().flatten() {
                pk.add(s);
            }
        }
        self.manifest.pipelines.insert(p);
        self.dirty = true;
    }

    pub(crate) fn compute(&mut self, s: &Shader) {
        if self.manifest.computes.len() >= manifest::MAX_COMPUTES
            || !self.manifest.computes.insert(s.sref)
        {
            return;
        }
        if let Some(pk) = self.pack.as_mut() {
            self.manifest
                .compute_first_use
                .insert(s.sref, pk.next_ordinal);
            pk.next_ordinal = pk.next_ordinal.saturating_add(1);
            pk.add(s);
        }
        self.dirty = true;
    }

    /// Writes the manifest if it changed and the last write is old enough (`force`: now).
    pub(crate) fn flush(&mut self, force: bool) {
        if !self.dirty || (!force && self.written.is_some_and(|t| t.elapsed() < FLUSH_EVERY)) {
            return;
        }
        self.written = Some(Instant::now());
        // the pack first: a manifest entry the controller reads always has its shaders written
        if let Some(pk) = self.pack.as_mut() {
            pk.flush();
        }
        let tmp = self.path.with_extension("vpm.tmp");
        let bytes = self.manifest.encode();
        // Best effort: a manifest is an optimisation, never a failure (a failed write is
        // tried again at the next flush).
        if std::fs::write(&tmp, &bytes).is_ok() && std::fs::rename(&tmp, &self.path).is_ok() {
            self.dirty = false;
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.flush(true);
    }
}

// --- prewarm --------------------------------------------------------------------------

struct Pending {
    vs: ShaderRef,
    ps: Option<ShaderRef>,
    gs: Option<ShaderRef>,
    /// Hull and domain shaders of a tessellation pipeline.
    tess: Option<(ShaderRef, ShaderRef)>,
    layout: Option<Arc<Vec<Element>>>,
    rest: Rest,
    /// Shaders and layout not created yet.
    missing: u8,
}

/// A background build.
#[allow(clippy::large_enum_variant, reason = "a handful per app, moved once")]
enum Job {
    Pipeline {
        key: Key,
        vs: Arc<Shader>,
        ps: Option<Arc<Shader>>,
        gs: Option<Arc<Shader>>,
        tess: Option<(Arc<Shader>, Arc<Shader>)>,
        layout: Option<Arc<InputLayout>>,
        colors: [Option<PixelFormat>; COLOR_SLOTS],
        depth: Option<PixelFormat>,
        dynamic_strides: bool,
        slot: Arc<Slot>,
        /// `Path::Base`: a Metal 4 base job (`submit_base`), which builds the part's base; its own
        /// pipeline is discarded and it is counted only in the `pipe_*` stats, not as a prewarm
        /// build. `Path::Guess`: a start-up guess (`guess_pipeline`), which builds its part's base
        /// before it claims the slot. `Path::Worker` otherwise.
        path: crate::pipeline::Path,
    },
    Compute(Arc<Shader>),
    /// A vertex or pixel shader's base function (`VMMATE_PREWARM_CREATE=1`).
    Function(Arc<Shader>),
    /// The same on the library lane (`VMMATE_COLD_COMPILE=1`): skipped, not waited for, when
    /// another thread has the library.
    Library(Arc<Shader>),
    /// One single-shader compile of MSL a library batch served (`VMMATE_LIB_BATCH=1`), on the idle
    /// lane after the cold phase: it puts the shader in Metal's cache under its own source, so the
    /// next launch finds it there. The library is dropped.
    Backfill(String),
    /// A job made from shaders that may still be translating on the xlate pool
    /// (`VMMATE_XLATE_POOL=1`): the worker waits for them (or translates them itself), then runs
    /// the job they make.
    Translating(Deferred),
    /// A native D3D12 `Pso12` (root binding model, `d12n::pso`) into the slot of its
    /// `Obj12::Pso` entry (`Prewarm::queue_pso12`).
    Pso12 {
        inputs: Box<crate::d12n::pso::Pso12Inputs>,
        entry: Arc<crate::d12n::reg::Obj12<crate::d12n::mtl4::Mtl>>,
    },
}

/// The longest a worker waits for a translation another thread runs (it never runs one twice).
const TRANSLATE_WAIT: Duration = Duration::from_secs(2);

pub(crate) struct Deferred {
    /// The shaders it needs: a worker that finds one being translated elsewhere puts the job back
    /// once, behind the jobs that are ready (so they are not held up by its wait).
    parts: Vec<Created>,
    requeued: bool,
    make: Make,
    /// A lookahead job's own slot: once the job alone holds it (the executor passed its draw and
    /// dropped the slot, `PipelineCache::reap`) the job is skipped without building ([`orphaned`]).
    watch: Option<std::sync::Weak<Slot>>,
    /// A library-lane job's shader create (`Created::owner`): once the app destroyed the shader the
    /// job is dropped without compiling, at pop or once its translation is fetched ([`released`]).
    owner: Option<std::sync::Weak<()>>,
}

/// Whether a create-time job's shader was destroyed by the app: the executor's object entry,
/// the only holder of its create's liveness token, is gone.
fn released(owner: Option<&std::sync::Weak<()>>) -> bool {
    owner.is_some_and(|w| w.strong_count() == 0)
}

/// Whether a job's watched slot is held by nothing but the job.
fn orphaned(watch: Option<&std::sync::Weak<Slot>>) -> bool {
    watch.is_some_and(|w| w.strong_count() <= 1)
}

type Make = Box<dyn FnOnce(&Fetch<'_>) -> Option<Job> + Send>;

/// A job from `parts`, made by `make` once they are translated.
fn deferred(
    parts: Vec<Created>,
    make: impl FnOnce(&Fetch<'_>) -> Option<Job> + Send + 'static,
) -> Job {
    Job::Translating(Deferred {
        parts,
        requeued: false,
        make: Box::new(make),
        watch: None,
        owner: None,
    })
}

/// How a deferred job gets its shaders on a worker: nothing once the prewarm is cancelled (a
/// teardown never waits on a translation), each translated here if nobody started it, else waited
/// for at most [`TRANSLATE_WAIT`]. A wait that runs out is counted and drops the job (the draw
/// builds, as without prewarm); so does a failed translation.
pub(crate) struct Fetch<'a> {
    cancel: &'a std::sync::atomic::AtomicBool,
    timeouts: &'a AtomicU64,
}

impl Fetch<'_> {
    fn get(&self, c: &Created) -> Option<Arc<Shader>> {
        if self.cancel.load(Ordering::Acquire) {
            return None;
        }
        match c.wait_off_executor(TRANSLATE_WAIT) {
            Some(r) => r.ok(),
            None => {
                self.timeouts.fetch_add(1, Ordering::Relaxed);
                None
            }
        }
    }

    fn get_opt(&self, c: &Option<Created>) -> Option<Option<Arc<Shader>>> {
        match c {
            Some(c) => Some(Some(self.get(c)?)),
            None => Some(None),
        }
    }

    fn stage(&self, s: &Stage) -> Option<Arc<Shader>> {
        match s {
            Stage::Created(c) => self.get(c),
            Stage::Ready(s) => Some(s.clone()),
        }
    }
}

/// A compute pipeline job for `c`, once it is translated.
fn compute_job(c: Created) -> Job {
    deferred(vec![c.clone()], move |f| f.get(&c).map(Job::Compute))
}

/// Counters (cumulative).
#[derive(Default)]
pub(crate) struct Counters {
    /// Manifest entries accepted at load (pipelines + compute shaders).
    pub entries: AtomicU64,
    /// Background builds finished (render pipelines and compute pipelines).
    pub built: AtomicU64,
    /// Time the workers spent building (microseconds).
    pub build_us: AtomicU64,
    /// Worker threads started beyond the first [`WORKERS`] count toward this (the pool's
    /// size once it grew).
    pub workers: AtomicU64,
    /// Builds the app asked for ahead (protocol 1.10 hints: D3D12 pipeline state objects),
    /// counted in `built` too once built.
    pub hints: AtomicU64,
    /// Hints dropped at the caps.
    pub hints_dropped: AtomicU64,
    /// Jobs dropped because a translation they waited for ran past [`TRANSLATE_WAIT`].
    pub translate_timeouts: AtomicU64,
    /// Jobs a draw built itself because no worker had taken them yet (not counted in
    /// `built`).
    pub taken_over: AtomicU64,
    /// Builds a skipped draw handed to the workers (`VMMATE_SKIP_DRAW=1`).
    pub draw_jobs: AtomicU64,
    /// Create-time compiles queued, the base functions finished and their time in
    /// microseconds (`VMMATE_PREWARM_CREATE=1`; compute shaders count in `built`).
    pub create_jobs: AtomicU64,
    pub create_built: AtomicU64,
    pub create_us: AtomicU64,
    /// Start-up guesses queued (`guess_pipeline`, `VMMATE_STARTUP_PIPELINES=1`), and those a worker
    /// built (ok or failed; a draw that took one over first built it itself).
    pub guesses: AtomicU64,
    pub guess_built: AtomicU64,
    /// Library-lane jobs (`VMMATE_COLD_COMPILE=1`, compute shaders included) queued, queued in the
    /// cold phase, compiled by a worker, skipped because another thread had the library, dropped
    /// (released shader, failed or timed-out translation, cancel); `vmmate_gpucmd::coldcompile::Totals`.
    pub lib_jobs: AtomicU64,
    pub lib_in_phase: AtomicU64,
    pub lib_built: AtomicU64,
    pub lib_skipped: AtomicU64,
    pub lib_dropped: AtomicU64,
    /// FC1 (`vmmate_metal::timing` on): the most jobs queued or in a worker's hands at once since
    /// [`Prewarm::take_queue_depth`] last read it (the idle lane's not counted).
    pub queue_max: AtomicU64,
}

/// What a draw that is about to wait for a pipeline build does instead
/// (docs/designs/zero-stutter.md "Never block a draw on a compile").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct DrawClass {
    /// Stream output bound (its counters and buffers must see every draw).
    pub so: bool,
    /// A stage writes UAVs (declared ones or heap UAV records, `draw_writes_uavs`).
    pub uav_writes: bool,
    /// A tessellated draw with `VMMATE_PREWARM_TESS=0`.
    pub tess_off: bool,
    /// The pass attaches a texture the app read back on the CPU before.
    pub readback_target: bool,
    /// The pass attaches a texture that is not redrawn every frame: neither a presented
    /// back buffer nor one cleared or discarded at the start of a pass this frame and in an
    /// earlier frame (a render-once target, e.g. a baked texture, would keep the hole).
    pub kept_target: bool,
}

impl DrawClass {
    /// Whether a draw of this class may be skipped for a frame while its pipeline builds.
    pub(crate) fn skippable(&self) -> bool {
        !(self.so || self.uav_writes || self.tess_off || self.readback_target || self.kept_target)
    }
}

/// Most textures each [`SkipDraw`] set remembers (pointer identities); past it the set is
/// emptied, which only makes draws wait again until it is relearned.
const TRACKED: usize = 4096;
/// A pipeline's draws are skipped for at most this many frames or this long; then the draw
/// waits for (or builds) it as without skipping, so a job that never runs (its prewarm was
/// replaced or cancelled, no worker) cannot hide a draw for good.
const MAX_SKIP_FRAMES: u64 = 3;
const MAX_SKIP_TIME: Duration = Duration::from_millis(250);
/// The per-frame wait budget also renews after this long without a Present (an app that
/// renders without presenting, or between Presents of a slow frame).
const BUDGET_RENEW: Duration = Duration::from_millis(100);

/// `VMMATE_SKIP_DRAW=1`: draws whose pipeline is not ready within the budget
/// (`VMMATE_SKIP_DRAW_US`, default 1000 us, max 16000; per frame, shared by all its draws, so
/// a frame with many pending pipelines waits at most that long in all) are skipped instead
/// of waiting, except the [`DrawClass`] ones that must not be. Off by default until its A/B
/// (eng review 5).
pub(crate) struct SkipDraw {
    pub on: bool,
    pub budget: Duration,
    /// Budget spent waiting in the current frame (reset at Present or after BUDGET_RENEW).
    spent: Duration,
    frame_start: Instant,
    frame: u64,
    /// Textures the app read back on the CPU (directly, or as the source of a copy into
    /// one it read back): a pass attaching one draws everything. Detected after the fact.
    marks: std::collections::HashSet<usize>,
    /// Textures presented (back buffers).
    presented: std::collections::HashSet<usize>,
    /// Texture -> (last frame a pass began on it cleared or discarded, frames seen so).
    fresh: HashMap<usize, (u64, u32)>,
    /// Pipelines whose draws are being skipped: (first frame, first time).
    skipping: HashMap<Key, (u64, Instant)>,
}

fn addr<T>(t: &T) -> usize {
    std::ptr::from_ref(t) as *const () as usize
}

fn capped_insert(set: &mut std::collections::HashSet<usize>, p: usize) {
    if set.len() >= TRACKED && !set.contains(&p) {
        set.clear();
    }
    set.insert(p);
}

/// `VMMATE_SKIP_DRAW_US` in microseconds (None: not a number).
fn parse_budget_us(v: &str) -> Option<u64> {
    v.trim().parse::<u64>().ok().map(|us| us.min(16_000))
}

impl SkipDraw {
    pub(crate) fn from_env() -> SkipDraw {
        let on = match vmmate_brand::var("VMMATE_SKIP_DRAW")
            .ok()
            .as_deref()
            .map(str::trim)
        {
            None | Some("0") => false,
            Some("1") => true,
            Some(o) => {
                eprintln!("vmmate-gpu: VMMATE_SKIP_DRAW={o:?} is not 0 or 1: draws wait");
                false
            }
        };
        let us = vmmate_brand::var("VMMATE_SKIP_DRAW_US").ok();
        if let Some(v) = us.as_deref()
            && parse_budget_us(v).is_none()
        {
            eprintln!("vmmate-gpu: VMMATE_SKIP_DRAW_US={v:?} is not a number: 1000 us");
        }
        Self::new(on, us.as_deref())
    }

    pub(crate) fn new(on: bool, budget_us: Option<&str>) -> SkipDraw {
        let us = budget_us.and_then(parse_budget_us).unwrap_or(1000);
        SkipDraw {
            on,
            budget: Duration::from_micros(us),
            spent: Duration::ZERO,
            frame_start: Instant::now(),
            frame: 0,
            marks: std::collections::HashSet::new(),
            presented: std::collections::HashSet::new(),
            fresh: HashMap::new(),
            skipping: HashMap::new(),
        }
    }

    /// What is left of this frame's wait budget.
    pub(crate) fn left(&mut self) -> Duration {
        if self.frame_start.elapsed() >= BUDGET_RENEW {
            self.spent = Duration::ZERO;
            self.frame_start = Instant::now();
        }
        self.budget.saturating_sub(self.spent)
    }

    pub(crate) fn spend(&mut self, d: Duration) {
        self.spent = self.spent.saturating_add(d);
    }

    /// A Present of texture `t` (and the texture its view was cut from).
    pub(crate) fn presented<T>(&mut self, t: &T, parent: Option<&T>) {
        self.spent = Duration::ZERO;
        self.frame_start = Instant::now();
        self.frame += 1;
        if !self.on {
            return;
        }
        capped_insert(&mut self.presented, addr(t));
        if let Some(p) = parent {
            capped_insert(&mut self.presented, addr(p));
        }
    }

    /// A pass begins on attachment `t`, `cleared` (Clear or DontCare load: no earlier
    /// contents survive). Returns whether `t` is redrawn every frame: presented, or cleared
    /// at a pass start in this frame and an earlier one.
    pub(crate) fn pass_attachment<T>(&mut self, t: &T, cleared: bool) -> bool {
        if !self.on {
            return false;
        }
        let p = addr(t);
        if self.presented.contains(&p) {
            return true;
        }
        if cleared {
            if self.fresh.len() >= TRACKED && !self.fresh.contains_key(&p) {
                self.fresh.clear();
            }
            let e = self.fresh.entry(p).or_insert((u64::MAX, 0));
            if e.0 != self.frame {
                *e = (self.frame, e.1.saturating_add(1));
            }
        }
        self.fresh
            .get(&p)
            .is_some_and(|&(f, n)| f == self.frame && n >= 2)
    }

    /// Whether draws needing `key` may still be skipped (not past MAX_SKIP_FRAMES /
    /// MAX_SKIP_TIME since its first skip).
    pub(crate) fn may_skip(&self, key: &Key) -> bool {
        self.skipping.get(key).is_none_or(|&(f, t)| {
            self.frame.saturating_sub(f) < MAX_SKIP_FRAMES && t.elapsed() < MAX_SKIP_TIME
        })
    }

    pub(crate) fn skipped(&mut self, key: Key) {
        if self.skipping.len() >= TRACKED && !self.skipping.contains_key(&key) {
            self.skipping.clear();
        }
        let frame = self.frame;
        self.skipping
            .entry(key)
            .or_insert_with(|| (frame, Instant::now()));
    }

    /// The pipeline for `key` is in use: no longer skipping.
    pub(crate) fn drawn(&mut self, key: &Key) {
        if !self.skipping.is_empty() {
            self.skipping.remove(key);
        }
    }

    pub(crate) fn mark_readback<T>(&mut self, t: &T) {
        if self.on {
            capped_insert(&mut self.marks, addr(t));
        }
    }

    pub(crate) fn marked<T>(&self, t: &T) -> bool {
        self.marks.contains(&addr(t))
    }
}

/// A vertex + pixel pipeline job from objects that may still be translating: the key for each
/// value of the vertex shader's `writes_layer` (both the same once it is translated).
pub(crate) struct PipelineJob {
    pub keys: [Key; 2],
    pub vs: Created,
    pub ps: Option<Created>,
    pub layout: Option<Arc<InputLayout>>,
    pub colors: [Option<PixelFormat>; COLOR_SLOTS],
    pub depth: Option<PixelFormat>,
    pub dynamic_strides: bool,
}

/// A vertex or pixel shader of a [`PipelineBuild`]: as created (the worker waits for its
/// translation, as for a hint) or translated (a live draw's).
pub(crate) enum Stage {
    Created(Created),
    Ready(Arc<Shader>),
}

/// A pipeline for the pool to build now, single flight (`Executor::queue_pipeline_build`): the key's
/// parts as the job needs them. `keys` as [`PipelineJob::keys`] (both the same once the vertex
/// shader's `writes_layer` is known); geometry and tessellation shaders are translated ones.
pub(crate) struct PipelineBuild {
    pub keys: [Key; 2],
    pub vs: Stage,
    pub ps: Option<Stage>,
    pub gs: Option<Arc<Shader>>,
    pub tess: Option<(Arc<Shader>, Arc<Shader>)>,
    pub layout: Option<Arc<InputLayout>>,
    pub colors: [Option<PixelFormat>; COLOR_SLOTS],
    pub depth: Option<PixelFormat>,
    pub dynamic_strides: bool,
}

impl PipelineBuild {
    /// The build of a live draw's `key`, from the parts `Executor::update_pipeline` holds (the
    /// arguments of [`Prewarm::submit_draw`], in its order).
    #[allow(
        dead_code,
        reason = "the entry point's other caller (skipped draws) arrives at a merge"
    )]
    #[allow(
        clippy::too_many_arguments,
        reason = "the pipeline key's parts, as Job::Pipeline holds them"
    )]
    pub(crate) fn of_draw(
        key: Key,
        vs: Arc<Shader>,
        ps: Option<Arc<Shader>>,
        gs: Option<Arc<Shader>>,
        tess: Option<(Arc<Shader>, Arc<Shader>)>,
        layout: Option<Arc<InputLayout>>,
        colors: [Option<PixelFormat>; COLOR_SLOTS],
        depth: Option<PixelFormat>,
        dynamic_strides: bool,
    ) -> PipelineBuild {
        PipelineBuild {
            keys: [key; 2],
            vs: Stage::Ready(vs),
            ps: ps.map(Stage::Ready),
            gs,
            tess,
            layout,
            colors,
            depth,
            dynamic_strides,
        }
    }
}

impl From<PipelineJob> for PipelineBuild {
    fn from(j: PipelineJob) -> PipelineBuild {
        PipelineBuild {
            keys: j.keys,
            vs: Stage::Created(j.vs),
            ps: j.ps.map(Stage::Created),
            gs: None,
            tess: None,
            layout: j.layout,
            colors: j.colors,
            depth: j.depth,
            dynamic_strides: j.dynamic_strides,
        }
    }
}

/// Who asks for a [`PipelineBuild`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// The compile lookahead, for a draw queued in the ring; `at`: the ring position after that
    /// draw's record. Its job goes in the ahead lane.
    Lookahead { at: u64 },
    /// A live draw that does not wait for the build. Its job goes in the urgent lane.
    #[allow(
        dead_code,
        reason = "the entry point's other caller (skipped draws) arrives at a merge"
    )]
    Draw,
}

/// The lane of a job queued for `origin`, and whether it watches its slot ([`orphaned`]): only a
/// lookahead job into a slot of its own (`own`) does, since only those slots are dropped unbuilt.
fn lane_of(origin: Origin, own: bool) -> (Lane, bool) {
    match origin {
        Origin::Lookahead { .. } => (Lane::Ahead, own),
        Origin::Draw => (Lane::Urgent, false),
    }
}

pub(crate) struct Prewarm {
    pending: Vec<Pending>,
    by_shader: HashMap<ShaderRef, Vec<u32>>,
    by_layout: HashMap<Arc<Vec<Element>>, Vec<u32>>,
    computes: std::collections::HashSet<ShaderRef>,
    /// Shaders a pending entry named, as created (translated or still on the xlate pool).
    shaders: HashMap<ShaderRef, Created>,
    layouts: HashMap<Arc<Vec<Element>>, Arc<InputLayout>>,
    /// The worker pool's queue (None until the first job) and how many jobs are queued.
    jobs: Option<Arc<JobQueue>>,
    queued: Arc<std::sync::atomic::AtomicUsize>,
    /// Pipelines the app hinted, against the manifest's caps (`manifest::MAX_PIPELINES` /
    /// `MAX_COMPUTES`, counted with the manifest's own entries); hints past them are
    /// dropped with one log line.
    hinted_pipelines: usize,
    caps: (usize, usize),
    cap_logged: bool,
    /// Keys already handed to a job (entries differing only in what the key drops, e.g.
    /// strides with dynamic strides, are built once).
    submitted: std::collections::HashSet<Key>,
    /// Compute shaders (by index) handed to a job through a hint.
    hinted: std::collections::HashSet<u32>,
    /// Shaders (by index) given a create-time compile; shaders are interned, this keeps an app
    /// recreating one shader from queueing it again.
    created: std::collections::HashSet<u32>,
    create_on: bool,
    /// Create-time compiles go on the library lane (`VMMATE_COLD_COMPILE=1`, [`cold_enabled`]).
    cold_on: bool,
    /// The executor's cold phase lasts (`end_cold`; `JobQueue::cold_phase`).
    cold_phase: bool,
    /// `VMMATE_STARTUP_COMPILE=1` and the executor's start-up phase not over (`end_startup`).
    startup: bool,
    threads: Vec<std::thread::JoinHandle<()>>,
    pub(crate) counters: Arc<Counters>,
    /// Set when the executor goes: workers drop the jobs still queued instead of building.
    cancel: Arc<std::sync::atomic::AtomicBool>,
    /// The executor's Metal 4 pipelines (`VMMATE_MTL4_PIPELINES` on, the default), shared with its draws.
    mtl4: Option<Arc<crate::pipeline::Mtl4Pipes>>,
    /// Metal 4 bases queued (`submit_base`), against the manifest's pipeline cap.
    bases: usize,
    /// Start-up guesses queued, against `startpipe::MAX_GUESSES`.
    guesses: usize,
}

impl Prewarm {
    fn new(
        dev: &Device,
        seed: &Manifest,
        mtl4: Option<Arc<crate::pipeline::Mtl4Pipes>>,
    ) -> Prewarm {
        let mut p = Prewarm {
            pending: Vec::new(),
            by_shader: HashMap::new(),
            by_layout: HashMap::new(),
            computes: seed.computes.iter().copied().collect(),
            shaders: HashMap::new(),
            layouts: HashMap::new(),
            jobs: None,
            queued: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            hinted_pipelines: 0,
            caps: (manifest::MAX_PIPELINES, manifest::MAX_COMPUTES),
            cap_logged: false,
            submitted: std::collections::HashSet::new(),
            hinted: std::collections::HashSet::new(),
            created: std::collections::HashSet::new(),
            create_on: create_enabled(),
            cold_on: cold_enabled(),
            cold_phase: true,
            startup: startup_enabled(),
            threads: Vec::new(),
            counters: Arc::new(Counters::default()),
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            mtl4,
            bases: 0,
            guesses: 0,
        };
        let tess_on = tess_enabled();
        for e in &seed.pipelines {
            if !seed_entry_wanted(e, tess_on) {
                continue;
            }
            let Some(rest) = rest_of(e, dev) else {
                continue;
            };
            let i = p.pending.len() as u32;
            let mut missing = 0u8;
            let tess = e.hs.zip(e.ds);
            let stages = [Some(e.vs), e.ps, e.gs, e.hs, e.ds];
            for s in stages.into_iter().flatten() {
                p.by_shader.entry(s).or_default().push(i);
                missing += 1;
            }
            if let Some(l) = &e.layout {
                p.by_layout.entry(l.clone()).or_default().push(i);
                missing += 1;
            }
            p.pending.push(Pending {
                vs: e.vs,
                ps: e.ps,
                gs: e.gs,
                tess,
                layout: e.layout.clone(),
                rest,
                missing,
            });
        }
        p.counters.entries.store(
            (p.pending.len() + p.computes.len()) as u64,
            Ordering::Relaxed,
        );
        p
    }

    fn spawn_worker(&mut self, dev: &Device) {
        let Some(rx) = self.jobs.clone() else {
            return;
        };
        let (dev, c, q) = (dev.clone(), self.counters.clone(), self.queued.clone());
        let cancel = self.cancel.clone();
        let mtl4 = self.mtl4.clone();
        let n = self.threads.len();
        let t = std::thread::Builder::new()
            .name(format!("vmmate-prewarm-{n}"))
            .spawn(move || worker(&rx, &dev, &c, &cancel, &q, n, mtl4.as_deref()));
        if let Ok(t) = t {
            self.threads.push(t);
        }
    }

    fn submit(&mut self, dev: &Device, job: Job) {
        self.submit_with(dev, job, Lane::Normal);
    }

    /// `Lane::Urgent`: a job a skipped draw waits for, taken before the seed's and the hints'.
    /// `Lane::Ahead`: a lookahead job, after those and before the seed's and the hints'.
    /// `Lane::Idle` jobs do not count toward the pool's growth: a game creating thousands of
    /// shaders at load must not fill the P cores.
    fn submit_with(&mut self, dev: &Device, job: Job, lane: Lane) {
        if self.jobs.is_none() {
            let q = JobQueue::default();
            q.startup.store(self.startup, Ordering::Relaxed);
            q.cold_phase.store(self.cold_phase, Ordering::Relaxed);
            self.jobs = Some(Arc::new(q));
            for _ in 0..WORKERS {
                self.spawn_worker(dev);
            }
        }
        let Some(q) = &self.jobs else {
            return;
        };
        if lane == Lane::Idle {
            q.push(job, lane);
            if self.threads.len() < idle_cap(self.startup, max_workers()) {
                self.spawn_worker(dev);
                self.counters
                    .workers
                    .store(self.threads.len() as u64, Ordering::Relaxed);
            }
            return;
        }
        let depth = self.queued.fetch_add(1, Ordering::AcqRel) + 1;
        if vmmate_metal::timing::on() {
            self.counters
                .queue_max
                .fetch_max(depth as u64, Ordering::Relaxed);
        }
        q.push(job, lane);
        // Falling behind: one more worker (up to the cap; past it for lookahead jobs with
        // create-ahead on, `wide_workers`)
        // library jobs: past the cap in the cold phase, the idle lane's threads after it
        let cap = match lane {
            Lane::Ahead if create_ahead_enabled() => wide_workers(),
            Lane::Lib if self.cold_phase => wide_workers(),
            Lane::Lib => idle_cap(false, max_workers()),
            _ => max_workers(),
        };
        if depth > self.threads.len() * QUEUE_PER_WORKER && self.threads.len() < cap {
            if self.threads.len() >= max_workers() {
                q.wide.fetch_add(1, Ordering::Relaxed);
            }
            self.spawn_worker(dev);
            self.counters
                .workers
                .store(self.threads.len() as u64, Ordering::Relaxed);
        }
    }

    /// Jobs queued or in a worker's hands now, and the most at once since the last call (FC1; the
    /// most is kept only while `vmmate_metal::timing` is on).
    pub(crate) fn take_queue_depth(&self) -> (u64, u64) {
        let now = self.queued.load(Ordering::Relaxed) as u64;
        (
            now,
            self.counters.queue_max.swap(0, Ordering::Relaxed).max(now),
        )
    }

    /// `VMMATE_PREWARM_CREATE=1`: the app created `s` and nothing named it for prewarm: compile
    /// what does not depend on draw state, below every other job.
    fn submit_created(&mut self, dev: &Device, c: &Created) {
        let stage = c.stage();
        // geometry, hull and domain functions depend on the shaders drawn with them
        if !matches!(
            stage,
            ShaderStage::Compute | ShaderStage::Vertex | ShaderStage::Pixel
        ) || c.try_get().is_some_and(|s| s.unsupported.is_some())
            || self.created.len() >= MAX_CREATE_JOBS
            || !self.created.insert(c.handle().index)
        {
            return;
        }
        let cold = self.cold_on;
        let owner = cold.then(|| c.owner()).flatten();
        let c = c.clone();
        let mut job = deferred(vec![c.clone()], move |f| {
            let s = f.get(&c).filter(|s| s.unsupported.is_none())?;
            Some(match stage {
                ShaderStage::Compute => Job::Compute(s),
                _ if cold => Job::Library(s),
                _ => Job::Function(s),
            })
        });
        if cold {
            if let Job::Translating(d) = &mut job {
                d.owner = owner;
            }
            self.counters.lib_jobs.fetch_add(1, Ordering::Relaxed);
            if self.cold_phase {
                self.counters.lib_in_phase.fetch_add(1, Ordering::Relaxed);
            }
            self.submit_with(dev, job, Lane::Lib);
            return;
        }
        self.counters.create_jobs.fetch_add(1, Ordering::Relaxed);
        self.submit_with(dev, job, Lane::Idle);
    }

    /// The `cold-compile:` line's library-lane counts: queued, queued in the phase, built by a
    /// worker, skipped, dropped, still queued or running, and urgent or lookahead jobs queued
    /// behind a running library job.
    pub(crate) fn lib_counts(&self) -> [u64; 7] {
        let c = &self.counters;
        let ld = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let (pending, behind) = self.jobs.as_ref().map_or((0, 0), |q| {
            (
                q.libs.load(Ordering::Relaxed) as u64,
                q.busy_lib.load(Ordering::Relaxed),
            )
        });
        [
            ld(&c.lib_jobs),
            ld(&c.lib_in_phase),
            ld(&c.lib_built),
            ld(&c.lib_skipped),
            ld(&c.lib_dropped),
            pending,
            behind,
        ]
    }

    /// The executor's cold phase ended (`vmmate_gpucmd::coldcompile::ColdPhase`): library jobs
    /// from now on run on the idle lane's threads at the workers' own class.
    ///
    /// Library batches (`VMMATE_LIB_BATCH=1`) form only in the cold phase: their members' single
    /// compiles (`Job::Backfill`) are queued on the idle lane now, and the `lib-batch:` line printed.
    pub(crate) fn end_cold(&mut self) {
        let was = std::mem::replace(&mut self.cold_phase, false);
        if let Some(q) = &self.jobs {
            q.cold_phase.store(false, Ordering::Relaxed);
            let held = q.backfill.lock().unwrap_or_else(|e| e.into_inner()).take();
            let held = held.unwrap_or_default();
            crate::shader::BATCH.queued(held.len());
            for s in held {
                q.push(Job::Backfill(s), Lane::Idle);
            }
        }
        if was && lib_batch_enabled() {
            eprintln!("{}", crate::shader::batch_line());
        }
    }

    /// Test knob: create-time compiles.
    pub(crate) fn set_create(&mut self, on: bool) {
        self.create_on = on;
    }

    /// Test knob: create-time compiles on the library lane (`VMMATE_COLD_COMPILE`), which turns
    /// create-time compiles on with it.
    pub(crate) fn set_cold(&mut self, on: bool) {
        self.cold_on = on;
        self.create_on |= on;
    }

    /// Create-time compiles go on the library lane.
    pub(crate) fn cold(&self) -> bool {
        self.cold_on
    }

    /// The executor's start-up phase ended (`crate::startup`): the workers go back to their QoS
    /// class and create-time compiles to their own workers.
    pub(crate) fn end_startup(&mut self) {
        if !self.startup {
            return;
        }
        self.startup = false;
        if let Some(q) = &self.jobs {
            q.startup.store(false, Ordering::Relaxed);
        }
    }

    /// Blocks until no job is queued or in a worker's hands, every finished job's counters
    /// included (false after `limit`).
    pub(crate) fn wait_idle(&self, limit: std::time::Duration) -> bool {
        self.jobs.as_ref().is_none_or(|q| q.wait_idle(limit))
    }

    /// No job queued or in a worker's hands.
    pub(crate) fn idle(&self) -> bool {
        self.jobs
            .as_ref()
            .is_none_or(|q| q.outstanding.load(Ordering::Acquire) == 0)
    }

    /// The input layouts seed entries still wait for (the shader replay creates them).
    pub(crate) fn pending_layouts(&self) -> Vec<Arc<Vec<Element>>> {
        self.by_layout.keys().cloned().collect()
    }

    /// Worker threads started so far.
    pub(crate) fn workers(&self) -> usize {
        self.threads.len()
    }

    /// Test knob: the hint caps (pipelines, compute shaders).
    pub(crate) fn set_caps(&mut self, pipelines: usize, computes: usize) {
        self.caps = (pipelines, computes);
    }

    /// A hint dropped at a cap: counted, one log line the first time.
    fn over_cap(&mut self) {
        self.counters.hints_dropped.fetch_add(1, Ordering::Relaxed);
        if !self.cap_logged {
            self.cap_logged = true;
            eprintln!(
                "vmmate-gpu: pipeline prewarm: hint cap reached ({} pipelines, {} compute \
                 shaders, with the manifest's); further hints are ignored",
                self.caps.0, self.caps.1
            );
        }
    }

    /// An empty prewarm (no manifest), for the app's own hints.
    pub(crate) fn empty(dev: &Device, mtl4: Option<Arc<crate::pipeline::Mtl4Pipes>>) -> Prewarm {
        Prewarm::new(dev, &Manifest::default(), mtl4)
    }

    /// A draw built `key`'s pipeline classic because the Metal 4 base of its shader part was not
    /// ready (`Pipeline::base_wanted`): a worker builds the base on the idle lane (the job's own
    /// pipeline, a cheap specialisation, is discarded), so the part's next output state
    /// specialises. Once per part (`Mtl4Pipes::queue_base`), within the pipeline cap.
    #[allow(
        clippy::too_many_arguments,
        reason = "the pipeline key's parts, as Job::Pipeline holds them"
    )]
    pub(crate) fn submit_base(
        &mut self,
        dev: &Device,
        key: Key,
        part: crate::pipeline::UnspecKey,
        vs: Arc<Shader>,
        ps: Option<Arc<Shader>>,
        layout: Option<Arc<InputLayout>>,
        colors: [Option<PixelFormat>; COLOR_SLOTS],
        depth: Option<PixelFormat>,
        dynamic_strides: bool,
    ) {
        let Some(m) = &self.mtl4 else {
            return;
        };
        if self.bases >= self.caps.0 || !m.queue_base(part) {
            return;
        }
        self.bases += 1;
        self.submit_with(
            dev,
            Job::Pipeline {
                key,
                vs,
                ps,
                gs: None,
                tess: None,
                layout,
                colors,
                depth,
                dynamic_strides,
                slot: Arc::new(Slot::new()),
                path: crate::pipeline::Path::Base,
            },
            Lane::Idle,
        );
    }

    /// The app's hint (protocol 1.10 PrewarmPipeline): build the pipeline for the key in `keys`
    /// the vertex shader's `writes_layer` picks (both the same once it is translated) from
    /// these objects on a worker. Returns the slot to register with the executor's pipeline
    /// cache (a draw then waits for that build or takes it over), None if a job for the
    /// key exists already.
    #[allow(
        clippy::too_many_arguments,
        reason = "the pipeline key's parts, as Job::Pipeline holds them"
    )]
    pub(crate) fn hint_pipeline(
        &mut self,
        dev: &Device,
        keys: [Key; 2],
        vs: Created,
        ps: Option<Created>,
        layout: Option<Arc<InputLayout>>,
        colors: [Option<PixelFormat>; COLOR_SLOTS],
        depth: Option<PixelFormat>,
        dynamic_strides: bool,
    ) -> Option<Arc<Slot>> {
        if keys.iter().any(|k| self.submitted.contains(k)) {
            return None;
        }
        if self.hinted_pipelines + self.pending.len() >= self.caps.0 {
            self.over_cap();
            return None;
        }
        self.submitted.extend(keys);
        self.hinted_pipelines += 1;
        self.counters.hints.fetch_add(1, Ordering::Relaxed);
        let job = PipelineJob {
            keys,
            vs,
            ps,
            layout,
            colors,
            depth,
            dynamic_strides,
        };
        Some(self.submit_pipeline(
            dev,
            job.into(),
            crate::pipeline::Path::Worker,
            Lane::Normal,
            None,
            false,
        ))
    }

    /// A start-up guess (`VMMATE_STARTUP_PIPELINES=1`, startup-pipelines.md): the pipeline of a
    /// (vertex shader, pixel shader, input layout) triple the app created together, keyed with the
    /// output state of the latest draw, built on the idle lane (its Metal 4 base first, outside the
    /// slot's claim). Returns the slot to register for exactly `job.keys`; None for keys a job exists
    /// for already or past `startpipe::MAX_GUESSES`.
    pub(crate) fn guess_pipeline(&mut self, dev: &Device, job: PipelineJob) -> Option<Arc<Slot>> {
        if self.guesses >= vmmate_gpucmd::startpipe::MAX_GUESSES
            || job.keys.iter().any(|k| self.submitted.contains(k))
        {
            return None;
        }
        self.submitted.extend(job.keys);
        self.guesses += 1;
        self.counters.guesses.fetch_add(1, Ordering::Relaxed);
        Some(self.submit_pipeline(
            dev,
            job.into(),
            crate::pipeline::Path::Guess,
            Lane::Idle,
            None,
            false,
        ))
    }

    /// Ext::Pso12: build `inputs` on a worker into `entry`'s slot (its `Obj12::Pso`
    /// `BuildSlot`; a failed build is the slot's `Err`). Lists that bind it wait for the slot at
    /// most `Native12::pso_budget`, with the workers' QoS raised. False: `entry` is not a
    /// `Pso12` entry (nothing queued).
    #[allow(dead_code, reason = "called by the executor glue")]
    pub(crate) fn queue_pso12(
        &mut self,
        dev: &Device,
        inputs: crate::d12n::pso::Pso12Inputs,
        entry: Arc<crate::d12n::reg::Obj12<crate::d12n::mtl4::Mtl>>,
    ) -> bool {
        if !matches!(&*entry, crate::d12n::reg::Obj12::Pso(_)) {
            return false;
        }
        self.submit(
            dev,
            Job::Pso12 {
                inputs: Box::new(inputs),
                entry,
            },
        );
        true
    }

    /// `build` on a worker now, for `Executor::queue_pipeline_build` (which owns the dedupe and the
    /// caps): into `slot` when its key already has one no worker has claimed (one more job on that
    /// slot, so it is built now and still once), else into a new one, which is returned to register.
    /// The lookahead's jobs go in the ahead lane and watch a slot of their own ([`orphaned`]); a live
    /// draw's go in the urgent lane.
    pub(crate) fn queue_build(
        &mut self,
        dev: &Device,
        build: PipelineBuild,
        slot: Option<Arc<Slot>>,
        origin: Origin,
    ) -> Arc<Slot> {
        let (lane, watched) = lane_of(origin, slot.is_none());
        self.submit_pipeline(
            dev,
            build,
            crate::pipeline::Path::Worker,
            lane,
            slot,
            watched,
        )
    }

    /// Queues `build` (into `slot`, else a new slot): its worker waits for the shaders' translations,
    /// then builds the key the vertex shader's `writes_layer` picks (as
    /// `Executor::prewarm_pipeline_hint`). `watched`: skipped once the job alone holds the slot.
    fn submit_pipeline(
        &mut self,
        dev: &Device,
        build: PipelineBuild,
        path: crate::pipeline::Path,
        lane: Lane,
        slot: Option<Arc<Slot>>,
        watched: bool,
    ) -> Arc<Slot> {
        let slot = slot.unwrap_or_else(|| Arc::new(Slot::new()));
        let job_slot = slot.clone();
        let PipelineBuild {
            keys,
            vs,
            ps,
            gs,
            tess,
            layout,
            colors,
            depth,
            dynamic_strides,
        } = build;
        let parts = [Some(&vs), ps.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(|s| match s {
                Stage::Created(c) => Some(c.clone()),
                Stage::Ready(_) => None,
            })
            .collect();
        let make = move |f: &Fetch<'_>| {
            let vs = f.stage(&vs)?;
            let ps = match &ps {
                Some(p) => Some(f.stage(p)?),
                None => None,
            };
            Some(Job::Pipeline {
                key: keys[usize::from(vs.writes_layer)],
                vs,
                ps,
                gs,
                tess,
                layout,
                colors,
                depth,
                dynamic_strides,
                slot: job_slot,
                path,
            })
        };
        let job = Job::Translating(Deferred {
            parts,
            requeued: false,
            make: Box::new(make),
            watch: watched.then(|| Arc::downgrade(&slot)),
            owner: None,
        });
        self.submit_with(dev, job, lane);
        slot
    }

    /// A draw whose pipeline is not built and has no job (`VMMATE_SKIP_DRAW=1`): build it on
    /// a worker, the draw is skipped meanwhile. None when a job for the key exists already
    /// or the pipeline cap is reached (the draw then builds it itself, as before).
    #[allow(
        clippy::too_many_arguments,
        reason = "the pipeline key's parts, as Job::Pipeline holds them"
    )]
    pub(crate) fn submit_draw(
        &mut self,
        dev: &Device,
        key: Key,
        vs: Arc<Shader>,
        ps: Option<Arc<Shader>>,
        gs: Option<Arc<Shader>>,
        tess: Option<(Arc<Shader>, Arc<Shader>)>,
        layout: Option<Arc<InputLayout>>,
        colors: [Option<PixelFormat>; COLOR_SLOTS],
        depth: Option<PixelFormat>,
        dynamic_strides: bool,
    ) -> Option<Arc<Slot>> {
        if self.submitted.len() >= self.caps.0 || !self.submitted.insert(key) {
            return None;
        }
        let slot = Arc::new(Slot::new());
        self.counters.draw_jobs.fetch_add(1, Ordering::Relaxed);
        self.submit_with(
            dev,
            Job::Pipeline {
                key,
                vs,
                ps,
                gs,
                tess,
                layout,
                colors,
                depth,
                dynamic_strides,
                slot: slot.clone(),
                path: crate::pipeline::Path::Worker,
            },
            Lane::Urgent,
        );
        Some(slot)
    }

    /// The app's hint (protocol 1.10 PrewarmCompute): build compute shader `s`'s pipeline
    /// on a worker (a dispatch that needs it meanwhile waits for that build: `Shader`
    /// builds it once). False: no job was queued (its pipeline started already, it has a job, or
    /// the cap is reached).
    pub(crate) fn hint_compute(&mut self, dev: &Device, c: &Created) -> bool {
        let index = c.handle().index;
        if c.stage() != ShaderStage::Compute
            || c.try_get().is_some_and(|s| s.compute_started())
            || self.hinted.contains(&index)
        {
            return false;
        }
        if self.hinted.len() + self.computes.len() >= self.caps.1 {
            self.over_cap();
            return false;
        }
        self.hinted.insert(index);
        self.computes.remove(&c.handle().sref);
        self.counters.hints.fetch_add(1, Ordering::Relaxed);
        self.submit(dev, compute_job(c.clone()));
        true
    }

    /// The app created shader `c` (translated, or still translating on the xlate pool): jobs
    /// whose last missing part it was are submitted now, their worker waits for the
    /// translations; returns the pipeline slots to register (key -> slot) for the executor.
    pub(crate) fn shader_created(
        &mut self,
        dev: &Device,
        c: &Created,
        layout_id: &dyn Fn(&[Element]) -> Option<u64>,
        dynamic_strides: bool,
        out: &mut Vec<(Key, Arc<Slot>)>,
    ) {
        let sref = c.handle().sref;
        if c.stage() == ShaderStage::Compute && self.computes.remove(&sref) {
            self.hinted.insert(c.handle().index);
            self.submit(dev, compute_job(c.clone()));
            return;
        }
        if let Some(waiting) = self.by_shader.remove(&sref) {
            self.shaders.insert(sref, c.clone());
            self.satisfy(dev, &waiting, layout_id, dynamic_strides, out);
        }
        if self.create_on {
            self.submit_created(dev, c);
        }
    }

    /// The app created an input layout with these elements.
    pub(crate) fn layout_created(
        &mut self,
        dev: &Device,
        l: &Arc<InputLayout>,
        layout_id: &dyn Fn(&[Element]) -> Option<u64>,
        dynamic_strides: bool,
        out: &mut Vec<(Key, Arc<Slot>)>,
    ) {
        let Some(waiting) = self.by_layout.remove(&l.desc) else {
            return;
        };
        self.layouts.insert(Arc::new(l.desc.clone()), l.clone());
        self.satisfy(dev, &waiting, layout_id, dynamic_strides, out);
    }

    fn satisfy(
        &mut self,
        dev: &Device,
        waiting: &[u32],
        layout_id: &dyn Fn(&[Element]) -> Option<u64>,
        dynamic_strides: bool,
        out: &mut Vec<(Key, Arc<Slot>)>,
    ) {
        for &i in waiting {
            let Some(p) = self.pending.get_mut(i as usize) else {
                continue;
            };
            p.missing = p.missing.saturating_sub(1);
            if p.missing != 0 {
                continue;
            }
            let p = &self.pending[i as usize];
            let get = |r: &ShaderRef, stage: ShaderStage| {
                self.shaders.get(r).filter(|c| c.stage() == stage).cloned()
            };
            let Some(vs) = get(&p.vs, ShaderStage::Vertex) else {
                continue;
            };
            let ps = match &p.ps {
                None => None,
                Some(r) => match get(r, ShaderStage::Pixel) {
                    Some(s) => Some(s),
                    None => continue,
                },
            };
            let gs = match &p.gs {
                None => None,
                Some(r) => match get(r, ShaderStage::Geometry) {
                    Some(s) => Some(s),
                    None => continue,
                },
            };
            let tess = match &p.tess {
                None => None,
                Some((h, d)) => match (get(h, ShaderStage::Hull), get(d, ShaderStage::Domain)) {
                    (Some(h), Some(d)) => Some((h, d)),
                    _ => continue,
                },
            };
            let (layout, lid) = match &p.layout {
                None => (None, 0),
                Some(desc) => match (self.layouts.get(desc), layout_id(desc)) {
                    (Some(l), Some(id)) => (Some(l.clone()), id),
                    _ => continue,
                },
            };
            let r = &p.rest;
            let key = Key {
                vs: vs.handle().index,
                ps: ps.as_ref().map_or(u32::MAX, |c| c.handle().index),
                layout: lid,
                // with dynamic strides the live key's strides are all zero
                strides: if dynamic_strides {
                    [0; VERTEX_SLOTS]
                } else {
                    r.strides
                },
                colors: r.colors.map(|f| f.map_or(0, |f| f as u16)),
                depth: r.depth.map_or(0, |f| f as u16),
                blend: r.blend,
                points: r.points,
                zbias: r.zbias,
                samples: r.samples,
                sample_mask: r.sample_mask,
                layer_class: r.layer_class,
                gs: gs.as_ref().map_or(u32::MAX, |c| c.handle().index),
                gs_topology: r.gs_topology,
                tess: tess.as_ref().map_or((u32::MAX, u32::MAX), |(h, d)| {
                    (h.handle().index, d.handle().index)
                }),
            };
            if !self.submitted.insert(key) {
                continue;
            }
            let slot = Arc::new(Slot::new());
            out.push((key, slot.clone()));
            let (colors, depth) = (r.colors, r.depth);
            // submitted now, whether or not every stage is translated yet (the key needs only
            // the indices): the worker waits for the translations, so the build never waits for
            // the executor's next command
            let parts = std::iter::once(vs.clone())
                .chain(ps.clone())
                .chain(gs.clone())
                .chain(tess.clone().into_iter().flat_map(|(h, d)| [h, d]))
                .collect();
            let job = deferred(parts, move |f| {
                Some(Job::Pipeline {
                    key,
                    vs: f.get(&vs)?,
                    ps: f.get_opt(&ps)?,
                    gs: f.get_opt(&gs)?,
                    tess: match &tess {
                        Some((h, d)) => Some((f.get(h)?, f.get(d)?)),
                        None => None,
                    },
                    layout,
                    colors,
                    depth,
                    dynamic_strides,
                    slot,
                    path: crate::pipeline::Path::Worker,
                })
            });
            self.submit(dev, job);
        }
    }
}

impl Drop for Prewarm {
    fn drop(&mut self) {
        // Workers finish the job in hand, then drop whatever is still queued and stop.
        self.cancel.store(true, Ordering::Release);
        if let Some(q) = self.jobs.take() {
            q.close();
        }
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// The workers' queue: jobs a skipped draw waits for first, then the lookahead's (the draws queued
/// in the ring, compile-lookahead.md), then the seed's and the hints' in
/// order (eng review d3d-zs item 3: draw jobs no longer queue behind a seed burst), then
/// create-time compiles, which only run when nothing the app is known to need is waiting.
struct JobQueue<J = Job> {
    q: Mutex<Queued<J>>,
    cv: std::sync::Condvar,
    /// Jobs pushed and not yet finished (queued or in a worker's hands; `Finished`).
    outstanding: std::sync::atomic::AtomicUsize,
    /// Notified (under `q`) when `outstanding` drops to 0 ([`JobQueue::wait_idle`]).
    idle_cv: std::sync::Condvar,
    /// The executor's start-up phase (`Prewarm::end_startup`): the workers' QoS class and
    /// which of them take create-time compiles.
    startup: std::sync::atomic::AtomicBool,
    /// Lookahead jobs pushed and not yet finished: while there is one every worker takes the
    /// default QoS class at its next job ([`JobQueue::raised`]), since a lookahead build may wait
    /// on a library another worker compiles and a worker's wait boosts nobody.
    ahead: std::sync::atomic::AtomicUsize,
    /// Library-lane jobs pushed and not yet finished (`VMMATE_COLD_COMPILE=1`): in the cold phase
    /// they raise the workers' class as lookahead jobs do.
    libs: std::sync::atomic::AtomicUsize,
    /// Library-lane jobs in a worker's hands now.
    lib_running: std::sync::atomic::AtomicUsize,
    /// The executor's cold phase (`Prewarm::end_cold`): library jobs go to wide workers before
    /// seeds and raise the class while it lasts; after it they come after seeds, never on a wide
    /// worker, at the workers' own class.
    cold_phase: std::sync::atomic::AtomicBool,
    /// Urgent or lookahead jobs pushed while no worker was waiting in `pop` and at least one ran a
    /// library job (`coldcompile::Totals::busy_lib`: an upper bound on those that waited
    /// behind a library compile).
    busy_lib: AtomicU64,
    /// Workers past [`max_workers`] ([`wide_workers`]): they take only urgent, lookahead and library
    /// jobs and wait on `wide_cv`, so a seed's or a hint's job never wakes one.
    wide: std::sync::atomic::AtomicUsize,
    wide_cv: std::sync::Condvar,
    /// The MSL of shaders a library batch served (`VMMATE_LIB_BATCH=1`), collected while the cold
    /// phase lasts and queued at its end as idle-lane single compiles (`Job::Backfill`): None once
    /// it ended, when a batch that finishes later queues its own.
    backfill: Mutex<Option<Vec<String>>>,
}

/// How a popped library-lane job ended (`Counters::lib_*`): built or skipped when the worker says
/// so, put back when requeued, dropped on every other way out of the loop. None off the lane.
struct LibOutcome<'a> {
    c: Option<&'a Counters>,
}

impl LibOutcome<'_> {
    fn ended(&mut self, counter: &AtomicU64) {
        if self.c.take().is_some() {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn requeued(&mut self) {
        self.c = None;
    }
}

impl Drop for LibOutcome<'_> {
    fn drop(&mut self) {
        if let Some(c) = self.c {
            c.lib_dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// A popped job finished (whichever way the worker's loop leaves it).
/// A worker's job ended: `outstanding` drops, and at 0 [`JobQueue::wait_idle`] wakes. Its
/// counters are bumped before the guard drops, so a waiter reads them complete.
struct Finished<'a, J>(&'a JobQueue<J>);

impl<J> Drop for Finished<'_, J> {
    fn drop(&mut self) {
        let q = self.0;
        if q.outstanding.fetch_sub(1, Ordering::AcqRel) == 1
            && let Ok(_g) = q.q.lock()
        {
            q.idle_cv.notify_all();
        }
    }
}

struct Done<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for Done<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Queued<J> {
    urgent: std::collections::VecDeque<J>,
    ahead: std::collections::VecDeque<J>,
    lib: std::collections::VecDeque<J>,
    normal: std::collections::VecDeque<J>,
    idle: std::collections::VecDeque<J>,
    closed: bool,
    /// Workers waiting in `pop` for a job.
    waiting: usize,
}

impl<J> Default for JobQueue<J> {
    fn default() -> Self {
        JobQueue {
            q: Mutex::new(Queued {
                urgent: Default::default(),
                ahead: Default::default(),
                lib: Default::default(),
                normal: Default::default(),
                idle: Default::default(),
                closed: false,
                waiting: 0,
            }),
            cv: std::sync::Condvar::new(),
            outstanding: std::sync::atomic::AtomicUsize::new(0),
            idle_cv: std::sync::Condvar::new(),
            startup: std::sync::atomic::AtomicBool::new(false),
            ahead: std::sync::atomic::AtomicUsize::new(0),
            libs: std::sync::atomic::AtomicUsize::new(0),
            lib_running: std::sync::atomic::AtomicUsize::new(0),
            cold_phase: std::sync::atomic::AtomicBool::new(true),
            busy_lib: AtomicU64::new(0),
            wide: std::sync::atomic::AtomicUsize::new(0),
            wide_cv: std::sync::Condvar::new(),
            backfill: Mutex::new(Some(Vec::new())),
        }
    }
}

/// Which lane of the queue a job goes in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lane {
    Urgent,
    Ahead,
    Lib,
    Normal,
    Idle,
}

impl<J> JobQueue<J> {
    fn push(&self, job: J, lane: Lane) {
        if let Ok(mut g) = self.q.lock() {
            self.outstanding.fetch_add(1, Ordering::AcqRel);
            if matches!(lane, Lane::Urgent | Lane::Ahead)
                && g.waiting == 0
                && self.lib_running.load(Ordering::Relaxed) != 0
            {
                self.busy_lib.fetch_add(1, Ordering::Relaxed);
            }
            match lane {
                Lane::Urgent => g.urgent.push_back(job),
                Lane::Ahead => {
                    self.ahead.fetch_add(1, Ordering::AcqRel);
                    g.ahead.push_back(job);
                }
                Lane::Lib => {
                    self.libs.fetch_add(1, Ordering::AcqRel);
                    g.lib.push_back(job);
                }
                Lane::Normal => g.normal.push_back(job),
                Lane::Idle => g.idle.push_back(job),
            }
            // an idle or library job may wake the one worker that cannot take it
            if matches!(lane, Lane::Idle | Lane::Lib) {
                self.cv.notify_all();
            } else {
                self.cv.notify_one();
            }
            let wide_takes = match lane {
                Lane::Urgent | Lane::Ahead => true,
                Lane::Lib => self.cold_phase.load(Ordering::Relaxed),
                _ => false,
            };
            if wide_takes && self.wide.load(Ordering::Relaxed) != 0 {
                self.wide_cv.notify_one();
            }
        }
    }

    /// The next job and its lane, None once closed (what is still queued is dropped by `close`).
    /// `idle`: this worker may take create-time compiles; the first worker never does, so one
    /// is always free within a compile for what a draw waits on. `wide`: a worker past
    /// [`max_workers`], which takes only urgent and lookahead jobs, and library jobs in the cold
    /// phase. A worker that takes idle-lane jobs takes library jobs too (the tests' form of
    /// [`pop_for`](Self::pop_for)).
    #[cfg(test)]
    fn pop(&self, idle: bool, wide: bool) -> Option<(J, Lane)> {
        self.pop_for(idle, wide, idle)
    }

    /// [`pop`](Self::pop) for a worker that may take library jobs (`lib`: every worker but the
    /// first, so one is always free within a compile for what a draw waits on). In the cold phase
    /// library jobs come before seeds and hints and wide workers take them; after it they come
    /// after seeds and hints and only workers of the old cap take them.
    fn pop_for(&self, idle: bool, wide: bool, lib: bool) -> Option<(J, Lane)> {
        let mut g = self.q.lock().ok()?;
        loop {
            if g.closed {
                return None;
            }
            if let Some(j) = g.urgent.pop_front() {
                return Some((j, Lane::Urgent));
            }
            if let Some(j) = g.ahead.pop_front() {
                return Some((j, Lane::Ahead));
            }
            let phase = self.cold_phase.load(Ordering::Relaxed);
            if lib
                && phase
                && let Some(j) = g.lib.pop_front()
            {
                self.lib_running.fetch_add(1, Ordering::AcqRel);
                return Some((j, Lane::Lib));
            }
            if !wide && let Some(j) = g.normal.pop_front() {
                return Some((j, Lane::Normal));
            }
            if lib
                && !phase
                && !wide
                && let Some(j) = g.lib.pop_front()
            {
                self.lib_running.fetch_add(1, Ordering::AcqRel);
                return Some((j, Lane::Lib));
            }
            if idle
                && !wide
                && let Some(j) = g.idle.pop_front()
            {
                return Some((j, Lane::Idle));
            }
            g.waiting += 1;
            g = match wide {
                true => self.wide_cv.wait(g).ok()?,
                false => self.cv.wait(g).ok()?,
            };
            g.waiting -= 1;
        }
    }

    /// Blocks until no job is queued or in a worker's hands (false after `limit`).
    fn wait_idle(&self, limit: std::time::Duration) -> bool {
        let end = std::time::Instant::now() + limit;
        let Ok(mut g) = self.q.lock() else {
            return false;
        };
        while self.outstanding.load(Ordering::Acquire) != 0 {
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            g = match self.idle_cv.wait_timeout(g, left) {
                Ok((g, _)) => g,
                Err(_) => return false,
            };
        }
        true
    }

    fn close(&self) {
        if let Ok(mut g) = self.q.lock() {
            let dropped =
                g.urgent.len() + g.ahead.len() + g.lib.len() + g.normal.len() + g.idle.len();
            self.outstanding.fetch_sub(dropped, Ordering::AcqRel);
            self.idle_cv.notify_all();
            self.ahead.fetch_sub(g.ahead.len(), Ordering::AcqRel);
            self.libs.fetch_sub(g.lib.len(), Ordering::AcqRel);
            g.closed = true;
            g.urgent.clear();
            g.ahead.clear();
            g.lib.clear();
            g.normal.clear();
            g.idle.clear();
        }
        self.cv.notify_all();
        self.wide_cv.notify_all();
    }

    /// A job popped from `lane` gives its lookahead or library count back when the returned guard
    /// drops (whichever way the worker's loop leaves the job); None for the other lanes.
    fn ahead_done(&self, lane: Lane) -> Option<Done<'_>> {
        match lane {
            Lane::Ahead => Some(Done(&self.ahead)),
            Lane::Lib => Some(Done(&self.libs)),
            _ => None,
        }
    }

    /// A popped library job stopped running when the returned guard drops; None for other lanes.
    fn lib_ran(&self, lane: Lane) -> Option<Done<'_>> {
        (lane == Lane::Lib).then(|| Done(&self.lib_running))
    }

    /// Takes up to `max` library-lane jobs that `keep` accepts from the first `scan` queued, in
    /// order, for a library batch. Their counts stay as they are: the taker either finishes each
    /// like a popped job or gives it back with [`put_back_libs`](Self::put_back_libs).
    fn take_libs(&self, scan: usize, max: usize, keep: impl Fn(&J) -> bool) -> Vec<J> {
        let mut out = Vec::new();
        let Ok(mut g) = self.q.lock() else {
            return out;
        };
        let (mut i, mut seen) = (0, 0);
        while i < g.lib.len() && seen < scan && out.len() < max {
            seen += 1;
            if keep(&g.lib[i]) {
                out.extend(g.lib.remove(i));
            } else {
                i += 1;
            }
        }
        out
    }

    /// Puts jobs [`take_libs`](Self::take_libs) took back at the front of the library lane, in
    /// order; once the queue is closed they are dropped and their counts given back, as `close`
    /// does for what it finds queued.
    fn put_back_libs(&self, jobs: Vec<J>) {
        if jobs.is_empty() {
            return;
        }
        let mut g = self.q.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed {
            drop(g);
            let n = jobs.len();
            drop(jobs);
            self.libs.fetch_sub(n, Ordering::AcqRel);
            if self.outstanding.fetch_sub(n, Ordering::AcqRel) == n {
                let _g = self.q.lock();
                self.idle_cv.notify_all();
            }
            return;
        }
        for j in jobs.into_iter().rev() {
            g.lib.push_front(j);
        }
        self.cv.notify_all();
        if self.cold_phase.load(Ordering::Relaxed) && self.wide.load(Ordering::Relaxed) != 0 {
            self.wide_cv.notify_one();
        }
    }

    /// Queues single-shader compiles of `sources` (`Job::Backfill`): kept until the cold phase ends
    /// while it lasts, on the idle lane at once after it.
    fn backfill(&self, sources: Vec<String>, push: impl Fn(String)) {
        if sources.is_empty() {
            return;
        }
        let mut g = self.backfill.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_mut() {
            Some(held) => held.extend(sources),
            None => {
                drop(g);
                crate::shader::BATCH.queued(sources.len());
                sources.into_iter().for_each(push);
            }
        }
    }

    /// Whether the workers run at the default QoS class: the start-up phase, a lookahead job queued
    /// or building, or a library job queued or building in the cold phase.
    fn raised(&self) -> bool {
        self.startup.load(Ordering::Relaxed)
            || self.ahead.load(Ordering::Relaxed) != 0
            || (self.cold_phase.load(Ordering::Relaxed) && self.libs.load(Ordering::Relaxed) != 0)
    }
}

/// A library-lane job a batch leader took off the queue ([`gather`]): the same accounting as the
/// worker loop's guards for a popped job, released when the batch is done.
/// Fields drop in order: the outcome is counted before `outstanding` falls, as in the loop.
struct Taken<'a> {
    shader: Arc<Shader>,
    out: LibOutcome<'a>,
    _libs: Done<'a>,
    _done: Finished<'a, Job>,
}

/// More members for a library batch whose leader has compile class `class`
/// (`vmmate_gpucmd::libbatch`): vertex and pixel library-lane jobs among the first
/// [`libbatch::SCAN`] queued whose shader is translated, batchable and of that class. A job whose
/// shader the app destroyed is dropped (counted as dropped); every other job taken goes back to the
/// front of the lane in order.
fn gather<'a>(
    rx: &'a JobQueue,
    c: &'a Counters,
    queued: &std::sync::atomic::AtomicUsize,
    class: u8,
    lead_bytes: usize,
) -> (Vec<crate::shader::BatchMember>, Vec<Taken<'a>>) {
    use vmmate_gpucmd::libbatch;
    let batchable = |j: &Job| {
        let stage = match j {
            Job::Library(s) => s.stage,
            Job::Translating(d) if d.parts.len() == 1 && d.watch.is_none() => d.parts[0].stage(),
            _ => return false,
        };
        matches!(stage, ShaderStage::Vertex | ShaderStage::Pixel)
    };
    let room = libbatch::MAX_MEMBERS - 1;
    let jobs = rx.take_libs(libbatch::SCAN, room, batchable);
    let (mut members, mut taken, mut back) = (Vec::new(), Vec::new(), Vec::new());
    let mut bytes = lead_bytes;
    for job in jobs {
        let shader = match &job {
            Job::Library(s) => Some(s.clone()),
            Job::Translating(d) if released(d.owner.as_ref()) => None,
            Job::Translating(d) => match d.parts[0].try_get() {
                Some(s) if s.unsupported.is_none() => Some(s),
                _ => {
                    back.push(job);
                    continue;
                }
            },
            _ => {
                back.push(job);
                continue;
            }
        };
        let member = match shader.as_ref().map(|s| s.batch_claim(Some(class))) {
            // past the batch's size the claim is given back with the MSL (`BatchMember`'s drop)
            Some(Some(m)) if !libbatch::fit(bytes + m.source_len(), members.len() + 2) => {
                back.push(job);
                continue;
            }
            Some(None) => {
                back.push(job);
                continue;
            }
            m => m.flatten(),
        };
        queued.fetch_sub(1, Ordering::AcqRel);
        let Some(shader) = shader else {
            // a released shader's job ends here, counted as dropped by its `LibOutcome`
            drop((LibOutcome { c: Some(c) }, Done(&rx.libs), Finished(rx)));
            continue;
        };
        let t = Taken {
            shader,
            out: LibOutcome { c: Some(c) },
            _libs: Done(&rx.libs),
            _done: Finished(rx),
        };
        let Some(member) = member else {
            continue;
        };
        bytes += member.source_len();
        members.push(member);
        taken.push(t);
    }
    rx.put_back_libs(back);
    (members, taken)
}

/// `VMMATE_LIB_BATCH` (default off, `1` on; docs/designs/opt-launch-libbatch.md): library-lane
/// jobs in the cold phase compile small vertex and pixel shaders several to a library while
/// Metal's cache is cold for the app (`vmmate_gpucmd::libbatch`). Needs `VMMATE_COLD_COMPILE`.
pub(crate) fn lib_batch_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let v = vmmate_brand::var("VMMATE_LIB_BATCH").ok();
        let on = vmmate_gpucmd::libbatch::parse_switch(v.as_deref()).unwrap_or_else(|| {
            eprintln!("vmmate-gpu: VMMATE_LIB_BATCH={v:?} is not 0 or 1: off");
            false
        });
        cold_enabled() && on
    })
}

fn worker(
    rx: &JobQueue,
    dev: &Device,
    c: &Counters,
    cancel: &std::sync::atomic::AtomicBool,
    queued: &std::sync::atomic::AtomicUsize,
    n: usize,
    mtl4: Option<&crate::pipeline::Mtl4Pipes>,
) {
    let mut raised = rx.raised();
    // SAFETY: sets this thread's own QoS class. Utility (zero-stutter.md): no draw waits
    // for these builds unless it boosts the workers (`Boost`); the synchronous Metal compile
    // request carries the boosted class to MTLCompilerService. The default class while the
    // executor's start-up phase lasts (`VMMATE_STARTUP_COMPILE=1`, startup-compile.md) and while
    // lookahead jobs are queued or building (compile-lookahead.md).
    unsafe {
        libc::pthread_set_qos_class_self_np(class_for(raised, worker_qos()), 0);
    }
    let _member = WorkerGuard::enter();
    loop {
        let idle = takes_idle(n, startup_enabled(), rx.startup.load(Ordering::Relaxed));
        let Some((job, lane)) = rx.pop_for(idle, n >= max_workers(), n != 0) else {
            return;
        };
        let _done = Finished(rx);
        let _ahead = rx.ahead_done(lane);
        let _running = rx.lib_ran(lane);
        let mut out = LibOutcome {
            c: (lane == Lane::Lib).then_some(c),
        };
        if raised != rx.raised() {
            raised = !raised;
            // SAFETY: this thread's own QoS class, as above (a draw's boost overrides it).
            unsafe {
                libc::pthread_set_qos_class_self_np(class_for(raised, worker_qos()), 0);
            }
        }
        if lane != Lane::Idle {
            queued.fetch_sub(1, Ordering::AcqRel);
        }
        let job = match job {
            Job::Translating(d) if !cancel.load(Ordering::Acquire) => {
                // a lookahead build whose draw the executor passed before any worker took it, or a
                // create-time compile of a shader the app released (dropped: `LibOutcome`)
                if orphaned(d.watch.as_ref()) || released(d.owner.as_ref()) {
                    continue;
                }
                if !d.requeued && d.parts.iter().any(Created::translating_elsewhere) {
                    if lane != Lane::Idle {
                        let depth = queued.fetch_add(1, Ordering::AcqRel) + 1;
                        if vmmate_metal::timing::on() {
                            c.queue_max.fetch_max(depth as u64, Ordering::Relaxed);
                        }
                    }
                    rx.push(
                        Job::Translating(Deferred {
                            requeued: true,
                            ..d
                        }),
                        lane,
                    );
                    out.requeued();
                    continue;
                }
                let fetch = Fetch {
                    cancel,
                    timeouts: &c.translate_timeouts,
                };
                let owner = d.owner;
                match (d.make)(&fetch) {
                    // the app destroyed the shader while its translation was fetched
                    Some(_) if released(owner.as_ref()) => continue,
                    Some(j) => j,
                    None => continue,
                }
            }
            j => j,
        };
        if cancel.load(Ordering::Acquire) {
            continue; // drained without building
        }
        let _pool = vmmate_metal::Pool::new();
        let t = Instant::now();
        match job {
            Job::Pipeline {
                key,
                vs,
                ps,
                gs,
                tess,
                layout,
                colors,
                depth,
                dynamic_strides,
                slot,
                path,
            } => {
                use crate::pipeline::Path;
                let run = |path| {
                    crate::pipeline::build_prewarm(
                        dev,
                        &key,
                        &vs,
                        ps.as_deref(),
                        gs.as_deref(),
                        tess.as_ref().map(|(h, d)| (&**h, &**d)),
                        layout.as_deref(),
                        &colors,
                        depth,
                        dynamic_strides,
                        mtl4,
                        path,
                    )
                };
                if path == Path::Guess && mtl4.is_some() {
                    // the part's base outside the slot's claim: a draw that waits on the slot waits
                    // for a specialisation or a classic build, never for a base
                    let _ = run(Path::Base);
                }
                let built = slot.build_on_worker(|| {
                    run(match path {
                        Path::Guess => Path::Worker,
                        p => p,
                    })
                });
                if built.is_none() {
                    // a draw needed it before any worker took the job: it builds it itself
                    // (counted once for a raised slot's two jobs, and not when one of them built it)
                    if slot.taken_over_by_draw() {
                        c.taken_over.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                }
                if path == Path::Guess {
                    c.guess_built.fetch_add(1, Ordering::Relaxed);
                }
                if path == Path::Base {
                    continue;
                }
            }
            Job::Compute(s) => {
                // Never waits: the first worker keeps taking urgent jobs while an idle-lane
                // worker or a dispatch builds this pipeline, and whoever needs it waits itself.
                if !s.compute_on_worker(dev) {
                    c.taken_over.fetch_add(1, Ordering::Relaxed);
                    out.ended(&c.lib_skipped);
                    continue;
                }
                out.ended(&c.lib_built);
            }
            Job::Library(s) => {
                let lead = (lib_batch_enabled()
                    && rx.cold_phase.load(Ordering::Relaxed)
                    && crate::shader::batch_lead())
                .then(|| s.batch_claim(None))
                .flatten();
                let Some(lead) = lead else {
                    out.ended(match s.compile_on_worker(dev) {
                        true => &c.lib_built,
                        false => &c.lib_skipped,
                    });
                    continue;
                };
                let (class, bytes) = (lead.class, lead.source_len());
                let (mut members, taken) = gather(rx, c, queued, class, bytes);
                members.insert(0, lead);
                let (served, built) = crate::shader::compile_batch(dev, members);
                rx.backfill(served, |s| rx.push(Job::Backfill(s), Lane::Idle));
                // a member the batch did not build is queued again: it compiles alone, in parallel
                // with the others on the workers (`Shader::batch_claim` refuses it from now on)
                let again = |s: Arc<Shader>| {
                    queued.fetch_add(1, Ordering::AcqRel);
                    rx.push(Job::Library(s), Lane::Lib);
                };
                let mut built = built.into_iter();
                match built.next() {
                    Some(false) => {
                        out.requeued();
                        again(s);
                    }
                    _ => out.ended(&c.lib_built),
                }
                for (mut t, ok) in taken.into_iter().zip(built) {
                    if ok {
                        t.out.ended(&c.lib_built);
                    } else {
                        t.out.requeued();
                        again(t.shader);
                    }
                }
                continue;
            }
            Job::Backfill(source) => {
                let _ = dev.compile(&source);
                if crate::shader::BATCH.ran_backfill() {
                    eprintln!("{}", crate::shader::batch_line());
                }
                continue;
            }
            Job::Function(s) => {
                let _ = s.function(dev);
                c.create_built.fetch_add(1, Ordering::Relaxed);
                c.create_us
                    .fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
                continue;
            }
            // (resolved above: a made job is never another `Translating`)
            Job::Translating(_) => continue,
            Job::Pso12 { inputs, entry } => {
                let crate::d12n::reg::Obj12::Pso(p) = &*entry else {
                    continue;
                };
                // None: a list's wait never builds, so only another job could hold the claim
                let mut inputs = inputs;
                let build = || match inputs.resolve(crate::d12n::pso::SHADER_WAIT) {
                    Err(e) => Err(e),
                    Ok(()) => crate::d12n::pso::build_pso12(dev, &inputs),
                };
                if p.slot.build_on_worker(build).is_none() {
                    continue;
                }
            }
        }
        c.build_us
            .fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
        c.built.fetch_add(1, Ordering::Relaxed);
    }
}

/// Recording and prewarm for one executor, from the environment.
pub(crate) fn from_env(
    dev: &Device,
    mtl4: Option<Arc<crate::pipeline::Mtl4Pipes>>,
) -> (Option<Recorder>, Option<Prewarm>) {
    let Some(dir) = dir_from_env() else {
        return (None, None);
    };
    let rec = Recorder::new(&dir);
    let pre = prewarm_on().then(|| load_seed(&dir.join(SEED))).flatten();
    (Some(rec), pre.map(|m| Prewarm::new(dev, &m, mtl4)))
}

/// Reads and validates a seed manifest (None: absent, too large or invalid).
pub(crate) fn load_seed(path: &Path) -> Option<Manifest> {
    use std::io::Read;
    let f = std::fs::File::open(path).ok()?;
    let m = f.metadata().ok()?;
    if !m.is_file() || m.len() > manifest::MAX_BYTES as u64 {
        return None;
    }
    let mut bytes = Vec::with_capacity(m.len() as usize);
    f.take(manifest::MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    match Manifest::parse(&bytes) {
        Ok(m) => Some(m),
        Err(e) => {
            eprintln!(
                "vmmate-gpu: pipeline manifest {} ignored: {e}",
                path.display()
            );
            None
        }
    }
}

/// For tests: a prewarm from a manifest.
pub(crate) fn with_seed(
    dev: &Device,
    seed: &Manifest,
    mtl4: Option<Arc<crate::pipeline::Mtl4Pipes>>,
) -> Prewarm {
    Prewarm::new(dev, seed, mtl4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_slot_waits_with_a_budget_and_builds_once() {
        // nothing building: a budgeted wait gives up, never builds
        let s = Arc::new(BuildSlot::<u32>::new());
        let t = Instant::now();
        assert_eq!(s.wait_for(Duration::from_millis(2)), None);
        assert!(t.elapsed() >= Duration::from_millis(2));
        assert_eq!(s.wait_for(Duration::ZERO), None);
        // a worker's build wakes the waiter before its budget ends
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let w = {
            let s = s.clone();
            std::thread::spawn(move || {
                *s.build_on_worker(|| {
                    go_rx.recv().unwrap();
                    7
                })
                .unwrap()
            })
        };
        // the worker has claimed it before it blocks in the build
        let t = Instant::now();
        while !s.claimed.load(Ordering::Acquire) {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::yield_now();
        }
        assert_eq!(s.wait_for(Duration::from_millis(1)), None, "still building");
        go_tx.send(()).unwrap();
        assert_eq!(s.wait_for(Duration::from_secs(5)), Some(&7));
        assert_eq!(w.join().unwrap(), 7);
        // ready: every path returns it, nothing builds again
        assert_eq!(*s.get_or_build(|| unreachable!()), 7);
        assert!(s.build_on_worker(|| unreachable!()).is_none());
        // a draw takes over a job no worker started: the worker then finds it built
        let s = BuildSlot::<u32>::new();
        assert_eq!(*s.get_or_build(|| 3), 3);
        assert!(s.build_on_worker(|| unreachable!()).is_none());
    }

    /// A set of this test's own: parallel tests' waits do not touch it.
    fn own_set() -> &'static WorkerSet {
        Box::leak(Box::new(WorkerSet::new()))
    }

    /// The override held on `thread` (panics if it is not registered).
    fn over_of(set: &WorkerSet, thread: usize) -> usize {
        let s = set.lock();
        s.workers.iter().find(|e| e.thread == thread).unwrap().over
    }

    /// A worker thread in `set`: reports its pthread id, ends when the sender drops or sends.
    fn worker_in(
        set: &'static WorkerSet,
    ) -> (
        std::thread::JoinHandle<()>,
        usize,
        std::sync::mpsc::Sender<()>,
    ) {
        let (id_tx, id_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let w = std::thread::spawn(move || {
            let _member = set.enter();
            // SAFETY: pthread_self has no preconditions.
            id_tx
                .send(unsafe { libc::pthread_self() } as usize)
                .unwrap();
            let _ = go_rx.recv();
        });
        let id = id_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        (w, id, go_tx)
    }

    fn join_within(w: std::thread::JoinHandle<()>, what: &str) {
        let t = Instant::now();
        while !w.is_finished() {
            assert!(t.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::yield_now();
        }
        w.join().unwrap();
    }

    #[test]
    fn a_draw_waiting_on_a_worker_boosts_it() {
        let s = Arc::new(BuildSlot::<u32>::new());
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (in_tx, in_rx) = std::sync::mpsc::channel::<usize>();
        let w = {
            let s = s.clone();
            std::thread::spawn(move || {
                // SAFETY: this thread's own QoS class
                unsafe {
                    libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
                }
                let _member = WorkerGuard::enter();
                *s.build_on_worker(|| {
                    // SAFETY: pthread_self has no preconditions.
                    in_tx
                        .send(unsafe { libc::pthread_self() } as usize)
                        .unwrap();
                    go_rx.recv().unwrap();
                    5
                })
                .unwrap()
            })
        };
        let worker = in_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let waiter = {
            let s = s.clone();
            std::thread::spawn(move || *s.get_or_build(|| unreachable!("the worker builds it")))
        };
        // this waiter's own boost, not a parallel test's (BOOSTS is process-wide)
        let id = waiter.thread().id();
        let t = Instant::now();
        while !BOOSTED.lock().unwrap().contains(&id) {
            assert!(t.elapsed() < Duration::from_secs(5), "no boost");
            std::thread::yield_now();
        }
        // its wait is still in progress (the worker is held), so the override is in place
        assert_ne!(
            over_of(&WORKER_SET, worker),
            0,
            "the worker has no override"
        );
        go_tx.send(()).unwrap();
        assert_eq!(waiter.join().unwrap(), 5);
        assert_eq!(w.join().unwrap(), 5);
    }

    #[test]
    fn a_worker_waiting_on_a_worker_boosts_nobody_and_gets_the_value() {
        let s = Arc::new(BuildSlot::<u32>::new());
        assert!(s.try_claim());
        let waiter = {
            let s = s.clone();
            std::thread::spawn(move || {
                let _member = WorkerGuard::enter();
                assert!(Boost::workers().0.is_none());
                *s.get_or_build(|| unreachable!("claimed"))
            })
        };
        std::thread::sleep(Duration::from_millis(5));
        let _ = s.build_claimed(|| 9);
        assert_eq!(waiter.join().unwrap(), 9);
    }

    #[test]
    fn the_last_wait_ends_the_overrides_and_a_later_one_starts_them_again() {
        let set = own_set();
        let (w, id, go) = worker_in(set);
        assert_eq!(over_of(set, id), 0);
        let (first, second) = (set.boost(), set.boost());
        assert_ne!(over_of(set, id), 0);
        drop(first);
        assert_ne!(over_of(set, id), 0, "a wait is still in progress");
        drop(second);
        assert_eq!(over_of(set, id), 0);
        let third = set.boost();
        assert_ne!(over_of(set, id), 0);
        drop(third);
        go.send(()).unwrap();
        w.join().unwrap();
        assert!(set.lock().workers.is_empty());
    }

    #[test]
    fn a_worker_started_during_a_wait_is_raised_with_the_others() {
        let set = own_set();
        let boost = set.boost();
        let (w, id, go) = worker_in(set);
        assert_ne!(over_of(set, id), 0);
        drop(boost);
        assert_eq!(over_of(set, id), 0);
        go.send(()).unwrap();
        w.join().unwrap();
    }

    #[test]
    fn a_worker_ending_during_a_wait_does_not_wait_for_it() {
        let set = own_set();
        let (w, id, go) = worker_in(set);
        let boost = set.boost();
        assert_ne!(over_of(set, id), 0);
        go.send(()).unwrap();
        // ends while the wait goes on (an executor's teardown never stalls on another's wait)
        join_within(w, "the worker waited for the boost");
        assert!(set.lock().workers.is_empty());
        drop(boost);
        assert_eq!(set.lock().waits, 0);
    }

    #[test]
    fn a_failed_build_gives_its_claim_to_the_next_thread() {
        let s = Arc::new(BuildSlot::<u32>::new());
        let (in_tx, in_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let dying = {
            let s = s.clone();
            std::thread::spawn(move || {
                s.get_or_build(|| {
                    in_tx.send(()).unwrap();
                    go_rx.recv().unwrap();
                    panic!("build failed");
                });
            })
        };
        in_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let waiter = {
            let s = s.clone();
            std::thread::spawn(move || *s.get_or_build(|| 11))
        };
        std::thread::sleep(Duration::from_millis(5));
        go_tx.send(()).unwrap();
        assert!(dying.join().is_err());
        assert_eq!(waiter.join().unwrap(), 11);
    }

    #[test]
    fn queue_lanes_run_in_order_and_the_first_worker_takes_no_idle_job() {
        let q = JobQueue::<u8>::default();
        q.push(0, Lane::Idle);
        q.push(1, Lane::Normal);
        q.push(2, Lane::Urgent);
        assert_eq!(q.pop(false, false).unwrap().1, Lane::Urgent);
        assert_eq!(q.pop(false, false).unwrap().1, Lane::Normal);
        // the first worker waits while only an idle job is left; another worker takes it
        let q = Arc::new(q);
        let first = {
            let q = q.clone();
            std::thread::spawn(move || q.pop(false, false).is_none())
        };
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(q.pop(true, false).unwrap().1, Lane::Idle);
        assert!(!first.is_finished());
        q.close();
        assert!(first.join().unwrap());
    }

    #[test]
    fn lookahead_jobs_run_after_a_skipped_draws_and_before_the_seeds() {
        let q = JobQueue::<u8>::default();
        q.push(0, Lane::Idle);
        q.push(1, Lane::Normal);
        q.push(2, Lane::Ahead);
        q.push(3, Lane::Ahead);
        q.push(4, Lane::Urgent);
        let order: Vec<(u8, Lane)> = (0..5).map(|_| q.pop(true, false).unwrap()).collect();
        assert_eq!(
            order,
            [
                (4, Lane::Urgent),
                (2, Lane::Ahead),
                (3, Lane::Ahead),
                (1, Lane::Normal),
                (0, Lane::Idle)
            ],
            "ring order inside the lane"
        );
    }

    #[test]
    fn library_jobs_run_after_lookahead_jobs_and_before_the_seeds() {
        let q = JobQueue::<u8>::default();
        q.push(0, Lane::Idle);
        q.push(1, Lane::Normal);
        q.push(2, Lane::Lib);
        q.push(3, Lane::Ahead);
        q.push(4, Lane::Lib);
        q.push(5, Lane::Urgent);
        // worker 0 never takes them: it stays free for what a draw waits on
        assert_eq!(q.pop_for(false, false, false).unwrap(), (5, Lane::Urgent));
        assert_eq!(q.pop_for(false, false, false).unwrap(), (3, Lane::Ahead));
        assert_eq!(q.pop_for(false, false, false).unwrap(), (1, Lane::Normal));
        q.push(1, Lane::Normal);
        let order: Vec<(u8, Lane)> = (0..4).map(|_| q.pop(true, false).unwrap()).collect();
        assert_eq!(
            order,
            [
                (2, Lane::Lib),
                (4, Lane::Lib),
                (1, Lane::Normal),
                (0, Lane::Idle)
            ],
            "create order inside the lane, before the seeds in the cold phase"
        );
        assert_eq!(q.lib_running.load(Ordering::Acquire), 2);
    }

    #[test]
    fn a_batch_takes_library_jobs_in_order_and_puts_the_rest_back_in_front() {
        let q = JobQueue::<u8>::default();
        for j in 1..=6 {
            q.push(j, Lane::Lib);
        }
        q.push(9, Lane::Normal);
        let even = |j: &u8| j.is_multiple_of(2);
        // the scan stops after 5 queued jobs, so 6 is not seen
        assert_eq!(q.take_libs(5, 8, even), vec![2, 4]);
        assert_eq!(q.take_libs(8, 1, |_| true), vec![1]);
        // counts unchanged by a take: the taker finishes or gives back each job
        assert_eq!(q.outstanding.load(Ordering::Acquire), 7);
        assert_eq!(q.libs.load(Ordering::Acquire), 6);
        q.put_back_libs(vec![1, 4]);
        let order: Vec<u8> = (0..4).map(|_| q.pop(true, false).unwrap().0).collect();
        assert_eq!(order, vec![1, 4, 3, 5], "given back in front, in order");
        // given back to a closed queue: dropped, counts returned
        q.close();
        let left = q.outstanding.load(Ordering::Acquire);
        q.put_back_libs(vec![2]);
        assert_eq!(q.outstanding.load(Ordering::Acquire), left - 1);
    }

    #[test]
    fn backfill_waits_for_the_end_of_the_cold_phase_then_goes_straight_to_the_idle_lane() {
        let q = JobQueue::<u8>::default();
        let pushed = std::cell::RefCell::new(Vec::new());
        q.backfill(vec!["a".into(), "b".into()], |s| {
            pushed.borrow_mut().push(s)
        });
        assert!(pushed.borrow().is_empty(), "held during the cold phase");
        let held = q.backfill.lock().unwrap().take().unwrap();
        assert_eq!(held, vec!["a".to_string(), "b".to_string()]);
        q.backfill(vec!["c".into()], |s| pushed.borrow_mut().push(s));
        assert_eq!(*pushed.borrow(), vec!["c".to_string()], "after it, at once");
        q.backfill(Vec::new(), |_| panic!("nothing to queue"));
    }

    #[test]
    fn after_the_cold_phase_library_jobs_wait_behind_seeds_on_the_old_cap_at_utility() {
        let utility = libc::qos_class_t::QOS_CLASS_UTILITY;
        let q = Arc::new(JobQueue::<u8>::default());
        q.cold_phase.store(false, Ordering::Relaxed);
        q.push(1, Lane::Lib);
        q.push(2, Lane::Normal);
        assert_eq!(
            class_for(q.raised(), utility) as u32,
            utility as u32,
            "library jobs raise nobody after the phase"
        );
        assert_eq!(
            q.pop(true, false).unwrap(),
            (2, Lane::Normal),
            "seeds first"
        );
        q.push(4, Lane::Urgent);
        assert_eq!(
            q.pop_for(false, false, false).unwrap(),
            (4, Lane::Urgent),
            "worker 0 never takes it"
        );
        // a wide worker does not take it and is not woken for it
        q.wide.fetch_add(1, Ordering::Relaxed);
        let wide = {
            let q = q.clone();
            std::thread::spawn(move || q.pop(true, true))
        };
        q.push(3, Lane::Lib);
        assert_eq!(q.pop(true, false).unwrap(), (1, Lane::Lib));
        assert_eq!(q.pop(true, false).unwrap(), (3, Lane::Lib));
        q.push(5, Lane::Ahead);
        assert_eq!(wide.join().unwrap(), Some((5, Lane::Ahead)));
    }

    #[test]
    fn an_urgent_job_queued_while_every_worker_is_busy_with_a_library_counts_busy_lib() {
        let q = JobQueue::<u8>::default();
        q.push(1, Lane::Urgent);
        assert_eq!(q.busy_lib.load(Ordering::Relaxed), 0, "no library running");
        q.push(2, Lane::Lib);
        let (_, lane) = q.pop(true, false).unwrap();
        assert_eq!(lane, Lane::Urgent);
        let (_, lane) = q.pop(true, false).unwrap();
        let running = q.lib_ran(lane);
        q.push(3, Lane::Ahead);
        assert_eq!(q.busy_lib.load(Ordering::Relaxed), 1, "nobody waiting");
        let _ = q.pop(true, false).unwrap();
        drop(running);
        q.push(4, Lane::Urgent);
        assert_eq!(
            q.busy_lib.load(Ordering::Relaxed),
            1,
            "the library job ended"
        );
    }

    #[test]
    fn a_create_time_job_whose_shader_the_app_released_is_dropped() {
        let live = Arc::new(());
        let owner = Arc::downgrade(&live);
        assert!(
            !released(Some(&owner)),
            "the executor's object entry holds it"
        );
        drop(live);
        assert!(released(Some(&owner)), "destroyed");
        assert!(
            !released(None),
            "other jobs, and jobs made from a clone, never"
        );
    }

    #[test]
    fn a_library_job_skips_a_slot_another_thread_is_building_without_waiting() {
        let slot = Arc::new(BuildSlot::<u32>::new());
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let (started, has_started) = std::sync::mpsc::channel::<()>();
        let builder = {
            let slot = slot.clone();
            std::thread::spawn(move || {
                *slot.get_or_build(|| {
                    started.send(()).unwrap();
                    wait.recv().unwrap();
                    7
                })
            })
        };
        has_started.recv().unwrap();
        let t = Instant::now();
        assert!(slot.build_on_worker(|| 8).is_none(), "claimed elsewhere");
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "returned without waiting"
        );
        go.send(()).unwrap();
        assert_eq!(builder.join().unwrap(), 7);
        assert_eq!(slot.get(), Some(&7));
    }

    #[test]
    fn a_wide_worker_takes_library_jobs_and_is_woken_for_them() {
        let q = Arc::new(JobQueue::<u8>::default());
        q.push(1, Lane::Normal);
        q.push(2, Lane::Lib);
        assert_eq!(q.pop(true, true).unwrap(), (2, Lane::Lib));
        q.wide.fetch_add(1, Ordering::Relaxed);
        let wide = {
            let q = q.clone();
            std::thread::spawn(move || q.pop(true, true))
        };
        assert_eq!(q.pop(true, false).unwrap(), (1, Lane::Normal));
        q.push(3, Lane::Lib);
        assert_eq!(wide.join().unwrap(), Some((3, Lane::Lib)));
    }

    #[test]
    fn every_worker_takes_the_default_class_while_library_jobs_are_outstanding() {
        let utility = libc::qos_class_t::QOS_CLASS_UTILITY;
        let default = libc::qos_class_t::QOS_CLASS_DEFAULT as u32;
        let class = |q: &JobQueue<u8>| class_for(q.raised(), utility) as u32;
        let q = JobQueue::<u8>::default();
        q.push(1, Lane::Lib);
        q.push(2, Lane::Lib);
        assert_eq!(class(&q), default, "queued");
        // each popped job ends as in `worker`: its `Finished` guard drops with its lane's
        let (_, lane) = q.pop(true, false).unwrap();
        let building = q.ahead_done(lane);
        assert!(building.is_some(), "a library job gives its count back");
        drop(building);
        drop(Finished(&q));
        assert_eq!(class(&q), default, "one still queued");
        let (_, lane) = q.pop(true, false).unwrap();
        drop(q.ahead_done(lane));
        drop(Finished(&q));
        assert_eq!(class(&q), utility as u32, "back at the next job");
        q.push(3, Lane::Lib);
        q.close();
        assert_eq!(q.libs.load(Ordering::Acquire), 0, "close drops them");
        assert_eq!(q.outstanding.load(Ordering::Acquire), 0);
        assert_eq!(class(&q), utility as u32);
    }

    #[test]
    fn a_wide_worker_takes_only_urgent_and_lookahead_jobs() {
        let q = Arc::new(JobQueue::<u8>::default());
        q.push(1, Lane::Normal);
        q.push(2, Lane::Idle);
        q.push(3, Lane::Ahead);
        q.push(4, Lane::Urgent);
        assert_eq!(q.pop(true, true).unwrap(), (4, Lane::Urgent));
        assert_eq!(q.pop(true, true).unwrap(), (3, Lane::Ahead));
        // a seed's or a hint's job and a create-time compile stay for the workers of the old cap
        q.wide.fetch_add(1, Ordering::Relaxed);
        let wide = {
            let q = q.clone();
            std::thread::spawn(move || q.pop(true, true))
        };
        assert_eq!(q.pop(true, false).unwrap(), (1, Lane::Normal));
        assert_eq!(q.pop(true, false).unwrap(), (2, Lane::Idle));
        q.push(5, Lane::Ahead);
        assert_eq!(
            wide.join().unwrap(),
            Some((5, Lane::Ahead)),
            "the wide worker waited for a job it may take"
        );
    }

    #[test]
    fn every_worker_takes_the_default_class_while_lookahead_jobs_are_outstanding() {
        let utility = libc::qos_class_t::QOS_CLASS_UTILITY;
        let default = libc::qos_class_t::QOS_CLASS_DEFAULT as u32;
        let class = |q: &JobQueue<u8>| class_for(q.raised(), utility) as u32;
        let q = JobQueue::<u8>::default();
        q.push(1, Lane::Normal);
        q.push(2, Lane::Urgent);
        assert_eq!(class(&q), utility as u32, "no lookahead job: as before");
        q.push(3, Lane::Ahead);
        q.push(4, Lane::Ahead);
        assert_eq!(class(&q), default, "queued");
        // the worker that takes a seed's job meanwhile is raised too (the lookahead build may
        // wait on a library it compiles)
        let (_, urgent) = q.pop(false, false).unwrap();
        assert!(
            q.ahead_done(urgent).is_none(),
            "another lane's job gives nothing back"
        );
        let (j, lane) = q.pop(false, false).unwrap();
        assert_eq!((j, lane), (3, Lane::Ahead));
        let building = q.ahead_done(lane);
        assert_eq!(class(&q), default, "one building, one queued");
        drop(building);
        assert_eq!(class(&q), default, "one still queued");
        let (_, lane) = q.pop(false, false).unwrap();
        drop(q.ahead_done(lane));
        assert_eq!(class(&q), utility as u32, "back at the next job");
        // the start-up phase raises on its own, and a closed queue counts none
        q.startup.store(true, Ordering::Relaxed);
        assert_eq!(class(&q), default);
        q.startup.store(false, Ordering::Relaxed);
        q.push(5, Lane::Ahead);
        q.close();
        assert_eq!(q.ahead.load(Ordering::Acquire), 0, "close drops them");
        assert_eq!(class(&q), utility as u32);
    }

    #[test]
    fn a_worker_skips_a_lookahead_job_whose_slot_nothing_else_holds() {
        assert!(
            !orphaned(None),
            "only watched jobs: seeds, hints, guesses never"
        );
        // the job's own reference and the pipeline cache's
        let job = Arc::new(Slot::new());
        let registered = job.clone();
        let watch = Arc::downgrade(&job);
        assert!(!orphaned(Some(&watch)));
        // the executor passed the draw and dropped the slot before a worker took the job
        drop(registered);
        assert!(orphaned(Some(&watch)), "the job holds the only reference");
        assert!(!job.claimed(), "and nobody built it");
        // a base job's private slot is never watched, so it always builds
        let private = Arc::new(Slot::new());
        assert_eq!(Arc::strong_count(&private), 1);
        assert!(!orphaned(None));
    }

    #[test]
    fn a_slot_is_claimed_from_the_start_of_its_build() {
        let slot = Arc::new(Slot::new());
        assert!(!slot.claimed(), "queued: nobody has started");
        let during = slot.build_on_worker(|| {
            assert!(slot.claimed(), "running");
            Err(Arc::from("built"))
        });
        assert!(during.is_some() && slot.claimed(), "finished");
        assert!(
            slot.build_on_worker(|| Err(Arc::from("again"))).is_none(),
            "one more job on the same slot builds nothing"
        );
        assert!(
            !slot.taken_over_by_draw(),
            "and it lost to a job, not to a draw: no take-over to count"
        );
        // a draw that builds an unstarted pipeline itself is one take-over, whether one job
        // or the two of a raised slot find it claimed
        let taken = Slot::new();
        let _ = taken.get_or_build(|| Err(Arc::from("the draw's")));
        assert!(taken.claimed());
        assert!(taken.build_on_worker(|| Err(Arc::from("late"))).is_none());
        assert!(taken.taken_over_by_draw(), "the first job counts it");
        assert!(taken.build_on_worker(|| Err(Arc::from("later"))).is_none());
        assert!(!taken.taken_over_by_draw(), "the second does not");
    }

    #[test]
    fn a_lookahead_job_goes_in_the_ahead_lane_and_a_live_draws_in_the_urgent_one() {
        let ahead = Origin::Lookahead { at: 64 };
        assert_eq!(lane_of(ahead, true), (Lane::Ahead, true), "its own slot");
        assert_eq!(
            lane_of(ahead, false),
            (Lane::Ahead, false),
            "one more job on a seed's, a hint's or a guess's slot: never skipped"
        );
        assert_eq!(lane_of(Origin::Draw, true), (Lane::Urgent, false));
        assert_eq!(lane_of(Origin::Draw, false), (Lane::Urgent, false));
    }

    #[test]
    fn the_lookahead_switch_is_on_unless_0() {
        assert!(!parse_lookahead(Some("0")), "the kill switch");
        for v in [
            None,
            Some("1"),
            Some("yes"),
            Some(""),
            Some("2"),
            Some(" 1"),
        ] {
            assert!(parse_lookahead(v), "{v:?}");
        }
    }

    #[test]
    fn the_cold_compile_switch_is_on_unless_0() {
        assert!(!parse_cold(Some("0")), "the kill switch");
        for v in [None, Some("1"), Some("on"), Some(""), Some(" 0")] {
            assert!(parse_cold(v), "{v:?}");
        }
    }

    #[test]
    fn the_create_ahead_switch_is_on_unless_0() {
        assert!(!parse_create_ahead(Some("0")), "the kill switch");
        for v in [None, Some("1"), Some("on"), Some(""), Some("1 ")] {
            assert!(parse_create_ahead(v), "{v:?}");
        }
    }

    #[test]
    fn lookahead_bursts_may_use_every_cpu_but_one_up_to_seven() {
        // (performance, efficiency CPUs, the base cap max_workers gives them)
        for (chip, p, e, base, wide) in [
            ("M1, M2, M3", 4, 4, 4, 7),
            ("M4", 4, 6, 4, 7),
            ("M1 Pro/Max", 8, 2, 6, 7),
            ("M2 Pro", 8, 4, 6, 7),
            ("M3 Pro", 6, 6, 6, 7),
            ("M4 Max", 12, 4, 6, 7),
            ("a VM with 2 CPUs", 2, 0, 2, 2),
            ("a VM with 6 CPUs", 6, 0, 6, 6),
            ("a VM with 2 CPUs and VMMATE_PREWARM_WORKERS=8", 2, 0, 8, 8),
        ] {
            assert_eq!(wide_of(p, e, base), wide, "{chip}");
        }
    }

    #[test]
    fn create_switch_is_on_unless_0() {
        assert!(!parse_create(Some("0")), "the kill switch");
        for v in [None, Some("1"), Some("yes"), Some("")] {
            assert!(parse_create(v), "{v:?}");
        }
    }

    #[test]
    fn the_startup_pipelines_switch_is_on_unless_0() {
        assert!(!parse_pipelines(Some("0")), "the kill switch");
        for v in [None, Some("1"), Some("on"), Some(" 1"), Some("")] {
            assert!(parse_pipelines(v), "{v:?}");
        }
    }

    #[test]
    fn a_value_is_never_seen_before_its_build_finished() {
        // a worker's build in progress: the slot shows nothing, a draw-side get waits for the
        // finished value and never builds a second one
        let s = Arc::new(BuildSlot::<u32>::new());
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let w = {
            let s = s.clone();
            std::thread::spawn(move || {
                s.build_on_worker(|| {
                    go_rx.recv().unwrap();
                    11
                })
                .copied()
            })
        };
        let t = Instant::now();
        while !s.claimed.load(Ordering::Acquire) {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::yield_now();
        }
        assert_eq!(s.get(), None, "running: no value");
        let draw = {
            let s = s.clone();
            std::thread::spawn(move || *s.get_or_build(|| unreachable!("a second build")))
        };
        std::thread::sleep(Duration::from_millis(20));
        assert!(!draw.is_finished(), "the draw waits for the build");
        go_tx.send(()).unwrap();
        assert_eq!(draw.join().unwrap(), 11);
        assert_eq!(w.join().unwrap(), Some(11));
    }

    #[test]
    fn the_tessellation_switch_covers_seed_entries() {
        for (v, on) in [
            (None, true),
            (Some("1"), true),
            (Some("0"), false),
            (Some("yes"), false),
        ] {
            assert_eq!(parse_tess(v), on, "{v:?}");
        }
        let sref = |n: u8| ShaderRef::of(&[n]);
        let plain = manifest::Pipeline {
            vs: sref(1),
            ps: None,
            gs: None,
            hs: None,
            ds: None,
            layout: None,
            strides: [0; VERTEX_SLOTS],
            colors: [0; COLOR_SLOTS],
            depth: 0,
            blend: [manifest::Blend {
                on: false,
                factors: [0; 6],
                write_mask: 0xf,
            }; COLOR_SLOTS],
            alpha_to_coverage: false,
            points: false,
            zbias: false,
            samples: 1,
            sample_mask: u32::MAX,
            layer_class: 0,
            gs_topology: 0,
        };
        let tess = manifest::Pipeline {
            hs: Some(sref(2)),
            ds: Some(sref(3)),
            ..plain.clone()
        };
        assert!(seed_entry_wanted(&plain, false));
        assert!(seed_entry_wanted(&plain, true));
        assert!(seed_entry_wanted(&tess, true));
        assert!(!seed_entry_wanted(&tess, false));
    }

    #[test]
    fn the_startup_phase_raises_the_class_and_opens_every_worker_to_create_jobs() {
        let utility = libc::qos_class_t::QOS_CLASS_UTILITY;
        let default = libc::qos_class_t::QOS_CLASS_DEFAULT as u32;
        assert_eq!(class_for(true, utility) as u32, default);
        assert_eq!(class_for(false, utility) as u32, utility as u32);
        // worker 0 never; with the start-up switch 1..=IDLE_WORKERS always and the rest only
        // in the phase; without it (VMMATE_PREWARM_CREATE=1 alone) every other worker, as main
        for limited in [false, true] {
            assert!(!takes_idle(0, limited, true) && !takes_idle(0, limited, false));
            for n in 1..=IDLE_WORKERS {
                assert!(
                    takes_idle(n, limited, false) && takes_idle(n, limited, true),
                    "{n}"
                );
            }
        }
        let n = IDLE_WORKERS + 1;
        assert!(takes_idle(n, true, true) && !takes_idle(n, true, false));
        assert!(takes_idle(n, false, false), "main's create arm");
        // M1 base (4 P cores) to a 12P part capped at 6, and the 2-worker floor
        assert_eq!(idle_cap(true, 4), 4);
        assert_eq!(idle_cap(true, 6), 6);
        assert_eq!(idle_cap(false, 6), IDLE_WORKERS + 1);
        assert_eq!(idle_cap(false, 2), 2);
    }

    #[test]
    fn the_queue_counts_jobs_until_they_finish_or_are_dropped() {
        let q = JobQueue::<u32>::default();
        q.push(1, Lane::Normal);
        q.push(2, Lane::Idle);
        q.push(3, Lane::Urgent);
        assert_eq!(q.outstanding.load(Ordering::Acquire), 3);
        let (j, _) = q.pop(true, false).unwrap();
        assert_eq!(j, 3, "urgent first");
        drop(Finished(&q));
        assert_eq!(
            q.outstanding.load(Ordering::Acquire),
            2,
            "done once its guard drops"
        );
        q.close();
        assert_eq!(
            q.outstanding.load(Ordering::Acquire),
            0,
            "close drops the rest"
        );
    }

    #[test]
    fn skip_classes_budget_and_readback_marks() {
        let free = DrawClass::default();
        assert!(free.skippable());
        for c in [
            DrawClass { so: true, ..free },
            DrawClass {
                tess_off: true,
                ..free
            },
            DrawClass {
                uav_writes: true,
                ..free
            },
            DrawClass {
                readback_target: true,
                ..free
            },
        ] {
            assert!(!c.skippable(), "{c:?}");
        }
        assert!(
            !DrawClass {
                kept_target: true,
                ..free
            }
            .skippable()
        );
        assert_eq!(SkipDraw::new(true, None).budget, Duration::from_millis(1));
        // the budget is per frame: spent by the frame's waits, renewed at Present
        let mut f = SkipDraw::new(true, Some("1000"));
        f.spend(Duration::from_micros(600));
        assert_eq!(f.left(), Duration::from_micros(400));
        f.spend(Duration::from_micros(600));
        assert_eq!(f.left(), Duration::ZERO);
        f.presented(&0u8, None);
        assert_eq!(f.left(), Duration::from_millis(1));
        // ... and after BUDGET_RENEW without a Present
        f.spend(Duration::from_millis(5));
        f.frame_start = Instant::now() - BUDGET_RENEW;
        assert_eq!(f.left(), Duration::from_millis(1));
        assert_eq!(
            SkipDraw::new(true, Some(" 250 ")).budget,
            Duration::from_micros(250)
        );
        assert_eq!(
            SkipDraw::new(true, Some("x")).budget,
            Duration::from_millis(1)
        );
        assert_eq!(parse_budget_us("x"), None);
        assert_eq!(
            SkipDraw::new(true, Some("999999999")).budget,
            Duration::from_millis(16),
            "capped"
        );
        assert!(qos_utility(None) && qos_utility(Some("1")));
        assert!(!parse_startup(Some("0")), "the kill switch");
        for on in [None, Some("1"), Some("on"), Some("")] {
            assert!(parse_startup(on), "{on:?}");
        }
        assert!(
            !qos_utility(Some("0")) && !qos_utility(Some("utility")),
            "unknown: old class"
        );
        // readback marks: only while on; bounded
        let a = 1u8;
        let mut off = SkipDraw::new(false, None);
        off.mark_readback(&a);
        assert!(!off.marked(&a));
        let mut on = SkipDraw::new(true, None);
        on.mark_readback(&a);
        assert!(on.marked(&a));
        let many: Vec<u8> = vec![0; TRACKED + 1];
        for t in &many {
            on.mark_readback(t);
        }
        assert!(on.marks.len() <= TRACKED);
        assert!(on.marked(&many[TRACKED]), "the newest stays");
        // render-once targets: a target cleared at a pass start in one frame only is kept
        // (never skipped into); cleared in two frames it is per-frame; a back buffer always
        let (rt, baked, bb, loaded) = (0u32, 0u32, 0u32, 0u32);
        let mut s = SkipDraw::new(true, None);
        assert!(!s.pass_attachment(&rt, true));
        assert!(!s.pass_attachment(&baked, true));
        s.presented(&bb, None);
        assert!(
            s.pass_attachment(&rt, true),
            "cleared this frame and the last"
        );
        assert!(
            !s.pass_attachment(&baked, false),
            "baked once, loaded since"
        );
        assert!(!s.pass_attachment(&loaded, false));
        assert!(s.pass_attachment(&bb, false), "the back buffer");
        s.presented(&bb, None);
        assert!(!s.pass_attachment(&rt, false), "not cleared yet this frame");
        assert!(s.pass_attachment(&rt, true));
        assert!(
            !SkipDraw::new(false, None).pass_attachment(&rt, true),
            "off: never"
        );
        // a pipeline's draws are skipped for a few frames at most, then they wait
        let k = Key {
            vs: 1,
            ps: 2,
            layout: 0,
            strides: [0; VERTEX_SLOTS],
            colors: [0; COLOR_SLOTS],
            depth: 0,
            blend: Default::default(),
            points: false,
            zbias: false,
            samples: 1,
            sample_mask: u32::MAX,
            layer_class: 0,
            gs: u32::MAX,
            gs_topology: 0,
            tess: (u32::MAX, u32::MAX),
        };
        let mut s = SkipDraw::new(true, None);
        assert!(s.may_skip(&k));
        s.skipped(k);
        for _ in 0..MAX_SKIP_FRAMES - 1 {
            s.presented(&bb, None);
            assert!(s.may_skip(&k));
        }
        s.presented(&bb, None);
        assert!(!s.may_skip(&k), "after MAX_SKIP_FRAMES the draw waits");
        s.drawn(&k);
        assert!(s.may_skip(&k));
        s.skipped(k);
        s.skipping
            .insert(k, (s.frame, Instant::now() - MAX_SKIP_TIME));
        assert!(!s.may_skip(&k), "or after MAX_SKIP_TIME");
    }

    #[test]
    fn blend_states_round_trip_and_bad_values_are_refused() {
        let all = [
            AttachmentBlend::default(),
            AttachmentBlend {
                blend: None,
                write_mask: 0,
            },
            AttachmentBlend {
                blend: Some(Blend {
                    src: BlendFactor::Source1Alpha,
                    dst: BlendFactor::OneMinusSource1Alpha,
                    op: BlendOp::Max,
                    src_alpha: BlendFactor::BlendAlpha,
                    dst_alpha: BlendFactor::Zero,
                    op_alpha: BlendOp::ReverseSubtract,
                }),
                write_mask: 0b1010,
            },
        ];
        for b in all {
            assert_eq!(blend_from(&blend_to(&b)), Some(b));
        }
        for (i, f) in FACTORS.iter().enumerate() {
            assert_eq!(*f as usize, i);
        }
        for (i, o) in OPS.iter().enumerate() {
            assert_eq!(*o as usize, i);
        }
        let mut bad = blend_to(&all[2]);
        bad.factors[0] = 19;
        assert_eq!(blend_from(&bad), None);
        let mut bad = blend_to(&all[2]);
        bad.factors[2] = 5;
        assert_eq!(blend_from(&bad), None);
        // an A8-as-R8 target's mask (bit 4, blend_ext::ALPHA_TO_RED) is kept; higher bits are not
        let mut a8 = blend_to(&all[0]);
        a8.write_mask = 0x10 | 1;
        assert_eq!(blend_from(&a8).map(|b| b.write_mask), Some(0x11));
        let mut bad = blend_to(&all[0]);
        bad.write_mask = 0x20;
        assert_eq!(blend_from(&bad), None);
    }

    #[test]
    fn only_formats_the_executor_produces_are_known() {
        assert_eq!(
            known_format(PixelFormat::Bgra8Unorm as u16),
            Some(PixelFormat::Bgra8Unorm)
        );
        assert_eq!(
            known_format(PixelFormat::Depth32Float as u16),
            Some(PixelFormat::Depth32Float)
        );
        assert_eq!(known_format(0), None);
        assert_eq!(known_format(9999), None);
    }
}
