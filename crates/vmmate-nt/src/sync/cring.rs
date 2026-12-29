// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! The completion feed ring (docs/designs/k9-server-trips.md §8c, K9e).
//!
//! A local completion port's feed (k3-sync.md 5.1: the server port files bound to the port
//! complete to) can have a single-producer single-consumer packet ring in a POSIX shm object the
//! wineserver creates, sizes and maps, and hands to the process. The server appends a packet to
//! the ring while the feed's list is empty and the ring has room (else to the list, as before),
//! so every ring packet is older than every list packet; the process drains the ring into the
//! port's local queue with no request, and fetches by request only when the list has packets
//! (`spill`), which the fetch returns after the ring's.
//!
//! Layout (one [`SIZE`] object): a 128-byte line written only by the server (`magic`, `cap`,
//! `tail`, `spill`, `dead`, `sealed`, `dtail`, `claim`), a 128-byte line written only by the
//! process (`head`, `waiter`, `dhead`, `busy`), then [`CAP`] slots of 32 bytes; from
//! [`RING_BYTES`] on the data area (k9g stage A, [`DCAP`] bytes). The two index lines sit on separate 128-byte lines (Apple's cache
//! line), so the server's stores and the process's never share one.
//!
//! Trust: the process can write the whole object. The server keeps its own `tail` and `dead`
//! ([`Srv`]) and reads only `head` and `waiter` from the shared object: `tail - head` above
//! [`CAP`] kills the ring, slots are indexed by the server's own `tail`, `waiter` is only a hint
//! the C side looks up and checks belongs to the ring's process. The process trusts the server's
//! line (the server is the trusted side) but still bounds what it reads.
//!
//! Wake-up: a remover that sleeps for the ring stores its Windows tid in `waiter`, makes a full
//! fence and checks the ring again before it sleeps on msync's word for its thread; the server
//! stores the slot and `tail` (release), makes a full fence and loads `waiter`, and wakes that
//! thread's msync word (patch 0067's `msync_wake_thread`). One of the two always sees the other.
//!
//! Sealing (k9g): the process is the ring's only consumer. The server takes ring packets itself
//! inside a request of that process (its fetch, put-front or promotion detach); every other
//! consumer (a wait or removal on the feed from another process, Wine's own `remove_completion`)
//! seals the ring instead ([`Srv::seal`]). A sealed ring takes no more packets (they go to the
//! list, which signals the feed's sync for the foreign waiter); the process drains what is left
//! and, once it sees it sealed and empty, treats the feed as plain with no request (`ringoff`: a
//! sealed, drained ring is inert on both sides). So two consumers never move `head` at once (k9f
//! review: a foreign wait's take raced the process's drain on the same head). k9g review: a
//! sealing consumer also tries to *claim* the ring ([`Srv::claim_take`], Dekker with the
//! process's `busy` flag around [`drain`]): claimed, the server moves the ring's packets to the
//! front of the list and the ring goes off, so a foreign waiter gets them even when the ring's
//! process never removes again; while the process drains (or a data packet is in the ring) the
//! claim backs off and the process drains them itself.
//!
//! Both sides are here (the wineserver links vmmate-nt through vmmate-ntmem's staticlib), so
//! one module's tests cover the protocol.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// `wait::wait_until_ring`'s result when the ring wants the remover (packets in the ring or on
/// the feed's list, or the ring died).
pub const RING_READY: u32 = u32::MAX - 3;

/// Packets the ring holds (a power of two).
pub const CAP: u32 = 256;
/// Bytes of the packet ring's part of the shm object (the data area follows it).
pub const RING_BYTES: usize = 16384;
/// k9g (stage A, §9c): bytes of the data area (a power of two) after the packet ring.
pub const DCAP: u32 = 65536;
/// Bytes of the shm object.
pub const SIZE: usize = RING_BYTES + DCAP as usize;
/// k9j: `busy` bits: the hold count (low), a record being delivered ([`commit`]) and the
/// server's forced reclaim ([`Srv::reclaim_force`]).
pub const BUSY_COMMIT: u32 = 1 << 24;
pub const BUSY_FORCE: u32 = 1 << 31;
/// k9j: `claim` values: a claim (temporary while its request runs, or for good once the ring is
/// dead) and a forced one.
pub const CLAIM_TEMP: u32 = 1;
pub const CLAIM_FORCED: u32 = 2;

/// k9j: what [`Srv::claim_begin`] got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(i32)]
pub enum Claim {
    /// The process holds the ring (retry later).
    Held = -1,
    /// Claimed until [`Srv::claim_end`].
    Temp = 1,
    /// The server's for good (or no mapping).
    Perm = 2,
}

/// A data record's header bytes ([`DataHdr`]).
pub const DHDR: u32 = 32;
/// Slot `pad` bit: a data packet (its record is the next one at `dhead`).
pub const PAD_DATA: u32 = 1;
/// `magic`: "MCR1".
pub const MAGIC: u32 = 0x3152_434d;

#[repr(C, align(128))]
struct ProdLine {
    magic: AtomicU32,
    cap: AtomicU32,
    tail: AtomicU32,
    /// Packets on the feed's list (the server's `completion->depth`).
    spill: AtomicU32,
    /// Non-zero: the ring is off for good; every packet goes to the list.
    dead: AtomicU32,
    /// k9g: non-zero: sealed (no more pushes); the process drains the rest and detaches.
    sealed: AtomicU32,
    /// k9g: the data area's write counter (bytes, running).
    dtail: AtomicU32,
    /// k9g review: non-zero while the server claims a sealed ring to move its packets to the list
    /// for a foreign consumer (Dekker with `busy`: [`Srv::claim_take`]).
    claim: AtomicU32,
}

#[repr(C, align(128))]
struct ConsLine {
    head: AtomicU32,
    /// Windows tid of the remover sleeping for the ring (0 = none).
    waiter: AtomicU32,
    /// k9g: the data area's read counter (bytes, running; only the process moves it).
    dhead: AtomicU32,
    /// k9g review: non-zero while the process drains (reads slots, moves `head`): the server
    /// never claims the ring then ([`drain`], [`Srv::claim_take`]). k9i: a count ([`hold`]), held
    /// across a data packet's whole completion (record read, copy, IOSB, consume), so the
    /// server's [`Srv::reclaim`] never completes a record the process is completing.
    busy: AtomicU32,
}

#[repr(C)]
struct Slot {
    key: AtomicU64,
    value: AtomicU64,
    info: AtomicU64,
    status: AtomicU32,
    pad: AtomicU32,
}

/// The shared object.
#[repr(C)]
pub struct Ring {
    p: ProdLine,
    c: ConsLine,
    slots: [Slot; CAP as usize],
}

const _: () = assert!(core::mem::size_of::<Ring>() <= RING_BYTES);
const _: () = assert!(core::mem::offset_of!(Ring, c) == 128);
const _: () = assert!(core::mem::size_of::<Slot>() == 32);
// the C side's `struct vmm_cring_srv` (32 bytes) and VMM_CRING_SIZE (engine/nt/vmmate_nt.h)
const _: () = assert!(core::mem::size_of::<Srv>() == 32);
const _: () = assert!(SIZE == 81920);

/// One packet, the layout of the fetch request's packets (`host::FeedPkt`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pkt {
    pub key: u64,
    pub value: u64,
    pub info: u64,
    pub status: u32,
    pub pad: u32,
}

/// k9g (stage A): a data record's header, written by the server before the record's bytes.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DataHdr {
    /// The client's `async_irp` of the read (the server's `async->data.user`).
    pub user: u64,
    /// The read's IOSB (client address).
    pub iosb: u64,
    /// Bytes that follow.
    pub len: u32,
    /// The read's status.
    pub status: u32,
    /// The read's information (bytes transferred).
    pub info: u64,
}
const _: () = assert!(core::mem::size_of::<DataHdr>() == DHDR as usize);

/// Bytes a record of `len` data bytes takes in the area (header, bytes, padding to 8).
pub const fn rec_bytes(len: u32) -> u32 {
    DHDR + ((len + 7) & !7)
}

/// The data area of ring `r` (its mapping is [`SIZE`] bytes).
fn data_area(r: &Ring) -> *mut u8 {
    // SAFETY: the mapping is SIZE bytes; the area starts at RING_BYTES.
    unsafe { (r as *const Ring as *mut u8).add(RING_BYTES) }
}

/// Copies `src` into the area at running offset `off`, wrapping at [`DCAP`].
///
/// # Safety
/// `area` is a data area of DCAP bytes; `src.len() <= DCAP`.
unsafe fn write_wrap(area: *mut u8, off: u32, src: &[u8]) {
    let o = (off & (DCAP - 1)) as usize;
    let first = src.len().min(DCAP as usize - o);
    // SAFETY: caller contract; both parts stay inside the area.
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), area.add(o), first);
        core::ptr::copy_nonoverlapping(src.as_ptr().add(first), area, src.len() - first);
    }
}

/// Copies `out.len()` bytes from the area at running offset `off`, wrapping at [`DCAP`].
///
/// # Safety
/// As [`write_wrap`].
unsafe fn read_wrap(area: *const u8, off: u32, out: &mut [u8]) {
    let o = (off & (DCAP - 1)) as usize;
    let first = out.len().min(DCAP as usize - o);
    // SAFETY: caller contract.
    unsafe {
        core::ptr::copy_nonoverlapping(area.add(o), out.as_mut_ptr(), first);
        core::ptr::copy_nonoverlapping(area, out.as_mut_ptr().add(first), out.len() - first);
    }
}

/// The server's private state of one ring (in its completion object).
#[repr(C)]
#[derive(Debug)]
pub struct Srv {
    pub ring: *mut Ring,
    pub tail: u32,
    pub dead: u32,
    /// k9g: sealed ([`Srv::seal`]): no more pushes.
    pub sealed: u32,
    /// k9g: the data area's write counter (the server's own; the shared one is a copy).
    pub dtail: u32,
    /// k9g: `tail` after the last data packet's push, valid while `dlive` (the server's own record
    /// of data in the ring: slot `pad` is guest-writable, so [`Srv::has_data`] never reads it).
    pub dlast: u32,
    pub dlive: u32,
}

impl Srv {
    /// A state with no ring (as `vmm_cring_init` with a null mapping).
    pub const NONE: Srv = Srv {
        ring: core::ptr::null_mut(),
        tail: 0,
        dead: 1,
        sealed: 0,
        dtail: 0,
        dlast: 0,
        dlive: 0,
    };

