// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! Counters behind `VMMATE_RTLSYNC_STATS=1` (the glue prints them at process exit). Off, each
//! counting site is one relaxed load of [`ON`].

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub static ON: AtomicBool = AtomicBool::new(false);

/// The counters, in the order [`snapshot`] writes them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum C {
    /// a waiter queued in the hub
    Queued,
    /// a queued waiter was woken while it still spun (no sleep, no alert)
    SpinWoken,
    /// a waiter went to sleep (`NtWaitForAlertByThreadId`)
    Parked,
    /// a wake call found the bucket empty and took no lock
    WakeEmpty,
    /// a wake alerted a sleeping thread
    AlertSent,
    /// a wake found its waiter still spinning (no alert needed)
    AlertSaved,
    /// a waiter's wait timed out
    TimedOut,
    /// a critical-section or SRW acquire won during its spin
    LockSpinWon,
    /// a critical-section or SRW acquire spun and then queued
    LockSpinLost,
}

pub const COUNT: usize = 9;

static COUNTERS: [AtomicU64; COUNT] = [const { AtomicU64::new(0) }; COUNT];

#[inline]
pub fn bump(c: C) {
    if ON.load(Ordering::Relaxed) {
        COUNTERS[c as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// Copies up to `out.len()` counters; returns how many exist.
pub fn snapshot(out: &mut [u64]) -> usize {
    for (o, c) in out.iter_mut().zip(COUNTERS.iter()) {
        *o = c.load(Ordering::Relaxed);
    }
    COUNT
}
