// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Hybrid cores for Windows (docs/designs/pecores.md, opt-in `VMMATE_NT_ON=pecores`).
//!
//! Two halves:
//! - **Topology**: which host CPU belongs to which performance level and L2 cluster, with the
//!   per-level cache sizes, so ntdll's `SystemLogicalProcessorInformation(Ex)` and
//!   `SystemCpuSetInformation` report a per-core `EfficiencyClass` (higher = faster, the Windows
//!   rule) and one L2 per cluster. Windows numbers the fastest level first: x64
//!   apps that pin to CPU0 or fill masks from bit 0 assume a full core there, and with Apple's order
//!   (efficiency cluster first) affinity mask 1 ran 6.8x slower. [`vmm_cpu_current`] maps the host
//!   number `pthread_cpu_number_np` returns to it ([`Topology::win_index`]) for
//!   NtGetCurrentProcessorNumber and the x86 CPUID APIC IDs. Levels come from `hw.perflevel<N>` (0 = fastest); which CPU is in
//!   which level and cluster from the IODeviceTree `cpus` nodes (`cluster-type`,
//!   `logical-cpu-id`, `logical-cluster-id`), with "slowest levels take the lowest CPU numbers"
//!   (the boot cluster is an efficiency cluster on every Apple Silicon chip) as the fallback.
//! - **Thread hints**: macOS has no hard affinity on arm64; the QoS class is what places a
//!   thread on P or E cores. A thread whose affinity mask or selected CPU sets name only the
//!   fastest level asks for `QOS_CLASS_USER_INTERACTIVE`; CPU sets naming only slower levels, or
//!   EcoQoS (`ThreadPowerThrottlingState` with `EXECUTION_SPEED`), for `QOS_CLASS_UTILITY` (a
//!   slow-only hard affinity is ignored: "CPU 0" is an E core here, not a request for one); anything
//!   else returns the thread to the class it had before the first hint. Never a hard pin.
//!   Only the calling thread can change its own QoS class (`pthread_set_qos_class_self_np`);
//!   ntdll calls these entries only when the handle names the current thread.
//!
//! Everything pure (level assignment, mask classes, the QoS decision) is tested on the host.

use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

pub use vmmate_cputopo::{
    CPU_SET_ID_BASE, DtCpu, Level, MAX_CPUS, MAX_LEVELS, QOS_BACKGROUND, QOS_DEFAULT,
    QOS_UNSPECIFIED, QOS_USER_INITIATED, QOS_USER_INTERACTIVE, QOS_UTILITY, Topology, VmmCpu, Want,
    absolute_priority, build, combine, effective_priority, mask_of_cpu_sets, prio_qos,
    want_of_mask,
};

use crate::obj::life;
use crate::stats::{self, pseudo};

/// Bits of the epoch a thread keeps (bits 40..=61 of its key word; bit 62 is RENDER-QOS's frame
/// bit, bit 63 marks it set). A thread misses a change only if exactly a multiple of 2^22 changes
/// happen between two of its waits (review F7: was 16 bits; 23 until RENDER-QOS took bit 62).
pub const EPOCH_BITS: u32 = 22;
pub const EPOCH_MASK: u32 = (1 << EPOCH_BITS) - 1;

/// A thread's hints and its Windows priority, packed in its pthread key value (no allocation).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Hints {
    pub affinity: u8,
    pub cpu_sets: u8,
    pub eco: bool,
    /// The class the thread had before the first hint, +1 (0 = not saved yet). Only used while
    /// the priority is unknown (`prio` 0: `VMMATE_NT_OFF=peprio`).
    pub saved: u8,
    /// The class last set by us (0 = none).
    pub applied: u8,
    /// The relative priority last set by us, negated (0..=15).
    pub applied_rel: u8,
    /// The thread's effective Windows priority (1..=31; 0 = unknown).
    pub prio: u8,
    /// The low [`EPOCH_BITS`] bits of [`PRIO_EPOCH`] when `prio` was read.
    pub epoch: u32,
    /// MMCSS task (`mmcss.rs`): 0 none, 10..=14 a boost base, 15 time-constraint.
    pub mm: u8,
    /// MMCSS time-constraint with the 3 ms period (Pro Audio).
    pub tc_short: bool,
    /// `AvSetMmThreadPriority` (-2..=2).
    pub adj: i8,
    /// The thread left QoS through a time constraint: its priority is applied as Wine's precedence.
    pub legacy: bool,
    /// The thread has CPU sets of its own (else the process default's want applies).
    pub own_sets: bool,
    /// Transient (never packed): end the time constraint in this update.
    pub revert_tc: bool,
    /// RENDER-QOS: the thread presents frames ([`vmm_pe_frame_thread`]): its class is lifted to
    /// USER_INITIATED 0 unless EcoQoS or a slow hint holds it down.
    pub frame: bool,
}

impl Hints {
    pub fn pack(self) -> u64 {
        // bit 63 keeps the value non-zero once anything was recorded
        (1u64 << 63)
            | self.affinity as u64 & 3
            | (self.cpu_sets as u64 & 3) << 2
            | (self.eco as u64) << 4
            | (self.saved as u64) << 8
            | (self.applied as u64) << 16
            | (self.applied_rel as u64 & 15) << 24
            | (self.prio as u64 & 31) << 32
            | (self.epoch as u64 & EPOCH_MASK as u64) << 40
            | (self.legacy as u64) << 5
            | (self.own_sets as u64) << 6
            | (self.tc_short as u64) << 7
            | (self.mm as u64 & 15) << 28
            | (self.adj as u8 as u64 & 7) << 37
            | (self.frame as u64) << 62
    }

    pub fn unpack(v: u64) -> Hints {
        if v == 0 {
            return Hints::default();
        }
        Hints {
            affinity: (v & 3) as u8,
            cpu_sets: (v >> 2 & 3) as u8,
            eco: v >> 4 & 1 != 0,
            saved: (v >> 8) as u8,
            applied: (v >> 16) as u8,
            applied_rel: (v >> 24 & 15) as u8,
            prio: (v >> 32 & 31) as u8,
            epoch: (v >> 40) as u32 & EPOCH_MASK,
            legacy: v >> 5 & 1 != 0,
            own_sets: v >> 6 & 1 != 0,
            tc_short: v >> 7 & 1 != 0,
            mm: (v >> 28 & 15) as u8,
            // 3-bit two's complement
            adj: (((v >> 37 & 7) as u8) << 5) as i8 >> 5,
            revert_tc: false,
            frame: v >> 62 & 1 != 0,
        }
    }
}

/// The QoS class the hints ask for (`None`: back to the saved class). EcoQoS wins (Windows runs
/// such a thread on efficient cores whatever its sets say); then a fast-only hint from either
/// source; then a slow-only one.
pub fn decide(h: &Hints) -> Option<u32> {
    decide_proc(
        h,
        PROC_WANT.load(Ordering::Relaxed),
        PROC_AFF_WANT.load(Ordering::Relaxed),
        PROC_ECO.load(Ordering::Relaxed) != 0,
    )
}

/// [`decide_with`] under the process's affinity want and EcoQoS (MC1, both 0 unless
/// `VMMATE_CPU_TOPO=1`): Windows gives every thread the process affinity until the thread sets its
/// own, and process EcoQoS throttles every thread.
pub fn decide_proc(h: &Hints, sets_want: u8, aff_want: u8, eco: bool) -> Option<u32> {
    let mut x = *h;
    x.eco |= eco;
    if x.affinity == Want::Any as u8 {
        x.affinity = aff_want;
    }
    decide_with(&x, sets_want)
}

/// [`decide`] with the process default CPU sets' want (`SetProcessDefaultCpuSets`), which counts
/// for a thread without CPU sets of its own.
///
/// A slow-only hard affinity (thread or process) never demotes (OPT-PLAT-SYS row 1): Windows CPU
/// *i* is host CPU *i* and Apple numbers the efficiency cluster first, so the x86 habit "pin the
/// main thread to CPU 0" or `SetProcessAffinityMask(1)` names only E cores without asking for
/// them. CPU sets and EcoQoS still demote: apps that use them have read `EfficiencyClass`.
pub fn decide_with(h: &Hints, proc_want: u8) -> Option<u32> {
    if h.eco {
        return Some(QOS_UTILITY);
    }
    let fast = Want::Fast as u8;
    let slow = Want::Slow as u8;
    let sets = if h.own_sets || h.cpu_sets != 0 {
        h.cpu_sets
    } else {
        proc_want
    };
    if h.affinity == fast || sets == fast {
        Some(QOS_USER_INTERACTIVE)
    } else if sets == slow {
        Some(QOS_UTILITY)
    } else {
        None
    }
}

/// RENDER-QOS: a presenting thread's class (from [`combine`]) lifted to USER_INITIATED 0, unless
/// EcoQoS or a slow hint asked for UTILITY. Classes above stay (a raised priority, a fast hint at
/// USER_INTERACTIVE). USER_INITIATED 0 stays below the executor, feed and presenter threads
/// (USER_INTERACTIVE) and above every normal-band thread.
pub fn lift_frame(c: (u32, i8), frame: bool, hint: Option<u32>) -> (u32, i8) {
    if !frame || hint == Some(QOS_UTILITY) {
        return c;
    }
    if c.0 < QOS_USER_INITIATED || (c.0 == QOS_USER_INITIATED && c.1 < 0) {
        (QOS_USER_INITIATED, 0)
    } else {
        c
    }
}

/// [`decide`] for a thread whose priority is unknown, with a presenting thread's lift.
pub fn decide_frame(h: &Hints) -> Option<u32> {
    frame_want(decide(h), h.frame)
}

/// The hints' class (`want`, from [`decide`]) for a presenting thread (`frame`):
/// USER_INITIATED where the hints ask for nothing.
pub fn frame_want(want: Option<u32>, frame: bool) -> Option<u32> {
    if frame && want.is_none() {
        Some(QOS_USER_INITIATED)
    } else {
        want
    }
}

/// The class to restore: the saved one when the thread had a QoS class. `QOS_UNSPECIFIED` (the
/// thread had none, or an unknown value) is restored by leaving the QoS policy altogether, never by
/// an explicit `QOS_DEFAULT` (a QoS thread ignores the precedence Wine's server sets for its priority).
pub fn restore_class(saved_plus_one: u8) -> u32 {
    match saved_plus_one.wrapping_sub(1) as u32 {
        c @ (QOS_USER_INTERACTIVE | QOS_USER_INITIATED | QOS_DEFAULT | QOS_UTILITY
        | QOS_BACKGROUND) => c,
        _ => QOS_UNSPECIFIED,
    }
}

// ------------------------------------------------------------------ switches and host state

const ON: u32 = 1;
static SWITCH: AtomicU32 = AtomicU32::new(u32::MAX);

/// Whether `VMMATE_NT_ON=pecores` or `VMMATE_CPU_TOPO=1` is set (and not switched off by the routing
/// switches); `VMMATE_CPU_TOPO=0` wins over `VMMATE_NT_ON=pecores` (the A/B's off arm).
pub fn decide_on(cfg: &crate::config::Config) -> bool {
    match cfg.cpu_topo {
        2 => false,
        _ if cfg.cpu_topo_on() => cfg.routes_to_rust(b"pecores", crate::family::Family::Proc),
        _ => cfg.opted_in(b"pecores", crate::family::Family::Proc),
    }
}

static TOPO_SWITCH: AtomicU32 = AtomicU32::new(u32::MAX);

/// ntdll: 1 when CPU topology additions are on (`VMMATE_CPU_TOPO=1` on a hybrid host): affinity and
/// EcoQoS set on another thread of the process, `SetProcessAffinityMask` and process EcoQoS become
/// hints too (`VMMATE_NT_ON=pecores` alone keeps them accepted with no effect). The x86 emulator's
/// CPUID hybrid leaves follow the same switch (vmmate-x86 `cpuid.rs`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_topo_on() -> u32 {
    let s = TOPO_SWITCH.load(Ordering::Relaxed);
    if s != u32::MAX {
        return s;
    }
    let s = (vmm_pe_on() != 0 && crate::config().cpu_topo_on()) as u32;
    TOPO_SWITCH.store(s, Ordering::Relaxed);
    s
}

/// ntdll: 1 when hybrid cores are reported and thread hints mapped to QoS classes.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_on() -> u32 {
    let s = SWITCH.load(Ordering::Relaxed);
    if s != u32::MAX {
        return s;
    }
    let s = if decide_on(crate::config()) && topology().hybrid() {
        ON
    } else {
        0
    };
    SWITCH.store(s, Ordering::Relaxed);
    s
}

static PRIO_SWITCH: AtomicU32 = AtomicU32::new(u32::MAX);

/// ntdll and the server: 1 when Windows priorities become QoS classes on the thread itself instead of
/// Wine's legacy Mach policies (part of `pecores`; `VMMATE_NT_OFF=peprio` keeps Wine's way).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_prio_on() -> u32 {
    let s = PRIO_SWITCH.load(Ordering::Relaxed);
    if s != u32::MAX {
        return s;
    }
    let cfg = crate::config();
    let s = (vmm_pe_on() != 0 && !cfg.off.has(b"peprio") && !cfg.qos_off) as u32;
    PRIO_SWITCH.store(s, Ordering::Relaxed);
    s
}

/// Bumped when a thread of this process changes another thread's priority, or a process-wide input
/// (the class, the base priority, a process hint) changes: each thread checks at its next wait.
static PRIO_EPOCH: AtomicU32 = AtomicU32::new(0);

/// The [`SET_SEQ`] number of the newest process-wide change: a thread whose last query started
/// before it reads its priority again from the server.
static WIDE_SEQ: AtomicU32 = AtomicU32::new(0);

/// T1: threads whose priority another thread of the process set. Only they read theirs
/// again; every other thread takes the new epoch with no server request (before: all N threads did).
/// A query sweeps the thread's records older than its start, which the reply already reflects.
static PRIOS: Records = Records::new();

/// ntdll: the epoch to pass to [`vmm_pe_thread_priority`] (read before the priority is queried). It
/// also marks where in [`SET_SEQ`] the calling thread's query starts.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_prio_epoch() -> u32 {
    host::set_query_mark(SET_SEQ.load(Ordering::Acquire));
    PRIO_EPOCH.load(Ordering::Acquire)
}

