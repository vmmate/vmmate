//! Ahead-of-time translation of x64 and i386 image functions on a background worker (x86-emulator.md
//! 10.49; i386 10.50). On by default
//! (10.60); `VMMATE_X86_AHEAD=0` turns it off. For i386 guests only
//! an explicit `=1` also turns the persistent cache's loads on ([`tc`]'s default mode, since
//! staged records are cache records; 10.14 measured the i386 cache as a small cold-start cost).
//!
//! When a guest first misses in a PE image the persistent cache ([`super::tc`]) has no
//! file for (a first launch), the image is queued for one host worker thread (utility QoS on
//! macOS, so E cores; nice +10 on Linux). The worker reads the image's function starts (every
//! primary .pdata entry, the exports, the entry point; only in executable sections that are not
//! writable). An image without .pdata (every PE32: i386 has no unwind tables) gets its starts
//! from the targets of its base relocations instead (function pointers, vtables, jump-table
//! cases), each running to the next known start, and the worker follows the branch and call
//! targets it finds outside a function as new functions (recursive descent, nearest call
//! first). It translates each with the existing translator in a private staging [`Jit`] that
//! mirrors the live one's exits and native bindings, outside the translation lock, and encodes
//! the result as a cache record ([`tc::encode_staged`]). Nothing the staging Jit makes is ever
//! executed: it publishes nothing, protects nothing, writes no executable memory but its own
//! stubs.
//!
//! The records are used through the cache's own load path, with every check a saved block has
//! (image, exit/binding digests, HeapT0 layout, pages execute-verified and not native, guest
//! bytes before the lock and again after the pages are write-protected): at a guest miss
//! (lazy), or, with `VMMATE_X86_AHEAD_EAGER=1`, by the worker in batches of [`BATCH`] blocks
//! under a try-lock, stopping at the first block that starts after [`HOLD`] (eager). A record
//! that is used joins the image's save set, so the exit write keeps what ran, as for a
//! translation. Writes, unmaps and protection changes in a range drop its records
//! ([`forget`]); a record whose bytes no longer match is dropped when it is met.
//!
//! The worker is a host thread, not a Wine thread: it runs with every asynchronous signal
//! blocked (Wine's handlers look up a TEB it has none of), never calls into Wine or ntdll (no
//! system-call resolver: a block that would ask it is not staged), and reads guest memory only
//! through fault-safe copies.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use super::tcfile::ImageId;
use super::{Jit, SharedJit, code_avail, stage, tc, tcdry, translate, xcopy};

/// Staged blocks published per eager batch, at most.
pub(crate) const BATCH: usize = 32;
/// An eager batch's hold of the translation lock, at most (checked before each block).
pub(crate) const HOLD: Duration = Duration::from_micros(100);
/// Try-locks per eager batch before its blocks are left to the guest's misses.
const TRIES: u32 = 20;
/// Staged record bytes kept at most.
const MAX_BYTES: usize = 32 << 20;
/// Eager publishes per process: code cache bytes at most (they have not run yet).
const EAGER_BYTES_MAX: usize = 8 << 20;
/// The staging translator's code cache: its stubs, past the patch arena every cache keeps.
const STAGING_CACHE: usize = super::cache::PATCH_ARENA + (1 << 20);
/// Staged blocks between two clears of the staging translator's liveness memos.
const MEMO_EVERY: usize = 256;

/// Blocks staged per function at most (its start, then its branch targets and call
/// continuations inside its .pdata range).
const FN_BLOCKS: usize = 64;
/// A function without a .pdata range runs to the next known start, this far at most.
const MAX_SPAN: u64 = 64 << 10;

/// Tests: 0 the environment decides, 1 on, 2 off.
static FORCE: AtomicU8 = AtomicU8::new(0);

/// Is ahead-of-time translation on?
pub(crate) fn on() -> bool {
    match FORCE.load(Relaxed) {
        1 => true,
        2 => false,
        _ => env_on(),
    }
}

/// Tests: 0 the environment decides, 1 eager batches on, 2 off.
static FORCE_EAGER: AtomicU8 = AtomicU8::new(0);

/// Does the worker publish staged blocks itself (`VMMATE_X86_AHEAD_EAGER=1`; default off: the
/// guest's misses use them)?
fn eager_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    match FORCE_EAGER.load(Relaxed) {
        1 => true,
        2 => false,
        _ => {
            *ON.get_or_init(|| std::env::var_os("VMMATE_X86_AHEAD_EAGER").is_some_and(|v| v == "1"))
        }
    }
}

/// Code cache bytes eager batches published.
static EAGER_BYTES: AtomicUsize = AtomicUsize::new(0);

fn env_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| on_from(std::env::var_os("VMMATE_X86_AHEAD").as_deref()))
}

/// Is the switch set to exactly `1`? Only that opts i386 guests in.
pub(crate) fn explicit() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VMMATE_X86_AHEAD").is_some_and(|v| v == "1"))
}

/// On unless `VMMATE_X86_AHEAD` is exactly `0` (the kill switch).
fn on_from(v: Option<&std::ffi::OsStr>) -> bool {
    v != Some("0".as_ref())
}

/// Blocks staged per process at most (`VMMATE_X86_AHEAD_MAX`, default 32768).
fn max_blocks() -> usize {
    static M: OnceLock<usize> = OnceLock::new();
    *M.get_or_init(|| {
        std::env::var("VMMATE_X86_AHEAD_MAX")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(32768)
    })
}

/// Counters (`VMMATE_X86_TC_STATS=1`: the `ahead:` line at exit).
pub(crate) static JOBS: AtomicU64 = AtomicU64::new(0);
pub(crate) static STARTS: AtomicU64 = AtomicU64::new(0);
pub(crate) static STAGED: AtomicU64 = AtomicU64::new(0);
/// Starts the staging translator did not stage (undecodable, not recordable, already saved).
pub(crate) static SKIPPED: AtomicU64 = AtomicU64::new(0);
/// Staged blocks published, of them by the worker's eager batches (the rest at guest misses).
pub(crate) static USED: AtomicU64 = AtomicU64::new(0);
pub(crate) static EAGER: AtomicU64 = AtomicU64::new(0);
/// Staged blocks refused at load and dropped (bytes, digest, image, record, relocation).
pub(crate) static REFUSED: AtomicU64 = AtomicU64::new(0);
/// Staged blocks dropped by an invalidation of their range.
pub(crate) static FORGOTTEN: AtomicU64 = AtomicU64::new(0);
/// Functions found by following targets outside a function (images without .pdata).
pub(crate) static FOUND: AtomicU64 = AtomicU64::new(0);
/// Of those, not queued: the job's queue already held 4 × [`max_blocks`] functions.
pub(crate) static UNQUEUED: AtomicU64 = AtomicU64::new(0);
/// Translations on guest threads (with the switch on: what no staged record covered), and their
/// time; counted with the switch off too, so an A/B compares the two arms.
pub(crate) static GUEST: AtomicU64 = AtomicU64::new(0);
pub(crate) static GUEST_NS: AtomicU64 = AtomicU64::new(0);
pub(crate) static BATCHES: AtomicU64 = AtomicU64::new(0);
/// Try-locks that found the lock held (a guest thread had it: the worker backed off).
pub(crate) static BUSY: AtomicU64 = AtomicU64::new(0);
/// The worker's holds of the translation lock (mirrors and eager batches): total, longest.
pub(crate) static LOCK_NS: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOCK_MAX_NS: AtomicU64 = AtomicU64::new(0);
/// The worker's time translating and encoding.
pub(crate) static WORK_NS: AtomicU64 = AtomicU64::new(0);

