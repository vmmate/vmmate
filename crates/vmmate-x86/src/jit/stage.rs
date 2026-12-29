//! STAGE-MISS: a miss that would compile
//! while another thread holds the translation lock is translated outside the lock, in a
//! pooled staging translator (jit/ahead.rs's [`Jit::make_staging`], mirroring the live
//! Jit's exits, bindings and tier-2 view), encoded as a position-independent record
//! ([`tc::encode_staged`]) and published under the lock through the persistent cache's load
//! path ([`Jit::tc_try`]'s checks: pages, digests, and every byte the translation read,
//! read again after its pages are write-protected). Only the place, relocate and publish stay
//! under the lock. A block another thread published meanwhile wins; a refused record leaves
//! the miss to today's path. The translation runs with the canonical Config (no state
//! records, so every image block has a record; [`VMMATE_X86_STAGE_MISS`]=live keeps the
//! live Config and stages only the blocks that come out without state records); hot staged
//! blocks are translated again with the live Config at their first back edge, as cache-loaded
//! ones are (`Jit::set_tc_tierup`). Staged records never join the persistent cache's save
//! set. x64 only, and only where the cache loads (`Jit::tc_load`).
//!
//! `VMMATE_X86_STAGE_MISS`: on by default (canonical); `=0` off; `=live` the live
//! Config.
//!
//! STAGE-JIT (OCTANE-JIT row 4.1, docs/designs/x86-stage-jit.md, [`Config::stage_jit`]): a
//! miss outside any image (code a JIT wrote: V8, .NET), which makes no record, is translated in
//! a second pool of staging translators with the live Config at its real address and kept as
//! the translation itself ([`JitOut`]: the unplaced code, its helper instructions and every
//! byte it read). Under the lock ([`Jit::stage_jit_publish`]) it is refused when the
//! translations, exits or bindings changed since it began; else its pages are write-protected
//! and every byte it read compared with memory (a write before the protection refuses it, one
//! after it faults and waits for the lock, then drops it), and it is placed and published as a
//! fresh translation. Not for single-step Configs, units, checked blocks, poll loops, native
//! entries or bindings.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Acquire, Ordering::Relaxed};
use std::time::Instant;

use super::{Config, HInst, Jit, NSTUBS, SharedJit, exec, tc, tcfile, translate};

/// [`Jit::set_stage_miss`]'s modes.
pub const OFF: u8 = 0;
pub const CANON: u8 = 1;
pub const LIVE: u8 = 2;

/// The staging translator's code cache (its stubs), as the ahead worker's.
const STAGING_CACHE: usize = super::cache::PATCH_ARENA + (1 << 20);
/// Staged blocks between two clears of a staging translator's liveness memos.
const MEMO_EVERY: u32 = 256;

/// Counters (`VMMATE_X86_STATS`, the LOCKPROF line), indexes into [`C`].
pub const STAGED: usize = 0;
/// published from a staged record
pub const PUBLISHED: usize = 1;
/// the record was refused under the lock (bytes, pages, digests): compiled as today
pub const REFUSED: usize = 2;
/// the translation made no record (state records, a unit, a predicted call, outside any
/// image, an untranslatable start): compiled as today
pub const NOREC: usize = 3;
/// every staging translator was in use: compiled as today
pub const BUSY: usize = 4;
/// a record that was not used (the block was there by then, or the link did not compile)
pub const WASTED: usize = 5;
/// mirrors of the live Jit into a staging translator
pub const MIRRORS: usize = 6;
/// time spent staging (outside the lock), ns
pub const STAGE_NS: usize = 7;
/// time publishing staged records (inside the lock), ns
pub const PUBLISH_NS: usize = 8;
const N: usize = 9;
const NAMES: [&str; N] = [
    "staged",
    "published",
    "refused",
    "norec",
    "busy",
    "wasted",
    "mirrors",
    "stage_ms",
    "publish_ms",
];
pub(crate) static C: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

pub(crate) fn add(k: usize, n: u64) {
    C[k].fetch_add(n, Relaxed);
}

