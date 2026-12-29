// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! Host pipes: a Unix FIFO or socket a Windows program holds as a file handle behaves as an
//! anonymous pipe end (docs/designs/k3-sync.md §13, engine patch 0086).
//!
//! A program started from a Mac shell or by a coding agent (`wine node.exe ... | cat`, a
//! controller reading the program's output) gets its standard handles from Unix descriptors.
//! The wineserver wraps such a descriptor in a plain file object, so `GetFileType` says
//! `FILE_TYPE_PIPE` (the volume query looks at the descriptor) while the pipe calls fail:
//! `SetNamedPipeHandleState` gets `STATUS_OBJECT_TYPE_MISMATCH` (`ERROR_INVALID_HANDLE`), which
//! libuv turns into `EBADF`, and node cannot open `process.stdout`. On Windows such a handle is
//! an anonymous pipe (NPFS), so these calls are answered here, from the descriptor:
//!
//! - `FilePipeInformation` (query and set): byte stream, blocking. Message read mode is
//!   `STATUS_INVALID_PARAMETER`, as on a Windows byte pipe; non-blocking mode is not supported.
//! - `FilePipeLocalInformation`: byte type, one instance, connected (closing once the other end
//!   is gone), the read end is the server end as with `CreatePipe`; `ReadDataAvailable` from
//!   `FIONREAD`.
//! - `FSCTL_PIPE_PEEK`: state and bytes available; data is copied for sockets (`MSG_PEEK`),
//!   never for FIFOs (Unix cannot peek one). A pipe whose writer is gone and that holds no data
//!   is `STATUS_PIPE_BROKEN`.
//! - A read that finds the end of a host pipe is `STATUS_PIPE_BROKEN` (`ERROR_BROKEN_PIPE`), not
//!   end of file, and a zero-length synchronous read waits until data or the end arrives (libuv
//!   waits for readability that way). `NtCancelSynchronousIoFile` ends that wait with
//!   `STATUS_CANCELLED` ([`vmm_hostpipe_cancel`]): libuv's `uv_read_stop` (node's
//!   `stdin.pause()`) spins on `CancelSynchronousIo` until the reader returns.
//! - Only `FD_TYPE_CHAR` descriptors are asked (patch 0086's callers): a Winsock socket handle is
//!   a socket, never a pipe end, and keeps Wine's answers.
//!
//! Switch: `VMMATE_NT_OFF=host_pipes` (and with it `VMMATE_NT_FILE=0`, `VMMATE_NT=0`).

use core::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

pub const STATUS_SUCCESS: u32 = 0;
pub const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;
pub const STATUS_INFO_LENGTH_MISMATCH: u32 = 0xC000_0004;
pub const STATUS_INVALID_PARAMETER: u32 = 0xC000_000D;
pub const STATUS_NOT_SUPPORTED: u32 = 0xC000_00BB;
pub const STATUS_PIPE_BROKEN: u32 = 0xC000_014B;
/// Not a host pipe (or the feature is off): the caller goes Wine's way.
pub const NOT_HOST_PIPE: u32 = 0xFFFF_FFFF; // VMM_NOT_HOST_PIPE

pub const FILE_PIPE_INFORMATION: u32 = 23;
pub const FILE_PIPE_LOCAL_INFORMATION: u32 = 24;

const FILE_PIPE_INBOUND: u32 = 0;
const FILE_PIPE_FULL_DUPLEX: u32 = 2;
const FILE_PIPE_CONNECTED_STATE: u32 = 3;
const FILE_PIPE_CLOSING_STATE: u32 = 4;
const FILE_PIPE_CLIENT_END: u32 = 0;
const FILE_PIPE_SERVER_END: u32 = 1;
/// macOS's pipe buffer before it grows (`PIPE_SIZE`); what a FIFO reports as its quotas
const FIFO_QUOTA: u32 = 16384;

/// What a descriptor is, as far as pipes go.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Fifo,
    Socket,
}

const OFF: u32 = 1;
const ON: u32 = 2;
static STATE: AtomicU32 = AtomicU32::new(0);

