//! Where the translation lock's time goes (`VMMATE_X86_LOCKPROF=1`): per call site, how often
//! it was taken, how long threads waited for it, how long it was held, and how much of the
//! holding was translation ([`super::Jit::compile`]); holds without a translation are counted
//! apart (lookup and link hits). Printed with the thread statistics ([`line`]).

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Call sites (set by the caller around [`super::SharedJit::lock`] with [`Site`]).
pub const OTHER: usize = 0;
pub const LOOKUP: usize = 1;
pub const LINK: usize = 2;
pub const DRAIN: usize = 3;
pub const SMC: usize = 4;
/// Not a translation-lock site: the smc table's writer lock (`smc::WRITER`), recorded by
/// [`record`] (x86-emulator.md 10.35).
pub const SMC_WRITER: usize = 5;
/// The run loop's single-step paths (exit check, one-instruction translation), its SMC line
/// flushes ([`super::JitThread`]'s flush_line) and its stale-exit invalidations.
pub const STEP: usize = 6;
pub const FLUSH: usize = 7;
pub const STALE: usize = 8;
/// The host's invalidations through `Emulator::invalidate` and `invalidate_flush`.
pub const INVAL: usize = 9;
const NAMES: [&str; 10] = [
    "other",
    "lookup",
    "link",
    "drain",
    "smc",
    "smc-writer",
    "step",
    "flush",
    "stale",
    "inval",
];
const N: usize = NAMES.len();

static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
static COUNT: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static WAIT_NS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static HOLD_NS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static COMPILE_NS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
/// Per site: the longest wait, the longest hold, and the waits by power of two (bucket k:
/// below 2^k ns, the last one longer), for the tail ([`line`]'s max and p99
/// F1: the unfair lock does not hand over to a woken waiter).
static WAIT_MAX_NS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static HOLD_MAX_NS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
const WB: usize = 32;
static WAIT_HIST: [[AtomicU64; WB]; N] = [const { [const { AtomicU64::new(0) }; WB] }; N];

fn wait_sample(site: usize, ns: u64) {
    WAIT_NS[site].fetch_add(ns, Relaxed);
    WAIT_MAX_NS[site].fetch_max(ns, Relaxed);
    WAIT_HIST[site][(64 - ns.leading_zeros() as usize).min(WB - 1)].fetch_add(1, Relaxed);
}

/// The wait below which `q` (per mille) of `site`'s takes fell: a power of two (ns), from
/// [`WAIT_HIST`].
fn wait_quantile(site: usize, q: u64) -> u64 {
    let h: Vec<u64> = WAIT_HIST[site].iter().map(|b| b.load(Relaxed)).collect();
    let n: u64 = h.iter().sum();
    let mut seen = 0;
    for (k, c) in h.iter().enumerate() {
        seen += c;
        if seen * 1000 >= n * q {
            return 1u64 << k;
        }
    }
    1u64 << (WB - 1)
}
/// Parts of a translation (ns): translate() itself, the cache push (copy, icache), the
/// write-protection of its guest pages (smc), the rest (index, table, bookkeeping).
/// The push's own parts: W^X off, the copy, W^X on, the icache maintenance; and the pushes
/// that were the first to write to a cache page (16 KiB), with their time.
pub(crate) static PART_NS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
pub(crate) const TRANSLATE: usize = 0;
pub(crate) const PUSH: usize = 1;
pub(crate) const PROTECT: usize = 2;
pub(crate) const WX_OFF: usize = 3;
pub(crate) const COPY: usize = 4;
pub(crate) const WX_ON: usize = 5;
pub(crate) const ICACHE: usize = 6;
pub(crate) const FIRST_TOUCH: usize = 7;
pub(crate) static PUSHES: AtomicU64 = AtomicU64::new(0);
pub(crate) static PUSH_BYTES: AtomicU64 = AtomicU64::new(0);
/// Patches (`CodeCache::write` outside a push: links, unlinks, back-patches) and their time.
pub(crate) static PATCHES: AtomicU64 = AtomicU64::new(0);
pub(crate) static PATCH_NS: AtomicU64 = AtomicU64::new(0);
/// icache maintenance per push: counts and time by duration (< 250 ns, < 500, < 1 µs,
/// < 4 µs, longer).
pub(crate) static IC_HIST: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
pub(crate) static IC_HIST_NS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

