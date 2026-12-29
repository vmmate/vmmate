// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! IO1 part b (docs/designs/k4-file-io.md "IO1 part b: plan"): overlapped reads of plain files on a
//! pread pool, so that an I/O thread's 8-32 outstanding reads reach the SSD together (queue depth 8
//! gave 4.0x the bandwidth of depth 1 at 64 KiB on the M2, M-IO1) where Wine reads each one on the
//! calling thread before it returns STATUS_PENDING.
//!
//! On by default (`config::DEFAULT_ON`; a correct speed feature ships on, its
//! A/Bs run afterwards as regression detectors): `VMMATE_IO_POOL=0` turns it off whatever the
//! switches say, as do `VMMATE_NT_OFF=io_pool`, `VMMATE_NT_FILE=0` and `VMMATE_NT=0`;
//! `VMMATE_IO_POOL=1` turns it on over those three.
//!
//! The way in is engine patch arm64ec/0078: Wine's NtReadFile, for a plain file opened for overlapped
//! I/O with an explicit offset, calls [`vmm_io_pool_read`] before its own pread, with the unix fd and
//! a pread wrapper (`virtual_locked_pread`, which handles write-watched pages and tells the x86
//! emulator). C filters reads under [`MIN_LEN`] and IOSBs or buffers on the calling thread's stack
//! (Windows cancels a thread's unbound I/O when it exits; the pool never has to). Here a read is taken
//! only when everything it must signal stays local to this process:
//! - no APC (a user APC must be queued to the issuing thread: a server call or K3's APC ring, neither
//!   reachable from a worker);
//! - an event, if any, is a local K3 event; a completion value, if any, belongs to a handle whose
//!   `FileCompletionInformation` named a local K3 port with no feed or a feed whose packet ring is on
//!   (`io/bind.rs`; a duplicate made in this process gets a copy of the record): the worker's post
//!   keeps FIFO with the feed through `iocp::post_obj` (U4: the ring's packets first, a packet that
//!   waits for older feed packets on the port's late list); at least one of them (a read nobody can wait for but
//!   through the file handle keeps Wine's path, since a plain file's handle is always signaled);
//! - both are pinned (`sync::pin`) until the worker is done: a reference, and no promotion meanwhile.
//!
//! The worker (a plain pthread, all signals blocked, QoS USER_INITIATED) preads into the guest buffer
//! through a `dup` of the fd (a CloseHandle in flight is safe), then writes IOSB.Information, then
//! IOSB.Status with a store-release (the 32-bit layout under WoW64), sets the event, posts the packet
//! and unpins.
//!
//! Cancellation: every read in the pool has a cancel record ([`Slot`]: its
//! file key, IOSB and issuing thread, with a generation so that a reused record never matches).
//! NtCancelIoFile(Ex) asks [`vmm_io_pool_cancel`] before Wine's server call: when the handle mirror
//! has settled on a live file entry it matches that exact `(handle, hgen)` key; a live non-file
//! handle matches nothing; if the entry is absent (closed/tombstoned) or stayed busy (odd seqlock
//! during publication) it falls back to matching the handle value (low 32 bits with tag bits
//! masked) across any generation, so a read still writing the caller's buffer is never missed. A
//! matching read still queued is marked cancelled, and its worker completes it with
//! STATUS_CANCELLED and 0 bytes (IOSB, event and packet as for any completion) without reading; a
//! read already in its pread counts as found and completes normally, and one already marked
//! cancelled by an earlier cancel also counts as found and is waited out. Either way the cancel reports
//! success, as Windows does for I/O it found, so an app never sees ERROR_NOT_FOUND for a read that
//! will still write its buffer. The record is freed only after the IOSB, event and packet are
//! written, and the cancel returns only then (row 259 M1: Wine's cancel_io waits on the server's
//! cancel handle, so an app may free the buffer or the OVERLAPPED once CancelIo/CancelIoEx
//! returns): it sleeps, not alertably, on the record's `done` sequence, which the free bumps. A
//! cancelled queued read does no I/O, and a running one is a pread on a local volume, so the wait
//! is short.
//!
//! Volumes: only local ones (`MNT_LOCAL`, cached per device; row 240 L1). A read on a hung network
//! volume would hold its event's and port's pins, and with them any promotion, for its whole duration.

