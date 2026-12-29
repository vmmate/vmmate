// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-bstats/LICENSE)
//! The unix side: the process's counters table, each thread's row (a pthread key per module copy,
//! no Rust TLS: vmmate-nt is no_std), and the sampler thread that writes the `boundary:` line.
//!
//! Every module copy that counts (ntdll.so's Rust, the x86 emulator, the display core, audio) calls
//! [`open_from_env`] (or [`open`]) once. All of them map the same POSIX shared memory object,
//! `/mvgbs-<pid>-<start>` (hex; `start`: the process's start time from the kernel, so every
//! copy derives the same name and a reused pid gets a new object), and the first one to claim it
//! runs the sampler. On macOS a shared memory object has no filesystem path, so no Windows program
//! can reach it (through `z:` or otherwise) and truncate the pages the counting threads write. The
//! sampler's process unlinks it at exit. A process that ends without running its exit hooks (a
//! crash, or Wine's TerminateProcess / `wineserver -k`, which end it with `_exit`) leaves its 400 KB
//! until reboot: a diagnostic mode for our own runs.
//!
//! The Windows side's file is `$WINEPREFIX/drive_c/windows/vmmate/bstats/w<windows pid>.bstats`: the
//! sampler reads it with `pread` (never mapped, so its truncation cannot fault anything) once the
//! process's Windows pid is known ([`set_win_pid`]), and treats every value in it as hostile input
//! (a Windows program can write it): wrapping or saturating arithmetic only.

use crate::{
    COLS, KIND_PE, KIND_PROCESS, LineBuf, REQ_CODES, REQS_SHOWN, ROWS, Req, Row, SITES_SHOWN, SIZE,
    Site, TOP_VALS, Table, Top, format_line, format_req, format_site, format_top, reqs_top,
    set_table, table,
};
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU64, AtomicUsize, Ordering};

/// 0 not tried, 1 opening, 2 done (on or off).
static STATE: AtomicU8 = AtomicU8::new(0);
/// pthread key + 1 of this copy's row cache.
static KEY: AtomicUsize = AtomicUsize::new(0);
static MODULE: AtomicU8 = AtomicU8::new(0);
/// The sampler's copy of the Windows side's directory (NUL-terminated; empty: none).
/// The shared memory object's name (NUL-terminated; the exit hook unlinks it).
static SHM_NAME: PathCell = PathCell(core::cell::UnsafeCell::new([0; PATH]));
static FACE_DIR: PathCell = PathCell(core::cell::UnsafeCell::new([0; PATH]));
/// The sampler's copy of the Windows side's file (read with `pread`, never mapped: Windows code
/// can truncate that file, and a truncated mapping would fault the sampler) and its open fd + 1.
static FACE_BUF: FaceBuf = FaceBuf(core::cell::UnsafeCell::new([0; SIZE / 8]));
static FACE_FD: AtomicI32 = AtomicI32::new(0);

struct FaceBuf(core::cell::UnsafeCell<[u64; SIZE / 8]>);
// SAFETY: only the sampler thread touches it.
unsafe impl Sync for FaceBuf {}

const PATH: usize = 1024;
struct PathCell(core::cell::UnsafeCell<[u8; PATH]>);
// SAFETY: written once by the copy that starts the sampler, before the sampler thread exists;
// read only by that thread afterwards.
unsafe impl Sync for PathCell {}

fn getenv(name: &[u8]) -> Option<&'static [u8]> {
    debug_assert!(name.last() == Some(&0));
    // SAFETY: NUL-terminated name; environment strings live for the process.
    unsafe {
        let p = libc::getenv(name.as_ptr().cast());
        (!p.is_null()).then(|| core::ffi::CStr::from_ptr(p).to_bytes())
    }
}

/// `getenv` of a name without its NUL (63 bytes or longer, or with a NUL: unset).
fn getenv_str(name: &str) -> Option<&'static [u8]> {
    let mut b = [0u8; 64];
    if name.len() >= b.len() || name.as_bytes().contains(&0) {
        return None;
    }
    b[..name.len()].copy_from_slice(name.as_bytes());
    getenv(&b[..=name.len()])
}

/// `VMMATE_BOUNDARY_STATS=1` ([`crate::switch_on_in`]).
pub fn switch_on() -> bool {
    crate::switch_on_in(crate::SWITCH, getenv_str)
}

/// A path being built (no allocation).
struct P {
    b: [u8; PATH],
    n: usize,
    ok: bool,
}

impl P {
    fn new() -> P {
        P {
            b: [0; PATH],
            n: 0,
            ok: true,
        }
    }
    fn push(&mut self, s: &[u8]) -> &mut P {
        if self.n + s.len() >= PATH || s.contains(&0) {
            self.ok = false;
        } else {
            self.b[self.n..self.n + s.len()].copy_from_slice(s);
            self.n += s.len();
        }
        self
    }
    fn num(&mut self, v: u64, hex: bool) -> &mut P {
        let mut t = [0u8; 20];
        let mut i = t.len();
        let base = if hex { 16 } else { 10 };
        let mut v = v;
        loop {
            i -= 1;
            t[i] = b"0123456789abcdef"[(v % base) as usize];
            v /= base;
            if v == 0 {
                break;
            }
        }
        self.push(&t[i..])
    }
    /// NUL-terminated, or None if it did not fit.
    fn c(&mut self) -> Option<*const libc::c_char> {
        if !self.ok {
            return None;
        }
        self.b[self.n] = 0;
        Some(self.b.as_ptr().cast())
    }
}

/// The prefix: `WINEPREFIX`, else `$HOME/.wine` (Wine's own default).
fn prefix(p: &mut P) -> bool {
    match (getenv(b"WINEPREFIX\0"), getenv(b"HOME\0")) {
        (Some(w), _) if !w.is_empty() => {
            p.push(w);
        }
        (_, Some(h)) if !h.is_empty() => {
            p.push(h).push(b"/.wine");
        }
        _ => return false,
    }
    while p.n > 1 && p.b[p.n - 1] == b'/' {
        p.n -= 1;
    }
    p.ok
}

