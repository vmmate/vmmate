// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-rtlsync/LICENSE)
//! The C ABI the ntdll glue calls (glue/vmmate_rtlsync.h; tests/ffi_header.rs checks the two agree).
//!
//! The glue installs its [`OsTable`] once with [`vmmate_rtlsync_init`], at loader init while the process is
//! single-threaded, and from then on routes every family export here. Every function takes the
//! caller's pointers as Windows does and trusts them as Wine's code does (a bad pointer faults in the
//! caller's thread, as on Windows).

use core::ffi::c_void;
use core::sync::atomic::{AtomicPtr, Ordering};

use crate::cs::CriticalSection;
use crate::os::{Log, Os};
use crate::{addr, cs, cv, once, spin, srw, stats};

/// The host services, as C function pointers (C calling convention on every face).
#[repr(C)]
pub struct OsTable {
    pub thread_id: unsafe extern "C" fn() -> u32,
    pub wait_alert: unsafe extern "C" fn(timeout: *const i64) -> u32,
    pub alert: unsafe extern "C" fn(tid: u32),
    /// may be null: one `alert` per thread
    pub alert_many: Option<unsafe extern "C" fn(tids: *const u32, count: u32)>,
    pub yield_now: unsafe extern "C" fn(),
    pub sem_wait: unsafe extern "C" fn(sem: *mut c_void, timeout_s: u32) -> u32,
    pub sem_release: unsafe extern "C" fn(sem: *mut c_void) -> u32,
    pub shutdown_in_progress: unsafe extern "C" fn() -> i32,
    /// does not return
    pub raise_status: unsafe extern "C" fn(status: u32),
    pub log: unsafe extern "C" fn(what: u32, obj: *const c_void, a: u32, b: u32),
    /// [`FLAG_CS_SPIN`] | [`FLAG_WFE`] | [`FLAG_STATS`] | [`FLAG_SRW_SPIN`]
    pub flags: u32,
    /// the waiter spin budget in ns (0: none; the glue passes [`spin::DEFAULT_SPIN_NS`] without an override)
    pub spin_ns: u32,
}

pub const FLAG_CS_SPIN: u32 = 1;
pub const FLAG_WFE: u32 = 2;
pub const FLAG_STATS: u32 = 4;
pub const FLAG_SRW_SPIN: u32 = 8;

static TABLE: AtomicPtr<OsTable> = AtomicPtr::new(core::ptr::null_mut());

