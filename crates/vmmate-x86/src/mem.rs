//! Guest memory access. The guest shares the host address space (identity mapping: a guest
//! virtual address is the host virtual address), exactly as x86 code does inside an ARM64EC or
//! WoW64 process. All accesses are unaligned-tolerant, like x86.

use std::cell::Cell;
use std::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering,
};

/// Windows' fixed KUSER_SHARED_DATA address. A native arm64 macOS process cannot map below
/// 4 GB, so the arm64 Wine keeps it elsewhere (`WINE_USER_SHARED_DATA_ADDR`); x86-64 code that
/// reads it directly faults in generated code and the instruction is re-run in the interpreter,
/// whose reads go through this redirect. KUSER_SHARED_DATA is read-only to user mode on Windows,
/// so interpreter writes never redirect and fault at the guest address instead.
pub const KUSD: u64 = 0x7ffe_0000;
static KUSD_TARGET: AtomicU64 = AtomicU64::new(0);

/// Redirect interpreter reads from the KUSER_SHARED_DATA page to `target` (0 = off).
/// Writes never redirect: KUSER_SHARED_DATA is read-only to user mode on Windows.
pub fn set_kusd_redirect(target: u64) {
    KUSD_TARGET.store(target, Ordering::Relaxed);
}

/// Is `addr` inside the 4 KiB KUSER_SHARED_DATA page (`KUSD..KUSD+0x1000`)?
#[inline]
pub fn is_kusd_page(addr: u64) -> bool {
    addr >> 12 == KUSD >> 12
}

/// Is `addr` inside the (unmapped) KUSER_SHARED_DATA page while a redirect is set?
#[inline]
pub fn is_kusd(addr: u64) -> bool {
    is_kusd_page(addr) && KUSD_TARGET.load(Ordering::Relaxed) != 0
}

/// Do write-probing and atomic write paths need a volatile byte store at `addr` to fault as a
/// write (`ESR.WnR = 1`) on the unmapped KUSD page? Only while a redirect is set: without one the
/// page is ordinary host memory (or unmapped like any other address) and the store would zero a byte.
#[inline]
fn kusd_write_probe_needed(addr: u64) -> bool {
    is_kusd(addr)
}

#[inline]
fn xlat_read(addr: u64) -> u64 {
    if is_kusd_page(addr) {
        let t = KUSD_TARGET.load(Ordering::Relaxed);
        if t != 0 {
            return t + (addr & 0xfff);
        }
    }
    addr
}

/// Read `size` (1, 2, 4, 8) bytes at `addr`, zero-extended.
///
/// # Safety
/// `addr..addr+size` must be readable host memory.
#[inline]
pub unsafe fn read(addr: u64, size: u8) -> u64 {
    let addr = xlat_read(addr);
    // SAFETY: the caller guarantees `size` readable bytes at `addr` (after the KUSD redirect, whose
    // target page is mapped by whoever set it); unaligned reads are used
    unsafe {
        match size {
            1 => *(addr as *const u8) as u64,
            2 => (addr as *const u16).read_unaligned() as u64,
            4 => (addr as *const u32).read_unaligned() as u64,
            _ => (addr as *const u64).read_unaligned(),
        }
    }
}

/// # Safety
/// `addr..addr+size` must be writable host memory.
#[inline]
pub unsafe fn write(addr: u64, size: u8, v: u64) {
    // SAFETY: the caller guarantees `size` writable bytes at `addr`; unaligned writes are used.
    // Writes never redirect through KUSD_TARGET: KUSER_SHARED_DATA is read-only to user mode.
    unsafe {
        match size {
            1 => *(addr as *mut u8) = v as u8,
            2 => (addr as *mut u16).write_unaligned(v as u16),
            4 => (addr as *mut u32).write_unaligned(v as u32),
            _ => (addr as *mut u64).write_unaligned(v),
        }
    }
}

/// Fault now if the byte at `addr` is not writable, storing nothing: an atomic OR with 0 is a
/// write access that leaves the byte (and any other thread's concurrent store to it) as it is.
///
/// # Safety
/// `addr` is a guest address: a fault on it is the guest's (jit/fault.rs).
#[inline]
pub unsafe fn probe_write(addr: u64) {
    // SAFETY: the caller's contract. A redirected KUSD page is never mapped, so a plain volatile
    // byte store faults there and stores nothing. Elsewhere (no redirect included: the page may
    // then be ordinary memory) a 1-byte atomic OR with 0 leaves writable bytes untouched and has
    // no alignment requirement; jit/fault.rs counts its fault as a write (`atomic_rmw`) though
    // Apple Silicon reports ESR.WnR = 0 for an LSE atomic on an unmapped page.
    unsafe {
        if kusd_write_probe_needed(addr) {
            std::ptr::write_volatile(addr as *mut u8, 0);
            return;
        }
        AtomicU8::from_ptr(addr as *mut u8).fetch_or(0, Ordering::Relaxed);
    }
}

/// # Safety
/// 16 readable bytes at `addr`.
#[inline]
pub unsafe fn read128(addr: u64) -> [u64; 2] {
    // SAFETY: the caller guarantees 16 readable bytes at `addr`
    unsafe { [read(addr, 8), read(addr + 8, 8)] }
}

/// # Safety
/// 16 writable bytes at `addr`.
#[inline]
pub unsafe fn write128(addr: u64, v: [u64; 2]) {
    // SAFETY: the caller guarantees 16 writable bytes at `addr`
    unsafe {
        write(addr, 8, v[0]);
        write(addr + 8, 8, v[1]);
    }
}

/// Atomic compare-and-swap of `size` bytes (LOCK-prefixed instructions). Returns the old value.
/// A misaligned operand (a split lock on x86) is compared and swapped inside the aligned 8- or
/// 16-byte word that contains it (64-bit CAS or CASPAL on the whole word, the bytes around it
/// kept), so it stays atomic against aligned accesses of other threads; only an operand that
/// straddles a 16-byte boundary falls back to a plain read-compare-write (x86_atomics'
/// split counter lost increments).
///
/// # Safety
/// `addr..addr+size` must be writable host memory.
pub unsafe fn cas(addr: u64, size: u8, expected: u64, new: u64) -> u64 {
    // SAFETY: the caller's contract
    unsafe { cas_in::<true>(addr, size, expected, new) }
}

/// [`cas`] for native code that may run in a signal handler on a thread that never emulated
/// (jit::hostatomic, from Wine's SIGBUS hook): an operand across a 16-byte boundary takes the
/// striped lock alone, never a stop ([`split_locked`]), so nothing allocates, no thread-local
/// is touched and no other thread is waited for.
///
/// # Safety
/// As [`cas`].
pub unsafe fn cas_native(addr: u64, size: u8, expected: u64, new: u64) -> u64 {
    // SAFETY: the caller's contract
    unsafe { cas_in::<false>(addr, size, expected, new) }
}

