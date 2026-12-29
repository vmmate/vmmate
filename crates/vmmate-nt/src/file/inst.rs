// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! INST1 part 1: the per-file path of an installer (`VMMATE_INSTALL_FAST`; unset = `files` since r2).
//!
//! Wine's msi.dll extracts each file with `CreateFileW(CREATE_ALWAYS)`, a `WriteFile` per 32 KiB
//! block, `SetFileTime` and `CloseHandle`. Measured on msi-inkscape (11,671 files, msiexec's
//! critical thread): NtSetInformationFile 8.13 % (`fchmod` 2.50, `fremovexattr` 2.23, `fstat`
//! 0.12 inside `fd_set_file_info`), NtCreateFile 19.34 % (`fstatat` 3.72, `getattrlistat` 1.24,
//! K4.6's parent `stat` 1.05). Four pieces cut system calls that decide nothing; ntdll's glue (a
//! lane patch on dlls/ntdll/unix/file.c) only asks the functions here:
//!
//! - **A1 `basic`** ([`vmm_inst_basic`]): `NtSetInformationFile(FileBasicInformation)` with
//!   `FileAttributes` 0 (what `SetFileTime` sends) leaves the attributes alone, as Windows does
//!   (MS-FSA 2.1.5.15.2: attributes change only "if InputBuffer.FileAttributes != 0"). Wine calls
//!   `fd_set_file_info(fd, 0, hidden)` anyway: `fstat`, `fchmod` (adds the write bits, so READONLY
//!   goes) and `fremovexattr` (HIDDEN and SYSTEM go). With the piece on a file keeps the attributes
//!   it was created with, and the hidden-bit lookup is not needed either. Times are still set.
//! - **A2 `chmod`** ([`vmm_inst_chmod`]): `fd_set_file_info` skips the `fchmod` whose mode is the
//!   one its `fstat` just returned (the file's change time then stays as it was).
//! - **B `parent`** ([`vmm_inst_parent`], [`parent_note`]): the name lookup has just done `fstatat` on
//!   the directory that will hold a missing last element; K4.6's creation
//!   ([`super::open::vmm_file_open_local2`]) takes that directory's device from a one-shot note
//!   instead of a `stat` of its own, when the note names exactly the parent of the name it creates
//!   and the device is already known to be a local disk. Anything else: the `stat` as before. The
//!   check of the made file's own device after the creation stays.
//! - **C `case`** ([`vmm_inst_case_dev`]): the same `fstatat`'s device finds the directory's case
//!   sensitivity in Wine's `fs_cache` (keyed by device) without `getattrlistat`, when that device
//!   is cached. Not cached: asked of the volume as before.
//!
//! **Switch.** `VMMATE_INSTALL_FAST`: unset, `0` or `off` = every
//! function answers "as today"; `1` = every piece; otherwise a list of `basic`, `chmod`, `parent`,
//! `case`, `files` (those four) and `reg` (part 2, the registry: deferred closes of key handles,
//! vmmate-server dclose.rs, turned on from [`decide_once`]; the native server reads the same
//! piece from its own environment for its spin).
//! `VMMATE_NT=0` turns everything off, `VMMATE_NT_FILE=0` the four file pieces. Set to any value
//! (`0` too) the hooks count and the process prints one `vmmate-nt: inst1 pid N: ...` line on
//! stderr at exit, so both arms of an A/B show that the variable reached the process, and a second
//! line (`inst1 pid N: reg ...`) with the requests the process sent to the native registry server
//! by operation and what its mirror answered locally (part 2's before and after).

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// The pieces (`VMM_INST_*` in vmmate_nt.h).
pub const INST_BASIC: u32 = 1;
pub const INST_CHMOD: u32 = 2;
pub const INST_PARENT: u32 = 4;
pub const INST_CASE: u32 = 8;
/// Part 2 (the registry): deferred closes of key handles (vmmate-server dclose.rs).
pub const INST_REG: u32 = 16;
/// The four file pieces (`files`).
pub const INST_FILES: u32 = INST_BASIC | INST_CHMOD | INST_PARENT | INST_CASE;
/// The variable is set (any value): the hooks count, also when they change nothing.
pub const INST_COUNT: u32 = 0x100;
const DECIDED: u32 = 0x8000_0000;

