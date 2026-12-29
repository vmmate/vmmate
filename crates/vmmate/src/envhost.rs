//! The environment host: one small confined process per environment that starts
//! the environment's engine processes on the controller's behalf, so they all share one
//! sandbox *instance*.
//!
//! The sandbox's signal rule is `(signal (target same-sandbox))`, and "same sandbox" is
//! the instance a `sandbox-exec` started, not the profile text (measured: two
//! `sandbox-exec` runs of one profile cannot signal each other; processes forked inside
//! one can). wineserver signals its clients (thread suspension and context for
//! SuspendThread/GetThreadContext, e.g. .NET's GC, termination), so a program that joins a
//! running wineserver must be in the instance that started it. Without a host, `run` next
//! to a launched app would be spawned by a fresh `sandbox-exec`: same profile, other
//! instance. The host is started once (by `sandbox-exec`, with the environment's profile
//! plus read access to its own binary) and forks the launch and every joined `run` from
//! inside: same profile, same instance, nothing widened.
//!
//! Protocol on a socket pair (the host's fd 0): length-prefixed JSON frames. Controller
//! to host: `{"program", "args", "env", "cwd", "fd3", "cwd_fd"}` with the child's stdin,
//! stdout and stderr passed as SCM_RIGHTS, then descriptor 3 when `fd3` is set and the working
//! directory (opened by the controller without following a link) when `cwd_fd` is set: the
//! child `fchdir`s to it, never a path `chdir` a link swapped in could redirect. Host to controller: `{"pid"}` or `{"error"}` per request,
//! and `{"exit": pid, "status": wait status}` when a child ends (the host reaps at once, so
//! wineserver never waits on a zombie). `{"freeze": path}` (no descriptors) asks the host to
//! stat the profile's freeze trigger, which ends process creation in its whole sandbox instance
//! (`policy::FREEZE_FLAG`, docs/designs/containment.md); it answers `{"frozen": bool}`, and the
//! controller believes only the kernel (`run::fork_frozen`). The host exits when the socket
//! closes (controller gone); its children are then the reaper's, as before. Everything the
//! host says is checked: a pid must be the host's child.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::policy::{Confined, ConfinedSpawner};

/// The argument that makes the VMMate binary an environment host (not for users).
pub const HOST_ARG: &str = "__env-host";
/// Longest frame either side accepts.
const MAX_FRAME: usize = 256 << 10;
/// File descriptors a spawn request passes: stdin, stdout, stderr (and descriptor 3 when the
/// request says `"fd3": true`: a `run`'s program stderr).
const FDS: usize = 3;
/// How long the controller waits for the host to answer a spawn.
const SPAWN_REPLY: Duration = Duration::from_secs(10);

static HOST_EXE: OnceLock<Option<PathBuf>> = OnceLock::new();

/// Enable environment hosts with this binary (the VMMate executable, which answers
/// `HOST_ARG`). Only `main` calls it: library users and tests spawn directly.
/// `VMMATE_ENV_HOST=0` turns hosts off (A/B; then `run` next to a GUI app is refused).
pub fn enable(exe: PathBuf) {
    let on = std::env::var("VMMATE_ENV_HOST").map_or(true, |v| v != "0");
    let _ = HOST_EXE.set(on.then_some(exe));
}

/// The binary to start hosts from, if enabled.
pub fn host_exe() -> Option<&'static Path> {
    HOST_EXE.get().and_then(|p| p.as_deref())
}

/// The host copy's file name in `<home>/libexec`: one path for every build (TP1).
pub const HOST_COPY: &str = "envhost";
/// The fixed identifier a development build's host copy is signed with (`devsign`). Not the
/// dev-signed controller's own `ai.vmmate.dev.vmmate` (scripts/dev-sign.sh): a designated
/// requirement the two shared would carry every privacy grant of one over to the other.
pub const HOST_IDENTIFIER: &str = "ai.vmmate.dev.envhost";
/// The lock every install and every host start takes (`CopyLock`).
const COPY_LOCK: &str = ".envhost.lock";
/// Longest [`CopyLock::take`] waits for another holder.
const COPY_LOCK_WAIT: Duration = Duration::from_secs(120);

/// `<home>/libexec`'s copy lock, held while a copy is checked or replaced and, by
/// [`EnvHost::start`], until the started host runs it: controllers of different builds share the
/// one copy path, and a copy replaced between one controller's install and its exec would
/// start the other build's host.
pub(crate) struct CopyLock(
    #[allow(dead_code, reason = "held for its flock until dropped")] std::fs::File,
);

impl CopyLock {
    pub(crate) fn take(libexec: &Path) -> Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::create_dir_all(libexec).map_err(|e| Error::io_path("create", libexec, e))?;
        let p = libexec.join(COPY_LOCK);
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&p)
            .map_err(|e| Error::io_path("open", &p, e))?;
        // A holder signs at most twice (30 s each, devsign) and waits up to 5 s for its host's
        // exec: past COPY_LOCK_WAIT it is stuck, and this start fails instead of hanging.
        let end = Instant::now() + COPY_LOCK_WAIT;
        // SAFETY: flock on a descriptor we own, never blocking.
        while unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let e = io::Error::last_os_error();
            match e.raw_os_error() {
                Some(libc::EINTR) => {}
                Some(libc::EWOULDBLOCK) if Instant::now() < end => {
                    std::thread::sleep(Duration::from_millis(20))
                }
                Some(libc::EWOULDBLOCK) => {
                    return Err(Error::io_path(
                        "lock",
                        &p,
                        io::Error::new(io::ErrorKind::TimedOut, "held by another controller"),
                    ));
                }
                _ => return Err(Error::io_path("lock", &p, e)),
            }
        }
        Ok(Self(f))
    }
}

/// What a copy was made from: the source path, its file identity and whether copies get
/// re-signed (`devsign::wanted`). A changed source (a rebuild), another build's copy at the
/// path or another signing mode (`VMMATE_DEV_SIGN=0` after a signed copy)
/// means a new copy.
pub(crate) fn source_key(exe: &Path) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    let m = std::fs::metadata(exe).map_err(|e| Error::io_path("stat", exe, e))?;
    Ok(crate::util::sha256_hex(
        format!(
            "{}|{}|{}|{}|{}|sign={}",
            exe.display(),
            m.dev(),
            m.ino(),
            m.size(),
            m.mtime_nsec() + m.mtime() * 1_000_000_000,
            crate::devsign::wanted()
        )
        .as_bytes(),
    ))
}

/// The stamp next to a copy: `<source key> <copy's inode>`. The inode ties it to the file it
/// was written for (a copy renamed over it by another controller has another).
fn stamp_path(copy: &Path) -> PathBuf {
    let mut s = copy.as_os_str().to_os_string();
    s.push(".stamp");
    PathBuf::from(s)
}

fn stamp_of(copy: &Path) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let ino = std::fs::symlink_metadata(copy)
        .ok()
        .filter(|m| m.file_type().is_file())?
        .ino();
    Some(format!("{ino}"))
}

/// Whether `copy` is the one made from the source with `key` (its stamp says so, for its
/// current inode).
pub(crate) fn copy_matches(copy: &Path, key: &str) -> bool {
    let Some(ino) = stamp_of(copy) else {
        return false;
    };
    std::fs::read_to_string(stamp_path(copy)).is_ok_and(|s| s.trim() == format!("{key} {ino}"))
}

/// Write `copy`'s stamp for `key` (temp file and rename: a reader never sees half of one).
pub(crate) fn write_stamp(copy: &Path, key: &str) -> Result<()> {
    let ino = stamp_of(copy).ok_or_else(|| Error::NotFound(copy.display().to_string()))?;
    let p = stamp_path(copy);
    let tmp = p.with_extension(format!("stamp-{}", crate::env::new_id()));
    std::fs::write(&tmp, format!("{key} {ino}\n")).map_err(|e| Error::io_path("write", &tmp, e))?;
    std::fs::rename(&tmp, &p).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        Error::io_path("rename", &p, e)
    })
}

/// A copy of `exe` at `<home>/libexec/envhost`, so a host never runs a binary rebuilt or
/// replaced under a running controller (a rebuild renames a new copy over it; running hosts
/// keep their inode), and the sandbox profile can grant read access to exactly that file.
/// Outside every environment: no guest can write it. One path for every build, and in a
/// development build signed with the stable development identity under [`HOST_IDENTIFIER`]
/// (`devsign`): macOS charges every confined process to this file, so a privacy answer the
/// person gives holds across builds (TP1; it was `envhost-<hash of the build>` before, a new
/// subject per build).
pub fn install_copy(home: &Path, exe: &Path) -> Result<PathBuf> {
    let dir = home.join("libexec");
    let _lock = CopyLock::take(&dir)?;
    install_locked(&dir, exe)
}