/// [`cas`]; `STOP`: an operand across 16 bytes may stop the other emulated threads
/// ([`split_locked`]); without it ([`cas_native`]) the copy made for it reaches
/// [`split_native`] alone, so no code that touches a thread-local is reachable from it (the
/// signal TLS guard, scripts/check-signal-tls.py, walks this path from the fault handler).
unsafe fn cas_in<const STOP: bool>(addr: u64, size: u8, expected: u64, new: u64) -> u64 {
    if is_kusd_page(addr) {
        // SAFETY: KUSD is read-only/unmapped; fault as a write at the exact guest address
        // (LSE CAS/LDSET on an unmapped page reports WnR = 0 on Apple Silicon).
        unsafe { probe_write(addr) };
    }
    let aligned = addr.is_multiple_of(size as u64);
    // SAFETY: the caller guarantees `size` writable bytes at `addr`; the atomic forms below are used
    // only when `addr` is aligned to `size`
    unsafe {
        if !aligned {
            return cas_split::<STOP>(addr, size, expected, new);
        }
        let sc = Ordering::SeqCst;
        match size {
            1 => match AtomicU8::from_ptr(addr as *mut u8).compare_exchange(
                expected as u8,
                new as u8,
                sc,
                sc,
            ) {
                Ok(v) | Err(v) => v as u64,
            },
            2 => match AtomicU16::from_ptr(addr as *mut u16).compare_exchange(
                expected as u16,
                new as u16,
                sc,
                sc,
            ) {
                Ok(v) | Err(v) => v as u64,
            },
            4 => match AtomicU32::from_ptr(addr as *mut u32).compare_exchange(
                expected as u32,
                new as u32,
                sc,
                sc,
            ) {
                Ok(v) | Err(v) => v as u64,
            },
            _ => {
                match AtomicU64::from_ptr(addr as *mut u64).compare_exchange(expected, new, sc, sc)
                {
                    Ok(v) | Err(v) => v,
                }
            }
        }
    }
}

/// [`cas`] of a misaligned operand. Inside an aligned 8- or 16-byte word a host CAS on that
/// word covers it; across a 16-byte boundary [`split_locked`] does.
unsafe fn cas_split<const STOP: bool>(addr: u64, size: u8, expected: u64, new: u64) -> u64 {
    let m = size_mask(size);
    let (expected, new) = (expected & m, new & m);
    // SAFETY: the caller (`cas`) guarantees `size` writable bytes at `addr`; the aligned 8- or
    // 16-byte word that contains them is on the same page, so it is mapped and writable too, and
    // aligned for the atomic types (its other bytes are written back unchanged)
    unsafe {
        if (addr & 7) + size as u64 <= 8 {
            let w = addr & !7;
            let sh = 8 * (addr & 7) as u32;
            let a = AtomicU64::from_ptr(w as *mut u64);
            let mut cur = a.load(Ordering::SeqCst);
            loop {
                let old = (cur >> sh) & m;
                if old != expected {
                    return old;
                }
                let next = (cur & !(m << sh)) | (new << sh);
                match a.compare_exchange(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
                    Ok(_) => return old,
                    Err(seen) => cur = seen,
                }
            }
        }
        if (addr & 15) + size as u64 <= 16 {
            let w = addr & !15;
            let sh = 8 * (addr & 15) as u32;
            let wide = |v: [u64; 2]| v[0] as u128 | (v[1] as u128) << 64;
            let m128 = (m as u128) << sh;
            let mut cur = wide(cas128(w, [0, 0], [0, 0]));
            loop {
                let old = ((cur & m128) >> sh) as u64;
                if old != expected {
                    return old;
                }
                let next = (cur & !m128) | (new as u128) << sh;
                let seen = wide(cas128(
                    w,
                    [cur as u64, (cur >> 64) as u64],
                    [next as u64, (next >> 64) as u64],
                ));
                if seen == cur {
                    return old;
                }
                cur = seen;
            }
        }
        let f = |old| (old == expected).then_some(new);
        if STOP {
            split_locked(addr, size, f)
        } else {
            split_native(addr, size, f)
        }
    }
}

fn size_mask(size: u8) -> u64 {
    if size == 8 {
        u64::MAX
    } else {
        (1u64 << (8 * size as u32)) - 1
    }
}

/// A locked operation on an operand that crosses a 16-byte boundary, which no host atomic covers:
/// `f` gets the old value and returns the value to store
/// (None: nothing, a failed compare). Returns the old value. Counted once ([`SPLIT_LOCKS`]).
///
/// A striped spin lock (by the operand's 16-byte unit) always serializes it with other split
/// locked operations, native ones included ([`split_native`]). That alone lets an aligned locked
/// operation of another thread on the overlapping bytes be lost (audit B5), so with
/// [`split_lock_exact`] a caller inside `Emulator::run` also stops the other emulated
/// threads ([`stop_world`]) for its read and write, after taking the stripe (a stopper never
/// waits for a stripe, so the stripe and the stop cannot wait on each other).
/// No stop outside a run, above [`set_split_stop_rate`]'s rate, or after [`STOP_WAIT`]: then the
/// stripe alone. Native ARM64EC code is never stopped: its plain accesses to the same bytes are
/// not ordered with it.
///
/// Its first and last byte are probed for write access first: a fault (a read-only or unmapped
/// second page) then leaves with nothing held, nothing raised and nothing written, as on x86
/// (a stripe lock stayed held for good; REV-x86abi3-f3b5 H1: the stop flag
/// stayed raised and every emulated thread hung). An operand of at most 8 bytes spans two pages
/// at most.
///
/// # Safety
/// `addr..addr+size` must be guest memory (a fault there is the guest's).
unsafe fn split_locked(addr: u64, size: u8, f: impl FnOnce(u64) -> Option<u64>) -> u64 {
    // SAFETY: the caller's contract; nothing is held while the probes may fault
    unsafe {
        let last = addr.wrapping_add(size as u64 - 1);
        AtomicU8::from_ptr(addr as *mut u8).fetch_or(0, Ordering::Relaxed);
        AtomicU8::from_ptr(last as *mut u8).fetch_or(0, Ordering::Relaxed);
        count_split(addr, size);
        let try_stop = split_lock_exact() && in_run();
        if split_lock_exact() && !try_stop {
            SPLIT_UNSTOPPED.fetch_add(1, Ordering::Relaxed);
        }
        let l = &SPLIT[((addr >> 4) % 64) as usize];
        let depth = if try_stop {
            let d = DEPTH.with(|d| d.get());
            // (one a faulted operation left at this nesting first: it may be this very stripe)
            let _ = MINE.try_with(|m| m.release_stripe(d - 1));
            d
        } else {
            0
        };
        take_stripe(l, try_stop);
        // (a guest fault in the write below, the second page made read-only or unmapped by
        // another thread after the probes, or the thread's end from here on (a TerminateThread
        // that stop_world deferred is raised as it returns) leaves the stripe held: recorded,
        // it is let go at the run's exit, at a park point or at thread end)
        if try_stop {
            let _ = MINE.try_with(|m| m.stripe.set((l, depth)));
        }
        let exact = try_stop && under_rate() && stop_world();
        if exact {
            SPLIT_STOPS.fetch_add(1, Ordering::Relaxed);
        }
        let old = read(addr, size);
        #[cfg(feature = "test-hooks")]
        if exact {
            let h = SPLIT_HOLD_HOOK.swap(0, Ordering::SeqCst);
            if h != 0 {
                // (stored by a test with this signature; inside the block's unsafe)
                let h: extern "C" fn() = std::mem::transmute(h);
                h();
            }
            for _ in 0..SPLIT_HOLD.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        }
        if let Some(new) = f(old) {
            write(addr, size, new);
        }
        if exact {
            release_stop();
        }
        if try_stop {
            let _ = MINE.try_with(|m| m.stripe.set((std::ptr::null(), 0)));
        }
        l.store(false, Ordering::Release);
        old
    }
}

