// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! NPIPE: the process's side of the pipe ring (docs/designs/npipe-ring.md §2).
//!
//! **Discovery and promotion.** A handle the K2 mirror types `ty::PIPE` is looked up in a fixed
//! table keyed by (handle, generation). The process's first pipe operation asks the server once
//! (`vmm_npipe_ring` op 0), which also tells the server this process knows rings. A handle with no
//! ring counts its operations through Wine; every [`PROMOTE_AFTER`] of them it asks the server to
//! promote the connection (op 1): the server makes the ring only when the connection is
//! connected, eligible (byte mode, both ends synchronous, not alertable, blocking) and quiet (no
//! queued data, no pending I/O), and sends the shm object. Short pipes (a child that prints one
//! line) never pay for a ring. When the server finds a ring on a data request of a process that
//! knows rings, it answers [`STATUS_VMM_NPIPE_RING`]: the process maps the ring and redoes the
//! call there.
//!
//! **Operations in the ring:** `NtReadFile`, `NtWriteFile`, `FSCTL_PIPE_PEEK`, `NtFlushBuffersFile`,
//! cancels (`NtCancelIoFileEx`, `NtCancelSynchronousIoFile`) of threads waiting in a ring. The
//! available byte counts of `NtQueryInformationFile` stay the server's: it adds the ring's unread
//! bytes for every process (`vmm_npipe_srv_avail`). A process asks for rings only while every one
//! of these entries is installed and serving ([`hooked`]); a Wine call this module does not serve
//! (a pipe handle the mirror misses) goes through [`settled`]. CW HACK 14391's
//! `__wine_rpc_NtReadFile` reaches the server without this module: rpcrt4's pipes are message
//! mode, so they never get a ring. An APC routine or a completion context on a ring handle demotes the
//! connection (op 2) and goes through Wine. Handle access is checked from the mirror first
//! (a `CreatePipe` read end cannot write).
//!
//! **User memory** is probed with Wine's `virtual_check_buffer_for_*` before anything is
//! published, so a bad buffer fails the call (STATUS_ACCESS_VIOLATION) without a partial write. A
//! write's bytes are copied before its ticket is taken: a buffer freed under the call faults
//! (Wine swallows unix faults without unwinding) before anything is held.
//!
//! **Thread exit**: an own pthread key's destructor gives back the write tickets and waiter
//! entries of a thread terminated inside a ring operation ([`thread_exit`]).
//!
//! Switches: `VMMATE_NPIPE_INPROC=0` (everything), `VMMATE_NT_OFF=pipe_ring` (the ring), in every
//! process and the wineserver.

use super::ring::{self, Ring, Stop, Waits};
use super::srv;
use crate::abi::NtStatus;
use crate::obj::{self, layout::ty};
use crate::table::Import;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

pub const STATUS_SUCCESS: NtStatus = 0;
pub const STATUS_PENDING: NtStatus = 0x103;
pub const STATUS_ACCESS_DENIED: NtStatus = 0xC000_0022;
pub const STATUS_ACCESS_VIOLATION: NtStatus = 0xC000_0005;
pub const STATUS_INFO_LENGTH_MISMATCH: NtStatus = 0xC000_0004;
pub const STATUS_PIPE_BROKEN: NtStatus = 0xC000_014B;
pub const STATUS_PIPE_CLOSING: NtStatus = 0xC000_00B1;
pub const STATUS_CANCELLED: NtStatus = 0xC000_0120;
pub const STATUS_NOT_FOUND: NtStatus = 0xC000_0225;
/// The server's answer to a data request on a connection whose ring owns the data, given only to
/// processes that asked for rings (customer bit set: never a Windows status).
pub const STATUS_VMM_NPIPE_RING: NtStatus = 0xE000_4E50;

pub const FSCTL_PIPE_DISCONNECT: u32 = 0x0011_0004;
pub const FSCTL_PIPE_LISTEN: u32 = 0x0011_0008;
pub const FSCTL_PIPE_PEEK: u32 = 0x0011_400C;
const FILE_READ_DATA: u32 = 1;
const FILE_WRITE_DATA: u32 = 2;
const FILE_PIPE_CONNECTED_STATE: u32 = 3;
const FILE_PIPE_CLOSING_STATE: u32 = 4;

/// Wine operations through the server on a pipe before the process asks for a promotion.
pub const PROMOTE_AFTER: u32 = 4;
/// The longest back-off between promotion requests for a connection that cannot have a ring.
pub const PROMOTE_MAX: u32 = 1024;
/// Bounce buffer of one ring step (on the unix stack).
pub const BOUNCE: usize = 8 * 1024;

/// What the C glue provides (ntdll, filled once by `vmm_npipe_init`).
#[repr(C)]
pub struct NpipeHost {
    pub size: u32,
    /// `vmm_npipe_ring` op (0 get, 1 promote, 2 demote) on `handle`: NTSTATUS; `kind` 0 no ring,
    /// 1 no ring and not eligible, 2 ring: the shm object was received and mapped read-write,
    /// [`ring::size`]`(cap)` bytes at `addr`; `end` 0 server end, 1 client end.
    pub ring: unsafe extern "C" fn(
        handle: u64,
        op: u32,
        kind: *mut u32,
        end: *mut u32,
        cap: *mut u32,
        addr: *mut u64,
    ) -> u32,
    /// Wine's `virtual_check_buffer_for_read` (`write` 0) or `_for_write` (1): 1 when the whole
    /// range is accessible.
    pub check: unsafe extern "C" fn(ptr: *const u8, size: u64, write: i32) -> i32,
}

static HOST: AtomicPtr<NpipeHost> = AtomicPtr::new(core::ptr::null_mut());
static HELLO: AtomicBool = AtomicBool::new(false);

/// ntdll's start: the glue's table (kept for the process's life).
///
/// # Safety
/// `h` points to a static table whose `size` is at least `size_of::<NpipeHost>()`, or is NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_npipe_init(h: *const NpipeHost) {
    // SAFETY: caller contract
    if let Some(t) = unsafe { h.as_ref() }
        && t.size as usize >= core::mem::size_of::<NpipeHost>()
    {
        HOST.store(h as *mut NpipeHost, Ordering::Release);
    }
}

fn host() -> Option<&'static NpipeHost> {
    // SAFETY: a static table (vmm_npipe_init's contract)
    unsafe { HOST.load(Ordering::Acquire).as_ref() }
}

/// Whether this process serves pipes in rings.
pub fn wanted(c: &crate::config::Config) -> bool {
    srv::wanted(c)
}

fn enabled() -> bool {
    host().is_some() && wanted(crate::config()) && hooked()
}