static FEATURES: AtomicU32 = AtomicU32::new(0);

/// The pieces a value of `VMMATE_INSTALL_FAST` names (pure; tested): `0`, `off` or nothing = none,
/// `1` = all, otherwise names separated by commas or white space (unknown names are ignored).
pub fn parse(v: &[u8]) -> u32 {
    let v = crate::config::trim(v);
    if v == b"0" || v.eq_ignore_ascii_case(b"off") {
        return 0;
    }
    if v == b"1" {
        return INST_FILES | INST_REG;
    }
    v.split(|&c| c == b',' || c.is_ascii_whitespace())
        .fold(0, |m, name| {
            m | match name {
                n if n.eq_ignore_ascii_case(b"basic") => INST_BASIC,
                n if n.eq_ignore_ascii_case(b"chmod") => INST_CHMOD,
                n if n.eq_ignore_ascii_case(b"parent") => INST_PARENT,
                n if n.eq_ignore_ascii_case(b"case") => INST_CASE,
                n if n.eq_ignore_ascii_case(b"files") => INST_FILES,
                n if n.eq_ignore_ascii_case(b"reg") => INST_REG,
                _ => 0,
            }
        })
}

/// The features from the configuration (pure; tested): the pieces that are on, and
/// [`INST_COUNT`] only when the census was asked for (`census` in the value): without it no
/// process pays for counters nobody reads.
pub fn decide(cfg: &crate::config::Config) -> u32 {
    if cfg.install_census {
        cfg.install_fast | INST_COUNT
    } else {
        cfg.install_fast
    }
}

/// Does a value of `VMMATE_INSTALL_FAST` ask for the census (the word `census` in its list)?
pub fn names_census(v: &[u8]) -> bool {
    v.split(|&c| c == b',' || c.is_ascii_whitespace())
        .any(|n| n.eq_ignore_ascii_case(b"census"))
}

/// The process's features (decided on first use); the census is registered with them.
pub(super) fn features() -> u32 {
    let f = FEATURES.load(Ordering::Relaxed);
    if f & DECIDED != 0 {
        return f & !DECIDED;
    }
    decide_once(crate::config())
}

/// Decides the features; the first time, the pieces that need it start, and with `census` in the
/// value the census is registered and the registry client counts its requests by operation.
fn decide_once(cfg: &crate::config::Config) -> u32 {
    let f = decide(cfg);
    if FEATURES.swap(f | DECIDED, Ordering::Relaxed) & DECIDED == 0 {
        if cfg.install_census {
            vmmate_server::client::count_ops(true);
            // SAFETY: registering a plain extern "C" function, once.
            unsafe { libc::atexit(print_census) };
        }
        // part 2, D: the one place that turns deferred closes on for this process (they start
        // when the registry ring is open and only if its server takes them)
        if f & INST_REG != 0 {
            vmmate_server::client::dq_want();
        }
    }
    f
}

/// The process's start (lib.rs, when the configuration is first read): decided here, so the
/// census counts the registry requests made before the first file hook runs.
#[cfg(not(test))]
pub(crate) fn start(cfg: &crate::config::Config) {
    decide_once(cfg);
}

/// The pieces that are on, and `VMM_INST_COUNT` (the census was asked for). 0 = nothing of INST1
/// runs (`VMMATE_INSTALL_FAST=0` or `off` without `census`, `VMMATE_NT_FILE=0`, `VMMATE_NT=0`):
/// the glue calls nothing else of B and C.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_inst_features() -> u32 {
    features()
}

// ------------------------------------------------------------------ counters and the census

pub mod ctr {
    /// [`super::vmm_inst_basic`]: calls, calls with attributes 0, calls answered "leave them alone"
    pub const BASIC: usize = 0;
    pub const BASIC_ZERO: usize = 1;
    pub const BASIC_SKIP: usize = 2;
    /// [`super::vmm_inst_chmod`]: calls, calls with equal modes, calls answered "skip it"
    pub const CHMOD: usize = 3;
    pub const CHMOD_SAME: usize = 4;
    pub const CHMOD_SKIP: usize = 5;
    /// notes stored; creations that used the note instead of the `stat`; creations with the piece on
    /// and no usable note (another path, a note another thread replaced, a device not known yet)
    pub const PARENT: usize = 6;
    pub const PARENT_DEV: usize = 7;
    pub const PARENT_MISS: usize = 8;
    /// [`super::vmm_inst_case_dev`]: calls, calls answered from the cache
    pub const CASE: usize = 9;
    pub const CASE_DEV: usize = 10;
    pub const N: usize = 11;
    pub const NAMES: [&str; N] = [
        "basic",
        "basic-zero",
        "basic-skip",
        "chmod",
        "chmod-same",
        "chmod-skip",
        "parent",
        "parent-dev",
        "parent-miss",
        "case",
        "case-dev",
    ];
}