use crate::abi::NtStatus;
use crate::config::Config;
use crate::family::Family;
use crate::io::bind::{bound, file_key};
use crate::io::track;
use crate::stats::{self, pseudo};
use crate::sync::os;
use crate::sync::pin::{self, Pin};
use crate::sync::status::MODIFY_STATE;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// [`vmm_io_pool_read`]'s answer for a read it leaves to Wine (`VMM_IO_NOT_TAKEN`).
pub const NOT_TAKEN: u32 = u32::MAX;
/// Smaller reads stay synchronous: a cached 4 KiB pread is ~2 µs, less than the hand-off.
pub const MIN_LEN: u32 = 16 * 1024;
const WORKERS: usize = 8;
const RING: usize = 256;

const STATUS_PENDING: NtStatus = 0x103;
const STATUS_END_OF_FILE: NtStatus = 0xC000_0011;
const STATUS_CANCELLED: NtStatus = 0xC000_0120;

/// Cancel records: one per read in the ring or in a worker.
const SLOTS: usize = RING + WORKERS;
/// A record's state (low 3 bits of [`Slot::state`]; the rest is its generation, bumped at each claim).
const S_FREE: u64 = 0;
const S_QUEUED: u64 = 1;
const S_RUNNING: u64 = 2;
const S_CANCELLED: u64 = 3;
const S_CLAIMED: u64 = 4;
const S_MASK: u64 = 7;

/// A read's cancel record. Fields are written with Release after the claim (which bumps the
/// generation) and read with Acquire, so a reader that saw a field of a newer read also sees the
/// newer state and its compare-exchange or re-check fails.
struct Slot {
    state: AtomicU64,
    file: AtomicU64,
    iosb: AtomicU64,
    thread: AtomicU64,
    /// Bumped (and woken) at each free, after the state: what a cancel sleeps on (row 259 M1).
    done: AtomicU32,
}

static SLOT: [Slot; SLOTS] = [const {
    Slot {
        state: AtomicU64::new(0),
        file: AtomicU64::new(0),
        iosb: AtomicU64::new(0),
        thread: AtomicU64::new(0),
        done: AtomicU32::new(0),
    }
}; SLOTS];
static SLOT_HINT: AtomicUsize = AtomicUsize::new(0);

fn this_thread() -> u64 {
    // SAFETY: plain libc call.
    unsafe { libc::pthread_self() as u64 }
}