/// Every entry a ring needs is installed and serving: otherwise the process never asks for rings,
/// so the server demotes rather than answer it STATUS_VMM_NPIPE_RING through a call nobody redoes.
fn hooked() -> bool {
    [
        &crate::io::READ_FILE,
        &crate::io::WRITE_FILE,
        &FS_CONTROL_FILE,
        &FLUSH_BUFFERS_FILE,
        &CANCEL_IO_FILE_EX,
        &CANCEL_SYNCHRONOUS_IO_FILE,
        &DEVICE_IO_CONTROL_FILE,
    ]
    .iter()
    .all(|e| e.installed_id().is_some() && e.flags() & crate::table::F_FALLBACK == 0)
        // waiters register under the Windows thread ids of patch 0064's host table (cancels find
        // them so); every engine with 0064 registers it, msync or not
        && crate::sync::host::get().is_some()
}

// ---- the mapping table ----

const N: usize = 256;
const K_NONE: u32 = 0;
const K_RING: u32 = 2;

struct Slot {
    /// hgen << 32 | handle; 0 free.
    key: AtomicU64,
    base: AtomicU64,
    len: AtomicU64,
    kind: AtomicU32,
    end: AtomicU32,
    users: AtomicU32,
    /// Operations through Wine since the last promotion request, and the current threshold.
    count: AtomicU32,
    next: AtomicU32,
}

impl Slot {
    const fn new() -> Slot {
        Slot {
            key: AtomicU64::new(0),
            base: AtomicU64::new(0),
            len: AtomicU64::new(0),
            kind: AtomicU32::new(0),
            end: AtomicU32::new(0),
            users: AtomicU32::new(0),
            count: AtomicU32::new(0),
            next: AtomicU32::new(PROMOTE_AFTER),
        }
    }
}

static SLOTS: [Slot; N] = [const { Slot::new() }; N];
static TABLE_LOCK: AtomicU32 = AtomicU32::new(0);

/// The table lock, held with Wine's asynchronous signals blocked (as conring's entries): a thread
/// suspended (SIGUSR1) or terminated (SIGQUIT) inside it would leave every pipe operation of the
/// process spinning. The faults stay deliverable. It yields after a short spin.
struct TableGuard(libc::sigset_t);
impl TableGuard {
    fn new() -> TableGuard {
        // SAFETY: plain libc calls on locals (a zeroed sigset_t is a valid value to fill)
        let old = unsafe {
            let mut set: libc::sigset_t = core::mem::zeroed();
            let mut old: libc::sigset_t = core::mem::zeroed();
            libc::sigfillset(&mut set);
            for sig in [
                libc::SIGSEGV,
                libc::SIGBUS,
                libc::SIGILL,
                libc::SIGFPE,
                libc::SIGTRAP,
            ] {
                libc::sigdelset(&mut set, sig);
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
            old
        };
        let mut spins = 0u32;
        while TABLE_LOCK
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            if spins < 64 {
                spins += 1;
                core::hint::spin_loop();
            } else {
                // SAFETY: plain call
                unsafe { libc::sched_yield() };
            }
        }
        TableGuard(old)
    }
}
impl Drop for TableGuard {
    fn drop(&mut self) {
        TABLE_LOCK.store(0, Ordering::Release);
        // SAFETY: the mask `new` saved
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, core::ptr::null_mut()) };
    }
}

/// Generation bits kept in a key (bit 62 retires a slot still in use, bit 63 marks a key).
const GEN_MASK: u64 = 0x3fff_ffff;
const RETIRED: u64 = 1 << 62;

fn key(h: u64, hgen: u32) -> u64 {
    (hgen as u64 & GEN_MASK) << 32 | (h & 0xffff_ffff) | 1 << 63
}

/// A ring in use by one operation (the mapping stays while `users` counts it).
pub struct Use {
    slot: usize,
    pub ring: Ring,
    pub end: usize,
}

impl Drop for Use {
    fn drop(&mut self) {
        SLOTS[self.slot].users.fetch_sub(1, Ordering::AcqRel);
    }
}

enum Look {
    Ring(Use),
    Server,
}

fn find(k: u64) -> Option<usize> {
    (0..N).find(|&i| SLOTS[i].key.load(Ordering::Relaxed) == k)
}

/// Unmaps a slot's ring and frees it (table lock held, no users).
fn free_slot(i: usize) {
    let s = &SLOTS[i];
    let base = s.base.swap(0, Ordering::Relaxed);
    let len = s.len.swap(0, Ordering::Relaxed);
    if base != 0 && len != 0 {
        // SAFETY: the mapping this slot made and nobody uses (users == 0, lock held)
        unsafe { libc::munmap(base as *mut libc::c_void, len as usize) };
    }
    s.kind.store(K_NONE, Ordering::Relaxed);
    s.key.store(0, Ordering::Relaxed);
}

/// A free slot, evicting one nobody uses whose handle is gone or whose ring left (lock held).
fn claim(k: u64) -> Option<usize> {
    if let Some(i) = find(0) {
        SLOTS[i].key.store(k, Ordering::Relaxed);
        return Some(i);
    }
    for (i, s) in SLOTS.iter().enumerate() {
        if s.users.load(Ordering::Acquire) != 0 {
            continue;
        }
        let sk = s.key.load(Ordering::Relaxed);
        let stale = sk & RETIRED != 0
            || obj::live(sk as u32)
                .is_none_or(|e| e.hgen as u64 & GEN_MASK != (sk >> 32) & GEN_MASK);
        let left = s.kind.load(Ordering::Relaxed) == K_RING && {
            let b = s.base.load(Ordering::Relaxed) as *mut u8;
            // SAFETY: this slot's live mapping
            unsafe { Ring::from_raw(b, s.len.load(Ordering::Relaxed) as usize) }
                .is_none_or(|r| !r.active())
        };
        if stale || left {
            free_slot(i);
            s.key.store(k, Ordering::Relaxed);
            return Some(i);
        }
    }
    None
}