fn enabled() -> bool {
    match STATE.load(Ordering::Relaxed) {
        ON => true,
        OFF => false,
        _ => {
            let on = crate::config().routes_to_rust(b"host_pipes", crate::family::Family::File);
            STATE.store(if on { ON } else { OFF }, Ordering::Relaxed);
            on
        }
    }
}

/// The descriptor's kind when it is a host pipe and the feature is on.
pub fn kind(fd: i32) -> Option<Kind> {
    if fd < 0 || !enabled() {
        return None;
    }
    kind_of(fd)
}

fn kind_of(fd: i32) -> Option<Kind> {
    // SAFETY: libc::stat is plain C data; all-zero is a valid value.
    let mut st: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: `st` is a live local stat buffer; fstat only writes into it (a bad fd just fails).
    if unsafe { libc::fstat(fd, &mut st) } != 0 {
        return None;
    }
    match st.st_mode & libc::S_IFMT {
        libc::S_IFIFO => Some(Kind::Fifo),
        libc::S_IFSOCK => Some(Kind::Socket),
        _ => None,
    }
}

/// What the descriptor shows now: bytes to read, whether the other end is gone, its open mode.
#[derive(Clone, Copy, Debug, Default)]
pub struct Snapshot {
    pub avail: u32,
    pub hup: bool,
    pub readable: bool,
    pub writable: bool,
    pub in_quota: u32,
    pub out_quota: u32,
    pub duplex: bool,
}

fn snapshot(fd: i32, kind: Kind) -> Snapshot {
    let mut s = Snapshot::default();
    let mut n: libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int to `n`, a live local.
    if unsafe { libc::ioctl(fd, libc::FIONREAD, &mut n) } == 0 && n > 0 {
        s.avail = n as u32;
    }
    // SAFETY: F_GETFL takes no pointer argument; any fd value is safe (a bad one fails).
    let fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    let acc = if fl < 0 {
        libc::O_RDWR
    } else {
        fl & libc::O_ACCMODE
    };
    s.readable = acc != libc::O_WRONLY;
    s.writable = acc != libc::O_RDONLY;
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `p` is one live local pollfd and nfds is 1.
    if unsafe { libc::poll(&mut p, 1, 0) } == 1 {
        s.hup = p.revents & (libc::POLLHUP | libc::POLLERR) != 0
            // a readable end with nothing to read: the writers are gone
            || (s.readable && p.revents & libc::POLLIN != 0 && s.avail == 0 && kind == Kind::Fifo);
    }
    match kind {
        Kind::Fifo => {
            s.in_quota = FIFO_QUOTA;
            s.out_quota = FIFO_QUOTA;
        }
        Kind::Socket => {
            s.duplex = s.readable && s.writable;
            s.in_quota = sockopt(fd, libc::SO_RCVBUF).unwrap_or(FIFO_QUOTA);
            s.out_quota = sockopt(fd, libc::SO_SNDBUF).unwrap_or(FIFO_QUOTA);
        }
    }
    s
}

fn sockopt(fd: i32, opt: libc::c_int) -> Option<u32> {
    let mut v: libc::c_int = 0;
    let mut l = core::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `v` and `l` are live locals; `l` holds size_of::<c_int>(), the size of `v`.
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            opt,
            (&mut v as *mut libc::c_int).cast(),
            &mut l,
        )
    };
    (r == 0 && v > 0).then_some(v as u32)
}

/// `FILE_PIPE_LOCAL_INFORMATION` for a snapshot (pure; tested): ten ULONGs.
pub fn local_info(s: &Snapshot) -> [u32; 10] {
    let config = if s.duplex {
        FILE_PIPE_FULL_DUPLEX
    } else {
        FILE_PIPE_INBOUND
    };
    // CreatePipe: the read handle is the server end, the write handle the client end
    let end = if s.readable && !s.writable {
        FILE_PIPE_SERVER_END
    } else {
        FILE_PIPE_CLIENT_END
    };
    let state = if s.hup && s.avail == 0 {
        FILE_PIPE_CLOSING_STATE
    } else {
        FILE_PIPE_CONNECTED_STATE
    };
    let write_avail = if s.writable && !s.hup { s.out_quota } else { 0 };
    [
        0, // NamedPipeType: FILE_PIPE_BYTE_STREAM_TYPE
        config,
        1, // MaximumInstances
        1, // CurrentInstances
        s.in_quota,
        if s.readable { s.avail } else { 0 },
        s.out_quota,
        write_avail,
        state,
        end,
    ]
}