/// The installed table as an [`Os`].
#[derive(Clone, Copy)]
pub struct COs(&'static OsTable);

impl COs {
    /// # Safety
    /// [`vmmate_rtlsync_init`] ran.
    #[inline]
    unsafe fn get() -> COs {
        // SAFETY: caller contract: the table pointer was set to a table that lives for the process.
        COs(unsafe { &*TABLE.load(Ordering::Acquire) })
    }
}

impl Os for COs {
    fn thread_id(&self) -> u32 {
        // SAFETY: the glue's function, no arguments.
        unsafe { (self.0.thread_id)() }
    }
    unsafe fn wait_alert(&self, timeout: *const i64) -> u32 {
        // SAFETY: caller contract passes a null or readable timeout.
        unsafe { (self.0.wait_alert)(timeout) }
    }
    fn alert(&self, tid: u32) {
        // SAFETY: the glue's function.
        unsafe { (self.0.alert)(tid) }
    }
    fn alert_many(&self, tids: &[u32]) {
        match self.0.alert_many {
            // SAFETY: the glue's function; `tids` is readable for its length (at most 64).
            Some(f) => unsafe { f(tids.as_ptr(), tids.len() as u32) },
            None => {
                for &t in tids {
                    self.alert(t);
                }
            }
        }
    }
    fn yield_now(&self) {
        // SAFETY: the glue's function.
        unsafe { (self.0.yield_now)() }
    }
    fn sem_wait(&self, sem: usize, timeout_s: u32) -> u32 {
        // SAFETY: the glue's function; `sem` is the section's own handle.
        unsafe { (self.0.sem_wait)(sem as *mut c_void, timeout_s) }
    }
    fn sem_release(&self, sem: usize) -> u32 {
        // SAFETY: as above.
        unsafe { (self.0.sem_release)(sem as *mut c_void) }
    }
    fn shutdown_in_progress(&self) -> bool {
        // SAFETY: the glue's function.
        unsafe { (self.0.shutdown_in_progress)() != 0 }
    }
    fn raise_status(&self, status: u32) -> ! {
        // SAFETY: the glue's function; RtlRaiseStatus raises a non-continuable exception.
        unsafe { (self.0.raise_status)(status) };
        // a non-continuable exception does not come back; if it ever does, stop here
        loop {
            core::hint::spin_loop();
        }
    }
    fn log(&self, what: Log, obj: usize, a: u32, b: u32) {
        // SAFETY: the glue's function.
        unsafe { (self.0.log)(what as u32, obj as *const c_void, a, b) }
    }
}

/// Installs the host table and the switches (once, before any other call). Returns 1.
///
/// # Safety
/// `os` points to a table that lives for the process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_rtlsync_init(os: *const OsTable) -> i32 {
    // SAFETY: caller contract.
    let t = unsafe { &*os };
    cs::SPIN_DEFAULT.store(t.flags & FLAG_CS_SPIN != 0, Ordering::Relaxed);
    srw::SPIN.store(t.flags & FLAG_SRW_SPIN != 0, Ordering::Relaxed);
    spin::WFE.store(t.flags & FLAG_WFE != 0, Ordering::Relaxed);
    stats::ON.store(t.flags & FLAG_STATS != 0, Ordering::Relaxed);
    spin::SPIN_NS.store(t.spin_ns, Ordering::Relaxed);
    TABLE.store(os as *mut OsTable, Ordering::Release);
    1
}

/// Copies up to `n` counters to `out` (stats.rs order); returns how many exist.
///
/// # Safety
/// `out` null or writable for `n` u64s.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_rtlsync_stats(out: *mut u64, n: u32) -> u32 {
    if out.is_null() {
        return stats::COUNT as u32;
    }
    // SAFETY: caller contract.
    let s = unsafe { core::slice::from_raw_parts_mut(out, n as usize) };
    stats::snapshot(s) as u32
}