/// Asks the server (op 0/1) and records the answer for `k`. A ring that cannot be recorded
/// (the table is full of live rings) is demoted: the connection's data must have one owner.
fn ask(h: u64, k: u64, op: u32) -> Look {
    let Some(host) = host() else {
        return Look::Server;
    };
    let (mut kind, mut end, mut cap, mut addr) = (0u32, 0u32, 0u32, 0u64);
    // SAFETY: the glue's request; out pointers are locals
    let st = unsafe { (host.ring)(h, op, &mut kind, &mut end, &mut cap, &mut addr) };
    HELLO.store(true, Ordering::Relaxed);
    let len = ring::size(cap) as u64;
    let mapped = st == STATUS_SUCCESS && kind == K_RING && addr != 0;
    let r = if mapped {
        // SAFETY: the glue mapped len bytes at addr for this process
        unsafe { Ring::from_raw(addr as *mut u8, len as usize) }
    } else {
        None
    };
    let _g = TableGuard::new();
    let i = match find(k) {
        Some(i) if SLOTS[i].users.load(Ordering::Acquire) == 0 => {
            free_slot(i);
            SLOTS[i].key.store(k, Ordering::Relaxed);
            Some(i)
        }
        Some(i) => {
            // still used by an operation on the old ring: retire it, take another slot
            SLOTS[i].key.fetch_or(RETIRED, Ordering::Relaxed);
            claim(k)
        }
        None => claim(k),
    };
    let Some(i) = i else {
        drop(_g);
        if mapped {
            // SAFETY: the mapping the glue just made, used by nobody
            unsafe { libc::munmap(addr as *mut libc::c_void, len as usize) };
            demote(h);
        }
        return Look::Server;
    };
    let s = &SLOTS[i];
    match r {
        Some(r) => {
            s.base.store(addr, Ordering::Relaxed);
            s.len.store(len, Ordering::Relaxed);
            s.end.store(end & 1, Ordering::Relaxed);
            s.kind.store(K_RING, Ordering::Relaxed);
            s.users.fetch_add(1, Ordering::AcqRel);
            Look::Ring(Use {
                slot: i,
                ring: r,
                end: end as usize & 1,
            })
        }
        None => {
            if mapped {
                // a header that does not fit: never used, the server's request demotes it
                // SAFETY: as above
                unsafe { libc::munmap(addr as *mut libc::c_void, len as usize) };
                drop(_g);
                demote(h);
                return Look::Server;
            }
            s.kind.store(K_NONE, Ordering::Relaxed);
            s.count.store(0, Ordering::Relaxed);
            // not eligible (kind 1): back off; not connected yet: ask again soon
            let next = if kind == 1 {
                (s.next.load(Ordering::Relaxed) * 2).clamp(PROMOTE_AFTER, PROMOTE_MAX)
            } else {
                PROMOTE_AFTER
            };
            s.next.store(next, Ordering::Relaxed);
            Look::Server
        }
    }
}

/// The ring of `h` (generation `hgen`), or the server path. `force`: ask the server even when
/// the table says no ring (it answered STATUS_VMM_NPIPE_RING).
fn lookup(h: u64, hgen: u32, force: bool) -> Look {
    let k = key(h, hgen);
    {
        let _g = TableGuard::new();
        if let Some(i) = find(k) {
            let s = &SLOTS[i];
            if s.kind.load(Ordering::Relaxed) == K_RING {
                let b = s.base.load(Ordering::Relaxed) as *mut u8;
                // SAFETY: this slot's live mapping (the lock keeps it)
                let r = unsafe { Ring::from_raw(b, s.len.load(Ordering::Relaxed) as usize) };
                match r {
                    Some(r) if r.active() => {
                        s.users.fetch_add(1, Ordering::AcqRel);
                        return Look::Ring(Use {
                            slot: i,
                            ring: r,
                            end: s.end.load(Ordering::Relaxed) as usize,
                        });
                    }
                    Some(r) if r.state() & (ring::S_MOVED | ring::S_DISCONNECTED) == 0 => {
                        // demoting or dead: make the server finish the demotion first
                        drop(_g);
                        demote(h);
                        return Look::Server;
                    }
                    _ if !force => return Look::Server,
                    _ => {}
                }
            } else if !force {
                let c = s.count.fetch_add(1, Ordering::Relaxed) + 1;
                if c < s.next.load(Ordering::Relaxed) {
                    return Look::Server;
                }
            }
        } else if !force && HELLO.load(Ordering::Relaxed) {
            if let Some(i) = claim(k) {
                let s = &SLOTS[i];
                s.kind.store(K_NONE, Ordering::Relaxed);
                s.count.store(1, Ordering::Relaxed);
                s.next.store(PROMOTE_AFTER, Ordering::Relaxed);
            }
            return Look::Server;
        }
    }
    ask(
        h,
        k,
        if force || !HELLO.load(Ordering::Relaxed) {
            0
        } else {
            1
        },
    )
}

/// Forgets what the table knows of `h` (LISTEN, DISCONNECT: a new connection may come).
fn forget(h: u64) {
    let _g = TableGuard::new();
    for (i, s) in SLOTS.iter().enumerate() {
        let k = s.key.load(Ordering::Relaxed);
        if k != 0 && k & 0xffff_ffff == h & 0xffff_ffff && s.users.load(Ordering::Acquire) == 0 {
            free_slot(i);
        }
    }
}

/// Waits until no writer holds the ticket of the direction `h` writes in the ring its connection
/// had (the ring left: the holder sends its rest through Wine first). Nothing when the table
/// knows no ring for `h`. The wait is registered under `io`, so CancelIoEx and
/// CancelSynchronousIo end it: false then, and the write must not go to Wine (the cancel was
/// consumed here, and the holder may still be sending its rest). Overlapped and APC writes block
/// here too, bounded by the holder's progress (a write never lands inside another); with no free
/// waiter entry the wait cannot be cancelled, and a cancel between the check and the sleep is seen
/// after one slice (100 ms).
fn after_ring_writers(h: u64, hgen: u32, io: u64) -> bool {
    let k = key(h, hgen);
    if !SLOTS
        .iter()
        .any(|s| s.key.load(Ordering::Relaxed) == k && s.kind.load(Ordering::Relaxed) == K_RING)
    {
        return true;
    }
    let u = {
        let _g = TableGuard::new();
        find(k).and_then(|i| {
            let s = &SLOTS[i];
            if s.kind.load(Ordering::Relaxed) != K_RING {
                return None;
            }
            let b = s.base.load(Ordering::Relaxed) as *mut u8;
            // SAFETY: this slot's live mapping (the lock keeps it)
            let r = unsafe { Ring::from_raw(b, s.len.load(Ordering::Relaxed) as usize) }?;
            s.users.fetch_add(1, Ordering::AcqRel);
            Some(Use {
                slot: i,
                ring: r,
                end: s.end.load(Ordering::Relaxed) as usize,
            })
        })
    };
    let Some(u) = u else {
        return true;
    };
    let reg = Reg::new(h, io, &u.ring);
    let cancel = || reg.cancelled();
    // a cancel stored after the idle exit was consumed by this registration: it still cancels the write
    u.ring.wait_writer_idle(u.end, &waits(&cancel)) && !reg.cancelled()
}