/// ntdll and the hint stores: the process class or another process-wide input changed (also the
/// fallback when a thread's own record cannot be stored): every thread reads its priority again.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_prio_changed() {
    if vmm_pe_prio_on() != 0 {
        note_wide();
        PRIO_EPOCH.fetch_add(1, Ordering::AcqRel);
    }
}

/// [`WIDE_SEQ`] moves to a fresh sequence number (never back, with racing changes).
fn note_wide() {
    // AcqRel: a thread whose query mark is past `s` also sees the process-wide input stored before it
    let s = SET_SEQ.fetch_add(1, Ordering::AcqRel);
    let mut w = WIDE_SEQ.load(Ordering::Relaxed);
    while newer(s, w) {
        match WIDE_SEQ.compare_exchange_weak(w, s, Ordering::Release, Ordering::Relaxed) {
            Ok(_) => break,
            Err(now) => w = now,
        }
    }
}

/// Whether nothing since the query that started at `mark` concerns thread `tid`: no process-wide
/// change and no record of its own.
fn others_only(mark: u32, tid: u32) -> bool {
    !newer(WIDE_SEQ.load(Ordering::Acquire), mark.wrapping_sub(1)) && rec_of(&PRIOS, tid) == 0
}

/// ntdll, after another thread of this process (`tid`) got a new priority: only that thread reads
/// its priority again at its next wait.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_prio_other(tid: u32) {
    if vmm_pe_prio_on() == 0 {
        return;
    }
    if !store_rec(&PRIOS, tid, 1) {
        return vmm_pe_prio_changed();
    }
    PRIO_EPOCH.fetch_add(1, Ordering::AcqRel);
}

/// ntdll, at a wait return when [`vmm_pe_thread_stale`] (and no other process poked the thread):
/// 1 when the change was not this thread's, so it takes the new epoch without a query; 0 when it
/// must read its priority (a record of its own, a process-wide change since its last query, or no
/// priority known yet).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_prio_local(tid: u32) -> u32 {
    if vmm_pe_prio_on() == 0 || host::hints().prio == 0 {
        return 0;
    }
    take_epoch(tid)
}

/// [`vmm_pe_prio_local`] once its switch and priority are known.
fn take_epoch(tid: u32) -> u32 {
    // epoch first: a store or wide change it covers was published before its bump
    let epoch = PRIO_EPOCH.load(Ordering::Acquire);
    let mark = host::query_mark();
    // a mark 2^30 numbers old could read WIDE_SEQ's wrapped value as older: query then
    if SET_SEQ.load(Ordering::Relaxed).wrapping_sub(mark) >= 1 << 30 || !others_only(mark, tid) {
        return 0;
    }
    host::update(|h| h.epoch = epoch & EPOCH_MASK);
    1
}

/// ntdll, at each outermost wait return: 1 when this thread should read its priority again. One
/// relaxed load of the epoch and the thread's key word; never a system call.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_thread_stale() -> u32 {
    if PRIO_SWITCH.load(Ordering::Relaxed) != 1 {
        return 0; // off, or not decided yet (no thread start has asked)
    }
    stale(host::hints()) as u32
}

/// Whether a thread with these hints has a priority from before the current epoch.
fn stale(h: Hints) -> bool {
    h.prio != 0 && h.epoch != PRIO_EPOCH.load(Ordering::Relaxed) & EPOCH_MASK
}

/// ntdll, on thread start, after a priority change of the calling thread and when stale: the
/// thread's effective priority (`ThreadBasicInformation.Priority`) and the epoch read before it.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_thread_priority(priority: i32, epoch: u32, tid: u32) {
    if vmm_pe_prio_on() == 0 || !(1..=31).contains(&priority) {
        return;
    }
    let sw = LOCAL_SWITCH.load(Ordering::Relaxed);
    if sw != u8::MAX && sw & LOCAL_VERIFY != 0 && verify_query(priority as u8) {
        stats::pseudo_add(pseudo::PRIO_LOCAL_MISMATCH, 1);
    }
    thread_priority_in(priority as u8, epoch, tid, true);
}

/// [`vmm_pe_thread_priority`] with a priority in 1..=31. `sweep`: the priority reflects every
/// record of this thread stored before the query mark (a query, or the thread's own set); a
/// start mapped from the class word does not, so its records stay for the next wait.
fn thread_priority_in(priority: u8, epoch: u32, tid: u32, sweep: bool) {
    // CPU sets another thread recorded for this one (pecores-mmcss): mapped here, at its wait
    let rec = sets_of(tid);
    // affinity and EcoQoS another thread set on this one (MC1): the newest record wins until the
    // thread sets its own (which drops the record) or exits
    let topo = vmm_pe_topo_on() != 0 && tid != 0;
    let aff = if topo { rec_of(&AFFS, tid) } else { 0 };
    let eco = if topo { rec_of(&ECOS, tid) } else { 0 };
    // the query reflects every record of this thread stored before it started
    let mark = host::commit_query_mark();
    if tid != 0 && sweep {
        sweep_sets(&PRIOS, tid, mark.wrapping_sub(1), usize::MAX);
    }
    host::update(|h| {
        if aff != 0 {
            h.affinity = want_of_mask(topology(), aff) as u8;
        }
        if eco != 0 {
            h.eco = eco == ECO_ON;
        }
        h.prio = priority;
        h.epoch = epoch & EPOCH_MASK;
        if rec != 0 {
            h.cpu_sets = want_of_mask(topology(), rec) as u8;
            h.own_sets = true;
        } else if h.own_sets && tid != 0 {
            // cleared by another thread (own sets always have a record: a full table refuses them)
            h.cpu_sets = 0;
            h.own_sets = false;
        }
    });
}

// ---- T2: a thread's own priority set and its start, with no query ----
//
// Wine's server computes a thread's priority from its process's class and base (server/thread.c
// set_thread_base_priority); vmmate_cputopo::effective_priority gives the same answer from the
// server's priority-class word (obj::life PRIOCLASS_OFF). A set on GetCurrentThread() then maps
// its new priority with its one set_thread_info request (before: a get_thread_info after it),
// and a folded, running thread start with none. Whenever the answer could differ (the first
// thread's +1, a class or first-thread change around the set, a set the server refuses, a record
// another thread stored, a suspended or poked start) the thread asks the server as before.

/// `THREADINFOCLASS` values of the two sets.
pub const THREAD_PRIORITY: u32 = 2;
pub const THREAD_BASE_PRIORITY: u32 = 3;

const LOCAL_ON: u8 = 1;
const LOCAL_VERIFY: u8 = 2;
static LOCAL_SWITCH: AtomicU8 = AtomicU8::new(u8::MAX);

/// `prio_local` (default on, `VMMATE_NT_OFF=prio_local`) and `prio_verify`
/// (`VMMATE_NT_ON=prio_verify`: the query still runs and decides; a disagreement is counted).
fn decide_local(cfg: &crate::config::Config, prio_on: bool) -> u8 {
    if !prio_on || !cfg.opted_in(b"prio_local", crate::family::Family::Proc) {
        return 0;
    }
    if cfg.opted_in(b"prio_verify", crate::family::Family::Proc) {
        LOCAL_ON | LOCAL_VERIFY
    } else {
        LOCAL_ON
    }
}

fn local_switch() -> u8 {
    let s = LOCAL_SWITCH.load(Ordering::Relaxed);
    if s != u8::MAX {
        return s;
    }
    let s = decide_local(crate::config(), vmm_pe_prio_on() != 0);
    LOCAL_SWITCH.store(s, Ordering::Relaxed);
    s
}

/// What a thread keeps between its set's request and reply (its own pthread key): the low half
/// of the class word read before the request, the epoch read before it, the priority the set
/// gives (0: none known), and in verify mode the local answer the next query is compared with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SelfNote {
    word: u32,
    epoch: u32,
    prio: u8,
    expect: bool,
    begun: bool,
}

impl SelfNote {
    fn pack(self) -> u64 {
        self.word as u64
            | (self.epoch as u64 & EPOCH_MASK as u64) << 32
            | (self.prio as u64 & 31) << 54
            | (self.expect as u64) << 61
            | (self.begun as u64) << 62
    }

    fn unpack(v: u64) -> SelfNote {
        SelfNote {
            word: v as u32,
            epoch: (v >> 32) as u32 & EPOCH_MASK,
            prio: (v >> 54 & 31) as u8,
            expect: v >> 61 & 1 != 0,
            begun: v >> 62 & 1 != 0,
        }
    }
}

/// The effective priority a set of `kind` to `value` gives a thread that is not its process's
/// first, in the process word `w` describes (`None`: unknown, the server decides).
fn set_result(kind: u32, value: i32, w: u64) -> Option<u8> {
    let (_, realtime, base) = life::prio_class_parts(w)?;
    match kind {
        THREAD_BASE_PRIORITY => effective_priority(realtime, base, value),
        THREAD_PRIORITY => absolute_priority(realtime, value),
        _ => None,
    }
}

/// Whether `w` names a first thread other than `tid` (equal low halves count as the first).
fn not_first(w: u64, tid: u32) -> bool {
    life::prio_class_parts(w).is_some_and(|(first, _, _)| first != tid as u16)
}

/// A set's note, taken before its request with the word `w` and `epoch` read then.
fn begin_note(kind: u32, value: i32, w: u64, epoch: u32) -> SelfNote {
    SelfNote {
        word: w as u32,
        epoch,
        prio: set_result(kind, value, w).unwrap_or(0),
        expect: false,
        begun: true,
    }
}

/// The set's priority with no query: the word `w` read after the reply is the one read before the
/// request (no class, base or first-thread change in between) and names another first thread.
fn self_decide(n: SelfNote, w: u64, tid: u32) -> Option<u8> {
    (n.begun && n.prio != 0 && w != 0 && w as u32 == n.word && not_first(w, tid)).then_some(n.prio)
}

/// A start's priority with no query: a folded start (the server applied the process's base in
/// `new_thread`) that is running (a suspended thread's creator may set its priority before the
/// resume, and the server's poke skips threads that are not running), no poke, no record of
/// another thread's set, and not the first thread. A new thread's base offset is 0.
fn start_decide(
    folded: bool,
    suspended: bool,
    poke: bool,
    rec: u64,
    w: u64,
    tid: u32,
) -> Option<u8> {
    if !folded || suspended || poke || rec != 0 || !not_first(w, tid) {
        return None;
    }
    set_result(THREAD_BASE_PRIORITY, 0, w)
}

/// Maps `p` (or counts a fallback): 1 when done, 0 when the caller queries. Verify mode keeps `p`
/// for the query's [`verify_query`] and queries.
fn apply_local(sw: u8, p: Option<u8>, epoch: u32, tid: u32, sweep: bool, counter: u32) -> u32 {
    let Some(p) = p else {
        stats::pseudo_add(pseudo::PRIO_LOCAL_FB, 1);
        return 0;
    };
    if sw & LOCAL_VERIFY != 0 {
        host::set_note(
            SelfNote {
                prio: p,
                expect: true,
                ..SelfNote::default()
            }
            .pack(),
        );
        return 0;
    }
    thread_priority_in(p, epoch, tid, sweep);
    stats::pseudo_add(counter, 1);
    1
}

/// Verify mode, at a query's answer `priority`: whether a local answer waited for it and differs.
fn verify_query(priority: u8) -> bool {
    let n = SelfNote::unpack(host::note());
    if !n.expect {
        return false;
    }
    host::set_note(0);
    n.prio != priority
}

/// ntdll, inside a ThreadPriority / ThreadBasePriority set on GetCurrentThread(), before the
/// request: `kind` the THREADINFOCLASS, `value` the value set. Reads the epoch (setting the query
/// mark, as a query would) and the class word.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_prio_self_begin(kind: u32, value: i32) {
    if local_switch() == 0 {
        return;
    }
    let epoch = vmm_pe_prio_epoch();
    host::set_note(begin_note(kind, value, life::prio_class_word(), epoch).pack());
}

/// ntdll, after that set succeeded on thread `tid` (this one): 1 when its new priority is mapped
/// with no query, 0 when ntdll queries (`vmm_prio_refresh`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_prio_self_set(tid: u32) -> u32 {
    let sw = local_switch();
    if sw == 0 {
        return 0;
    }
    self_set_in(sw, tid, life::prio_class_word())
}

fn self_set_in(sw: u8, tid: u32, w: u64) -> u32 {
    let n = SelfNote::unpack(host::note());
    host::set_note(0);
    // the set overrides every record stored before its mark: sweep them as a query would
    apply_local(
        sw,
        self_decide(n, w, tid),
        n.epoch,
        tid,
        true,
        pseudo::PRIO_SELF_LOCAL,
    )
}

/// ntdll, at a thread's start (after `new_thread` or `init_thread`): 1 when its priority is
/// mapped with no query, 0 when ntdll queries. `poke`: the server's poke word, cleared by the
/// caller (a later poke makes the next wait read again).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_prio_start(tid: u32, folded: i32, suspended: i32, poke: i32) -> u32 {
    let sw = local_switch();
    if sw == 0 {
        return 0;
    }
    start_in(
        sw,
        tid,
        folded != 0,
        suspended != 0,
        poke != 0,
        life::prio_class_word,
    )
}

fn start_in(
    sw: u8,
    tid: u32,
    folded: bool,
    suspended: bool,
    poke: bool,
    word: impl FnOnce() -> u64,
) -> u32 {
    // the epoch before the records and the word: a record stored after this check comes with an
    // epoch bump after this read, so the thread is stale at its next wait and finds it there (no
    // sweep below); a class change the word missed bumps after this read too (or pokes)
    let epoch = vmm_pe_prio_epoch();
    let rec = rec_of(&PRIOS, tid);
    let p = start_decide(folded, suspended, poke, rec, word(), tid);
    apply_local(sw, p, epoch, tid, false, pseudo::PRIO_START_LOCAL)
}

/// libvmmate_display, from the unix side of every present (D3D9/10/11/12 kicks with a Present
/// window, GL swaps, Vulkan presents) on the presenting thread itself: under RENDER-QOS
/// (on unless `VMMATE_RENDER_QOS=0`) the thread is marked once, and its class is lifted to
/// USER_INITIATED 0 now and on every later priority re-apply ([`lift_frame`]). One
/// `pthread_getspecific` per present after the first.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_frame_thread() {
    if !crate::config().render_qos || host::hints().frame {
        return;
    }
    host::update(|h| h.frame = true);
}

