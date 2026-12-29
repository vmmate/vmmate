// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! CON2 (docs/designs/con2-shm.md): shared memory the wineserver makes and hands to its clients
//! as descriptors, which no client can resize and, for a read-only object, cannot write.
//!
//! CON4 (docs/designs/con4-srv-shm.md) moved this module here from vmmate-nt, which re-exports it:
//! vmmate-server makes objects too (the registry mirror, the request ring, the user mirror) and
//! must not depend on vmmate-nt, while the wineserver and ntdll keep one object table and one
//! stash (one crate instance in vmmate-ntmem's staticlib). The native vmmate-server process
//! links it as well.
//!
//! - **macOS:** a POSIX shm object, sized once (XNU `pshm_truncate` refuses every later
//!   ftruncate with EINVAL, and its backing is anonymous memory, never a file that can shrink
//!   under a mapping), unlinked before anyone else can know its name. A read-only object's kept
//!   descriptor comes from a second `shm_open(O_RDONLY)` before the unlink: `pshm_mmap` refuses
//!   PROT_WRITE to it and drops VM_PROT_WRITE from the mapping's maximum, so `mprotect` cannot
//!   add it back. Names start with `/mvg` (the sandbox's only shm prefix, policy.rs IPC_PREFIX).
//! - **Linux** (crate tests): a memfd sealed against shrinking and growing. A read-only object is
//!   also sealed F_SEAL_FUTURE_WRITE once the creator mapped it, because a read-only memfd can be
//!   reopened read-write through `/proc/self/fd`: the seal refuses every later writable mapping
//!   and write(2), whatever the descriptor.
//!
//! The server keeps one descriptor per object (close-on-exec) and sends it on a client's fd
//! socket ([`fd`], vmmate-nt's `vmm_shared_fd`, request `vmm_shared_fds`); the client maps it
//! ([`map_fd`]) and closes it at once.

use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicUsize, Ordering};

pub mod batch;

/// Mapping granule (Apple Silicon pages are 16 KiB): objects are sized in whole pages.
pub const PAGE: usize = 16 * 1024;

/// An object the server made, mapped read-write in the server.
pub struct Obj {
    pub base: *mut u8,
    pub len: usize,
    /// the descriptor clients get: read-only for a read-only object, else read-write
    pub fd: i32,
}

/// The tag of object `n`'s descriptor on the fd socket: `FD_TAG | n`, never a handle (handles are
/// multiples of 4), nor patch 0065's VMM_PUSH_TAG, nor `vmm_lock_area`'s 1.
pub const FD_TAG: u32 = 0x7fff_0000;

/// Objects the server hands out (bit `n - 1` of the request's mask).
pub mod tag {
    /// CON1's ring: the header object (routing table, server lines), read-only for clients
    pub const CONRING_HDR: u32 = 1;
    /// CON1's ring: the slots (writers' and conhost's lines, data), read-write
    pub const CONRING_DATA: u32 = 2;
    /// CON3: K2's handle mirror (obj/layout.rs), read-write
    pub const HANDLES: u32 = 3;
    /// CON3: K5.3b's view queues (section/views.rs), read-write
    pub const VIEWS: u32 = 4;
    /// CON3: the write end of the mirror's doorbell pipe (the server keeps the read end)
    pub const BELL: u32 = 5;
    /// CON4: vmmate-server's registry mirror (layout.rs), read-only for clients
    pub const REGISTRY: u32 = 6;
    /// CON4: the native vmmate-server's request ring (proto.rs), read-write
    pub const SRV_RING: u32 = 7;
    /// CON4: the user mirror (user.rs), read-only for clients
    pub const USER: u32 = 8;
    /// CON4: the user mirror's per-thread slots (user.rs `RW_SIZE`), read-write
    pub const USER_RW: u32 = 9;
    /// CON4: the server's switch in the hand-off. A switch-on wineserver always sends this tag
    /// (a descriptor of /dev/null, never used); a switch-off one never has it.
    pub const SRV_SHM_ON: u32 = 10;
    /// CON4: the server's registry family in the hand-off: sent, as tag 10, exactly
    /// when its switch is on and `VMMATE_NT_OFF=srv_shm_registry` is not set there.
    pub const SRV_SHM_REGISTRY: u32 = 11;
    /// TOK1: the wineserver's words (vmmate-nt obj/words.rs: the token words and the
    /// debug word), read-only for clients. Made whatever `VMMATE_SRV_SHM` says, so it is not in
    /// [`SRV_SHM_MASK`]: every process that uses the handle mirror asks for it.
    pub const SRV_WORDS: u32 = 12;
    pub const MAX: u32 = 12;
    /// Every object a process with `VMMATE_SRV_SHM=1` may use (CON3's and CON4's; CON1's ring
    /// objects are added by vmmate-nt when the ring is wanted).
    pub const SRV_SHM_MASK: u32 = bit(HANDLES)
        | bit(VIEWS)
        | bit(BELL)
        | bit(REGISTRY)
        | bit(SRV_RING)
        | bit(USER)
        | bit(USER_RW)
        | bit(SRV_SHM_ON)
        | bit(SRV_SHM_REGISTRY);