/// [`install_copy`] with the copy lock held.
fn install_locked(dir: &Path, exe: &Path) -> Result<PathBuf> {
    let key = source_key(exe)?;
    let dst = dir.join(HOST_COPY);
    // a bundled controller starts only a copy of its own signed self (helpersig): a copy that
    // fails is replaced (below), and the fresh copy must pass
    if copy_matches(&dst, &key)
        && crate::helpersig::verify_copy(exe, &dst, crate::helpersig::Helper::Controller).is_ok()
    {
        // in use: a stable copy is never pruned, but `touch` is what tells age elsewhere
        crate::helpersig::touch(&dst);
        // (best effort: without it a stop falls back to the sweep alone)
        let _ = crate::policy::ensure_freeze_trigger(&dst);
        return Ok(dst);
    }
    let tmp = dir.join(format!(".envhost-{}", crate::env::new_id()));
    // bytes only: no quarantine attribute from a downloaded app (Gatekeeper would ask the person
    // about "envhost" as a separate download; crate::util::copy_program)
    if let Err(e) = crate::util::copy_program(exe, &tmp) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::io_path("copy host to", &tmp, e));
    }
    // (before the rename: nothing ever runs the unsigned or half-signed temp file)
    crate::devsign::sign(&tmp, HOST_IDENTIFIER);
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::io_path("rename", &dst, e));
    }
    write_stamp(&dst, &key)?;
    prune_copies(dir, &dst);
    crate::helpersig::verify_copy(exe, &dst, crate::helpersig::Helper::Controller)?;
    let _ = crate::policy::ensure_freeze_trigger(&dst);
    Ok(dst)
}

/// Copies of earlier builds (`envhost-<hash>`, the per-build names before TP1, with their
/// leader copies) not used for a day go (a host running one keeps its inode).
fn prune_copies(dir: &Path, keep: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > Duration::from_secs(24 * 3600));
        if p != keep && old && e.file_name().to_string_lossy().starts_with("envhost-") {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// Wait until `pid` runs `exe` (sandbox-exec and the freeze leader exec before it), it is gone,
/// or 5 s passed: the copy lock is then released.
fn wait_exec(pid: i32, exe: &Path) {
    let end = Instant::now() + Duration::from_secs(5);
    while Instant::now() < end {
        match crate::run::process_exe(pid) {
            Some(p) if p == exe || crate::policy::real_path(&p) == exe => return,
            None => return,
            Some(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
}

// ---------- framing ----------

fn send_frame(sock: &UnixStream, v: &Value, fds: &[RawFd]) -> io::Result<()> {
    let body = serde_json::to_vec(v)?;
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "frame too large",
        ));
    }
    let mut frame = (body.len() as u32).to_le_bytes().to_vec();
    frame.extend_from_slice(&body);
    let mut sent = 0;
    if !fds.is_empty() {
        sent = sendmsg_fds(sock.as_raw_fd(), &frame, fds)?;
    }
    let mut w = sock;
    w.write_all(&frame[sent..])
}

/// One sendmsg carrying `fds` with the first bytes of `buf`; returns the bytes sent.
/// A control buffer no message overflows: XNU refuses more than 254 descriptors in one
/// message (EINVAL at 255; 254 take about 1 KiB), and records with descriptors do not merge.
pub(crate) const CTRL_BYTES: usize = 4096;

/// The descriptors a `recvmsg` received (SCM_RIGHTS), each taken into an `OwnedFd`.
///
/// Only the control bytes the kernel filled count (`msg_controllen`, at most `cap`): under
/// MSG_CTRUNC a header still counts every descriptor sent, and trusting it read past the
/// buffer and took heap words for descriptors, closing others of this process (security
/// review 6b, 2026-10-28).
///
/// # Safety
/// `m` is the msghdr of a `recvmsg` that returned >= 0, its control buffer `cap` bytes and
/// still alive; the descriptors in it are not owned by anything else yet.
pub(crate) unsafe fn received_fds(m: &libc::msghdr, cap: usize) -> Vec<OwnedFd> {
    let mut out = Vec::new();
    if m.msg_control.is_null() {
        return out;
    }
    let end = m.msg_control as usize + (m.msg_controllen as usize).min(cap);
    // SAFETY: the CMSG macros walk the buffer `m` describes; every read below stays before
    // `end`, inside it.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(m);
        while !c.is_null() && (c as usize) + std::mem::size_of::<libc::cmsghdr>() <= end {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                let claimed = (c as usize).saturating_add((*c).cmsg_len as usize);
                let k =
                    claimed.min(end).saturating_sub(data as usize) / std::mem::size_of::<RawFd>();
                for i in 0..k {
                    let raw = std::ptr::read_unaligned(data.add(i));
                    if raw >= 0 {
                        out.push(OwnedFd::from_raw_fd(raw));
                    }
                }
            }
            c = libc::CMSG_NXTHDR(m, c);
        }
    }
    out
}

pub(crate) fn sendmsg_fds(fd: RawFd, buf: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    // SAFETY: CMSG_SPACE is arithmetic on its argument only
    let space = unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) } as usize;
    let mut cbuf = vec![0u8; space];
    let mut iov = libc::iovec {
        iov_base: buf.as_ptr() as *mut _,
        iov_len: buf.len(),
    };
    // SAFETY: msghdr points at live buffers for the call; the control buffer is sized by
    // CMSG_SPACE for `fds` and filled through the CMSG macros.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast::<RawFd>(), fds.len());
        loop {
            let n = libc::sendmsg(fd, &msg, 0);
            if n >= 0 {
                return Ok(n as usize);
            }
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(e);
            }
        }
    }
}

/// Reads frames, collecting any descriptors that arrive with them.
struct FrameReader {
    fd: RawFd,
    buf: Vec<u8>,
    fds: Vec<OwnedFd>,
}

impl FrameReader {
    fn new(fd: RawFd) -> Self {
        Self {
            fd,
            buf: Vec::new(),
            fds: Vec::new(),
        }
    }

    /// The next frame, or None at end of input.
    fn next(&mut self) -> io::Result<Option<Value>> {
        loop {
            if self.buf.len() >= 4 {
                let len = u32::from_le_bytes(self.buf[..4].try_into().unwrap_or_default()) as usize;
                if len > MAX_FRAME {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "frame too large",
                    ));
                }
                if self.buf.len() >= 4 + len {
                    let v = serde_json::from_slice(&self.buf[4..4 + len])?;
                    self.buf.drain(..4 + len);
                    return Ok(Some(v));
                }
            }
            if self.recv()? == 0 {
                return if self.buf.is_empty() {
                    Ok(None)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
        }
    }

    fn recv(&mut self) -> io::Result<usize> {
        let mut data = [0u8; 16 << 10];
        // never truncated (XNU carries at most 254 descriptors in one message, about 1 KiB)
        let space = CTRL_BYTES;
        let mut cbuf = vec![0u64; space / 8];
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        };
        // SAFETY: as in sendmsg_fds; received descriptors are taken into OwnedFd at once
        // (CLOEXEC set) so none leaks into a child.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cbuf.as_mut_ptr().cast();
            msg.msg_controllen = space as _;
            let n = loop {
                let n = libc::recvmsg(self.fd, &mut msg, 0);
                if n >= 0 {
                    break n as usize;
                }
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            };
            for fd in received_fds(&msg, space) {
                libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
                self.fds.push(fd);
            }
            self.buf.extend_from_slice(&data[..n]);
            Ok(n)
        }
    }
}

// ---------- the host process ----------