/// ntdll, before the first thread is announced to the server (which applies its priority in that
/// request): give a task the OS left without a role TASK_DEFAULT_APPLICATION, the role
/// LaunchServices gives apps. Without an app role XNU clamps USER_INTERACTIVE and USER_INITIATED to
/// DEFAULT's priority (measured: base priority 31 for both, no CPU-share separation). The server
/// keeps Wine's policies for a task without an app role. Returns the role the task has.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_process_init() -> i32 {
    if vmm_pe_prio_on() == 0 {
        return -2;
    }
    host::ensure_app_role()
}

struct TopoCell(core::cell::UnsafeCell<Topology>);
// SAFETY: written once under TOPO_STATE's 0 -> 1 transition, read-only after it is published (2).
unsafe impl Sync for TopoCell {}
static TOPO: TopoCell = TopoCell(core::cell::UnsafeCell::new(Topology::empty()));
static TOPO_STATE: AtomicU8 = AtomicU8::new(0);

/// The host topology, read once.
pub fn topology() -> &'static Topology {
    if TOPO_STATE.load(Ordering::Acquire) != 2 {
        if TOPO_STATE
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            // kill-safe: the other threads spin until TOPO_STATE is 2
            let _held = crate::sync::signals::Held::new();
            let t = host::read();
            // SAFETY: only this thread passed 0 -> 1.
            unsafe { *TOPO.0.get() = t };
            TOPO_STATE.store(2, Ordering::Release);
        } else {
            while TOPO_STATE.load(Ordering::Acquire) != 2 {
                core::hint::spin_loop();
            }
        }
    }
    // SAFETY: published, never written again.
    unsafe { &*TOPO.0.get() }
}

/// ntdll's NtGetCurrentProcessorNumber and the x86 emulator's APIC ID / TSC_AUX: the Windows logical
/// processor the calling thread runs on. With hybrid cores reported (`vmm_pe_on`) that is the host
/// CPU's place in the fastest-level-first numbering of [`vmm_cpu_topology`], else the host number.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_cpu_current() -> u32 {
    vmm_cpu_win_index(host_cpu() as u32)
}

/// ntdll's per-processor tables filled in host order (SystemProcessorPerformanceInformation from
/// host_processor_info): the Windows logical processor of host CPU `host`, as [`vmm_cpu_current`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_cpu_win_index(host: u32) -> u32 {
    if vmm_pe_on() == 0 {
        return host;
    }
    topology().win_index(host as usize)
}

#[cfg(target_os = "macos")]
fn host_cpu() -> usize {
    let mut cpu: libc::size_t = 0;
    // SAFETY: an out pointer to a local (macOS 11+).
    unsafe { libc::pthread_cpu_number_np(&mut cpu) };
    cpu
}

#[cfg(not(target_os = "macos"))]
fn host_cpu() -> usize {
    // SAFETY: plain libc call.
    usize::try_from(unsafe { libc::sched_getcpu() }).unwrap_or(0)
}

/// ntdll (`create_logical_proc_info`): the first `max` logical processors' facts into `out`;
/// returns how many were written (0 when the switch is off or the host is not hybrid).
///
/// # Safety
/// `out` points to `max` writable `VmmCpu`s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cpu_topology(out: *mut VmmCpu, max: u32) -> u32 {
    if vmm_pe_on() == 0 || out.is_null() {
        return 0;
    }
    let t = topology();
    let n = t.n.min(max as usize);
    // SAFETY: the caller's buffer holds `max` entries.
    unsafe { core::ptr::copy_nonoverlapping(t.cpus.as_ptr(), out, n) };
    n as u32
}

/// ntdll (`init_shared_data_cpuinfo` with `ext` null, `init_cpu_model` with `features` null; aarch64
/// macOS, opt-in `VMMATE_NT_ON=cpufeatures`): the Windows processor features the host has
/// ([`vmmate_cputopo::arm`]) are set in `features` (`count` BOOLEANs, KUSER_SHARED_DATA's
/// ProcessorFeatures) and in `ext` (the 2 words of the extended bitmap); none is cleared. Returns how
/// many features the host has, 0 when the switch is off (Wine's answers stand). Processor features are
/// system information, so they belong to [`Family::Time`](crate::family::Family::Time): `VMMATE_NT_TIME=0`,
/// which sends that whole family back to Wine, turns them off too (kept on purpose).
///
/// # Safety
/// `features` is null or points to `count` writable bytes; `ext` is null or points to 2 writable words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cpu_features(features: *mut u8, count: u32, ext: *mut u64) -> u32 {
    if !crate::config().opted_in(b"cpufeatures", crate::family::Family::Time) {
        return 0;
    }
    let f = vmmate_cputopo::arm::windows_features(host::arm_feature);
    if !features.is_null() {
        for (i, &b) in f.bytes.iter().enumerate().take(count as usize) {
            if b != 0 {
                // SAFETY: i < count, the caller's buffer size.
                unsafe { *features.add(i) = 1 };
            }
        }
    }
    if !ext.is_null() {
        for (i, w) in f.ext.iter().enumerate() {
            // SAFETY: i < EXT_WORDS (2), the caller's bitmap size.
            unsafe { *ext.add(i) |= *w };
        }
    }
    f.count()
}

/// ntdll, the current thread's affinity changed (ThreadAffinityMask / ThreadGroupInformation;
/// the whole system's mask is passed as is and clears the hint).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_thread_affinity(mask: u64) {
    if vmm_pe_on() == 0 {
        return;
    }
    let w = want_of_mask(topology(), mask) as u8;
    host::update(|h| h.affinity = w);
}

/// ntdll, `ThreadSelectedCpuSets` on the current thread: the ids (`count` 0 clears). Returns an
/// NTSTATUS: 0, or STATUS_INVALID_PARAMETER (0xC000000D) for an unknown id.
///
/// # Safety
/// `ids` points to `count` readable `u32`s (or `count` is 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_pe_thread_cpu_sets(ids: *const u32, count: u32) -> u32 {
    const INVALID_PARAMETER: u32 = 0xC000_000D;
    if vmm_pe_on() == 0 {
        return 0; // off: accepted without effect, as Wine's kernelbase stub did
    }
    let t = topology();
    let mask = if count == 0 || ids.is_null() {
        0
    } else {
        if count as usize > MAX_CPUS * 4 {
            return INVALID_PARAMETER;
        }
        // SAFETY: the caller's array of `count` ids.
        let ids = unsafe { core::slice::from_raw_parts(ids, count as usize) };
        if t.n == 0 {
            0
        } else {
            match mask_of_cpu_sets(t, ids) {
                Some(m) => m,
                None => return INVALID_PARAMETER,
            }
        }
    };
    let w = want_of_mask(t, mask) as u8;
    host::update(|h| {
        h.cpu_sets = w;
        h.own_sets = count != 0;
    });
    0
}

/// mmcss.rs: change the calling thread's key word and set the class (or policy) it asks for.
pub fn host_update(f: impl FnOnce(&mut Hints)) {
    host::update(f)
}

// ------------------------------------------------------------------ CPU-set records (pecores-mmcss)

/// The process default CPU sets' want (`SetProcessDefaultCpuSets`, [`Want`] as u8).
static PROC_WANT: AtomicU8 = AtomicU8::new(0);
/// The process default CPU sets as a mask of logical processors (0 = none).
static PROC_MASK: AtomicU64 = AtomicU64::new(0);

/// Threads of this process with CPU sets of their own: {key, mask}. Found by a linear scan
/// (Set/Get are rare calls; the wait path never reads it). Only tids of this process are recorded
/// (ntdll checks; mmcss2 review F1), and a full table refuses the set (STATUS_NO_MEMORY).
///
/// Lock-free, no torn or stale records (mmcss2 review F2): a key is `seq << 32 | tid`, 0 = free,
/// tid [`RESERVED`] = being filled. A writer reserves a slot (the tid's own record, else a free
/// one), writes the mask, then publishes the key (Release, then a SeqCst fence before the sweep); a published slot's mask never changes. Each store takes a fresh sequence
/// number, and after publishing it frees every older record of the tid (or its own one when a
/// newer one exists), so concurrent stores converge on the newest; a clear frees every older one.
/// A reader re-checks the key after the mask: a key equal before and after (sequence numbers are
/// unique) means the mask belongs to it.
pub const SET_SLOTS: usize = 256;
const STATUS_NO_MEMORY: u32 = 0xC000_0017;
const RESERVED: u32 = u32::MAX;
struct Records {
    key: [AtomicU64; SET_SLOTS],
    mask: [AtomicU64; SET_SLOTS],
}
impl Records {
    const fn new() -> Records {
        Records {
            key: [const { AtomicU64::new(0) }; SET_SLOTS],
            mask: [const { AtomicU64::new(0) }; SET_SLOTS],
        }
    }
}
static SETS: Records = Records::new();
/// Affinity masks set on a thread by another thread of the process (`VMMATE_CPU_TOPO`):
/// the same protocol; the target maps the newest at its next wait.
static AFFS: Records = Records::new();
/// EcoQoS set on a thread by another thread (MC1): 1 = throttled; none = not throttled.
static ECOS: Records = Records::new();
static SET_SEQ: AtomicU32 = AtomicU32::new(1);

fn key_tid(k: u64) -> u32 {
    k as u32
}
fn key_seq(k: u64) -> u32 {
    (k >> 32) as u32
}
/// `a` is newer than `b` (wrapping).
fn newer(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// Free every record of `tid` older than `seq` except slot `keep`; returns whether a record newer
/// than `seq` exists.
fn sweep_sets(t: &Records, tid: u32, seq: u32, keep: usize) -> bool {
    let mut newer_exists = false;
    for (i, slot) in t.key.iter().enumerate() {
        let k = slot.load(Ordering::Acquire);
        if i == keep || k == 0 || key_tid(k) != tid {
            continue;
        }
        if newer(key_seq(k), seq) {
            newer_exists = true;
        } else {
            // fails only when someone else freed it first
            let _ = slot.compare_exchange(k, 0, Ordering::AcqRel, Ordering::Relaxed);
        }
    }
    newer_exists
}

/// Record `tid`'s CPU sets (`mask` 0 frees its records). false when the table is full and `tid`
/// has no record yet (or the tid is invalid).
pub fn store_sets(tid: u32, mask: u64) -> bool {
    store_rec(&SETS, tid, mask)
}

/// [`store_sets`] on any of the record tables.
fn store_rec(t: &Records, tid: u32, mask: u64) -> bool {
    if tid == 0 || tid == RESERVED {
        return false;
    }
    // AcqRel: a query mark taken after this number also sees what the storer did before it
    let seq = SET_SEQ.fetch_add(1, Ordering::AcqRel);
    if mask == 0 {
        sweep_sets(t, tid, seq, usize::MAX);
        return true;
    }
    // an update takes the tid's own record over (readers see none for a moment), so it needs no
    // free slot; a first store claims a free one. A record newer than this store means this store
    // is already superseded: it is never taken over, since a store that later drops its own record
    // may have done so because of that newer one, and taking it over could leave the tid no record
    let mut superseded = false;
    let own = t.key.iter().position(|slot| {
        let k = slot.load(Ordering::Relaxed);
        if k == 0 || key_tid(k) != tid {
            return false;
        }
        if newer(key_seq(k), seq) {
            superseded = true;
            return true;
        }
        slot.compare_exchange(k, RESERVED as u64, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    });
    if superseded {
        return true;
    }
    let slot = own.or_else(|| {
        t.key.iter().position(|slot| {
            slot.load(Ordering::Relaxed) == 0
                && slot
                    .compare_exchange(0, RESERVED as u64, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
        })
    });
    if let Some(i) = slot {
        // Release: a reader that sees this mask also sees the reservation (its key re-check fails)
        t.mask[i].store(mask, Ordering::Release);
        let k = (seq as u64) << 32 | tid as u64;
        t.key[i].store(k, Ordering::Release);
        // SeqCst fence between the publish and the sweep: two same-tid stores each publish a key and
        // then load the other's slot (store buffering). Release/Acquire does not order a store before a
        // later load (on rcpc cores the sweep's LDAPR passes the STLR), so both could miss the other
        // and keep two records. With the fence at least one sees the other and the older one goes.
        core::sync::atomic::fence(Ordering::SeqCst);
        if sweep_sets(t, tid, seq, i) {
            // a newer store of the same tid won: drop ours
            let _ = t.key[i].compare_exchange(k, 0, Ordering::AcqRel, Ordering::Relaxed);
        }
        return true;
    }
    false
}

/// `tid`'s recorded CPU sets (0 = none): the newest record's.
pub fn sets_of(tid: u32) -> u64 {
    rec_of(&SETS, tid)
}

/// [`sets_of`] on any of the record tables.
fn rec_of(t: &Records, tid: u32) -> u64 {
    if tid == 0 || tid == RESERVED {
        return 0;
    }
    let mut best: Option<(u32, u64)> = None;
    for i in 0..SET_SLOTS {
        let k1 = t.key[i].load(Ordering::Acquire);
        if k1 == 0 || key_tid(k1) != tid {
            continue;
        }
        let m = t.mask[i].load(Ordering::Acquire);
        if t.key[i].load(Ordering::Acquire) != k1 {
            continue; // freed (and maybe reclaimed) meanwhile
        }
        if best.is_none_or(|(s, _)| newer(key_seq(k1), s)) {
            best = Some((key_seq(k1), m));
        }
    }
    best.map_or(0, |(_, m)| m)
}

/// Records in use (tests and the full check).
#[cfg(test)]
fn sets_used() -> usize {
    SETS.key
        .iter()
        .filter(|k| k.load(Ordering::Relaxed) != 0)
        .count()
}

/// Write the ids of `mask` (ascending) into `out[..max]`; returns how many there are.
fn ids_of_mask(mask: u64, out: *mut u32, max: u32) -> u32 {
    let n = mask.count_ones();
    if !out.is_null() && n <= max {
        let mut k = 0usize;
        for i in 0..64u32 {
            if mask & (1u64 << i) != 0 {
                // SAFETY: the caller's buffer holds `max` >= n entries.
                unsafe { *out.add(k) = CPU_SET_ID_BASE + i };
                k += 1;
            }
        }
    }
    n
}

/// Validate CPU set ids into a mask (`Err` = STATUS_INVALID_PARAMETER).
///
/// # Safety
/// `ids` points to `count` readable `u32`s (or `count` is 0).
unsafe fn mask_of_ids(ids: *const u32, count: u32) -> Result<u64, u32> {
    const INVALID_PARAMETER: u32 = 0xC000_000D;
    if count == 0 || ids.is_null() {
        return Ok(0);
    }
    if count as usize > MAX_CPUS * 4 {
        return Err(INVALID_PARAMETER);
    }
    let t = topology();
    // SAFETY: the caller's array of `count` ids.
    let ids = unsafe { core::slice::from_raw_parts(ids, count as usize) };
    if t.n == 0 {
        return Ok(0);
    }
    mask_of_cpu_sets(t, ids).ok_or(INVALID_PARAMETER)
}

/// ntdll, `ThreadSelectedCpuSets` set on thread `tid` (`own` = the calling thread). Records the
/// ids for `GetThreadSelectedCpuSets`; the calling thread maps them at once, another one at its
/// next wait (the priority epoch moves; needs `peprio` on). NTSTATUS.
///
/// # Safety
/// `ids` points to `count` readable `u32`s (or `count` is 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_pe_cpu_sets_store(
    tid: u32,
    ids: *const u32,
    count: u32,
    own: u32,
) -> u32 {
    if vmm_pe_on() == 0 {
        return 0;
    }
    // SAFETY: forwarded caller contract.
    let mask = match unsafe { mask_of_ids(ids, count) } {
        Ok(m) => m,
        Err(s) => return s,
    };
    if !store_sets(tid, mask) {
        return STATUS_NO_MEMORY; // table full (SetThreadSelectedCpuSets: ERROR_NOT_ENOUGH_MEMORY)
    }
    if own != 0 {
        // SAFETY: as above (already validated).
        return unsafe { vmm_pe_thread_cpu_sets(ids, count) };
    }
    vmm_pe_prio_changed();
    0
}

/// ntdll, `ThreadSelectedCpuSets` query: `tid`'s ids into `out[..max]`, the count into `*needed`.
/// NTSTATUS: 0, or STATUS_BUFFER_TOO_SMALL (0xC0000023) when `max` is short.
///
/// # Safety
/// `out` holds `max` writable `u32`s (or is null with `max` 0); `needed` is writable or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_pe_cpu_sets_query(
    tid: u32,
    out: *mut u32,
    max: u32,
    needed: *mut u32,
) -> u32 {
    let mask = if vmm_pe_on() != 0 { sets_of(tid) } else { 0 };
    let n = ids_of_mask(mask, out, max);
    if !needed.is_null() {
        // SAFETY: the caller's out integer.
        unsafe { *needed = n };
    }
    if n > max { 0xC000_0023 } else { 0 }
}

/// ntdll, `ProcessDefaultCpuSetsInformation` set on the current process. NTSTATUS.
///
/// # Safety
/// `ids` points to `count` readable `u32`s (or `count` is 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_pe_proc_cpu_sets_store(ids: *const u32, count: u32) -> u32 {
    if vmm_pe_on() == 0 {
        return 0;
    }
    // SAFETY: forwarded caller contract.
    let mask = match unsafe { mask_of_ids(ids, count) } {
        Ok(m) => m,
        Err(s) => return s,
    };
    PROC_MASK.store(mask, Ordering::Release);
    PROC_WANT.store(want_of_mask(topology(), mask) as u8, Ordering::Relaxed);
    vmm_pe_prio_changed(); // every thread without sets of its own maps the new want at its next wait
    0
}

