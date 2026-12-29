// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-ntmem/LICENSE)
//! Pre-started loader processes ("spares", patch 0045).
//!
//! Most of what a new Wine process does before it can talk to the wineserver is the same for
//! every process: the kernel's exec of the `wine` loader under Rosetta, dyld, loading ntdll.so
//! and its frameworks: ~20-25 ms of the ~28 ms a creator waits in `NtCreateUserProcess`, and
//! none of it depends on the program. So a process that creates processes keeps one *spare*: a
//! loader started ahead of demand that stops right after loading ntdll.so, before it reads its
//! environment, arguments or anything else of a program, and waits on a socket. The next
//! creation sends it what the intermediate child used to set up (arguments, environment, server
//! socket, standard descriptors, directory, session, signal mask) as one message with the
//! descriptors attached, and the spare carries on as that process.
//!
//! - Zero cost at rest: a spare is started only while its creator is creating processes (a
//!   creation within [`BUSY_MS`] of the previous one: a process that created two usually creates
//!   more; one-off creators never pay for a spare), by the reaper thread (not the creating
//!   thread); it exits on its own after [`IDLE_MS`] unclaimed (an idle spare: ~6 MB resident,
//!   ~70 ms CPU to start), or at once when its creator exits (EOF).
//! - A creation never depends on a spare: the creator waits for the spare's acknowledgement;
//!   without it (spare gone, malformed, slower than [`ACK_MS`]) it kills the spare and starts the
//!   loader itself ([`crate::spawn`]).
//! - The same process as a directly spawned one: the creator's child (reaped by the reaper), the
//!   same session/group rule (the spare calls `setsid()`), standard descriptors, directory,
//!   environment (the creator's at claim time with the same changes), signal mask. It inherits
//!   only 0, 1, 2 and its socket (`POSIX_SPAWN_CLOEXEC_DEFAULT`), not descriptors the creator
//!   leaked; the arguments `ps` shows are rewritten in place (their count stays [`ARGC`]:
//!   trailing empty arguments).
//!
//! Message: [`Header`] (the descriptors as `SCM_RIGHTS`), then `blob` bytes: `argc`
//! NUL-terminated arguments, then `envc` NUL-terminated environment strings.

use crate::spawn::{VmmSpawn, apply_env, count};
use core::ffi::c_char;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};

/// A spare exits after this long unclaimed.
pub const IDLE_MS: i32 = 5000;
/// A creation this soon after the previous one asks for a spare.
pub const BUSY_MS: u64 = 10_000;
/// How long a creator waits for a claimed spare's acknowledgement.
pub const ACK_MS: i32 = 10000;
/// Arguments a spare is started with (`ps` shows this many after a claim).
// ARGC and ARG_SPACE are read back by the controller (crates/vmmate/src/warm.rs SPARE_ARGC,
// SPARE_PAD) to recognize an unclaimed spare: change them together.
pub const ARGC: usize = 256;
/// Bytes reserved in a spare's argument area for the arguments `ps` shows.
pub const ARG_SPACE: usize = 32 * 1024;
/// `VMMATE_SPARE=<fd>:` followed by this.
pub const TOKEN: &[u8] = b"mvsp1";
const MAGIC: u32 = 0x5053_564d; // "MVSP"
const VERSION: u32 = 1;
const MAX_BLOB: u32 = 8 << 20;
const MAX_STRINGS: u32 = 1 << 16;
/// Descriptors: server socket, stdin, stdout, stderr, directory.
pub const NFDS: usize = 5;

pub const F_SETSID: u32 = 1;
pub const F_STDIN: u32 = 2;
pub const F_STDOUT: u32 = 4;
pub const F_STDERR: u32 = 8;
pub const F_CWD: u32 = 16;

use crate::host::posix_spawn_file_actions_addinherit_np;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Header {
    pub magic: u32,
    pub version: u32,
    pub flags: u32,
    pub argc: u32,
    pub envc: u32,
    pub blob: u32,
    pub sigmask: u32,
    pub nfds: u32,
}

const HDR: usize = size_of::<Header>();