/// Why a miss was not staged or made nothing to publish ([`NOREC`] by cause, indexes into
/// [`NR`]): its page is not verified
pub const NR_UNVERIFIED: usize = 0;
/// in an image with the record path off, or outside any with STAGE-JIT off
pub const NR_IMAGE: usize = 1;
/// the record path made no record (state records, a unit, a predicted call, untranslatable)
pub const NR_RECORD: usize = 2;
/// STAGE-JIT: not translatable
pub const NR_UNTRANSLATABLE: usize = 3;
/// STAGE-JIT: a function unit
pub const NR_UNIT: usize = 4;
/// STAGE-JIT: a block with the given-up entry check
pub const NR_CHECKED: usize = 5;
/// STAGE-JIT: a poll loop's head (SPIN-THREADS)
pub const NR_SPIN: usize = 6;
/// STAGE-JIT: a native entry, a system-call stub, or a block holding a binding's address
pub const NR_NATIVE: usize = 7;
/// STAGE-JIT: a read it could not record
pub const NR_READS: usize = 8;
/// STAGE-JIT: a register-predicted call
pub const NR_PRED: usize = 9;
/// an exit (a link's target the live Jit never translates; not in [`NOREC`]: nothing is
/// compiled for it)
pub const NR_EXIT: usize = 10;
const NNR: usize = 11;
const NR_NAMES: [&str; NNR] = [
    "unverified",
    "image",
    "record",
    "untranslatable",
    "unit",
    "checked",
    "spin",
    "native",
    "reads",
    "pred",
    "exit",
];
static NR: [AtomicU64; NNR] = [const { AtomicU64::new(0) }; NNR];

/// A miss that made nothing to publish: [`NOREC`], by `cause` (an `NR_` index).
pub(crate) fn norec(cause: usize) {
    add(NOREC, 1);
    NR[cause].fetch_add(1, Relaxed);
}

/// STAGE-JIT's own counts (indexes into [`J`]; they are in [`STAGED`], [`PUBLISHED`] and
/// [`REFUSED`] too): translations staged
pub const J_STAGED: usize = 0;
/// published
pub const J_PUBLISHED: usize = 1;
/// refused under the lock: the translations moved (a drop, a replacement) since it began
pub const JR_EPOCH: usize = 2;
/// the exits or native bindings changed (the mirror's digest version)
pub const JR_VERSION: usize = 3;
/// a deferred range or a native binding was pending
pub const JR_PENDING: usize = 4;
/// a page it read is not execute-verified any more, or is native code
pub const JR_PAGES: usize = 5;
/// a branch out of it hits no staging stub
pub const JR_RELOC: usize = 6;
/// a byte it read differs once its pages were write-protected
pub const JR_BYTES: usize = 7;
/// [`Jit::publish`] refused it (a page given up or left writable with no slot, look-ahead lost)
pub const JR_PUBLISH: usize = 8;
/// a block of `rip` was parked meanwhile (JITAPP): revived by the compile instead
pub const JR_PARKED: usize = 9;
const NJ: usize = 10;
const J_NAMES: [&str; NJ] = [
    "staged",
    "published",
    "refused-epoch",
    "refused-version",
    "refused-pending",
    "refused-pages",
    "refused-reloc",
    "refused-bytes",
    "refused-publish",
    "refused-parked",
];
static J: [AtomicU64; NJ] = [const { AtomicU64::new(0) }; NJ];

/// A STAGE-JIT count (a `J_` index; a `JR_` one is a refusal, counted in [`REFUSED`] too).
pub(crate) fn jit_add(k: usize) {
    J[k].fetch_add(1, Relaxed);
    if k >= JR_EPOCH {
        add(REFUSED, 1);
    }
}

/// The mode `VMMATE_X86_STAGE_MISS` names: unset or any value but 0 and live: canonical.
pub fn mode_from(v: Option<&str>) -> u8 {
    match v {
        Some("0") => OFF,
        Some("live") => LIVE,
        _ => CANON,
    }
}

/// One line for `VMMATE_X86_STATS` and LOCKPROF (empty when nothing was staged).
pub fn summary() -> String {
    let v: Vec<u64> = C.iter().map(|c| c.load(Relaxed)).collect();
    if v[STAGED] + v[NOREC] + v[BUSY] == 0 {
        return String::new();
    }
    let mut s = String::from("vmmate-x86: stage-miss:");
    for k in 0..N {
        let x = if k >= STAGE_NS {
            v[k] / 1_000_000
        } else {
            v[k]
        };
        s += &format!(" {} {x}", NAMES[k]);
    }
    s += "; norec by cause:";
    for k in 0..NNR {
        s += &format!(" {} {}", NR_NAMES[k], NR[k].load(Relaxed));
    }
    s += "; jit:";
    for k in 0..NJ {
        s += &format!(" {} {}", J_NAMES[k], J[k].load(Relaxed));
    }
    s
}

/// The counters (tests), in [`NAMES`]' order.
pub fn test_counts() -> [u64; N] {
    std::array::from_fn(|k| C[k].load(Relaxed))
}