    /// The request mask bit of object `tag`.
    pub const fn bit(tag: u32) -> u32 {
        1 << (tag - 1)
    }
}

static FDS: [AtomicI32; tag::MAX as usize] = [const { AtomicI32::new(-1) }; tag::MAX as usize];

// ---------------------------------------------------------------- client side (ntdll)

/// Descriptors the server sent this process and nobody took yet, by tag.
static STASH: [AtomicI32; tag::MAX as usize] = [const { AtomicI32::new(-1) }; tag::MAX as usize];
/// ntdll's fetch ([`FetchFn`]), 0 before [`vmm_shared_fds_hook`].
static HOOK: AtomicUsize = AtomicUsize::new(0);
/// The process asked once already (one request per process start).
static FETCHED: AtomicBool = AtomicBool::new(false);

/// ntdll's fetch (`vmm_shared_fds_fetch_fn`): sends `vmm_shared_fds` with `mask`, hands each
/// descriptor to [`vmm_shared_fd_put`], returns the reply's `sent`.
pub type FetchFn = unsafe extern "C" fn(mask: u32) -> u32;

/// ntdll, at start (single-threaded): the function that asks the server for its objects
/// (vmmate-nt's `vmm_shared_fds_hook`).
pub fn hook(fetch: Option<FetchFn>) {
    HOOK.store(fetch.map_or(0, |f| f as usize), Ordering::Release);
}

/// ntdll's fetch: the server sent `fd` for object `tag` (kept until [`take`] or
/// [`close_all`]; a second one for the same tag, or an unknown tag, is closed).
pub fn put(tag: u32, fd: i32) {
    if fd < 0 {
        return;
    }
    match (tag as usize).checked_sub(1).and_then(|i| STASH.get(i)) {
        Some(s)
            if s.compare_exchange(-1, fd, Ordering::AcqRel, Ordering::Acquire)
                .is_ok() => {}
        // SAFETY: a descriptor the caller handed over.
        _ => unsafe {
            libc::close(fd);
        },
    }
}

/// The descriptor of object `tag` the server sent, now the caller's (-1: none).
pub fn take(tag: u32) -> i32 {
    (tag as usize)
        .checked_sub(1)
        .and_then(|i| STASH.get(i))
        .map_or(-1, |s| s.swap(-1, Ordering::AcqRel))
}

/// ntdll, the end of process setup: closes every descriptor nobody took.
pub fn close_all() {
    for t in 1..=tag::MAX {
        let fd = take(t);
        if fd >= 0 {
            // SAFETY: a descriptor this module owned.
            unsafe { libc::close(fd) };
        }
    }
}

