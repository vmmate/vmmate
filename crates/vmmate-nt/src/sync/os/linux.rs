// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The Linux sleeps and wakes (a test host only, see crate::host): `futex` for the
//! wait-on-address calls and an `eventfd` with `ppoll` for the precise timer. Deadlines are
//! `CLOCK_MONOTONIC` nanoseconds (crate::mach on Linux), which `FUTEX_WAIT_BITSET` takes as an
//! absolute time directly.

use super::{Kq, Woke, blocking, now};
use core::sync::atomic::AtomicU32;

fn timespec(ns: u64) -> libc::timespec {
    libc::timespec {
        tv_sec: (ns / 1_000_000_000).min(i64::MAX as u64) as libc::time_t,
        tv_nsec: (ns % 1_000_000_000) as libc::c_long,
    }
}

/// One sleep while `*word == expect` until `deadline` (monotonic ns): < 0 with errno set on
/// failure (`ETIMEDOUT` at the deadline, `EAGAIN` when the word differs). Without `shared` the
/// futex is process-private; with it the kernel keys the wait on the backing page, as Darwin's
/// `OS_SYNC_WAIT_ON_ADDRESS_SHARED` keys it on the memory object.
pub(super) fn wait_on(word: &AtomicU32, expect: u32, shared: bool, deadline: Option<u64>) -> i32 {
    let op = libc::FUTEX_WAIT_BITSET | if shared { 0 } else { libc::FUTEX_PRIVATE_FLAG };
    let ts = deadline.map(timespec);
    let tp = ts
        .as_ref()
        .map_or(core::ptr::null(), |t| t as *const libc::timespec);
    // SAFETY: a live aligned 32-bit word; `tp` is null or a live absolute timespec.
    unsafe {
        libc::syscall(
            libc::SYS_futex,
            word.as_ptr(),
            op,
            expect,
            tp,
            core::ptr::null::<u32>(),
            libc::FUTEX_BITSET_MATCH_ANY,
        ) as i32
    }
}

/// Wakes one (`all` false) or every thread sleeping on `word`.
pub(super) fn wake(word: &AtomicU32, shared: bool, all: bool) {
    let op = libc::FUTEX_WAKE | if shared { 0 } else { libc::FUTEX_PRIVATE_FLAG };
    let n = if all { i32::MAX } else { 1 };
    // SAFETY: a live aligned 32-bit word; waking nobody is fine.
    unsafe { libc::syscall(libc::SYS_futex, word.as_ptr(), op, n) };
}

impl Kq {
    /// An `eventfd` standing in for Darwin's kqueue: a trigger adds to its counter, which stays
    /// readable until the sleep that sees it reads it back to 0 (`EV_CLEAR`), so no wake is lost.
    pub fn open() -> Option<Kq> {
        // SAFETY: eventfd has no preconditions.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        (fd >= 0).then_some(Kq(fd))
    }

    /// Sleeps until triggered or until `deadline` (monotonic ns; `None` = forever).
    pub fn sleep(&self, deadline: Option<u64>) -> Woke {
        let rel = match deadline {
            Some(d) => {
                let t = now();
                if d <= t {
                    return Woke::Timeout;
                }
                Some(timespec(d - t))
            }
            None => None,
        };
        let tp = rel
            .as_ref()
            .map_or(core::ptr::null(), |t| t as *const libc::timespec);
        let mut p = libc::pollfd {
            fd: self.0,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one live pollfd; `tp` is null or a live relative timespec; no signal mask change.
        let n = blocking(|| unsafe { libc::ppoll(&mut p, 1, tp, core::ptr::null()) });
        if n == 0 {
            return Woke::Timeout;
        }
        if n == 1 {
            let mut v = 0u64;
            // SAFETY: an 8-byte read into a live u64 (non-blocking: a racing reader leaves EAGAIN).
            unsafe { libc::read(self.0, (&mut v as *mut u64).cast(), 8) };
        }
        Woke::Woken
    }

    /// Wakes the thread sleeping (or about to sleep) on `kq`.
    pub fn trigger(kq: i32) {
        let one = 1u64;
        // SAFETY: an 8-byte write from a live u64; a closed descriptor fails harmlessly (EBADF).
        unsafe { libc::write(kq, (&one as *const u64).cast(), 8) };
    }
}
