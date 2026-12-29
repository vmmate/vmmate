//! Function seeds for tier-1 function units (TIER3 WP-F, docs/designs/x86-tier3-funcseed.md).
//!
//! [`plan_at`] answers, at a guest miss, whether a unit (WP-D, translate/unit.rs) forms at
//! that address and over which guest range; [`lookup`] answers which known function holds an
//! address. Both come from a per-image index built off the guest's path from
//! `vmmate-x86-funcdisc`: x64 extents from .pdata with chained unwind, the guard
//! table and exports as entries; i386 (and x64 code without unwind info) from relocations,
//! exports and direct call targets by recursive descent.
//!
//! Policy (stage 1): a unit forms at the first miss of a known function entry, with no counter
//! (x64); i386 forms units only at hot entries (`Jit::unit_hot`, x86-unit.md §7), so it asks here
//! only at a tier-up. The index is built by one background worker, queued at the image's first
//! question (indexing never starts at map time); questions before it is ready take WP-D's own
//! rule. An address inside a known function that is not its entry, or
//! in a function discovery refused (overlapping or obfuscated code), keeps blocks (or a REGION
//! region). Where discovery has no answer (code outside every image, an image whose index is
//! not ready or failed, an address its index holds no function at: code discovery missed, or
//! that an unpacker wrote after indexing), a direct CALL target ([`note_calls`]) gets a 4 KiB
//! window, REGION's rule; anywhere else seeding knows nothing ([`Seeded::Unknown`]) and WP-D's
//! `form` keeps its own window around the miss.
//!
//! The extent bounds a unit's decode; it is never a correctness input: the unit's translator
//! decodes the bytes there now, and everything outside it is an ordinary exit. A stale index
//! (patched code) costs speed, not correctness.
//!
//! Locks: [`plan_at`] runs under the translation lock and takes the translation cache's image
//! state and then this module's registry, one after the other, never nested. The worker takes
//! only the registry, briefly, and never the translation lock.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use vmmate_x86_funcdisc as fd;

use super::tcfile::ImageId;
use super::translate::unit::UnitPlan;
use super::{Config, Jit, code_avail, tc, xcopy};

/// The window a direct CALL target gets without discovery (REGION's forward window).
pub(crate) const WINDOW: u64 = 4096;
/// Images larger than this are not indexed (their misses keep blocks or windows): the worker's
/// copy is this big at most (a guest-controlled SizeOfImage).
const MAX_IMAGE: u64 = 64 << 20;
/// Images waiting for the worker at most; past it an image is not indexed.
const MAX_JOBS: usize = 64;
/// Direct CALL targets remembered at most; the set starts over when full.
const MAX_CALLS: usize = 1 << 16;

/// How sure discovery is of a function, weakest first.
#[allow(dead_code, reason = "Seed and Unwind come from the discovery crate")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Confidence {
    /// No discovery: a direct CALL target with a [`WINDOW`] (REGION's rule).
    Window,
    /// An entry from a seed (exports, the entry point, the guard table, relocations, direct call
    /// and tail-call targets), its extent from the decoded CFG.
    Seed,
    /// Entry and extent from unwind data (x64 .pdata, chained unwind).
    Unwind,
}

/// Tests ([`test_window_all`]): every miss without discovery gets [`WINDOW`] on both sides of
/// it, not only a direct CALL target's (WP-D's unit kernels run from test buffers).
static WINDOW_ALL: AtomicBool = AtomicBool::new(false);

/// Is seeding on in this process: was a UNIT-on Jit made ([`enable`]) or a CALL target recorded?
/// Only then does [`stats_line`] report, so a UNIT=0 run's statistics stay as they were (a
/// UNIT-on process that never misses reports a line of zeros).
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// A known function holding an address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FuncInfo {
    pub entry: u64,
    /// The guest range a unit at `entry` may decode: the hull of the function's ranges when no
    /// other function's range lies inside it, else its range holding the entry (always known
    /// here; Option in the interface for callers that may not know one).
    pub extent: Option<Range<u64>>,
    pub confidence: Confidence,
}

/// A function as discovery reports it.
#[derive(Clone, Debug)]
pub(crate) struct Seed {
    pub entry: u64,
    /// Ascending, disjoint byte ranges (unwind ranges, or the CFG's blocks).
    pub ranges: Vec<(u64, u64)>,
    pub confidence: Confidence,
    /// Discovery refused it (overlapping or obfuscated code): its ranges keep blocks.
    pub refused: bool,
}

/// One contiguous range of a function, with its function's entry and extent.
#[derive(Clone, Copy, Debug)]
struct Span {
    lo: u64,
    hi: u64,
    entry: u64,
    ext: (u64, u64),
    conf: Confidence,
    /// Discovery refused it, or its ranges overlap another function's: misses there keep
    /// blocks.
    refused: bool,
}

