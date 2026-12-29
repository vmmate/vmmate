//! The freeze leader's process side (containment Phase 2, docs/designs/containment.md 4.2): the
//! whole of the `vmmate-leader` binary, which links nothing but libSystem. It is kept out of the
//! controller binary on purpose: exec'ing the controller (CoreFoundation, CoreGraphics, IOKit,
//! Security) in every new sandbox instance cost about 100 ms per cold run (framework
//! initializers denied by the profile, and syspolicyd evaluating the 20 MB binary as the
//! instance's responsible process; contain2).
//!
//! `sandbox-exec` execs `vmmate-leader <trigger> <program> <args>`. That process (P, already
//! confined) forks once; the child forks the leader (G) and exits at once, and P reaps it and then
//! execs the program itself. So:
//! - the program keeps P's pid, process group, stdio and exit status: the caller's `Child` is
//!   the program, exactly as without a leader;
//! - G is an orphan (reparented to launchd), in the same sandbox instance and process group,
//!   with no descriptor of the program's but the read end of a pipe whose write end every
//!   process of the instance inherits (P's copy is not close-on-exec). When the last of them is
//!   gone (or closed it) G reads EOF and exits: a leader never outlives its instance by more
//!   than that, and costs no wake-up while it waits;
//! - on SIGUSR1 (only an unconfined process can send it: the profile's signal rule protects the
//!   leader's signing identifier, `policy::freeze_rules`) G stats the freeze trigger, which sets
//!   the instance's freeze flag: from then on no process of the instance can fork. The
//!   controller believes only the kernel (`run::fork_frozen`).
//!
//! G's working directory is `/` and its stdio is /dev/null, so neither a directory scan of the
//! environment nor a reader waiting for the program's output to end sees it.
//!
//! No `crate::` paths here: this file is compiled into the leader binary on its own.

