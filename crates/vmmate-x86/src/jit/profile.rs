//! Sampling profiler for guest code (`VMMATE_X86_PROFILE=1` in vmmate_x64): a SIGPROF timer
//! samples the interrupted pc; samples in generated code are attributed to the guest block
//! (and instruction) through the running thread's JIT, others to "emulator/native". Lock-free
//! fixed tables, async-signal-safe. A debugging aid for code quality work.

use std::sync::Once;
use std::sync::atomic::{AtomicU64, Ordering};

use super::cache;

const SLOTS: usize = 4096;
static KEYS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static COUNTS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static OTHER: AtomicU64 = AtomicU64::new(0);
static UNMAPPED: AtomicU64 = AtomicU64::new(0);
static TOTAL: AtomicU64 = AtomicU64::new(0);
/// Samples in tier-2 regions (also keyed by the region's guest start, tag bit 61).
pub static REGION_SAMPLES: AtomicU64 = AtomicU64::new(0);
static START: Once = Once::new();

fn bump(key: u64) {
    let h = ((key ^ (key >> 17)).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 52) as usize % SLOTS;
    for k in 0..64 {
        let i = (h + k) % SLOTS;
        let cur = KEYS[i].load(Ordering::Relaxed);
        if cur == key
            || (cur == 0
                && KEYS[i]
                    .compare_exchange(0, key, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok())
        {
            COUNTS[i].fetch_add(1, Ordering::Relaxed);
            return;
        }
    }
}

extern "C" fn on_prof(_sig: libc::c_int, _info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    crate::fpx::clear_trap_enables();
    let _sig = super::SignalGuard::enter();
    // SAFETY: the kernel's ucontext for this thread.
    unsafe {
        TOTAL.fetch_add(1, Ordering::Relaxed);
        let ss = super::host::ss(super::host::from_ctx(ctx, std::ptr::null()));
        let pc = (*ss).__pc;
        if !cache::contains(pc) {
            OTHER.fetch_add(1, Ordering::Relaxed);
            // outside generated code: the exact pc (tag bit 63) and its caller (lr, tag bit 62),
            // which names the code behind a system-call stub
            let lr = (*ss).__lr;
            bump(pc | 1 << 63);
            bump((lr & !3) | 1 << 62);
            return;
        }
        match super::fault::running_jit() {
            Some(j) => match (*j).try_lock() {
                Some(g) => match g.region_at(pc as usize) {
                    Some((lo, _)) => {
                        REGION_SAMPLES.fetch_add(1, Ordering::Relaxed);
                        bump(lo | 1 << 61);
                    }
                    None => match g.guest_rip_at(pc as usize) {
                        Some(rip) => bump(rip),
                        None => {
                            UNMAPPED.fetch_add(1, Ordering::Relaxed);
                        }
                    },
                },
                None => {
                    UNMAPPED.fetch_add(1, Ordering::Relaxed);
                }
            },
            None => {
                UNMAPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[cfg(target_os = "macos")]
use libc::setitimer;
#[cfg(not(target_os = "macos"))]
unsafe extern "C" {
    /// glibc (the libc crate declares it for macOS only).
    fn setitimer(
        which: libc::c_int,
        new: *const libc::itimerval,
        old: *mut libc::itimerval,
    ) -> libc::c_int;
}

/// Start sampling every `us` microseconds of process CPU time.
pub fn start(us: i64) {
    START.call_once(|| {
        // SAFETY: installing a SIGPROF handler and a profiling timer.
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = on_prof as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART | libc::SA_ONSTACK;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGPROF, &sa, std::ptr::null_mut());
            let t = libc::itimerval {
                it_interval: libc::timeval {
                    tv_sec: 0,
                    tv_usec: us as _,
                },
                it_value: libc::timeval {
                    tv_sec: 0,
                    tv_usec: us as _,
                },
            };
            setitimer(libc::ITIMER_PROF, &t, std::ptr::null_mut());
        }
    });
}

/// Name of the host function containing `pc` (dladdr; unix-side code only).
pub fn host_symbol(pc: u64) -> String {
    // SAFETY: dladdr only reads loader data.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(pc as *const libc::c_void, &mut info) != 0 && !info.dli_sname.is_null() {
            let n = std::ffi::CStr::from_ptr(info.dli_sname).to_string_lossy();
            let f = std::ffi::CStr::from_ptr(info.dli_fname).to_string_lossy();
            let f = f.rsplit('/').next().unwrap_or("").to_string();
            return format!("{f}!{n}+{:#x}", pc - info.dli_saddr as u64);
        }
        if libc::dladdr(pc as *const libc::c_void, &mut info) != 0 && !info.dli_fname.is_null() {
            // no exported symbol near (stripped image): image + offset, for atos/nm
            let f = std::ffi::CStr::from_ptr(info.dli_fname).to_string_lossy();
            let f = f.rsplit('/').next().unwrap_or("").to_string();
            return format!("{f}+{:#x}", pc - info.dli_fbase as u64);
        }
    }
    String::from("?")
}

/// (total samples, outside generated code, unmapped, top keys by samples: guest RIPs, host pcs
/// (bit 63 set) or callers of host samples (bit 62 set)).
pub fn report(top: usize) -> (u64, u64, u64, Vec<(u64, u64)>) {
    let mut v: Vec<(u64, u64)> = (0..SLOTS)
        .filter_map(|i| {
            let k = KEYS[i].load(Ordering::Relaxed);
            (k != 0).then(|| (k, COUNTS[i].load(Ordering::Relaxed)))
        })
        .collect();
    v.sort_by_key(|e| std::cmp::Reverse(e.1));
    v.truncate(top);
    (
        TOTAL.load(Ordering::Relaxed),
        OTHER.load(Ordering::Relaxed),
        UNMAPPED.load(Ordering::Relaxed),
        v,
    )
}

#[cfg(target_os = "macos")]
mod mach;
#[cfg(target_os = "macos")]
pub use mach::{install_dump_signal, set_wall_jit, start_thread_dump, start_wall};

/// The wall-clock sampler, the thread dumps and the dump signal read other threads through
/// Mach calls: macOS only. Elsewhere (the Linux test build) they say so and do nothing.
#[cfg(not(target_os = "macos"))]
fn mac_only(what: &str) {
    eprintln!("vmmate-x86: {what} is macOS-only; not started");
}

#[cfg(not(target_os = "macos"))]
pub fn set_wall_jit(_j: &std::sync::Arc<super::SharedJit>) {}

#[cfg(not(target_os = "macos"))]
pub fn start_thread_dump(_after_ms: u64, _every_ms: u64) {
    mac_only("VMMATE_X86_THREADDUMP");
}

#[cfg(not(target_os = "macos"))]
pub fn start_wall(_us: u64, _ms: u64, _delay_ms: u64) {
    mac_only("VMMATE_X86_WALLPROF");
}

#[cfg(not(target_os = "macos"))]
pub fn install_dump_signal() {
    if std::env::var("VMMATE_X86_DUMP_SIGNAL").is_ok_and(|v| v == "1") {
        mac_only("VMMATE_X86_DUMP_SIGNAL");
    }
}

// ---- cause tags of generated code (VMMATE_X86_WALLPROF_TAGS, x86-emulator.md 10.46) ----
//
// While the switch is on, the translator records why each host word exists (its cause) and the
// opcode class of the guest instruction it serves, as runs (first word, cause, class) beside
// the block (a64::Asm::tags, Jit::wall_tags). The wall sampler looks a sample's pc up there and
// the dump prints the sums. Nothing of it is in the code: with the switch off no table exists,
// and the code is the same with it on (VMMATE_X86_TAGS_CHECK, tests/xattrib.rs).

/// Why a host word exists.
pub mod cause {
    /// Not tagged: a block translated with tags off, or code no emitter tagged.
    pub const UNTAGGED: u8 = 0;
    /// The guest instruction's own work (by its opcode class).
    pub const BODY: u8 = 1;
    /// The block-entry safe-point check (and the trace/count debugging prologues).
    pub const ENTRY: u8 = 2;
    /// Exits to the dispatcher: fault exits, the safe point's exit, dispatch exits.
    pub const EXIT: u8 = 3;
    /// Link slots (direct branches to other blocks) and their link-request stubs.
    pub const LINK: u8 = 4;
    /// RET: the predicted-return ring pop, compare and RET (the stack pop is the body).
    pub const RET_CHECK: u8 = 5;
    /// CALL: the ring push of the predicted return.
    pub const CALL_RING: u8 = 6;
    /// Indirect branches and calls: the inline table probe and its miss path.
    pub const INDIRECT: u8 = 7;
    /// Lazy flags: producers' stores, materialization, saved CF, run-time evaluators.
    pub const FLAGS: u8 = 8;
    /// Exact-NaN and denormal checks of float results and their out-of-line fixups.
    pub const NAN_CHECK: u8 = 9;
    /// Deferred float runs: their rollbacks and second passes (translate/defer.rs).
    pub const NAN_RUN: u8 = 10;
    /// MRS/MSR FPSR (the host's cumulative float flags: MXCSR's and x87's status).
    pub const FPSR: u8 = 11;
    /// MRS/MSR FPCR (x87 zones, MXCSR's controls).
    pub const FPCR: u8 = 12;
    /// Interpreter-helper and flag-helper call sequences.
    pub const HELPER: u8 = 13;
    /// TSO barriers (DMB).
    pub const TSO: u8 = 14;
    /// x87 slow paths and cold cases emitted out of line (translate/x87.rs tails).
    pub const X87_TAIL: u8 = 15;
    /// Screened x87 runs' rollbacks and second passes (translate/x87run.rs).
    pub const X87_RUN: u8 = 16;
    /// Native bindings (i386 T0 fast paths and T1 calls) and direct native calls.
    pub const NATIVE: u8 = 17;
    /// Data words at the code's end (the deferred runs' table).
    pub const DATA: u8 = 18;
    /// TIER3 (plans/tier3-function-translation.md 3.2): state a STATEMAP record keeps out of
    /// its tier-1 home made canonical again (lazy flags stored, uppers written back) before a
    /// helper call, an exit, a safe point or an ARM64EC/native call.
    pub const STATEMAP_CANON: u8 = 19;
    /// TIER3 UNIT: an internal edge of a function unit (its branch and the canonicalisation
    /// at a join or loop head).
    pub const UNIT_EDGE: u8 = 20;
    /// TIER3 YWB: write-back stores of dirty YMM upper halves (at exits, link slots, calls out,
    /// helper calls, safe points, x87 zone entry and pool eviction).
    pub const YWB_FLUSH: u8 = 21;
    pub const COUNT: usize = 22;
    /// A sample in the shared stubs: STUB + the stub's id (Stubs::list order).
    pub const STUB: u8 = 32;
}

/// [`cause`] names, as the dump prints them.
pub const CAUSE_NAMES: [&str; cause::COUNT] = [
    "untagged",
    "body",
    "entry",
    "exit",
    "link",
    "ret_check",
    "call_ring",
    "indirect",
    "flags",
    "nan_check",
    "nan_run",
    "fpsr",
    "fpcr",
    "helper",
    "tso",
    "x87_tail",
    "x87_run",
    "native",
    "data",
    "statemap_canon",
    "unit_edge",
    "ywb_flush",
];

/// The stubs' names in stub-id order (Stubs::list).
pub const STUB_NAMES: [&str; super::NSTUBS] = [
    "stub_enter",
    "stub_exit",
    "stub_helper",
    "stub_helper_fp",
    "stub_indirect",
    "stub_epilogue",
    "stub_ec_call",
    "stub_resume",
    "stub_ncall",
    "stub_ncall_landing",
    "stub_ncall_leaf",
    "stub_ncall_leaf_landing",
    "stub_fpcr",
    "stub_carrier_dyn",
    "stub_save_cf",
    "stub_materialize",
];

/// The opcode class of the guest instruction a host word serves.
pub mod class {
    /// Block-level code (entry, exits, link stubs, tables).
    pub const NONE: u8 = 0;
    pub const INT: u8 = 1;
    pub const X87: u8 = 2;
    /// Legacy-encoded SSE (and other MXCSR users).
    pub const SSE: u8 = 3;
    /// VEX-encoded (AVX, AVX2, FMA, BMI).
    pub const AVX: u8 = 4;
    pub const MMX: u8 = 5;
    /// MOVS/STOS/LODS/CMPS/SCAS.
    pub const STRING: u8 = 6;
    /// Control transfers (JCC, JMP, CALL, RET, LOOP, indirect).
    pub const BRANCH: u8 = 7;
    pub const COUNT: usize = 8;
}

/// [`class`] names.
pub const CLASS_NAMES: [&str; class::COUNT] = [
    "none", "int", "x87", "sse", "avx", "mmx", "string", "branch",
];

/// A cause's name (stub causes included).
pub fn cause_name(c: u8) -> &'static str {
    match c {
        c if (c as usize) < cause::COUNT => CAUSE_NAMES[c as usize],
        c if c >= cause::STUB && ((c - cause::STUB) as usize) < super::NSTUBS => {
            STUB_NAMES[(c - cause::STUB) as usize]
        }
        _ => "?",
    }
}