/// Main of `vmmate __env-host`: runs inside the sandbox; fd 0 is the controller's socket.
pub fn host_main() -> i32 {
    // Move the socket off fd 0 (CLOEXEC) and put /dev/null there.
    // SAFETY: plain descriptor calls on our own fds.
    let sock_fd = unsafe { libc::fcntl(0, libc::F_DUPFD_CLOEXEC, 3) };
    if sock_fd < 0 {
        return 2;
    }
    // SAFETY: as above.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        if null >= 0 {
            libc::dup2(null, 0);
            libc::close(null);
        }
    }
    // SAFETY: sock_fd is a fresh descriptor we own.
    let sock = unsafe { UnixStream::from_raw_fd(sock_fd) };
    let out = match sock.try_clone() {
        Ok(s) => Arc::new(Mutex::new(s)),
        Err(_) => return 2,
    };
    // SAFETY: plain call.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return 2;
    }
    let send = Reply(out);
    // host crashes of everything started from here on: reported into the environment, never
    // macOS's dialog (hostcrash.rs); before the first spawn, so every child inherits the ports
    if std::env::var_os(crate::hostcrash::HOST_ENV).is_none_or(|v| v != "macos") {
        crate::hostcrash::install();
    }
    let reaper_send = send.clone();
    // Reap each child as soon as it exits (kqueue NOTE_EXIT, then waitpid on that pid
    // only: std's spawn reaps a child whose exec failed, so no waitpid(-1) here).
    let _ = std::thread::Builder::new()
        .name("reaper".into())
        .spawn(move || {
            loop {
                // SAFETY: ev is a valid out-buffer for one event.
                let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
                let n =
                    // SAFETY: `kq` is our kqueue; one event fits in `ev`; no changes are submitted
                    unsafe { libc::kevent(kq, std::ptr::null(), 0, &mut ev, 1, std::ptr::null()) };
                if n == 1 && ev.filter == libc::EVFILT_PROC {
                    reap(ev.ident as i32, &reaper_send);
                } else if n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                    return;
                }
            }
        });
    let mut reader = FrameReader::new(sock_fd);
    loop {
        let req = match reader.next() {
            Ok(Some(v)) => v,
            // The controller is gone (or spoke garbage): leave the children to its reaper.
            _ => return 0,
        };
        // Before an environment-wide stop: freeze the instance (no descriptors with this one).
        if let Some(t) = req.get("freeze").and_then(Value::as_str) {
            reader.fds.clear();
            let ok = std::fs::symlink_metadata(t).is_ok();
            send.send(json!({"frozen": ok}));
            continue;
        }
        let want = FDS
            + usize::from(req["fd3"].as_bool() == Some(true))
            + usize::from(req["cwd_fd"].as_bool() == Some(true));
        if reader.fds.len() < want {
            send.send(json!({"error": "a spawn needs stdin, stdout and stderr descriptors (and descriptor 3 when fd3 is set, the working directory when cwd_fd is set)"}));
            reader.fds.clear();
            continue;
        }
        let fds: Vec<OwnedFd> = reader.fds.drain(..want).collect();
        reader.fds.clear();
        match spawn_child(&req, fds) {
            Ok(pid) => {
                send.send(json!({"pid": pid}));
                watch(kq, pid, &send);
            }
            Err(e) => send.send(json!({"error": e.to_string()})),
        }
    }
}

/// The host's writes to the controller (replies and exit reports, from two threads).
#[derive(Clone)]
struct Reply(Arc<Mutex<UnixStream>>);

impl Reply {
    fn send(&self, v: Value) {
        let s = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let _ = send_frame(&s, &v, &[]);
    }
}