/// Makes the server demote `h`'s connection (idempotent).
fn demote(h: u64) {
    if let Some(host) = host() {
        let (mut a, mut b, mut c, mut d) = (0u32, 0u32, 0u32, 0u64);
        // SAFETY: the glue's request
        unsafe { (host.ring)(h, 2, &mut a, &mut b, &mut c, &mut d) };
    }
}

// ---- waiters (cancels) ----

const W: usize = 64;
/// A waiter entry's tid while its owner fills it in (cancels pass over it).
const CLAIMING: u32 = u32::MAX;
struct Waiter {
    /// The Windows thread id; 0 free.
    tid: AtomicU32,
    /// The thread's [`thread_word`] (the thread-exit hook matches it).
    thread: AtomicU32,
    handle: AtomicU64,
    iosb: AtomicU64,
    base: AtomicU64,
    /// The registration's number, and the number a cancel was meant for (a reused entry is never
    /// cancelled by a cancel that picked its previous owner).
    seq: AtomicU64,
    cancel: AtomicU64,
}
static WAITERS: [Waiter; W] = [const {
    Waiter {
        tid: AtomicU32::new(0),
        thread: AtomicU32::new(0),
        handle: AtomicU64::new(0),
        iosb: AtomicU64::new(0),
        base: AtomicU64::new(0),
        seq: AtomicU64::new(0),
        cancel: AtomicU64::new(0),
    }
}; W];

fn my_tid() -> u32 {
    crate::sync::host::get().map_or(0, |h| {
        // SAFETY: K3's host call
        unsafe { (h.tid)() }
    })
}

/// A registered waiter (entry, registration number): cancels find it by thread, handle or IOSB.
struct Reg(Option<(usize, u64)>);

impl Reg {
    fn new(h: u64, iosb: u64, r: &Ring) -> Reg {
        arm_thread_exit();
        let tid = my_tid();
        if tid == 0 || tid == CLAIMING {
            return Reg(None);
        }
        for (i, w) in WAITERS.iter().enumerate() {
            if w.tid
                .compare_exchange(0, CLAIMING, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
            {
                w.thread.store(thread_word(), Ordering::Relaxed);
                w.handle.store(h & 0xffff_ffff, Ordering::Relaxed);
                w.iosb.store(iosb, Ordering::Relaxed);
                w.base.store(r.base() as u64, Ordering::Relaxed);
                let seq = w.seq.fetch_add(1, Ordering::AcqRel) + 1;
                w.tid.store(tid, Ordering::Release);
                return Reg(Some((i, seq)));
            }
        }
        Reg(None)
    }

    fn cancelled(&self) -> bool {
        self.0
            .is_some_and(|(i, seq)| WAITERS[i].cancel.load(Ordering::Acquire) == seq)
    }
}

impl Drop for Reg {
    fn drop(&mut self) {
        if let Some((i, _)) = self.0 {
            WAITERS[i].tid.store(0, Ordering::Release);
        }
    }
}

/// The ring mapped at `base` (table lock held: a slot's mapping stays while the lock is held).
fn mapped_ring(base: u64) -> Option<(usize, Ring)> {
    if base == 0 {
        return None;
    }
    let i = (0..N).find(|&i| SLOTS[i].base.load(Ordering::Relaxed) == base)?;
    // SAFETY: slot i's live mapping, of its recorded size
    let r = unsafe {
        Ring::from_raw(
            base as *mut u8,
            SLOTS[i].len.load(Ordering::Relaxed) as usize,
        )
    };
    r.map(|r| (i, r))
}

/// Cancels the ring waiters `pick` selects; how many. Under the table lock, so the ring it wakes
/// is still mapped (a waiter that already left wakes nobody: waiters recheck their condition).
fn cancel_where(pick: &dyn Fn(&Waiter) -> bool) -> u32 {
    let mut n = 0;
    let _g = TableGuard::new();
    for w in WAITERS.iter() {
        let t = w.tid.load(Ordering::Acquire);
        if t == 0 || t == CLAIMING || !pick(w) {
            continue;
        }
        w.cancel
            .store(w.seq.load(Ordering::Acquire), Ordering::Release);
        if let Some((_, r)) = mapped_ring(w.base.load(Ordering::Relaxed)) {
            r.wake_all_words();
        }
        n += 1;
    }
    n
}

fn sleep(word: &AtomicU32, expect: u32, ns: u64) {
    let dl = crate::sync::os::now() + crate::sync::os::ticks_from_100ns(ns / 100 + 1);
    let _ = crate::sync::os::wait(word, expect, true, Some(dl));
}

fn now_ns() -> u64 {
    crate::sync::os::ticks_to_100ns(crate::sync::os::now()).saturating_mul(100)
}

fn me() -> u32 {
    // SAFETY: plain call
    unsafe { libc::getpid() as u32 }
}

/// The ticket's thread word: this thread's Mach port name (unique per live thread of the
/// process; the thread-exit hook matches it).
fn thread_word() -> u32 {
    #[cfg(target_vendor = "apple")]
    // SAFETY: plain calls on the calling thread
    return unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) };
    #[cfg(not(target_vendor = "apple"))]
    // SAFETY: plain call
    return unsafe { libc::syscall(libc::SYS_gettid) } as u32;
}

// ---- held write tickets (thread exit) ----

static HELD: [AtomicU64; W] = [const { AtomicU64::new(0) }; W];
static HELD_THREAD: [AtomicU32; W] = [const { AtomicU32::new(0) }; W];

fn hold(base: u64) -> Option<usize> {
    arm_thread_exit();
    let t = thread_word();
    for i in 0..W {
        if HELD[i]
            .compare_exchange(0, base, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            HELD_THREAD[i].store(t, Ordering::Release);
            return Some(i);
        }
    }
    None
}

fn unhold(i: Option<usize>) {
    if let Some(i) = i {
        HELD_THREAD[i].store(0, Ordering::Relaxed);
        HELD[i].store(0, Ordering::Release);
    }
}

/// Thread exit (NPIPE's pthread key destructor): what a thread terminated inside a ring operation
/// still holds goes back: its write tickets, its waiter entries, and with each entry the Use it
/// registered (every waiting operation holds one Use and one entry).
pub fn thread_exit() {
    let t = thread_word();
    let _g = TableGuard::new();
    for i in 0..W {
        if HELD_THREAD[i].load(Ordering::Acquire) == t {
            if let Some((_, r)) = mapped_ring(HELD[i].load(Ordering::Acquire)) {
                r.release_if_owner(me(), t);
            }
            unhold(Some(i));
        }
    }
    for w in WAITERS.iter() {
        let tid = w.tid.load(Ordering::Acquire);
        if tid == 0 || tid == CLAIMING || w.thread.load(Ordering::Relaxed) != t {
            continue;
        }
        if let Some((s, _)) = mapped_ring(w.base.load(Ordering::Relaxed)) {
            SLOTS[s].users.fetch_sub(1, Ordering::AcqRel);
        }
        w.tid.store(0, Ordering::Release);
    }
}

