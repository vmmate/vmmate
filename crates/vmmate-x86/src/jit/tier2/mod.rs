//! Tier 2, block XO1's prototype (docs/designs/x86-opt-tier.md): a profile-guided region
//! compiler over tier 1, for integer, SSE and control-flow code. Off unless
//! Config::tier2 (VMMATE_X86_TIER2=1).
//!
//! Tier-up: the first link of a back edge (a slot whose block starts at or above its target,
//! Jit::link_entry's test) leaves the slot unlinked and asks for the loop head
//! (Jit::t2_wants; a head whose first instruction the region compiler cannot lower is refused
//! there, with no profile). The run loop then profiles the loop in the interpreter for
//! Config::tier2 iterations, or fewer within PROFILE_BUDGET guest instructions (profile: every
//! executed guest instruction as a node keyed by its inline context, the return addresses of
//! the calls it is in, with the edges taken and their counts). Under the translation lock,
//! Jit::t2_prepare reads what the compiler needs (lower::Env); without it, the region the
//! profile saw is formed (region.rs) and compiled (lower.rs); under the lock again,
//! Jit::t2_install puts it in the head's place if no translation was dropped meanwhile: the T1
//! head block's incoming links, its indirect-table entry and the slot that asked are
//! re-pointed to the region. A head is tried once per translator; a region that cannot be
//! compiled stops at the instruction that failed and is compiled again without it (up to
//! MAX_SHRINKS times).
//!
//! Faults (design 10.1): every guest memory access of a region has a deopt record, a cold stub
//! that writes tier 1's state at the start of its instruction (Jit::t2_deopt_at, fault.rs): a
//! guest fault is raised there, and a write that dropped the region runs again in tier 1.
//!
//! 32-bit code (i386 guests) only with Config::tier2_i386 (docs/designs/x86-t2-i386.md).
//!
//! Prototype limits (the staged plan in the design doc lifts them): no x87, no return-ring
//! entries pushed on side exits from inlined callees (T1's returns then miss the ring and take
//! the indirect table: correct, slower), and the T1 head block's own code and fault mapping
//! give way to the region's.

pub(super) mod func;
mod lower;
mod region;

use super::{Block, Jit, JitThread, Tso, a64, cache, native, smc, translate};
use crate::Exit;
use crate::decode::{self, Inst, Op};
use crate::interp::{self, Fault};
use crate::state::{CpuState, reg};
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasherDefault;

/// Hash maps with fixed keys: profiling and compiling do the same work on every run, so two
/// counted runs (scripts/xo1-bench.py) differ only by what they measure.
pub(super) type Fixed = BuildHasherDefault<DefaultHasher>;
pub(super) type Map<K, V> = HashMap<K, V, Fixed>;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering::Relaxed};

/// The key of a region's tier-1 head block in Jit::blocks (bit 63: not a canonical address;
/// Jit::lookup never finds it for a guest address).
pub(super) const T1_HEAD: u64 = 1 << 63;
/// Guest instructions a profile may run (about 4 M host instructions in the interpreter): it
/// stops before an iteration that would pass the budget at the average length so far, and
/// gives up at the budget (a loop that does not come back, or an iteration far longer).
const PROFILE_BUDGET: u64 = 4096;
/// Profiles of a head that the translations changing under them may cost before it is given up.
const MAX_RETRIES: u8 = 3;
/// Profile nodes (guest instructions by inline context) a region may have.
const MAX_NODES: usize = 512;
/// Inline depth of calls a profile follows.
const MAX_DEPTH: usize = 4;
/// Compile attempts per region, each without the instruction the previous one failed at.
const MAX_SHRINKS: u32 = 24;

/// Per translator: the head asked for (slot, head, iterations to profile, epoch), the heads
/// tried, how often a head's profile was lost to the translations changing, how often a
/// head's region was dropped, and the regions installed since the last Jit::flush by host
/// start. A dropped region stays in `hosts`: a thread can still be looping in it (a replaced
/// cache stays mapped, and only flush reuses code space), and its faults must find it and its
/// deopt records (Jit::region_at, Jit::t2_deopt_at).
#[derive(Default)]
pub(crate) struct T2 {
    pending: Option<(usize, u64, u32, u64)>,
    tried: HashSet<u64, Fixed>,
    /// Heads asked for and not yet installed or given up (pending, or a thread profiling or
    /// compiling them): no unit tier-up takes them meanwhile (a second thread
    /// leaving through the unlinked back edge would, and the region's install would then fail).
    /// By the translation epoch of the want: a tier-up that outlived a flush (which empties the
    /// set and moves the epoch) never clears a later want's entry for the same head (880 row 125
    /// I1).
    inflight: Map<u64, u64>,
    /// Back-edge exits per head not hot yet (Config::tier2_heat).
    heat: Map<u64, u32>,
    retries: Map<u64, u8>,
    drops: Map<u64, u8>,
    /// Function heads' counter slots (Config::tier2_func, data::T2F): a head keeps its slot
    /// until the next flush, so every translation of it counts on the same countdown.
    fslots: Map<u64, u32>,
    /// Function heads' profiles between invocations (tier2/func.rs; a thread adding one takes
    /// it out meanwhile).
    fprof: Map<u64, func::FProf>,
    /// The resume stub of function profiles' call-outs in the current cache (tier2/func.rs),
    /// 0 until one is needed.
    rstub: usize,
    pub(super) hosts: std::collections::BTreeMap<usize, Host>,
}

/// An installed region's host code: its end, the guest range its block covers, its head, and
/// its deopt records (offsets from the start: a guest memory access, its stub), in order.
pub(crate) struct Host {
    end: usize,
    lo: u64,
    guest_end: u64,
    head: u64,
    live: bool,
    deopt: Box<[(u32, u32)]>,
}

/// Region drops after which a head is not tiered up again.
const MAX_DROPS: u8 = 2;

/// Process-wide tier-2 counters (always counted; only printing is behind
/// `VMMATE_X86_STATS` / `VMMATE_X86_REPORT_EVERY`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Tier2Stats {
    /// Regions installed.
    pub regions: u64,
    /// Heads whose profile or compilation gave up.
    pub refused: u64,
    /// Instructions the interpreter ran for profiles.
    pub profile_steps: u64,
    /// Nanoseconds in profiles (interpreted guest code).
    pub profile_ns: u64,
    /// Nanoseconds compiling regions (every attempt) and installing them.
    pub compile_ns: u64,
    /// Nanoseconds tier 2 held the translation lock (Jit::t2_prepare and Jit::t2_install).
    pub lock_ns: u64,
    /// Compile attempts (a shrink is one more).
    pub attempts: u64,
    /// Guest instructions (nodes) and host words of the installed regions.
    pub guest_insts: u64,
    pub host_words: u64,
    /// Deopt records of the installed regions.
    pub records: u64,
    /// Guest faults in regions raised at their instruction through a deopt stub.
    pub deopts: u64,
    /// Writes that dropped a running region, run again in tier 1 through a deopt stub.
    pub smc_deopts: u64,
    /// Heads whose region was dropped and that may tier up again.
    pub requeued: u64,
    /// Guest faults a profile raised at their instruction (its recoverable window).
    pub profile_faults: u64,
    /// Heads refused before profiling (their first instruction is not lowered).
    pub pre_refused: u64,
    /// Heads refused before profiling whose first instruction is an unsupported x87 op
    /// (`Op::X87`, `Op::Fninit`, `Op::Fnclex`, `Op::Fldcw`, `Op::Fnstcw`, `Op::Fnstsw`;
    /// `Op::Fwait` is lowered). Always counted; only printing is behind
    /// `VMMATE_X86_STATS` / `VMMATE_X86_REPORT_EVERY`.
    pub pre_refused_x87: u64,
    /// i386 `hot_exit` refusals of a profile that holds any unsupported x87 cut node
    /// (`is_x87_op`), whether or not that node is on the region's hot exit.
    pub hot_exit_x87: u64,
    /// Profiles reaching region compilation (`compile_region`) with an unsupported x87 node
    /// (`is_x87_op`) in the head's frame (`ctx == 0`) or in a followed callee (`ctx != 0`),
    /// counted once per compiled profile per class (so a head re-profiled after a refusal
    /// counts again), and the sum of those nodes' execution counts in the profile.
    pub x87_cut_root: u64,
    pub x87_cut_callee: u64,
    pub x87_cut_root_hits: u64,
    pub x87_cut_callee_hits: u64,
    /// Profiles given up, by cause (GIVEUP_NAMES).
    pub given_up: [u64; GIVEUP_N],
    /// Instructions the interpreter ran for the profiles given up.
    pub fail_steps: u64,
    /// Back-edge exits left unlinked until their head was hot (Config::tier2_heat).
    pub heat_waits: u64,
    /// Heads linked in tier 1 unprofiled: the profiles had used their budget (Config::tier2_budget).
    pub budget_refused: u64,
    /// Config::tier2_func: heads given a counter slot, counted heads left without one (the
    /// slots used up), asks (a counter ran out), asks re-armed (a transient refusal: another
    /// thread profiling the head, the translations changed), counters patched out (installed,
    /// refused or given up).
    pub func_slots: u64,
    pub func_no_slot: u64,
    pub func_asks: u64,
    pub func_rearms: u64,
    pub func_patched: u64,
    /// Config::t2func_callout: calls a function profile let tier 1 make (past its depth, or
    /// into a callee that stops it), invocations resumed at their return, and invocations
    /// abandoned (the callee returned elsewhere, or it took too long).
    pub func_callouts: u64,
    pub func_resumes: u64,
    pub func_abandoned: u64,
}

/// Causes a profile is given up for (Tier2Stats::given_up).
pub const GIVEUP_NAMES: [&str; GIVEUP_N] = [
    "pending work",
    "an exit",
    "a stop",
    "no code",
    "a stop instruction",
    "call depth",
    "a return out of the frame",
    "budget or nodes",
    "the loop left",
];
const GIVEUP_N: usize = 9;
/// Elements a profile runs of a REP string instruction between two looks at a request pending
/// ([`profile_step`]): the interpreter runs a string as one step, so a 256 MiB REP
/// STOS held a suspend, a kick or a split-lock stop for its whole length. 4096 elements are
/// at most 32 KiB, microseconds in the interpreter; a shorter string runs as before.
const PROFILE_REP_MAX: u64 = 4096;
static GIVEUP: [AtomicU64; GIVEUP_N] = [const { AtomicU64::new(0) }; GIVEUP_N];
static FAIL_STEPS: AtomicU64 = AtomicU64::new(0);
static HEAT_WAITS: AtomicU64 = AtomicU64::new(0);
static BUDGET_REFUSED: AtomicU64 = AtomicU64::new(0);
/// When the first head asked (Config::tier2_budget's clock).
static BUDGET_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
/// Profile time Config::tier2_budget allows before its share of the time since then.
const BUDGET_GRACE_NS: u64 = 100_000_000;
/// Heads counted toward Config::tier2_heat at once.
const HEAT_MAX: usize = 1 << 16;

/// Test hook: charge the profiles ns more (Config::tier2_budget); a negative ns takes a charge
/// back (the count is process-wide, so a test gives back what it charged).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn tier2_test_charge_profile(ns: i64) {
    PROFILE_NS.fetch_add(ns as u64, Relaxed);
}

/// Outcome of [`profile_step`]: the instruction finished, or a sliced REP string stopped between
/// two slices for a pending request (or rewritten REP bytes) or the step budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StepStop {
    Done,
    Pending,
    Budget,
}

/// Why [`profile`] stopped before collecting a region.
enum ProfileErr {
    /// The interpreter raised a guest fault.
    Fault(Fault),
    /// Given up without a fault; `true` when stopped for a pending request (or rewritten REP).
    GivenUp(bool),
}

fn give_up(k: usize, steps: u64) -> Option<Fault> {
    GIVEUP[k].fetch_add(1, Relaxed);
    FAIL_STEPS.fetch_add(steps, Relaxed);
    None
}

fn give_up_err(k: usize, steps: u64) -> ProfileErr {
    let _ = give_up(k, steps);
    ProfileErr::GivenUp(k == 0)
}

/// Steps the first iteration of a profile may take (VMMATE_X86_TIER2_FIRST, 1..=4096; 512,
/// MAX_NODES): a longer one is given up (Octane: a third of the heads profiled ran to the
/// whole budget, most of the steps of the profiles given up).
fn first_budget() -> u64 {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("VMMATE_X86_TIER2_FIRST")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| (1..=PROFILE_BUDGET).contains(n))
            .unwrap_or(512)
    })
}

/// After the first iteration, an iteration longer than this many times the average so far
/// (plus TAIL_SLACK) means the loop was left and the profile would run on to its budget for
/// nothing: given up (VMMATE_X86_TIER2_TAIL, 0..=64; 0: off).
fn tail_mult() -> u64 {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *V.get_or_init(|| {
        std::env::var("VMMATE_X86_TIER2_TAIL")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|n| (0..=64).contains(n))
            .unwrap_or(8)
    })
}
const TAIL_SLACK: u64 = 64;

/// VMMATE_X86_JIT_DUMP for regions, read once per process (T31, FUNDAMENTALS-FIXES: no
/// getenv per compile); tests set it with [`tier2_test_jit_dump`].
fn jit_dump() -> Option<String> {
    #[cfg(feature = "test-hooks")]
    if let Some(v) = JIT_DUMP_TEST
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return v;
    }
    static V: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        std::env::var_os("VMMATE_X86_JIT_DUMP").map(|v| v.to_string_lossy().into_owned())
    })
    .clone()
}

#[cfg(feature = "test-hooks")]
static JIT_DUMP_TEST: std::sync::Mutex<Option<Option<String>>> = std::sync::Mutex::new(None);

