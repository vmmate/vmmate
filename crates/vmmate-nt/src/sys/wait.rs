// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K3's served waits (family WAIT): `NtWaitForSingleObject`, `NtWaitForMultipleObjects`,
//! `NtSignalAndWaitForSingleObject` with a local handle in them run in `crate::sync::wait`
//! (server objects in the same wait through their msync records); waits on server handles only
//! go to Wine unchanged. `NtDelayExecution` always runs here (precise non-alertable sleeps,
//! alertable sleeps without a server round trip unless an APC is pending).
//!
//! `VMMATE_NT_WAIT=0` sends these calls to Wine's functions, whose hooks (patch 0064) still
//! bring waits on local objects here: local objects exist only while `VMMATE_NT_SYNC` is on.

use crate::family::Family;
use crate::stats;
use crate::sync::{self, ffi, status::*};
use crate::table::{Entry, F_COUNT, F_FALLBACK, Handler};

pub static WAIT_SINGLE: Entry = Entry::new(
    "NtWaitForSingleObject",
    Family::Wait,
    0,
    3,
    false,
    Handler(nt_wait_for_single_object as *const ()),
);
pub static WAIT_MULTIPLE: Entry = Entry::new(
    "NtWaitForMultipleObjects",
    Family::Wait,
    0,
    5,
    false,
    Handler(nt_wait_for_multiple_objects as *const ()),
);
pub static SIGNAL_AND_WAIT: Entry = Entry::new(
    "NtSignalAndWaitForSingleObject",
    Family::Wait,
    0,
    4,
    false,
    Handler(nt_signal_and_wait as *const ()),
);
pub static DELAY: Entry = Entry::new(
    "NtDelayExecution",
    Family::Wait,
    0,
    2,
    false,
    Handler(nt_delay_execution as *const ()),
);

#[inline]
fn count(e: &Entry, f: u8, which: usize) {
    if f & F_COUNT != 0 {
        e.count(which);
    }
}

/// Counts one fallback under `reason` (a `stats::pseudo::WAIT_FB_*` column), with the reason
/// computed only while the stats file is open (no cost otherwise).
#[inline]
fn fallback(reason: impl FnOnce() -> u32) {
    if stats::enabled() {
        stats::pseudo_add(reason(), 1);
    }
}

fn is_pseudo(h: u64) -> bool {
    (h as u32) >= 0xffff_fffa && (h >> 32 == 0 || h >> 32 == 0xffff_ffff)
}

/// The fallback reason of a wait on server handle `h` from its type in the K2 mirror (`None`:
/// not there).
fn kind_reason(pseudo: bool, kind: Option<u8>) -> u32 {
    use crate::obj::layout::ty;
    use stats::pseudo::*;
    if pseudo {
        return WAIT_FB_PSEUDO;
    }
    match kind {
        None => WAIT_FB_UNKNOWN,
        Some(ty::PROCESS) => WAIT_FB_PROCESS,
        Some(ty::THREAD) => WAIT_FB_THREAD,
        Some(
            ty::EVENT | ty::MUTANT | ty::SEMAPHORE | ty::TIMER | ty::KEYED_EVENT | ty::COMPLETION,
        ) => WAIT_FB_SYNC,
        Some(ty::FILE | ty::DIRECTORY | ty::FILE_OTHER | ty::PIPE | ty::UNIX_DEVICE) => {
            WAIT_FB_FILE
        }
        Some(_) => WAIT_FB_OTHER,
    }
}

fn handle_reason(h: u64) -> u32 {
    if is_pseudo(h) {
        return kind_reason(true, None);
    }
    kind_reason(false, crate::obj::live(h as u32).map(|e| e.ty))
}

/// A wait on several server handles: the first reason in [`kind_reason`]'s order (its
/// constants ascend in that order).
fn handles_reason(hs: &[u64]) -> u32 {
    hs.iter()
        .map(|&h| handle_reason(h))
        .min()
        .unwrap_or(stats::pseudo::WAIT_FB_SHAPE)
}

type Wait1 = unsafe extern "C" fn(u64, u32, *const i64) -> u32;
type WaitN = unsafe extern "C" fn(u32, *const u64, u32, u32, *const i64) -> u32;
type SigWait = unsafe extern "C" fn(u64, u64, u32, *const i64) -> u32;
type Delay = unsafe extern "C" fn(u32, *const i64) -> u32;

