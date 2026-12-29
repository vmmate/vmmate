// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! I/O completion ports in the process (docs/designs/k3-sync.md §5, patch 0080).
//!
//! An NT completion port is a queue of packets (key, value, status, information) that threads
//! post to (`NtSetIoCompletion`) and remove from (`NtRemoveIoCompletion[Ex]`). In Wine each
//! post is a wineserver request and each removal one request when a packet is there, three
//! when the thread has to wait (`remove_completion`, a wait on the thread's completion-wait
//! object, `get_thread_completion`). A program that uses a port as its work queue (.NET's
//! thread pool wakes its workers through one; game job systems post their jobs to one) pays
//! that for every item.
//!
//! An unnamed, private port the PE side creates lives here as a K3 object (`K_IOCP`): `a`
//! counts its packets, `qh`/`qt` link them (a slab of packets, no allocator), and its removers
//! wait on it like on a semaphore whose grant also hands them the first packet. What NT and
//! Wine's server do, kept:
//! - removers are served last-in first-out (the thread that began waiting last gets the next
//!   packet), and before the threads that merely wait on the port handle, which see it
//!   signaled only while packets are left over;
//! - an alertable removal returns `STATUS_USER_APC` when an APC is queued, unless the thread
//!   already removed from this port and a packet is there;
//! - when the last handle is closed, removers still waiting get `STATUS_ABANDONED_WAIT_0` and
//!   waiters on the handle are released;
//! - the "concurrent threads" value is accepted and not enforced (Wine does not either).
//!
//! A port the server must know (bound to a file, `FileCompletionInformation`; a job's port;
//! duplicated into another process) is promoted on that first use, as every K3 object
//! (`wine_server_obj_handle`): a server port is created, the queued packets move to it in
//! order, and threads waiting here run their removal again on it.
//!
//! Switch: `VMMATE_NT_OFF=NtCreateIoCompletion` (no local ports; everything else follows).

use super::host;
use super::os;
use super::slab::Slab;
use super::status::*;
use super::wait::{self, Out, Wakes, current};
use super::*;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU64, Ordering};

/// One completion packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pkt {
    pub key: u64,
    pub value: u64,
    pub info: u64,
    pub status: u32,
    /// The next packet of the port (index + 1) / of the free list.
    next: u32,
    /// U4: on a port's late list (`O::lh`), the `O::fseq` value at which it is queued.
    tgt: u32,
}

impl Pkt {
    pub const ZERO: Pkt = Pkt {
        key: 0,
        value: 0,
        info: 0,
        status: 0,
        next: 0,
        tgt: 0,
    };

    pub fn new(key: u64, value: u64, status: u32, info: u64) -> Pkt {
        Pkt {
            key,
            value,
            info,
            status,
            next: 0,
            tgt: 0,
        }
    }
}

struct PktCell(UnsafeCell<Pkt>);
// SAFETY: only touched under the dispatcher lock.
unsafe impl Sync for PktCell {}

/// Packets of every port of the process (2^20).
static PKTS: Slab<PktCell, 4096, 256> = Slab::new();

struct PState {
    len: u32,
    free: u32,
}
struct PStateCell(UnsafeCell<PState>);
// SAFETY: under the dispatcher lock.
unsafe impl Sync for PStateCell {}
static PSTATE: PStateCell = PStateCell(UnsafeCell::new(PState { len: 0, free: 0 }));

pub static STAT_POSTED: AtomicU64 = AtomicU64::new(0);
pub static STAT_REMOVED: AtomicU64 = AtomicU64::new(0);
pub static STAT_WAITED: AtomicU64 = AtomicU64::new(0);

#[allow(
    clippy::mut_from_ref,
    reason = "returns state behind the dispatcher lock, which the guard argument proves is held"
)]
fn pkt(_g: &Guard, i: u32) -> &mut Pkt {
    // SAFETY: allocated packets only, under the lock.
    unsafe { &mut *PKTS.get(i as usize).expect("k3: packet").0.get() }
}

/// Tests: every packet slot is taken (`alloc_pkt` fails).
#[cfg(test)]
pub static TEST_NO_SLOTS: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

fn alloc_pkt(g: &Guard, p: Pkt) -> Option<u32> {
    #[cfg(test)]
    if TEST_NO_SLOTS.load(Ordering::Relaxed) {
        return None;
    }
    // SAFETY: under the lock.
    let st = unsafe { &mut *PSTATE.0.get() };
    let i = if st.free != 0 {
        let i = st.free - 1;
        st.free = pkt(g, i).next;
        i
    } else {
        let i = st.len;
        if !PKTS.ensure(i as usize) {
            return None;
        }
        st.len += 1;
        i
    };
    *pkt(g, i) = p;
    Some(i)
}

fn free_pkt(g: &Guard, i: u32) {
    // SAFETY: under the lock.
    let st = unsafe { &mut *PSTATE.0.get() };
    pkt(g, i).next = st.free;
    st.free = i + 1;
}

fn push(g: &Guard, oi: u32, p: Pkt) -> bool {
    let Some(i) = alloc_pkt(
        g,
        Pkt {
            next: 0,
            tgt: 0,
            ..p
        },
    ) else {
        return false;
    };
    link(g, oi, i);
    true
}

/// Appends allocated packet `i` to port `oi`'s queue.
fn link(g: &Guard, oi: u32, i: u32) {
    let o = g.o(oi);
    if o.qt != 0 {
        let t = o.qt - 1;
        pkt(g, t).next = i + 1;
    } else {
        o.qh = i + 1;
    }
    let o = g.o(oi);
    o.qt = i + 1;
    o.a += 1;
}

// ---- U4: the late list, a pool worker's packets that wait for older feed packets ----
//
// A pool worker (`io/pool.rs`, no TEB) cannot send a packet through the server when the feed still
// holds older ones, as ovdone does. Packets the feed held when the worker posted are older (the rule
// of ovdone and of the server's own queue: order is fixed at the post). So the worker takes what the
// ring holds into the queue itself (it is the ring's consumer while it holds the lock and no fetch
// runs), and when the feed still holds packets it cannot take (the list's `spill`, a data packet,
// out of packet slots) its packet goes on the port's late list with a target: the count of feed
// packets queued here so far (`O::fseq`) plus the ones the feed holds now. Every feed packet queued
// here (ring drain, fetch, put-back, data packet) bumps `fseq` and queues the late packets whose
// target it reached right behind it, so a late packet lands exactly behind the feed packets older
// than it and in front of every later one. Later local posts never overtake a late packet:
// NtSetIoCompletion's goes on the late list behind it, ovdone's and U4's take the server path
// ([`local_ok`]), pool posts get their own target. A feed whose counts cannot be followed (it
// went empty with targets left: a data packet the server took back, a dropped put-back; its ring
// went off; promotion; close) queues them all at once.

/// Whether `fseq` reached target `t` (wrapping counters).
fn reached(fseq: u32, t: u32) -> bool {
    (fseq.wrapping_sub(t) as i32) >= 0
}

/// Queues port `oi`'s late packets whose target `fseq` reached (`all`: every one). How many.
fn release_late(g: &Guard, oi: u32, all: bool) -> usize {
    let mut n = 0;
    loop {
        let o = g.o(oi);
        if o.lh == 0 {
            return n;
        }
        let i = o.lh - 1;
        let p = *pkt(g, i);
        if !all && !reached(o.fseq, p.tgt) {
            return n;
        }
        o.lh = p.next;
        if o.lh == 0 {
            o.lt = 0;
        }
        let q = pkt(g, i);
        q.next = 0;
        q.tgt = 0;
        link(g, oi, i);
        STAT_LATE_QUEUED.fetch_add(1, Ordering::Relaxed);
        n += 1;
    }
}

/// A feed packet was queued on port `oi`: the late packets now due follow it.
fn fed(g: &Guard, oi: u32) {
    let o = g.o(oi);
    o.fseq = o.fseq.wrapping_add(1);
    if o.lh != 0 {
        release_late(g, oi, false);
    }
}

/// The packets port `oi`'s feed holds that this process will queue in order (ring and list), or
/// None when that cannot be followed (no feed ring, or it went off).
fn feed_pending(o: &O) -> Option<u32> {
    if o.ring == 0 || o.ringoff || o.shadow != 0 {
        return None;
    }
    // SAFETY: a mapped ring of this port, kept mapped while the lock is held on a live port.
    let st = unsafe { super::cring::state(o.ring as usize) };
    (!st.dead && !st.sealed).then(|| st.ready.saturating_add(st.spill))
}

/// Port `oi`'s late packets go now when nothing older can come any more: no fetch runs and the
/// feed holds nothing (or its counts cannot be followed). How many.
fn late_idle(g: &Guard, oi: u32) -> usize {
    let o = g.o(oi);
    if o.lh == 0 || o.fetcher != 0 {
        return 0;
    }
    match feed_pending(o) {
        Some(n) if n != 0 => 0,
        _ => {
            STAT_LATE_FLUSHED.fetch_add(1, Ordering::Relaxed);
            release_late(g, oi, true)
        }
    }
}

/// Puts `p` on port `oi`'s late list with target `tgt` (never before the list's last one).
fn defer(g: &Guard, oi: u32, p: Pkt, tgt: u32) -> bool {
    let o = g.o(oi);
    let tgt = match o.lt {
        0 => tgt,
        t => {
            let last = pkt(g, t - 1).tgt;
            if reached(tgt, last) { tgt } else { last }
        }
    };
    let Some(i) = alloc_pkt(g, Pkt { next: 0, tgt, ..p }) else {
        return false;
    };
    let o = g.o(oi);
    if o.lt != 0 {
        let t = o.lt - 1;
        pkt(g, t).next = i + 1;
    } else {
        o.lh = i + 1;
    }
    g.o(oi).lt = i + 1;
    STAT_LATE.fetch_add(1, Ordering::Relaxed);
    true
}

/// Port `oi`'s late packets are dropped with it.
fn free_late(g: &Guard, oi: u32) {
    while g.o(oi).lh != 0 {
        let i = g.o(oi).lh - 1;
        let o = g.o(oi);
        o.lh = pkt(g, i).next;
        free_pkt(g, i);
    }
    g.o(oi).lt = 0;
}

/// U4: pool packets that went on a late list, late packets queued when due, flushes of a feed that
/// went idle or off with late packets left.
pub static STAT_LATE: AtomicU64 = AtomicU64::new(0);
pub static STAT_LATE_QUEUED: AtomicU64 = AtomicU64::new(0);
pub static STAT_LATE_FLUSHED: AtomicU64 = AtomicU64::new(0);

/// k9g stage A: reserves up to `n` packet slots for thread `me` (its `resv` chain), so a fetch
/// or a ring data packet always has room once it took packets from the server (E2: no put-back).
/// How many it reserved.
fn reserve(g: &Guard, me: u32, n: usize) -> usize {
    let mut k = 0;
    while k < n {
        let Some(i) = alloc_pkt(
            g,
            Pkt {
                next: g.t(me).resv,
                ..Pkt::ZERO
            },
        ) else {
            break;
        };
        g.t(me).resv = i + 1;
        k += 1;
    }
    k
}

