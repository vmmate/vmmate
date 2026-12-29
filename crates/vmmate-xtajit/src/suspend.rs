//! Thread suspension at guest instruction boundaries (SuspendThread + Get/SetThreadContext:
//! the .NET GC, debuggers, profilers).
//!
//! Wine suspends a thread with SIGUSR1: its handler reports the interrupted host context to the
//! server and waits; GetThreadContext from another thread returns that context (x64 in an
//! ARM64EC process: the host registers read through the ARM64EC mapping; i386: the CPU area's
//! I386_CONTEXT). A thread interrupted inside generated code would report a host pc as RIP and
//! registers in the middle of an instruction, and SetThreadContext there would resume garbage.
//!
//! So a handler in front of Wine's defers the suspension while the thread is emulating: it sets
//! `CpuState::pending` and returns; generated code checks it at every block entry and leaves to
//! the run loop, which (at a consistent guest state) calls [`safe_point`]: that re-raises
//! SIGUSR1 with `pending = 2`, and the handler then presents the guest state as the thread's
//! context (x64: a host context in the ARM64EC register mapping with pc = RIP; i386: the CPU
//! area), lets Wine suspend, and applies any context set meanwhile back to the guest.
//! Native code (ARM64EC callees, Wine's unix side, i386 system calls) is suspended directly.
//!
//! The emulator's own code outside generated code (the PE run loop and its transitions, the
//! cross-process drain, `xt_run`'s epilogue, a safe point's own SIGUSR1) also holds the guest
//! state in `CpuState`, with no x64 register in any host register: it marks that with
//! `CpuState::pending` byte 2 ([`vmmate_x86::state::PENDING_OWNED`], set by the PE side's
//! `enter_run_loop` and `DispatchJump`, cleared before it goes native), and a suspension there
//! is deferred the same way, to the next block entry or to the PE side's check before it goes
//! native (`xt_serve`). Without it a live GetThreadContext reported the emulator's own pc as
//! RIP and a SetThreadContext there resumed x64 code as ARM64 instructions (ntdll:exception
//! test_set_live_context, x86-emulator.md 10.20).
//!
//! One handler per signal (K6 slice 4, docs/designs/k6-threads-signals.md §8): with an ntdll.so
//! that has `__wine_set_emulator_suspend_handler`, all of this runs from Wine's own SIGUSR1 and
//! SIGQUIT handlers ([`suspend_hook`], called first; "chain" is then Wine's continuation), not
//! from handlers of ours in front of Wine's (`VMMATE_X86_SIGCHAIN=1` keeps those, for A/B).
//!
//! A thread suspended in native code whose context is set to x64 code (not ARM64EC code)
//! resumes in the emulator at that context ([`redirect_to_x64`]), not at the x64 address as
//! ARM64 code.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use vmmate_x86::btcpu::{EC_GPR, I386_CONTEXT_SIZE, context_from_i386, context_to_i386};
use vmmate_x86::state::fl;

use crate::XtThread;

static mut OLD: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::uninit();
static INSTALLED: AtomicBool = AtomicBool::new(false);
/// `VMMATE_X86_SUSPEND_TRACE`: log suspension requests (read once: not from the handler).
static TRACE: AtomicBool = AtomicBool::new(false);
/// `VMMATE_X86_XPROC_TRACE`: log cross-process yields and flushes (a debugger's writes).
pub static XPROC_TRACE: AtomicBool = AtomicBool::new(false);
static TEXT_LO: AtomicU64 = AtomicU64::new(0);
/// The PE side's `enter_run_loop(t)` (process params): where a native thread whose context was
/// set to x64 code goes ([`redirect_to_x64`]).
pub static ENTER_RUN_LOOP: AtomicU64 = AtomicU64::new(0);
/// The PE side's own image (ARM64 code that is not ARM64EC code): never x64 code.
pub static PE_LO: AtomicU64 = AtomicU64::new(0);
pub static PE_HI: AtomicU64 = AtomicU64::new(0);
/// Suspensions of native threads that a SetThreadContext moved into x64 code
/// (`VMMATE_X86_STATS`).
pub static REDIRECTED: AtomicU64 = AtomicU64::new(0);
static TEXT_HI: AtomicU64 = AtomicU64::new(0);
/// A suspension (or a guest exception, [`crate::fault_exit`]) happened since the cross-process
/// work list was last drained: another process may have queued work for this one (a debugger's
/// WriteProcessMemory pushes CrossProcessFlushCache, then NtFlushInstructionCache suspends and
/// resumes this process, engine patch arm64/0019). The next emulator entry or safe point returns
/// [`crate::XT_YIELD`] and the PE side drains the list (ProcessPendingCrossProcessEmulatorWork /
/// Wow64ProcessPendingCrossProcessItems), which flushes the translations of rewritten code.
///
/// A generation, not a flag: every thread drains after each suspension it saw (a process-wide
/// flag let the first thread to yield clear it for the others, so a thread whose own yield came
/// first drained an empty list and the threads suspended for the debugger's flush went on
/// without draining it: debuggee_x64 lost its breakpoints in about half the runs).
static CROSS_GEN: AtomicU64 = AtomicU64::new(0);