/// The counters on their own cache lines (128 bytes on Apple Silicon), apart from the note.
#[repr(C, align(128))]
struct Counters([AtomicU64; ctr::N]);
static COUNTERS: Counters = Counters([const { AtomicU64::new(0) }; ctr::N]);

/// Counts only while the variable is set (`f`: the caller's [`features`]).
pub(super) fn bump(f: u32, which: usize) {
    if f & INST_COUNT != 0
        && let Some(c) = COUNTERS.0.get(which)
    {
        c.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn counter(which: usize) -> u64 {
    COUNTERS
        .0
        .get(which)
        .map_or(0, |c| c.load(Ordering::Relaxed))
}

/// The census line's longest form (PIPE_BUF on macOS, the smallest of the hosts).
const CENSUS_MAX: usize = 512;

/// INST1's census at exit (`census` in the value of `VMMATE_INSTALL_FAST`): the pieces as decided and every
/// counter above. At most PIPE_BUF (512 on macOS) bytes, newline included.
fn census_line() -> crate::log::Buf<CENSUS_MAX> {
    use core::fmt::Write;
    let mut b = crate::log::Buf::<CENSUS_MAX>::new();
    // SAFETY: plain libc call.
    let pid = unsafe { libc::getpid() };
    let _ = write!(
        b,
        "vmmate-nt: inst1 pid {pid}: switch {}",
        features() & !INST_COUNT
    );
    for (i, n) in ctr::NAMES.iter().enumerate() {
        let _ = write!(b, " {n} {}", counter(i));
    }
    b.len = b.len.min(CENSUS_MAX - 1);
    if let Some(end) = b.buf.get_mut(b.len) {
        *end = b'\n';
        b.len += 1;
    }
    b
}

/// The registry line's counters (part 2's A/B, both arms): requests this process sent to the
/// native registry server, and what its mirror answered without one.
pub const REG_NAMES: [&str; 17] = [
    "calls", "sleep", "open", "create", "set", "close", "other", "lopen", "lomiss", "lclose",
    "lcmiss", "adopt", "dclose", "dflush", "dsync", "dinval", "dnoslot",
];

/// The values of [`REG_NAMES`]: the ring's calls and the ones that slept for their reply; the
/// requests by operation counted since the start (opens, creates, value sets, closes, every
/// other); opens and closes the mirror answered and missed; local handles the server adopted;
/// part 2's deferred closes (all 0 while `reg` is off): closes answered in the process,
/// requests sent while closes were queued, closes sent as requests, second closes of a queued
/// value answered in the process, slots refused (none free, or one the server no longer takes
/// from: the process then defers nothing).
fn reg_counts() -> [u64; 17] {
    use vmmate_server::{client, dclose, proto};
    let mut st = [0u64; 11];
    // SAFETY: `st` holds the 11 values asked for.
    unsafe { vmmate_server::ffi::vmm_regfast_stats(st.as_mut_ptr(), 11) };
    let ring = |i: usize| {
        client::COUNTS
            .get(i)
            .map_or(0, |c| c.load(Ordering::Relaxed))
    };
    let named = [
        proto::OP_OPEN_KEY,
        proto::OP_CREATE_KEY,
        proto::OP_SET_KEY_VALUE,
        proto::OP_CLOSE_HANDLE,
    ]
    .map(client::op_count);
    let all: u64 = (0..client::OPS as u32).map(client::op_count).sum();
    [
        ring(0),
        ring(3),
        named[0],
        named[1],
        named[2],
        named[3],
        all - named.iter().sum::<u64>(),
        st[6],
        st[8],
        st[7],
        st[9],
        st[10],
        client::DQ.count(dclose::ctr::DCLOSE),
        client::DQ.count(dclose::ctr::DFLUSH),
        client::DQ.count(dclose::ctr::DSYNC),
        client::DQ.count(dclose::ctr::DINVAL),
        client::DQ.count(dclose::ctr::DNOSLOT),
    ]
}

/// The census's second line (`vmmate-nt: inst1 pid N: reg calls C sleep L open O ...`), at most
/// PIPE_BUF bytes with its newline.
fn reg_line(vals: &[u64; 17]) -> crate::log::Buf<CENSUS_MAX> {
    use core::fmt::Write;
    let mut b = crate::log::Buf::<CENSUS_MAX>::new();
    // SAFETY: plain libc call.
    let pid = unsafe { libc::getpid() };
    let _ = write!(b, "vmmate-nt: inst1 pid {pid}: reg");
    for (n, v) in REG_NAMES.iter().zip(vals) {
        let _ = write!(b, " {n} {v}");
    }
    b.len = b.len.min(CENSUS_MAX - 1);
    if let Some(end) = b.buf.get_mut(b.len) {
        *end = b'\n';
        b.len += 1;
    }
    b
}

/// Writes the census lines only when stderr takes them at once: a full pipe nobody drains never
/// holds the exit (POLLOUT on a pipe means at least PIPE_BUF bytes free, and no line is longer).
extern "C" fn print_census() {
    for b in [census_line(), reg_line(&reg_counts())] {
        let mut p = libc::pollfd {
            fd: 2,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one pollfd on the stack; a write of an owned buffer, its result ignored.
        unsafe {
            if libc::poll(&mut p, 1, 0) == 1 && p.revents & libc::POLLOUT != 0 {
                let _ = libc::write(2, b.buf.as_ptr().cast(), b.len);
            }
        }
    }
}

// ------------------------------------------------------------------ A1, A2, C

/// A1: `NtSetInformationFile(FileBasicInformation)`. 1 = `FileAttributes` is 0 and the piece is on:
/// leave the attributes alone (no hidden-bit lookup, no `fd_set_file_info`). 0 = as today.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_inst_basic(attrs: u32) -> i32 {
    let f = features();
    if f == 0 {
        return 0;
    }
    bump(f, ctr::BASIC);
    if attrs != 0 {
        return 0;
    }
    bump(f, ctr::BASIC_ZERO);
    if f & INST_BASIC == 0 {
        return 0;
    }
    bump(f, ctr::BASIC_SKIP);
    1
}

/// A2: `fd_set_file_info` after its `fstat`. 1 = call `fchmod` (the mode changes, or the piece is
/// off). 0 = skip it: the permission bits (the low 12) are the ones the file has.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_inst_chmod(old_mode: u32, new_mode: u32) -> i32 {
    let f = features();
    if f == 0 {
        return 1;
    }
    bump(f, ctr::CHMOD);
    if (old_mode ^ new_mode) & 0o7777 != 0 {
        return 1;
    }
    bump(f, ctr::CHMOD_SAME);
    if f & INST_CHMOD == 0 {
        return 1;
    }
    bump(f, ctr::CHMOD_SKIP);
    0
}

/// C: `cached` = Wine's `fs_cache` answer for the device `dev` of the directory that holds a missing
/// last element (0 insensitive, 1 sensitive, -1 not cached or not asked). Returns the case
/// sensitivity to use for that directory, or -1 = ask the volume as today. Device 0 is never
/// answered: it is the cache's mark of an empty entry, which a lookup of 0 would return as
/// "insensitive".
///
/// Wine's own use of the cache compares the volume's fsid first, which needs the getattrlistat
/// this piece saves; a device number alone may belong to a volume mounted after the cached one.
/// So the cache is answered only where it agrees with what this process itself found for the
/// device since the last volume change: the device is a local APFS or HFS+ disk (open.rs
/// [`super::open::known_local`]), and [`volwatch`] holds its case, read from the mounted volume
/// when the disk was found local, and dropped with that on every mount, unmount or change.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_inst_case_dev(dev: u64, cached: i32) -> i32 {
    let f = features();
    if f == 0 {
        return -1;
    }
    bump(f, ctr::CASE);
    // the watcher starts with the first hooked lookup, not with every process (its first answer
    // is "ask the volume": nothing was read under it yet)
    if f & INST_CASE != 0 {
        volwatch::start();
    }
    if f & INST_CASE == 0
        || dev == 0
        || !matches!(cached, 0 | 1)
        || !super::open::known_local(dev)
        || volwatch::case_of(dev) != Some(cached == 1)
    {
        return -1;
    }
    bump(f, ctr::CASE_DEV);
    cached
}

