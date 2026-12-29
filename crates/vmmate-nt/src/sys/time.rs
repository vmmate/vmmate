// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K1's served system calls, the first end-to-end proof of the dispatcher (family TIME, plus
//! `NtYieldExecution` of WAIT). Written from the documented contracts:
//! - `NtQueryPerformanceCounter(Counter, Frequency)`: a monotonic count and its frequency per
//!   second. Wine (the oracle, and what Wine's PE side expects) counts 100 ns ticks of the
//!   host's continuous clock (it keeps running across sleep, as Windows' QPC does) and reports
//!   10 MHz, Windows' x64 frequency. The counter pointer is required, the frequency optional.
//! - `NtQuerySystemTime(SystemTime)`: UTC as 100 ns ticks since 1601-01-01, rounded to the
//!   nearest tick.
//! - `NtYieldExecution()`: gives up the rest of the time slice; STATUS_SUCCESS. (Windows returns
//!   STATUS_NO_YIELD_PERFORMED when nothing else was ready; macOS cannot tell, and Wine on macOS
//!   returns STATUS_SUCCESS too.)
//!
//! Each handler is the plain computation behind one flags check: with `VMMATE_NT_VERIFY` the
//! Wine function runs before and after the Rust one and the results must agree (same status and
//! frequency, the Rust time between Wine's two readings).

use crate::abi::{NtStatus, SECS_1601_TO_1970, STATUS_SUCCESS, TICKS_PER_SEC};
use crate::family::Family;
use crate::stats;
use crate::table::{Entry, F_COUNT, F_FALLBACK, F_VERIFY, Handler};
use core::sync::atomic::{AtomicU64, Ordering};

pub static QUERY_PERFORMANCE_COUNTER: Entry = Entry::new(
    "NtQueryPerformanceCounter",
    Family::Time,
    0,
    2,
    true,
    Handler(nt_query_performance_counter as *const ()),
);
pub static QUERY_SYSTEM_TIME: Entry = Entry::new(
    "NtQuerySystemTime",
    Family::Time,
    0,
    1,
    true,
    Handler(nt_query_system_time as *const ()),
);
pub static YIELD_EXECUTION: Entry = Entry::new(
    "NtYieldExecution",
    Family::Wait,
    0,
    0,
    true,
    Handler(nt_yield_execution as *const ()),
);

type QpcFn = unsafe extern "C" fn(*mut i64, *mut i64) -> NtStatus;
type SysTimeFn = unsafe extern "C" fn(*mut i64) -> NtStatus;
type YieldFn = unsafe extern "C" fn() -> NtStatus;

/// mach timebase as (numer << 32 | denom); 0 until read.
static TIMEBASE: AtomicU64 = AtomicU64::new(0);

#[inline(always)]
fn timebase() -> (u64, u64) {
    let mut tb = TIMEBASE.load(Ordering::Relaxed);
    if tb == 0 {
        let info = crate::mach::timebase();
        tb = (info.numer as u64) << 32 | info.denom as u64;
        TIMEBASE.store(tb, Ordering::Relaxed);
    }
    (tb >> 32, tb & 0xffff_ffff)
}

/// Mach ticks to 100 ns ticks: `t * numer / denom / 100` as one floor division (equal to Wine's
/// two for every value; the 128-bit path only past ~190 years of uptime at 125/3).
#[inline(always)]
pub fn ticks_100ns(t: u64, numer: u64, denom: u64) -> u64 {
    match t.checked_mul(numer) {
        Some(x) => x / (denom * 100),
        None => (t as u128 * numer as u128 / (denom as u128 * 100)) as u64,
    }
}

#[inline(always)]
fn monotonic_100ns() -> u64 {
    let (n, d) = timebase();
    // SAFETY: plain libc call.
    ticks_100ns(unsafe { crate::mach::mach_continuous_time() }, n, d)
}

#[inline(always)]
unsafe fn qpc(counter: *mut i64, frequency: *mut i64) -> NtStatus {
    // SAFETY: the caller's pointers, as Wine writes them (a bad counter pointer faults the same way).
    unsafe {
        *counter = monotonic_100ns() as i64;
        if !frequency.is_null() {
            *frequency = TICKS_PER_SEC as i64;
        }
    }
    STATUS_SUCCESS
}