/// A suspension or guest exception happened: every emulated thread drains the cross-process
/// work list at its next safe point or emulator entry (async-signal-safe).
pub fn cross_note() {
    CROSS_GEN.fetch_add(1, Ordering::Relaxed);
}

/// The current generation (a new thread starts with nothing to drain).
pub(crate) fn cross_now() -> u64 {
    CROSS_GEN.load(Ordering::Relaxed)
}

/// Has thread `t` a drain to do (a [`cross_note`] since its last [`cross_take`])?
pub(crate) fn cross_pending(t: &XtThread) -> bool {
    CROSS_GEN.load(Ordering::Relaxed) != t.cross_seen
}

/// Thread `t` drains now.
pub(crate) fn cross_take(t: &mut XtThread) {
    t.cross_seen = CROSS_GEN.load(Ordering::Relaxed);
}

/// The run returned at a safe point to drain the cross-process work list (once).
pub(crate) fn take_yield(t: &mut XtThread) -> bool {
    std::mem::take(&mut t.yield_due)
}

/// Suspensions delivered at a safe point / directly (`VMMATE_X86_STATS`).
pub static DEFERRED: AtomicU64 = AtomicU64::new(0);
/// Entries into the emulator that found the in-emulator flag (`CpuState::pending` byte 1)
/// already set: a way out of generated code that did not clear it. Every legitimate
/// entry comes from native code (ec_call / the continuation clear the flag first), so this
/// should stay 0; a stale flag defers Wine's SIGUSR1 (suspends, system APCs) forever.
pub static STALE_FLAG: AtomicU64 = AtomicU64::new(0);

/// `t` is about to be freed: if it is the calling thread's state, the signal handlers must not
/// see it any more (a suspend deferred while it was torn down is re-raised after the free).
pub fn forget_current(t: *mut XtThread) {
    crate::lsus::unregister(t);
    if current() == t {
        vmmate_x86::jit::set_host_thread(0);
    }
}

/// The calling thread's emulator state (null: none, or the thread is not ready). Kept in
/// vmmate-x86's per-thread block (`host_thread`), not in a thread-local: signal handlers read
/// it, and a release build may compute a thread-local's address before the test that guards it,
/// creating the thread's storage with malloc inside the handler.
fn current() -> *mut XtThread {
    vmmate_x86::jit::host_thread() as *mut XtThread
}

/// Create this thread's thread-locals with the suspend signals blocked (process and thread
/// set-up, and any entry from a thread that had none: vmmate_x86::jit::make_signals_ready).
/// (Both crates are one Mach-O image, whose thread-local block dyld creates whole at the
/// first access: a thread made ready by the JIT's lock has these too.)
pub fn make_ready() {
    vmmate_x86::jit::make_signals_ready(|| {
        // (black_box: see vmmate_x86::jit::init_thread_signals)
        std::hint::black_box(crate::nheap::hfb());
    });
}

/// The calling thread's emulator state (set by thread init).
pub fn set_current(t: *mut XtThread) {
    make_ready();
    vmmate_x86::jit::set_host_thread(t as usize);
    vmmate_x86::jit::init_thread_signals();
    crate::lsus::register(t);
}

/// The calling thread's emulator state (null: none).
pub(crate) fn current_thread() -> *mut XtThread {
    current()
}

/// Our own text range (`vmmate_x6?.so`): pc there = the emulator's own code.
fn find_text() {
    unsafe extern "C" {
        fn getsegmentdata(
            mh: *const libc::c_void,
            name: *const libc::c_char,
            size: *mut libc::c_ulong,
        ) -> *mut u8;
    }
    // SAFETY: dladdr of one of our functions gives our image's Mach-O header.
    unsafe {
        let mut info: libc::Dl_info = std::mem::zeroed();
        if libc::dladdr(find_text as *const libc::c_void, &mut info) == 0 {
            return;
        }
        let mut size: libc::c_ulong = 0;
        let p = getsegmentdata(info.dli_fbase, c"__TEXT".as_ptr(), &mut size);
        if !p.is_null() {
            TEXT_LO.store(p as u64, Ordering::Relaxed);
            TEXT_HI.store(p as u64 + size as u64, Ordering::Relaxed);
        }
    }
}

/// Install the SIGUSR1 handler in front of Wine's (once per process).
pub fn install() {
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    // the handlers before anything that allocates: process set-up defers suspensions through
    // them (DeferSignals)
    if install_hook() {
        HOOKED.store(true, Ordering::SeqCst);
    } else {
        install_handlers();
    }
    let _defer = vmmate_x86::jit::DeferSignals::new();
    find_text();
    TRACE.store(
        std::env::var_os("VMMATE_X86_SUSPEND_TRACE").is_some(),
        Ordering::Relaxed,
    );
    XPROC_TRACE.store(
        std::env::var_os("VMMATE_X86_XPROC_TRACE").is_some(),
        Ordering::Relaxed,
    );
    vmmate_x86::jit::fault::init_lock_fatal();
    install_abrt_handler();
    vmmate_x86::jit::SAFE_POINT.store(safe_point as *const () as usize, Ordering::Relaxed);
    vmmate_x86::jit::CROSS_POINT.store(cross_point as *const () as usize, Ordering::Relaxed);
    crate::lsus::install();
}

