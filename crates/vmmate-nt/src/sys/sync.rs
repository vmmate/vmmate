// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K3's served sync-object calls (family SYNC): events, semaphores, mutants and timers created
//! by the PE side live in this process (`crate::sync`), with no wineserver object behind them.
//!
//! - `NtCreate{Event,Semaphore,Mutant,Timer}`: unnamed, no root directory, no security
//!   descriptor, not inheritable (`OBJ_OPENIF`/`OBJ_CASE_INSENSITIVE` allowed, as kernelbase
//!   passes them) -> a local object; anything else -> Wine.
//! - the operations on a handle: a local handle is served here; a promoted one goes to Wine with
//!   its server handle; any other handle goes to Wine unchanged (counted as a fallback, so the
//!   counters show what is still the server's).
//!
//! Wine's own C callers reach the same code through the hooks of patch 0064 (`sync/ffi.rs`).
//! Switches: `VMMATE_NT_SYNC=0` (no local objects at all: everything Wine's), per call
//! `VMMATE_NT_OFF=NtCreateEvent,...`. Never verifiable (they change state).

use crate::family::Family;
use crate::stats;
use crate::sync::{self, ffi, status::*};
use crate::table::{Entry, F_COUNT, F_FALLBACK, Handler};

/// `OBJECT_ATTRIBUTES` (64-bit layout).
#[repr(C)]
pub struct ObjAttr {
    pub length: u32,
    pub root: u64,
    pub name: u64,
    pub attributes: u32,
    pub sd: u64,
    pub sqos: u64,
}
const _: () = assert!(core::mem::size_of::<ObjAttr>() == 48);

/// The attributes when a create can be local (unnamed, private, default security), else None.
///
/// # Safety
/// `attr` NULL or readable (a fault is Wine's syscall fault path: no lock is held).
pub unsafe fn local_attrs(attr: *const ObjAttr) -> Option<u32> {
    if attr.is_null() {
        return Some(0);
    }
    // SAFETY: caller contract.
    let a = unsafe { core::ptr::read_unaligned(attr) };
    let allowed = OBJ_CASE_INSENSITIVE | OBJ_OPENIF | OBJ_EXCLUSIVE;
    (a.length as usize == core::mem::size_of::<ObjAttr>()
        && a.root == 0
        && a.name == 0
        && a.sd == 0
        && a.attributes & !allowed == 0)
        .then_some(a.attributes)
}

#[inline]
fn count(e: &Entry, f: u8, which: usize) {
    if f & F_COUNT != 0 {
        e.count(which);
    }
}

macro_rules! create_entry {
    ($st:ident, $name:literal, $nargs:literal, $f:ident, ($($a:ident: $t:ty),*), |$out:ident, $access:ident, $attrs:ident| $body:block) => {
        create_entry!($st, $name, $nargs, $f, ($($a: $t),*), local_if = true, |$out, $access, $attrs| $body);
    };
    ($st:ident, $name:literal, $nargs:literal, $f:ident, ($($a:ident: $t:ty),*), local_if = $keep:expr, |$out:ident, $access:ident, $attrs:ident| $body:block) => {
        pub static $st: Entry =
            Entry::new($name, Family::Sync, 0, $nargs, false, Handler($f as *const ()));

        /// # Safety
        /// Called by Wine's dispatcher with the caller's arguments.
        pub unsafe extern "C" fn $f($out: *mut u64, $access: u32, attr: *const ObjAttr $(, $a: $t)*) -> u32 {
            type F = unsafe extern "C" fn(*mut u64, u32, *const ObjAttr $(, $t)*) -> u32;
            let e = &$st;
            let f = e.flags();
            // SAFETY: the caller's attributes (read before any lock).
            let local = if f & F_FALLBACK == 0 && $keep && sync::creates_local() { unsafe { local_attrs(attr) } } else { None };
            let Some($attrs) = local else {
                count(e, f, stats::FALLBACK);
                // SAFETY: Wine's function of this signature.
                return unsafe { e.wine::<F>()($out, $access, attr $(, $a)*) };
            };
            count(e, f, stats::RUST);
            // SAFETY: the caller's pointer; written first, as Wine does (a bad one faults here).
            unsafe { *$out = 0 };
            let r: Result<u64, u32> = $body;
            match r {
                Ok(h) => {
                    // SAFETY: as above.
                    unsafe { *$out = h };
                    STATUS_SUCCESS
                }
                Err(st) => st,
            }
        }
    };
}

create_entry!(CREATE_EVENT, "NtCreateEvent", 5, nt_create_event, (ty: u32, state: u32), |out, access, attrs| {
    match ty {
        0 | 1 => sync::create(
            if ty == 0 { sync::K_EVENT_MANUAL } else { sync::K_EVENT_AUTO },
            access,
            attrs,
            (state & 0xff != 0) as i32,
            0,
        ),
        _ => Err(STATUS_INVALID_PARAMETER),
    }
});