pub(crate) fn ic_sample(ns: u64) {
    let b = match ns {
        0..250 => 0,
        250..500 => 1,
        500..1000 => 2,
        1000..4000 => 3,
        _ => 4,
    };
    IC_HIST[b].fetch_add(1, Relaxed);
    IC_HIST_NS[b].fetch_add(ns, Relaxed);
}
pub(crate) static FIRST_TOUCHES: AtomicU64 = AtomicU64::new(0);
/// The smc site's holds by part (ns; OCTANE-JIT 1.1): a write fault of our own thread, from the
/// moment its owners are locked until it releases them, split by [`lap`] into the covering
/// blocks' lookup, the per-page state forgets (spin memos, tier-up failures, smc, exec and
/// readable sets, images, the persistent cache, ARM64EC entries), the unlink patches
/// (incoming links, continuation NOPs, the write window), the unindex (block pages, host map,
/// inline caches, indirect table, cause tags, body words), the parking, the kick, the memo
/// forget, the write-access release (WRITER, state, mprotect) and the rest; and the faults.
pub const SP_COVERING: usize = 0;
pub const SP_FORGET: usize = 1;
pub const SP_UNLINK: usize = 2;
pub const SP_UNINDEX: usize = 3;
pub const SP_PARK: usize = 4;
pub const SP_KICK: usize = 5;
pub const SP_MEMOS: usize = 6;
pub const SP_PROTECT: usize = 7;
pub const SP_REST: usize = 8;
pub const SP_N: usize = 9;
const SP_NAMES: [&str; SP_N] = [
    "covering", "forget", "unlink", "unindex", "park", "kick", "memos", "protect", "rest",
];
static SMC_PART_NS: [AtomicU64; SP_N] = [const { AtomicU64::new(0) }; SP_N];
static SMC_PARTED: AtomicU64 = AtomicU64::new(0);
/// Holds without a translation, and their time.
static HITS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static HIT_NS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

thread_local! {
    static SITE: Cell<usize> = const { Cell::new(OTHER) };
    /// This thread's translation time so far (ns).
    static COMPILED: Cell<u64> = const { Cell::new(0) };
    /// The last [`lap`] of the write fault this thread is resolving (None: none, or off).
    static LAP: Cell<Option<std::time::Instant>> = const { Cell::new(None) };
}

/// A write fault of this thread starts resolving with its owners locked ([`SMC_PART_NS`]).
/// Our own threads only (their thread-local storage exists; smc's `on_tracked_fault`).
pub(crate) fn smc_begin() {
    if on() {
        LAP.with(|l| l.set(Some(std::time::Instant::now())));
    }
}

/// The time since the last lap of this thread's write fault goes to part `k` (nothing outside
/// one).
pub(crate) fn lap(k: usize) {
    if !on() {
        return;
    }
    LAP.with(|l| {
        if let Some(t) = l.get() {
            let now = std::time::Instant::now();
            SMC_PART_NS[k].fetch_add((now - t).as_nanos() as u64, Relaxed);
            l.set(Some(now));
        }
    });
}

/// The write fault's last lap (to [`SP_REST`]): it is resolved.
pub(crate) fn smc_end() {
    if on() {
        lap(SP_REST);
        LAP.with(|l| l.set(None));
        SMC_PARTED.fetch_add(1, Relaxed);
    }
}

/// The smc site's parts so far (ns, by `SP_*`), the faults they cover, and the site's whole
/// hold (ns) and count.
pub fn smc_parts() -> ([u64; SP_N], u64, u64, u64) {
    (
        std::array::from_fn(|k| SMC_PART_NS[k].load(Relaxed)),
        SMC_PARTED.load(Relaxed),
        HOLD_NS[SMC].load(Relaxed),
        COUNT[SMC].load(Relaxed),
    )
}

pub fn on() -> bool {
    *ON.get_or_init(|| std::env::var("VMMATE_X86_LOCKPROF").is_ok_and(|v| v == "1"))
}

/// Sets the call site for the locks taken while it lives.
pub struct Site(usize);