/// The start key of process `pid`, the same for every module copy of that process and different
/// for a reused pid (macOS: the start time in µs; elsewhere: clock ticks after boot); None if it
/// cannot be read (no such process).
fn start_key(pid: u32) -> Option<u64> {
    #[cfg(target_os = "macos")]
    // SAFETY: PROC_PIDTBSDINFO fills a proc_bsdinfo of the given size.
    unsafe {
        let mut info: libc::proc_bsdinfo = core::mem::zeroed();
        let size = core::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        (libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        ) == size)
            .then(|| {
                info.pbi_start_tvsec
                    .wrapping_mul(1_000_000)
                    .wrapping_add(info.pbi_start_tvusec)
            })
    }
    #[cfg(not(target_os = "macos"))]
    {
        // field 22 of /proc/<pid>/stat: clock ticks after boot
        let mut path = P::new();
        path.push(b"/proc/").num(pid as u64, false).push(b"/stat");
        let c = path.c()?;
        let mut buf = [0u8; 1024];
        // SAFETY: NUL-terminated path; reads into a local buffer.
        let n = unsafe {
            let fd = libc::open(c, libc::O_RDONLY | libc::O_CLOEXEC);
            if fd < 0 {
                return None;
            }
            let n = libc::read(fd, buf.as_mut_ptr().cast(), buf.len());
            libc::close(fd);
            n.max(0) as usize
        };
        let s = &buf[..n];
        let after = s
            .iter()
            .rposition(|&c| c == b')')
            .map_or(s, |i| &s[i + 1..]);
        after
            .split(|&c| c == b' ')
            .filter(|f| !f.is_empty())
            .nth(19)
            .map(|f| {
                f.iter().fold(0u64, |a, &c| {
                    a.wrapping_mul(10)
                        .wrapping_add(c.wrapping_sub(b'0') as u64 % 10)
                })
            })
    }
}

/// The process's start: (its key, [`start_key`], the start in ns since the epoch for the header).
fn process_start() -> (u64, u64) {
    // SAFETY: plain libc call.
    let key = start_key(unsafe { libc::getpid() } as u32);
    #[cfg(target_os = "macos")]
    if let Some(us) = key {
        return (us, us.saturating_mul(1000));
    }
    (key.unwrap_or(0), now_ns(libc::CLOCK_REALTIME))
}

