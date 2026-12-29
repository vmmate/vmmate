//! Host faults inside the emulator.
//!
//! 1. Alignment faults of ordered accesses: x86 allows any alignment; LDAPUR/STLUR/LDAR/STLR
//!    fault (SIGBUS, DFSC 0x21) when an access crosses a 16-byte boundary (FEAT_LSE2 covers the
//!    rest). Generated code keeps using them, and the handler completes a faulting access as
//!    fenced plain loads/stores and resumes after it.
//! 2. Guest faults (phase 2, [`install_guest_faults`]): a page fault in generated code, or in
//!    an interpreter helper called from it, becomes [`Fault::PageFault`] at the faulting guest
//!    instruction. The handler spills the pinned guest registers from the signal context, maps
//!    the host pc to the guest RIP (per-block instruction-boundary table), records the address
//!    and access kind in the `CpuState`, and resumes at the enter frame's epilogue so
//!    `Jit::run` returns the fault. Before that, the previously installed handler (Wine's) gets
//!    the first try when [`set_chain_first`] is on: it resolves W^X flips, write watches and
//!    stack guard pages and retries; only if it wants to raise an exception does the emulator
//!    take over (the exception is then raised in the guest's x86-64 context by the caller).
//!
//! Faults that are none of these go to the previously installed handler.

use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering, fence};

use super::host::{self, Mc};
use super::{EXIT_FAULT, SharedJit, cache, fault_code};
use crate::interp::Fault;
use crate::state::{CpuState, fault};

static INSTALL: Once = Once::new();
static INSTALL_GUEST: Once = Once::new();
static INSTALL_FP: Once = Once::new();
static mut OLD_BUS: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::uninit();
static mut OLD_SEGV: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::uninit();
static mut OLD_ILL: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::uninit();
static mut OLD_FPE: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::uninit();
/// Our SIGILL/SIGFPE handlers are installed ([`install_fp`]).
static OWN_FP: AtomicBool = AtomicBool::new(false);
static HAVE_SEGV: AtomicBool = AtomicBool::new(false);
static GUEST: AtomicBool = AtomicBool::new(false);
static CHAIN_FIRST: AtomicBool = AtomicBool::new(false);

/// Our SIGBUS handler is installed (and not taken out again by [`install_wine_hook`]).
static OWN_BUS: AtomicBool = AtomicBool::new(false);
/// `VMMATE_X86_SIGCHAIN=1`: our own SIGBUS/SIGSEGV handlers stay in front of Wine's even with
/// Wine's emulator fault hook (the state before K6 slice 3, for A/B: every SIGBUS in a process
/// with a software TSO mode ran `xcopy::recover`, `smc_fault` and the alignment check twice,
/// once in our handler and once in the hook's stage 0).
static KEEP_OWN: AtomicBool = AtomicBool::new(false);

fn install_one(sig: libc::c_int, old: *mut libc::sigaction) {
    // SAFETY: installing a process-wide handler; the previous action is kept for chaining.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(sig, &sa, old);
    }
}

/// SIGBUS handler for misaligned ordered accesses (installed by `Jit::new` for TSO modes).
/// With Wine's emulator fault hook (and no `VMMATE_X86_SIGCHAIN=1`) nothing is installed: the
/// hook's stage 0 sees every SIGBUS first and completes misaligned accesses itself.
pub fn install() {
    INSTALL.call_once(|| {
        if WINE_HOOK.load(Ordering::SeqCst) && !KEEP_OWN.load(Ordering::SeqCst) {
            return;
        }
        install_one(libc::SIGBUS, (&raw mut OLD_BUS).cast());
        OWN_BUS.store(true, Ordering::SeqCst);
    });
}

/// SIGILL/SIGFPE handlers for the FPCR.IDE traps of MXCSR.FTZ alone (jit::fpcr_stub; macOS
/// reports a trapped float exception as SIGILL), installed by `Jit::new`. With Wine's emulator
/// fault hook nothing is installed: Wine's SIGILL/SIGFPE handlers call the hook first.
pub fn install_fp() {
    INSTALL_FP.call_once(|| {
        if WINE_HOOK.load(Ordering::SeqCst) && !KEEP_OWN.load(Ordering::SeqCst) {
            return;
        }
        install_one(libc::SIGILL, (&raw mut OLD_ILL).cast());
        install_one(libc::SIGFPE, (&raw mut OLD_FPE).cast());
        OWN_FP.store(true, Ordering::SeqCst);
    });
}

/// Take our handler for `sig` out again (Wine's hook arrived after it): the previous action
/// comes back if ours is still the installed one (a handler installed after ours keeps chaining
/// to ours, which then passes everything on at once). True if it was taken out.
fn uninstall_one(sig: libc::c_int, old: *const libc::sigaction) -> bool {
    // SAFETY: reading and restoring process-wide actions; `old` was filled by install_one.
    unsafe {
        let mut cur: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, std::ptr::null(), &mut cur);
        if cur.sa_sigaction != handler as *const () as usize {
            return false;
        }
        libc::sigaction(sig, old, std::ptr::null_mut());
        true
    }
}

/// Also turn page faults of guest code into [`Fault::PageFault`] (SIGSEGV and SIGBUS). Call
/// once per process after the host's own handlers (Wine's) are installed.
pub fn install_guest_faults() {
    install();
    init_lock_fatal();
    INSTALL_GUEST.call_once(|| {
        install_one(libc::SIGSEGV, (&raw mut OLD_SEGV).cast());
        HAVE_SEGV.store(true, Ordering::SeqCst);
        GUEST.store(true, Ordering::SeqCst);
        super::smc::enable();
    });
}

/// Signals seen by Wine's emulator hook (stage 0), by signal number (profiling host faults).
pub static HOOK_SIGNALS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];

/// Guest-code faults the host's handler resolved (W^X flips, write watches, guard pages).
pub static HOST_RESOLVED: AtomicU64 = AtomicU64::new(0);
/// Guest-code faults turned into `Fault::PageFault`.
pub static GUEST_FAULTS: AtomicU64 = AtomicU64::new(0);
/// Guest page faults in the first pass of a deferred run after a NaN, resumed at the run's
/// rollback (x86-emulator.md 10.38).
pub static NAN_ROLLBACKS: AtomicU64 = AtomicU64::new(0);
/// Host faults in emulator code while it held the translation lock (never turned into guest
/// faults: resuming the guest would leave the lock held forever, and every other thread of the
/// process, including one in ExitProcess, would wait on it).
pub static LOCKED_FAULTS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn guest_faults_on() -> bool {
    GUEST.load(Ordering::Relaxed)
}

/// Give the previous handler the first try at guest page faults (see the module docs).
pub fn set_chain_first(on: bool) {
    CHAIN_FIRST.store(on, Ordering::SeqCst);
}

// ---- running threads (async-signal-safe registry: thread -> (Jit, CpuState)) ----

/// Registry size (K8b: 512 -> 4096; exitstress children had more than 512 x64 threads alive at once).
/// The arrays are zero-initialised statics: only the pages of slots in use are touched.
const SLOTS: usize = 4096;
/// Largest probe displacement any thread's key was stored at: a thread looks up only its own key,
/// which it stored itself (after raising this), so lookups stop after `MAXPROBE + 1` slots instead
/// of walking a table whose free slots are all tombstones.
static MAXPROBE: AtomicU64 = AtomicU64::new(0);
static TIDS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static JITS: [AtomicPtr<SharedJit>; SLOTS] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; SLOTS];
static CPUS: [AtomicPtr<CpuState>; SLOTS] = [const { AtomicPtr::new(std::ptr::null_mut()) }; SLOTS];
/// Each slot's thread's Mach port (for the on-demand thread dump, profile.rs).
static PORTS: [std::sync::atomic::AtomicU32; SLOTS] =
    [const { std::sync::atomic::AtomicU32::new(0) }; SLOTS];

fn tid() -> u64 {
    // SAFETY: pthread_self is async-signal-safe.
    unsafe { libc::pthread_self() as u64 }
}

fn home(t: u64) -> usize {
    ((t >> 12) ^ (t >> 4)) as usize % SLOTS
}

/// Record that this thread runs `jit` on `cpu` (called by `Jit::run`).
pub(crate) fn note_running(jit: *const SharedJit, cpu: *mut CpuState) {
    let jit = jit as *mut SharedJit;
    // (guest faults, or the float traps of MXCSR.FTZ alone: try_fp_trap)
    if !GUEST.load(Ordering::Relaxed) && !OWN_FP.load(Ordering::Relaxed) {
        return;
    }
    // (registered already: a state runs on its one host thread)
    if let Some(i) = cached_slot(cpu)
        && JITS[i].load(Ordering::Relaxed) == jit
    {
        return;
    }
    let Some(i) = claim_slot(tid()) else {
        // (every slot held by a live thread: this one's guest faults are not routed)
        if FULL.fetch_add(1, Ordering::Relaxed) == 0 {
            const MSG: &[u8] = b"vmmate-x86: fault registry full (4096 running threads)\n";
            // SAFETY: write(2) is async-signal-safe.
            unsafe { libc::write(2, MSG.as_ptr() as *const libc::c_void, MSG.len()) };
        }
        return;
    };
    if JITS[i].load(Ordering::Relaxed) != jit {
        JITS[i].store(jit, Ordering::Release);
    }
    if CPUS[i].load(Ordering::Relaxed) != cpu {
        // K8b: the slot goes back when this host thread ends, also without forget_cpu
        // (TerminateThread, a thread killed at exit: BTCpuThreadTerm never runs)
        SLOT_GUARD.with(|_| {});
        CPUS[i].store(cpu, Ordering::Release);
        // our own thread's port name (no new reference is taken)
        let port = host::thread_port();
        PORTS[i].store(port, Ordering::Release);
    }
    // SAFETY: `cpu` is the running thread's own state (Jit::run's).
    unsafe { (*cpu).fault_slot = i as u32 + 1 };
}

/// The slot [`CpuState::fault_slot`] names when it still holds `cpu` (registered by
/// [`note_running`] on the thread that runs it).
fn cached_slot(cpu: *const CpuState) -> Option<usize> {
    // SAFETY: `cpu` is the calling thread's own live state.
    let i = (unsafe { (*cpu).fault_slot } as usize).checked_sub(1)?;
    (i < SLOTS && std::ptr::eq(CPUS[i].load(Ordering::Acquire), cpu)).then(|| {
        debug_assert_eq!(
            TIDS[i].load(Ordering::Relaxed),
            tid(),
            "a state moved threads"
        );
        i
    })
}

/// A released slot ([`forget_cpu`]): lookups go past it (it is not the end of a probe
/// chain, as an empty one is), and a thread taking a slot reuses it.
const TOMB: u64 = u64::MAX;

/// Slots released ([`forget_cpu`]), and threads that found every slot taken.
pub static RELEASED: AtomicU64 = AtomicU64::new(0);
pub static FULL: AtomicU64 = AtomicU64::new(0);