/// NPIPE's pthread key (+ 1; 0 not made yet).
static EXIT_KEY: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
static EXIT_KEY_MAKING: AtomicBool = AtomicBool::new(false);

extern "C" fn exit_destructor(_: *mut libc::c_void) {
    thread_exit();
}

/// Makes sure the calling thread runs [`thread_exit`] when it ends (its own key: K3's runs only
/// for threads K3 knows). A thread that races the key's creation goes without for that call.
fn arm_thread_exit() {
    let mut k = EXIT_KEY.load(Ordering::Acquire);
    if k == 0 && !EXIT_KEY_MAKING.swap(true, Ordering::AcqRel) {
        let mut key: libc::pthread_key_t = 0;
        // SAFETY: plain call; the destructor is a static function
        if unsafe { libc::pthread_key_create(&mut key, Some(exit_destructor)) } == 0 {
            k = key as usize + 1;
            EXIT_KEY.store(k, Ordering::Release);
        }
    }
    if k == 0 {
        return;
    }
    let key = (k - 1) as libc::pthread_key_t;
    // SAFETY: a key this process made; a non-NULL value makes the destructor run
    unsafe {
        if libc::pthread_getspecific(key).is_null() {
            libc::pthread_setspecific(key, core::ptr::dangling::<libc::c_void>());
        }
    }
}

// ---- helpers ----

/// IOSB: Information, then Status with release (Wine's order).
///
/// # Safety
/// `io` is the caller's IO_STATUS_BLOCK (64-bit layout).
unsafe fn iosb(io: *mut u8, status: NtStatus, info: u64) {
    if io.is_null() {
        return;
    }
    // SAFETY: caller contract
    unsafe {
        (io.add(8) as *mut u64).write_unaligned(info);
        (*(io as *const AtomicU32)).store(status, Ordering::Release);
    }
}

type EvFn = unsafe extern "C" fn(u64, *mut i32) -> u32;
pub static SET_EVENT: Import = Import::new("NtSetEvent", 0, 2);
pub static RESET_EVENT: Import = Import::new("NtResetEvent", 0, 2);

fn event(h: u64, set: bool) {
    if h == 0 {
        return;
    }
    if crate::sync::is_local(h) {
        // SAFETY: K3's served functions on a K3 handle
        unsafe {
            if set {
                crate::sys::sync::nt_set_event(h, core::ptr::null_mut());
            } else {
                crate::sys::sync::nt_reset_event(h, core::ptr::null_mut());
            }
        }
        return;
    }
    let f = if set {
        SET_EVENT.get::<EvFn>()
    } else {
        RESET_EVENT.get::<EvFn>()
    };
    if let Some(f) = f {
        // SAFETY: Wine's NtSetEvent/NtResetEvent
        unsafe { f(h, core::ptr::null_mut()) };
    }
}

fn check(p: *const u8, len: u64, write: bool) -> bool {
    len == 0
        || host().is_some_and(|h| {
            // SAFETY: the glue's probe (no access is made)
            unsafe { (h.check)(p, len, write as i32) != 0 }
        })
}

fn pipe_entry(h: u64) -> Option<obj::layout::EntryVal> {
    obj::live(h as u32).filter(|e| e.ty == ty::PIPE)
}

/// Runs `f` with the handle's ring, asking the server again once when it says the connection
/// has one. `wine()` is the call through Wine. None: not a pipe handle (the caller goes on).
fn serve(
    h: u64,
    wine: &mut dyn FnMut() -> NtStatus,
    f: &mut dyn FnMut(Use) -> NtStatus,
) -> Option<NtStatus> {
    if !enabled() {
        return None;
    }
    let e = pipe_entry(h)?;
    let mut force = false;
    loop {
        match lookup(h, e.hgen, force) {
            Look::Ring(u) => return Some(f(u)),
            Look::Server => {
                let s = wine();
                if s != STATUS_VMM_NPIPE_RING {
                    return Some(s);
                }
                if !force {
                    force = true;
                    continue;
                }
                // a ring this process could not take: the server demotes it, Wine serves
                demote(h);
                return Some(wine());
            }
        }
    }
}

/// Wine's call on a handle this module does not serve here (a pipe handle the mirror misses, an
/// entry in fallback): when the server answers STATUS_VMM_NPIPE_RING, the connection is demoted
/// and the call redone once (a demoted connection never gets another ring).
pub fn settled(h: u64, call: &dyn Fn() -> NtStatus) -> NtStatus {
    let s = call();
    if s != STATUS_VMM_NPIPE_RING {
        return s;
    }
    demote(h);
    call()
}

/// A private anonymous mapping for a bounce larger than the stack's (no malloc in Wine's unix
/// code), unmapped on drop.
struct Heap(*mut u8, usize);

impl Heap {
    fn new(len: usize) -> Option<Heap> {
        // SAFETY: a fresh anonymous mapping
        let p = unsafe {
            libc::mmap(
                core::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        (p != libc::MAP_FAILED).then_some(Heap(p as *mut u8, len))
    }

    fn bytes(&mut self) -> &mut [u8] {
        // SAFETY: this mapping, len bytes, read-write and ours alone
        unsafe { core::slice::from_raw_parts_mut(self.0, self.1) }
    }
}

impl Drop for Heap {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made
        unsafe { libc::munmap(self.0 as *mut libc::c_void, self.1) };
    }
}

fn waits(cancel: &dyn Fn() -> bool) -> Waits<'_> {
    Waits {
        sleep: &sleep,
        now_ns: &now_ns,
        alive: &srv::pid_alive,
        cancel,
        slice_ns: 100_000_000,
    }
}

pub type RwFn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    *mut u8,
    *mut u8,
    u32,
    *const i64,
    *const u32,
) -> NtStatus;

