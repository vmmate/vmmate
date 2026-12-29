//! The loopback relay (RFC 8252 §7.3 redirects) and the environment's server directory as the
//! broker sees it ([`Guest`]).
//!
//! A launcher that signs in through the browser listens on 127.0.0.1:P inside its environment,
//! which is the AF_UNIX socket `<server dir>/lo/t4-P` of the environment's loopback namespace
//! (no IP at all). When the broker opened a URL of that launcher naming P, [`start`] binds the
//! Mac's 127.0.0.1:P (and [::1]:P for `localhost`) and relays each browser connection to a fresh
//! connection to the guest's socket, for at most [`Limits::deadline`] and
//! [`Limits::max_conns`] connections, until the guest answered one non-preflight request with
//! `HTTP/`, or its socket is gone.
//!
//! The server directory is the guest's to write: `lo`, the socket names and `lock` may be links
//! to another environment's or to any socket of the user. So the directory is used only through a
//! descriptor the broker opened at start ([`Guest::open`]), `lo` and `lock` are opened without
//! following links, and every connection must reach a socket whose peer process runs the
//! engine's wineserver executable with this server directory as its working directory
//! ([`Guest::is_wineserver`]): the wineserver creates every namespace socket. A socket of any other
//! process, another environment's wineserver included, is refused (fail closed when the peer
//! cannot be read). The sandbox profile also denies removing or renaming `lock`, `lo` and the
//! broker's name. Mac TCP listeners are made without
//! SO_REUSEADDR, so a port another Mac process holds (on 127.0.0.1 or the wildcard) is never shared.

use std::ffi::CString;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, Shutdown, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::netns::{LO_DIR, tcp_name};
use crate::policy::Loopback;

/// The wineserver's lock file in its directory.
pub const LOCK_NAME: &str = "lock";

fn last_err() -> io::Error {
    io::Error::last_os_error()
}

fn cname(name: &str) -> io::Result<CString> {
    if name.is_empty() || name.contains('/') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    CString::new(name).map_err(|_| io::ErrorKind::InvalidInput.into())
}

/// openat(2) that returns an owned descriptor.
fn open_at(dir: RawFd, name: &str, flags: libc::c_int) -> io::Result<OwnedFd> {
    let c = cname(name)?;
    // SAFETY: c is a valid C string; openat has no other preconditions.
    let fd = unsafe { libc::openat(dir, c.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(last_err());
    }
    // SAFETY: fd was just returned by openat and is owned by nobody else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// lstat of `name` in `dir` (fstatat without following a link).
fn lstat_at(dir: RawFd, name: &str) -> io::Result<libc::stat> {
    let c = cname(name)?;
    // SAFETY: an all-zero stat is a valid value; fstatat fills it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid C string and st a valid out pointer.
    if unsafe { libc::fstatat(dir, c.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0 {
        return Err(last_err());
    }
    Ok(st)
}

fn is_type(st: &libc::stat, t: libc::mode_t) -> bool {
    st.st_mode & libc::S_IFMT == t
}

/// A Unix socket address for `name`, relative to the directory the call resolves it in.
fn unix_addr(name: &str) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    // SAFETY: an all-zero sockaddr_un is a valid value.
    let mut a: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    a.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let b = name.as_bytes();
    if b.len() >= a.sun_path.len() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for (d, s) in a.sun_path.iter_mut().zip(b) {
        *d = *s as libc::c_char;
    }
    let len = std::mem::size_of::<libc::sa_family_t>() + b.len() + 1;
    #[cfg(target_os = "macos")]
    {
        a.sun_len = len as u8 + 1;
    }
    Ok((a, len as libc::socklen_t))
}

fn new_socket(domain: libc::c_int) -> io::Result<OwnedFd> {
    // Linux creates the socket close-on-exec atomically: between a plain socket() and the fcntl
    // below, a fork on another thread hands the descriptor to a child that keeps it past its exec
    // (a leaked listener held the relay's port, so the next start on it was Busy; seen as the
    // urlbroker flake in pregate). macOS has no SOCK_CLOEXEC and keeps that window; the broker's
    // only spawn there passes on no descriptor (VMMate's urlbroker run_quiet, CLOEXEC_DEFAULT).
    #[cfg(target_os = "linux")]
    let ty = libc::SOCK_STREAM | libc::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let ty = libc::SOCK_STREAM;
    // SAFETY: socket has no preconditions.
    let fd = unsafe { libc::socket(domain, ty, 0) };
    if fd < 0 {
        return Err(last_err());
    }
    // SAFETY: fd was just returned by socket and is owned by nobody else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: F_SETFD on a descriptor we own.
    if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
        return Err(last_err());
    }
    Ok(fd)
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// Set the calling thread's own working directory to `fd` (-1: back to the process's).
    /// libSystem exports it since macOS 10.5 (Chromium and WebKit use it); connectat/bindat are
    /// not in the SDK or libSystem.
    fn pthread_fchdir_np(fd: libc::c_int) -> libc::c_int;
}

/// connect or bind `sock` to `name` in the directory `dir`: on macOS a short-lived thread
/// moves its own working directory to `dir` (pthread_fchdir_np) and uses the relative name,
/// so no path is resolved again and no other thread's directory changes; elsewhere (Linux
/// tests) the directory's /proc/self/fd path.
fn at_dir(dir: RawFd, sock: RawFd, name: &str, bind: bool) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        cname(name)?;
        let (a, len) = unix_addr(name)?;
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .name("url-broker-at".into())
                .spawn_scoped(s, || {
                    // SAFETY: dir is an open directory descriptor; this thread's directory only.
                    if unsafe { pthread_fchdir_np(dir) } != 0 {
                        return Err(last_err());
                    }
                    let p = (&raw const a).cast::<libc::sockaddr>();
                    // SAFETY: a is a valid sockaddr_un of length len; sock is an open descriptor.
                    let r = unsafe {
                        if bind {
                            libc::bind(sock, p, len)
                        } else {
                            libc::connect(sock, p, len)
                        }
                    };
                    let e = (r != 0).then(last_err);
                    // SAFETY: back to the process's directory (the thread ends right after anyway).
                    unsafe { pthread_fchdir_np(-1) };
                    e.map_or(Ok(()), Err)
                })?
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("socket thread panicked")))
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        cname(name)?;
        let path = format!("/proc/self/fd/{dir}/{name}");
        let (a, len) = unix_addr(&path)?;
        let p = (&raw const a).cast::<libc::sockaddr>();
        // SAFETY: a is a valid sockaddr_un of length len; sock is an open descriptor.
        let r = unsafe {
            if bind {
                libc::bind(sock, p, len)
            } else {
                libc::connect(sock, p, len)
            }
        };
        if r != 0 {
            return Err(last_err());
        }
        Ok(())
    }
}

/// The process at the other end of a connected Unix socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    pub pid: libc::pid_t,
    /// macOS: the peer's audit token (LOCAL_PEERTOKEN). It names the pid's version as well
    /// (`val[7]`, p_idversion), so a pid the kernel has since given to another process no longer
    /// matches it ([`same_process`]). None on Linux (SO_PEERCRED; the tests' platform).
    token: Option<[u32; 8]>,
}