/// Test hook (T31): regions are dumped as under VMMATE_X86_JIT_DUMP=v (None: not), from now on
/// and whatever the environment says; [`tier2_test_jit_dump_clear`] goes back to it.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn tier2_test_jit_dump(v: Option<&str>) {
    *JIT_DUMP_TEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(v.map(str::to_string));
}

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn tier2_test_jit_dump_clear() {
    *JIT_DUMP_TEST.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Region refusals by reason (tier2_refusals).
static WHY: std::sync::Mutex<Vec<(&'static str, u64)>> = std::sync::Mutex::new(Vec::new());

/// Regions refused after their profile, by reason, most frequent first.
pub fn tier2_refusals() -> Vec<(&'static str, u64)> {
    let mut v = WHY.lock().unwrap_or_else(|e| e.into_inner()).clone();
    v.sort_by_key(|e| std::cmp::Reverse(e.1));
    v
}

/// Per-region execution counters (VMMATE_X86_TIER2_COUNT=1; lower.rs C_*): one atomic add in
/// each region entry and in each of its exit and safe-point stubs. Diagnostics only: off, the
/// generated code is unchanged.
pub const COUNT_NAMES: [&str; lower::C_N] = lower::C_NAMES;
type Counters = [AtomicU64; lower::C_N];
static COUNTED: std::sync::Mutex<Vec<(u64, u32, u32, &'static Counters)>> =
    std::sync::Mutex::new(Vec::new());

fn count_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VMMATE_X86_TIER2_COUNT").is_ok_and(|v| v != "0"))
}

/// A counted region: its head, guest instructions, host words and counts by kind.
pub type RegionCounts = (u64, u32, u32, [u64; lower::C_N]);

/// The counted regions' totals by kind, and the top regions by entries: (head, guest
/// instructions, host words, counts).
pub fn tier2_counts(top: usize) -> ([u64; lower::C_N], Vec<RegionCounts>) {
    let l = COUNTED.lock().unwrap_or_else(|e| e.into_inner());
    let mut tot = [0u64; lower::C_N];
    let mut v: Vec<_> = l
        .iter()
        .map(|&(h, n, w, c)| {
            let c: [u64; lower::C_N] = std::array::from_fn(|k| c[k].load(Relaxed));
            for k in 0..lower::C_N {
                tot[k] += c[k];
            }
            (h, n, w, c)
        })
        .collect();
    v.sort_by(|a, b| b.3[lower::C_ENTRY].cmp(&a.3[lower::C_ENTRY]));
    v.truncate(top);
    (tot, v)
}

/// Measurement only (tests/xo1_bench.rs, XO1_T2_REPS): every compile attempt forms and lowers
/// its region this many times and keeps the last, so the difference of two counted runs is the
/// cost of compiling.
pub static TIER2_COMPILE_REPS: AtomicU32 = AtomicU32::new(1);

/// XLAT-LINK (docs/designs/x86-xlink.md), counted per compile attempt: loop checks Config::t2_poll moved
/// to the back edges' sources, loop checks it left out, and RETs Config::t2_ret_fwd forwarded
/// where the region's state had passed a join since the CALL.
pub static T2POLL_LATCH: AtomicU64 = AtomicU64::new(0);
pub static T2POLL_COVERED: AtomicU64 = AtomicU64::new(0);
pub static T2_RET_JOIN: AtomicU64 = AtomicU64::new(0);

/// Test only (tests/xo1_bench.rs): what tier-up does after it compiles a region and before it
/// installs it, holding no lock. 1: replace the code cache, as when it is full; 2: invalidate
/// the head's block (once each: the value goes back to 0, and Jit::t2_install refuses the
/// region); 3: wait until the value changes.
#[doc(hidden)]
pub static TIER2_TEST_HOOK: AtomicU8 = AtomicU8::new(0);

/// Test only (tests/xo1_bench.rs): a `fn()` each profiled instruction calls inside its
/// window, before interp::step (0: none).
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub static PROFILE_STEP_HOOK: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

static REGIONS: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);
static PROFILE_STEPS: AtomicU64 = AtomicU64::new(0);
static PROFILE_NS: AtomicU64 = AtomicU64::new(0);
static COMPILE_NS: AtomicU64 = AtomicU64::new(0);
static LOCK_NS: AtomicU64 = AtomicU64::new(0);
static ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static GUEST_INSTS: AtomicU64 = AtomicU64::new(0);
static HOST_WORDS: AtomicU64 = AtomicU64::new(0);
static RECORDS: AtomicU64 = AtomicU64::new(0);
static REQUEUED: AtomicU64 = AtomicU64::new(0);
/// Bumped by fault.rs (signal context: one relaxed add).
pub(crate) static DEOPTS: AtomicU64 = AtomicU64::new(0);
pub(crate) static SMC_DEOPTS: AtomicU64 = AtomicU64::new(0);
static PROFILE_FAULTS: AtomicU64 = AtomicU64::new(0);
static PRE_REFUSED: AtomicU64 = AtomicU64::new(0);
static PRE_REFUSED_X87: AtomicU64 = AtomicU64::new(0);
static HOT_EXIT_X87: AtomicU64 = AtomicU64::new(0);
static X87_CUT_ROOT: AtomicU64 = AtomicU64::new(0);
static X87_CUT_CALLEE: AtomicU64 = AtomicU64::new(0);
static X87_CUT_ROOT_HITS: AtomicU64 = AtomicU64::new(0);
static X87_CUT_CALLEE_HITS: AtomicU64 = AtomicU64::new(0);
static F_SLOTS: AtomicU64 = AtomicU64::new(0);
static F_NO_SLOT: AtomicU64 = AtomicU64::new(0);
static F_ASKS: AtomicU64 = AtomicU64::new(0);
static F_REARMS: AtomicU64 = AtomicU64::new(0);
static F_PATCHED: AtomicU64 = AtomicU64::new(0);
static F_CALLOUTS: AtomicU64 = AtomicU64::new(0);
static F_RESUMES: AtomicU64 = AtomicU64::new(0);
static F_ABANDONED: AtomicU64 = AtomicU64::new(0);
static LOG: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

pub fn tier2_stats() -> Tier2Stats {
    Tier2Stats {
        regions: REGIONS.load(Relaxed),
        refused: REFUSED.load(Relaxed),
        profile_steps: PROFILE_STEPS.load(Relaxed),
        profile_ns: PROFILE_NS.load(Relaxed),
        compile_ns: COMPILE_NS.load(Relaxed),
        lock_ns: LOCK_NS.load(Relaxed),
        attempts: ATTEMPTS.load(Relaxed),
        guest_insts: GUEST_INSTS.load(Relaxed),
        host_words: HOST_WORDS.load(Relaxed),
        records: RECORDS.load(Relaxed),
        deopts: DEOPTS.load(Relaxed),
        smc_deopts: SMC_DEOPTS.load(Relaxed),
        requeued: REQUEUED.load(Relaxed),
        profile_faults: PROFILE_FAULTS.load(Relaxed),
        pre_refused: PRE_REFUSED.load(Relaxed),
        pre_refused_x87: PRE_REFUSED_X87.load(Relaxed),
        hot_exit_x87: HOT_EXIT_X87.load(Relaxed),
        x87_cut_root: X87_CUT_ROOT.load(Relaxed),
        x87_cut_callee: X87_CUT_CALLEE.load(Relaxed),
        x87_cut_root_hits: X87_CUT_ROOT_HITS.load(Relaxed),
        x87_cut_callee_hits: X87_CUT_CALLEE_HITS.load(Relaxed),
        given_up: std::array::from_fn(|k| GIVEUP[k].load(Relaxed)),
        fail_steps: FAIL_STEPS.load(Relaxed),
        heat_waits: HEAT_WAITS.load(Relaxed),
        budget_refused: BUDGET_REFUSED.load(Relaxed),
        func_slots: F_SLOTS.load(Relaxed),
        func_no_slot: F_NO_SLOT.load(Relaxed),
        func_asks: F_ASKS.load(Relaxed),
        func_rearms: F_REARMS.load(Relaxed),
        func_patched: F_PATCHED.load(Relaxed),
        func_callouts: F_CALLOUTS.load(Relaxed),
        func_resumes: F_RESUMES.load(Relaxed),
        func_abandoned: F_ABANDONED.load(Relaxed),
    }
}

/// What tier 2 did, one line per profile, attempt and installation (the last 256).
pub fn tier2_log() -> Vec<String> {
    LOG.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

fn log(s: String) {
    let mut l = LOG.lock().unwrap_or_else(|e| e.into_inner());
    if l.len() >= 256 {
        l.remove(0);
    }
    l.push(s);
}

/// A guest instruction as the profile saw it: in inline context ctx (an index into
/// Profile::ctxs), with the nodes executed after it and how often.
pub(super) struct PNode {
    pub ctx: u32,
    pub rip: u64,
    pub inst: Option<Inst>,
    /// The region compiler lowers it (lower::supported); else the region stops before it.
    pub ok: bool,
    pub count: u32,
    pub succ: Vec<(u32, u32)>,
    /// The instruction's bytes as decoded (a function profile checks them at install).
    pub bytes: [u8; 16],
    /// A CALL the function profile did not follow (tier2/func.rs, Config::t2func_callout):
    /// tier 1 ran its callee, and its successor is the return address in its own context.
    pub callout: bool,
}

impl PNode {
    /// Its bytes are still the ones decoded (or it was never decoded).
    fn current(&self) -> bool {
        let Some(i) = self.inst else {
            return true;
        };
        let n = i.len as usize;
        let mut b = [0u8; 16];
        super::code_avail(self.rip) >= n
            && super::xcopy::copy(&mut b[..n], self.rip)
            && b[..n] == self.bytes[..n]
    }
}

pub(super) struct Profile {
    pub head: u64,
    /// Node 0 is the head (context 0, the loop's own frame).
    pub nodes: Vec<PNode>,
    pub ids: Map<(u32, u64), u32>,
    /// Inline contexts: the return addresses of the enclosing calls, innermost last.
    pub ctxs: Vec<Vec<u64>>,
    pub ctx_ids: Map<Vec<u64>, u32>,
    pub iters: u32,
    pub steps: u64,
    /// MXCSR when the profile ended (the region is specialized on its controls).
    pub mxcsr: u32,
    /// A function's profile (tier2/func.rs): iters counts invocations, and its RETs out of the
    /// head's frame end the region (a stop there: tier 1 runs them).
    pub func: bool,
}

impl Profile {
    fn new(head: u64) -> Self {
        let mut p = Profile {
            head,
            nodes: Vec::new(),
            ids: Map::default(),
            ctxs: vec![Vec::new()],
            ctx_ids: Map::default(),
            iters: 0,
            steps: 0,
            mxcsr: 0,
            func: false,
        };
        p.ctx_ids.insert(Vec::new(), 0);
        p.node(0, head);
        p
    }

    fn node(&mut self, ctx: u32, rip: u64) -> u32 {
        if let Some(&n) = self.ids.get(&(ctx, rip)) {
            return n;
        }
        let n = self.nodes.len() as u32;
        self.nodes.push(PNode {
            ctx,
            rip,
            inst: None,
            ok: false,
            count: 0,
            succ: Vec::new(),
            bytes: [0; 16],
            callout: false,
        });
        self.ids.insert((ctx, rip), n);
        n
    }

    fn ctx_of(&mut self, v: Vec<u64>) -> u32 {
        if let Some(&c) = self.ctx_ids.get(&v) {
            return c;
        }
        let c = self.ctxs.len() as u32;
        self.ctxs.push(v.clone());
        self.ctx_ids.insert(v, c);
        c
    }

    /// Node n is a return out of the head's frame (a function profile's end).
    fn root_ret(&self, n: u32) -> bool {
        let node = &self.nodes[n as usize];
        self.func && node.ctx == 0 && node.inst.is_some_and(|i| i.op == Op::Ret)
    }

    fn edge(&mut self, from: u32, to: u32) {
        let s = &mut self.nodes[from as usize].succ;
        match s.iter_mut().find(|e| e.0 == to) {
            Some(e) => e.1 += 1,
            None => s.push((to, 1)),
        }
    }
}

// The profile's recoverable window (FLK2). The profile runs guest instructions in the
// interpreter outside generated code, where a guest fault (a load or store the guest takes a
// page fault on) used to reach no handler that could raise it: the process died. Each
// profiled instruction now runs through vmm_t2_step, which saves the callee-saved registers
// and puts the stack pointer of its own frame in its thread's window (fault::PROFILE_WINDOWS,
// by registry slot) while the step runs; the
// SIGSEGV/SIGBUS handler, for a fault no one else took (fault.rs handler, last), resumes at
// vmm_t2_step_fault with that stack pointer (recover_profile), which restores the registers
// and returns 0. The frames it skips (window_step's callee step_call, interp::step and what it
// calls) hold nothing to release at a guest access: see window_step.
#[cfg(target_arch = "aarch64")]
macro_rules! t2_step_asm {
    ($p:literal, $vis:literal) => {
        std::arch::global_asm!(
            ".text",
            ".p2align 2",
            concat!(".globl ", $p, "vmm_t2_step"),
            concat!($vis, " ", $p, "vmm_t2_step"),
            concat!($p, "vmm_t2_step:"),
            // x0: the step's argument, x1: the step, x2: this thread's window
            "stp x29, x30, [sp, #-176]!",
            "mov x29, sp",
            "stp x19, x20, [sp, #16]",
            "stp x21, x22, [sp, #32]",
            "stp x23, x24, [sp, #48]",
            "stp x25, x26, [sp, #64]",
            "stp x27, x28, [sp, #80]",
            "stp d8, d9, [sp, #96]",
            "stp d10, d11, [sp, #112]",
            "stp d12, d13, [sp, #128]",
            "stp d14, d15, [sp, #144]",
            "str x2, [sp, #160]",
            "mov x9, sp",
            "str x9, [x2]",
            "blr x1",
            "b 1f",
            // the handler's resume point: SP is the frame's again (recover_profile)
            concat!(".globl ", $p, "vmm_t2_step_fault"),
            concat!($vis, " ", $p, "vmm_t2_step_fault"),
            concat!($p, "vmm_t2_step_fault:"),
            "mov x0, #0",
            "1:",
            // the window closes on both ways out
            "ldr x2, [sp, #160]",
            "str xzr, [x2]",
            "ldp x19, x20, [sp, #16]",
            "ldp x21, x22, [sp, #32]",
            "ldp x23, x24, [sp, #48]",
            "ldp x25, x26, [sp, #64]",
            "ldp x27, x28, [sp, #80]",
            "ldp d8, d9, [sp, #96]",
            "ldp d10, d11, [sp, #112]",
            "ldp d12, d13, [sp, #128]",
            "ldp d14, d15, [sp, #144]",
            "ldp x29, x30, [sp], #176",
            "ret",
        );
    };
}

#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
t2_step_asm!("_", ".private_extern");
#[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
t2_step_asm!("", ".hidden");

#[cfg(target_arch = "aarch64")]
unsafe extern "C" {
    /// Call `step(arg)` (its result) with this thread's window open at `window`; 0 when a guest
    /// fault in it was resumed at `vmm_t2_step_fault`.
    fn vmm_t2_step(
        arg: *mut std::ffi::c_void,
        step: extern "C" fn(*mut std::ffi::c_void) -> u64,
        window: *mut u64,
    ) -> u64;
    fn vmm_t2_step_fault();
}

/// Threads inside a window now: the handler looks its thread's window up only while one is.
static IN_WINDOW: AtomicU64 = AtomicU64::new(0);

/// How far below its window's frame a fault's stack pointer may be (the interpreter's frames).
const WINDOW_STACK: u64 = 1 << 20;

/// The code a guest access in a window runs in, each [start, end) (0, 0: unknown): this
/// image's text, the interpreter's, and the C library's text holding memmove and memset, which
/// string_op's REP MOVS and STOS fast path calls (interp.rs). A fault elsewhere, a host bug
/// outside the interpreter or a nested handler on the same stack, is not the window's. Set
/// once, before the first window opens (note_window_text).
static WINDOW_TEXT: [[AtomicU64; 2]; 3] = [const { [AtomicU64::new(0), AtomicU64::new(0)] }; 3];
static WINDOW_TEXT_ONCE: std::sync::Once = std::sync::Once::new();

fn note_window_text() {
    WINDOW_TEXT_ONCE.call_once(|| {
        let code = [
            libc::memmove as *const () as usize,
            libc::memset as *const () as usize,
            step_call as *const () as usize,
        ];
        for ([lo, hi], at) in WINDOW_TEXT.iter().zip(code) {
            if let Some((s, e)) = super::host::image_text(at) {
                lo.store(s, Relaxed);
                hi.store(e, Relaxed);
            }
        }
    });
}

/// Is `pc` in [`WINDOW_TEXT`] (async-signal-safe: atomics only)?
fn in_window_text(pc: u64) -> bool {
    WINDOW_TEXT
        .iter()
        .any(|[lo, hi]| lo.load(Relaxed) <= pc && pc < hi.load(Relaxed))
}

struct StepCall {
    cpu: *mut CpuState,
    res: Result<(), Fault>,
}

extern "C" fn step_call(c: *mut std::ffi::c_void) -> u64 {
    // SAFETY: window_step's StepCall and its thread's state; guest code at cpu.rip is mapped
    // (profile's contract).
    unsafe {
        #[cfg(feature = "test-hooks")]
        {
            let h = PROFILE_STEP_HOOK.load(Relaxed);
            if h != 0 {
                std::mem::transmute::<usize, fn()>(h)();
            }
        }
        let c = &mut *(c as *mut StepCall);
        c.res = interp::step(&mut *c.cpu);
    }
    1
}

/// interp::step in this thread's window: a guest fault there is Fault::PageFault at the
/// instruction (cpu.rip, fault_addr and fault_info as the helper window's in fault.rs).
///
/// What a resumed fault skips, at a guest access of interp::step and what it calls: no lock
/// (the interpreter takes none: CLFLUSH, the one that reads smc state, ends a profile before it
/// runs), no RefCell borrow (the WOW64 thread-local's are taken by far transfers, which a
/// profile stops before, and touch no guest memory), no heap allocation (none on the path: CPUID's brand
/// string formats with no guest access open). The guest state is what the interpreter left,
/// as in the interpreter helper's window (fault.rs redirect_exit), where the same interp::step
/// faults the same way: registers are written after the accesses that may fault (push, pop),
/// except what x86 itself leaves (a REP string instruction's progress); exec's own error path
/// is skipped, so rip is set back here and FPSR made MXCSR's flags again (interp::sync_fpsr).
/// A panic in the step aborts (extern "C"), as it may not unwind through vmm_t2_step.
///
/// `slot` is this thread's registry slot (fault::profile_slot), which holds its window; with
/// none (the registry full) the step runs without a window, as before the window existed.
///
/// # Safety
/// As interp::step.
#[cfg(target_arch = "aarch64")]
unsafe fn window_step(cpu: &mut CpuState, slot: Option<usize>) -> Result<(), Fault> {
    let Some(i) = slot else {
        // SAFETY: the caller's contract.
        return unsafe { interp::step(cpu) };
    };
    let at = cpu.rip;
    let mut c = StepCall {
        cpu: &raw mut *cpu,
        res: Ok(()),
    };
    IN_WINDOW.fetch_add(1, Relaxed);
    // SAFETY: c and the slot's window outlive the call; vmm_t2_step keeps the C ABI's saved
    // registers and writes the window only on this thread, as recover_profile does.
    let done = unsafe {
        vmm_t2_step(
            (&raw mut c).cast(),
            step_call,
            super::fault::PROFILE_WINDOWS[i].as_ptr(),
        )
    };
    IN_WINDOW.fetch_sub(1, Relaxed);
    if done != 0 {
        return c.res;
    }
    let [addr, syn] = &super::fault::PROFILE_WINDOW_FAULTS[i];
    let (addr, esr, status) = (
        addr.load(Relaxed),
        syn.load(Relaxed) as u32,
        (syn.load(Relaxed) >> 32) as u32,
    );
    cpu.rip = at;
    cpu.fault_addr = if cpu.bits32 == 1 {
        addr & 0xffff_ffff
    } else {
        addr
    };
    cpu.fault_info = match esr >> 26 {
        0x20 | 0x21 => crate::state::fault::EXEC,
        0x24 | 0x25 if esr & (1 << 6) != 0 => crate::state::fault::WRITE,
        _ => 0,
    };
    // Wine's verdict (a guard page, a stack overflow) is the guest's exception, as for a fault
    // in generated code (fault.rs wine_hook)
    if status != 0 && status != 0xc000_0005 {
        cpu.fault_info |= (status as u64) << crate::state::fault::STATUS_SHIFT;
    }
    interp::sync_fpsr(cpu);
    PROFILE_FAULTS.fetch_add(1, Relaxed);
    Err(Fault::PageFault)
}

#[cfg(not(target_arch = "aarch64"))]
unsafe fn window_step(cpu: &mut CpuState, _slot: Option<usize>) -> Result<(), Fault> {
    // SAFETY: the caller's contract.
    unsafe { interp::step(cpu) }
}

/// Execute one guest instruction in the interpreter inside this thread's fault-recovery window
/// ([`window_step`] / [`recover_profile`]): a guest page fault during the step (such as a KUSD
/// read-modify-write whose JIT load faulted as a read and whose interpreter store then faults as a
/// write) returns `Err(Fault::PageFault)` with exact `cpu.rip`, `cpu.fault_addr`, and
/// `cpu.fault_info` instead of an uncaught host signal.
///
/// # Safety
/// As [`interp::step`]. The calling thread must already be registered with `jit::fault` (e.g.
/// after `Emulator::run` / `JitThread::run` returned on it).
pub unsafe fn step_in_window(cpu: &mut CpuState) -> Result<(), Fault> {
    note_window_text();
    interp::sync_fpsr(cpu);
    let slot = super::fault::slot_for(cpu);
    // SAFETY: the caller's contract.
    unsafe { window_step(cpu, slot) }
}

/// From a SIGSEGV/SIGBUS handler, last before it passes the fault on (fault.rs: our handler,
/// and Wine's hook at its unresolved stage with Wine's `status` for the fault, else 0): a fault
/// of this thread inside its profile window (its registry slot's window set, the stack pointer
/// within WINDOW_STACK below it, the pc in WINDOW_TEXT and not in generated code) resumes at
/// vmm_t2_step_fault with the
/// window's frame. True when it was one. Async-signal-safe: atomics only (the registry lookup
/// only while a window is open; no thread-local), no allocation, lock or logging.
///
/// # Safety
/// `mc` is the signal's machine context for this thread.
#[cfg(target_arch = "aarch64")]
pub(crate) unsafe fn recover_profile(mc: super::host::Mc, status: u32) -> bool {
    if IN_WINDOW.load(Relaxed) == 0 {
        return false;
    }
    // (a thread the registry does not know has no window)
    let Some(i) = super::fault::profile_slot() else {
        return false;
    };
    let top = super::fault::PROFILE_WINDOWS[i].load(Relaxed);
    // SAFETY: the caller's contract.
    unsafe {
        let ss = &mut *super::host::ss(mc);
        if top == 0
            || ss.__sp >= top
            || top - ss.__sp > WINDOW_STACK
            || !in_window_text(ss.__pc)
            || cache::contains(ss.__pc)
        {
            return false;
        }
        let mut esr = super::host::esr(mc);
        // (a locked operation's write probe or atomic, reported without WnR on an unmapped
        // page: a write, as fault.rs redirect_exit counts it)
        if matches!(esr >> 26, 0x24 | 0x25) && super::fault::atomic_rmw(*(ss.__pc as *const u32)) {
            esr |= 1 << 6;
        }
        let [addr, syn] = &super::fault::PROFILE_WINDOW_FAULTS[i];
        addr.store(super::host::far(mc), Relaxed);
        syn.store(u64::from(esr) | u64::from(status) << 32, Relaxed);
        ss.__sp = top;
        ss.__pc = vmm_t2_step_fault as *const () as u64;
    }
    true
}

/// [`window_step`] of `i` at cpu.rip, a REP string instruction whose count (RCX; ECX or CX
/// with the address-size prefix, `bits32` code's ECX) is above [`PROFILE_REP_MAX`] in slices
/// of that many elements, a request pending looked at between two: [`StepStop::Pending`] when one
/// (or overwritten REP bytes at `cpu.rip`) stopped it there, RIP at the instruction, the count and
/// RSI/RDI x86's for the elements done. A slice runs with the count set to its elements, which
/// then goes back to what is left of the whole; before every slice (the first included, since
/// `profile` caches decoded instructions across loop iterations), `at` is decoded again so a REP
/// whose bytes were overwritten stops cleanly (`Ok((0, StepStop::Pending))` before slice 1)
/// without running the replacement bytes with a sliced RCX. The next slice runs while the string
/// goes on (MOVS, STOS, LODS; REPE / REPNE CMPS and SCAS while ZF says so), up to `max` slices,
/// the steps left of the profile's budget. A fault in a slice leaves the count x86's too. Returns
/// `Ok((steps, stop))`: the steps taken (1 for an instruction, one per slice for a long string,
/// or 0 if overwritten before the first slice) and why it stopped.
///
/// # Safety
/// As [`window_step`].
unsafe fn profile_step(
    cpu: &mut CpuState,
    slot: Option<usize>,
    i: &Inst,
    bits32: bool,
    max: u64,
) -> Result<(u64, StepStop), Fault> {
    let mask = match (i.addr_ovr, bits32) {
        (true, true) => 0xffff,
        (true, false) | (false, true) => 0xffff_ffff,
        (false, false) => u64::MAX,
    };
    let count = |c: &CpuState| c.gpr[reg::RCX] & mask;
    let string = matches!(i.op, Op::Movs | Op::Stos | Op::Lods | Op::Cmps | Op::Scas);
    if i.rep == decode::Rep::None || !string || count(cpu) <= PROFILE_REP_MAX {
        // SAFETY: the caller's contract.
        unsafe { window_step(cpu, slot) }?;
        return Ok((1, StepStop::Done));
    }
    let at = cpu.rip;
    let mut n = 0;
    loop {
        // (a REP whose bytes changed — between two visits of a cached node in one profile, or
        // by an earlier slice / concurrent SMC / unmap — must not run replacement bytes with a
        // sliced RCX; stop at `at` with the remaining count)
        let mut b = [0u8; 16];
        let avail = super::code_avail(at).min(b.len());
        let same = avail != 0
            && super::xcopy::copy(&mut b[..avail], at)
            && decode::decode_mode(&b[..avail], at, bits32).is_ok_and(|j| {
                j.op == i.op
                    && j.rep == i.rep
                    && j.size == i.size
                    && j.addr_ovr == i.addr_ovr
                    && j.seg == i.seg
                    && j.lock == i.lock
                    && j.len == i.len
            });
        if !same {
            return Ok((n, StepStop::Pending));
        }
        let total = count(cpu);
        let slice = total.min(PROFILE_REP_MAX);
        cpu.gpr[reg::RCX] = cpu.gpr[reg::RCX] & !mask | slice;
        // SAFETY: the caller's contract.
        let r = unsafe { window_step(cpu, slot) };
        // (the slice's elements not done: a fault's, or CMPS / SCAS ended by ZF)
        let undone = count(cpu);
        cpu.gpr[reg::RCX] = cpu.gpr[reg::RCX] & !mask | (undone.wrapping_add(total - slice) & mask);
        r?;
        n += 1;
        let zf = cpu.rflags() & crate::state::fl::ZF != 0;
        let more = undone == 0
            && total > slice
            && match (i.op, i.rep) {
                (Op::Cmps | Op::Scas, decode::Rep::Rep) => zf,
                (Op::Cmps | Op::Scas, _) => !zf,
                _ => true,
            };
        if !more {
            return Ok((n, StepStop::Done));
        }
        cpu.rip = at;
        if cpu.pending_byte(0) != 0 {
            return Ok((n, StepStop::Pending));
        }
        if n >= max {
            return Ok((n, StepStop::Budget));
        }
    }
}

/// Run the loop at cpu.rip (= head) in the interpreter until it has come back to the head
/// want times, or fewer within PROFILE_BUDGET, recording what it executed. Err(None): given up
/// (a system call or another instruction the run loop must see, such as CLFLUSH, whose flush of
/// a given-up line only the run loop acts on (jit::FLUSH_LINE), an address it leaves at, a return
/// out of the loop's frame, a request pending, the budget), with cpu wherever the interpreter left
/// it, which the run loop continues from; Err(Some(f)): the interpreter raised f at cpu.rip. A new
/// node whose bytes lie on a page not yet verified to run (`exec::verified`, DEP and guard pages)
/// is left to the run loop, which asks and raises the guest's fault where the page may not run.
/// `is_exit` is the run loop's exact test (`Jit::is_exit`: the registered exits and native code,
/// the ARM64EC predicate) and the indirect-branch stub's EC bitmap (`Jit::t2_stops_at`), asked
/// once per new node: the lossy `ExitSet` alone let the profile decode a native callee's ARM64
/// bytes as x86 and run them (seen under VMMATE_X86_TIER2=1).
///
/// A control transfer the profile gives up after (at an exit: native code or a registered exit;
/// at a limit; a return out of the frame) is undone first: RIP and RSP go back to the transfer,
/// which tier 1 then runs. Tier 1 enters an ARM64EC target inline through its entry thunk (ec_call); handed to
/// the host at the target instead, with `[RSP-8] == target` (`push f; ret`, or a tail jump whose
/// target was pushed and popped before it), the state made xtajit64.c's run_loop take the jump for
/// a return into ARM64EC code and enter the callee without its thunk on a stack misaligned by 8
/// (ImageGlass under VMMATE_X86_TIER2).
///
/// # Safety
/// Guest code at cpu.rip is mapped (the run loop's contract).
unsafe fn profile(
    cpu: &mut CpuState,
    head: u64,
    want: u32,
    exits: &native::ExitSet,
    is_exit: &dyn Fn(u64) -> bool,
) -> Result<Profile, ProfileErr> {
    let mut p = Profile::new(head);
    let mut cur = 0u32;
    // steps when the profile last came back to the head
    let mut at_head = 0u64;
    // (an i386 guest's code: 32-bit decoding, 4-byte stack words)
    let bits32 = cpu.bits32 == 1;
    let word = if bits32 { 4 } else { 8 };
    let slot = super::fault::profile_slot();
    if slot.is_some() {
        note_window_text();
    }
    // RIP and RSP before the last instruction when it was a control transfer, to undo it when
    // it reached an exit; for an indirect CALL also the stack slot its push overwrote, which
    // its operand may read (`call *-8(%rsp)`) when tier 1 runs it again
    let mut transfer: Option<(u64, u64, Option<u64>)> = None;
    let undo = |cpu: &mut CpuState, t: Option<(u64, u64, Option<u64>)>| {
        if let Some((rip, rsp, slot)) = t {
            cpu.rip = rip;
            cpu.gpr[reg::RSP] = rsp;
            if let Some(v) = slot {
                // SAFETY: the slot the CALL's push has just written.
                unsafe {
                    if bits32 {
                        (rsp.wrapping_sub(4) as *mut u32).write_unaligned(v as u32)
                    } else {
                        (rsp.wrapping_sub(8) as *mut u64).write_unaligned(v)
                    }
                };
            }
        }
    };
    loop {
        if cpu.pending_byte(0) != 0 {
            undo(cpu, transfer);
            return Err(give_up_err(0, p.steps));
        }
        let rip = cpu.rip;
        if exits.contains(rip) {
            undo(cpu, transfer);
            return Err(give_up_err(1, p.steps));
        }
        let i = match p.nodes[cur as usize].inst {
            Some(i) => i,
            None => {
                if is_exit(rip) {
                    log(format!("profile {head:#x}: stops at {rip:#x}, an exit"));
                    undo(cpu, transfer);
                    return Err(give_up_err(2, p.steps));
                }
                let n = super::code_avail(rip);
                if n == 0 {
                    return Err(give_up_err(3, p.steps));
                }
                // SAFETY: n readable bytes at rip (code_avail).
                let bytes = unsafe { std::slice::from_raw_parts(rip as *const u8, n) };
                let Ok(i) = decode::decode_mode(bytes, rip, bits32) else {
                    return Err(give_up_err(3, p.steps));
                };
                if !super::exec::verified(rip) || !super::exec::verified(rip + i.len as u64 - 1) {
                    log(format!(
                        "profile {head:#x}: stops at {rip:#x}, not verified"
                    ));
                    return Err(give_up_err(3, p.steps));
                }
                if matches!(
                    i.op,
                    Op::Int
                        | Op::Int3
                        | Op::Syscall
                        | Op::Ud2
                        | Op::Hlt
                        | Op::FarJmp
                        | Op::FarCall
                        | Op::Retf
                        | Op::LoadSeg
                        | Op::Clflush
                ) {
                    log(format!("profile {head:#x}: stops at {rip:#x} {:?}", i.op));
                    return Err(give_up_err(4, p.steps));
                }
                p.nodes[cur as usize].inst = Some(i);
                p.nodes[cur as usize].ok = lower::supported(&i, bits32);
                p.nodes[cur as usize].bytes[..i.len as usize]
                    .copy_from_slice(&bytes[..i.len as usize]);
                i
            }
        };
        p.nodes[cur as usize].count += 1;
        let rsp = cpu.gpr[reg::RSP];
        // (LOOP, LOOPE and LOOPNE are not undone: they also decrement RCX, which tier 1 would
        // decrement again; their rel8 targets lie in the x64 code around them)
        transfer = match i.op {
            Op::Call | Op::Jmp | Op::JmpInd | Op::Jcc | Op::Jrcxz | Op::Ret => {
                Some((rip, rsp, None))
            }
            Op::CallInd if bits32 => super::xcopy::read::<4>(rsp.wrapping_sub(word))
                .map(|b| (rip, rsp, Some(u32::from_le_bytes(b) as u64))),
            Op::CallInd => super::xcopy::read::<8>(rsp.wrapping_sub(word))
                .map(|b| (rip, rsp, Some(u64::from_le_bytes(b)))),
            _ => None,
        };
        let limit = if p.iters == 0 {
            PROFILE_BUDGET.min(first_budget())
        } else {
            PROFILE_BUDGET
        };
        // SAFETY: this fn's contract.
        let (n, stop) =
            unsafe { profile_step(cpu, slot, &i, bits32, limit.saturating_sub(p.steps)) }
                .map_err(ProfileErr::Fault)?;
        // (a long REP string's slices count against the budget, one step each)
        match stop {
            StepStop::Done => p.steps += n - 1,
            // (stopped between two slices of a REP string, RIP at it, x86's registers for the
            // elements done: a request pending, or the budget)
            StepStop::Pending => {
                p.steps += n;
                return Err(give_up_err(0, p.steps));
            }
            StepStop::Budget => {
                p.steps += n;
                return Err(give_up_err(7, p.steps));
            }
        }
        let ctx = p.nodes[cur as usize].ctx;
        let nctx = match i.op {
            // (32-bit `call $+5`: a push, which no RET of the loop's pairs with; lower.rs
            // call_ctx)
            Op::Call if bits32 && i.target == rip + i.len as u64 => ctx,
            Op::Call | Op::CallInd => {
                let mut v = p.ctxs[ctx as usize].clone();
                if v.len() >= MAX_DEPTH {
                    undo(cpu, transfer);
                    return Err(give_up_err(5, p.steps));
                }
                v.push(rip + i.len as u64);
                p.ctx_of(v)
            }
            Op::Ret => {
                let mut v = p.ctxs[ctx as usize].clone();
                if v.pop() != Some(cpu.rip) {
                    // out of the loop's frame, or not to the call's return address: tier 1
                    // runs the return (into an exit too)
                    if exits.contains(cpu.rip) || is_exit(cpu.rip) {
                        log(format!(
                            "profile {head:#x}: stops at {:#x}, an exit (a return)",
                            cpu.rip
                        ));
                    }
                    undo(cpu, transfer);
                    return Err(give_up_err(6, p.steps));
                }
                p.ctx_of(v)
            }
            _ => ctx,
        };
        let next = p.node(nctx, cpu.rip);
        p.edge(cur, next);
        p.steps += 1;
        if next == 0 {
            p.iters += 1;
            at_head = p.steps;
            if p.iters >= want || p.steps + p.steps / p.iters as u64 > PROFILE_BUDGET {
                p.mxcsr = cpu.mxcsr;
                return Ok(p);
            }
        }
        if p.steps >= PROFILE_BUDGET
            || p.nodes.len() > MAX_NODES
            || (p.iters == 0 && p.steps >= first_budget())
        {
            undo(cpu, transfer);
            return Err(give_up_err(7, p.steps));
        }
        let tail = tail_mult();
        if p.iters != 0
            && tail != 0
            && p.steps - at_head > tail * (at_head / p.iters as u64) + TAIL_SLACK
        {
            undo(cpu, transfer);
            return Err(give_up_err(8, p.steps));
        }
        cur = next;
    }
}

impl Jit {
    /// Jit::link of slot to target: tier 2 wants the loop head target instead (a back edge to
    /// a head not tried yet whose first instruction the region compiler lowers). The slot stays
    /// unlinked; the run loop takes the request with Jit::t2_take. Before Config::tier2_heat
    /// such exits the slot stays unlinked with no request.
    pub(super) fn t2_wants(&mut self, slot: usize, target: u64, epoch: u64) -> bool {
        // (an exit from code entered before the translations changed: t2_prepare would refuse
        // its profile, and its epoch may be one a flush reset (880 row 130 E1))
        if epoch != self.epoch
            || !self.cfg.t2_on()
            || self.cfg.single_step
            || !matches!(self.cfg.tso, Tso::None | Tso::Hardware)
            || self.smc_id.is_none()
            || !super::fault::guest_faults_on()
            || self.t2.tried.contains(&target)
            || (self.cfg.given_up_checks && super::smc::given_up(target))
            || self.t2_stops_at(target)
        {
            return false;
        }
        // (a slot of a kept tier-1 head block: its key is T1_HEAD | head)
        let Some((_, &src)) = self.by_host.range(..=slot).next_back() else {
            return false;
        };
        // (stage 1: no region seeded inside a unit, TIER3 jit/unitrt.rs; after the back-edge test,
        // which is cheap, where in_unit's candidate list is not)
        if !self.t2_back_edge(slot, src & !T1_HEAD, target) || self.in_unit(target) {
            return false;
        }
        // (not hot yet: the slot stays unlinked, and its next exits count on; cold heads'
        // counts are forgotten when the map is full)
        if self.cfg.tier2_heat > 1 {
            if self.t2.heat.len() >= HEAT_MAX && !self.t2.heat.contains_key(&target) {
                self.t2.heat.clear();
            }
            let h = self.t2.heat.entry(target).or_insert(0);
            *h += 1;
            if *h < self.cfg.tier2_heat {
                HEAT_WAITS.fetch_add(1, Relaxed);
                return true;
            }
            self.t2.heat.remove(&target);
        }
        // (the profiles have had their share of the time: the loop stays in tier 1, linked, and
        // is not asked for again until the slot is unlinked: a flush, or its target dropped)
        if !self.t2_budget_ok() {
            return false;
        }
        self.t2.tried.insert(target);
        // (a head the region would stop at costs its whole profile for nothing: x87 code)
        if let Err(op) = self.t2_head_lowered(target) {
            REFUSED.fetch_add(1, Relaxed);
            PRE_REFUSED.fetch_add(1, Relaxed);
            if op.is_some_and(is_x87_op) {
                PRE_REFUSED_X87.fetch_add(1, Relaxed);
            }
            log(format!(
                "head {target:#x}: refused before profiling: {op:?}"
            ));
            return false;
        }
        if let Some((_, old, _, e)) = self
            .t2
            .pending
            .replace((slot, target, self.cfg.tier2, epoch))
        {
            self.t2_landed(old, e);
        }
        self.t2.inflight.insert(target, epoch);
        true
    }

    /// The profiles are within Config::tier2_budget (else counted as a refusal).
    fn t2_budget_ok(&self) -> bool {
        if self.cfg.tier2_budget == 0 {
            return true;
        }
        let t0 = *BUDGET_START.get_or_init(std::time::Instant::now);
        let allowed = (t0.elapsed().as_nanos() as u64 / 1000)
            .saturating_mul(self.cfg.tier2_budget as u64)
            .saturating_add(BUDGET_GRACE_NS);
        if PROFILE_NS.load(Relaxed) > allowed {
            BUDGET_REFUSED.fetch_add(1, Relaxed);
            return false;
        }
        true
    }

    /// The instruction at `head` is one a region can start with: Err with its op (None:
    /// unreadable or undecodable) otherwise.
    fn t2_head_lowered(&self, head: u64) -> Result<(), Option<Op>> {
        let mut b = [0u8; 16];
        let n = super::code_avail(head).min(b.len());
        let i = (n != 0 && super::xcopy::copy(&mut b[..n], head))
            .then(|| decode::decode_mode(&b[..n], head, self.cfg.bits32).ok())
            .flatten();
        match i {
            Some(i) if lower::supported(&i, self.cfg.bits32) => Ok(()),
            i => Err(i.map(|i| i.op)),
        }
    }

    /// Could tier 2 take a loop whose head is `head` (`t2_wants`' checks that do not change
    /// while the code stays): tier 1 then leaves that loop's back edges as slots for it, and
    /// forms no region and no in-block loop there. A head it never takes (an x87 first
    /// instruction, a TSO mode it does not compile) keeps them (with tier 2 on
    /// everywhere, one game lost its 3,124 tier-1 regions to heads tier 2 refuses).
    pub(crate) fn t2_head(&self, head: u64) -> bool {
        self.cfg.t2_on()
            && !self.cfg.single_step
            && matches!(self.cfg.tso, Tso::None | Tso::Hardware)
            && (self.smc_id.is_some() || self.stage_t2)
            && super::fault::guest_faults_on()
            && !(self.cfg.given_up_checks && super::smc::given_up(head))
            && !self.t2_stops_at(head)
            && self.t2_head_lowered(head).is_ok()
    }

    /// Tier 2 holds `head`: its region is installed there (the tier-1 head block kept under
    /// `T1_HEAD | head`), in flight, or its back-edge exits are still counting toward
    /// [`super::Config::tier2_heat`]. A unit stops at such a head (translate/unit.rs): a unit formed
    /// over it before its heat ran out would keep it from tier 2 for good (`t2_wants` seeds no
    /// region inside a unit).
    pub(crate) fn t2_holds(&self, head: u64) -> bool {
        self.t2.inflight.contains_key(&head)
            || self.t2.heat.contains_key(&head)
            || self.blocks.contains_key(&(T1_HEAD | head))
    }

    /// Tier 2 is working on `head` ([`T2::inflight`]).
    pub(super) fn t2_in_flight(&self, head: u64) -> bool {
        self.t2.inflight.contains_key(&head)
    }

    /// The want for `head` made at `epoch` is over (installed, refused or replaced): its
    /// in-flight entry goes, unless a want made after a flush holds it now.
    pub(super) fn t2_landed(&mut self, head: u64, epoch: u64) {
        if self.t2.inflight.get(&head) == Some(&epoch) {
            self.t2.inflight.remove(&head);
        }
    }

    /// A profile stops at a: the run loop leaves generated code there (`Jit::is_exit`); in
    /// 32-bit code, tier 1 calls a native implementation bound there (`Jit::native_at`), whose
    /// x86 body a region must not run in its place; or the EC bitmap the indirect-branch stub
    /// reads (`data::EC_MAP`, `Config::inline_ec`) marks a's page, where tier 1 enters
    /// ARM64EC code inline through ec_call. The stub's test is its own: with the bitmap set and
    /// no native predicate that agrees with it, the profile followed an indirect CALL into the
    /// callee and ran its ARM64 bytes as x86 (a page fault at the callee: fp_mode's native
    /// callees under VMMATE_X86_TIER2). With Config::spinwait, a poll loop's head
    /// (jit/spinwait.rs): its tier-1 block calls the back-off helper, which a region would skip.
    fn t2_stops_at(&self, a: u64) -> bool {
        self.is_exit(a)
            || (self.cfg.bits32 && self.native_at(a).is_some())
            || (self.cfg.spinwait && self.spin_heads.contains(&a))
            || {
                let map = self.ec_map();
                map != 0 && super::ec_page(map, a)
            }
    }

    /// The slot at address slot, in a block starting at guest src, would ask Jit::t2_wants
    /// for target (Jit::tc_group's pre-links leave such slots unlinked): a branch back, and
    /// with Config::tier2_span no call's slot (a call is no back edge) nor one from more than
    /// the span after its head (a jump far back is a tail call into code placed before, not a
    /// loop: Octane's V8 builtins call and jump to one another, and 90 % of the heads profiled
    /// returned out of the frame or never came back).
    pub(super) fn t2_back_edge(&self, slot: usize, src: u64, target: u64) -> bool {
        if target > src {
            return false;
        }
        if self.cfg.tier2_span == 0 {
            return true;
        }
        // SAFETY: slot is a 4-byte instruction inside our cache (Jit::link's, Jit::tc_group's).
        let call = a64::is_bl(unsafe { *(slot as *const u32) });
        !call && src - target <= self.cfg.tier2_span
    }

    /// Head was tried (profiled, or refused) since the last flush.
    pub(super) fn t2_tried(&self, head: u64) -> bool {
        self.t2.tried.contains(&head)
    }

    pub(super) fn t2_take(&mut self) -> Option<(usize, u64, u32, u64)> {
        self.t2.pending.take()
    }

    /// Take back a want that a replayed link made ([`super::Config::lockfree_hits`]: a link
    /// deferred while the lock was busy, made at the thread's next lock take): its thread is
    /// not at the head, so nothing profiles it now. The head is not tried and its heat is one
    /// short of the threshold, so its next live exit asks again.
    pub(super) fn t2_unask(&mut self, (_, head, _, epoch): (usize, u64, u32, u64)) {
        self.t2.tried.remove(&head);
        self.t2_landed(head, epoch);
        if self.cfg.tier2_heat > 1 {
            self.t2.heat.insert(head, self.cfg.tier2_heat - 1);
        }
    }

    /// A profile of `head` was given up for a request pending (a suspend, a kick, a split-lock
    /// stop during a long REP string): as [`Self::t2_unask`], up to MAX_RETRIES times, so a loop
    /// often interrupted there still tiers up. Guarded on ownership (`inflight[head] == epoch`):
    /// a want replaced by a flush (`t2_flush` clears `inflight`) or already landed is left alone,
    /// while a want that survived an epoch bump without a flush (e.g. an SMC drop) is still landed
    /// and unasked here in one lock acquisition.
    pub(super) fn t2_reask(&mut self, head: u64, epoch: u64) {
        if self.t2.inflight.get(&head) != Some(&epoch) {
            return;
        }
        let n = self.t2.retries.entry(head).or_default();
        *n += 1;
        if *n < MAX_RETRIES {
            self.t2_unask((0, head, 0, epoch));
        } else {
            self.t2_landed(head, epoch);
        }
    }

    /// The guest range [lo, end) of the region whose code holds host `pc`, installed since the
    /// last flush and maybe dropped since (fault mapping: fault.rs, under the lock).
    pub(crate) fn region_at(&self, pc: usize) -> Option<(u64, u64)> {
        let (_, h) = self.t2.hosts.range(..=pc).next_back()?;
        (pc < h.end).then_some((h.lo, h.guest_end))
    }

    /// The deopt stub of the guest memory access at host `pc` in a region installed since the
    /// last flush, maybe dropped since (its guest-fault entry; +8 is its rerun entry); None: no
    /// region, or no access there. Called from the fault handler under the lock (no allocation).
    pub(crate) fn t2_deopt_at(&self, pc: usize) -> Option<usize> {
        let (&start, h) = self.t2.hosts.range(..=pc).next_back()?;
        if pc >= h.end {
            return None;
        }
        let off = (pc - start) as u32;
        let k = h.deopt.binary_search_by_key(&off, |d| d.0).ok()?;
        Some(start + h.deopt[k].1 as usize)
    }

    /// The region at host `host` was dropped (an invalidation, or the cache replaced): its head
    /// may tier up again, up to MAX_DROPS drops. Its records stay. True when a
    /// live region was dropped: the caller then kicks every emulated thread
    /// (fault::kick_all_running), and only once the region is out of the lookup table (a thread
    /// kicked before that looked its head up again without the lock, found the region and went
    /// on looping in it with no kick left to come: FLK2, xo1_tier2_fault_in_dropped_region).
    /// One still looping in the region, on back edges no link restore reaches, leaves at its
    /// next safe point (a load of `CpuState::pending`, seen as soon as the store is) and looks
    /// the code up again. Patching the safe points' code instead is not enough: an LDRB
    /// rewritten under a running thread is no concurrent modification AArch64 allows (only B,
    /// BL, NOP and a few others are), and the running thread kept the old word for rounds under
    /// qemu (xcodegen other_thread_patches_its_callers_continuation, 26 of 40 parallel runs).
    #[must_use]
    pub(super) fn t2_dropped(&mut self, host: usize) -> bool {
        let Some(h) = self.t2.hosts.get_mut(&host).filter(|h| h.live) else {
            return false;
        };
        h.live = false;
        let head = h.head;
        let n = self.t2.drops.entry(head).or_default();
        *n += 1;
        if *n < MAX_DROPS {
            self.t2.tried.remove(&head);
            self.t2.retries.remove(&head);
            REQUEUED.fetch_add(1, Relaxed);
            // (a function head counts again from its next translation on)
            self.t2f_requeue(head);
        }
        true
    }

    pub(super) fn t2_reset_rstub(&mut self) {
        self.t2.rstub = 0;
    }

    /// Every region was dropped with the code cache (Jit::replace_cache, which kicks every
    /// thread once the table is clear).
    pub(super) fn t2_cache_replaced(&mut self) {
        // (the next call-out makes its stub in the new cache)
        self.t2_reset_rstub();
        let live: Vec<usize> = self
            .t2
            .hosts
            .iter()
            .filter(|(_, h)| h.live)
            .map(|(&k, _)| k)
            .collect();
        for k in live {
            let _ = self.t2_dropped(k);
        }
    }

    /// Jit::reclaim: the regions of the unmapped cache `[lo, hi)` (all dropped) are forgotten,
    /// so no fault at those addresses finds one (another cache may be mapped there later).
    pub(super) fn t2_forget_range(&mut self, lo: usize, hi: usize) {
        let mut gone = self.t2.hosts.split_off(&lo);
        let mut above = gone.split_off(&hi);
        self.t2.hosts.append(&mut above);
        debug_assert!(gone.values().all(|h| !h.live));
    }

    /// Jit::flush: no region is left anywhere, and every head may tier up again.
    pub(super) fn t2_flush(&mut self) {
        self.t2 = T2::default();
    }

    /// What lower::compile needs for the region p saw, read under the lock (None: refused):
    /// the translations unchanged since the profile began, the tier-1 head block (translated
    /// now if the back edge that asked was its first link), the flags tier 1 reads where an
    /// exit of the region goes: the addresses the profile never reached, the instructions the
    /// compiler does not lower and the guarded transfers (a stop a shrink adds, or a successor
    /// seen only in another inline context, takes every flag as live).
    fn t2_prepare(&mut self, epoch: u64, p: &Profile) -> Option<lower::Env> {
        if !self.t2_same(epoch, p.head) {
            t2_refuse(p.head, "translations changed while profiling");
            return None;
        }
        // The tier-1 head block is the region's exit to its own head (lower.rs exit_stub); the
        // back edge that asked was never linked, so the head may not be translated yet.
        if !self.blocks.contains_key(&p.head) {
            let _w = cache::WriteWindow::open();
            if !super::exec::verified(p.head)
                || self.compile(p.head).is_err()
                || epoch != self.epoch
            {
                t2_refuse(p.head, "no tier-1 head");
                return None;
            }
        }
        let t1_head = self.blocks.get(&p.head)?.host;
        let seen: HashSet<u64, Fixed> = p.nodes.iter().map(|n| n.rip).collect();
        let mut at: Vec<u64> = p.ctxs.iter().flatten().copied().collect();
        let mut own = Vec::new();
        for n in &p.nodes {
            let Some(i) = n.inst else { continue };
            if !n.ok || matches!(i.op, Op::CallInd | Op::JmpInd | Op::Ret) {
                own.push(n.rip);
            }
            at.push(n.rip + i.len as u64);
            if matches!(i.op, Op::Jcc | Op::Jmp | Op::Call) {
                at.push(i.target);
            }
        }
        at.retain(|rip| !seen.contains(rip));
        let mut live = Map::default();
        self.ahead.clear();
        for rip in at.into_iter().chain(own) {
            live.entry(rip).or_insert_with(|| self.live_in(rip, 2));
        }
        let ahead = std::mem::take(&mut self.ahead);
        let ahead_hash = ahead_hash(&ahead);
        Some(lower::Env {
            link: self.cfg.link,
            exact_de: self.cfg.exact_de,
            exit: self.stubs.exit,
            helper: self.stubs.helper,
            carrier_dyn: self.stubs.carrier_dyn,
            indirect: self.stubs.indirect,
            t1_head,
            live,
            ahead,
            ahead_hash,
            bits32: self.cfg.bits32,
            cfg: self.cfg,
            counters: 0,
        })
    }

    /// No translation was dropped since epoch; else head may ask again (any drop anywhere bumps
    /// the epoch), up to MAX_RETRIES times — only when this want still owns `inflight[head]`
    /// (consistent with `t2_reask`: after a flush, `t2_flush` cleared `inflight` and any `tried`
    /// entry belongs to a later epoch).
    fn t2_same(&mut self, epoch: u64, head: u64) -> bool {
        if epoch == self.epoch {
            return true;
        }
        if self.t2.inflight.get(&head) == Some(&epoch) {
            let n = self.t2.retries.entry(head).or_default();
            *n += 1;
            if *n < MAX_RETRIES {
                self.t2.tried.remove(&head);
            }
        }
        false
    }

    /// Put the compiled region o in place of the T1 block at p.head (4.7 of the design) if no
    /// translation was dropped since epoch and the T1 head block is still the one at t1_head:
    /// its pages write-protected and its bytes checked again, the code pushed, the T1 head's
    /// incoming links, table entry and slot re-pointed to it.
    fn t2_install(
        &mut self,
        p: &Profile,
        (slot, epoch, t1_head): (usize, u64, usize),
        (ahead, hash): (&[(u64, u64)], Option<u64>),
        o: &mut lower::Out,
    ) -> Result<usize, &'static str> {
        let head = p.head;
        if !self.t2_same(epoch, head) {
            return Err("translations changed while compiling");
        }
        if self.blocks.get(&head).map(|b| b.host) != Some(t1_head) {
            return Err("tier-1 head changed while compiling");
        }
        let bytes = o.code.len() * 4;
        if self.cache.remaining() < bytes + (512 << 10) {
            return Err("code cache full");
        }
        let Some(me) = self.smc_id else {
            return Err("no write tracking");
        };
        let _w = cache::WriteWindow::open();
        let mask = !(smc::page_size() - 1);
        let mut last = u64::MAX;
        for &(a, n) in &o.hashed {
            for x in [a, a + n as u64 - 1] {
                if x & mask != last {
                    last = x & mask;
                    smc::protect(me, &mut self.alias, x, x + 1);
                }
            }
        }
        // the bytes its exit liveness was read from (Block::ahead): this translator among their
        // pages' owners, and none of them writable without a fault
        for &(a, e) in ahead.iter().filter(|&&(a, e)| e > a) {
            for x in [a, e - 1] {
                if x & mask != last {
                    last = x & mask;
                    smc::protect(me, &mut self.alias, x, x + 1);
                }
            }
            if smc::given_up(a)
                || smc::given_up(e - 1)
                || smc::untracked_writable(a)
                || smc::untracked_writable(e - 1)
            {
                return Err("exit liveness read from a page writable without a fault");
            }
        }
        // (written while the region compiled without the lock: its pages were protected when
        // read, but a write fault there drops no block of the region yet)
        if !ahead.is_empty() && (hash.is_none() || ahead_hash(ahead) != hash) {
            return Err("exit liveness bytes changed while compiling");
        }
        // (a page writable with no smc slot, or with given_up_checks a given-up page: a region's
        // body there could change without a fault, and regions do not check their bytes, SIG2;
        // check_every_block: no block may skip its check)
        if o.hashed
            .iter()
            .any(|&(a, n)| smc::untracked_writable(a) || smc::untracked_writable(a + n as u64 - 1))
        {
            return Err("code in a page writable without a slot");
        }
        if self.cfg.check_every_block {
            return Err("every block checks its bytes");
        }
        if self.cfg.given_up_checks
            && o.hashed
                .iter()
                .any(|&(a, n)| smc::given_up_inst(a) || smc::given_up(a + n as u64 - 1))
        {
            return Err("code in a given-up page");
        }
        if translate::rehash(&o.hashed) != Some(o.hash) {
            return Err("guest code changed");
        }
        // (a function profile spans invocations run at different epochs: every instruction it
        // decoded still holds the bytes it was decoded from, now that writes fault; tier2/func.rs)
        if p.func && !p.nodes.iter().all(PNode::current) {
            return Err("guest code changed between invocations");
        }
        if self.cfg.align != super::CodeAlign::Off {
            // (a region is a loop: its lowest back-edge target, else its entry; Config::align)
            let h = super::cache::back_target(&o.code).unwrap_or(0);
            self.stats.align_pad += self.cache.align(h) as u64;
        }
        let at = self.cache.cursor();
        // (Config::cache_units: a tier-1 block in an older unit may lie beyond reach)
        if o.relocs
            .iter()
            .any(|&(p, _, to)| !a64::b_reaches(at + p as usize, to))
        {
            return Err("a target beyond branch reach");
        }
        for &(p, bl, to) in &o.relocs {
            let from = at + p as usize;
            o.code[p as usize / 4] = if bl {
                a64::bl_word(from, to)
            } else {
                a64::b_word(from, to)
            };
        }
        let host = self.cache.push(&o.code);
        debug_assert_eq!(host, at);
        // (VMMATE_X86_JIT_DUMP as for tier-1 blocks: `.inst` lines, read once per region)
        if let Some(v) = jit_dump()
            && super::dump_wanted(&v, &o.bounds)
        {
            eprintln!(
                "// region {head:#x} -> {host:#x} ({} guest insts, {} host words)",
                o.ninsts,
                o.code.len()
            );
            for w in &o.code {
                eprintln!(".inst {w:#010x}");
            }
            for &(h, g) in &o.bounds {
                eprintln!("// guest {g:#x} +{h:#x}");
            }
        }
        // The tier-1 head block stays, under T1_HEAD | head (never a guest address): its code
        // is the region's exit to the head, so faults, samples and SMC drops still find it.
        // The region covers what the head block covers too (its range, its direct native
        // entries' windows): a write that drops the head block drops the region, whose exits
        // to the head branch into that block's code.
        let (incoming, (t1_lo, t1_end, t1_deps, t1_ahead)) = match self.blocks.remove(&head) {
            Some(mut b) => {
                self.unindex(head, &b);
                let incoming = std::mem::take(&mut b.incoming);
                let cover = (b.guest_lo, b.guest_end, b.deps.clone(), b.ahead.clone());
                self.index(T1_HEAD | head, &b);
                self.blocks.insert(T1_HEAD | head, b);
                (incoming, cover)
            }
            None => return Err("no tier-1 head"),
        };
        self.wall_tags.remove(&head);
        for &(s, orig) in &incoming {
            // SAFETY: a patched slot word inside our cache.
            let w = unsafe { *(s as *const u32) };
            // (Config::cache_units: a slot beyond reach keeps the head block's code, which
            // stays the region's exit to the head)
            if !a64::b_reaches(s, host) {
                continue;
            }
            let nw = if a64::is_bl(w) {
                a64::bl_word(s, host)
            } else if w & 0xfc00_0000 == 0x1400_0000 {
                a64::b_word(s, host)
            } else if w & 0xff00_0010 == 0x5400_0000 {
                let d = ((((w >> 5) & 0x7ffff) as i32) << 13) >> 13;
                let to = (s as i64 + 4 * d as i64) as usize;
                a64::bcond_retarget(w, s, to, host).unwrap_or(orig)
            } else {
                continue;
            };
            self.cache.write(s, &[nw]);
        }
        let (lo, end) = (o.lo.min(t1_lo), o.end.max(t1_end));
        let block = Block {
            host,
            guest_lo: lo,
            guest_end: end,
            incoming,
            host_len: bytes,
            bounds: std::mem::take(&mut o.bounds),
            states: Vec::new(),
            deps: t1_deps,
            hash: o.hash,
            zone: None,
            bcond_slots: Box::new([]),
            // (Config::t2func_callout: the continuations of its call-outs, ring-only; a drop
            // patches each NOP into a branch to its dispatch exit, as tier 1's)
            conts: std::mem::take(&mut o.conts).into_boxed_slice(),
            ics: Box::new([]),
            ic_skips: Box::new([]),
            // (a live region's drop kicks the threads: Jit::invalidate_blocks_inner, once the
            // region's head is out of the table; Jit::t2_dropped reports the drop)
            loops: false,
            pure_ret_leaf: false,
            ahead: super::merge_runs(
                &mut ahead
                    .iter()
                    .chain(t1_ahead.iter())
                    .copied()
                    .filter(|&(a, e)| e > a && !(a >= lo && e <= end))
                    .collect(),
            ),
            unit: false,
            region: false,
            canon: false,
            cached: false,
            inl_big: Box::new([]),
            dead_check_end: 0,
        };
        RECORDS.fetch_add(o.deopt.len() as u64, Relaxed);
        self.t2.hosts.insert(
            host,
            Host {
                end: host + bytes,
                lo: block.guest_lo,
                guest_end: block.guest_end,
                head,
                live: true,
                deopt: std::mem::take(&mut o.deopt).into_boxed_slice(),
            },
        );
        self.index(head, &block);
        self.blocks.insert(head, block);
        self.table_insert(head, host);
        if slot != 0 {
            self.patch_slot(slot, head, host);
        }
        // (Config::tier2_func: the kept tier-1 head block counts no more)
        if self.t2.fslots.contains_key(&head) {
            self.t2f_patch_out(head);
        }
        self.code_lo = self.code_lo.min(o.lo);
        self.code_hi = self.code_hi.max(o.end);
        for &(a, e) in ahead.iter().chain(t1_ahead.iter()) {
            self.code_lo = self.code_lo.min(a);
            self.code_hi = self.code_hi.max(e);
        }
        Ok(host)
    }
}

/// The hash of the bytes in `runs` ([lo, hi)), None when one cannot be read.
fn ahead_hash(runs: &[(u64, u64)]) -> Option<u64> {
    let mut chunks = Vec::new();
    for &(a, e) in runs {
        let mut x = a;
        while x < e {
            let n = (e - x).min(32);
            chunks.push((x, n as u8));
            x += n;
        }
    }
    translate::rehash(&chunks)
}

/// `op` is an x87 instruction the region compiler does not lower (`Op::Fwait` is lowered).
fn is_x87_op(op: Op) -> bool {
    matches!(
        op,
        Op::X87(_) | Op::Fninit | Op::Fnclex | Op::Fldcw | Op::Fnstcw | Op::Fnstsw
    )
}

/// Node `n` is an x87 instruction the region compiler stops before.
fn is_x87_cut(n: &PNode) -> bool {
    !n.ok && n.inst.is_some_and(|i| is_x87_op(i.op))
}

/// Form and compile the region p saw, again without each instruction an attempt failed at
/// (no lock held: env is what Jit::t2_prepare read under it).
fn compile_region(env: &lower::Env, p: &Profile) -> Result<lower::Out, &'static str> {
    let (mut root_cut, mut callee_cut) = (false, false);
    let (mut root_hits, mut callee_hits) = (0u64, 0u64);
    for node in &p.nodes {
        if is_x87_cut(node) {
            if node.ctx == 0 {
                root_cut = true;
                root_hits += u64::from(node.count);
            } else {
                callee_cut = true;
                callee_hits += u64::from(node.count);
            }
        }
    }
    if root_cut {
        X87_CUT_ROOT.fetch_add(1, Relaxed);
        X87_CUT_ROOT_HITS.fetch_add(root_hits, Relaxed);
    }
    if callee_cut {
        X87_CUT_CALLEE.fetch_add(1, Relaxed);
        X87_CUT_CALLEE_HITS.fetch_add(callee_hits, Relaxed);
    }
    let mut stop = vec![false; p.nodes.len()];
    // (a function's RETs out of its frame: region exits, which tier 1's RET runs; under
    // Config::t2func_ret nodes, lowered as tier 1's RET in the region: lower.rs frame_exit)
    if !env.cfg.t2f_ret_on() {
        for (n, s) in stop.iter_mut().enumerate() {
            *s = p.root_ret(n as u32);
        }
    }
    // (32-bit code: RETs taken as forwarded until one is not; lower::compile)
    let mut guard = vec![false; p.nodes.len()];
    // (Config::t2_ret_fwd: return slots kept across joins until a join does not agree)
    let mut ret_join = true;
    let mut tries = 0;
    loop {
        ATTEMPTS.fetch_add(1, Relaxed);
        for _ in 1..TIER2_COMPILE_REPS.load(Relaxed) {
            let r = region::Region::new(p, &stop);
            let _ = lower::compile(env, &r, &guard, ret_join);
        }
        let r = region::Region::new(p, &stop);
        if env.bits32 && hot_exit(p, &r) {
            if root_cut || callee_cut {
                HOT_EXIT_X87.fetch_add(1, Relaxed);
            }
            return Err("the hot path leaves the region after a few instructions");
        }
        // (x64: a region that holds none of the loop's back edges, stopped before them at an
        // instruction it does not lower, runs from its head to that exit every iteration and
        // pays an exit and a re-entry for a few instructions: TGAP movaps_movups_movss_ldst
        // stopped at MOVSD after 5 of its 16, 1.4x tier 1's time with the NZCV carrier saved at
        // each entry and converted at each exit. A branch to the head the profile did not take
        // is a back edge still: an inner loop profiled on its last iteration, unit_hot.rs; a
        // function's region has none; one that runs 16 instructions an iteration or more before
        // its exit stays, xo1_bench callchain)
        if !env.bits32
            && !p.func
            && hot_exit(p, &r)
            && !r.header.iter().any(|&h| h)
            && !r.order.iter().any(|&n| {
                let node = &p.nodes[n as usize];
                node.ctx == 0
                    && node.inst.is_some_and(|i| {
                        matches!(
                            i.op,
                            Op::Jcc | Op::Jmp | Op::Jrcxz | Op::Loop | Op::Loope | Op::Loopne
                        ) && i.target == p.nodes[0].rip
                    })
            })
        {
            return Err(NO_LOOP);
        }
        let e = match lower::compile(env, &r, &guard, ret_join) {
            Ok(o) => return Ok(o),
            Err(e) => e,
        };
        if e.why == lower::RET_GUARD
            && let Some(n) = e.node
            && !guard[n as usize]
        {
            guard[n as usize] = true;
            log(format!(
                "region {:#x}: the RET at {:#x} is guarded",
                p.head, p.nodes[n as usize].rip
            ));
            continue;
        }
        if e.why == lower::RET_JOIN && ret_join {
            ret_join = false;
            log(format!(
                "region {:#x}: return slots forgotten at joins",
                p.head
            ));
            continue;
        }
        let at = e.node.map(|n| p.nodes[n as usize].rip).unwrap_or(0);
        log(format!(
            "region {:#x}: attempt {tries}: {} at {at:#x}",
            p.head, e.why
        ));
        match e.node {
            Some(n) if n != 0 && tries < MAX_SHRINKS => {
                stop[n as usize] = true;
                tries += 1;
            }
            _ => return Err(e.why),
        }
    }
}