fn now_ns(clock: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain clock read into a local.
    unsafe { libc::clock_gettime(clock, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

/// Monotonic nanoseconds (for the callers' wait timings).
#[inline]
pub fn mono_ns() -> u64 {
    now_ns(libc::CLOCK_MONOTONIC)
}

/// Maps the process's table, the POSIX shared memory object `name` (created if missing, SIZE bytes,
/// ours).
fn map_shm(name: *const libc::c_char) -> Option<*mut u8> {
    // SAFETY: NUL-terminated name; the fd is closed after mapping. The mode goes through the
    // variadic argument as a c_uint (mode_t is u16 on macOS).
    unsafe {
        let fd = libc::shm_open(name, libc::O_RDWR | libc::O_CREAT, 0o600 as libc::c_uint);
        if fd < 0 {
            return None;
        }
        libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        let mut st: libc::stat = core::mem::zeroed();
        let mut ok = libc::fstat(fd, &mut st) == 0 && st.st_uid == libc::getuid();
        if ok && st.st_size < SIZE as libc::off_t && libc::ftruncate(fd, SIZE as libc::off_t) != 0 {
            // macOS sizes a shared memory object once: another module copy is sizing it
            ok = false;
            for _ in 0..10_000 {
                if libc::fstat(fd, &mut st) != 0 {
                    break;
                }
                if st.st_size >= SIZE as libc::off_t {
                    ok = true;
                    break;
                }
                libc::sched_yield();
            }
            if !ok && st.st_size > 0 {
                // sized for a smaller layout: an older module of this process mapped it first
                warn_mismatch(b"the process's counters (an older module sized them)", None);
            }
        }
        let p = if ok {
            libc::mmap(
                core::ptr::null_mut(),
                SIZE,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        } else {
            libc::MAP_FAILED
        };
        libc::close(fd);
        (p != libc::MAP_FAILED).then_some(p.cast())
    }
}

/// Opens the counters with the environment's switch (`VMMATE_BOUNDARY_STATS=1`); once per module
/// copy, later calls return the first result.
pub fn open_from_env(module: u8) -> bool {
    if STATE.load(Ordering::Acquire) == 2 {
        return crate::enabled();
    }
    if !switch_on() {
        STATE.store(2, Ordering::Release);
        return false;
    }
    open(module)
}

/// Opens (or joins) the process's counters and starts the sampler if no copy has; once per
/// module copy.
pub fn open(module: u8) -> bool {
    if STATE
        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        while STATE.load(Ordering::Acquire) == 1 {
            core::hint::spin_loop();
        }
        return crate::enabled();
    }
    let ok = open_inner(module);
    if !ok {
        let msg = b"vmmate-bstats: cannot open the boundary counters (VMMATE_BOUNDARY_STATS=1)\n";
        // SAFETY: plain write of a static buffer.
        unsafe { libc::write(2, msg.as_ptr().cast(), msg.len()) };
    }
    STATE.store(2, Ordering::Release);
    ok
}

/// The longest shared memory object name macOS takes (PSHMNAMLEN).
const SHM_NAME_MAX: usize = 31;

/// The start of every object name. It must start with the controller's sandbox prefix for POSIX
/// shared memory (crates/vmmate policy.rs `IPC_PREFIX`, `/mvg`): the environment's profile denies
/// `shm_open` of any other name, so the earlier `/vmmate-bs-` failed in every controller-launched
/// process ("cannot open the boundary counters", PT2).
pub const SHM_PREFIX: &[u8] = b"/mvgbs-";

/// The shared memory object's name for process `pid` with start key `key`:
/// `/mvgbs-<pid hex>-<key hex>`; None past [`SHM_NAME_MAX`] (macOS's limit; macOS pids and start
/// keys stay well below it).
fn shm_name_for(p: &mut P, pid: u32, key: u64) -> Option<*const libc::c_char> {
    p.push(SHM_PREFIX)
        .num(pid as u64, true)
        .push(b"-")
        .num(key, true);
    if p.n > SHM_NAME_MAX {
        return None;
    }
    p.c()
}

/// The shared memory object's name for this process.
fn shm_name(p: &mut P) -> Option<*const libc::c_char> {
    // SAFETY: plain libc call.
    let pid = unsafe { libc::getpid() } as u32;
    shm_name_for(p, pid, process_start().0)
}

/// (pid, start key) of a well-formed object name: exactly `/mvgbs-<hex>-<hex>` as
/// [`shm_name_for`] writes it (lower case, no leading zeros, pid 1-8 digits and not 0, key 1-16
/// digits, at most [`SHM_NAME_MAX`] bytes). Anything else in the registry is ignored.
#[cfg(test)]
fn parse_name(n: &[u8]) -> Option<(u32, u64)> {
    parse_name_with(n, SHM_PREFIX)
}

/// [`parse_name`] with another name prefix (the pre-PT2 one, [`LEGACY_SHM_PREFIX`]).
fn parse_name_with(n: &[u8], prefix: &[u8]) -> Option<(u32, u64)> {
    if n.len() > SHM_NAME_MAX {
        return None;
    }
    let rest = n.strip_prefix(prefix)?;
    let dash = rest.iter().position(|&c| c == b'-')?;
    let hex = |s: &[u8], max: usize| -> Option<u64> {
        if s.is_empty() || s.len() > max || (s.len() > 1 && s[0] == b'0') {
            return None;
        }
        s.iter().try_fold(0u64, |v, &c| {
            let d = match c {
                b'0'..=b'9' => c - b'0',
                b'a'..=b'f' => c - b'a' + 10,
                _ => return None,
            };
            Some(v << 4 | d as u64)
        })
    };
    let pid = hex(&rest[..dash], 8)? as u32;
    let key = hex(&rest[dash + 1..], 16)?;
    (pid != 0).then_some((pid, key))
}

/// The registry's size cap: names past it are not read (at about 30 bytes a name, about 1000
/// processes with the counters on at once).
const REG_CAP: usize = 32 * 1024;
struct RegBuf(core::cell::UnsafeCell<[u8; REG_CAP]>);
// SAFETY: used only by registry_sweep_in, which runs once per process (the sampler's copy, while
// opening, under STATE) or in tests, which serialise on REG_TEST.
unsafe impl Sync for RegBuf {}
static REG_BUF: RegBuf = RegBuf(core::cell::UnsafeCell::new([0; REG_CAP]));

/// The registry's file in [`REGISTRY_DIR`].
pub const REGISTRY_FILE: &str = "vmmate-bstats-shm.list";
/// Where the registry lives, relative to the process's prefix (the Windows side's files share
/// it): inside the environment, which its sandbox profile lets every process of it write, so each
/// environment has its own registry and never judges another environment's processes. Until
/// this change, it was `$TMPDIR`, the user's temp folder shared by every environment, which the profile
/// does not let a confined process write: the sweep never ran and the objects of crashed processes
/// leaked. The file is guest-writable, so every line is parsed strictly and a listed object is
/// unlinked only when its pid runs no more with that start key.
pub const REGISTRY_DIR: &str = "drive_c/windows/vmmate/bstats";
/// The names objects had before PT2 (outside the sandbox only: the profile denied them inside):
/// a registry of that time, `$TMPDIR/vmmate-bstats-shm.list`, is swept of them once ([`legacy_sweep`]).
const LEGACY_SHM_PREFIX: &[u8] = b"/vmmate-bs-";

/// Registers this process's object `own` in its environment's registry and unlinks the objects of
/// processes that ended without their exit hook (a crash, SIGKILL, `_exit`): macOS cannot list
/// shared memory names, so the registry is the only way to find them.
/// Only a process with `WINEPREFIX` set sweeps: Wine's `$HOME/.wine` default is a real prefix
/// outside every environment, where no registry is made.
fn registry_sweep(own: &[u8]) {
    let mut dir = P::new();
    if getenv(b"WINEPREFIX\0").is_some_and(|w| !w.is_empty())
        && prefix(&mut dir)
        && let Some(dfd) = registry_dir(&dir)
    {
        registry_sweep_at(dfd, Some(own));
    }
    legacy_sweep();
}

/// Opens [`REGISTRY_DIR`] under the prefix `p`, creating each missing directory (0755), one
/// component at a time from the prefix's descriptor and never through a link at any component (a
/// guest-made `drive_c/windows/vmmate` link cannot move the registry); None if a
/// component is a link, not a directory, or the path does not fit.
fn registry_dir(p: &P) -> Option<i32> {
    let mut p = P { ..*p };
    let c = p.c()?;
    // SAFETY: NUL-terminated paths; our own fds, each closed once replaced or on failure.
    unsafe {
        let mut dfd = libc::open(c, libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
        for part in REGISTRY_DIR.as_bytes().split(|&c| c == b'/') {
            if dfd < 0 {
                return None;
            }
            let mut n = P::new();
            n.push(part);
            let Some(name) = n.c() else {
                libc::close(dfd);
                return None;
            };
            // an existing directory fails with EEXIST, which is fine
            libc::mkdirat(dfd, name, 0o755);
            let next = libc::openat(
                dfd,
                name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            );
            libc::close(dfd);
            dfd = next;
        }
        (dfd >= 0).then_some(dfd)
    }
}

/// The pre-PT2 registry in `$TMPDIR` (else `/tmp`), once: its `/vmmate-bs-` objects of ended
/// processes are unlinked, and the file goes when none is left. A confined process cannot open it
/// (nothing happens); an unconfined one cleans it up.
fn legacy_sweep() {
    let mut dir = P::new();
    match getenv(b"TMPDIR\0") {
        Some(d) if !d.is_empty() => dir.push(d),
        _ => dir.push(b"/tmp"),
    };
    while dir.n > 1 && dir.b[dir.n - 1] == b'/' {
        dir.n -= 1;
    }
    registry_sweep_in(&dir.b[..dir.n], None);
}

fn errno() -> i32 {
    // SAFETY: the calling thread's errno.
    unsafe {
        #[cfg(target_os = "macos")]
        return *libc::__error();
        #[cfg(not(target_os = "macos"))]
        return *libc::__errno_location();
    }
}

/// Whether a listed process still runs: its start key when it can be read (a different key: the
/// pid was reused), else `kill(pid, 0)`. A process of another sandbox has no readable start key and
/// answers EPERM: it runs, and its object must not be unlinked.
fn listed_alive(start: Option<u64>, key: u64, kill_rc: i32, kill_errno: i32) -> bool {
    match start {
        Some(k) => k == key,
        None => kill_rc == 0 || kill_errno == libc::EPERM,
    }
}

/// [`registry_sweep`] with the registry in `dir`, opened without following a link at its last
/// component or at the file. Under an exclusive `flock` (other processes sweep the same file; a
/// lock not got within about 200 ms skips this sweep): each listed name that is well formed and not
/// `own` stays if its process runs ([`listed_alive`]); otherwise its object is unlinked and the name
/// dropped. Malformed lines are dropped and never unlinked. `own` goes at the end. With `own` None
/// this is [`legacy_sweep`]: names with the old prefix, no file created, and the file removed when
/// nothing is left. Nothing here can fail the counters: any error skips the sweep.
fn registry_sweep_in(dir: &[u8], own: Option<&[u8]>) {
    let mut p = P::new();
    p.push(dir);
    let Some(c) = p.c() else { return };
    // SAFETY: NUL-terminated path; the fd goes to registry_sweep_at, which closes it.
    let dfd = unsafe {
        libc::open(
            c,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if dfd >= 0 {
        registry_sweep_at(dfd, own);
    }
}

/// [`registry_sweep_in`] in the open directory `dfd` (closed here).
fn registry_sweep_at(dfd: i32, own: Option<&[u8]>) {
    let name_prefix = if own.is_some() {
        SHM_PREFIX
    } else {
        LEGACY_SHM_PREFIX
    };
    let mut f = P::new();
    f.push(REGISTRY_FILE.as_bytes());
    let file = f
        .c()
        .filter(|_| own.is_none_or(|o| parse_name_with(o, SHM_PREFIX).is_some()));
    let Some(file) = file else {
        // SAFETY: our fd.
        unsafe { libc::close(dfd) };
        return;
    };
    let create = if own.is_some() { libc::O_CREAT } else { 0 };
    // SAFETY: NUL-terminated paths; our own fds, closed on every path out; REG_BUF as its Sync
    // impl says; every pread/pwrite stays inside REG_BUF.
    unsafe {
        let fd = libc::openat(
            dfd,
            file,
            libc::O_RDWR | create | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o600 as libc::c_uint,
        );
        if fd < 0 {
            libc::close(dfd);
            return;
        }
        let mut st: libc::stat = core::mem::zeroed();
        let mut ok = libc::fstat(fd, &mut st) == 0
            && st.st_mode & libc::S_IFMT == libc::S_IFREG
            && st.st_uid == libc::getuid();
        if ok {
            ok = false;
            for _ in 0..200 {
                if libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) == 0 {
                    ok = true;
                    break;
                }
                let ms = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 1_000_000,
                };
                libc::nanosleep(&ms, core::ptr::null_mut());
            }
        }
        if !ok {
            libc::close(fd);
            libc::close(dfd);
            return;
        }
        let buf = &mut *REG_BUF.0.get();
        // room kept for `own` and its newline
        let room = REG_CAP - (SHM_NAME_MAX + 1);
        let mut n = 0usize;
        while n < room {
            let r = libc::pread(fd, buf[n..].as_mut_ptr().cast(), room - n, n as libc::off_t);
            if r <= 0 {
                break;
            }
            n += r as usize;
        }
        let mut out = 0usize;
        let mut i = 0usize;
        while i < n {
            let end = buf[i..n]
                .iter()
                .position(|&c| c == b'\n')
                .map_or(n, |e| i + e);
            let (start, len) = (i, end - i);
            i = end + 1;
            let line = &buf[start..end];
            let Some((pid, key)) = parse_name_with(line, name_prefix) else {
                continue;
            };
            if Some(line) == own {
                continue;
            }
            let listed = start_key(pid);
            let kill_rc = if listed.is_none() {
                libc::kill(pid as libc::pid_t, 0)
            } else {
                0
            };
            let alive = listed_alive(listed, key, kill_rc, errno());
            if alive {
                buf.copy_within(start..end, out);
                buf[out + len] = b'\n';
                out += len + 1;
            } else {
                let mut z = [0u8; SHM_NAME_MAX + 1];
                z[..len].copy_from_slice(line);
                libc::shm_unlink(z.as_ptr().cast());
            }
        }
        if let Some(own) = own {
            buf[out..out + own.len()].copy_from_slice(own);
            buf[out + own.len()] = b'\n';
            out += own.len() + 1;
        }
        if own.is_none() && out == 0 {
            libc::unlinkat(dfd, file, 0);
        } else if libc::pwrite(fd, buf.as_ptr().cast(), out, 0) == out as isize {
            libc::ftruncate(fd, out as libc::off_t);
        }
        libc::flock(fd, libc::LOCK_UN);
        libc::close(fd);
        libc::close(dfd);
    }
}

fn open_inner(module: u8) -> bool {
    // SAFETY: plain libc call.
    let pid = unsafe { libc::getpid() } as u32;
    let (_, start) = process_start();
    let mut name = P::new();
    let Some(c) = shm_name(&mut name) else {
        return false;
    };
    let Some(base) = map_shm(c) else {
        return false;
    };
    // SAFETY: a shared mapping of SIZE bytes for the process's life.
    let t = unsafe { Table::from_raw(base) };
    if !t.init(KIND_PROCESS, pid, start) || t.pid() != pid {
        if let Some(v) = t.found_version().filter(|&v| v != crate::VERSION) {
            warn_mismatch(b"the process's counters", Some(v));
        }
        return false;
    }
    let mut k: libc::pthread_key_t = 0;
    // SAFETY: plain libc calls; the destructor returns the thread's row; the fork handler stops
    // a forked child from counting into its parent's rows.
    unsafe {
        if libc::pthread_key_create(&mut k, Some(release_row)) != 0 {
            return false;
        }
        libc::pthread_atfork(None, None, Some(forked_child));
    }
    KEY.store(k as usize + 1, Ordering::Relaxed);
    MODULE.store(module, Ordering::Relaxed);
    set_table(t);
    if t.claim_sampler() {
        let mut f = P::new();
        if prefix(&mut f) {
            f.push(b"/").push(REGISTRY_DIR.as_bytes());
            if f.c().is_some() {
                // SAFETY: before the sampler thread exists, nobody else touches FACE_DIR.
                unsafe { (&mut *FACE_DIR.0.get())[..=f.n].copy_from_slice(&f.b[..=f.n]) };
            }
        }
        registry_sweep(&name.b[..name.n]);
        // SAFETY: before the sampler thread and the exit hook exist, nobody else touches them.
        unsafe {
            (&mut *SHM_NAME.0.get())[..=name.n].copy_from_slice(&name.b[..=name.n]);
            let s = &mut *SAMPLER.0.get();
            t.sum_into(&mut s.prev);
            s.t0 = mono_ns();
            libc::atexit(at_exit);
        }
        start_sampler();
    }
    true
}

/// In a child forked without exec: this copy counts nothing (its rows are the parent's).
extern "C" fn forked_child() {
    KEY.store(0, Ordering::Relaxed);
    crate::clear_table();
}

/// At exit of the sampler's process: the last part second's line, then the object's name goes.
extern "C" fn at_exit() {
    let Some(t) = table() else { return };
    // SAFETY: plain libc call.
    if unsafe { libc::getpid() } as u32 != t.pid() {
        return;
    }
    sample(t, true);
    dump_sites(t);
    dump_reqs(t, b"exit");
    // SAFETY: SHM_NAME was written before this hook was registered and never changes.
    unsafe { libc::shm_unlink((*SHM_NAME.0.get()).as_ptr().cast()) };
}

unsafe extern "C" fn release_row(v: *mut libc::c_void) {
    if let Some(t) = table() {
        t.release(Row {
            p: v as *const _,
            shared: false,
        });
    }
}

fn thread_id() -> u64 {
    #[cfg(target_os = "macos")]
    {
        let mut tid = 0u64;
        // SAFETY: plain libc call for the calling thread.
        unsafe { libc::pthread_threadid_np(libc::pthread_self(), &mut tid) };
        tid
    }
    #[cfg(not(target_os = "macos"))]
    // SAFETY: plain system call.
    unsafe {
        libc::syscall(libc::SYS_gettid) as u64
    }
}

/// The calling thread's row in this copy's table (claimed on first use); none when off.
#[inline]
pub fn row() -> Row {
    let k = KEY.load(Ordering::Relaxed);
    if k == 0 {
        return Row::NONE;
    }
    // SAFETY: a valid key.
    let v = unsafe { libc::pthread_getspecific((k - 1) as libc::pthread_key_t) };
    if !v.is_null() {
        return Row {
            p: v as *const _,
            shared: false,
        };
    }
    claim_row((k - 1) as libc::pthread_key_t)
}

#[cold]
fn claim_row(key: libc::pthread_key_t) -> Row {
    let Some(t) = table() else { return Row::NONE };
    let r = t.claim(thread_id(), MODULE.load(Ordering::Relaxed));
    if !r.shared {
        // SAFETY: valid key; the row pointer is non-null, so the destructor runs at exit.
        unsafe { libc::pthread_setspecific(key, r.p as *const libc::c_void) };
    }
    r
}

/// Adds `n` to column `c` of the calling thread's row (nothing when counting is off).
#[inline(always)]
pub fn add(c: usize, n: u64) {
    if crate::enabled() {
        row().add(c, n);
    }
}

/// Writes [`crate::format_mismatch`]'s line once per module copy.
fn warn_mismatch(what: &[u8], found: Option<u32>) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if WARNED.swap(true, Ordering::Relaxed) {
        return;
    }
    let mut l = LineBuf::default();
    crate::format_mismatch(&mut l, what, found);
    let b = l.as_bytes();
    // SAFETY: one write of a local buffer.
    unsafe { libc::write(2, b.as_ptr().cast(), b.len()) };
}

/// The exit dump: the top readback call sites of the process's table and of the Windows side's
/// file, one `boundary-site:` line each (none when no readback was counted).
fn dump_sites(t: Table) {
    let mut spins = 0u32;
    while SAMPLER_LOCK
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        spins += 1;
        if spins > 10_000 {
            return;
        }
        // SAFETY: plain libc call.
        unsafe { libc::sched_yield() };
    }
    let wpid = t.win_pid();
    write_sites(&t, t.pid(), wpid);
    if wpid != 0
        && let Some((f, _)) = read_face(wpid, t.start())
    {
        write_sites(&f, t.pid(), wpid);
    }
    SAMPLER_LOCK.store(false, Ordering::Release);
}

fn write_sites(t: &Table, pid: u32, wpid: u32) {
    let mut top = [Site::EMPTY; SITES_SHOWN];
    let n = t.sites_top(&mut top);
    let mut line = LineBuf::default();
    for (i, s) in top[..n].iter().enumerate() {
        format_site(&mut line, pid, wpid, i + 1, s);
        let b = line.as_bytes();
        // SAFETY: one write of a local buffer.
        unsafe { libc::write(2, b.as_ptr().cast(), b.len()) };
    }
}

/// The pipe census (OPT-LAUNCH, docs/designs/opt-launch-pipe-census.md): requests on Wine's pipe
/// transport and their time per request code, (count, ns). Process-wide atomic adds: a pipe request
/// costs tens of µs, so a shared line is no cost here. Only ntdll's copy (vmmate-nt) counts, and it
/// opens first in a Wine process, so its copy is the sampler's.
static REQS: [[AtomicU64; 2]; REQ_CODES] = [const { [const { AtomicU64::new(0) }; 2] }; REQ_CODES];
/// The census's launch dump was written.
static REQS_LAUNCH: AtomicBool = AtomicBool::new(false);
/// Seconds after the sampler started at which the census is dumped once, `at=launch`: a game
/// measured by killing it (`wineserver -k`, no exit hook) still names its launch requests.
pub const REQS_LAUNCH_S: u64 = 5;

/// Counts one request with code `code` on Wine's pipe that took `ns` (signal safe: two atomic adds).
pub fn add_req(code: u32, ns: u64) {
    let r = &REQS[(code as usize).min(REQ_CODES - 1)];
    r[0].fetch_add(1, Ordering::Relaxed);
    r[1].fetch_add(ns, Ordering::Relaxed);
}

/// One `boundary-req:` line per code of the census's top (none when no pipe request was counted).
fn dump_reqs(t: Table, at: &[u8]) {
    let mut top = [Req::default(); REQS_SHOWN];
    let n = reqs_top(
        |c| {
            (
                REQS[c][0].load(Ordering::Relaxed),
                REQS[c][1].load(Ordering::Relaxed),
            )
        },
        &mut top,
    );
    let mut line = LineBuf::default();
    for (i, r) in top[..n].iter().enumerate() {
        format_req(&mut line, t.pid(), t.win_pid(), at, i + 1, r);
        let b = line.as_bytes();
        // SAFETY: one write of a local buffer.
        unsafe { libc::write(2, b.as_ptr().cast(), b.len()) };
    }
}

/// Records the process's Windows pid (the sampler then adds the Windows side's file).
pub fn set_win_pid(pid: u32) {
    if let Some(t) = table()
        && t.win_pid() == 0
    {
        t.set_win_pid(pid);
    }
}

/// Records the app process this one serves (the GPU host: its parent), printed as `app=` so
/// scripts join its presents to the app's line.
pub fn set_app_pid(pid: u32) {
    if let Some(t) = table() {
        t.set_app_pid(pid);
    }
}

fn start_sampler() {
    // SAFETY: plain pthread calls; the thread runs for the process's life. Every signal is
    // blocked in it (inherited from the mask around the create): a process-directed signal never
    // runs Wine's handlers on this thread, which has no TEB.
    unsafe {
        let mut all: libc::sigset_t = core::mem::zeroed();
        let mut old: libc::sigset_t = core::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
        let mut th: libc::pthread_t = core::mem::zeroed();
        if libc::pthread_create(&mut th, core::ptr::null(), sampler, core::ptr::null_mut()) == 0 {
            libc::pthread_detach(th);
        }
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, core::ptr::null_mut());
    }
}

/// Opens the Windows side's file at `path`: a regular file of ours, no symlink as its last
/// component, never blocking (a FIFO or device planted there is refused).
fn open_face(path: *const libc::c_char) -> Option<libc::c_int> {
    // SAFETY: NUL-terminated path; the fd is closed unless returned.
    unsafe {
        let fd = libc::open(
            path,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        );
        if fd < 0 {
            return None;
        }
        let mut st: libc::stat = core::mem::zeroed();
        if libc::fstat(fd, &mut st) == 0
            && st.st_mode & libc::S_IFMT == libc::S_IFREG
            && st.st_uid == libc::getuid()
        {
            return Some(fd);
        }
        libc::close(fd);
        None
    }
}

/// One `pread` of the Windows side's table into `buf` (SIZE bytes, 8-aligned, the caller's), if it
/// is the table of `wpid` created after the process started at `start`: (the table over `buf`,
/// its start).
fn read_face_fd(fd: libc::c_int, buf: *mut u64, wpid: u32, start: u64) -> Option<(Table, u64)> {
    // SAFETY: the caller's buffer of SIZE bytes; a short read (a truncated or replaced file) is
    // refused below.
    let n = unsafe { libc::pread(fd, buf.cast(), SIZE, 0) };
    // SAFETY: SIZE bytes, 8-aligned, owned by the caller; only read through the table (the
    // header first: a file of another layout may be shorter).
    let t = unsafe { Table::from_raw(buf.cast()) };
    if n >= 64
        && let Some(v) = t.found_version().filter(|&v| v != crate::VERSION)
    {
        warn_mismatch(b"the Direct3D face's file", Some(v));
    }
    if n != SIZE as isize {
        return None;
    }
    (t.valid()
        && t.kind() == KIND_PE
        && t.pid() == wpid
        && t.start().saturating_add(2_000_000_000) >= start)
        .then(|| (t, t.start()))
}

/// This second's copy of the Windows side's table for `wpid`, if its file exists and belongs to
/// this process. A file that is not (yet) the right one is closed, so a later second opens the
/// file the process creates.
fn read_face(wpid: u32, start: u64) -> Option<(Table, u64)> {
    let mut fd = FACE_FD.load(Ordering::Relaxed) - 1;
    if fd < 0 {
        // SAFETY: written before this thread started, read-only since.
        let dir = unsafe { &*FACE_DIR.0.get() };
        let n = dir.iter().position(|&c| c == 0)?;
        if n == 0 {
            return None;
        }
        let mut p = P::new();
        p.push(&dir[..n])
            .push(b"/w")
            .num(wpid as u64, false)
            .push(b".bstats");
        fd = open_face(p.c()?)?;
        FACE_FD.store(fd + 1, Ordering::Relaxed);
    }
    let r = read_face_fd(fd, FACE_BUF.0.get().cast(), wpid, start);
    if r.is_none() {
        // SAFETY: our own fd.
        unsafe { libc::close(fd) };
        FACE_FD.store(0, Ordering::Relaxed);
    }
    r
}

/// The sampler's state, shared with the exit hook (taken through SAMPLER_LOCK).
struct Sampler {
    prev: [u64; COLS],
    face_prev: [u64; COLS],
    /// the start of the Windows side's file the deltas are taken against (0: none yet)
    face_start: u64,
    t0: u64,
    /// each row's values of the last `boundary-top:` sample, of this table and of the face's
    top_prev: [[u64; TOP_VALS]; ROWS],
    face_top_prev: [[u64; TOP_VALS]; ROWS],
}
struct SamplerCell(core::cell::UnsafeCell<Sampler>);
// SAFETY: touched only under SAMPLER_LOCK, or before the sampler thread and the exit hook exist.
unsafe impl Sync for SamplerCell {}
static SAMPLER: SamplerCell = SamplerCell(core::cell::UnsafeCell::new(Sampler {
    prev: [0; COLS],
    face_prev: [0; COLS],
    face_start: 0,
    t0: 0,
    top_prev: [[0; TOP_VALS]; ROWS],
    face_top_prev: [[0; TOP_VALS]; ROWS],
}));
static SAMPLER_LOCK: AtomicBool = AtomicBool::new(false);

/// Sums the table (and the Windows side's file) and writes one line of the deltas since the last
/// sample, if anything changed. `at_exit`: the exit hook's call, which gives up rather than wait
/// long for a sampler stuck mid-sample.
fn sample(t: Table, at_exit: bool) {
    let mut spins = 0u32;
    while SAMPLER_LOCK
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        spins += 1;
        if at_exit && spins > 10_000 {
            return;
        }
        // SAFETY: plain libc call.
        unsafe { libc::sched_yield() };
    }
    // SAFETY: SAMPLER_LOCK held.
    let s = unsafe { &mut *SAMPLER.0.get() };
    let mut cur = [0u64; COLS];
    t.sum_into(&mut cur);
    let mut d = [0u64; COLS];
    for c in 0..COLS {
        d[c] = cur[c].wrapping_sub(s.prev[c]);
    }
    s.prev = cur;
    let mut top = Top::default();
    t.thread_top(&mut s.top_prev, &mut top);
    let wpid = t.win_pid();
    if wpid != 0
        && let Some((f, fstart)) = read_face(wpid, t.start())
    {
        let mut fc = [0u64; COLS];
        f.sum_into(&mut fc);
        if fstart != s.face_start {
            // first sight of this file: the counts made before go into this second
            s.face_prev = [0; COLS];
            s.face_top_prev = [[0; TOP_VALS]; ROWS];
            s.face_start = fstart;
        }
        for c in 0..COLS {
            // a count below the last one (a file re-created under us) adds nothing
            d[c] = d[c].wrapping_add(fc[c].saturating_sub(s.face_prev[c]));
        }
        s.face_prev = fc;
        f.thread_top(&mut s.face_top_prev, &mut top);
    }
    let secs = mono_ns().saturating_sub(s.t0) / 1_000_000_000;
    SAMPLER_LOCK.store(false, Ordering::Release);
    if d.iter().all(|&v| v == 0) {
        return;
    }
    let mut line = LineBuf::default();
    format_line(
        &mut line,
        t.pid(),
        wpid,
        t.app_pid(),
        secs,
        now_ns(libc::CLOCK_REALTIME) / 1_000_000_000,
        &d,
    );
    let b = line.as_bytes();
    // SAFETY: one write of a local buffer (one line stays whole in the log).
    unsafe { libc::write(2, b.as_ptr().cast(), b.len()) };
    if !top.is_empty() {
        format_top(&mut line, t.pid(), wpid, secs, &top);
        let b = line.as_bytes();
        // SAFETY: as above.
        unsafe { libc::write(2, b.as_ptr().cast(), b.len()) };
    }
}