/// Asks the server for the objects in `mask` unless this process asked already (one request
/// per process start; later calls do nothing, so the first caller's mask must name every object
/// the process may use: vmmate-nt's `fetch_once`, or [`tag::SRV_SHM_MASK`]). The server's
/// words ([`tag::SRV_WORDS`]) are asked for by every caller, so they never depend on which
/// caller comes first.
pub fn fetch_mask(mask: u32) {
    if FETCHED.swap(true, Ordering::AcqRel) {
        return;
    }
    let mut mask = mask | tag::bit(tag::SRV_WORDS);
    if batch::on() {
        mask |= batch::BATCH;
    }
    let h = HOOK.load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: HOOK only ever holds a FetchFn ([`hook`]), which ntdll calls with no lock held
        // (process setup, single-threaded).
        unsafe {
            let f: FetchFn = core::mem::transmute(h);
            f(mask);
        }
    }
}

/// Tests (this crate's and vmmate-nt's): forget what this process fetched.
#[doc(hidden)]
pub fn reset_client_for_tests() {
    close_all();
    FETCHED.store(false, Ordering::Release);
    HOOK.store(0, Ordering::Release);
}

/// Server: object `tag` is `fd` from now on (kept for the server's life).
pub fn publish(tag: u32, fd: i32) {
    if let Some(s) = (tag as usize).checked_sub(1).and_then(|i| FDS.get(i)) {
        s.store(fd, Ordering::Release);
    }
}

/// wineserver, request `vmm_shared_fds` (vmmate-nt's `vmm_shared_fd`): the descriptor to send
/// for object `tag` (the server keeps it: send, never close), -1 when that object does not exist.
pub fn fd(tag: u32) -> i32 {
    let reported = match tag {
        tag::SRV_SHM_ON => Some(srv_shm()),
        tag::SRV_SHM_REGISTRY => Some(family_on(Family::Registry)),
        _ => None,
    };
    if let Some(on) = reported {
        return if on { switch_fd() } else { -1 };
    }
    (tag as usize)
        .checked_sub(1)
        .and_then(|i| FDS.get(i))
        .map_or(-1, |s| s.load(Ordering::Acquire))
}

/// The descriptor a switch-on wineserver sends as [`tag::SRV_SHM_ON`] and
/// [`tag::SRV_SHM_REGISTRY`]: /dev/null, opened once and
/// kept (-1 if it cannot be opened: the client then fails its start, the loud side).
fn switch_fd() -> i32 {
    static FD: AtomicI32 = AtomicI32::new(-1);
    let fd = FD.load(Ordering::Acquire);
    if fd >= 0 {
        return fd;
    }
    // SAFETY: plain open of a constant NUL-terminated path.
    let new = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if new < 0 {
        return -1;
    }
    match FD.compare_exchange(-1, new, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => new,
        Err(old) => {
            // SAFETY: our own descriptor, not kept.
            unsafe { libc::close(new) };
            old
        }
    }
}

/// Creates an object of `len` bytes (whole pages) and maps it read-write here. `read_only`: the
/// kept descriptor ([`Obj::fd`]) cannot write or give a writable mapping. None on any failure.
pub fn create(len: usize, read_only: bool) -> Option<Obj> {
    #[cfg(test)]
    if tests::FAIL_CREATE.with(|f| f.get()) {
        return None;
    }
    if len == 0 || !len.is_multiple_of(PAGE) {
        return None;
    }
    let (rw, ro) = open_pair(read_only)?;
    // SAFETY: plain libc calls on descriptors this function owns.
    unsafe {
        let fail = |a: i32, b: i32| {
            libc::close(a);
            if b >= 0 {
                libc::close(b);
            }
            None
        };
        if libc::ftruncate(rw, len as libc::off_t) != 0 || !seal(rw, SEAL_SIZE) {
            return fail(rw, ro);
        }
        let p = libc::mmap(
            core::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            rw,
            0,
        );
        if p == libc::MAP_FAILED {
            return fail(rw, ro);
        }
        let fd = if read_only {
            let ro = if ro >= 0 { ro } else { reopen_read_only(rw) };
            libc::close(rw);
            ro
        } else if seal(rw, SEAL_DONE) {
            rw
        } else {
            libc::close(rw);
            -1
        };
        if fd < 0 {
            libc::munmap(p, len);
            return None;
        }
        Some(Obj {
            base: p.cast(),
            len,
            fd,
        })
    }
}