macro_rules! export {
    ($(#[$m:meta])* fn $name:ident($($a:ident: $t:ty),*) $(-> $r:ty)? => |$os:ident| $body:expr) => {
        $(#[$m])*
        ///
        /// # Safety
        /// [`vmmate_rtlsync_init`] ran; the pointers are what the Windows function takes.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name($($a: $t),*) $(-> $r)? {
            // SAFETY: caller contract.
            let $os = unsafe { COs::get() };
            // SAFETY: caller contract (the Windows function's own).
            unsafe { $body }
        }
    };
}

export!(/// `RtlEnterCriticalSection`
    fn vmmate_rtlsync_cs_enter(c: *mut CriticalSection) -> u32 => |os| cs::enter(&os, c));
export!(/// `RtlTryEnterCriticalSection`
    fn vmmate_rtlsync_cs_try_enter(c: *mut CriticalSection) -> i32 => |os| cs::try_enter(&os, c) as i32);
export!(/// `RtlLeaveCriticalSection`
    fn vmmate_rtlsync_cs_leave(c: *mut CriticalSection) -> u32 => |os| cs::leave(&os, c));
export!(/// `RtlpWaitForCriticalSection`
    fn vmmate_rtlsync_cs_wait(c: *mut CriticalSection) -> u32 => |os| cs::wait_for(&os, c));
export!(/// `RtlpUnWaitCriticalSection`
    fn vmmate_rtlsync_cs_unwait(c: *mut CriticalSection) -> u32 => |os| cs::unwait(&os, c));
export!(/// `RtlAcquireSRWLockExclusive`
    fn vmmate_rtlsync_srw_acquire_exclusive(l: *mut usize) => |os| srw::acquire_exclusive(&os, l));
export!(/// `RtlAcquireSRWLockShared`
    fn vmmate_rtlsync_srw_acquire_shared(l: *mut usize) => |os| srw::acquire_shared(&os, l));
export!(/// `RtlReleaseSRWLockExclusive`
    fn vmmate_rtlsync_srw_release_exclusive(l: *mut usize) => |os| srw::release_exclusive(&os, l));
export!(/// `RtlReleaseSRWLockShared`
    fn vmmate_rtlsync_srw_release_shared(l: *mut usize) => |os| srw::release_shared(&os, l));
export!(/// `RtlTryAcquireSRWLockExclusive`
    fn vmmate_rtlsync_srw_try_acquire_exclusive(l: *mut usize) -> u8 => |_os| srw::try_acquire_exclusive(l) as u8);
export!(/// `RtlTryAcquireSRWLockShared`
    fn vmmate_rtlsync_srw_try_acquire_shared(l: *mut usize) -> u8 => |_os| srw::try_acquire_shared(l) as u8);
export!(/// `RtlWakeConditionVariable`
    fn vmmate_rtlsync_cv_wake(v: *mut usize) => |os| cv::wake(&os, v));
export!(/// `RtlWakeAllConditionVariable`
    fn vmmate_rtlsync_cv_wake_all(v: *mut usize) => |os| cv::wake_all(&os, v));
export!(/// `RtlSleepConditionVariableCS`
    fn vmmate_rtlsync_cv_sleep_cs(v: *mut usize, c: *mut CriticalSection, timeout: *const i64) -> u32 =>
        |os| cv::sleep_cs(&os, v, c, timeout));
export!(/// `RtlSleepConditionVariableSRW`
    fn vmmate_rtlsync_cv_sleep_srw(v: *mut usize, l: *mut usize, timeout: *const i64, flags: u32) -> u32 =>
        |os| cv::sleep_srw(&os, v, l, timeout, flags));
export!(/// `RtlWaitOnAddress`
    fn vmmate_rtlsync_wait_on_address(a: *const c_void, cmp: *const c_void, size: usize, timeout: *const i64) -> u32 =>
        |os| addr::wait(&os, a.cast::<u8>(), cmp.cast::<u8>(), size, timeout));
/// `RtlWakeAddressSingle`
///
/// # Safety
/// [`vmmate_rtlsync_init`] ran.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_rtlsync_wake_address_single(a: *const c_void) {
    // SAFETY: caller contract.
    let os = unsafe { COs::get() };
    addr::wake_one(&os, a.cast::<u8>());
}

/// `RtlWakeAddressAll`
///
/// # Safety
/// [`vmmate_rtlsync_init`] ran.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmmate_rtlsync_wake_address_all(a: *const c_void) {
    // SAFETY: caller contract.
    let os = unsafe { COs::get() };
    addr::wake_all(&os, a.cast::<u8>());
}
export!(/// `RtlRunOnceBeginInitialize`
    fn vmmate_rtlsync_run_once_begin(o: *mut usize, flags: u32, context: *mut *mut c_void) -> u32 =>
        |os| once::begin(&os, o, flags, context));
export!(/// `RtlRunOnceComplete`
    fn vmmate_rtlsync_run_once_complete(o: *mut usize, flags: u32, context: *mut c_void) -> u32 =>
        |os| once::complete(&os, o, flags, context));
export!(/// `RtlRunOnceExecuteOnce`
    fn vmmate_rtlsync_run_once_execute(o: *mut usize, func: once::InitFn, param: *mut c_void, context: *mut *mut c_void) -> u32 =>
        |os| once::execute(&os, o, func, param, context));
