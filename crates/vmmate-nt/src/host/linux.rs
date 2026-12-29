// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The Linux host (a test host only, see the parent module): glibc and Linux system calls with
//! the Darwin bodies' meaning.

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

/// The calling thread's system-wide thread id (`gettid`).
pub fn thread_id() -> u64 {
    // SAFETY: gettid has no preconditions.
    unsafe { libc::gettid() as u64 }
}

/// Darwin's background QoS has no Linux counterpart that matters on a test host: nothing.
pub fn background_qos() {}

/// An epoll descriptor that reports only the peer's close of `fd` (srvwatch): `EPOLLRDHUP`
/// alone (`EPOLLHUP` and `EPOLLERR` are always reported), so data on the socket never wakes it,
/// which Darwin gets from the low-water mark. Edge-triggered, so a pending socket error (which
/// [`eof_watch_wait`] does not count as end of file) is reported once, not on every wait.
/// None when it cannot be made.
pub fn eof_watch(fd: i32, _lowat: isize) -> Option<i32> {
    // SAFETY: epoll_create1 has no preconditions.
    let ep = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
    if ep < 0 {
        return None;
    }
    let mut ev = libc::epoll_event {
        events: (libc::EPOLLRDHUP | libc::EPOLLET) as u32,
        u64: 0,
    };
    // SAFETY: ep is ours; `ev` is a live local.
    if unsafe { libc::epoll_ctl(ep, libc::EPOLL_CTL_ADD, fd, &mut ev) } < 0 {
        // SAFETY: closing the descriptor made above.
        unsafe { libc::close(ep) };
        return None;
    }
    Some(ep)
}

/// One wait on an [`eof_watch`] descriptor (EINTR waits again): `Some(true)` end of file,
/// `Some(false)` another event, `None` timed out or failed.
pub fn eof_watch_wait(ep: i32, timeout_ms: Option<u64>) -> Option<bool> {
    let ms = timeout_ms.map_or(-1, |ms| ms.min(i32::MAX as u64) as i32);
    loop {
        let mut out = libc::epoll_event { events: 0, u64: 0 };
        // SAFETY: ep is open; `out` is a live one-entry buffer.
        let n = unsafe { libc::epoll_wait(ep, &mut out, 1, ms) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        if n <= 0 {
            return None;
        }
        // end of file only, as Darwin's EV_EOF: an error alone is another event
        let eof = (libc::EPOLLRDHUP | libc::EPOLLHUP) as u32;
        return Some(out.events & eof != 0);
    }
}
