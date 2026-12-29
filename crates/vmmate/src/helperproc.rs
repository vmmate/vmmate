//! A persistent helper process per environment and arch (`helper.exe NUL serve`): the
//! controller keeps its stdin/stdout pipes and sends each request as a frame instead of
//! starting a Wine process per request (~130-150 ms under Rosetta). Everything
//! read from it is untrusted guest output: frames are length-capped and time-limited.

use std::io::Write as _;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::{ChildStdin, ChildStdout};

use crate::policy::Confined;
use std::time::{Duration, Instant};

#[path = "../../vmmate-helper/src/wire.rs"]
mod wire;
pub use wire::{ARCH_MISMATCH, STATUS_DESKTOP_CLOSED, STATUS_RESTART, split_status};

/// Why a request got no reply.
#[derive(Debug)]
pub enum Fail {
    /// The helper had exited, or its pipe was already closed, before the request was handed
    /// over: nothing ran, so a fresh helper may be asked again.
    Stale,
    /// The helper went away after receiving the request (it may or may not have run).
    Broken(String),
    /// No reply within the time limit.
    Timeout,
}

pub struct HelperProc {
    child: Confined,
    stdin: ChildStdin,
    stdout: ChildStdout,
    /// The environment directory it runs in (to drop it when that environment stops).
    pub dir: PathBuf,
    /// When its last reply arrived (it exits on its own after `IDLE_EXIT_MS`).
    last: Instant,
}

impl HelperProc {
    /// Take over a spawned helper whose stdin and stdout are pipes.
    pub fn new(mut child: Confined, dir: PathBuf) -> Option<Self> {
        let (Some(stdin), Some(stdout)) = (child.take_stdin(), child.take_stdout()) else {
            // Not spawned with pipes: never leave it running unreaped.
            let _ = child.kill();
            let _ = child.wait();
            return None;
        };
        for fd in [stdin.as_raw_fd(), stdout.as_raw_fd()] {
            // SAFETY: fcntl on descriptors we own.
            unsafe {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
            }
        }
        Some(Self {
            child,
            stdin,
            stdout,
            dir,
            last: Instant::now(),
        })
    }

    /// Its process id (= its process group: helpers are spawned with setsid).
    pub fn pid(&self) -> i32 {
        self.child.id() as i32
    }

    /// Running, and not so long idle that it may be about to exit on its own.
    pub fn alive(&mut self) -> bool {
        self.last.elapsed() < Duration::from_millis(wire::REUSE_MAX_IDLE_MS) && !self.exited()
    }