/// Thread `t`'s slot: its own if it has one in its probe chain, else the chain's first released
/// slot, else the empty one that ends the chain (one thread inserts its own key only, so it is
/// never in two slots).
fn claim_slot(t: u64) -> Option<usize> {
    let h = home(t);
    // (a compare-exchange lost to another thread: look again; bounded by the slot count)
    for _ in 0..SLOTS {
        let mut free = None;
        let mut lost = false;
        for k in 0..SLOTS {
            let i = (h + k) % SLOTS;
            match TIDS[i].load(Ordering::Acquire) {
                x if x == t => return Some(i),
                TOMB => {
                    free.get_or_insert(i);
                }
                0 => {
                    let at = free.unwrap_or(i);
                    let from = if at == i { 0 } else { TOMB };
                    note_probe(h, at);
                    if TIDS[at]
                        .compare_exchange(from, t, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        return Some(at);
                    }
                    lost = true;
                    break;
                }
                _ => {}
            }
        }
        if !lost {
            // no empty slot: the first released one, if any
            let at = free?;
            note_probe(h, at);
            if TIDS[at]
                .compare_exchange(TOMB, t, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(at);
            }
        }
    }
    None
}

/// Raise [`MAXPROBE`] to cover a key stored at `at` for home `h` (before the key is stored).
fn note_probe(h: usize, at: usize) {
    let d = ((at + SLOTS - h) % SLOTS) as u64;
    MAXPROBE.fetch_max(d, Ordering::AcqRel);
}

/// Slots to look at for a key with home `h`.
fn probe_len() -> usize {
    (MAXPROBE.load(Ordering::Acquire) as usize + 1).min(SLOTS)
}

/// Releases the calling thread's slot when its host thread ends (thread-local destructor, run by
/// pthread_exit). Atomics only: it may run from abort_thread inside a signal handler. Like
/// [`forget_cpu`] it waits for running kickers: the guest state may be freed once it returns.
struct SlotGuard;

impl Drop for SlotGuard {
    fn drop(&mut self) {
        if let Some(i) = lookup_slot() {
            release_slot(i);
            wait_kickers();
        }
    }
}

thread_local! {
    static SLOT_GUARD: SlotGuard = const { SlotGuard };
}

/// Kickers inside [`kick_all_running`] (a hazard count: [`forget_cpu`] waits for it to drop to 0
/// before the caller frees the state it unregistered).
static KICKING: AtomicU64 = AtomicU64::new(0);

/// Kick every registered emulated thread out of generated code ([`CpuState::kick`]): each
/// leaves at its next safe point and looks its code up again (a tier-2 region dropped while a
/// thread loops in it: Jit::invalidate_blocks_inner, Jit::replace_cache). Atomics only:
/// async-signal-safe (a write fault's drop runs in the writer's signal handler). A state is
/// not freed while this reads it: forget_cpu waits for the count after unregistering it.
pub(crate) fn kick_all_running() {
    KICKING.fetch_add(1, Ordering::SeqCst);
    // the caller's drop (the table clear or removals) before the pending bytes are read: a
    // kick that finds a request already pending writes nothing, so its CAS gives no
    // release; with the thread's fence after it takes a request (Jit::run), either that
    // thread's lookup sees the drop or this kick sees the byte it cleared
    std::sync::atomic::fence(Ordering::SeqCst);
    for c in &CPUS {
        let c = c.load(Ordering::SeqCst);
        if !c.is_null() {
            // SAFETY: registered, so alive until forget_cpu, which waits for KICKING.
            unsafe { CpuState::kick(c) };
        }
    }
    // the kicks before the caller's later stores (the guest flag that releases a spinning
    // thread), also without hardware TSO: the kick's CAS is Release only
    std::sync::atomic::fence(Ordering::SeqCst);
    KICKING.fetch_sub(1, Ordering::SeqCst);
    #[cfg(feature = "test-hooks")]
    if AFTER_KICK_ARMED.load(Ordering::Relaxed)
        && let Some(f) = AFTER_KICK.take()
    {
        f();
    }
}

/// Some thread armed [`after_next_kick`]: until then [`kick_all_running`] (also in the fault
/// handler) leaves AFTER_KICK untouched, whose first access on a thread registers its
/// destructor.
#[cfg(feature = "test-hooks")]
static AFTER_KICK_ARMED: AtomicBool = AtomicBool::new(false);