/// SIGUSR1/SIGQUIT come through Wine's emulator suspend hook (K6 slice 4), not handlers of ours.
static HOOKED: AtomicBool = AtomicBool::new(false);

/// Do suspend requests reach us through Wine's suspend hook (`VMMATE_X86_STATS`)?
pub fn hooked() -> bool {
    HOOKED.load(Ordering::Relaxed)
}

/// One handler per signal (K6 slice 4): register [`suspend_hook`] with Wine's SIGUSR1/SIGQUIT
/// handlers when ntdll.so has `__wine_set_emulator_suspend_handler` (lane patch k6c 0001) and
/// `VMMATE_X86_SIGCHAIN` is not `1` (our own handlers in front of Wine's, as before).
fn install_hook() -> bool {
    type Hook = extern "C" fn(
        libc::c_int,
        *mut libc::siginfo_t,
        *mut libc::c_void,
        extern "C" fn(*mut libc::c_void),
        *mut libc::c_void,
    ) -> libc::c_int;
    type SetHook = unsafe extern "C" fn(Option<Hook>) -> Option<Hook>;
    if std::env::var("VMMATE_X86_SIGCHAIN").as_deref() == Ok("1") {
        return false;
    }
    // SAFETY: dlsym of a C symbol with the signature ntdll.so declares (signal_arm64.c).
    unsafe {
        let f = libc::dlsym(
            libc::RTLD_DEFAULT,
            c"__wine_set_emulator_suspend_handler".as_ptr(),
        );
        if f.is_null() {
            return false;
        }
        let set: SetHook = std::mem::transmute(f);
        set(Some(suspend_hook));
    }
    true
}

fn install_handlers() {
    // SAFETY: process-wide handler; the previous one is kept and chained.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGUSR1, &sa, (&raw mut OLD).cast());
        let mut q: libc::sigaction = std::mem::zeroed();
        q.sa_sigaction = quit_handler as *const () as usize;
        q.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
        libc::sigemptyset(&mut q.sa_mask);
        libc::sigaction(libc::SIGQUIT, &q, (&raw mut OLD_QUIT).cast());
    }
}

static mut OLD_QUIT: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::uninit();
static mut OLD_ABRT: std::mem::MaybeUninit<libc::sigaction> = std::mem::MaybeUninit::uninit();

fn install_abrt_handler() {
    // SAFETY: installing a process-wide SIGABRT handler once per process during process init;
    // the previous action (including its sa_mask) is kept for chaining.
    unsafe {
        let mut prev: libc::sigaction = std::mem::zeroed();
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = abrt_handler as *const () as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
        if libc::sigaction(libc::SIGABRT, std::ptr::null(), &mut prev) == 0 {
            sa.sa_mask = prev.sa_mask;
            (&raw mut OLD_ABRT).cast::<libc::sigaction>().write(prev);
            libc::sigaction(libc::SIGABRT, &sa, std::ptr::null_mut());
        } else {
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGABRT, &sa, (&raw mut OLD_ABRT).cast());
        }
    }
}

/// Wine's SIGABRT handler does not call the emulator fault hook: end the process if this thread
/// holds the translation lock, otherwise chain to the previous action.
extern "C" fn abrt_handler(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    vmmate_x86::fpx::clear_trap_enables();
    // SAFETY: kernel-provided ucontext for this thread; OLD_ABRT was filled by
    // install_abrt_handler before this handler could run.
    unsafe {
        let (pc, lr) = if ctx.is_null() {
            (0, 0)
        } else {
            let mc = (*(ctx as *mut libc::ucontext_t)).uc_mcontext;
            if mc.is_null() {
                (0, 0)
            } else {
                let ss = &(*mc).__ss;
                (ss.__pc, ss.__lr)
            }
        };
        if vmmate_x86::jit::fault::fatal_with_lock(sig, pc, lr) {
            return;
        }
        let old = &*(&raw const OLD_ABRT).cast::<libc::sigaction>();
        if old.sa_flags & libc::SA_SIGINFO != 0 && old.sa_sigaction > 1 {
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                std::mem::transmute(old.sa_sigaction);
            f(sig, info, ctx);
        } else if old.sa_sigaction > 1 {
            let f: extern "C" fn(libc::c_int) = std::mem::transmute(old.sa_sigaction);
            f(sig);
        } else if old.sa_sigaction == libc::SIG_DFL {
            libc::sigaction(sig, old, std::ptr::null_mut());
            libc::raise(sig);
        }
    }
}