/// `NtReadFile` on a pipe handle: Some(status) when handled here (in the ring or through
/// `wine`), None for other handles.
///
/// # Safety
/// The system call's arguments; `wine` is Wine's NtReadFile.
#[allow(clippy::too_many_arguments, reason = "the system call's signature")]
pub unsafe fn read(
    h: u64,
    ev: u64,
    apc: u64,
    apc_user: u64,
    io: *mut u8,
    buffer: *mut u8,
    length: u32,
    offset: *const i64,
    key: *const u32,
    wine: RwFn,
) -> Option<NtStatus> {
    // SAFETY: Wine's function with the caller's arguments
    let through = || unsafe { wine(h, ev, apc, apc_user, io, buffer, length, offset, key) };
    let access = pipe_entry(h).map_or(0, |e| e.access);
    serve(h, &mut || through(), &mut |u| {
        if access & FILE_READ_DATA == 0 {
            return STATUS_ACCESS_DENIED;
        }
        if apc != 0 || apc_user != 0 {
            drop(u);
            demote(h);
            return through();
        }
        if !check(buffer, length as u64, true) {
            return STATUS_ACCESS_VIOLATION;
        }
        event(ev, false);
        let reg = Reg::new(h, io as u64, &u.ring);
        if reg.0.is_none() {
            // a read that could not be cancelled: Wine's
            drop(reg);
            drop(u);
            demote(h);
            return through();
        }
        let cancel = || reg.cancelled();
        let w = waits(&cancel);
        let mut bounce = [0u8; BOUNCE];
        let mut at = 0usize;
        let (n, stop) = ring::read(
            &u.ring,
            u.end,
            length as usize,
            &mut |b| {
                // SAFETY: the user buffer was probed for length bytes; at + b.len() <= length
                unsafe { core::ptr::copy_nonoverlapping(b.as_ptr(), buffer.add(at), b.len()) };
                at += b.len();
                true
            },
            &mut bounce,
            true,
            &w,
        );
        drop(reg);
        match stop {
            Stop::Done => {
                // SAFETY: the caller's IOSB
                unsafe { iosb(io, STATUS_SUCCESS, n as u64) };
                event(ev, true);
                STATUS_SUCCESS
            }
            Stop::Gone => {
                let moved = u.ring.state() & (ring::S_MOVED | ring::S_DISCONNECTED) != 0;
                drop(u);
                if !moved {
                    demote(h);
                }
                through()
            }
            Stop::PeerClosed | Stop::Closed => STATUS_PIPE_BROKEN,
            Stop::Cancelled => {
                // SAFETY: the caller's IOSB
                unsafe { iosb(io, STATUS_CANCELLED, n as u64) };
                STATUS_CANCELLED
            }
            Stop::Fault => STATUS_ACCESS_VIOLATION,
        }
    })
}

/// `NtWriteFile` on a pipe handle (as [`read`]).
///
/// # Safety
/// The system call's arguments; `wine` is Wine's NtWriteFile.
#[allow(clippy::too_many_arguments, reason = "the system call's signature")]
pub unsafe fn write(
    h: u64,
    ev: u64,
    apc: u64,
    apc_user: u64,
    io: *mut u8,
    buffer: *mut u8,
    length: u32,
    offset: *const i64,
    key: *const u32,
    wine: RwFn,
) -> Option<NtStatus> {
    // SAFETY: Wine's function with the caller's arguments
    let wine_call = || unsafe { wine(h, ev, apc, apc_user, io, buffer, length, offset, key) };
    let pe = pipe_entry(h);
    let access = pe.as_ref().map_or(0, |e| e.access);
    // a write through Wine lands after a ring writer's rest (writes never interleave)
    let through = || {
        if let Some(e) = pe.as_ref()
            && !after_ring_writers(h, e.hgen, io as u64)
        {
            // SAFETY: the caller's IOSB
            unsafe { iosb(io, STATUS_CANCELLED, 0) };
            return STATUS_CANCELLED;
        }
        wine_call()
    };
    serve(h, &mut || through(), &mut |u| {
        if access & FILE_WRITE_DATA == 0 {
            return STATUS_ACCESS_DENIED;
        }
        if apc != 0 || apc_user != 0 {
            drop(u);
            demote(h);
            return through();
        }
        if !check(buffer, length as u64, false) {
            return STATUS_ACCESS_VIOLATION;
        }
        if u.ring.peer_closed(u.end) {
            // Wine: a write to a closing pipe fails at once
            return STATUS_PIPE_CLOSING;
        }
        // the whole write is staged before anything is held (see the module docs)
        let len = length as usize;
        let mut small = [0u8; BOUNCE];
        let mut heap = None;
        let staged: &mut [u8] = if len <= BOUNCE {
            &mut small[..len]
        } else {
            match Heap::new(len) {
                Some(m) => heap.insert(m).bytes(),
                None => {
                    drop(u);
                    demote(h);
                    return through();
                }
            }
        };
        // SAFETY: the user buffer was probed for len bytes
        unsafe { core::ptr::copy_nonoverlapping(buffer, staged.as_mut_ptr(), len) };
        event(ev, false);
        let reg = Reg::new(h, io as u64, &u.ring);
        let held = hold(u.ring.base() as u64);
        if reg.0.is_none() || held.is_none() {
            // an operation that could not be cancelled or cleaned up at thread exit: Wine's
            unhold(held);
            drop(reg);
            drop(u);
            demote(h);
            return through();
        }
        let cancel = || reg.cancelled();
        let w = waits(&cancel);
        let d = u.end;
        if !u.ring.lock_writer(d, u.end, me(), thread_word(), &w) {
            unhold(held);
            return if reg.cancelled() {
                STATUS_CANCELLED
            } else {
                STATUS_PIPE_BROKEN
            };
        }
        // the staging buffer holds the whole write, so ring::write fills it once with nothing
        let (n, stop) = ring::write(&u.ring, u.end, len, &mut |_, _| {}, staged, &w);
        let st = match stop {
            Stop::Done => {
                // SAFETY: the caller's IOSB
                unsafe { iosb(io, STATUS_SUCCESS, n as u64) };
                event(ev, true);
                STATUS_SUCCESS
            }
            Stop::Gone => {
                if u.ring.state() & (ring::S_MOVED | ring::S_DISCONNECTED) == 0 {
                    demote(h);
                }
                // the rest through Wine, still holding the ticket so no other write slips in
                // SAFETY: Wine's NtWriteFile on the rest of the caller's buffer (n <= length)
                let s = unsafe {
                    wine(
                        h,
                        0,
                        0,
                        0,
                        io,
                        buffer.add(n),
                        length - n as u32,
                        offset,
                        key,
                    )
                };
                if s == STATUS_SUCCESS {
                    // SAFETY: Wine just wrote this IOSB
                    unsafe { iosb(io, STATUS_SUCCESS, length as u64) };
                    event(ev, true);
                }
                s
            }
            // the reader went away during the write: Wine ends it broken
            Stop::PeerClosed | Stop::Closed => {
                // SAFETY: the caller's IOSB
                unsafe { iosb(io, STATUS_PIPE_BROKEN, n as u64) };
                STATUS_PIPE_BROKEN
            }
            Stop::Cancelled => {
                // SAFETY: the caller's IOSB
                unsafe { iosb(io, STATUS_CANCELLED, n as u64) };
                STATUS_CANCELLED
            }
            Stop::Fault => STATUS_ACCESS_VIOLATION,
        };
        u.ring.unlock_writer(d);
        unhold(held);
        drop(reg);
        st
    })
}

