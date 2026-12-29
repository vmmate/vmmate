// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-server/LICENSE)
//! CON4 (docs/designs/con4-srv-shm.md): vmmate-server's four shared objects (the registry mirror,
//! the native server's request ring, the user mirror and its slots) as server-made, unresizable
//! shared memory handed out on CON2's request `vmm_shared_fds`, instead of files in the server
//! directory that any process could truncate or replace. Switch `VMMATE_SRV_SHM=1` (shmobj
//! [`srv_shm`](crate::shmobj::srv_shm)); kills `VMMATE_NT_OFF=srv_shm_registry`, `srv_shm_user`,
//! read on both sides. Off: nothing here runs and every path is today's.
//!
//! - ntdll ([`vmm_srv_shm_adopt`], one glue line in `vmm_obj_setup` before CON3's
//!   `vmm_shared_fds_close`): takes this process's objects from the stash and maps them; the
//!   lazy opens (`vmm_regfast_open`, `vmm_srv_open`, `vmm_userfast_open`) then use them, never a path.
//! - wineserver ([`vmm_srv_native_ready`], one condition in `vmm_native_start`): the native
//!   server's ready byte carries the mirror's and the ring's client descriptors; they are checked
//!   and published as tags 6 and 7.

use crate::shmobj::{self, Family, tag};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Where a client's open takes a family's mappings from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    /// the objects [`adopt`] mapped; one that is missing or unmappable is off, never a path
    /// (con3-srv-shm.md, neither a failed request nor a server's fallback file can
    /// send a switch-on client to a file another process could have planted)
    Objects,
    /// today's files: the switch is off here, or the family is killed (in the whole environment)
    Paths,
}

/// What a client maps of each object: (tag, family, length mapped, writable).
pub const OBJECTS: [(u32, Family, usize, bool); 4] = [
    (
        tag::REGISTRY,
        Family::Registry,
        crate::layout::TOTAL_SIZE,
        false,
    ),
    (
        tag::SRV_RING,
        Family::Registry,
        crate::proto::TOTAL_SIZE,
        true,
    ),
    (tag::USER, Family::User, crate::user::TOTAL_SIZE, false),
    (tag::USER_RW, Family::User, crate::user::RW_SIZE, true),
];

/// The mappings [`adopt`] made, by [`OBJECTS`] index (0: none, or taken by its open).
static ADOPTED: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];
static ADOPT_DONE: AtomicBool = AtomicBool::new(false);
/// Where this process's opens of family `f` take their mappings from: the switch decides, never
/// what the server happened to send.
pub fn source(f: Family) -> Source {
    if shmobj::family_on(f) {
        Source::Objects
    } else {
        Source::Paths
    }
}

/// ntdll, process setup (single-threaded, after CON3's objects and before `vmm_shared_fds_close`):
/// first the switch agreement (§9): a process whose `VMMATE_SRV_SHM`, or whose registry family
/// (`VMMATE_NT_OFF=srv_shm_registry`), differs from the wineserver's would read an
/// empty registry, so it stops here with a message naming both sides (exit status 1). Then, with
/// the switch, map this process's CON4 objects. Off: no request from here and no descriptor (the
/// process's one request, made by vmmate-nt's mirror setup for the server's words,
/// names none of CON4's tags); one open of
/// `<dir>/vmmate-srv-shm`, which exists only beside a switch-on wineserver.
///
/// # Safety
/// `dir` (the server directory) is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_srv_shm_adopt(dir: *const libc::c_char, server_start: i64) {
    let mine = shmobj::decision_bits() & (SWITCH | REGISTRY);
    // SAFETY: caller contract.
    let server = unsafe { server_switch(mine & SWITCH != 0, dir, server_start) };
    if !agree(mine, server) {
        let (m, n) = mismatch_message(mine, server);
        // SAFETY: a write of a local buffer to stderr, then the process ends at once (setup is
        // single-threaded: nothing else runs, nothing to unwind).
        unsafe {
            libc::write(2, m.as_ptr().cast(), n);
            libc::_exit(1);
        }
    }
    adopt(&shmobj::family_on)
}