/// A class's name.
pub fn class_name(c: u8) -> &'static str {
    CLASS_NAMES.get(c as usize).copied().unwrap_or("?")
}

/// A block's tag runs: (first word, cause, class), in word order.
pub type TagRuns = Box<[(u32, u8, u8)]>;

/// The wall sampler's key for a (cause, class) sample (bit 58: below the other key tags, so
/// their `key >> tag == 1` filters never see it).
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "its user, the wall sampler, is macOS-only")
)]
pub(crate) const TAG_KEY: u64 = 1 << 58;

/// (cause, class) of word `word` of a block from its tag runs ([`super::a64::Asm::tags`]).
pub fn tag_at(runs: &[(u32, u8, u8)], word: u32) -> (u8, u8) {
    match runs.partition_point(|r| r.0 <= word) {
        0 => (cause::UNTAGGED, class::NONE),
        k => (runs[k - 1].1, runs[k - 1].2),
    }
}

/// Words per (cause, class) of a block of `len` words with tag runs `runs`.
pub fn run_words(runs: &[(u32, u8, u8)], len: u32) -> Vec<(u8, u8, u64)> {
    let mut v = Vec::new();
    let first = runs.first().map_or(len, |r| r.0.min(len));
    if first > 0 {
        v.push((cause::UNTAGGED, class::NONE, first as u64));
    }
    for (k, r) in runs.iter().enumerate() {
        let end = runs.get(k + 1).map_or(len, |n| n.0).min(len);
        if end > r.0 {
            v.push((r.1, r.2, (end - r.0) as u64));
        }
    }
    v
}