pub type FsctlFn = unsafe extern "C" fn(
    u64,
    u64,
    u64,
    u64,
    *mut u8,
    u32,
    *const u8,
    u32,
    *mut u8,
    u32,
) -> NtStatus;

pub static FS_CONTROL_FILE: crate::table::Entry = crate::table::Entry::new(
    "NtFsControlFile",
    crate::family::Family::File,
    0,
    10,
    false,
    crate::table::Handler(nt_fs_control_file as *const ()),
)
.gated(wanted);

/// ntdll, `NtFsControlFile`: `FSCTL_PIPE_PEEK` in the ring; LISTEN and DISCONNECT forget the
/// handle's ring; everything else is Wine's.
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
#[allow(clippy::too_many_arguments, reason = "the system call's signature")]
pub unsafe extern "C" fn nt_fs_control_file(
    h: u64,
    ev: u64,
    apc: u64,
    apc_user: u64,
    io: *mut u8,
    code: u32,
    inb: *const u8,
    inlen: u32,
    out: *mut u8,
    outlen: u32,
) -> NtStatus {
    let e = &FS_CONTROL_FILE;
    // SAFETY: Wine's function of this signature, with the caller's arguments
    let through =
        || unsafe { e.wine::<FsctlFn>()(h, ev, apc, apc_user, io, code, inb, inlen, out, outlen) };
    if e.flags() & crate::table::F_FALLBACK != 0 || !enabled() || pipe_entry(h).is_none() {
        return settled(h, &through);
    }
    match code {
        FSCTL_PIPE_LISTEN | FSCTL_PIPE_DISCONNECT => {
            let s = through();
            forget(h);
            s
        }
        FSCTL_PIPE_PEEK => {
            let access = pipe_entry(h).map_or(0, |e| e.access);
            serve(h, &mut || through(), &mut |u| {
                if access & FILE_READ_DATA == 0 {
                    return STATUS_ACCESS_DENIED;
                }
                if apc != 0 || apc_user != 0 {
                    drop(u);
                    demote(h);
                    return through();
                }
                if (outlen as usize) < 16 {
                    return STATUS_INFO_LENGTH_MISMATCH;
                }
                if !check(out, outlen as u64, true) {
                    return STATUS_ACCESS_VIOLATION;
                }
                event(ev, false);
                let d = 1 - u.end;
                let avail = u.ring.avail(d);
                let state = if u.ring.peer_closed(u.end) {
                    if avail == 0 {
                        return STATUS_PIPE_BROKEN;
                    }
                    FILE_PIPE_CLOSING_STATE
                } else {
                    FILE_PIPE_CONNECTED_STATE
                };
                // as Wine: as much of the unread data as the reply holds, straight into it
                let want = ((outlen - 16) as u64).min(avail) as usize;
                // SAFETY: out was probed for outlen >= 16 + want bytes
                let dst = unsafe { core::slice::from_raw_parts_mut(out.add(16), want) };
                let k = match u.ring.take(d, dst, true) {
                    ring::Take::Got(k) => k,
                    ring::Take::Empty => 0,
                    ring::Take::Gone => {
                        drop(u);
                        demote(h);
                        return through();
                    }
                };
                // SAFETY: out was probed for outlen >= 16 bytes
                unsafe {
                    let w = |off: usize, v: u32| (out.add(off) as *mut u32).write_unaligned(v);
                    w(0, state);
                    w(4, avail.min(u32::MAX as u64) as u32);
                    w(8, 0);
                    w(12, 0);
                    iosb(io, STATUS_SUCCESS, 16 + k as u64);
                }
                event(ev, true);
                STATUS_SUCCESS
            })
            .unwrap_or_else(|| settled(h, &through))
        }
        _ => through(),
    }
}

pub static DEVICE_IO_CONTROL_FILE: crate::table::Entry = crate::table::Entry::new(
    "NtDeviceIoControlFile",
    crate::family::Family::File,
    0,
    10,
    false,
    crate::table::Handler(nt_device_io_control_file as *const ()),
)
.gated(wanted);

/// ntdll, `NtDeviceIoControlFile`: Wine's, through [`settled`] (`DeviceIoControl(FSCTL_PIPE_PEEK)`
/// reaches the server's pipe ioctl, which answers a ring-aware process STATUS_VMM_NPIPE_RING).
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
#[allow(clippy::too_many_arguments, reason = "the system call's signature")]
pub unsafe extern "C" fn nt_device_io_control_file(
    h: u64,
    ev: u64,
    apc: u64,
    apc_user: u64,
    io: *mut u8,
    code: u32,
    inb: *const u8,
    inlen: u32,
    out: *mut u8,
    outlen: u32,
) -> NtStatus {
    let e = &DEVICE_IO_CONTROL_FILE;
    // SAFETY: Wine's function of this signature, with the caller's arguments
    let through =
        || unsafe { e.wine::<FsctlFn>()(h, ev, apc, apc_user, io, code, inb, inlen, out, outlen) };
    settled(h, &through)
}

type FlushFn = unsafe extern "C" fn(u64, *mut u8) -> NtStatus;
pub static FLUSH_BUFFERS_FILE: crate::table::Entry = crate::table::Entry::new(
    "NtFlushBuffersFile",
    crate::family::Family::File,
    0,
    2,
    false,
    crate::table::Handler(nt_flush_buffers_file as *const ()),
)
.gated(wanted);

/// ntdll, `NtFlushBuffersFile`: on a ring pipe, waits until the peer read everything.
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
pub unsafe extern "C" fn nt_flush_buffers_file(h: u64, io: *mut u8) -> NtStatus {
    let e = &FLUSH_BUFFERS_FILE;
    // SAFETY: Wine's function with the caller's arguments
    let through = || unsafe { e.wine::<FlushFn>()(h, io) };
    if e.flags() & crate::table::F_FALLBACK != 0 {
        return settled(h, &through);
    }
    serve(h, &mut || through(), &mut |u| {
        let reg = Reg::new(h, io as u64, &u.ring);
        if reg.0.is_none() {
            drop(reg);
            drop(u);
            demote(h);
            return through();
        }
        let cancel = || reg.cancelled();
        let w = waits(&cancel);
        match ring::flush(&u.ring, u.end, &w) {
            Stop::Done => {
                // SAFETY: the caller's IOSB
                unsafe { iosb(io, STATUS_SUCCESS, 0) };
                STATUS_SUCCESS
            }
            Stop::PeerClosed => {
                // SAFETY: the caller's IOSB
                unsafe { iosb(io, STATUS_PIPE_BROKEN, 0) };
                STATUS_PIPE_BROKEN
            }
            Stop::Cancelled => STATUS_CANCELLED,
            _ => {
                let moved = u.ring.state() & (ring::S_MOVED | ring::S_DISCONNECTED) != 0;
                drop(u);
                if !moved {
                    demote(h);
                }
                through()
            }
        }
    })
    .unwrap_or_else(|| settled(h, &through))
}