#[cfg(target_os = "linux")]
const SEAL_SIZE: i32 = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW;
#[cfg(target_os = "linux")]
const SEAL_DONE: i32 = libc::F_SEAL_SEAL;
#[cfg(not(target_os = "linux"))]
const SEAL_SIZE: i32 = 0;
#[cfg(not(target_os = "linux"))]
const SEAL_DONE: i32 = 0;

/// Adds seals (Linux; a no-op elsewhere, where the object's own rules hold).
fn seal(fd: i32, seals: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain fcntl on a descriptor the caller owns.
        unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) == 0 }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (fd, seals);
        true
    }
}

/// The object's read-write descriptor and, on macOS for a read-only object, its read-only one
/// (taken before the name goes; -1 otherwise).
#[cfg(target_os = "linux")]
fn open_pair(_read_only: bool) -> Option<(i32, i32)> {
    // SAFETY: a NUL-terminated name; the descriptor is returned to the caller.
    let fd = unsafe {
        libc::memfd_create(
            c"vmmate-shm".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    (fd >= 0).then_some((fd, -1))
}

#[cfg(not(target_os = "linux"))]
fn open_pair(read_only: bool) -> Option<(i32, i32)> {
    for _ in 0..8 {
        let mut name = [0u8; 32];
        name[..4].copy_from_slice(b"/mvg");
        for b in name[4..28].iter_mut() {
            // SAFETY: plain libc call.
            *b = b"0123456789abcdef"[(unsafe { libc::arc4random() } & 15) as usize];
        }
        // SAFETY: a NUL-terminated name of 28 bytes (PSHMNAMLEN is 31); descriptors returned.
        unsafe {
            let rw = libc::shm_open(
                name.as_ptr().cast(),
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600 as libc::c_uint,
            );
            if rw < 0 {
                if *libc::__error() == libc::EEXIST {
                    continue;
                }
                return None;
            }
            let ro = if read_only {
                libc::shm_open(name.as_ptr().cast(), libc::O_RDONLY, 0 as libc::c_uint)
            } else {
                -1
            };
            libc::shm_unlink(name.as_ptr().cast());
            libc::fcntl(rw, libc::F_SETFD, libc::FD_CLOEXEC);
            if read_only {
                if ro < 0 {
                    libc::close(rw);
                    return None;
                }
                libc::fcntl(ro, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            return Some((rw, ro));
        }
    }
    None
}

/// Linux: seal against every later writable use, then a read-only descriptor of the same object.
#[cfg(target_os = "linux")]
fn reopen_read_only(rw: i32) -> i32 {
    if !seal(rw, libc::F_SEAL_FUTURE_WRITE | libc::F_SEAL_SEAL) {
        return -1;
    }
    let mut path = *b"/proc/self/fd/\0\0\0\0\0\0\0\0\0\0\0";
    let mut num = [0u8; 20];
    let d = dec(rw as u64, &mut num);
    path[14..14 + d.len()].copy_from_slice(d);
    // SAFETY: a NUL-terminated path.
    unsafe { libc::open(path.as_ptr().cast(), libc::O_RDONLY | libc::O_CLOEXEC) }
}

#[cfg(not(target_os = "linux"))]
fn reopen_read_only(_rw: i32) -> i32 {
    -1
}

/// Server: an anonymous pipe for a doorbell, both ends close-on-exec and non-blocking: (read end,
/// kept by the server; write end, handed to clients). None on failure.
pub fn bell_pipe() -> Option<(i32, i32)> {
    let mut p = [-1i32; 2];
    // SAFETY: plain libc calls on descriptors this function owns.
    unsafe {
        if libc::pipe(p.as_mut_ptr()) != 0 {
            return None;
        }
        for fd in p {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            if fl < 0
                || libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK) != 0
                || libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) != 0
            {
                libc::close(p[0]);
                libc::close(p[1]);
                return None;
            }
        }
    }
    Some((p[0], p[1]))
}

/// Client: maps `len` bytes of a descriptor the server sent (`write`: read-write, else read-only)
/// and closes the descriptor in every case. None: too small, not sealed (Linux), or no mapping.
///
/// # Safety
/// `fd` is a descriptor this process owns (it is closed).
pub unsafe fn map_fd(fd: i32, len: usize, write: bool) -> Option<*mut u8> {
    if fd < 0 {
        return None;
    }
    // SAFETY: plain libc calls on the caller's descriptor, closed before returning.
    unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        let ok = libc::fstat(fd, &mut st) == 0 && st.st_size as u64 >= len as u64 && sealed(fd);
        let prot = libc::PROT_READ | if write { libc::PROT_WRITE } else { 0 };
        let p = if ok {
            libc::mmap(core::ptr::null_mut(), len, prot, libc::MAP_SHARED, fd, 0)
        } else {
            libc::MAP_FAILED
        };
        libc::close(fd);
        (p != libc::MAP_FAILED).then_some(p.cast())
    }
}

/// A descriptor another process sent as an object: at least `len` bytes, unresizable (Linux:
/// sealed), and writable only when `write` (a read-only object's descriptor must be O_RDONLY).
pub fn usable(fd: i32, len: usize, write: bool) -> bool {
    if fd < 0 {
        return false;
    }
    // SAFETY: plain fstat and fcntl on the caller's descriptor.
    unsafe {
        let mut st: libc::stat = core::mem::zeroed();
        let mode = libc::fcntl(fd, libc::F_GETFL);
        libc::fstat(fd, &mut st) == 0
            && st.st_mode & libc::S_IFMT != libc::S_IFDIR
            && st.st_size as u64 >= len as u64
            && sealed(fd)
            && mode >= 0
            && (mode & libc::O_ACCMODE) == if write { libc::O_RDWR } else { libc::O_RDONLY }
    }
}

/// Linux: the object can no longer shrink (macOS: always, once sized).
fn sealed(fd: i32) -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: plain fcntl.
        let s = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
        s >= 0 && s & libc::F_SEAL_SHRINK != 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = fd;
        true
    }
}