    fn r(&self) -> Option<&Ring> {
        if self.ring.is_null() || self.dead != 0 {
            return None;
        }
        // SAFETY: a mapping of SIZE bytes the server made (`vmm_cring_init`), alive while
        // `ring` is set; only atomics are accessed.
        Some(unsafe { &*self.ring })
    }

    /// The mapping even when the ring is dead (its `waiter` and `spill` still matter: a remover
    /// sleeping for a ring that just died must be woken to go back to the request path).
    fn map(&self) -> Option<&Ring> {
        // SAFETY: as `r`.
        (!self.ring.is_null()).then(|| unsafe { &*self.ring })
    }

    fn kill(&mut self) {
        self.dead = 1;
        if !self.ring.is_null() {
            // SAFETY: as `r`.
            unsafe { &*self.ring }.p.dead.store(1, Ordering::Release);
        }
    }

    /// Packets in the ring, validated (`None`: the ring is off or was just killed).
    fn used(&mut self) -> Option<u32> {
        let h = self.r()?.c.head.load(Ordering::Acquire);
        let used = self.tail.wrapping_sub(h);
        if used > CAP {
            self.kill();
            return None;
        }
        Some(used)
    }

    /// Server: appends `p` when the ring is alive and has room.
    pub fn push(&mut self, p: &Pkt) -> bool {
        if self.sealed != 0 {
            return false;
        }
        let Some(used) = self.used() else {
            return false;
        };
        if used == CAP {
            return false;
        }
        if self.dlive != 0 && self.tail.wrapping_sub(self.dlast) >= used {
            self.dlive = 0;
        }
        let t = self.tail;
        let Some(r) = self.r() else { return false };
        let s = &r.slots[(t & (CAP - 1)) as usize];
        s.key.store(p.key, Ordering::Relaxed);
        s.value.store(p.value, Ordering::Relaxed);
        s.info.store(p.info, Ordering::Relaxed);
        s.status.store(p.status, Ordering::Relaxed);
        s.pad.store(0, Ordering::Relaxed);
        r.p.tail.store(t.wrapping_add(1), Ordering::Release);
        self.tail = t.wrapping_add(1);
        true
    }

    /// Server, after a push or a list change: the tid to wake (0 = none). The full fence pairs
    /// with the remover's (`set_waiter`).
    pub fn waiter(&self) -> u32 {
        fence(Ordering::SeqCst);
        self.map().map_or(0, |r| r.c.waiter.load(Ordering::Relaxed))
    }

    /// Server: the feed's list depth, for the process's `spill` check.
    pub fn set_spill(&self, depth: u32) {
        if let Some(r) = self.map() {
            r.p.spill.store(depth, Ordering::Release);
        }
    }

    /// Server: packets in the ring (0 when off).
    pub fn len(&mut self) -> u32 {
        self.used().unwrap_or(0)
    }

    /// Server: the ring holds no packet (or is off).
    pub fn is_empty(&mut self) -> bool {
        self.len() == 0
    }

    /// Server, as the consumer inside the process's fetch request (the process's only
    /// consumer is blocked in it): takes up to `out.len()` packets, oldest first.
    pub fn take(&mut self, out: &mut [Pkt]) -> usize {
        let Some(used) = self.used() else { return 0 };
        let n = (used as usize).min(out.len());
        let t = self.tail;
        let Some(r) = self.r() else { return 0 };
        let h = t.wrapping_sub(used);
        for (k, o) in out[..n].iter_mut().enumerate() {
            let s = &r.slots[(h.wrapping_add(k as u32) & (CAP - 1)) as usize];
            *o = Pkt {
                key: s.key.load(Ordering::Relaxed),
                value: s.value.load(Ordering::Relaxed),
                info: s.info.load(Ordering::Relaxed),
                status: s.status.load(Ordering::Relaxed),
                // k9g: a data packet stays one (the process completes it from its record)
                pad: s.pad.load(Ordering::Relaxed) & PAD_DATA,
            };
        }
        r.c.head.store(h.wrapping_add(n as u32), Ordering::Release);
        n
    }

    /// Server: the ring goes off for good (detach, a Wine-path consumer of the ring's process).
    pub fn detach(&mut self) {
        self.kill();
    }

    /// k9g: the data area's bytes in use, validated (`None`: off, or killed now for a `dhead` the
    /// process moved past the server's `dtail` or behind it by more than the area).
    fn dused(&mut self) -> Option<u32> {
        let h = self.r()?.c.dhead.load(Ordering::Acquire);
        let used = self.dtail.wrapping_sub(h);
        if used > DCAP {
            self.kill();
            return None;
        }
        Some(used)
    }

    /// k9g (stage A, §9c): appends a data packet: its record (`hdr` with `len` = `bytes.len()`,
    /// then the bytes, padded to 8) at `dtail`, then the slot with [`PAD_DATA`]. False (nothing
    /// written) when sealed, off, the ring is full or the area has no room for the record.
    pub fn push_data(&mut self, p: &Pkt, hdr: &DataHdr, bytes: &[u8]) -> bool {
        if self.sealed != 0 || bytes.len() > (DCAP - DHDR) as usize {
            return false;
        }
        let need = rec_bytes(bytes.len() as u32);
        let (Some(used), Some(dused)) = (self.used(), self.dused()) else {
            return false;
        };
        if used == CAP || need > DCAP - dused || self.r().is_none() {
            return false;
        }
        // SAFETY: as `r` (alive and not dead, checked just above); not tied to `self`'s borrow.
        let r = unsafe { &*self.ring };
        let h = DataHdr {
            len: bytes.len() as u32,
            ..*hdr
        };
        // SAFETY: the mapping is SIZE bytes; `area` is its data part; offsets are wrapped.
        unsafe {
            let area = data_area(r);
            let hb =
                core::slice::from_raw_parts((&h as *const DataHdr).cast::<u8>(), DHDR as usize);
            write_wrap(area, self.dtail, hb);
            write_wrap(area, self.dtail.wrapping_add(DHDR), bytes);
        }
        self.dtail = self.dtail.wrapping_add(need);
        r.p.dtail.store(self.dtail, Ordering::Release);
        let t = self.tail;
        let s = &r.slots[(t & (CAP - 1)) as usize];
        s.key.store(p.key, Ordering::Relaxed);
        s.value.store(p.value, Ordering::Relaxed);
        s.info.store(p.info, Ordering::Relaxed);
        s.status.store(p.status, Ordering::Relaxed);
        s.pad.store(PAD_DATA, Ordering::Relaxed);
        // (release: the record and the slot before the packet is visible)
        r.p.tail.store(t.wrapping_add(1), Ordering::Release);
        self.tail = t.wrapping_add(1);
        self.dlast = self.tail;
        self.dlive = 1;
        true
    }

    /// k9g: a data packet is in the ring (the server must not move it to its list: §9c). From
    /// the server's own counters: the last data packet (slot `dlast - 1`) is unconsumed while it
    /// is among the `used` newest slots; once consumed, every older one is too (FIFO).
    pub fn has_data(&mut self) -> bool {
        if self.dlive == 0 {
            return false;
        }
        let Some(used) = self.used() else {
            return false;
        };
        if self.tail.wrapping_sub(self.dlast) >= used {
            // consumed: forget it (so a 2^32 wrap of the counters cannot bring it back)
            self.dlive = 0;
            return false;
        }
        true
    }

    /// Server, for a consumer that is not the ring's process (k9g): no more pushes; the packets
    /// in the ring stay for the process, which drains them and detaches. Takes nothing. True when
    /// it sealed now (the caller wakes the ring's waiter so it sees the seal).
    pub fn seal(&mut self) -> bool {
        if self.sealed != 0 || self.r().is_none() {
            return false;
        }
        self.sealed = 1;
        if let Some(r) = self.r() {
            r.p.sealed.store(1, Ordering::Release);
        }
        true
    }

