// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The Mach clock calls of libSystem (`<mach/mach_time.h>`), declared here because the libc
//! crate deprecates its copies in favour of another crate (this crate keeps libc as its only
//! dependency).
//!
//! On the Linux test host (crate::host) the same names read `CLOCK_MONOTONIC` (stops while
//! suspended, as Mach absolute time does) and `CLOCK_BOOTTIME` (runs while suspended, as Mach
//! continuous time does) in nanoseconds, with a 1/1 timebase.

/// `mach_timebase_info_data_t`: ticks * numer / denom = nanoseconds.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Timebase {
    pub numer: u32,
    pub denom: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// Ticks since boot, stopped while asleep.
    pub fn mach_absolute_time() -> u64;
    /// Ticks since boot, running while asleep.
    pub fn mach_continuous_time() -> u64;
    pub fn mach_timebase_info(info: *mut Timebase) -> i32;
}

#[cfg(target_os = "linux")]
fn clock_ns(clock: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime into a live local.
    unsafe { libc::clock_gettime(clock, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Nanoseconds since boot, stopped while suspended. `unsafe` as its Darwin namesake.
///
/// # Safety
/// None (a plain clock read).
#[cfg(target_os = "linux")]
pub unsafe fn mach_absolute_time() -> u64 {
    clock_ns(libc::CLOCK_MONOTONIC)
}

/// Nanoseconds since boot, running while suspended. `unsafe` as its Darwin namesake.
///
/// # Safety
/// None (a plain clock read).
#[cfg(target_os = "linux")]
pub unsafe fn mach_continuous_time() -> u64 {
    clock_ns(libc::CLOCK_BOOTTIME)
}

/// A 1/1 timebase: the Linux clocks above count nanoseconds.
///
/// # Safety
/// `info` is a live Timebase.
#[cfg(target_os = "linux")]
pub unsafe fn mach_timebase_info(info: *mut Timebase) -> i32 {
    // SAFETY: caller contract.
    unsafe { *info = Timebase { numer: 1, denom: 1 } };
    0
}

/// The timebase, never with a zero denominator.
pub fn timebase() -> Timebase {
    let mut tb = Timebase::default();
    // SAFETY: plain libSystem call into a local.
    unsafe { mach_timebase_info(&mut tb) };
    if tb.denom == 0 || tb.numer == 0 {
        tb = Timebase { numer: 1, denom: 1 };
    }
    tb
}

/// Ticks since boot (stops while asleep): the tracer's clock.
#[inline(always)]
pub fn now() -> u64 {
    // SAFETY: plain libSystem call (commpage read).
    unsafe { mach_absolute_time() }
}