#[cfg(feature = "test-hooks")]
thread_local! {
    static AFTER_KICK: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// Test hook: run `f` once on this thread right after its next [`kick_all_running`] kicked,
/// while the kicker still holds what it held (a drop's Jit lock); None takes it back.
#[cfg(feature = "test-hooks")]
pub fn after_next_kick(f: Option<Box<dyn FnOnce()>>) {
    if f.is_some() {
        AFTER_KICK_ARMED.store(true, Ordering::Relaxed);
    }
    AFTER_KICK.set(f);
}

/// Count a kicker as running (on) or done (off), so a test can hold a thread's end
/// ([`forget_cpu`], the slot guard) inside the wait for kickers.
#[cfg(feature = "test-hooks")]
pub fn hold_kickers(on: bool) {
    if on {
        KICKING.fetch_add(1, Ordering::SeqCst);
    } else {
        KICKING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Slot `i`'s thread is gone: clear its state and tombstone it.
fn release_slot(i: usize) {
    CPUS[i].store(std::ptr::null_mut(), Ordering::Release);
    JITS[i].store(std::ptr::null_mut(), Ordering::Release);
    HELPER_RIPS[i].store(0, Ordering::Relaxed);
    HELPER_SMC[i].store(false, Ordering::Relaxed);
    PROFILE_WINDOWS[i].store(0, Ordering::Relaxed);
    FP_WIN[i].store(0, Ordering::Relaxed);
    FP_CNT[i].store(0, Ordering::Relaxed);
    FP_UNTIL[i].store(0, Ordering::Relaxed);
    PORTS[i].store(0, Ordering::Release);
    let t = TIDS[i].load(Ordering::Acquire);
    if t != 0 && t != TOMB {
        TIDS[i].store(TOMB, Ordering::Release);
        RELEASED.fetch_add(1, Ordering::Relaxed);
    }
}

/// Forget `jit` (dropped) in every slot.
pub(crate) fn forget(jit: *const SharedJit) {
    let jit = jit as *mut SharedJit;
    for i in 0..SLOTS {
        if JITS[i].load(Ordering::Acquire) == jit {
            CPUS[i].store(std::ptr::null_mut(), Ordering::Release);
            JITS[i].store(std::ptr::null_mut(), Ordering::Release);
        }
    }
}

/// A kicker that loaded a state before it was unregistered is done with it.
fn wait_kickers() {
    std::sync::atomic::fence(Ordering::SeqCst);
    while KICKING.load(Ordering::SeqCst) != 0 {
        std::hint::spin_loop();
    }
}

/// Guest state `cpu` is about to be freed (its thread ends): no slot may keep it, or a later
/// thread whose pthread_t reuses the dead one's would have its faults routed through freed
/// memory. Its slot is released (a tombstone), so threads that come and go never fill the
/// registry (review J3, 2026-10-27: after 512 threads, new threads' guest faults crashed).
pub fn forget_cpu(cpu: *mut CpuState) {
    crate::mem::forget_running(cpu);
    // the caller's own slot first (xtajit's thread term runs on the ending thread): no walk over
    // all 4096 slots on every thread exit
    if let Some(i) = lookup_slot()
        && CPUS[i]
            .compare_exchange(
                cpu,
                std::ptr::null_mut(),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    {
        release_slot(i);
        wait_kickers();
        return;
    }
    for (i, c) in CPUS.iter().enumerate() {
        if c.compare_exchange(
            cpu,
            std::ptr::null_mut(),
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
        {
            release_slot(i);
        }
    }
    wait_kickers();
}

/// Every emulated thread the fault handler knows: (Mach port, guest state) (the on-demand
/// thread dump; lock-free reads, async-signal-safe).
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "its caller, the dump signal, is macOS-only")
)]
pub(crate) fn for_each_guest_thread(mut f: impl FnMut(u32, *const CpuState)) {
    for i in 0..SLOTS {
        let c = CPUS[i].load(Ordering::Acquire);
        if TIDS[i].load(Ordering::Acquire) != 0 && !c.is_null() {
            f(PORTS[i].load(Ordering::Acquire), c);
        }
    }
}

/// The Jit the calling thread runs (profiler).
pub(crate) fn running_jit() -> Option<*mut SharedJit> {
    lookup().map(|(j, _)| j)
}

/// The guest instruction each registered thread's interpreter helper is executing (0: none):
/// a fault inside the helper reports it ([`redirect_guest_fault`]). Kept by registry slot
/// rather than in a thread-local (the helper's entry paid `_tlv_get_addr` on every call: 6 %
/// of a renderer's samples, 2026-10-21).
static HELPER_RIPS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// The calling thread's registry slot (None: guest faults are off or it is not registered).
fn my_slot() -> Option<usize> {
    if !GUEST.load(Ordering::Relaxed) {
        return None;
    }
    let t = tid();
    let h = home(t);
    for k in 0..probe_len() {
        let i = (h + k) % SLOTS;
        match TIDS[i].load(Ordering::Acquire) {
            0 => return None,
            x if x == t => return Some(i),
            _ => {}
        }
    }
    None
}

/// The interpreter helper starts executing the instruction at `rip` on this thread; returns
/// the slot for [`helper_leave`].
pub(crate) fn helper_enter(cpu: *const CpuState, rip: u64) -> Option<usize> {
    if !GUEST.load(Ordering::Relaxed) {
        return None;
    }
    let i = cached_slot(cpu).or_else(my_slot)?;
    HELPER_RIPS[i].store(rip, Ordering::Relaxed);
    Some(i)
}

/// The helper's instruction ends; true when a write of it to translated code was resolved
/// meanwhile ([`smc_fault`]): the block that called the helper may be stale from here on.
/// (A load, and a store only when set: an atomic swap here cost 6 ns per helper call. The
/// flag is the slot's thread's own, set by its signal handler; every other way out of the
/// helper's window clears it: a helper fault, `forget_cpu`.)
pub(crate) fn helper_leave(slot: Option<usize>) -> bool {
    let Some(i) = slot else { return false };
    HELPER_RIPS[i].store(0, Ordering::Relaxed);
    if HELPER_SMC[i].load(Ordering::Relaxed) {
        HELPER_SMC[i].store(false, Ordering::Relaxed);
        return true;
    }
    false
}

/// Per slot: an smc write fault of the interpreter helper was resolved ([`helper_leave`]).
static HELPER_SMC: [std::sync::atomic::AtomicBool; SLOTS] =
    [const { std::sync::atomic::AtomicBool::new(false) }; SLOTS];

/// Per slot: the tier-2 profile's window, vmm_t2_step's frame (its stack pointer) while a
/// profiled instruction runs in it, else 0 (tier2::window_step). By registry slot rather than
/// in a thread-local: the signal handler asks for whichever thread faulted, and on macOS a
/// thread's first thread-local access makes dyld allocate.
pub(crate) static PROFILE_WINDOWS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// Per slot: the guest fault tier2::recover_profile took in that window: its address, and its
/// ESR with Wine's status for it in the high half (0: none).
pub(crate) static PROFILE_WINDOW_FAULTS: [[AtomicU64; 2]; SLOTS] =
    [const { [AtomicU64::new(0), AtomicU64::new(0)] }; SLOTS];

/// The calling thread's registry slot, for its profile window (async-signal-safe).
pub(crate) fn profile_slot() -> Option<usize> {
    lookup_slot()
}

/// The calling thread's registry slot for `cpu` (O(1) cached slot, falling back to `lookup_slot`).
pub(crate) fn slot_for(cpu: *const CpuState) -> Option<usize> {
    cached_slot(cpu).or_else(lookup_slot)
}

fn lookup() -> Option<(*mut SharedJit, *mut CpuState)> {
    let i = lookup_slot()?;
    let j = JITS[i].load(Ordering::Acquire);
    let c = CPUS[i].load(Ordering::Acquire);
    (!j.is_null() && !c.is_null()).then_some((j, c))
}

/// The calling thread's registry slot, whatever the guest-fault setting ([`my_slot`]).
fn lookup_slot() -> Option<usize> {
    let t = tid();
    let h = home(t);
    for k in 0..probe_len() {
        let i = (h + k) % SLOTS;
        match TIDS[i].load(Ordering::Acquire) {
            0 => return None,
            x if x == t => return Some(i),
            _ => {}
        }
    }
    None
}

/// Is `w` an LSE atomic read-modify-write (LDADD..LDUMIN, SWP and their ST aliases), CAS or
/// CASP? Each writes, so its data abort is a write fault, as an x86 locked RMW's is on Windows,
/// though Apple Silicon reports ESR.WnR = 0 for one on an unmapped page. LDAPR shares the LSE
/// atomic encoding space and only reads.
pub(super) fn atomic_rmw(w: u32) -> bool {
    (w & 0x3f20_0c00 == 0x3820_0000 && (w >> 12) & 0xf != 0b1100)
        || w & 0x3fa0_7c00 == 0x08a0_7c00
        || w & 0xbfa0_7c00 == 0x0820_7c00
}

/// Decoded ordered access: (load?, size, rt, rn, offset).
fn decode(w: u32) -> Option<(bool, u8, u32, u32, i64)> {
    let size = 1u8 << (w >> 30);
    let rt = w & 31;
    let rn = (w >> 5) & 31;
    let imm9 = (((w >> 12) & 0x1ff) as i64) << 55 >> 55;
    match () {
        _ if w & 0x3fe0_0c00 == 0x1940_0000 => Some((true, size, rt, rn, imm9)),
        _ if w & 0x3fe0_0c00 == 0x1900_0000 => Some((false, size, rt, rn, imm9)),
        _ if w & 0x3fff_fc00 == 0x08df_fc00 => Some((true, size, rt, rn, 0)),
        _ if w & 0x3fff_fc00 == 0x089f_fc00 => Some((false, size, rt, rn, 0)),
        _ => None,
    }
}

/// The handler installed before ours, if it is a real handler (not SIG_DFL/SIG_IGN).
unsafe fn old_action(sig: libc::c_int) -> Option<&'static libc::sigaction> {
    // SAFETY: the saved actions are initialized by install_one before this handler can run.
    unsafe {
        let old = if sig == libc::SIGSEGV {
            if !HAVE_SEGV.load(Ordering::Relaxed) {
                return None;
            }
            &*(&raw const OLD_SEGV).cast::<libc::sigaction>()
        } else if sig == libc::SIGILL || sig == libc::SIGFPE {
            if !OWN_FP.load(Ordering::Relaxed) && !WINE_HOOK.load(Ordering::Relaxed) {
                return None;
            }
            if sig == libc::SIGILL {
                &*(&raw const OLD_ILL).cast::<libc::sigaction>()
            } else {
                &*(&raw const OLD_FPE).cast::<libc::sigaction>()
            }
        } else {
            &*(&raw const OLD_BUS).cast::<libc::sigaction>()
        };
        (old.sa_sigaction > 1).then_some(old)
    }
}

unsafe fn call_old(
    old: &libc::sigaction,
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
) {
    // SAFETY: a handler installed by the process for this signal.
    unsafe {
        if old.sa_flags & libc::SA_SIGINFO != 0 {
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                std::mem::transmute(old.sa_sigaction);
            f(sig, info, ctx);
        } else {
            let f: extern "C" fn(libc::c_int) = std::mem::transmute(old.sa_sigaction);
            f(sig);
        }
    }
}

unsafe fn chain(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: see old_action/call_old.
    unsafe {
        match old_action(sig) {
            Some(old) => call_old(old, sig, info, ctx),
            None => {
                libc::signal(sig, libc::SIG_DFL);
            }
        }
    }
}

/// Misaligned ordered accesses that faulted and were back-patched into fenced plain accesses.
pub static BACKPATCHED: AtomicU64 = AtomicU64::new(0);

/// Where the ordered access `acc` ([`decode`]) at `pc` runs instead: a stub doing the same access
/// as a plain LDUR/STUR with a fence (acquire: DMB ISHLD after the load; release: DMB ISH before
/// the store). In this thread's own cache the site is replaced with a branch to it, so it never
/// faults again: one signal per misaligned site instead of one per execution (sqlite's insert
/// loop: 11 s of system time -> none); that stub lives in the cache's patch arena and dies with
/// the next flush. The thread's single-step scratch block, rewritten by every step, keeps its
/// site and has room for one stub behind it. None in a replaced cache or with the arena full.
fn plain_access(
    j: &mut super::Jit,
    pc: usize,
    (load, size, rt, rn, off): (bool, u8, u32, u32, i64),
) -> Option<usize> {
    let szf = size.trailing_zeros() << 30;
    let imm9 = ((off as u32) & 0x1ff) << 12;
    let plain = if load { 0x3840_0000 } else { 0x3800_0000 } | szf | imm9 | rn << 5 | rt;
    const DMB_ISHLD: u32 = 0xd503_39bf;
    const DMB_ISH: u32 = 0xd503_3bbf;
    let step = super::step_scratch_stub(pc);
    let stub = match step {
        Some(s) => s,
        None if j.cache.holds(pc) => j.cache.push_patch(&[0, 0, 0])?,
        None => return None,
    };
    let back = super::a64::b_word(stub + 8, pc + 4);
    let words = if load {
        [plain, DMB_ISHLD, back]
    } else {
        [DMB_ISH, plain, back]
    };
    j.cache.write(stub, &words);
    if step.is_none() {
        j.cache.write(pc, &[super::a64::b_word(pc, stub)]);
        BACKPATCHED.fetch_add(1, Ordering::Relaxed);
    }
    Some(stub)
}

/// Is the fault in `mc` a write that a page's protection refused (a data abort with WnR and a
/// translation, access flag or permission fault status: macOS reports a write to a page made
/// read-only as either)? smc's retry of a write that raced with another thread's resolution
/// relies on it; alignment and external aborts are left out.
unsafe fn write_permission_fault(mc: Mc) -> bool {
    // SAFETY: mc is the signal context of the current thread.
    let esr = unsafe { host::esr(mc) };
    matches!(esr >> 26, 0x24 | 0x25) && esr & (1 << 6) != 0 && (0x04..=0x0f).contains(&(esr & 0x3f))
}

/// Misaligned ordered access in generated code: resume at the same access without the ordering
/// form ([`plain_access`]), or where there is no room for one, leave at its instruction, which
/// the run loop then steps alone. The handler never makes the access itself: a page that
/// refuses it would fault here with the signal blocked, for ever, while the plain access takes
/// an ordinary page fault (self-modifying code, a write watch, a guard page, the guest's access
/// violation). So it goes before [`smc_fault`], which would take this fault for a read. False
/// when the fault is not one.
unsafe fn try_alignment(sig: libc::c_int, mc: Mc) -> bool {
    // SAFETY: mc is the signal context of the current thread; pc is the faulting instruction in
    // generated code (a data abort, so its word was fetched and is readable).
    unsafe {
        let esr = host::esr(mc);
        let ss = &mut (*host::ss(mc));
        let pc = ss.__pc;
        let alignment = esr & 0x3f == 0x21 && matches!(esr >> 26, 0x24 | 0x25);
        if sig != libc::SIGBUS || !alignment || !cache::contains(pc) {
            return false;
        }
        let Some((jit, cpu)) = lookup() else {
            return emulate_alignment(ss);
        };
        // SAFETY: this thread's shared Jit; it is executing generated code, so it does not hold
        // the lock (another thread may: then we wait for it).
        let mut j = (*jit).lock();
        let w = *(pc as *const u32);
        let stub = if w & 0xfc00_0000 == 0x1400_0000 {
            // (back-patched since by another thread's fault at the same access)
            let imm = ((((w & 0x03ff_ffff) << 6) as i32) >> 6) as i64 * 4;
            Some(pc.wrapping_add_signed(imm) as usize)
                .filter(|&t| j.patch_origin(t) == Some(pc as usize))
        } else {
            let Some(acc) = decode(w) else {
                return false;
            };
            plain_access(&mut j, pc as usize, acc)
        };
        if let Some(t) = stub {
            ss.__pc = t as u64;
            return true;
        }
        if decode(w).is_none() || j.access_at(pc as usize, true).is_none() {
            return false;
        }
        drop(j);
        redirect_exit(jit, cpu, mc, super::SMC_STEP, true)
    }
}

/// [`try_alignment`] on a thread that is not registered (no guest faults: tests and examples
/// that own all the memory their code touches): the access is made here.
unsafe fn emulate_alignment(ss: &mut host::Ss) -> bool {
    // SAFETY: as try_alignment; the caller of Jit::run vouches for the guest's memory.
    unsafe {
        let Some((load, size, rt, rn, off)) = decode(*(ss.__pc as *const u32)) else {
            return false;
        };
        let reg = |ss: &host::Ss, r: u32| -> u64 {
            match r {
                0..=28 => ss.__x[r as usize],
                29 => ss.__fp,
                30 => ss.__lr,
                _ => ss.__sp,
            }
        };
        let addr = reg(ss, rn).wrapping_add(off as u64);
        fence(Ordering::SeqCst);
        if load {
            let v = crate::mem::read(addr, size);
            match rt {
                0..=28 => ss.__x[rt as usize] = v,
                29 => ss.__fp = v,
                30 => ss.__lr = v,
                _ => {}
            }
        } else {
            let v = if rt == 31 { 0 } else { reg(ss, rt) };
            crate::mem::write(addr, size, v);
        }
        fence(Ordering::SeqCst);
        ss.__pc += 4;
        true
    }
}

/// [`super::Config::lock_faultsplit`]: split locked operations whose LSE atomic took the
/// alignment fault and went to their helper path ([`try_lock_split`]).
pub static LOCK_SPLIT_FAULTS: AtomicU64 = AtomicU64::new(0);
/// Their sites back-patched to a stub that tests the granule first.
pub static LOCK_SPLIT_PATCHED: AtomicU64 = AtomicU64::new(0);

/// A locked operation of generated code (`Config::lock_faultsplit`) whose LSE atomic crosses a
/// 16-byte granule: LSE2 makes an atomic single-copy atomic only inside one granule, and one
/// across it takes an alignment fault (SIGBUS, DFSC 0x21) before it reads or writes anything.
/// Resume at the operation's split-lock helper path ([`super::Jit::lock_split_at`]: the
/// interpreter's split lock, which stops the other emulated threads for it, as the granule test
/// sent it there before), and back-patch the site ([`lock_split_stub`]), so a site that splits
/// faults once. A page fault of the same operand is the helper's, at the instruction, as before.
/// False when the fault is not one.
unsafe fn try_lock_split(sig: libc::c_int, mc: Mc) -> bool {
    use super::hostatomic as ha;
    // SAFETY: mc is the signal context of the current thread; pc is the faulting instruction in
    // generated code (a data abort, so its word was fetched and is readable).
    unsafe {
        let esr = host::esr(mc);
        let ss = &mut (*host::ss(mc));
        let pc = ss.__pc;
        let alignment = esr & 0x3f == 0x21 && matches!(esr >> 26, 0x24 | 0x25);
        if sig != libc::SIGBUS || !alignment || pc & 3 != 0 || !cache::contains(pc) {
            return false;
        }
        let Some((jit, _)) = lookup() else {
            return false;
        };
        // SAFETY: this thread's shared Jit; it is executing generated code, so it does not hold
        // the lock (another thread may: then we wait for it).
        let mut j = (*jit).lock();
        let w = *(pc as *const u32);
        // (the atomic this thread faulted on, back-patched since by another thread's fault: the
        // stub, whose test sends it to the helper path)
        let stub = (w & 0xfc00_0000 == 0x1400_0000)
            .then(|| {
                let imm = ((((w & 0x03ff_ffff) << 6) as i32) >> 6) as i64 * 4;
                pc.wrapping_add_signed(imm) as usize
            })
            .filter(|&t| j.patch_origin(t + 16) == Some(pc as usize));
        let lse = stub.map_or(w, |t| *((t + 16) as *const u32));
        let Some(i) = ha::decode(lse) else {
            return false;
        };
        let (rs, rt, rn) = match i {
            ha::Insn::Cas { rs, rt, rn, .. } | ha::Insn::Rmw { rs, rt, rn, .. } => (rs, rt, rn),
            ha::Insn::Ordered { .. } => return false,
        };
        let mut r: ha::Regs = [0; 32];
        r[..29].copy_from_slice(&ss.__x);
        (r[29], r[30], r[31]) = (ss.__fp, ss.__lr, ss.__sp);
        let (addr, size, _) = ha::operand(&i, &r);
        if (addr & 15) + size as u64 <= 16 {
            return false;
        }
        if let Some(t) = stub {
            ss.__pc = t as u64;
            return true;
        }
        let Some((slow, scratch)) = j.lock_split_at(pc as usize) else {
            return false;
        };
        ss.__pc = slow as u64;
        LOCK_SPLIT_FAULTS.fetch_add(1, Ordering::Relaxed);
        if scratch != 31 && rn != 31 && ![rs, rt, rn].contains(&scratch) {
            lock_split_stub(&mut j, pc as usize, lse, rn, size, slow, scratch);
        }
        true
    }
}

/// Back-patch a split locked operation's LSE atomic at `pc` (address register `rn`, `size`
/// bytes) into a branch to a stub in the patch arena that tests the granule first, as the code
/// did before `Config::lock_faultsplit`, with `scratch` (dead at the atomic: the test's own
/// register before) and without NZCV: ADD, EOR and TBZ on bit 4, a B to the helper path at
/// `slow`, the atomic, a B back after it. Six words, two of the arena's 12-byte stubs: the
/// second's last word is the B back, so a page fault of the atomic in it maps to its origin
/// ([`super::Jit::patch_origin`], [`super::Jit::insn_at`]). Only for this thread's own cache;
/// the stub dies with the next flush.
fn lock_split_stub(
    j: &mut super::Jit,
    pc: usize,
    lse: u32,
    rn: u32,
    size: u8,
    slow: usize,
    scratch: u32,
) {
    use super::a64::{b_reaches, b_word};
    if !j.cache.holds(pc) || super::in_step_scratch(pc) {
        return;
    }
    let Some(t) = j.cache.push_patch(&[0; 6]) else {
        return;
    };
    if !b_reaches(pc, t) || !b_reaches(t + 12, slow) || !b_reaches(t + 20, pc + 4) {
        return;
    }
    let s = scratch;
    j.cache.write(
        t,
        &[
            0x9100_0000 | (size as u32 - 1) << 10 | rn << 5 | s,
            0xca00_0000 | rn << 16 | s << 5 | s,
            0x3600_0000 | 4 << 19 | 2 << 5 | s,
            b_word(t + 12, slow),
            lse,
            b_word(t + 20, pc + 4),
        ],
    );
    j.cache.write(pc, &[b_word(pc, t)]);
    LOCK_SPLIT_PATCHED.fetch_add(1, Ordering::Relaxed);
}

/// Misaligned atomic or ordered access in native code (not generated code: an ARM64EC API run
/// on a misaligned object of an x64 program, [`super::hostatomic`]): complete it and resume
/// after it. False when the fault is not one, or when a byte of the operand is not on a page it
/// may access (Wine then raises the fault as before).
unsafe fn try_host_atomic(sig: libc::c_int, mc: Mc) -> bool {
    use super::hostatomic as ha;
    // SAFETY: mc is the signal context of the current thread; pc is the faulting instruction (a
    // data abort, so its word was fetched and is readable).
    unsafe {
        let esr = host::esr(mc);
        let ss = &mut (*host::ss(mc));
        let pc = ss.__pc;
        let alignment = esr & 0x3f == 0x21 && matches!(esr >> 26, 0x24 | 0x25);
        if sig != libc::SIGBUS
            || !alignment
            || pc & 3 != 0
            || cache::contains(pc)
            || !ha::ON.load(Ordering::Relaxed)
        {
            return false;
        }
        let Some(i) = ha::decode(*(pc as *const u32)) else {
            return false;
        };
        let mut r: ha::Regs = [0; 32];
        r[..29].copy_from_slice(&ss.__x);
        (r[29], r[30], r[31]) = (ss.__fp, ss.__lr, ss.__sp);
        let (addr, size, write) = ha::operand(&i, &r);
        let want = libc::PROT_READ | if write { libc::PROT_WRITE } else { 0 };
        let ok = |a: u64| super::smc::host_prot(a).is_some_and(|p| p & want == want);
        if !ok(addr) || !ok(addr.wrapping_add(size as u64 - 1)) {
            return false;
        }
        ha::run(&i, &mut r);
        ss.__x.copy_from_slice(&r[..29]);
        (ss.__fp, ss.__lr) = (r[29], r[30]);
        ss.__pc = pc + 4;
        if ha::COMPLETED.load(Ordering::Relaxed) == 1 {
            const MSG: &[u8] =
                b"vmmate-x86: misaligned atomic in native code completed (split lock)\n";
            // SAFETY: write(2) is async-signal-safe.
            libc::write(2, MSG.as_ptr() as *const libc::c_void, MSG.len());
        }
        true
    }
}

/// The enter-frame epilogue of the cache holding `pc` (a replaced cache keeps its own stubs;
/// for a helper fault any cache's epilogue works: the enter frame is the same layout).
fn epilogue_for(j: &super::Jit, pc: usize) -> usize {
    j.epilogue_for(pc)
}

/// Is this a page fault of guest code (generated code, or an interpreter helper it called) on
/// a thread that is inside generated code?
unsafe fn guest_fault_target() -> Option<(*mut SharedJit, *mut CpuState)> {
    if !GUEST.load(Ordering::Relaxed) {
        return None;
    }
    let (jit, cpu) = lookup()?;
    if super::holds_lock_signal() {
        // a fault in translation or lookup (reading guest memory that went away): not the
        // guest's; the host reports it rather than this thread leaving with the lock
        if LOCKED_FAULTS.fetch_add(1, Ordering::Relaxed) == 0 {
            const MSG: &[u8] = b"vmmate-x86: host fault while holding the translation lock\n";
            // SAFETY: write(2) is async-signal-safe.
            unsafe { libc::write(2, MSG.as_ptr() as *const libc::c_void, MSG.len()) };
        }
        return None;
    }
    // SAFETY: registered state of this thread.
    (unsafe { (*cpu).host_sp } != 0).then_some((jit, cpu))
}

/// Turn the fault into `Fault::PageFault` at the guest instruction: spill the pinned guest
/// registers (generated code) and resume at the enter frame's epilogue. Only for a fault in
/// generated code, in the interpreter helper's window ([`helper_enter`]) or in a T1 native
/// function (which declines to its landing pad): anywhere else (Rust code called from
/// generated code, with its own locks and drops) the context edit would skip destructors and
/// leave locks held (review J4, 2026-10-27); false then, and the fault is the host's.
#[must_use]
unsafe fn redirect_guest_fault(
    jit: *mut SharedJit,
    cpu: *mut CpuState,
    mc: Mc,
    kind: Fault,
) -> bool {
    // SAFETY: as redirect_exit.
    unsafe { redirect_exit(jit, cpu, mc, fault_code(kind), kind == Fault::PageFault) }
}

/// [`redirect_guest_fault`] with exit code `code` (a fault code, or [`super::FP_STEP`]);
/// `rollback`: in a deferred run's first pass after a NaN, its rollback instead.
#[must_use]
unsafe fn redirect_exit(
    jit: *mut SharedJit,
    cpu: *mut CpuState,
    mc: Mc,
    code: u64,
    rollback: bool,
) -> bool {
    // SAFETY: this thread's Jit/CpuState and signal context.
    unsafe {
        let esr = host::esr(mc);
        let ss = &mut (*host::ss(mc));
        let pc = ss.__pc;
        let c = &mut *cpu;
        let helper = if cache::contains(pc) {
            0
        } else {
            my_slot().map_or(0, |i| HELPER_RIPS[i].load(Ordering::Relaxed))
        };
        if !cache::contains(pc) && helper == 0 && !(c.bits32 != 0 && c.saved_sp != 0) {
            report_host_fault(pc);
            return false;
        }
        if !super::signals_ready() {
            return false;
        }
        if c.bits32 != 0 && c.saved_sp != 0 && !cache::contains(pc) {
            // a fault in a T1 native function (native.rs): it touched guest memory before
            // committing anything, so it declines from the ncall stub's landing pad and the
            // x86 body faults at its own instruction with a genuine guest context (H3)
            super::native::LANDINGS.fetch_add(1, Ordering::Relaxed);
            ss.__x[super::ST as usize] = cpu as u64;
            let leaf = c.saved_sp & 1 != 0;
            ss.__sp = c.saved_sp & !1;
            ss.__pc = (*jit).lock().ncall_landing(leaf) as u64;
            return true;
        }
        let mut deopt = None;
        if cache::contains(pc) {
            // one hold of the Jit lock for both questions (a fault in generated code)
            let j = (*jit).lock();
            if rollback
                && let Some(stub) = j.nan_rollback_at(pc as usize, {
                    let v = &(*host::ns(mc)).__v;
                    [v[super::translate::NAN_ACC], v[super::translate::NAN_ACC2]]
                })
            {
                // (Config::statemap: the run's state stays in the registers; the second pass
                // faults at its own instruction and applies that one's record)
                if j.insn_at(pc as usize, true)
                    .is_some_and(|(_, st)| st.is_some())
                {
                    super::statemap::note_applied(super::statemap::path::ROLLBACK);
                }
                drop(j);
                // in a deferred run's first pass after a NaN (x86-emulator.md 10.38): its
                // second pass runs from the run's start and faults again with x86's NaN
                // results in the registers
                NAN_ROLLBACKS.fetch_add(1, Ordering::Relaxed);
                ss.__pc = stub as u64;
                return true;
            }
            if code == super::FP_STEP && j.region_at(pc as usize).is_some() {
                // a float trap in a tier-2 region (its entry guard admits masked threads only, so
                // armed enables there are stale): no deopt record for it; try_fp_trap clears
                // the enables and the instruction runs again masked (review of D4, L3)
                return false;
            }
            if j.region_at(pc as usize).is_some() {
                // a tier-2 region (live, or dropped and still running): its access's deopt
                // stub writes tier 1's state at the instruction and exits with the page fault
                // (design 10.1); the context is left as it is
                deopt = j
                    .t2_deopt_at(pc as usize)
                    .filter(|_| code == super::fault_code(Fault::PageFault));
                if deopt.is_none() {
                    region_fault(pc, b"guest fault");
                }
            } else {
                // (a block another thread's write dropped while this thread was still inside:
                // its own instruction too, never the rip the thread last entered at, XS1; an
                // access the alignment back-patch moved into the patch arena: its origin's)
                let at = j.access_at(pc as usize, true);
                let (rip, rec) = (at.map(|a| a.0), at.and_then(|a| a.1).copied());
                let dead_check = j.in_dead_check(pc as usize);
                let moved = j.cfg.statemap && j.patch_origin(pc as usize).is_some();
                let current = (j.cache.base..j.cache.base + j.cache.size).contains(&(pc as usize));
                drop(j);
                if rip.is_none() && code != super::FP_STEP {
                    super::stalescan::note_no_rip(pc, code, current);
                }
                if rip.is_none() && code == super::FP_STEP {
                    // (no guest instruction at this pc, review 2026-10-31: the interpreter
                    // would step at a stale rip; try_fp_trap takes the host path, FPCR.IDE
                    // cleared)
                    return false;
                }
                spill_context(c, mc);
                if dead_check && rec.is_none() {
                    // (fault in a dead-entry block's byte_check on an unmapped given-up page:
                    // clear any torn FOP before returning the fault to Rust)
                    c.flags.op = crate::flags::MATERIALIZED;
                }
                if let Some(rip) = rip {
                    c.rip = rip;
                }
                if let Some(st) = rec {
                    // (Config::statemap: what is not in its tier-1 home at the instruction)
                    super::statemap::apply_state(c, mc, &st);
                    use super::statemap::path;
                    super::statemap::note_applied(if moved {
                        path::ALIGN
                    } else if code == super::FP_STEP {
                        path::FP
                    } else {
                        path::FAULT
                    });
                }
            }
        }
        // else: an interpreter helper faulted; it spilled the state, and rip is the
        // instruction's (interp::exec had already moved it past)
        else {
            if let Some(i) = my_slot() {
                HELPER_RIPS[i].store(0, Ordering::Relaxed);
                // (a write to translated code it made before this fault: the fault exit leaves
                // the block anyway, and a flag left set would end the next helper's block)
                HELPER_SMC[i].store(false, Ordering::Relaxed);
            }
            c.rip = helper;
        }
        // i386 (32-bit code): an address computed past 4 GB in generated code (mem_addr32) is
        // the guest's wrapped one
        c.fault_addr = if c.bits32 == 1 {
            host::far(mc) & 0xffff_ffff
        } else {
            host::far(mc)
        };
        c.fault_info = match esr >> 26 {
            0x20 | 0x21 => fault::EXEC,
            0x24 | 0x25 if esr & (1 << 6) != 0 || atomic_rmw(*(pc as *const u32)) => fault::WRITE,
            _ => 0,
        };
        if code != super::FP_STEP {
            GUEST_FAULTS.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(stub) = deopt {
            super::tier2::DEOPTS.fetch_add(1, Ordering::Relaxed);
            ss.__pc = stub as u64;
            return true;
        }
        ss.__x[0] = code << 2 | EXIT_FAULT;
        ss.__x[super::ST as usize] = cpu as u64;
        ss.__sp = c.host_sp;
        ss.__pc = epilogue_for(&(*jit).lock(), pc as usize) as u64;
        true
    }
}

/// Trapped float exceptions (FPCR.IDE under MXCSR.FTZ alone, jit::fpcr_stub) in generated
/// code: their instruction re-run by the interpreter.
pub static FP_TRAPS: AtomicU64 = AtomicU64::new(0);
/// Such traps elsewhere (native code called from generated code, an emulator helper, a signal
/// handler running under the interrupted FPCR) or at a host pc of generated code with no guest
/// instruction: FPCR.IDE cleared in that context.
pub static FP_TRAPS_HOST: AtomicU64 = AtomicU64::new(0);
/// Trap storms throttled ([`fp_trap_rate`]): a thread trapped more than [`FP_TRAP_BURST`]
/// times within a millisecond and runs under plain FPCR.FZ for [`FP_THROTTLE_MS`].
pub static FP_THROTTLES: AtomicU64 = AtomicU64::new(0);
/// Denormal-input traps per thread and millisecond above which it is throttled (one trap and
/// its interpreted instruction cost ~5 us: 64 per ms bound the overhead near 30 %).
pub const FP_TRAP_BURST: u64 = 64;
/// How long a throttled thread runs under plain FPCR.FZ (FTZ|DAZ's flushing, the
/// approximation before the trap existed) before its traps are armed again. (An LDMXCSR does
/// not end it early: that would cost a store per translated LDMXCSR, and code that reloads
/// MXCSR in its loop would defeat the throttle; the throttle matters only while MXCSR has FTZ
/// alone, jit::fpcr_stub, so a mode change ends its effect at once.)
pub const FP_THROTTLE_MS: u64 = 100;

/// ESR class of a trapped float exception; ISS.IDF (input denormal) and FPCR.IDE.
const EC_FP_TRAP: u32 = 0x2c;
const ISS_IDF: u32 = 1 << 7;
const ISS_TFV: u32 = 1 << 23;
const FPCR_IDE: u32 = 1 << 15;
/// The enables only `Config::fp_exceptions`'s hardware path arms ([`crate::fpx::Mode::Hw`]).
const FPCR_HW: u32 = crate::fpx::FPCR_IOE | crate::fpx::FPCR_DZE | crate::fpx::FPCR_OFE;

/// What [`try_fp_trap`] does with a float trap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FpTrap {
    /// Not ours: the previous handler takes it.
    Pass,
    /// Leave generated code at the instruction's start for the interpreter ([`super::FP_STEP`]).
    Step,
    /// Run the operation again under this FPCR (our enables cleared).
    Clear(u32),
}

/// The decision of [`try_fp_trap`] for a trap with syndrome `esr` under `fpcr`, at a pc in
/// generated code or not (`in_code`), on a thread running guest code with this MXCSR and
/// [`CpuState::fpx`] (`guest`; None: a native thread). Ours are ESR class 0x2C traps of two
/// kinds:
/// - an input denormal (ISS.TFV and ISS.IDF) under the IDE of MXCSR.FTZ alone (or FTZ with DAZ
///   where FPCR.FZ is inert, jit::fz_inert): in generated code always, elsewhere only on a
///   guest thread with such an MXCSR and IDE its only enable;
/// - on a thread whose switch is `fpx::Switch::On`, any trap while FPCR holds an enable of
///   the hardware path (IOE, DZE, OFE), whatever ISS says (its flag bits are valid only with
///   TFV, and a spurious trap only hands the instruction to the interpreter, which decides
///   exactly): in generated code it leaves, elsewhere (native code, a helper or a handler that
///   inherited the guest's FPCR) the enables are cleared, as Windows clears them for ARM64EC
///   code. With the switch off such a trap is not ours.
fn fp_trap_action(esr: u32, fpcr: u32, in_code: bool, guest: Option<(u32, u8)>) -> FpTrap {
    if esr >> 26 != EC_FP_TRAP {
        return FpTrap::Pass;
    }
    if fpcr & FPCR_HW != 0
        && let Some((_, fpx)) = guest
        && fpx == crate::fpx::Switch::On as u8
    {
        return if in_code {
            FpTrap::Step
        } else {
            FpTrap::Clear(fpcr & !FPCR_HW)
        };
    }
    if esr & ISS_TFV == 0 || esr & ISS_IDF == 0 {
        return FpTrap::Pass;
    }
    match (in_code, guest) {
        (true, _) => FpTrap::Step,
        (false, Some((m, _)))
            if fpcr & super::FPCR_TRAPS as u32 == FPCR_IDE && super::mxcsr_ide_armed(m) =>
        {
            FpTrap::Clear(fpcr & !FPCR_IDE)
        }
        _ => FpTrap::Pass,
    }
}

/// Per slot: the current trap-counting window's start (counter ticks), the traps in it, and the
/// end of the slot's thread's throttle ([`fp_trap_rate`]).
static FP_WIN: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static FP_CNT: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static FP_UNTIL: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

/// Trap storms are throttled ([`fp_trap_rate`]; on by default).
static FP_THROTTLE_ON: AtomicBool = AtomicBool::new(true);

/// Turn the throttle of FTZ-alone trap storms on or off (tests comparing generated code with
/// the interpreter bit for bit: a throttled thread computes under plain FPCR.FZ).
pub fn set_fp_throttle(on: bool) {
    FP_THROTTLE_ON.store(on, Ordering::Relaxed);
}

/// Counter ticks per millisecond (CNTFRQ_EL0 / 1000; 24,000 on Apple silicon).
fn ticks_per_ms() -> u64 {
    let f: u64;
    // SAFETY: reading the counter frequency (EL0 access is enabled on macOS); no side effects.
    unsafe { std::arch::asm!("mrs {f}, cntfrq_el0", f = out(reg) f, options(nomem, nostack)) };
    (f / 1000).max(1)
}

/// Count a trap of slot `i`'s thread (signal context; lock-free): past [`FP_TRAP_BURST`] in a
/// millisecond its state's [`crate::state::PENDING_FP_THROTTLE`] byte is set, and jit::fpcr_stub
/// leaves FPCR.IDE out (MXCSR.FTZ alone runs under plain FZ) until [`fp_throttle_check`] ends it.
fn fp_trap_rate(i: usize, cpu: *mut CpuState) {
    if !FP_THROTTLE_ON.load(Ordering::Relaxed) {
        return;
    }
    let now = crate::interp::rdtsc();
    let ms = ticks_per_ms();
    let n = if now.wrapping_sub(FP_WIN[i].load(Ordering::Relaxed)) > ms {
        FP_WIN[i].store(now, Ordering::Relaxed);
        1
    } else {
        FP_CNT[i].load(Ordering::Relaxed) + 1
    };
    if n > FP_TRAP_BURST {
        FP_CNT[i].store(0, Ordering::Relaxed);
        FP_UNTIL[i].store(now + FP_THROTTLE_MS * ms, Ordering::Relaxed);
        FP_THROTTLES.fetch_add(1, Ordering::Relaxed);
        // SAFETY: this thread's own state (registered by note_running)
        unsafe { (*cpu).set_pending_byte(crate::state::PENDING_FP_THROTTLE, 1) };
    } else {
        FP_CNT[i].store(n, Ordering::Relaxed);
    }
}

/// Called by the run loop while `cpu`'s throttle byte is set: ends the throttle once its time is
/// up (the next entry into generated code arms FPCR.IDE again, jit::fpcr_stub). A thread that
/// stays inside generated code keeps running throttled until it next leaves it.
pub(crate) fn fp_throttle_check(cpu: &mut CpuState) {
    let until = cached_slot(cpu)
        .or_else(lookup_slot)
        .map_or(0, |i| FP_UNTIL[i].load(Ordering::Relaxed));
    if crate::interp::rdtsc() >= until {
        cpu.set_pending_byte(crate::state::PENDING_FP_THROTTLE, 0);
    }
}

/// A trapped float exception (ESR class 0x2C) that is ours ([`fp_trap_action`]): an input
/// denormal under the IDE of MXCSR.FTZ alone, or any trap under the hardware path's enables
/// (`Config::fp_exceptions`). Every other float trap (a native thread unmasking exceptions
/// with _controlfp, Wine) goes on to the previous handler (false).
///
/// In generated code of a thread running guest code: the thread leaves at the instruction's
/// start ([`super::FP_STEP`]; nothing of an x86 instruction is written before its last float
/// operation that can trap, translate.rs and avx.rs `lanes` and `fp_packed`, so it restarts as
/// at a faulting access) and the run loop interprets it; a trap storm throttles the thread
/// ([`fp_trap_rate`]). Anywhere else (an emulator helper, native code reached without the ncall
/// stubs' FPCR reset, a signal handler running under the interrupted FPCR) FPCR.IDE alone is
/// cleared in the context and the operation runs again (under FPCR.FZ: FTZ|DAZ's flushing)
/// until generated code next sets FPCR.
///
/// # Safety
/// The signal context of the current thread.
unsafe fn try_fp_trap(sig: libc::c_int, mc: Mc) -> bool {
    if sig != libc::SIGILL && sig != libc::SIGFPE {
        return false;
    }
    // SAFETY: the current thread's signal context (this fn's contract).
    unsafe {
        let esr = host::esr(mc);
        if esr >> 26 != EC_FP_TRAP {
            return false;
        }
        let pc = (*host::ss(mc)).__pc;
        let fpcr = (*host::ns(mc)).__fpcr;
        let in_code = cache::contains(pc);
        let guest = lookup().map(|(_, c)| ((*c).mxcsr, (*c).fpx));
        let clear = match fp_trap_action(esr, fpcr, in_code, guest) {
            FpTrap::Pass => return false,
            FpTrap::Clear(f) => f,
            FpTrap::Step => fpcr & !(FPCR_IDE | FPCR_HW),
        };
        if in_code && let Some(i) = lookup_slot() {
            let jit = JITS[i].load(Ordering::Acquire);
            let cpu = CPUS[i].load(Ordering::Acquire);
            if !jit.is_null()
                && !cpu.is_null()
                && !super::holds_lock_signal()
                && (*cpu).host_sp != 0
                && redirect_exit(jit, cpu, mc, super::FP_STEP, true)
            {
                FP_TRAPS.fetch_add(1, Ordering::Relaxed);
                fp_trap_rate(i, cpu);
                return true;
            }
        }
        (*host::ns(mc)).__fpcr = clear;
        FP_TRAPS_HOST.fetch_add(1, Ordering::Relaxed);
        true
    }
}

/// The guest registers generated code keeps in host registers, from the signal context into
/// the state (the YMM upper halves and x87 state are in memory at every faulting access).
///
/// # Safety
/// A signal context of a thread in generated code.
unsafe fn spill_context(c: &mut CpuState, mc: Mc) {
    // SAFETY: as this function.
    unsafe {
        let ss = &(*host::ss(mc));
        for k in 0..16 {
            c.gpr[k] = match super::GP[k] {
                29 => ss.__fp,
                r => ss.__x[r as usize],
            };
        }
        c.flags.op = ss.__x[super::FOP as usize];
        c.flags.res = ss.__x[super::FRES as usize];
        c.flags.src1 = ss.__x[super::FS1 as usize];
        c.flags.src2 = ss.__x[super::FS2 as usize];
        for k in 0..16 {
            let v = (*host::ns(mc)).__v[k];
            c.xmm[k] = [v as u64, (v >> 64) as u64];
        }
    }
}

/// Store faults that dropped the running block's own translation (resolved by the instruction
/// run alone, [`smc_fault`]).
pub static SMC_SELF_WRITES: AtomicU64 = AtomicU64::new(0);

/// Writes to tracked code from a run's first pass, sent out through the run's stub to write
/// again from the per-op code ([`smc_fault`]): x87 runs, and SSE deferred runs, whose
/// rollbacks share the run table (`rollback_for`).
pub static X87_SMC_DEOPTS: AtomicU64 = AtomicU64::new(0);

/// A SIGSEGV/SIGBUS at `addr` that may be a write to translated code (smc). Resolved there:
/// true, the access is retried. When the write dropped the translation of the block that is
/// running (code that patches itself, a later instruction of its own block: packers, DRM,
/// hot-patch stubs), the rest of that block is stale: the thread leaves generated code at
/// the writing instruction instead (its state restartable there, as at any faulting access),
/// and the run loop executes that instruction alone before translating again (review J1,
/// 2026-10-27; before, the stale block ran on).
///
/// # Safety
/// The faulting thread's signal context.
unsafe fn smc_fault(mc: Mc, addr: u64, write: bool) -> bool {
    // SAFETY: as this function.
    unsafe {
        let pc = (*host::ss(mc)).__pc;
        // the block running here and its instruction, and the tier-2 region its code is in (live
        // or dropped), looked at before a resolve drops it (a thread in generated code holds no
        // lock)
        let running = if write && cache::contains(pc) && !super::holds_lock_signal() {
            match lookup() {
                Some((jit, cpu)) if (*cpu).host_sp != 0 => {
                    let j = (*jit).lock();
                    // (a write to tracked code from an x87 run's pass, whose x87 state is in
                    // its registers: out through the run's stub before anything is resolved,
                    // so the per-op code writes again and takes this path at its own
                    // instruction)
                    if super::smc::tracked(addr)
                        && let Some(stub) = j.nan_rollback_at(pc as usize, {
                            let v = &(*host::ns(mc)).__v;
                            [v[super::translate::NAN_ACC], v[super::translate::NAN_ACC2]]
                        })
                    {
                        drop(j);
                        X87_SMC_DEOPTS.fetch_add(1, Ordering::Relaxed);
                        (*host::ss(mc)).__pc = stub as u64;
                        return true;
                    }
                    let region = j.region_at(pc as usize);
                    // (an access moved into the patch arena: its origin's instruction)
                    match j.access_at(pc as usize, false) {
                        None if region.is_none() => None,
                        at => Some((
                            jit,
                            cpu,
                            at.map(|a| a.0),
                            at.and_then(|a| a.1).copied(),
                            region,
                        )),
                    }
                }
                _ => None,
            }
        } else {
            None
        };
        // (the interpreter helper's window: its instruction writes to translated code)
        let helper = if write && !cache::contains(pc) {
            my_slot().filter(|&i| HELPER_RIPS[i].load(Ordering::Relaxed) != 0)
        } else {
            None
        };
        if !super::smc::on_fault_access(addr, write) {
            return false;
        }
        if let Some(i) = helper {
            // the block that called the helper may be the one written: it is left after the
            // instruction (helper_interp, `SMC_RESUME`)
            HELPER_SMC[i].store(true, Ordering::Relaxed);
        }
        if let Some((jit, cpu, rip, rec, region)) = running
            && (*jit).lock().access_at(pc as usize, false).is_none()
        {
            if let Some((lo, end)) = region {
                // a region this write dropped, or one dropped before it (by another thread)
                // that this thread still loops in, written in a page of its own code (still
                // write-protected: a cache replace leaves them so): out through the store's
                // deopt stub, which writes tier 1's state at the store and runs it again there
                // alone (design 10.1)
                let ps = super::smc::page_size();
                let page = addr & !(ps - 1);
                if rip.is_some() || (page < end && page + ps > lo) {
                    match (*jit).lock().t2_deopt_at(pc as usize) {
                        Some(stub) => {
                            super::tier2::SMC_DEOPTS.fetch_add(1, Ordering::Relaxed);
                            (*host::ss(mc)).__pc = stub as u64 + 8;
                        }
                        None => region_fault(pc, b"write to its own code"),
                    }
                }
            } else if let Some(rip) = rip {
                SMC_SELF_WRITES.fetch_add(1, Ordering::Relaxed);
                let c = &mut *cpu;
                spill_context(c, mc);
                c.rip = rip;
                if let Some(st) = rec {
                    // (Config::statemap: the store's instruction's record)
                    super::statemap::apply_state(c, mc, &st);
                    super::statemap::note_applied(super::statemap::path::SMC);
                }
                let ss = &mut (*host::ss(mc));
                ss.__x[0] = super::SMC_STEP << 2 | EXIT_FAULT;
                ss.__x[super::ST as usize] = cpu as u64;
                ss.__sp = c.host_sp;
                ss.__pc = epilogue_for(&(*jit).lock(), pc as usize) as u64;
            }
        }
        true
    }
}

/// A fault in a tier-2 region at a host pc with no deopt record (jit::tier2; every guest memory
/// access has one, so a translation bug, or a fault kind other than a page fault): there is no
/// tier-1 state to resume from (RSP is x15 plus the region's offset, flags may be in a record
/// outside FOP..FS2, an SSE run's XMM registers are from its start), so one line on stderr and
/// abort (async-signal-safe).
fn region_fault(pc: u64, what: &[u8]) -> ! {
    const PRE: &[u8] = b"vmmate-x86: ";
    const MID: &[u8] = b" in a tier-2 region at pc 0x";
    const POST: &[u8] = b": no deopt record there, unset VMMATE_X86_TIER2\n";
    let mut b = [0u8; 160];
    let mut n = 0;
    for part in [PRE, &what[..what.len().min(32)], MID] {
        b[n..n + part.len()].copy_from_slice(part);
        n += part.len();
    }
    for k in 0..16 {
        let d = (pc >> (60 - 4 * k)) & 15;
        b[n + k] = b"0123456789abcdef"[d as usize];
    }
    n += 16;
    b[n..n + POST.len()].copy_from_slice(POST);
    // SAFETY: write(2) and abort(3) are async-signal-safe.
    unsafe {
        libc::write(2, b.as_ptr() as *const libc::c_void, n + POST.len());
        libc::abort()
    }
}

/// `VMMATE_X86_LOCK_FATAL=0`: disable ending the process on a fatal host signal while
/// holding the translation lock (read once at installation, never in the handler; default on).
static LOCK_FATAL: AtomicBool = AtomicBool::new(true);

/// Read `VMMATE_X86_LOCK_FATAL` once at handler/hook installation (never in a signal handler).
pub fn init_lock_fatal() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        LOCK_FATAL.store(
            std::env::var("VMMATE_X86_LOCK_FATAL").as_deref() != Ok("0"),
            Ordering::Relaxed,
        );
    });
}