/// The peer of a connected Unix socket: LOCAL_PEERTOKEN (macOS), SO_PEERCRED (Linux).
pub fn peer(s: &UnixStream) -> io::Result<Peer> {
    #[cfg(target_os = "macos")]
    {
        const SOL_LOCAL: libc::c_int = 0;
        const LOCAL_PEERTOKEN: libc::c_int = 0x006;
        let mut t = [0u32; 8];
        let mut len = std::mem::size_of_val(&t) as libc::socklen_t;
        // SAFETY: t and len are valid out pointers of the sizes passed.
        let r = unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                SOL_LOCAL,
                LOCAL_PEERTOKEN,
                t.as_mut_ptr().cast(),
                &mut len,
            )
        };
        if r != 0 {
            return Err(last_err());
        }
        if len as usize != std::mem::size_of_val(&t) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        // audit_token_to_pid: val[5]
        Ok(Peer {
            pid: t[5] as libc::pid_t,
            token: Some(t),
        })
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: an all-zero ucred is a valid value.
        let mut c: libc::ucred = unsafe { std::mem::zeroed() };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: c and len are valid out pointers of the sizes passed.
        let r = unsafe {
            libc::getsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&raw mut c).cast(),
                &mut len,
            )
        };
        if r != 0 {
            return Err(last_err());
        }
        Ok(Peer {
            pid: c.pid,
            token: None,
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = s;
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// libproc (libSystem, macOS 11+): the executable path of the process the audit token names,
    /// failing (ESRCH) when the token's pid now belongs to another process (pidversion differs).
    fn proc_pidpath_audittoken(
        token: *mut [u32; 8],
        buf: *mut libc::c_void,
        size: u32,
    ) -> libc::c_int;
}

/// The executable path of `p` as long as its pid still names that process (the audit token's
/// pidversion); None without a token.
#[cfg(target_os = "macos")]
fn peer_exe_path(p: &Peer) -> Option<Vec<u8>> {
    let mut t = p.token?;
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: t is a valid audit token and buf writable for the size passed.
    let n = unsafe { proc_pidpath_audittoken(&mut t, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(buf)
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    /// libSystem (sys/codesign.h): code signing operations on the process the audit token names,
    /// failing when its pid now belongs to another process.
    fn csops_audittoken(
        pid: libc::pid_t,
        ops: libc::c_uint,
        useraddr: *mut libc::c_void,
        usersize: libc::size_t,
        token: *mut [u32; 8],
    ) -> libc::c_int;
}

/// The cdhash of the code `p` runs, as the kernel validated it (CS_OPS_CDHASH), while its pid
/// still names that process; None without a token or signature.
#[cfg(target_os = "macos")]
pub(crate) fn peer_cdhash(p: &Peer) -> Option<[u8; crate::cdhash::CDHASH_LEN]> {
    const CS_OPS_CDHASH: libc::c_uint = 5;
    let mut t = p.token?;
    let mut h = [0u8; crate::cdhash::CDHASH_LEN];
    // SAFETY: h is writable for the size passed and t a valid audit token.
    let r =
        unsafe { csops_audittoken(p.pid, CS_OPS_CDHASH, h.as_mut_ptr().cast(), h.len(), &mut t) };
    (r == 0).then_some(h)
}

/// The kernel's code signing status of `p` (CS_OPS_STATUS: [`crate::cdhash::CS_VALID`] and the
/// other sys/codesign.h bits) while its pid still names that process; None without a token.
#[cfg(target_os = "macos")]
pub(crate) fn peer_cs_status(p: &Peer) -> Option<u32> {
    const CS_OPS_STATUS: libc::c_uint = 0;
    let mut t = p.token?;
    let mut s = 0u32;
    // SAFETY: s is writable for the size passed and t a valid audit token.
    let r = unsafe {
        csops_audittoken(
            p.pid,
            CS_OPS_STATUS,
            (&raw mut s).cast(),
            std::mem::size_of::<u32>(),
            &mut t,
        )
    };
    (r == 0).then_some(s)
}

/// The strong pin's status (block U4): the cdhash names the main
/// executable only, so the process must also be valid, under the hardened runtime (dyld ignored
/// DYLD_INSERT_LIBRARIES, so the code that runs is the code pinned) and never debugged.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn strong_status(s: u32) -> bool {
    use crate::cdhash::{CS_DEBUGGED, CS_RUNTIME, CS_VALID};
    s & (CS_VALID | CS_RUNTIME) == CS_VALID | CS_RUNTIME && s & CS_DEBUGGED == 0
}

/// True while `p`'s pid still names the process the socket reported (see [`Peer::token`]).
fn same_process(p: &Peer) -> bool {
    #[cfg(target_os = "macos")]
    {
        peer_exe_path(p).is_some()
    }
    #[cfg(not(target_os = "macos"))]
    {
        p.pid > 0
    }
}

/// (device, inode) of a stat (the device as 32 bits, as macOS's proc_pidinfo reports it).
#[allow(
    clippy::unnecessary_cast,
    reason = "dev_t and ino_t differ by platform"
)]
fn file_id(st: &libc::stat) -> (u64, u64) {
    (st.st_dev as u32 as u64, st.st_ino as u64)
}

/// (device, inode) of the file at `path`, following links.
fn path_id(path: &Path) -> io::Result<(u64, u64)> {
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: an all-zero stat is a valid value; stat fills it.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: c is a valid C string and st a valid out pointer.
    if unsafe { libc::stat(c.as_ptr(), &mut st) } != 0 {
        return Err(last_err());
    }
    Ok(file_id(&st))
}

/// What process `p` is: the (device, inode) of its executable and of its working directory.
/// macOS: the executable through its audit token (proc_pidpath_audittoken, so a reused pid
/// fails), the working directory through PROC_PIDVNODEPATHINFO (no task port needed for a
/// process of the same user); the caller checks [`same_process`] after it. Linux: /proc. None
/// when either cannot be read.
fn process_id(p: &Peer) -> Option<((u64, u64), (u64, u64))> {
    #[cfg(target_os = "macos")]
    {
        // the executable's own vnode path: not followed if a link is there now
        let c = CString::new(peer_exe_path(p)?).ok()?;
        // SAFETY: an all-zero stat is a valid value; lstat fills it.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: c is a valid C string and st a valid out pointer.
        if unsafe { libc::lstat(c.as_ptr(), &mut st) } != 0 || !is_type(&st, libc::S_IFREG) {
            return None;
        }
        let exe = file_id(&st);
        // SAFETY: an all-zero proc_vnodepathinfo is a valid value.
        let mut vi: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        // SAFETY: vi is writable for the size passed.
        let r = unsafe {
            libc::proc_pidinfo(
                p.pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&raw mut vi).cast(),
                size,
            )
        };
        if r != size {
            return None;
        }
        let st = &vi.pvi_cdir.vip_vi.vi_stat;
        Some((exe, (st.vst_dev as u64, st.vst_ino)))
    }
    #[cfg(target_os = "linux")]
    {
        let exe = path_id(Path::new(&format!("/proc/{}/exe", p.pid))).ok()?;
        let cwd = path_id(Path::new(&format!("/proc/{}/cwd", p.pid))).ok()?;
        Some((exe, cwd))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = p;
        None
    }
}

/// The identity check of [`Guest::is_wineserver`] with the process table behind closures (the
/// tests' seam): `read` the peer's (executable, working directory), then confirm the pid still
/// names the same process (`same`), so a pid reused between the socket's report and the reads
/// is refused at once; a mismatch alone is read again `tries` times, `pause` apart.
fn identity_holds(
    want: ((u64, u64), (u64, u64)),
    mut read: impl FnMut() -> Option<((u64, u64), (u64, u64))>,
    mut same: impl FnMut() -> bool,
    tries: u32,
    pause: Duration,
) -> bool {
    for i in 0..tries {
        let id = read();
        if !same() {
            return false;
        }
        if id == Some(want) {
            return true;
        }
        if i + 1 < tries {
            std::thread::sleep(pause);
        }
    }
    false
}

/// The environment's wineserver directory, held open from the broker's start (the controller
/// made it; the sandbox profile denies removing it, its `lock` and `lo`).
pub struct Guest {
    server: OwnedFd,
    /// (device, inode) of the server directory.
    server_id: (u64, u64),
    /// (device, inode) of the engine's wineserver executable ([`Guest::expecting_server`]);
    /// None: every connection is refused.
    server_exe: Option<(u64, u64)>,
    /// macOS: every cdhash of that executable ([`crate::cdhash::file_cdhashes`]); the peer's code
    /// must have one of them (a hard link put at the path of another running
    /// binary passes the inode check) and a [`strong_status`]. Empty: every
    /// connection is refused.
    #[cfg(target_os = "macos")]
    server_cdhash: Vec<[u8; crate::cdhash::CDHASH_LEN]>,
}