/// The `ahead:` statistics line.
pub(crate) fn summary() -> String {
    let used = USED.load(Relaxed);
    let eager = EAGER.load(Relaxed);
    format!(
        "vmmate-x86: ahead: {} images, {} starts ({} found, {} not queued), {} staged ({} skipped), {} used ({} eager, {} at misses), {} refused, {} forgotten, {} left; {} batches, {} busy try-locks, lock {} us (longest {} us), worker {} ms",
        JOBS.load(Relaxed),
        STARTS.load(Relaxed),
        FOUND.load(Relaxed),
        UNQUEUED.load(Relaxed),
        STAGED.load(Relaxed),
        SKIPPED.load(Relaxed),
        used,
        eager,
        used.saturating_sub(eager),
        REFUSED.load(Relaxed),
        FORGOTTEN.load(Relaxed),
        COUNT.load(Relaxed),
        BATCHES.load(Relaxed),
        BUSY.load(Relaxed),
        LOCK_NS.load(Relaxed) / 1000,
        LOCK_MAX_NS.load(Relaxed) / 1000,
        WORK_NS.load(Relaxed) / 1_000_000
    )
}

fn note_hold(ns: u64) {
    LOCK_NS.fetch_add(ns, Relaxed);
    LOCK_MAX_NS.fetch_max(ns, Relaxed);
}

// ---- staged records ----

/// A staged block: the identity of the file it would be saved in, its rva, its record.
struct Staged {
    fid: ImageId,
    im: tc::Image,
    rva: u32,
    rec: Arc<[u8]>,
}

#[derive(Default)]
struct Map {
    /// (ordered: an invalidation drops a range)
    by_rip: BTreeMap<u64, Staged>,
    bytes: usize,
}

static MAP: Mutex<Option<Map>> = Mutex::new(None);
/// Entries in [`MAP`] (read without its lock: 0 when the switch is off).
static COUNT: AtomicUsize = AtomicUsize::new(0);
/// Bumped by every [`forget`]: a job checks that its image is still mapped there.
static GEN: AtomicU64 = AtomicU64::new(0);

fn map() -> MutexGuard<'static, Option<Map>> {
    MAP.lock().unwrap_or_else(|e| e.into_inner())
}

/// Is a staged record waiting for `rip`?
pub(crate) fn has(rip: u64) -> bool {
    COUNT.load(Relaxed) != 0 && map().as_ref().is_some_and(|m| m.by_rip.contains_key(&rip))
}

/// `rip`'s staged record: (its rva, a copy of the record).
pub(crate) fn get(rip: u64) -> Option<(u32, Vec<u8>)> {
    if COUNT.load(Relaxed) == 0 {
        return None;
    }
    let g = map();
    let s = g.as_ref()?.by_rip.get(&rip)?;
    Some((s.rva, s.rec.to_vec()))
}

fn remove(m: &mut Map, rip: u64) -> Option<Staged> {
    let s = m.by_rip.remove(&rip)?;
    m.bytes -= s.rec.len();
    COUNT.store(m.by_rip.len(), Relaxed);
    Some(s)
}

/// `rip`'s staged record was refused for good (it no longer stands for the code there).
pub(crate) fn refused(rip: u64) {
    if map().as_mut().and_then(|m| remove(m, rip)).is_some() {
        REFUSED.fetch_add(1, Relaxed);
    }
}

/// `rip`'s staged record was published (caller holds the translation lock): it joins its
/// image's save set.
pub(crate) fn used(rip: u64) {
    let s = map().as_mut().and_then(|m| remove(m, rip));
    if let Some(s) = s {
        USED.fetch_add(1, Relaxed);
        tc::adopt(s.fid, s.im, s.rva, &s.rec);
    }
}

/// `[addr, addr+len)` changed (invalidation, unmap): its staged records go.
pub(crate) fn forget(addr: u64, len: u64) {
    GEN.fetch_add(1, Relaxed);
    if len == 0 {
        return;
    }
    let end = addr.saturating_add(len);
    // (an image whose base goes, unmapped or remapped, is queued again at its next first miss)
    if on()
        && let Some(q) = queue().as_mut()
    {
        q.seen.retain(|k| k.0 < addr || k.0 >= end);
    }
    if COUNT.load(Relaxed) == 0 {
        return;
    }
    let mut g = map();
    let Some(m) = g.as_mut() else {
        return;
    };
    // (a block starts at most a few pages before what it read: blocks are not indexed by their
    // reads here, so the range is widened by WIDE_PAGES pages below; the load path checks every
    // byte anyway)
    let lo = addr.saturating_sub(super::WIDE_PAGES << 12);
    let dead: Vec<u64> = m.by_rip.range(lo..end).map(|(&r, _)| r).collect();
    for r in dead {
        remove(m, r);
        FORGOTTEN.fetch_add(1, Relaxed);
    }
}

/// Is the staged map at [`MAX_BYTES`] (a job ends: what it stages next would be dropped)?
fn full() -> bool {
    map()
        .as_ref()
        .is_some_and(|m| m.bytes + (4 << 10) > MAX_BYTES)
}

/// A translation of `rip` was published by a guest thread (caller holds the translation
/// lock): its staged record can never be used.
pub(crate) fn translated(rip: u64) {
    if COUNT.load(Relaxed) != 0 {
        map().as_mut().and_then(|m| remove(m, rip));
    }
}

/// A guest thread translated `rip` itself in `ns` (caller holds the translation lock): counted
/// (with the switch on, the misses beside [`USED`]), and its staged record goes.
pub(crate) fn compiled(rip: u64, ns: u64) {
    GUEST.fetch_add(1, Relaxed);
    GUEST_NS.fetch_add(ns, Relaxed);
    translated(rip);
}

/// The guest translations line (`VMMATE_X86_TC_STATS=1`, with the switch on or off).
pub(crate) fn guest_summary() -> String {
    format!(
        "vmmate-x86: guest translations: {} in {} ms (ahead {})",
        GUEST.load(Relaxed),
        GUEST_NS.load(Relaxed) / 1_000_000,
        if on() { "on" } else { "off" }
    )
}

fn insert(rip: u64, fid: ImageId, im: tc::Image, rva: u32, rec: Vec<u8>) -> bool {
    let mut g = map();
    let m = g.get_or_insert_with(Map::default);
    if m.bytes + rec.len() > MAX_BYTES || m.by_rip.contains_key(&rip) {
        return false;
    }
    m.bytes += rec.len();
    m.by_rip.insert(
        rip,
        Staged {
            fid,
            im,
            rva,
            rec: rec.into(),
        },
    );
    COUNT.store(m.by_rip.len(), Relaxed);
    true
}

// ---- jobs ----

struct Job {
    shared: Weak<SharedJit>,
    im: tc::Image,
    /// the miss that queued it: starts are taken nearest first
    first: u64,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// (image base, stamp, size) of every image queued
    seen: HashSet<(u64, u32, u32)>,
    running: bool,
    started: bool,
}

static QUEUE: Mutex<Option<Queue>> = Mutex::new(None);
static WAKE: Condvar = Condvar::new();
static IDLE: Condvar = Condvar::new();
/// The process is exiting ([`stop`]): jobs end at their next block.
static STOP: AtomicBool = AtomicBool::new(false);

