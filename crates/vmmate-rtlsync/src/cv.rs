// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! Condition variables: Wine 11's 32-bit sequence counter in the low half of `Ptr`. A sleeper reads the
//! counter, releases its lock and waits while the counter is unchanged; a wake bumps it and wakes one or
//! all. With nobody asleep, a wake costs the increment, a fence and a load (the hub's empty-bucket path).

use core::sync::atomic::{AtomicU32, Ordering};

use crate::cs::{self, CriticalSection};
use crate::os::Os;
use crate::{addr, srw};

/// `RTL_CONDITION_VARIABLE_LOCKMODE_SHARED`.
pub const LOCKMODE_SHARED: u32 = 1;

/// # Safety
/// `cv` points to a live, pointer-aligned `RTL_CONDITION_VARIABLE`.
unsafe fn seq<'a>(cv: *mut usize) -> &'a AtomicU32 {
    // SAFETY: caller contract; Wine's counter is the first 4 bytes.
    unsafe { AtomicU32::from_ptr(cv.cast::<u32>()) }
}

/// `RtlWakeConditionVariable`.
///
/// # Safety
/// As [`seq`].
pub unsafe fn wake<O: Os>(os: &O, cv: *mut usize) {
    // SAFETY: caller contract.
    unsafe { seq(cv) }.fetch_add(1, Ordering::Release);
    addr::wake_one(os, cv as *const u8);
}

/// `RtlWakeAllConditionVariable`.
///
/// # Safety
/// As [`seq`].
pub unsafe fn wake_all<O: Os>(os: &O, cv: *mut usize) {
    // SAFETY: caller contract.
    unsafe { seq(cv) }.fetch_add(1, Ordering::Release);
    addr::wake_all(os, cv as *const u8);
}

/// `RtlSleepConditionVariableCS`.
///
/// # Safety
/// As [`seq`]; `crit` a live section the caller holds; `timeout` null or readable.
pub unsafe fn sleep_cs<O: Os>(
    os: &O,
    cv: *mut usize,
    crit: *mut CriticalSection,
    timeout: *const i64,
) -> u32 {
    // SAFETY: caller contract.
    let value = unsafe { seq(cv) }.load(Ordering::Relaxed);
    // SAFETY: caller contract.
    unsafe { cs::leave(os, crit) };
    // SAFETY: caller contract.
    let st = unsafe { addr::wait_u32(os, cv as *const u8, value, timeout) };
    // SAFETY: caller contract.
    unsafe { cs::enter(os, crit) };
    st
}

/// `RtlSleepConditionVariableSRW`.
///
/// # Safety
/// As [`seq`]; `lock` a live SRW lock the caller holds in the mode `flags` names; `timeout` null or
/// readable.
pub unsafe fn sleep_srw<O: Os>(
    os: &O,
    cv: *mut usize,
    lock: *mut usize,
    timeout: *const i64,
    flags: u32,
) -> u32 {
    // SAFETY: caller contract.
    let value = unsafe { seq(cv) }.load(Ordering::Relaxed);
    let shared = flags & LOCKMODE_SHARED != 0;
    // SAFETY: caller contract (each call below).
    unsafe {
        if shared {
            srw::release_shared(os, lock);
        } else {
            srw::release_exclusive(os, lock);
        }
        let st = addr::wait_u32(os, cv as *const u8, value, timeout);
        if shared {
            srw::acquire_shared(os, lock);
        } else {
            srw::acquire_exclusive(os, lock);
        }
        st
    }
}