/// The dump's cause and class tables of a window's samples by (cause, class):
/// `wallprof-cause <cause> <samples> <share>`, `wallprof-class <class> ...` and
/// `wallprof-cause-class <cause>/<class> ...` (the 40 largest), shares of the tagged
/// generated-code samples, largest first, after `wallprof-tags-busy <n>`: the generated-code
/// samples not looked up because the translation lock was busy. No guest bytes.
pub fn cause_lines(samples: &[(u8, u8, u64)], busy: u64) -> Vec<String> {
    let total: u64 = samples.iter().map(|s| s.2).sum();
    let share = |n: u64| {
        if total == 0 {
            0.0
        } else {
            100.0 * n as f64 / total as f64
        }
    };
    let mut lines = vec![
        format!("vmmate-x86: wallprof-tags: {total} generated-code samples by cause"),
        format!("vmmate-x86: wallprof-tags-busy {busy}"),
    ];
    let mut by_cause: std::collections::BTreeMap<u8, u64> = Default::default();
    let mut by_class: std::collections::BTreeMap<u8, u64> = Default::default();
    let mut pairs: std::collections::BTreeMap<(u8, u8), u64> = Default::default();
    for &(c, k, n) in samples {
        *by_cause.entry(c).or_default() += n;
        *by_class.entry(k).or_default() += n;
        *pairs.entry((c, k)).or_default() += n;
    }
    let sorted = |m: Vec<(String, u64)>| {
        let mut m = m;
        m.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        m
    };
    for (name, n) in sorted(
        by_cause
            .iter()
            .map(|(&c, &n)| (cause_name(c).to_string(), n))
            .collect(),
    ) {
        lines.push(format!(
            "vmmate-x86: wallprof-cause {name} {n} {:.2}",
            share(n)
        ));
    }
    for (name, n) in sorted(
        by_class
            .iter()
            .map(|(&c, &n)| (class_name(c).to_string(), n))
            .collect(),
    ) {
        lines.push(format!(
            "vmmate-x86: wallprof-class {name} {n} {:.2}",
            share(n)
        ));
    }
    for (name, n) in sorted(
        pairs
            .iter()
            .map(|(&(c, k), &n)| (format!("{}/{}", cause_name(c), class_name(k)), n))
            .collect(),
    )
    .into_iter()
    .take(40)
    {
        lines.push(format!(
            "vmmate-x86: wallprof-cause-class {name} {n} {:.2}",
            share(n)
        ));
    }
    lines
}

