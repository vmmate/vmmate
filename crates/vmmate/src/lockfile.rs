//! A held flock released by an explicit unlock, never just by closing the file.
//!
//! A flock belongs to the open file description, and `fork` shares the description with the
//! child until the child execs (O_CLOEXEC) or closes it. Every spawn with a `pre_exec` closure
//! (`policy::disclaim_exec`, `policy::clean_signal_mask`, `envhost`) forks, and on another
//! thread the child sits in that window for as long as the scheduler keeps it there. So after a
//! plain close of a lock file, the lock stays held for that long: the next non-blocking take
//! fails, in this very process, with Busy naming the process that has just let go of it. Seen in
//! the crate's parallel tests at load 12-16; 2.9 % of re-takes with 4 threads spawning, 0 % with
//! an explicit unlock. `LOCK_UN` on any descriptor of the description releases
//! the lock for all of them, so [`LockFile`] does not depend on who else has a copy.
//!
//! A lock meant to end with the process (the service's, the controller's) can stay a plain
//! `File`, and so can a blocking take, which only waits out the window.

use std::fs::File;

/// An open file whose flock this process holds. Dropping it unlocks, then closes.
#[derive(Debug)]
pub struct LockFile(File);

impl LockFile {
    /// `f`, on which the caller has just taken a flock.
    pub(crate) fn held(f: File) -> Self {
        Self(f)
    }
}

impl std::ops::Deref for LockFile {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for LockFile {
    fn drop(&mut self) {
        // Nothing to do on failure: the close that follows is the old behaviour.
        let _ = self.0.unlock();
    }
}

/// Release a flock taken on a plain `f` and close it: a momentary probe's shared lock
/// (`pads::holder`, `egress::broker_state`), so that the real owner's non-blocking exclusive take
/// cannot lose to a child forked meanwhile, or a test playing another process's lock.
pub(crate) fn release(f: File) {
    let _ = f.unlock();
}

#[cfg(test)]
mod tests {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut p = [0i32; 2];
        // SAFETY: p is a valid 2-int array.
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        // SAFETY: both descriptors are new and owned here.
        let ends = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
        // close-on-exec, so other tests' children do not carry them past their exec (this test's
        // own child still has them between its fork and its exec, which is all it needs)
        for fd in [p[0], p[1]] {
            // SAFETY: fcntl on a descriptor owned above.
            let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
            assert_eq!(rc, 0);
        }
        ends
    }

    /// A child of another thread stopped between its fork and its exec: it shares every
    /// description open at the fork, like any `pre_exec` spawn at the same moment. Returns once
    /// it has forked; `go` lets it exec.
    fn child_before_exec() -> (std::thread::JoinHandle<std::io::Result<()>>, OwnedFd) {
        let (forked_r, forked_w) = pipe();
        let (go_r, go_w) = pipe();
        let (fw, gr, gw) = (forked_w.as_raw_fd(), go_r.as_raw_fd(), go_w.as_raw_fd());
        let t = std::thread::spawn(move || {
            let _keep = (forked_w, go_r);
            #[allow(
                clippy::disallowed_methods,
                reason = "a test's own /usr/bin/true, to hold the window between fork and exec open"
            )]
            let mut c = std::process::Command::new("/usr/bin/true");
            // SAFETY: close, write and read are async-signal-safe, on descriptors kept open above
            // (the child's copy of the write end closed: a test that panics here ends the child).
            unsafe {
                c.pre_exec(move || {
                    let mut b = 1u8;
                    libc::close(gw);
                    libc::write(fw, (&raw const b).cast(), 1);
                    libc::read(gr, (&raw mut b).cast(), 1);
                    Ok(())
                });
            }
            // a spawn the host refuses for a moment (EAGAIN: the user's process limit, with
            // other lanes building) is tried again; any other failure is the test's
            for _ in 0..50 {
                match c.status() {
                    Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    r => return r.map(|_| ()),
                }
            }
            c.status().map(|_| ())
        });
        let mut b = 0u8;
        // SAFETY: one byte into b, from our pipe.
        let n = unsafe { libc::read(forked_r.as_raw_fd(), (&raw mut b).cast(), 1) };
        if n != 1 {
            panic!("the child never reached its pre_exec ({n}): {:?}", t.join());
        }
        (t, go_w)
    }

    fn release(child: (std::thread::JoinHandle<std::io::Result<()>>, OwnedFd)) {
        let b = 1u8;
        // SAFETY: one byte from b, to our pipe.
        let n = unsafe { libc::write(child.1.as_raw_fd(), (&raw const b).cast(), 1) };
        assert_eq!(n, 1);
        child.0.join().unwrap().unwrap();
    }

    /// The forced interleaving of the flake: the lock is free for the next taker while a forked
    /// child still has the holder's description. The second half pins why [`LockFile`] exists: a
    /// plain close leaves it held.
    #[test]
    fn a_child_between_fork_and_exec_does_not_keep_a_released_lock() {
        let d = std::env::temp_dir().join(format!("vmm-lockfile-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("e.lock");

        let held = crate::run::acquire_lock(&p).unwrap();
        let child = child_before_exec();
        drop(held);
        let again = crate::run::acquire_lock(&p);
        assert!(again.is_ok(), "released, a child in the window: {again:?}");
        drop(again);
        release(child);

        let plain = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
        plain.try_lock().unwrap();
        let child = child_before_exec();
        drop(plain);
        assert!(
            crate::run::acquire_lock(&p).is_err(),
            "the kernel's rule changed: a closed description in a child no longer keeps its flock"
        );
        release(child);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// The same for the data roots mapping's lock (`base_move`).
    #[test]
    fn a_child_between_fork_and_exec_does_not_keep_the_base_move_lock() {
        let d = std::env::temp_dir().join(format!("vmm-lockfile-dr-{}", crate::env::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        let dr = crate::dataroots::DataRoots::with_probe(d.join(crate::dataroots::FILE), |_| {
            Err(std::io::ErrorKind::Unsupported.into())
        });

        let held = dr.lock().unwrap();
        let child = child_before_exec();
        drop(held);
        let again = dr.lock();
        assert!(again.is_ok(), "released, a child in the window: {again:?}");
        drop(again);
        release(child);
        std::fs::remove_dir_all(&d).unwrap();
    }
}