use std::ffi::{CString, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Lowest descriptor number the leader's pipe takes (so it never lands on 0-3: descriptor 3
/// is a `run`'s program stderr).
const PIPE_FD_MIN: libc::c_int = 64;

/// The leader's entry: `args` are the freeze trigger's path, then the program and its
/// arguments. Returns only on failure (an exit code); on success P has become the program.
pub fn leader_main(args: &[OsString]) -> i32 {
    let (Some(trigger), Some(program)) = (args.first(), args.get(1)) else {
        eprintln!("vmmate-leader: usage: vmmate-leader <freeze trigger> <program> [args...]");
        return 2;
    };
    let args = &args[1..];
    let cargs: Vec<CString> = match args
        .iter()
        .map(|a| CString::new(a.as_bytes()))
        .collect::<Result<_, _>>()
    {
        Ok(v) => v,
        Err(_) => return 2,
    };
    let Ok(cprog) = CString::new(program.as_bytes()) else {
        return 2;
    };
    let mut argv: Vec<*const libc::c_char> = cargs.iter().map(|a| a.as_ptr()).collect();
    argv.push(std::ptr::null());
    // (an unusable trigger path: no leader, the program still runs)
    if let Ok(trigger) = CString::new(trigger.as_bytes())
        && let Some(read_end) = start_leader(&trigger)
    {
        // (the leader holds the read end; P only needed it across the forks)
        // SAFETY: our own descriptor.
        unsafe { libc::close(read_end) };
    }
    // Rust's runtime ignores SIGPIPE at start-up; an ignored signal stays ignored across exec,
    // and the program must start with what `sandbox-exec` would have given it.
    // SAFETY: plain signal-disposition call.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    // SAFETY: argv is a NULL-terminated array of valid C strings that outlive the call.
    unsafe { libc::execvp(cprog.as_ptr(), argv.as_ptr()) };
    let e = std::io::Error::last_os_error();
    eprintln!(
        "vmmate: could not run {}: {e}",
        Path::new(program).display()
    );
    127
}

/// Close every descriptor above 2 but those in `keep`, whatever its number (the kernel's own list of
/// this process's descriptors, `proc_pidinfo` PROC_PIDLISTFDS, read again until only `keep`
/// is left: no cap such as `getdtablesize`, which a raised limit makes huge). Only syscalls on
/// a stack buffer: safe in the child of a fork.
fn close_all_but(keep: &[libc::c_int]) {
    close_all_but_with(keep, |buf, len| {
        // SAFETY: buf is writable for `len` bytes.
        unsafe { libc::proc_pidinfo(libc::getpid(), libc::PROC_PIDLISTFDS, 0, buf, len) }
    })
}

/// [`close_all_but`] with the descriptor lister given (`list(buf, len)` -> bytes written, as
/// `proc_pidinfo`). A lister that fails (<= 0 at the first call) falls back to closing every
/// number up to `getdtablesize()` (no cap: slower, never open).
fn close_all_but_with(
    keep: &[libc::c_int],
    list: impl Fn(*mut libc::c_void, libc::c_int) -> libc::c_int,
) {
    const N: usize = 512;
    // SAFETY: proc_fdinfo is plain data; zeroes are a valid value.
    let mut buf: [libc::proc_fdinfo; N] = unsafe { std::mem::zeroed() };
    // bounded: each round closes everything it lists but `keep` and stdio
    for round in 0..64 {
        let n = list(
            buf.as_mut_ptr().cast(),
            std::mem::size_of_val(&buf) as libc::c_int,
        );
        if n <= 0 {
            if round == 0 {
                // SAFETY: plain call.
                let top = unsafe { libc::getdtablesize() }.max(PIPE_FD_MIN + 2);
                for fd in 3..top {
                    if !keep.contains(&fd) {
                        // SAFETY: closing a number that may or may not be open (EBADF then).
                        unsafe { libc::close(fd) };
                    }
                }
            }
            return;
        }
        let count = (n as usize / std::mem::size_of::<libc::proc_fdinfo>()).min(N);
        let mut closed = false;
        for f in &buf[..count] {
            if f.proc_fd > 2 && !keep.contains(&f.proc_fd) {
                // SAFETY: a descriptor of this process.
                unsafe { libc::close(f.proc_fd) };
                closed = true;
            }
        }
        if !closed && count < N {
            return;
        }
    }
}

/// Make the pipe and fork the leader. Returns the read end's number (still open in P, to be
/// closed), or None when the leader could not be started (the program then runs without one,
/// and its instance is stopped by the sweep alone, as before Phase 2).
fn start_leader(trigger: &CString) -> Option<libc::c_int> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: fds is writable for two descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return None;
    }
    // high numbers: the read end close-on-exec (P never passes it on), the write end inherited
    // SAFETY: plain descriptor calls on descriptors we own.
    let (r, w) = unsafe {
        let r = libc::fcntl(fds[0], libc::F_DUPFD_CLOEXEC, PIPE_FD_MIN);
        let w = libc::fcntl(fds[1], libc::F_DUPFD, PIPE_FD_MIN);
        libc::close(fds[0]);
        libc::close(fds[1]);
        (r, w)
    };
    if r < 0 || w < 0 {
        // SAFETY: closing what we opened (a negative one is skipped).
        unsafe {
            if r >= 0 {
                libc::close(r);
            }
            if w >= 0 {
                libc::close(w);
            }
        }
        return None;
    }
    // The ready pipe: the leader writes a byte to it once its SIGUSR1 watch is set up, and the
    // intermediate child waits for that byte (or EOF: the leader is gone) before it exits. So the
    // program starts, and the leader can be found as an orphan (`leader::leaders_in`), only
    // once a freeze request can no longer be lost (2026-10-31: under host load a stop's SIGUSR1
    // came before the watch, and a scan saw the leader still in the environment's directory).
    // Without the pipe (no descriptors left) the leader starts as before.
    let (rr, rw) = ready_pipe();
    // SAFETY: P is single-threaded here (the first thing `main` does), so fork is safe; the
    // child only calls async-signal-safe functions before it forks again or exits, and the
    // grandchild (the leader) runs `leader_loop`, which does the same.
    let c = unsafe { libc::fork() };
    if c < 0 {
        // SAFETY: our descriptors (a negative one is skipped).
        unsafe {
            libc::close(r);
            libc::close(w);
            close_ready(rr, rw);
        }
        return None;
    }
    if c == 0 {
        // SAFETY: as above.
        let g = unsafe { libc::fork() };
        if g == 0 {
            leader_loop(r, rw, trigger);
        }
        // SAFETY: async-signal-safe calls on our own descriptors. The read ends at the leader's
        // byte or at EOF (every write end closed: the leader's when it wrote or died, ours just
        // now, P's right after the fork).
        unsafe {
            if g > 0 && rr >= 0 {
                libc::close(rw);
                let mut b = 0u8;
                while libc::read(rr, (&raw mut b).cast(), 1) < 0 && *libc::__error() == libc::EINTR
                {
                }
            }
        }
        // SAFETY: leave without running the parent's atexit handlers or flushing its buffers.
        unsafe { libc::_exit(if g < 0 { 1 } else { 0 }) };
    }
    // SAFETY: P's copies of the ready pipe (the intermediate's read must see EOF if the leader
    // dies before it writes).
    unsafe { close_ready(rr, rw) };
    let mut st = 0;
    // SAFETY: c is our child.
    while unsafe { libc::waitpid(c, &mut st, 0) } < 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
    {}
    Some(r)
}