/// Wine ends the other threads of an exiting process with SIGQUIT (`abort_thread`): not while
/// this one holds the translation-cache lock (the exiting thread would wait on it forever).
extern "C" fn quit_handler(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    vmmate_x86::fpx::clear_trap_enables();
    let sig_guard = vmmate_x86::jit::SignalGuard::enter();
    if vmmate_x86::jit::defer_signal(sig) {
        return;
    }
    crate::lsus::invalidate_thread(current() as usize);
    // Drop before chaining: Wine's SIGQUIT handler (abort_thread) does not return.
    drop(sig_guard);
    // (no thread-local of ours is touched here)
    // SAFETY: OLD_QUIT was filled by install() before this handler could run.
    unsafe {
        let old = &*(&raw const OLD_QUIT).cast::<libc::sigaction>();
        if old.sa_flags & libc::SA_SIGINFO != 0 && old.sa_sigaction > 1 {
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                std::mem::transmute(old.sa_sigaction);
            f(sig, info, ctx);
        } else if old.sa_sigaction > 1 {
            let f: extern "C" fn(libc::c_int) = std::mem::transmute(old.sa_sigaction);
            f(sig);
        } else {
            libc::_exit(1);
        }
    }
}

unsafe fn chain(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    // SAFETY: OLD was filled by install() before this handler could run.
    unsafe {
        let old = &*(&raw const OLD).cast::<libc::sigaction>();
        if old.sa_flags & libc::SA_SIGINFO != 0 && old.sa_sigaction > 1 {
            let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                std::mem::transmute(old.sa_sigaction);
            f(sig, info, ctx);
        } else if old.sa_sigaction > 1 {
            let f: extern "C" fn(libc::c_int) = std::mem::transmute(old.sa_sigaction);
            f(sig);
        }
    }
}

/// `VMMATE_X86_SUSPEND_TRACE`'s time stamp: seconds.microseconds of CLOCK_MONOTONIC (one
/// clock for every process of a session, so a suspender's and a target's lines line up) and
/// the host pid. (Trace only: formatting in a signal handler, as the trace always did.)
fn stamp() -> String {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a plain clock read into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    format!(
        "{}.{:06} pid {}",
        ts.tv_sec,
        ts.tv_nsec / 1000,
        std::process::id()
    )
}

/// The Windows thread id of `t` (its TEB's ClientId.UniqueThread), as the guest's
/// SuspendThread/GetThreadContext callers and Wine's +server traces name it; 0 without a TEB.
pub(crate) fn tid_of(t: &XtThread) -> u64 {
    if t.teb == 0 {
        return 0;
    }
    // a guarded read: the guest may have made its TEB inaccessible
    crate::guestdump::r64(t.teb.wrapping_add(0x48)).unwrap_or(0)
}

/// A deferred suspend request of `t` (this thread), now outside the emulator with a
/// consistent state: deliver it.
pub(crate) fn serve(t: &mut XtThread) {
    if std::ptr::eq(current(), t) {
        safe_point(&mut t.cpu);
    }
}

/// The run loop is at a safe point with a suspend request: deliver it now.
extern "C" fn safe_point(_cpu: *mut vmmate_x86::CpuState) -> u64 {
    let t = current();
    if t.is_null() {
        return 0;
    }
    if TRACE.load(Ordering::Relaxed) {
        // SAFETY: our own thread's state.
        let (rip, tid) = unsafe { ((*t).cpu.rip, tid_of(&*t)) };
        eprintln!(
            "vmmate-x86: {} tid {tid:#x} safe point rip {rip:#x}",
            stamp()
        );
    }
    // local holds (lsus.rs): park here while held; a doorbell alone delivers nothing to Wine
    if crate::lsus::active() && !crate::lsus::park_point(t, || deliver_deferred(t)) {
        // SAFETY: our own thread's state.
        if cross_pending(unsafe { &*t }) {
            // SAFETY: our own thread's state.
            unsafe { (*t).yield_due = true };
            return 1;
        }
        return 0;
    }
    deliver_deferred(t);
    if XPROC_TRACE.load(Ordering::Relaxed) {
        // SAFETY: our own thread's state.
        let rip = unsafe { (*t).cpu.rip };
        eprintln!(
            "vmmate-x86: xproc pid {} safe point rip {rip:#x} cross {}",
            std::process::id(),
            // SAFETY: our own thread's state, as above
            cross_pending(unsafe { &*t })
        );
    }
    // SAFETY: our own thread's state.
    if cross_pending(unsafe { &*t }) {
        // SAFETY: our own thread's state.
        unsafe { (*t).yield_due = true };
        return 1;
    }
    0
}

/// A suspension deferred to this safe point: let the handler deliver it now (SIGUSR1 with
/// pending byte 0 = 2).
fn deliver_deferred(t: *mut XtThread) {
    // SAFETY: our own thread's state.
    unsafe {
        (*t).cpu.set_pending_byte(0, 2);
        libc::pthread_kill(libc::pthread_self(), libc::SIGUSR1);
        // the handler cleared it after delivering (a request arriving later sets 1 again);
        // still 2: the signal is blocked here, so ask again at the next safe point
        if (*t).cpu.pending_byte(0) == 2 {
            crate::lsus::note_server_request(&*t);
            (*t).cpu.set_pending_byte(0, 1);
        }
    }
    DEFERRED.fetch_add(1, Ordering::Relaxed);
}

