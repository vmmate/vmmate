// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! NPIPE: the wineserver's side of the pipe ring (C glue: engine/patches-arm64ec, the npipe-ring
//! patch, in server/named_pipe.c). The server links this crate through vmmate-ntmem's staticlib,
//! as K9e's feed ring does. Everything here is non-blocking.

use super::ring::{self, Srv as NpipeSrv};
use crate::family::Family;

/// File options (wine/winternl.h).
pub const FILE_SYNCHRONOUS_IO_ALERT: u32 = 0x10;
pub const FILE_SYNCHRONOUS_IO_NONALERT: u32 = 0x20;
/// The pipe end's flags (server/named_pipe.c): non-blocking completion mode.
pub const NAMED_PIPE_NONBLOCKING_MODE: u32 = 0x0002;
pub const NAMED_PIPE_MESSAGE_STREAM_READ: u32 = 0x0004;

/// Whether connections get rings: the kill switch (`VMMATE_NPIPE_INPROC=0`) and
/// `VMMATE_NT_OFF=pipe_ring` (or the FILE family off) in the wineserver's environment.
pub fn wanted(c: &crate::config::Config) -> bool {
    c.npipe_inproc && c.routes_to_rust(b"pipe_ring", Family::File)
}

/// Whether a connection with these properties gets a ring (pure; tested): byte mode, both ends
/// synchronous and not alertable (phase 1, docs/designs/npipe-ring.md §2), blocking completion
/// mode and byte read mode on both ends.
pub fn eligible(message_mode: u32, flags_s: u32, flags_c: u32, opts_s: u32, opts_c: u32) -> bool {
    let sync = |o: u32| o & FILE_SYNCHRONOUS_IO_NONALERT != 0 && o & FILE_SYNCHRONOUS_IO_ALERT == 0;
    let plain = |f: u32| f & (NAMED_PIPE_NONBLOCKING_MODE | NAMED_PIPE_MESSAGE_STREAM_READ) == 0;
    message_mode == 0 && sync(opts_s) && sync(opts_c) && plain(flags_s) && plain(flags_c)
}

/// 1 when the server makes rings (read once per call from the process's configuration).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_npipe_srv_wanted() -> i32 {
    wanted(crate::config()) as i32
}

#[unsafe(no_mangle)]
pub extern "C" fn vmm_npipe_srv_eligible(
    message_mode: u32,
    flags_s: u32,
    flags_c: u32,
    opts_s: u32,
    opts_c: u32,
) -> i32 {
    eligible(message_mode, flags_s, flags_c, opts_s, opts_c) as i32
}

/// The data area size for quotas `insize`/`outsize`.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_npipe_srv_cap(insize: u32, outsize: u32) -> u32 {
    ring::cap_for(insize, outsize)
}

/// Bytes of the shm object for capacity `cap` (0 for an impossible capacity).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_npipe_srv_size(cap: u32) -> u64 {
    if cap.is_power_of_two() && (ring::CAP_MIN..=ring::CAP_MAX).contains(&cap) {
        ring::size(cap) as u64
    } else {
        0
    }
}

/// Initialises the server's record `s` and the fresh mapping `map` (size(cap) bytes, zeroed).
/// `quota_c` is the client end's `buffer_size` (it reads direction 0), `quota_s` the server end's.
/// Returns 0, or -1 for bad arguments (`s` is then left without a ring).
///
/// # Safety
/// `s` points to the C glue's `struct vmm_npipe_srv`; `map` is the server's writable mapping of
/// `vmm_npipe_srv_size(cap)` bytes, not yet sent to any process.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_npipe_srv_init(
    s: *mut NpipeSrv,
    map: *mut u8,
    cap: u32,
    opts_s: u32,
    opts_c: u32,
    quota_c: u32,
    quota_s: u32,
    generation: u32,
) -> i32 {
    if s.is_null() {
        return -1;
    }
    // SAFETY: caller contract
    let s = unsafe { &mut *s };
    *s = NpipeSrv {
        ring: core::ptr::null_mut(),
        cap: 0,
        flags: 0,
    };
    if map.is_null() || vmm_npipe_srv_size(cap) == 0 {
        return -1;
    }
    // SAFETY: caller contract
    unsafe { ring::srv_init(map, cap, [opts_s, opts_c], [quota_c, quota_s], generation) };
    s.ring = map;
    s.cap = cap;
    0
}

/// The last handle of end `end` (0 server, 1 client) went away.
///
/// # Safety
/// `s` is an initialised record (or has a NULL ring).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_npipe_srv_closed(s: *const NpipeSrv, end: u32) {
    // SAFETY: caller contract
    if let Some(s) = unsafe { s.as_ref() } {
        ring::srv_end_closed(s, end as usize & 1);
    }
}

/// `FSCTL_PIPE_DISCONNECT` on the connection.
///
/// # Safety
/// As [`vmm_npipe_srv_closed`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_npipe_srv_disconnect(s: *mut NpipeSrv) {
    // SAFETY: caller contract
    if let Some(s) = unsafe { s.as_mut() } {
        ring::srv_disconnect(s);
    }
}