impl Site {
    pub fn new(site: usize) -> Self {
        Site(SITE.with(|s| s.replace(site)))
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        SITE.with(|s| s.set(self.0));
    }
}

pub(crate) fn compiled(ns: u64) {
    COMPILED.with(|c| c.set(c.get() + ns));
}

/// A held lock's start: (site, acquired at, compile time then).
pub(crate) type Hold = Option<(usize, std::time::Instant, u64)>;

pub(crate) fn acquired(asked: std::time::Instant) -> Hold {
    let now = std::time::Instant::now();
    let site = SITE.with(|s| s.get());
    wait_sample(site, (now - asked).as_nanos() as u64);
    COUNT[site].fetch_add(1, Relaxed);
    Some((site, now, COMPILED.with(|c| c.get())))
}

/// One take of a lock other than the translation lock at `site`: its wait and hold (ns).
/// Lock-free and allocation-free (the smc writer lock is taken in signal handlers).
pub(crate) fn record(site: usize, wait_ns: u64, hold_ns: u64) {
    COUNT[site].fetch_add(1, Relaxed);
    wait_sample(site, wait_ns);
    HOLD_NS[site].fetch_add(hold_ns, Relaxed);
    HOLD_MAX_NS[site].fetch_max(hold_ns, Relaxed);
}

pub(crate) fn released(h: Hold) {
    let Some((site, t, c0)) = h else {
        return;
    };
    let ns = t.elapsed().as_nanos() as u64;
    let c = COMPILED.with(|c| c.get()) - c0;
    HOLD_NS[site].fetch_add(ns, Relaxed);
    HOLD_MAX_NS[site].fetch_max(ns, Relaxed);
    COMPILE_NS[site].fetch_add(c, Relaxed);
    if c == 0 {
        HITS[site].fetch_add(1, Relaxed);
        HIT_NS[site].fetch_add(ns, Relaxed);
    }
}

/// The process's totals so far (empty when off).
/// LOCKFREE-HITS: the run loop's lock-free re-entry by outcome, counted per thread
/// and added here at its lock takes ([`lf_flush`]): hits through the indirect table or the hit
/// index; misses after a kick (relook), with no entry yet, after an epoch move, or found in
/// neither; link exits deferred while the lock was busy, and links made under `try_lock` (which
/// the sites above do not count).
pub(crate) const LF_TABLE: usize = 0;
pub(crate) const LF_INDEX: usize = 1;
pub(crate) const LF_RELOOK: usize = 2;
pub(crate) const LF_NO_ENTRY: usize = 3;
pub(crate) const LF_EPOCH: usize = 4;
pub(crate) const LF_MISS: usize = 5;
pub(crate) const LF_DEFERRED: usize = 6;
pub(crate) const LF_TRY_TAKES: usize = 7;
/// index hits put back into the direct-mapped table under a try-lock, and queued for the
/// thread's next lock take (the lock was busy)
pub(crate) const LF_PUTBACK: usize = 8;
pub(crate) const LF_PUTBACK_QUEUED: usize = 9;
pub(crate) const LF_N: usize = 10;
const LF_NAMES: [&str; LF_N] = [
    "table",
    "index",
    "relook",
    "no-entry",
    "epoch",
    "miss",
    "link-deferred",
    "link-try",
    "putback",
    "putback-queued",
];
static LF: [AtomicU64; LF_N] = [const { AtomicU64::new(0) }; LF_N];

/// A thread's counts into [`LF`] (zeroed).
pub(crate) fn lf_flush(c: &mut [u64; LF_N]) {
    for (k, v) in c.iter_mut().enumerate() {
        if *v != 0 {
            LF[k].fetch_add(std::mem::take(v), Relaxed);
        }
    }
}