/// The run loop found the mark of a suspension taken outside generated code
/// ([`vmmate_x86::CpuState::mark_cross`]): return to the host for the drain when one is due.
extern "C" fn cross_point(_cpu: *mut vmmate_x86::CpuState) -> u64 {
    let t = current();
    // SAFETY: our own thread's state (or null).
    if !t.is_null() && cross_pending(unsafe { &*t }) {
        // SAFETY: our own thread's state.
        unsafe { (*t).yield_due = true };
        return 1;
    }
    0
}

/// Wine's part of a SIGUSR1: the handler installed before ours (our own `sigaction`), or the
/// continuation Wine's handler gave its emulator suspend hook (K6 slice 4).
#[derive(Clone, Copy)]
enum Next {
    Old,
    Wine(extern "C" fn(*mut libc::c_void), *mut libc::c_void),
}

/// Runs Wine's part of the signal on the context as it is now. Drops `sig_guard` across the call
/// so a non-returning Wine path (`abort_thread`, `siglongjmp`) cannot leave `in_handler` raised.
///
/// # Safety
/// The signal's own arguments; a `Wine` continuation is called once, from its hook.
unsafe fn next(
    n: Next,
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
    sig_guard: &mut Option<vmmate_x86::jit::SignalGuard>,
) {
    drop(sig_guard.take());
    match n {
        // SAFETY: caller contract.
        Next::Old => unsafe { chain(sig, info, ctx) },
        Next::Wine(f, arg) => f(arg),
    }
    *sig_guard = Some(vmmate_x86::jit::SignalGuard::enter());
}

/// Our own SIGUSR1 handler (engines without Wine's suspend hook, or `VMMATE_X86_SIGCHAIN=1`).
extern "C" fn handler(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    vmmate_x86::fpx::clear_trap_enables();
    let mut sig_guard = Some(vmmate_x86::jit::SignalGuard::enter());
    // SAFETY: the signal's own arguments.
    unsafe {
        if !usr1(sig, info, ctx, Next::Old, &mut sig_guard) {
            drop(sig_guard);
            chain(sig, info, ctx);
        }
    }
}

/// Wine's emulator suspend hook (`__wine_set_emulator_suspend_handler`, lane patch k6c 0001):
/// called first by Wine's SIGUSR1 and SIGQUIT handlers. Non-zero: handled (deferred, or Wine's
/// part ran through `cont` around our context work).
extern "C" fn suspend_hook(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
    cont: extern "C" fn(*mut libc::c_void),
    arg: *mut libc::c_void,
) -> libc::c_int {
    vmmate_x86::fpx::clear_trap_enables();
    let mut sig_guard = Some(vmmate_x86::jit::SignalGuard::enter());
    if sig == libc::SIGQUIT {
        // (as quit_handler: only the translation lock defers an exit)
        if vmmate_x86::jit::defer_signal(sig) {
            return 1;
        }
        crate::lsus::invalidate_thread(current() as usize);
        return 0;
    }
    // SAFETY: Wine passes the signal's own arguments and its continuation.
    unsafe { usr1(sig, info, ctx, Next::Wine(cont, arg), &mut sig_guard) as libc::c_int }
}

/// A SIGUSR1 (suspend request) on this thread. False: not ours to look at, Wine's part has not
/// run (the caller runs it); true: deferred, or Wine's part ran through `n`.
///
/// # Safety
/// The signal's own arguments.
unsafe fn usr1(
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
    n: Next,
    sig_guard: &mut Option<vmmate_x86::jit::SignalGuard>,
) -> bool {
    // the translation-cache lock is held: suspend after the unlock
    if vmmate_x86::jit::defer_signal(sig) {
        return true;
    }
    if !vmmate_x86::jit::signals_ready() {
        // a thread whose thread-locals do not exist yet (not an emulated thread, or one
        // before its set-up, which runs with this signal blocked): creating them here would
        // malloc inside a signal handler
        return false;
    }
    let t = current();
    cross_note();
    // SAFETY: signal context of this thread; `t` is this thread's state or null.
    unsafe {
        if !t.is_null() {
            let t = &mut *t;
            let pend = t.cpu.pending_byte(0);
            if pend == 2 {
                if TRACE.load(Ordering::Relaxed) {
                    eprintln!(
                        "vmmate-x86: {} tid {:#x} deliver at rip {:#x}",
                        stamp(),
                        tid_of(t),
                        t.cpu.rip
                    );
                }
                if t.cpu.bits32 != 0 {
                    deliver_i386(t, sig, info, ctx, n, sig_guard);
                } else {
                    deliver_x64(t, sig, info, ctx, n, sig_guard);
                }
                // (SIGUSR1 is blocked while this handler runs: a new request comes after this)
                t.cpu.set_pending_byte(0, 0);
                return true;
            }
            let in_emu = t.cpu.pending_byte(1) != 0;
            let pc = (*(*(ctx as *mut libc::ucontext_t)).uc_mcontext).__ss.__pc;
            let ours = (TEXT_LO.load(Ordering::Relaxed)..TEXT_HI.load(Ordering::Relaxed))
                .contains(&pc)
                || vmmate_x86::jit::cache::contains(pc);
            if TRACE.load(Ordering::Relaxed) {
                eprintln!(
                    "vmmate-x86: {} tid {:#x} SIGUSR1 pc {pc:#x} {} in_emu {in_emu} host_sp {:#x} ours {ours} pending {:#x}",
                    stamp(),
                    tid_of(t),
                    vmmate_x86::jit::profile::host_symbol(pc),
                    t.cpu.host_sp,
                    t.cpu.pending
                );
            }
            // in_emu is cleared while generated code runs native (ARM64EC) code, whose own
            // context Wine reports correctly
            let owned = t.cpu.pending_byte(vmmate_x86::state::PENDING_OWNED) != 0;
            if in_emu || owned {
                // emulating, or in the emulator's own code with the guest state in CpuState:
                // stop at the next block entry or before going native (CpuState::pending)
                crate::lsus::note_server_request(t);
                t.cpu.set_pending_byte(0, 1);
                return true;
            }
            // in native code or a wait: it may return into generated code without entering
            // the emulator (a native call's return), so the next block entry asks for the
            // cross-process drain this suspension may call for (cross_point)
            t.cpu.mark_cross();
            let mc = (*(ctx as *mut libc::ucontext_t)).uc_mcontext;
            let before = (*mc).__ss.__pc;
            next(n, sig, info, ctx, sig_guard);
            if t.cpu.bits32 == 0 {
                redirect_to_x64(t, mc, before);
            }
            return true;
        }
        false
    }
}