/// # Safety
/// Called by Wine's dispatcher with the caller's arguments.
pub unsafe extern "C" fn nt_query_performance_counter(
    counter: *mut i64,
    frequency: *mut i64,
) -> NtStatus {
    let f = QUERY_PERFORMANCE_COUNTER.flags();
    if f != 0 {
        // SAFETY: same arguments.
        return unsafe { qpc_slow(f, counter, frequency) };
    }
    // SAFETY: same arguments.
    unsafe { qpc(counter, frequency) }
}

#[cold]
unsafe fn qpc_slow(f: u8, counter: *mut i64, frequency: *mut i64) -> NtStatus {
    let e = &QUERY_PERFORMANCE_COUNTER;
    if f & F_FALLBACK != 0 {
        if f & F_COUNT != 0 {
            e.count(stats::FALLBACK);
        }
        // SAFETY: installed entry, Wine's function of this signature.
        return unsafe { e.wine::<QpcFn>()(counter, frequency) };
    }
    if f & F_COUNT != 0 {
        e.count(stats::RUST);
    }
    if f & F_VERIFY != 0 {
        let (mut w1, mut wf1, mut r, mut rf, mut w2, mut wf2) =
            (0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
        // SAFETY: local buffers; Wine's function of this signature.
        let (s1, s, s2) = unsafe {
            let wine = e.wine::<QpcFn>();
            (
                wine(&mut w1, &mut wf1),
                qpc(&mut r, &mut rf),
                wine(&mut w2, &mut wf2),
            )
        };
        if s1 != s || s2 != s || wf1 != rf || wf2 != rf || !(w1 <= r && r <= w2) {
            e.verify_diff(format_args!(
                "Wine {s1:#x} {w1} (freq {wf1}), Rust {s:#x} {r} (freq {rf}), Wine {s2:#x} {w2}"
            ));
        }
    }
    // SAFETY: same arguments.
    unsafe { qpc(counter, frequency) }
}

/// What ntdll's PE side needs to answer `RtlQueryPerformanceCounter` in user mode on aarch64 and
/// ARM64EC (engine patch 0242, docs/designs/perf-quickwins.md §1.1). The PE side computes
/// `(counter + *offset) * numer / divisor` with the counter register `counter` names and the u64 at
/// `offset`: libSystem's `mach_continuous_time()` scaled exactly as [`ticks_100ns`] scales it
/// here, so both paths return the same clock. Mirrored by `struct vmm_qpc_user` in
/// engine/nt/vmmate_nt.h.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QpcUser {
    /// 1 = `isb; mrs CNTVCT_EL0`, 2 = `CNTVCTSS_EL0`, 3 = Apple's `ACNTVCT_EL0` (s3_4_c15_c10_6).
    pub counter: u64,
    /// Address of the commpage's `_COMM_PAGE_CONT_HW_TIMEBASE` (read on every call, as libSystem does).
    pub offset: u64,
    pub numer: u64,
    /// `denom * 100`
    pub divisor: u64,
}

/// The arm64 commpage (xnu osfmk/arm/cpu_capabilities.h; the fields xnu's
/// `libsyscall/wrappers/mach_continuous_time.c` reads).
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
mod commpage {
    pub const BASE: usize = 0x0000_000f_ffff_c000;
    /// `_COMM_PAGE_USER_TIMEBASE`: which counter user space may read (0 = none).
    pub const USER_TIMEBASE: usize = BASE + 0x90;
    /// `_COMM_PAGE_VERSION` (u16): the layout the offsets here belong to.
    pub const VERSION: usize = BASE + 0x1e;
    /// `_COMM_PAGE_THIS_VERSION` on arm64 (xnu; 3 on macOS 11 through 27).
    pub const THIS_VERSION: u16 = 3;
    /// `_COMM_PAGE_CONT_HWCLOCK`: the counter keeps running in sleep (continuous time = counter + offset).
    pub const CONT_HWCLOCK: usize = BASE + 0x91;
    /// `_COMM_PAGE_CONT_HW_TIMEBASE`: continuous time minus the counter.
    pub const CONT_HW_TIMEBASE: usize = BASE + 0xa8;