    /// Whether it has exited, without reaping it: until `kill` reaps it, the zombie keeps its
    /// pid, and with it the process group `kill` signals, from being reused by another process.
    /// Already reaped (ECHILD) counts as exited.
    fn exited(&self) -> bool {
        loop {
            // SAFETY: an all-zero siginfo_t is valid; waitid fills it.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: waitid on our own child, WNOWAIT leaves it unreaped.
            let r = unsafe {
                libc::waitid(
                    libc::P_PID,
                    self.child.id() as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
                )
            };
            if r == 0 {
                return info.si_pid != 0;
            }
            if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                return true;
            }
        }
    }

    /// One request: (status, reply bytes). Status 0 is success; otherwise the bytes are
    /// the helper's error JSON.
    pub fn request(&mut self, args: &[&[u8]], limit: Duration) -> Result<(u32, Vec<u8>), Fail> {
        let deadline = Instant::now() + limit;
        // A helper that has exited ran nothing of this request. Checked first, not left to the
        // write's EPIPE: a child another thread spawned while this helper's pipes were being set
        // up can hold a copy of the stdin pipe's read end, and then the write succeeds into the
        // pipe buffer and the request looks handed over (Broken; reproduced 1 in 4000 with
        // concurrent spawns under CPU load, 2026-10-20). Exiting between this check and the
        // write still gives Broken (it may have run: the safe answer). Only the controller's own
        // unconfined children can keep such a pipe end past their exec: confined ones exec with
        // POSIX_SPAWN_CLOEXEC_DEFAULT (policy.rs `DisclaimedExec`), so no guest gets one.
        if self.exited() {
            return Err(Fail::Stale);
        }
        let frame = wire::encode_request(args).map_err(|e| Fail::Broken(e.to_string()))?;
        let mut sent = 0;
        while sent < frame.len() {
            match self.stdin.write(&frame[sent..]) {
                Ok(0) => return Err(Fail::Broken("helper stdin closed".into())),
                Ok(n) => sent += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    wait_fd(self.stdin.as_raw_fd(), libc::POLLOUT, deadline)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if sent == 0 && e.kind() == std::io::ErrorKind::BrokenPipe => {
                    return Err(Fail::Stale);
                }
                Err(e) => return Err(Fail::Broken(e.to_string())),
            }
        }
        let mut head = [0u8; 8];
        self.read_exact(&mut head, deadline)?;
        let (status, len) = wire::parse_reply_header(&head).map_err(Fail::Broken)?;
        let mut body = vec![0u8; len];
        self.read_exact(&mut body, deadline)?;
        self.last = Instant::now();
        Ok((status, body))
    }

    fn read_exact(&mut self, buf: &mut [u8], deadline: Instant) -> Result<(), Fail> {
        use std::io::Read as _;
        let mut got = 0;
        while got < buf.len() {
            match self.stdout.read(&mut buf[got..]) {
                Ok(0) => return Err(Fail::Broken("helper exited".into())),
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    wait_fd(self.stdout.as_raw_fd(), libc::POLLIN, deadline)?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Fail::Broken(e.to_string())),
            }
        }
        Ok(())
    }

    /// SIGKILL its process group (spawned with setsid) and reap it: an unreaped helper
    /// would make the environment's wineserver back off before counting it dead.
    pub fn kill(mut self) {
        let pid = self.child.id() as i32;
        // SAFETY: killpg on the group of a child we spawned and have not reaped.
        unsafe { libc::killpg(pid, libc::SIGKILL) };
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn wait_fd(fd: i32, events: i16, deadline: Instant) -> Result<(), Fail> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(Fail::Timeout);
    }
    let mut p = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    let ms = left.as_millis().clamp(1, i32::MAX as u128) as i32;
    // SAFETY: p is a valid pollfd for the call.
    match unsafe { libc::poll(&mut p, 1, ms) } {
        0 => Err(Fail::Timeout),
        // Readable, writable, hung up or interrupted: the read/write that follows says which.
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    /// A stand-in helper: `perl` echoing each request's first argument back as the reply.
    #[allow(
        clippy::disallowed_methods,
        reason = "a test-only child, not an engine process"
    )]
    fn echo_helper(script: &str) -> HelperProc {
        let child = crate::policy::clean_signal_mask(&mut Command::new("/usr/bin/perl"))
            .arg("-e")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        HelperProc::new(
            crate::policy::Confined::from_child(child),
            PathBuf::from("/nonexistent"),
        )
        .unwrap()
    }

    const ECHO: &str = r#"
        binmode STDIN; binmode STDOUT; $| = 1;
        while (read(STDIN, my $n, 4) == 4) {
            my $c = unpack("V", $n); my @a;
            for (1..$c) { read(STDIN, my $l, 4); read(STDIN, my $s, unpack("V", $l)); push @a, $s; }
            exit 0 if $a[0] eq "quit";
            sleep 5 if $a[0] eq "hang";
            print pack("VV", 0, length($a[0])), $a[0];
        }"#;

    #[test]
    fn requests_get_replies_in_order() {
        let mut h = echo_helper(ECHO);
        for word in ["windows", "ping", "é"] {
            let (st, body) = h
                .request(&[word.as_bytes(), b"x"], Duration::from_secs(5))
                .unwrap();
            assert_eq!((st, body.as_slice()), (0, word.as_bytes()));
        }
        assert!(h.alive());
        h.kill();
    }

    #[test]
    fn a_hung_helper_times_out_and_a_dead_one_is_reported() {
        let mut h = echo_helper(ECHO);
        let t = Instant::now();
        assert!(matches!(
            h.request(&[b"hang"], Duration::from_millis(200)),
            Err(Fail::Timeout)
        ));
        assert!(t.elapsed() < Duration::from_secs(2));
        h.kill();
        let mut h = echo_helper(ECHO);
        assert!(matches!(
            h.request(&[b"quit"], Duration::from_secs(5)),
            Err(Fail::Broken(_))
        ));
        // Exited, not reaped by the checks (its pid, and the group `kill` signals, stay its own
        // until `kill` reaps it): Stale without a write.
        let t = Instant::now();
        while !h.exited() {
            assert!(t.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!h.alive());
        let mut st = 0;
        // SAFETY: WNOHANG|WNOWAIT query of our own child; it reaps nothing.
        let r = unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            st += libc::waitid(
                libc::P_PID,
                h.pid() as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            );
            info.si_pid
        };
        assert_eq!((st, r), (0, h.pid()), "still a zombie of ours");
        assert!(matches!(
            h.request(&[b"ping"], Duration::from_secs(5)),
            Err(Fail::Stale)
        ));
        // Gone now (reaped): the next request is not even handed over, also when another test's
        // child inherited the pipe's read end (then the write alone would succeed).
        let _ = h.child.wait();
        assert!(matches!(
            h.request(&[b"ping"], Duration::from_secs(5)),
            Err(Fail::Stale)
        ));
        h.kill();
    }

    #[test]
    fn closed_desktop_reply_decodes_and_helper_exits() {
        let flags = 1 | STATUS_RESTART | STATUS_DESKTOP_CLOSED;
        let script = format!(
            r#"
            binmode STDIN; binmode STDOUT; $| = 1;
            if (read(STDIN, my $n, 4) == 4) {{
                my $c = unpack("V", $n);
                for (1..$c) {{ read(STDIN, my $l, 4); read(STDIN, my $s, unpack("V", $l)); }}
                my $body = '{{"error":"helper desktop was closed"}}';
                print pack("VV", {flags}, length($body)), $body;
                exit 0;
            }}"#
        );
        let mut h = echo_helper(&script);
        let (raw, body) = h.request(&[b"windows"], Duration::from_secs(5)).unwrap();
        assert_eq!(split_status(raw), (1, true, true));
        assert_eq!(body, br#"{"error":"helper desktop was closed"}"#);
        h.kill();
    }
}