create_entry!(CREATE_SEMAPHORE, "NtCreateSemaphore", 5, nt_create_semaphore, (initial: i32, max: i32), |out, access, attrs| {
    if max <= 0 || initial < 0 || initial > max {
        Err(STATUS_INVALID_PARAMETER)
    } else {
        sync::create(sync::K_SEMAPHORE, access, attrs, initial, max)
    }
});

// A mutex created owned goes to Wine's server: an owned-at-creation mutex is the kind handed to
// other processes while its creator holds it. Chromium's sandbox broker (Firefox's content
// processes) creates its "server alive" mutex owned, then another thread duplicates it into every
// sandboxed child; when K3 could not promote a mutex owned by another thread, the failed duplicate
// made the broker kill each child. Promotion now keeps the owner (msync record,
// `sync::promote_once`), for unowned mutexes that a thread holds later; owned-at-creation ones
// stay on the server. Unowned mutexes stay local.
create_entry!(CREATE_MUTANT, "NtCreateMutant", 4, nt_create_mutant, (owned: u32), local_if = owned & 0xff == 0, |out, access, attrs| {
    sync::create(sync::K_MUTEX, access, attrs, 0, 0)
});

create_entry!(CREATE_TIMER, "NtCreateTimer", 4, nt_create_timer, (ty: u32), |out, access, attrs| {
    match ty {
        0 | 1 => sync::create(
            if ty == 0 { sync::K_TIMER_MANUAL } else { sync::K_TIMER_AUTO },
            access,
            attrs,
            0,
            0,
        ),
        _ => Err(STATUS_INVALID_PARAMETER),
    }
});

// Patch 0080: completion ports and keyed events (`sync/iocp.rs`, `sync/keyed.rs`). Their
// operations reach K3 through the hooks in Wine's functions (every caller, PE or Wine's own).
create_entry!(CREATE_IO_COMPLETION, "NtCreateIoCompletion", 4, nt_create_io_completion, (threads: u32), |out, access, attrs| {
    let _ = threads; // the concurrency value is not enforced (nor by Wine's server)
    sync::iocp::create(access, attrs)
});

create_entry!(CREATE_KEYED_EVENT, "NtCreateKeyedEvent", 4, nt_create_keyed_event, (flags: u32), |out, access, attrs| {
    let _ = flags;
    sync::keyed::create(access, attrs)
});

/// An operation on a handle: local -> `ffi` (forwarding a promoted one), else Wine.
macro_rules! handle_entry {
    ($st:ident, $name:literal, $nargs:literal, $f:ident, ($($a:ident: $t:ty),*), $pre:expr, |$h:ident, $fwd:ident| $call:expr) => {
        pub static $st: Entry =
            Entry::new($name, Family::Sync, 0, $nargs, false, Handler($f as *const ()));

        /// # Safety
        /// Called by Wine's dispatcher with the caller's arguments.
        pub unsafe extern "C" fn $f($h: u64 $(, $a: $t)*) -> u32 {
            type F = unsafe extern "C" fn(u64 $(, $t)*) -> u32;
            let e = &$st;
            let f = e.flags();
            if f & F_FALLBACK == 0 && sync::is_local($h) {
                let pre: Option<u32> = $pre;
                if let Some(st) = pre {
                    return st;
                }
                let mut $fwd = 0u64;
                // SAFETY: the caller's arguments.
                let st: u32 = unsafe { $call };
                if st != VMM_FORWARD {
                    count(e, f, stats::RUST);
                    return st;
                }
                count(e, f, stats::FALLBACK);
                // SAFETY: Wine's function of this signature, on the server handle.
                return unsafe { e.wine::<F>()($fwd $(, $a)*) };
            }
            count(e, f, stats::FALLBACK);
            // SAFETY: Wine's function of this signature.
            unsafe { e.wine::<F>()($h $(, $a)*) }
        }
    };
}

fn flush() {
    if let Some(h) = sync::host::get() {
        // SAFETY: host call (patch 0052: kept requests go before another thread can see this).
        unsafe { (h.flush)() };
    }
}

handle_entry!(SET_EVENT, "NtSetEvent", 2, nt_set_event, (prev: *mut i32), { flush(); None },
    |h, fwd| ffi::vmm_sync_set_event(h, prev, &mut fwd));
handle_entry!(RESET_EVENT, "NtResetEvent", 2, nt_reset_event, (prev: *mut i32), None,
    |h, fwd| ffi::vmm_sync_reset_event(h, prev, &mut fwd));
handle_entry!(PULSE_EVENT, "NtPulseEvent", 2, nt_pulse_event, (prev: *mut i32), { flush(); None },
    |h, fwd| ffi::vmm_sync_pulse_event(h, prev, &mut fwd));