/// [`split_locked`] for native code ([`cas_native`], [`rmw_native`]): the stripe alone, with
/// atomics only (no thread-local, no allocation, no stop: it runs in Wine's SIGBUS hook, maybe on
/// a thread that never emulated; Gate79-1's signal TLS guard walks it). A stopper takes the same
/// stripe first, so this never runs inside another thread's stopped operation on the same unit.
///
/// # Safety
/// As [`split_locked`].
unsafe fn split_native(addr: u64, size: u8, f: impl FnOnce(u64) -> Option<u64>) -> u64 {
    // SAFETY: the caller's contract; nothing is held while the probes may fault
    unsafe {
        let last = addr.wrapping_add(size as u64 - 1);
        AtomicU8::from_ptr(addr as *mut u8).fetch_or(0, Ordering::Relaxed);
        AtomicU8::from_ptr(last as *mut u8).fetch_or(0, Ordering::Relaxed);
        count_split(addr, size);
        if split_lock_exact() {
            SPLIT_UNSTOPPED.fetch_add(1, Ordering::Relaxed);
        }
        let l = &SPLIT[((addr >> 4) % 64) as usize];
        let mut n = 0u32;
        while l.load(Ordering::Relaxed)
            || l.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
        {
            pause(&mut n);
        }
        let old = read(addr, size);
        if let Some(new) = f(old) {
            write(addr, size, new);
        }
        l.store(false, Ordering::Release);
        old
    }
}

/// Take [`split_locked`]'s stripe `l`. A thread inside a run (`in_run`) that has to wait shows
/// as parked while it does: it runs no guest code, and the holder may be a stopper waiting for
/// every running thread. If a stop was raised meanwhile (the stopper took this thread as
/// parked), it waits for it to end, the stripe held: no stopper waits for a stripe. Native
/// callers spin (atomics only: signal-safe).
fn take_stripe(l: &AtomicBool, in_run: bool) {
    let take = || {
        l.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    };
    if take() {
        return;
    }
    let mark = if in_run {
        let r = my_rec();
        // SAFETY: records are never freed.
        (!r.is_null())
            .then(|| unsafe { &*r })
            .filter(|r| !r.parked.load(Ordering::Relaxed))
    } else {
        None
    };
    if let Some(r) = mark {
        r.parked.store(true, Ordering::SeqCst);
    }
    let mut n = 0u32;
    while l.load(Ordering::Relaxed) || !take() {
        pause(&mut n);
    }
    if let Some(r) = mark {
        r.parked.store(false, Ordering::SeqCst);
        park();
    }
}

/// Is this thread inside `Emulator::run` ([`Inside`])? False on a thread whose thread-locals do
/// not exist yet (`jit::signals_ready`): [`DEPTH`] is then not read, so a signal handler there
/// allocates nothing.
fn in_run() -> bool {
    crate::jit::signals_ready() && DEPTH.with(|d| d.get() > 0)
}

/// [`stop_world`]s allowed per second, process-wide ([`set_split_stop_rate`]).
static STOP_RATE: AtomicU32 = AtomicU32::new(u32::MAX);
/// The second [`RATE_N`] counts in, and the stops tried in it.
static RATE_SEC: AtomicU64 = AtomicU64::new(0);
static RATE_N: AtomicU32 = AtomicU32::new(0);

/// At most `per_sec` split locked operations a second stop the other threads (each costs
/// about 53 us and kicks every thread; a misaligned CRITICAL_SECTION entered
/// in a loop would stop the process on every enter); the rest take the striped lock alone
/// ([`SPLIT_RATE_CAPPED`]), which is exact against other split locked operations. Unlimited by
/// default; the engine sets it (`VMMATE_X86_SPLIT_LOCK_RATE`).
pub fn set_split_stop_rate(per_sec: u32) {
    STOP_RATE.store(per_sec, Ordering::Relaxed);
}

/// Under [`set_split_stop_rate`]'s rate this second (counts this try)? The window turns over
/// with a racy reset: approximate, never more than about twice the rate.
fn under_rate() -> bool {
    let rate = STOP_RATE.load(Ordering::Relaxed);
    if rate == u32::MAX {
        return true;
    }
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a plain clock read into a local.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    let sec = ts.tv_sec as u64;
    let w = RATE_SEC.load(Ordering::Relaxed);
    if w != sec
        && RATE_SEC
            .compare_exchange(w, sec, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        RATE_N.store(0, Ordering::Relaxed);
    }
    if RATE_N.fetch_add(1, Ordering::Relaxed) < rate {
        return true;
    }
    SPLIT_RATE_CAPPED.fetch_add(1, Ordering::Relaxed);
    false
}

/// [`split_locked`]'s striped spin locks (by the operand's 16-byte unit).
static SPLIT: [AtomicBool; 64] = [const { AtomicBool::new(false) }; 64];

/// Locked operations on an operand that crosses a 16-byte boundary ([`split_locked`]), by the
/// boundaries it crosses (`VMMATE_X86_STATS`): [`SPLIT_16`], [`SPLIT_LINE64`] (an x86 cache
/// line, what the program and Windows see as a split lock), [`SPLIT_LINE128`] (an Apple cache
/// line, what the host pays for), [`SPLIT_PAGE4K`] (a guest page), [`SPLIT_PAGE16K`] (an Apple
/// host page). Each operand counts at every boundary it crosses, so the counts nest. Once per
/// instruction (a locked read-modify-write runs whole inside one [`split_locked`]); nothing on
/// the aligned path.
pub static SPLIT_LOCKS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// [`SPLIT_LOCKS`] index: crosses a 16-byte boundary (every split locked operation).
pub const SPLIT_16: usize = 0;
/// [`SPLIT_LOCKS`] index: crosses a 64-byte boundary.
pub const SPLIT_LINE64: usize = 1;
/// [`SPLIT_LOCKS`] index: crosses a 128-byte boundary.
pub const SPLIT_LINE128: usize = 2;
/// [`SPLIT_LOCKS`] index: crosses a 4 KiB boundary.
pub const SPLIT_PAGE4K: usize = 3;
/// [`SPLIT_LOCKS`] index: crosses a 16 KiB boundary.
pub const SPLIT_PAGE16K: usize = 4;