/// A free record for a read of `file` with `iosb` by this thread, queued (or none: all busy).
fn claim(file: u64, iosb: u64) -> Option<u32> {
    let start = SLOT_HINT.fetch_add(1, Ordering::Relaxed);
    for k in 0..SLOTS {
        let i = (start + k) % SLOTS;
        let s = &SLOT[i];
        let st = s.state.load(Ordering::Relaxed);
        if st & S_MASK != S_FREE {
            continue;
        }
        let generation = (st >> 3).wrapping_add(1);
        if s.state
            .compare_exchange(
                st,
                generation << 3 | S_CLAIMED,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
        {
            continue;
        }
        s.file.store(file, Ordering::Release);
        s.iosb.store(iosb, Ordering::Release);
        s.thread.store(this_thread(), Ordering::Release);
        s.state.store(generation << 3 | S_QUEUED, Ordering::Release);
        return Some(i as u32);
    }
    None
}

/// The worker takes record `i`: false when it was cancelled while queued.
fn slot_start(i: u32) -> bool {
    let s = &SLOT[i as usize].state;
    let st = s.load(Ordering::Acquire);
    st & S_MASK == S_QUEUED
        && s.compare_exchange(
            st,
            (st & !S_MASK) | S_RUNNING,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_ok()
}

fn slot_free(i: u32) {
    let s = &SLOT[i as usize];
    let st = s.state.load(Ordering::Relaxed);
    s.state.store(st & !S_MASK, Ordering::Release);
    s.done.fetch_add(1, Ordering::Release);
    os::wake_all(&s.done, false);
}

const NO_HIT: u64 = u64::MAX;

/// Cancels the pool's reads whose file key satisfies `matches` (only `iosb`'s when non-zero; only
/// this thread's with `only_thread`) and returns once each one found has completed (IOSB, event and
/// packet written), as Wine's cancel_io waits on the server's cancel handle (row 259 M1). Whether
/// any was found.
pub fn cancel(matches: impl Fn(u64) -> bool, iosb: u64, only_thread: bool) -> bool {
    let mut hit = [NO_HIT; SLOTS];
    if !mark(matches, iosb, only_thread, &mut hit) {
        return false;
    }
    for (s, &generation) in SLOT.iter().zip(hit.iter()) {
        if generation == NO_HIT {
            continue;
        }
        loop {
            let d = s.done.load(Ordering::Acquire);
            let st = s.state.load(Ordering::Acquire);
            if st >> 3 != generation || st & S_MASK == S_FREE {
                break;
            }
            // not alertable, like Wine's wait on the cancel handle (patch 0092)
            let _ = os::wait_internal(&s.done, d, false, None);
        }
    }
    true
}

/// [`cancel`] without the wait: queued reads are marked cancelled, running ones and ones an
/// earlier cancel already marked are left to finish; each record found gets its generation in
/// `hit`.
fn mark(
    matches: impl Fn(u64) -> bool,
    iosb: u64,
    only_thread: bool,
    hit: &mut [u64; SLOTS],
) -> bool {
    let me = this_thread();
    let mut found = false;
    for (s, h) in SLOT.iter().zip(hit.iter_mut()) {
        let st = s.state.load(Ordering::Acquire);
        let state = st & S_MASK;
        if state != S_QUEUED && state != S_RUNNING && state != S_CANCELLED {
            continue;
        }
        let ours = matches(s.file.load(Ordering::Acquire))
            && (iosb == 0 || s.iosb.load(Ordering::Acquire) == iosb)
            && (!only_thread || s.thread.load(Ordering::Acquire) == me);
        if !ours {
            continue;
        }
        let this = if state == S_QUEUED {
            match s.state.compare_exchange(
                st,
                (st & !S_MASK) | S_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => true,
                // the worker took it or another cancel marked the same generation meanwhile:
                // still this read, still to complete
                Err(now) => {
                    let g = st & !S_MASK;
                    now == g | S_RUNNING || now == g | S_CANCELLED
                }
            }
        } else {
            s.state.load(Ordering::Acquire) == st
        };
        if this {
            *h = st >> 3;
            found = true;
        }
    }
    found
}

/// Whether `fd` is a regular file (row 271 N2: Wine's FD_TYPE_FILE also covers block devices,
/// whose pread on a failing disk lasts until the I/O timeout) on a local volume (row 240 L1), the
/// volume cached per device: an entry is `VALID | dev << 1 | local`.
fn local_volume(fd: i32) -> bool {
    const N: usize = 16;
    const VALID: u64 = 1 << 63;
    static DEVS: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
    // SAFETY: a plain C struct, all zeroes valid.
    let mut sb: libc::stat = unsafe { core::mem::zeroed() };
    // SAFETY: the caller's fd, our buffer.
    if unsafe { libc::fstat(fd, &mut sb) } != 0 || sb.st_mode & libc::S_IFMT != libc::S_IFREG {
        return false;
    }
    let dev = sb.st_dev as u32 as u64;
    let e = &DEVS[dev as usize % N];
    let v = e.load(Ordering::Relaxed);
    if v & VALID != 0 && (v >> 1) & 0xFFFF_FFFF == dev {
        return v & 1 != 0;
    }
    let local = volume_is_local(fd);
    e.store(VALID | dev << 1 | local as u64, Ordering::Relaxed);
    local
}

#[cfg(target_os = "macos")]
fn volume_is_local(fd: i32) -> bool {
    // SAFETY: a plain C struct, all zeroes valid.
    let mut fs: libc::statfs = unsafe { core::mem::zeroed() };
    // SAFETY: the caller's fd, our buffer.
    (unsafe { libc::fstatfs(fd, &mut fs) } == 0) && fs.f_flags & libc::MNT_LOCAL as u32 != 0
}

#[cfg(not(target_os = "macos"))]
fn volume_is_local(_fd: i32) -> bool {
    true
}

/// The C pread wrapper: reads `len` bytes at `off` into `buf`, stores the count in `got` and returns
/// the NTSTATUS of a failure (0 on success, EINTR retried).
pub type PreadFn =
    unsafe extern "C" fn(fd: i32, buf: *mut u8, len: u32, off: i64, got: *mut u32) -> u32;

/// Whether the pool serves reads (module docs).
pub fn wanted(c: &Config) -> bool {
    c.io_pool
        .unwrap_or_else(|| c.opted_in(b"io_pool", Family::File))
}

/// 0 = not read yet, 1 = off, 2 = on.
static ON: AtomicU8 = AtomicU8::new(0);

pub(super) fn on() -> bool {
    match ON.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => {
            let w = wanted(crate::config());
            ON.store(if w { 2 } else { 1 }, Ordering::Relaxed);
            w
        }
    }
}

fn add(k: u32, n: u64) {
    stats::pseudo_add(k, n.min(u32::MAX as u64) as u32);
}

#[derive(Clone, Copy)]
struct Req {
    /// Its cancel record ([`SLOTS`]).
    slot: u32,
    fd: i32,
    wow64: bool,
    len: u32,
    buf: u64,
    off: i64,
    iosb: u64,
    event: Option<Pin>,
    port: Option<Pin>,
    key: u64,
    cvalue: u64,
}

const NO_REQ: Req = Req {
    slot: 0,
    fd: -1,
    wow64: false,
    len: 0,
    buf: 0,
    off: 0,
    iosb: 0,
    event: None,
    port: None,
    key: 0,
    cvalue: 0,
};

/// A ring cell (its own 128-byte line: Apple cores' cache line). `seq` is stored minus the cell's
/// index so that the all-zero static starts every cell at its index (Vyukov's bounded queue).
#[repr(C, align(128))]
struct Cell {
    seq: AtomicUsize,
    req: UnsafeCell<Req>,
}

#[repr(C, align(128))]
struct Pos(AtomicUsize);

/// A bounded MPMC queue (D. Vyukov's): app threads push, workers pop.
struct Ring {
    cells: [Cell; RING],
    head: Pos,
    tail: Pos,
}

// SAFETY: a cell's `req` is written only by the thread that claimed the cell's position for a push and
// read only by the one that claimed it for a pop; `seq`'s release/acquire orders the two.
unsafe impl Sync for Ring {}

impl Ring {
    const fn new() -> Ring {
        Ring {
            cells: [const {
                Cell {
                    seq: AtomicUsize::new(0),
                    req: UnsafeCell::new(NO_REQ),
                }
            }; RING],
            head: Pos(AtomicUsize::new(0)),
            tail: Pos(AtomicUsize::new(0)),
        }
    }

    fn seq(&self, i: usize) -> usize {
        self.cells[i].seq.load(Ordering::Acquire).wrapping_add(i)
    }

    fn set_seq(&self, i: usize, v: usize) {
        self.cells[i]
            .seq
            .store(v.wrapping_sub(i), Ordering::Release);
    }

    fn push(&self, r: Req) -> bool {
        let mut pos = self.tail.0.load(Ordering::Relaxed);
        loop {
            let i = pos % RING;
            let d = self.seq(i).wrapping_sub(pos) as isize;
            if d == 0 {
                match self.tail.0.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // SAFETY: position `pos` is ours (see the Sync impl).
                        unsafe { *self.cells[i].req.get() = r };
                        self.set_seq(i, pos.wrapping_add(1));
                        return true;
                    }
                    Err(p) => pos = p,
                }
            } else if d < 0 {
                return false;
            } else {
                pos = self.tail.0.load(Ordering::Relaxed);
            }
        }
    }

    fn pop(&self) -> Option<Req> {
        let mut pos = self.head.0.load(Ordering::Relaxed);
        loop {
            let i = pos % RING;
            let d = self.seq(i).wrapping_sub(pos.wrapping_add(1)) as isize;
            if d == 0 {
                match self.head.0.compare_exchange_weak(
                    pos,
                    pos.wrapping_add(1),
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => {
                        // SAFETY: position `pos` is ours (see the Sync impl).
                        let r = unsafe { *self.cells[i].req.get() };
                        self.set_seq(i, pos.wrapping_add(RING));
                        return Some(r);
                    }
                    Err(p) => pos = p,
                }
            } else if d < 0 {
                return None;
            } else {
                pos = self.head.0.load(Ordering::Relaxed);
            }
        }
    }
}