/// STAGE-JIT's counters (tests), by their `J_`/`JR_` index.
pub fn test_jit_counts() -> [u64; NJ] {
    std::array::from_fn(|k| J[k].load(Relaxed))
}

/// [`NOREC`] by cause (tests), by their `NR_` index.
pub fn test_norec_counts() -> [u64; NNR] {
    std::array::from_fn(|k| NR[k].load(Relaxed))
}

pub fn test_reset() {
    for c in C.iter().chain(&NR).chain(&J) {
        c.store(0, Relaxed);
    }
}

/// A staging translator of the pool ([`SharedJit`]'s `stagers`).
pub(crate) struct Stager {
    jit: Box<Jit>,
    /// the digest version it mirrors (u64::MAX: none yet)
    ver: u64,
    /// blocks staged since its memos were cleared
    since: u32,
    /// its pool: [`REC`] or [`JIT`]
    pool: usize,
}

/// [`SharedJit`]'s pools: the record path's translators (the staging Config) and STAGE-JIT's
/// (the live Config).
const REC: usize = 0;
const JIT: usize = 1;

/// STAGE-JIT: a translation of code outside any image made outside the lock, for
/// [`Jit::stage_jit_publish`].
pub(crate) struct JitOut {
    /// unplaced: its branches out ([`translate::Out::relocs`]) hit the staging translator's
    /// stubs
    pub out: translate::Out,
    /// the staging translator's stubs, in stub-id order ([`super::Stubs::list`])
    pub stubs: [usize; NSTUBS],
    /// the helper instructions the code points at (heap objects: moved into the live Jit)
    #[allow(
        clippy::vec_box,
        reason = "generated code holds pointers to the HInsts, so each must stay at a fixed address"
    )]
    pub harena: Vec<Box<HInst>>,
    /// every guest read, (address, length), and the bytes as read, in order
    pub reads: Vec<(u64, u32)>,
    pub bytes: Vec<u8>,
    /// its direct ARM64EC targets
    pub ec: Vec<u64>,
    pub limited: bool,
    /// its look-ahead runs (`Block::ahead`)
    pub ahead: Vec<(u64, u64)>,
    /// the shared epoch and the mirror's digest version when it began
    pub epoch: u64,
    pub ver: u64,
    /// the Config it was translated with (the live one's)
    pub cfg: Config,
}

/// What a thread staged for a miss: a record (image code) or a STAGE-JIT translation.
pub(crate) enum Staged {
    Rec(tc::Ticket),
    Jit(Box<JitOut>),
}

/// The pool's size: half the cores, 2 to 8.
fn pool_max() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |n| n.get() / 2)
        .clamp(2, 8)
}

/// What a guest thread knows of the live Jit's staging, as of its last lock take.
#[derive(Clone, Copy)]
pub(crate) struct View {
    /// the record path's staging translators' Config
    pub cfg: Config,
    /// the live Config (STAGE-JIT's translators')
    pub live: Config,
    /// image code is staged as records ([`VMMATE_X86_STAGE_MISS`], the cache's loads)
    pub rec: bool,
    /// code outside any image is staged as translations ([`Config::stage_jit`])
    pub jit: bool,
    /// the live Jit has a system-call resolver (its stubs are not staged)
    pub stubs: bool,
    /// stage at every miss, not only while the lock is busy (tests)
    pub always: bool,
    /// the live Jit's [`Config::fallsb_churn`] state version (`Jit::fallsb_ver`, which only
    /// grows): a translator mirroring an older one copies it again
    pub fallsb_ver: u64,
}