/// C: the case of each local disk this process found since the last volume change, and the
/// watcher that forgets them (and the local-disk table) on every mount, unmount or change.
pub(super) mod volwatch {
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    /// The watcher is registered: every later mount, unmount or file-system change bumps [`GEN`]
    /// and clears [`CASES`] and the local-disk table (until it is, no case is learnt).
    static WATCHING: AtomicBool = AtomicBool::new(false);
    /// The volume generation: bumped before each clear, so a finding made across a change is
    /// dropped by whoever records it (see [`learn`]).
    static GEN: AtomicU64 = AtomicU64::new(0);
    /// `device (32 bits) | KNOWN | SENSITIVE`, 0 = free.
    static CASES: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
    const KNOWN: u64 = 1 << 32;
    const SENSITIVE: u64 = 1 << 33;

    /// The generation to read before a statfs whose finding goes into a table.
    pub(in super::super) fn generation() -> u64 {
        GEN.load(Ordering::SeqCst)
    }

    /// Did a volume change happen since `g`? Read after the finding is stored: either this sees
    /// the change, or the change's clear comes after the store and removes it.
    pub(in super::super) fn changed_since(g: u64) -> bool {
        GEN.load(Ordering::SeqCst) != g
    }

    /// The case this process found for `dev` since the last volume change, if any.
    pub(in super::super) fn case_of(dev: u64) -> Option<bool> {
        if !WATCHING.load(Ordering::Acquire) {
            return None;
        }
        let d = dev as u32 as u64;
        CASES.iter().find_map(|e| {
            let v = e.load(Ordering::Acquire);
            (v & (KNOWN | 0xffff_ffff) == d | KNOWN).then_some(v & SENSITIVE != 0)
        })
    }