/// An image's functions: their ranges, sorted and disjoint.
#[derive(Default, Debug)]
pub(crate) struct Index {
    spans: Vec<Span>,
}

impl Index {
    /// The index of `seeds` in an image whose code is `code` (its executable, not writable
    /// sections). A function whose entry lies outside its own ranges or whose ranges leave the
    /// code is dropped; two functions whose ranges overlap are both refused (kept as refused
    /// spans, so their misses keep blocks), as is a seed discovery refused itself.
    pub(crate) fn build(seeds: &[Seed], code: &[(u64, u64)]) -> Index {
        let in_code = |lo: u64, hi: u64| code.iter().any(|&(a, b)| lo >= a && hi <= b);
        let mut refused: Vec<bool> = seeds.iter().map(|s| s.refused).collect();
        let mut raw: Vec<(u64, u64, usize)> = Vec::new();
        for (k, s) in seeds.iter().enumerate() {
            let ok = !s.ranges.is_empty()
                && s.ranges.iter().all(|&(lo, hi)| lo < hi && in_code(lo, hi))
                && s.ranges.windows(2).all(|w| w[0].1 <= w[1].0)
                && s.ranges
                    .iter()
                    .any(|&(lo, hi)| s.entry >= lo && s.entry < hi);
            if ok {
                raw.extend(s.ranges.iter().map(|&(lo, hi)| (lo, hi, k)));
            }
        }
        raw.sort_unstable();
        // overlaps between functions (and the same range listed twice) refuse both
        let mut reach: Option<(u64, usize)> = None;
        for &(lo, hi, k) in &raw {
            if let Some((end, j)) = reach
                && lo < end
            {
                refused[k] = true;
                refused[j] = true;
            }
            if reach.is_none_or(|(end, _)| hi > end) {
                reach = Some((hi, k));
            }
        }
        let mut kept: Vec<(u64, u64, usize)> = Vec::with_capacity(raw.len());
        for &(lo, hi, k) in &raw {
            // (a refused overlap: the first range keeps the place, both are refused)
            if kept.last().is_none_or(|l| lo >= l.1) {
                kept.push((lo, hi, k));
            }
        }
        // (once per function: one with many ranges would cost its range count squared)
        let mut ext: Vec<Option<(u64, u64)>> = vec![None; seeds.len()];
        let spans = kept
            .iter()
            .map(|&(lo, hi, k)| {
                let s = &seeds[k];
                let e = *ext[k].get_or_insert_with(|| {
                    let hull = (s.ranges[0].0, s.ranges[s.ranges.len() - 1].1);
                    let at = kept.partition_point(|t| t.1 <= hull.0);
                    let alone = kept[at..]
                        .iter()
                        .take_while(|t| t.0 < hull.1)
                        .all(|t| t.2 == k);
                    let home = s
                        .ranges
                        .iter()
                        .copied()
                        .find(|&(a, b)| s.entry >= a && s.entry < b)
                        .unwrap_or((lo, hi));
                    if alone { hull } else { home }
                });
                Span {
                    lo,
                    hi,
                    entry: s.entry,
                    ext: e,
                    conf: s.confidence,
                    refused: refused[k],
                }
            })
            .collect();
        Index { spans }
    }

    fn at(&self, rip: u64) -> Option<&Span> {
        let k = self.spans.partition_point(|s| s.lo <= rip);
        self.spans[..k].last().filter(|s| rip < s.hi)
    }

    /// The known function holding `rip` (None: none, or a refused one).
    pub(crate) fn function_at(&self, rip: u64) -> Option<FuncInfo> {
        self.at(rip).filter(|s| !s.refused).map(|s| FuncInfo {
            entry: s.entry,
            extent: Some(s.ext.0..s.ext.1),
            confidence: s.conf,
        })
    }

    /// The plan for a miss at `rip` from this index, and the counter that says why not.
    fn plan(&self, rip: u64) -> Result<Range<u64>, &'static AtomicU64> {
        match self.at(rip) {
            Some(s) if s.refused => Err(&REFUSED),
            Some(s) if s.entry != rip => Err(&INSIDE),
            Some(s) => Ok(s.ext.0..s.ext.1),
            None => Err(&UNKNOWN),
        }
    }

    /// Functions indexed (refused ones included).
    pub(crate) fn functions(&self) -> usize {
        let mut e: Vec<u64> = self.spans.iter().map(|s| s.entry).collect();
        e.sort_unstable();
        e.dedup();
        e.len()
    }
}

/// What the registry knows of one image.
enum Slot {
    /// Queued or being discovered.
    Building,
    Ready(Arc<Index>),
    /// Unreadable headers, too large, or discovery failed: no discovery for its misses.
    Failed,
}