/// 32-bit code (x86-t2-i386.md 2.8): the profiled iterations left region r (at a stop: x87,
/// VEX, a string instruction) in half of them or more, after fewer than 16 guest instructions
/// in it on average. Such a region pays an exit and a re-entry an iteration for little (the
/// cf_bench slab kernel: 80 host instructions an iteration in tier 1, 90 in its region).
fn hot_exit(p: &Profile, r: &region::Region) -> bool {
    let iters = u64::from(p.iters.max(1));
    let mut inside = 0u64;
    let mut leaves = 0u64;
    for &n in &r.order {
        let node = &p.nodes[n as usize];
        inside += u64::from(node.count);
        leaves += node
            .succ
            .iter()
            .filter(|&&(s, _)| r.pos[s as usize] == region::NONE && !p.root_ret(s))
            .map(|&(_, c)| u64::from(c))
            .sum::<u64>();
    }
    leaves * 2 >= iters && inside < 16 * iters
}

/// [compile_region]'s refusal of an x64 region with no back edge.
pub const NO_LOOP: &str = "the region holds none of the loop's back edges";

fn t2_refuse(head: u64, why: &'static str) {
    REFUSED.fetch_add(1, Relaxed);
    {
        let mut w = WHY.lock().unwrap_or_else(|e| e.into_inner());
        match w.iter_mut().find(|e| e.0 == why) {
            Some(e) => e.1 += 1,
            None => w.push((why, 1)),
        }
    }
    log(format!("region {head:#x}: refused: {why}"));
}