/// After Wine's handler for a thread suspended in native code: a SetThreadContext meanwhile
/// that put it at x64 code (neither ARM64EC code nor the emulator's own) would resume those
/// bytes as ARM64 instructions. Take the context as the guest's (ARM64EC mapping) and resume
/// in the emulator's run loop instead.
unsafe fn redirect_to_x64(t: &mut XtThread, mc: *mut libc::__darwin_mcontext64, before: u64) {
    // SAFETY: the signal's machine context; `t` is this thread's state.
    unsafe {
        let pc = (*mc).__ss.__pc;
        let enter = ENTER_RUN_LOOP.load(Ordering::Relaxed);
        if pc == before || enter == 0 || !is_x64_target(pc) {
            return;
        }
        ec_to_cpu(&(*mc).__ss, &(*mc).__ns, &mut t.cpu);
        // (MXCSR: the next run imports FPSR's flags as usual, which Wine set from the context;
        // its control bits are not taken over, as on every native-to-x64 entry)
        // a fresh run loop: no inline native call of generated code is resumable any more
        // (as BeginSimulation)
        t.cpu.saved_sp = 0;
        t.cpu.host_sp = 0;
        t.cpu.set_pending_byte(vmmate_x86::state::PENDING_OWNED, 1);
        (*mc).__ss.__x[0] = t as *mut XtThread as u64;
        (*mc).__ss.__pc = enter;
        REDIRECTED.fetch_add(1, Ordering::Relaxed);
    }
}

/// An address a context may name as x64 code: user space, not ARM64EC code, not the
/// emulator's own text or code cache.
fn is_x64_target(pc: u64) -> bool {
    pc != 0
        && pc >> 47 == 0
        && !crate::is_ec(pc)
        && !(PE_LO.load(Ordering::Relaxed)..PE_HI.load(Ordering::Relaxed)).contains(&pc)
        && !(TEXT_LO.load(Ordering::Relaxed)..TEXT_HI.load(Ordering::Relaxed)).contains(&pc)
        && !vmmate_x86::jit::cache::contains(pc)
}

/// The guest state as a host context in the ARM64EC register mapping (pc = RIP, sp = RSP,
/// NZCV and TF in cpsr as Wine's ARM64EC context conversion reads them, XMM in v0-v15);
/// registers outside the mapping are zero.
pub(crate) fn cpu_to_ec(
    c: &vmmate_x86::CpuState,
    ss: &mut libc::__darwin_arm_thread_state64,
    ns: &mut libc::__darwin_arm_neon_state64,
) {
    for (k, &h) in EC_GPR.iter().enumerate() {
        match h {
            31 => ss.__sp = c.gpr[k],
            29 => ss.__fp = c.gpr[k],
            r => ss.__x[r as usize] = c.gpr[k],
        }
    }
    for r in [13usize, 14, 23, 24, 28] {
        ss.__x[r] = 0;
    }
    ss.__pc = c.rip;
    ss.__lr = 0;
    let f = c.rflags();
    // (TF as Wine's ARM64EC context mapping has it: cpsr bit 21, dlls/ntdll/unwind.h)
    ss.__cpsr = ((f & fl::CF != 0) as u32) << 29
        | ((f & fl::ZF != 0) as u32) << 30
        | ((f & fl::SF != 0) as u32) << 31
        | ((f & fl::OF != 0) as u32) << 28
        | ((f & fl::TF != 0) as u32) << 21;
    for k in 0..16 {
        ns.__v[k] = c.xmm[k][0] as u128 | (c.xmm[k][1] as u128) << 64;
    }
}