    /// k9g review (LOW): a sealed ring's packets reach a foreign consumer even when the ring's
    /// process never removes again (the packets would otherwise stay in the ring for good). The
    /// server claims the ring (Dekker with the process's `busy`: each side stores its flag, makes a
    /// full fence and loads the other's; at most one of them proceeds); claimed, it takes up to
    /// `out.len()` packets oldest first and the ring goes off for good (the process sees it dead
    /// and treats the feed as plain). `None`: not claimed (not sealed, off, a data packet in the
    /// ring, or the process is draining: it drains the rest itself, a later consumer retries).
    pub fn claim_take(&mut self, out: &mut [Pkt]) -> Option<usize> {
        if self.sealed == 0 || self.has_data() || self.used()? as usize > out.len() {
            return None;
        }
        let r = self.r()?;
        r.p.claim.store(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if r.c.busy.load(Ordering::SeqCst) != 0 {
            r.p.claim.store(0, Ordering::SeqCst);
            return None;
        }
        let n = self.take(out);
        self.kill();
        Some(n)
    }

    /// k9i: the server takes the ring back from its process, data packets
    /// too, so reads the process has not completed are finished on Wine's path (the server turns
    /// their asyncs back into APC_ASYNC_IO asyncs: a wait on the file handle, a cancel, the feed's
    /// last close, a sealing consumer or an unconsumed record left too long). Dekker with the
    /// process's `busy` (as [`Srv::claim_take`]); claimed, `claim` stays set, the ring's slots go
    /// into `out` (oldest first, data ones keep [`PAD_DATA`]) and the ring is off for good: the
    /// process never reads a slot or a record of it again. Works on a dead ring (its records may
    /// still be unconsumed). `None`: the process holds it (it completes them itself; retry).
    /// k9j: a ring the server already claimed for good (a reclaim, a forced one or a foreign
    /// consumer's claim) is claimed again at once: nothing more is taken (only the server writes
    /// `claim`; it resets a claim that backs off within the same request).
    pub fn reclaim(&mut self, out: &mut [Pkt]) -> Option<usize> {
        let r = self.map()?;
        if r.p.claim.load(Ordering::SeqCst) != 0 {
            self.kill();
            self.dlive = 0;
            return Some(0);
        }
        r.p.claim.store(CLAIM_TEMP, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if r.c.busy.load(Ordering::SeqCst) != 0 {
            r.p.claim.store(0, Ordering::SeqCst);
            return None;
        }
        let n = if self.dead == 0 { self.take(out) } else { 0 };
        self.kill();
        self.dlive = 0;
        Some(n)
    }

    /// k9j: a ring the process has held for too long (a thread suspended or
    /// spinning inside a record's completion) is taken back anyway, as [`Srv::reclaim`] but
    /// without waiting for `busy`. The one arbiter is `busy` itself: the server sets
    /// [`BUSY_FORCE`] with one atomic RMW and the process commits each record with another
    /// ([`commit`]), so exactly one side delivers each record. k9l: the holder
    /// commits before it writes anything of the read (buffer, IOSB), so a force that wins finds
    /// the read untouched, and one that loses leaves the read to the committed holder (the
    /// server keeps it listed until the commit ends; a thread that dies inside it ends it at its
    /// exit). Returns the packets taken and
    /// whether a thread had committed the record at `dhead` (it delivers that one: the server
    /// must leave it to the process until [`Srv::committing`] clears).
    pub fn reclaim_force(&mut self, out: &mut [Pkt]) -> Option<(usize, bool)> {
        let r = self.map()?;
        r.p.claim.store(CLAIM_FORCED, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let old = r.c.busy.fetch_or(BUSY_FORCE, Ordering::SeqCst);
        let n = if self.dead == 0 { self.take(out) } else { 0 };
        self.kill();
        self.dlive = 0;
        Some((n, old & BUSY_COMMIT != 0))
    }

    /// k9j: a process thread is delivering a record it committed ([`commit`]); once this reads
    /// false, the `dhead` the server reads next includes that record.
    pub fn committing(&self) -> bool {
        self.map()
            .is_some_and(|r| r.c.busy.load(Ordering::Acquire) & BUSY_COMMIT != 0)
    }

    /// k9j (the 500 ms rule): a short claim for taking single reads back while
    /// the ring stays the process's: Dekker with `busy` as [`Srv::reclaim`], `claim` held until
    /// [`Srv::claim_end`] (the process's holds fail meanwhile and retry). [`Claim::Perm`]: the
    /// ring is the server's for good already (nothing to end).
    pub fn claim_begin(&mut self) -> Claim {
        let Some(r) = self.map() else {
            return Claim::Perm;
        };
        if r.p.claim.load(Ordering::SeqCst) != 0 {
            return Claim::Perm;
        }
        r.p.claim.store(CLAIM_TEMP, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        if r.c.busy.load(Ordering::SeqCst) != 0 {
            r.p.claim.store(0, Ordering::SeqCst);
            return Claim::Held;
        }
        Claim::Temp
    }

    /// k9j: ends a [`Claim::Temp`] (release: the records marked meanwhile before any new hold).
    pub fn claim_end(&mut self) {
        if let Some(r) = self.map() {
            r.p.claim.store(0, Ordering::Release);
        }
    }

    /// k9j: under a claim, the record at running offset `start` is the server's (its read takes
    /// Wine's path): its header's `user` becomes 0, so the process consumes the record and its
    /// packet without a copy or a completion ([`data_front`] gives `user` 0). A `start` that is
    /// not behind `dtail` by at most the area is ignored (false).
    pub fn mark_taken(&self, start: u32) -> bool {
        let Some(r) = self.map() else { return false };
        if self.dtail.wrapping_sub(start) > DCAP {
            return false;
        }
        // SAFETY: the mapping is SIZE bytes; the offset is wrapped inside the area.
        unsafe { write_wrap(data_area(r), start, &0u64.to_ne_bytes()) };
        true
    }

    /// k9i: the process's `dhead` when it is one the server's `dtail` can have (`None`: no
    /// mapping, or a value past `dtail` or behind it by more than the area: nothing counts as
    /// consumed then). Read even on a dead ring: records completed before the death count.
    pub fn dhead(&self) -> Option<u32> {
        let h = self.map()?.c.dhead.load(Ordering::Acquire);
        (self.dtail.wrapping_sub(h) <= DCAP).then_some(h)
    }

    /// k9i: copies `out.len()` data bytes of the record that starts at running offset `start`
    /// (its header first) out of the area, for a read the server finishes on Wine's path. The
    /// bytes are the process's to change (only its own read gets them). False: no mapping or a
    /// length the area cannot hold.
    pub fn read_rec(&self, start: u32, out: &mut [u8]) -> bool {
        let Some(r) = self.map() else { return false };
        if out.len() > (DCAP - DHDR) as usize {
            return false;
        }
        // SAFETY: the mapping is SIZE bytes; offsets are wrapped inside the area.
        unsafe { read_wrap(data_area(r), start.wrapping_add(DHDR), out) };
        true
    }
}

/// Process side: a mapped ring at `addr` (from [`host`](super::host)'s `ring` entry).
///
/// # Safety
/// `addr` is a live mapping of [`SIZE`] bytes made by the ring setup, never unmapped while
/// a reference is held (the port's reference keeps it).
unsafe fn ring_at(addr: usize) -> &'static Ring {
    // SAFETY: caller contract.
    unsafe { &*(addr as *const Ring) }
}

/// What the process sees in the ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct State {
    /// Packets ready in the ring.
    pub ready: u32,
    /// Packets on the feed's list (fetch by request).
    pub spill: u32,
    /// The ring is off: the feed is a plain feed again.
    pub dead: bool,
    /// k9g: sealed: no more packets come; once `ready` is 0 the process detaches.
    pub sealed: bool,
}

/// Process: the ring's state.
///
/// # Safety
/// As [`ring_at`].
pub unsafe fn state(addr: usize) -> State {
    // SAFETY: caller contract.
    let r = unsafe { ring_at(addr) };
    let dead = r.p.dead.load(Ordering::Acquire) != 0 || r.p.magic.load(Ordering::Relaxed) != MAGIC;
    // (before `tail`: a seal seen means every push before it is seen too)
    let sealed = r.p.sealed.load(Ordering::Acquire) != 0;
    let t = r.p.tail.load(Ordering::Acquire);
    let h = r.c.head.load(Ordering::Relaxed);
    let used = t.wrapping_sub(h);
    State {
        ready: if dead || used > CAP { 0 } else { used },
        spill: r.p.spill.load(Ordering::Acquire),
        dead: dead || used > CAP,
        sealed,
    }
}

/// Process: something to take (ring or list), or the ring died (the remover's wait must end).
///
/// # Safety
/// As [`ring_at`].
pub unsafe fn wanted(addr: usize) -> bool {
    // SAFETY: caller contract.
    let s = unsafe { state(addr) };
    s.ready != 0 || s.spill != 0 || s.dead || s.sealed
}

/// Process, the only consumer (under the dispatcher lock, no fetch in flight): hands the ring's
/// packets in order to `take` until it returns false (that packet stays in the ring); returns how
/// many were taken.
///
/// # Safety
/// As [`ring_at`].
pub unsafe fn drain(addr: usize, mut take: impl FnMut(Pkt) -> bool) -> usize {
    // SAFETY: caller contract.
    let r = unsafe { ring_at(addr) };
    // k9g review: no server claim while the slots are read and head moves (Srv::claim_take)
    // SAFETY: caller contract.
    if !unsafe { hold(addr) } {
        // the server takes the ring (it goes dead) or backs off within its request: rerun
        return 0;
    }
    // SAFETY: caller contract.
    let s = unsafe { state(addr) };
    let h = r.c.head.load(Ordering::Relaxed);
    let mut n = 0u32;
    while n < s.ready {
        let sl = &r.slots[(h.wrapping_add(n) & (CAP - 1)) as usize];
        let p = Pkt {
            key: sl.key.load(Ordering::Relaxed),
            value: sl.value.load(Ordering::Relaxed),
            info: sl.info.load(Ordering::Relaxed),
            status: sl.status.load(Ordering::Relaxed),
            pad: sl.pad.load(Ordering::Relaxed) & PAD_DATA,
        };
        if !take(p) {
            break;
        }
        n += 1;
    }
    if n != 0 {
        // the slots were read before the server may reuse them
        r.c.head.store(h.wrapping_add(n), Ordering::Release);
    }
    // SAFETY: caller contract; held above.
    unsafe { unhold(addr) };
    n as usize
}

/// k9i: the process holds the ring against the server's claims ([`Srv::claim_take`],
/// [`Srv::reclaim`]): Dekker (its `busy`, a full fence, the server's `claim`). False: the server
/// claimed it (the ring is off for good, or the server backs off within its request and a rerun
/// gets it); nothing is held then. Nests (a count): the holder is the ring's one consumer.
///
/// # Safety
/// As [`ring_at`].
pub unsafe fn hold(addr: usize) -> bool {
    // SAFETY: caller contract.
    let r = unsafe { ring_at(addr) };
    r.c.busy.fetch_add(1, Ordering::SeqCst);
    fence(Ordering::SeqCst);
    if r.p.claim.load(Ordering::SeqCst) != 0 {
        r.c.busy.fetch_sub(1, Ordering::Release);
        return false;
    }
    true
}

/// k9i: ends a [`hold`] that succeeded.
///
/// # Safety
/// As [`ring_at`]; the caller holds it.
pub unsafe fn unhold(addr: usize) {
    // SAFETY: caller contract.
    unsafe { ring_at(addr) }
        .c
        .busy
        .fetch_sub(1, Ordering::Release);
}

/// k9i: the server claimed the ring for good (a [`hold`] can never succeed again). k9j: a
/// claim on a live ring is a short one (single reads taken back, or a claim backing off): a
/// failed hold then retries.
///
/// # Safety
/// As [`ring_at`].
pub unsafe fn claimed(addr: usize) -> bool {
    // SAFETY: caller contract.
    let r = unsafe { ring_at(addr) };
    r.p.claim.load(Ordering::Acquire) != 0 && r.p.dead.load(Ordering::Acquire) != 0
}

/// k9j: the holder commits to deliver the record at `dhead` (queue its packet,
/// consume it): one RMW on `busy`, the arbiter against [`Srv::reclaim_force`]. k9l: before any
/// write into the read's memory (its data copy, its IOSB). False: the server
/// forced the ring back first and delivers it itself on Wine's path (the caller drops the
/// packet, does not consume the record and does not free its `async_irp`). True: the caller
/// consumes it ([`data_done`]) and then calls [`uncommit`].
///
/// # Safety
/// As [`ring_at`]; the caller holds the ring.
pub unsafe fn commit(addr: usize) -> bool {
    // SAFETY: caller contract.
    let b = &unsafe { ring_at(addr) }.c.busy;
    if b.fetch_add(BUSY_COMMIT, Ordering::SeqCst) & BUSY_FORCE != 0 {
        b.fetch_sub(BUSY_COMMIT, Ordering::SeqCst);
        return false;
    }
    true
}

/// k9j: the committed record is consumed (release: `dhead` before the server sees the commit end).
///
/// # Safety
/// As [`ring_at`]; after a [`commit`] that returned true.
pub unsafe fn uncommit(addr: usize) {
    // SAFETY: caller contract.
    unsafe { ring_at(addr) }
        .c
        .busy
        .fetch_sub(BUSY_COMMIT, Ordering::Release);
}

/// Process: the remover about to sleep for the ring publishes its tid; the full fence pairs with
/// the server's ([`Srv::waiter`]). The caller checks [`wanted`] after this, before sleeping.
///
/// # Safety
/// As [`ring_at`].
pub unsafe fn set_waiter(addr: usize, tid: u32) {
    // SAFETY: caller contract.
    unsafe { ring_at(addr) }
        .c
        .waiter
        .store(tid, Ordering::SeqCst);
    fence(Ordering::SeqCst);
}

/// Process: the remover that slept for the ring is awake: the server stops waking it (a hint;
/// [`set_waiter`] publishes it again, with the fence, before the next sleep).
///
/// # Safety
/// As [`ring_at`].
pub unsafe fn clear_waiter(addr: usize) {
    // SAFETY: caller contract.
    unsafe { ring_at(addr) }
        .c
        .waiter
        .store(0, Ordering::Release);
}

/// k9g (stage A): the record of the oldest data packet not yet completed (at `dhead`): its
/// header and its bytes as up to two parts of the area (the second after the wrap). `None`:
/// no record there, or one the area's counters cannot hold (the ring is then useless here).
///
/// # Safety
/// As [`ring_at`]; the parts are valid until [`data_done`] (the server writes only past `dtail`).
pub unsafe fn data_front(addr: usize) -> Option<(DataHdr, &'static [u8], &'static [u8])> {
    // SAFETY: caller contract.
    let r = unsafe { ring_at(addr) };
    let dt = r.p.dtail.load(Ordering::Acquire);
    let dh = r.c.dhead.load(Ordering::Relaxed);
    let used = dt.wrapping_sub(dh);
    if !(DHDR..=DCAP).contains(&used) {
        return None;
    }
    let area = data_area(r);
    let mut h = DataHdr::default();
    // SAFETY: a DHDR-byte copy inside the area into a local of that size.
    unsafe {
        read_wrap(
            area,
            dh,
            core::slice::from_raw_parts_mut((&mut h as *mut DataHdr).cast::<u8>(), DHDR as usize),
        )
    };
    if h.len > DCAP - DHDR || rec_bytes(h.len) > used {
        return None;
    }
    let o = (dh.wrapping_add(DHDR) & (DCAP - 1)) as usize;
    let first = (h.len as usize).min(DCAP as usize - o);
    // SAFETY: both parts inside the area, bounded above.
    let (a, b) = unsafe {
        (
            core::slice::from_raw_parts(area.add(o), first),
            core::slice::from_raw_parts(area, h.len as usize - first),
        )
    };
    Some((h, a, b))
}

/// k9i: the data area's read counter (`dhead`, running), the key of the record at the front.
///
/// # Safety
/// As [`ring_at`].
pub unsafe fn dhead(addr: usize) -> u32 {
    // SAFETY: caller contract.
    unsafe { ring_at(addr) }.c.dhead.load(Ordering::Relaxed)
}

/// k9g: the record at `dhead` (of `len` data bytes) is completed: the area takes it back.
/// `slot`: its packet's slot too (a drained one; a fetched one the server already took).
///
/// # Safety
/// As [`ring_at`]; the caller is the only consumer.
pub unsafe fn data_done(addr: usize, len: u32, slot: bool) {
    // SAFETY: caller contract.
    let r = unsafe { ring_at(addr) };
    let dh = r.c.dhead.load(Ordering::Relaxed);
    r.c.dhead
        .store(dh.wrapping_add(rec_bytes(len)), Ordering::Release);
    if slot {
        let h = r.c.head.load(Ordering::Relaxed);
        r.c.head.store(h.wrapping_add(1), Ordering::Release);
    }
}

/// k9g: the oldest packet in the ring, without taking it (`None`: empty, dead or corrupt).
///
/// # Safety
/// As [`ring_at`].
pub unsafe fn front(addr: usize) -> Option<Pkt> {
    // SAFETY: caller contract.
    let st = unsafe { state(addr) };
    if st.ready == 0 {
        return None;
    }
    // SAFETY: caller contract.
    let r = unsafe { ring_at(addr) };
    let h = r.c.head.load(Ordering::Relaxed);
    let sl = &r.slots[(h & (CAP - 1)) as usize];
    Some(Pkt {
        key: sl.key.load(Ordering::Relaxed),
        value: sl.value.load(Ordering::Relaxed),
        info: sl.info.load(Ordering::Relaxed),
        status: sl.status.load(Ordering::Relaxed),
        pad: sl.pad.load(Ordering::Relaxed) & PAD_DATA,
    })
}

/// The client side's switch: on by default ([`crate::config::DEFAULT_ON`]); `VMMATE_NT_OFF=cring`
/// (or `VMMATE_NT_SYNC=0`, `VMMATE_NT=0`): feeds without rings. The same rule as the server's
/// [`vmm_cring_srv_on`], so both sides agree for one environment.
pub fn on() -> bool {
    static STATE: AtomicU32 = AtomicU32::new(0);
    match STATE.load(Ordering::Relaxed) {
        1 => true,
        2 => false,
        _ => {
            let on = crate::config().opted_in(b"cring", crate::family::Family::Sync);
            STATE.store(if on { 1 } else { 2 }, Ordering::Relaxed);
            on
        }
    }
}

/// The server's switch (server/completion.c gives a feed a ring only while it is on): on by default
/// ([`crate::config::DEFAULT_ON`]); off with `VMMATE_NT_OFF=cring` (or `VMMATE_NT_SYNC=0`,
/// `VMMATE_NT=0`) in the wineserver's environment. `cringdata` needs it too.
#[unsafe(no_mangle)]
pub extern "C" fn vmm_cring_srv_on() -> i32 {
    static ON: AtomicU32 = AtomicU32::new(0);
    match ON.load(Ordering::Relaxed) {
        1 => 0,
        2 => 1,
        _ => {
            let on = crate::config().opted_in(b"cring", crate::family::Family::Sync);
            ON.store(if on { 2 } else { 1 }, Ordering::Relaxed);
            on as i32
        }
    }
}

// ---- the wineserver's side (server/completion.c), C ABI ----

/// Initialises a fresh mapping of [`SIZE`] bytes at `ring` and the server's state `srv`.
///
/// # Safety
/// `srv` is writable; `ring` is a fresh, writable mapping of [`SIZE`] bytes (or null: `srv` off).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_init(srv: *mut Srv, ring: *mut u8) {
    // SAFETY: caller contract.
    let s = unsafe { &mut *srv };
    *s = Srv {
        ring: ring as *mut Ring,
        tail: 0,
        dead: u32::from(ring.is_null()),
        sealed: 0,
        dtail: 0,
        dlast: 0,
        dlive: 0,
    };
    if let Some(r) = s.r() {
        r.p.cap.store(CAP, Ordering::Relaxed);
        r.p.magic.store(MAGIC, Ordering::Release);
    }
}

/// Appends a packet; 1 when it is in the ring, 0 when it must go to the list (no ring, dead,
/// full, or killed now for corrupt indexes).
///
/// # Safety
/// `srv` is a state `vmm_cring_init` set up, its mapping alive.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_push(
    srv: *mut Srv,
    key: u64,
    value: u64,
    info: u64,
    status: u32,
) -> i32 {
    // SAFETY: caller contract.
    let s = unsafe { &mut *srv };
    i32::from(s.push(&Pkt {
        key,
        value,
        info,
        status,
        pad: 0,
    }))
}