/// ntdll, `ProcessDefaultCpuSetsInformation` query on the current process (as
/// [`vmm_pe_cpu_sets_query`]).
///
/// # Safety
/// As [`vmm_pe_cpu_sets_query`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_pe_proc_cpu_sets_query(
    out: *mut u32,
    max: u32,
    needed: *mut u32,
) -> u32 {
    let mask = if vmm_pe_on() != 0 {
        PROC_MASK.load(Ordering::Acquire)
    } else {
        0
    };
    let n = ids_of_mask(mask, out, max);
    if !needed.is_null() {
        // SAFETY: the caller's out integer.
        unsafe { *needed = n };
    }
    if n > max { 0xC000_0023 } else { 0 }
}

/// ntdll, a thread exits (on the thread itself): free its CPU-set, affinity and EcoQoS records (tids
/// are reused) and its time-constraint slot (`mmcss::tc_release`).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_thread_exit(tid: u32) {
    if vmm_pe_on() != 0 {
        store_sets(tid, 0);
        store_rec(&PRIOS, tid, 0);
        if vmm_pe_topo_on() != 0 {
            store_rec(&AFFS, tid, 0);
            store_rec(&ECOS, tid, 0);
        }
        // called once per thread, on its way out: its key word goes with it
        if host::hints().mm == crate::mmcss::MM_TC {
            crate::mmcss::tc_release();
        }
    }
}

/// ntdll, `ThreadPowerThrottlingState` on the current thread (`THREAD_POWER_THROTTLING_STATE`'s
/// ControlMask and StateMask; bit 0 = EXECUTION_SPEED: set in both = EcoQoS).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_thread_throttle(control: u32, state: u32) {
    if vmm_pe_on() == 0 {
        return;
    }
    let eco = eco_of(control, state);
    host::update(|h| h.eco = eco);
}

// ------------------------------------------------------------------ MC1: hints on other threads and the process

/// [`ECOS`] record values (0 = no record).
const ECO_ON: u64 = 1;
const ECO_OFF: u64 = 2;
/// `SetProcessAffinityMask`'s want ([`Want`] as u8) and process EcoQoS (MC1).
static PROC_AFF_WANT: AtomicU8 = AtomicU8::new(0);
static PROC_ECO: AtomicU8 = AtomicU8::new(0);

/// `THREAD_POWER_THROTTLING_STATE` / `PROCESS_POWER_THROTTLING_STATE`: EXECUTION_SPEED (bit 0) in both
/// masks is EcoQoS; in ControlMask only it is explicitly off, absent it is the system's call (off).
fn eco_of(control: u32, state: u32) -> bool {
    control & 1 != 0 && state & 1 != 0
}

/// ntdll, `ThreadAffinityMask` / `ThreadGroupInformation` set on thread `tid` of this process (`own` =
/// the calling thread), with MC1 on: the calling thread maps the mask at once and drops any record
/// another thread left for it; another thread's mask is recorded (the whole system's mask too, so a
/// later "all CPUs" undoes an earlier P-only mask) and mapped at that thread's next wait. macOS has
/// no hard affinity: this is a hint toward P or E cores through the QoS class, never a pin, and the
/// call never fails (a full table drops the hint).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_affinity_store(tid: u32, mask: u64, own: u32) {
    if vmm_pe_topo_on() == 0 {
        return;
    }
    if own != 0 {
        store_rec(&AFFS, tid, 0);
        vmm_pe_thread_affinity(mask);
    } else if mask != 0 && store_rec(&AFFS, tid, mask) {
        vmm_pe_prio_changed();
    }
}

/// ntdll, `ThreadPowerThrottlingState` set on thread `tid` (`own` = the calling thread), with MC1 on:
/// as [`vmm_pe_affinity_store`], for EcoQoS (on -> UTILITY, the efficiency cores).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_throttle_store(tid: u32, control: u32, state: u32, own: u32) {
    if vmm_pe_topo_on() == 0 {
        return;
    }
    if own != 0 {
        store_rec(&ECOS, tid, 0);
        vmm_pe_thread_throttle(control, state);
    } else {
        let v = if eco_of(control, state) {
            ECO_ON
        } else {
            ECO_OFF
        };
        if store_rec(&ECOS, tid, v) {
            vmm_pe_prio_changed();
        }
    }
}

/// ntdll: `tid` ended between a store for it and the re-check (its exit hook already ran): free its
/// affinity and EcoQoS records (MC1).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_hints_drop(tid: u32) {
    if vmm_pe_topo_on() == 0 {
        return;
    }
    store_rec(&AFFS, tid, 0);
    store_rec(&ECOS, tid, 0);
}

/// ntdll, `ProcessAffinityMask` set on the current process (MC1): every thread without an affinity of
/// its own maps the process's want at its next wait.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_proc_affinity(mask: u64) {
    if vmm_pe_topo_on() == 0 {
        return;
    }
    PROC_AFF_WANT.store(want_of_mask(topology(), mask) as u8, Ordering::Relaxed);
    vmm_pe_prio_changed();
}

/// ntdll, `ProcessPowerThrottling` set on the current process (MC1): EcoQoS for every thread, at its
/// next wait.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_proc_throttle(control: u32, state: u32) {
    if vmm_pe_topo_on() == 0 {
        return;
    }
    PROC_ECO.store(eco_of(control, state) as u8, Ordering::Relaxed);
    vmm_pe_prio_changed();
}

/// Probes: the calling thread's QoS class as macOS reports it.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_pe_thread_qos() -> u32 {
    host::qos_self()
}

#[cfg(target_os = "macos")]
mod host {
    use super::*;
    use core::ffi::{c_char, c_void};

    unsafe extern "C" {
        fn qos_class_self() -> u32;
        fn pthread_set_qos_class_self_np(class: u32, relpri: i32) -> i32;
        fn pthread_mach_thread_np(thread: libc::pthread_t) -> u32;
        fn thread_policy_get(
            thread: u32,
            flavor: u32,
            info: *mut i32,
            count: *mut u32,
            get_default: *mut u32,
        ) -> i32;
        fn thread_policy_set(thread: u32, flavor: u32, info: *const i32, count: u32) -> i32;
    }

    const THREAD_PRECEDENCE_POLICY: u32 = 3;

    /// Set this thread's QoS class; `QOS_UNSPECIFIED` leaves the QoS policy (the class
    /// `pthread_set_qos_class_self_np` refuses with EINVAL): setting a legacy policy flavor makes
    /// XNU drop the thread's requested QoS, and the thread's own precedence (read back first) is
    /// the one flavor that changes nothing else. That opt-out is for good (later QoS sets fail
    /// with EPERM, measured on macOS 27), which is where such a thread came from: UNSPECIFIED is
    /// what any legacy flavor leaves (new pthreads start at DEFAULT). 0 on success.
    pub fn set_class(class: u32) -> i32 {
        if class != QOS_UNSPECIFIED {
            // SAFETY: plain call; it fails (EPERM) on a thread in a non-QoS policy (realtime),
            // which keeps its policy.
            return unsafe { pthread_set_qos_class_self_np(class, 0) };
        }
        let mut importance: i32 = 0;
        let mut count: u32 = 1; // THREAD_PRECEDENCE_POLICY_COUNT
        let mut get_default: u32 = 0;
        // SAFETY: the calling thread's port (pthread_mach_thread_np holds no extra reference) and
        // a one-integer policy buffer with its count.
        unsafe {
            let port = pthread_mach_thread_np(libc::pthread_self());
            if thread_policy_get(
                port,
                THREAD_PRECEDENCE_POLICY,
                &mut importance,
                &mut count,
                &mut get_default,
            ) != 0
                || count != 1
            {
                return -1;
            }
            thread_policy_set(port, THREAD_PRECEDENCE_POLICY, &importance, 1)
        }
    }

    pub fn qos_self() -> u32 {
        // SAFETY: no arguments.
        unsafe { qos_class_self() }
    }

    static KEY: AtomicU32 = AtomicU32::new(u32::MAX);
    static KEY_STATE: AtomicU8 = AtomicU8::new(0);

    fn key() -> Option<libc::pthread_key_t> {
        key_in(&KEY, &KEY_STATE)
    }