impl Guest {
    pub fn open(server_dir: &Path) -> io::Result<Self> {
        let c = CString::new(server_dir.as_os_str().as_bytes())
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: c is a valid C string.
        let fd = unsafe { libc::open(c.as_ptr(), flags) };
        if fd < 0 {
            return Err(last_err());
        }
        // SAFETY: fd was just returned by open and is owned by nobody else.
        let server = unsafe { OwnedFd::from_raw_fd(fd) };
        // SAFETY: an all-zero stat is a valid value; fstat fills it.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: server is open and st a valid out pointer.
        if unsafe { libc::fstat(server.as_raw_fd(), &mut st) } != 0 {
            return Err(last_err());
        }
        Ok(Guest {
            server,
            server_id: file_id(&st),
            server_exe: None,
            #[cfg(target_os = "macos")]
            server_cdhash: Vec::new(),
        })
    }

    /// Pin the peer of every connection to the engine's wineserver executable at `exe` (the
    /// controller's engine install, which no guest writes).
    pub fn expecting_server(mut self, exe: &Path) -> io::Result<Self> {
        self.server_exe = Some(path_id(exe)?);
        #[cfg(target_os = "macos")]
        {
            let cds = crate::cdhash::file_cdhashes(exe)?;
            if cds.is_empty() {
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "vmmate URL broker: {} has no code signature: every relay is refused",
                    exe.display()
                );
            } else if cds.iter().any(|(_, f)| f & crate::cdhash::CS_RUNTIME == 0) {
                // the kernel's status then never has CS_RUNTIME: the strong pin refuses it
                // so a dev engine is signed --options runtime too
                use std::io::Write as _;
                let _ = writeln!(
                    std::io::stderr(),
                    "vmmate URL broker: pin_weak: {} is not signed with the hardened runtime (codesign --options runtime): every relay is refused",
                    exe.display()
                );
            }
            self.server_cdhash = cds.into_iter().map(|(h, _)| h).collect();
        }
        Ok(self)
    }

    /// Whether `pid` is this environment's wineserver: it runs the engine's wineserver
    /// executable and its working directory is this server directory (wineserver changes into it
    /// at start and stays). Nothing a guest can write decides it, unlike the `lock` file
    /// (a guest deleted it).
    pub fn is_wineserver(&self, p: &Peer) -> bool {
        let Some(exe) = self.server_exe else {
            return false;
        };
        if p.pid <= 0 {
            return false;
        }
        // Wine's registry flush moves the server into the prefix for a moment (fchdir to the
        // config dir and back): a mismatch is read again for up to 500 ms;
        // a pid that no longer names the socket's process is refused at once (pid reuse)
        if !identity_holds(
            (exe, self.server_id),
            || process_id(p),
            || same_process(p),
            10,
            Duration::from_millis(50),
        ) {
            return false;
        }
        // macOS: the inode check is the first filter; the code the kernel runs decides (L3), and
        // only while no library was injected into it and no debugger changed it (LOW-1).
        // Linux: /proc/<pid>/exe is the running image's own inode, never the path's.
        #[cfg(target_os = "macos")]
        {
            peer_cdhash(p).is_some_and(|h| self.server_cdhash.contains(&h))
                && peer_cs_status(p).is_some_and(strong_status)
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }

    /// The namespace directory, never through a link; made 0700 when `create` and missing.
    fn lo(&self, create: bool) -> io::Result<OwnedFd> {
        if create {
            let c = cname(LO_DIR)?;
            // SAFETY: c is a valid C string.
            if unsafe { libc::mkdirat(self.server.as_raw_fd(), c.as_ptr(), 0o700) } != 0 {
                let e = last_err();
                if e.kind() != io::ErrorKind::AlreadyExists {
                    return Err(e);
                }
            }
        }
        open_at(
            self.server.as_raw_fd(),
            LO_DIR,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW,
        )
    }

    /// The pid holding the wineserver's lock (only to tell whether the environment still runs,
    /// never to trust a peer): `lock` opened without following a link and without
    /// blocking (a FIFO), a regular file, and a lock held on it (F_GETLK). None otherwise.
    pub fn lock_holder(&self) -> Option<libc::pid_t> {
        let fd = open_at(
            self.server.as_raw_fd(),
            LOCK_NAME,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        )
        .ok()?;
        // SAFETY: an all-zero stat is a valid value; fstat fills it.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: fd is open and st a valid out pointer.
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut st) } != 0 || !is_type(&st, libc::S_IFREG) {
            return None;
        }
        // SAFETY: an all-zero flock is a valid value.
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = libc::F_WRLCK as _;
        fl.l_whence = libc::SEEK_SET as _;
        // SAFETY: F_GETLK with a valid flock on an open descriptor.
        if unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETLK, &mut fl) } != 0 {
            return None;
        }
        (fl.l_type != libc::F_UNLCK as _ && fl.l_pid > 0).then_some(fl.l_pid)
    }

    /// The (device, inode) of namespace socket `name` when it is a socket (not a link).
    pub fn socket_id(&self, name: &str) -> Option<(u64, u64)> {
        let lo = self.lo(false).ok()?;
        let st = lstat_at(lo.as_raw_fd(), name).ok()?;
        #[allow(
            clippy::unnecessary_cast,
            reason = "dev_t and ino_t differ by platform"
        )]
        is_type(&st, libc::S_IFSOCK).then_some((st.st_dev as u64, st.st_ino as u64))
    }

    /// Connect to namespace socket `name` and check that its peer is the environment's wineserver
    /// ([`Guest::is_wineserver`]; PermissionDenied otherwise).
    pub fn connect(&self, name: &str) -> io::Result<UnixStream> {
        let lo = self.lo(false)?;
        if !is_type(&lstat_at(lo.as_raw_fd(), name)?, libc::S_IFSOCK) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let fd = new_socket(libc::AF_UNIX)?;
        at_dir(lo.as_raw_fd(), fd.as_raw_fd(), name, false)?;
        let s = UnixStream::from(fd);
        if self.is_wineserver(&peer(&s)?) {
            Ok(s)
        } else {
            Err(io::ErrorKind::PermissionDenied.into())
        }
    }

    /// Bind the broker's own namespace socket `name`, 0600 from creation (umask 077 around the
    /// bind; the process's umask, so only the broker process calls this). A name already there
    /// (a stale broker's, or a squatter's) is removed first.
    pub fn bind(&self, name: &str) -> io::Result<UnixListener> {
        let lo = self.lo(true)?;
        let c = cname(name)?;
        // SAFETY: c is a valid C string; unlinkat removes a name, never follows a link.
        unsafe { libc::unlinkat(lo.as_raw_fd(), c.as_ptr(), 0) };
        let fd = new_socket(libc::AF_UNIX)?;
        // SAFETY: umask only changes this process's file-creation mask.
        let old = unsafe { libc::umask(0o077) };
        let r = at_dir(lo.as_raw_fd(), fd.as_raw_fd(), name, true);
        // SAFETY: as above, restoring it.
        unsafe { libc::umask(old) };
        r?;
        // SAFETY: listen on a bound socket we own.
        if unsafe { libc::listen(fd.as_raw_fd(), 16) } != 0 {
            return Err(last_err());
        }
        Ok(UnixListener::from(fd))
    }
}

