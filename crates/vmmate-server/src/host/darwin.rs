// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The Darwin host (the product): libSystem calls, as the modules made them before the split.

/// The calling thread's errno.
#[inline]
pub fn errno() -> i32 {
    // SAFETY: __error() returns this thread's errno slot, always valid to read.
    unsafe { *libc::__error() }
}

/// Sets the calling thread's errno.
#[inline]
pub fn set_errno(e: i32) {
    // SAFETY: as `errno`.
    unsafe { *libc::__error() = e };
}

/// The calling thread's Mach port name, a small per-thread number (a channel scan's start point).
#[inline]
pub fn thread_number() -> usize {
    // SAFETY: a plain call.
    (unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) }) as usize
}

/// Names the calling thread.
#[inline]
pub fn set_thread_name(name: &core::ffi::CStr) {
    // SAFETY: naming the current thread.
    unsafe { libc::pthread_setname_np(name.as_ptr()) };
}

unsafe extern "C" {
    pub fn os_sync_wait_on_address(
        addr: *mut core::ffi::c_void,
        value: u64,
        size: usize,
        flags: u32,
    ) -> i32;
    pub fn os_sync_wake_by_address_any(
        addr: *mut core::ffi::c_void,
        size: usize,
        flags: u32,
    ) -> i32;
    pub fn os_sync_wait_on_address_with_timeout(
        addr: *mut core::ffi::c_void,
        value: u64,
        size: usize,
        flags: u32,
        clockid: u32,
        timeout_ns: u64,
    ) -> i32;
    pub fn pthread_set_qos_class_self_np(qos: u32, relpri: i32) -> i32;
    pub fn qos_class_self() -> u32;
}

/// kqueue: libc's own.
pub mod kq {
    pub use libc::{
        EV_ADD, EV_CLEAR, EV_DELETE, EV_EOF, EV_ERROR, EV_ONESHOT, EVFILT_PROC, EVFILT_READ,
        EVFILT_SIGNAL, EVFILT_TIMER, EVFILT_USER, EVFILT_VNODE, NOTE_ATTRIB, NOTE_CRITICAL,
        NOTE_DELETE, NOTE_EXIT, NOTE_EXTEND, NOTE_RENAME, NOTE_SECONDS, NOTE_TRIGGER,
        NOTE_USECONDS, NOTE_WRITE, O_EVTONLY, kevent, kqueue,
    };
}