    #[cfg(any(target_os = "macos", test))]
    /// Records `sensitive` for `dev`, found after [`generation`] gave `g`; nothing if no watcher
    /// runs, the table is full, or a volume changed meanwhile.
    pub(in super::super) fn record(dev: u64, sensitive: bool, g: u64) {
        if !WATCHING.load(Ordering::Acquire) {
            return;
        }
        let d = dev as u32 as u64;
        let v = d | KNOWN | if sensitive { SENSITIVE } else { 0 };
        let Some(e) = CASES
            .iter()
            .find(|e| e.load(Ordering::Relaxed) == v)
            .or_else(|| {
                CASES.iter().find(|e| {
                    e.compare_exchange(0, v, Ordering::SeqCst, Ordering::Relaxed)
                        .is_ok()
                })
            })
        else {
            return;
        };
        if changed_since(g) {
            let _ = e.compare_exchange(v, 0, Ordering::SeqCst, Ordering::Relaxed);
        }
    }

    /// Reads the case of the volume mounted on `mnt` (`statfs.f_mntonname`) as Wine's
    /// `get_dir_case_sensitivity_attr` does (an unreadable volume counts as sensitive, one
    /// without a valid answer is not recorded), and records it for `dev`.
    #[cfg(target_os = "macos")]
    pub(in super::super) fn learn(dev: u64, mnt: &[libc::c_char], g: u64) {
        if !WATCHING.load(Ordering::Acquire) || !mnt.contains(&0) {
            return;
        }
        #[repr(C)]
        struct VolCaps {
            size: u32,
            caps: libc::vol_capabilities_attr_t,
        }
        let mut attr = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: 0,
            volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_CAPABILITIES,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        };
        // SAFETY: a zeroed plain-data out buffer.
        let mut caps: VolCaps = unsafe { core::mem::zeroed() };
        // SAFETY: `mnt` is NUL-terminated (checked above); `caps` is a live buffer of the size given.
        let r = unsafe {
            libc::getattrlist(
                mnt.as_ptr(),
                (&raw mut attr).cast(),
                (&raw mut caps).cast(),
                core::mem::size_of::<VolCaps>(),
                0,
            )
        };
        if r < 0 {
            record(dev, true, g);
            return;
        }
        const BOTH: u32 = libc::VOL_CAP_FMT_CASE_SENSITIVE | libc::VOL_CAP_FMT_CASE_PRESERVING;
        let fmt = libc::VOL_CAPABILITIES_FORMAT;
        if caps.size as usize == core::mem::size_of::<VolCaps>()
            && caps.caps.valid[fmt] & BOTH == BOTH
        {
            let sensitive = caps.caps.capabilities[fmt] & libc::VOL_CAP_FMT_CASE_SENSITIVE != 0;
            record(dev, sensitive, g);
        }
    }

    /// A volume came, went or changed: nothing known about any device holds any more.
    #[cfg(any(target_os = "macos", test))]
    pub(in super::super) fn volumes_changed() {
        GEN.fetch_add(1, Ordering::SeqCst);
        for e in &CASES {
            e.store(0, Ordering::SeqCst);
        }
        super::NOTE_KEY.store(0, Ordering::Release);
        super::super::open::forget_local_disks();
    }

    /// Tests: a watcher is running (Linux has no EVFILT_FS).
    #[cfg(test)]
    pub(in super::super) fn watch_for_tests(on: bool) {
        WATCHING.store(on, Ordering::Release);
    }

    // sys/mount.h (XNU bsd/sys/mount.h): the EVFILT_FS events that change what a device is
    #[cfg(all(target_os = "macos", not(test)))]
    const VQ_MOUNT: u32 = 0x0008;
    #[cfg(all(target_os = "macos", not(test)))]
    const VQ_UNMOUNT: u32 = 0x0010;
    #[cfg(all(target_os = "macos", not(test)))]
    const VQ_DEAD: u32 = 0x0020;
    #[cfg(all(target_os = "macos", not(test)))]
    const VQ_UPDATE: u32 = 0x0100;
    #[cfg(all(target_os = "macos", not(test)))]
    const CHANGES: u32 = VQ_MOUNT | VQ_UNMOUNT | VQ_DEAD | VQ_UPDATE;

    /// Starts the watcher once: a kqueue with EVFILT_FS registered here (XNU posts VQ_MOUNT from
    /// every mount and VQ_UNMOUNT from every unmount, vfs_syscalls.c `vfs_notify_mount` and
    /// `dounmount`), then a detached thread, with every signal blocked, that waits in kevent.
    /// [`WATCHING`] is set only once the registration is in, so no change is missed after it.
    #[cfg(all(target_os = "macos", not(test)))]
    pub(in super::super) fn start() {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if STARTED.load(Ordering::Relaxed) || STARTED.swap(true, Ordering::AcqRel) {
            return;
        }
        // SAFETY: a new kqueue and one registration on it; a detached thread started with every
        // signal blocked (Wine's handlers expect a Wine thread), then the caller's mask restored.
        unsafe {
            let kq = libc::kqueue();
            if kq < 0 {
                return;
            }
            let ev = libc::kevent {
                ident: 0,
                filter: libc::EVFILT_FS,
                flags: libc::EV_ADD | libc::EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: core::ptr::null_mut(),
            };
            if libc::kevent(kq, &ev, 1, core::ptr::null_mut(), 0, core::ptr::null()) != 0 {
                libc::close(kq);
                return;
            }
            let mut all: libc::sigset_t = core::mem::zeroed();
            let mut old: libc::sigset_t = core::mem::zeroed();
            libc::sigfillset(&mut all);
            libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
            let mut attr: libc::pthread_attr_t = core::mem::zeroed();
            libc::pthread_attr_init(&mut attr);
            libc::pthread_attr_setdetachstate(&mut attr, libc::PTHREAD_CREATE_DETACHED);
            libc::pthread_attr_setstacksize(&mut attr, 32 << 10);
            let mut t: libc::pthread_t = core::mem::zeroed();
            let ok =
                libc::pthread_create(&mut t, &attr, main, kq as usize as *mut libc::c_void) == 0;
            libc::pthread_attr_destroy(&mut attr);
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, core::ptr::null_mut());
            if ok {
                WATCHING.store(true, Ordering::Release);
                // what was found before the watcher ran may predate a change it did not see
                volumes_changed();
            } else {
                libc::close(kq);
            }
        }
    }

    #[cfg(all(target_os = "macos", not(test)))]
    extern "C" fn main(arg: *mut libc::c_void) -> *mut libc::c_void {
        let kq = arg as usize as i32;
        // user-initiated, not background: under load a background thread waits for the CPU, and
        // every moment its clear comes late a remount's reused device number keeps the old answer
        // SAFETY: QoS of this thread only.
        unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0)
        };
        loop {
            // SAFETY: a zeroed kevent is a valid out-buffer.
            let mut out: libc::kevent = unsafe { core::mem::zeroed() };
            // SAFETY: waiting on our own kqueue for one event.
            let n =
                unsafe { libc::kevent(kq, core::ptr::null(), 0, &mut out, 1, core::ptr::null()) };
            if n < 0 {
                if crate::host::errno() == libc::EINTR {
                    continue;
                }
                // the watcher is gone: nothing may be answered from the cache any more
                WATCHING.store(false, Ordering::Release);
                volumes_changed();
                return core::ptr::null_mut();
            }
            if n > 0 && out.filter == libc::EVFILT_FS && out.fflags & CHANGES != 0 {
                volumes_changed();
            }
        }
    }

    /// No EVFILT_FS (the Linux test host): no watcher, so the case piece answers nothing there
    /// (as the glue's own Linux stub). Crate tests never start one either: a real watcher would
    /// clear the tables under tests that hold the switch; they use [`watch_for_tests`].
    #[cfg(any(not(target_os = "macos"), test))]
    pub(in super::super) fn start() {}
}