/// A TCP listener on the Mac's loopback, without SO_REUSEADDR (std sets it, and on macOS it lets
/// a bind to 127.0.0.1:P share a port another process holds on the wildcard address).
fn listen_loopback(port: u16, v6: bool) -> io::Result<TcpListener> {
    let fd = new_socket(if v6 { libc::AF_INET6 } else { libc::AF_INET })?;
    let r = if v6 {
        let on: libc::c_int = 1;
        // SAFETY: a valid int option on a socket we own.
        unsafe {
            libc::setsockopt(
                fd.as_raw_fd(),
                libc::IPPROTO_IPV6,
                libc::IPV6_V6ONLY,
                (&raw const on).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        // SAFETY: an all-zero sockaddr_in6 is a valid value.
        let mut a: libc::sockaddr_in6 = unsafe { std::mem::zeroed() };
        a.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        a.sin6_port = port.to_be();
        a.sin6_addr.s6_addr = Ipv6Addr::LOCALHOST.octets();
        #[cfg(target_os = "macos")]
        {
            a.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
        }
        // SAFETY: a is a valid sockaddr_in6 of the size passed.
        unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&raw const a).cast(),
                std::mem::size_of::<libc::sockaddr_in6>() as libc::socklen_t,
            )
        }
    } else {
        // SAFETY: an all-zero sockaddr_in is a valid value.
        let mut a: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        a.sin_family = libc::AF_INET as libc::sa_family_t;
        a.sin_port = port.to_be();
        a.sin_addr.s_addr = u32::from(Ipv4Addr::LOCALHOST).to_be();
        #[cfg(target_os = "macos")]
        {
            a.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
        }
        // SAFETY: a is a valid sockaddr_in of the size passed.
        unsafe {
            libc::bind(
                fd.as_raw_fd(),
                (&raw const a).cast(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        }
    };
    if r != 0 {
        return Err(last_err());
    }
    // SAFETY: listen on a bound socket we own.
    if unsafe { libc::listen(fd.as_raw_fd(), 16) } != 0 {
        return Err(last_err());
    }
    let l = TcpListener::from(fd);
    l.set_nonblocking(true)?;
    Ok(l)
}

/// A relay's limits.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// How long the Mac port stays bound at most.
    pub deadline: Duration,
    /// A connection with no bytes either way for this long is closed.
    pub idle: Duration,
    /// Browser connections relayed at most (a TLS attempt on localbattle.net, the http fallback,
    /// CORS preflights); connections refused at admission do not count.
    pub max_conns: usize,
    /// The launcher's callback path prefixes: a browser request reaches the guest only for one of
    /// them (or as a TLS handshake for one of `tls_hosts`).
    pub paths: &'static [&'static str],
    /// The launcher's loopback names (Battle.net's localbattle.net): a TLS connection reaches the
    /// guest only when its ClientHello names one of them ([`crate::tls`]); empty: no TLS.
    pub tls_hosts: &'static [&'static str],
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            deadline: Duration::from_secs(600),
            idle: Duration::from_secs(30),
            max_conns: 16,
            paths: &[],
            tls_hosts: &[],
        }
    }
}

/// How a relay ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The guest answered a request with `HTTP/` and closed: the sign-in reached it.
    Answered,
    Expired,
    /// The guest's socket is gone or refuses connections (the launcher stopped listening).
    GuestGone,
    /// [`Limits::max_conns`] reached.
    Capped,
    /// A connection reached a socket whose peer is not the environment's wineserver.
    Refused,
    Stopped,
}

impl Outcome {
    pub fn code(self) -> &'static str {
        match self {
            Outcome::Answered => "answered",
            Outcome::Expired => "expired",
            Outcome::GuestGone => "guest_gone",
            Outcome::Capped => "capped",
            Outcome::Refused => "refused",
            Outcome::Stopped => "stopped",
        }
    }
}

/// Why a relay did not start.
#[derive(Debug)]
pub enum StartError {
    /// No guest socket (a socket, not a link) for the port.
    NoGuest,
    /// The Mac's port is taken.
    Busy,
    Io(io::Error),
}

impl StartError {
    pub fn code(&self) -> &'static str {
        match self {
            StartError::NoGuest => "no_guest",
            StartError::Busy => "busy",
            StartError::Io(_) => "io",
        }
    }
}

/// A running relay.
pub struct Relay {
    pub port: u16,
    /// Browser connections that passed admission and were relayed so far (LS4: a sign-in that
    /// ends with none never reached the launcher).
    pub relayed: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: JoinHandle<Outcome>,
}

impl Relay {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
    pub fn is_finished(&self) -> bool {
        self.handle.is_finished()
    }
    pub fn join(self) -> Outcome {
        self.handle.join().unwrap_or(Outcome::Stopped)
    }
}

const ENDED_NO: u8 = 0;
const ENDED_ANSWERED: u8 = 1;
const ENDED_REFUSED: u8 = 2;
const ENDED_GONE: u8 = 3;

/// A relay's listeners, whose listen ends on every way out of [`start`] and [`serve`]
/// (a return, a failed thread spawn, an unwind). The relay's own close is not enough: a child
/// another thread has just forked holds a copy of every descriptor until its exec closes the
/// close-on-exec ones, and while it does the port still accepts connections (the urlbroker
/// flake in pregate, FLK2). shutdown ends the listen for every copy on Linux, where a late
/// connect is then refused and one in the backlog reset; the port stays bound until the copy
/// is closed. On macOS shutdown of a listener fails with ENOTCONN and the close ends it.
struct Listeners(Vec<TcpListener>);

impl Drop for Listeners {
    fn drop(&mut self) {
        for l in &self.0 {
            // SAFETY: shutdown on a socket we own; the result is not needed.
            unsafe { libc::shutdown(l.as_raw_fd(), libc::SHUT_RDWR) };
        }
    }
}