/// [`server_switch`]'s and the process's bits: the switch is on.
pub const SWITCH: u8 = 1;
/// The registry family is on (the switch, and no `srv_shm_registry` kill); [`shmobj::decide`]'s bit.
pub const REGISTRY: u8 = 2;
/// [`server_switch`] only: the server's registry family is known (a switch-off process reads the
/// marker, which says only that the switch is on).
pub const REGISTRY_KNOWN: u8 = 4;

/// The process (`mine`: [`SWITCH`] | [`REGISTRY`]) and the wineserver agree: the same switch and, when
/// both are on, the same registry family. A user-family mismatch is left alone: its mirror falls
/// back to requests, which the wineserver answers (only slower).
pub fn agree(mine: u8, server: u8) -> bool {
    if mine & SWITCH != server & SWITCH {
        return false;
    }
    mine & SWITCH == 0 || server & REGISTRY_KNOWN == 0 || mine & REGISTRY == server & REGISTRY
}

/// The marker a switch-on wineserver leaves in the server directory for switch-off processes, who
/// make no request: [`MARK_MAGIC`] then the server's start time (both little-endian 64-bit).
pub const MARK_NAME: &str = "vmmate-srv-shm";
const MARK_MAGIC: u64 = u64::from_le_bytes(*b"VMMSHMON");

/// The wineserver as this process learns it ([`SWITCH`], [`REGISTRY`], [`REGISTRY_KNOWN`]). A switch-on
/// process asks (the request it makes anyway): the answer carries [`tag::SRV_SHM_ON`] exactly when the
/// server's switch is on and [`tag::SRV_SHM_REGISTRY`] exactly when its registry family is. A
/// switch-off process asks for none of these tags: the server is on when `<dir>/vmmate-srv-shm` holds this
/// server's start time (a stale one from an earlier server of the same prefix does not count).
///
/// # Safety
/// `dir` is NULL or NUL-terminated.
pub unsafe fn server_switch(mine: bool, dir: *const libc::c_char, server_start: i64) -> u8 {
    if mine {
        shmobj::fetch_mask(tag::SRV_SHM_MASK);
        let mut bits = REGISTRY_KNOWN;
        for (t, bit) in [(tag::SRV_SHM_ON, SWITCH), (tag::SRV_SHM_REGISTRY, REGISTRY)] {
            let fd = shmobj::take(t);
            if fd >= 0 {
                bits |= bit;
                // SAFETY: the descriptor the server sent, now ours.
                unsafe { libc::close(fd) };
            }
        }
        return bits;
    }
    if dir.is_null() {
        return 0;
    }
    // SAFETY: caller contract.
    let d = unsafe { core::ffi::CStr::from_ptr(dir) }.to_bytes();
    let mut p = [0u8; 4096];
    let n = d.len() + 1 + MARK_NAME.len();
    if n >= p.len() {
        return 0;
    }
    p[..d.len()].copy_from_slice(d);
    p[d.len()] = b'/';
    p[d.len() + 1..n].copy_from_slice(MARK_NAME.as_bytes());
    // SAFETY: a NUL-terminated local path.
    let b = unsafe { read_mark(p.as_ptr().cast()) };
    if b == Some(server_start) { SWITCH } else { 0 }
}

/// The start time a marker at `path` holds (None: no marker, not a regular file, a symlink).
///
/// # Safety
/// `path` is NUL-terminated.
unsafe fn read_mark(path: *const libc::c_char) -> Option<i64> {
    let mut b = [0u8; 16];
    // SAFETY: caller contract; a read into a local buffer through our own descriptor.
    let got = unsafe {
        let fd = libc::open(
            path,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        );
        if fd < 0 {
            return None;
        }
        let got = libc::pread(fd, b.as_mut_ptr().cast(), b.len(), 0);
        libc::close(fd);
        got
    };
    (got == 16 && u64::from_le_bytes(b[..8].try_into().unwrap_or_default()) == MARK_MAGIC)
        .then(|| i64::from_le_bytes(b[8..].try_into().unwrap_or_default()))
}