    /// A process-wide pthread key, created on first use.
    fn key_in(key: &AtomicU32, state: &AtomicU8) -> Option<libc::pthread_key_t> {
        if state.load(Ordering::Acquire) != 2 {
            if state
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // kill-safe: the other threads spin until `state` is 2
                let _held = crate::sync::signals::Held::new();
                let mut k: libc::pthread_key_t = 0;
                // SAFETY: a new key without destructor (the value is a packed integer).
                if unsafe { libc::pthread_key_create(&mut k, None) } == 0 {
                    key.store(k as u32, Ordering::Relaxed);
                }
                state.store(2, Ordering::Release);
            } else {
                while state.load(Ordering::Acquire) != 2 {
                    core::hint::spin_loop();
                }
            }
        }
        let k = key.load(Ordering::Relaxed);
        (k != u32::MAX).then_some(k as libc::pthread_key_t)
    }

    static MARK_KEY: AtomicU32 = AtomicU32::new(u32::MAX);
    static MARK_STATE: AtomicU8 = AtomicU8::new(0);

    /// T1: this thread's query marks in their own key (`Hints` has no bits left): the low half is
    /// the [`super::SET_SEQ`] number its last applied query started at, the high half the one the
    /// query in flight started at.
    fn marks() -> (Option<libc::pthread_key_t>, u64) {
        let Some(k) = key_in(&MARK_KEY, &MARK_STATE) else {
            return (None, 0);
        };
        // SAFETY: our own key; the value is an integer, never dereferenced.
        (Some(k), unsafe { libc::pthread_getspecific(k) } as usize
            as u64)
    }

    fn set_marks(k: libc::pthread_key_t, v: u64) {
        // SAFETY: our own key; the value is an integer, never dereferenced.
        unsafe { libc::pthread_setspecific(k, v as usize as *const c_void) };
    }

    static NOTE_KEY: AtomicU32 = AtomicU32::new(u32::MAX);
    static NOTE_STATE: AtomicU8 = AtomicU8::new(0);

    /// T2: this thread's [`super::SelfNote`], packed (0: none).
    pub fn note() -> u64 {
        let Some(k) = key_in(&NOTE_KEY, &NOTE_STATE) else {
            return 0;
        };
        // SAFETY: our own key; the value is an integer, never dereferenced.
        unsafe { libc::pthread_getspecific(k) as usize as u64 }
    }

    pub fn set_note(v: u64) {
        if let Some(k) = key_in(&NOTE_KEY, &NOTE_STATE) {
            // SAFETY: our own key; the value is an integer, never dereferenced.
            unsafe { libc::pthread_setspecific(k, v as usize as *const c_void) };
        }
    }

    pub fn set_query_mark(seq: u32) {
        if let (Some(k), v) = marks() {
            set_marks(k, v & 0xffff_ffff | (seq as u64) << 32);
        }
    }

    pub fn query_mark() -> u32 {
        marks().1 as u32
    }

    /// The mark of the query just applied, now this thread's last.
    pub fn commit_query_mark() -> u32 {
        let (Some(k), v) = marks() else { return 0 };
        let m = (v >> 32) as u32;
        set_marks(k, v & !0xffff_ffff | m as u64);
        m
    }

    /// This thread's hints (default when none were recorded).
    pub fn hints() -> Hints {
        let Some(k) = key() else {
            return Hints::default();
        };
        // SAFETY: our own key; the value is an integer, never dereferenced.
        Hints::unpack(unsafe { libc::pthread_getspecific(k) } as usize as u64)
    }

    /// Change this thread's hints (or priority) and set the class they ask for.
    pub fn update(f: impl FnOnce(&mut Hints)) {
        let Some(k) = key() else { return };
        // SAFETY: our own key; the value is an integer, never dereferenced.
        let mut h = Hints::unpack(unsafe { libc::pthread_getspecific(k) } as usize as u64);
        let was = h;
        let before = decide_frame(&h);
        f(&mut h);
        let want = decide_frame(&h);
        if h.revert_tc {
            // MMCSS revert of a time constraint: back to the standard policy. The thread left QoS
            // for good (measured): from now on its priority is applied as Wine's precedence.
            h.revert_tc = false;
            if crate::audiowg::on() {
                crate::audiowg::leave();
            }
            set_standard();
            h.legacy = true;
            h.applied = 0;
            h.applied_rel = 0;
        }
        if h.mm == crate::mmcss::MM_TC {
            // (Re)apply after every refresh: the server may have set Wine's fixed priority over it
            // (TIME_CRITICAL, the realtime class).
            if set_time_constraint(h.tc_short) == 0 && crate::audiowg::on() {
                crate::audiowg::join();
            }
            h.applied = 0;
            h.applied_rel = 0;
            h.saved = 0;
        } else if h.legacy {
            // 15 and up: the server's policies (it applies them, the thread is not in QoS)
            if h.prio != 0 && h.prio < 15 {
                let p = crate::mmcss::effective_prio(&h);
                if h.applied != p && set_precedence(crate::mmcss::wine_importance(p)) == 0 {
                    h.applied = p;
                }
            } else {
                h.applied = 0;
            }
            h.saved = 0;
        } else if h.prio != 0 {
            // The priority is known: the class follows it, with the hints on top. A priority of 15
            // and up belongs to the server's Mach policies (the thread has left QoS for good). An
            // MMCSS boost raises the priority the class follows.
            match combine(crate::mmcss::effective_prio(&h), want)
                .map(|c| lift_frame(c, h.frame, want))
            {
                Some((class, rel)) => {
                    let neg = rel.unsigned_abs();
                    if h.applied != class as u8 || h.applied_rel != neg {
                        let ok = set_class_rel(class, rel) == 0;
                        h.applied = if ok { class as u8 } else { 0 };
                        h.applied_rel = if ok { neg } else { 0 };
                    }
                }
                None => {
                    h.applied = 0;
                    h.applied_rel = 0;
                }
            }
            h.saved = 0;
        } else if want != before || (want.is_some() && h.applied == 0) {
            match want {
                Some(class) => {
                    // The class the thread has now is the one to go back to, unless it is still
                    // ours from an earlier hint (a change between hints keeps the original).
                    let now = qos_self();
                    if h.applied == 0 || now != h.applied as u32 {
                        h.saved = (now as u8).wrapping_add(1);
                    }
                    let r = set_class(class);
                    h.applied = if r == 0 { class as u8 } else { 0 };
                }
                None => {
                    // Restore only a class we set and nobody changed since (Wine's server may
                    // have moved the thread to another tier: that one stays).
                    if h.applied != 0 && qos_self() == h.applied as u32 {
                        set_class(restore_class(h.saved));
                    }
                    h.applied = 0;
                    h.saved = 0;
                }
            }
        }
        if crate::config().cpu_topo == 3
            && (h.applied, h.applied_rel) != (was.applied, was.applied_rel)
        {
            // VMMATE_CPU_TOPO=trace (MC1): what a Windows thread became, for the topology probe and A/B logs
            crate::log::line(format_args!(
                "cpu-topo: thread {:#x} prio {} aff {} sets {} eco {} mm {} -> qos {:#x} rel -{} (now {:#x})",
                self_port(),
                h.prio,
                h.affinity,
                h.cpu_sets,
                h.eco as u8,
                h.mm,
                h.applied,
                h.applied_rel,
                qos_self()
            ));
        }
        // SAFETY: as above (the key value is a 64-bit integer on every macOS target).
        unsafe { libc::pthread_setspecific(k, h.pack() as usize as *const c_void) };
    }

    const THREAD_STANDARD_POLICY: u32 = 1;
    const THREAD_TIME_CONSTRAINT_POLICY: u32 = 2;

    fn self_port() -> u32 {
        // SAFETY: the calling thread's port; pthread_mach_thread_np holds no extra reference.
        unsafe { pthread_mach_thread_np(libc::pthread_self()) }
    }

    /// Nanoseconds to Mach absolute-time ticks (24 MHz on Apple Silicon, read at run time).
    fn ticks(ns: u64) -> u32 {
        // not cached: only MMCSS sets (a per-stream call) and their refreshes come here
        let tb = crate::mach::timebase();
        let (numer, denom) = (tb.numer as u64, tb.denom as u64);
        (ns.saturating_mul(denom) / numer).min(u32::MAX as u64) as u32
    }

    /// MMCSS audio: the calling thread gets the Mach time-constraint policy (`mmcss::tc_ns`).
    pub fn set_time_constraint(short: bool) -> i32 {
        let (period, computation, constraint) = crate::mmcss::tc_ns(short);
        let p = [
            ticks(period),
            ticks(computation),
            ticks(constraint),
            1u32, /* preemptible */
        ];
        // SAFETY: the calling thread's port and a 4-integer policy with its count.
        unsafe {
            thread_policy_set(
                self_port(),
                THREAD_TIME_CONSTRAINT_POLICY,
                p.as_ptr() as *const i32,
                4,
            )
        }
    }

    /// End a time constraint (THREAD_STANDARD_POLICY: timeshare).
    pub fn set_standard() -> i32 {
        let z = 0i32;
        // SAFETY: the calling thread's port; the standard policy has no fields (count 0).
        unsafe { thread_policy_set(self_port(), THREAD_STANDARD_POLICY, &z, 0) }
    }

    /// Wine's precedence on the calling thread (a thread outside QoS).
    pub fn set_precedence(importance: i32) -> i32 {
        // SAFETY: the calling thread's port and a one-integer policy.
        unsafe { thread_policy_set(self_port(), THREAD_PRECEDENCE_POLICY, &importance, 1) }
    }

    /// `pthread_set_qos_class_self_np` with a relative priority (0..=-15). Fails (EPERM) on a
    /// thread that left QoS (a legacy Mach flavor was set on it): that thread keeps its policy.
    pub fn set_class_rel(class: u32, rel: i8) -> i32 {
        // SAFETY: plain call.
        unsafe { pthread_set_qos_class_self_np(class, rel as i32) }
    }

    const TASK_CATEGORY_POLICY: u32 = 1;
    const TASK_UNSPECIFIED: i32 = 0;
    const TASK_DEFAULT_APPLICATION: i32 = 7;

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn task_policy_get(
            task: u32,
            flavor: u32,
            info: *mut i32,
            count: *mut u32,
            get_default: *mut u32,
        ) -> i32;
        fn task_policy_set(task: u32, flavor: u32, info: *const i32, count: u32) -> i32;
    }

    pub fn task_role() -> i32 {
        let mut role: i32 = -1;
        let mut count: u32 = 1; // TASK_CATEGORY_POLICY_COUNT
        let mut get_default: u32 = 0;
        // SAFETY: our own task port and a one-integer policy buffer with its count.
        let r = unsafe {
            task_policy_get(
                mach_task_self_,
                TASK_CATEGORY_POLICY,
                &mut role,
                &mut count,
                &mut get_default,
            )
        };
        if r == 0 && count == 1 { role } else { -1 }
    }

    /// Set TASK_DEFAULT_APPLICATION when the task has no role; never replace one the OS gave.
    pub fn ensure_app_role() -> i32 {
        let role = task_role();
        if role != TASK_UNSPECIFIED {
            return role;
        }
        let want = TASK_DEFAULT_APPLICATION;
        // SAFETY: as above; a task may give itself an application role (1, 2, 7: measured).
        unsafe { task_policy_set(mach_task_self_, TASK_CATEGORY_POLICY, &want, 1) };
        task_role()
    }

    // ---- topology from sysctl + IODeviceTree

    fn sysctl_u32(name: &[u8]) -> Option<u32> {
        let mut v: u64 = 0;
        let mut len = core::mem::size_of::<u64>();
        // SAFETY: NUL-terminated name, an 8-byte buffer (int and int64 values both fit).
        let r = unsafe {
            libc::sysctlbyname(
                name.as_ptr().cast(),
                (&mut v as *mut u64).cast(),
                &mut len,
                core::ptr::null_mut(),
                0,
            )
        };
        (r == 0).then(|| match len {
            4 => v as u32,
            _ => v.min(u32::MAX as u64) as u32,
        })
    }

    /// `hw.optional.arm.<name>` (an int, 0 or 1); `None` when this macOS does not publish it.
    pub fn arm_feature(name: &str) -> Option<bool> {
        let head = b"hw.optional.arm.";
        let mut buf = [0u8; 64];
        let n = head.len() + name.len();
        if n >= buf.len() {
            return None;
        }
        buf[..head.len()].copy_from_slice(head);
        buf[head.len()..n].copy_from_slice(name.as_bytes());
        sysctl_u32(&buf[..=n]).map(|v| v != 0)
    }

    fn level_sysctl(buf: &mut [u8; 48], level: usize, field: &[u8]) -> Option<u32> {
        let head = b"hw.perflevel";
        let mut n = 0;
        buf[..head.len()].copy_from_slice(head);
        n += head.len();
        buf[n] = b'0' + level as u8;
        n += 1;
        buf[n] = b'.';
        n += 1;
        if n + field.len() + 1 > buf.len() {
            return None;
        }
        buf[n..n + field.len()].copy_from_slice(field);
        n += field.len();
        buf[n] = 0;
        sysctl_u32(&buf[..=n])
    }

    pub fn read() -> Topology {
        let n = sysctl_u32(b"hw.logicalcpu\0").unwrap_or(0) as usize;
        let nlevels = (sysctl_u32(b"hw.nperflevels\0").unwrap_or(0) as usize).min(MAX_LEVELS);
        let mut levels = [Level::default(); MAX_LEVELS];
        let mut buf = [0u8; 48];
        for (i, l) in levels[..nlevels].iter_mut().enumerate() {
            l.logical = level_sysctl(&mut buf, i, b"logicalcpu").unwrap_or(0);
            l.l1i = level_sysctl(&mut buf, i, b"l1icachesize").unwrap_or(0);
            l.l1d = level_sysctl(&mut buf, i, b"l1dcachesize").unwrap_or(0);
            l.l2 = level_sysctl(&mut buf, i, b"l2cachesize").unwrap_or(0);
            l.cpus_per_l2 = level_sysctl(&mut buf, i, b"cpusperl2").unwrap_or(0);
        }
        let mut dt = [DtCpu::default(); MAX_CPUS];
        let nd = if nlevels >= 2 { dt_cpus(&mut dt) } else { 0 };
        build(n, &levels[..nlevels], &dt[..nd])
    }

    type CFTypeRef = *const c_void;

    fn sym(h: *mut c_void, name: &[u8]) -> Option<*mut c_void> {
        let name = core::ffi::CStr::from_bytes_with_nul(name).ok()?;
        // SAFETY: a valid handle and NUL-terminated name.
        let p = unsafe { libc::dlsym(h, name.as_ptr()) };
        (!p.is_null()).then_some(p)
    }

    /// CoreFoundation and IOKit, resolved at run time: the staticlib is also linked into the wineserver, which
    /// links neither framework (ntdll.so already has both loaded, so dlopen only finds them).
    macro_rules! api {
        ($cfh:ident, $ioh:ident; $($h:ident $n:ident : $t:ty;)*) => {
            #[allow(non_snake_case, reason = "the framework functions' own names")]
            struct Api { $($n: $t,)* }

            fn load($cfh: *mut c_void, $ioh: *mut c_void) -> Option<Api> {
                let _ = ($cfh, $ioh);
                Some(Api { $($n: {
                    let p = sym($h, concat!(stringify!($n), "\0").as_bytes())?;
                    // SAFETY: the exported framework function has exactly this C signature.
                    unsafe { core::mem::transmute::<*mut c_void, $t>(p) }
                },)* })
            }
        };
    }
    api! {
        cf, io;
        cf CFStringCreateWithCString: unsafe extern "C" fn(CFTypeRef, *const c_char, u32) -> CFTypeRef;
        cf CFRelease: unsafe extern "C" fn(CFTypeRef);
        cf CFGetTypeID: unsafe extern "C" fn(CFTypeRef) -> usize;
        cf CFDataGetTypeID: unsafe extern "C" fn() -> usize;
        cf CFNumberGetTypeID: unsafe extern "C" fn() -> usize;
        cf CFDataGetLength: unsafe extern "C" fn(CFTypeRef) -> isize;
        cf CFDataGetBytePtr: unsafe extern "C" fn(CFTypeRef) -> *const u8;
        cf CFNumberGetValue: unsafe extern "C" fn(CFTypeRef, isize, *mut c_void) -> u8;
        io IORegistryEntryFromPath: unsafe extern "C" fn(u32, *const c_char) -> u32;
        io IORegistryEntryGetChildIterator: unsafe extern "C" fn(u32, *const c_char, *mut u32) -> i32;
        io IOIteratorNext: unsafe extern "C" fn(u32) -> u32;
        io IOObjectRelease: unsafe extern "C" fn(u32) -> i32;
        io IORegistryEntryCreateCFProperty: unsafe extern "C" fn(u32, CFTypeRef, CFTypeRef, u32) -> CFTypeRef;
    }

    fn api() -> Option<Api> {
        // SAFETY: system framework paths; the handles stay open (never dlclose'd).
        let (cf, io) = unsafe {
            (
                libc::dlopen(
                    c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation".as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL,
                ),
                libc::dlopen(
                    c"/System/Library/Frameworks/IOKit.framework/IOKit".as_ptr(),
                    libc::RTLD_LAZY | libc::RTLD_LOCAL,
                ),
            )
        };
        if cf.is_null() || io.is_null() {
            return None;
        }
        load(cf, io)
    }

    const UTF8: u32 = 0x0800_0100;
    const SINT64: isize = 4;

    /// A number property (CFNumber, or CFData of 1..8 little-endian bytes).
    fn prop_u64(a: &Api, e: u32, key: CFTypeRef) -> Option<u64> {
        // SAFETY: CF calls on a property we own and release; types checked before use.
        unsafe {
            let p = (a.IORegistryEntryCreateCFProperty)(e, key, core::ptr::null(), 0);
            if p.is_null() {
                return None;
            }
            let ty = (a.CFGetTypeID)(p);
            let mut v: u64 = 0;
            let ok = if ty == (a.CFNumberGetTypeID)() {
                (a.CFNumberGetValue)(p, SINT64, (&mut v as *mut u64).cast()) != 0
            } else if ty == (a.CFDataGetTypeID)() {
                let n = (a.CFDataGetLength)(p);
                let b = (a.CFDataGetBytePtr)(p);
                if (1..=8).contains(&n) && !b.is_null() {
                    for i in (0..n as usize).rev() {
                        v = v << 8 | *b.add(i) as u64;
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };
            (a.CFRelease)(p);
            ok.then_some(v)
        }
    }

    /// The first byte of a data/string property (`cluster-type` = "E\0" / "P\0").
    fn prop_letter(a: &Api, e: u32, key: CFTypeRef) -> Option<u8> {
        // SAFETY: as in prop_u64.
        unsafe {
            let p = (a.IORegistryEntryCreateCFProperty)(e, key, core::ptr::null(), 0);
            if p.is_null() {
                return None;
            }
            let r = if (a.CFGetTypeID)(p) == (a.CFDataGetTypeID)() && (a.CFDataGetLength)(p) >= 1 {
                let b = (a.CFDataGetBytePtr)(p);
                (!b.is_null()).then(|| *b)
            } else {
                None
            };
            (a.CFRelease)(p);
            r
        }
    }

    /// The IODeviceTree `cpus` children: (logical-cpu-id, cluster-type, logical-cluster-id).
    /// Returns how many complete entries were written (0 on any failure).
    fn dt_cpus(out: &mut [DtCpu; MAX_CPUS]) -> usize {
        let Some(a) = api() else { return 0 };
        // SAFETY: IOKit/CF calls; every object created here is released here.
        unsafe {
            let root = (a.IORegistryEntryFromPath)(0, c"IODeviceTree:/cpus".as_ptr());
            if root == 0 {
                return 0;
            }
            let mut it = 0u32;
            if (a.IORegistryEntryGetChildIterator)(root, c"IODeviceTree".as_ptr(), &mut it) != 0 {
                (a.IOObjectRelease)(root);
                return 0;
            }
            let k_id =
                (a.CFStringCreateWithCString)(core::ptr::null(), c"logical-cpu-id".as_ptr(), UTF8);
            let k_ty =
                (a.CFStringCreateWithCString)(core::ptr::null(), c"cluster-type".as_ptr(), UTF8);
            let k_cl = (a.CFStringCreateWithCString)(
                core::ptr::null(),
                c"logical-cluster-id".as_ptr(),
                UTF8,
            );
            let mut n = 0usize;
            let mut bad = k_id.is_null() || k_ty.is_null() || k_cl.is_null();
            loop {
                let c = (a.IOIteratorNext)(it);
                if c == 0 {
                    break;
                }
                if !bad {
                    match (
                        prop_u64(&a, c, k_id),
                        prop_letter(&a, c, k_ty),
                        prop_u64(&a, c, k_cl),
                    ) {
                        (Some(id), Some(kind), Some(cl)) if n < MAX_CPUS && id < 64 => {
                            out[n] = DtCpu {
                                id: id as u32,
                                kind,
                                cluster: cl as u32,
                            };
                            n += 1;
                        }
                        _ => bad = true,
                    }
                }
                (a.IOObjectRelease)(c);
            }
            for k in [k_id, k_ty, k_cl] {
                if !k.is_null() {
                    (a.CFRelease)(k);
                }
            }
            (a.IOObjectRelease)(it);
            (a.IOObjectRelease)(root);
            if bad { 0 } else { n }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod host {
    use super::*;
    pub fn qos_self() -> u32 {
        0
    }
    pub fn hints() -> Hints {
        Hints::default()
    }
    pub fn ensure_app_role() -> i32 {
        -1
    }
    pub fn update(_f: impl FnOnce(&mut Hints)) {}
    pub fn note() -> u64 {
        0
    }
    pub fn set_note(_v: u64) {}
    pub fn set_query_mark(_seq: u32) {}
    pub fn query_mark() -> u32 {
        0
    }
    pub fn commit_query_mark() -> u32 {
        0
    }
    pub fn read() -> Topology {
        Topology::empty()
    }
    pub fn arm_feature(_name: &str) -> Option<bool> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lv(logical: u32, l2: u32, per: u32) -> Level {
        Level {
            logical,
            l1i: 1,
            l1d: 2,
            l2,
            cpus_per_l2: per,
        }
    }

    fn dt_run(kinds: &[(u8, u32, u32)]) -> std::vec::Vec<DtCpu> {
        // (letter, count, cluster) runs in numbering order
        let mut v = std::vec::Vec::new();
        for &(k, count, cl) in kinds {
            for _ in 0..count {
                let id = v.len() as u32;
                v.push(DtCpu {
                    id,
                    kind: k,
                    cluster: cl,
                });
            }
        }
        v
    }

    #[test]
    fn wants_and_qos() {
        let levels = [lv(4, 1, 4), lv(4, 1, 4)];
        // host E 0-3, P 4-7; Windows numbering P 0-3, E 4-7
        let t = build(8, &levels, &dt_run(&[(b'E', 4, 0), (b'P', 4, 1)]));
        assert_eq!(want_of_mask(&t, 0x0f), Want::Fast);
        assert_eq!(want_of_mask(&t, 0x01), Want::Fast);
        assert_eq!(want_of_mask(&t, 0x30), Want::Slow);
        assert_eq!(want_of_mask(&t, 0x11), Want::Any);
        assert_eq!(want_of_mask(&t, 0xff), Want::Any);
        assert_eq!(want_of_mask(&t, 0), Want::Any);
        assert_eq!(mask_of_cpu_sets(&t, &[0x104, 0x105]), Some(0x30));
        assert_eq!(mask_of_cpu_sets(&t, &[0x108]), None);
        assert_eq!(mask_of_cpu_sets(&t, &[0x10]), None);

        let mut h = Hints::default();
        assert_eq!(decide(&h), None);
        h.affinity = Want::Fast as u8;
        assert_eq!(decide(&h), Some(QOS_USER_INTERACTIVE));
        h.eco = true;
        assert_eq!(decide(&h), Some(QOS_UTILITY));
        h.eco = false;
        h.affinity = 0;
        h.cpu_sets = Want::Slow as u8;
        assert_eq!(decide(&h), Some(QOS_UTILITY));
        h.saved = QOS_USER_INITIATED as u8 + 1;
        h.applied = QOS_UTILITY as u8;
        assert_eq!(Hints::unpack(h.pack()), h);
        assert_eq!(Hints::unpack(0), Hints::default());
        assert_eq!(
            restore_class(QOS_USER_INITIATED as u8 + 1),
            QOS_USER_INITIATED
        );
        assert_eq!(restore_class(1), QOS_UNSPECIFIED); // was unspecified: leave QoS, no DEFAULT
        assert_eq!(restore_class(0x42), QOS_UNSPECIFIED);
    }

    /// The host as it is: levels add up, the device tree agrees, and threads that ask for the
    /// fastest level mostly run on it (pthread_cpu_number_np is the numbering ntdll reports).
    #[cfg(target_os = "macos")]
    #[test]
    fn host_topology_and_qos() {
        let t = host::read();
        if !t.hybrid() {
            return; // a VM or an Intel Mac
        }
        assert_eq!(t.source, 1, "device tree not read: {t:?}");
        let fast = t.level_mask[0];
        assert_eq!(fast.count_ones(), t.levels[0].logical);
        // a thread at USER_INTERACTIVE spinning: where does it run?
        let h = std::thread::spawn(move || {
            let start_qos = host::qos_self();
            host::update(|h| h.affinity = Want::Fast as u8);
            assert_eq!(host::qos_self(), QOS_USER_INTERACTIVE);
            let (mut on_fast, mut total) = (0u32, 0u32);
            let start = std::time::Instant::now();
            while start.elapsed().as_millis() < 300 {
                let cpu = topology().win_index(host_cpu());
                total += 1;
                if cpu < 64 && fast & (1u64 << cpu) != 0 {
                    on_fast += 1;
                }
            }
            host::update(|h| h.affinity = Want::Any as u8);
            let back = host::qos_self();
            (on_fast, total, back, start_qos)
        });
        let (on_fast, total, back, start_qos) = h.join().unwrap();
        assert_eq!(back, start_qos, "the class the thread had is restored");
        // the scheduler may borrow an E core under load; most samples are on P cores
        assert!(on_fast * 2 > total, "on fast {on_fast} of {total}");
    }

    /// Restores keep the class the thread had: switching between hints keeps the original, and a
    /// thread outside the QoS policy (UNSPECIFIED: XNU opts a thread out for good once any legacy
    /// policy flavor is set on it, as Wine's server does) is left alone, never given a DEFAULT.
    #[cfg(target_os = "macos")]
    #[test]
    fn host_restores_the_original_class() {
        let t = host::read();
        if !t.hybrid() {
            return;
        }
        let seq = |opt_out: bool| {
            std::thread::spawn(move || {
                if opt_out {
                    assert_eq!(host::set_class(QOS_UNSPECIFIED), 0);
                }
                let start = host::qos_self();
                host::update(|h| h.cpu_sets = Want::Slow as u8);
                let slow = host::qos_self();
                host::update(|h| h.affinity = Want::Fast as u8); // fast wins over slow
                let fast = host::qos_self();
                host::update(|h| {
                    h.affinity = Want::Any as u8;
                    h.cpu_sets = Want::Any as u8;
                });
                (start, slow, fast, host::qos_self())
            })
            .join()
            .unwrap()
        };
        let (start, slow, fast, back) = seq(false);
        assert_ne!(start, QOS_UNSPECIFIED);
        assert_eq!(
            (slow, fast, back),
            (QOS_UTILITY, QOS_USER_INTERACTIVE, start)
        );
        assert_eq!(
            seq(true),
            (
                QOS_UNSPECIFIED,
                QOS_UNSPECIFIED,
                QOS_UNSPECIFIED,
                QOS_UNSPECIFIED
            )
        );
    }

    #[test]
    fn hints_on_top_of_priorities() {
        let fast = Some(QOS_USER_INTERACTIVE);
        let slow = Some(QOS_UTILITY);
        assert_eq!(combine(8, None), Some((QOS_DEFAULT, 0)));
        assert_eq!(combine(8, fast), Some((QOS_USER_INITIATED, -2)));
        assert_eq!(combine(10, fast), Some((QOS_USER_INITIATED, 0))); // kept, not lowered
        assert_eq!(combine(13, fast), Some((QOS_USER_INTERACTIVE, -1)));
        assert_eq!(combine(13, slow), Some((QOS_UTILITY, 0)));
        assert_eq!(combine(4, slow), Some((QOS_UTILITY, -3))); // already lower: kept
        assert_eq!(combine(1, slow), Some((QOS_BACKGROUND, 0)));
        assert_eq!(combine(15, fast), None); // TIME_CRITICAL: the server's policy
        let h = Hints {
            affinity: 1,
            cpu_sets: 2,
            eco: true,
            saved: 0x22,
            applied: QOS_USER_INITIATED as u8,
            applied_rel: 15,
            prio: 31,
            epoch: EPOCH_MASK,
            mm: 15,
            tc_short: true,
            adj: -2,
            legacy: true,
            own_sets: true,
            revert_tc: false,
            frame: true,
        };
        assert_eq!(Hints::unpack(h.pack()), h);
        for adj in -2..=2i8 {
            for mm in [0u8, 10, 14, 15] {
                let x = Hints {
                    adj,
                    mm,
                    ..Hints::default()
                };
                assert_eq!(Hints::unpack(x.pack()), x);
            }
        }
        assert_ne!(h.pack() >> 63, 0); // the epoch's top bit stays clear of the set marker
        let e = Hints {
            epoch: 0x12_3456,
            ..Hints::default()
        };
        assert_eq!(Hints::unpack(e.pack()).epoch, 0x12_3456);
        // a 16-bit wrap is no longer a match (review F7)
        assert_ne!(0x1_0005 & EPOCH_MASK, 5);
    }

    /// RENDER-QOS: a presenting thread goes to USER_INITIATED 0 from the normal band or a fast
    /// hint, keeps a higher class, and EcoQoS or a slow hint still wins.
    #[test]
    fn frame_threads_are_lifted_to_user_initiated() {
        let fast = Some(QOS_USER_INTERACTIVE);
        let slow = Some(QOS_UTILITY);
        let ui0 = (QOS_USER_INITIATED, 0);
        assert_eq!(lift_frame(combine(8, None).unwrap(), true, None), ui0);
        assert_eq!(lift_frame(combine(8, fast).unwrap(), true, fast), ui0);
        assert_eq!(lift_frame(combine(3, None).unwrap(), true, None), ui0);
        assert_eq!(lift_frame(combine(9, None).unwrap(), true, None), ui0);
        assert_eq!(
            lift_frame(combine(13, None).unwrap(), true, None),
            (QOS_USER_INTERACTIVE, -1)
        );
        assert_eq!(
            lift_frame(combine(8, slow).unwrap(), true, slow),
            (QOS_UTILITY, 0)
        );
        assert_eq!(
            lift_frame(combine(8, None).unwrap(), false, None),
            (QOS_DEFAULT, 0)
        );
        assert_eq!(frame_want(None, true), Some(QOS_USER_INITIATED));
        assert_eq!(frame_want(None, false), None);
        assert_eq!(frame_want(slow, true), slow);
        assert_eq!(frame_want(fast, true), fast);
        let f = Hints {
            frame: true,
            ..Hints::default()
        };
        assert!(Hints::unpack(f.pack()).frame);
        assert!(!Hints::unpack(Hints::default().pack()).frame);
    }

    /// A thread's priority becomes its class with the hints on top, the class follows later
    /// priority changes, and a thread outside QoS (15 and up: the server's policy) is left alone.
    #[cfg(target_os = "macos")]
    #[test]
    fn host_priorities_become_classes() {
        let t = host::read();
        if !t.hybrid() {
            return;
        }
        std::thread::spawn(|| {
            let q = || {
                let mut c: u32 = 0;
                let mut rel: i32 = 1;
                // SAFETY: the calling thread and two out integers.
                unsafe { pthread_get_qos_class_np(libc::pthread_self(), &mut c, &mut rel) };
                (c, rel)
            };
            host::update(|h| h.prio = 10);
            assert_eq!(q(), (QOS_USER_INITIATED, 0));
            host::update(|h| h.prio = 6);
            assert_eq!(q(), (QOS_DEFAULT, -8));
            host::update(|h| h.cpu_sets = Want::Fast as u8);
            assert_eq!(q(), (QOS_USER_INITIATED, -2));
            host::update(|h| h.prio = 13);
            assert_eq!(q(), (QOS_USER_INTERACTIVE, -1));
            host::update(|h| h.eco = true); // EcoQoS wins over the fast set
            assert_eq!(q(), (QOS_UTILITY, 0));
            host::update(|h| {
                h.eco = false;
                h.cpu_sets = 0;
                h.prio = 8;
            });
            assert_eq!(q(), (QOS_DEFAULT, 0));
            host::update(|h| h.prio = 15); // left to the server: nothing set, nothing claimed
            assert_eq!(host::hints().applied, 0);
            assert_eq!(q(), (QOS_DEFAULT, 0));
        })
        .join()
        .unwrap();
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn pthread_get_qos_class_np(t: libc::pthread_t, class: *mut u32, rel: *mut i32) -> i32;
    }

    /// The CPU-set table is process-wide: its tests run one at a time.
    static SET_TABLE: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A set on another thread concerns only that thread until a query that started
    /// after it sweeps it; a process-wide change concerns every query that started before it.
    #[test]
    fn priority_records_concern_their_thread_only() {
        let (a, b) = (0x7ff0_0001, 0x7ff0_0002);
        let mark = SET_SEQ.load(Ordering::Acquire);
        assert!(others_only(mark, a) && others_only(mark, b));
        assert!(store_rec(&PRIOS, a, 1));
        assert!(!others_only(mark, a), "a's own record");
        assert!(others_only(mark, b), "b takes the epoch with no query");
        // a query of a that started before the store keeps the record
        sweep_sets(&PRIOS, a, mark.wrapping_sub(1), usize::MAX);
        assert!(!others_only(mark, a));
        // one that started after it reflects it: swept
        let after = SET_SEQ.load(Ordering::Acquire);
        sweep_sets(&PRIOS, a, after.wrapping_sub(1), usize::MAX);
        assert!(others_only(after, a));
        // a newer record survives an older query's sweep
        assert!(store_rec(&PRIOS, a, 1));
        sweep_sets(&PRIOS, a, after.wrapping_sub(1), usize::MAX);
        assert!(!others_only(after, a));
        store_rec(&PRIOS, a, 0);
        assert!(others_only(after, a), "exit frees it");
        // a process-wide change: every query that started before it reads again, later ones not
        note_wide();
        assert!(!others_only(after, a) && !others_only(after, b));
        let later = SET_SEQ.load(Ordering::Acquire);
        assert!(others_only(later, a) && others_only(later, b));
    }

    /// T2: a class word as the server publishes it (`first` the first thread's id).
    fn class_word(class: i32, base: i32, first: u32, writes: u32) -> u64 {
        let mut buf = std::vec![0u64; crate::obj::layout::REGIONS_OFF / 8];
        let v = crate::obj::layout::View {
            base: buf.as_mut_ptr().cast(),
            len: crate::obj::layout::REGIONS_OFF,
        };
        for _ in 0..writes.max(1) {
            life::prio_class_put_in(&v, 3, 0x50, class, base, first);
        }
        life::prio_class_get_in(&v, 3, 0x50)
    }

    const FIRST: u32 = 0x24;
    const OTHER: u32 = 0x7400_0030;

    #[test]
    fn self_note_round_trips() {
        let n = SelfNote {
            word: 0xdead_beef,
            epoch: EPOCH_MASK,
            prio: 31,
            expect: true,
            begun: true,
        };
        assert_eq!(SelfNote::unpack(n.pack()), n);
        assert_eq!(SelfNote::unpack(0), SelfNote::default());
        let n = begin_note(THREAD_BASE_PRIORITY, 1, class_word(2, 8, FIRST, 1), 7);
        assert_eq!(SelfNote::unpack(n.pack()), n);
        assert_eq!((n.prio, n.epoch, n.begun), (9, 7, true));
    }

    #[test]
    fn self_set_maps_locally_when_word_unchanged() {
        let w = class_word(2, 8, FIRST, 1);
        for (kind, value, want) in [
            (THREAD_BASE_PRIORITY, 2, 10),
            (THREAD_BASE_PRIORITY, -2, 6),
            (THREAD_BASE_PRIORITY, -15, 1),
            (THREAD_BASE_PRIORITY, 15, 15),
            (THREAD_PRIORITY, 12, 12),
        ] {
            let n = begin_note(kind, value, w, 0);
            assert_eq!(self_decide(n, w, OTHER), Some(want), "{kind} {value}");
        }
        let rt = class_word(4, 24, FIRST, 1);
        let n = begin_note(THREAD_PRIORITY, 20, rt, 0);
        assert_eq!(self_decide(n, rt, OTHER), Some(20));
        // the whole path on a thread of its own: mapped, the note gone, the priority applied
        std::thread::spawn(move || {
            let tid = 0x7400_0104;
            let epoch = PRIO_EPOCH.load(Ordering::Acquire);
            host::set_note(begin_note(THREAD_BASE_PRIORITY, 2, w, epoch).pack());
            // only macOS keeps the note; elsewhere the set always falls back
            let mapped = u32::from(cfg!(target_os = "macos"));
            assert_eq!(self_set_in(LOCAL_ON, tid, w), mapped);
            assert_eq!(host::note(), 0);
            #[cfg(target_os = "macos")]
            assert_eq!(host::hints().prio, 10);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn self_set_falls_back_when_word_moved() {
        let w = class_word(2, 8, FIRST, 1);
        let n = begin_note(THREAD_BASE_PRIORITY, 1, w, 0);
        // the same class again (another write): the generation moved
        assert_eq!(self_decide(n, class_word(2, 8, FIRST, 2), OTHER), None);
        // a class change, a base change, a new first thread
        assert_eq!(self_decide(n, class_word(3, 13, FIRST, 1), OTHER), None);
        assert_eq!(self_decide(n, class_word(2, 9, FIRST, 1), OTHER), None);
        assert_eq!(self_decide(n, class_word(2, 8, 0x28, 1), OTHER), None);
        // no word any more (another pid's, or none), and no note
        assert_eq!(self_decide(n, 0, OTHER), None);
        assert_eq!(self_decide(SelfNote::default(), w, OTHER), None);
        assert_eq!(self_decide(SelfNote { begun: false, ..n }, w, OTHER), None);
        std::thread::spawn(move || {
            host::set_note(n.pack());
            assert_eq!(self_set_in(LOCAL_ON, OTHER, 0), 0);
            assert_eq!(host::note(), 0, "a fallback leaves no note");
            assert_eq!(self_set_in(LOCAL_ON, OTHER, w), 0, "a note is used once");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn self_set_falls_back_for_first_thread() {
        let w = class_word(2, 8, FIRST, 1);
        let n = begin_note(THREAD_BASE_PRIORITY, 1, w, 0);
        assert_eq!(self_decide(n, w, FIRST), None);
        // a thread whose low half equals the first's counts as the first (it asks)
        assert_eq!(self_decide(n, w, 0x1_0000 | FIRST), None);
        assert_eq!(self_decide(n, w, 0x1_0000 | 0x28), Some(9));
        // a word published before the process had threads: first 0
        let w0 = class_word(2, 8, 0, 1);
        assert_eq!(
            self_decide(begin_note(THREAD_BASE_PRIORITY, 1, w0, 0), w0, 0x1_0000),
            None
        );
    }

    #[test]
    fn self_set_falls_back_out_of_range() {
        let w = class_word(2, 8, FIRST, 1);
        for (kind, value) in [
            (THREAD_BASE_PRIORITY, 3),
            (THREAD_BASE_PRIORITY, -3),
            (THREAD_PRIORITY, 0),
            (THREAD_PRIORITY, 16),
            (THREAD_PRIORITY, 32),
            (1, 8),
            (4, 0),
        ] {
            let n = begin_note(kind, value, w, 0);
            assert_eq!(n.prio, 0, "{kind} {value}");
            assert_eq!(self_decide(n, w, OTHER), None);
        }
        // base 14 + 2 is 16 outside the realtime class: the server refuses it
        let w14 = class_word(2, 14, FIRST, 1);
        assert_eq!(
            self_decide(begin_note(THREAD_BASE_PRIORITY, 2, w14, 0), w14, OTHER),
            None
        );
        // an unknown class
        let unknown = class_word(9, 8, FIRST, 1);
        assert_eq!(set_result(THREAD_BASE_PRIORITY, 0, unknown), None);
        assert_eq!(
            self_decide(
                begin_note(THREAD_BASE_PRIORITY, 0, unknown, 0),
                unknown,
                OTHER
            ),
            None
        );
    }

    #[test]
    fn start_maps_locally_folded_running() {
        let w = class_word(2, 8, FIRST, 1);
        assert_eq!(start_decide(true, false, false, 0, w, OTHER), Some(8));
        assert_eq!(
            start_decide(true, false, false, 0, class_word(4, 24, FIRST, 1), OTHER),
            Some(24)
        );
        assert_eq!(
            start_decide(true, false, false, 0, class_word(1, 4, FIRST, 1), OTHER),
            Some(4)
        );
        // a NORMAL process raised to base 20: the server refused the new thread's base
        assert_eq!(
            start_decide(true, false, false, 0, class_word(2, 20, FIRST, 1), OTHER),
            None
        );
        std::thread::spawn(move || {
            let tid = 0x7400_0204;
            assert_eq!(start_in(LOCAL_ON, tid, true, false, false, || w), 1);
            #[cfg(target_os = "macos")]
            assert_eq!(host::hints().prio, 8);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn start_queries_when_suspended_or_unfolded() {
        let w = class_word(2, 8, FIRST, 1);
        assert_eq!(start_decide(true, true, false, 0, w, OTHER), None);
        assert_eq!(start_decide(false, false, false, 0, w, OTHER), None);
        assert_eq!(start_decide(false, true, false, 0, w, OTHER), None);
        assert_eq!(start_decide(true, false, false, 0, w, FIRST), None, "first");
        assert_eq!(
            start_decide(true, false, false, 0, 0, OTHER),
            None,
            "no word"
        );
        std::thread::spawn(move || {
            assert_eq!(start_in(LOCAL_ON, 0x7400_0304, true, true, false, || w), 0);
            assert_eq!(
                start_in(LOCAL_ON, 0x7400_0304, false, false, false, || w),
                0
            );
            assert_eq!(host::hints().prio, 0, "nothing mapped");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn start_queries_with_record() {
        let w = class_word(2, 8, FIRST, 1);
        let tid = 0x7400_0404;
        assert!(store_rec(&PRIOS, tid, 1));
        assert_eq!(
            start_decide(true, false, false, rec_of(&PRIOS, tid), w, tid),
            None
        );
        std::thread::spawn(move || {
            assert_eq!(start_in(LOCAL_ON, tid, true, false, false, || w), 0);
        })
        .join()
        .unwrap();
        assert!(store_rec(&PRIOS, tid, 0));
        assert_eq!(rec_of(&PRIOS, tid), 0);
    }

    #[test]
    fn start_queries_with_poke() {
        let w = class_word(2, 8, FIRST, 1);
        assert_eq!(start_decide(true, false, true, 0, w, OTHER), None);
        std::thread::spawn(move || {
            assert_eq!(start_in(LOCAL_ON, 0x7400_0504, true, false, true, || w), 0);
        })
        .join()
        .unwrap();
    }

    /// Another thread's set landing after the start's record check: the start keeps its record
    /// (no sweep), so the next wait finds the thread stale and queries.
    #[test]
    fn start_record_after_local_map_goes_stale() {
        let w = class_word(2, 8, FIRST, 1);
        let tid = 0x7400_0604;
        std::thread::spawn(move || {
            assert_eq!(start_in(LOCAL_ON, tid, true, false, false, || w), 1);
            // what vmm_pe_prio_other does on the setter's side, after the check
            assert!(store_rec(&PRIOS, tid, 1));
            PRIO_EPOCH.fetch_add(1, Ordering::AcqRel);
            #[cfg(target_os = "macos")]
            assert!(stale(host::hints()));
            assert_eq!(take_epoch(tid), 0, "its own record: it queries");
            // a record stored before the start (the setter's store raced the check) survives too
            assert_eq!(rec_of(&PRIOS, tid), 1);
        })
        .join()
        .unwrap();
        assert!(store_rec(&PRIOS, tid, 0));
    }

    /// Verify mode: the local answer is kept, the query runs and decides, a disagreement counts.
    #[test]
    fn verify_mode_queries_and_compares() {
        let w = class_word(2, 8, FIRST, 1);
        std::thread::spawn(move || {
            let sw = LOCAL_ON | LOCAL_VERIFY;
            host::set_note(begin_note(THREAD_BASE_PRIORITY, 1, w, 0).pack());
            assert_eq!(self_set_in(sw, OTHER, w), 0, "verify queries");
            #[cfg(target_os = "macos")]
            {
                assert!(!verify_query(9), "the server agreed");
                assert_eq!(host::note(), 0);
                assert_eq!(start_in(sw, 0x7400_0704, true, false, false, || w), 0);
                assert!(verify_query(9), "the server said 9, the start 8");
                assert!(!verify_query(9), "compared once");
            }
        })
        .join()
        .unwrap();
    }

    #[test]
    fn local_switches() {
        let cfg = |vars: &'static [(&'static str, &'static str)]| {
            crate::config::Config::from_env(&|k| {
                vars.iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| v.as_bytes())
            })
        };
        assert_eq!(decide_local(&cfg(&[]), true), LOCAL_ON);
        assert_eq!(decide_local(&cfg(&[]), false), 0);
        assert_eq!(
            decide_local(&cfg(&[("VMMATE_NT_OFF", "prio_local")]), true),
            0
        );
        assert_eq!(
            decide_local(&cfg(&[("VMMATE_NT_ON", "prio_verify")]), true),
            LOCAL_ON | LOCAL_VERIFY
        );
        assert_eq!(decide_local(&cfg(&[("VMMATE_NT", "0")]), true), 0);
    }

    /// CPU-set records: store, find, overwrite, free; ids come back ascending; a full table refuses.
    #[test]
    fn cpu_set_records() {
        let _g = SET_TABLE.lock().unwrap_or_else(|e| e.into_inner());
        // tids far from any the other tests use (the table is process-wide)
        assert!(store_sets(0x7000_0004, 0b1010));
        assert_eq!(sets_of(0x7000_0004), 0b1010);
        assert!(store_sets(0x7000_0004, 0b0001));
        assert_eq!(sets_of(0x7000_0004), 0b0001);
        let mut out = [0u32; 4];
        assert!(store_sets(0x7000_0008, 0b1010_0000));
        assert_eq!(ids_of_mask(sets_of(0x7000_0008), out.as_mut_ptr(), 4), 2);
        assert_eq!(&out[..2], &[CPU_SET_ID_BASE + 5, CPU_SET_ID_BASE + 7]);
        assert_eq!(ids_of_mask(0b111, out.as_mut_ptr(), 2), 3); // short: count only
        assert!(store_sets(0x7000_0004, 0));
        assert!(store_sets(0x7000_0008, 0));
        assert_eq!(sets_of(0x7000_0004), 0);
        assert!(!store_sets(0, 1));
        let used = sets_used();
        let base = 0x7100_0000u32;
        let free = SET_SLOTS - used;
        for i in 0..free as u32 {
            assert!(store_sets(base + 4 * (i + 1), 1));
        }
        assert!(!store_sets(base, 1), "full");
        assert!(
            store_sets(base + 4, 7),
            "an update of a recorded tid needs no free slot"
        );
        assert_eq!(sets_of(base + 4), 7);
        for i in 0..free as u32 {
            assert!(store_sets(base + 4 * (i + 1), 0));
        }
        assert_eq!(sets_used(), used);
    }

    /// Concurrent first stores of one tid (review F2): they converge on one record, which a single
    /// clear frees.
    #[test]
    fn cpu_set_records_same_tid_race() {
        let _g = SET_TABLE.lock().unwrap_or_else(|e| e.into_inner());
        let used = sets_used();
        for round in 0..200u64 {
            let tid = 0x7200_0004u32;
            let start = std::sync::Arc::new(std::sync::Barrier::new(8));
            let hs: Vec<_> = (0..8u64)
                .map(|t| {
                    let start = start.clone();
                    std::thread::spawn(move || {
                        start.wait();
                        assert!(store_sets(tid, 1 << t | round << 8));
                    })
                })
                .collect();
            for h in hs {
                h.join().unwrap();
            }
            let m = sets_of(tid);
            assert!(
                m != 0 && (m & 0xff).count_ones() == 1 && m >> 8 == round,
                "{m:#x}"
            );
            assert_eq!(sets_used(), used + 1, "one record per tid");
            assert!(store_sets(tid, 0));
            assert_eq!(sets_of(tid), 0);
            assert_eq!(sets_used(), used);
        }
    }

    /// Stores and clears of distinct tids while slots are freed and reclaimed (review F2): a
    /// reader never sees another tid's mask, and a thread's last store is what it reads back.
    #[test]
    fn cpu_set_records_reclaim_stress() {
        let _g = SET_TABLE.lock().unwrap_or_else(|e| e.into_inner());
        let used = sets_used();
        let hs: Vec<_> = (0..8u64)
            .map(|t| {
                std::thread::spawn(move || {
                    let tid = 0x7300_0000u32 + 4 * (t as u32 + 1);
                    for i in 1..=20_000u64 {
                        let mask = (t + 1) << 40 | i;
                        assert!(store_sets(tid, mask));
                        assert_eq!(sets_of(tid), mask);
                        // a neighbour's record: either none or one of its own masks
                        let other = 0x7300_0000u32 + 4 * ((t as u32 + 1) % 8 + 1);
                        let m = sets_of(other);
                        assert!(m == 0 || m >> 40 == (t + 1) % 8 + 1, "{m:#x}");
                        if i % 3 == 0 {
                            assert!(store_sets(tid, 0));
                            assert_eq!(sets_of(tid), 0);
                        }
                    }
                    assert!(store_sets(tid, 0));
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert_eq!(sets_used(), used, "no slot leaked");
    }

    /// The process default counts only for threads without CPU sets of their own.
    #[test]
    fn process_default_sets() {
        let fast = Want::Fast as u8;
        let slow = Want::Slow as u8;
        let none = Hints::default();
        assert_eq!(decide_with(&none, fast), Some(QOS_USER_INTERACTIVE));
        assert_eq!(decide_with(&none, slow), Some(QOS_UTILITY));
        let own_all = Hints {
            own_sets: true,
            ..Hints::default()
        };
        assert_eq!(decide_with(&own_all, slow), None);
        let own_fast = Hints {
            own_sets: true,
            cpu_sets: fast,
            ..Hints::default()
        };
        assert_eq!(decide_with(&own_fast, slow), Some(QOS_USER_INTERACTIVE));
    }

    /// MC1: affinity and EcoQoS records another thread leaves (newest wins, an own call or the exit
    /// frees them, a full table keeps the call successful), and the process-wide affinity and EcoQoS
    /// under a thread's own hints.
    #[test]
    fn mc1_remote_and_process_hints() {
        let _g = SET_TABLE.lock().unwrap_or_else(|e| e.into_inner());
        assert!(store_rec(&AFFS, 4242, 0xf0));
        assert!(store_rec(&AFFS, 4242, 0xff));
        assert_eq!(rec_of(&AFFS, 4242), 0xff, "the newest mask");
        assert_eq!(rec_of(&AFFS, 4243), 0);
        assert!(store_rec(&AFFS, 4242, 0));
        assert_eq!(rec_of(&AFFS, 4242), 0, "freed");
        assert!(store_rec(&ECOS, 4242, ECO_ON));
        assert!(store_rec(&ECOS, 4242, ECO_OFF));
        assert_eq!(rec_of(&ECOS, 4242), ECO_OFF, "a later 'not throttled' wins");
        assert!(store_rec(&ECOS, 4242, 0));
        // the three tables are separate: a CPU-set record is not an affinity
        assert!(store_sets(4242, 0x0f));
        assert_eq!(rec_of(&AFFS, 4242), 0);
        assert!(store_sets(4242, 0));
        // a full table refuses a new tid, keeps updates of a recorded one
        for tid in 1..=SET_SLOTS as u32 {
            assert!(store_rec(&AFFS, 10_000 + tid, 1));
        }
        assert!(!store_rec(&AFFS, 99_999, 1));
        assert!(store_rec(&AFFS, 10_001, 3));
        for tid in 1..=SET_SLOTS as u32 {
            assert!(store_rec(&AFFS, 10_000 + tid, 0));
        }
        assert_eq!(rec_of(&AFFS, 10_001), 0);

        assert!(eco_of(1, 1) && !eco_of(1, 0) && !eco_of(0, 1) && !eco_of(0, 0));
        let (fast, slow) = (Want::Fast as u8, Want::Slow as u8);
        let none = Hints::default();
        assert_eq!(decide_proc(&none, 0, 0, false), None);
        assert_eq!(
            decide_proc(&none, 0, slow, false),
            None,
            "a slow-only process affinity (SetProcessAffinityMask(1)) never demotes"
        );
        assert_eq!(
            decide_proc(&none, 0, fast, false),
            Some(QOS_USER_INTERACTIVE),
            "a fast-only process affinity still lifts"
        );
        let own_slow = Hints {
            affinity: slow,
            ..Hints::default()
        };
        assert_eq!(
            decide_proc(&own_slow, 0, 0, false),
            None,
            "a thread pinned to CPU 0 (an E core) keeps its class"
        );
        assert_eq!(
            decide_proc(&own_slow, slow, 0, false),
            Some(QOS_UTILITY),
            "slow CPU sets still demote"
        );
        let own_fast = Hints {
            affinity: fast,
            ..Hints::default()
        };
        assert_eq!(
            decide_proc(&own_fast, 0, slow, false),
            Some(QOS_USER_INTERACTIVE),
            "the thread's own wins"
        );
        assert_eq!(
            decide_proc(&own_fast, 0, 0, true),
            Some(QOS_UTILITY),
            "process EcoQoS throttles every thread"
        );
        // the process default CPU sets still count for a thread without sets of its own
        assert_eq!(
            decide_proc(&none, fast, slow, false),
            Some(QOS_USER_INTERACTIVE)
        );
    }

    /// MMCSS on a host thread: a Games boost lifts a NORMAL thread to USER_INTERACTIVE 0 and stays
    /// over its own priority changes; Pro Audio takes the time constraint and keeps it after a
    /// priority change; the revert ends it and the thread follows its priority by precedence.
    #[cfg(target_os = "macos")]
    #[test]
    fn host_mmcss() {
        if !host::read().hybrid() {
            return;
        }
        std::thread::spawn(|| {
            let q = || {
                let mut c: u32 = 0;
                let mut rel: i32 = 1;
                // SAFETY: the calling thread and two out integers.
                unsafe { pthread_get_qos_class_np(libc::pthread_self(), &mut c, &mut rel) };
                (c, rel)
            };
            let tc = || {
                let mut p = [0u32; 4];
                let mut count: u32 = 4;
                let mut get_default: u32 = 0;
                // SAFETY: the calling thread's port and a 4-integer buffer with its count.
                unsafe {
                    thread_policy_get(
                        libc::pthread_mach_thread_np(libc::pthread_self()),
                        2,
                        p.as_mut_ptr() as *mut i32,
                        &mut count,
                        &mut get_default,
                    )
                };
                (get_default == 0, p[0])
            };
            host::update(|h| h.prio = 8);
            assert_eq!(q(), (QOS_DEFAULT, 0));
            host::update(|h| h.mm = 14);
            assert_eq!(q(), (QOS_USER_INTERACTIVE, 0));
            host::update(|h| h.prio = 6); // SetThreadPriority(BELOW_NORMAL): the boost holds
            assert_eq!(q(), (QOS_USER_INTERACTIVE, 0));
            host::update(|h| h.adj = -2);
            assert_eq!(q(), (QOS_USER_INTERACTIVE, -2));
            host::update(|h| {
                h.mm = 0;
                h.adj = 0;
            });
            assert_eq!(q(), (QOS_DEFAULT, -8));
            host::update(|h| {
                h.mm = crate::mmcss::MM_TC;
                h.tc_short = true;
            });
            let (on, period) = tc();
            assert!(on && period > 0, "time constraint set: {period}");
            host::update(|h| h.prio = 10);
            assert!(tc().0, "kept over a priority change");
            host::update(|h| {
                h.mm = 0;
                h.revert_tc = true;
            });
            assert!(!tc().0, "time constraint ended");
            let hh = host::hints();
            assert!(hh.legacy);
            assert_eq!(hh.applied, 10, "precedence for priority 10");
            host::update(|h| h.prio = 15); // the server's
            assert_eq!(host::hints().applied, 0);
        })
        .join()
        .unwrap();
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn thread_policy_get(
            thread: u32,
            flavor: u32,
            info: *mut i32,
            count: *mut u32,
            get_default: *mut u32,
        ) -> i32;
    }

    /// A process without a role takes TASK_DEFAULT_APPLICATION; one with a role keeps it.
    #[cfg(target_os = "macos")]
    #[test]
    fn host_app_role() {
        let before = host::task_role();
        let after = host::ensure_app_role();
        if before == 0 {
            assert_eq!(after, 7);
        } else {
            assert_eq!(after, before);
        }
        assert_eq!(host::ensure_app_role(), after);
    }

    /// cpufeatures is opt-in (`VMMATE_NT_ON=cpufeatures`), and `VMMATE_NT=0` or `VMMATE_NT_TIME=0`
    /// switch it off again; off, the export answers 0 and writes nothing.
    #[test]
    fn cpu_features_switch() {
        let on = |vars: &[(&'static str, &'static [u8])]| {
            let vars = vars.to_vec();
            crate::config::Config::from_env(&move |k| {
                vars.iter().find(|(n, _)| *n == k).map(|(_, v)| *v)
            })
            .opted_in(b"cpufeatures", crate::family::Family::Time)
        };
        assert!(!on(&[]));
        assert!(on(&[("VMMATE_NT_ON", b"pecores,cpufeatures")]));
        assert!(!on(&[
            ("VMMATE_NT_ON", b"cpufeatures"),
            ("VMMATE_NT", b"0")
        ]));
        assert!(!on(&[
            ("VMMATE_NT_ON", b"cpufeatures"),
            ("VMMATE_NT_TIME", b"0")
        ]));
        if crate::config().on.has(b"cpufeatures") {
            return; // the test run has it switched on
        }
        let mut features = [0u8; 64];
        let mut ext = [0u64; 2];
        // SAFETY: a 64-byte and a 2-word buffer.
        let n = unsafe { vmm_cpu_features(features.as_mut_ptr(), 64, ext.as_mut_ptr()) };
        assert_eq!((n, features, ext), (0, [0u8; 64], [0u64; 2]));
    }

    /// The host's sysctls: every Apple Silicon Mac reads as at least an M1, and the export only
    /// adds features (`count` bounds the byte table).
    #[cfg(target_os = "macos")]
    #[test]
    fn host_cpu_features() {
        if host::arm_feature("FEAT_LSE").is_none() {
            return; // an Intel Mac
        }
        let f = vmmate_cputopo::arm::windows_features(host::arm_feature);
        for pf in [
            18, 19, 24, 25, 27, 29, 30, 31, 34, 43, 44, 45, 62, 64, 65, 67,
        ] {
            assert!(f.has(pf), "PF {pf} missing on this host");
        }
        assert!(!f.has(70), "SME is never reported");
        assert_eq!(host::arm_feature("FEAT_NOT_A_REAL_EXTENSION"), None);
    }
}