#[derive(Default)]
struct Reg {
    /// By image base: the image identity the slot was made for, and the slot.
    images: BTreeMap<u64, (ImageId, Slot)>,
    jobs: VecDeque<tc::Image>,
    started: bool,
    running: bool,
    calls: HashSet<u64>,
}

static REG: Mutex<Option<Reg>> = Mutex::new(None);
static WAKE: Condvar = Condvar::new();
static IDLE: Condvar = Condvar::new();

fn reg() -> MutexGuard<'static, Option<Reg>> {
    REG.lock().unwrap_or_else(|e| e.into_inner())
}

/// Counters (the `funcseed:` line of [`summary`]).
static PLANNED: AtomicU64 = AtomicU64::new(0);
static WINDOWS: AtomicU64 = AtomicU64::new(0);
static INSIDE: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static UNKNOWN: AtomicU64 = AtomicU64::new(0);
static PENDING: AtomicU64 = AtomicU64::new(0);
static IMAGES: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static FUNCS: AtomicU64 = AtomicU64::new(0);
static BUILD_NS: AtomicU64 = AtomicU64::new(0);
static BUDGET: AtomicU64 = AtomicU64::new(0);
static WORK_INSNS: AtomicU64 = AtomicU64::new(0);

/// Direct CALLs to `targets` were translated (one block's): without discovery, a unit may form
/// there. The registry is taken once, and not at all for a block without one.
pub(crate) fn note_calls(targets: impl IntoIterator<Item = u64>) {
    let mut t = targets.into_iter().peekable();
    if t.peek().is_none() {
        return;
    }
    ACTIVE.store(true, Relaxed);
    let mut g = reg();
    let r = g.get_or_insert_with(Reg::default);
    for target in t {
        if r.calls.len() >= MAX_CALLS {
            r.calls.clear();
        }
        r.calls.insert(target);
    }
}

/// Seeding is on in this process (a Jit with units on was made): image notifications queue
/// discovery from now on.
pub(crate) fn enable() {
    ACTIVE.store(true, Relaxed);
}

/// What seeding answers at a miss ([`plan_unit`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Seeded {
    /// Form this unit: a function from its image's index, or a direct CALL target's window
    /// where no index answers.
    Unit(UnitPlan),
    /// The image's index keeps blocks here: inside a function, or in one discovery refused.
    Blocks,
    /// Seeding knows nothing here (no image, its index not ready or failed, no function at it in
    /// the index, not a CALL target) or does not apply (units off, single-step, an exit, native
    /// code): the caller's own rule.
    Unknown,
}

/// The unit to form at `rip` (a miss): [`plan_at`] under `cfg`'s unit cap.
pub(crate) fn plan_unit(j: &Jit, rip: u64, cfg: &Config) -> Seeded {
    if cfg.single_step {
        return Seeded::Unknown;
    }
    let cap = cfg.unit_cap.min(super::UNIT_CAP_MAX);
    let top = if cfg.bits32 { 1 << 32 } else { u64::MAX };
    match plan_at(j, rip, cap) {
        None => Seeded::Unknown,
        Some(e) => e
            .map(|e| e.start..e.end.min(top))
            .filter(|e| e.start < e.end)
            .map_or(Seeded::Blocks, |extent| {
                Seeded::Unit(UnitPlan {
                    entry: rip,
                    extent: Some(extent),
                    cap,
                })
            }),
    }
}

/// The function holding `rip`, if discovery knows one ([`lookup`]).
#[allow(
    dead_code,
    reason = "TIER3 stage 1: no caller yet (stage 2 tier-up reads it)"
)]
pub(crate) fn function_at(j: &Jit, rip: u64) -> Option<FuncInfo> {
    lookup(j, rip)
}

/// The plan for a miss at `rip` under a unit cap of `cap` guest instructions (0: units off):
/// Some(Some) the guest range the unit at `rip` may decode, Some(None) blocks (the image's
/// index), None nothing known or units do not apply. See the module comment for the policy.
fn plan_at(jit: &Jit, rip: u64, cap: u32) -> Option<Option<Range<u64>>> {
    if cap == 0 || jit.is_exit(rip) || jit.native_at(rip).is_some() {
        return None;
    }
    plan_seeded(rip)
}

