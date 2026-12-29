// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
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

/// The calling thread's system-wide thread id (`pthread_threadid_np`).
pub fn thread_id() -> u64 {
    let mut tid = 0u64;
    // SAFETY: plain libc call for the calling thread.
    unsafe { libc::pthread_threadid_np(libc::pthread_self(), &mut tid) };
    tid
}

/// Runs the calling (helper) thread at background QoS.
pub fn background_qos() {
    // SAFETY: QoS of this thread only.
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0) };
}

/// A kqueue that reports only end of file on `fd` (srvwatch): the read filter carries a
/// low-water mark of `lowat`, above anything the peer sends, so only `EV_EOF` (which the kernel
/// reports before the mark is looked at) wakes it. None when it cannot be made.
pub fn eof_watch(fd: i32, lowat: isize) -> Option<i32> {
    // SAFETY: kqueue has no preconditions.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return None;
    }
    let ev = libc::kevent {
        ident: fd as libc::uintptr_t,
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD | libc::EV_CLEAR,
        fflags: libc::NOTE_LOWAT,
        data: lowat,
        udata: core::ptr::null_mut(),
    };
    // SAFETY: kq is ours; one change in, no events out.
    let r = unsafe { libc::kevent(kq, &ev, 1, core::ptr::null_mut(), 0, core::ptr::null()) };
    if r < 0 {
        // SAFETY: closing the kqueue made above.
        unsafe { libc::close(kq) };
        return None;
    }
    // not inherited by a program the process execs (a child of its own gets its own watch)
    // SAFETY: fcntl on our descriptor.
    unsafe { libc::fcntl(kq, libc::F_SETFD, libc::FD_CLOEXEC) };
    Some(kq)
}

/// One wait on an [`eof_watch`] descriptor (EINTR waits again): `Some(true)` end of file,
/// `Some(false)` another event, `None` timed out or failed.
pub fn eof_watch_wait(kq: i32, timeout_ms: Option<u64>) -> Option<bool> {
    loop {
        match eof_watch_once(kq, timeout_ms) {
            Err(()) => continue,
            Ok(r) => return r,
        }
    }
}

#[allow(clippy::result_unit_err, reason = "private: Err(()) is EINTR")]
fn eof_watch_once(kq: i32, timeout_ms: Option<u64>) -> Result<Option<bool>, ()> {
    let ts = timeout_ms.map(|ms| libc::timespec {
        tv_sec: (ms / 1000) as libc::time_t,
        tv_nsec: ((ms % 1000) * 1_000_000) as libc::c_long,
    });
    // SAFETY: a zeroed kevent is a valid out-buffer.
    let mut out: libc::kevent = unsafe { core::mem::zeroed() };
    let tp = ts
        .as_ref()
        .map_or(core::ptr::null(), |t| t as *const libc::timespec);
    // SAFETY: kq is open; out and ts are valid for the call.
    let n = unsafe { libc::kevent(kq, core::ptr::null(), 0, &mut out, 1, tp) };
    if n == 0 {
        return Ok(None); // timed out
    }
    if n < 0 {
        return if errno() == libc::EINTR {
            Err(())
        } else {
            Ok(None)
        };
    }
    Ok(Some(out.flags & libc::EV_EOF != 0))
}