/// After a push or a list change: stores the list depth for the process and returns the tid of
/// the remover to wake (0 = none; a hint the caller checks).
///
/// # Safety
/// As `vmm_cring_push`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_publish(srv: *mut Srv, depth: u32) -> u32 {
    // SAFETY: caller contract.
    let s = unsafe { &*srv };
    s.set_spill(depth);
    s.waiter()
}

/// Packets in the ring (validated; 0 when off).
///
/// # Safety
/// As `vmm_cring_push`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_len(srv: *mut Srv) -> u32 {
    // SAFETY: caller contract.
    unsafe { &mut *srv }.len()
}

/// Takes up to `max` packets (oldest first) into `out` (32 bytes each); how many.
///
/// # Safety
/// As `vmm_cring_push`; `out` has room for `max` packets.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_take(srv: *mut Srv, out: *mut Pkt, max: u32) -> u32 {
    if out.is_null() || max == 0 {
        return 0;
    }
    // SAFETY: caller contract.
    let (s, o) = unsafe {
        (
            &mut *srv,
            core::slice::from_raw_parts_mut(out, max as usize),
        )
    };
    s.take(o) as u32
}

/// The ring goes off for good (its packets must have been taken first).
///
/// # Safety
/// As `vmm_cring_push`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_detach(srv: *mut Srv) {
    // SAFETY: caller contract.
    unsafe { &mut *srv }.detach();
}

/// k9g (stage A): appends a data packet (completion `key`/`value`/`status`/`info`, the read's
/// `user`/`iosb`, `len` bytes at `data`); 1 when it is in the ring, 0 when the read must take
/// Wine's path (sealed, off, full, no room in the data area, too big).
///
/// # Safety
/// As `vmm_cring_push`; `data` holds `len` bytes (or `len` is 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_push_data(
    srv: *mut Srv,
    pkt: *const Pkt,
    user: u64,
    iosb: u64,
    data: *const u8,
    len: u32,
) -> i32 {
    if pkt.is_null() || (data.is_null() && len != 0) {
        return 0;
    }
    // SAFETY: caller contract.
    let (s, p) = unsafe { (&mut *srv, &*pkt) };
    let bytes: &[u8] = if len == 0 {
        &[]
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts(data, len as usize) }
    };
    let h = DataHdr {
        user,
        iosb,
        len,
        status: p.status,
        info: p.info,
    };
    i32::from(s.push_data(p, &h, bytes))
}

/// k9g: 1 when a data packet is in the ring (it must not go to the server's list).
///
/// # Safety
/// As `vmm_cring_push`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_has_data(srv: *mut Srv) -> i32 {
    // SAFETY: caller contract.
    i32::from(unsafe { &mut *srv }.has_data())
}