/// [`plan_at`] past its checks of the translator's own state (exits, native code).
fn plan_seeded(rip: u64) -> Option<Option<Range<u64>>> {
    let im = tc::image_at(rip);
    let mut g = reg();
    let r = g.get_or_insert_with(Reg::default);
    let mut end = u64::MAX;
    if let Some(im) = im {
        end = im.end;
        match r.images.get(&im.id.base) {
            Some((id, Slot::Ready(ix))) if *id == im.id => match ix.plan(rip) {
                Ok(e) => {
                    PLANNED.fetch_add(1, Relaxed);
                    return Some(Some(e));
                }
                // (no function here: code discovery missed or that was written after indexing;
                // the rules without discovery apply, so an unpacked image still forms units)
                Err(why) if std::ptr::eq(why, &UNKNOWN) => {
                    UNKNOWN.fetch_add(1, Relaxed);
                }
                Err(why) => {
                    why.fetch_add(1, Relaxed);
                    return Some(None);
                }
            },
            Some((id, Slot::Building)) if *id == im.id => {
                PENDING.fetch_add(1, Relaxed);
            }
            Some((id, Slot::Failed)) if *id == im.id => {}
            _ => queue(r, im),
        }
    }
    if WINDOW_ALL.load(Relaxed) {
        WINDOWS.fetch_add(1, Relaxed);
        return Some(Some(
            rip.saturating_sub(WINDOW)..rip.saturating_add(WINDOW).min(end),
        ));
    }
    if !r.calls.contains(&rip) {
        return None;
    }
    WINDOWS.fetch_add(1, Relaxed);
    Some(Some(rip..rip.saturating_add(WINDOW).min(end)))
}

/// The known function holding `rip`: from its image's index, else a [`Confidence::Window`] at
/// a direct CALL target. None: unknown, refused, or its image's index is not ready.
fn lookup(jit: &Jit, rip: u64) -> Option<FuncInfo> {
    if jit.is_exit(rip) || jit.native_at(rip).is_some() {
        return None;
    }
    let im = tc::image_at(rip);
    let mut g = reg();
    let r = g.get_or_insert_with(Reg::default);
    let mut end = u64::MAX;
    if let Some(im) = im {
        end = im.end;
        match r.images.get(&im.id.base) {
            Some((id, Slot::Ready(ix))) if *id == im.id => return ix.function_at(rip),
            Some((id, _)) if *id == im.id => {}
            _ => queue(r, im),
        }
    }
    r.calls.contains(&rip).then(|| FuncInfo {
        entry: rip,
        extent: Some(rip..rip.saturating_add(WINDOW).min(end)),
        confidence: Confidence::Window,
    })
}

/// Queue `im` for discovery (its slot becomes Building; an old slot at its base is replaced).
/// With the queue full it gets no slot, so a later miss queues it again.
fn queue(r: &mut Reg, im: tc::Image) {
    if im.end.saturating_sub(im.id.base) > MAX_IMAGE {
        r.images.insert(im.id.base, (im.id, Slot::Failed));
        FAILED.fetch_add(1, Relaxed);
        return;
    }
    if r.jobs.len() >= MAX_JOBS {
        PENDING.fetch_add(1, Relaxed);
        return;
    }
    r.images.insert(im.id.base, (im.id, Slot::Building));
    r.jobs.retain(|j| j.id.base != im.id.base);
    r.jobs.push_back(im);
    if !r.started {
        r.started = true;
        if !spawn() {
            r.started = false;
            r.jobs.clear();
            r.images.insert(im.id.base, (im.id, Slot::Failed));
            FAILED.fetch_add(1, Relaxed);
            return;
        }
    }
    WAKE.notify_one();
}

fn spawn() -> bool {
    // SAFETY: plain libc signal-mask calls on this thread; the new thread inherits the
    // all-blocked mask (Wine's handlers look up a TEB a host thread has none of) and unblocks
    // the synchronous fault signals itself (xcopy's recovery); this one gets its own back.
    unsafe {
        let mut all: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut old);
        let r = std::thread::Builder::new()
            .name("vmm-x86-funcseed".into())
            .spawn(worker);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        r.is_ok()
    }
}