/// A dumped block's tag runs as one line (`// wallprof-tags <rip> <word>:<cause>/<class> ...`),
/// after its `.inst` lines, for docs/perf/tools/x86-hotcause.py.
pub fn tags_line(rip: u64, runs: &[(u32, u8, u8)]) -> String {
    let mut t = format!("// wallprof-tags {rip:#x}");
    for &(w, c, k) in runs {
        t.push_str(&format!(" {w}:{}/{}", cause_name(c), class_name(k)));
    }
    t
}

use std::sync::atomic::AtomicU8;

static TAGS_MODE: AtomicU8 = AtomicU8::new(0);
static CHECK_MODE: AtomicU8 = AtomicU8::new(0);

fn mode(m: &AtomicU8, env: &std::sync::OnceLock<bool>, read: fn() -> bool) -> bool {
    match m.load(Ordering::Relaxed) {
        1 => false,
        2 => true,
        _ => *env.get_or_init(read),
    }
}

fn store_mode(m: &AtomicU8, on: Option<bool>) {
    m.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// `VMMATE_X86_WALLPROF_TAGS=1` (with `VMMATE_X86_WALLPROF`): blocks translated from here on
/// carry cause tags (diagnostic; the translation cache is off meanwhile, tc::enabled_for).
pub fn wall_tags_on() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    mode(&TAGS_MODE, &ENV, || {
        std::env::var_os("VMMATE_X86_WALLPROF_TAGS").is_some_and(|v| v == "1")
            && std::env::var_os("VMMATE_X86_WALLPROF").is_some()
    })
}