static QUEUE: Ring = Ring::new();
/// Bumped by every push; idle workers sleep on it.
static BELL: AtomicU32 = AtomicU32::new(0);
static IDLE: AtomicU32 = AtomicU32::new(0);
/// Reads submitted and not yet complete (the depth a submit joins).
static INFLIGHT: AtomicU32 = AtomicU32::new(0);
/// 0 = no workers yet, 1 = started, 2 = could not start any (the pool stays off).
static STARTED: AtomicU8 = AtomicU8::new(0);
static PREAD: AtomicUsize = AtomicUsize::new(0);

fn start_workers() -> bool {
    // kill-safe: a thread ended after 0 -> 1 and before the workers start would leave every
    // later read queued for workers that never come
    let _held = crate::sync::signals::Held::new();
    match STARTED.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {}
        Err(s) => return s == 1,
    }
    let mut made = 0;
    // SAFETY: plain libc calls on our own attribute and signal set; the workers must never run a
    // Wine signal handler (they have no TEB), so they start with every signal blocked.
    unsafe {
        let mut all: libc::sigset_t = core::mem::zeroed();
        let mut old: libc::sigset_t = core::mem::zeroed();
        libc::sigfillset(&mut all);
        libc::pthread_sigmask(libc::SIG_SETMASK, &all, &mut old);
        let mut attr: libc::pthread_attr_t = core::mem::zeroed();
        libc::pthread_attr_init(&mut attr);
        libc::pthread_attr_setstacksize(&mut attr, 256 * 1024);
        libc::pthread_attr_setdetachstate(&mut attr, libc::PTHREAD_CREATE_DETACHED);
        for _ in 0..WORKERS {
            let mut t: libc::pthread_t = core::mem::zeroed();
            if libc::pthread_create(&mut t, &attr, worker, core::ptr::null_mut()) == 0 {
                made += 1;
            }
        }
        libc::pthread_attr_destroy(&mut attr);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, core::ptr::null_mut());
    }
    if made == 0 {
        STARTED.store(2, Ordering::Release);
    }
    made != 0
}