pub fn line() -> String {
    if !on() {
        return String::new();
    }
    let mut s = String::from("vmmate-x86: lock:");
    for k in 0..N {
        let n = COUNT[k].load(Relaxed);
        if n == 0 {
            continue;
        }
        s += &format!(
            " {} n {} wait {} ms (max {} us, p99 < {} us, p99.9 < {} us) hold {} ms (max {} us) compile {} ms hits {} ({} ms) |",
            NAMES[k],
            n,
            WAIT_NS[k].load(Relaxed) / 1_000_000,
            WAIT_MAX_NS[k].load(Relaxed) / 1000,
            wait_quantile(k, 990).div_ceil(1000),
            wait_quantile(k, 999).div_ceil(1000),
            HOLD_NS[k].load(Relaxed) / 1_000_000,
            HOLD_MAX_NS[k].load(Relaxed) / 1000,
            COMPILE_NS[k].load(Relaxed) / 1_000_000,
            HITS[k].load(Relaxed),
            HIT_NS[k].load(Relaxed) / 1_000_000,
        );
    }
    s += &format!(
        " compile parts: translate {} ms push {} ms protect {} ms | push: {} pushes, w^x off {} ms copy {} ms w^x on {} ms icache {} ms; {} first touches of a page, {} ms in those pushes",
        PART_NS[TRANSLATE].load(Relaxed) / 1_000_000,
        PART_NS[PUSH].load(Relaxed) / 1_000_000,
        PART_NS[PROTECT].load(Relaxed) / 1_000_000,
        PUSHES.load(Relaxed),
        PART_NS[WX_OFF].load(Relaxed) / 1_000_000,
        PART_NS[COPY].load(Relaxed) / 1_000_000,
        PART_NS[WX_ON].load(Relaxed) / 1_000_000,
        PART_NS[ICACHE].load(Relaxed) / 1_000_000,
        FIRST_TOUCHES.load(Relaxed),
        PART_NS[FIRST_TOUCH].load(Relaxed) / 1_000_000,
    );
    s += &format!(
        " | {} patches {} ms | {} bytes pushed; icache by duration (<250 ns, <500, <1 us, <4 us, more): {:?} pushes, {:?} ms",
        PATCHES.load(Relaxed),
        PATCH_NS.load(Relaxed) / 1_000_000,
        PUSH_BYTES.load(Relaxed),
        IC_HIST.iter().map(|c| c.load(Relaxed)).collect::<Vec<_>>(),
        IC_HIST_NS
            .iter()
            .map(|c| c.load(Relaxed) / 1_000_000)
            .collect::<Vec<_>>(),
    );
    let parted = SMC_PARTED.load(Relaxed);
    if parted != 0 {
        s += &format!(" | smc hold parts over {parted} write faults (us each):");
        for k in 0..SP_N {
            s += &format!(
                " {} {:.2}",
                SP_NAMES[k],
                SMC_PART_NS[k].load(Relaxed) as f64 / 1000.0 / parted as f64
            );
        }
    }
    s += " | lock-free re-entry:";
    for k in 0..LF_N {
        s += &format!(" {} {}", LF_NAMES[k], LF[k].load(Relaxed));
    }
    let st = super::stage::summary();
    if let Some(rest) = st.strip_prefix("vmmate-x86: ") {
        s += " | ";
        s += rest;
    }
    let pl = super::prelock::summary();
    if let Some(rest) = pl.strip_prefix("vmmate-x86: ") {
        s += " | ";
        s += rest;
    }
    s
}

/// Add the time since `t` to part `k` (when profiling).
pub(crate) fn part(k: usize, t: Option<std::time::Instant>) -> Option<std::time::Instant> {
    let t = t?;
    let now = std::time::Instant::now();
    PART_NS[k].fetch_add((now - t).as_nanos() as u64, Relaxed);
    Some(now)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thousand short waits and one long one: p99 stays at the short waits' power of two,
    /// the maximum is the long one.
    #[test]
    fn wait_tail_reports_max_and_quantiles() {
        for _ in 0..1000 {
            wait_sample(INVAL, 300);
        }
        wait_sample(INVAL, 2_000_000);
        assert_eq!(WAIT_MAX_NS[INVAL].load(Relaxed), 2_000_000);
        assert_eq!(wait_quantile(INVAL, 990), 512);
        assert_eq!(wait_quantile(INVAL, 999), 512);
        assert_eq!(wait_quantile(INVAL, 1000), 1 << 21);
        record(INVAL, 100, 42_000);
        record(INVAL, 100, 12_000);
        assert_eq!(HOLD_MAX_NS[INVAL].load(Relaxed), 42_000);
    }
}