// ---------------------------------------------------------------- CON4: the switch, both sides

/// Object families CON4 hands out; each has its kill switch (`VMMATE_NT_OFF=<key>`), read by the
/// servers **and** the clients, so a killed family is back to its files in the whole environment
/// (the native server's ring cannot be off in a client while that server owns the registry).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Family {
    /// the registry mirror (tag 6), the native server's ring (tag 7) and the controller's snapshot
    Registry,
    /// the user mirror and its slots (tags 8, 9)
    User,
}

impl Family {
    pub const fn key(self) -> &'static [u8] {
        match self {
            Family::Registry => b"srv_shm_registry",
            Family::User => b"srv_shm_user",
        }
    }

    const fn bit(self) -> u8 {
        match self {
            Family::Registry => 2,
            Family::User => 4,
        }
    }
}

fn trim(v: &[u8]) -> &[u8] {
    let s = v
        .iter()
        .position(|c| !c.is_ascii_whitespace())
        .unwrap_or(v.len());
    let e = v
        .iter()
        .rposition(|c| !c.is_ascii_whitespace())
        .map_or(s, |e| e + 1);
    &v[s..e]
}

/// The decision from an environment (`get`: a variable's bytes): bit 0 the switch
/// (vmmate-nt config.rs `srv_shm`, same rules: `VMMATE_NT` not `0`/`off`, then
/// `VMMATE_SRV_SHM`, trimmed, not `0`: on by default), then one bit per family that
/// is on (the switch and not named in `VMMATE_NT_OFF`, whose `all`, `1` or `*` names every key).
pub fn decide<'e>(get: &dyn Fn(&str) -> Option<&'e [u8]>) -> u8 {
    let nt_off = get("VMMATE_NT")
        .map(trim)
        .is_some_and(|v| v == b"0" || v.eq_ignore_ascii_case(b"off"));
    let on = !nt_off && get("VMMATE_SRV_SHM").map(trim) != Some(b"0");
    if !on {
        return 0;
    }
    let off = trim(get("VMMATE_NT_OFF").unwrap_or(b""));
    let mut d = 1;
    for f in [Family::Registry, Family::User] {
        if !named_off(off, f.key()) {
            d |= f.bit();
        }
    }
    d
}