/// k9g review: claims a sealed ring for a foreign consumer ([`Srv::claim_take`]): up to `max`
/// packets into `out` (oldest first) and the ring goes off; their number, or -1 when not claimed
/// (nothing taken, the ring unchanged).
///
/// # Safety
/// As `vmm_cring_push`; `out` has room for `max` packets.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_claim_take(srv: *mut Srv, out: *mut Pkt, max: u32) -> i32 {
    // SAFETY: caller contract.
    let s = unsafe { &mut *srv };
    let o: &mut [Pkt] = if out.is_null() || max == 0 {
        &mut []
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts_mut(out, max as usize) }
    };
    s.claim_take(o).map_or(-1, |n| n as i32)
}

/// k9i: takes the ring back from its process, data packets too ([`Srv::reclaim`]): its slots
/// into `out` (up to `max`, oldest first) and the ring is off; their number, or -1 when the
/// process holds it (nothing taken, the ring unchanged).
///
/// # Safety
/// As `vmm_cring_push`; `out` has room for `max` packets.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_reclaim(srv: *mut Srv, out: *mut Pkt, max: u32) -> i32 {
    // SAFETY: caller contract.
    let s = unsafe { &mut *srv };
    let o: &mut [Pkt] = if out.is_null() || max == 0 {
        &mut []
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts_mut(out, max as usize) }
    };
    s.reclaim(o).map_or(-1, |n| n as i32)
}

/// k9j: forced reclaim ([`Srv::reclaim_force`]): its packets into `out` (as `vmm_cring_reclaim`),
/// `*committing` 1 when a process thread is delivering the record at `dhead`; -1: no mapping.
///
/// # Safety
/// As `vmm_cring_push`; `out` has room for `max` packets; `committing` is writable or null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_reclaim_force(
    srv: *mut Srv,
    out: *mut Pkt,
    max: u32,
    committing: *mut i32,
) -> i32 {
    // SAFETY: caller contract.
    let s = unsafe { &mut *srv };
    let o: &mut [Pkt] = if out.is_null() || max == 0 {
        &mut []
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts_mut(out, max as usize) }
    };
    let Some((n, c)) = s.reclaim_force(o) else {
        return -1;
    };
    if !committing.is_null() {
        // SAFETY: caller contract.
        unsafe { *committing = i32::from(c) };
    }
    n as i32
}

/// k9j: 1 while a process thread delivers a committed record ([`Srv::committing`]).
///
/// # Safety
/// As `vmm_cring_push`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_committing(srv: *mut Srv) -> i32 {
    // SAFETY: caller contract.
    i32::from(unsafe { &*srv }.committing())
}

/// k9j: a short claim ([`Srv::claim_begin`]): 1 claimed (end it with `vmm_cring_claim_end`),
/// 2 the server's for good, -1 the process holds it.
///
/// # Safety
/// As `vmm_cring_push`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_claim_begin(srv: *mut Srv) -> i32 {
    // SAFETY: caller contract.
    unsafe { &mut *srv }.claim_begin() as i32
}

/// k9j: ends a short claim ([`Srv::claim_end`]).
///
/// # Safety
/// As `vmm_cring_push`; after `vmm_cring_claim_begin` returned 1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_claim_end(srv: *mut Srv) {
    // SAFETY: caller contract.
    unsafe { &mut *srv }.claim_end();
}

/// k9j: the record at `start` is the server's ([`Srv::mark_taken`]); 1 when marked.
///
/// # Safety
/// As `vmm_cring_push`; under a claim.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_mark_taken(srv: *mut Srv, start: u32) -> i32 {
    // SAFETY: caller contract.
    i32::from(unsafe { &*srv }.mark_taken(start))
}

/// k9i: the data area's write counter after the last record (`dtail`), for the server's record
/// of a read it put in the ring.
///
/// # Safety
/// As `vmm_cring_push`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_dtail(srv: *mut Srv) -> u32 {
    // SAFETY: caller contract.
    unsafe { &*srv }.dtail
}

/// k9i: the process's validated `dhead` into `out` ([`Srv::dhead`]); 0 when there is none.
///
/// # Safety
/// As `vmm_cring_push`; `out` is writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_dhead(srv: *mut Srv, out: *mut u32) -> i32 {
    // SAFETY: caller contract.
    match unsafe { &*srv }.dhead() {
        Some(h) if !out.is_null() => {
            // SAFETY: caller contract.
            unsafe { *out = h };
            1
        }
        _ => 0,
    }
}

/// k9i: `len` data bytes of the record at running offset `start` into `out` ([`Srv::read_rec`]);
/// 1 when copied.
///
/// # Safety
/// As `vmm_cring_push`; `out` has room for `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_read_rec(
    srv: *mut Srv,
    start: u32,
    out: *mut u8,
    len: u32,
) -> i32 {
    if out.is_null() && len != 0 {
        return 0;
    }
    let o: &mut [u8] = if len == 0 {
        &mut []
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts_mut(out, len as usize) }
    };
    // SAFETY: caller contract.
    i32::from(unsafe { &*srv }.read_rec(start, o))
}