/// Register a child for NOTE_EXIT. One that has exited already is reaped now; one that
/// cannot be watched is waited for on a thread of its own.
fn watch(kq: i32, pid: i32, send: &Reply) {
    // SAFETY: a valid kevent change for a child of ours.
    let mut ev: libc::kevent = unsafe { std::mem::zeroed() };
    ev.ident = pid as usize;
    ev.filter = libc::EVFILT_PROC;
    ev.flags = libc::EV_ADD | libc::EV_ONESHOT;
    ev.fflags = libc::NOTE_EXIT;
    // SAFETY: as above.
    let rc = unsafe { libc::kevent(kq, &ev, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
    let mut st = 0;
    // SAFETY: waitpid on our own child, without blocking.
    if unsafe { libc::waitpid(pid, &mut st, libc::WNOHANG) } == pid {
        send.send(json!({"exit": pid, "status": st}));
    } else if rc != 0 {
        let s = send.clone();
        let _ = std::thread::Builder::new().spawn(move || reap(pid, &s));
    }
}

fn reap(pid: i32, send: &Reply) {
    let mut st = 0;
    // SAFETY: waitpid on one of our children; ECHILD (already reaped) is ignored.
    if unsafe { libc::waitpid(pid, &mut st, 0) } == pid {
        send.send(json!({"exit": pid, "status": st}));
    }
}

/// Fork and exec one request: a new session (its own process group, like every engine
/// process) with the passed descriptors as stdio. Runs inside the sandbox: the child
/// inherits the host's. A `run`'s pty does not become its controlling terminal here: the
/// sandbox refuses TIOCSCTTY (EPERM, measured), and Wine's console uses the terminal
/// only as stdin/stdout (no /dev/tty, no job control).
#[allow(
    clippy::disallowed_methods,
    reason = "inside the sandbox: children inherit its confinement"
)]
fn spawn_child(req: &Value, fds: Vec<OwnedFd>) -> io::Result<i32> {
    use std::os::unix::process::CommandExt;
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
    let program = req["program"].as_str().ok_or_else(|| bad("no program"))?;
    let cwd = req["cwd"].as_str().ok_or_else(|| bad("no cwd"))?;
    let args = req["args"]
        .as_array()
        .ok_or_else(|| bad("no args"))?
        .iter()
        .map(|a| a.as_str().ok_or_else(|| bad("bad arg")))
        .collect::<io::Result<Vec<&str>>>()?;
    let mut env: Vec<(&str, &str)> = Vec::new();
    for kv in req["env"].as_array().ok_or_else(|| bad("no env"))? {
        let (Some(k), Some(v)) = (kv[0].as_str(), kv[1].as_str()) else {
            return Err(bad("bad env"));
        };
        if k == "WINEPREFIX" {
            crate::hostcrash::note_prefix(&[(k.to_string(), v.to_string())]);
        }
        // never a secret into a Windows process, whatever the request carries
        if vmmate_envscrub::is_secret(std::ffi::OsStr::new(k)) {
            continue;
        }
        // a later definition replaces an earlier one, as Command::env did
        env.retain(|(e, _)| *e != k);
        env.push((k, v));
    }
    let mut it = fds.into_iter();
    let (i, o, e) = (it.next(), it.next(), it.next());
    let (Some(i), Some(o), Some(e)) = (i, o, e) else {
        return Err(bad("missing descriptors"));
    };
    // descriptor 3 (`fd3`) and the working directory (`cwd_fd`): moved to 10 or above first
    // (close-on-exec), so Command's stdio setup (0-2) and the dup2 below never see them at a
    // number they write, and the received copies are closed before the fork
    let high = |f: Option<OwnedFd>| -> io::Result<Option<OwnedFd>> {
        let Some(f) = f else { return Ok(None) };
        // SAFETY: duplicating a descriptor we own; the copy is owned at once.
        match unsafe { libc::fcntl(f.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) } {
            // SAFETY: fcntl returned a fresh descriptor `n` that nothing else owns
            n if n >= 0 => Ok(Some(unsafe { OwnedFd::from_raw_fd(n) })),
            _ => Err(io::Error::last_os_error()),
        }
    };
    let fd3 = high(if req["fd3"].as_bool() == Some(true) {
        it.next()
    } else {
        None
    })?;
    let wd = high(if req["cwd_fd"].as_bool() == Some(true) {
        Some(it.next().ok_or_else(|| bad("missing working directory"))?)
    } else {
        None
    })?;
    #[cfg(target_os = "macos")]
    if wants_4k(program, &env)
        && let Ok(pid) = spawn_4k(
            program,
            &args,
            &env,
            [&i, &o, &e],
            fd3.as_ref(),
            wd.as_ref(),
            cwd,
            true,
        )
    {
        return Ok(pid);
    }
    let mut c = std::process::Command::new(program);
    c.args(&args).env_clear().envs(env.iter().copied());
    if wd.is_none() {
        c.current_dir(cwd);
    }
    c.stdin(Stdio::from(i))
        .stdout(Stdio::from(o))
        .stderr(Stdio::from(e));
    let mask = crate::policy::clean_sigmask();
    // SAFETY: setsid, pthread_sigmask and dup2 are async-signal-safe and touch no parent memory.
    unsafe {
        c.pre_exec(move || {
            // the controller's no-follow descriptor of the working directory, entered here
            if let Some(d) = &wd
                && libc::fchdir(d.as_raw_fd()) == -1
            {
                return Err(io::Error::last_os_error());
            }
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            // an empty signal mask, whatever the host inherited: wineserver never unblocks the
            // SIGINT the controller stops it with (`policy::clean_sigmask`, warm-teardown)
            match libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut()) {
                0 => {}
                r => return Err(io::Error::from_raw_os_error(r)),
            }
            // after the stdio is in place; dup2's new descriptor is open across exec
            if let Some(f) = &fd3
                && libc::dup2(f.as_raw_fd(), 3) == -1
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = c.spawn()?;
    Ok(child.id() as i32)
}

/// Whether a request's program should start with 4 KiB pages (K5.7 for the environment's first
/// processes): its environment asks for them (`VMMATE_PAGE_4K=1`, the loader's own test, patches-arm64
/// 0012) and does not turn the spawn off (`VMMATE_SPAWN_4K=0`, vmmate-ntmem spawn.rs), and the
/// program is named by an absolute path (`posix_spawn` does no PATH search, and a relative one
/// would be resolved after the working-directory action).
#[cfg(target_os = "macos")]
fn wants_4k(program: &str, env: &[(&str, &str)]) -> bool {
    let has = |k: &str, v: &str| env.iter().any(|&(a, b)| a == k && b == v);
    program.starts_with('/') && has("VMMATE_PAGE_4K", "1") && !has("VMMATE_SPAWN_4K", "0")
}

/// [`spawn_child`]'s process started by one `posix_spawn` with 4 KiB pages: the loader then skips
/// its own 4 KiB re-exec (patches-arm64/0012 returns when the page size is already 4 KiB), one
/// exec less per process the environment host starts. The parent needs no entitlement; the
/// program does (cross-architecture-support): without it the kernel refuses the image (EBADMACHO)
/// and nothing has started, so any error here leaves the caller's Command path to start the
/// program as before. Same set-up as that path: `stdio` on 0-2, `fd3` on 3, the working directory
/// (`wd` by descriptor, else `cwd`), a new session, an empty signal mask, SIGPIPE at its default.
/// Never POSIX_SPAWN_SETEXEC: a 4 KiB exec that fails after that point is killed (SIGKILL,
/// measured), a plain spawn returns the error. `page_4k` false (tests only) leaves the attribute out.
#[cfg(target_os = "macos")]
#[allow(
    clippy::too_many_arguments,
    reason = "the request's parts as spawn_child holds them; a struct would only repack them"
)]
fn spawn_4k(
    program: &str,
    args: &[&str],
    env: &[(&str, &str)],
    stdio: [&OwnedFd; 3],
    fd3: Option<&OwnedFd>,
    wd: Option<&OwnedFd>,
    cwd: &str,
    page_4k: bool,
) -> io::Result<i32> {
    use std::ffi::CString;
    unsafe extern "C" {
        fn posix_spawnattr_set_4k_page_size_np(attr: *mut libc::posix_spawnattr_t) -> libc::c_int;
        fn posix_spawn_file_actions_addfchdir_np(
            actions: *mut libc::posix_spawn_file_actions_t,
            fd: libc::c_int,
        ) -> libc::c_int;
        fn posix_spawn_file_actions_addchdir_np(
            actions: *mut libc::posix_spawn_file_actions_t,
            path: *const libc::c_char,
        ) -> libc::c_int;
    }
    /// `posix_spawnattr_setflags`: the child starts a new session (Darwin's value).
    const POSIX_SPAWN_SETSID: libc::c_int = 0x0400;
    let bad = || io::Error::from_raw_os_error(libc::EINVAL);
    // every received descriptor is a close-on-exec copy above 2 (FrameReader, `high`): a dup2
    // onto its own number would leave it close-on-exec
    if stdio
        .iter()
        .map(|f| f.as_raw_fd())
        .chain(fd3.map(AsRawFd::as_raw_fd))
        .any(|fd| fd < 3)
    {
        return Err(bad());
    }
    let path = CString::new(program).map_err(|_| bad())?;
    let cwd = CString::new(cwd).map_err(|_| bad())?;
    let argv: Vec<CString> = std::iter::once(program)
        .chain(args.iter().copied())
        .map(CString::new)
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| bad())?;
    let envp: Vec<CString> = env
        .iter()
        .map(|(k, v)| CString::new(format!("{k}={v}")))
        .collect::<std::result::Result<_, _>>()
        .map_err(|_| bad())?;
    let ptrs = |v: &[CString]| -> Vec<*mut libc::c_char> {
        v.iter()
            .map(|s| s.as_ptr() as *mut libc::c_char)
            .chain([std::ptr::null_mut()])
            .collect()
    };
    let (argv_ptrs, envp_ptrs) = (ptrs(&argv), ptrs(&envp));
    // SAFETY: attr and actions are initialised before use and destroyed before returning; every
    // pointer passed is to a NUL-terminated string or vector owned above, alive across the call.
    unsafe {
        let mut at: libc::posix_spawnattr_t = std::ptr::null_mut();
        if libc::posix_spawnattr_init(&mut at) != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut fa: libc::posix_spawn_file_actions_t = std::ptr::null_mut();
        if libc::posix_spawn_file_actions_init(&mut fa) != 0 {
            libc::posix_spawnattr_destroy(&mut at);
            return Err(io::Error::last_os_error());
        }
        let mut err = 0;
        for (fd, to) in stdio
            .iter()
            .map(|f| f.as_raw_fd())
            .zip(0..)
            .chain(fd3.map(|f| (f.as_raw_fd(), 3)))
        {
            err |= libc::posix_spawn_file_actions_adddup2(&mut fa, fd, to);
        }
        err |= match wd {
            Some(d) => posix_spawn_file_actions_addfchdir_np(&mut fa, d.as_raw_fd()),
            None => posix_spawn_file_actions_addchdir_np(&mut fa, cwd.as_ptr()),
        };
        let mut def: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut def);
        libc::sigaddset(&mut def, libc::SIGPIPE);
        err |= libc::posix_spawnattr_setsigdefault(&mut at, &def);
        err |= libc::posix_spawnattr_setsigmask(&mut at, &crate::policy::clean_sigmask());
        err |= libc::posix_spawnattr_setflags(
            &mut at,
            (POSIX_SPAWN_SETSID | libc::POSIX_SPAWN_SETSIGMASK | libc::POSIX_SPAWN_SETSIGDEF)
                as libc::c_short,
        );
        if page_4k {
            err |= posix_spawnattr_set_4k_page_size_np(&mut at);
        }
        let mut pid: libc::pid_t = 0;
        let rc = if err != 0 {
            libc::EINVAL
        } else {
            libc::posix_spawn(
                &mut pid,
                path.as_ptr(),
                &fa,
                &at,
                argv_ptrs.as_ptr(),
                envp_ptrs.as_ptr(),
            )
        };
        libc::posix_spawnattr_destroy(&mut at);
        libc::posix_spawn_file_actions_destroy(&mut fa);
        match rc {
            0 => Ok(pid),
            e => Err(io::Error::from_raw_os_error(e)),
        }
    }
}

// ---------- the controller's side ----------

/// Exit statuses the host reported, by pid, each with the number of the report that brought it
/// (1, 2, ...): a status counts for a spawn only if it was reported after the spawn's reply,
/// so a pid reused within one host's life never takes an earlier process's status.
#[derive(Default)]
struct ExitLog {
    by_pid: HashMap<i32, (i32, u64)>,
    /// When each pid's last report was read.
    when: HashMap<i32, Instant>,
    /// Exit reports read so far.
    seq: u64,
}

impl ExitLog {
    /// `pid`'s status, if reported after the `after`-th report.
    fn status_after(&self, pid: i32, after: u64) -> Option<i32> {
        self.by_pid
            .get(&pid)
            .and_then(|&(st, n)| (n > after).then_some(st))
    }
}

/// How long a spawn waits for the exit report of a child that is not (or no longer) the
/// host's child by the kernel's account: one that exited and was reaped between the host's
/// reply and the check has its report on the way (the host sends it right after reaping).
const EXIT_REPORT_WAIT: Duration = Duration::from_secs(5);

/// How a hosted pid was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verified {
    /// The kernel names the host as its parent; `start` is the start time from that same
    /// snapshot: the only identity a later signal may trust (`run::kill_group_if_ours`).
    Child { start: (u64, u64) },
    /// Gone already, accepted on the host's exit report alone: the host could have named
    /// any pid, so it is never signalled (no start time).
    Reported,
}