/// Tests: tags on or off for blocks translated from here on (None: the environment's).
pub fn set_wall_tags(on: Option<bool>) {
    store_mode(&TAGS_MODE, on);
}

/// `VMMATE_X86_TAGS_CHECK=1` (tests): every block is translated with tags off and on, and
/// the two codes must be the same word for word (a difference panics); the tagged words are
/// counted ([`tags_check_words`]). The block placed is the one of the current mode.
pub fn tags_check_on() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    mode(&CHECK_MODE, &ENV, || {
        std::env::var_os("VMMATE_X86_TAGS_CHECK").is_some_and(|v| v == "1")
    })
}

/// Tests: the check mode on or off (None: the environment's).
pub fn set_tags_check(on: Option<bool>) {
    store_mode(&CHECK_MODE, on);
}

/// Blocks compared by the check mode.
pub static TAGS_CHECKED: AtomicU64 = AtomicU64::new(0);
static TAG_WORDS: [AtomicU64; cause::COUNT * class::COUNT] =
    [const { AtomicU64::new(0) }; cause::COUNT * class::COUNT];

/// Count a checked block's words by (cause, class).
pub(crate) fn tags_check_note(runs: &[(u32, u8, u8)], len: u32) {
    TAGS_CHECKED.fetch_add(1, Ordering::Relaxed);
    for (c, k, n) in run_words(runs, len) {
        if (c as usize) < cause::COUNT && (k as usize) < class::COUNT {
            TAG_WORDS[c as usize * class::COUNT + k as usize].fetch_add(n, Ordering::Relaxed);
        }
    }
}