fn push_bytes(buf: &mut [u8], pos: &mut usize, bytes: &[u8]) {
    let take = bytes.len().min(buf.len().saturating_sub(*pos));
    buf[*pos..*pos + take].copy_from_slice(&bytes[..take]);
    *pos += take;
}

fn push_dec(buf: &mut [u8], pos: &mut usize, v: i64) {
    if v < 0 {
        push_bytes(buf, pos, b"-");
    }
    let mut u = v.unsigned_abs();
    let mut tmp = [0u8; 20];
    let mut i = tmp.len();
    loop {
        i -= 1;
        tmp[i] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 {
            break;
        }
    }
    push_bytes(buf, pos, &tmp[i..]);
}

fn push_hex(buf: &mut [u8], pos: &mut usize, v: u64) {
    let mut tmp = [0u8; 16];
    let digits = if v == 0 {
        1
    } else {
        (67 - v.leading_zeros() as usize) / 4
    };
    for (i, slot) in tmp[..digits].iter_mut().enumerate() {
        let d = (v >> (4 * (digits - 1 - i))) & 15;
        *slot = b"0123456789abcdef"[d as usize];
    }
    push_bytes(buf, pos, &tmp[..digits]);
}

/// If this thread holds the translation lock (excluding [`super::DeferSignals`] alone) and
/// `VMMATE_X86_LOCK_FATAL` is not `0`, log one line with a single `write(2)` from a stack buffer,
/// reset `SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGTRAP` and `SIGABRT` to `SIG_DFL`, call
/// `libc::raise(sig)`, and return `true`.
///
/// The caller then returns from the signal handler without changing the context, so a synchronous
/// fault happens again under the default action and the kernel's crash report has the real place;
/// `abort()` itself raises `SIGABRT` again with the default action. Calling `libc::raise(sig)`
/// after setting `SIG_DFL` also covers signals that returning would not raise again (sent by
/// `pthread_kill` or `kill`, where `si_code` / `si_pid` are not reliable on macOS): `sig` is
/// either blocked during the handler and delivered on return or delivered at once, and both end
/// the process.
pub fn fatal_with_lock(sig: libc::c_int, pc: u64, lr: u64) -> bool {
    if !LOCK_FATAL.load(Ordering::Relaxed) || !super::holds_translation_lock() {
        return false;
    }
    let mut buf = [0u8; 160];
    let mut len = 0;
    push_bytes(&mut buf, &mut len, b"vmmate-x86: signal ");
    push_dec(&mut buf, &mut len, sig as i64);
    push_bytes(&mut buf, &mut len, b" pc 0x");
    push_hex(&mut buf, &mut len, pc);
    push_bytes(&mut buf, &mut len, b" lr 0x");
    push_hex(&mut buf, &mut len, lr);
    push_bytes(
        &mut buf,
        &mut len,
        b" while holding the translation lock: ending the process\n",
    );
    // SAFETY: `write(2)`, `sigaction(2)` and `raise(3)` are async-signal-safe; `buf` is a valid
    // stack buffer of length `len`.
    unsafe {
        let _ = libc::write(2, buf.as_ptr().cast(), len);
        for s in [
            libc::SIGSEGV,
            libc::SIGBUS,
            libc::SIGILL,
            libc::SIGTRAP,
            libc::SIGABRT,
        ] {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(s, &sa, std::ptr::null_mut());
        }
        libc::raise(sig);
    }
    true
}