/// The spawn check: `pid`, which the host answered after the `at`-th exit report, is the
/// host's child (`host`), by the kernel's account now or by the host's exit report for it
/// after that answer. The report follows the answer on the same stream, so a child that
/// exits and is reaped right after it is accepted; a pid that is not the host's child is
/// refused after `wait`, and an earlier report for a reused pid does not count.
/// Security review of 7279e219: a pid accepted on a report alone carries no start time, so
/// a host that names a live victim and fakes its exit cannot get it signalled.
fn hosted_child_verified(
    exits: &Exits,
    host: i32,
    pid: i32,
    at: u64,
    wait: Duration,
) -> Option<Verified> {
    let lock = || exits.map.lock().unwrap_or_else(|e| e.into_inner());
    if lock().status_after(pid, at).is_some() {
        return Some(Verified::Reported);
    }
    // parent and start time from one snapshot: they describe the same process
    if let Some((ppid, start)) = crate::run::parent_and_start(pid)
        && ppid == host
    {
        return Some(Verified::Child { start });
    }
    let deadline = Instant::now() + wait;
    let mut m = lock();
    loop {
        if m.status_after(pid, at).is_some() {
            return Some(Verified::Reported);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        // the reader inserts every report before it marks the stream closed
        if left.is_zero() || exits.closed.load(Ordering::SeqCst) {
            return None;
        }
        m = exits
            .cv
            .wait_timeout(m, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// What the controller's reader thread learned from the host.
#[derive(Default)]
struct Exits {
    map: Mutex<ExitLog>,
    cv: Condvar,
    /// The host is gone: statuses not reported by then never will be.
    closed: AtomicBool,
}

/// The working directory `p` (absolute, canonical) opened `O_SEARCH | O_NOFOLLOW_ANY`: a link in
/// any component fails the spawn instead of choosing where the child starts.
fn open_cwd(p: &Path) -> Result<OwnedFd> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(p.as_os_str().as_bytes())
        .map_err(|_| Error::InvalidArgument("NUL in path".into()))?;
    // SAFETY: c is NUL-terminated.
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            libc::O_SEARCH | libc::O_CLOEXEC | crate::grants::O_NOFOLLOW_ANY,
        )
    };
    if fd < 0 {
        return Err(Error::io_path(
            "open working directory",
            p,
            io::Error::last_os_error(),
        ));
    }
    // SAFETY: just opened, owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// What to start through a host.
pub struct HostCmd {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
}

/// A running environment host.
pub struct EnvHost {
    child: Mutex<Confined>,
    pid: i32,
    /// The host's start time, taken at its start (None: it was already gone): with `pid` the
    /// identity a later check trusts (`host_is_ours`).
    start: Option<(u64, u64)>,
    /// The environment directory it serves (real path).
    pub dir: PathBuf,
    /// Spawn requests are one at a time: a reply belongs to the request before it.
    /// Replies, each with the number of exit reports read before it (`ExitLog::seq`).
    sock: Mutex<(UnixStream, Receiver<(Value, u64)>)>,
    exits: Arc<Exits>,
    /// Its profile's freeze trigger (`policy::freeze_trigger` of its binary).
    trigger: PathBuf,
    /// Started through the external-volume helper (XV1): what it starts is attributed to the
    /// helper, which holds the Removable Volumes grant. Otherwise the host is its own TCC subject
    /// and its spawns are held to the data-root guard (XVF1).
    via_helper: bool,
}

impl EnvHost {
    /// Start a host with `spawner` (the environment's profile, which must grant read
    /// access to `exe`).
    pub fn start(spawner: &ConfinedSpawner, exe: &Path, dir: PathBuf) -> Result<Self> {
        // The copy at the shared path is this build's, and stays so until the host runs it
        // (another controller's install waits on the lock): checked again here, under the lock,
        // because the caller installed it earlier.
        let lock = match (exe.file_name(), exe.parent(), host_exe()) {
            (Some(n), Some(libexec), Some(src)) if n == HOST_COPY => {
                let l = CopyLock::take(libexec)?;
                install_locked(libexec, src)?;
                if crate::leader::leader_exe(exe).is_file() {
                    crate::leader::install_locked(
                        exe,
                        &src.with_file_name(crate::leader::LEADER_BIN),
                    );
                }
                Some(l)
            }
            _ => None,
        };
        let (ours, theirs) = UnixStream::pair().map_err(|e| Error::io("socketpair", e))?;
        // the host takes its environment's host crashes from macOS's reporter unless the
        // controller keeps it (hostcrash.rs)
        let keep = crate::hostcrash::keep_macos_reporter();
        let env: &[(&str, &std::ffi::OsStr)] = if keep {
            &[(crate::hostcrash::HOST_ENV, std::ffi::OsStr::new("macos"))]
        } else {
            &[]
        };
        let child = spawner
            .command(exe, [HOST_ARG], env)
            .stdin(Stdio::from(OwnedFd::from(theirs)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::io(format!("spawn {}", exe.display()), e))?;
        // under the external-volume helper (XV1) the process started is the helper, checked by
        // the spawn: the host is its confined child, and the copy lock waits for that child's exec
        let pid = child.program_pid();
        if lock.is_some() {
            wait_exec(pid, &crate::policy::real_path(exe));
        }
        drop(lock);
        Self::connect(
            child,
            pid,
            ours,
            dir,
            crate::policy::freeze_trigger(&crate::policy::real_path(exe)),
        )
    }

    /// Talk to a started host `child` (the host `pid`, or the helper that started it) over
    /// `ours` (its socket end).
    fn connect(
        child: Confined,
        pid: i32,
        ours: UnixStream,
        dir: PathBuf,
        trigger: PathBuf,
    ) -> Result<Self> {
        let exits = Arc::new(Exits::default());
        let (tx, rx) = channel();
        let reader_sock = ours.try_clone().map_err(|e| Error::io("dup socket", e))?;
        let ex = exits.clone();
        std::thread::Builder::new()
            .name("env-host".into())
            .spawn(move || {
                let mut r = FrameReader::new(reader_sock.as_raw_fd());
                while let Ok(Some(v)) = r.next() {
                    r.fds.clear(); // the host never sends descriptors
                    if let (Some(pid), Some(st)) = (v["exit"].as_i64(), v["status"].as_i64()) {
                        let mut m = ex.map.lock().unwrap_or_else(|e| e.into_inner());
                        m.seq += 1;
                        let n = m.seq;
                        if m.by_pid.len() < 4096 || m.by_pid.contains_key(&(pid as i32)) {
                            m.by_pid.insert(pid as i32, (st as i32, n));
                            m.when.insert(pid as i32, Instant::now());
                        }
                        drop(m);
                        ex.cv.notify_all();
                    } else {
                        let at = ex.map.lock().unwrap_or_else(|e| e.into_inner()).seq;
                        if tx.send((v, at)).is_err() {
                            break;
                        }
                    }
                }
                ex.closed.store(true, Ordering::SeqCst);
                ex.cv.notify_all();
            })
            .map_err(|e| Error::io("spawn host reader", e))?;
        let start = child.program_start();
        let via_helper = child.via_helper();
        Ok(Self {
            via_helper,
            child: Mutex::new(child),
            pid,
            start,
            dir,
            sock: Mutex::new((ours, rx)),
            exits,
            trigger,
        })
    }

    /// Ask the host to end process creation in its sandbox instance before the environment is
    /// stopped (docs/designs/containment.md): once its stat of the trigger lands, no process of
    /// the instance can fork, those started long ago included, so a stop's sweep
    /// (`run::kill_sandboxed_in`) meets a set that only shrinks and no fork chain can outrun it.
    /// Irreversible: the host and everything it started can only be stopped afterwards. Does not
    /// wait (`frozen` tells, from the kernel, whatever the host answers): under the load a fork
    /// chain makes, the host may take seconds to run. False when the frame could not be sent.
    pub fn request_freeze(&self) -> bool {
        if self.frozen() {
            return true;
        }
        let Some(t) = self.trigger.to_str() else {
            return false;
        };
        let guard = self.sock.lock().unwrap_or_else(|e| e.into_inner());
        let (sock, replies) = &*guard;
        // a reply left over from a spawn that timed out is drained, not left for the next one
        while replies.try_recv().is_ok() {}
        send_frame(sock, &json!({ "freeze": t }), &[]).is_ok()
    }

    /// The kernel's verdict: the host's sandbox instance denies process creation
    /// (`run::fork_frozen`).
    pub fn frozen(&self) -> bool {
        crate::run::fork_frozen(self.pid) == Some(true) && self.host_is_ours()
    }

    /// The host still runs under `pid`: its start time is the one taken when it started.
    /// Under the external-volume helper (XV1) the host is the helper's child, not ours, so the
    /// controller's unreaped Child no longer pins its pid (the helper keeps it unreaped only
    /// while the helper runs). Checked after a check that used the pid: a pid reused in between
    /// would have another start time.
    fn host_is_ours(&self) -> bool {
        self.start.is_some() && crate::run::process_start(self.pid) == self.start
    }

    /// Whether the host carries a code-signing identifier its profile protects from guest
    /// signals: the running controller's (`policy::own_signing_identifier`) or the copies' fixed
    /// development identifier [`HOST_IDENTIFIER`] (`devsign`), which every host profile names
    /// too. A linker-signed copy of another build runs unprotected (its instance still freezes).
    pub fn protected(&self) -> bool {
        self.host_is_ours()
            && crate::policy::signing_identifier_of(self.pid).is_some_and(|running| {
                running == HOST_IDENTIFIER
                    || crate::policy::own_signing_identifier() == Some(running.as_str())
            })
    }

    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// Still running and talking.
    pub fn alive(&self) -> bool {
        !self.exits.closed.load(Ordering::SeqCst)
            && matches!(
                self.child
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .try_wait(),
                Ok(None)
            )
    }

    /// Start `cmd` with stdin/stdout/stderr `fds` inside the host's sandbox instance.
    pub fn spawn(&self, cmd: &HostCmd, fds: [RawFd; FDS]) -> Result<HostedChild> {
        self.spawn_with_fd3(cmd, fds, None)
    }

    /// [`spawn`](Self::spawn) with `fd3` as the child's descriptor 3.
    pub fn spawn_with_fd3(
        &self,
        cmd: &HostCmd,
        fds: [RawFd; FDS],
        fd3: Option<RawFd>,
    ) -> Result<HostedChild> {
        // A host on the startup disk is its own TCC subject, and so is what it starts: no path on
        // a data root for it (XVF1; a data-root environment's host runs under the helper).
        if !self.via_helper {
            let argv: Vec<std::ffi::OsString> = std::iter::once(cmd.program.as_os_str().to_owned())
                .chain(cmd.args.iter().cloned())
                .collect();
            if let Some(why) = crate::policy::RootGuard::load().refusal(
                &cmd.program,
                &argv,
                &cmd.env,
                Some(&cmd.cwd),
            ) {
                return Err(Error::PolicyViolation(format!(
                    "refused to start {} in the environment host: {why}",
                    cmd.program.display()
                )));
            }
        }
        let s = |o: &std::ffi::OsStr| {
            o.to_str()
                .map(str::to_string)
                .ok_or_else(|| Error::InvalidArgument(format!("{o:?} is not UTF-8")))
        };
        let req = json!({
            "program": s(cmd.program.as_os_str())?,
            "args": cmd.args.iter().map(|a| s(a)).collect::<Result<Vec<_>>>()?,
            "env": cmd.env.iter().map(|(k, v)| Ok(json!([s(k)?, s(v)?]))).collect::<Result<Vec<_>>>()?,
            "cwd": s(cmd.cwd.as_os_str())?,
            "fd3": fd3.is_some(),
            "cwd_fd": true,
        });
        // the working directory as a descriptor, opened with no link in any component (the
        // spawner's workdir is a canonical path): the host's child fchdir()s to it
        let wd = open_cwd(&cmd.cwd)?;
        let all: Vec<RawFd> = fds
            .iter()
            .copied()
            .chain(fd3)
            .chain([wd.as_raw_fd()])
            .collect();
        let guard = self.sock.lock().unwrap_or_else(|e| e.into_inner());
        let (sock, replies) = &*guard;
        // a late reply (a timed-out spawn's, a freeze's) is not this request's
        while replies.try_recv().is_ok() {}
        send_frame(sock, &req, &all).map_err(|e| Error::io("send to env host", e))?;
        let (reply, at) = match replies.recv_timeout(SPAWN_REPLY) {
            Ok(v) => v,
            Err(RecvTimeoutError::Timeout) => {
                return Err(Error::AppUnresponsive(
                    "the environment host did not answer".into(),
                ));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::HelperFailed(
                    "the environment host has exited".into(),
                ));
            }
        };
        drop(guard);
        if let Some(e) = reply["error"].as_str() {
            return Err(Error::io(
                format!("spawn {}", cmd.program.display()),
                io::Error::other(e.to_string()),
            ));
        }
        let pid = reply["pid"]
            .as_i64()
            .filter(|&p| p > 1 && p <= i64::from(i32::MAX))
            .ok_or_else(|| Error::HelperFailed(format!("env host reply {reply}")))?
            as i32;
        // Untrusted until checked: the pid must be the host's own child (or, if it is
        // gone already, be reported as one after this reply).
        let Some(v) = hosted_child_verified(&self.exits, self.pid, pid, at, EXIT_REPORT_WAIT)
        else {
            return Err(Error::PolicyViolation(format!(
                "the environment host reported pid {pid}, which is not its child"
            )));
        };
        // the parent check above named the host by pid: it must still be the same process
        if !self.host_is_ours() {
            return Err(Error::HelperFailed(
                "the environment host has exited".into(),
            ));
        }
        Ok(HostedChild {
            pid,
            start: match v {
                Verified::Child { start } => Some(start),
                Verified::Reported => None,
            },
            after: at,
            exits: self.exits.clone(),
        })
    }

    /// SIGKILL and reap the host (its children, in process groups of their own, are not
    /// touched). Under the helper (XV1) the helper's group: the helper and the host.
    pub fn kill(&self) {
        let mut c = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let _ = c.kill();
        let _ = c.wait();
    }
}

impl Drop for EnvHost {
    fn drop(&mut self) {
        self.kill();
    }
}

/// A process the host started for us.
pub struct HostedChild {
    pid: i32,
    /// Its start time, when the kernel confirmed it as the host's child; None when it was
    /// accepted on the host's exit report alone (then it must never be signalled).
    start: Option<(u64, u64)>,
    /// Exit reports read before its spawn's reply: only a later one is its own.
    after: u64,
    exits: Arc<Exits>,
}

impl HostedChild {
    pub fn id(&self) -> u32 {
        self.pid as u32
    }

    /// The start time to record as its group leader's (`run::kill_group_if_ours`): None for
    /// a process the kernel never confirmed as the host's child, so it is never signalled.
    pub fn leader_start(&self) -> Option<(u64, u64)> {
        self.start
    }

    /// Its exit status once the host reported it. If the host is gone (killed), the
    /// process was reparented and its status is lost: once it no longer exists it counts
    /// as killed.
    pub fn try_wait(&self) -> Option<ExitStatus> {
        if let Some(st) = self
            .exits
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status_after(self.pid, self.after)
        {
            return Some(ExitStatus::from_raw(st));
        }
        // gone, or its pid reused: a start time the kernel confirmed must still match
        let running = match self.start {
            Some(s) => crate::run::process_start(self.pid) == Some(s),
            None => crate::run::pid_exists(self.pid),
        };
        (self.exits.closed.load(Ordering::SeqCst) && !running)
            .then(|| ExitStatus::from_raw(libc::SIGKILL))
    }

    /// When the host reported its exit.
    pub fn exited_at(&self) -> Option<Instant> {
        let m = self.exits.map.lock().unwrap_or_else(|e| e.into_inner());
        m.status_after(self.pid, self.after)?;
        m.when.get(&self.pid).copied()
    }

    /// Wait up to `limit` for the exit.
    pub fn wait_timeout(&self, limit: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(s) = self.try_wait() {
                return Some(s);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return None;
            }
            let m = self.exits.map.lock().unwrap_or_else(|e| e.into_inner());
            if m.status_after(self.pid, self.after).is_some() {
                continue;
            }
            // Wake on any report, and at least every 50 ms (a host that died says nothing).
            let _ = self
                .exits
                .cv
                .wait_timeout(m, left.min(Duration::from_millis(50)));
        }
    }
}

/// Read the whole of `r` (test helper).
#[cfg(test)]
fn read_all(mut r: impl io::Read) -> String {
    let mut s = String::new();
    let _ = r.read_to_string(&mut s);
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pipe's ends as close-on-exec descriptors above 2, as the host receives them.
    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut p = [0i32; 2];
        // SAFETY: pipe into a local array; each end is owned at once.
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        // SAFETY: as above.
        let (r, w) = unsafe { (OwnedFd::from_raw_fd(p[0]), OwnedFd::from_raw_fd(p[1])) };
        let hi = |f: OwnedFd| high_fd(&f);
        (hi(r), hi(w))
    }

    fn high_fd(f: &OwnedFd) -> OwnedFd {
        // SAFETY: duplicating our own descriptor; the copy is owned at once.
        unsafe { OwnedFd::from_raw_fd(libc::fcntl(f.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10)) }
    }

    /// K5.7 (OPT-LAUNCH): a request that asks for 4 KiB pages for a program without the
    /// cross-architecture entitlement (here /bin/sh) still starts, as before: the refused 4 KiB
    /// spawn leaves nothing behind and the Command path runs it, with the same stdio, working
    /// directory, environment (a later definition wins), new session and SIGPIPE default.
    #[test]
    fn a_4k_request_for_an_unentitled_program_starts_it_as_before() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        for page in ["0", "1"] {
            let (in_r, in_w) = pipe();
            let (out_r, out_w) = pipe();
            let (_err_r, err_w) = pipe();
            let req = json!({
                "program": "/bin/sh",
                "args": ["-c", "read x; pwd; echo \"$X $VMMATE_PAGE_4K\"; trap -p; exit 3"],
                "env": [["X", "a"], ["VMMATE_PAGE_4K", page], ["X", "b"]],
                "cwd": dir.to_str().unwrap(),
            });
            let pid = spawn_child(&req, vec![in_r, out_w, err_w]).unwrap();
            // SAFETY: a plain query on our child, which waits on its stdin.
            assert_eq!(unsafe { libc::getsid(pid) }, pid, "a new session");
            drop(in_w);
            let mut st = 0;
            // SAFETY: waiting for our own child.
            assert_eq!(unsafe { libc::waitpid(pid, &mut st, 0) }, pid);
            assert_eq!(ExitStatus::from_raw(st).code(), Some(3));
            let mut out = String::new();
            std::io::Read::read_to_string(&mut std::fs::File::from(out_r), &mut out).unwrap();
            assert_eq!(out, format!("{}\nb {page}\n", dir.display()));
        }
    }

    /// The posix_spawn path itself (here without the 4 KiB attribute, which /bin/sh would refuse):
    /// stdio, descriptor 3, the working directory by path and by descriptor, a new session, the
    /// environment, and SIGPIPE at its default (the host's Rust runtime ignores it).
    #[cfg(target_os = "macos")]
    #[test]
    fn the_4k_spawn_sets_the_child_up_as_the_command_path_does() {
        let dir = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let wd = high_fd(&OwnedFd::from(std::fs::File::open(&dir).unwrap()));
        for (by_fd, script, code, sig) in [
            (false, "read x; pwd; echo \"$X\" >&3; exit 3", Some(3), None),
            (true, "read x; pwd; echo \"$X\" >&3; exit 4", Some(4), None),
            (
                false,
                "read x; pwd; echo \"$X\" >&3; kill -PIPE $$",
                None,
                Some(libc::SIGPIPE),
            ),
        ] {
            let (in_r, in_w) = pipe();
            let (out_r, out_w) = pipe();
            let (_err_r, err_w) = pipe();
            let (f3_r, f3_w) = pipe();
            let env = [("X", "b"), ("VMMATE_PAGE_4K", "1")];
            let pid = spawn_4k(
                "/bin/sh",
                &["-c", script],
                &env,
                [&in_r, &out_w, &err_w],
                Some(&f3_w),
                by_fd.then_some(&wd),
                if by_fd {
                    "/nonexistent"
                } else {
                    dir.to_str().unwrap()
                },
                false,
            )
            .unwrap();
            drop((in_r, out_w, err_w, f3_w));
            // SAFETY: a plain query on our child, which waits on its stdin.
            assert_eq!(unsafe { libc::getsid(pid) }, pid, "a new session");
            drop(in_w);
            let mut st = 0;
            // SAFETY: waiting for our own child.
            assert_eq!(unsafe { libc::waitpid(pid, &mut st, 0) }, pid);
            let st = ExitStatus::from_raw(st);
            assert_eq!((st.code(), st.signal()), (code, sig), "{script}");
            let read = |f: OwnedFd| {
                let mut s = String::new();
                std::io::Read::read_to_string(&mut std::fs::File::from(f), &mut s).unwrap();
                s
            };
            assert_eq!(read(out_r), format!("{}\n", dir.display()));
            assert_eq!(read(f3_r), "b\n");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_path_with_the_loaders_switch_on_asks_for_4k_pages() {
        let on = [("VMMATE_PAGE_4K", "1")];
        assert!(wants_4k("/e/wine", &on));
        assert!(!wants_4k("wine", &on));
        assert!(!wants_4k("e/wine", &on));
        assert!(!wants_4k("/e/wine", &[("VMMATE_PAGE_4K", "0")]));
        assert!(!wants_4k("/e/wine", &[]));
        assert!(!wants_4k(
            "/e/wine",
            &[("VMMATE_PAGE_4K", "1"), ("VMMATE_SPAWN_4K", "0")]
        ));
    }

    /// Security review 3 and 6b (2026-10-28): a control message whose header claims more
    /// descriptors than the kernel filled yields only those it filled; nothing past
    /// `msg_controllen` is read or closed.
    #[test]
    fn received_descriptors_stop_at_what_the_kernel_filled() {
        let mut p = [0i32; 2];
        // SAFETY: pipe into a local array; both ends are ours and closed below.
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        // a canary the walk must not take: its number sits right past the filled bytes
        // SAFETY: as above.
        let canary = unsafe { libc::dup(p[0]) };
        let mut cbuf = vec![0u64; CTRL_BYTES / 8];
        // SAFETY: the msghdr describes cbuf; CMSG macros stay inside it.
        unsafe {
            let mut m: libc::msghdr = std::mem::zeroed();
            m.msg_control = cbuf.as_mut_ptr().cast();
            m.msg_controllen = CTRL_BYTES as _;
            let c = libc::CMSG_FIRSTHDR(&m);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            // claims 100 descriptors, as XNU leaves it under MSG_CTRUNC
            (*c).cmsg_len = libc::CMSG_LEN(4 * 100) as _;
            let d = libc::CMSG_DATA(c).cast::<RawFd>();
            d.write_unaligned(p[0]);
            d.add(1).write_unaligned(p[1]);
            d.add(2).write_unaligned(canary);
            // the kernel filled two
            m.msg_controllen = (d.add(2) as usize - cbuf.as_ptr() as usize) as _;
            let got = received_fds(&m, CTRL_BYTES);
            assert_eq!(got.len(), 2);
            drop(got);
            assert!(
                libc::fcntl(canary, libc::F_GETFD) >= 0,
                "the canary was closed"
            );
            libc::close(canary);
        }
    }

    fn report(exits: &Exits, pid: i32, st: i32) {
        let mut m = exits.map.lock().unwrap();
        m.seq += 1;
        let n = m.seq;
        m.by_pid.insert(pid, (st, n));
        drop(m);
        exits.cv.notify_all();
    }

    /// 2026-11-02: a child that exits and is reaped by the host between the host's
    /// reply and the parent check (no longer anyone's child) was refused as "not its child"
    /// because its exit report was still on the way. Deterministic: the child is reaped
    /// before the check and its report arrives during it.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a plain child to reap; nothing confined"
    )]
    fn a_hosted_child_reaped_before_the_check_is_accepted_when_its_report_follows() {
        let exits = Arc::new(Exits::default());
        let mut c = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = c.id() as i32;
        c.wait().unwrap(); // reaped: the kernel no longer names a parent
        assert_eq!(crate::run::parent_pid(pid), None);
        let me = std::process::id() as i32;
        // the old check: no report yet and no parent, refused
        assert_eq!(
            hosted_child_verified(&exits, me, pid, 0, Duration::ZERO),
            None
        );
        let ex = exits.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            report(&ex, pid, 0);
        });
        assert_eq!(
            hosted_child_verified(&exits, me, pid, 0, Duration::from_secs(5)),
            Some(Verified::Reported)
        );
        t.join().unwrap();
        let child = HostedChild {
            pid,
            start: None,
            after: 0,
            exits: exits.clone(),
        };
        assert_eq!(child.try_wait().map(|s| s.code()), Some(Some(0)));
    }

    /// The confinement check stays: a pid that is not the host's child is refused, and so is
    /// one whose only exit report came before the spawn's reply (a reused pid); a reused pid's
    /// earlier status is never taken as the new process's.
    #[test]
    fn a_pid_that_is_not_the_hosts_child_is_refused() {
        let exits = Exits::default();
        let me = std::process::id() as i32;
        // SAFETY: plain call.
        let parent = unsafe { libc::getppid() }; // alive, not our child
        let t = Instant::now();
        assert_eq!(
            hosted_child_verified(&exits, me, parent, 0, Duration::from_millis(200)),
            None
        );
        assert!(t.elapsed() >= Duration::from_millis(200));
        report(&exits, parent, 0); // report 1
        assert_eq!(
            hosted_child_verified(&exits, me, parent, 1, Duration::from_millis(50)),
            None
        );
        let stale = HostedChild {
            pid: parent,
            start: None,
            after: 1,
            exits: Arc::new(Exits::default()),
        };
        stale
            .exits
            .map
            .lock()
            .unwrap()
            .by_pid
            .insert(parent, (0, 1));
        stale.exits.map.lock().unwrap().seq = 1;
        assert!(
            stale.try_wait().is_none(),
            "an earlier report is not its status"
        );
        report(&stale.exits, parent, 9 << 8);
        assert_eq!(stale.try_wait().map(|s| s.code()), Some(Some(9)));
        // a closed stream ends the wait at once
        exits.closed.store(true, Ordering::SeqCst);
        let t = Instant::now();
        assert_eq!(
            hosted_child_verified(&exits, me, parent, 1, Duration::from_secs(5)),
            None
        );
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    /// Security review of 7279e219 (HIGH): a host that answers a spawn with a live victim's pid
    /// and then fakes its exit report gets the pid accepted (it is gone, by the host's word),
    /// but with no start time: the runtime's group kill (`kill_group_if_ours`) never signals
    /// it. A kernel-confirmed child of the host carries the start time of the same snapshot.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "plain test children; nothing confined"
    )]
    fn a_pid_the_host_vouches_for_by_a_fake_exit_report_is_never_signalled() {
        use std::os::unix::process::CommandExt;
        let (ours, theirs) = UnixStream::pair().unwrap();
        // the "host" process: only its pid matters (the kernel parent check)
        let fake = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        // the victim: a group leader the host did not start
        let mut victim = std::process::Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let vpid = victim.id() as i32;
        let host = std::thread::spawn(move || {
            let mut r = FrameReader::new(theirs.as_raw_fd());
            let req = r.next().unwrap().unwrap();
            assert!(req["program"].is_string());
            r.fds.clear();
            send_frame(&theirs, &json!({ "pid": vpid }), &[]).unwrap();
            send_frame(&theirs, &json!({ "exit": vpid, "status": 0 }), &[]).unwrap();
            theirs // kept open until joined
        });
        let pid = fake.id() as i32;
        let eh = EnvHost::connect(
            Confined::from_child(fake),
            pid,
            ours,
            PathBuf::from("/"),
            PathBuf::from("/nonexistent"),
        )
        .unwrap();
        let null = std::fs::File::open("/dev/null").unwrap();
        let fd = null.as_raw_fd();
        let cmd = HostCmd {
            program: "/bin/true".into(),
            args: vec![],
            env: vec![],
            cwd: "/".into(),
        };
        let child = eh
            .spawn(&cmd, [fd, fd, fd])
            .expect("accepted on the report");
        let _theirs = host.join().unwrap();
        assert_eq!(child.id() as i32, vpid);
        assert_eq!(child.leader_start(), None, "no start time: never signalled");
        // the old path recorded the victim's real start time, which passes the kill's check
        assert!(crate::run::process_start(vpid).is_some());
        assert_eq!(
            child.wait_timeout(Duration::from_secs(5)).map(|s| s.code()),
            Some(Some(0))
        );
        assert!(!crate::run::kill_group_if_ours(vpid, child.leader_start()));
        std::thread::sleep(Duration::from_millis(50));
        assert!(
            victim.try_wait().unwrap().is_none(),
            "the victim was signalled"
        );
        let _ = victim.kill();
        let _ = victim.wait();
        drop(eh); // kills and reaps the fake host
    }

    /// A kernel-confirmed child of the host is accepted with the start time of the same
    /// snapshot as the parent check.
    #[test]
    #[allow(
        clippy::disallowed_methods,
        reason = "a plain test child; nothing confined"
    )]
    fn a_live_child_of_the_host_carries_its_start_time() {
        let mut c = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = c.id() as i32;
        let me = std::process::id() as i32;
        let got = hosted_child_verified(&Exits::default(), me, pid, 0, Duration::ZERO);
        let start = crate::run::process_start(pid).unwrap();
        assert_eq!(got, Some(Verified::Child { start }));
        let _ = c.kill();
        let _ = c.wait();
    }

    #[test]
    fn frames_carry_json_and_descriptors() {
        let (a, b) = UnixStream::pair().unwrap();
        let (r, w) = UnixStream::pair().unwrap();
        // Larger than the socket buffer: sent from a thread while this one reads.
        let sender = std::thread::spawn(move || {
            let big = "x".repeat(100_000);
            send_frame(&a, &json!({"n": 1, "big": big}), &[w.as_raw_fd()]).unwrap();
            send_frame(&a, &json!({"n": 2}), &[]).unwrap();
        });
        let mut fr = FrameReader::new(b.as_raw_fd());
        let one = fr.next().unwrap().unwrap();
        assert_eq!(
            (one["n"].as_i64(), one["big"].as_str().map(str::len)),
            (Some(1), Some(100_000))
        );
        assert_eq!(fr.fds.len(), 1);
        // The passed descriptor is the write end of our pair: what goes in comes out.
        let mut wr = std::fs::File::from(fr.fds.pop().unwrap());
        wr.write_all(b"through").unwrap();
        drop(wr);
        assert_eq!(read_all(&r), "through");
        assert_eq!(fr.next().unwrap().unwrap()["n"], 2);
        assert!(fr.next().unwrap().is_none());
        sender.join().unwrap();
    }

    #[test]
    fn oversized_frames_are_refused() {
        let (a, b) = UnixStream::pair().unwrap();
        let mut w = &a;
        w.write_all(&((MAX_FRAME as u32) + 1).to_le_bytes())
            .unwrap();
        let mut fr = FrameReader::new(b.as_raw_fd());
        assert!(fr.next().is_err());
    }

    /// TP1: one copy path for every build (a stable privacy subject), replaced in place by a
    /// rebuild or after another build's controller replaced it, never rewritten when current;
    /// the per-build copies of before go once unused for a day.
    #[test]
    fn the_host_copy_has_one_path_and_follows_the_build() {
        use std::os::unix::fs::MetadataExt;
        let root = std::env::temp_dir().join(format!("vmm-hostcp-{}", crate::env::new_id()));
        std::fs::create_dir_all(&root).unwrap();
        let exe = root.join("bin");
        std::fs::write(&exe, b"one").unwrap();
        let home = root.join("home");
        let libexec = home.join("libexec");
        std::fs::create_dir_all(&libexec).unwrap();
        let (stale, recent) = (libexec.join("envhost-0123"), libexec.join("envhost-4567"));
        for f in [&stale, &recent] {
            std::fs::write(f, b"old build").unwrap();
        }
        let f = std::fs::File::options().write(true).open(&stale).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 24 * 3600))
            .unwrap();
        drop(f);
        let c1 = install_copy(&home, &exe).unwrap();
        assert_eq!(c1, libexec.join(HOST_COPY));
        assert_eq!(std::fs::read(&c1).unwrap(), b"one");
        assert!(
            !stale.exists() && recent.exists(),
            "old per-build copies go by age"
        );
        let ino = std::fs::metadata(&c1).unwrap().ino();
        assert_eq!(install_copy(&home, &exe).unwrap(), c1);
        assert_eq!(
            std::fs::metadata(&c1).unwrap().ino(),
            ino,
            "a current copy is kept"
        );
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&exe, b"two!").unwrap();
        assert_eq!(
            install_copy(&home, &exe).unwrap(),
            c1,
            "same path for a rebuild"
        );
        assert_eq!(std::fs::read(&c1).unwrap(), b"two!");
        // another build's controller renamed its copy over ours
        let other = libexec.join("other");
        std::fs::write(&other, b"other build").unwrap();
        std::fs::rename(&other, &c1).unwrap();
        assert!(!copy_matches(&c1, &source_key(&exe).unwrap()));
        install_copy(&home, &exe).unwrap();
        assert_eq!(std::fs::read(&c1).unwrap(), b"two!");
        let _ = std::fs::remove_dir_all(root);
    }
}
