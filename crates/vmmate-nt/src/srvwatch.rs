// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The wineserver watch (2026-11-02): a Windows process ends when its server
//! connection closes.
//!
//! Upstream Wine notices a dead wineserver only on a thread that talks to it: a request or a
//! server wait reads end of file and that thread aborts (`abort_thread`, the process with its
//! last thread). With in-process synchronisation (msync, vmmate-nt's own waits) an idle
//! process never talks to the server: every thread sits in a futex or Mach wait, GetMessage
//! included. A process whose server died then lives on forever, holding its memory, its GPU
//! client and a Dock icon (2026-11-01: services.exe, explorer.exe and TreeSize's installer
//! with two children, in two environments, alive 22 h with no server).
//!
//! One thread per process (started by `vmm_file_set_socket`, right after `server_init_process`
//! connected) waits in `kevent` on the descriptor socket ntdll keeps to the server
//! (`fd_socket`). It costs no wakeups: the read filter carries a low-water mark above anything
//! the server sends there (a descriptor pass is a few bytes), so only end of file (`EV_EOF`,
//! which the kernel reports before the mark is looked at) wakes it. The server closes that
//! socket when it exits, is killed, or drops the process; the process then has nothing left to
//! do. After a grace period (a process that is exiting by itself finishes, keeping its own
//! exit status), the thread ends the process with `_exit(`[`EXIT_SERVER_GONE`]`)`: a distinct Unix
//! status (upstream's `abort_thread(0)` gives 0), so a server crash shows in the creator's wait
//! status and in logs.
//!
//! The thread is not a Wine thread (no TEB, every signal blocked), never touches the socket
//! (no read, no write: ntdll's own traffic is unchanged), and runs at background QoS.

use core::sync::atomic::{AtomicBool, Ordering};

/// How long the process may still run after its server connection closed: an exit in progress
/// (the server drops a terminating process's connection) completes long before.
pub const GRACE_MS: u64 = 2_000;

/// The Unix exit status of a process ended by the watch (sysexits' EX_OSERR: an operating
/// system error, here the lost wineserver).
pub const EXIT_SERVER_GONE: i32 = 71;

/// A read low-water mark no message on the descriptor socket reaches (the kernel clips it to
/// the receive buffer's size, which descriptor passes never fill).
const LOWAT: isize = 1 << 30;

static STARTED: AtomicBool = AtomicBool::new(false);

/// A kqueue that reports only end of file on `fd` (see the module). None when it cannot be
/// made (the caller then has no watch, as before).
pub fn arm(fd: i32) -> Option<i32> {
    if fd < 0 {
        return None;
    }
    crate::host::eof_watch(fd, LOWAT)
}

/// Waits on `kq` (from [`arm`]) until its descriptor reports end of file, or `timeout_ms`
/// passes (None: forever). True on end of file. A wakeup that is not one (the low-water mark
/// reached after all, EINTR) waits again.
pub fn wait_eof(kq: i32, timeout_ms: Option<u64>) -> bool {
    loop {
        match crate::host::eof_watch_wait(kq, timeout_ms) {
            None => return false, // timed out, or the wait failed
            Some(true) => return true,
            Some(false) if timeout_ms.is_some() => return false,
            Some(false) => {}
        }
    }
}

/// Starts the watch on `fd` (ntdll's descriptor socket) once per process. Returns whether the
/// thread runs.
pub fn start(fd: i32) -> bool {
    if STARTED.swap(true, Ordering::AcqRel) {
        return false;
    }
    let Some(kq) = arm(fd) else {
        return false;
    };
    // SAFETY: a detached thread started with every signal blocked (Wine's handlers expect a Wine
    // thread), then the caller's mask restored; the argument is a plain integer.
    unsafe {
        let mut all: libc::sigset_t = core::mem::zeroed();
        let mut old: libc::sigset_t = core::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
        let mut attr: libc::pthread_attr_t = core::mem::zeroed();
        libc::pthread_attr_init(&mut attr);
        libc::pthread_attr_setdetachstate(&mut attr, libc::PTHREAD_CREATE_DETACHED);
        libc::pthread_attr_setstacksize(&mut attr, 32 << 10);
        let mut t: libc::pthread_t = core::mem::zeroed();
        let ok = libc::pthread_create(&mut t, &attr, main, kq as usize as *mut libc::c_void) == 0;
        libc::pthread_attr_destroy(&mut attr);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, core::ptr::null_mut());
        if !ok {
            libc::close(kq);
        }
        ok
    }
}