/// Writes `words` little-endian at the start of `out`; the byte count, or
/// `STATUS_INFO_LENGTH_MISMATCH` when they do not fit.
fn put(out: &mut [u8], words: &[u32]) -> Result<u32, u32> {
    let need = words.len() * 4;
    let Some(dst) = out.get_mut(..need) else {
        return Err(STATUS_INFO_LENGTH_MISMATCH);
    };
    for (d, w) in dst.as_chunks_mut::<4>().0.iter_mut().zip(words) {
        d.copy_from_slice(&w.to_le_bytes());
    }
    Ok(need as u32)
}

/// The caller's output buffer as a slice (empty when `out` is null).
///
/// # Safety
/// `out` is null or writable for `len` bytes, and nothing else accesses those bytes while the
/// slice lives.
unsafe fn out_buf<'a>(out: *mut u8, len: u32) -> &'a mut [u8] {
    if out.is_null() {
        return &mut [];
    }
    // SAFETY: caller contract: non-null and writable for len bytes, not accessed meanwhile.
    unsafe { core::slice::from_raw_parts_mut(out, len as usize) }
}

/// `NtQueryInformationFile` on a host pipe: `FilePipeInformation` / `FilePipeLocalInformation`.
/// Returns the status (`*info` = bytes written) or [`NOT_HOST_PIPE`].
///
/// # Safety
/// `out` is null or writable for `len` bytes that nothing else accesses during the call (the
/// caller's NtQueryInformationFile / FSCTL buffer, used synchronously; an app racing its own
/// buffer is a data race under the old raw writes too), and `info` writable (or null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_hostpipe_query(
    fd: i32,
    class: u32,
    out: *mut u8,
    len: u32,
    info: *mut u64,
) -> u32 {
    let Some(k) = kind(fd) else {
        return NOT_HOST_PIPE;
    };
    // SAFETY: this fn's contract: `out` null or writable for `len` bytes, not accessed meanwhile.
    let buf = unsafe { out_buf(out, len) };
    let r = match class {
        FILE_PIPE_INFORMATION => put(buf, &[0, 0]), // byte read mode, blocking
        FILE_PIPE_LOCAL_INFORMATION => put(buf, &local_info(&snapshot(fd, k))),
        _ => return NOT_HOST_PIPE,
    };
    let (st, n) = match r {
        Ok(n) => (STATUS_SUCCESS, n),
        Err(e) => (e, 0),
    };
    if !info.is_null() {
        // SAFETY: `info` is non-null; this fn's contract makes it writable.
        unsafe { *info = n as u64 };
    }
    st
}

/// `NtSetInformationFile(FilePipeInformation)` on a host pipe, or [`NOT_HOST_PIPE`].
#[unsafe(no_mangle)]
pub extern "C" fn vmm_hostpipe_set(fd: i32, completion_mode: u32, read_mode: u32) -> u32 {
    if kind(fd).is_none() {
        return NOT_HOST_PIPE;
    }
    set_status(completion_mode, read_mode)
}

/// The answer to a pipe-mode change on a byte-stream, blocking pipe end (pure; tested).
pub fn set_status(completion_mode: u32, read_mode: u32) -> u32 {
    if (completion_mode | read_mode) & !1 != 0 || read_mode != 0 {
        STATUS_INVALID_PARAMETER
    } else if completion_mode != 0 {
        STATUS_NOT_SUPPORTED
    } else {
        STATUS_SUCCESS
    }
}