extern "C" fn worker(_: *mut libc::c_void) -> *mut libc::c_void {
    #[cfg(target_os = "macos")]
    // SAFETY: plain libc call on this thread.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INITIATED, 0);
    }
    loop {
        if let Some(r) = QUEUE.pop() {
            run(r);
            continue;
        }
        IDLE.fetch_add(1, Ordering::SeqCst);
        let b = BELL.load(Ordering::SeqCst);
        if let Some(r) = QUEUE.pop() {
            IDLE.fetch_sub(1, Ordering::SeqCst);
            run(r);
            continue;
        }
        os::wait_internal(&BELL, b, false, None);
        IDLE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One read: pread, IOSB (Information, then Status with a release), event, packet.
fn run(r: Req) {
    let mut got = 0u32;
    let st = if slot_start(r.slot) {
        let f = PREAD.load(Ordering::Acquire);
        // SAFETY: PREAD holds the C wrapper submit stored before any push (a PreadFn); the buffer is
        // the app's, owned by the I/O until it completes (as on Windows).
        unsafe {
            core::mem::transmute::<usize, PreadFn>(f)(
                r.fd,
                r.buf as *mut u8,
                r.len,
                r.off,
                &mut got,
            )
        }
    } else {
        STATUS_CANCELLED
    };
    // SAFETY: our dup of the fd.
    unsafe { libc::close(r.fd) };
    let (status, info) = match st {
        0 if got == 0 && r.len != 0 => (STATUS_END_OF_FILE, 0),
        0 => (0, got),
        e => (e, 0),
    };
    // SAFETY: the app's IOSB, owned by the I/O until its Status leaves STATUS_PENDING; C checked it
    // is not on the issuing thread's stack. Status is a 4-byte aligned u32 at offset 0 in both layouts.
    unsafe {
        let p = r.iosb as *mut u8;
        if r.wow64 {
            p.add(4).cast::<u32>().write_volatile(info);
        } else {
            p.add(8).cast::<u64>().write_unaligned(info as u64);
        }
        (*p.cast::<AtomicU32>()).store(status, Ordering::Release);
    }
    if let Some(e) = r.event {
        pin::set_event(e);
        pin::unpin(e);
    }
    if let Some(p) = r.port {
        pin::post(p, r.key, r.cvalue, status, info as u64);
        pin::unpin(p);
    }
    slot_free(r.slot);
    INFLIGHT.fetch_sub(1, Ordering::Release);
}

fn undo(event: Option<Pin>, port: Option<Pin>, why: u32) -> u32 {
    if let Some(e) = event {
        pin::unpin(e);
    }
    if let Some(p) = port {
        pin::unpin(p);
    }
    add(why, 1);
    NOT_TAKEN
}

/// Engine patch arm64ec/0078's hook in NtReadFile (module docs): STATUS_PENDING when the pool took the
/// read, [`NOT_TAKEN`] for Wine's own path.
///
/// # Safety
/// From NtReadFile on the issuing thread: `fd` is the handle's open unix fd, `iosb` the IOSB to write
/// (the 32-bit one when `wow64`), `buffer` checked writable for `len` bytes, neither on the thread's
/// stack, and `pread` a `PreadFn`.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments, reason = "NtReadFile's arguments")]
pub unsafe extern "C" fn vmm_io_pool_read(
    handle: u32,
    fd: i32,
    event: u64,
    apc: u64,
    cvalue: u64,
    iosb: *mut u8,
    wow64: u32,
    buffer: *mut u8,
    len: u32,
    offset: i64,
    pread: Option<PreadFn>,
) -> u32 {
    if !on() {
        return NOT_TAKEN;
    }
    pin::drain_deferred();
    if apc != 0 {
        add(pseudo::IO_POOL_FB_APC, 1);
        return NOT_TAKEN;
    }
    let Some(pread) = pread else {
        return undo(None, None, pseudo::IO_POOL_FB_OTHER);
    };
    if len < MIN_LEN
        || offset < 0
        || iosb.is_null()
        || buffer.is_null()
        || (event == 0 && cvalue == 0)
    {
        return undo(None, None, pseudo::IO_POOL_FB_OTHER);
    }
    let Some(file) = file_key(handle) else {
        return undo(None, None, pseudo::IO_POOL_FB_OTHER);
    };
    // SAFETY: the caller's contract, passed on.
    unsafe {
        submit(
            file, fd, event, cvalue, iosb, wow64, buffer, len, offset, pread,
        )
    }
}

/// [`vmm_io_pool_read`] past the cheap checks, for the file's `BoundSet::key`.
///
/// # Safety
/// As [`vmm_io_pool_read`].
#[allow(clippy::too_many_arguments, reason = "NtReadFile's arguments")]
unsafe fn submit(
    file: u64,
    fd: i32,
    event: u64,
    cvalue: u64,
    iosb: *mut u8,
    wow64: u32,
    buffer: *mut u8,
    len: u32,
    offset: i64,
    pread: PreadFn,
) -> u32 {
    let (port, key) = if cvalue != 0 {
        let Some(b) = bound(file) else {
            return undo(None, None, pseudo::IO_POOL_FB_UNBOUND);
        };
        match pin::pin(b.port, |k| k == crate::sync::K_IOCP, MODIFY_STATE) {
            Some(p) if p.hgen == b.port_hgen && pin::port_ordered(&p) => (Some(p), b.key),
            Some(p) => return undo(None, Some(p), pseudo::IO_POOL_FB_PORT),
            None => return undo(None, None, pseudo::IO_POOL_FB_PORT),
        }
    } else {
        (None, 0)
    };
    let ev = if event != 0 {
        match pin::pin(event, crate::sync::is_event, MODIFY_STATE) {
            Some(p) => Some(p),
            None => return undo(None, port, pseudo::IO_POOL_FB_EVENT),
        }
    } else {
        None
    };
    if !start_workers() {
        return undo(ev, port, pseudo::IO_POOL_FB_OTHER);
    }
    if !local_volume(fd) {
        return undo(ev, port, pseudo::IO_POOL_FB_OTHER);
    }
    let Some(slot) = claim(file, iosb as u64) else {
        return undo(ev, port, pseudo::IO_POOL_FB_FULL);
    };
    // SAFETY: plain libc call; the dup is the worker's to close.
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        slot_free(slot);
        return undo(ev, port, pseudo::IO_POOL_FB_OTHER);
    }
    PREAD.store(pread as usize, Ordering::Release);
    if let Some(e) = ev {
        pin::reset_event(e);
    }
    let depth = INFLIGHT.fetch_add(1, Ordering::AcqRel) + 1;
    let pushed = QUEUE.push(Req {
        slot,
        fd: dup,
        wow64: wow64 != 0,
        len,
        buf: buffer as u64,
        off: offset,
        iosb: iosb as u64,
        event: ev,
        port,
        key,
        cvalue,
    });
    if !pushed {
        INFLIGHT.fetch_sub(1, Ordering::Release);
        // SAFETY: our dup.
        unsafe { libc::close(dup) };
        slot_free(slot);
        return undo(ev, port, pseudo::IO_POOL_FB_FULL);
    }
    BELL.fetch_add(1, Ordering::SeqCst);
    if IDLE.load(Ordering::SeqCst) != 0 {
        os::wake_one(&BELL, false);
    }
    add(pseudo::IO_POOL_TAKEN, 1);
    add(pseudo::IO_POOL_KB, (len as u64).div_ceil(1024));
    add(pseudo::IO_POOL_QD_HIST + track::qd_bucket(depth), 1);
    STATUS_PENDING
}

/// NtCancelIoFile (`only_thread` 1) / NtCancelIoFileEx (`iosb`: the one named, 0 for all) on
/// `handle`, before Wine's server call: 1 when the pool had a read to cancel (module docs), so the
/// cancel succeeds even when the server finds nothing.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_io_pool_cancel(handle: u32, iosb: u64, only_thread: i32) -> i32 {
    if !on() || INFLIGHT.load(Ordering::Acquire) == 0 {
        return 0;
    }
    let only = only_thread != 0;
    match crate::obj::live_settled(
        handle,
        Some(|| {
            // SAFETY: plain libc call; yields once while settling an odd mirror seqlock.
            unsafe { libc::sched_yield() };
        }),
    ) {
        crate::obj::LiveObs::Live(e) if e.ty == crate::obj::layout::ty::FILE => {
            let file = track::BoundSet::key(handle, e.hgen);
            cancel(|f| f == file, iosb, only) as i32
        }
        crate::obj::LiveObs::Live(_) => 0,
        crate::obj::LiveObs::None | crate::obj::LiveObs::Busy => {
            let h = handle & !3;
            cancel(|f| (f as u32) & !3 == h, iosb, only) as i32
        }
    }
}

#[cfg(test)]
mod tests;