impl JitThread {
    /// The run loop's side of Jit::t2_wants: profile the loop at cpu.rip and compile its
    /// region without the lock, which only Jit::t2_prepare and Jit::t2_install take. Some: the
    /// interpreter raised a fault (at cpu.rip). However it ends, the head is no longer in flight.
    ///
    /// # Safety
    /// Guest code at cpu.rip is mapped (JitThread::run's contract).
    pub(super) unsafe fn t2_tier_up(
        &mut self,
        cpu: &mut CpuState,
        want: (usize, u64, u32, u64),
    ) -> Option<Exit> {
        // SAFETY: this fn's contract.
        let (r, landed) = unsafe { self.t2_tier_up_at(cpu, want) };
        if !landed {
            self.shared.lock().t2_landed(want.1, want.3);
        }
        r
    }

    /// [`Self::t2_tier_up`]'s work. Returns `(exit, landed)`: `landed` is true when this call
    /// already landed `head`'s in-flight entry under the lock (so the caller must not land it
    /// again and risk deleting another thread's later want).
    ///
    /// # Safety
    /// As [`Self::t2_tier_up`].
    unsafe fn t2_tier_up_at(
        &mut self,
        cpu: &mut CpuState,
        (slot, head, iters, epoch): (usize, u64, u32, u64),
    ) -> (Option<Exit>, bool) {
        // (a WoW64 thread in 64-bit code runs single steps, which never ask: only a request of
        // this thread's own mode is taken)
        if cpu.rip != head || cpu.bits32 > 1 {
            return (None, false);
        }
        // (the profile window's one-time host lookup, a dladdr and Mach-O walk that can take
        // long on a cold image, is not guest profiling: outside the budget's clock)
        note_window_text();
        let t0 = std::time::Instant::now();
        // SAFETY: this fn's contract.
        let shared = &self.shared;
        // SAFETY: this fn's contract (no lock held here: is_exit takes the translation lock).
        let p = unsafe {
            profile(cpu, head, iters, &shared.exit_set, &|a| {
                shared.lock().t2_stops_at(a)
            })
        };
        PROFILE_NS.fetch_add(t0.elapsed().as_nanos() as u64, Relaxed);
        let p = match p {
            Err(ProfileErr::Fault(f)) => return (Some(Exit::Fault(f)), false),
            Err(ProfileErr::GivenUp(pending)) => {
                REFUSED.fetch_add(1, Relaxed);
                log(format!("profile {head:#x}: given up at {:#x}", cpu.rip));
                if pending {
                    self.shared.lock().t2_reask(head, epoch);
                    return (None, true);
                }
                return (None, false);
            }
            Ok(p) => p,
        };
        PROFILE_STEPS.fetch_add(p.steps, Relaxed);
        self.t2_build(&p, slot, epoch);
        (None, false)
    }