/// The check mode's words so far by (cause, class), nonzero only.
pub fn tags_check_words() -> Vec<(u8, u8, u64)> {
    (0..cause::COUNT * class::COUNT)
        .filter_map(|i| {
            let n = TAG_WORDS[i].load(Ordering::Relaxed);
            (n != 0).then_some(((i / class::COUNT) as u8, (i % class::COUNT) as u8, n))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_runs_cover_their_words() {
        let runs = [
            (2, cause::ENTRY, class::NONE),
            (4, cause::BODY, class::INT),
            (9, cause::LINK, class::NONE),
        ];
        assert_eq!(tag_at(&runs, 0), (cause::UNTAGGED, class::NONE));
        assert_eq!(tag_at(&runs, 2), (cause::ENTRY, class::NONE));
        assert_eq!(tag_at(&runs, 8), (cause::BODY, class::INT));
        assert_eq!(tag_at(&runs, 100), (cause::LINK, class::NONE));
        assert_eq!(
            run_words(&runs, 12),
            vec![
                (cause::UNTAGGED, class::NONE, 2),
                (cause::ENTRY, class::NONE, 2),
                (cause::BODY, class::INT, 5),
                (cause::LINK, class::NONE, 3)
            ]
        );
        assert_eq!(run_words(&[], 3), vec![(cause::UNTAGGED, class::NONE, 3)]);
        assert_eq!(tag_at(&[], 0), (cause::UNTAGGED, class::NONE));
    }

    #[test]
    fn cause_lines_sum_their_samples() {
        let s = [
            (cause::NAN_CHECK, class::SSE, 30),
            (cause::BODY, class::SSE, 50),
            (cause::BODY, class::X87, 15),
            (cause::STUB + 2, class::NONE, 5),
        ];
        let l = cause_lines(&s, 7);
        assert_eq!(l[1], "vmmate-x86: wallprof-tags-busy 7");
        assert_eq!(
            l[0],
            "vmmate-x86: wallprof-tags: 100 generated-code samples by cause"
        );
        assert_eq!(l[2], "vmmate-x86: wallprof-cause body 65 65.00");
        assert_eq!(l[3], "vmmate-x86: wallprof-cause nan_check 30 30.00");
        assert_eq!(l[4], "vmmate-x86: wallprof-cause stub_helper 5 5.00");
        assert_eq!(l[5], "vmmate-x86: wallprof-class sse 80 80.00");
        assert!(l.contains(&"vmmate-x86: wallprof-cause-class body/x87 15 15.00".to_string()));
        let sum = |p: &str| -> u64 {
            l.iter()
                .filter(|x| x.starts_with(p))
                .map(|x| x.split(' ').nth(3).unwrap().parse::<u64>().unwrap())
                .sum()
        };
        assert_eq!(sum("vmmate-x86: wallprof-cause "), 100);
        assert_eq!(sum("vmmate-x86: wallprof-class "), 100);
        assert_eq!(sum("vmmate-x86: wallprof-cause-class "), 100);
        assert_eq!(
            cause_lines(&[], 0)[0],
            "vmmate-x86: wallprof-tags: 0 generated-code samples by cause"
        );
        assert_eq!(
            tags_line(
                0x401000,
                &[(0, cause::ENTRY, class::NONE), (2, cause::BODY, class::X87)]
            ),
            "// wallprof-tags 0x401000 0:entry/none 2:body/x87"
        );
        assert_eq!(cause_name(cause::STUB + 12), "stub_fpcr");
        assert_eq!(cause_name(cause::STUB + 13), "stub_carrier_dyn");
        assert_eq!(cause_name(cause::STUB + 14), "stub_save_cf");
        assert_eq!(cause_name(cause::STUB + 15), "stub_materialize");
        assert_eq!(cause_name(200), "?");
    }
}