/// A pipe for the leader's ready byte: (read end, write end), both close-on-exec at
/// PIPE_FD_MIN or above; (-1, -1) when it cannot be made.
fn ready_pipe() -> (libc::c_int, libc::c_int) {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: fds is writable for two descriptors.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return (-1, -1);
    }
    // SAFETY: plain descriptor calls on descriptors we own.
    let (rr, rw) = unsafe {
        let rr = libc::fcntl(fds[0], libc::F_DUPFD_CLOEXEC, PIPE_FD_MIN);
        let rw = libc::fcntl(fds[1], libc::F_DUPFD_CLOEXEC, PIPE_FD_MIN);
        libc::close(fds[0]);
        libc::close(fds[1]);
        (rr, rw)
    };
    if rr < 0 || rw < 0 {
        // SAFETY: what we opened (a negative one is skipped).
        unsafe { close_ready(rr, rw) };
        return (-1, -1);
    }
    (rr, rw)
}

/// Close the ready pipe's ends (a negative one is skipped).
///
/// # Safety
/// Both are this process's own descriptors, or negative.
unsafe fn close_ready(rr: libc::c_int, rw: libc::c_int) {
    for fd in [rr, rw] {
        if fd >= 0 {
            // SAFETY: the caller's descriptor.
            unsafe { libc::close(fd) };
        }
    }
}