/// # Safety
/// Called by Wine's dispatcher with the caller's arguments.
pub unsafe extern "C" fn nt_wait_for_single_object(
    h: u64,
    alertable: u32,
    timeout: *const i64,
) -> u32 {
    let e = &WAIT_SINGLE;
    let f = e.flags();
    if f & F_FALLBACK == 0 && sync::is_local(h) {
        let mut fwd = [0u64; 1];
        // SAFETY: the caller's arguments.
        let st = unsafe { ffi::vmm_sync_wait(1, &h, 0, alertable, timeout, fwd.as_mut_ptr()) };
        if st != VMM_FORWARD {
            count(e, f, stats::RUST);
            return st;
        }
        count(e, f, stats::FALLBACK);
        fallback(|| stats::pseudo::WAIT_FB_FORWARD);
        // SAFETY: Wine's function of this signature.
        return unsafe { e.wine::<Wait1>()(fwd[0], alertable, timeout) };
    }
    count(e, f, stats::FALLBACK);
    fallback(|| {
        if f & F_FALLBACK != 0 {
            stats::pseudo::WAIT_FB_OFF
        } else {
            handle_reason(h)
        }
    });
    // SAFETY: Wine's function of this signature.
    unsafe { e.wine::<Wait1>()(h, alertable, timeout) }
}

/// # Safety
/// Called by Wine's dispatcher with the caller's arguments.
pub unsafe extern "C" fn nt_wait_for_multiple_objects(
    n: u32,
    handles: *const u64,
    ty: u32,
    alertable: u32,
    timeout: *const i64,
) -> u32 {
    let e = &WAIT_MULTIPLE;
    let f = e.flags();
    // Wine's checks (count, pseudo handles) and every wait without a local handle stay Wine's.
    if f & F_FALLBACK == 0 && n >= 1 && n as usize <= sync::MAXW && !handles.is_null() {
        let mut hs = [0u64; sync::MAXW];
        // SAFETY: the caller's array (a bad pointer faults here, no lock held).
        unsafe { core::ptr::copy_nonoverlapping(handles, hs.as_mut_ptr(), n as usize) };
        let hs = &hs[..n as usize];
        let pseudo = hs.iter().any(|&h| is_pseudo(h));
        if !pseudo && hs.iter().any(|&h| sync::is_local(h)) {
            let mut fwd = [0u64; sync::MAXW];
            // WaitAll = 0, WaitAny = 1
            // SAFETY: local copies.
            let st = unsafe {
                ffi::vmm_sync_wait(
                    n,
                    hs.as_ptr(),
                    (ty == 0) as u32,
                    alertable,
                    timeout,
                    fwd.as_mut_ptr(),
                )
            };
            if st != VMM_FORWARD {
                count(e, f, stats::RUST);
                return st;
            }
            count(e, f, stats::FALLBACK);
            fallback(|| stats::pseudo::WAIT_FB_FORWARD);
            // SAFETY: Wine's function of this signature, on server handles.
            return unsafe { e.wine::<WaitN>()(n, fwd.as_ptr(), ty, alertable, timeout) };
        }
    }
    count(e, f, stats::FALLBACK);
    fallback(|| {
        if f & F_FALLBACK != 0 {
            return stats::pseudo::WAIT_FB_OFF;
        }
        if n < 1 || n as usize > sync::MAXW || handles.is_null() {
            return stats::pseudo::WAIT_FB_SHAPE;
        }
        // SAFETY: the caller's array, already read above for this count.
        handles_reason(unsafe { core::slice::from_raw_parts(handles, n as usize) })
    });
    // SAFETY: Wine's function of this signature.
    unsafe { e.wine::<WaitN>()(n, handles, ty, alertable, timeout) }
}