/// Host faults on a guest thread outside generated code and the interpreter helper's window
/// (left to the host's handler: a crash with its report, not a guest exception).
pub static HOST_CODE_FAULTS: AtomicU64 = AtomicU64::new(0);

/// One line on stderr for [`HOST_CODE_FAULTS`] (async-signal-safe: write(2) of a stack buffer).
fn report_host_fault(pc: u64) {
    // (once: the host's handler that follows ends the process, but a host handler that
    // resolves the fault would otherwise print it at every repeat)
    if HOST_CODE_FAULTS.fetch_add(1, Ordering::Relaxed) != 0 {
        return;
    }
    const PRE: &[u8] = b"vmmate-x86: host fault in emulator code at pc 0x";
    const POST: &[u8] = b", not a guest fault\n";
    let mut b = [0u8; 128];
    b[..PRE.len()].copy_from_slice(PRE);
    for k in 0..16 {
        let d = (pc >> (60 - 4 * k)) & 15;
        b[PRE.len() + k] = b"0123456789abcdef"[d as usize];
    }
    let n = PRE.len() + 16;
    b[n..n + POST.len()].copy_from_slice(POST);
    // SAFETY: write(2) is async-signal-safe.
    unsafe { libc::write(2, b.as_ptr() as *const libc::c_void, n + POST.len()) };
}