/// `FSCTL_PIPE_PEEK` on a host pipe (`FILE_PIPE_PEEK_BUFFER`: state, bytes available, messages,
/// message length, data), or [`NOT_HOST_PIPE`]. `*info` = bytes written.
///
/// # Safety
/// `out` is null or writable for `len` bytes that nothing else accesses during the call (the
/// caller's NtQueryInformationFile / FSCTL buffer, used synchronously; an app racing its own
/// buffer is a data race under the old raw writes too), and `info` writable (or null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_hostpipe_peek(fd: i32, out: *mut u8, len: u32, info: *mut u64) -> u32 {
    let Some(k) = kind(fd) else {
        return NOT_HOST_PIPE;
    };
    let s = snapshot(fd, k);
    // SAFETY: this fn's contract: `out` null or writable for `len` bytes, not accessed meanwhile.
    let (st, n) = peek_into(fd, k, &s, unsafe { out_buf(out, len) });
    if !info.is_null() {
        // SAFETY: `info` is non-null; this fn's contract makes it writable.
        unsafe { *info = n as u64 };
    }
    st
}

/// `FILE_PIPE_PEEK_BUFFER` into `out` (a buffer of at most `u32::MAX` bytes): (status, bytes
/// written).
fn peek_into(fd: i32, k: Kind, s: &Snapshot, out: &mut [u8]) -> (u32, u32) {
    const HDR: usize = 16;
    if out.len() < HDR {
        return (STATUS_INFO_LENGTH_MISMATCH, 0);
    }
    if s.hup && s.avail == 0 {
        return (STATUS_PIPE_BROKEN, 0);
    }
    let (hdr, data) = out.split_at_mut(HDR);
    let room = u32::try_from(data.len()).unwrap_or(u32::MAX);
    let mut copied = 0u32;
    if k == Kind::Socket && room > 0 && s.avail > 0 {
        // SAFETY: `data` is a live writable slice of `room` bytes; recv writes at most
        // room.min(avail) bytes into it.
        let r = unsafe {
            libc::recv(
                fd,
                data.as_mut_ptr().cast(),
                room.min(s.avail) as usize,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        if r > 0 {
            copied = r as u32;
        }
    }
    let _ = put(hdr, &[FILE_PIPE_CONNECTED_STATE, s.avail, 0, 0]);
    let st = if k == Kind::Socket && copied < s.avail && copied == room {
        STATUS_BUFFER_OVERFLOW
    } else {
        STATUS_SUCCESS
    };
    (st, HDR as u32 + copied)
}

pub const STATUS_CANCELLED: u32 = 0xC000_0120;

/// A waiting zero-length read, findable by `NtCancelSynchronousIoFile`.
///
/// A slot is claimed for one wait (`owner` 0 -> 1) and holds a wake pipe made on its first use
/// and kept for the life of the process (so a canceller never writes to a closed descriptor).
/// Each claim takes a new generation; a canceller marks the generation it saw (`cancel`) and
/// writes a byte. The waiter takes a wake as a cancel only when the mark is its own generation,
/// so a late cancel of an earlier wait in the slot is a spurious wake, drained and ignored.
struct Waiter {
    owner: AtomicU32,
    tid: AtomicU32,
    iosb: AtomicU64,
    generation: AtomicU32,
    cancel: AtomicU32,
    rfd: AtomicI32,
    wfd: AtomicI32,
}

const WAITERS: usize = 64;
#[allow(
    clippy::declare_interior_mutable_const,
    reason = "initialiser of a static array of atomics: each use is a fresh copy"
)]
const IDLE: Waiter = Waiter {
    owner: AtomicU32::new(0),
    tid: AtomicU32::new(0),
    iosb: AtomicU64::new(0),
    generation: AtomicU32::new(0),
    cancel: AtomicU32::new(0),
    rfd: AtomicI32::new(-1),
    wfd: AtomicI32::new(-1),
};
static WAIT: [Waiter; WAITERS] = [IDLE; WAITERS];