// ------------------------------------------------------------------ B: the parent note

/// The note: one slot for the process, two words, no lock, no allocation, no thread-local.
///
/// `NOTE_DEV` holds `sequence << 32 | device` (the device truncated as open.rs truncates it for
/// its table of local disks); it only ever changes by a compare-exchange that adds 1 to the
/// sequence, so a sequence value names one stored device for good. `NOTE_KEY` holds [`note_key`] of
/// the directory's spelling, the noting thread and that sequence; 0 = no note.
///
/// **Why a take never returns a device another thread stored.** A take computes the key from its
/// own thread, the parent of the name it creates and the sequence it reads in `NOTE_DEV`, and only
/// a successful `compare_exchange(key, 0)` of `NOTE_KEY` returns the device read with that sequence.
/// For one directory the key is a bijection of the thread and of the sequence, so `NOTE_KEY` can
/// equal it only through a store this thread made for this directory after it installed exactly
/// that sequence, and the word with that sequence is the one it installed. A writer that loses the
/// compare-exchange of `NOTE_DEV` three times stores nothing; a writer whose key store comes late
/// (after another writer moved the sequence) leaves a key no take computes. Either way the note is
/// lost and the creation does its `stat`. Keys of different directories or threads can only meet
/// by a collision of the 64-bit hash (FNV-1a over the bytes, then mixed); the note compares
/// spellings and opens nothing, and the creation still checks the made file's own device, so a
/// collision an application constructs gains nothing its own rename of the parent could not.
/// Nothing here blocks or can be left locked by a thread that ends between two steps, and a signal
/// handler that notes and takes on the same thread only makes the interrupted note unusable.
///
/// (Writing the device with a plain store between two key stores is not enough: a writer that
/// cleared the key first and stores its device after another writer published would hand that
/// other writer's take its device.)
static NOTE_KEY: AtomicU64 = AtomicU64::new(0);
static NOTE_DEV: AtomicU64 = AtomicU64::new(0);

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const GOLDEN: u64 = 0x9e37_79b9_7f4a_7c15;