fn queue() -> MutexGuard<'static, Option<Queue>> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A guest thread's cache miss at `rip` found no saved block (outside the translation lock):
/// queue `rip`'s image when the cache has no file for it and it was not queued before.
pub(crate) fn note_miss(shared: &Arc<SharedJit>, rip: u64) {
    if !on() || STOP.load(Relaxed) {
        return;
    }
    let Some(im) = tc::unfiled_image(rip) else {
        return;
    };
    let mut g = queue();
    let q = g.get_or_insert_with(Queue::default);
    if !q.seen.insert((im.id.base, im.id.stamp, im.id.size)) {
        return;
    }
    q.jobs.push_back(Job {
        shared: Arc::downgrade(shared),
        im,
        first: rip,
    });
    JOBS.fetch_add(1, Relaxed);
    if !q.started {
        q.started = true;
        // SAFETY: plain libc signal-mask calls on this thread; the new thread inherits the
        // all-blocked mask (as the cache's checkpoint thread), this one gets its own back.
        let spawned = unsafe {
            let mut all: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut old);
            let r = std::thread::Builder::new()
                .name("vmm-x86-ahead".into())
                .spawn(worker);
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
            r.is_ok()
        };
        if !spawned {
            q.jobs.clear();
            return;
        }
    }
    WAKE.notify_one();
}

/// The process is exiting (the cache's exit write): no more jobs or blocks.
pub(crate) fn stop() {
    STOP.store(true, Relaxed);
    if let Some(q) = queue().as_mut() {
        q.jobs.clear();
    }
}

pub(super) fn background_qos() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(class: u32, relative: i32) -> i32;
        }
        const QOS_CLASS_UTILITY: u32 = 0x11;
        // SAFETY: sets this thread's own QoS class.
        unsafe { pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0) };
    }
    #[cfg(target_os = "linux")]
    // SAFETY: PRIO_PROCESS with id 0 is this thread on Linux.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 10);
    }
}

/// The faults a fault-safe copy recovers from (synchronous: a blocked one would kill the
/// process) are the only signals the worker takes.
pub(super) fn unblock_faults() {
    // SAFETY: plain libc signal-mask calls on this thread.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [
            libc::SIGSEGV,
            libc::SIGBUS,
            libc::SIGILL,
            libc::SIGFPE,
            libc::SIGTRAP,
        ] {
            libc::sigaddset(&mut set, s);
        }
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
}