/// k9g stage A: queues `p` on port `oi` in one of thread `me`'s reserved slots (false: none left).
fn push_reserved(g: &Guard, me: u32, oi: u32, p: Pkt) -> bool {
    let r = g.t(me).resv;
    if r == 0 {
        return false;
    }
    let i = r - 1;
    g.t(me).resv = pkt(g, i).next;
    *pkt(g, i) = Pkt {
        next: 0,
        tgt: 0,
        ..p
    };
    link(g, oi, i);
    true
}

/// k9g stage A: frees what is left of thread `me`'s reserved slots (also at its exit, E4).
fn unreserve(g: &Guard, me: u32) {
    while g.t(me).resv != 0 {
        let i = g.t(me).resv - 1;
        g.t(me).resv = pkt(g, i).next;
        free_pkt(g, i);
    }
}

/// Takes port `oi`'s first packet.
pub fn pop(g: &Guard, oi: u32) -> Option<Pkt> {
    let o = g.o(oi);
    if o.qh == 0 {
        return None;
    }
    let i = o.qh - 1;
    let p = *pkt(g, i);
    let o = g.o(oi);
    o.qh = p.next;
    if o.qh == 0 {
        o.qt = 0;
    }
    o.a -= 1;
    free_pkt(g, i);
    STAT_REMOVED.fetch_add(1, Ordering::Relaxed);
    Some(Pkt {
        next: 0,
        tgt: 0,
        ..p
    })
}

/// Port `oi` is being freed: its packets go.
pub fn freed(g: &Guard, oi: u32) {
    while pop(g, oi).is_some() {}
    free_late(g, oi);
    let o = g.o(oi);
    if o.ring != 0 {
        // nobody reads it: every reader holds a reference on the port (K9e)
        #[cfg(not(test))]
        // SAFETY: the ring's mapping (`feed`), SIZE bytes, unused from here on.
        unsafe {
            libc::munmap(o.ring as *mut libc::c_void, super::cring::SIZE)
        };
        o.ring = 0;
    }
}

/// K9e: port `o` takes packets from its feed's ring (one is mapped, not off here, no request
/// fetch in flight, not promoting or promoted).
pub fn ring_live(o: &O) -> bool {
    o.ring != 0 && !o.ringoff && o.fetcher == 0 && !o.promoting && o.shadow == 0
}

/// K9e: moves the ring's packets to port `oi`'s queue in order (the only consumer: under the
/// lock, no fetch in flight), until a packet slot runs out (the rest stay in the ring). How many.
/// A ring the server killed goes off here: the feed is a plain feed again. So does a ring the
/// server sealed (k9g: another process waits on the feed) once it is drained: a sealed ring takes
/// no more packets and the server never takes its packets for another process, so the drained
/// ring is inert on both sides and needs no request (later packets are on the feed's list, which
/// signals its record: the plain feed path).
fn drain_ring(g: &Guard, oi: u32) -> usize {
    let o = g.o(oi);
    if !ring_live(o) || o.nh == 0 {
        return 0;
    }
    let addr = o.ring as usize;
    // SAFETY: a live ring of this port (the caller's reference keeps it mapped).
    if unsafe { super::cring::state(addr) }.dead {
        // SAFETY: as above.
        if unsafe { super::cring::claimed(addr) } {
            ring_claimed(g, oi);
        }
        g.o(oi).ringoff = true;
        return 0;
    }
    // SAFETY: as above.
    let n = unsafe {
        super::cring::drain(addr, |p| {
            // k9g: a data packet stops the drain (stage A: completed outside the lock, §9c;
            // none come without VMMATE_NT_ON=cringdata in the server)
            let ok = p.pad & super::cring::PAD_DATA == 0
                && !test_full(p.key)
                && push(g, oi, Pkt::new(p.key, p.value, p.status, p.info));
            if ok {
                fed(g, oi);
            }
            ok
        })
    };
    STAT_RINGED.fetch_add(n as u64, Ordering::Relaxed);
    // SAFETY: as above.
    let after = unsafe { super::cring::state(addr) };
    if after.dead || (after.sealed && after.ready == 0) {
        // SAFETY: as above.
        if after.dead && unsafe { super::cring::claimed(addr) } {
            ring_claimed(g, oi);
        }
        g.o(oi).ringoff = true;
        if after.sealed {
            STAT_RING_SEALED.fetch_add(1, Ordering::Relaxed);
        }
    }
    n
}

/// k9l: a thread's commit to deliver one record (`T::cmt`): the ring
/// (0: none), the port, the record's data length, whether its packet slot goes with it, whether
/// its IOSB is written. Kept under the lock from the commit to its end, so a thread that dies
/// inside it has its commit ended by [`thread_exit`] (the server's force then sees no
/// committer: `keep` is bounded by the committing thread's life, not by time).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Commit {
    pub ring: u64,
    pub oi: u32,
    pub len: u32,
    pub slot: bool,
    pub iosb: bool,
}

impl Commit {
    pub const NONE: Commit = Commit {
        ring: 0,
        oi: 0,
        len: 0,
        slot: false,
        iosb: false,
    };
}

/// k9j: what [`complete_record`] did with the record at `dhead`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Deliver {
    /// Consumed here: queue its packet (with the status returned), free its `async_irp`.
    Packet,
    /// The server took the read back (marked): consumed here without a packet; its Wine path
    /// completes it (the `async_irp` is its).
    Taken,
    /// The server forced the ring back before the commit: neither copied, consumed nor queued
    /// here (its Wine path completes the read; the ring is the server's now). k9l: nothing of the
    /// read's memory was touched (buffer or IOSB), so the app may free it once Wine's path ends.
    Forced,
    /// Tests: the thread "died" after its commit and data copy, before the IOSB.
    #[cfg(test)]
    Died,
}

/// k9k/k9l: the test stall (`VMMATE_NT_TEST_STALL=1`, honoured only in builds with the
/// `test-stall` feature or the crate's tests): a record whose completion key is
/// `0x5A11_xxxx` (`xxxx` < 0x10000 ms) stalls that long after its commit, before its data copy
/// (k9l: the copy window a force must not enter), as a thread preempted there would (k3sync
/// `ring_stalled_holder`, `ring_busy_holder`, `ring_stall_in_copy`; real suspensions are held
/// back there by `signals::enter`). Off: one relaxed load per record.
#[cfg(any(test, feature = "test-stall"))]
fn test_stall(key: u64) {
    static STATE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    let on = match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            #[cfg(not(test))]
            // SAFETY: NUL-terminated name; read once (set before the process runs).
            let on = unsafe {
                let p = libc::getenv(c"VMMATE_NT_TEST_STALL".as_ptr());
                !p.is_null() && *p == b'1' as libc::c_char
            };
            #[cfg(test)]
            let on = true;
            STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    };
    if on && key >> 16 == 0x5A11 {
        #[cfg(not(test))]
        // SAFETY: plain libc sleep (outside the lock).
        unsafe {
            libc::usleep(((key & 0xffff) as u32) * 1000)
        };
        #[cfg(test)]
        std::thread::sleep(core::time::Duration::from_millis(key & 0xffff));
    }
}

/// Release builds: no test stall (the environment variable is ignored).
#[cfg(not(any(test, feature = "test-stall")))]
#[inline(always)]
fn test_stall(_key: u64) {}

/// Tests (k9l): a record whose user is this one pauses this long (µs) before its commit (the
/// window in which a force still wins).
#[cfg(test)]
pub static TEST_PRECOMMIT_SLOW: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
pub static TEST_PRECOMMIT_US: AtomicU64 = AtomicU64::new(0);
/// Tests (k9l): pauses before a commit begun.
#[cfg(test)]
pub static TEST_PRECOMMIT_ENTERED: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(0);