/// FNV-1a over the directory's bytes, then its length and the calling thread (a bijection of the
/// thread for one directory).
fn dir_hash(dir: &[u8]) -> u64 {
    let h = dir
        .iter()
        .fold(FNV_OFFSET, |h, &b| (h ^ b as u64).wrapping_mul(FNV_PRIME));
    let h = (h ^ dir.len() as u64).wrapping_mul(FNV_PRIME);
    // SAFETY: plain libc call.
    let thread = unsafe { libc::pthread_self() } as usize as u64;
    (h ^ thread).wrapping_mul(GOLDEN)
}

/// The key of a directory hash and a sequence (`seq` < 2^32): a bijection of either for a fixed
/// other (an odd multiple of `seq`, then splitmix64's finalizer), never 0.
fn note_key(hash: u64, seq: u64) -> u64 {
    let mut k = hash ^ seq.wrapping_mul(GOLDEN);
    k = (k ^ (k >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    k = (k ^ (k >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    (k ^ (k >> 31)).max(1)
}

/// B: the name lookup's `fstatat` of the directory that holds a missing last element: its Unix path
/// (`dir_len` bytes, absolute, no trailing slash, exactly as the final Unix name spells it up to the
/// last slash) and `st_dev`, noted for this thread's next creation. A relative or overlong path
/// stores nothing. A null or empty path drops the note: the lookup found a whole name, so a note
/// left from an earlier lookup (whose creation never took it) must not answer a later creation.
///
/// # Safety
/// `dir` is NULL or readable for `dir_len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_inst_parent(dir: *const libc::c_char, dir_len: u32, dev: u64) {
    let f = features();
    if f == 0 {
        return;
    }
    // B and C: a watcher drops the note and what is known of each volume on every mount, unmount
    // or change; it starts here, with the first lookup that may create, so a process that never
    // makes a file never runs one
    if f & (INST_PARENT | INST_CASE) != 0 {
        volwatch::start();
    }
    if dir.is_null() || dir_len == 0 || dir_len as usize > super::share::UNIX_MAX {
        NOTE_KEY.store(0, Ordering::Release);
        return;
    }
    // SAFETY: caller contract; the length was bounded above.
    let dir = unsafe { core::slice::from_raw_parts(dir.cast::<u8>(), dir_len as usize) };
    if dir.first() != Some(&b'/') {
        NOTE_KEY.store(0, Ordering::Release);
        return;
    }
    let hash = dir_hash(dir);
    let mut old = NOTE_DEV.load(Ordering::Acquire);
    for _ in 0..3 {
        let seq = ((old >> 32) + 1) & 0xffff_ffff;
        match NOTE_DEV.compare_exchange(
            old,
            seq << 32 | dev as u32 as u64,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                NOTE_KEY.store(note_key(hash, seq), Ordering::Release);
                bump(f, ctr::PARENT);
                return;
            }
            Err(now) => old = now,
        }
    }
}

/// B: the device noted for the directory that holds `unix` (the full Unix name being created,
/// absolute), once: None when this thread's last note is of another directory, was replaced by
/// another thread's, or was taken already. The directory is spelled as
/// `open.rs`'s `parent_local_disk` cuts it (`/` for a name directly under the root).
pub(super) fn parent_note(unix: &[u8]) -> Option<u64> {
    let cut = unix.iter().rposition(|&c| c == b'/')?;
    let dir = unix.get(..cut.max(1))?;
    let word = NOTE_DEV.load(Ordering::Acquire);
    let key = note_key(dir_hash(dir), word >> 32);
    NOTE_KEY
        .compare_exchange(key, 0, Ordering::AcqRel, Ordering::Relaxed)
        .ok()
        .map(|_| word & 0xffff_ffff)
}

/// Serialises the tests that flip the process-wide switch (here and in open.rs).
#[cfg(test)]
static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A test's hold on the switch: the previous value comes back when it is dropped.
#[cfg(test)]
pub(super) struct TestSwitch {
    prev: u32,
    _g: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for TestSwitch {
    fn drop(&mut self) {
        FEATURES.store(self.prev, Ordering::Relaxed);
    }
}

/// Sets the features for a test (alone: the lock is held until the guard goes), with the counters
/// and the note cleared.
#[cfg(test)]
pub(super) fn set_features_for_tests(f: u32) -> TestSwitch {
    let g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = FEATURES.load(Ordering::Relaxed);
    reset_features_for_tests(f);
    TestSwitch { prev, _g: g }
}

/// [`set_features_for_tests`] again, by a test that holds its switch already.
#[cfg(test)]
pub(super) fn reset_features_for_tests(f: u32) {
    FEATURES.store(f | DECIDED, Ordering::Relaxed);
    for c in &COUNTERS.0 {
        c.store(0, Ordering::Relaxed);
    }
    NOTE_KEY.store(0, Ordering::Relaxed);
}

#[cfg(test)]
mod tests;