/// # Safety
/// Called by Wine's dispatcher with the caller's arguments.
pub unsafe extern "C" fn nt_signal_and_wait(
    signal: u64,
    wait: u64,
    alertable: u32,
    timeout: *const i64,
) -> u32 {
    let e = &SIGNAL_AND_WAIT;
    let f = e.flags();
    if f & F_FALLBACK == 0 && signal != 0 && (sync::is_local(signal) || sync::is_local(wait)) {
        let mut fwd = [0u64; 2];
        // SAFETY: the caller's arguments.
        let st = unsafe {
            ffi::vmm_sync_signal_and_wait(signal, wait, alertable, timeout, fwd.as_mut_ptr())
        };
        if st != VMM_FORWARD {
            count(e, f, stats::RUST);
            return st;
        }
        count(e, f, stats::FALLBACK);
        fallback(|| stats::pseudo::WAIT_FB_FORWARD);
        // SAFETY: Wine's function of this signature, on server handles.
        return unsafe { e.wine::<SigWait>()(fwd[0], fwd[1], alertable, timeout) };
    }
    count(e, f, stats::FALLBACK);
    fallback(|| {
        if f & F_FALLBACK != 0 {
            stats::pseudo::WAIT_FB_OFF
        } else if signal == 0 {
            stats::pseudo::WAIT_FB_SHAPE
        } else {
            handle_reason(wait)
        }
    });
    // SAFETY: Wine's function of this signature.
    unsafe { e.wine::<SigWait>()(signal, wait, alertable, timeout) }
}

/// # Safety
/// Called by Wine's dispatcher with the caller's arguments.
pub unsafe extern "C" fn nt_delay_execution(alertable: u32, timeout: *const i64) -> u32 {
    let e = &DELAY;
    let f = e.flags();
    if f & F_FALLBACK == 0 && sync::enabled() {
        // SAFETY: the caller's arguments.
        let st = unsafe { ffi::vmm_sync_delay(alertable, timeout) };
        if st != VMM_FORWARD {
            count(e, f, stats::RUST);
            return st;
        }
    }
    count(e, f, stats::FALLBACK);
    // SAFETY: Wine's function of this signature.
    unsafe { e.wine::<Delay>()(alertable, timeout) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::obj::layout::ty;
    use stats::pseudo::*;

    #[test]
    fn fallback_reasons_by_kind() {
        assert_eq!(kind_reason(true, Some(ty::EVENT)), WAIT_FB_PSEUDO);
        assert_eq!(kind_reason(false, None), WAIT_FB_UNKNOWN);
        assert_eq!(kind_reason(false, Some(ty::PROCESS)), WAIT_FB_PROCESS);
        assert_eq!(kind_reason(false, Some(ty::THREAD)), WAIT_FB_THREAD);
        for k in [
            ty::EVENT,
            ty::MUTANT,
            ty::SEMAPHORE,
            ty::TIMER,
            ty::KEYED_EVENT,
            ty::COMPLETION,
        ] {
            assert_eq!(kind_reason(false, Some(k)), WAIT_FB_SYNC, "{k}");
        }
        for k in [
            ty::FILE,
            ty::DIRECTORY,
            ty::FILE_OTHER,
            ty::PIPE,
            ty::UNIX_DEVICE,
        ] {
            assert_eq!(kind_reason(false, Some(k)), WAIT_FB_FILE, "{k}");
        }
        assert_eq!(kind_reason(false, Some(ty::TOKEN)), WAIT_FB_OTHER);
    }

    /// handles_reason takes the minimum: the constants must ascend in kind_reason's order
    #[test]
    fn several_handles_take_the_first_kind_in_order() {
        let order = [
            WAIT_FB_PSEUDO,
            WAIT_FB_PROCESS,
            WAIT_FB_THREAD,
            WAIT_FB_SYNC,
            WAIT_FB_FILE,
            WAIT_FB_OTHER,
            WAIT_FB_UNKNOWN,
        ];
        assert!(order.windows(2).all(|w| w[0] < w[1]));
        // pseudo handles only: other tests in this process set up (and tear down) a mirror, so a
        // real handle would read whatever mirror state they left
        assert_eq!(
            handles_reason(&[0xffff_fffa, 0xffff_ffff_ffff_fffe]),
            WAIT_FB_PSEUDO
        );
        assert_eq!(handles_reason(&[]), WAIT_FB_SHAPE);
        assert!(!is_pseudo(0xffff_fff9));
        assert!(!is_pseudo(0x1_ffff_ffff));
    }

    #[test]
    fn the_columns_are_named() {
        assert_eq!(NAMES[WAIT_FB_OFF as usize], "wait.fb_off");
        assert_eq!(NAMES[WAIT_FB_UNKNOWN as usize], "wait.fb_unknown");
        assert_eq!(NAMES[MSGQ_END as usize - 1], "msgq.verify_diff");
    }
}