fn worker() {
    super::ahead::unblock_faults();
    super::ahead::background_qos();
    loop {
        let im = {
            let mut g = reg();
            loop {
                let r = g.get_or_insert_with(Reg::default);
                if let Some(im) = r.jobs.pop_front() {
                    r.running = true;
                    break im;
                }
                r.running = false;
                IDLE.notify_all();
                g = WAKE.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        };
        let t = Instant::now();
        let ix = index_image(&im);
        BUILD_NS.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        let mut g = reg();
        let r = g.get_or_insert_with(Reg::default);
        // (the image went away or was replaced while it was read: its new slot stays)
        if let Some((id, slot @ Slot::Building)) = r.images.get_mut(&im.id.base)
            && *id == im.id
        {
            *slot = match ix {
                Some(ix) => {
                    IMAGES.fetch_add(1, Relaxed);
                    FUNCS.fetch_add(ix.functions() as u64, Relaxed);
                    Slot::Ready(Arc::new(ix))
                }
                None => {
                    FAILED.fetch_add(1, Relaxed);
                    Slot::Failed
                }
            };
        }
    }
}

/// `im`'s index: a fault-safe copy of the mapped image (unreadable pages read as zeros), its
/// functions from discovery, kept to its code. None: no code, or discovery failed.
fn index_image(im: &tc::Image) -> Option<Index> {
    let code = super::ahead::code_ranges(im)?;
    if code.is_empty() {
        return None;
    }
    let base = im.id.base;
    let size = im.end.checked_sub(base)?.min(MAX_IMAGE) as usize;
    let mut buf = vec![0u8; size];
    for (k, page) in buf.chunks_mut(4096).enumerate() {
        let at = base + 4096 * k as u64;
        // (code_avail answers at most an instruction's length: 0 means unreadable)
        if code_avail(at) == 0 || !xcopy::copy(page, at) {
            page.fill(0);
        }
    }
    let seeds = discover(&buf, base)?;
    Some(Index::build(&seeds, &code))
}

/// The functions `vmmate-x86-funcdisc` finds in the image mapped at `base` (`img`: its bytes
/// as mapped, offset == RVA).
/// When discovery runs out of its work budget the list is partial: the functions it has are
/// still planned at, and the image is counted in the statistics line.
fn discover(img: &[u8], base: u64) -> Option<Vec<Seed>> {
    let m = fd::PeMemory::from_mapped(img, base).ok()?;
    let a = fd::analyze(&m, &fd::Options::default());
    WORK_INSNS.fetch_add(a.stats.work_insns, Relaxed);
    if a.stats.out_of_budget {
        BUDGET.fetch_add(1, Relaxed);
    }
    Some(a.functions.into_iter().map(seed_of).collect())
}

/// A function is planned at only from Medium confidence up (a direct call target, or image
/// metadata); a weaker one (a code-pointer hint, a tail-call target), a conflict, an import
/// thunk or a truncated CFG (its extent is only a prefix) is refused, so its bytes keep blocks
/// and no unit's extent covers them.
fn seed_of(f: fd::Function) -> Seed {
    use vmmate_x86_funcdisc::{Flags, Sources};
    Seed {
        entry: f.entry,
        confidence: if f.sources.intersects(Sources::UNWIND) {
            Confidence::Unwind
        } else {
            Confidence::Seed
        },
        refused: f.confidence < fd::Confidence::Medium
            || f.flags.contains(Flags::CONFLICT)
            || f.flags.contains(Flags::IMPORT_THUNK)
            || f.flags.contains(Flags::TRUNCATED),
        ranges: f.ranges,
    }
}

/// The `funcseed:` statistics line, once seeding is on in this process (see [`ACTIVE`]).
pub fn stats_line() -> Option<String> {
    ACTIVE.load(Relaxed).then(summary)
}

/// The statistics line.
fn summary() -> String {
    format!(
        "funcseed: images {} (failed {} out of budget {}) functions {} work {} insns build {} \
         ms; misses planned {} windows {} inside {} refused {} unknown {} pending {}",
        IMAGES.load(Relaxed),
        FAILED.load(Relaxed),
        BUDGET.load(Relaxed),
        FUNCS.load(Relaxed),
        WORK_INSNS.load(Relaxed),
        BUILD_NS.load(Relaxed) / 1_000_000,
        PLANNED.load(Relaxed),
        WINDOWS.load(Relaxed),
        INSIDE.load(Relaxed),
        REFUSED.load(Relaxed),
        UNKNOWN.load(Relaxed),
        PENDING.load(Relaxed),
    )
}

/// Tests: wait until the worker has no job (false: still busy after `timeout`).
pub fn test_idle(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut g = reg();
    loop {
        if !g.as_ref().is_some_and(|r| r.running || !r.jobs.is_empty()) {
            return true;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        g = IDLE
            .wait_timeout(g, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// Tests: every miss without discovery gets a window around it (see [`WINDOW_ALL`]).
#[cfg(feature = "test-hooks")]
pub fn test_window_all(on: bool) {
    WINDOW_ALL.store(on, Relaxed);
}

/// Tests: the guest range a unit at `rip` would decode (as [`plan_unit`] past its checks of
/// the translator's exits and native code).
pub fn test_plan(rip: u64) -> Option<Range<u64>> {
    plan_seeded(rip).flatten()
}

/// Tests: the image at `base`'s plannable functions as (entry, extent) in address order, once
/// its index is ready (None before, or when it failed).
pub fn test_entries(base: u64) -> Option<Vec<(u64, Range<u64>)>> {
    let g = reg();
    let Some((_, Slot::Ready(ix))) = g.as_ref()?.images.get(&base) else {
        return None;
    };
    let mut v: Vec<(u64, Range<u64>)> = ix
        .spans
        .iter()
        .filter(|s| !s.refused && s.entry >= s.lo && s.entry < s.hi)
        .map(|s| (s.entry, s.ext.0..s.ext.1))
        .collect();
    v.dedup();
    Some(v)
}

/// A unit as (entry, extent, cap).
pub type TestUnit = (u64, Option<Range<u64>>, u32);

/// Tests: what [`plan_unit`] answers at `rip` under `cfg`: Ok(Some) a unit, Ok(None) blocks,
/// Err(()) nothing known (WP-D's form falls back to its own window).
#[allow(
    clippy::result_unit_err,
    reason = "a test hook: Err carries no more than Seeded::Unknown"
)]
pub fn test_plan_unit(j: &Jit, rip: u64, cfg: &Config) -> Result<Option<TestUnit>, ()> {
    match plan_unit(j, rip, cfg) {
        Seeded::Unit(p) => Ok(Some((p.entry, p.extent, p.cap))),
        Seeded::Blocks => Ok(None),
        Seeded::Unknown => Err(()),
    }
}

/// Tests: is `target` a recorded direct CALL target?
pub fn test_called(target: u64) -> bool {
    reg().as_ref().is_some_and(|r| r.calls.contains(&target))
}

/// Tests: the statistics line.
pub fn test_summary() -> String {
    summary()
}

/// Tests: the line the VMMATE_X86_TC_STATS report prints (None: seeding never ran).
pub fn test_stats_line() -> Option<String> {
    stats_line()
}

/// Tests: forget every image, call target and counter.
pub fn test_reset() {
    if let Some(r) = reg().as_mut() {
        r.images.clear();
        r.jobs.clear();
        r.calls.clear();
    }
    for c in [
        &PLANNED,
        &WINDOWS,
        &INSIDE,
        &REFUSED,
        &UNKNOWN,
        &PENDING,
        &IMAGES,
        &FAILED,
        &FUNCS,
        &BUILD_NS,
        &BUDGET,
        &WORK_INSNS,
    ] {
        c.store(0, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed(entry: u64, ranges: &[(u64, u64)], c: Confidence) -> Seed {
        Seed {
            entry,
            ranges: ranges.to_vec(),
            confidence: c,
            refused: false,
        }
    }

    const CODE: &[(u64, u64)] = &[(0x1000, 0x9000)];

    #[test]
    fn entries_and_extents() {
        let ix = Index::build(
            &[
                seed(0x1000, &[(0x1000, 0x1100)], Confidence::Unwind),
                seed(
                    0x1100,
                    &[(0x1100, 0x1180), (0x1400, 0x1420)],
                    Confidence::Unwind,
                ),
                seed(0x1200, &[(0x1200, 0x1300)], Confidence::Seed),
            ],
            CODE,
        );
        assert_eq!(ix.functions(), 3);
        let f = ix.function_at(0x1000).unwrap();
        assert_eq!((f.entry, f.extent), (0x1000, Some(0x1000..0x1100)));
        // a chained fragment answers for its function; another function inside the hull
        // limits the extent to the range holding the entry
        let f = ix.function_at(0x1410).unwrap();
        assert_eq!((f.entry, f.extent), (0x1100, Some(0x1100..0x1180)));
        assert_eq!(ix.function_at(0x1180), None);
        assert_eq!(ix.function_at(0x12ff).unwrap().entry, 0x1200);
        assert_eq!(ix.function_at(0x0fff), None);
        assert_eq!(ix.function_at(0x9000), None);
        assert_eq!(ix.plan(0x1100).ok(), Some(0x1100..0x1180));
        assert!(ix.plan(0x1104).is_err());
    }

    #[test]
    fn hull_when_alone() {
        let ix = Index::build(
            &[seed(
                0x2000,
                &[(0x2000, 0x2040), (0x2050, 0x2090)],
                Confidence::Seed,
            )],
            CODE,
        );
        assert_eq!(ix.function_at(0x2000).unwrap().extent, Some(0x2000..0x2090));
        // the padding between its ranges belongs to nobody
        assert_eq!(ix.function_at(0x2048), None);
        assert_eq!(ix.plan(0x2000).ok(), Some(0x2000..0x2090));
    }

    #[test]
    fn entry_above_a_loop_head() {
        // (a function whose first range starts below its entry: a loop head below it)
        let ix = Index::build(&[seed(0x2100, &[(0x20f0, 0x2180)], Confidence::Seed)], CODE);
        assert_eq!(ix.plan(0x2100).ok(), Some(0x20f0..0x2180));
        assert!(ix.plan(0x20f0).is_err());
    }

    #[test]
    fn overlaps_are_refused() {
        let ix = Index::build(
            &[
                seed(0x3000, &[(0x3000, 0x3080)], Confidence::Unwind),
                seed(0x3040, &[(0x3040, 0x30c0)], Confidence::Seed),
                seed(0x3100, &[(0x3100, 0x3140)], Confidence::Unwind),
            ],
            CODE,
        );
        assert_eq!(ix.function_at(0x3000), None);
        assert_eq!(ix.function_at(0x3050), None);
        assert!(ix.at(0x3000).unwrap().refused);
        assert!(ix.plan(0x3000).is_err());
        assert_eq!(ix.function_at(0x3100).unwrap().entry, 0x3100);
    }

    #[test]
    fn malformed_seeds_are_dropped() {
        let ix = Index::build(
            &[
                // entry outside its ranges
                seed(0x4000, &[(0x4010, 0x4020)], Confidence::Unwind),
                // leaves the code
                seed(0x8f00, &[(0x8f00, 0x9100)], Confidence::Unwind),
                // descending ranges
                seed(
                    0x5000,
                    &[(0x5000, 0x5010), (0x4f00, 0x4f10)],
                    Confidence::Unwind,
                ),
                // empty range
                seed(0x6000, &[(0x6000, 0x6000)], Confidence::Unwind),
                Seed {
                    refused: true,
                    ..seed(0x7000, &[(0x7000, 0x7010)], Confidence::Seed)
                },
            ],
            CODE,
        );
        for a in [0x4010, 0x8f00, 0x5000, 0x4f00, 0x6000] {
            assert_eq!(ix.function_at(a), None, "{a:#x}");
        }
        // refused by discovery: no function there, and no unit
        assert_eq!(ix.function_at(0x7000), None);
        assert!(ix.plan(0x7000).is_err());
    }

    #[test]
    fn same_range_twice_is_refused() {
        let ix = Index::build(
            &[
                seed(0x1000, &[(0x1000, 0x1010)], Confidence::Unwind),
                seed(0x1000, &[(0x1000, 0x1010)], Confidence::Unwind),
            ],
            CODE,
        );
        assert_eq!(ix.function_at(0x1000), None);
    }

    /// The translator's own state comes first: units off, an exit or native (ARM64EC) code
    /// plan nothing, even at a recorded CALL target; otherwise the target gets its window.
    #[test]
    fn exits_and_native_code_plan_nothing() {
        let t = 0x7e57_0000_1000u64;
        note_calls([t, t + 0x100, t + 0x200]);
        let mut j = Jit::new(Config::default());
        let on = Config {
            unit_cap: super::super::UNIT_CAP_DEFAULT,
            ..Config::default()
        };
        let unit = |s: Seeded| match s {
            Seeded::Unit(p) => p,
            s => panic!("{s:?}"),
        };
        assert_eq!(plan_unit(&j, t, &Config::default()), Seeded::Unknown);
        let p = unit(plan_unit(&j, t, &on));
        assert_eq!((p.entry, p.extent, p.cap), (t, Some(t..t + WINDOW), 512));
        let capped = Config {
            unit_cap: 1 << 20,
            ..Config::default()
        };
        assert_eq!(
            unit(plan_unit(&j, t, &capped)).cap,
            super::super::UNIT_CAP_MAX
        );
        j.add_exit(t + 0x100);
        assert_eq!(plan_unit(&j, t + 0x100, &on), Seeded::Unknown);
        j.set_native_check(std::sync::Arc::new(move |a| a == t + 0x200));
        assert_eq!(plan_unit(&j, t + 0x200, &on), Seeded::Unknown);
        assert_eq!(function_at(&j, t + 0x200), None);
        let f = function_at(&j, t).unwrap();
        assert_eq!((f.entry, f.confidence), (t, Confidence::Window));
        // not a CALL target, no image: the caller's own rule
        assert_eq!(plan_unit(&j, t + 0x300, &on), Seeded::Unknown);
        // single-step translations never form units
        let step = Config {
            single_step: true,
            ..on
        };
        assert_eq!(plan_unit(&j, t, &step), Seeded::Unknown);
    }

    /// i386: a window never runs past 4 GiB (a CALL target in the last page keeps the bytes up
    /// to the top of the 32-bit address space), and the same target in 64-bit code keeps 4 KiB.
    #[test]
    fn i386_windows_end_at_4_gib() {
        let t = 0xffff_f800u64;
        note_calls([t, 0xffff_ffff]);
        let j = Jit::new(Config::default());
        let on = Config {
            unit_cap: 64,
            ..Config::default()
        };
        let on32 = Config { bits32: true, ..on };
        let unit = |s: Seeded| match s {
            Seeded::Unit(p) => p,
            s => panic!("{s:?}"),
        };
        assert_eq!(unit(plan_unit(&j, t, &on32)).extent, Some(t..1 << 32));
        assert_eq!(unit(plan_unit(&j, t, &on)).extent, Some(t..t + WINDOW));
        let last = unit(plan_unit(&j, 0xffff_ffff, &on32));
        assert_eq!((last.extent, last.cap), (Some(0xffff_ffff..1 << 32), 64));
    }

    /// Adversarial seeds (discovery runs on guest-controlled images): random entries and ranges,
    /// unsorted, empty, reversed, overlapping and at the top of the address space, never panic,
    /// and the index keeps its invariants: spans sorted and disjoint, every plan holds its miss
    /// is the extent of the function entered there, which holds the miss (and may start below
    /// it: a loop head above the entry).
    #[test]
    fn adversarial_seeds_keep_the_invariants() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n.max(1)
        };
        for round in 0..2000u64 {
            let top = round % 3 == 0;
            let base = if top { u64::MAX - 0x4000 } else { 0x1_0000 };
            let at = |o: u64| base.saturating_add(o);
            let code = vec![(at(0), at(0x2000)), (at(0x2800), at(0x3fff))];
            let seeds: Vec<Seed> = (0..rnd(10))
                .map(|_| {
                    let ranges = (0..rnd(4))
                        .map(|_| {
                            let lo = at(rnd(0x4100));
                            (lo, lo.saturating_add(rnd(0x300)).saturating_sub(rnd(2)))
                        })
                        .collect::<Vec<_>>();
                    Seed {
                        entry: at(rnd(0x4100)),
                        ranges,
                        confidence: [Confidence::Window, Confidence::Seed, Confidence::Unwind]
                            [rnd(3) as usize],
                        refused: rnd(5) == 0,
                    }
                })
                .collect();
            let ix = Index::build(&seeds, &code);
            for w in ix.spans.windows(2) {
                assert!(w[0].hi <= w[1].lo, "{seeds:x?}");
            }
            for s in &ix.spans {
                assert!(
                    s.lo < s.hi && s.ext.0 <= s.entry && s.entry < s.ext.1,
                    "{seeds:x?}"
                );
            }
            for _ in 0..64 {
                let rip = at(rnd(0x4100));
                if let Ok(r) = ix.plan(rip) {
                    assert!(r.start <= rip && rip < r.end, "{rip:#x} {r:x?} {seeds:x?}");
                    let f = ix.function_at(rip).unwrap();
                    assert_eq!(f.extent, Some(r));
                }
            }
        }
    }

    /// Lookup cost: a binary search over a large image's spans.
    #[test]
    fn lookup_cost() {
        let n = 200_000u64;
        let base = 0x10_0000u64;
        let seeds: Vec<Seed> = (0..n)
            .map(|k| {
                seed(
                    base + 64 * k,
                    &[(base + 64 * k, base + 64 * k + 48)],
                    Confidence::Unwind,
                )
            })
            .collect();
        let ix = Index::build(&seeds, &[(base, base + 64 * n)]);
        assert_eq!(ix.functions(), n as usize);
        let t = Instant::now();
        let mut hit = 0u64;
        let mut x = 0x9e37_79b9u64;
        for _ in 0..1_000_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            hit += ix.plan(base + x % (64 * n)).is_ok() as u64;
        }
        let ns = t.elapsed().as_nanos() as u64 / 1_000_000;
        eprintln!("funcseed lookup: {ns} ns per lookup over {n} functions ({hit} entries)");
        assert!(hit < 1_000_000);
    }

    /// A truncated CFG gives only a prefix of the function, so it is refused at any confidence
    /// and from any source; the other refusal rules stay as they were.
    #[test]
    fn truncated_functions_are_refused() {
        use fd::{Confidence as C, Flags, Sources};
        let f = |confidence, sources, flags| fd::Function {
            entry: 0x1000,
            ranges: vec![(0x1000, 0x1010)],
            sources,
            confidence,
            flags,
        };
        let ok = Flags::default();
        assert!(!seed_of(f(C::High, Sources::PDATA, ok)).refused);
        assert!(!seed_of(f(C::Medium, Sources::CALL, ok)).refused);
        assert!(seed_of(f(C::Low, Sources::CODE_PTR, ok)).refused);
        assert!(seed_of(f(C::High, Sources::CALL, Flags::CONFLICT)).refused);
        assert!(seed_of(f(C::High, Sources::EXPORT, Flags::IMPORT_THUNK)).refused);
        for (c, s) in [
            (C::High, Sources::PDATA),
            (C::High, Sources::EH_FRAME),
            (C::High, Sources::EXPORT),
            (C::Medium, Sources::CALL),
        ] {
            let sd = seed_of(f(c, s, Flags::TRUNCATED));
            assert!(sd.refused, "{c:?} {s:?}");
            let ix = Index::build(&[sd], CODE);
            for rip in [0x1000, 0x1008] {
                assert!(ix.function_at(rip).is_none(), "{c:?} {s:?}");
                assert!(matches!(ix.plan(rip), Err(e) if std::ptr::eq(e, &REFUSED)));
            }
        }
    }
}