    /// Compile the region profile `p` saw and put it in its head's place (`slot`: the back
    /// edge that asked, 0 none), the translations unchanged since `epoch`: true when installed.
    pub(super) fn t2_build(&mut self, p: &Profile, slot: usize, epoch: u64) -> bool {
        let head = p.head;
        let Some(mut env) = ({
            let mut j = self.shared.lock();
            let t = std::time::Instant::now();
            let env = j.t2_prepare(epoch, p);
            LOCK_NS.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
            env
        }) else {
            return false;
        };
        let counters: Option<&'static Counters> =
            count_on().then(|| &*Box::leak(Box::new([const { AtomicU64::new(0) }; lower::C_N])));
        if let Some(c) = counters {
            env.counters = c.as_ptr() as u64;
        }
        let t0 = std::time::Instant::now();
        let res = compile_region(&env, p).and_then(|mut o| {
            match TIER2_TEST_HOOK.load(Relaxed) {
                0 => {}
                3 => {
                    while TIER2_TEST_HOOK.load(Relaxed) == 3 {
                        std::thread::sleep(std::time::Duration::from_millis(1));
                    }
                }
                _ => match TIER2_TEST_HOOK.swap(0, Relaxed) {
                    1 => self.shared.lock().replace_cache(),
                    2 => {
                        self.shared.lock().invalidate(head, 1);
                    }
                    _ => {}
                },
            }
            let mut j = self.shared.lock();
            let t = std::time::Instant::now();
            let host = j.t2_install(
                p,
                (slot, epoch, env.t1_head),
                (&env.ahead, env.ahead_hash),
                &mut o,
            );
            LOCK_NS.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
            host.map(|h| (h, o))
        });
        let ns = t0.elapsed().as_nanos() as u64;
        COMPILE_NS.fetch_add(ns, Relaxed);
        match res {
            Ok((host, o)) => {
                REGIONS.fetch_add(1, Relaxed);
                GUEST_INSTS.fetch_add(o.ninsts as u64, Relaxed);
                HOST_WORDS.fetch_add(o.code.len() as u64, Relaxed);
                if let Some(c) = counters {
                    COUNTED.lock().unwrap_or_else(|e| e.into_inner()).push((
                        head,
                        o.ninsts as u32,
                        o.code.len() as u32,
                        c,
                    ));
                }
                log(format!(
                    "region {head:#x}: installed at {host:#x}: {} guest insts, {} host words, {ns} ns, {}",
                    o.ninsts,
                    o.code.len(),
                    o.notes
                ));
            }
            Err(why) => {
                t2_refuse(head, why);
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod spinwait_tests {
    use super::super::{Config, Jit};

    #[test]
    fn regions_stop_at_poll_loop_heads_only_with_the_switch() {
        for on in [false, true] {
            let mut j = Jit::new(Config {
                spinwait: on,
                ..Config::default()
            });
            j.spin_heads.insert(0x7000_1000);
            assert_eq!(j.t2_stops_at(0x7000_1000), on);
            assert!(!j.t2_stops_at(0x7000_2000));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Config, Jit};
    fn publish(j: &mut Jit, head: u64, marker: u32) -> usize {
        let host = j.cache.push(&[0xd503_201f; 16]);
        let b = crate::jit::Block {
            host,
            guest_lo: head,
            guest_end: head + 8,
            incoming: Vec::new(),
            host_len: 64,
            bounds: vec![(0, head), (16, head + 3), (40, head + 3)],
            states: vec![(1, crate::jit::statemap::InsnState::CANONICAL)],
            deps: Vec::new(),
            hash: 0,
            zone: None,
            bcond_slots: Box::new([]),
            conts: Box::new([]),
            ics: Box::new([]),
            ic_skips: Box::new([]),
            loops: false,
            pure_ret_leaf: false,
            ahead: Box::new([]),
            unit: false,
            region: false,
            canon: false,
            cached: false,
            inl_big: Box::new([]),
            dead_check_end: marker,
        };
        j.index(head, &b);
        j.blocks.insert(head, b);
        host
    }

    fn promote(j: &mut Jit, head: u64) -> usize {
        let host = publish(j, head, 0);
        j.t2.tried.insert(head);
        j.t2_install(
            &super::Profile::new(head),
            (0, j.epoch, host),
            (&[], None),
            &mut super::lower::Out {
                code: vec![0xd503_201f; 16],
                hashed: Vec::new(),
                hash: crate::jit::translate::rehash(&[]).unwrap(),
                relocs: vec![],
                lo: head,
                end: head + 0x9000,
                bounds: vec![(0, head)],
                ninsts: 1,
                notes: String::new(),
                deopt: vec![],
                conts: vec![],
            },
        )
        .unwrap();
        host
    }

    #[test]
    fn t2_invalidate_cascades_t1_and_repromotes() {
        const CANON: Option<&crate::jit::statemap::InsnState> =
            Some(&crate::jit::statemap::InsnState::CANONICAL);
        let shared = crate::jit::SharedJit::new(Config {
            tier2: 32,
            cache_bytes: 4 << 20,
            ..Config::default()
        });
        let mut j = shared.lock();
        j.cfg.check_every_block = false;
        let head = 0x40_0000u64;
        let t1_a = promote(&mut j, head);
        assert_eq!(j.insn_at(t1_a + 20, false), Some((head + 3, CANON)));
        assert_eq!(j.covering(head + 0x8000, head + 0x8001), vec![head]);
        assert!(j.invalidate(head + 0x8000, 1));
        assert!(!j.blocks.contains_key(&(super::T1_HEAD | head)));
        assert!(!j.blocks.contains_key(&head));
        assert!(!j.t2.tried.contains(&head));
        assert!(j.by_host.is_empty());
        assert_eq!(j.insn_at(t1_a + 20, false), None);
        assert_eq!(j.insn_at(t1_a + 20, true), Some((head + 3, CANON)));
        let t1_b = promote(&mut j, head);
        assert_ne!(t1_b, t1_a);
        assert_eq!(j.insn_at(t1_a + 20, false), None);
        assert_eq!(j.insn_at(t1_a + 20, true), Some((head + 3, CANON)));
        assert_eq!(j.insn_at(t1_b + 20, false), Some((head + 3, CANON)));
    }

    #[test]
    fn retired_exact_and_dead_check_reclaim_lifecycle() {
        const CANON: Option<&crate::jit::statemap::InsnState> =
            Some(&crate::jit::statemap::InsnState::CANONICAL);
        let mut j = Jit::new(Config {
            cache_bytes: 4 << 20,
            cache_reclaim: true,
            ..Config::default()
        });
        j.cfg.cache_units = 0;
        let (g1, g2) = (0x40_0000u64, 0x40_1000u64);
        let h2 = publish(&mut j, g2, 16);
        let h1 = publish(&mut j, g1, 16);
        assert!(h2 < h1);
        for (g, h) in [(g1, h1), (g2, h2)] {
            assert_eq!(j.insn_at(h + 4, true), Some((g, None)));
            assert!(j.in_dead_check(h + 4) && !j.in_dead_check(h + 16));
            assert_eq!(j.insn_at(h + 20, false), Some((g + 3, CANON)));
        }
        assert!(j.drop_blocks(vec![g1]));
        assert_eq!(j.insn_at(h1 + 4, true), Some((g1, None)));
        assert!(j.in_dead_check(h1 + 4) && !j.in_dead_check(h1 + 16));
        assert_eq!(j.insn_at(h1 + 20, false), None);
        assert_eq!(j.insn_at(h1 + 20, true), Some((g1 + 3, CANON)));
        assert_eq!(j.insn_at(h2 + 20, false), Some((g2 + 3, CANON)));
        let check_retired = |j: &Jit| {
            for (g, h) in [(g1, h1), (g2, h2)] {
                assert_eq!(j.insn_at(h + 20, false), None);
                assert_eq!(j.insn_at(h + 20, true), Some((g + 3, CANON)));
                assert_eq!(j.insn_at(h + 4, true), Some((g, None)));
                assert!(j.in_dead_check(h + 4) && !j.in_dead_check(h + 16));
            }
        };
        j.replace_cache();
        check_retired(&j);
        j.replace_cache();
        check_retired(&j);
        j.reclaim_seen = (u64::MAX, 0);
        assert!(j.reclaim(&mut Vec::new()));
        check_retired(&j);
        j.reclaim_seen = (u64::MAX, 0);
        let _ = j.reclaim(&mut Vec::new());
        assert!(j.retired.is_empty());
        for h in [h1, h2] {
            assert_eq!(j.insn_at(h + 20, true), None);
            assert_eq!(j.insn_at(h + 4, true), None);
            assert!(!j.in_dead_check(h + 4));
        }
    }

    /// 880 row 125 I1: a tier-up that outlived a flush lands with its old epoch and leaves the
    /// head's later want in flight; the later want's own landing clears it.
    #[test]
    fn a_landing_from_before_a_flush_keeps_a_later_want_in_flight() {
        let mut j = Jit::new(Config::default());
        j.t2.inflight.insert(0x1000, 1);
        j.t2_flush();
        j.t2.inflight.insert(0x1000, 2);
        j.t2_landed(0x1000, 1);
        assert!(j.t2_in_flight(0x1000), "the later want stays in flight");
        j.t2_landed(0x1000, 2);
        assert!(!j.t2_in_flight(0x1000), "its own landing clears it");
    }

    /// A REP string above PROFILE_REP_MAX runs in slices with the interpreter's
    /// one-step result (registers, flags, memory), one step per slice: MOVS, STOS and LODS of 1,
    /// 2, 4 and 8 bytes, REPE / REPNE CMPS and SCAS ending by ZF at a slice's last element or in
    /// a later slice, and the address-size prefix's ECX count; with a request pending, or a
    /// budget of one step, it stops after the first slice at the instruction with x86's
    /// registers for the elements done. (A fault in a slice: tests/repbulk_stop.rs, which has
    /// the guest-fault handler.)
    #[test]
    fn a_profile_runs_a_long_rep_string_in_stoppable_slices() {
        use super::{PROFILE_REP_MAX, StepStop, profile_step};
        use crate::decode;
        use crate::state::{CpuState, reg};
        const N: usize = 0x10000;
        // (code, RCX, DF, element size, a byte changed at that index: SCAS's destination, the
        // others' source)
        type Case = (&'static [u8], u64, bool, u64, Option<usize>);
        let cases: [Case; 13] = [
            (&[0xf3, 0xaa], 10000, false, 1, None),
            (&[0x66, 0xf3, 0xab], 9000, false, 2, None),
            (&[0xf3, 0xa5], 9000, true, 4, None),
            (&[0xf3, 0x48, 0xa5], 6000, true, 8, None),
            (&[0xf3, 0xac], 10000, false, 1, None),
            (&[0xf3, 0x48, 0xad], 6000, false, 8, None),
            (&[0xf3, 0xa6], 10000, false, 1, Some(4095)),
            (&[0xf3, 0xa6], 10000, false, 1, Some(7000)),
            (&[0xf2, 0xae], 10000, false, 1, Some(4095)),
            (&[0xf3, 0xae], 10000, false, 1, Some(9000)),
            (&[0xf3, 0x66, 0xaf], 9000, false, 2, Some(2 * 6000)),
            // (the address-size prefix counts ECX, here 0: one step, as before, even with a
            // request pending; its EDI cannot point at a buffer, above 4 GiB on macOS)
            (&[0x67, 0xf3, 0xaa], 0xdead_0000_0000_0000, false, 1, None),
            (&[0xf3, 0xaa], 100, false, 1, None),
        ];
        for (code, rcx, back, size, mark) in cases {
            for (pending, max) in [(false, u64::MAX), (true, u64::MAX), (false, 1)] {
                let stops = pending || max == 1;
                let mut text = code.to_vec();
                text.push(0x90);
                let scas = matches!(code.last(), Some(0xae | 0xaf));
                let mut src = vec![0x5au8; N];
                if let Some(k) = mark.filter(|_| !scas) {
                    src[k] = 0x11;
                }
                let start = if back { N as u64 - 8 } else { 0 };
                let run = |sliced: bool| {
                    let mut dst = vec![0x5au8; N];
                    if let Some(k) = mark.filter(|_| scas) {
                        dst[k] = 0x11;
                    }
                    let mut c = CpuState::new();
                    c.rip = text.as_ptr() as u64;
                    c.gpr[reg::RSI] = src.as_ptr() as u64 + start;
                    c.gpr[reg::RDI] = dst.as_mut_ptr() as u64 + start;
                    c.gpr[reg::RCX] = rcx;
                    c.gpr[reg::RAX] = 0x5a;
                    c.set_rflags(0x202 | if back { 0x400 } else { 0 });
                    if pending && sliced {
                        c.set_pending_byte(0, 1);
                    }
                    let i = decode::decode_mode(&text, c.rip, false).expect("decode");
                    // SAFETY: the code and the buffers are ours, every access inside them.
                    let r = unsafe {
                        if sliced {
                            profile_step(&mut c, None, &i, false, max)
                        } else {
                            crate::interp::step(&mut c).map(|()| (1, StepStop::Done))
                        }
                    };
                    let regs = (
                        c.rip - text.as_ptr() as u64,
                        c.gpr[reg::RCX],
                        c.gpr[reg::RSI].wrapping_sub(src.as_ptr() as u64),
                        c.gpr[reg::RDI].wrapping_sub(dst.as_ptr() as u64),
                        c.rflags() & 0xcd5,
                        c.gpr[reg::RAX],
                    );
                    (r, regs, dst)
                };
                let want = run(false);
                let got = run(true);
                let what = format!("{code:x?} rcx {rcx:#x} pending {pending} max {max}");
                let mask = if code[0] == 0x67 {
                    0xffff_ffff
                } else {
                    u64::MAX
                };
                let count = rcx & mask;
                // (the elements the whole string does; CMPS / SCAS that end within the first
                // slice: as one step)
                let elems = count - (want.1.1 & mask);
                if !stops || count <= PROFILE_REP_MAX || elems <= PROFILE_REP_MAX {
                    let steps = elems.div_ceil(PROFILE_REP_MAX).max(1);
                    assert_eq!(got.0, Ok((steps, StepStop::Done)), "{what}: (steps, stop)");
                    assert_eq!(got.1, want.1, "{what}: (rip, rcx, rsi, rdi, flags, rax)");
                    assert!(got.2 == want.2, "{what}: memory");
                    continue;
                }
                // a request or the budget: stopped after the first slice, at the instruction
                let moved = PROFILE_REP_MAX * size;
                let at = |s: u64| if back { s - moved } else { s + moved };
                let lods = matches!(code.last(), Some(0xac | 0xad));
                let movs = !scas && !matches!(code.last(), Some(0xaa | 0xab)) && !lods;
                let want_stop = if pending {
                    StepStop::Pending
                } else {
                    StepStop::Budget
                };
                assert_eq!(got.0, Ok((1, want_stop)), "{what}: (steps, stop)");
                assert_eq!(
                    (got.1.0, got.1.1, got.1.2, got.1.3),
                    (
                        0,
                        rcx - PROFILE_REP_MAX,
                        if movs || lods { at(start) } else { start },
                        if lods { start } else { at(start) },
                    ),
                    "{what}: (rip, rcx, rsi, rdi)"
                );
            }
        }
    }

    /// A REP string whose first slice overwrites its own bytes (e.g. a self-clearing stub) stops
    /// slicing before re-decoding the overwritten bytes, leaving RIP at the REP and RCX at the
    /// exact remaining count without executing the replacement bytes with a sliced RCX.
    #[test]
    fn a_profile_stops_slicing_when_the_rep_bytes_are_overwritten() {
        use super::{PROFILE_REP_MAX, StepStop, profile_step};
        use crate::decode;
        use crate::state::{CpuState, reg};
        const COUNT: u64 = 10000;
        const REP_OFF: usize = 16;
        let mut buf = vec![0xeeu8; 0x4000];
        // f3 aa = rep stosb; AL = 0x59 = `pop rcx`, which would pop RSP and corrupt RCX if run
        buf[REP_OFF] = 0xf3;
        buf[REP_OFF + 1] = 0xaa;
        let stack = [0x1234_5678_9abc_def0u64; 4];
        let at = buf.as_ptr() as u64 + REP_OFF as u64;
        let dst = buf.as_mut_ptr() as u64;
        let rsp0 = stack.as_ptr() as u64;
        let mut c = CpuState::new();
        c.rip = at;
        c.gpr[reg::RDI] = dst;
        c.gpr[reg::RCX] = COUNT;
        c.gpr[reg::RAX] = 0x59;
        c.gpr[reg::RSP] = rsp0;
        c.set_rflags(0x202);
        let i = decode::decode_mode(&buf[REP_OFF..], at, false).expect("decode");
        // SAFETY: `buf` and `stack` are our live writable allocations.
        let r = unsafe { profile_step(&mut c, None, &i, false, u64::MAX) };
        assert_eq!(r, Ok((1, StepStop::Pending)));
        assert_eq!(c.rip, at, "RIP stays at the REP");
        assert_eq!(
            c.gpr[reg::RCX],
            COUNT - PROFILE_REP_MAX,
            "RCX is the exact remaining count"
        );
        assert_eq!(
            c.gpr[reg::RDI],
            dst + PROFILE_REP_MAX,
            "RDI moved one slice"
        );
        assert_eq!(c.gpr[reg::RSP], rsp0, "overwritten `pop rcx` never ran");
        assert!(buf[..PROFILE_REP_MAX as usize].iter().all(|&b| b == 0x59));
        assert!(buf[PROFILE_REP_MAX as usize..].iter().all(|&b| b == 0xee));
    }

    /// same-thread SMC between two visits of a REP within one profile
    /// overwrites the REP bytes while `p.nodes[cur].inst` still holds the cached `Inst`.
    /// `profile_step` must check the bytes before the first slice too (and verify `len`), so the
    /// replacement instruction never runs with a sliced RCX and RIP/RCX/RDI/RSP stay exact.
    #[test]
    fn a_profile_stops_before_first_slice_when_cached_rep_bytes_changed() {
        use super::{StepStop, profile_step};
        use crate::decode;
        use crate::state::{CpuState, reg};
        const COUNT: u64 = 10000;
        const REP_OFF: usize = 16;
        let mut buf = vec![0xeeu8; 0x4000];
        buf[REP_OFF] = 0xf3;
        buf[REP_OFF + 1] = 0xaa; // rep stosb (len 2)
        let at = buf.as_ptr() as u64 + REP_OFF as u64;
        let dst = buf.as_mut_ptr() as u64;
        let cached = decode::decode_mode(&buf[REP_OFF..], at, false).expect("decode");
        let stack = [0x1234_5678_9abc_def0u64; 4];
        let rsp0 = stack.as_ptr() as u64;

        // Case 1: REP overwritten with a different instruction (`pop rcx`) before the second visit
        buf[REP_OFF] = 0x59;
        buf[REP_OFF + 1] = 0x90;
        let mut c = CpuState::new();
        c.rip = at;
        c.gpr[reg::RDI] = dst;
        c.gpr[reg::RCX] = COUNT;
        c.gpr[reg::RAX] = 0x5a;
        c.gpr[reg::RSP] = rsp0;
        c.set_rflags(0x202);
        // SAFETY: `buf` and `stack` are our live writable allocations.
        let r = unsafe { profile_step(&mut c, None, &cached, false, u64::MAX) };
        assert_eq!(r, Ok((0, StepStop::Pending)));
        assert_eq!(c.rip, at, "RIP stays at the REP");
        assert_eq!(c.gpr[reg::RCX], COUNT, "RCX untouched");
        assert_eq!(c.gpr[reg::RDI], dst, "RDI untouched");
        assert_eq!(c.gpr[reg::RSP], rsp0, "replacement `pop rcx` never ran");

        // Case 2: redundant prefix added (`f3 f3 aa`, len 3 != cached len 2)
        buf[REP_OFF] = 0xf3;
        buf[REP_OFF + 1] = 0xf3;
        buf[REP_OFF + 2] = 0xaa;
        let mut c2 = CpuState::new();
        c2.rip = at;
        c2.gpr[reg::RDI] = dst;
        c2.gpr[reg::RCX] = COUNT;
        c2.gpr[reg::RAX] = 0x5a;
        c2.gpr[reg::RSP] = rsp0;
        c2.set_rflags(0x202);
        // SAFETY: `buf` and `stack` are our live writable allocations.
        let r2 = unsafe { profile_step(&mut c2, None, &cached, false, u64::MAX) };
        assert_eq!(r2, Ok((0, StepStop::Pending)));
        assert_eq!(c2.rip, at, "RIP stays at the REP when len changed");
        assert_eq!(c2.gpr[reg::RCX], COUNT, "RCX untouched when len changed");
        assert_eq!(c2.gpr[reg::RDI], dst, "RDI untouched when len changed");
    }

    /// `t2_reask` acts only when its want still owns `inflight[head]`: a stale epoch after a
    /// flush or a non-in-flight head leaves `tried`, `inflight`, `heat` and `retries` untouched;
    /// an epoch bump without a flush (e.g. an SMC drop, where `inflight[head] == old_epoch`
    /// survives) still lands `inflight` and removes `tried` while retries remain; and an active
    /// want retries up to `MAX_RETRIES - 1` times, always landing in the same call.
    #[test]
    fn a_stale_reask_leaves_a_later_epoch_and_non_inflight_head_alone() {
        const HEAD: u64 = 0x4000;
        let mut j = Jit::new(Config {
            tier2_heat: 8,
            ..Config::default()
        });
        j.epoch = 1;
        j.t2.tried.insert(HEAD);
        j.t2.inflight.insert(HEAD, 1);
        // flush to epoch 2, where another thread already owns `HEAD`
        j.t2_flush();
        j.epoch = 2;
        j.t2.tried.insert(HEAD);
        j.t2.inflight.insert(HEAD, 2);
        j.t2_reask(HEAD, 1);
        assert!(
            j.t2_tried(HEAD),
            "stale reask must not remove epoch-2 tried"
        );
        assert_eq!(j.t2.inflight.get(&HEAD), Some(&2));
        assert!(!j.t2.heat.contains_key(&HEAD));
        assert!(!j.t2.retries.contains_key(&HEAD));
        // same epoch, but `HEAD` is no longer in flight (e.g. already installed)
        j.t2_landed(HEAD, 2);
        j.t2_reask(HEAD, 2);
        assert!(j.t2_tried(HEAD), "non-inflight reask must not remove tried");
        assert!(!j.t2.heat.contains_key(&HEAD));
        assert!(!j.t2.retries.contains_key(&HEAD));
        // epoch bumped without t2_flush (e.g. SMC drop / next_unit): inflight[HEAD] == old epoch
        // survives and still belongs to this want, so t2_reask must land and unask it
        j.t2.tried.insert(HEAD);
        j.t2.inflight.insert(HEAD, 2);
        j.epoch = 3;
        j.t2_reask(HEAD, 2);
        assert!(
            !j.t2_in_flight(HEAD),
            "epoch-moved want must still land inflight"
        );
        assert!(
            !j.t2_tried(HEAD),
            "epoch-moved want must unask while retries remain"
        );
        assert_eq!(j.t2.heat.get(&HEAD), Some(&7));
        // remaining retries for HEAD in epoch 3 (retry 1 already spent above)
        for k in 2..=super::MAX_RETRIES {
            j.t2.tried.insert(HEAD);
            j.t2.inflight.insert(HEAD, 3);
            j.t2.heat.remove(&HEAD);
            j.t2_reask(HEAD, 3);
            assert!(!j.t2_in_flight(HEAD), "attempt {k}: inflight landed");
            if k < super::MAX_RETRIES {
                assert!(!j.t2_tried(HEAD), "attempt {k}: unasked for retry");
                assert_eq!(j.t2.heat.get(&HEAD), Some(&7));
            } else {
                assert!(j.t2_tried(HEAD), "attempt {k}: retries spent, stays tried");
                assert!(!j.t2.heat.contains_key(&HEAD));
            }
        }
    }

    /// T31: the region dump's switch is read once; the test override wins while set.
    #[cfg(feature = "test-hooks")]
    #[test]
    fn the_region_dump_switch_has_a_test_override() {
        super::tier2_test_jit_dump(Some("0x1000"));
        assert_eq!(super::jit_dump().as_deref(), Some("0x1000"));
        super::tier2_test_jit_dump(None);
        assert_eq!(super::jit_dump(), None);
        super::tier2_test_jit_dump_clear();
    }

    /// HOT-TIER stage B: a function head gets one counter slot, armed with
    /// Config::t2func_hot, kept across translations; off, none.
    #[test]
    fn a_function_head_keeps_one_slot() {
        let cfg = Config {
            tier2: 32,
            tier2_func: true,
            t2func_hot: 77,
            ..Config::default()
        };
        let mut j = Jit::new(cfg);
        j.stage_t2 = true;
        // (a head tier 2 takes needs readable code: none here, so no slot)
        assert_eq!(j.t2f_slot(0x1000), None);
        j.t2.fslots.insert(0x2000, 5);
        assert_eq!(j.t2f_slot(0x2000), Some(5));
        j.t2.tried.insert(0x2000);
        assert_eq!(j.t2f_slot(0x2000), None, "a tried head counts no more");
        let mut off = Jit::new(Config {
            tier2_func: false,
            ..cfg
        });
        off.t2.fslots.insert(0x2000, 5);
        assert_eq!(off.t2f_slot(0x2000), None, "off: no counter");
    }
}