/// Does a `VMMATE_NT_OFF` value (trimmed) name `key`: in its comma or space list, or every key
/// (`all`, `1`, `*`)?
pub(crate) fn named_off(off: &[u8], key: &[u8]) -> bool {
    off.eq_ignore_ascii_case(b"all")
        || off == b"1"
        || off == b"*"
        || off
            .split(|&c| c == b',' || c == b' ')
            .any(|x| trim(x) == key)
}

/// A variable of this process's environment by name (names up to 31 bytes), read with getenv.
pub(crate) fn env(name: &str) -> Option<&'static [u8]> {
    let mut buf = [0u8; 32];
    let n = name.len().min(31);
    buf[..n].copy_from_slice(&name.as_bytes()[..n]);
    // SAFETY: a NUL-terminated name; the value is read at once (the environment is set up
    // before the first caller: process or server start, single-threaded).
    let p = unsafe { libc::getenv(buf.as_ptr().cast()) };
    if p.is_null() {
        return None;
    }
    // SAFETY: getenv returns a NUL-terminated string that lives in the environment.
    Some(unsafe { core::ffi::CStr::from_ptr(p) }.to_bytes())
}

/// This process's decision ([`decide`] over its environment), made once: 0x80 marks it made.
static DECISION: AtomicU8 = AtomicU8::new(0);

fn decision() -> u8 {
    let d = DECISION.load(Ordering::Acquire);
    if d != 0 {
        return d;
    }
    let d = decide(&env) | 0x80;
    DECISION.store(d, Ordering::Release);
    d
}

/// `VMMATE_SRV_SHM=1` in this process (the server's own decision too: the wineserver and the
/// native server read the environment they share with every client).
pub fn srv_shm() -> bool {
    decision() & 1 != 0
}

/// This environment's decision: bit 1 the switch, then each family's bit (srvshm's `SWITCH`,
/// `REGISTRY`).
pub fn decision_bits() -> u8 {
    decision() & 0x7f
}

/// Is CON4's `f` in shared memory in this environment?
pub fn family_on(f: Family) -> bool {
    decision() & f.bit() != 0
}

/// An environment lookup: a variable's value by name.
pub type EnvGet<'f, 'e> = &'f dyn Fn(&str) -> Option<&'e [u8]>;

/// Tests: decide as if the environment were `get` until the returned guard drops (then from the
/// environment again, also when the test panics).
#[cfg(test)]
#[must_use]
pub fn set_decision_for_tests(get: EnvGet<'_, '_>) -> DecisionForTests {
    DECISION.store(decide(get) | 0x80, Ordering::Release);
    DecisionForTests
}

/// [`set_decision_for_tests`]'s guard: the next decision is the environment's again.
#[cfg(test)]
pub struct DecisionForTests;

#[cfg(test)]
impl Drop for DecisionForTests {
    fn drop(&mut self) {
        DECISION.store(0, Ordering::Release);
    }
}

/// `len` rounded up to whole pages (the layouts' sizes are not all 16 KiB multiples).
pub const fn round_up(len: usize) -> usize {
    len.div_ceil(PAGE) * PAGE
}

// ---------------------------------------------------------------- CON4: descriptors over a socket