handle_entry!(
    CLEAR_EVENT,
    "NtClearEvent",
    1,
    nt_clear_event,
    (),
    None,
    |h, fwd| ffi::vmm_sync_reset_event(h, core::ptr::null_mut(), &mut fwd)
);
handle_entry!(QUERY_EVENT, "NtQueryEvent", 5, nt_query_event, (class: u32, info: *mut u32, len: u32, ret_len: *mut u32),
    if class != 0 { Some(STATUS_INVALID_INFO_CLASS) } else if len != 8 { Some(STATUS_INFO_LENGTH_MISMATCH) } else { None },
    |h, fwd| ffi::vmm_sync_query_event(h, info, ret_len, &mut fwd));
handle_entry!(RELEASE_SEMAPHORE, "NtReleaseSemaphore", 3, nt_release_semaphore, (count_: u32, prev: *mut i32), { flush(); None },
    |h, fwd| ffi::vmm_sync_release_semaphore(h, count_, prev, &mut fwd));
handle_entry!(QUERY_SEMAPHORE, "NtQuerySemaphore", 5, nt_query_semaphore, (class: u32, info: *mut i32, len: u32, ret_len: *mut u32),
    if class != 0 { Some(STATUS_INVALID_INFO_CLASS) } else if len != 8 { Some(STATUS_INFO_LENGTH_MISMATCH) } else { None },
    |h, fwd| ffi::vmm_sync_query_semaphore(h, info, ret_len, &mut fwd));
handle_entry!(RELEASE_MUTANT, "NtReleaseMutant", 2, nt_release_mutant, (prev: *mut i32), { flush(); None },
    |h, fwd| ffi::vmm_sync_release_mutant(h, prev, &mut fwd));
handle_entry!(QUERY_MUTANT, "NtQueryMutant", 5, nt_query_mutant, (class: u32, info: *mut u8, len: u32, ret_len: *mut u32),
    if class != 0 { Some(STATUS_INVALID_INFO_CLASS) } else if len != 8 { Some(STATUS_INFO_LENGTH_MISMATCH) } else { None },
    |h, fwd| ffi::vmm_sync_query_mutant(h, info, ret_len, &mut fwd));
handle_entry!(SET_TIMER, "NtSetTimer", 7, nt_set_timer,
    (when: *const i64, callback: *const libc::c_void, arg: *const libc::c_void, resume: u32, period: i32, state: *mut u8), None,
    |h, fwd| { let _ = arg; ffi::vmm_sync_set_timer(h, when, callback, resume, period, state, &mut fwd) });
handle_entry!(CANCEL_TIMER, "NtCancelTimer", 2, nt_cancel_timer, (state: *mut u8), None,
    |h, fwd| ffi::vmm_sync_cancel_timer(h, state, &mut fwd));
handle_entry!(QUERY_TIMER, "NtQueryTimer", 5, nt_query_timer, (class: u32, info: *mut u8, len: u32, ret_len: *mut u32),
    if class != 0 { Some(STATUS_INVALID_INFO_CLASS) } else if len < 16 { Some(STATUS_INFO_LENGTH_MISMATCH) } else { None },
    |h, fwd| ffi::vmm_sync_query_timer(h, info, ret_len, &mut fwd));

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};

    static WINE_CALLS: AtomicU32 = AtomicU32::new(0);
    const WINE_HANDLE: u64 = 0x1234;

    unsafe extern "C" fn wine_create_mutant(
        out: *mut u64,
        _: u32,
        _: *const ObjAttr,
        owned: u32,
    ) -> u32 {
        WINE_CALLS.fetch_add(1, Ordering::SeqCst);
        // SAFETY: the test's out pointer.
        unsafe { *out = WINE_HANDLE | (owned as u64 & 1) << 16 };
        STATUS_SUCCESS
    }

    /// An owned-at-creation mutex goes to Wine's server (another thread may have to duplicate it
    /// into another process while its creator holds it); an unowned one is local.
    #[test]
    fn owned_mutex_is_created_by_wine() {
        let _g = crate::obj::TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::sync::host::test_host::install();
        CREATE_MUTANT
            .wine
            .store(wine_create_mutant as *const () as usize, Ordering::SeqCst);
        CREATE_MUTANT.flags.store(0, Ordering::SeqCst);
        let mut h = 0u64;
        // SAFETY: local out pointer, no attributes.
        let st = unsafe { nt_create_mutant(&mut h, 0x001f_0001, core::ptr::null(), 1) };
        assert_eq!((st, h), (STATUS_SUCCESS, WINE_HANDLE | 1 << 16));
        assert_eq!(WINE_CALLS.load(Ordering::SeqCst), 1);

        let mut l = 0u64;
        // SAFETY: as above.
        let st = unsafe { nt_create_mutant(&mut l, 0x001f_0001, core::ptr::null(), 0) };
        assert_eq!(st, STATUS_SUCCESS);
        assert!(sync::is_local(l), "{l:#x}");
        assert_eq!(WINE_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(sync::close(l), STATUS_SUCCESS);
    }
}