extern "C" fn main(arg: *mut libc::c_void) -> *mut libc::c_void {
    let kq = arg as usize as i32;
    // SAFETY: naming and QoS of this thread only.
    unsafe {
        #[cfg(target_os = "macos")]
        libc::pthread_setname_np(c"vmmate-srvwatch".as_ptr());
        #[cfg(target_os = "linux")]
        libc::pthread_setname_np(libc::pthread_self(), c"vmmate-srvwatch".as_ptr());
    }
    crate::host::background_qos();
    if !wait_eof(kq, None) {
        return core::ptr::null_mut(); // the kqueue failed: no watch
    }
    // an exit in progress keeps its own status
    let mut ts = libc::timespec {
        tv_sec: (GRACE_MS / 1000) as libc::time_t,
        tv_nsec: ((GRACE_MS % 1000) * 1_000_000) as libc::c_long,
    };
    // SAFETY: nanosleep with owned timespecs (signals are blocked on this thread).
    unsafe {
        let mut rem: libc::timespec = core::mem::zeroed();
        while libc::nanosleep(&ts, &mut rem) != 0 && crate::host::errno() == libc::EINTR {
            ts = rem;
        }
    }
    crate::log::line(format_args!(
        "wineserver connection closed: process {} exits (status {EXIT_SERVER_GONE})",
        // SAFETY: getpid has no preconditions.
        unsafe { libc::getpid() }
    ));
    // SAFETY: ends the process at once, as upstream's abort_thread does on a dead server.
    unsafe { libc::_exit(EXIT_SERVER_GONE) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    /// The watch wakes on the peer's close only: traffic on the socket (descriptor passes are a
    /// few bytes) leaves it asleep, unread data included.
    #[test]
    fn wakes_on_close_not_on_traffic() {
        let (ours, mut server) = UnixStream::pair().unwrap();
        let kq = arm(ours.as_raw_fd()).unwrap();
        assert!(!wait_eof(kq, Some(50)), "no event on an idle socket");
        server.write_all(&[0u8; 64]).unwrap();
        assert!(!wait_eof(kq, Some(100)), "data below the mark is no event");
        server.write_all(&[1u8; 4096]).unwrap();
        assert!(!wait_eof(kq, Some(100)), "more data, still none");
        drop(server);
        assert!(wait_eof(kq, Some(1000)), "the close is seen");
        // SAFETY: closing the test's kqueue.
        unsafe { libc::close(kq) };
    }

    /// A process killed while connected: its end closes as it dies.
    #[test]
    fn wakes_when_the_peer_process_dies() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let kq = arm(ours.as_raw_fd()).unwrap();
        // SAFETY: fork in a test; the child only sleeps (async-signal-safe) and is killed.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            // SAFETY: child: sleep until killed, never return into the test harness.
            unsafe {
                libc::sleep(30);
                libc::_exit(0);
            }
        }
        drop(theirs); // the child holds the other end now
        assert!(!wait_eof(kq, Some(100)));
        // SAFETY: our own child.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        assert!(wait_eof(kq, Some(2000)));
        let mut st = 0;
        // SAFETY: reaping our child.
        unsafe { libc::waitpid(pid, &mut st, 0) };
        // SAFETY: closing the test's kqueue.
        unsafe { libc::close(kq) };
    }

    #[test]
    fn no_descriptor_no_watch() {
        assert_eq!(arm(-1), None);
    }
}