/// k9g stage A, k9l order: completes the record at the ring's `dhead` for the
/// packet `p` (its status and information; `key` its completion key; `slot`: its packet's slot
/// goes with it, as [`super::cring::data_done`]). Returns the record's header, the status to
/// queue the packet with (the read's, or the copy's failure, E3) and what was done; `None`: no
/// valid record there (a ring the process corrupted).
///
/// Order: commit → data copy → IOSB → consume (`data_done`) → uncommit. The commit (one RMW on
/// `busy`, the arbiter against the server's [`super::cring::Srv::reclaim_force`]) comes first, so
/// a force either wins before any write into the read's memory (`Forced`: Wine's path completes
/// the read alone) or finds the record committed and leaves it to this thread (`keep`) until the
/// commit ends. k9k copied before the commit: a force landing inside the copy sent the read to
/// Wine's path, the app completed and freed it, then the stalled copy wrote into freed memory. A
/// copy failure (buffer not writable) still commits and delivers the failure status.
///
/// k9i: the IOSB never twice. A record whose IOSB a thread wrote (`O::dmark`
/// done) and that thread died before consuming it is only consumed, with the status of its mark
/// (k9l: [`thread_exit`] consumes such a record itself, this stays as a backstop); a copier that
/// died before its IOSB left a pending read, which is copied again.
///
/// # Safety
/// `addr` is a live ring of port `oi`, which the caller references; the caller is its only
/// consumer (the `fetcher` role, or promoting) and holds it (`cring::hold`); not under the lock;
/// inside `signals::enter` (Wine's SIGUSR1/SIGQUIT held back across the commit).
unsafe fn complete_record(
    d: &host::DataOps,
    oi: u32,
    addr: usize,
    p: (u32, u64),
    key: u64,
    slot: bool,
) -> Option<(super::cring::DataHdr, u32, Deliver)> {
    // k9l (k9k verify MED-1): no suspension or kill inside a commit
    debug_assert!(
        super::signals::inside(),
        "complete_record without signals::enter"
    );
    // SAFETY: caller contract.
    let (hd, a, b) = unsafe { super::cring::data_front(addr) }?;
    if (hd.status, hd.info) != p {
        // the record at `dhead` is not this packet's (a ring the process corrupted): no copy
        return None;
    }
    if hd.user == 0 {
        // k9j: the server took this read back (its Wine path completes it): consumed, no copy
        // SAFETY: caller contract.
        unsafe { super::cring::data_done(addr, hd.len, slot) };
        STAT_DATA_TAKEN.fetch_add(1, Ordering::Relaxed);
        return Some((hd, hd.status, Deliver::Taken));
    }
    #[cfg(test)]
    if hd.user == TEST_PRECOMMIT_SLOW.load(Ordering::Relaxed) {
        TEST_PRECOMMIT_ENTERED.fetch_add(1, Ordering::SeqCst);
        std::thread::sleep(core::time::Duration::from_micros(
            TEST_PRECOMMIT_US.load(Ordering::Relaxed),
        ));
    }
    let me = current();
    // SAFETY: caller contract.
    let dh = unsafe { super::cring::dhead(addr) };
    let (mut st, iosb_done) = {
        let g = Guard::new();
        let o = g.o(oi);
        let mut mark = (hd.status, false);
        if let Some((m, st, done)) = o.dmark
            && m == dh
        {
            if done {
                STAT_DATA_REDO.fetch_add(1, Ordering::Relaxed);
                mark = (st, true);
            } else {
                // k9j: the dead copier stopped before the IOSB (partial data,
                // the read still pending): copied again below
                STAT_DATA_RECOPY.fetch_add(1, Ordering::Relaxed);
            }
        }
        // the commit and its record together under the lock: a thread that dies after this
        // has its commit ended at exit (`thread_exit`)
        // SAFETY: caller contract.
        if !unsafe { super::cring::commit(addr) } {
            STAT_DATA_FORCED.fetch_add(1, Ordering::Relaxed);
            return Some((hd, hd.status, Deliver::Forced));
        }
        o.dmark = Some((dh, mark.0, mark.1));
        g.t(me).cmt = Commit {
            ring: addr as u64,
            oi,
            len: hd.len,
            slot,
            iosb: mark.1,
        };
        mark
    };
    test_stall(key);
    if !iosb_done {
        // SAFETY: host call (data step: `iosb` 0); `a`/`b` are live parts of the mapping until
        // `data_done`; the record is committed, so the read is this thread's to complete.
        st = unsafe {
            (d.copy)(
                hd.user,
                0,
                a.as_ptr(),
                a.len() as u32,
                b.as_ptr(),
                b.len() as u32,
                hd.status,
                hd.info,
            )
        };
        STAT_DATA.fetch_add(1, Ordering::Relaxed);
        #[cfg(test)]
        if TEST_DATA_DIE.load(Ordering::Relaxed) == 1 {
            // the thread dies here, committed, after the data and before the IOSB (its
            // `thread_exit` ends the commit, the role and the hold, frees the slot)
            TEST_DATA_DIE.store(0, Ordering::Relaxed);
            return Some((hd, st, Deliver::Died));
        }
        // SAFETY: host call (IOSB step: `a` null): the read's IOSB, still pending until now
        // (the host checks it is writable: a bad IOSB is skipped, never a fault here).
        unsafe {
            (d.copy)(
                hd.user,
                hd.iosb,
                core::ptr::null(),
                0,
                core::ptr::null(),
                0,
                st,
                hd.info,
            )
        };
        #[cfg(test)]
        if TEST_DATA_DIE.load(Ordering::Relaxed) == 3 {
            // the thread dies after the IOSB, before the consume (`thread_exit` consumes it)
            TEST_DATA_DIE.store(0, Ordering::Relaxed);
            let g = Guard::new();
            g.o(oi).dmark = Some((dh, st, true));
            g.t(me).cmt.iosb = true;
            return Some((hd, st, Deliver::Died));
        }
    }
    {
        // consumed and uncommitted with the commit record cleared, all under one lock hold, so
        // a death never ends it twice (a death between the IOSB write and this lock: the read
        // is copied again, the residual of k9j's dmark)
        let g = Guard::new();
        // SAFETY: caller contract; committed above.
        unsafe {
            super::cring::data_done(addr, hd.len, slot);
            super::cring::uncommit(addr);
        }
        g.t(me).cmt = Commit::NONE;
        g.o(oi).dmark = None;
    }
    Some((hd, st, Deliver::Packet))
}

/// k9l: thread `me` died inside a record's commit (under the lock, from [`thread_exit`]). Every
/// caller holds the signals back across the commit, so in production only the uncommit is left
/// to do (a death before the IOSB: the read is pending). The consume branch is a backstop for a
/// commit marked with its IOSB written (`cmt.iosb`), which only the crate's tests set today: a
/// record whose IOSB it wrote is consumed now (the app may have freed the read, so neither the
/// server's Wine path nor another consumer may write it again; its packet is lost with the
/// thread, as a fetch's are), then the commit ends. Before its IOSB the read is still pending:
/// only the commit ends (the next consumer copies again, or the server's force delivers it).
fn commit_exit(g: &Guard, me: u32) {
    let c = core::mem::replace(&mut g.t(me).cmt, Commit::NONE);
    if c.ring == 0 {
        return;
    }
    let addr = c.ring as usize;
    if c.iosb {
        // SAFETY: the ring this thread committed on, mapped while its role's port reference
        // lasts (released after this); the dead thread was its only consumer.
        unsafe { super::cring::data_done(addr, c.len, c.slot) };
        g.o(c.oi).dmark = None;
        STAT_COMMIT_EXIT.fetch_add(1, Ordering::Relaxed);
    }
    // SAFETY: as above; its commit succeeded.
    unsafe { super::cring::uncommit(addr) };
}

/// k9l: commits ended by a thread's exit with the record's IOSB written (consumed there).
pub static STAT_COMMIT_EXIT: AtomicU64 = AtomicU64::new(0);

/// k9j: what a failed [`super::cring::hold`] means: the ring is the server's for good (true), or a
/// short claim is running (false: retry soon).
///
/// # Safety
/// As [`super::cring::claimed`].
unsafe fn hold_lost(g: &Guard, oi: u32, addr: usize) -> bool {
    // SAFETY: caller contract.
    if unsafe { super::cring::claimed(addr) } {
        ring_claimed(g, oi);
        return true;
    }
    STAT_HOLD_RETRY.fetch_add(1, Ordering::Relaxed);
    false
}

/// k9j: records the server took back one by one (a wait on its file, a cancel, the age rule)
/// while the ring stayed this process's.
pub static STAT_DATA_TAKEN: AtomicU64 = AtomicU64::new(0);
/// k9j: records the server forced back from a holder that took too long.
pub static STAT_DATA_FORCED: AtomicU64 = AtomicU64::new(0);
/// k9j: records copied again after a copier died inside the copy.
pub static STAT_DATA_RECOPY: AtomicU64 = AtomicU64::new(0);
/// k9j: holds refused by a short server claim (retried).
pub static STAT_HOLD_RETRY: AtomicU64 = AtomicU64::new(0);

/// k9i: records a consumer found begun by a thread that died before consuming them (consumed
/// without a second copy).
pub static STAT_DATA_REDO: AtomicU64 = AtomicU64::new(0);
/// k9i: rings the server took back (a wait on a ringed read's file, a cancel, the feed's last
/// close, a sealing consumer, an unconsumed read left too long): their reads took Wine's path.
pub static STAT_RING_CLAIMED: AtomicU64 = AtomicU64::new(0);

/// k9i: the ring of port `oi` is the server's now (`cring::hold` failed): off here for good.
fn ring_claimed(g: &Guard, oi: u32) {
    if !g.o(oi).ringoff {
        g.o(oi).ringoff = true;
        STAT_RING_CLAIMED.fetch_add(1, Ordering::Relaxed);
    }
}

/// k9g stage A: ring data packets completed here (read data copied without `get_async_result`).
pub static STAT_DATA: AtomicU64 = AtomicU64::new(0);
/// k9g stage A: data step attempts that found no packet slot (the removal pauses, then retries).
pub static STAT_DATA_SHORT: AtomicU64 = AtomicU64::new(0);

/// Tests: the next data step's thread "dies" committed before its IOSB (1), after the record is
/// consumed (2), or after its IOSB and before the consume (3, k9l).
#[cfg(test)]
pub static TEST_DATA_DIE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// Tests: one data step on port `h` (true: it ran one).
#[cfg(test)]
pub fn test_data_step(h: u64) -> bool {
    data_step(h) == DataStep::Done
}

/// Tests (k9j): a copier of the record at port `h`'s `dhead` died inside its copy (`done`
/// false) or after it.
#[cfg(test)]
pub fn test_set_dmark(h: u64, done: bool) {
    let Ok((g, oi)) = checked(h, |k| k == K_IOCP, 0) else {
        panic!("a port");
    };
    let addr = g.o(oi).ring as usize;
    // SAFETY: the port's live ring (the test keeps the port).
    let dh = unsafe { super::cring::dhead(addr) };
    g.o(oi).dmark = Some((dh, 0, done));
}

/// Tests: packet slots in use (allocated, not on the free list).
#[cfg(test)]
pub fn test_slots_used() -> u32 {
    let g = Guard::new();
    // SAFETY: under the lock.
    let st = unsafe { &*PSTATE.0.get() };
    let mut free = 0;
    let mut f = st.free;
    while f != 0 {
        free += 1;
        f = pkt(&g, f - 1).next;
    }
    st.len - free
}

/// What [`data_step`] did.
#[derive(Debug, PartialEq, Eq)]
enum DataStep {
    /// A data packet was completed and queued (or the ring went off): run the removal again.
    Done,
    /// The ring's front is no data packet (or the port changed): run the removal again.
    No,
    /// No packet slot for it: pause, then run again.
    Short,
}