/// [`cpu_to_ec`] backwards: every mapped register, RIP, the flags cpsr carries (the others
/// kept) and XMM.
pub(crate) fn ec_to_cpu(
    ss: &libc::__darwin_arm_thread_state64,
    ns: &libc::__darwin_arm_neon_state64,
    c: &mut vmmate_x86::CpuState,
) {
    for (k, &h) in EC_GPR.iter().enumerate() {
        c.gpr[k] = match h {
            31 => ss.__sp,
            29 => ss.__fp,
            r => ss.__x[r as usize],
        };
    }
    c.rip = ss.__pc;
    c.set_rflags(flags_from_cpsr(c.rflags(), ss.__cpsr));
    for k in 0..16 {
        let v = ns.__v[k];
        c.xmm[k] = [v as u64, (v >> 64) as u64];
    }
}

/// `f` with CF/ZF/SF/OF/TF from an ARM64EC cpsr.
fn flags_from_cpsr(f: u64, p: u32) -> u64 {
    let mut nf = f & !(fl::CF | fl::ZF | fl::SF | fl::OF | fl::TF);
    for (bit, flag) in [
        (29, fl::CF),
        (30, fl::ZF),
        (31, fl::SF),
        (28, fl::OF),
        (21, fl::TF),
    ] {
        if p >> bit & 1 != 0 {
            nf |= flag;
        }
    }
    nf
}

/// x64 (ARM64EC): the guest state as a host context in the ARM64EC register mapping, so
/// Wine's context conversion yields the x64 registers and RIP; registers set while suspended
/// are applied back to the guest.
unsafe fn deliver_x64(
    t: &mut XtThread,
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
    n: Next,
    sig_guard: &mut Option<vmmate_x86::jit::SignalGuard>,
) {
    // SAFETY: the signal's ucontext.
    unsafe {
        let mc = (*(ctx as *mut libc::ucontext_t)).uc_mcontext;
        let saved_ss = (*mc).__ss;
        let saved_ns = (*mc).__ns;
        cpu_to_ec(&t.cpu, &mut (*mc).__ss, &mut (*mc).__ns);
        let before = (*mc).__ss;
        let before_v = (*mc).__ns.__v;
        next(n, sig, info, ctx, sig_guard);
        let after = (*mc).__ss;
        let after_v = (*mc).__ns.__v;
        t.ctx_changed |= apply_ec(&mut t.cpu, &before, &before_v, &after, &after_v);
        (*mc).__ss = saved_ss;
        (*mc).__ns = saved_ns;
    }
}

/// Apply what a SetThreadContext changed in the ARM64EC view of guest state `c` (`before` as
/// [`cpu_to_ec`] made it, `after` as the setter left it). True: the guest state changed; only
/// what reaches the guest counts (Wine rewrites host registers outside the mapping on any Set,
/// x18 and the x87-area ones: those must not make the PE side drop its exit, xt_serve). The
/// deferred delivery and the local path (lsus.rs) both apply a set context here.
pub(crate) fn apply_ec(
    c: &mut vmmate_x86::CpuState,
    before: &libc::__darwin_arm_thread_state64,
    before_v: &[u128; 32],
    after: &libc::__darwin_arm_thread_state64,
    after_v: &[u128; 32],
) -> bool {
    let mut changed = false;
    for (k, &h) in EC_GPR.iter().enumerate() {
        let (b, a) = match h {
            31 => (before.__sp, after.__sp),
            29 => (before.__fp, after.__fp),
            r => (before.__x[r as usize], after.__x[r as usize]),
        };
        if a != b {
            c.gpr[k] = a;
            changed = true;
        }
    }
    if after.__pc != before.__pc {
        c.rip = after.__pc;
        changed = true;
    }
    // (the cpsr bits the guest's flags come from: NZCV and TF)
    const CPSR_FLAGS: u32 = 0xf000_0000 | 1 << 21;
    if (after.__cpsr ^ before.__cpsr) & CPSR_FLAGS != 0 {
        c.set_rflags(flags_from_cpsr(c.rflags(), after.__cpsr));
        changed = true;
    }
    for (k, &b) in before_v.iter().enumerate().take(16) {
        let v = after_v[k];
        if v != b {
            c.xmm[k] = [v as u64, (v >> 64) as u64];
            changed = true;
        }
    }
    // (MXCSR set in the context is not taken over: fpcr/fpsr are not compared)
    changed
}