extern "C" fn handler(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    crate::fpx::clear_trap_enables();
    // SAFETY: called by the kernel with a valid ucontext for this thread.
    unsafe {
        // Wine's hook sees this fault first anyway (its stage 0 does everything below): our
        // handler is only still here when another one was installed after it (K6 slice 3).
        // Entered before SignalGuard: chaining to a handler that leaves by siglongjmp must
        // never leave in_handler non-zero on this thread.
        if WINE_HOOK.load(Ordering::Relaxed) && !KEEP_OWN.load(Ordering::Relaxed) {
            chain(sig, info, ctx);
            return;
        }
        let mut sig_guard = Some(super::SignalGuard::enter());
        let mc = host::from_ctx(ctx, info);
        if try_fp_trap(sig, mc) {
            return;
        }
        if sig == libc::SIGILL || sig == libc::SIGFPE {
            drop(sig_guard);
            chain(sig, info, ctx);
            return;
        }
        // first: a fault in the translator's guest-code copy (before smc, which takes the
        // translation lock the faulting thread may hold)
        if (sig == libc::SIGSEGV || sig == libc::SIGBUS) && super::xcopy::recover(mc) {
            return;
        }
        // (Config::ring_fault: a ring push past the ring's bottom)
        if (sig == libc::SIGSEGV || sig == libc::SIGBUS)
            && super::ring_wrap_fault(mc, host::si_addr(info) as usize)
        {
            return;
        }
        if try_alignment(sig, mc) {
            return;
        }
        if (sig == libc::SIGSEGV || sig == libc::SIGBUS)
            && smc_fault(mc, host::si_addr(info), write_permission_fault(mc))
        {
            return;
        }
        // a provider store's fault after smc, as under Wine (whose stage 1 takes it otherwise)
        if (sig == libc::SIGSEGV || sig == libc::SIGBUS)
            && !WINE_HOOK.load(Ordering::Relaxed)
            && super::xcopy::recover_store(mc)
        {
            return;
        }
        if try_lock_split(sig, mc) || try_host_atomic(sig, mc) {
            return;
        }
        // With Wine's hook, Wine resolves write watches, guard pages and W^X flips first and
        // hands us the rest at its UNRESOLVED stage (macOS reports some protection faults as
        // SIGBUS: taking them here skipped Wine and broke MEM_WRITE_WATCH under the emulator).
        if WINE_HOOK.load(Ordering::Relaxed) {
            drop(sig_guard);
            chain(sig, info, ctx);
            return;
        }
        if let Some((jit, cpu)) = guest_fault_target() {
            if CHAIN_FIRST.load(Ordering::Relaxed)
                && let Some(old) = old_action(sig)
            {
                // The host (Wine) may resolve it (W^X flip, write watch, guard page): it then
                // retries with the context unchanged. If it redirects to its exception path,
                // undo that and raise the fault in the guest's own context instead.
                let saved_ss = *host::ss(mc);
                let saved_ns = *host::ns(mc);
                // Drop the guard before calling the previous handler: if it leaves by
                // siglongjmp, Drop would not run and reclaim would stay disabled on this thread.
                drop(sig_guard.take());
                call_old(old, sig, info, ctx);
                let now = &(*host::ss(mc));
                if now.__pc == saved_ss.__pc && now.__sp == saved_ss.__sp {
                    HOST_RESOLVED.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                sig_guard = Some(super::SignalGuard::enter());
                (*host::ss(mc)) = saved_ss;
                (*host::ns(mc)) = saved_ns;
            }
            if redirect_guest_fault(jit, cpu, mc, Fault::PageFault) {
                return;
            }
        }
        if (sig == libc::SIGSEGV || sig == libc::SIGBUS) && super::tier2::recover_profile(mc, 0) {
            return;
        }
        drop(sig_guard);
        chain(sig, info, ctx);
    }
}

// ---- Wine's emulator fault hook (lane A: ntdll.so `__wine_set_emulator_fault_handler`) ----

/// Wine calls this before looking at a fault (stage 0) and again when it could not resolve a
/// SIGSEGV/SIGBUS itself (stage 1, `rec` = the exception it would raise). Non-zero = handled,
/// resume from the (edited) context. Async-signal-safe; declines fast.
extern "C" fn wine_hook(
    sig: libc::c_int,
    info: *mut libc::c_void,
    ctx: *mut libc::c_void,
    rec: *mut libc::c_void,
    stage: u32,
) -> libc::c_int {
    crate::fpx::clear_trap_enables();
    let _sig = super::SignalGuard::enter();
    // SAFETY: Wine passes the signal's ucontext for the current thread.
    unsafe {
        let mc = host::from_ctx(ctx, info as *const libc::siginfo_t);
        match stage {
            0 => {
                if (0..32).contains(&sig) {
                    HOOK_SIGNALS[sig as usize].fetch_add(1, Ordering::Relaxed);
                }
                // first: a fault in the translator's guest-code copy (before smc, which takes
                // the translation lock the faulting thread may hold)
                if (sig == libc::SIGSEGV || sig == libc::SIGBUS) && super::xcopy::recover(mc) {
                    return 1;
                }
                // (Config::ring_fault: a ring push past the ring's bottom)
                if (sig == libc::SIGSEGV || sig == libc::SIGBUS)
                    && !info.is_null()
                    && super::ring_wrap_fault(
                        mc,
                        host::si_addr(info as *const libc::siginfo_t) as usize,
                    )
                {
                    return 1;
                }
                if try_alignment(sig, mc) {
                    return 1;
                }
                // a write to translated code (smc): resolved before Wine sees it
                if (sig == libc::SIGSEGV || sig == libc::SIGBUS)
                    && !info.is_null()
                    && smc_fault(
                        mc,
                        host::si_addr(info as *const libc::siginfo_t),
                        write_permission_fault(mc),
                    )
                {
                    return 1;
                }
                // a trapped float exception (MXCSR.FTZ alone), before the SIGILL of an
                // invalid word below
                if try_fp_trap(sig, mc) {
                    return 1;
                }
                if sig == libc::SIGILL && HOOK_TRACE.load(Ordering::Relaxed) {
                    let pc = (*host::ss(mc)).__pc;
                    eprintln!(
                        "vmmate-x86: SIGILL pc {pc:#x} {} word {:#010x} lr {:#x} {}",
                        super::profile::host_symbol(pc),
                        *(pc as *const u32),
                        (*host::ss(mc)).__lr,
                        super::profile::host_symbol((*host::ss(mc)).__lr)
                    );
                }
                if (sig == libc::SIGILL || sig == libc::SIGTRAP)
                    && cache::contains((*host::ss(mc)).__pc)
                    && let Some((jit, cpu)) = guest_fault_target()
                {
                    if sig == libc::SIGILL && HOOK_TRACE.load(Ordering::Relaxed) {
                        let r = (*jit).lock().invalid_word_report(
                            (*host::ss(mc)).__pc as usize,
                            (*host::ss(mc)).__lr as usize,
                        );
                        eprint!("{r}");
                    }
                    // an invalid word in generated code (a translation bug): raise #UD in the
                    // guest's x86-64 context instead of a host exception on the emulator stack
                    return redirect_guest_fault(jit, cpu, mc, Fault::InvalidOpcode) as libc::c_int;
                }
                if try_lock_split(sig, mc) || try_host_atomic(sig, mc) {
                    return 1;
                }
                if (sig == libc::SIGILL || sig == libc::SIGTRAP)
                    && fatal_with_lock(sig, (*host::ss(mc)).__pc, (*host::ss(mc)).__lr)
                {
                    return 1;
                }
                0
            }
            // a guest store of a native provider's fault-safe copy that Wine could not resolve
            // (a write watch or a stack guard it resolves never comes here): the copy fails
            1 if (sig == libc::SIGSEGV || sig == libc::SIGBUS)
                && super::xcopy::recover_store(mc) =>
            {
                1
            }
            1 => match guest_fault_target() {
                Some((jit, cpu)) if sig == libc::SIGSEGV || sig == libc::SIGBUS => {
                    if !rec.is_null() && HOOK_TRACE.load(Ordering::Relaxed) {
                        // EXCEPTION_RECORD: code, flags, record, address, nparams, info[]
                        let r = rec as *const u32;
                        let info = (rec as *const u8).add(32) as *const u64;
                        eprintln!(
                            "vmmate-x86: unresolved host fault: wine status {:#x} kind {} addr {:#x} pc {:#x}",
                            *r,
                            *info,
                            *info.add(1),
                            (*host::ss(mc)).__pc
                        );
                    }
                    if !redirect_guest_fault(jit, cpu, mc, Fault::PageFault) {
                        return 0;
                    }
                    // Wine's verdict (a guard page, a stack overflow) is the guest's exception,
                    // not an access violation
                    if !rec.is_null() {
                        let code = *(rec as *const u32) as u64;
                        if code != 0 && code != 0xc000_0005 {
                            (*cpu).fault_info |= code << crate::state::fault::STATUS_SHIFT;
                        }
                    }
                    1
                }
                // a guest fault in the tier-2 profile's interpreter window (outside generated code)
                _ if (sig == libc::SIGSEGV || sig == libc::SIGBUS)
                    && super::tier2::recover_profile(
                        mc,
                        if rec.is_null() {
                            0
                        } else {
                            *(rec as *const u32)
                        },
                    ) =>
                {
                    1
                }
                _ if (sig == libc::SIGSEGV || sig == libc::SIGBUS)
                    && fatal_with_lock(sig, (*host::ss(mc)).__pc, (*host::ss(mc)).__lr) =>
                {
                    1
                }
                _ => 0,
            },
            _ => 0,
        }
    }
}

/// Use Wine's emulator fault hook instead of our own signal handlers when the host provides it
/// (`__wine_set_emulator_fault_handler` in ntdll.so). Returns whether it did.
pub fn install_wine_hook() -> bool {
    type Hook = extern "C" fn(
        libc::c_int,
        *mut libc::c_void,
        *mut libc::c_void,
        *mut libc::c_void,
        u32,
    ) -> libc::c_int;
    type SetHook = unsafe extern "C" fn(Option<Hook>) -> Option<Hook>;
    // SAFETY: dlsym of a C symbol; the signature is the one Wine declares in wine/unixlib.h.
    unsafe {
        let f = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"__wine_set_emulator_fault_handler".as_ptr(),
        );
        if f.is_null() {
            return false;
        }
        // (before the hook can run: it reads the switch, never the environment)
        init_lock_fatal();
        HOOK_TRACE.store(
            std::env::var_os("VMMATE_X86_TRACE").is_some(),
            Ordering::Relaxed,
        );
        super::hostatomic::ON.store(
            std::env::var("VMMATE_X86_HOST_ATOMIC").as_deref() != Ok("0"),
            Ordering::Relaxed,
        );
        let set: SetHook = std::mem::transmute(f);
        set(Some(wine_hook));
        super::smc::enable();
        super::exec::enable();
    }
    GUEST.store(true, Ordering::SeqCst);
    KEEP_OWN.store(
        std::env::var("VMMATE_X86_SIGCHAIN").as_deref() == Ok("1"),
        Ordering::SeqCst,
    );
    WINE_HOOK.store(true, Ordering::SeqCst);
    // one host handler (K6 slice 3): ours, if installed before the hook, goes again
    if !KEEP_OWN.load(Ordering::SeqCst) {
        if OWN_BUS.load(Ordering::SeqCst)
            && uninstall_one(libc::SIGBUS, (&raw const OLD_BUS).cast())
        {
            OWN_BUS.store(false, Ordering::SeqCst);
        }
        // HAVE_SEGV stays set: OLD_SEGV remains valid, and a thread still inside our handler
        // (it raced the removal) must chain to Wine's handler, not fall back to SIG_DFL.
        if HAVE_SEGV.load(Ordering::SeqCst) {
            uninstall_one(libc::SIGSEGV, (&raw const OLD_SEGV).cast());
        }
        // (OWN_FP stays set for the same reason: OLD_ILL/OLD_FPE stay valid)
        if OWN_FP.load(Ordering::SeqCst) {
            uninstall_one(libc::SIGILL, (&raw const OLD_ILL).cast());
            uninstall_one(libc::SIGFPE, (&raw const OLD_FPE).cast());
        }
    }
    true
}