    /// The counter register `mode` names, read as libSystem reads it.
    #[inline(always)]
    pub fn counter(mode: u64) -> u64 {
        let v: u64;
        // SAFETY: EL0-readable counter registers (the kernel advertises `mode` in the commpage).
        unsafe {
            match mode {
                3 => {
                    core::arch::asm!("mrs {}, s3_4_c15_c10_6", out(reg) v, options(nomem, nostack))
                }
                2 => core::arch::asm!("mrs {}, s3_3_c14_c0_6", out(reg) v, options(nomem, nostack)),
                _ => core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) v, options(nostack)),
            }
        }
        v
    }

    #[inline(always)]
    pub fn byte(addr: usize) -> u8 {
        // SAFETY: the commpage is mapped read-only in every arm64 macOS process.
        unsafe { core::ptr::read_volatile(addr as *const u8) }
    }

    #[inline(always)]
    pub fn half(addr: usize) -> u16 {
        // SAFETY: the commpage is mapped read-only in every process; `addr` is in it.
        unsafe { core::ptr::read_volatile(addr as *const u16) }
    }

    pub fn word(addr: usize) -> u64 {
        // SAFETY: as `byte`; 8-byte aligned.
        unsafe { core::ptr::read_volatile(addr as *const u64) }
    }
}

/// The parameters when this host's commpage reproduces `mach_continuous_time()` exactly, else None
/// (no hardware continuous clock, an unknown counter mode, or a sample outside the bracket).
#[cfg(all(target_arch = "aarch64", target_os = "macos"))]
pub fn qpc_user_probe() -> Option<QpcUser> {
    use commpage::*;
    // another commpage layout: the offsets below may mean something else. (The continuous-time
    // offset itself may be 0: no sleep since boot.)
    if half(VERSION) != THIS_VERSION || byte(CONT_HWCLOCK) == 0 {
        return None;
    }
    let mode = byte(USER_TIMEBASE) as u64;
    if !(1..=3).contains(&mode) {
        return None;
    }
    let now = || counter(mode).wrapping_add(word(CONT_HW_TIMEBASE));
    // Three brackets: libSystem's reading lies between two of ours (a preemption only widens the
    // bracket; any reading outside it means a different formula).
    for _ in 0..3 {
        let a = now();
        // SAFETY: plain libSystem call.
        let c = unsafe { crate::mach::mach_continuous_time() };
        let b = now();
        if !(a <= c && c <= b) {
            return None;
        }
    }
    let (numer, denom) = timebase();
    Some(QpcUser {
        counter: mode,
        offset: CONT_HW_TIMEBASE as u64,
        numer,
        divisor: denom * 100,
    })
}

#[cfg(not(all(target_arch = "aarch64", target_os = "macos")))]
pub fn qpc_user_probe() -> Option<QpcUser> {
    None
}

/// ntdll's unix call `unix_qpc_user` (engine patch 0242): fills `out` and returns 1 when the PE side
/// may answer `RtlQueryPerformanceCounter` in user mode; 0 keeps the system call. ntdll asks once
/// per process (the first QPC) and keeps the answer: a later change of the environment, the
/// hooks or the dispatcher's modes does not move a process between the two paths. Off with
/// `VMMATE_QPC_USER=0` or `VMMATE_NT=0`, and whenever `NtQueryPerformanceCounter` is not served
/// by Rust with its fast path (Wine's function, verify, counting or tracing: those modes must see
/// every call).
///
/// # Safety
/// `out` is null or points to a writable `QpcUser`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_nt_qpc_user(out: *mut QpcUser) -> i32 {
    if out.is_null()
        || !crate::config().qpc_user
        || QUERY_PERFORMANCE_COUNTER.installed_id().is_none()
        || QUERY_PERFORMANCE_COUNTER.flags() != 0
        || crate::vmm_nt_hooks() != 0
    {
        return 0;
    }
    match qpc_user_probe() {
        Some(p) => {
            // SAFETY: caller contract.
            unsafe { out.write(p) };
            1
        }
        None => 0,
    }
}

