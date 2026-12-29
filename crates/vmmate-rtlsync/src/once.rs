// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! `RtlRunOnce*`: the public 2-bit state in the low bits of `Ptr` (0 not started, 1 in progress, 2 done
//! with the context in the other bits, 3 in progress asynchronously). Wine links its waiters through
//! `Ptr` and sleeps on keyed events; here the in-progress value stays 1 and waiters wait on `Ptr` in the hub,
//! so a completion with nobody waiting takes no lock.

use core::ffi::c_void;
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::hub::HUB;
use crate::os::Os;
use crate::{STATUS_INVALID_PARAMETER, STATUS_PENDING, STATUS_SUCCESS, STATUS_UNSUCCESSFUL};

pub const CHECK_ONLY: u32 = 1;
pub const ASYNC: u32 = 2;
pub const INIT_FAILED: u32 = 4;

/// `PRTL_RUN_ONCE_INIT_FN`: `(once, param, context) -> BOOL`, WINAPI.
pub type InitFn = unsafe extern "system" fn(*mut usize, *mut c_void, *mut *mut c_void) -> u32;

/// # Safety
/// `once` points to a live, pointer-aligned `RTL_RUN_ONCE`.
unsafe fn ptr<'a>(once: *mut usize) -> &'a AtomicUsize {
    // SAFETY: caller contract.
    unsafe { AtomicUsize::from_ptr(once) }
}

/// `RtlRunOnceBeginInitialize`.
///
/// # Safety
/// As [`ptr`]; `context` null or writable.
pub unsafe fn begin<O: Os>(os: &O, once: *mut usize, flags: u32, context: *mut *mut c_void) -> u32 {
    // SAFETY: caller contract.
    let p = unsafe { ptr(once) };
    if flags & CHECK_ONLY != 0 {
        let val = p.load(Ordering::Acquire);
        if flags & ASYNC != 0 {
            return STATUS_INVALID_PARAMETER;
        }
        if val & 3 != 2 {
            return STATUS_UNSUCCESSFUL;
        }
        if !context.is_null() {
            // SAFETY: caller contract.
            unsafe { *context = (val & !3) as *mut c_void };
        }
        return STATUS_SUCCESS;
    }
    loop {
        let val = p.load(Ordering::Acquire);
        match val & 3 {
            0 => {
                let next = if flags & ASYNC != 0 { 3 } else { 1 };
                if p.compare_exchange(0, next, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return STATUS_PENDING;
                }
            }
            1 => {
                if flags & ASYNC != 0 {
                    return STATUS_INVALID_PARAMETER;
                }
                // SAFETY: the word is readable (caller contract); a null timeout.
                unsafe {
                    HUB.park(
                        os,
                        once as usize,
                        || p.load(Ordering::Acquire) == val,
                        core::ptr::null(),
                    )
                };
            }
            2 => {
                if !context.is_null() {
                    // SAFETY: caller contract.
                    unsafe { *context = (val & !3) as *mut c_void };
                }
                return STATUS_SUCCESS;
            }
            _ => {
                if flags & ASYNC == 0 {
                    return STATUS_INVALID_PARAMETER;
                }
                return STATUS_PENDING;
            }
        }
    }
}

/// `RtlRunOnceComplete`.
///
/// # Safety
/// As [`ptr`].
pub unsafe fn complete<O: Os>(os: &O, once: *mut usize, flags: u32, context: *mut c_void) -> u32 {
    let mut ctx = context as usize;
    if ctx & 3 != 0 {
        return STATUS_INVALID_PARAMETER;
    }
    if flags & INIT_FAILED != 0 {
        if ctx != 0 || flags & ASYNC != 0 {
            return STATUS_INVALID_PARAMETER;
        }
    } else {
        ctx |= 2;
    }
    // SAFETY: caller contract.
    let p = unsafe { ptr(once) };
    loop {
        let val = p.load(Ordering::Acquire);
        match val & 3 {
            1 => {
                if p.compare_exchange(val, ctx, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    HUB.unpark_all(os, once as usize);
                    return STATUS_SUCCESS;
                }
            }
            3 => {
                if flags & ASYNC == 0 {
                    return STATUS_INVALID_PARAMETER;
                }
                if p.compare_exchange(val, ctx, Ordering::AcqRel, Ordering::Relaxed)
                    .is_ok()
                {
                    return STATUS_SUCCESS;
                }
            }
            _ => return STATUS_UNSUCCESSFUL,
        }
    }
}

/// `RtlRunOnceExecuteOnce`.
///
/// # Safety
/// As [`ptr`]; `func` a valid init function; `context` null or writable.
pub unsafe fn execute<O: Os>(
    os: &O,
    once: *mut usize,
    func: InitFn,
    param: *mut c_void,
    context: *mut *mut c_void,
) -> u32 {
    // SAFETY: caller contract.
    let ret = unsafe { begin(os, once, 0, context) };
    if ret != STATUS_PENDING {
        return ret;
    }
    // SAFETY: caller contract: the app's init function with its own arguments.
    if unsafe { func(once, param, context) } == 0 {
        // SAFETY: caller contract.
        unsafe { complete(os, once, INIT_FAILED, core::ptr::null_mut()) };
        return STATUS_UNSUCCESSFUL;
    }
    let ctx = if context.is_null() {
        core::ptr::null_mut()
    } else {
        // SAFETY: caller contract: a non-null context is readable.
        unsafe { *context }
    };
    // SAFETY: caller contract.
    unsafe { complete(os, once, 0, ctx) }
}