/// Sends `byte` with `fds` attached (SCM_RIGHTS) on a connected UNIX stream socket. The
/// descriptors stay the caller's. True when the byte went out.
pub fn send_with_fds(sock: i32, byte: u8, fds: &[i32]) -> bool {
    const MAX: usize = 4;
    if fds.len() > MAX {
        return false;
    }
    let mut data = [byte];
    #[repr(C, align(8))]
    struct Cmsg([u8; 64]);
    let mut cbuf = Cmsg([0; 64]);
    // SAFETY: msghdr and the control buffer are locals sized for MAX descriptors (CMSG_SPACE of
    // 16 bytes is at most 32 on both hosts); sendmsg reads them only.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        if !fds.is_empty() {
            let bytes = (fds.len() * 4) as u32;
            msg.msg_control = cbuf.0.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(bytes) as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(bytes) as _;
            core::ptr::copy_nonoverlapping(
                fds.as_ptr(),
                libc::CMSG_DATA(c).cast::<i32>(),
                fds.len(),
            );
        }
        loop {
            let r = libc::sendmsg(sock, &msg, 0);
            if r == 1 {
                return true;
            }
            if r < 0 && *errno() == libc::EINTR {
                continue;
            }
            return false;
        }
    }
}

#[cfg(target_os = "linux")]
fn errno() -> *mut i32 {
    // SAFETY: plain libc call.
    unsafe { libc::__errno_location() }
}

#[cfg(not(target_os = "linux"))]
fn errno() -> *mut i32 {
    // SAFETY: plain libc call.
    unsafe { libc::__error() }
}

/// Waits up to `timeout_ms` for one byte on a UNIX stream socket and takes the descriptors that
/// came with it (close-on-exec, at most `out.len()`, at most 4; any beyond are closed). Returns
/// the byte and how many descriptors are in `out` (now the caller's), or None (timeout, end of
/// stream, error, truncated control data, more than one SCM_RIGHTS message; nothing is left open).
pub fn recv_with_fds(sock: i32, timeout_ms: i32, out: &mut [i32]) -> Option<(u8, usize)> {
    let mut pfd = libc::pollfd {
        fd: sock,
        events: libc::POLLIN,
        revents: 0,
    };
    let r = loop {
        // SAFETY: plain poll on a local pollfd.
        let r = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        // SAFETY: errno read right after the call.
        if r < 0 && unsafe { *errno() } == libc::EINTR {
            continue;
        }
        break r;
    };
    if r != 1 {
        return None;
    }
    let mut data = [0u8; 1];
    #[repr(C, align(8))]
    struct Cmsg([u8; 128]);
    let mut cbuf = Cmsg([0; 128]);
    #[cfg(target_os = "linux")]
    let flags = libc::MSG_CMSG_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = 0;
    // SAFETY: recvmsg into locals; every descriptor in the control data is either handed to the
    // caller through `out` or closed here.
    unsafe {
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut msg: libc::msghdr = core::mem::zeroed();
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cbuf.0.as_mut_ptr().cast();
        msg.msg_controllen = cbuf.0.len() as _;
        let n = loop {
            let n = libc::recvmsg(sock, &mut msg, flags);
            if n < 0 && *errno() == libc::EINTR {
                continue;
            }
            break n;
        };
        let (mut got, mut rights) = (0, 0);
        let mut c = if n >= 0 {
            libc::CMSG_FIRSTHDR(&msg)
        } else {
            core::ptr::null_mut()
        };
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                rights += 1;
                let p = libc::CMSG_DATA(c).cast::<i32>();
                // XNU copies a truncated header unchanged (cmsg_len past the buffer): read only
                // what the kernel wrote into cbuf
                let room = (msg.msg_controllen as usize)
                    .saturating_sub(p.cast::<u8>().offset_from(cbuf.0.as_ptr()) as usize);
                let len = ((*c).cmsg_len as usize)
                    .saturating_sub(libc::CMSG_LEN(0) as usize)
                    .min(room);
                for i in 0..len / 4 {
                    let fd = p.add(i).read_unaligned();
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    if got < out.len().min(4) {
                        out[got] = fd;
                        got += 1;
                    } else {
                        libc::close(fd);
                    }
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
        if n != 1 || msg.msg_flags & libc::MSG_CTRUNC != 0 || rights > 1 {
            for &fd in &out[..got] {
                libc::close(fd);
            }
            return None;
        }
        Some((data[0], got))
    }
}

#[cfg(target_os = "linux")]
fn dec(mut v: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    &buf[i..]
}

#[cfg(test)]
#[path = "shmobj/tests.rs"]
pub(crate) mod tests;