#[inline(always)]
fn system_time_100ns() -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain libc call.
    if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) } == 0 {
        (ts.tv_sec as u64 + SECS_1601_TO_1970) * TICKS_PER_SEC + (ts.tv_nsec as u64 + 50) / 100
    } else {
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        // SAFETY: plain libc call.
        unsafe { libc::gettimeofday(&mut tv, core::ptr::null_mut()) };
        (tv.tv_sec as u64 + SECS_1601_TO_1970) * TICKS_PER_SEC + tv.tv_usec as u64 * 10
    }
}

/// # Safety
/// Called by Wine's dispatcher with the caller's argument.
pub unsafe extern "C" fn nt_query_system_time(time: *mut i64) -> NtStatus {
    let f = QUERY_SYSTEM_TIME.flags();
    if f != 0 {
        // SAFETY: same argument.
        return unsafe { system_time_slow(f, time) };
    }
    // SAFETY: the caller's pointer, as Wine writes it.
    unsafe { *time = system_time_100ns() as i64 };
    STATUS_SUCCESS
}

#[cold]
unsafe fn system_time_slow(f: u8, time: *mut i64) -> NtStatus {
    let e = &QUERY_SYSTEM_TIME;
    if f & F_FALLBACK != 0 {
        if f & F_COUNT != 0 {
            e.count(stats::FALLBACK);
        }
        // SAFETY: installed entry, Wine's function of this signature.
        return unsafe { e.wine::<SysTimeFn>()(time) };
    }
    if f & F_COUNT != 0 {
        e.count(stats::RUST);
    }
    let r = system_time_100ns() as i64;
    if f & F_VERIFY != 0 {
        let (mut w1, mut w2) = (0i64, 0i64);
        // SAFETY: local buffer; Wine's function of this signature.
        let s1 = unsafe { e.wine::<SysTimeFn>()(&mut w1) };
        let r2 = system_time_100ns() as i64;
        // SAFETY: local buffer.
        let s2 = unsafe { e.wine::<SysTimeFn>()(&mut w2) };
        // Readings alternate Rust, Wine, Rust, Wine on the same clock: each must be at or after
        // the one before (a wall-clock step backwards shows up as a difference: rare, logged).
        if s1 != STATUS_SUCCESS || s2 != STATUS_SUCCESS || !(r <= w1 && w1 <= r2 && r2 <= w2) {
            e.verify_diff(format_args!(
                "Rust {r}, Wine {s1:#x} {w1}, Rust {r2}, Wine {s2:#x} {w2}"
            ));
        }
    }
    // SAFETY: the caller's pointer.
    unsafe { *time = r };
    STATUS_SUCCESS
}

/// # Safety
/// Called by Wine's dispatcher.
pub unsafe extern "C" fn nt_yield_execution() -> NtStatus {
    let f = YIELD_EXECUTION.flags();
    if f != 0 {
        // SAFETY: no arguments.
        return unsafe { yield_slow(f) };
    }
    crate::sync::wait::yield_execution();
    STATUS_SUCCESS
}