/// k9g stage A (§9c): the ring's front packet is a data packet (the server finished a read and
/// put its bytes in the ring, no APC): the remover takes the `fetcher` role (one consumer, the
/// port's other removers wait for it as for a fetch), reserves the local packet slot, holds the
/// ring against the server's claims (k9i: the server's reclaim never completes a record this
/// thread is completing), completes the record outside the lock ([`complete_record`]: commit,
/// buffer, IOSB, consume), then queues the packet (with the copy's status), releases the hold
/// and ends the role; the read's `async_irp` is freed last. The server gives the read its
/// result (signals the file) only once the record is consumed. A thread dying inside it ends its
/// commit, the role, the hold and frees the slot (`thread_exit`, E4): before its IOSB the next
/// consumer copies again, after it the record is consumed at the exit.
/// Port with no handle left (`nh == 0`): nobody removes; the server takes the ring back at the
/// feed's last close and the reads finish on Wine's path.
fn data_step(h: u64) -> DataStep {
    let Some(ph) = host::get_port() else {
        return DataStep::No;
    };
    let me = current();
    let (oi, addr, front, d) = {
        let Ok((g, oi)) = checked(h, |k| k == K_IOCP, 0) else {
            return DataStep::No;
        };
        let o = g.o(oi);
        if !ring_live(o) || o.nh == 0 {
            return DataStep::No;
        }
        let addr = o.ring as usize;
        // SAFETY: a live ring of this port (held by the handle check's lock).
        let Some(front) = (unsafe { super::cring::front(addr) }) else {
            return DataStep::No;
        };
        if front.pad & super::cring::PAD_DATA == 0 {
            return DataStep::No;
        }
        let Some(d) = ph.data_ops() else {
            // a server that sends data packets this ntdll cannot complete: the ring is unusable
            g.o(oi).ringoff = true;
            STAT_RING_DROPPED.fetch_add(1, Ordering::Relaxed);
            return DataStep::Done;
        };
        if reserve(&g, me, 1) == 0 {
            STAT_DATA_SHORT.fetch_add(1, Ordering::Relaxed);
            return DataStep::Short;
        }
        // SAFETY: as above.
        if !unsafe { super::cring::hold(addr) } {
            unreserve(&g, me);
            // SAFETY: as above.
            if unsafe { hold_lost(&g, oi, addr) } {
                // the server took the ring back: its reads finish on Wine's path
                return DataStep::Done;
            }
            // k9j: a short server claim: pause, then run again
            return DataStep::Short;
        }
        g.t(me).held = addr as u64;
        let o = g.o(oi);
        o.fetcher = me + 1;
        o.refs += 1;
        g.t(me).fetching = oi + 1;
        (oi, addr, front, d)
    };
    // (as a fetch: a system APC's promotion on this thread waits for the end of the step)
    let held = super::signals::Held::new();
    // SAFETY: the port is referenced (the role's reference), this thread its only consumer and
    // the ring held; the record and its slot (the ring's front) are consumed unless the server
    // forced the ring back before the commit (outside the lock: the buffer and IOSB are user
    // memory).
    let rec = unsafe { complete_record(&d, oi, addr, (front.status, front.info), front.key, true) };
    #[cfg(test)]
    if matches!(rec, Some((_, _, Deliver::Died))) {
        // the thread dies inside its commit (its `thread_exit` ends the commit, the role and the
        // hold, frees the slot)
        drop(held);
        return DataStep::Done;
    }
    let mut wakes = Wakes::new();
    let freed = {
        let g = Guard::new();
        match rec {
            Some((_, st, deliver)) => match deliver {
                Deliver::Packet if g.o(oi).nh != 0 && g.o(oi).shadow == 0 => {
                    if push_reserved(&g, me, oi, Pkt::new(front.key, front.value, st, front.info)) {
                        fed(&g, oi);
                    }
                    wait::signal(&g, oi, &mut wakes);
                }
                Deliver::Forced => ring_claimed(&g, oi),
                _ => {}
            },
            None => {
                // a data slot with no valid record: the ring can no longer be read in order
                g.o(oi).ringoff = true;
                STAT_RING_DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
        g.t(me).held = 0;
        // SAFETY: as above; held since the role began.
        unsafe { super::cring::unhold(addr) };
        unreserve(&g, me);
        fetch_done(&g, oi, &mut wakes)
    };
    drop(held);
    wakes.run();
    #[cfg(test)]
    if TEST_DATA_DIE.load(Ordering::Relaxed) == 2 {
        // the thread dies after the consume: the async_irp leaks (never freed twice)
        TEST_DATA_DIE.store(0, Ordering::Relaxed);
        fetch_ended();
        return DataStep::Done;
    }
    if let Some((hd, _, Deliver::Packet)) = rec {
        // SAFETY: host call: the read's async_irp, consumed from the ring just now.
        unsafe { (d.release)(hd.user) };
    }
    fetch_ended();
    if freed != 0
        && let Some(hst) = host::get()
    {
        // SAFETY: our server handle (the port's last reference was the step's).
        unsafe { (hst.close)(freed) };
    }
    DataStep::Done
}

/// k9g stage A: a promotion (the port marked as promoting: nobody else consumes the ring) moves
/// every ring packet to the local queue, data packets completed (the ring held across each), so
/// the ring's detach (which the server refuses while a data packet is in it, sealing the ring so
/// the next round finishes: k9i) leaves nothing that only this process can complete.
/// `STATUS_NO_MEMORY`: no packet slot for a data packet (the promotion fails).
/// `STATUS_DEVICE_BUSY` (k9i): a promotion inside this thread's own fetch, whose
/// fetched data records are still at `dhead`: the promotion fails at once (no detach loop).
pub fn promote_drain(oi: u32) -> u32 {
    let me = current();
    let d = host::get_port().and_then(|ph| ph.data_ops());
    let mut retries = 0u32;
    loop {
        let (addr, front) = {
            let g = Guard::new();
            let o = g.o(oi);
            if o.ring == 0 || o.ringoff {
                return STATUS_SUCCESS;
            }
            let addr = o.ring as usize;
            // SAFETY: a live ring of this port (the promotion's reference keeps it mapped).
            if unsafe { super::cring::state(addr) }.dead {
                return STATUS_SUCCESS;
            }
            if o.fetcher != 0 {
                // a promotion inside this thread's own fetch (none does; a test can): that fetch
                // still holds packets whose records are at `dhead`, so nothing is consumed here
                return STATUS_DEVICE_BUSY;
            }
            // SAFETY: as above; the promotion is the only consumer.
            unsafe {
                super::cring::drain(addr, |p| {
                    let ok = p.pad & super::cring::PAD_DATA == 0
                        && !test_full(p.key)
                        && push(&g, oi, Pkt::new(p.key, p.value, p.status, p.info));
                    if ok {
                        fed(&g, oi);
                    }
                    ok
                })
            };
            // SAFETY: as above.
            match unsafe { super::cring::front(addr) } {
                None => return STATUS_SUCCESS,
                // out of packet slots: the detach moves the plain packets to the feed's list
                // (it refuses while data packets are left: the promotion then fails)
                Some(p) if p.pad & super::cring::PAD_DATA == 0 => return STATUS_SUCCESS,
                Some(p) => {
                    if d.is_none() {
                        return STATUS_NOT_SUPPORTED;
                    }
                    if reserve(&g, me, 1) == 0 {
                        return STATUS_NO_MEMORY;
                    }
                    // SAFETY: as above.
                    if !unsafe { super::cring::hold(addr) } {
                        unreserve(&g, me);
                        // SAFETY: as above.
                        if unsafe { hold_lost(&g, oi, addr) } {
                            // the server took the ring back (its reads take Wine's path)
                            return STATUS_SUCCESS;
                        }
                        // k9j: a short server claim (one request long): run again
                        retries += 1;
                        if retries > 100_000 {
                            return STATUS_DEVICE_BUSY;
                        }
                        drop(g);
                        core::hint::spin_loop();
                        continue;
                    }
                    g.t(me).held = addr as u64;
                    (addr, p)
                }
            }
        };
        let Some(d) = d else {
            return STATUS_NOT_SUPPORTED;
        };
        // SAFETY: as above, and the ring held (outside the lock: the buffer and IOSB are user
        // memory). k9l (k9k verify MED-1): Wine's suspend and kill signals are held back across
        // the record's commit, as in data_step and the fetch (a promotion runs from ordinary
        // calls: DuplicateHandle, inheritable handles, server waits).
        let held = super::signals::Held::new();
        // SAFETY: see above.
        let rec =
            unsafe { complete_record(&d, oi, addr, (front.status, front.info), front.key, true) };
        drop(held);
        {
            let g = Guard::new();
            match rec {
                Some((_, st, Deliver::Packet)) => {
                    if push_reserved(&g, me, oi, Pkt::new(front.key, front.value, st, front.info)) {
                        fed(&g, oi);
                    }
                }
                Some((_, _, Deliver::Forced)) => ring_claimed(&g, oi),
                _ => {}
            }
            g.t(me).held = 0;
            // SAFETY: held above.
            unsafe { super::cring::unhold(addr) };
            unreserve(&g, me);
        }
        match rec {
            // SAFETY: host call: consumed from the ring just now.
            Some((hd, _, Deliver::Packet)) => unsafe { (d.release)(hd.user) },
            Some(_) => {}
            None => return STATUS_INVALID_PARAMETER,
        }
    }
}

/// k9g: rings that went off here because the server sealed them (another process's wait).
pub static STAT_RING_SEALED: AtomicU64 = AtomicU64::new(0);

/// Packets taken from feed rings (K9e).
pub static STAT_RINGED: AtomicU64 = AtomicU64::new(0);
/// Removals that slept for a feed ring (K9e).
pub static STAT_RING_WAITS: AtomicU64 = AtomicU64::new(0);

/// K9e: thread `me` is no longer the ring's waiter of port `oi`: removers waiting without the
/// ring run again (one of them becomes the waiter).
fn ring_leave(g: &Guard, oi: u32, me: u32, wakes: &mut Wakes) {
    g.t(me).ringport = 0;
    if g.o(oi).ringwaiter != me + 1 {
        return;
    }
    g.o(oi).ringwaiter = 0;
    if g.o(oi).ring != 0 {
        // SAFETY: the port is referenced by the caller (its removal's wait), the ring mapped.
        unsafe { super::cring::set_waiter(g.o(oi).ring as usize, 0) };
    }
    while let Some(tbi) = wait::find_waiter(g, oi, |t| t.rm && t.nofeed) {
        g.t(tbi).nofeed = false;
        wait::grant(g, tbi, FEED_RETRY, wakes);
    }
}

/// K9e: thread `me` exits (under the lock): a ring wait it died in ends.
pub fn ring_thread_exit(g: &Guard, me: u32, wakes: &mut Wakes) {
    let p = g.t(me).ringport;
    if p != 0 {
        ring_leave(g, p - 1, me, wakes);
    }
}

/// The last handle of port `oi` was closed: removers still waiting are abandoned, waiters on
/// the handle released (Wine's server signals the port's sync object).
pub fn last_close(g: &Guard, oi: u32, wakes: &mut Wakes) {
    g.o(oi).b = 1;
    wait::signal(g, oi, wakes);
}

/// Promotion (`promote_why`, the port marked as promoting so nobody posts or removes here):
/// the queued packets go to server port `shadow` in order.
/// A failed post puts its packet back in front (the rest stay queued here, in order) and fails the
/// promotion with its status; the packets moved before it are on the server port, which the
/// caller closes (only an allocation failure of the server makes a post fail).
pub fn move_to_server(oi: u32, shadow: u64, ph: &host::PortHost) -> u32 {
    release_late(&Guard::new(), oi, true);
    loop {
        let p = {
            let g = Guard::new();
            pop(&g, oi)
        };
        let Some(p) = p else { return STATUS_SUCCESS };
        // SAFETY: host call on the new server port.
        let st = unsafe { (ph.post)(shadow, p.key, p.value, p.status, p.info) };
        if st != STATUS_SUCCESS {
            let g = Guard::new();
            push_front(&g, oi, p);
            return st;
        }
    }
}

fn push_front(g: &Guard, oi: u32, p: Pkt) -> bool {
    let Some(i) = alloc_pkt(
        g,
        Pkt {
            next: g.o(oi).qh,
            ..p
        },
    ) else {
        return false;
    };
    let o = g.o(oi);
    if o.qt == 0 {
        o.qt = i + 1;
    }
    o.qh = i + 1;
    o.a += 1;
    true
}

/// Reverses port `oi`'s queue in place.
fn reverse(g: &Guard, oi: u32) {
    let o = g.o(oi);
    let (mut cur, mut prev) = (o.qh, 0);
    o.qt = o.qh;
    while cur != 0 {
        let p = pkt(g, cur - 1);
        let next = p.next;
        p.next = prev;
        prev = cur;
        cur = next;
    }
    g.o(oi).qh = prev;
}

/// Promotion of a port with a feed (the port marked as promoting, no fetch in flight on
/// another thread): its queued packets go in front of the packets still on the feed, in order,
/// so the feed (which becomes the shadow) holds them all in the order they came. They go from
/// the back, a batch at a time, each in front of the last; a batch leaves the local queue only
/// once the server has it (no packet slot is needed to undo). A failed batch (the server out of
/// memory) fails the promotion: what did not move stays queued here, in order, before the
/// packets already moved, and later fetches bring those back behind them.
pub fn move_to_feed(
    oi: u32,
    feed: u64,
    put_front: unsafe extern "C" fn(host::Handle, *const host::FeedPkt, u32) -> u32,
) -> u32 {
    {
        let g = Guard::new();
        // U4: late packets whose feed packets did not all come (spill left): behind the queue
        release_late(&g, oi, true);
        reverse(&g, oi);
    }
    loop {
        let mut buf = [host::FeedPkt::default(); FETCH_MAX];
        let mut k = 0;
        {
            let g = Guard::new();
            let mut cur = g.o(oi).qh;
            while k < FETCH_MAX && cur != 0 {
                let p = *pkt(&g, cur - 1);
                buf[k] = host::FeedPkt {
                    key: p.key,
                    value: p.value,
                    info: p.info,
                    status: p.status,
                    pad: 0,
                };
                k += 1;
                cur = p.next;
            }
        }
        if k == 0 {
            return STATUS_SUCCESS;
        }
        // newest last within the batch
        buf[..k].reverse();
        // SAFETY: host call; `buf` holds `k` packets.
        let st = unsafe { put_front(feed, buf.as_ptr(), k as u32) };
        let g = Guard::new();
        if st != STATUS_SUCCESS {
            // the packets that did not move, in order again
            reverse(&g, oi);
            return st;
        }
        for _ in 0..k {
            pop(&g, oi);
        }
    }
}

/// `NtCreateIoCompletion` of a local port.
pub fn create(access: u32, attr: u32) -> Result<u64, u32> {
    super::create(K_IOCP, access, attr, 0, 0)
}

/// `NtSetIoCompletion` on local handle `h`.
pub fn post(h: u64, key: u64, value: u64, status: u32, info: u64) -> Res {
    let (g, oi) = match checked(h, |k| k == K_IOCP, MODIFY_STATE) {
        Ok(x) => x,
        Err(r) => return r,
    };
    let p = Pkt::new(key, value, status, info);
    // U4: never in front of a pool packet that waits for older feed packets (the late list)
    let fseq = g.o(oi).fseq;
    let queued = if g.o(oi).lh != 0 {
        defer(&g, oi, p, fseq)
    } else {
        push(&g, oi, p)
    };
    if !queued {
        return Res::Done(STATUS_NO_MEMORY);
    }
    STAT_POSTED.fetch_add(1, Ordering::Relaxed);
    let mut wakes = Wakes::new();
    wait::signal(&g, oi, &mut wakes);
    drop(g);
    wakes.run();
    Res::Done(STATUS_SUCCESS)
}

/// A packet for port object `oi` (a pinned local port, `pin::post`, from a pool worker, which can
/// make no server call); false when out of packets. U4: in order with the feed (the late list
/// above): a fetch in flight ends first (its packets are older and the feed no longer counts them),
/// the ring's packets come into the queue first, and a feed that still holds older packets puts this
/// one on the late list behind them.
pub(super) fn post_obj(oi: u32, key: u64, value: u64, status: u32, info: u64) -> bool {
    let g = loop {
        let seq = FETCH_SEQ.load(Ordering::Acquire);
        let g = Guard::new();
        if g.o(oi).fetcher == 0 {
            break g;
        }
        drop(g);
        STAT_POOL_FETCH_WAITS.fetch_add(1, Ordering::Relaxed);
        os::wait_internal(&FETCH_SEQ, seq, false, None);
    };
    drain_ring(&g, oi);
    late_idle(&g, oi);
    let p = Pkt::new(key, value, status, info);
    let o = g.o(oi);
    let pending = feed_pending(o);
    let fseq = o.fseq;
    let queued = if o.lh == 0 && (o.feed == 0 || o.nh == 0 || matches!(pending, None | Some(0))) {
        push(&g, oi, p)
    } else {
        defer(&g, oi, p, fseq.wrapping_add(pending.unwrap_or(0)))
    };
    if !queued {
        return false;
    }
    STAT_POSTED.fetch_add(1, Ordering::Relaxed);
    let mut wakes = Wakes::new();
    wait::signal(&g, oi, &mut wakes);
    drop(g);
    wakes.run();
    true
}

/// U4: pool posts that waited for a fetch in flight to end.
pub static STAT_POOL_FETCH_WAITS: AtomicU64 = AtomicU64::new(0);

/// U4/ovdone: a packet this process made may go straight onto local port `o`'s queue: no feed
/// packet can be older (its ring is live, empty, holds no data packet and has no spill; no fetch or
/// promotion runs), and no pool packet waits on the late list.
pub(crate) fn local_ok(o: &O) -> bool {
    o.lh == 0 && ring_live(o) && {
        // SAFETY: a live ring of this port, kept mapped while the lock is held on a live port.
        let st = unsafe { super::cring::state(o.ring as usize) };
        st.ready == 0 && st.spill == 0 && !st.dead && !st.sealed
    }
}

/// Why [`post_file`] left a packet to the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilePost {
    /// Queued here.
    Local,
    /// The port's feed holds packets (or a fetch, a late packet): through the server, behind them.
    Ring,
    /// The port handle is gone, reused, promoted or promoting, or has no live ring.
    Port,
}

/// U4 (io/post.rs): a finished overlapped file I/O's packet for local port handle `port` (taken
/// through the handle of generation `hgen`), after its IOSB was written, under the caller's lock
/// `g` (one lock with the bind lookup). Queued here only on [`local_ok`]'s rule.
pub fn post_file(g: Guard, port: u64, hgen: u32, p: Pkt) -> FilePost {
    let Some((_, oi, e)) = g.lookup(port) else {
        return FilePost::Port;
    };
    let o = g.o(oi);
    if e.hgen != hgen || o.kind != K_IOCP || o.shadow != 0 || o.promoting {
        return FilePost::Port;
    }
    if o.ring == 0 || o.ringoff {
        return FilePost::Port;
    }
    if !local_ok(o) || test_full(p.key) || !push(&g, oi, p) {
        return FilePost::Ring;
    }
    STAT_POSTED.fetch_add(1, Ordering::Relaxed);
    let mut wakes = Wakes::new();
    wait::signal(&g, oi, &mut wakes);
    drop(g);
    wakes.run();
    FilePost::Local
}

/// `NtQueryIoCompletion` (IoCompletionBasicInformation): the queue depth (a feed's packets are
/// brought over first).
pub fn query(h: u64) -> (Res, u32) {
    let feed = match checked(h, |k| k == K_IOCP, QUERY_STATE) {
        Ok((g, oi)) => g.o(oi).feed,
        Err(r) => return (r, 0),
    };
    // K9e: the ring's packets come over without a request; only packets on the feed's list
    // need one
    let fetch = feed != 0
        && match checked(h, |k| k == K_IOCP, QUERY_STATE) {
            Ok((g, oi)) => {
                drain_ring(&g, oi);
                let o = g.o(oi);
                // SAFETY: a live ring of this port, held by the lock's handle check.
                !ring_live(o) || unsafe { super::cring::state(o.ring as usize) }.spill != 0
            }
            Err(_) => true,
        };
    if fetch {
        // (a failed fetch: the depth of what is here)
        let _ = fetch_into(h, feed);
    }
    match checked(h, |k| k == K_IOCP, QUERY_STATE) {
        Ok((g, oi)) => (Res::Done(STATUS_SUCCESS), g.o(oi).a.max(0) as u32),
        Err(r) => (r, 0),
    }
}

/// What a removal did.
#[derive(Debug, PartialEq, Eq)]
pub enum Removed {
    /// The status and the number of packets written.
    Done(u32, usize),
    /// The port is a server port now (or always was): Wine removes from this handle.
    Fwd(u64),
}

/// An APC is queued for the calling thread (the server's alert record or this process's ring).
fn apc_pending(me: u32) -> bool {
    let Some(hst) = host::get() else { return false };
    let mut idx = 0;
    hst.alert_atomic(&mut idx)
        .is_some_and(|a| a.load(Ordering::Acquire) != 0)
        || super::apc::pending_of(me)
}

/// `NtRemoveIoCompletion[Ex]` on local handle `h`: up to `out.len()` packets (`Ex` takes every
/// packet already queued up to that many; a removal that has to wait returns one).
///
/// A port with a feed (k3-sync.md 5.1: files bound to it complete to a server port) waits on
/// the feed too: when the feed has packets they come over in one request ([`fetch_into`]) and
/// the removal runs again. A zero timeout looks at the feed's msync record only (no request).
pub fn remove(h: u64, out: &mut [Pkt], alertable: bool, timeout: Option<i64>) -> Removed {
    if out.is_empty() {
        return Removed::Done(STATUS_INVALID_PARAMETER, 0);
    }
    let me = current();
    // one deadline (monotonic) however often the removal runs again
    let deadline = os::deadline(timeout);
    // k9f: the last fetch brought nothing although the ring said the feed's list had packets: the
    // next one waits a moment on the port first (no spin on a fetch that keeps failing; the feed's
    // record would not help: the list's packets keep it signaled)
    let mut fetch_failed = false;
    loop {
        let apc = alertable && apc_pending(me);
        let feed = {
            let (g, oi) = match checked(h, |k| k == K_IOCP, MODIFY_STATE) {
                Ok(x) => x,
                Err(Res::Done(st)) => return Removed::Done(st, 0),
                Err(Res::Fwd(s)) => return Removed::Fwd(s),
            };
            let assoc = g.t(me).assoc == oi + 1;
            // a removal that ends with the APC does not associate the thread with the port
            if !apc {
                g.t(me).assoc = oi + 1;
            }
            // K9e: the feed ring's packets first come here, in order (no request); U4: then the
            // late packets of a feed that has nothing older left
            let ringed = drain_ring(&g, oi) + late_idle(&g, oi);
            if g.o(oi).a > 0 && (!apc || assoc) {
                let mut n = 0;
                while n < out.len() {
                    let Some(p) = pop(&g, oi) else { break };
                    out[n] = p;
                    n += 1;
                }
                if ringed != 0 && g.o(oi).a > 0 {
                    // what is left goes to the port's other removers
                    let mut wakes = Wakes::new();
                    wait::signal(&g, oi, &mut wakes);
                    drop(g);
                    wakes.run();
                }
                return Removed::Done(STATUS_SUCCESS, n);
            }
            if ringed != 0 {
                // an APC ends this removal: the packets go to the port's other removers
                let mut wakes = Wakes::new();
                wait::signal(&g, oi, &mut wakes);
                drop(g);
                wakes.run();
                continue;
            }
            // another thread fetches from the feed: this one waits on the port only, and that
            // thread makes it run again when its fetch ends (one fetch at a time keeps FIFO)
            // (a fetch that ends before this thread links is seen by `wait::run`'s check)
            let o = g.o(oi);
            if o.fetcher != 0 {
                (0, true, Step::Wait)
            } else if ring_live(o) {
                // SAFETY: a live ring of this port (referenced through the handle check's lock;
                // the wait below holds the port).
                let st = unsafe { super::cring::state(o.ring as usize) };
                // SAFETY: as above.
                let data = unsafe { super::cring::front(o.ring as usize) }
                    .is_some_and(|p| p.pad & super::cring::PAD_DATA != 0);
                if data {
                    // k9g stage A: the drain stopped at a data packet: complete it (no sleep: the
                    // ring stays wanted until it is consumed, k9g review)
                    (0, false, Step::Data)
                } else if st.spill != 0 && fetch_failed {
                    (0, false, Step::Backoff)
                } else if st.spill != 0 {
                    // the feed's list has packets (the ring was full): one request brings the
                    // ring's and the list's, in order
                    (o.feed, false, Step::Fetch)
                } else if o.ringwaiter != 0 && o.ringwaiter != me + 1 {
                    // another remover sleeps for the ring: this one waits on the port, and runs
                    // again when that one leaves
                    (0, true, Step::Wait)
                } else {
                    let ring = o.ring as usize;
                    o.ringwaiter = me + 1;
                    g.t(me).ringport = oi + 1;
                    (0, false, Step::Ring(ring, oi))
                }
            } else {
                (o.feed, false, Step::Wait)
            }
        };
        let (feed, nofeed, step) = feed;
        if let Step::Data = step {
            match data_step(h) {
                DataStep::Short => fetch_failed = true,
                DataStep::Done | DataStep::No => fetch_failed = false,
            }
            if !fetch_failed {
                continue;
            }
            // out of packet slots: a pause on the port as after an empty fetch (a local
            // removal frees slots)
            if deadline == Some(0) || deadline.is_some_and(|d| d <= os::now()) {
                return Removed::Done(STATUS_TIMEOUT, 0);
            }
            let until = os::now().saturating_add(os::ticks_from_100ns(BACKOFF_100NS));
            let until = deadline.map_or(until, |d| d.min(until));
            match wait::wait_until(&[h], false, alertable, Some(until)) {
                Out::Done(STATUS_SUCCESS) | Out::Done(STATUS_TIMEOUT) => continue,
                Out::Done(st) => return Removed::Done(st, 0),
                Out::Fwd(f) => return Removed::Fwd(f[0]),
            }
        }
        if let Step::Fetch = step {
            match fetch_into(h, feed) {
                Ok(n) => fetch_failed = n == 0,
                // k9g: a fetch that fails for good (the feed's handle is bad) ends the removal
                // with its status instead of a retry every pause, forever
                Err(st) if fetch_hard(st) => return Removed::Done(st, 0),
                Err(_) => fetch_failed = true,
            }
            if fetch_failed {
                STAT_FETCH_EMPTY.fetch_add(1, Ordering::Relaxed);
            }
            continue;
        }
        fetch_failed = false;
        if let Step::Backoff = step {
            // a local post or the deadline ends it early; then the fetch runs again (`rm` stays
            // off: a plain wait on the port, which consumes nothing)
            let now = os::now();
            let pause = now.saturating_add(os::ticks_from_100ns(BACKOFF_100NS));
            let until = deadline.map_or(pause, |d| d.min(pause));
            if deadline == Some(0) || deadline.is_some_and(|d| d <= now) {
                return Removed::Done(STATUS_TIMEOUT, 0);
            }
            match wait::wait_until(&[h], false, alertable, Some(until)) {
                Out::Done(STATUS_SUCCESS) | Out::Done(STATUS_TIMEOUT) => continue,
                Out::Done(st) => return Removed::Done(st, 0),
                Out::Fwd(f) => return Removed::Fwd(f[0]),
            }
        }
        let ring = if let Step::Ring(r, _) = step { r } else { 0 };
        if !apc && deadline == Some(0) && feed == 0 {
            if let Step::Ring(_, oi) = step {
                let mut wakes = Wakes::new();
                ring_leave(&Guard::new(), oi, me, &mut wakes);
                wakes.run();
            }
            return Removed::Done(STATUS_TIMEOUT, 0);
        }
        if deadline != Some(0) {
            STAT_WAITED.fetch_add(1, Ordering::Relaxed);
        }
        {
            let g = Guard::new();
            let t = g.t(me);
            t.rm = true;
            t.nofeed = nofeed;
        }
        let r = if feed != 0 {
            wait::wait_until(&[h, feed], false, alertable, deadline)
        } else if ring != 0 {
            STAT_RING_WAITS.fetch_add(1, Ordering::Relaxed);
            wait::wait_until_ring(&[h], false, alertable, deadline, wait::Extra::Port(ring))
        } else {
            wait::wait_until(&[h], false, alertable, deadline)
        };
        let mut wakes = Wakes::new();
        let p = {
            let g = Guard::new();
            if let Step::Ring(_, oi) = step {
                ring_leave(&g, oi, me, &mut wakes);
            }
            let t = g.t(me);
            t.rm = false;
            t.nofeed = false;
            core::mem::replace(&mut t.pkt, Pkt::ZERO)
        };
        wakes.run();
        return match r {
            Out::Done(STATUS_SUCCESS) => {
                out[0] = p;
                Removed::Done(STATUS_SUCCESS, 1)
            }
            // the feed has packets: bring them over and take them as local ones
            Out::Done(1) if feed != 0 => {
                match fetch_into(h, feed) {
                    // k9g: as above (the feed's record stays signaled: no spin on it)
                    Err(st) if fetch_hard(st) => return Removed::Done(st, 0),
                    _ => continue,
                }
            }
            // the port got its feed while this thread waited without it
            Out::Done(FEED_RETRY) => continue,
            // K9e: the feed ring has packets (or the feed's list, or the ring died)
            Out::Done(super::cring::RING_READY) => continue,
            Out::Done(VMM_FORWARD) => Removed::Fwd(server_handle(h)),
            Out::Done(st) => Removed::Done(st, 0),
            Out::Fwd(f) => Removed::Fwd(f[0]),
        };
    }
}

/// What a removal that found nothing queued does next.
enum Step {
    /// Wait on the port (and the feed's record when there is a feed).
    Wait,
    /// Fetch from the feed by request, then run again.
    Fetch,
    /// Sleep for the feed's ring (its address, the port's index).
    Ring(usize, u32),
    /// k9f: a fetch with spill brought nothing: wait on the port a moment, then fetch again.
    Backoff,
    /// k9g stage A: the ring's front is a data packet: complete it ([`data_step`]).
    Data,
}

/// k9f: [`Step::Backoff`]'s pause (1 ms in 100 ns units).
const BACKOFF_100NS: u64 = 10_000;

/// A remover granted this runs its removal again: its port just got a feed, which its wait did
/// not include.
pub const FEED_RETRY: u32 = u32::MAX - 2;

/// Packets one fetch from a feed takes at most.
const FETCH_MAX: usize = 64;

pub static STAT_FEEDS: AtomicU64 = AtomicU64::new(0);
pub static STAT_FETCHES: AtomicU64 = AtomicU64::new(0);
pub static STAT_FED: AtomicU64 = AtomicU64::new(0);

/// `VMMATE_NT_PORTFEED=0`: a local port bound to a file is promoted, as before the feed.
pub fn feed_on() -> bool {
    static STATE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            // SAFETY: NUL-terminated name; read once (the environment is set before the process runs).
            let off = unsafe {
                let p = libc::getenv(c"VMMATE_NT_PORTFEED".as_ptr());
                !p.is_null() && *p == b'0' as libc::c_char
            };
            STATE.store(if off { 2 } else { 1 }, Ordering::Relaxed);
            !off
        }
    }
}