/// Start relaying the Mac's loopback port `lb.port` to the guest's namespace socket for it.
pub fn start(guest: Arc<Guest>, lb: Loopback, limits: Limits) -> Result<Relay, StartError> {
    let name = [(lb.v4, false), (lb.v6, true)]
        .into_iter()
        .filter(|&(want, _)| want)
        .map(|(_, v6)| tcp_name(lb.port, v6))
        .find(|n| guest.socket_id(n).is_some())
        .ok_or(StartError::NoGuest)?;
    let mut listeners = Listeners(Vec::new());
    for (want, v6) in [(lb.v4, false), (lb.v6, true)] {
        if !want {
            continue;
        }
        match listen_loopback(lb.port, v6) {
            Ok(l) => listeners.0.push(l),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => return Err(StartError::Busy),
            // no IPv6 on this Mac: the IPv4 listener serves alone
            Err(_) if v6 && !listeners.0.is_empty() => {}
            Err(e) => return Err(StartError::Io(e)),
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    let stop2 = stop.clone();
    let relayed = Arc::new(AtomicUsize::new(0));
    let relayed2 = relayed.clone();
    let handle = std::thread::Builder::new()
        .name(format!("url-relay-{}", lb.port))
        .spawn(move || serve(&guest, &name, &listeners.0, limits, &stop2, &relayed2))
        .map_err(StartError::Io)?;
    Ok(Relay {
        port: lb.port,
        relayed,
        stop,
        handle,
    })
}

/// Browser connections whose first bytes are being checked at once ([`admitted`], up to 2 s
/// each); more wait in the listen backlog (an idle preconnect must not hold
/// up the callback behind it).
const MAX_ADMITTING: usize = 4;

fn serve(
    guest: &Arc<Guest>,
    name: &str,
    listeners: &[TcpListener],
    limits: Limits,
    stop: &AtomicBool,
    relayed: &AtomicUsize,
) -> Outcome {
    let t0 = Instant::now();
    let ended = Arc::new(AtomicU8::new(ENDED_NO));
    let admitting = Arc::new(AtomicUsize::new(0));
    let (admit_tx, admit_rx) = mpsc::channel::<TcpStream>();
    let mut conns = 0usize;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Outcome::Stopped;
        }
        match ended.load(Ordering::Relaxed) {
            ENDED_ANSWERED => return Outcome::Answered,
            ENDED_REFUSED => return Outcome::Refused,
            ENDED_GONE => return Outcome::GuestGone,
            _ => {}
        }
        if t0.elapsed() >= limits.deadline {
            return Outcome::Expired;
        }
        if guest.socket_id(name).is_none() {
            return Outcome::GuestGone;
        }
        // only connections that passed admission count towards max_conns
        while let Ok(b) = admit_rx.try_recv() {
            conns += 1;
            if conns > limits.max_conns {
                return Outcome::Capped;
            }
            match guest.connect(name) {
                Ok(g) => {
                    relayed.fetch_add(1, Ordering::AcqRel);
                    let ended = ended.clone();
                    let _ = std::thread::Builder::new()
                        .name("url-relay-conn".into())
                        .spawn(move || pump(b, g, limits.idle, &ended));
                }
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    return Outcome::Refused;
                }
                Err(_) => return Outcome::GuestGone,
            }
        }
        let mut accepted = false;
        for l in listeners {
            if admitting.load(Ordering::Acquire) >= MAX_ADMITTING {
                break;
            }
            let Ok((b, _)) = l.accept() else {
                continue;
            };
            accepted = true;
            admitting.fetch_add(1, Ordering::AcqRel);
            let (tx, count) = (admit_tx.clone(), admitting.clone());
            let checked = std::thread::Builder::new()
                .name("url-relay-admit".into())
                .spawn(move || {
                    if b.set_nonblocking(false).is_ok() && admitted(&b, &limits) {
                        let _ = tx.send(b);
                    }
                    count.fetch_sub(1, Ordering::AcqRel);
                });
            if checked.is_err() {
                admitting.fetch_sub(1, Ordering::AcqRel);
            }
        }
        if !accepted {
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

/// The browser's first bytes: a TLS ClientHello whose server name is one of the launcher's
/// `tls_hosts` (Battle.net's localbattle.net; block U4), or a GET, POST or OPTIONS request line
/// for one of its callback `paths`. Anything else never reaches the guest, so a guest-named port
/// cannot serve other pages (review 2026-11-05, M2) or terminate TLS for another site.
fn admitted(b: &TcpStream, limits: &Limits) -> bool {
    let wait = Duration::from_secs(2);
    let _ = b.set_read_timeout(Some(wait));
    let mut buf = [0u8; 512];
    let Ok(n) = b.peek(&mut buf) else {
        return false;
    };
    let head = &buf[..n];
    if head.first() == Some(&0x16) {
        return tls_admitted(b, limits.tls_hosts, wait);
    }
    let Some(sp) = head.iter().position(|&c| c == b' ') else {
        return false;
    };
    matches!(&head[..sp], b"GET" | b"POST" | b"OPTIONS")
        && limits
            .paths
            .iter()
            .any(|p| head[sp + 1..].starts_with(p.as_bytes()))
}

/// Whether the ClientHello in the first record on `b` (peeked, so the guest still gets it whole)
/// names one of `hosts`; the record must arrive within `wait`. A refusal is logged with its
/// reason, never with a name the browser sent.
fn tls_admitted(b: &TcpStream, hosts: &[&str], wait: Duration) -> bool {
    let start = Instant::now();
    let mut buf = vec![0u8; crate::tls::RECORD_HEADER + crate::tls::MAX_FRAGMENT];
    let verdict = loop {
        let Ok(n) = b.peek(&mut buf) else {
            break Err("tls_timeout");
        };
        let Some(len) = crate::tls::record_len(&buf[..n]) else {
            break Err(crate::tls::Refusal::Malformed.code());
        };
        if n >= len {
            break match crate::tls::server_name(&buf[..len]) {
                Ok(name) if hosts.iter().any(|h| h.eq_ignore_ascii_case(name)) => Ok(()),
                Ok(_) => Err("tls_other_name"),
                Err(r) => Err(r.code()),
            };
        }
        if start.elapsed() >= wait {
            break Err("tls_timeout");
        }
        // peek returns what has arrived; the rest of the record follows within a few ms
        std::thread::sleep(Duration::from_millis(5));
    };
    if let Err(why) = verdict {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr(),
            "vmmate URL broker: relay refused a TLS connection: {why}"
        );
    }
    verdict.is_ok()
}

/// Copy both ways until the guest closes (or `idle` passes); a guest answer that starts with
/// `HTTP/` to a request that is not a CORS preflight ends the relay.
fn pump(b: TcpStream, g: UnixStream, idle: Duration, ended: &AtomicU8) {
    let _ = b.set_read_timeout(Some(idle));
    let _ = g.set_read_timeout(Some(idle));
    let _ = b.set_write_timeout(Some(idle));
    let _ = g.set_write_timeout(Some(idle));
    let (Ok(b_w), Ok(g_w)) = (b.try_clone(), g.try_clone()) else {
        return;
    };
    let preflight = Arc::new(AtomicBool::new(false));
    let pf = preflight.clone();
    let up = std::thread::spawn(move || {
        let mut first = true;
        copy(&b, &g_w, |chunk| {
            if first {
                first = false;
                if chunk.starts_with(b"OPTIONS ") {
                    pf.store(true, Ordering::Relaxed);
                }
            }
        });
        let _ = g_w.shutdown(Shutdown::Write);
    });
    let mut head = Vec::with_capacity(5);
    copy(&g, &b_w, |chunk| {
        if head.len() < 5 {
            let n = (5 - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..n]);
        }
    });
    if head == b"HTTP/" && !preflight.load(Ordering::Relaxed) {
        let _ = ended.compare_exchange(
            ENDED_NO,
            ENDED_ANSWERED,
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }
    let _ = b_w.shutdown(Shutdown::Both);
    let _ = g.shutdown(Shutdown::Both);
    let _ = up.join();
}

fn copy(mut from: impl Read, mut to: impl Write, mut seen: impl FnMut(&[u8])) {
    let mut buf = [0u8; 16 * 1024];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                seen(&buf[..n]);
                if to.write_all(&buf[..n]).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::process::{Child, Command};

    const FAKE: &str = "URLBROKER_FAKE_SERVER";
    const FAKE_NAME: &str = "URLBROKER_FAKE_NAME";

    /// Not a test on its own: run by [`spawn_fake`] in a child process, it plays an environment's
    /// wineserver (holds `<dir>/lock`; listens on `<dir>/lo/<name>` unless the name is `-`;
    /// answers every request `HTTP/1.1 200`, a request starting 0x16 (TLS) with a non-HTTP byte) until
    /// `<dir>/quit` appears.
    #[test]
    fn fake_wineserver() {
        let Some(dir) = std::env::var_os(FAKE) else {
            return;
        };
        let dir = PathBuf::from(dir);
        let name = std::env::var(FAKE_NAME).unwrap();
        // a wineserver works in its server directory
        std::env::set_current_dir(&dir).unwrap();
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_NAME))
            .unwrap();
        // SAFETY: an all-zero flock is a valid value.
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = libc::F_WRLCK as _;
        fl.l_whence = libc::SEEK_SET as _;
        // SAFETY: F_SETLK with a valid flock on an open descriptor.
        let r = unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_SETLK, &fl) };
        assert_eq!(r, 0);
        if name != "-" {
            let l = UnixListener::bind(dir.join(LO_DIR).join(&name)).unwrap();
            std::thread::spawn(move || {
                for c in l.incoming() {
                    let Ok(mut c) = c else { continue };
                    std::thread::spawn(move || {
                        let _ = c.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut req = Vec::new();
                        let mut b = [0u8; 1024];
                        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                            match c.read(&mut b) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => req.extend_from_slice(&b[..n]),
                            }
                        }
                        if req.starts_with(b"\x16") {
                            let _ = c.write_all(b"\x15\x03\x03");
                        } else if !req.is_empty() {
                            let _ = c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
                        }
                    });
                }
            });
        }
        std::fs::write(dir.join("ready"), b"").unwrap();
        let t = Instant::now();
        while !dir.join("quit").exists() && t.elapsed() < Duration::from_secs(60) {
            std::thread::sleep(Duration::from_millis(20));
        }
        if name != "-" {
            let _ = std::fs::remove_file(dir.join(LO_DIR).join(&name));
        }
    }

    pub(crate) struct Fake {
        dir: PathBuf,
        child: Child,
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::write(self.dir.join("quit"), b"");
            let t = Instant::now();
            while t.elapsed() < Duration::from_secs(5) {
                if let Ok(Some(_)) = self.child.try_wait() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // our own child, by its handle
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    /// The fake wineserver's executable: this test binary, on macOS a copy of it signed ad hoc
    /// with the hardened runtime, which the strong pin requires (cargo's linker signature has no
    /// runtime flag).
    pub(crate) fn fake_exe() -> &'static Path {
        static EXE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        EXE.get_or_init(|| {
            let me = std::env::current_exe().unwrap();
            if !cfg!(target_os = "macos") {
                return me;
            }
            let copy =
                std::env::temp_dir().join(format!("urlbroker-fake-ws-{}", std::process::id()));
            sign_copy(&me, &copy, true);
            copy
        })
    }

    /// Copy `from` to `to` and sign the copy ad hoc, with the hardened runtime when `runtime`.
    pub(crate) fn sign_copy(from: &Path, to: &Path, runtime: bool) {
        let _ = std::fs::remove_file(to);
        std::fs::copy(from, to).unwrap();
        let mut c = Command::new("codesign");
        c.args(["-s", "-", "-f"]);
        if runtime {
            c.args(["--options", "runtime"]);
        }
        let out = c.arg(to).output().unwrap();
        assert!(out.status.success(), "codesign: {out:?}");
    }

    /// The guest side of server directory `d`, its wineserver being the fake ([`fake_exe`]).
    pub(crate) fn guest(d: &Path) -> Guest {
        Guest::open(d)
            .unwrap()
            .expecting_server(fake_exe())
            .unwrap()
    }

    pub(crate) fn server_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("urlbroker-relay-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join(LO_DIR)).unwrap();
        d
    }

    pub(crate) fn spawn_fake(dir: &Path, name: &str) -> Fake {
        spawn_fake_exe(fake_exe(), dir, name, &[])
    }

    /// [`spawn_fake`] running the test binary at `exe` (a copy of it), with `env` added.
    pub(crate) fn spawn_fake_exe(
        exe: &Path,
        dir: &Path,
        name: &str,
        env: &[(&str, &std::ffi::OsStr)],
    ) -> Fake {
        let t = Instant::now();
        // A freshly copied executable (hardlinked_wineserver_is_refused) can still be open for
        // writing in a child another test forked before its exec closed the copy's descriptor:
        // its exec fails with ETXTBSY until that child execs, so it is tried again.
        let child = loop {
            let r = Command::new(exe)
                .args([
                    "--exact",
                    "relay::tests::fake_wineserver",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(FAKE, dir)
                .env(FAKE_NAME, name)
                .envs(env.iter().copied())
                .stdout(std::process::Stdio::null())
                .spawn();
            match r {
                Err(e)
                    if e.kind() == io::ErrorKind::ExecutableFileBusy
                        && t.elapsed() < Duration::from_secs(5) =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                r => break r.unwrap(),
            }
        };
        while !dir.join("ready").exists() {
            assert!(
                t.elapsed() < Duration::from_secs(20),
                "the fake wineserver did not start"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Fake {
            dir: dir.to_path_buf(),
            child,
        }
    }

    pub(crate) fn free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// A free port other than `p`: once `p` is closed, bind(0) can hand it out again (on Linux
    /// about 1 call in 7,500).
    pub(crate) fn free_port_besides(p: u16) -> u16 {
        std::iter::repeat_with(free_port).find(|&q| q != p).unwrap()
    }

    fn v4(port: u16) -> Loopback {
        Loopback {
            port,
            v4: true,
            v6: false,
        }
    }

    fn quick() -> Limits {
        Limits {
            deadline: Duration::from_secs(20),
            idle: Duration::from_secs(5),
            max_conns: 4,
            paths: &["/login-callback/"],
            tls_hosts: &["localbattle.net"],
        }
    }

    fn get(port: u16, req: &[u8]) -> Vec<u8> {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.write_all(req).unwrap();
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        out
    }

    /// The peer pin (LOCAL_PEERTOKEN before default-on), through its seam: a pid that
    /// stops naming the socket's process between the report and the reads is refused even when
    /// the process now holding it looks exactly like the wineserver.
    #[test]
    fn pid_reuse_is_refused() {
        let want = ((1, 2), (3, 4));
        let quick = Duration::from_millis(1);
        assert!(identity_holds(want, || Some(want), || true, 10, quick));
        // the reads match, but the pid now names another process (the token's version moved)
        assert!(!identity_holds(want, || Some(want), || false, 10, quick));
        // the pid changed hands after a first mismatch: refused without further reads
        let reads = std::cell::Cell::new(0);
        let same = std::cell::Cell::new(true);
        let held = identity_holds(
            want,
            || {
                reads.set(reads.get() + 1);
                if reads.get() == 1 {
                    same.set(false);
                    Some(((9, 9), (3, 4)))
                } else {
                    Some(want)
                }
            },
            || same.get(),
            10,
            quick,
        );
        assert!(!held);
        assert_eq!(reads.get(), 1);
        // a working directory away for a moment (registry flush) is read again
        let n = std::cell::Cell::new(0);
        let flush = || {
            n.set(n.get() + 1);
            Some(if n.get() < 3 { ((1, 2), (7, 7)) } else { want })
        };
        assert!(identity_holds(want, flush, || true, 10, quick));
        assert!(!identity_holds(want, || None, || true, 3, quick));
        assert!(!identity_holds(
            want,
            || Some(((1, 2), (7, 7))),
            || true,
            3,
            quick
        ));
    }

    /// The socket's peer as the kernel reports it: this process for a pair.
    #[test]
    fn peer_of_a_pair_is_this_process() {
        let (a, _b) = UnixStream::pair().unwrap();
        let p = peer(&a).unwrap();
        assert_eq!(p.pid, std::process::id() as libc::pid_t);
        assert!(same_process(&p));
        #[cfg(target_os = "macos")]
        assert!(p.token.is_some());
    }

    #[test]
    fn relays_to_the_lock_holder() {
        let d = server_dir("ok");
        let p = free_port();
        let _f = spawn_fake(&d, &tcp_name(p, false));
        let g = Arc::new(guest(&d));
        assert!(g.lock_holder().is_some());
        let r = start(
            g,
            v4(p),
            Limits {
                max_conns: 12,
                ..quick()
            },
        )
        .unwrap();
        // a TLS attempt on localbattle.net first: answered, but not with HTTP/
        let tls = |host: Option<&str>| {
            let mut r = host.map_or_else(crate::tls::tests::hello_without_name, |h| {
                crate::tls::tests::hello_for(h)
            });
            r.extend_from_slice(b"\r\n\r\n");
            r
        };
        assert_eq!(get(p, &tls(Some("localbattle.net"))), b"\x15\x03\x03");
        assert_eq!(get(p, &tls(Some("LocalBattle.NET"))), b"\x15\x03\x03");
        // U4: another server name, none, or not a ClientHello never reaches the guest
        assert_eq!(get(p, &tls(Some("evil.io"))), b"");
        assert_eq!(get(p, &tls(Some("localbattle.net.evil.io"))), b"");
        assert_eq!(get(p, &tls(None)), b"");
        assert_eq!(get(p, b"\x16\x03\x01 hello\r\n\r\n"), b"");
        // a page that is not the callback never reaches the guest
        assert_eq!(get(p, b"GET / HTTP/1.1\r\n\r\n"), b"");
        assert_eq!(get(p, b"GET /x/login-callback/ HTTP/1.1\r\n\r\n"), b"");
        assert!(!r.is_finished());
        // a CORS preflight does not end it either
        assert!(get(p, b"OPTIONS /login-callback/1 HTTP/1.1\r\n\r\n").starts_with(b"HTTP/1.1 200"));
        std::thread::sleep(Duration::from_millis(100));
        assert!(!r.is_finished());
        let body = get(
            p,
            b"POST /login-callback/1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(body.ends_with(b"\r\n\r\nok"), "{body:?}");
        // LS4: the two localbattle.net handshakes, the preflight and the callback were relayed;
        // the refused ones are not counted
        let relayed = r.relayed.clone();
        assert_eq!(r.join(), Outcome::Answered);
        assert_eq!(relayed.load(Ordering::Acquire), 4);
        // the Mac port is closed again
        assert!(TcpStream::connect(("127.0.0.1", p)).is_err());
        drop(_f);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// FLK2: a child another thread forked while the relay listened holds a copy of its listener
    /// until it execs; the relay's port is closed when the relay ends all the same. The child
    /// sits in that window (its pre_exec) until the test has checked the port, however long the
    /// relay takes to end. Linux only: macOS cannot end the listen of a shared listener, and the
    /// broker's spawn there passes on no descriptor (`vmmate::urlbroker`, CLOEXEC_DEFAULT).
    #[cfg(target_os = "linux")]
    #[test]
    fn port_closes_while_a_forked_child_holds_the_listener() {
        use std::os::unix::process::CommandExt;
        /// Lets the child exec when dropped, a failed assert included.
        struct Release(UnixStream);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = (&self.0).write_all(b"x");
            }
        }
        let d = server_dir("forked");
        let p = free_port();
        let _f = spawn_fake(&d, &tcp_name(p, false));
        let r = start(Arc::new(guest(&d)), v4(p), quick()).unwrap();
        let (forked, forked_tx) = UnixStream::pair().unwrap();
        let (release, release_rx) = UnixStream::pair().unwrap();
        let release = Release(release);
        let held = std::thread::spawn(move || {
            let (tx, rx) = (forked_tx.as_raw_fd(), release_rx.as_raw_fd());
            let mut c = Command::new("/bin/true");
            // SAFETY: write and read are async-signal-safe; both sockets outlive the spawn.
            unsafe {
                c.pre_exec(move || {
                    libc::write(tx, b"x".as_ptr().cast(), 1);
                    let mut b = 0u8;
                    while libc::read(rx, (&raw mut b).cast(), 1) < 0
                        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
                    {
                    }
                    Ok(())
                });
            }
            let status = c.status().unwrap();
            drop((forked_tx, release_rx));
            status
        });
        // the child has forked with the listener and waits before its exec
        let mut b = [0u8; 1];
        (&forked).read_exact(&mut b).unwrap();
        let body = get(p, b"POST /login-callback/1 HTTP/1.1\r\n\r\n");
        assert!(body.ends_with(b"\r\n\r\nok"), "{body:?}");
        assert_eq!(r.join(), Outcome::Answered);
        assert!(TcpStream::connect(("127.0.0.1", p)).is_err());
        drop(release);
        assert!(held.join().unwrap().success());
        drop(_f);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Idle preconnects (a browser opens some and sends nothing) do not hold up the
    /// callback behind them; each is checked on its own with its own deadline.
    #[test]
    fn idle_preconnects_do_not_delay_the_callback() {
        let d = server_dir("preconnect");
        let p = free_port();
        let _f = spawn_fake(&d, &tcp_name(p, false));
        let r = start(Arc::new(guest(&d)), v4(p), quick()).unwrap();
        let idle: Vec<_> = (0..MAX_ADMITTING - 1)
            .map(|_| TcpStream::connect(("127.0.0.1", p)).unwrap())
            .collect();
        std::thread::sleep(Duration::from_millis(100));
        let t = Instant::now();
        let body = get(p, b"POST /login-callback/1 HTTP/1.1\r\n\r\n");
        assert!(body.ends_with(b"\r\n\r\nok"), "{body:?}");
        assert!(
            t.elapsed() < Duration::from_millis(1500),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(r.join(), Outcome::Answered);
        drop((idle, _f));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn refuses_a_socket_of_another_process() {
        let d = server_dir("peer");
        let p = free_port();
        // the lock is held by the fake, the socket is this process's
        let _f = spawn_fake(&d, "-");
        let _mine = UnixListener::bind(d.join(LO_DIR).join(tcp_name(p, false))).unwrap();
        let g = Arc::new(guest(&d));
        assert_eq!(
            g.connect(&tcp_name(p, false)).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let r = start(g, v4(p), quick()).unwrap();
        assert_eq!(get(p, b"GET /login-callback/1 HTTP/1.1\r\n\r\n"), b"");
        assert_eq!(r.join(), Outcome::Refused);
        drop(_f);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Impersonation probe: a process that runs its own binary (a copy of
    /// this test binary, as the fake wineserver, in the server directory) and then renames a hard
    /// link of the engine's wineserver over its own path is refused. On macOS the path's inode
    /// then is the wineserver's, so the cdhash of the running code decides; on Linux
    /// /proc/<pid>/exe names the running image itself.
    #[test]
    fn hardlinked_wineserver_is_refused() {
        let d = server_dir("impostor");
        let bin = d.with_extension("bin");
        let _ = std::fs::remove_dir_all(&bin);
        std::fs::create_dir_all(&bin).unwrap();
        let ws = bin.join("wineserver");
        std::fs::copy("/bin/sh", &ws).unwrap();
        let impostor = bin.join("impostor");
        std::fs::copy(std::env::current_exe().unwrap(), &impostor).unwrap();
        let p = free_port();
        let name = tcp_name(p, false);
        let f = spawn_fake_exe(&impostor, &d, &name, &[]);
        std::fs::hard_link(&ws, bin.join("swap")).unwrap();
        std::fs::rename(bin.join("swap"), &impostor).unwrap();
        let g = Guest::open(&d).unwrap().expecting_server(&ws).unwrap();
        let sock = UnixStream::connect(d.join(LO_DIR).join(&name)).unwrap();
        let peer = peer(&sock).unwrap();
        // the probe is the L3 case: on macOS the inode check alone would pass it
        #[cfg(target_os = "macos")]
        assert_eq!(process_id(&peer).map(|(exe, _)| exe), path_id(&ws).ok());
        assert!(!g.is_wineserver(&peer));
        assert_eq!(
            g.connect(&name).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        drop((sock, f));
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&bin);
    }

    #[test]
    fn the_strong_pin_wants_a_valid_runtime_never_debugged() {
        use crate::cdhash::{CS_DEBUGGED, CS_RUNTIME, CS_VALID};
        const ADHOC: u32 = 0x2;
        assert!(strong_status(CS_VALID | CS_RUNTIME));
        assert!(strong_status(CS_VALID | CS_RUNTIME | ADHOC));
        assert!(!strong_status(CS_VALID | ADHOC));
        assert!(!strong_status(CS_RUNTIME));
        assert!(!strong_status(CS_VALID | CS_RUNTIME | CS_DEBUGGED));
        assert!(!strong_status(0));
    }

    /// Injection probe (Mac): the engine's own wineserver started with
    /// DYLD_INSERT_LIBRARIES. Signed without the hardened runtime, the library loads (its
    /// constructor leaves a marker) and the pin refuses the process although its cdhash is the
    /// pinned one; signed with it ([`fake_exe`]), dyld ignores the variable and the pin admits it.
    #[cfg(target_os = "macos")]
    #[test]
    fn injected_dylib_is_refused() {
        let work = std::env::temp_dir().join(format!("urlbroker-inject-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        let src = work.join("inject.c");
        std::fs::write(
            &src,
            "#include <stdio.h>\n#include <stdlib.h>\n__attribute__((constructor)) static void injected(void) {\n  const char *m = getenv(\"URLBROKER_INJECTED\");\n  FILE *f = m ? fopen(m, \"w\") : NULL;\n  if (f) fclose(f);\n}\n",
        )
        .unwrap();
        let dylib = work.join("inject.dylib");
        let cc = Command::new("cc")
            .args(["-dynamiclib", "-o"])
            .arg(&dylib)
            .arg(&src)
            .output()
            .unwrap();
        assert!(cc.status.success(), "cc: {cc:?}");
        let weak = work.join("wineserver-weak");
        sign_copy(&std::env::current_exe().unwrap(), &weak, false);
        for (tag, exe, loads) in [
            ("weak", weak.as_path(), true),
            ("runtime", fake_exe(), false),
        ] {
            let d = server_dir(&format!("inject-{tag}"));
            let marker = work.join(format!("{tag}.loaded"));
            let p = free_port();
            let name = tcp_name(p, false);
            let f = spawn_fake_exe(
                exe,
                &d,
                &name,
                &[
                    ("DYLD_INSERT_LIBRARIES", dylib.as_os_str()),
                    ("URLBROKER_INJECTED", marker.as_os_str()),
                ],
            );
            assert_eq!(marker.exists(), loads, "{tag}: the library loaded");
            let g = Guest::open(&d).unwrap().expecting_server(exe).unwrap();
            let sock = UnixStream::connect(d.join(LO_DIR).join(&name)).unwrap();
            let peer = peer(&sock).unwrap();
            assert!(
                peer_cdhash(&peer).is_some_and(|h| g.server_cdhash.contains(&h)),
                "{tag}"
            );
            assert_eq!(g.is_wineserver(&peer), !loads, "{tag}");
            drop((sock, f));
            let _ = std::fs::remove_dir_all(&d);
        }
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn trusts_the_wineserver_not_the_lock() {
        let d = server_dir("pin");
        let p = free_port();
        let _f = spawn_fake(&d, &tcp_name(p, false));
        let name = tcp_name(p, false);
        // a guest that deletes or replaces `lock` changes nothing
        std::fs::remove_file(d.join(LOCK_NAME)).unwrap();
        std::fs::write(d.join(LOCK_NAME), b"").unwrap();
        assert!(guest(&d).connect(&name).is_ok());
        // the peer must run the engine's wineserver executable...
        let other = Guest::open(&d)
            .unwrap()
            .expecting_server(Path::new("/bin/sh"))
            .unwrap();
        assert_eq!(
            other.connect(&name).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        // ... and not unpinned
        assert_eq!(
            Guest::open(&d).unwrap().connect(&name).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        drop(_f);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn refuses_links_in_the_server_dir() {
        // environment B: a real wineserver with a listener
        let b = server_dir("env-b");
        let p = free_port();
        let _fb = spawn_fake(&b, &tcp_name(p, false));
        // environment A: `lo` is a link to B's
        let a = server_dir("env-a");
        std::fs::remove_dir(a.join(LO_DIR)).unwrap();
        std::os::unix::fs::symlink(b.join(LO_DIR), a.join(LO_DIR)).unwrap();
        let ga = Arc::new(guest(&a));
        assert!(ga.socket_id(&tcp_name(p, false)).is_none());
        assert!(matches!(
            start(ga.clone(), v4(p), quick()),
            Err(StartError::NoGuest)
        ));
        // ... and `lock` a link to B's lock: no holder
        std::os::unix::fs::symlink(b.join(LOCK_NAME), a.join(LOCK_NAME)).unwrap();
        assert_eq!(ga.lock_holder(), None);
        // a socket name that is a link to B's socket
        std::fs::remove_file(a.join(LO_DIR)).unwrap();
        std::fs::create_dir(a.join(LO_DIR)).unwrap();
        std::os::unix::fs::symlink(
            b.join(LO_DIR).join(tcp_name(p, false)),
            a.join(LO_DIR).join(tcp_name(p, false)),
        )
        .unwrap();
        assert!(ga.socket_id(&tcp_name(p, false)).is_none());
        assert_eq!(
            ga.connect(&tcp_name(p, false)).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        // a FIFO as the lock does not block and has no holder
        std::fs::remove_file(a.join(LOCK_NAME)).unwrap();
        let fifo = CString::new(a.join(LOCK_NAME).as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid C string.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        let t = Instant::now();
        assert_eq!(ga.lock_holder(), None);
        assert!(t.elapsed() < Duration::from_secs(1));
        // a regular lock file nobody holds
        std::fs::remove_file(a.join(LOCK_NAME)).unwrap();
        std::fs::write(a.join(LOCK_NAME), b"").unwrap();
        assert_eq!(ga.lock_holder(), None);
        drop(_fb);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn busy_port_and_no_guest() {
        // a Mac process on the port, on 127.0.0.1 or on the wildcard (std sets SO_REUSEADDR).
        // Each case takes its port from bind(0) and binds it no second time: a child another test
        // forks while one of our listeners is open holds a copy of it until the child execs
        // (close-on-exec acts only at exec), which a loaded host delays, and a second bind of the
        // same port then failed with AddrInUse against that copy (Linux, 8-CPU run:
        // the wildcard bind after the 127.0.0.1 listener had closed)
        for (tag, ip) in [("busy", "127.0.0.1"), ("busy-any", "0.0.0.0")] {
            let taken = TcpListener::bind((ip, 0)).unwrap();
            let p = taken.local_addr().unwrap().port();
            let d = server_dir(tag);
            let f = spawn_fake(&d, &tcp_name(p, false));
            let g = Arc::new(guest(&d));
            assert!(matches!(
                start(g.clone(), v4(p), quick()),
                Err(StartError::Busy)
            ));
            // no guest socket for another port
            let q = free_port_besides(p);
            assert!(matches!(start(g, v4(q), quick()), Err(StartError::NoGuest)));
            drop((taken, f));
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn ends_on_deadline_cap_and_guest_gone() {
        let d = server_dir("ends");
        let p = free_port();
        let f = spawn_fake(&d, &tcp_name(p, false));
        let g = Arc::new(guest(&d));
        let t = Instant::now();
        let r = start(
            g.clone(),
            v4(p),
            Limits {
                deadline: Duration::from_millis(300),
                ..quick()
            },
        )
        .unwrap();
        assert_eq!(r.join(), Outcome::Expired);
        assert!(t.elapsed() < Duration::from_secs(3));
        // The same port again: a child another test spawned while the first relay listened holds a
        // copy of its listener until that child execs (close-on-exec acts only at exec), which a
        // loaded host delays past the first relay's end. The relay's shutdown ends the listen of
        // that copy but not its bind, so Busy is tried again for a moment.
        let t = Instant::now();
        let r = loop {
            match start(g.clone(), v4(p), quick()) {
                Err(StartError::Busy) if t.elapsed() < Duration::from_secs(5) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                r => break r.unwrap(),
            }
        };
        drop(f);
        assert_eq!(r.join(), Outcome::GuestGone);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Only relayed connections count towards max_conns; refused ones do not. Its
    /// own port: a relayed port sits in TIME_WAIT afterwards.
    #[test]
    fn caps_relayed_connections_only() {
        let d = server_dir("cap");
        let p = free_port();
        let _f = spawn_fake(&d, &tcp_name(p, false));
        let r = start(
            Arc::new(guest(&d)),
            v4(p),
            Limits {
                max_conns: 2,
                ..quick()
            },
        )
        .unwrap();
        for _ in 0..3 {
            drop(TcpStream::connect(("127.0.0.1", p)));
            std::thread::sleep(Duration::from_millis(60));
        }
        assert!(!r.is_finished());
        let preflight = b"OPTIONS /login-callback/1 HTTP/1.1\r\n\r\n";
        for _ in 0..2 {
            assert!(get(p, preflight).starts_with(b"HTTP/1.1 200"));
        }
        let _ = get(p, preflight);
        assert_eq!(r.join(), Outcome::Capped);
        drop(_f);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn binds_its_own_name_privately() {
        let d = server_dir("bind");
        std::fs::remove_dir(d.join(LO_DIR)).unwrap();
        let g = guest(&d);
        // a squatter's name is replaced
        std::fs::create_dir(d.join(LO_DIR)).unwrap();
        let _squat = UnixListener::bind(d.join(LO_DIR).join("t4-1")).unwrap();
        let l = g.bind("t4-1").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::symlink_metadata(d.join(LO_DIR).join("t4-1")).unwrap();
        assert_eq!(m.permissions().mode() & 0o077, 0);
        let mut c = UnixStream::connect(d.join(LO_DIR).join("t4-1")).unwrap();
        c.write_all(b"x").unwrap();
        let (mut s, _) = l.accept().unwrap();
        let mut b = [0u8; 1];
        s.read_exact(&mut b).unwrap();
        // never through a linked `lo`
        let other = server_dir("bind-other");
        std::fs::remove_dir_all(d.join(LO_DIR)).unwrap();
        std::os::unix::fs::symlink(other.join(LO_DIR), d.join(LO_DIR)).unwrap();
        assert!(g.bind("t4-1").is_err());
        assert!(!other.join(LO_DIR).join("t4-1").exists());
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_dir_all(&other);
    }
}