fn worker() {
    unblock_faults();
    background_qos();
    // one staging translator for the worker's life (its Config's text: a job for a Jit with
    // another one makes a new one): every code cache takes one of a few process-wide range
    // slots (`cache::register` panics past them)
    let mut stage: Option<(String, Jit)> = None;
    loop {
        let job = {
            let mut g = queue();
            loop {
                let q = g.get_or_insert_with(Queue::default);
                if let Some(j) = q.jobs.pop_front() {
                    q.running = true;
                    break j;
                }
                q.running = false;
                IDLE.notify_all();
                g = WAKE.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        };
        let busy = Busy;
        run(&job, &mut stage);
        drop(busy);
    }
}

/// The worker's job is over even when it unwound (tests; the engine aborts): [`test_idle`]
/// waits for that, not for a dead worker.
struct Busy;

impl Drop for Busy {
    fn drop(&mut self) {
        if std::thread::panicking()
            && let Some(q) = queue().as_mut()
        {
            q.running = false;
            q.jobs.clear();
            IDLE.notify_all();
        }
    }
}

/// Tests: wait until the worker has nothing queued or running (false at the timeout).
pub fn test_idle(timeout: Duration) -> bool {
    let end = Instant::now() + timeout;
    let mut g = queue();
    loop {
        let busy = g.as_ref().is_some_and(|q| q.running || !q.jobs.is_empty());
        if !busy {
            return true;
        }
        let now = Instant::now();
        if now >= end {
            return false;
        }
        g = IDLE
            .wait_timeout(g, end - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// Tests: the switch on or off whatever the environment says (None: the environment again),
/// and every staged record, queued image and counter forgotten.
pub fn test_force(v: Option<bool>) {
    test_eager(None);
    FORCE.store(
        match v {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        },
        Relaxed,
    );
    test_reset();
}

/// Tests: eager batches on or off whatever the environment says (None: the environment again).
pub fn test_eager(v: Option<bool>) {
    FORCE_EAGER.store(
        match v {
            None => 0,
            Some(true) => 1,
            Some(false) => 2,
        },
        Relaxed,
    );
}

/// Tests: forget the staged records, the images seen and the counters (the worker stays).
pub fn test_reset() {
    if let Some(m) = map().as_mut() {
        m.by_rip.clear();
        m.bytes = 0;
    }
    COUNT.store(0, Relaxed);
    EAGER_BYTES.store(0, Relaxed);
    if let Some(q) = queue().as_mut() {
        q.seen.clear();
    }
    STOP.store(false, Relaxed);
    for c in [
        &JOBS,
        &STARTS,
        &STAGED,
        &SKIPPED,
        &USED,
        &EAGER,
        &REFUSED,
        &FORGOTTEN,
        &FOUND,
        &UNQUEUED,
        &GUEST,
        &GUEST_NS,
        &BATCHES,
        &BUSY,
        &LOCK_NS,
        &LOCK_MAX_NS,
        &WORK_NS,
    ] {
        c.store(0, Relaxed);
    }
}

/// Tests: (staged, used, eager, refused, forgotten, staged records left).
pub fn test_counts() -> (u64, u64, u64, u64, u64, usize) {
    (
        STAGED.load(Relaxed),
        USED.load(Relaxed),
        EAGER.load(Relaxed),
        REFUSED.load(Relaxed),
        FORGOTTEN.load(Relaxed),
        COUNT.load(Relaxed),
    )
}

/// Tests: (eager batches, the longest lock hold in ns).
pub fn test_holds() -> (u64, u64) {
    (BATCHES.load(Relaxed), LOCK_MAX_NS.load(Relaxed))
}

/// Tests: is a staged record waiting for `rip`?
pub fn test_staged(rip: u64) -> bool {
    has(rip)
}

/// The translation lock of `shared` without queueing behind a guest thread: try-locks,
/// [`TRIES`] of them 1 ms apart.
fn try_lock(shared: &SharedJit) -> Option<super::JitGuard<'_>> {
    for k in 0..TRIES {
        if let Some(g) = shared.try_lock() {
            return Some(g);
        }
        BUSY.fetch_add(1, Relaxed);
        if k + 1 < TRIES {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    None
}

/// The translation lock for a short copy (the Config, a mirror): try-locks first, then a wait
/// (a guest thread holds it for one translation at a time).
fn lock_soon(shared: &SharedJit) -> super::JitGuard<'_> {
    try_lock(shared).unwrap_or_else(|| shared.lock())
}

fn run(job: &Job, slot: &mut Option<(String, Jit)>) {
    let Some(cfg) = job.shared.upgrade().and_then(|s| {
        let j = lock_soon(&s);
        // (its records are canonical whatever the live Config's tier-3 switches: TIER3 option A)
        j.tc_load.then_some(super::unitrt::canonical(j.cfg))
    }) else {
        return;
    };
    let Some(st) = starts(&job.im, job.first) else {
        return;
    };
    STARTS.fetch_add(st.fns.len() as u64, Relaxed);
    let code = code_ranges(&job.im).unwrap_or_default();
    let clean = |a: u64| code.iter().any(|&(lo, hi)| a >= lo && a < hi);
    // the staging translator, made without the lock (the worker's, when its Config matches)
    let key = format!("{cfg:?}");
    if slot.as_ref().is_none_or(|(k, _)| *k != key) {
        *slot = None;
        let mut j = Jit::with_cache(cfg, STAGING_CACHE);
        j.make_staging();
        *slot = Some((key, j));
    }
    let Some((_, stage)) = slot.as_mut() else {
        return;
    };
    let Some((mut ver, mut stubs)) = mirror(&job.shared, stage) else {
        return;
    };
    let mut nstaged = 0usize;
    // (blocks tried by this job, staged or not)
    let mut tried = 0usize;
    let mut seen_gen = GEN.load(Relaxed);
    let mut pending: Vec<u64> = Vec::with_capacity(BATCH);
    let mut work = Duration::ZERO;
    let mut done = super::AddrSet::default();
    let mut todo: Vec<u64> = Vec::new();
    let mut fns: VecDeque<(u64, u64)> = st.fns.into();
    let mut found = super::AddrSet::default();
    'starts: while let Some((start, end)) = fns.pop_front() {
        todo.clear();
        todo.push(start);
        let mut blocks = 0;
        while let Some(rip) = todo.pop() {
            if STOP.load(Relaxed)
                || STAGED.load(Relaxed) as usize >= max_blocks()
                || tried >= 4 * max_blocks()
            {
                break 'starts;
            }
            if blocks >= FN_BLOCKS || !done.insert(rip) {
                continue;
            }
            blocks += 1;
            tried += 1;
            let g = GEN.load(Relaxed);
            if g != seen_gen {
                if !tc::same_image(&job.im) {
                    break 'starts;
                }
                seen_gen = g;
            }
            if tcdry::DIGEST_VERSION.load(Relaxed) != ver {
                match mirror(&job.shared, stage) {
                    Some(v) => (ver, stubs) = v,
                    None => break 'starts,
                }
            }
            nstaged += 1;
            if nstaged.is_multiple_of(MEMO_EVERY) {
                stage.live_memo.clear();
                stage.dry_memo.clear();
                stage.ahead_memo.clear();
            }
            let w0 = Instant::now();
            let (r, next) = stage.ahead_stage(rip, &clean, stubs, st.descend);
            work += w0.elapsed();
            // the function's other blocks: its branch targets and continuations inside it; in an
            // image without .pdata, a target outside it in clean code starts a function (next,
            // so the worker follows calls as the guest will)
            for t in next {
                if t > start && t < end {
                    todo.push(t);
                } else if st.descend && clean(t) && !done.contains(&t) && found.insert(t) {
                    if fns.len() >= 4 * max_blocks() {
                        // (relocations seeded more starts than the worker will ever reach)
                        UNQUEUED.fetch_add(1, Relaxed);
                        continue;
                    }
                    FOUND.fetch_add(1, Relaxed);
                    fns.push_front((t, span_end(&st.seeds, &code, t)));
                }
            }
            // (its bytes may have changed meanwhile: the load path compares them)
            let staged = r.is_some_and(|(fid, im, rva, rec)| insert(rip, fid, im, rva, rec));
            if staged {
                STAGED.fetch_add(1, Relaxed);
                pending.push(rip);
            } else {
                SKIPPED.fetch_add(1, Relaxed);
                if full() {
                    break 'starts;
                }
            }
            if pending.len() >= BATCH {
                eager(&job.shared, &mut pending);
            }
        }
    }
    eager(&job.shared, &mut pending);
    WORK_NS.fetch_add(work.as_nanos() as u64, Relaxed);
}

/// Copy what translation reads of the live Jit into the staging one: the digest version it is
/// current for, and whether the live Jit has a system-call resolver (whose stubs are then not
/// staged). None: the live Jit is gone.
fn mirror(shared: &Weak<SharedJit>, stage: &mut Jit) -> Option<(u64, bool)> {
    let s = shared.upgrade()?;
    let j = lock_soon(&s);
    let t0 = Instant::now();
    // (bumped under this lock: the copy and the version agree)
    let ver = tcdry::DIGEST_VERSION.load(Relaxed);
    stage.mirror_from(&j);
    let stubs = j.resolver.is_some();
    note_hold(t0.elapsed().as_nanos() as u64);
    Some((ver, stubs))
}

/// Publish the staged blocks of `pending` into the live Jit under one bounded try-lock hold.
fn eager(shared: &Weak<SharedJit>, pending: &mut Vec<u64>) {
    if pending.is_empty() || !eager_on() || EAGER_BYTES.load(Relaxed) >= EAGER_BYTES_MAX {
        pending.clear();
        return;
    }
    if let Some(s) = shared.upgrade()
        && let Some(mut j) = try_lock(&s)
    {
        let t0 = Instant::now();
        let n = j.ahead_publish(pending, t0 + HOLD);
        note_hold(t0.elapsed().as_nanos() as u64);
        drop(j);
        BATCHES.fetch_add(1, Relaxed);
        EAGER.fetch_add(n as u64, Relaxed);
    }
    pending.clear();
}

impl Jit {
    /// This Jit becomes a staging translator: it records what it reads, and the pages of the
    /// queued image's code translate as verified (the load path checks every page again).
    pub(super) fn make_staging(&mut self) {
        self.ahead_exec = true;
        self.track_reads = true;
        self.tc_on = false;
        self.tc_load = false;
    }

    /// The live Jit's exits, native bindings, native predicate and resolver (what a
    /// translation reads besides the guest bytes and the Config), and what [`Jit::t2_head`]
    /// reads of it (its smc slot, poll-loop heads and EC bitmap): without them every staged
    /// self-loop closed inside its block, and tier 2 never saw those loops.
    pub(super) fn mirror_from(&mut self, live: &Jit) {
        self.exits = live.exits.clone();
        self.natives = live.natives.clone();
        self.native = live.native.clone();
        self.stage_t2 = live.smc_id.is_some();
        self.spin_heads = live.spin_heads.clone();
        self.unit_hot = live.unit_hot && self.cfg.unit_cap > 0;
        self.unit_t2_stop = live.unit_t2_stop;
        self.tc_tierup = live.tc_tierup;
        self.fallsb_pages.clone_from(&live.fallsb_pages);
        self.fallsb_fill = live.fallsb_fill;
        self.fallsb_ver = live.fallsb_ver;
        let map = live.ec_map();
        if map != self.ec_map() {
            self.set_ec_bitmap(map);
        }
        // (never live.resolver: ntdll's checker reads a TEB; see [`Jit::ahead_stage`])
        self.resolver = None;
        self.live_memo.clear();
        self.dry_memo.clear();
        self.ahead_memo.clear();
    }

    /// Translate `rip` in this staging Jit and encode it as a cache record: (file identity,
    /// rva, record), or None when it is not recordable; and the guest addresses the block may go
    /// on at (its exit slots' targets and its end, a call's continuation). `stubs`: the live
    /// Jit has a system-call resolver, so a system-call stub (which the live Jit translates
    /// through it, and this one cannot ask) is not staged. `spans`: the block's function runs to
    /// the next start (no .pdata range), so padding may follow a return: the end of a block that
    /// does not go on there is not a successor.
    #[allow(
        clippy::type_complexity,
        reason = "a record and the successors, used once"
    )]
    pub(super) fn ahead_stage(
        &mut self,
        rip: u64,
        clean: &dyn Fn(u64) -> bool,
        stubs: bool,
        spans: bool,
    ) -> (Option<(ImageId, tc::Image, u32, Vec<u8>)>, Vec<u64>) {
        if stubs && super::syscall_stub_shape(rip) {
            return (None, Vec::new());
        }
        self.dry_reads.clear();
        self.dry_pred = false;
        self.dry_limited = false;
        self.dry_bytes.clear();
        self.dry_ec.clear();
        self.dry_bad = false;
        self.ahead_pred = false;
        self.ahead_stop = false;
        // (the staging Jit publishes nothing: its look-ahead runs are not kept)
        self.ahead.clear();
        let r = translate::translate(self, rip);
        self.need_verify = None;
        let Ok(out) = r else {
            return (None, Vec::new());
        };
        // (set by the translation itself, which follows threaded jumps: XA2)
        let predicted = self.ahead_pred;
        let mut next: Vec<u64> = out.slots.iter().map(|s| s.1).collect();
        if !self.ahead_stop || !spans {
            next.push(out.guest_end);
        }
        // (an i386 `call reg` / `call [reg+x]` is left to the guest when direct native calls are
        // on: its translation predicts the target from the registers at its miss and calls a
        // bound native entry directly, which a staged translation, with no registers, cannot:
        // x86-emulator.md 10.50)
        // (nor a unit or a block with state records: no record format holds them, stage 1)
        let staged = !out.region
            && !predicted
            && super::unitrt::persistable(&out, super::unitrt::Store::Ahead);
        let rec = staged
            .then(|| {
                tc::encode_staged(
                    self,
                    rip,
                    &out,
                    tc::Reads {
                        runs: &self.dry_reads,
                        bytes: &self.dry_bytes,
                        ec: &self.dry_ec,
                        pred: self.dry_pred,
                        limited: self.dry_limited,
                        bad: self.dry_bad,
                    },
                    clean,
                )
            })
            .flatten();
        // (the helper instructions' copies: a loaded record makes its own)
        self.harena.clear();
        let mut rb = out.relocs;
        rb.clear();
        self.reloc_buf = rb;
        (rec, next)
    }

    /// STAGE-JIT ([`super::stage`], docs/designs/x86-stage-jit.md): translate `rip`, code
    /// outside any image, in this staging Jit (the live Config) and keep the translation as made,
    /// with what it read, for the live Jit to check and publish; Err: why not (an `NR_` cause).
    /// `stubs`: as [`Jit::ahead_stage`].
    pub(super) fn jit_stage(&mut self, rip: u64, stubs: bool) -> Result<stage::JitOut, usize> {
        if (stubs && super::syscall_stub_shape(rip)) || self.native_at(rip).is_some() {
            return Err(stage::NR_NATIVE);
        }
        self.dry_reset();
        self.ahead_pred = false;
        self.ahead_stop = false;
        self.ahead.clear();
        self.harena.clear();
        let spins = self.spin_heads.len();
        let r = translate::translate(self, rip);
        self.need_verify = None;
        let Ok(out) = r else {
            return Err(stage::NR_UNTRANSLATABLE);
        };
        let read: usize = self.dry_reads.iter().map(|r| r.1 as usize).sum();
        // (a poll loop's head calls the helper with a key made from bytes it does not record)
        let cause = if out.unit {
            Some(stage::NR_UNIT)
        } else if out.checked {
            Some(stage::NR_CHECKED)
        } else if self.spin_heads.len() != spins || self.spin_heads.contains(&rip) {
            Some(stage::NR_SPIN)
        } else if !out.deps.is_empty()
            || out.body.is_some()
            || out
                .hrelocs
                .iter()
                .any(|h| !matches!(h.1, translate::HostRel::HInst(_)))
        {
            Some(stage::NR_NATIVE)
        } else if self.dry_bad || self.dry_reads.is_empty() || read != self.dry_bytes.len() {
            Some(stage::NR_READS)
        } else if self.ahead_pred || self.dry_pred {
            Some(stage::NR_PRED)
        } else {
            None
        };
        if let Some(c) = cause {
            self.harena.clear();
            return Err(c);
        }
        Ok(stage::JitOut {
            out,
            stubs: self.stubs.list(),
            harena: std::mem::take(&mut self.harena),
            reads: std::mem::take(&mut self.dry_reads),
            bytes: std::mem::take(&mut self.dry_bytes),
            ec: std::mem::take(&mut self.dry_ec),
            limited: self.dry_limited,
            ahead: std::mem::take(&mut self.ahead),
            epoch: 0,
            ver: 0,
            cfg: self.cfg,
        })
    }

    /// Under the lock, until `deadline`: publish the staged blocks of `rips` that are not
    /// translated, through the cache's load path. Stops when the cache has less than half its
    /// space left (a replacement would drop every translation). The number published.
    fn ahead_publish(&mut self, rips: &[u64], deadline: Instant) -> usize {
        // (without write tracking a published block could never be dropped)
        // (a verify-mode compare would be left on the live Jit for a guest compile to meet)
        if self.smc_id.is_none() || tc::mode() == tc::Mode::Verify {
            return 0;
        }
        let mut n = 0;
        self.publish_untabled = true;
        for &rip in rips {
            if Instant::now() >= deadline
                || self.cache.remaining() < self.cfg.cache_size() / 2
                || EAGER_BYTES.load(Relaxed) >= EAGER_BYTES_MAX
            {
                break;
            }
            if self.blocks.contains_key(&rip) {
                translated(rip);
                continue;
            }
            if self.is_exit(rip) {
                continue;
            }
            // (the staged record only, checked here, every page it reads verified: never a
            // file's, whose record may need the system-call resolver, and no page asked about:
            // this thread must not call into Wine)
            let Some(t) = tc::staged_ticket(rip, true, false) else {
                continue;
            };
            let before = self.cache.used;
            if self
                .tc_try_inner(rip, Some(t), false, &mut Vec::new())
                .is_some()
            {
                n += 1;
                EAGER_BYTES.fetch_add(self.cache.used.saturating_sub(before), Relaxed);
            }
        }
        self.publish_untabled = false;
        n
    }
}

// ---- function starts ----

const SCN_EXECUTE: u32 = 0x2000_0000;
const SCN_WRITE: u32 = 0x8000_0000;
const UNW_FLAG_CHAININFO: u8 = 4;
/// .pdata entries read at most (1M functions).
const MAX_PDATA: usize = 1 << 20;

fn rd(a: u64, n: usize) -> Option<Vec<u8>> {
    let mut v = vec![0u8; n];
    let mut done = 0;
    while done < n {
        let at = a + done as u64;
        let k = (n - done).min(4096 - (at & 0xfff) as usize);
        if code_avail(at) == 0 || !xcopy::copy(&mut v[done..done + k], at) {
            return None;
        }
        done += k;
    }
    Some(v)
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}

/// The image's headers (PE32+ or PE32).
struct Headers {
    size: u32,
    entry: u32,
    /// PE32: 32-bit pointers, no .pdata
    pe32: bool,
    export: (u32, u32),
    exception: (u32, u32),
    reloc: (u32, u32),
    /// (rva, virtual size, characteristics)
    sections: Vec<(u32, u32, u32)>,
}

fn headers(im: &tc::Image) -> Option<Headers> {
    let base = im.id.base;
    let mz = rd(base, 64)?;
    if mz[..2] != *b"MZ" {
        return None;
    }
    let lfanew = le32(&mz, 60) as u64;
    if lfanew >= 0x1000 {
        return None;
    }
    let pe = rd(base + lfanew, 24 + 240)?;
    let size = im.end.saturating_sub(base).min(u32::MAX as u64) as u32;
    let mut h = parse_headers(&pe, size)?;
    let optsz = le16(&pe, 20) as u64;
    let nsec = le16(&pe, 6) as usize;
    let st = rd(base + lfanew + 24 + optsz, 40 * nsec.min(96))?;
    h.sections = st
        .as_chunks::<40>()
        .0
        .iter()
        .map(|s| (le32(s, 12), le32(s, 8), le32(s, 36)))
        .collect();
    Some(h)
}

/// The file header and optional header at the start of `pe` (from the signature; 264 bytes),
/// for an image mapped over `mapped` bytes; no sections yet. None: neither PE32+ nor PE32, or
/// too short an optional header.
fn parse_headers(pe: &[u8], mapped: u32) -> Option<Headers> {
    if pe.len() < 24 + 240 || pe[..4] != *b"PE\0\0" {
        return None;
    }
    let optsz = le16(pe, 20) as usize;
    let opt = 24;
    // (the data directories' offset and their count's)
    let (pe32, dirs, ndirs_at) = match le16(pe, opt) {
        0x20b => (false, 112, 108),
        0x10b => (true, 96, 92),
        _ => return None,
    };
    if optsz < dirs + 8 {
        return None;
    }
    let ndirs = (le32(pe, opt + ndirs_at) as usize).min((optsz - dirs) / 8);
    let dir = |k: usize| -> (u32, u32) {
        if k < ndirs && opt + dirs + 8 * k + 8 <= pe.len() {
            (
                le32(pe, opt + dirs + 8 * k),
                le32(pe, opt + dirs + 4 + 8 * k),
            )
        } else {
            (0, 0)
        }
    };
    Some(Headers {
        // (the header's SizeOfImage, never past the image's mapping)
        size: le32(pe, opt + 56).min(mapped),
        entry: le32(pe, opt + 16),
        pe32,
        export: dir(0),
        exception: if pe32 { (0, 0) } else { dir(3) },
        reloc: dir(5),
        sections: Vec::new(),
    })
}

/// The image's code: its executable sections that are not writable, as address ranges.
pub(super) fn code_ranges(im: &tc::Image) -> Option<Vec<(u64, u64)>> {
    let h = headers(im)?;
    Some(code_of(&h, im.id.base))
}

fn code_of(h: &Headers, base: u64) -> Vec<(u64, u64)> {
    h.sections
        .iter()
        .filter(|s| s.2 & SCN_EXECUTE != 0 && s.2 & SCN_WRITE == 0 && s.0 < h.size)
        .map(|s| {
            (
                base + s.0 as u64,
                base + (s.0 as u64 + s.1 as u64).min(h.size as u64),
            )
        })
        .collect()
}

/// Where a function at `t` without a .pdata range ends: the next known start after it, the end
/// of its code range, or [`MAX_SPAN`] on, whichever comes first. `seeds` sorted.
fn span_end(seeds: &[u64], code: &[(u64, u64)], t: u64) -> u64 {
    let next = seeds
        .get(seeds.partition_point(|&s| s <= t))
        .copied()
        .unwrap_or(u64::MAX);
    let range = code
        .iter()
        .find(|&&(lo, hi)| t >= lo && t < hi)
        .map_or(t, |r| r.1);
    next.min(range).min(t.saturating_add(MAX_SPAN))
}

/// An image's function starts with their ends, nearest to the first miss first; `seeds`: every
/// start, sorted; `descend`: the image has no .pdata, so targets outside a function start new
/// ones.
struct Starts {
    fns: Vec<(u64, u64)>,
    seeds: Vec<u64>,
    descend: bool,
}

/// Base relocation entries read at most (a large game has a few hundred thousand).
const MAX_RELOCS: usize = 1 << 21;
const REL_HIGHLOW: u16 = 3;
const REL_DIR64: u16 = 10;

/// The rvas of the pointers a base relocation directory (`dir`, its bytes) fixes up: HIGHLOW
/// entries for PE32, DIR64 for PE32+ (others are skipped), sorted.
fn reloc_sites(dir: &[u8], pe32: bool) -> Vec<u32> {
    let want = if pe32 { REL_HIGHLOW } else { REL_DIR64 };
    let mut v = Vec::new();
    let mut at = 0usize;
    while at + 8 <= dir.len() && v.len() < MAX_RELOCS {
        let page = le32(dir, at);
        let len = le32(dir, at + 4) as usize;
        if len < 8 || len > dir.len() - at {
            break;
        }
        for e in dir[at + 8..at + len].as_chunks::<2>().0 {
            let e = u16::from_le_bytes([e[0], e[1]]);
            if e >> 12 == want
                && let Some(r) = page.checked_add((e & 0xfff) as u32)
            {
                v.push(r);
            }
        }
        at += len;
    }
    v.sort_unstable();
    v.dedup();
    v
}

/// The rva a pointer at a relocation site holds (`ptr`: its bytes, 4 for PE32 and 8 for PE32+),
/// for an image at `base` that is not rebased (its pointers are this base's addresses).
fn pointer_rva(ptr: &[u8], base: u64, pe32: bool) -> u64 {
    if pe32 {
        le32(ptr, 0).wrapping_sub(base as u32) as u64
    } else {
        u64::from_le_bytes(ptr[..8].try_into().unwrap()).wrapping_sub(base)
    }
}

/// The image's function starts in its code ([`code_ranges`]) with their ends (a primary .pdata
/// entry's range; an export or the entry point without one: the start alone, or, in an image
/// without .pdata, up to the next start, [`span_end`]). An image without .pdata also takes the
/// targets of its base relocations in code that are not themselves relocated words (a jump
/// table's address is; its cases are not). None: unreadable headers.
fn starts(im: &tc::Image, first: u64) -> Option<Starts> {
    let base = im.id.base;
    let h = headers(im)?;
    let code = code_of(&h, base);
    let in_code = |rva: u64| {
        let a = base.wrapping_add(rva);
        rva != 0 && rva < h.size as u64 && code.iter().any(|&(lo, hi)| a >= lo && a < hi)
    };
    let mut rvas: Vec<(u32, u32)> = Vec::new();
    if in_code(h.entry as u64) {
        rvas.push((h.entry, h.entry));
    }
    let (er, es) = h.export;
    if er != 0
        && es >= 40
        && er.checked_add(es).is_some_and(|e| e <= h.size)
        && let Some(d) = rd(base + er as u64, 40)
    {
        let n = (le32(&d, 20) as usize).min(65536);
        let at = le32(&d, 28);
        if at != 0
            && (at as u64 + 4 * n as u64) <= h.size as u64
            && let Some(f) = rd(base + at as u64, 4 * n)
        {
            for k in 0..n {
                let rva = le32(&f, 4 * k);
                // (a forwarder's rva points into the export directory)
                if !(rva >= er && rva < er + es) && in_code(rva as u64) {
                    rvas.push((rva, rva));
                }
            }
        }
    }
    let (pr, ps) = h.exception;
    let n = (ps as usize / 12).min(MAX_PDATA);
    let mut pdata = 0usize;
    if pr != 0
        && n != 0
        && (pr as u64 + 12 * n as u64) <= h.size as u64
        && let Some(p) = rd(base + pr as u64, 12 * n)
    {
        for e in p.as_chunks::<12>().0 {
            let (begin, fend, unwind) = (le32(e, 0), le32(e, 4), le32(e, 8));
            if !in_code(begin as u64)
                || fend <= begin
                || unwind == 0
                || unwind & 1 != 0
                || unwind >= h.size
            {
                continue;
            }
            // a chained entry is a fragment of the function before it, not a start
            match rd(base + unwind as u64, 1) {
                Some(u) if (u[0] >> 3) & UNW_FLAG_CHAININFO == 0 => {
                    pdata += 1;
                    rvas.push((begin, fend.min(h.size)))
                }
                _ => {}
            }
        }
    }
    let descend = pdata == 0;
    let (rr, rs) = h.reloc;
    if descend
        && rr != 0
        && rs >= 8
        && rr.checked_add(rs).is_some_and(|e| e <= h.size)
        && let Some(d) = rd(base + rr as u64, (rs as usize).min(16 << 20))
    {
        let sites = reloc_sites(&d, h.pe32);
        let w = if h.pe32 { 4 } else { 8 };
        for &s in &sites {
            if s as u64 + w as u64 > h.size as u64 {
                continue;
            }
            let Some(ptr) = rd(base + s as u64, w) else {
                continue;
            };
            let rva = pointer_rva(&ptr, base, h.pe32);
            if in_code(rva) && sites.binary_search(&(rva as u32)).is_err() {
                rvas.push((rva as u32, rva as u32));
            }
        }
    }
    // (one per start, the widest range: a .pdata entry over an export of the same function)
    rvas.sort_unstable_by_key(|&(r, e)| (r, std::cmp::Reverse(e)));
    rvas.dedup_by_key(|x| x.0);
    let seeds: Vec<u64> = rvas.iter().map(|&(r, _)| base + r as u64).collect();
    let mut fns: Vec<(u64, u64)> = rvas
        .iter()
        .map(|&(r, e)| {
            let a = base + r as u64;
            if descend && e == r {
                (a, span_end(&seeds, &code, a))
            } else {
                (a, base + e as u64)
            }
        })
        .collect();
    fns.sort_by_key(|&(a, _)| a.abs_diff(first));
    if super::hotprof::on() {
        let hot = super::hotprof::load(&im.fid);
        if !hot.is_empty() {
            fns = prioritize_hot(base, &rvas, &seeds, &code, fns, &hot, descend, &in_code);
        }
    }
    Some(Starts {
        fns,
        seeds,
        descend,
    })
}

/// Queue `.hp` functions first in first-translation order, mapping each hot RVA to its enclosing
/// `.pdata` function (or seed) and ignoring any RVA outside clean executable non-writable code.
#[allow(
    clippy::too_many_arguments,
    reason = "internal helper over starts() locals"
)]
fn prioritize_hot(
    base: u64,
    rvas: &[(u32, u32)],
    seeds: &[u64],
    code: &[(u64, u64)],
    fns: Vec<(u64, u64)>,
    hot: &[u32],
    descend: bool,
    in_code: &dyn Fn(u64) -> bool,
) -> Vec<(u64, u64)> {
    let pdata_ranges: Vec<(u32, u32)> = rvas.iter().copied().filter(|&(r, e)| e > r).collect();
    let mut pdata_prefix_max_end: Vec<u32> = Vec::with_capacity(pdata_ranges.len());
    let mut max_end = 0u32;
    for &(_, e) in &pdata_ranges {
        max_end = max_end.max(e);
        pdata_prefix_max_end.push(max_end);
    }
    let mut seen: HashSet<u64> = HashSet::with_capacity(hot.len().min(fns.len() + 64));
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(fns.len() + hot.len().min(64));
    for &hrva in hot {
        if !in_code(hrva as u64) {
            continue;
        }
        // Enclosing primary .pdata entry (if any), checking every overlapping range.
        let mut enclosing = None;
        let mut i = pdata_ranges.partition_point(|&(r, _)| r <= hrva);
        while i > 0 {
            i -= 1;
            if pdata_prefix_max_end[i] <= hrva {
                break;
            }
            let (r, e) = pdata_ranges[i];
            if hrva < e {
                enclosing = Some((base + r as u64, base + e as u64));
                break;
            }
        }
        let mapped = if let Some(pair) = enclosing {
            pair
        } else if let Ok(i) = rvas.binary_search_by_key(&hrva, |&(r, _)| r) {
            let (r, e) = rvas[i];
            let a = base + r as u64;
            if descend && e == r {
                (a, span_end(seeds, code, a))
            } else {
                (a, base + e as u64)
            }
        } else if descend {
            let a = base + hrva as u64;
            (a, span_end(seeds, code, a))
        } else {
            let a = base + hrva as u64;
            (a, a)
        };
        if seen.insert(mapped.0) {
            out.push(mapped);
        }
    }
    for f in fns {
        if seen.insert(f.0) {
            out.push(f);
        }
    }
    out
}