/// `IO_COMPLETION_ALL_ACCESS`.
const PORT_ALL_ACCESS: u32 = 0x001f_0003;

/// k9f: [`host::PortHost::create`]'s kind for a K3 feed: a completion port the server marks as this
/// process's feed (`vmm_port_ring` mode 2), the only kind of port it gives a ring (K9e).
pub const K_FEED_KIND: u32 = 0x100 | K_IOCP as u32;

/// k9f: ring fetches (spill) that brought nothing; the removal then pauses on the port (`Step::Backoff`).
pub static STAT_FETCH_EMPTY: AtomicU64 = AtomicU64::new(0);

/// k9f: feeds dropped because their ring could not be read nor turned off.
pub static STAT_RING_DROPPED: AtomicU64 = AtomicU64::new(0);

/// The server port that files bound to local port `h` complete to (k3-sync.md 5.1; the binding
/// `FileCompletionInformation` names it to the server instead of promoting `h`). Made on first
/// use, private to K3 (no handle of the program's names it), closed with the port. 0: `h` is no
/// local port that can have one (a promoted port, a handle without
/// `IO_COMPLETION_MODIFY_STATE`, feeds off): the caller promotes it as before.
pub fn feed(h: u64) -> u64 {
    if !feed_on() {
        return 0;
    }
    let Some(ph) = host::get_port() else { return 0 };
    if ph.feed_ops().is_none() {
        return 0;
    }
    let oi = loop {
        let g = Guard::new();
        let Some((_, oi, e)) = g.lookup(h) else {
            return 0;
        };
        let o = g.o(oi);
        if o.kind != K_IOCP || o.shadow != 0 || e.access & MODIFY_STATE == 0 {
            return 0;
        }
        if o.promoting {
            drop(g);
            // SAFETY: plain libc call.
            unsafe { libc::sched_yield() };
            continue;
        }
        if o.feed != 0 {
            return o.feed;
        }
        // nobody posts, removes or promotes while the server port is made
        o.promoting = true;
        o.refs += 1;
        break oi;
    };
    let mut s: host::Handle = 0;
    // k9f: with rings, the server port is made as a feed of this process (the server gives rings
    // to such ports only); a server without that kind makes a plain port (no ring then)
    let rops = if super::cring::on() {
        ph.ring_ops()
    } else {
        None
    };
    let mut marked = false;
    let mut st = STATUS_NOT_SUPPORTED;
    if rops.is_some() {
        // SAFETY: host call with a local out parameter.
        st = unsafe { (ph.create)(K_FEED_KIND, PORT_ALL_ACCESS, &mut s) };
        marked = st == STATUS_SUCCESS;
    }
    if !marked {
        s = 0;
        // SAFETY: host call with a local out parameter.
        st = unsafe { (ph.create)(K_IOCP as u32, PORT_ALL_ACCESS, &mut s) };
    }
    // K9e: its packet ring, when the server offers one (on by default; VMMATE_NT_OFF=cring there). kernel-diet:
    // `ring` goes in holding the cookie the server stores for `ovdone`, and comes out the mapping.
    let cookie = make_cookie(oi);
    let mut ring: u64 = 0;
    if st == STATUS_SUCCESS
        && marked
        && let Some(r) = rops
    {
        ring = cookie;
        // SAFETY: host call on the server port just made, a local in/out parameter.
        let rs = unsafe { (r.ring)(s, &mut ring) };
        if rs != STATUS_SUCCESS || ring == 0 {
            ring = 0;
            // the server may have made its ring before this side failed (the descriptor or the
            // mapping): it goes off, or the server's packets would wait there unread. A ring that
            // cannot be turned off (k9f) would keep packets nobody reads (they do not signal the
            // feed's record): the feed is dropped and the caller promotes the port.
            // SAFETY: host call on the server port just made.
            if rs != STATUS_NOT_SUPPORTED && unsafe { (r.detach)(s) } != STATUS_SUCCESS {
                STAT_RING_DROPPED.fetch_add(1, Ordering::Relaxed);
                if let Some(hst) = host::get() {
                    // SAFETY: the server port just made; nobody else has it.
                    unsafe { (hst.close)(s) };
                }
                s = 0;
                st = rs;
            }
        }
    }
    let mut wakes = Wakes::new();
    let freed;
    {
        let g = Guard::new();
        let o = g.o(oi);
        o.promoting = false;
        if st == STATUS_SUCCESS {
            o.feed = s;
            o.ring = ring;
            o.cookie = if ring != 0 { cookie } else { 0 };
            STAT_FEEDS.fetch_add(1, Ordering::Relaxed);
        }
        // removers already waiting run their removal again, now with the feed in it
        while let Some(tbi) = wait::find_waiter(&g, oi, |t| t.rm) {
            wait::grant(&g, tbi, FEED_RETRY, &mut wakes);
        }
        // the packets posted while it was made (none: posts wait out `promoting`)
        wait::signal(&g, oi, &mut wakes);
        freed = g.unref(oi);
    }
    wakes.run();
    if freed != 0 {
        // the port was closed meanwhile: its feed goes with it
        if let Some(hst) = host::get() {
            // SAFETY: our server handle.
            unsafe { (hst.close)(freed) };
        }
        return 0;
    }
    if st == STATUS_SUCCESS { s } else { 0 }
}