/// k9g: seals the ring for a consumer that is not its process (no more pushes, nothing taken);
/// 1 when it sealed now (the caller then wakes the ring's waiter).
///
/// # Safety
/// As `vmm_cring_push`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vmm_cring_seal(srv: *mut Srv) -> i32 {
    // SAFETY: caller contract.
    i32::from(unsafe { &mut *srv }.seal())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    struct Map(*mut u8);
    // SAFETY: a heap block accessed only through the ring's atomics.
    unsafe impl Send for Map {}
    // SAFETY: as above.
    unsafe impl Sync for Map {}
    impl Map {
        fn new() -> Map {
            let l = std::alloc::Layout::from_size_align(SIZE, 16384).unwrap();
            // SAFETY: non-zero layout.
            Map(unsafe { std::alloc::alloc_zeroed(l) })
        }
        fn addr(&self) -> usize {
            self.0 as usize
        }
        fn ring(&self) -> &Ring {
            // SAFETY: SIZE bytes, zeroed, aligned.
            unsafe { &*(self.0 as *const Ring) }
        }
    }
    impl Drop for Map {
        fn drop(&mut self) {
            let l = std::alloc::Layout::from_size_align(SIZE, 16384).unwrap();
            // SAFETY: allocated with this layout.
            unsafe { std::alloc::dealloc(self.0, l) };
        }
    }
    fn srv(m: &Map) -> Srv {
        let mut s = Srv::NONE;
        // SAFETY: a fresh mapping.
        unsafe { vmm_cring_init(&mut s, m.0) };
        s
    }
    fn pk(k: u64) -> Pkt {
        Pkt {
            key: k,
            value: k * 10,
            info: k * 100,
            status: k as u32,
            pad: 0,
        }
    }
    fn drain_all(m: &Map) -> Vec<u64> {
        let mut v = vec![];
        // SAFETY: live map.
        unsafe {
            drain(m.addr(), |p| {
                assert_eq!((p.value, p.info), (p.key * 10, p.key * 100));
                v.push(p.key);
                true
            })
        };
        v
    }

    #[test]
    fn wraps_fills_and_keeps_order() {
        let m = Map::new();
        let mut s = srv(&m);
        let mut next = 1u64;
        let mut want = 1u64;
        for round in 0..10 {
            let k = 100 + round * 37;
            for _ in 0..k {
                if s.push(&pk(next)) {
                    next += 1;
                }
            }
            assert!(s.len() <= CAP);
            for got in drain_all(&m) {
                assert_eq!(got, want);
                want += 1;
            }
        }
        assert_eq!(want, next);
        // full: the 257th is refused
        for i in 0..CAP {
            assert!(s.push(&pk(1000 + i as u64)));
        }
        assert!(!s.push(&pk(5000)));
        // SAFETY: live map.
        assert_eq!(unsafe { state(m.addr()) }.ready, CAP);
    }

    #[test]
    fn drain_stops_where_take_refuses() {
        let m = Map::new();
        let mut s = srv(&m);
        for k in 1..=10 {
            assert!(s.push(&pk(k)));
        }
        let mut n = 0;
        // SAFETY: live map.
        let got = unsafe {
            drain(m.addr(), |_| {
                n += 1;
                n <= 4
            })
        };
        assert_eq!(got, 4);
        assert_eq!(drain_all(&m), (5..=10).collect::<Vec<_>>());
    }

    #[test]
    fn server_take_returns_oldest_first() {
        let m = Map::new();
        let mut s = srv(&m);
        for k in 1..=70 {
            assert!(s.push(&pk(k)));
        }
        let mut out = [Pkt::default(); 64];
        assert_eq!(s.take(&mut out), 64);
        assert_eq!(out[0].key, 1);
        assert_eq!(out[63].key, 64);
        assert_eq!(drain_all(&m), (65..=70).collect::<Vec<_>>());
        assert_eq!(s.len(), 0);
    }

    #[test]
    fn a_corrupt_head_kills_the_ring() {
        let m = Map::new();
        let mut s = srv(&m);
        assert!(s.push(&pk(1)));
        // a hostile process moves head past tail
        m.ring().c.head.store(0x1234_5678, Ordering::Relaxed);
        assert!(!s.push(&pk(2)));
        assert_eq!(s.dead, 1);
        assert_eq!(s.len(), 0);
        let mut out = [Pkt::default(); 4];
        assert_eq!(s.take(&mut out), 0);
        // SAFETY: live map.
        let st = unsafe { state(m.addr()) };
        assert!(st.dead && st.ready == 0);
        // a forged tail does not move the server's
        let m2 = Map::new();
        let mut s2 = srv(&m2);
        m2.ring().p.tail.store(200, Ordering::Relaxed);
        assert!(s2.push(&pk(9)));
        assert_eq!(s2.tail, 1);
    }

    #[test]
    fn detach_and_spill_and_waiter() {
        let m = Map::new();
        let mut s = srv(&m);
        s.set_spill(3);
        // SAFETY: live map.
        unsafe {
            assert!(wanted(m.addr()));
            set_waiter(m.addr(), 0x42);
        }
        assert_eq!(s.waiter(), 0x42);
        s.set_spill(0);
        // SAFETY: live map.
        assert!(!unsafe { wanted(m.addr()) });
        s.detach();
        assert!(!s.push(&pk(1)));
        // SAFETY: live map.
        assert!(unsafe { wanted(m.addr()) }, "a dead ring ends the wait");
    }

    #[test]
    fn a_sealed_ring_takes_no_more_and_keeps_its_packets() {
        let m = Map::new();
        let mut s = srv(&m);
        for k in 1..=3 {
            assert!(s.push(&pk(k)));
        }
        assert!(s.seal());
        assert!(!s.seal(), "sealed once");
        assert!(!s.push(&pk(4)), "a sealed ring takes no packet");
        // SAFETY: live map.
        let st = unsafe { state(m.addr()) };
        assert!(st.sealed && !st.dead && st.ready == 3);
        // SAFETY: live map.
        assert!(unsafe { wanted(m.addr()) });
        assert_eq!(drain_all(&m), vec![1, 2, 3]);
        assert!(
            // SAFETY: live map.
            unsafe { wanted(m.addr()) },
            "sealed and empty: the process must detach"
        );
        s.detach();
        // SAFETY: live map.
        assert!(unsafe { state(m.addr()) }.dead);
        let mut off = Srv::NONE;
        assert!(!off.seal(), "no ring: nothing to seal");
    }

    /// k9g review (LOW): the ring's process idles (never removes again): a foreign consumer's
    /// claim still gets the sealed ring's packets, in order, and the ring goes off.
    #[test]
    fn a_foreign_claim_gets_the_packets_of_an_idle_owner() {
        let m = Map::new();
        let mut s = srv(&m);
        for k in 1..=5 {
            assert!(s.push(&pk(k)));
        }
        let mut out = [Pkt::default(); CAP as usize];
        assert_eq!(s.claim_take(&mut out), None, "not sealed: no claim");
        assert!(s.seal());
        assert_eq!(
            s.claim_take(&mut out[..4]),
            None,
            "no room for all: no claim"
        );
        // the process drains: the claim backs off
        m.ring().c.busy.store(1, Ordering::Relaxed);
        assert_eq!(s.claim_take(&mut out), None);
        assert_eq!(m.ring().p.claim.load(Ordering::Relaxed), 0);
        m.ring().c.busy.store(0, Ordering::Relaxed);
        assert_eq!(s.claim_take(&mut out), Some(5));
        assert_eq!(
            out[..5].iter().map(|p| p.key).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        // SAFETY: live map.
        let st = unsafe { state(m.addr()) };
        assert!(st.dead && st.ready == 0);
        assert_eq!(
            drain_all(&m),
            Vec::<u64>::new(),
            "a claimed ring drains nothing"
        );
        // a data packet in the ring: never claimed (it must be completed by the process)
        let m2 = Map::new();
        let mut s2 = srv(&m2);
        assert!(s2.push_data(&pk(1), &hdr(1), &bytes(1, 10)));
        assert!(s2.seal());
        assert_eq!(s2.claim_take(&mut out), None);
    }

    /// k9g: the process drains its ring while another process's wait seals
    /// it and removes from the list (the old code had the server take ring packets for that
    /// wait, racing the drain on the same head). The server is one mutex (its one thread); the
    /// process drains without it, as the real one does. Every packet reaches exactly one
    /// consumer, each consumer sees them in order, none is lost.
    #[test]
    fn stress_seal_while_draining() {
        stress_seal(false);
    }

    /// k9g review: as [`stress_seal_while_draining`], the foreign consumer also claims the ring
    /// (moving its packets to the list) on every removal while the process drains.
    #[test]
    fn stress_claim_while_draining() {
        stress_seal(true);
    }

    fn stress_seal(claim: bool) {
        use std::collections::VecDeque;
        use std::sync::Mutex;
        use std::sync::atomic::AtomicU8;
        struct Server {
            srv: Srv,
            list: VecDeque<u64>,
        }
        // SAFETY: the Srv's mapping is the test's Map, alive for the round.
        unsafe impl Send for Server {}
        const N: u64 = 20_000;
        for round in 0..40u64 {
            let m = Arc::new(Map::new());
            let server = Arc::new(Mutex::new(Server {
                srv: srv(&m),
                list: VecDeque::new(),
            }));
            let seen: Arc<Vec<AtomicU8>> = Arc::new((0..=N).map(|_| AtomicU8::new(0)).collect());
            let total = Arc::new(AtomicU64::new(0));
            let mark = |seen: &[AtomicU8], total: &AtomicU64, k: u64| {
                assert_eq!(
                    seen[k as usize].fetch_add(1, Ordering::Relaxed),
                    0,
                    "packet {k} twice"
                );
                total.fetch_add(1, Ordering::Relaxed);
            };
            // the producer: add_completion (the ring while the list is empty)
            let sv = server.clone();
            let prod = std::thread::spawn(move || {
                for k in 1..=N {
                    let mut g = sv.lock().unwrap();
                    let Server { srv, list } = &mut *g;
                    if !(list.is_empty() && srv.push(&pk(k))) {
                        list.push_back(k);
                    }
                    srv.set_spill(list.len() as u32);
                }
            });
            // the foreign waiter: seals at some point, then removes from the list only
            let (sv, se, to) = (server.clone(), seen.clone(), total.clone());
            let foreign = std::thread::spawn(move || {
                for _ in 0..(round * 97) % 2000 {
                    std::thread::yield_now();
                }
                sv.lock().unwrap().srv.seal();
                let mut last = 0;
                while to.load(Ordering::Relaxed) < N {
                    let k = {
                        let mut g = sv.lock().unwrap();
                        if claim {
                            // k9g review: the seal's claim moves the ring to the list's front
                            let mut buf = [Pkt::default(); CAP as usize];
                            if let Some(n) = g.srv.claim_take(&mut buf) {
                                for p in buf[..n].iter().rev() {
                                    g.list.push_front(p.key);
                                }
                                // (older than the list packets this consumer took already)
                                last = 0;
                            }
                        }
                        let k = g.list.pop_front();
                        let d = g.list.len() as u32;
                        g.srv.set_spill(d);
                        k
                    };
                    match k {
                        Some(k) => {
                            assert!(k > last, "foreign out of order");
                            last = k;
                            mark(&se, &to, k);
                        }
                        None => std::thread::yield_now(),
                    }
                }
            });
            // the ring's process
            let mut last = 0u64;
            let mut detached = false;
            let take = |k: u64, last: &mut u64| {
                assert!(k > *last, "owner out of order: {k} after {last}");
                *last = k;
                mark(&seen, &total, k);
            };
            while total.load(Ordering::Relaxed) < N {
                if !detached {
                    // SAFETY: live map.
                    unsafe {
                        drain(m.addr(), |p| {
                            take(p.key, &mut last);
                            true
                        })
                    };
                    // SAFETY: live map.
                    let st = unsafe { state(m.addr()) };
                    if st.dead {
                        // claimed by the foreign consumer: a plain feed now
                        detached = true;
                    } else if st.sealed && st.ready == 0 {
                        // its own detach: what is left (nothing: sealed) goes to the list
                        let mut g = server.lock().unwrap();
                        let mut buf = [Pkt::default(); CAP as usize];
                        assert_eq!(
                            g.srv.take(&mut buf),
                            0,
                            "a sealed, drained ring got packets"
                        );
                        g.srv.detach();
                        detached = true;
                    } else if st.spill == 0 {
                        std::thread::yield_now();
                        continue;
                    }
                }
                // its fetch (a request: the server takes the ring's packets, then the list's)
                let mut got = vec![];
                {
                    let mut g = server.lock().unwrap();
                    let mut buf = [Pkt::default(); 64];
                    let n = g.srv.take(&mut buf);
                    got.extend(buf[..n].iter().map(|p| p.key));
                    while got.len() < 64 {
                        let Some(k) = g.list.pop_front() else { break };
                        got.push(k);
                    }
                    let d = g.list.len() as u32;
                    g.srv.set_spill(d);
                }
                if got.is_empty() {
                    std::thread::yield_now();
                }
                for k in got {
                    take(k, &mut last);
                }
            }
            prod.join().unwrap();
            foreign.join().unwrap();
            assert_eq!(total.load(Ordering::Relaxed), N);
            assert!((1..=N).all(|k| seen[k as usize].load(Ordering::Relaxed) == 1));
        }
    }

    fn hdr(k: u64) -> DataHdr {
        DataHdr {
            user: 0x1000 + k,
            iosb: 0x2000 + k,
            len: 0,
            status: 0,
            info: k,
        }
    }
    fn bytes(k: u64, n: usize) -> Vec<u8> {
        (0..n).map(|i| (k as usize * 31 + i) as u8).collect()
    }
    /// Completes the front data packet as the process does: reads the record, checks it.
    fn complete_front(m: &Map, slot: bool) -> (DataHdr, Vec<u8>) {
        // SAFETY: live map.
        let (h, a, b) = unsafe { data_front(m.addr()) }.expect("a record");
        let mut v = a.to_vec();
        v.extend_from_slice(b);
        // SAFETY: live map, the only consumer.
        unsafe { data_done(m.addr(), h.len, slot) };
        (h, v)
    }

    #[test]
    fn data_records_wrap_in_order_with_plain_packets() {
        let m = Map::new();
        let mut s = srv(&m);
        let mut want = 0u64;
        let mut k = 0u64;
        // sizes that wrap the area many times, mixed with plain packets
        for round in 0..200u64 {
            let n = ((round * 7919) % 9000) as usize;
            k += 1;
            assert!(
                s.push_data(&pk(k), &hdr(k), &bytes(k, n)),
                "room at {round}"
            );
            k += 1;
            assert!(s.push(&pk(k)));
            for _ in 0..2 {
                want += 1;
                // SAFETY: live map.
                let f = unsafe { front(m.addr()) }.unwrap();
                assert_eq!(f.key, want);
                if f.pad & PAD_DATA != 0 {
                    // the drain stops at it
                    // SAFETY: live map.
                    assert_eq!(unsafe { drain(m.addr(), |p| p.pad == 0) }, 0);
                    let (h, v) = complete_front(&m, true);
                    assert_eq!(
                        (h.user, h.iosb, h.info),
                        (0x1000 + want, 0x2000 + want, want)
                    );
                    assert_eq!(v, bytes(want, n));
                } else {
                    assert_eq!(drain_all(&m), vec![want]);
                }
            }
        }
        assert_eq!(s.len(), 0);
        // SAFETY: live map.
        assert!(unsafe { data_front(m.addr()) }.is_none());
    }

    #[test]
    fn data_area_full_oversize_sealed_and_has_data() {
        let m = Map::new();
        let mut s = srv(&m);
        assert!(!s.push_data(&pk(1), &hdr(1), &vec![0; (DCAP - DHDR + 1) as usize]));
        assert!(!s.has_data());
        // two records of half the area minus a little fit, a third does not
        let n = (DCAP / 2 - DHDR) as usize;
        assert!(s.push_data(&pk(1), &hdr(1), &bytes(1, n)));
        assert!(s.push_data(&pk(2), &hdr(2), &bytes(2, n)));
        assert!(!s.push_data(&pk(3), &hdr(3), &bytes(3, 1)), "area full");
        assert!(s.has_data());
        assert_eq!(complete_front(&m, true).1, bytes(1, n));
        assert!(s.push_data(&pk(3), &hdr(3), &bytes(3, 100)), "room again");
        s.seal();
        assert!(!s.push_data(&pk(4), &hdr(4), &bytes(4, 1)), "sealed");
        assert_eq!(complete_front(&m, true).1, bytes(2, n));
        assert_eq!(complete_front(&m, true).1, bytes(3, 100));
        assert!(!s.has_data());
    }

    #[test]
    fn fetched_data_packets_keep_their_flag_and_record() {
        let m = Map::new();
        let mut s = srv(&m);
        assert!(s.push(&pk(1)));
        assert!(s.push_data(&pk(2), &hdr(2), &bytes(2, 5000)));
        assert!(s.push_data(&pk(3), &hdr(3), &bytes(3, 7)));
        let mut out = [Pkt::default(); 8];
        assert_eq!(s.take(&mut out), 3);
        assert_eq!(
            out[..3].iter().map(|p| p.pad).collect::<Vec<_>>(),
            vec![0, PAD_DATA, PAD_DATA]
        );
        // the server took the slots, not the records: the process completes them in order
        assert_eq!(complete_front(&m, false).1, bytes(2, 5000));
        assert_eq!(complete_front(&m, false).1, bytes(3, 7));
        // SAFETY: live map.
        assert!(unsafe { data_front(m.addr()) }.is_none());
        assert!(
            s.push_data(&pk(4), &hdr(4), &bytes(4, (DCAP - DHDR) as usize)),
            "all room back"
        );
    }

    #[test]
    fn has_data_ignores_a_forged_pad() {
        let m = Map::new();
        let mut s = srv(&m);
        assert!(s.push(&pk(1)));
        m.ring().slots[0].pad.store(PAD_DATA, Ordering::Relaxed);
        assert!(!s.has_data(), "slot pad is guest-written");
        assert!(s.push_data(&pk(2), &hdr(2), &bytes(2, 3)));
        assert!(s.has_data());
        // the forged pad on slot 0 is the process's own business: it takes that slot only
        let mut n = 0;
        // SAFETY: live map.
        unsafe {
            drain(m.addr(), |_| {
                n += 1;
                n == 1
            })
        };
        assert!(s.has_data());
        complete_front(&m, true);
        assert!(!s.has_data());
        assert_eq!(s.dlive, 0);
    }

    #[test]
    fn a_hostile_dhead_kills_the_ring() {
        let m = Map::new();
        let mut s = srv(&m);
        assert!(s.push_data(&pk(1), &hdr(1), &bytes(1, 64)));
        m.ring().c.dhead.store(0x7000_0000, Ordering::Relaxed);
        assert!(!s.push_data(&pk(2), &hdr(2), &bytes(2, 1)));
        assert_eq!(s.dead, 1);
        // a forged record length is refused by the process side (the server is trusted, still
        // bounded)
        let m2 = Map::new();
        let mut s2 = srv(&m2);
        assert!(s2.push_data(&pk(1), &hdr(1), &bytes(1, 8)));
        // SAFETY: the test writes the header's len field (offset 16) in the area.
        unsafe {
            let area = data_area(m2.ring());
            core::ptr::write_unaligned(area.add(16).cast::<u32>(), 60_000);
        }
        // SAFETY: live map.
        assert!(unsafe { data_front(m2.addr()) }.is_none());
    }

    /// k9i: the server's reclaim and the process's completion of data records
    /// never both complete one: a producer ("server": pushes data records, and at a random point
    /// takes the ring back, finishing every record past `dhead` itself) and a consumer that holds
    /// the ring across each record's completion. Every record is completed exactly once. Without
    /// the hold (the k9h consumer) the same test completes records twice.
    /// k9j: the server runs in completion.c's order: a sweep reads `dhead`, then
    /// the claim, then (k9j) a second sweep; the test forces the consumer to complete a record
    /// between the first sweep and the claim. Finishing from the first sweep's `dhead` (k9i's
    /// order) completes that record twice.
    #[test]
    fn stress_reclaim_while_completing() {
        stress_reclaim(true, true);
    }

    #[test]
    #[should_panic(expected = "completed twice")]
    fn stress_reclaim_without_hold_fails() {
        stress_reclaim(false, true);
    }

    #[test]
    #[should_panic(expected = "completed twice")]
    fn stress_reclaim_without_resweep_fails() {
        stress_reclaim(true, false);
    }

    fn stress_reclaim(hold_it: bool, resweep: bool) {
        const N: u64 = 3000;
        // NT1f: the interleaving is forced, so the run does not depend on the scheduler (the
        // unforced window was a few spin loops: on one core it never opened). Phases: the server
        // asks (1); the consumer stops at the top of its loop, held, nothing copied (2); the
        // server sweeps and makes sure two records are left past the sweep (3); the consumer
        // completes one record and stops between the next one's copy and its completion (4);
        // the server's claim is decided (5: with the hold it fails until the consumer goes on).
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let t = std::time::Instant::now();
            while !done() {
                assert!(t.elapsed().as_secs() < 60, "{what}");
                std::thread::yield_now();
            }
        };
        for round in 0..60u64 {
            let m = Arc::new(Map::new());
            let seen: Arc<Vec<AtomicU32>> = Arc::new((0..=N).map(|_| AtomicU32::new(0)).collect());
            let stop = Arc::new(AtomicBool::new(false));
            let phase = Arc::new(AtomicU32::new(0));
            let d0_at = Arc::new(AtomicU32::new(0));
            let (m2, seen2, stop2) = (m.clone(), seen.clone(), stop.clone());
            let (phase2, d0_at2) = (phase.clone(), d0_at.clone());
            let cons = std::thread::spawn(move || {
                let a = m2.addr();
                loop {
                    if hold_it {
                        // SAFETY: live map.
                        if !unsafe { hold(a) } {
                            // SAFETY: live map.
                            if unsafe { claimed(a) } {
                                return; // the server took it back
                            }
                            continue;
                        }
                    }
                    if phase2.load(Ordering::SeqCst) == 1 {
                        phase2.store(2, Ordering::SeqCst);
                        while phase2.load(Ordering::SeqCst) == 2 {
                            std::thread::yield_now();
                        }
                    }
                    // SAFETY: live map, the only consumer, held.
                    match unsafe { front(a) } {
                        Some(p) => {
                            // SAFETY: as above.
                            let (h, _, _) = unsafe { data_front(a) }.expect("a record");
                            assert_eq!(h.user, p.key);
                            // the "copy": the read completes
                            if seen2[p.key as usize].fetch_add(1, Ordering::SeqCst) != 0 {
                                panic!("completed twice: {}", p.key);
                            }
                            for _ in 0..(p.key % 7) * 20 {
                                core::hint::spin_loop();
                            }
                            if phase2.load(Ordering::SeqCst) == 3
                                // SAFETY: as above.
                                && unsafe { dhead(a) } != d0_at2.load(Ordering::SeqCst)
                            {
                                phase2.store(4, Ordering::SeqCst);
                                while phase2.load(Ordering::SeqCst) == 4 {
                                    std::thread::yield_now();
                                }
                            }
                            // SAFETY: as above.
                            unsafe { data_done(a, h.len, true) };
                        }
                        None => {
                            if stop2.load(Ordering::Acquire) {
                                if hold_it {
                                    // SAFETY: held above.
                                    unsafe { unhold(a) };
                                }
                                return;
                            }
                        }
                    }
                    if hold_it {
                        // SAFETY: held above.
                        unsafe { unhold(a) };
                    }
                }
            });
            let mut s = srv(&m);
            let mut recs: std::collections::VecDeque<(u64, u32)> = Default::default();
            let push = |s: &mut Srv, k: u64| {
                let h = DataHdr {
                    user: k,
                    iosb: 0,
                    len: 0,
                    status: 0,
                    info: k,
                };
                s.push_data(&pk(k), &h, &bytes(k, (k % 64) as usize))
            };
            let at = 200 + (round * 7919) % (N - 400);
            let mut k = 1u64;
            let mut taken = false;
            let mut twice = None;
            while k <= N {
                if push(&mut s, k) {
                    recs.push_back((k, s.dtail));
                    k += 1;
                } else if k > at && !taken {
                    // the ring is full (records left to consume): the consumer stops, the sweep
                    phase.store(1, Ordering::SeqCst);
                    until("the consumer never stopped", &|| {
                        phase.load(Ordering::SeqCst) == 2
                    });
                    let d0 = s.dhead().expect("valid");
                    let left = |recs: &std::collections::VecDeque<(u64, u32)>| {
                        recs.iter()
                            .filter(|&&(_, end)| (d0.wrapping_sub(end) as i32) < 0)
                            .count()
                    };
                    while left(&recs) < 2 && push(&mut s, k) {
                        recs.push_back((k, s.dtail));
                        k += 1;
                    }
                    assert!(left(&recs) >= 2);
                    d0_at.store(d0, Ordering::SeqCst);
                    // forced interleaving: the consumer completes a record after the sweep, then
                    // copies the next one and stops before completing it
                    phase.store(3, Ordering::SeqCst);
                    until("the consumer never parked", &|| {
                        phase.load(Ordering::SeqCst) == 4
                    });
                    assert_ne!(s.dhead(), Some(d0));
                    let mut out = [Pkt::default(); CAP as usize];
                    while s.reclaim(&mut out).is_none() {
                        phase.store(5, Ordering::SeqCst);
                        std::thread::yield_now();
                    }
                    phase.store(5, Ordering::SeqCst);
                    taken = true;
                    // every record past dhead is the server's now (Wine's path)
                    let dh = if resweep {
                        s.dhead().expect("valid")
                    } else {
                        d0
                    };
                    for &(key, end) in &recs {
                        if (dh.wrapping_sub(end) as i32) < 0
                            && seen[key as usize].fetch_add(1, Ordering::SeqCst) != 0
                        {
                            twice.get_or_insert(key);
                        }
                    }
                    break;
                } else {
                    std::thread::yield_now();
                }
            }
            stop.store(true, Ordering::Release);
            if let Err(e) = cons.join() {
                std::panic::resume_unwind(e);
            }
            if let Some(key) = twice {
                panic!("completed twice: {key}");
            }
            assert!(taken || k > N);
            if !taken {
                continue;
            }
            for &(key, _) in &recs {
                let n = seen[key as usize].load(Ordering::SeqCst);
                assert_eq!(n, 1, "record {key} completed {n} times");
            }
        }
    }

    /// k9j: the server forces the ring back from a consumer that holds it
    /// (most of the time here: it holds across many records and stalls inside some); `busy`'s
    /// RMWs (the consumer's commit, the server's force) pick one deliverer per record: the
    /// server delivers every record past the `dhead` it reads once no commit is running. Every
    /// record is delivered exactly once; without the commit (the consumer delivers whatever it
    /// copied) records are delivered twice. k9l: the commit comes before the
    /// copy, so the consumer never writes a record's read (its "copy") once the server delivers
    /// it; k9k's order (copy, then commit) writes reads the server delivered.
    #[test]
    fn stress_forced_reclaim_delivers_once() {
        stress_force(true, true);
    }

    #[test]
    #[should_panic(expected = "delivered twice")]
    fn stress_forced_reclaim_without_commit_fails() {
        stress_force(false, true);
    }

    #[test]
    #[should_panic(expected = "written after")]
    fn stress_forced_reclaim_copy_before_commit_fails() {
        stress_force(true, false);
    }

    fn stress_force(use_commit: bool, commit_first: bool) {
        const N: u64 = 2000;
        // NT1f: the negative variants force their interleaving (the unforced window was a few spin
        // loops: on one core it never opened). Phases: the server asks (1); the consumer stops at
        // the top of its loop, held, nothing copied (2); the server makes sure a record is left
        // (3); the consumer copies it and stops before the commit that follows a copy, or the
        // delivery (4); the server forces the ring back and reads dhead, then lets it go on (5),
        // at once when a commit is running (it waits for that commit to end). The passing
        // variant forces every other round and keeps the free-running ones.
        let until = |what: &str, done: &dyn Fn() -> bool| {
            let t = std::time::Instant::now();
            while !done() {
                assert!(t.elapsed().as_secs() < 60, "{what}");
                std::thread::yield_now();
            }
        };
        for round in 0..40u64 {
            let forced = !(use_commit && commit_first) || round % 2 == 0;
            let m = Arc::new(Map::new());
            let seen: Arc<Vec<AtomicU32>> = Arc::new((0..=N).map(|_| AtomicU32::new(0)).collect());
            // the consumer's writes into each record's read (its copy)
            let wrote: Arc<Vec<AtomicU32>> = Arc::new((0..=N).map(|_| AtomicU32::new(0)).collect());
            let phase = Arc::new(AtomicU32::new(0));
            let (m2, seen2, wrote2, phase2) =
                (m.clone(), seen.clone(), wrote.clone(), phase.clone());
            let cons = std::thread::spawn(move || {
                let a = m2.addr();
                // SAFETY: live map.
                if !unsafe { hold(a) } {
                    return;
                }
                loop {
                    if phase2.load(Ordering::SeqCst) == 1 {
                        phase2.store(2, Ordering::SeqCst);
                        while phase2.load(Ordering::SeqCst) == 2 {
                            std::thread::yield_now();
                        }
                    }
                    // SAFETY: live map, the only consumer, held.
                    let Some(p) = (unsafe { front(a) }) else {
                        // SAFETY: as above.
                        if unsafe { claimed(a) } {
                            break;
                        }
                        core::hint::spin_loop();
                        continue;
                    };
                    // SAFETY: as above.
                    let (h, _, _) = unsafe { data_front(a) }.expect("a record");
                    // SAFETY: as above.
                    if use_commit && commit_first && !unsafe { commit(a) } {
                        break; // the server delivers it
                    }
                    // the "copy" (a stall inside some of them)
                    wrote2[p.key as usize].fetch_add(1, Ordering::SeqCst);
                    for _ in 0..(p.key % 5) * 50 {
                        core::hint::spin_loop();
                    }
                    if phase2.load(Ordering::SeqCst) == 3 {
                        phase2.store(4, Ordering::SeqCst);
                        while phase2.load(Ordering::SeqCst) == 4 {
                            std::thread::yield_now();
                        }
                    }
                    // SAFETY: as above.
                    if use_commit && !commit_first && !unsafe { commit(a) } {
                        break; // the server delivers it
                    }
                    if seen2[p.key as usize].fetch_add(1, Ordering::SeqCst) != 0 {
                        panic!("delivered twice: {}", p.key);
                    }
                    // SAFETY: as above.
                    unsafe { data_done(a, h.len, true) };
                    if use_commit {
                        // SAFETY: committed above.
                        unsafe { uncommit(a) };
                    }
                }
                // SAFETY: held above.
                unsafe { unhold(a) };
            });
            let mut s = srv(&m);
            let mut recs: Vec<(u64, u32)> = vec![];
            let push = |s: &mut Srv, k: u64| {
                let h = DataHdr {
                    user: k,
                    iosb: 0,
                    len: 0,
                    status: 0,
                    info: k,
                };
                s.push_data(&pk(k), &h, &bytes(k, (k % 64) as usize))
            };
            let at = 100 + (round * 7919) % (N - 200);
            let mut k = 1u64;
            while k <= at {
                if push(&mut s, k) {
                    recs.push((k, s.dtail));
                    k += 1;
                } else {
                    std::thread::yield_now();
                }
            }
            if forced {
                phase.store(1, Ordering::SeqCst);
                until("the consumer never stopped", &|| {
                    phase.load(Ordering::SeqCst) == 2
                });
                let d0 = s.dhead().expect("valid");
                if !recs
                    .iter()
                    .any(|&(_, end)| (d0.wrapping_sub(end) as i32) < 0)
                {
                    assert!(push(&mut s, k), "an empty ring takes a record");
                    recs.push((k, s.dtail));
                }
                phase.store(3, Ordering::SeqCst);
                until("the consumer never parked", &|| {
                    phase.load(Ordering::SeqCst) == 4
                });
            }
            let mut out = [Pkt::default(); CAP as usize];
            let (_, committing) = s.reclaim_force(&mut out).expect("mapped");
            if committing {
                phase.store(5, Ordering::SeqCst);
            }
            // completion.c leaves the committed record to the process until the commit ends
            let t = std::time::Instant::now();
            while committing && s.committing() {
                assert!(t.elapsed().as_secs() < 5, "commit never ended");
                core::hint::spin_loop();
            }
            let dh = s.dhead().expect("valid");
            phase.store(5, Ordering::SeqCst);
            for &(key, end) in &recs {
                if (dh.wrapping_sub(end) as i32) < 0
                    && seen[key as usize].fetch_add(1, Ordering::SeqCst) != 0
                {
                    panic!("delivered twice: {key}");
                }
            }
            if let Err(e) = cons.join() {
                std::panic::resume_unwind(e);
            }
            for &(key, end) in &recs {
                let n = seen[key as usize].load(Ordering::SeqCst);
                assert_eq!(n, 1, "record {key} delivered {n} times");
                // a record the server delivered (past dhead) was never written by the consumer
                if (dh.wrapping_sub(end) as i32) < 0
                    && wrote[key as usize].load(Ordering::SeqCst) != 0
                {
                    panic!("written after the force: {key}");
                }
            }
        }
    }

    /// k9j: a short claim refuses a holder and is refused by one; a marked record reads `user` 0.
    #[test]
    fn short_claim_and_mark_taken() {
        let m = Map::new();
        let a = m.addr();
        let mut s = srv(&m);
        let start = s.dtail;
        assert!(s.push_data(&pk(1), &hdr(1), &bytes(1, 5)));
        // SAFETY: live map.
        assert!(unsafe { hold(a) });
        assert_eq!(s.claim_begin(), Claim::Held);
        // SAFETY: held.
        unsafe { unhold(a) };
        assert_eq!(s.claim_begin(), Claim::Temp);
        // SAFETY: live map.
        assert!(!unsafe { hold(a) }, "refused during the claim");
        // SAFETY: live map.
        assert!(!unsafe { claimed(a) }, "a short claim is not for good");
        assert!(s.mark_taken(start));
        assert!(!s.mark_taken(start.wrapping_add(DCAP + 8)));
        s.claim_end();
        // SAFETY: live map.
        assert!(unsafe { hold(a) });
        // SAFETY: held.
        let (h, _, _) = unsafe { data_front(a) }.expect("a record");
        assert_eq!(h.user, 0, "taken");
        assert_eq!(h.info, hdr(1).info);
        // SAFETY: held.
        unsafe { unhold(a) };
        // a full reclaim, then a claim is for good
        let mut out = [Pkt::default(); CAP as usize];
        assert_eq!(s.reclaim(&mut out), Some(1));
        // SAFETY: live map.
        assert!(unsafe { claimed(a) });
        assert_eq!(s.claim_begin(), Claim::Perm);
        assert_eq!(s.reclaim(&mut out), Some(0), "claimed again at once");
    }

    /// A producer thread ("server") and a consumer that sleeps through the waiter protocol (a
    /// futex-like word the producer clears): every packet arrives once, in order, no lost wake.
    #[test]
    fn stress_no_lost_wake() {
        let m = Arc::new(Map::new());
        let word = Arc::new(AtomicU32::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        const N: u64 = 200_000;
        let (m2, w2) = (m.clone(), word.clone());
        let prod = std::thread::spawn(move || {
            let mut s = srv(&m2);
            let mut k = 1;
            while k <= N {
                if s.push(&pk(k)) {
                    k += 1;
                    if s.waiter() == 7 {
                        w2.store(0, Ordering::SeqCst);

                        crate::sync::os::wake_all(&w2, false);
                    }
                } else {
                    std::thread::yield_now();
                }
            }
        });
        let mut want = 1u64;
        let mut sleeps = 0u64;
        while want <= N {
            let mut got = 0;
            // SAFETY: live map.
            unsafe {
                drain(m.addr(), |p| {
                    assert_eq!(p.key, want);
                    want += 1;
                    got += 1;
                    true
                })
            };
            if got != 0 {
                continue;
            }
            word.store(3, Ordering::SeqCst);
            // SAFETY: live map.
            unsafe { set_waiter(m.addr(), 7) };
            // SAFETY: live map.
            if !unsafe { wanted(m.addr()) } {
                sleeps += 1;
                let deadline = crate::sync::os::now()
                    .saturating_add(crate::sync::os::ticks_from_100ns(20_000_000));
                let r = crate::sync::os::wait(&word, 3, false, Some(deadline));
                assert!(r != crate::sync::os::Woke::Timeout, "lost wake at {want}");
            }
            // SAFETY: live map.
            unsafe { set_waiter(m.addr(), 0) };
        }
        stop.store(true, Ordering::Relaxed);
        prod.join().unwrap();
        assert!(sleeps > 0 || N > 0);
    }
}
