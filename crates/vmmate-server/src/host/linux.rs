// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! The Linux host (a test host only, see the parent module): glibc and Linux system calls with the
//! Darwin calls' meaning.

pub mod kq;

/// The calling thread's errno.
#[inline]
pub fn errno() -> i32 {
    // SAFETY: __errno_location() returns this thread's errno slot, always valid to read.
    unsafe { *libc::__errno_location() }
}

/// Sets the calling thread's errno.
#[inline]
pub fn set_errno(e: i32) {
    // SAFETY: as `errno`.
    unsafe { *libc::__errno_location() = e };
}

/// The calling thread's id (`gettid`), a per-thread number (a channel scan's start point).
#[inline]
pub fn thread_number() -> usize {
    // SAFETY: gettid has no preconditions.
    (unsafe { libc::gettid() }) as usize
}

/// Names the calling thread (Linux cuts the name at 15 bytes).
pub fn set_thread_name(name: &core::ffi::CStr) {
    let mut b = [0u8; 16];
    let n = name.to_bytes().len().min(15);
    b[..n].copy_from_slice(&name.to_bytes()[..n]);
    // SAFETY: naming the current thread with a NUL-terminated buffer.
    unsafe { libc::pthread_setname_np(libc::pthread_self(), b.as_ptr().cast()) };
}

/// `OS_SYNC_WAIT_ON_ADDRESS_SHARED` / `OS_SYNC_WAKE_BY_ADDRESS_SHARED`.
const OS_SYNC_SHARED: u32 = 1;

fn futex_op(op: i32, flags: u32) -> i32 {
    if flags & OS_SYNC_SHARED != 0 {
        op
    } else {
        op | libc::FUTEX_PRIVATE_FLAG
    }
}

fn futex_ret(r: libc::c_long) -> i32 {
    if r < 0 { -1 } else { r as i32 }
}

/// `os_sync_wait_on_address` as a futex wait on the low 32 bits (every caller waits on a 4-byte
/// word). 0 when woken (or spuriously), -1 with errno otherwise (EAGAIN: the word differed).
///
/// # Safety
/// `addr` points to a live, 4-byte aligned word.
pub unsafe fn os_sync_wait_on_address(
    addr: *mut core::ffi::c_void,
    value: u64,
    size: usize,
    flags: u32,
) -> i32 {
    debug_assert_eq!(size, 4);
    // SAFETY: the caller's contract; a null timeout waits forever.
    futex_ret(unsafe {
        libc::syscall(
            libc::SYS_futex,
            addr,
            futex_op(libc::FUTEX_WAIT, flags),
            value as u32,
            core::ptr::null::<libc::timespec>(),
        )
    })
}

/// `os_sync_wait_on_address_with_timeout`: `timeout_ns` is relative (the clock argument names
/// Darwin's clock; the futex's relative timeout runs on CLOCK_MONOTONIC). -1 with ETIMEDOUT when
/// it expired.
///
/// # Safety
/// As [`os_sync_wait_on_address`].
pub unsafe fn os_sync_wait_on_address_with_timeout(
    addr: *mut core::ffi::c_void,
    value: u64,
    size: usize,
    flags: u32,
    _clockid: u32,
    timeout_ns: u64,
) -> i32 {
    debug_assert_eq!(size, 4);
    let ts = libc::timespec {
        tv_sec: (timeout_ns / 1_000_000_000).min(i64::MAX as u64) as _,
        tv_nsec: (timeout_ns % 1_000_000_000) as _,
    };
    // SAFETY: the caller's contract; `ts` is a live local.
    futex_ret(unsafe {
        libc::syscall(
            libc::SYS_futex,
            addr,
            futex_op(libc::FUTEX_WAIT, flags),
            value as u32,
            &ts as *const libc::timespec,
        )
    })
}

/// `os_sync_wake_by_address_any`: wakes one waiter; -1 with ENOENT when there was none.
///
/// # Safety
/// As [`os_sync_wait_on_address`].
pub unsafe fn os_sync_wake_by_address_any(
    addr: *mut core::ffi::c_void,
    size: usize,
    flags: u32,
) -> i32 {
    debug_assert_eq!(size, 4);
    // SAFETY: the caller's contract.
    let r = unsafe { libc::syscall(libc::SYS_futex, addr, futex_op(libc::FUTEX_WAKE, flags), 1) };
    if r == 0 {
        set_errno(libc::ENOENT);
        return -1;
    }
    futex_ret(r).min(0)
}

/// Darwin's QoS classes have no Linux counterpart that matters on a test host: nothing.
///
/// # Safety
/// None (unsafe only to match the Darwin declaration).
pub unsafe fn pthread_set_qos_class_self_np(_qos: u32, _relpri: i32) -> i32 {
    0
}

/// No QoS class on Linux: QOS_CLASS_UNSPECIFIED.
///
/// # Safety
/// None (unsafe only to match the Darwin declaration).
pub unsafe fn qos_class_self() -> u32 {
    0
}