// ---- kernel-diet `ovdone`: overlapped I/O finished in its own request, packet posted here ----
//
// An overlapped read, write or ioctl on a file bound to a port that finishes at once (Chromium's
// pipes: 97 % of its writes) came back with a wait handle, and the caller made a `select` round
// trip only so that the packet is queued after the caller has written the IOSB (a remover on
// another thread reads the OVERLAPPED as soon as it has the packet; k4b's io_done without that
// order aborted VSCodium in 5 of 10 starts). When the file's port is a local port's feed with a
// ring (this process's own), the server finishes the async in the request, does not queue the packet
// and replies this feed's cookie and the file's key: the caller writes the IOSB, then calls
// [`ovdone_post`]. The packet needs no server at all, and the order is right by construction.
//
// FIFO: a packet in the ring is older than this one (the request's reply came after it), so the
// local queue may only take it when the ring is empty (read after the reply: everything the server
// pushed before replying is visible) and no fetch is moving packets. Otherwise the packet goes
// through the server (`add_completion`), behind them: one request, no worse than the `select`.
// A push racing that check is not ordered against this I/O by anything the program can see.

/// A cookie for port `oi`: its index and a counter (a freed and reused slot never matches).
fn make_cookie(oi: u32) -> u64 {
    static NEXT: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(1);
    (((oi as u64) + 1) << 32) | NEXT.fetch_add(1, Ordering::Relaxed) as u64
}