/// A staging translator of `shared`'s pool for a miss at `rip`, mirroring the live Jit: under
/// `held` when the caller holds the translation lock, else under a try-lock. The pool is the
/// record path's for image code and STAGE-JIT's for code outside any image. None (counted)
/// when `rip`'s page is not verified, its path is off, every translator is in use, or a stale
/// one cannot be mirrored without waiting for the lock.
pub(crate) fn take(
    shared: &SharedJit,
    view: &View,
    rip: u64,
    held: Option<&Jit>,
) -> Option<Stager> {
    if !exec::verified(rip) {
        norec(NR_UNVERIFIED);
        return None;
    }
    let pool = if tc::image_at(rip).is_some() {
        REC
    } else {
        JIT
    };
    if !(if pool == JIT { view.jit } else { view.rec }) {
        norec(NR_IMAGE);
        return None;
    }
    let popped = shared.stagers[pool]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .pop();
    let mut st = match popped {
        Some(s) => s,
        None if shared.stagers_made[pool].fetch_add(1, Relaxed) < pool_max() => {
            let cfg = if pool == JIT { view.live } else { view.cfg };
            let mut jit = Box::new(Jit::with_cache(cfg, STAGING_CACHE));
            jit.make_staging();
            // (a miss's pages: verified as the live Jit's are, never taken as verified)
            jit.ahead_exec = false;
            Stager {
                jit,
                ver: u64::MAX,
                since: 0,
                pool,
            }
        }
        None => {
            shared.stagers_made[pool].fetch_sub(1, Relaxed);
            add(BUSY, 1);
            return None;
        }
    };
    if st.ver != super::tcdry::DIGEST_VERSION.load(Relaxed) || st.jit.fallsb_ver < view.fallsb_ver {
        // (bumped under the lock: the copy and the version agree)
        match held {
            Some(j) => {
                st.ver = super::tcdry::DIGEST_VERSION.load(Relaxed);
                st.jit.mirror_from(j);
            }
            None => match shared.try_lock() {
                Some(j) => {
                    st.ver = super::tcdry::DIGEST_VERSION.load(Relaxed);
                    st.jit.mirror_from(&j);
                }
                None => {
                    give_back(shared, st);
                    add(BUSY, 1);
                    return None;
                }
            },
        }
        add(MIRRORS, 1);
    }
    Some(st)
}

fn give_back(shared: &SharedJit, st: Stager) {
    shared.stagers[st.pool]
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(st);
}

/// Outside the translation lock (signals deferred by the caller): translate `rip` in `st`, as
/// a record from the record path's pool, as the translation itself from STAGE-JIT's (None when
/// it makes nothing to publish, counted); `st` goes back to the pool.
pub(crate) fn run(shared: &SharedJit, mut st: Stager, view: &View, rip: u64) -> Option<Staged> {
    let t0 = Instant::now();
    st.since += 1;
    if st.since >= MEMO_EVERY {
        st.since = 0;
        st.jit.live_memo.clear();
        st.jit.dry_memo.clear();
        st.jit.ahead_memo.clear();
    }
    let hook = STAGE_HOOK.load(Relaxed);
    if hook != 0 {
        // SAFETY: set by a test with this signature.
        let f: extern "C" fn(u64) = unsafe { std::mem::transmute(hook) };
        f(rip);
    }
    // (a link to an exit stages without the lock, which knows it is one: the mirror does)
    if st.jit.is_exit(rip) {
        give_back(shared, st);
        NR[NR_EXIT].fetch_add(1, Relaxed);
        return None;
    }
    if st.pool == JIT {
        // (before the translation reads anything: a drop since then refuses it)
        let epoch = shared.epoch.load(Acquire);
        let ver = st.ver;
        let r = st.jit.jit_stage(rip, view.stubs);
        give_back(shared, st);
        add(STAGE_NS, t0.elapsed().as_nanos() as u64);
        let mut o = r.map_err(norec).ok()?;
        o.epoch = epoch;
        o.ver = ver;
        add(STAGED, 1);
        jit_add(J_STAGED);
        let hook = JIT_HOOK.load(Relaxed);
        if hook != 0 {
            // SAFETY: set by a test with this signature.
            let f: extern "C" fn(u64) = unsafe { std::mem::transmute(hook) };
            f(rip);
        }
        return Some(Staged::Jit(Box::new(o)));
    }
    let (r, _) = st
        .jit
        .ahead_stage(rip, &|a| exec::verified(a), view.stubs, false);
    give_back(shared, st);
    add(STAGE_NS, t0.elapsed().as_nanos() as u64);
    let Some((_, _, rva, rec)) = r else {
        norec(NR_RECORD);
        return None;
    };
    add(STAGED, 1);
    Some(Staged::Rec(tc::Ticket {
        rip,
        file: None,
        rec: Some(tcfile::Record::owned(rva, rec)),
    }))
}

/// Test hook: an `extern "C" fn(rip)` called while a miss is staged, outside the lock with
/// signals deferred (0: none).
#[doc(hidden)]
pub static STAGE_HOOK: AtomicUsize = AtomicUsize::new(0);

/// Test hook: an `extern "C" fn(rip)` called after a STAGE-JIT translation was made, before
/// the lock is taken to publish it (outside the lock, signals deferred; 0: none).
#[doc(hidden)]
pub static JIT_HOOK: AtomicUsize = AtomicUsize::new(0);

/// [`SharedJit`]'s pools of staging translators ([`REC`], [`JIT`]).
pub(crate) type Pool = [std::sync::Mutex<Vec<Stager>>; 2];

/// Each pool's members made so far (bounded by [`pool_max`]).
pub(crate) type Made = [AtomicUsize; 2];