/// The wineserver, at start (`fd.c` `main_loop`, once `server_start_time` is set; the working
/// directory is the server directory): with the switch, the marker for switch-off processes.
/// Off: nothing. A marker that cannot be made (a directory or another non-file planted at its
/// name, an unwritable directory) is one line on stderr, never a silent miss.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_srv_shm_mark(server_start: i64) {
    mark_at_start(b"", server_start)
}

/// [`vmm_srv_shm_mark`] in `dir` (as [`mark`] takes it).
pub fn mark_at_start(dir: &[u8], server_start: i64) {
    if shmobj::srv_shm() && !mark(dir, server_start) {
        let m = b"wineserver: vmmate: cannot create vmmate-srv-shm in the server directory (a non-file at that \
name, or no write access): a process started without VMMATE_SRV_SHM=1 beside this server will not be stopped\n";
        // SAFETY: a write of a constant buffer to stderr.
        unsafe { libc::write(2, m.as_ptr().cast(), m.len()) };
    }
}

/// Writes the marker for `server_start` in `dir` (bytes, ending in '/', or empty for the working
/// directory), replacing an earlier one; true when it holds `server_start` afterwards (already did:
/// nothing written). Never follows a symlink; a non-file at the name stays and makes it false.
pub fn mark(dir: &[u8], server_start: i64) -> bool {
    let mut p = [0u8; 4096];
    let n = dir.len() + MARK_NAME.len();
    if n >= p.len() {
        return false;
    }
    p[..dir.len()].copy_from_slice(dir);
    p[dir.len()..n].copy_from_slice(MARK_NAME.as_bytes());
    let path: *const libc::c_char = p.as_ptr().cast();
    // SAFETY: a NUL-terminated local path.
    if unsafe { read_mark(path) } == Some(server_start) {
        return true;
    }
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&MARK_MAGIC.to_le_bytes());
    b[8..].copy_from_slice(&server_start.to_le_bytes());
    // SAFETY: a NUL-terminated local path; a write of a local buffer through our own descriptor.
    unsafe {
        libc::unlink(path);
        let fd = libc::open(
            path,
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        );
        if fd < 0 {
            return false;
        }
        let w = libc::write(fd, b.as_ptr().cast(), b.len());
        libc::close(fd);
        w == 16
    }
}

/// What a process prints before it stops (`mine`: its [`SWITCH`] | [`REGISTRY`]; `server`: what
/// [`server_switch`] learnt). No allocation: a fixed buffer and its length.
pub fn mismatch_message(mine: u8, server: u8) -> ([u8; 320], usize) {
    let me = match (mine & SWITCH != 0, mine & REGISTRY != 0) {
        (false, _) => "this process has VMMATE_SRV_SHM unset or not 1",
        (true, true) => "this process has VMMATE_SRV_SHM=1",
        (true, false) => "this process has VMMATE_SRV_SHM=1 with VMMATE_NT_OFF=srv_shm_registry",
    };
    let srv = if server & SWITCH == 0 {
        "the wineserver does not report VMMATE_SRV_SHM=1"
    } else if server & REGISTRY_KNOWN == 0 || server & REGISTRY != 0 {
        "the wineserver reports VMMATE_SRV_SHM=1"
    } else {
        "the wineserver reports VMMATE_SRV_SHM=1 with VMMATE_NT_OFF=srv_shm_registry"
    };
    let parts = [
        "vmmate: CON4 shared memory differs: ",
        me,
        ", ",
        srv,
        "; start every process of this prefix with the same VMMATE_SRV_SHM and VMMATE_NT_OFF, or stop \
the wineserver (wineserver -k) first\n",
    ];
    let mut b = [0u8; 320];
    let mut n = 0;
    for p in parts {
        b[n..n + p.len()].copy_from_slice(p.as_bytes());
        n += p.len();
    }
    (b, n)
}

