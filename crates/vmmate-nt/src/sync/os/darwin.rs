// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The Darwin sleeps and wakes (the product; see the parent module): `os_sync_*` and the kqueue
//! timer, as sync/os.rs made them before the host split.

use super::{Kq, Woke, blocking, now};
use core::sync::atomic::AtomicU32;

unsafe extern "C" {
    fn os_sync_wait_on_address(addr: *mut libc::c_void, value: u64, size: usize, flags: u32)
    -> i32;
    fn os_sync_wait_on_address_with_deadline(
        addr: *mut libc::c_void,
        value: u64,
        size: usize,
        flags: u32,
        clockid: u32,
        deadline: u64,
    ) -> i32;
    fn os_sync_wake_by_address_any(addr: *mut libc::c_void, size: usize, flags: u32) -> i32;
    fn os_sync_wake_by_address_all(addr: *mut libc::c_void, size: usize, flags: u32) -> i32;
}

/// `OS_SYNC_WAIT_ON_ADDRESS_SHARED` / `OS_SYNC_WAKE_BY_ADDRESS_SHARED`.
const SHARED: u32 = 1;
/// `OS_CLOCK_MACH_ABSOLUTE_TIME`.
const CLOCK_MACH_ABSOLUTE: u32 = 32;

/// One sleep while `*word == expect` until `deadline` (Mach absolute time): < 0 with errno set
/// on failure (`ETIMEDOUT` at the deadline).
pub(super) fn wait_on(word: &AtomicU32, expect: u32, shared: bool, deadline: Option<u64>) -> i32 {
    let addr = word.as_ptr().cast::<libc::c_void>();
    let flags = if shared { SHARED } else { 0 };
    // SAFETY: a live aligned 32-bit word.
    unsafe {
        match deadline {
            None => os_sync_wait_on_address(addr, expect as u64, 4, flags),
            Some(d) => os_sync_wait_on_address_with_deadline(
                addr,
                expect as u64,
                4,
                flags,
                CLOCK_MACH_ABSOLUTE,
                d,
            ),
        }
    }
}

/// Wakes one (`all` false) or every thread sleeping on `word`.
pub(super) fn wake(word: &AtomicU32, shared: bool, all: bool) {
    let flags = if shared { SHARED } else { 0 };
    // SAFETY: a live aligned 32-bit word; ENOENT (nobody waiting) is fine.
    unsafe {
        if all {
            os_sync_wake_by_address_all(word.as_ptr().cast(), 4, flags)
        } else {
            os_sync_wake_by_address_any(word.as_ptr().cast(), 4, flags)
        }
    };
}

impl Kq {
    pub fn open() -> Option<Kq> {
        // SAFETY: plain syscalls on a descriptor this call owns.
        unsafe {
            let kq = libc::kqueue();
            if kq < 0 {
                return None;
            }
            libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC);
            let mut ev: libc::kevent = core::mem::zeroed();
            ev.ident = 1;
            ev.filter = libc::EVFILT_USER;
            ev.flags = libc::EV_ADD | libc::EV_CLEAR;
            if libc::kevent(kq, &ev, 1, core::ptr::null_mut(), 0, core::ptr::null()) < 0 {
                libc::close(kq);
                return None;
            }
            Some(Kq(kq))
        }
    }

    /// Sleeps until triggered or until `deadline` (Mach absolute time; `None` = forever).
    pub fn sleep(&self, deadline: Option<u64>) -> Woke {
        // SAFETY: plain syscalls on our descriptor and locals.
        unsafe {
            let mut ch: libc::kevent = core::mem::zeroed();
            let mut n_ch = 0;
            if let Some(d) = deadline {
                if d <= now() {
                    return Woke::Timeout;
                }
                ch.ident = 2;
                ch.filter = libc::EVFILT_TIMER;
                ch.flags = libc::EV_ADD | libc::EV_ONESHOT;
                ch.fflags = libc::NOTE_MACHTIME | libc::NOTE_ABSOLUTE | libc::NOTE_CRITICAL;
                ch.data = d.min(i64::MAX as u64) as isize;
                n_ch = 1;
            }
            let mut out: libc::kevent = core::mem::zeroed();
            let n = blocking(|| libc::kevent(self.0, &ch, n_ch, &mut out, 1, core::ptr::null()));
            if n == 1 && out.filter == libc::EVFILT_TIMER {
                return Woke::Timeout;
            }
            if n == 1 && out.filter == libc::EVFILT_USER && deadline.is_some() {
                // drop the armed timer so it cannot end a later sleep early
                ch.flags = libc::EV_DELETE;
                ch.fflags = 0;
                libc::kevent(self.0, &ch, 1, core::ptr::null_mut(), 0, core::ptr::null());
            }
            Woke::Woken
        }
    }

    /// Wakes the thread sleeping (or about to sleep) on kqueue `kq`.
    pub fn trigger(kq: i32) {
        // SAFETY: plain syscall; a closed descriptor fails harmlessly (EBADF).
        unsafe {
            let mut ev: libc::kevent = core::mem::zeroed();
            ev.ident = 1;
            ev.filter = libc::EVFILT_USER;
            ev.fflags = libc::NOTE_TRIGGER;
            libc::kevent(kq, &ev, 1, core::ptr::null_mut(), 0, core::ptr::null());
        }
    }
}