/// i386 (WoW64): the guest state goes to the CPU area's I386_CONTEXT, which Wine reports for
/// the suspended thread; a context set meanwhile comes back from there.
unsafe fn deliver_i386(
    t: &mut XtThread,
    sig: libc::c_int,
    info: *mut libc::siginfo_t,
    ctx: *mut libc::c_void,
    n: Next,
    sig_guard: &mut Option<vmmate_x86::jit::SignalGuard>,
) {
    // SAFETY: TEB->TlsSlots[WOW64_TLS_CPURESERVED] (TEB + 0x1480 + 8) points at the CPU area:
    // WOW64_CPURESERVED (4 bytes), then the I386_CONTEXT.
    unsafe {
        let area = *((t.teb + 0x1480 + 8) as *const u64);
        if area == 0 {
            next(n, sig, info, ctx, sig_guard);
            return;
        }
        let c32 = &mut *((area + 4) as *mut [u8; I386_CONTEXT_SIZE]);
        let flags = u32::from_le_bytes(c32[0..4].try_into().unwrap());
        context_to_i386(&t.cpu, c32);
        // (through the thread's DebugCell: the run loop holds `&mut` of the emulator here)
        vmmate_x86::btcpu::debug_to_context(&t.dbg.load(), c32, false);
        let before = *c32;
        next(n, sig, info, ctx, sig_guard);
        if *c32 != before {
            // ContextFlags as Wine keeps them (all parts are valid in the CPU area)
            c32[0..4].copy_from_slice(&0x0001_002fu32.to_le_bytes());
            context_from_i386(&mut t.cpu, c32);
            // and the debug registers a debugger set there (hardware breakpoints)
            c32[0..4].copy_from_slice(&vmmate_x86::btcpu::CONTEXT_I386_DEBUG.to_le_bytes());
            if let Some(d) = vmmate_x86::btcpu::debug_from_context(c32, false) {
                t.dbg.store(d);
            }
        }
        c32[0..4].copy_from_slice(&flags.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vmmate_x86::state::reg;

    /// The ARM64EC view of a guest state and back: every GPR (RSP in sp, RBP in fp), RIP in
    /// pc, the flags cpsr carries (the others kept), XMM in v0-v15.
    #[test]
    fn ec_context_round_trip() {
        let mut c = vmmate_x86::CpuState::new();
        for k in 0..16 {
            c.gpr[k] = 0x0111_0000_0000_0000u64.wrapping_mul(k as u64 + 1) + k as u64;
            c.xmm[k] = [k as u64 * 3, !(k as u64)];
        }
        c.rip = 0x1_4000_1234;
        c.set_rflags(0x202 | fl::CF | fl::OF | fl::TF | fl::PF | fl::DF);
        // SAFETY: plain C structs.
        let (mut ss, mut ns): (
            libc::__darwin_arm_thread_state64,
            libc::__darwin_arm_neon_state64,
        ) = unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        cpu_to_ec(&c, &mut ss, &mut ns);
        assert_eq!(ss.__pc, c.rip);
        assert_eq!(ss.__sp, c.gpr[reg::RSP]);
        assert_eq!(ss.__fp, c.gpr[reg::RBP]);
        assert_eq!(ss.__x[8], c.gpr[reg::RAX]);
        assert_eq!(ss.__x[0], c.gpr[reg::RCX]);
        assert_eq!(ss.__cpsr, 1 << 29 | 1 << 28 | 1 << 21);
        let mut d = vmmate_x86::CpuState::new();
        d.set_rflags(0x202 | fl::PF | fl::DF | fl::ZF);
        ec_to_cpu(&ss, &ns, &mut d);
        assert_eq!(d.gpr, c.gpr);
        assert_eq!(d.rip, c.rip);
        assert_eq!(d.xmm, c.xmm);
        // CF/OF/TF from cpsr, ZF cleared by it, PF/DF kept (cpsr has no room for them)
        assert_eq!(d.rflags(), c.rflags());
    }

    /// A set context changes only what differs from the view it was read from: registers
    /// outside the mapping (x18) and fpcr/fpsr are not the guest's.
    #[test]
    fn a_set_context_applies_its_changes_only() {
        let mut c = vmmate_x86::CpuState::new();
        for k in 0..16 {
            c.gpr[k] = 0x100 + k as u64;
            c.xmm[k] = [k as u64, 0];
        }
        c.rip = 0x1_4000_0000;
        c.set_rflags(0x202);
        // SAFETY: plain C structs.
        let (mut ss, mut ns): (
            libc::__darwin_arm_thread_state64,
            libc::__darwin_arm_neon_state64,
        ) = unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        cpu_to_ec(&c, &mut ss, &mut ns);
        let (before, before_v) = (ss, ns.__v);
        let mut after = before;
        let mut after_v = before_v;
        after.__x[18] = 0xdead;
        assert!(!apply_ec(&mut c, &before, &before_v, &after, &after_v));
        after.__x[8] = 0xaaaa;
        after.__pc = 0x1_4000_2000;
        after.__cpsr |= 1 << 29;
        after_v[3] = 0x77 << 64 | 0x66;
        let mut d = c.clone();
        assert!(apply_ec(&mut d, &before, &before_v, &after, &after_v));
        assert_eq!(d.gpr[reg::RAX], 0xaaaa);
        assert_eq!(d.rip, 0x1_4000_2000);
        assert_ne!(d.rflags() & fl::CF, 0);
        assert_eq!(d.xmm[3], [0x66, 0x77]);
        for k in (0..16).filter(|&k| k != reg::RAX) {
            assert_eq!(d.gpr[k], c.gpr[k]);
        }
    }

    /// Where a set context resumes: x64 code goes to the emulator; ARM64EC code, the
    /// emulator's own code cache and kernel addresses do not.
    #[test]
    fn x64_targets() {
        assert!(is_x64_target(0x1_4000_1000));
        assert!(!is_x64_target(0));
        assert!(!is_x64_target(1 << 47));
    }
}