/// Is our own SIGBUS handler installed (`VMMATE_X86_STATS`; K6 slice 3: not with Wine's hook
/// unless `VMMATE_X86_SIGCHAIN=1`)?
pub fn own_handler_installed() -> bool {
    OWN_BUS.load(Ordering::SeqCst)
}

/// Wine's emulator fault hook is installed: guest page faults reach us through it (after Wine
/// resolved what it can), so our own SIGBUS handler (alignment faults) passes the rest on.
static WINE_HOOK: AtomicBool = AtomicBool::new(false);
/// `VMMATE_X86_TRACE` for [`wine_hook`]'s SIGILL and unresolved-fault reports, read once by
/// [`install_wine_hook`]: reading the environment in the hook allocated and took the environment
/// lock in a signal handler on every SIGILL of every thread (REV-xo1 LOW 2).
static HOOK_TRACE: AtomicBool = AtomicBool::new(false);

/// Does a SIGBUS in [`super::xcopy::copy`] end the copy (false) instead of the process? True once
/// our SIGBUS handler or Wine's hook is installed: both try `xcopy::recover` first. A mapped
/// cache file truncated by another process faults with SIGBUS past its end
/// ([`super::tcfile::File`] maps files only then).
pub(crate) fn copies_recover() -> bool {
    OWN_BUS.load(Ordering::SeqCst) || WINE_HOOK.load(Ordering::SeqCst)
}