/// [`SPLIT_LOCKS`] for the `size` bytes at `addr` (the guest address).
fn count_split(addr: u64, size: u8) {
    let last = addr.wrapping_add(size as u64 - 1);
    for (k, b) in [16u64, 64, 128, 0x1000, 0x4000].into_iter().enumerate() {
        if addr / b != last / b {
            SPLIT_LOCKS[k].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// `jit::Config::split_lock_exact` for the process ([`set_split_lock_exact`]).
static SPLIT_EXACT: AtomicBool = AtomicBool::new(false);
/// Raised by the one thread whose split locked operation holds the others stopped.
static STOP: AtomicBool = AtomicBool::new(false);
/// Split locked operations done with every other emulated thread stopped, and those that gave
/// up waiting ([`STOP_WAIT`]) and took the striped lock instead.
pub static SPLIT_STOPS: AtomicU64 = AtomicU64::new(0);
pub static SPLIT_STOP_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
/// Split locked operations under [`split_lock_exact`] that took the striped lock alone because
/// they were over [`set_split_stop_rate`]'s rate.
pub static SPLIT_RATE_CAPPED: AtomicU64 = AtomicU64::new(0);
/// Split locked operations under [`split_lock_exact`] that took the striped lock alone because
/// they came from native code or from outside a run ([`cas_native`]).
pub static SPLIT_UNSTOPPED: AtomicU64 = AtomicU64::new(0);
/// Records taken by threads ([`my_rec`]): a signal handler on a thread that never emulated
/// takes none (the hostatomic path; tests/split_lock_signal.rs).
pub static REC_TAKES: AtomicU64 = AtomicU64::new(0);
/// `jit::Config::split_asym` for the process ([`set_split_asym`]).
static SPLIT_ASYM: AtomicBool = AtomicBool::new(false);
/// Under [`set_split_asym`]: the barriers [`all_stopped`] tried (one per thread whose byte read
/// clear on macOS, one per stop on Linux; those that found the thread gone or failed included),
/// those that found the thread gone, and those that failed (the thread then counts as running).
pub static SPLIT_ASYM_BARRIERS: AtomicU64 = AtomicU64::new(0);
pub static SPLIT_ASYM_DEAD: AtomicU64 = AtomicU64::new(0);
pub static SPLIT_ASYM_FAILS: AtomicU64 = AtomicU64::new(0);
/// (test hook: [`all_stopped`] makes no barrier, tests/split_lock_native.rs's mutation arm)
#[cfg(feature = "test-hooks")]
pub static SPLIT_ASYM_SKIP: AtomicBool = AtomicBool::new(false);
/// Test hook: spins a stopped split locked operation makes between its read and its write,
/// widening the window a thread wrongly taken as stopped has to land in
/// (tests/split_lock_native.rs).
#[cfg(feature = "test-hooks")]
pub static SPLIT_HOLD: AtomicU32 = AtomicU32::new(0);
/// Test hook: called once (`extern "C" fn()`; 0: none, cleared when called) by the next
/// stopped split locked operation between its read and its write (tests/split_lock_native.rs).
#[cfg(feature = "test-hooks")]
pub static SPLIT_HOLD_HOOK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Test hook: parks that waited for a raised stop flag ([`park`]), counted before the thread
/// shows as parked.
#[cfg(feature = "test-hooks")]
pub static PARKS: AtomicU64 = AtomicU64::new(0);
/// How long a split locked operation waits for the other threads to stop.
const STOP_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

/// One emulated thread as stoppers see it: a list of records, each taken by one thread at a
/// time, given back when the thread ends and never freed, so a stopper may read any of them.
/// Each on its own 128-byte line: its thread writes it at every entry to and exit from
/// `Emulator::run`.
#[repr(align(128))]
struct Rec {
    next: AtomicPtr<Rec>,
    taken: AtomicBool,
    /// While its thread is inside `Emulator::run`: that run's `CpuState::pending` byte 1, set
    /// while the thread runs emulated code and clear while generated code is in an inline call
    /// to native code (jit's ec_call and resume stubs; xtajit sets it for the whole run); null
    /// outside. Read by stoppers inside [`SCANNING`].
    running: AtomicPtr<u8>,
    /// At a park point ([`park`]), waiting for its own turn to stop the others, or at a
    /// suspension's safe point ([`parked_while`]).
    parked: AtomicBool,
    /// The thread's own send right (`mach_thread_self`, taken with the record in [`my_rec`]),
    /// for [`thread_barrier`]; given back by `Drop for Mine` once no stopper reads the record.
    #[cfg(target_vendor = "apple")]
    port: AtomicU32,
}

static RECS: AtomicPtr<Rec> = AtomicPtr::new(std::ptr::null_mut());
/// Stoppers reading [`Rec::running`]'s bytes: a thread that leaves `Emulator::run` waits for
/// none to be left before its `CpuState` may go away.
static SCANNING: AtomicU64 = AtomicU64::new(0);

/// This thread's [`Rec`] and state; its destructor (thread exit, also TerminateThread's
/// pthread_exit from a signal handler, which skips `Drop for Inside`) gives everything back
/// (review REV-x86abi3-f3b5 M3: a thread that died inside run made every later stop time out,
/// a stopper that died left the stop raised). Atomics only.
struct Mine {
    rec: Cell<*const Rec>,
    /// This thread holds [`STOP`].
    stopper: Cell<bool>,
    /// The [`SPLIT`] stripe this thread holds across a split locked operation's read and write
    /// inside a run (null: none), and the run nesting ([`DEPTH`]) it was taken at.
    stripe: Cell<(*const AtomicBool, u32)>,
}

impl Mine {
    /// Let go of a stripe a split locked operation left held ([`Mine::stripe`]), when it was
    /// taken at a nesting deeper than `depth`: a run nested in a signal handler that
    /// interrupted the operation (deeper) leaves it alone.
    fn release_stripe(&self, depth: u32) {
        let (l, d) = self.stripe.get();
        if l.is_null() || d <= depth {
            return;
        }
        self.stripe.set((std::ptr::null(), 0));
        // SAFETY: one of the static SPLIT stripes, held by this thread.
        unsafe { &*l }.store(false, Ordering::Release);
    }
}

impl Drop for Mine {
    fn drop(&mut self) {
        self.release_stripe(0);
        if self.stopper.get() {
            STOP.store(false, Ordering::SeqCst);
        }
        let r = self.rec.get();
        if r.is_null() {
            return;
        }
        // SAFETY: records are never freed.
        let r = unsafe { &*r };
        r.running.store(std::ptr::null_mut(), Ordering::SeqCst);
        wait_scanners();
        // SAFETY: the send right my_rec took for this thread; no stopper uses it any more.
        #[cfg(target_vendor = "apple")]
        unsafe {
            mach_port_deallocate(mach_task_self_, r.port.swap(0, Ordering::Relaxed))
        };
        r.parked.store(false, Ordering::SeqCst);
        r.taken.store(false, Ordering::Release);
    }
}

thread_local! {
    static MINE: Mine = const {
        Mine {
            rec: Cell::new(std::ptr::null()),
            stopper: Cell::new(false),
            stripe: Cell::new((std::ptr::null(), 0)),
        }
    };
    /// Nesting of `Emulator::run` on this thread (a guest callback from native code runs it
    /// again): the record's `running` is set by the outermost one. No destructor, so a read on
    /// a thread whose thread-locals exist allocates nothing ([`in_run`]).
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// This thread's record, taken now if it has none (null while its thread-locals are going away).
fn my_rec() -> *const Rec {
    MINE.try_with(|m| {
        if m.rec.get().is_null() {
            let r = take_rec();
            // SAFETY: records are never freed; a Mach trap (before the record's running is
            // stored, which orders it for stoppers).
            #[cfg(target_vendor = "apple")]
            unsafe { &*r }
                .port
                .store(unsafe { mach_thread_self() }, Ordering::Relaxed);
            m.rec.set(r);
        }
        m.rec.get()
    })
    .unwrap_or(std::ptr::null())
}

fn take_rec() -> *const Rec {
    REC_TAKES.fetch_add(1, Ordering::Relaxed);
    let mut p = RECS.load(Ordering::Acquire);
    while !p.is_null() {
        // SAFETY: records are never freed.
        let r = unsafe { &*p };
        if !r.taken.load(Ordering::Relaxed)
            && r.taken
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            return r;
        }
        p = r.next.load(Ordering::Acquire);
    }
    let r: &'static Rec = Box::leak(Box::new(Rec {
        next: AtomicPtr::new(std::ptr::null_mut()),
        taken: AtomicBool::new(true),
        running: AtomicPtr::new(std::ptr::null_mut()),
        parked: AtomicBool::new(false),
        #[cfg(target_vendor = "apple")]
        port: AtomicU32::new(0),
    }));
    let mut head = RECS.load(Ordering::Relaxed);
    loop {
        r.next.store(head, Ordering::Relaxed);
        match RECS.compare_exchange_weak(
            head,
            r as *const Rec as *mut Rec,
            Ordering::Release,
            Ordering::Relaxed,
        ) {
            Ok(_) => return r,
            Err(h) => head = h,
        }
    }
}