type CancelFn = unsafe extern "C" fn(u64, *mut u8, *mut u8) -> NtStatus;
pub static CANCEL_IO_FILE_EX: crate::table::Entry = crate::table::Entry::new(
    "NtCancelIoFileEx",
    crate::family::Family::File,
    0,
    3,
    false,
    crate::table::Handler(nt_cancel_io_file_ex as *const ()),
)
.gated(wanted);
pub static CANCEL_SYNCHRONOUS_IO_FILE: crate::table::Entry = crate::table::Entry::new(
    "NtCancelSynchronousIoFile",
    crate::family::Family::File,
    0,
    3,
    false,
    crate::table::Handler(nt_cancel_synchronous_io_file as *const ()),
)
.gated(wanted);

/// ntdll, `NtCancelIoFileEx`: ring waiters on the handle (or on that IOSB) of this process are
/// cancelled too; then Wine's cancel for the server's I/O.
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
pub unsafe extern "C" fn nt_cancel_io_file_ex(h: u64, req: *mut u8, io: *mut u8) -> NtStatus {
    let e = &CANCEL_IO_FILE_EX;
    let n = if e.flags() & crate::table::F_FALLBACK == 0 && enabled() {
        cancel_where(&|w| {
            w.handle.load(Ordering::Relaxed) == h & 0xffff_ffff
                && (req.is_null() || w.iosb.load(Ordering::Relaxed) == req as u64)
        })
    } else {
        0
    };
    // SAFETY: Wine's function with the caller's arguments
    let s = unsafe { e.wine::<CancelFn>()(h, req, io) };
    if n != 0 && s == STATUS_NOT_FOUND {
        // SAFETY: the caller's IOSB
        unsafe { iosb(io, STATUS_SUCCESS, 0) };
        return STATUS_SUCCESS;
    }
    s
}

type ThreadInfoFn = unsafe extern "C" fn(u64, u32, *mut u8, u32, *mut u32) -> NtStatus;
pub static QUERY_INFORMATION_THREAD: Import = Import::new("NtQueryInformationThread", 0, 5);

/// ntdll, `NtCancelSynchronousIoFile`: a target thread waiting in a ring is cancelled; then
/// Wine's cancel.
///
/// # Safety
/// Called by the dispatcher with the system call's arguments.
pub unsafe extern "C" fn nt_cancel_synchronous_io_file(
    thread: u64,
    req: *mut u8,
    io: *mut u8,
) -> NtStatus {
    let e = &CANCEL_SYNCHRONOUS_IO_FILE;
    let mut n = 0;
    if e.flags() & crate::table::F_FALLBACK == 0
        && enabled()
        && let Some(q) = QUERY_INFORMATION_THREAD.get::<ThreadInfoFn>()
    {
        // THREAD_BASIC_INFORMATION (64-bit): ExitStatus, TebBaseAddress, ClientId {process, thread}
        let mut tbi = [0u8; 48];
        // SAFETY: Wine's NtQueryInformationThread(ThreadBasicInformation) into a local
        if unsafe { q(thread, 0, tbi.as_mut_ptr(), 48, core::ptr::null_mut()) } == STATUS_SUCCESS {
            let tid = u64::from_le_bytes(tbi[24..32].try_into().unwrap_or([0; 8])) as u32;
            if tid != 0 {
                n = cancel_where(&|w| {
                    w.tid.load(Ordering::Relaxed) == tid
                        && (req.is_null() || w.iosb.load(Ordering::Relaxed) == req as u64)
                });
            }
        }
    }
    // SAFETY: Wine's function with the caller's arguments
    let s = unsafe { e.wine::<CancelFn>()(thread, req, io) };
    if n != 0 && s == STATUS_NOT_FOUND {
        // SAFETY: the caller's IOSB
        unsafe { iosb(io, STATUS_SUCCESS, 0) };
        return STATUS_SUCCESS;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_carry_the_generation() {
        assert_ne!(key(0x40, 1), key(0x40, 2));
        assert_ne!(key(0x40, 1), 0, "never the free key");
        assert_eq!(key(0x1_0000_0040, 1), key(0x40, 1), "handles are 32-bit");
    }

    #[test]
    fn the_status_is_never_a_windows_one() {
        assert_eq!(
            STATUS_VMM_NPIPE_RING >> 28,
            0xE,
            "error severity with the customer bit"
        );
    }

    #[test]
    fn cancel_flags_reach_registered_waiters_only() {
        let w = &WAITERS[W - 1];
        w.tid.store(999_999, Ordering::SeqCst);
        w.handle.store(0x44, Ordering::SeqCst);
        w.iosb.store(0x1000, Ordering::SeqCst);
        w.base.store(0, Ordering::SeqCst);
        w.seq.store(7, Ordering::SeqCst);
        w.cancel.store(0, Ordering::SeqCst);
        assert_eq!(
            cancel_where(&|x| core::ptr::eq(x, w) && x.handle.load(Ordering::Relaxed) == 0x48),
            0
        );
        assert_eq!(w.cancel.load(Ordering::SeqCst), 0);
        assert_eq!(
            cancel_where(&|x| core::ptr::eq(x, w) && x.iosb.load(Ordering::Relaxed) == 0x1000),
            1
        );
        assert_eq!(w.cancel.load(Ordering::SeqCst), 7, "for registration 7");
        assert!(
            !Reg(Some((W - 1, 8))).cancelled(),
            "a later registration of the entry is not cancelled"
        );
        w.tid.store(999_999, Ordering::SeqCst);
        let r = Reg(Some((W - 1, 7)));
        assert!(r.cancelled());
        drop(r);
        assert_eq!(w.tid.load(Ordering::SeqCst), 0, "unregistered");
        w.tid.store(CLAIMING, Ordering::SeqCst);
        assert_eq!(
            cancel_where(&|x| core::ptr::eq(x, w)),
            0,
            "an entry being filled in"
        );
        w.tid.store(0, Ordering::SeqCst);
    }
}