#[cold]
unsafe fn yield_slow(f: u8) -> NtStatus {
    let e = &YIELD_EXECUTION;
    if f & F_FALLBACK != 0 {
        if f & F_COUNT != 0 {
            e.count(stats::FALLBACK);
        }
        // SAFETY: installed entry, Wine's function of this signature.
        return unsafe { e.wine::<YieldFn>()() };
    }
    if f & F_COUNT != 0 {
        e.count(stats::RUST);
    }
    if f & F_VERIFY != 0 {
        // SAFETY: Wine's function of this signature.
        let w = unsafe { e.wine::<YieldFn>()() };
        if w != STATUS_SUCCESS {
            e.verify_diff(format_args!("Wine {w:#x}, Rust 0x0"));
        }
    }
    crate::sync::wait::yield_execution();
    STATUS_SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_division_equals_wines_two() {
        for &(n, d) in &[
            (1u64, 1u64),
            (125, 3),
            (1_000_000_000, 24_000_000),
            (3, 125),
        ] {
            let mut t = 1u64;
            while t < 1 << 50 {
                for dt in [0u64, 1, 2, 99, 299, 12345] {
                    let x = t + dt;
                    // Wine: x * numer / denom / 100 in 64 bits (exact while x * numer fits)
                    let wine = (x as u128 * n as u128 / d as u128 / 100) as u64;
                    assert_eq!(ticks_100ns(x, n, d), wine, "{x} {n}/{d}");
                }
                t = t * 3 + 7;
            }
        }
        // past u64 range of t * numer: the 128-bit path
        let t = u64::MAX / 100;
        assert_eq!(ticks_100ns(t, 125, 3) as u128, t as u128 * 125 / 300);
    }

    /// The PE side's formula, as engine patch 0242 writes it in C.
    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    fn pe_qpc(p: &QpcUser) -> Option<u64> {
        let t = commpage::counter(p.counter).wrapping_add(commpage::word(p.offset as usize));
        t.checked_mul(p.numer).map(|x| x / p.divisor)
    }

    #[cfg(all(target_arch = "aarch64", target_os = "macos"))]
    #[test]
    fn user_mode_qpc_matches_the_system_call() {
        let p = qpc_user_probe().expect("Apple Silicon: hardware continuous clock in the commpage");
        assert!((1..=3).contains(&p.counter));
        let (n, d) = timebase();
        assert_eq!((p.numer, p.divisor), (n, d * 100));
        // Interleaved with the system call's computation: one clock, never backwards.
        let mut last = 0u64;
        for i in 0..100_000 {
            let (mut c, mut f) = (0i64, 0i64);
            let v = if i % 2 == 0 {
                pe_qpc(&p).unwrap()
            } else {
                // SAFETY: live locals.
                unsafe { qpc(&mut c, &mut f) };
                c as u64
            };
            assert!(v >= last, "step {i}: {v} after {last}");
            last = v;
        }
        // Bracketed: the system call's value lies between two user-mode readings.
        for _ in 0..1000 {
            let a = pe_qpc(&p).unwrap();
            let mut c = 0i64;
            // SAFETY: live local; null frequency allowed.
            unsafe { qpc(&mut c, core::ptr::null_mut()) };
            let b = pe_qpc(&p).unwrap();
            assert!(a <= c as u64 && c as u64 <= b, "{a} {c} {b}");
        }
    }

    #[test]
    fn user_mode_qpc_needs_the_served_fast_path() {
        // Not installed in a unit test (no ntdll.so): the system call stays.
        let mut p = QpcUser::default();
        // SAFETY: live local / null.
        unsafe {
            assert_eq!(vmm_nt_qpc_user(&mut p), 0);
            assert_eq!(vmm_nt_qpc_user(core::ptr::null_mut()), 0);
        }
        assert_eq!(p, QpcUser::default());
    }

    #[test]
    fn served_values_are_sane() {
        let (mut c1, mut f, mut c2) = (0i64, 0i64, 0i64);
        // SAFETY: `c1`, `f` and `c2` are live i64s; qpc accepts a null frequency.
        unsafe {
            assert_eq!(qpc(&mut c1, &mut f), STATUS_SUCCESS);
            assert_eq!(qpc(&mut c2, core::ptr::null_mut()), STATUS_SUCCESS);
        }
        assert_eq!(f, 10_000_000);
        assert!(c1 > 0 && c2 >= c1);
        let mut t = 0i64;
        // SAFETY: `t` is a live i64.
        unsafe { nt_query_system_time(&mut t) };
        let unix_100ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i64
            / 100;
        let diff = t - (unix_100ns + SECS_1601_TO_1970 as i64 * 10_000_000);
        assert!(diff.abs() < 10_000_000, "{diff}");
        // SAFETY: takes no pointers.
        assert_eq!(unsafe { nt_yield_execution() }, STATUS_SUCCESS);
    }
}