fn drain(fd: i32) {
    let mut b = [0u8; 16];
    // SAFETY: `b` is a live 16-byte local and read gets its length.
    while unsafe { libc::read(fd, b.as_mut_ptr().cast(), b.len()) } > 0 {}
}

/// Claims a slot for thread `tid`'s wait on `iosb`: (slot index, generation), or None when every
/// slot is taken or no wake pipe can be made (the wait is then not cancellable, as before).
fn claim(tid: u32, iosb: u64) -> Option<(usize, u32)> {
    for (i, w) in WAIT.iter().enumerate() {
        if w.owner
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            continue;
        }
        // the owner's id first: a thread terminated from here on is found by
        // vmm_hostpipe_thread_gone (a cancel that sees it before the new generation marks the
        // old one and is ignored; libuv cancels again)
        w.tid.store(tid, Ordering::Release);
        if w.rfd.load(Ordering::Relaxed) < 0 {
            let mut f = [-1; 2];
            // SAFETY: `f` is a live [c_int; 2], the array pipe() fills.
            if unsafe { libc::pipe(f.as_mut_ptr()) } != 0 {
                release(i);
                return None;
            }
            for fd in f {
                // SAFETY: fcntl flag changes on the two descriptors pipe() just returned; no
                // pointers.
                unsafe {
                    libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
                    libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK);
                }
            }
            w.wfd.store(f[1], Ordering::Relaxed);
            w.rfd.store(f[0], Ordering::Relaxed);
        }
        drain(w.rfd.load(Ordering::Relaxed));
        let g = w.generation.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        w.iosb.store(iosb, Ordering::Relaxed);
        w.tid.store(tid, Ordering::Release);
        return Some((i, g));
    }
    None
}

fn release(i: usize) {
    WAIT[i].tid.store(0, Ordering::Release);
    WAIT[i].owner.store(0, Ordering::Release);
}

/// Thread `tid` ended inside a zero-length read (`NtTerminateThread`: `pthread_exit` runs
/// ntdll's cleanup handler): its wait slot goes back, so that a later thread with the same id
/// does not find a stale slot and the table does not fill up with dead waits.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_hostpipe_thread_gone(tid: u32) {
    if tid == 0 {
        return;
    }
    for (i, w) in WAIT.iter().enumerate() {
        if w.owner.load(Ordering::Acquire) != 0 && w.tid.load(Ordering::Acquire) == tid {
            release(i);
        }
    }
}

/// `NtCancelSynchronousIoFile` for thread `tid` of this process: wakes its zero-length host pipe
/// read (all of them, or the one on `iosb` when it is not 0), which then returns
/// `STATUS_CANCELLED`. Returns whether one was found.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_hostpipe_cancel(tid: u32, iosb: u64) -> u32 {
    if tid == 0 {
        return 0;
    }
    let mut found = 0;
    for w in WAIT.iter() {
        if w.tid.load(Ordering::Acquire) != tid {
            continue;
        }
        let g = w.generation.load(Ordering::Acquire);
        if (iosb != 0 && w.iosb.load(Ordering::Relaxed) != iosb)
            || w.tid.load(Ordering::Acquire) != tid
        {
            continue;
        }
        w.cancel.store(g, Ordering::Release);
        let one = 1u8;
        // SAFETY: writes one byte from a live local; a stale or -1 wake fd only makes write fail.
        unsafe { libc::write(w.wfd.load(Ordering::Relaxed), (&one as *const u8).cast(), 1) };
        found = 1;
    }
    found
}

/// A zero-length synchronous read on a host pipe by thread `tid` (its IOSB `iosb`): waits until
/// there is data (`STATUS_SUCCESS`), the other end is gone with nothing left
/// (`STATUS_PIPE_BROKEN`), as an NPFS read does, or `NtCancelSynchronousIoFile` cancels it
/// (`STATUS_CANCELLED`, through [`vmm_hostpipe_cancel`]; libuv's `uv_read_stop` spins on
/// `CancelSynchronousIo` until its reader thread returns). [`NOT_HOST_PIPE`] otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_hostpipe_wait_readable(fd: i32, tid: u32, iosb: u64) -> u32 {
    let Some(k) = kind(fd) else {
        return NOT_HOST_PIPE;
    };
    let slot = claim(tid, iosb);
    let st = wait_readable(fd, k, slot);
    if let Some((i, _)) = slot {
        release(i);
    }
    st
}