fn wait_scanners() {
    while SCANNING.load(Ordering::SeqCst) != 0 {
        std::hint::spin_loop();
    }
}

/// Make split locked operations exact against every other emulated thread (audit B5,
/// `VMMATE_X86_SPLIT_LOCK_EXACT`, on unless 0): see [`stop_world`]. Process-wide; set from the
/// Config each emulator is made with (the host gives them all the same one; a thread already
/// inside run when it is turned on is not waited for until it enters again).
pub fn set_split_lock_exact(on: bool) {
    SPLIT_EXACT.store(on, Ordering::Relaxed);
}

/// [`set_split_lock_exact`]'s value.
pub fn split_lock_exact() -> bool {
    SPLIT_EXACT.load(Ordering::Relaxed)
}

/// Generated code under [`split_lock_exact`] has no DMB where it returns from native code
/// (`jit::Config::split_asym`, `VMMATE_X86_SPLIT_ASYM`, off unless
/// 1): [`all_stopped`] then makes each thread whose byte it read clear run a barrier, and reads
/// the byte again. Process-wide, set by each translator before it builds its
/// stubs (`jit::Jit::new`, which asserts it in debug builds); once on it stays on, so
/// stoppers keep the barrier while any cache built without the DMB runs. No effect where the
/// host has no such barrier ([`split_asym_ready`]).
pub fn set_split_asym(on: bool) {
    if on && split_asym_ready() {
        SPLIT_ASYM.store(true, Ordering::Relaxed);
    }
}

/// [`set_split_asym`]'s value: stoppers make the barrier.
pub fn split_asym() -> bool {
    SPLIT_ASYM.load(Ordering::Relaxed)
}