/// Tests: the function starts of the image containing `a` as the worker takes them (with their
/// ends), nearest to `first` first, and whether it follows targets outside them. None: no image
/// there, or unreadable headers.
pub fn test_starts(a: u64, first: u64) -> Option<(Vec<(u64, u64)>, bool)> {
    starts(&tc::image_at(a)?, first).map(|s| (s.fns, s.descend))
}

/// Tests: (functions found by following targets, guest translations while on).
pub fn test_found() -> (u64, u64) {
    (FOUND.load(Relaxed), GUEST.load(Relaxed))
}

/// Tests: the statistics line.
pub fn test_summary() -> String {
    summary()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// On unless `VMMATE_X86_AHEAD` is exactly `0` (the all-on x86 lane's default).
    #[test]
    fn ahead_is_on_unless_exactly_0() {
        let z = Some(std::ffi::OsStr::new("0"));
        let one = Some(std::ffi::OsStr::new("1"));
        assert!(super::on_from(None));
        assert!(super::on_from(one));
        assert!(super::on_from(Some(std::ffi::OsStr::new("off"))));
        assert!(!super::on_from(z));
    }

    /// A file header and optional header from the signature on (264 bytes): `magic`, SizeOfImage
    /// 0x40000, entry 0x1234, and directories export, exception and reloc set.
    fn pe(magic: u16) -> Vec<u8> {
        let mut b = vec![0u8; 24 + 240];
        b[..4].copy_from_slice(b"PE\0\0");
        let (dirs, nat, optsz) = if magic == 0x20b {
            (112, 108, 0xf0u16)
        } else {
            (96, 92, 0xe0)
        };
        b[20..22].copy_from_slice(&optsz.to_le_bytes());
        let opt = 24;
        b[opt..opt + 2].copy_from_slice(&magic.to_le_bytes());
        b[opt + 16..opt + 20].copy_from_slice(&0x1234u32.to_le_bytes());
        b[opt + 56..opt + 60].copy_from_slice(&0x40000u32.to_le_bytes());
        b[opt + nat..opt + nat + 4].copy_from_slice(&16u32.to_le_bytes());
        for (k, (r, s)) in [
            (0, (0x3000u32, 0x100u32)),
            (3, (0x5000, 0x60)),
            (5, (0x6000, 0x20)),
        ] {
            let at = opt + dirs + 8 * k;
            b[at..at + 4].copy_from_slice(&r.to_le_bytes());
            b[at + 4..at + 8].copy_from_slice(&s.to_le_bytes());
        }
        b
    }

    #[test]
    fn headers_of_pe32_and_pe32_plus() {
        let h = parse_headers(&pe(0x20b), 0x40000).unwrap();
        assert!(!h.pe32);
        assert_eq!(
            (h.size, h.entry, h.export, h.exception, h.reloc),
            (
                0x40000,
                0x1234,
                (0x3000, 0x100),
                (0x5000, 0x60),
                (0x6000, 0x20)
            )
        );
        let h = parse_headers(&pe(0x10b), 0x40000).unwrap();
        assert!(h.pe32);
        // (PE32 has no .pdata to read: its directory 3 is ignored)
        assert_eq!(
            (h.size, h.entry, h.export, h.exception, h.reloc),
            (0x40000, 0x1234, (0x3000, 0x100), (0, 0), (0x6000, 0x20))
        );
        // SizeOfImage clamped to the mapping; an unknown magic or a short optional header
        assert_eq!(parse_headers(&pe(0x10b), 0x8000).unwrap().size, 0x8000);
        assert!(parse_headers(&pe(0x107), 0x40000).is_none());
        let mut short = pe(0x10b);
        short[20..22].copy_from_slice(&96u16.to_le_bytes());
        assert!(parse_headers(&short, 0x40000).is_none());
        // fewer directories than the reloc's index: no reloc
        let mut few = pe(0x10b);
        few[24 + 92..24 + 96].copy_from_slice(&4u32.to_le_bytes());
        assert_eq!(parse_headers(&few, 0x40000).unwrap().reloc, (0, 0));
    }

    fn block(page: u32, entries: &[u16]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend(page.to_le_bytes());
        b.extend((8 + 2 * entries.len() as u32).to_le_bytes());
        for e in entries {
            b.extend(e.to_le_bytes());
        }
        b
    }

    #[test]
    fn reloc_sites_take_the_pointer_type_of_the_width() {
        let mut d = block(0x1000, &[0x3010, 0x3004, 0xa008, 0x0000]);
        d.extend(block(0x2000, &[0x3ffc, 0xa100]));
        assert_eq!(reloc_sites(&d, true), vec![0x1004, 0x1010, 0x2ffc]);
        assert_eq!(reloc_sites(&d, false), vec![0x1008, 0x2100]);
        // a block whose size runs past the directory ends the walk; one too small ends it too
        let mut bad = block(0x1000, &[0x3010]);
        bad[4..8].copy_from_slice(&64u32.to_le_bytes());
        assert!(reloc_sites(&bad, true).is_empty());
        let mut tiny = block(0x1000, &[0x3010]);
        tiny[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert!(reloc_sites(&tiny, true).is_empty());
    }

    #[test]
    fn pointer_rvas_of_both_widths() {
        assert_eq!(
            pointer_rva(&0x0040_1230u32.to_le_bytes(), 0x40_0000, true),
            0x1230
        );
        // (a test image above 4 GiB: the low half is what a PE32 pointer holds)
        let base = 0x7_0040_0000u64;
        assert_eq!(
            pointer_rva(&0x0040_1230u32.to_le_bytes(), base, true),
            0x1230
        );
        assert_eq!(
            pointer_rva(&(base + 0x1230).to_le_bytes(), base, false),
            0x1230
        );
        // below the base: a huge rva, which no image holds
        assert!(pointer_rva(&0x0030_0000u32.to_le_bytes(), 0x40_0000, true) > u32::MAX as u64 / 2);
    }

    #[test]
    fn a_function_without_pdata_runs_to_the_next_start() {
        let code = [(0x1000, 0x9000), (0x20000, 0x30000)];
        let seeds = [0x1000, 0x1400, 0x8f00, 0x20000];
        assert_eq!(span_end(&seeds, &code, 0x1000), 0x1400);
        assert_eq!(span_end(&seeds, &code, 0x1200), 0x1400);
        // the code range ends first
        assert_eq!(span_end(&seeds, &code, 0x8f00), 0x9000);
        // no start after it: MAX_SPAN, then the range's end
        assert_eq!(
            span_end(&seeds, &code, 0x20000),
            0x20000 + MAX_SPAN.min(0x10000)
        );
        assert_eq!(span_end(&[], &code, 0x2000), 0x9000);
        assert_eq!(span_end(&[], &[(0, 1 << 30)], 0x2000), 0x2000 + MAX_SPAN);
    }

    #[test]
    fn prioritize_hot_descend_queues_internal_fn_directly_and_checks_overlapping_pdata() {
        let base = 0x1_0000_0000u64;
        let code = [(base + 0x1000, base + 0x20000)];
        let in_code = |rva: u64| (0x1000..0x20000).contains(&rva);

        // PE32 / descend mode: cold seeds at 0x1000 and 0x8000; hot internal function at 0x2400
        // (within MAX_SPAN of earlier seed 0x1000) must be queued directly at 0x2400..0x8000, not
        // collapsed onto 0x1000.
        let rvas_desc = [(0x1000u32, 0x1000u32), (0x8000, 0x8000)];
        let seeds_desc = [base + 0x1000, base + 0x8000];
        let fns_desc = vec![
            (base + 0x1000, base + 0x8000),
            (base + 0x8000, base + 0x18000),
        ];
        let out = prioritize_hot(
            base,
            &rvas_desc,
            &seeds_desc,
            &code,
            fns_desc,
            &[0x2400],
            true,
            &in_code,
        );
        assert_eq!(
            out[0],
            (base + 0x2400, base + 0x8000),
            "internal PE32 hot function must not collapse onto prior seed"
        );
        assert_eq!(out[1], (base + 0x1000, base + 0x8000));
        assert_eq!(out[2], (base + 0x8000, base + 0x18000));

        // Overlapping .pdata ranges: outer [0x1000, 0x3000) and inner [0x1200, 0x1400).
        // Hot RVA 0x2000 is after inner's end, so idx-1 is [0x1200, 0x1400) which misses it,
        // while scanning all overlapping ranges finds [0x1000, 0x3000).
        let rvas_pdata = [(0x1000u32, 0x3000u32), (0x1200, 0x1400), (0x4000, 0x4200)];
        let seeds_pdata = [base + 0x1000, base + 0x1200, base + 0x4000];
        let fns_pdata = vec![
            (base + 0x4000, base + 0x4200),
            (base + 0x1200, base + 0x1400),
            (base + 0x1000, base + 0x3000),
        ];
        let out_p = prioritize_hot(
            base,
            &rvas_pdata,
            &seeds_pdata,
            &code,
            fns_pdata,
            &[0x2000, 0x1280],
            false,
            &in_code,
        );
        assert_eq!(
            out_p[0],
            (base + 0x1000, base + 0x3000),
            "hot RVA inside outer overlapping .pdata range must map to outer range"
        );
        assert_eq!(
            out_p[1],
            (base + 0x1200, base + 0x1400),
            "hot RVA inside inner overlapping .pdata range must map to inner range"
        );
        assert_eq!(out_p[2], (base + 0x4000, base + 0x4200));
    }
}