/// Packets `ovdone_post` queued here.
pub static STAT_OVDONE: AtomicU64 = AtomicU64::new(0);
/// Packets it sent through the server (ring not empty, a fetch or promotion running).
pub static STAT_OVDONE_SERVER: AtomicU64 = AtomicU64::new(0);
/// Packets dropped: their port is gone (closed: nobody can remove them, as NT).
pub static STAT_OVDONE_GONE: AtomicU64 = AtomicU64::new(0);

/// Whether the caller asks for `ovdone` (`VMMATE_NT_ON=ovdone`; default off until an A/B).
pub fn ovdone_on() -> bool {
    static STATE: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::config().opted_in(b"ovdone", crate::family::Family::Sync);
            STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// Posts a finished I/O's packet after its IOSB was written. Returns 0 when that is done (queued
/// here, or the port is gone), else the server handle the caller must post it to.
pub fn ovdone_post(cookie: u64, key: u64, value: u64, status: u32, info: u64) -> u64 {
    let Some(oi) = ((cookie >> 32) as u32).checked_sub(1) else {
        STAT_OVDONE_GONE.fetch_add(1, Ordering::Relaxed);
        return 0;
    };
    if oi as usize >= MAX_OBJS {
        STAT_OVDONE_GONE.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let g = Guard::new();
    if !g.o_allocated(oi) {
        STAT_OVDONE_GONE.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    let o = g.o(oi);
    if o.kind != K_IOCP || o.cookie != cookie {
        STAT_OVDONE_GONE.fetch_add(1, Ordering::Relaxed);
        return 0;
    }
    if local_ok(o) && !test_full(key) && push(&g, oi, Pkt::new(key, value, status, info)) {
        STAT_OVDONE.fetch_add(1, Ordering::Relaxed);
        let mut wakes = Wakes::new();
        wait::signal(&g, oi, &mut wakes);
        drop(g);
        wakes.run();
        return 0;
    }
    let o = g.o(oi);
    let srv = if o.shadow != 0 { o.shadow } else { o.feed };
    if srv == 0 {
        STAT_OVDONE_GONE.fetch_add(1, Ordering::Relaxed);
    } else {
        STAT_OVDONE_SERVER.fetch_add(1, Ordering::Relaxed);
    }
    srv
}

/// `[queued here, through the server, port gone]`.
pub fn ovdone_stats() -> [u64; 3] {
    [
        STAT_OVDONE.load(Ordering::Relaxed),
        STAT_OVDONE_SERVER.load(Ordering::Relaxed),
        STAT_OVDONE_GONE.load(Ordering::Relaxed),
    ]
}

/// Brings the feed's packets to local port `h` in one request and hands them to its removers.
/// Returns how many came. One thread fetches at a time (`O::fetcher`): the others wait on the
/// port alone and run their removal again when the fetch ends, so the packets land in the order
/// the server queued them. A promotion on another thread waits for the fetch; a system APC on
/// this thread runs after it (its signal is held back), so its promotion sees these packets
/// queued here. Only a promotion called directly inside the fetch (none does) would not wait, and
/// these packets would then go in front of the shadow. Packets the port cannot queue (out of
/// packet slots) go back in front of the feed before the next fetch can start (retried up to
/// `PUT_BACK_LIMIT_MS`, then dropped as by a closed port). A port closed meanwhile loses them, as
/// a closed port does; so does a thread that dies inside the fetch (`thread_exit`).
/// `Err`: the fetch request failed with that status (`Ok(0)`: nothing came, or another thread
/// fetches, or the port changed).
fn fetch_into(h: u64, feed: u64) -> Result<usize, u32> {
    let Some(ph) = host::get_port() else {
        return Ok(0);
    };
    let Some(f) = ph.feed_ops() else {
        return Ok(0);
    };
    // Wine's suspend and kill signals wait for the end of the fetch (`signals`, as inside the
    // dispatcher lock): a system APC run from SIGUSR1 that promoted the port mid-fetch would put
    // the port's queue in front of the feed while this fetch's packets are still in `buf`, and
    // they would land in front of it, out of order. Deferred, it promotes once they are queued.
    let _held = super::signals::Held::new();
    fetch_held(f, h, feed)
}

/// k9g: a fetch status no retry can fix (only the server running out of memory can pass).
fn fetch_hard(st: u32) -> bool {
    st != STATUS_NO_MEMORY
}

fn fetch_held(f: host::FeedOps, h: u64, feed: u64) -> Result<usize, u32> {
    let me = current();
    // the port is held by object (a reference) across the request, so the packets cannot land in
    // another object that reused the handle value meanwhile
    let oi = match checked(h, |k| k == K_IOCP, 0) {
        Ok((g, oi)) => {
            let o = g.o(oi);
            if o.feed != feed || o.fetcher != 0 || o.promoting || o.shadow != 0 {
                return Ok(0);
            }
            // k9g stage A (E2): the packets' local slots before the request, which asks for no
            // more (so fetched packets, data packets among them, always find room here)
            let room = reserve(&g, me, FETCH_MAX);
            if room == 0 {
                STAT_DATA_SHORT.fetch_add(1, Ordering::Relaxed);
                return Ok(0);
            }
            // k9i: the ring held against the server's claims from the request until the fetched
            // data records are consumed (the server's reclaim never completes one of them)
            let ring = if o.ring != 0 && !o.ringoff {
                // SAFETY: a mapped ring of this port (the lock; the fetch's reference from here).
                if unsafe { super::cring::hold(o.ring as usize) } {
                    g.t(me).held = o.ring;
                    o.ring as usize
                } else {
                    let addr = o.ring as usize;
                    // SAFETY: as above.
                    if !unsafe { hold_lost(&g, oi, addr) } {
                        // k9j: a short server claim: no fetch now (the removal
                        // pauses and fetches again), so its data packets are not dropped
                        unreserve(&g, me);
                        return Ok(0);
                    }
                    0
                }
            } else {
                0
            };
            let o = g.o(oi);
            o.fetcher = me + 1;
            o.refs += 1;
            g.t(me).fetching = oi + 1;
            (oi, room, ring)
        }
        _ => return Ok(0),
    };
    let (oi, room, ring) = oi;
    let mut buf = [host::FeedPkt::default(); FETCH_MAX];
    let mut n: u32 = 0;
    // SAFETY: host call; `buf` holds FETCH_MAX >= room packets, `n` is a local.
    let st = unsafe { (f.fetch)(feed, buf.as_mut_ptr(), room as u32, &mut n) };
    STAT_FETCHES.fetch_add(1, Ordering::Relaxed);
    let n = if st == STATUS_SUCCESS {
        (n as usize).min(room)
    } else {
        0
    };
    STAT_FED.fetch_add(n as u64, Ordering::Relaxed);
    // k9g stage A: fetched data packets (the ring's, in order, before its plain ones' successors)
    // are completed now, before they are queued: their records are at `dhead` in the same order
    // (the server never moves `dhead`); their users are freed once the packets are queued
    let mut users = [0u64; FETCH_MAX];
    let mut nusers = 0;
    let d = ph_data_ops();
    // k9i: a data packet whose record cannot be completed here (no valid
    // record, no data ops, no held ring) is not queued: the ring goes off and the server takes it
    // back for good later (an unconsumed read left too long), so the read finishes on Wine's path
    let mut j = 0;
    let mut broken = false;
    for i in 0..n {
        let mut q = buf[i];
        if q.pad & super::cring::PAD_DATA != 0 {
            q.pad = 0;
            let rec = match d.as_ref() {
                // SAFETY: the port is referenced (the fetch's reference keeps its ring mapped);
                // this thread is the ring's only consumer (the fetcher role) and holds it.
                Some(d) if ring != 0 && !broken => unsafe {
                    complete_record(d, oi, ring, (q.status, q.info), q.key, false)
                },
                _ => None,
            };
            let Some((hd, st, deliver)) = rec else {
                if !broken {
                    broken = true;
                    STAT_RING_DROPPED.fetch_add(1, Ordering::Relaxed);
                }
                continue;
            };
            q.status = st;
            match deliver {
                Deliver::Packet => {}
                Deliver::Forced => {
                    // the server delivers this one and every later record (the ring is its)
                    ring_claimed(&Guard::new(), oi);
                    broken = true;
                    continue;
                }
                _ => continue,
            }
            users[nusers] = hd.user;
            nusers += 1;
        }
        buf[j] = q;
        j += 1;
    }
    let n = j;
    if ring != 0 {
        let g = Guard::new();
        if broken {
            g.o(oi).ringoff = true;
        }
        g.t(me).held = 0;
        // SAFETY: held since the role began; the fetch's reference keeps it mapped.
        unsafe { super::cring::unhold(ring) };
    }
    // packets from `kept` on are not queued here: they go back to `back`
    let mut kept = n;
    let mut back = feed;
    let mut wakes = Wakes::new();
    let mut freed = {
        let g = Guard::new();
        let o = *g.o(oi);
        if o.shadow != 0 {
            // promoted on this thread inside the request: the shadow (the feed's port) gets them
            kept = 0;
            back = o.shadow;
        } else if o.nh != 0 {
            kept = push_some_reserved(&g, me, oi, &buf[..n]);
            wait::signal(&g, oi, &mut wakes);
        }
        unreserve(&g, me);
        // (no handle left: the packets go, as with a closed port)
        if kept == n {
            fetch_done(&g, oi, &mut wakes)
        } else {
            0
        }
    };
    wakes.run();
    if let Some(d) = d.as_ref() {
        for &u in &users[..nusers] {
            // SAFETY: host call: reads whose packets left the ring with this fetch.
            unsafe { (d.release)(u) };
        }
    }
    if kept < n {
        put_back(&f, oi, back, &buf[kept..n]);
        let mut wakes = Wakes::new();
        freed = fetch_done(&Guard::new(), oi, &mut wakes);
        wakes.run();
    }
    fetch_ended();
    if freed != 0
        && let Some(hst) = host::get()
    {
        // SAFETY: our server handle (the port's last reference was ours).
        unsafe { (hst.close)(freed) };
    }
    if st == STATUS_SUCCESS { Ok(n) } else { Err(st) }
}

/// k9g: [`host::PortHost::data_ops`] of the registered table.
fn ph_data_ops() -> Option<host::DataOps> {
    host::get_port().and_then(|ph| ph.data_ops())
}

/// k9g stage A: queues `pk` on port `oi` in order in thread `me`'s reserved slots; how many
/// (all, as the fetch asked for no more than it reserved; tests can make a key find no room).
fn push_some_reserved(g: &Guard, me: u32, oi: u32, pk: &[host::FeedPkt]) -> usize {
    for (j, q) in pk.iter().enumerate() {
        if test_full(q.key) || !push_reserved(g, me, oi, Pkt::new(q.key, q.value, q.status, q.info))
        {
            return j;
        }
        fed(g, oi);
    }
    pk.len()
}

/// Queues `pk` on port `oi` in order until a packet slot runs out; how many were queued.
fn push_some(g: &Guard, oi: u32, pk: &[host::FeedPkt]) -> usize {
    for (j, q) in pk.iter().enumerate() {
        if test_full(q.key) || !push(g, oi, Pkt::new(q.key, q.value, q.status, q.info)) {
            return j;
        }
        fed(g, oi);
    }
    pk.len()
}

/// Packets fetched from the feed that the port cannot queue: in front of server port `back`
/// (the feed, or the shadow it became), in order. While the server cannot take them either
/// (out of memory) they go to the port's queue when slots free up; retried until one takes them,
/// never dropped. The fetch is still in flight (`fetcher`), so no newer packet overtakes them.
/// How long a put-back is retried before its packets are dropped (ms).
pub static PUT_BACK_LIMIT_MS: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(5000);
/// Packets a put-back dropped after its limit.
pub static STAT_PUT_DROPPED: AtomicU64 = AtomicU64::new(0);

fn put_back(f: &host::FeedOps, oi: u32, back: u64, mut pk: &[host::FeedPkt]) {
    let mut delay_us = 50;
    let limit = PUT_BACK_LIMIT_MS.load(Ordering::Relaxed) as u64 * 10_000;
    let give_up = os::now().saturating_add(os::ticks_from_100ns(limit));
    loop {
        if os::now() >= give_up {
            // neither the server nor the port takes them for that long: they go, as with a
            // closed port, and the fetch ends (its removers and promotions wait on it)
            STAT_PUT_DROPPED.fetch_add(pk.len() as u64, Ordering::Relaxed);
            static LOGGED: core::sync::atomic::AtomicBool =
                core::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, Ordering::Relaxed) {
                crate::log::line(format_args!(
                    "k3: port feed: {} packets dropped (server and port out of memory)",
                    pk.len()
                ));
            }
            return;
        }
        // SAFETY: host call on a server handle the port holds (the fetch references it); `pk`
        // holds `pk.len()` packets.
        if unsafe { (f.put_front)(back, pk.as_ptr(), pk.len() as u32) } == STATUS_SUCCESS {
            return;
        }
        STAT_PUT_RETRIES.fetch_add(1, Ordering::Relaxed);
        {
            let g = Guard::new();
            let o = *g.o(oi);
            if o.shadow == 0 && o.nh != 0 {
                let k = push_some(&g, oi, pk);
                let mut wakes = Wakes::new();
                wait::signal(&g, oi, &mut wakes);
                drop(g);
                wakes.run();
                pk = &pk[k..];
                if pk.is_empty() {
                    return;
                }
            } else if o.shadow == 0 {
                // closed meanwhile: they go, as with a closed port
                return;
            }
        }
        // SAFETY: plain libc call.
        unsafe { libc::usleep(delay_us) };
        delay_us = (delay_us * 2).min(10_000);
    }
}

/// Put-backs the server refused (out of memory) and that were retried.
pub static STAT_PUT_RETRIES: AtomicU64 = AtomicU64::new(0);

/// Counts ended fetches; a promotion waiting for another thread's fetch sleeps on it.
pub static FETCH_SEQ: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);

/// A fetch ended (or its thread died): promotions waiting for one look again.
pub fn fetch_ended() {
    FETCH_SEQ.fetch_add(1, Ordering::Release);
    os::wake_all(&FETCH_SEQ, false);
}

/// Thread `me` exits (under the lock, `wait::thread_exit`): a fetch it died in ends, its
/// removers run again; the fetch's packets are lost with the thread. Returns the server handle
/// to close (the port's last reference was the fetch's), or 0. The caller runs `fetch_ended`.
pub fn thread_exit(g: &Guard, me: u32, wakes: &mut Wakes) -> u64 {
    // k9g stage A (E4): the slots it reserved for a fetch or a data packet
    unreserve(g, me);
    // k9l: a record it committed (before the hold: the commit is inside it)
    commit_exit(g, me);
    // k9i: a ring it held against the server's claims (still mapped: the role's reference)
    let held = core::mem::replace(&mut g.t(me).held, 0);
    if held != 0 {
        // SAFETY: the ring this thread held, mapped while its role's port reference lasts.
        unsafe { super::cring::unhold(held as usize) };
    }
    let f = core::mem::replace(&mut g.t(me).fetching, 0);
    if f == 0 || g.o(f - 1).fetcher != me + 1 {
        return 0;
    }
    fetch_done(g, f - 1, wakes)
}

/// Tests: a fetched packet with this key (not 0) finds the packet slots full.
#[cfg(test)]
pub static TEST_FULL_KEY: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
fn test_full(key: u64) -> bool {
    let k = TEST_FULL_KEY.load(Ordering::Relaxed);
    k != 0 && k == key
}
#[cfg(not(test))]
#[inline(always)]
fn test_full(_key: u64) -> bool {
    false
}

/// Tests: a fetch begun by the calling thread that never ends (the thread dies inside it).
#[cfg(test)]
pub fn test_begin_fetch(h: u64) -> bool {
    let me = current();
    let Ok((g, oi)) = checked(h, |k| k == K_IOCP, 0) else {
        return false;
    };
    let o = g.o(oi);
    if o.fetcher != 0 || o.feed == 0 {
        return false;
    }
    o.fetcher = me + 1;
    o.refs += 1;
    g.t(me).fetching = oi + 1;
    true
}

/// The end of a fetch: removers that waited without the feed while it ran run again, with it.
/// Drops the fetch's reference (the server handle to close, as `Guard::unref`).
fn fetch_done(g: &Guard, oi: u32, wakes: &mut Wakes) -> u64 {
    let tb = g.o(oi).fetcher;
    if tb != 0 {
        g.t(tb - 1).fetching = 0;
    }
    g.o(oi).fetcher = 0;
    while let Some(tbi) = wait::find_waiter(g, oi, |t| t.rm && t.nofeed) {
        g.t(tbi).nofeed = false;
        wait::grant(g, tbi, FEED_RETRY, wakes);
    }
    g.unref(oi)
}

/// Counters: posted here, removed here, removals that waited.
pub fn stats() -> [u64; 3] {
    [
        STAT_POSTED.load(Ordering::Relaxed),
        STAT_REMOVED.load(Ordering::Relaxed),
        STAT_WAITED.load(Ordering::Relaxed),
    ]
}

/// K9e/k9f ring counters: packets taken from rings, ring sleeps, empty spill fetches, feeds
/// dropped for a ring that could not be turned off.
pub fn ring_stats() -> [u64; 4] {
    [
        STAT_RINGED.load(Ordering::Relaxed),
        STAT_RING_WAITS.load(Ordering::Relaxed),
        STAT_FETCH_EMPTY.load(Ordering::Relaxed),
        STAT_RING_DROPPED.load(Ordering::Relaxed),
    ]
}

/// Feed counters: feeds made, fetch requests, packets fetched.
pub fn feed_stats() -> [u64; 3] {
    [
        STAT_FEEDS.load(Ordering::Relaxed),
        STAT_FETCHES.load(Ordering::Relaxed),
        STAT_FED.load(Ordering::Relaxed),
    ]
}