/// Can a stopper make another thread run a full barrier: `thread_get_register_pointer_values`
/// on macOS ([`thread_barrier`]), membarrier's private expedited command on Linux once this
/// process registered for it (not on old kernels or under qemu-user). Without it the stubs keep
/// their DMB.
pub fn split_asym_ready() -> bool {
    #[cfg(target_os = "linux")]
    {
        static READY: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *READY.get_or_init(|| {
            // SAFETY: membarrier takes no pointers.
            unsafe {
                let cmds = libc::syscall(libc::SYS_membarrier, libc::MEMBARRIER_CMD_QUERY, 0, 0);
                cmds >= 0
                    && cmds & libc::MEMBARRIER_CMD_PRIVATE_EXPEDITED as libc::c_long != 0
                    && libc::syscall(
                        libc::SYS_membarrier,
                        libc::MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED,
                        0,
                        0,
                    ) == 0
            }
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        cfg!(target_vendor = "apple")
    }
}

#[cfg(target_vendor = "apple")]
unsafe extern "C" {
    static mach_task_self_: libc::mach_port_t;
    fn mach_thread_self() -> libc::mach_port_t;
    fn mach_port_deallocate(task: libc::mach_port_t, name: libc::mach_port_t) -> libc::c_int;
    fn thread_get_register_pointer_values(
        thread: libc::mach_port_t,
        sp: *mut usize,
        length: *mut usize,
        values: *mut usize,
    ) -> libc::c_int;
}

/// What [`thread_barrier`] found.
#[cfg(target_vendor = "apple")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Barrier {
    /// The thread ran a full barrier before the call returned.
    Done,
    /// The thread is gone or ending (MACH_SEND_INVALID_DEST, KERN_TERMINATED): it runs no
    /// guest code.
    Gone,
    Failed,
}

/// Make the thread behind `port` (a send right) run a full barrier before this returns: the
/// kernel stops it to read its registers, which drains its store buffer (.NET's
/// FlushProcessWriteBuffers on macOS, Wine's NtFlushProcessWriteBuffers there). A Mach call that
/// allocates nothing, so stop_world may make it under DeferSignals.
#[cfg(target_vendor = "apple")]
fn thread_barrier(port: libc::mach_port_t) -> Barrier {
    if port == 0 {
        return Barrier::Failed;
    }
    let (mut sp, mut n, mut regs) = (0usize, 128usize, [0usize; 128]);
    // SAFETY: the out pointers are this frame's, `n` the array's length.
    match unsafe { thread_get_register_pointer_values(port, &mut sp, &mut n, regs.as_mut_ptr()) } {
        0 => Barrier::Done,
        0x1000_0003 | 37 => Barrier::Gone,
        _ => Barrier::Failed,
    }
}

/// Make every thread of this process run a full barrier before this returns (Linux
/// membarrier, registered by [`split_asym_ready`]).
#[cfg(target_os = "linux")]
fn process_barrier() -> bool {
    // SAFETY: membarrier takes no pointers.
    unsafe {
        libc::syscall(
            libc::SYS_membarrier,
            libc::MEMBARRIER_CMD_PRIVATE_EXPEDITED,
            0,
            0,
        ) == 0
    }
}

/// A thread inside `Emulator::run` under [`split_lock_exact`], seen by stoppers until dropped.
pub struct Inside {
    /// The run's `CpuState::pending` byte 1, when this run set it (and clears it again).
    set: *mut u8,
}

impl Inside {
    /// Show this thread to stoppers (None with the switch off), stopped first while another
    /// thread's split locked operation runs. `cpu`'s pending byte 1 is set for the run when it
    /// is clear (xtajit sets it for its whole run itself).
    pub fn enter(cpu: &mut crate::CpuState) -> Option<Inside> {
        if !split_lock_exact() {
            return None;
        }
        let byte = (&raw mut cpu.pending).cast::<u8>().wrapping_add(1);
        let set = if cpu.pending_byte(1) == 0 {
            cpu.set_pending_byte(1, 1);
            byte
        } else {
            std::ptr::null_mut()
        };
        // this thread's thread-locals (MINE among them) made with the suspend and exit signals
        // blocked, so in_run may read DEPTH from a signal handler
        crate::jit::make_signals_ready(|| {
            my_rec();
        });
        let r = my_rec();
        // SAFETY: records are never freed.
        let rec = (!r.is_null()).then(|| unsafe { &*r });
        DEPTH.with(|d| {
            if d.get() > 0 && rec.is_some_and(|r| abandoned(r.running.load(Ordering::SeqCst))) {
                d.set(0);
            }
            d.set(d.get() + 1);
            if d.get() == 1
                && let Some(r) = rec
            {
                r.running.store(byte, Ordering::SeqCst);
            }
        });
        // the byte (set here, or by the host just before a nested run) before the stop flag's
        // load: a stopper that read it clear has raised the flag before this load
        std::sync::atomic::fence(Ordering::SeqCst);
        park();
        Some(Inside { set })
    }
}

/// Was the run that set this thread's record (its pending byte `b`) left for good, its host
/// frames abandoned (continuation style: generated code returned into ARM64EC code)
/// rather than still under this one (an inline native call that calls back)? Its byte is then
/// clear, and its `CpuState` has neither a host stack in generated code (`host_sp`) nor one
/// saved by an inline native call (`saved_sp`); null: its state was freed (`forget_running`).
/// Such a run's [`Inside`] is never dropped (the depth stayed raised, so
/// later runs were not shown to stoppers).
fn abandoned(b: *mut u8) -> bool {
    if b.is_null() {
        return true;
    }
    let cpu = b
        .wrapping_sub(1)
        .wrapping_sub(std::mem::offset_of!(crate::CpuState, pending))
        .cast::<crate::CpuState>();
    // SAFETY: the state of an outer run on this thread, alive until forget_running clears the
    // record (which nulls b); only this thread writes these fields.
    unsafe {
        std::ptr::read_volatile(b) == 0
            && std::ptr::read_volatile(&raw const (*cpu).host_sp) == 0
            && std::ptr::read_volatile(&raw const (*cpu).saved_sp) == 0
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        let depth = DEPTH.with(|d| {
            d.set(d.get().saturating_sub(1));
            d.get()
        });
        let _ = MINE.try_with(|m| {
            let r = m.rec.get();
            m.release_stripe(depth);
            if depth == 0 && m.stopper.get() {
                release_stop();
            }
            if depth == 0 && !r.is_null() {
                // SAFETY: records are never freed.
                unsafe { &*r }
                    .running
                    .store(std::ptr::null_mut(), Ordering::SeqCst);
                // (no stopper reads the CpuState once this returns)
                wait_scanners();
            }
        });
        if !self.set.is_null() {
            // SAFETY: byte 1 of the run's CpuState, alive for the run.
            unsafe { std::ptr::write_volatile(self.set, 0) };
        }
    }
}

/// At an instruction boundary of an emulated thread (the JIT's run loop, between the
/// interpreter's instructions, entry to `Emulator::run`): wait while another thread's split
/// locked operation holds the world stopped. A load and a branch when none does.
pub fn park() {
    if !STOP.load(Ordering::SeqCst) {
        return;
    }
    if release_stale_stop() {
        return;
    }
    let r = my_rec();
    // SAFETY: records are never freed.
    let r = (!r.is_null()).then(|| unsafe { &*r });
    // (already parked further out on this thread, a signal handler's nested run: stay so)
    let mark = r.filter(|r| !r.parked.load(Ordering::Relaxed));
    #[cfg(feature = "test-hooks")]
    PARKS.fetch_add(1, Ordering::Relaxed);
    loop {
        if let Some(r) = mark {
            r.parked.store(true, Ordering::SeqCst);
        }
        let mut n = 0u32;
        while STOP.load(Ordering::SeqCst) {
            pause(&mut n);
        }
        if let Some(r) = mark {
            r.parked.store(false, Ordering::SeqCst);
        }
        // (a stopper that raised the flag again saw this thread parked: park again)
        if !STOP.load(Ordering::SeqCst) {
            return;
        }
    }
}

/// `f` with this thread shown as parked (the JIT run loop's suspension safe point: a thread
/// suspended there by the host is at an instruction boundary and runs nothing until it is
/// resumed), then [`park`].
pub fn parked_while<T>(f: impl FnOnce() -> T) -> T {
    let r = my_rec();
    // SAFETY: records are never freed.
    let r = (!r.is_null()).then(|| unsafe { &*r });
    let mark = r.filter(|r| !r.parked.load(Ordering::Relaxed));
    if let Some(r) = mark {
        r.parked.store(true, Ordering::SeqCst);
    }
    let v = f();
    if let Some(r) = mark {
        r.parked.store(false, Ordering::SeqCst);
    }
    park();
    v
}

/// `cpu` is about to be freed (`jit::fault::forget_cpu`), possibly from inside a run that never
/// returns (ExitThread from an inline native call reaches the host's thread term with the run's
/// [`Inside`] still alive): no record may point at its pending byte, and no stopper still reads
/// it once this returns.
pub(crate) fn forget_running(cpu: *mut crate::CpuState) {
    let byte = cpu
        .wrapping_byte_add(std::mem::offset_of!(crate::CpuState, pending))
        .cast::<u8>()
        .wrapping_add(1);
    let mut p = RECS.load(Ordering::Acquire);
    let mut hit = false;
    while !p.is_null() {
        // SAFETY: records are never freed.
        let r = unsafe { &*p };
        hit |= r
            .running
            .compare_exchange(
                byte,
                std::ptr::null_mut(),
                Ordering::SeqCst,
                Ordering::Relaxed,
            )
            .is_ok();
        p = r.next.load(Ordering::Acquire);
    }
    if hit {
        wait_scanners();
    }
}

/// One step of a wait for other threads: a spin first, then the CPU given away.
fn pause(n: &mut u32) {
    *n += 1;
    if *n < 64 {
        std::hint::spin_loop();
    } else {
        std::thread::yield_now();
    }
}

/// Stop every other thread running emulated code for a split locked operation, as x86's bus
/// lock stops every other core's access: one stopper at a time (a thread waiting for its turn
/// shows as parked), the stop flag raised, every thread in generated code kicked to its run
/// loop (`fault::kick_all_running`), where it parks at its next block entry; a thread in the
/// interpreter parks before its next instruction, one entering `Emulator::run` at its entry.
/// True once every other thread inside `Emulator::run` is parked or in native code (its
/// `CpuState::pending` byte 1 clear: an inline call to ARM64EC code, a host wait there), with the
/// flag still raised: the caller does its read and write, then [`release_stop`]. False after
/// [`STOP_WAIT`], the flag lowered: a thread busy in the emulator's own code for that long
/// (a long translation, a native-bound i386 export that blocks).
///
/// A host suspension (SuspendThread) cannot hold the stopper with the flag raised: the stopper
/// is inside the emulator (pending byte 1 set), where xtajit's suspend handler only records the
/// request and serves it at the next block entry, after the release (REV-x86abi3-f3b5 M2). A
/// thread suspended at that safe point shows as parked ([`parked_while`]).
///
/// The hole that remains: native code (and the emulator's own Rust code between runs) is not
/// stopped; its accesses to the same bytes can still land between the read and the write.
fn stop_world() -> bool {
    // SIGUSR1 and SIGQUIT (a host suspension, TerminateThread) wait until this returns: a thread
    // ended in here would leave SCANNING or the kickers' count raised (every later run exit
    // and thread end spinning) or the stop flag raised with no stopper recorded (review B5/F3
    // M1); once it returns, the stop is this thread's (Mine::stopper) and its end lowers it
    let _defer = crate::jit::DeferSignals::new();
    let me = my_rec();
    // SAFETY: records are never freed.
    let mine = (!me.is_null()).then(|| unsafe { &*me });
    let mark = mine.filter(|r| !r.parked.load(Ordering::Relaxed));
    if let Some(r) = mark {
        r.parked.store(true, Ordering::SeqCst);
    }
    let mut n = 0u32;
    while STOP
        .compare_exchange_weak(false, true, Ordering::SeqCst, Ordering::Relaxed)
        .is_err()
    {
        pause(&mut n);
    }
    let _ = MINE.try_with(|m| m.stopper.set(true));
    if let Some(r) = mark {
        r.parked.store(false, Ordering::SeqCst);
    }
    crate::jit::fault::kick_all_running();
    std::sync::atomic::fence(Ordering::SeqCst);
    let deadline = std::time::Instant::now() + STOP_WAIT;
    let mut n = 0u32;
    loop {
        if all_stopped(me) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            release_stop();
            SPLIT_STOP_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        pause(&mut n);
    }
}

/// At a park point or a run's exit, where no split locked operation is under way: a stop this
/// thread still holds was left by a guest fault between [`split_locked`]'s probes and its write
/// (another thread made the page read-only or unmapped it); lowered here. True if it was. A
/// stripe left the same way at this nesting or an inner one is let go too.
fn release_stale_stop() -> bool {
    let stale = MINE
        .try_with(|m| {
            m.release_stripe(DEPTH.with(|d| d.get()).saturating_sub(1));
            m.stopper.get()
        })
        .unwrap_or(false);
    if stale {
        release_stop();
    }
    stale
}

/// Take this thread's record now (thread set-up), so that no later first use allocates it in a
/// signal handler.
pub fn prepare_thread() {
    my_rec();
}

/// Lower [`STOP`] after [`stop_world`].
fn release_stop() {
    let _ = MINE.try_with(|m| m.stopper.set(false));
    STOP.store(false, Ordering::SeqCst);
}

/// Is every thread inside `Emulator::run` but `me` parked or in native code?
///
/// Under [`set_split_asym`] the stubs order no store of a thread's byte (back from native
/// code) before its next look at the kick or the stop flag, so a byte read clear proves nothing
/// alone: once the first pass finds every thread stopped, each thread whose byte read clear
/// runs a barrier and its byte is read again (membarrier's argument: a barrier before the store
/// lets the thread see the kick and the flag, raised before this; one after it shows the byte
/// set to the read after the barrier).
fn all_stopped(me: *const Rec) -> bool {
    SCANNING.fetch_add(1, Ordering::SeqCst);
    let recs = || {
        // SAFETY: records are never freed.
        std::iter::successors(
            unsafe { RECS.load(Ordering::Acquire).as_ref() },
            |r| unsafe { r.next.load(Ordering::Acquire).as_ref() },
        )
    };
    // (None: not inside a run, `me` or parked; else whether its byte is set)
    let busy = |r: &Rec| {
        let b = r.running.load(Ordering::SeqCst);
        if std::ptr::eq(r, me) || b.is_null() || r.parked.load(Ordering::SeqCst) {
            return None;
        }
        // SAFETY: a running byte is the pending byte of a CpuState its thread keeps alive
        // until it has cleared the pointer and seen SCANNING at 0 (a single-byte access).
        Some(unsafe { AtomicU8::from_ptr(b) }.load(Ordering::SeqCst) != 0)
    };
    let mut all = recs().all(|r| busy(r) != Some(true));
    #[cfg(feature = "test-hooks")]
    let asym = SPLIT_ASYM.load(Ordering::Relaxed) && !SPLIT_ASYM_SKIP.load(Ordering::Relaxed);
    #[cfg(not(feature = "test-hooks"))]
    let asym = SPLIT_ASYM.load(Ordering::Relaxed);
    if all && asym {
        #[cfg(target_vendor = "apple")]
        {
            all = recs().all(|r| match busy(r) {
                None => true,
                Some(true) => false,
                Some(false) => {
                    SPLIT_ASYM_BARRIERS.fetch_add(1, Ordering::Relaxed);
                    match thread_barrier(r.port.load(Ordering::Relaxed)) {
                        Barrier::Done => busy(r) != Some(true),
                        Barrier::Gone => {
                            SPLIT_ASYM_DEAD.fetch_add(1, Ordering::Relaxed);
                            true
                        }
                        Barrier::Failed => {
                            SPLIT_ASYM_FAILS.fetch_add(1, Ordering::Relaxed);
                            false
                        }
                    }
                }
            });
        }
        #[cfg(target_os = "linux")]
        {
            SPLIT_ASYM_BARRIERS.fetch_add(1, Ordering::Relaxed);
            all = if process_barrier() {
                recs().all(|r| busy(r) != Some(true))
            } else {
                SPLIT_ASYM_FAILS.fetch_add(1, Ordering::Relaxed);
                false
            };
        }
    }
    SCANNING.fetch_sub(1, Ordering::SeqCst);
    all
}

/// Atomic 16-byte compare-and-swap (CMPXCHG16B) with LSE CASPAL; `addr` 16-byte aligned.
/// Returns the old value (equal to `expected` on success).
///
/// # Safety
/// 16 writable, 16-byte aligned bytes at `addr`.
pub unsafe fn cas128(addr: u64, expected: [u64; 2], new: [u64; 2]) -> [u64; 2] {
    if is_kusd_page(addr) {
        // SAFETY: KUSD is read-only/unmapped; fault as a write at `addr`.
        unsafe { probe_write(addr) };
    }
    let (mut lo, mut hi) = (expected[0], expected[1]);
    // SAFETY: caller's contract; CASPAL uses the even register pairs x0:x1 and x2:x3.
    unsafe {
        std::arch::asm!(
            ".arch_extension lse",
            "caspal x0, x1, x2, x3, [x4]",
            inout("x0") lo,
            inout("x1") hi,
            in("x2") new[0],
            in("x3") new[1],
            in("x4") addr,
            options(nostack),
        );
    }
    [lo, hi]
}

/// Atomic read-modify-write with `f` (CAS loop). Returns (old, new).
///
/// # Safety
/// `addr..addr+size` must be writable host memory.
pub unsafe fn rmw(addr: u64, size: u8, f: impl FnMut(u64) -> u64) -> (u64, u64) {
    // SAFETY: the caller's contract
    unsafe { rmw_in::<true>(addr, size, f) }
}

/// [`rmw`] for native code, as [`cas_native`]: never a stop.
///
/// # Safety
/// As [`rmw`].
pub unsafe fn rmw_native(addr: u64, size: u8, f: impl FnMut(u64) -> u64) -> (u64, u64) {
    // SAFETY: the caller's contract
    unsafe { rmw_in::<false>(addr, size, f) }
}

/// [`rmw`]; `STOP` as in [`cas_in`].
unsafe fn rmw_in<const STOP: bool>(
    addr: u64,
    size: u8,
    mut f: impl FnMut(u64) -> u64,
) -> (u64, u64) {
    // SAFETY: the caller guarantees `size` writable bytes at `addr`
    unsafe {
        if is_kusd_page(addr) {
            // Fault as a write at `addr` before reading or atomic RMW, with or without redirect.
            probe_write(addr);
        }
        if (addr & 15) + size as u64 > 16 {
            // (whole inside one split locked operation: one stop, never a retry)
            let mut new = 0;
            let g = |old| {
                new = f(old);
                Some(new)
            };
            let old = if STOP {
                split_locked(addr, size, g)
            } else {
                split_native(addr, size, g)
            };
            return (old, new);
        }
        let mut old = read(addr, size);
        loop {
            let new = f(old);
            let seen = cas_in::<STOP>(addr, size, old, new);
            if seen == old {
                return (old, new);
            }
            old = seen;
        }
    }
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;

    /// A thread T storing its iteration count and loading a flag in a loop with no fence (what
    /// the stubs do with `Config::split_asym`: STR, then LDR of another word), and a stopper S
    /// that for each round r stores r to the flag, a DMB, the barrier on T when `barrier`,
    /// then loads T's count. T's last iteration that loaded a flag below r came before the
    /// barrier's point in T (its later loads see r), so its store is visible to S's load after
    /// the barrier. A round fails when S's load shows an older count than that iteration's.
    /// Without the barrier a round fails only when T's store still sat in its store buffer
    /// (ARMv8 is multi-copy atomic: once S's load is performed, T's loads see r), the store
    /// buffering the DMB forbids. (checked rounds, failed rounds); a round T skipped is not
    /// checked.
    fn sb_rounds(n: u64, barrier: bool) -> (u64, u64) {
        let fresh = || (0..=n).map(|_| AtomicU64::new(0)).collect::<Vec<_>>();
        let (first, seen_by_s) = (fresh(), fresh());
        // (T's count and the flag on lines of their own)
        let words: Vec<AtomicU64> = (0..64).map(|_| AtomicU64::new(0)).collect();
        let (count, flag) = (&words[0], &words[32]);
        let port = AtomicU32::new(0);
        let made = std::thread::scope(|s| {
            s.spawn(|| {
                // SAFETY: a Mach trap; the right is given back below, after both are done.
                #[cfg(target_vendor = "apple")]
                port.store(unsafe { mach_thread_self() }, Ordering::Release);
                #[cfg(not(target_vendor = "apple"))]
                port.store(1, Ordering::Release);
                let (mut k, mut seen) = (0u64, 0u64);
                while seen <= n {
                    k += 1;
                    let v: u64;
                    // SAFETY: two words of this frame's caller, alive for the scope.
                    unsafe {
                        std::arch::asm!(
                            "str {k}, [{c}]",
                            "ldr {v}, [{f}]",
                            k = in(reg) k,
                            c = in(reg) count.as_ptr(),
                            f = in(reg) flag.as_ptr(),
                            v = out(reg) v,
                            options(nostack),
                        )
                    };
                    if v != seen {
                        if v <= n {
                            first[v as usize].store(k, Ordering::Relaxed);
                        }
                        seen = v;
                    }
                }
            });
            while port.load(Ordering::Acquire) == 0 || count.load(Ordering::Acquire) == 0 {
                std::hint::spin_loop();
            }
            for r in 1..=n {
                // SAFETY: the flag word.
                unsafe {
                    std::arch::asm!(
                        "str {r}, [{f}]",
                        "dmb ish",
                        r = in(reg) r,
                        f = in(reg) flag.as_ptr(),
                        options(nostack),
                    )
                };
                #[cfg(target_vendor = "apple")]
                let made =
                    !barrier || thread_barrier(port.load(Ordering::Relaxed)) == Barrier::Done;
                #[cfg(target_os = "linux")]
                let made = !barrier || process_barrier();
                if !made {
                    flag.store(n + 1, Ordering::Release);
                    return false;
                }
                seen_by_s[r as usize].store(count.load(Ordering::Acquire), Ordering::Relaxed);
                // (T resumes slowly after a barrier stopped it: the next round waits until T
                // has seen this one, so every round is checked)
                let mut spins = 0u32;
                while first[r as usize].load(Ordering::Relaxed) == 0 && spins < 1 << 20 {
                    spins += 1;
                    std::hint::spin_loop();
                }
            }
            flag.store(n + 1, Ordering::Release);
            true
        });
        // SAFETY: the send right T took; T is gone.
        #[cfg(target_vendor = "apple")]
        unsafe {
            mach_port_deallocate(mach_task_self_, port.load(Ordering::Relaxed))
        };
        assert!(made, "a barrier on T failed");
        (1..=n as usize)
            .map(|r| {
                (
                    first[r].load(Ordering::Relaxed),
                    seen_by_s[r].load(Ordering::Relaxed),
                )
            })
            .filter(|&(f, _)| f > 0)
            .fold((0, 0), |(c, b), (f, s)| (c + 1, b + u64::from(s + 1 < f)))
    }

    /// After the barrier `all_stopped` makes a thread run, every store that thread
    /// made before a load that missed the stopper's flag is visible, as with the DMB the stubs
    /// leave out. The control arm (no barrier) shows the check can fail; without a failure there
    /// the barrier arm is not judged.
    #[test]
    fn a_barrier_on_the_thread_orders_its_store_before_its_load() {
        const N: u64 = 100_000;
        let (checked, failed) = sb_rounds(N, false);
        eprintln!("without the barrier: {failed} of {checked} checked rounds failed");
        if failed == 0 {
            eprintln!(
                "the control never failed here (a loaded host?): the barrier arm is not judged"
            );
            return;
        }
        if !split_asym_ready() {
            eprintln!("no barrier on this host (membarrier missing): the stubs keep their DMB");
            return;
        }
        let (checked, failed) = sb_rounds(N, true);
        eprintln!("with the barrier: {failed} of {checked} checked rounds failed");
        assert!(checked > 0, "no round checked with the barrier");
        assert_eq!(
            failed, 0,
            "a store before a missed load was not visible after the barrier"
        );
    }
}

#[cfg(test)]
mod kusd_tests {
    use super::*;
    use std::sync::Mutex;

    static KUSD_LOCK: Mutex<()> = Mutex::new(());

    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            set_kusd_redirect(0);
        }
    }

    #[test]
    fn kusd_write_probe_gated_on_redirect() {
        let _lock = KUSD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _reset = ResetGuard;

        // With no redirect set, 0x7ffe_0000 is ordinary memory: must never run the volatile zero
        // store probe.
        set_kusd_redirect(0);
        assert!(!kusd_write_probe_needed(KUSD));
        assert!(!kusd_write_probe_needed(KUSD + 0x140));
        assert!(!kusd_write_probe_needed(KUSD + 0xfff));
        assert!(!kusd_write_probe_needed(KUSD + 0x1000));
        assert!(!kusd_write_probe_needed(0x1_0000_0000));

        // With a redirect set, only the 4 KiB KUSD page triggers the write probe.
        set_kusd_redirect(0x1_2345_0000);
        assert!(kusd_write_probe_needed(KUSD));
        assert!(kusd_write_probe_needed(KUSD + 0x140));
        assert!(kusd_write_probe_needed(KUSD + 0xfff));
        assert!(!kusd_write_probe_needed(KUSD - 1));
        assert!(!kusd_write_probe_needed(KUSD + 0x1000));
        assert!(!kusd_write_probe_needed(0x1_0000_0000));
    }
}