/// Test hook (`test-hooks`): invoke [`wine_hook`] from a test's signal handler.
///
/// # Safety
/// `ctx` is a valid signal `ucontext_t` for the calling thread, `info` its `siginfo_t` or null,
/// and `rec` a Wine `EXCEPTION_RECORD` or null.
#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub unsafe fn wine_hook_for_tests(
    sig: libc::c_int,
    info: *mut libc::c_void,
    ctx: *mut libc::c_void,
    rec: *mut libc::c_void,
    stage: u32,
) -> libc::c_int {
    wine_hook(sig, info, ctx, rec, stage)
}

#[cfg(test)]
mod tests {
    use super::{FPCR_IDE, FpTrap, atomic_rmw, fp_trap_action};
    use crate::fpx::{FPCR_DZE, FPCR_IOE, FPCR_OFE, Switch};

    /// A trapped DZE as the M2 reports it (class
    /// 0x2C, IL, TFV, ISS flag DZF).
    const DZE_TRAP: u32 = 0xb280_0002;
    /// A trapped input denormal (IDF) under FZ, as the probe reports it.
    const IDF_TRAP: u32 = 0xb280_0080;
    const ON: Option<(u32, u8)> = Some((0x1d80, Switch::On as u8));

    /// The hardware path's traps: in generated code they leave for the interpreter whatever ISS
    /// says (TFV clear included); outside it the enables are cleared on a guest thread and the
    /// rest of FPCR (RMode, FZ, IDE) stays; a native thread's own trap and every trap with the
    /// switch off or set to the interpreter go on to the previous handler.
    #[test]
    fn hardware_path_traps() {
        let fpcr = FPCR_IOE | FPCR_DZE | FPCR_OFE | 1 << 24 | 3 << 22;
        assert_eq!(fp_trap_action(DZE_TRAP, fpcr, true, ON), FpTrap::Step);
        assert_eq!(
            fp_trap_action(DZE_TRAP & !(1 << 23), fpcr, true, ON),
            FpTrap::Step
        );
        assert_eq!(
            fp_trap_action(0xb200_0000, FPCR_IOE, true, ON),
            FpTrap::Step
        );
        assert_eq!(
            fp_trap_action(DZE_TRAP, fpcr | FPCR_IDE, false, ON),
            FpTrap::Clear(1 << 24 | 3 << 22 | FPCR_IDE)
        );
        assert_eq!(fp_trap_action(DZE_TRAP, fpcr, false, None), FpTrap::Pass);
        for sw in [Switch::Off, Switch::Interp] {
            let g = Some((0x1d80, sw as u8));
            assert_eq!(fp_trap_action(DZE_TRAP, fpcr, true, g), FpTrap::Pass);
            assert_eq!(fp_trap_action(DZE_TRAP, fpcr, false, g), FpTrap::Pass);
        }
        // not a float trap (an undefined instruction: class 0)
        assert_eq!(fp_trap_action(0x0200_0000, fpcr, true, ON), FpTrap::Pass);
    }

    /// The input-denormal trap of MXCSR.FTZ alone, as before the hardware path: in generated
    /// code always; outside it only on a guest thread with FTZ alone and IDE its only enable.
    #[test]
    fn ftz_alone_traps_are_unchanged() {
        let ftz = Some((0x9f80, Switch::Off as u8));
        assert_eq!(fp_trap_action(IDF_TRAP, FPCR_IDE, true, None), FpTrap::Step);
        assert_eq!(
            fp_trap_action(IDF_TRAP, FPCR_IDE | 1 << 24, false, ftz),
            FpTrap::Clear(1 << 24)
        );
        assert_eq!(
            fp_trap_action(IDF_TRAP, FPCR_IDE, false, None),
            FpTrap::Pass
        );
        assert_eq!(
            fp_trap_action(IDF_TRAP, FPCR_IDE, false, Some((0x1f80, 0))),
            FpTrap::Pass
        );
        assert_eq!(
            fp_trap_action(IDF_TRAP, FPCR_IDE | 1 << 12, false, ftz),
            FpTrap::Pass
        );
        assert_eq!(
            fp_trap_action(IDF_TRAP & !(1 << 23), FPCR_IDE, true, None),
            FpTrap::Pass
        );
        assert_eq!(fp_trap_action(DZE_TRAP, FPCR_IDE, true, None), FpTrap::Pass);
    }

    /// Atomic RMWs count as writes whatever ESR.WnR says; plain, acquire/release, exclusive and
    /// LDAPR accesses do not (words from clang -march=armv8.4-a+lse+rcpc).
    #[test]
    fn atomic_rmw_words() {
        for (w, rmw) in [
            (0x3821_3002, true),  // ldsetb w1, w2, [x0]
            (0xf8e1_0002, true),  // ldaddal x1, x2, [x0]
            (0xb821_001f, true),  // stadd w1, [x0]
            (0xf8e1_8002, true),  // swpal x1, x2, [x0]
            (0xc8e1_fc02, true),  // casal x1, x2, [x0]
            (0x08a1_7c02, true),  // casb w1, w2, [x0]
            (0x4862_fc04, true),  // caspal x2, x3, x4, x5, [x0]
            (0x38bf_c001, false), // ldaprb w1, [x0]
            (0xf8bf_c001, false), // ldapr x1, [x0]
            (0xf940_0001, false), // ldr x1, [x0]
            (0xf900_0001, false), // str x1, [x0]
            (0xc85f_7c01, false), // ldxr x1, [x0]
            (0xc89f_fc01, false), // stlr x1, [x0]
            (0xc8df_fc01, false), // ldar x1, [x0]
            (0xc803_7c01, false), // stxr w3, x1, [x0]
        ] {
            assert_eq!(atomic_rmw(w), rmw, "{w:#010x}");
        }
    }
}