/// Direction `dir`'s unread bytes in the ring (0 when it owns none), for Wine's available byte
/// counts (FilePipeLocalInformation, FileStandardInformation) of every process.
///
/// # Safety
/// As [`vmm_npipe_srv_closed`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_npipe_srv_avail(s: *const NpipeSrv, dir: u32) -> u64 {
    // SAFETY: caller contract
    unsafe { s.as_ref() }.map_or(0, |s| ring::srv_avail(s, dir as usize))
}

/// 1 while the ring owns the connection's data: the server demotes before it serves a data
/// operation itself.
///
/// # Safety
/// As [`vmm_npipe_srv_closed`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_npipe_srv_owns(s: *const NpipeSrv) -> i32 {
    // SAFETY: caller contract
    unsafe { s.as_ref() }.is_some_and(ring::srv_owns_data) as i32
}

/// The emit callback: direction `dir` (0: the server end wrote, the client end reads; 1: the
/// other way)'s unread bytes, `a` then `b`, oldest first.
pub type EmitFn = unsafe extern "C" fn(
    ctx: *mut libc::c_void,
    dir: u32,
    a: *const u8,
    alen: u64,
    b: *const u8,
    blen: u64,
);

/// Demotes the ring (lock-free, never waits): returns 0; the data is Wine's now and `emit` was
/// called for every direction with unread bytes.
///
/// # Safety
/// As [`vmm_npipe_srv_closed`], `s` writable; `emit` copies the bytes before it returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_npipe_srv_demote(
    s: *mut NpipeSrv,
    ctx: *mut libc::c_void,
    emit: EmitFn,
) -> u32 {
    // SAFETY: caller contract
    let Some(s) = (unsafe { s.as_mut() }) else {
        return 0;
    };
    ring::srv_demote(s, &mut |d, a, b| {
        // SAFETY: the glue's callback copies the slices before returning
        unsafe {
            emit(
                ctx,
                d as u32,
                a.as_ptr(),
                a.len() as u64,
                b.as_ptr(),
                b.len() as u64,
            )
        }
    });
    0
}

/// Whether unix process `pid` exists (a lock owner's liveness; EPERM counts as alive).
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // SAFETY: signal 0 only checks the process
    let r = unsafe { libc::kill(pid as i32, 0) };
    r == 0 || crate::host::errno() != libc::ESRCH
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_sync_byte_connections_get_a_ring() {
        let s = FILE_SYNCHRONOUS_IO_NONALERT;
        assert!(eligible(0, 0, 0, s, s), "CreatePipe");
        assert!(!eligible(1, 0, 0, s, s), "message mode");
        assert!(!eligible(0, 0, 0, 0, s), "an overlapped server end");
        assert!(!eligible(0, 0, 0, s, 0), "an overlapped client end");
        assert!(
            !eligible(0, 0, 0, s, FILE_SYNCHRONOUS_IO_ALERT),
            "alertable"
        );
        assert!(!eligible(0, 0, 0, s, s | FILE_SYNCHRONOUS_IO_ALERT));
        assert!(
            !eligible(0, NAMED_PIPE_NONBLOCKING_MODE, 0, s, s),
            "PIPE_NOWAIT"
        );
        assert!(
            !eligible(0, 0, NAMED_PIPE_MESSAGE_STREAM_READ, s, s),
            "message read mode"
        );
    }

    #[test]
    fn the_switches_reach_the_server() {
        let cfg = |vars: &'static [(&'static str, &'static str)]| {
            crate::config::Config::from_env(&|k| {
                vars.iter().find(|v| v.0 == k).map(|v| v.1.as_bytes())
            })
        };
        assert!(wanted(&cfg(&[])));
        assert!(!wanted(&cfg(&[("VMMATE_NPIPE_INPROC", "0")])));
        assert!(!wanted(&cfg(&[("VMMATE_NT_OFF", "pipe_ring")])));
        assert!(!wanted(&cfg(&[("VMMATE_NT_FILE", "0")])));
        assert!(
            wanted(&cfg(&[("VMMATE_NT_OFF", "io_done")])),
            "pieces are separate"
        );
    }

    #[test]
    fn sizes_and_init() {
        assert_eq!(vmm_npipe_srv_size(3), 0);
        assert_eq!(
            vmm_npipe_srv_size(ring::CAP_MIN),
            ring::size(ring::CAP_MIN) as u64
        );
        let mut s = NpipeSrv {
            ring: core::ptr::null_mut(),
            cap: 9,
            flags: 9,
        };
        assert_eq!(
            // SAFETY: a NULL map is refused before any access
            unsafe { vmm_npipe_srv_init(&mut s, core::ptr::null_mut(), 0, 0, 0, 0, 0, 0) },
            -1
        );
        assert!(s.ring.is_null() && s.cap == 0 && s.flags == 0);
        // SAFETY: a record with a NULL ring, and NULL (both allowed)
        unsafe {
            assert_eq!(vmm_npipe_srv_owns(&s), 0);
            assert_eq!(vmm_npipe_srv_owns(core::ptr::null()), 0);
            assert_eq!(vmm_npipe_srv_avail(&s, 0), 0);
            assert_eq!(vmm_npipe_srv_avail(core::ptr::null(), 1), 0);
        }
        assert!(pid_alive(std::process::id()));
        assert!(!pid_alive(0));
    }
}