impl Header {
    fn bytes(&self) -> [u8; HDR] {
        let mut b = [0u8; HDR];
        for (i, v) in [
            self.magic,
            self.version,
            self.flags,
            self.argc,
            self.envc,
            self.blob,
            self.sigmask,
            self.nfds,
        ]
        .into_iter()
        .enumerate()
        {
            b[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
        }
        b
    }
    fn parse(b: &[u8; HDR]) -> Header {
        let v = |i: usize| u32::from_le_bytes([b[4 * i], b[4 * i + 1], b[4 * i + 2], b[4 * i + 3]]);
        Header {
            magic: v(0),
            version: v(1),
            flags: v(2),
            argc: v(3),
            envc: v(4),
            blob: v(5),
            sigmask: v(6),
            nfds: v(7),
        }
    }
    /// The descriptors the flags say were sent (the server socket always).
    fn want_fds(&self) -> u32 {
        1 + [F_STDIN, F_STDOUT, F_STDERR, F_CWD]
            .iter()
            .filter(|&&f| self.flags & f != 0)
            .count() as u32
    }
    fn valid(&self) -> bool {
        self.magic == MAGIC
            && self.version == VERSION
            && self.flags < 32
            && self.argc >= 1
            && self.argc <= MAX_STRINGS
            && self.envc <= MAX_STRINGS
            && self.blob <= MAX_BLOB
            && self.nfds == self.want_fds()
    }
}

static SPARE_FD: AtomicI32 = AtomicI32::new(-1);
static SPARE_PID: AtomicI32 = AtomicI32::new(0);
static PENDING: AtomicBool = AtomicBool::new(false);
static ENABLED: AtomicI32 = AtomicI32::new(-1);
/// When the previous creation asked for a spare (monotonic ms; 0 = never).
static LAST_MS: AtomicU64 = AtomicU64::new(0);
static CLAIMED: AtomicU64 = AtomicU64::new(0);
static STARTED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
/// The loader a spare runs (set by [`want`], read by the reaper thread).
static mut LOADER: [u8; 1024] = [0; 1024];

fn errno() -> i32 {
    crate::host::errno()
}

fn now_ms() -> u64 {
    // SAFETY: plain call into a stack timespec.
    let mut t: libc::timespec = unsafe { core::mem::zeroed() };
    // SAFETY: `t` is a live timespec that clock_gettime fills.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    (t.tv_sec as u64) * 1000 + (t.tv_nsec as u64) / 1_000_000 + 1
}

fn map(bytes: usize) -> *mut u8 {
    // SAFETY: a fresh anonymous mapping.
    let p = unsafe {
        libc::mmap(
            ptr::null_mut(),
            bytes,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        ptr::null_mut()
    } else {
        p.cast()
    }
}

fn valid_fd(fd: i32) -> bool {
    // SAFETY: F_GETFD on any number is harmless.
    fd >= 0 && unsafe { libc::fcntl(fd, libc::F_GETFD) } != -1
}

/// Whether spares are used: not with `VMMATE_SPARES=0` in the creator's environment.
pub fn enabled() -> bool {
    let e = ENABLED.load(Ordering::Relaxed);
    if e >= 0 {
        return e == 1;
    }
    // SAFETY: getenv of a static NUL-terminated name.
    let v = unsafe { libc::getenv(c"VMMATE_SPARES".as_ptr()) };
    // SAFETY: a NUL-terminated string from getenv.
    let on = v.is_null() || unsafe { *v != b'0' as c_char || *v.add(1) != 0 };
    ENABLED.store(on as i32, Ordering::Relaxed);
    on
}

/// Ask for a spare running `loader` (started by the reaper thread unless one exists or is
/// being started).
///
/// # Safety
/// `loader` is NUL-terminated.
pub unsafe fn want(loader: *const c_char) {
    let now = now_ms();
    let prev = LAST_MS.swap(now, Ordering::AcqRel);
    if !enabled()
        || prev == 0
        || now.saturating_sub(prev) > BUSY_MS
        || SPARE_FD.load(Ordering::Acquire) >= 0
        || PENDING.swap(true, Ordering::AcqRel)
    {
        return;
    }
    // SAFETY: caller contract; only this function writes LOADER, and only while PENDING is held
    // (the reaper reads it after the trigger below and clears PENDING when done).
    unsafe {
        let n = libc::strlen(loader);
        let dst = &raw mut LOADER;
        if n == 0 || n >= (*dst).len() {
            PENDING.store(false, Ordering::Release);
            return;
        }
        ptr::copy_nonoverlapping(loader.cast::<u8>(), (*dst).as_mut_ptr(), n);
        (*dst)[n] = 0;
    }
    if !crate::spawn::trigger_spare() {
        PENDING.store(false, Ordering::Release);
    }
}

/// The spare's arguments as started: the loader, a reserved area, empty strings up to [`ARGC`].
static PAD: [u8; ARG_SPACE + 1] = {
    let mut p = [b' '; ARG_SPACE + 1];
    p[ARG_SPACE] = 0;
    p
};

/// On the reaper thread: start a spare (see [`want`]); its pid, if one was started.
pub fn start() -> Option<libc::pid_t> {
    let r = start_inner();
    PENDING.store(false, Ordering::Release);
    r
}

fn start_inner() -> Option<libc::pid_t> {
    if SPARE_FD.load(Ordering::Acquire) >= 0 {
        return None;
    }
    let mut sv = [-1i32; 2];
    // SAFETY: plain calls on new descriptors; every object is destroyed on every path.
    unsafe {
        if libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) != 0 {
            return None;
        }
        libc::fcntl(sv[0], libc::F_SETFD, libc::FD_CLOEXEC);
        crate::host::no_sigpipe(sv[0]);
        // VMMATE_SPARE=<fd>:mvsp1
        let mut var = [0u8; 48];
        let prefix = b"VMMATE_SPARE=";
        var[..prefix.len()].copy_from_slice(prefix);
        let mut n = prefix.len();
        let mut digits = [0u8; 12];
        let mut d = 0;
        let mut v = sv[1] as u32;
        loop {
            digits[d] = b'0' + (v % 10) as u8;
            d += 1;
            v /= 10;
            if v == 0 {
                break;
            }
        }
        while d > 0 {
            d -= 1;
            var[n] = digits[d];
            n += 1;
        }
        var[n] = b':';
        n += 1;
        var[n..n + TOKEN.len()].copy_from_slice(TOKEN);
        let set = [var.as_ptr().cast::<c_char>(), ptr::null()];
        let base = crate::host::environ();
        let n_env = count(base);
        let bytes = ((n_env + 2 + ARGC + 1) * size_of::<*const c_char>()).next_multiple_of(16384);
        let mem = map(bytes) as *mut *const c_char;
        if mem.is_null() {
            libc::close(sv[0]);
            libc::close(sv[1]);
            return None;
        }
        let env = mem;
        ptr::copy_nonoverlapping(base, env, n_env);
        apply_env(env, n_env, set.as_ptr());
        let argv = mem.add(n_env + 2);
        let loader = (&raw const LOADER).cast::<c_char>();
        *argv = loader;
        *argv.add(1) = PAD.as_ptr().cast();
        for i in 2..ARGC {
            *argv.add(i) = c"".as_ptr();
        }
        *argv.add(ARGC) = ptr::null();

        let mut fa: libc::posix_spawn_file_actions_t = core::mem::zeroed();
        let mut at: libc::posix_spawnattr_t = core::mem::zeroed();
        libc::posix_spawn_file_actions_init(&mut fa);
        libc::posix_spawnattr_init(&mut at);
        let mut err = 0;
        for fd in [0, 1, 2, sv[1]] {
            if valid_fd(fd) {
                err |= posix_spawn_file_actions_addinherit_np(&mut fa, fd);
            }
        }
        let mut def: libc::sigset_t = core::mem::zeroed();
        let mut none: libc::sigset_t = core::mem::zeroed();
        libc::sigemptyset(&mut def);
        libc::sigemptyset(&mut none);
        libc::sigaddset(&mut def, libc::SIGPIPE);
        err |= libc::posix_spawnattr_setsigdefault(&mut at, &def);
        err |= libc::posix_spawnattr_setsigmask(&mut at, &none);
        err |= libc::posix_spawnattr_setflags(
            &mut at,
            (libc::POSIX_SPAWN_SETSIGDEF
                | libc::POSIX_SPAWN_SETSIGMASK
                | crate::host::SPAWN_CLOEXEC_DEFAULT) as libc::c_short,
        );
        crate::spawn::start_4k(&mut at, env);
        let mut pid: libc::pid_t = 0;
        let ok =
            err == 0 && libc::posix_spawn(&mut pid, loader, &fa, &at, argv.cast(), env.cast()) == 0;
        libc::posix_spawnattr_destroy(&mut at);
        libc::posix_spawn_file_actions_destroy(&mut fa);
        libc::munmap(mem.cast(), bytes);
        libc::close(sv[1]);
        if !ok {
            libc::close(sv[0]);
            return None;
        }
        SPARE_PID.store(pid, Ordering::Release);
        SPARE_FD.store(sv[0], Ordering::Release);
        STARTED.fetch_add(1, Ordering::Relaxed);
        Some(pid)
    }
}

/// On the reaper thread: `pid` exited; if it was the unclaimed spare, forget it.
pub fn exited(pid: libc::pid_t) {
    if SPARE_PID.load(Ordering::Acquire) == pid {
        let fd = SPARE_FD.swap(-1, Ordering::AcqRel);
        if fd >= 0 {
            // SAFETY: our descriptor, taken out of the slot.
            unsafe { libc::close(fd) };
        }
    }
}

fn send_all(fd: i32, mut b: &[u8]) -> bool {
    while !b.is_empty() {
        // SAFETY: writes from b.
        let n = unsafe { libc::write(fd, b.as_ptr().cast(), b.len()) };
        if n <= 0 {
            if n < 0 && errno() == libc::EINTR {
                continue;
            }
            return false;
        }
        b = &b[n as usize..];
    }
    true
}

fn read_all(fd: i32, mut b: &mut [u8]) -> bool {
    while !b.is_empty() {
        // SAFETY: reads into b.
        let n = unsafe { libc::read(fd, b.as_mut_ptr().cast(), b.len()) };
        if n <= 0 {
            if n < 0 && errno() == libc::EINTR {
                continue;
            }
            return false;
        }
        b = &mut b[n as usize..];
    }
    true
}

/// Hand the creation `req` (argv[0] already the spare's loader; `server_fd` the new process's
/// server socket, `stderr_fd` its 2 or -1) to the spare: 0 and its pid, or an errno value and
/// nothing was started (the caller spawns the loader itself).
///
/// # Safety
/// `req` follows [`VmmSpawn`]'s contract.
pub unsafe fn claim(
    req: &VmmSpawn,
    server_fd: i32,
    stderr_fd: i32,
    sigmask: u32,
    pid_out: &mut i32,
) -> i32 {
    if !enabled() {
        return libc::ENOENT;
    }
    let fd = SPARE_FD.swap(-1, Ordering::AcqRel);
    if fd < 0 {
        return libc::ENOENT;
    }
    let pid = SPARE_PID.load(Ordering::Acquire);
    // SAFETY: caller contract for every pointer.
    let ok = unsafe { send_request(fd, req, server_fd, stderr_fd, sigmask) } && wait_ack(fd);
    // SAFETY: our descriptor.
    unsafe { libc::close(fd) };
    if !ok {
        // It may hold the request's server socket: it must never run as that process too.
        // SAFETY: our own child.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        FAILED.fetch_add(1, Ordering::Relaxed);
        return libc::EIO;
    }
    CLAIMED.fetch_add(1, Ordering::Relaxed);
    *pid_out = pid;
    0
}

fn wait_ack(fd: i32) -> bool {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one pollfd.
        let n = unsafe { libc::poll(&mut p, 1, ACK_MS) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        if n != 1 {
            return false;
        }
        let mut b = [0u8; 1];
        return read_all(fd, &mut b) && b[0] == b'k';
    }
}

/// # Safety
/// As [`claim`].
unsafe fn send_request(
    fd: i32,
    req: &VmmSpawn,
    server_fd: i32,
    stderr_fd: i32,
    sigmask: u32,
) -> bool {
    // SAFETY: caller contract.
    unsafe {
        let argc = count(req.argv as *const *const c_char);
        let n_env = count(req.envp);
        let n_set = count(req.env_set);
        let vbytes = ((n_env + n_set + 1) * size_of::<*const c_char>()).next_multiple_of(16384);
        let env = map(vbytes) as *mut *const c_char;
        if env.is_null() {
            return false;
        }
        ptr::copy_nonoverlapping(req.envp, env, n_env);
        let envc = apply_env(env, n_env, req.env_set);
        let mut blob = 0usize;
        for i in 0..argc {
            blob += libc::strlen(*req.argv.add(i)) + 1;
        }
        for i in 0..envc {
            blob += libc::strlen(*env.add(i)) + 1;
        }
        let mut h = Header {
            magic: MAGIC,
            version: VERSION,
            flags: 0,
            argc: argc as u32,
            envc: envc as u32,
            blob: blob as u32,
            sigmask,
            nfds: 0,
        };
        let mut fds = [-1i32; NFDS];
        let mut nfds = 0;
        fds[nfds] = server_fd;
        nfds += 1;
        if req.flags & crate::spawn::NEW_SESSION != 0 {
            h.flags |= F_SETSID;
        }
        for (flag, fd) in [
            (F_STDIN, req.stdin_fd),
            (F_STDOUT, req.stdout_fd),
            (F_STDERR, stderr_fd),
            (F_CWD, req.cwd_fd),
        ] {
            if fd >= 0 && valid_fd(fd) {
                h.flags |= flag;
                fds[nfds] = fd;
                nfds += 1;
            }
        }
        h.nfds = nfds as u32;
        let ok = blob <= MAX_BLOB as usize
            && argc >= 1
            && send_header(fd, &h, &fds[..nfds])
            && (0..argc).all(|i| {
                let s = *req.argv.add(i);
                send_all(
                    fd,
                    core::slice::from_raw_parts(s.cast::<u8>(), libc::strlen(s) + 1),
                )
            })
            && (0..envc).all(|i| {
                let s = *env.add(i);
                send_all(
                    fd,
                    core::slice::from_raw_parts(s.cast::<u8>(), libc::strlen(s) + 1),
                )
            });
        libc::munmap(env.cast(), vbytes);
        ok
    }
}

const CMSG_BUF: usize = 64;

fn send_header(fd: i32, h: &Header, fds: &[i32]) -> bool {
    let mut hb = h.bytes();
    let mut cbuf = [0u64; CMSG_BUF / 8];
    // SAFETY: a msghdr over our buffers; CMSG macros stay inside cbuf (5 fds fit).
    unsafe {
        let mut iov = libc::iovec {
            iov_base: hb.as_mut_ptr().cast(),
            iov_len: HDR,
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = libc::CMSG_SPACE((fds.len() * 4) as u32) as _;
        let c = libc::CMSG_FIRSTHDR(&msg);
        (*c).cmsg_level = libc::SOL_SOCKET;
        (*c).cmsg_type = libc::SCM_RIGHTS;
        (*c).cmsg_len = libc::CMSG_LEN((fds.len() * 4) as u32) as _;
        ptr::copy_nonoverlapping(fds.as_ptr().cast::<u8>(), libc::CMSG_DATA(c), fds.len() * 4);
        loop {
            let n = libc::sendmsg(fd, &msg, 0);
            if n < 0 && errno() == libc::EINTR {
                continue;
            }
            if n < 0 {
                return false;
            }
            // the descriptors went with the first byte; the rest of the header follows
            return send_all(fd, &hb[n as usize..]);
        }
    }
}

/// What a spare received, for the C side (`struct vmm_spare_req`).
#[repr(C)]
pub struct SpareReq {
    pub argc: i32,
    pub argv: *mut *mut c_char,
    pub envp: *mut *mut c_char,
    pub flags: u32,
    pub sigmask: u32,
    /// server socket, stdin, stdout, stderr, directory; -1 = not sent
    pub fds: [i32; NFDS],
}

/// In a spare: the descriptor named by `VMMATE_SPARE` (`<fd>:mvsp1`), or -1 (not a spare).
///
/// # Safety
/// `v` is NULL or NUL-terminated.
pub unsafe fn spare_fd(v: *const c_char) -> i32 {
    if v.is_null() {
        return -1;
    }
    // SAFETY: caller contract.
    let s = unsafe { core::ffi::CStr::from_ptr(v) }.to_bytes();
    let Some(colon) = s.iter().position(|&b| b == b':') else {
        return -1;
    };
    if &s[colon + 1..] != TOKEN || colon == 0 || colon > 9 {
        return -1;
    }
    let mut fd = 0i32;
    for &b in &s[..colon] {
        if !b.is_ascii_digit() {
            return -1;
        }
        fd = fd * 10 + (b - b'0') as i32;
    }
    fd
}

/// In a spare: wait up to [`IDLE_MS`] for a request on `fd` and decode it into `out`
/// (vectors in a private mapping that lives as long as the process; `WINESERVERSOCKET` set to
/// the received server socket). 0, or -1 (timeout, EOF, malformed: the spare just exits).
pub fn wait(fd: i32, out: &mut SpareReq) -> i32 {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: one pollfd.
        let n = unsafe { libc::poll(&mut p, 1, IDLE_MS) };
        if n < 0 && errno() == libc::EINTR {
            continue;
        }
        if n != 1 {
            return -1;
        }
        break;
    }
    let mut hb = [0u8; HDR];
    let mut cbuf = [0u64; CMSG_BUF / 8];
    let mut fds = [-1i32; NFDS];
    let mut got_fds = 0usize;
    // SAFETY: a msghdr over our buffers; the control data is parsed within cbuf.
    let n = unsafe {
        let mut iov = libc::iovec {
            iov_base: hb.as_mut_ptr().cast(),
            iov_len: HDR,
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = CMSG_BUF as _;
        let n = libc::recvmsg(fd, &mut msg, libc::MSG_WAITALL);
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let k = ((*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize) / 4;
                let data = libc::CMSG_DATA(c).cast::<i32>();
                for i in 0..k {
                    let f = data.add(i).read_unaligned();
                    if got_fds < NFDS {
                        fds[got_fds] = f;
                        got_fds += 1;
                    } else {
                        libc::close(f);
                    }
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        n
    };
    let close_fds = |fds: &[i32]| {
        for &f in fds {
            if f >= 0 {
                // SAFETY: received descriptors we own.
                unsafe { libc::close(f) };
            }
        }
    };
    if n != HDR as isize {
        close_fds(&fds);
        return -1;
    }
    let h = Header::parse(&hb);
    if !h.valid() || got_fds != h.nfds as usize {
        close_fds(&fds);
        return -1;
    }
    match decode(fd, &h, &fds, out) {
        Some(()) => 0,
        None => {
            close_fds(&fds);
            -1
        }
    }
}

fn decode(fd: i32, h: &Header, fds: &[i32; NFDS], out: &mut SpareReq) -> Option<()> {
    let blob = h.blob as usize;
    let nvec = h.argc as usize + 1 + h.envc as usize + 2;
    let extra = 64; // the WINESERVERSOCKET string
    let bytes = (blob + extra + nvec * size_of::<*mut c_char>()).next_multiple_of(16384);
    let mem = map(bytes);
    if mem.is_null() {
        return None;
    }
    // SAFETY: bytes of mapping, ours forever (it becomes argv/environ): the pointer vectors
    // first (page aligned), then the WINESERVERSOCKET string, then the strings.
    let all = unsafe { core::slice::from_raw_parts_mut(mem, bytes) };
    let (vecs, rest) = all.split_at_mut(nvec * size_of::<*mut c_char>());
    let (sock, rest) = rest.split_at_mut(extra);
    let data = &mut rest[..blob];
    if !read_all(fd, data) || (blob > 0 && data[blob - 1] != 0) {
        // SAFETY: our mapping.
        unsafe { libc::munmap(mem.cast(), bytes) };
        return None;
    }
    if data.iter().filter(|&&b| b == 0).count() != (h.argc + h.envc) as usize {
        // SAFETY: our mapping.
        unsafe { libc::munmap(mem.cast(), bytes) };
        return None;
    }
    let vec = vecs.as_mut_ptr().cast::<*mut c_char>();
    // assign the received descriptors to their roles
    let mut fd_of = [-1i32; NFDS];
    let mut k = 0;
    fd_of[0] = fds[k];
    k += 1;
    for (slot, flag) in [(1, F_STDIN), (2, F_STDOUT), (3, F_STDERR), (4, F_CWD)] {
        if h.flags & flag != 0 {
            fd_of[slot] = fds[k];
            k += 1;
        }
    }
    // "WINESERVERSOCKET=<n>"
    let name = b"WINESERVERSOCKET=";
    sock[..name.len()].copy_from_slice(name);
    let mut n = name.len();
    let mut digits = [0u8; 12];
    let mut d = 0;
    let mut v = fd_of[0] as u32;
    loop {
        digits[d] = b'0' + (v % 10) as u8;
        d += 1;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    while d > 0 {
        d -= 1;
        sock[n] = digits[d];
        n += 1;
    }
    sock[n] = 0;
    let sock_ptr = sock.as_mut_ptr().cast::<c_char>();
    // SAFETY: vec has nvec slots; the strings are inside data.
    unsafe {
        let base = data.as_mut_ptr();
        let mut off = 0usize;
        let mut slot = 0usize;
        for _ in 0..h.argc {
            *vec.add(slot) = base.add(off).cast();
            off += libc::strlen(base.add(off).cast()) + 1;
            slot += 1;
        }
        *vec.add(slot) = ptr::null_mut();
        slot += 1;
        let envp = vec.add(slot);
        let mut have_sock = false;
        for _ in 0..h.envc {
            let s = base.add(off);
            let len = libc::strlen(s.cast());
            let mut p = s.cast::<c_char>();
            if len >= name.len() && core::slice::from_raw_parts(s, name.len()) == name {
                p = sock_ptr;
                have_sock = true;
            }
            *vec.add(slot) = p;
            off += len + 1;
            slot += 1;
        }
        if !have_sock {
            *vec.add(slot) = sock_ptr;
            slot += 1;
        }
        *vec.add(slot) = ptr::null_mut();
        out.argc = h.argc as i32;
        out.argv = vec;
        out.envp = envp;
    }
    out.flags = h.flags;
    out.sigmask = h.sigmask;
    out.fds = fd_of;
    Some(())
}

/// In a claimed spare: make `new` (count `new_argc`) its arguments the way an exec'd loader has
/// them: the strings copied into the argument area the spare was started with (`old`, count
/// `old_argc`, contiguous: what `ps` shows), the rest of the area zeroed, and `old`'s pointers
/// set to the copies, so Wine's own `rebuild_argv`/`prepend_argv` rewrite that area in place as
/// in any process. 1 if done; 0 (nothing changed) when the area is not contiguous or too small:
/// the caller then uses `new` as it is.
///
/// # Safety
/// `old` holds `old_argc` + 1 slots, `new` `new_argc` NUL-terminated strings.
pub unsafe fn place_args(
    old: *mut *mut c_char,
    old_argc: i32,
    new: *const *mut c_char,
    new_argc: i32,
) -> i32 {
    if old_argc < 1 || new_argc < 1 || new_argc > old_argc {
        return 0;
    }
    // SAFETY: caller contract.
    unsafe {
        let start = *old;
        let mut end = start;
        for i in 0..old_argc as usize {
            let s = *old.add(i);
            if s != end {
                return 0; // not one contiguous area: leave it
            }
            end = s.add(libc::strlen(s) + 1);
        }
        let area = end.offset_from(start) as usize;
        let need: usize = (0..new_argc as usize)
            .map(|i| libc::strlen(*new.add(i)) + 1)
            .sum();
        if need > area {
            return 0;
        }
        let mut w = 0usize;
        for i in 0..new_argc as usize {
            let s = *new.add(i);
            let len = libc::strlen(s);
            ptr::copy_nonoverlapping(s, start.add(w), len + 1);
            *old.add(i) = start.add(w);
            w += len + 1;
        }
        ptr::write_bytes(start.add(w), 0, area - w);
        *old.add(new_argc as usize) = ptr::null_mut();
        1
    }
}

/// Spares claimed, started and failed (claims that fell back) by this process.
pub fn counts() -> (u64, u64, u64) {
    (
        CLAIMED.load(Ordering::Relaxed),
        STARTED.load(Ordering::Relaxed),
        FAILED.load(Ordering::Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CStr, CString};

    fn strs(v: *mut *mut c_char, n: usize) -> Vec<String> {
        (0..n)
            .map(|i| {
                // SAFETY: callers pass a vector of at least `n` NUL-terminated strings (`wait` decoded it).
                unsafe { CStr::from_ptr(*v.add(i)) }
                    .to_str()
                    .unwrap()
                    .to_string()
            })
            .collect()
    }

    #[test]
    fn request_round_trip() {
        let mut sv = [0i32; 2];
        assert_eq!(
            // SAFETY: `sv` is a live 2-int array for socketpair's two descriptors.
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) },
            0
        );
        let mut p = [0i32; 2];
        // SAFETY: `p` is a live 2-int array for pipe's two descriptors.
        assert_eq!(unsafe { libc::pipe(p.as_mut_ptr()) }, 0);
        // SAFETY: a NUL-terminated literal path.
        let dir = unsafe { libc::open(c"/usr".as_ptr(), libc::O_RDONLY) };
        let a0 = CString::new("/loader/wine").unwrap();
        let a1 = CString::new("C:\\app.exe").unwrap();
        let big = CString::new("x".repeat(100_000)).unwrap(); // bigger than the socket buffer
        let argv = [
            a0.as_ptr() as usize,
            a1.as_ptr() as usize,
            big.as_ptr() as usize,
            0,
        ];
        let env_base = [
            c"KEEP=1".as_ptr() as usize,
            c"WINESERVERSOCKET=99".as_ptr() as usize,
            c"DROP=1".as_ptr() as usize,
            0,
        ];
        let set = [c"DROP".as_ptr() as usize, c"NEW=yes".as_ptr() as usize, 0];
        let (s0, p0, p1) = (sv[0], p[0], p[1]);
        let sender = std::thread::spawn(move || {
            let mut argv = argv;
            let req = VmmSpawn {
                paths: ptr::null(),
                argv: argv.as_mut_ptr().cast(),
                envp: env_base.as_ptr().cast(),
                env_set: set.as_ptr().cast(),
                stdin_fd: -1,
                stdout_fd: p1,
                close_fds: [-1, -1],
                cwd_fd: dir,
                flags: crate::spawn::NEW_SESSION,
                stderr_fd: -1,
            };
            // SAFETY: `req` meets VmmSpawn's contract: argv/envp/env_set are NULL-terminated vectors of NUL-terminated strings that the test keeps alive until after `join`.
            unsafe { send_request(s0, &req, p0, 2, 0x10) }
        });
        // SAFETY: SpareReq is plain C data (integers and pointers); all-zero is a valid value.
        let mut out: SpareReq = unsafe { core::mem::zeroed() };
        assert_eq!(wait(sv[1], &mut out), 0);
        assert!(sender.join().unwrap());
        drop((a0, a1, big));
        assert_eq!(out.argc, 3);
        let args = strs(out.argv, 3);
        assert_eq!(args[..2], ["/loader/wine", "C:\\app.exe"]);
        assert_eq!(args[2].len(), 100_000);
        let mut n = 0;
        // SAFETY: `wait` succeeded, so `out.envp` is a NULL-terminated vector; the loop stops at the NULL.
        while !unsafe { *out.envp.add(n) }.is_null() {
            n += 1;
        }
        let env = strs(out.envp, n);
        // WINESERVERSOCKET names the descriptor the spare received for the server socket
        assert_eq!(
            env,
            [
                "KEEP=1".to_string(),
                format!("WINESERVERSOCKET={}", out.fds[0]),
                "NEW=yes".into()
            ]
        );
        assert_eq!(out.flags, F_SETSID | F_STDOUT | F_STDERR | F_CWD);
        assert_eq!(out.sigmask, 0x10);
        assert!(
            out.fds
                .iter()
                .enumerate()
                .all(|(i, &f)| (f >= 0) == (i != 1))
        );
        // the received stdout is the pipe
        assert_eq!(
            // SAFETY: a 2-byte static buffer for a 2-byte write to a received descriptor.
            unsafe { libc::write(out.fds[2], b"hi".as_ptr().cast(), 2) },
            2
        );
        let mut b = [0u8; 2];
        // SAFETY: `b` is a live 2-byte array for a 2-byte read.
        assert_eq!(unsafe { libc::read(p[0], b.as_mut_ptr().cast(), 2) }, 2);
        assert_eq!(&b, b"hi");
    }

    #[test]
    fn malformed_or_idle_requests_are_refused() {
        let mut sv = [0i32; 2];
        assert_eq!(
            // SAFETY: `sv` is a live 2-int array for socketpair's two descriptors.
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) },
            0
        );
        let bad = Header {
            magic: MAGIC,
            version: 2,
            argc: 1,
            nfds: 1,
            ..Default::default()
        };
        assert!(send_header(sv[0], &bad, &[0]));
        // SAFETY: SpareReq is plain C data (integers and pointers); all-zero is a valid value.
        let mut out: SpareReq = unsafe { core::mem::zeroed() };
        assert_eq!(wait(sv[1], &mut out), -1);
        // EOF: the creator went away
        // SAFETY: closes a descriptor this test opened, once.
        unsafe { libc::close(sv[0]) };
        assert_eq!(wait(sv[1], &mut out), -1);
        // SAFETY: a NUL-terminated literal.
        assert_eq!(unsafe { spare_fd(c"12:mvsp1".as_ptr()) }, 12);
        for v in [
            c"12".as_ptr(),
            c"x:mvsp1".as_ptr(),
            c":mvsp1".as_ptr(),
            c"3:other".as_ptr(),
            ptr::null(),
        ] {
            // SAFETY: each `v` is NULL or a NUL-terminated literal, as spare_fd requires.
            assert_eq!(unsafe { spare_fd(v) }, -1);
        }
    }

    #[test]
    fn place_args_rewrites_the_area_in_place() {
        // a contiguous area like the kernel's: "wine\0" + 16 spaces + 3 empty strings
        let mut area = b"wine\0".to_vec();
        area.extend_from_slice(&[b' '; 16]);
        area.extend_from_slice(&[0, 0, 0, 0]);
        let base = area.as_mut_ptr().cast::<c_char>();
        // SAFETY: every offset (5, 22, 23, 24) is inside the 25-byte `area` that `base` points to.
        let mut old = unsafe {
            [
                base,
                base.add(5),
                base.add(22),
                base.add(23),
                base.add(24),
                ptr::null_mut(),
            ]
        };
        let a = [c"wine".as_ptr(), c"C:\\a.exe".as_ptr(), c"-x".as_ptr()];
        let mut new: Vec<*mut c_char> = a.iter().map(|p| *p as *mut c_char).collect();
        assert_eq!(
            // SAFETY: `old` has 6 slots (5 + 1) into `area`; `new` holds 3 NUL-terminated literals.
            unsafe { place_args(old.as_mut_ptr(), 5, new.as_mut_ptr(), 3) },
            1
        );
        let s: Vec<&[u8]> = area.split(|&b| b == 0).collect();
        assert_eq!(&s[..4], &[&b"wine"[..], b"C:\\a.exe", b"-x", b""]);
        assert!(area[19..].iter().all(|&b| b == 0));
        // SAFETY: place_args pointed old[1] at a NUL-terminated copy inside the live `area`.
        assert_eq!(unsafe { CStr::from_ptr(old[1]) }.to_bytes(), b"C:\\a.exe");
        assert!(old[3].is_null());
        // too long for the area: nothing changes
        let long = CString::new("y".repeat(64)).unwrap();
        new[2] = long.as_ptr() as *mut c_char;
        let before = area.clone();
        assert_eq!(
            // SAFETY: `old` has more than 3 + 1 slots; `new` holds 3 NUL-terminated strings, all alive.
            unsafe { place_args(old.as_mut_ptr(), 3, new.as_mut_ptr(), 3) },
            0
        );
        assert_eq!(area, before);
    }
}