extern "C" fn sampler(_: *mut libc::c_void) -> *mut libc::c_void {
    #[cfg(target_os = "macos")]
    // SAFETY: plain libc call on this thread: a utility thread, off the performance cores' way.
    unsafe {
        libc::pthread_setname_np(c"vmmate-bstats".as_ptr());
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_UTILITY, 0);
    }
    let Some(t) = table() else {
        return core::ptr::null_mut();
    };
    let mut next = mono_ns();
    let launch_at = next + REQS_LAUNCH_S * 1_000_000_000;
    loop {
        if next >= launch_at && !REQS_LAUNCH.swap(true, Ordering::Relaxed) {
            dump_reqs(t, b"launch");
        }
        next += 1_000_000_000;
        let wait = next.saturating_sub(mono_ns());
        let ts = libc::timespec {
            tv_sec: (wait / 1_000_000_000) as libc::time_t,
            tv_nsec: (wait % 1_000_000_000) as libc::c_long,
        };
        // SAFETY: plain sleep.
        unsafe { libc::nanosleep(&ts, core::ptr::null_mut()) };
        sample(t, false);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::{col, line_values, module};
    use std::os::unix::ffi::OsStrExt;

    fn cpath(p: &std::path::Path) -> std::ffi::CString {
        std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap()
    }

    #[test]
    fn open_count_and_rows_per_thread() {
        let _g = REG_TEST.lock().unwrap_or_else(|e| e.into_inner());
        assert!(open(module::NTDLL));
        assert!(open(module::NTDLL), "a second open joins");
        add(col::SRV, 2);
        add(col::SRV, 3);
        let r1 = row();
        let r2 = std::thread::spawn(|| {
            add(col::SRV, 10);
            row()
        })
        .join()
        .unwrap();
        assert_ne!(r1, r2);
        let t = table().unwrap();
        let mut s = [0u64; COLS];
        t.sum_into(&mut s);
        assert_eq!(s[col::SRV], 15);
        // the exited thread returned its row: the next thread gets it again
        let r3 = std::thread::spawn(row).join().unwrap();
        assert_eq!(r2, r3);
        set_win_pid(77);
        assert_eq!(t.win_pid(), 77);
        set_app_pid(12);
        assert_eq!(t.app_pid(), 12);
        // the counters live in a shared memory object, not a file: a second mapping of the same
        // name sees the same counts
        let mut name = P::new();
        let c = shm_name(&mut name).unwrap();
        // SAFETY: test-owned memory, names and fds; sizes as the layout says.
        let other = unsafe { Table::from_raw(map_shm(c).unwrap()) };
        let mut o = [0u64; COLS];
        other.sum_into(&mut o);
        assert_eq!(o[col::SRV], 15);
        // the exit hook's sample runs (and does not wait on itself); the object is unlinked
        sample(t, true);
        // SAFETY: test-owned memory, names and fds; sizes as the layout says.
        assert_eq!(unsafe { libc::shm_unlink(c) }, 0);
    }

    /// A Windows program writes the Windows side's file: every value in it is hostile. A file of
    /// all-ones counters and the largest start must not overflow anything (dev builds abort on
    /// overflow); a short, symlinked or non-regular file is refused without blocking.
    #[test]
    fn hostile_face_file() {
        let dir = std::env::temp_dir().join(std::format!("bstats-face-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut mem = std::vec![0u64; SIZE / 8];
        // SAFETY: test-owned memory, names and fds; sizes as the layout says.
        let t = unsafe { Table::from_raw(mem.as_mut_ptr().cast()) };
        assert!(t.init(KIND_PE, 5, u64::MAX));
        // SAFETY: test-owned memory, names and fds; sizes as the layout says.
        let bytes: &mut [u8] =
            unsafe { core::slice::from_raw_parts_mut(mem.as_mut_ptr().cast(), SIZE) };
        bytes[crate::BITMAP_OFF..crate::BITMAP_OFF + crate::ROWS / 8].fill(0xff);
        bytes[crate::ROWS_OFF..].fill(0xff);
        let f = dir.join("w5.bstats");
        std::fs::write(&f, &bytes[..]).unwrap();

        let mut buf = std::vec![0u64; SIZE / 8];
        let fd = open_face(cpath(&f).as_ptr()).unwrap();
        let (ft, fstart) = read_face_fd(fd, buf.as_mut_ptr(), 5, 1).unwrap();
        assert_eq!(fstart, u64::MAX);
        assert!(
            read_face_fd(fd, buf.as_mut_ptr(), 6, 1).is_none(),
            "another pid"
        );
        let mut fc = [0u64; COLS];
        ft.sum_into(&mut fc);
        let d: [u64; COLS] = core::array::from_fn(|c| 7u64.wrapping_add(fc[c]));
        let _ = line_values(&d);
        let mut line = LineBuf::default();
        format_line(&mut line, 1, 5, 0, 1, u64::MAX, &d);
        assert!(
            line.as_bytes()
                .starts_with(b"boundary: pid=1 wpid=5 s=1 t=")
        );
        // SAFETY: test-owned memory, names and fds; sizes as the layout says.
        unsafe { libc::close(fd) };

        // short file
        std::fs::write(&f, &bytes[..SIZE - 1]).unwrap();
        let fd = open_face(cpath(&f).as_ptr()).unwrap();
        assert!(read_face_fd(fd, buf.as_mut_ptr(), 5, 1).is_none());
        // SAFETY: test-owned memory, names and fds; sizes as the layout says.
        unsafe { libc::close(fd) };
        // symlink as the last component
        let l = dir.join("w6.bstats");
        std::os::unix::fs::symlink(&f, &l).unwrap();
        assert!(open_face(cpath(&l).as_ptr()).is_none());
        // a FIFO: refused, and the open does not block on it
        let fifo = dir.join("w7.bstats");
        // SAFETY: test-owned memory, names and fds; sizes as the layout says.
        assert_eq!(unsafe { libc::mkfifo(cpath(&fifo).as_ptr(), 0o600) }, 0);
        assert!(open_face(cpath(&fifo).as_ptr()).is_none());
        // a directory
        assert!(open_face(cpath(&dir).as_ptr()).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Tests that use REG_BUF run one at a time.
    static REG_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn name_fits_macos_limit() {
        let mut p = P::new();
        let c = shm_name(&mut p).unwrap();
        // SAFETY: NUL-terminated name from shm_name.
        let own = unsafe { core::ffi::CStr::from_ptr(c) }.to_bytes();
        assert!(own.len() <= SHM_NAME_MAX, "{own:?}");
        assert!(parse_name(own).is_some());
        // the largest: macOS pids stay below 100000; a start key in µs up to the year 2500
        let mut p = P::new();
        shm_name_for(&mut p, 99_999, 16_725_225_600_000_000).unwrap();
        assert!(p.n <= SHM_NAME_MAX, "{}", p.n);
        let mut p = P::new();
        assert!(
            shm_name_for(&mut p, u32::MAX, u64::MAX).is_none(),
            "a name past macOS's 31 bytes is refused ({} bytes)",
            p.n
        );
    }

    #[test]
    fn parse_name_is_strict() {
        assert_eq!(parse_name(b"/mvgbs-1f-abc"), Some((0x1f, 0xabc)));
        assert_eq!(parse_name(b"/mvgbs-1-0"), Some((1, 0)));
        for bad in [
            &b""[..],
            b"/mvgbs-",
            b"/mvgbs-1-",
            b"/mvgbs--1",
            b"/mvgbs-0-1",
            b"/mvgbs-01-1",
            b"/mvgbs-1-01",
            b"/mvgbs-1F-1",
            b"/mvgbs-1-1-1",
            b"/mvgbs-1-1 ",
            b"/mvgbs-123456789-1",
            b"/mvgbs-1-11111111111111111",
            b"/mvgbs-12345678-1234567890abcdef",
            b"/etc/passwd",
            b"mvgbs-1-1",
            b"/vmmate-bs-1-1",
        ] {
            assert_eq!(parse_name(bad), None, "{bad:?}");
        }
    }

    /// The registry directory is made and opened one component at a time, never
    /// through a link at any of them.
    #[test]
    fn registry_dir_refuses_a_link_at_any_component() {
        let root = std::env::temp_dir().join(std::format!("bstats-regdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (prefix, elsewhere) = (root.join("prefix"), root.join("elsewhere"));
        std::fs::create_dir_all(prefix.join("drive_c/windows")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let at = |pre: &std::path::Path| {
            let mut p = P::new();
            p.push(pre.as_os_str().as_bytes());
            registry_dir(&p)
        };
        std::os::unix::fs::symlink(&elsewhere, prefix.join("drive_c/windows/vmmate")).unwrap();
        assert!(at(&prefix).is_none());
        assert!(
            !elsewhere.join("bstats").exists(),
            "nothing made through the link"
        );
        std::fs::remove_file(prefix.join("drive_c/windows/vmmate")).unwrap();
        let fd = at(&prefix).unwrap();
        // SAFETY: our fd.
        unsafe { libc::close(fd) };
        assert!(prefix.join(REGISTRY_DIR).is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn registry_unlinks_dead_and_reused() {
        let _g = REG_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(std::format!("bstats-reg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.as_os_str().as_bytes();
        let name = |pid: u32, key: u64| {
            let mut p = P::new();
            shm_name_for(&mut p, pid, key).unwrap();
            std::vec::Vec::from(&p.b[..p.n])
        };
        let shm = |n: &[u8], create: bool| {
            let c = std::ffi::CString::new(n).unwrap();
            let fl = if create {
                libc::O_RDWR | libc::O_CREAT
            } else {
                libc::O_RDWR
            };
            // SAFETY: NUL-terminated name.
            let fd = unsafe { libc::shm_open(c.as_ptr(), fl, 0o600 as libc::c_uint) };
            if fd >= 0 {
                // SAFETY: our fd.
                unsafe { libc::close(fd) };
            }
            fd >= 0
        };
        let me = std::process::id();
        let my_key = start_key(me).unwrap();
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let parent = std::os::unix::process::parent_id();
        let parent_key = start_key(parent).unwrap();
        let dead_name = name(dead, 0x1234);
        let reused_name = name(me, my_key + 1);
        let live_name = name(parent, parent_key);
        let own = name(me, my_key);
        assert!(shm(&dead_name, true) && shm(&reused_name, true));
        let mut reg = std::vec::Vec::new();
        for l in [
            &dead_name[..],
            b"/etc/passwd",
            &live_name,
            b"/mvgbs-1-01",
            &reused_name,
            &own,
            b"garbage line with no name",
        ] {
            reg.extend_from_slice(l);
            reg.push(b'\n');
        }
        let f = dir.join("vmmate-bstats-shm.list");
        std::fs::write(&f, &reg).unwrap();
        registry_sweep_in(d, Some(&own));
        assert!(!shm(&dead_name, false), "a dead pid's object is unlinked");
        assert!(
            !shm(&reused_name, false),
            "a reused pid's object is unlinked"
        );
        let mut want = live_name.clone();
        want.push(b'\n');
        want.extend_from_slice(&own);
        want.push(b'\n');
        assert_eq!(std::fs::read(&f).unwrap(), want);
        // a second sweep keeps the file as it is (own once, at the end)
        registry_sweep_in(d, Some(&own));
        assert_eq!(std::fs::read(&f).unwrap(), want);

        // the lock: a sweep while another process holds it gives up and changes nothing
        let held = std::fs::File::open(&f).unwrap();
        use std::os::fd::AsRawFd;
        // SAFETY: our fd.
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
        let t = std::time::Instant::now();
        registry_sweep_in(d, Some(&name(me, my_key + 2)));
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(std::fs::read(&f).unwrap(), want);
        drop(held);

        // the cap: an over-full registry is read up to REG_CAP and stays under it
        let mut big = std::vec::Vec::new();
        while big.len() < 2 * REG_CAP {
            big.extend_from_slice(b"/mvgbs-1-1\n");
        }
        std::fs::write(&f, &big).unwrap();
        registry_sweep_in(d, Some(&own));
        let after = std::fs::read(&f).unwrap();
        assert!(after.len() <= REG_CAP && after.ends_with(&want[live_name.len() + 1..]));
        // a registry that is a symlink is refused
        std::fs::remove_file(&f).unwrap();
        std::os::unix::fs::symlink(dir.join("elsewhere"), &f).unwrap();
        registry_sweep_in(d, Some(&own));
        assert!(!dir.join("elsewhere").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_process_of_another_sandbox_counts_as_running() {
        assert!(listed_alive(Some(7), 7, 0, 0));
        assert!(!listed_alive(Some(8), 7, 0, 0), "a reused pid");
        assert!(listed_alive(None, 7, 0, 0));
        assert!(
            listed_alive(None, 7, -1, libc::EPERM),
            "kill's EPERM: another sandbox's live process"
        );
        assert!(!listed_alive(None, 7, -1, libc::ESRCH));
    }

    #[test]
    fn registry_is_inside_the_prefix() {
        let root = std::env::temp_dir().join(std::format!("bstats-pfx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut p = P::new();
        p.push(root.as_os_str().as_bytes());
        let dir = root.join(REGISTRY_DIR);
        for made in [false, true] {
            let fd = registry_dir(&p).unwrap_or_else(|| panic!("existing directory: {made}"));
            // SAFETY: our fd.
            unsafe { libc::close(fd) };
            assert!(dir.is_dir(), "created step by step");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_registry_is_swept_once() {
        let _g = REG_TEST.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(std::format!("bstats-legacy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.as_os_str().as_bytes();
        let f = dir.join(REGISTRY_FILE);
        let shm = |n: &str, create: bool| {
            let c = std::ffi::CString::new(n).unwrap();
            let fl = if create {
                libc::O_RDWR | libc::O_CREAT
            } else {
                libc::O_RDWR
            };
            // SAFETY: NUL-terminated name.
            let fd = unsafe { libc::shm_open(c.as_ptr(), fl, 0o600 as libc::c_uint) };
            if fd >= 0 {
                // SAFETY: our fd.
                unsafe { libc::close(fd) };
            }
            fd >= 0
        };
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let parent = std::os::unix::process::parent_id();
        let dead_name = std::format!("/vmmate-bs-{dead:x}-1234");
        let live_name = std::format!("/vmmate-bs-{parent:x}-{:x}", start_key(parent).unwrap());
        assert!(shm(&dead_name, true));
        // no registry: nothing is created
        registry_sweep_in(d, None);
        assert!(!f.exists());
        std::fs::write(
            &f,
            std::format!(
                "{dead_name}
/mvgbs-1-1
{live_name}
"
            ),
        )
        .unwrap();
        registry_sweep_in(d, None);
        assert!(
            !shm(&dead_name, false),
            "an ended process's old object is unlinked"
        );
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            std::format!(
                "{live_name}
"
            )
        );
        std::fs::write(
            &f,
            std::format!(
                "{dead_name}
"
            ),
        )
        .unwrap();
        registry_sweep_in(d, None);
        assert!(!f.exists(), "an emptied old registry goes");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