fn wait_readable(fd: i32, k: Kind, slot: Option<(usize, u32)>) -> u32 {
    let wake = slot.map_or(-1, |(i, _)| WAIT[i].rfd.load(Ordering::Relaxed));
    loop {
        let mut p = [
            libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: wake,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let n = if wake < 0 { 1 } else { 2 };
        // SAFETY: `p` is a live [pollfd; 2] and n <= 2.
        let r = unsafe { libc::poll(p.as_mut_ptr(), n, -1) };
        if r < 0 {
            if crate::host::errno() == libc::EINTR {
                continue;
            }
            return STATUS_SUCCESS; // let the read itself report the error
        }
        if r == 0 {
            continue;
        }
        if p[0].revents != 0 {
            let s = snapshot(fd, k);
            return if s.avail == 0 && (s.hup || p[0].revents & libc::POLLIN != 0) {
                STATUS_PIPE_BROKEN
            } else {
                STATUS_SUCCESS
            };
        }
        if let Some((i, g)) = slot {
            drain(wake);
            if WAIT[i].cancel.load(Ordering::Acquire) == g {
                return STATUS_CANCELLED;
            }
        }
    }
}

/// The status of a read that found the end of a host pipe: `STATUS_PIPE_BROKEN`, or
/// [`NOT_HOST_PIPE`] (Wine's end of file stays).
#[unsafe(no_mangle)]
pub extern "C" fn vmm_hostpipe_eof(fd: i32) -> u32 {
    if kind(fd).is_some() {
        STATUS_PIPE_BROKEN
    } else {
        NOT_HOST_PIPE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pipe() -> (i32, i32) {
        let mut f = [0; 2];
        // SAFETY: `f` is a live [c_int; 2], the array pipe() fills.
        assert_eq!(unsafe { libc::pipe(f.as_mut_ptr()) }, 0);
        (f[0], f[1])
    }

    #[test]
    fn put_fits_or_reports_the_length() {
        let mut b = [0xffu8; 9];
        assert_eq!(put(&mut b, &[1, 0x0403_0201]), Ok(8));
        assert_eq!(b, [1, 0, 0, 0, 1, 2, 3, 4, 0xff]);
        assert_eq!(put(&mut b[..7], &[1, 2]), Err(STATUS_INFO_LENGTH_MISMATCH));
        assert_eq!(put(&mut [], &[1]), Err(STATUS_INFO_LENGTH_MISMATCH));
        let s = snapshot(-1, Kind::Fifo);
        assert_eq!(
            peek_into(-1, Kind::Fifo, &s, &mut [0; 15]),
            (STATUS_INFO_LENGTH_MISMATCH, 0)
        );
        // A null buffer as the exports see it: an empty slice, so the length check, no write.
        // SAFETY: null is allowed (out_buf's contract).
        let null = unsafe { out_buf(core::ptr::null_mut(), 8) };
        assert!(null.is_empty());
        assert_eq!(put(null, &[0, 0]), Err(STATUS_INFO_LENGTH_MISMATCH));
        assert_eq!(
            peek_into(-1, Kind::Fifo, &s, null),
            (STATUS_INFO_LENGTH_MISMATCH, 0)
        );
    }

    #[test]
    fn modes() {
        assert_eq!(set_status(0, 0), STATUS_SUCCESS);
        assert_eq!(set_status(0, 1), STATUS_INVALID_PARAMETER);
        assert_eq!(set_status(1, 0), STATUS_NOT_SUPPORTED);
        assert_eq!(set_status(2, 0), STATUS_INVALID_PARAMETER);
    }

    #[test]
    fn fifo_ends() {
        let (r, w) = pipe();
        assert_eq!(kind_of(r), Some(Kind::Fifo));
        assert_eq!(kind_of(w), Some(Kind::Fifo));
        // SAFETY: writes 5 bytes from a 5-byte static literal.
        assert_eq!(unsafe { libc::write(w, b"hello".as_ptr().cast(), 5) }, 5);
        let s = snapshot(r, Kind::Fifo);
        assert_eq!(
            (s.avail, s.hup, s.readable, s.writable),
            (5, false, true, false)
        );
        let li = local_info(&s);
        assert_eq!(
            (li[5], li[8], li[9]),
            (5, FILE_PIPE_CONNECTED_STATE, FILE_PIPE_SERVER_END)
        );
        let lw = local_info(&snapshot(w, Kind::Fifo));
        assert_eq!((lw[7], lw[9]), (FIFO_QUOTA, FILE_PIPE_CLIENT_END));
        let mut buf = [0u8; 32];
        let (st, n) = peek_into(r, Kind::Fifo, &s, &mut buf);
        assert_eq!((st, n), (STATUS_SUCCESS, 16));
        assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), 5);
        // the writer goes: data first, then broken
        // SAFETY: closes the test's own pipe end, not used afterwards.
        unsafe { libc::close(w) };
        let s = snapshot(r, Kind::Fifo);
        assert_eq!(peek_into(r, Kind::Fifo, &s, &mut buf).0, STATUS_SUCCESS);
        let mut d = [0u8; 8];
        // SAFETY: reads at most 8 bytes into the live 8-byte local `d`.
        assert_eq!(unsafe { libc::read(r, d.as_mut_ptr().cast(), 8) }, 5);
        let s = snapshot(r, Kind::Fifo);
        assert!(s.hup, "{s:?}");
        assert_eq!(peek_into(r, Kind::Fifo, &s, &mut buf).0, STATUS_PIPE_BROKEN);
        assert_eq!(local_info(&s)[8], FILE_PIPE_CLOSING_STATE);
        // SAFETY: closes the test's own pipe end, not used afterwards.
        unsafe { libc::close(r) };
    }

    #[test]
    fn socket_peek_copies() {
        let mut sv = [0; 2];
        assert_eq!(
            // SAFETY: `sv` is a live [c_int; 2], the array socketpair() fills.
            unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, sv.as_mut_ptr()) },
            0
        );
        assert_eq!(kind_of(sv[0]), Some(Kind::Socket));
        assert_eq!(
            // SAFETY: writes 6 bytes from a 6-byte static literal.
            unsafe { libc::write(sv[1], b"abcdef".as_ptr().cast(), 6) },
            6
        );
        let s = snapshot(sv[0], Kind::Socket);
        assert!(s.duplex && s.avail == 6 && !s.hup);
        let mut buf = [0u8; 20];
        let (st, n) = peek_into(sv[0], Kind::Socket, &s, &mut buf);
        assert_eq!(
            (st, n, &buf[16..20]),
            (STATUS_BUFFER_OVERFLOW, 20, &b"abcd"[..])
        );
        let mut big = [0u8; 64];
        let (st, n) = peek_into(sv[0], Kind::Socket, &s, &mut big);
        assert_eq!((st, n, &big[16..22]), (STATUS_SUCCESS, 22, &b"abcdef"[..]));
        assert_eq!(local_info(&s)[1], FILE_PIPE_FULL_DUPLEX);
        // SAFETY: closes the test's own socket pair, not used afterwards.
        unsafe {
            libc::close(sv[0]);
            libc::close(sv[1]);
        }
    }

    /// Runs a zero-length read wait for thread `tid` on `r` in a new thread; returns once it waits.
    fn waiting(r: i32, tid: u32, iosb: u64) -> std::thread::JoinHandle<u32> {
        let t = std::thread::spawn(move || {
            let slot = claim(tid, iosb);
            assert!(slot.is_some());
            let st = wait_readable(r, Kind::Fifo, slot);
            release(slot.unwrap().0);
            st
        });
        while !WAIT.iter().any(|w| w.tid.load(Ordering::Acquire) == tid) {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        t
    }

    #[test]
    fn zero_read_wait_is_cancellable() {
        // libuv's uv_read_stop: the writer stays open, CancelSynchronousIo must end the wait
        let (r, w) = pipe();
        let t0 = std::time::Instant::now();
        let t = waiting(r, 4242, 0x1000);
        assert_eq!(vmm_hostpipe_cancel(4241, 0), 0, "another thread");
        assert_eq!(vmm_hostpipe_cancel(4242, 0x2000), 0, "another IOSB");
        assert_eq!(vmm_hostpipe_cancel(4242, 0x1000), 1);
        assert_eq!(t.join().unwrap(), STATUS_CANCELLED);
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(vmm_hostpipe_cancel(4242, 0), 0, "nothing waits any more");
        // a late wake left in the slot is not a cancel of the next wait: data still ends it
        let t = waiting(r, 4243, 0);
        assert_eq!(vmm_hostpipe_cancel(4243, 0), 1);
        assert_eq!(t.join().unwrap(), STATUS_CANCELLED);
        let t = waiting(r, 4244, 0);
        // SAFETY: writes 1 byte from a 1-byte static literal.
        assert_eq!(unsafe { libc::write(w, b"x".as_ptr().cast(), 1) }, 1);
        assert_eq!(t.join().unwrap(), STATUS_SUCCESS);
        // the writer goes with nothing left: broken pipe
        let mut d = [0u8; 4];
        // SAFETY: reads at most 4 bytes into the live 4-byte local `d`.
        assert_eq!(unsafe { libc::read(r, d.as_mut_ptr().cast(), 4) }, 1);
        let t = waiting(r, 4245, 0);
        // SAFETY: closes the test's own write end; the waiting thread only polls the read end.
        unsafe { libc::close(w) };
        assert_eq!(t.join().unwrap(), STATUS_PIPE_BROKEN);
        // SAFETY: closes the test's own read end after the waiter joined.
        unsafe { libc::close(r) };
    }

    #[test]
    fn a_terminated_waiter_gives_its_slot_back() {
        // pthread_exit inside the wait: the slot's owner never calls release()
        let (i, _) = claim(4260, 0).unwrap();
        assert_eq!(WAIT[i].tid.load(Ordering::Acquire), 4260);
        vmm_hostpipe_thread_gone(4260);
        assert_ne!(WAIT[i].tid.load(Ordering::Acquire), 4260);
        assert_eq!(
            vmm_hostpipe_cancel(4260, 0),
            0,
            "no stale slot for a reused id"
        );
    }

    #[test]
    fn stale_cancel_mark_is_ignored() {
        let (r, w) = pipe();
        let slot = claim(4250, 0).unwrap();
        // a canceller's mark from an earlier generation and its byte
        WAIT[slot.0]
            .cancel
            .store(slot.1.wrapping_sub(1), Ordering::Release);
        let one = 1u8;
        // SAFETY: writes 1 byte from the live local `one` to the slot's wake pipe (claimed above).
        unsafe {
            libc::write(
                WAIT[slot.0].wfd.load(Ordering::Relaxed),
                (&one as *const u8).cast(),
                1,
            )
        };
        let t = std::thread::spawn(move || {
            let st = wait_readable(r, Kind::Fifo, Some(slot));
            release(slot.0);
            st
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!t.is_finished(), "a stale wake must not end the wait");
        // SAFETY: writes 1 byte from a 1-byte static literal.
        assert_eq!(unsafe { libc::write(w, b"y".as_ptr().cast(), 1) }, 1);
        assert_eq!(t.join().unwrap(), STATUS_SUCCESS);
        // SAFETY: closes the test's own pipe ends after the waiter joined.
        unsafe {
            libc::close(r);
            libc::close(w);
        }
    }

    #[test]
    fn regular_file_is_not_a_pipe() {
        // SAFETY: a NUL-terminated C string literal path.
        let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
        assert_eq!(kind_of(fd), None);
        // SAFETY: closes the descriptor this test opened.
        unsafe { libc::close(fd) };
    }
}