/// [`vmm_srv_shm_adopt`] with the families' decision given (tests). Once per process: makes sure
/// the one request ran (a no-op after vmmate-nt's `fetch_once`, whose mask names these tags),
/// takes the descriptors of the families that are on and maps them (one the server did not send,
/// or that does not map, stays off). A family that is off leaves its descriptors to
/// `vmm_shared_fds_close`.
pub fn adopt(on: &dyn Fn(Family) -> bool) {
    if ADOPT_DONE.swap(true, Ordering::AcqRel) {
        return;
    }
    if !on(Family::Registry) && !on(Family::User) {
        return;
    }
    shmobj::fetch_mask(tag::SRV_SHM_MASK);
    for (slot, &(t, f, len, write)) in ADOPTED.iter().zip(OBJECTS.iter()) {
        if !on(f) {
            continue;
        }
        // SAFETY: a descriptor from the stash, now ours; map_fd closes it in every case.
        if let Some(p) = unsafe { shmobj::map_fd(shmobj::take(t), len, write) } {
            slot.store(p as usize, Ordering::Release);
        }
    }
}

/// The mapping of object `t` that [`adopt`] made, now the caller's (null: none). Each open takes
/// its object once.
pub fn adopted(t: u32) -> *mut u8 {
    OBJECTS
        .iter()
        .position(|o| o.0 == t)
        .map_or(0, |i| ADOPTED[i].swap(0, Ordering::AcqRel)) as *mut u8
}

/// Tests: forget what [`adopt`] mapped (the mappings stay: tests own them).
#[doc(hidden)]
pub fn reset_for_tests() {
    for a in &ADOPTED {
        a.store(0, Ordering::Release);
    }
    ADOPT_DONE.store(false, Ordering::Release);
}

/// The wineserver's C: is `VMMATE_SRV_SHM=1` in this server (then it waits for the native
/// server with [`vmm_srv_native_ready`] instead of reading the plain ready byte)?
#[unsafe(no_mangle)]
pub extern "C" fn vmm_srv_shm() -> i32 {
    shmobj::srv_shm() as i32
}

/// The wineserver, starting the native server: wait up to `timeout_ms` for its ready byte `R`
/// on the control socket `sock`. With the registry family on it must carry exactly the mirror's
/// read-only and the ring's read-write descriptors, each the size of its layout and unresizable;
/// they become tags 6 and 7. Anything else (another byte, a missing, extra or unusable
/// descriptor, a timeout) closes every descriptor received and returns 0: the caller's failure
/// path (the native server is killed and the registry stays in the wineserver).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_srv_native_ready(sock: i32, timeout_ms: i32) -> i32 {
    native_ready(sock, timeout_ms, shmobj::family_on(Family::Registry)) as i32
}

/// [`vmm_srv_native_ready`] with the family's decision given (tests).
pub fn native_ready(sock: i32, timeout_ms: i32, registry_on: bool) -> bool {
    let mut fds = [-1i32; 4];
    let Some((byte, n)) = shmobj::recv_with_fds(sock, timeout_ms, &mut fds) else {
        return false;
    };
    let ok = byte == b'R'
        && if registry_on {
            n == 2
                && shmobj::usable(fds[0], crate::layout::TOTAL_SIZE, false)
                && shmobj::usable(fds[1], crate::proto::TOTAL_SIZE, true)
        } else {
            n == 0
        };
    if ok && registry_on {
        shmobj::publish(tag::REGISTRY, fds[0]);
        shmobj::publish(tag::SRV_RING, fds[1]);
        return true;
    }
    for &fd in &fds[..n] {
        // SAFETY: descriptors recv_with_fds handed to us.
        unsafe { libc::close(fd) };
    }
    ok
}

#[cfg(test)]
#[path = "srvshm_tests.rs"]
pub(crate) mod tests;