/// The leader: wait (no wake-ups) for SIGUSR1, which freezes the instance, or for the pipe's
/// EOF, when every other process of the instance is gone. Never returns.
/// `ready` (the ready pipe's write end, or -1) gets one byte once SIGUSR1 is watched.
fn leader_loop(read_end: libc::c_int, ready: libc::c_int, trigger: &CString) -> ! {
    // SAFETY: async-signal-safe calls only (this is a child of a fork); every pointer is to a
    // local or to `trigger`, which the forked image still holds.
    unsafe {
        // nothing of the program's: stdio to /dev/null, every other descriptor closed
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            for fd in 0..3 {
                if fd != null {
                    libc::dup2(null, fd);
                }
            }
            if null > 2 {
                libc::close(null);
            }
        }
        close_all_but(&[read_end, ready]);
        libc::chdir(c"/".as_ptr());
        // a terminal's or a group's signals do not end it (SIGKILL and the sweep still do)
        for s in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGTERM,
            libc::SIGQUIT,
            libc::SIGPIPE,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
            libc::SIGUSR1,
        ] {
            libc::signal(s, libc::SIG_IGN);
        }
        let kq = libc::kqueue();
        if kq < 0 {
            libc::_exit(1);
        }
        // EVFILT_SIGNAL records a signal even while it is ignored (kqueue(2))
        let mut ch: [libc::kevent; 2] = std::mem::zeroed();
        ch[0].ident = read_end as usize;
        ch[0].filter = libc::EVFILT_READ;
        ch[0].flags = libc::EV_ADD;
        ch[1].ident = libc::SIGUSR1 as usize;
        ch[1].filter = libc::EVFILT_SIGNAL;
        ch[1].flags = libc::EV_ADD;
        if libc::kevent(
            kq,
            ch.as_ptr(),
            2,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        ) < 0
        {
            libc::_exit(1);
        }
        if ready >= 0 {
            let b = 1u8;
            libc::write(ready, (&raw const b).cast(), 1);
            libc::close(ready);
        }
        loop {
            let mut ev: libc::kevent = std::mem::zeroed();
            let n = libc::kevent(kq, std::ptr::null(), 0, &mut ev, 1, std::ptr::null());
            if n < 0 {
                if *libc::__error() == libc::EINTR {
                    continue;
                }
                libc::_exit(1);
            }
            if n == 0 {
                continue;
            }
            if ev.filter == libc::EVFILT_SIGNAL {
                // the stat itself sets the flag (the profile's enable-state-flag rule)
                let mut sb: libc::stat = std::mem::zeroed();
                libc::lstat(trigger.as_ptr(), &mut sb);
            } else if ev.filter == libc::EVFILT_READ && ev.flags & libc::EV_EOF != 0 {
                libc::_exit(0);
            } else if ev.filter == libc::EVFILT_READ {
                // nobody writes to it; drain whatever a process did write
                let mut b = [0u8; 64];
                if libc::read(read_end, b.as_mut_ptr().cast(), b.len()) == 0 {
                    libc::_exit(0);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Review of contain2: a failing descriptor lister must not leave the leader holding the
    /// program's descriptors: the fallback closes every number. Run in a forked child (one
    /// process, reaped here) so the test process keeps its own descriptors.
    #[test]
    fn a_failing_descriptor_list_falls_back_to_closing_every_number() {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: fds is writable for two descriptors.
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        // a high one and the one to keep
        // SAFETY: descriptor calls on our own pipe.
        let (high, keep) = unsafe {
            (
                libc::fcntl(fds[0], libc::F_DUPFD, 300),
                libc::fcntl(fds[1], libc::F_DUPFD, 200),
            )
        };
        assert!(high >= 300 && keep >= 200);
        // SAFETY: the child only makes syscalls, then _exits.
        let pid = unsafe { libc::fork() };
        if pid == 0 {
            close_all_but_with(&[keep], |_, _| -1);
            // SAFETY: plain descriptor queries.
            let ok = unsafe {
                libc::fcntl(high, libc::F_GETFD) == -1
                    && libc::fcntl(fds[0], libc::F_GETFD) == -1
                    && libc::fcntl(keep, libc::F_GETFD) != -1
                    && libc::fcntl(0, libc::F_GETFD) != -1
            };
            // SAFETY: leave the forked child at once.
            unsafe { libc::_exit(if ok { 0 } else { 1 }) };
        }
        assert!(pid > 0);
        let mut st = 0;
        // SAFETY: pid is our child.
        assert_eq!(unsafe { libc::waitpid(pid, &mut st, 0) }, pid);
        // SAFETY: closing our own descriptors.
        unsafe {
            for fd in [fds[0], fds[1], high, keep] {
                libc::close(fd);
            }
        }
        assert!(
            libc::WIFEXITED(st) && libc::WEXITSTATUS(st) == 0,
            "status {st}"
        );
    }
}
