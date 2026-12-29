// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! NPIPE (docs/designs/npipe-ring.md): the shared-memory ring of one connected byte-mode pipe.
//!
//! One object per connection, made by the wineserver at connect ([`srv_init`]) and mapped by
//! every process that holds a handle to either end. Two directions: [`TO_CLIENT`] (the server end
//! writes, the client end reads) and [`TO_SERVER`]. An end `e` ([`END_SERVER`], [`END_CLIENT`])
//! writes direction `e` and reads direction `1 - e`.
//!
//! **Layout** ([`size`] bytes): the header line (magic, version, capacity, state, options), then
//! per direction a producer line {`tail` word, `wlock`, `wwaiters`, `space_seq`} and a consumer
//! line {`head`, `rlock`, `rwaiters`, `data_seq`} (128-byte lines: Apple's cache line), then the
//! two data areas from [`PAGE`] on, [`Ring::cap`] bytes each (a power of two).
//!
//! **Producer.** A write holds the direction's `wlock` (the write ticket) for its whole length,
//! its sleeps and, after a demotion, its continuation through Wine, so several writers' data
//! never interleave (NPFS and Wine queue whole writes). It copies what fits after `tail` and
//! publishes the new tail with a compare-and-swap on the tail word, then returns once the unread
//! bytes up to its own last byte fit the reader's quota (Wine's `reselect_write_queue`).
//!
//! **Consumer.** Lock-free: a reader copies from `head` into its bounce buffer and publishes the
//! new head with a compare-and-swap; a failed CAS (another reader, or the demotion bit) discards
//! the copy. Peeks validate the same way without moving `head`.
//!
//! **Demotion** (one way, the server only, lock-free: [`srv_demote`]): bit 63 of the tail word
//! and of the head word is [`DEMOTED`]. The server sets [`S_DEMOTING`], freezes both words of each
//! direction (fetch_or), hands the unread bytes between the frozen indices to the caller (the C
//! glue queues them in Wine's pipe as the oldest data) and sets [`S_MOVED`]. A producer or consumer
//! whose CAS fails on the bit knows its step did not land and redoes it through Wine: no byte is
//! lost or seen twice, and the server never waits. Close ([`srv_end_closed`]) and
//! `FSCTL_PIPE_DISCONNECT` ([`srv_disconnect`]) only set state bits and wake.
//!
//! **Wake-ups** (eventcount): a sleeper reads the sequence word, announces itself in the waiter
//! count (SeqCst), checks again and sleeps on the sequence word (shared futex); the other side
//! publishes (SeqCst), fences, reads the count and, when non-zero, bumps the sequence word and
//! wakes all. One of the two always sees the other.
//!
//! **The write ticket** holds the owner's unix pid (0 free) and, beside it, its Windows thread
//! id. A waiter parks on the word; it takes the ticket over when the owner's process is gone
//! (`kill(pid, 0)` = ESRCH) once [`TAKEOVER_NS`] passed, and a thread that exits while holding one
//! gives it back from the thread-exit hook ([`Ring::release_if_owner`]).
//!
//! **Trust.** Any process holding a handle can write the whole object. The server keeps its own
//! capacity ([`Srv`]) and clamps what it reads; a process treats impossible indices
//! (`tail - head > cap`) as a dead ring ([`S_DEAD`]) and goes through Wine, whose request demotes.

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// Header page (Apple Silicon pages are 16 KiB); the data areas start here.
pub const PAGE: usize = 16 * 1024;
/// Smallest and largest data area per direction.
pub const CAP_MIN: u32 = 64 * 1024;
pub const CAP_MAX: u32 = 1024 * 1024;
pub const MAGIC: u64 = u64::from_le_bytes(*b"VMMNPIP1");
pub const VERSION: u32 = 1;

pub const TO_CLIENT: usize = 0;
pub const TO_SERVER: usize = 1;
pub const END_SERVER: usize = 0;
pub const END_CLIENT: usize = 1;

/// State bits (the header's state word).
pub const S_DEMOTING: u32 = 1;
pub const S_MOVED: u32 = 2;
pub const S_DISCONNECTED: u32 = 4;
/// The last handle of the server end (bit 3) or of the client end (bit 4) was closed.
pub const S_CLOSED_BASE: u32 = 8;
/// A process found impossible indices: every process goes through Wine (whose request demotes).
pub const S_DEAD: u32 = 32;
/// Bits after which no operation runs in the ring.
pub const S_GONE: u32 = S_DEMOTING | S_MOVED | S_DISCONNECTED | S_DEAD;

/// The tail word's demotion bit.
pub const DEMOTED: u64 = 1 << 63;
/// How long a write ticket must stay held before its owner's existence is checked (ns).
pub const TAKEOVER_NS: u64 = 2_000_000;

pub const fn closed_bit(end: usize) -> u32 {
    S_CLOSED_BASE << end
}

// header line
const H_MAGIC: usize = 0;
const H_VERSION: usize = 8;
const H_CAP: usize = 12;
const H_STATE: usize = 16;
const H_GEN: usize = 20;
const H_OPTS: usize = 24; // two u32: the server end's and the client end's file options
const H_QUOTA: usize = 32; // two u32: the reader's quota of direction 0 and of direction 1
const LINE: usize = 128;
// a direction: producer line, then consumer line
const DIR_OFF: usize = LINE;
const DIR_SIZE: usize = 2 * LINE;
const P_TAIL: usize = 0;
const P_WLOCK: usize = 8;
const P_WWAITERS: usize = 12;
const P_SPACE_SEQ: usize = 16;
const P_WTID: usize = 20;
const C_HEAD: usize = LINE;
const C_RWAITERS: usize = LINE + 12;
const C_DATA_SEQ: usize = LINE + 16;
const _: () = assert!(DIR_OFF + 2 * DIR_SIZE <= PAGE);

/// Bytes of a ring whose data areas hold `cap` bytes each.
pub const fn size(cap: u32) -> usize {
    PAGE + 2 * cap as usize
}

/// The data area size for a pipe whose quotas are `insize` and `outsize`: a power of two at
/// least [`CAP_MIN`] and the larger quota, at most [`CAP_MAX`].
pub fn cap_for(insize: u32, outsize: u32) -> u32 {
    insize
        .max(outsize)
        .clamp(CAP_MIN, CAP_MAX)
        .next_power_of_two()
        .min(CAP_MAX)
}

/// A mapped ring. Every access is atomic or a byte copy into a range the indices own.
#[derive(Clone, Copy)]
pub struct Ring {
    base: *mut u8,
    cap: u32,
}

// SAFETY: a Ring is a pointer into a shared mapping touched only through atomics and the
// single-owner copy protocol, so moving it between threads is sound.
unsafe impl Send for Ring {}
// SAFETY: as above; every shared field is an atomic.
unsafe impl Sync for Ring {}

/// What a producer step did.
#[derive(Debug, PartialEq, Eq)]
pub enum Put {
    /// `n` bytes published (0: the ring is full).
    Moved(usize),
    /// The ring left (demoted, disconnected or dead): nothing of this step was published.
    Gone,
}

/// What a consumer step did.
#[derive(Debug, PartialEq, Eq)]
pub enum Take {
    Got(usize),
    Empty,
    Gone,
}

/// How a blocking call ended.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Stop {
    /// Done (all written / some read).
    Done,
    /// The ring left: the caller finishes through Wine (after what was moved).
    Gone,
    /// The peer end was closed: reads found the ring empty (STATUS_PIPE_BROKEN), writes could not
    /// start (STATUS_PIPE_CLOSING) or were cut (STATUS_PIPE_BROKEN).
    PeerClosed,
    /// The caller's own end lost its last handle meanwhile (STATUS_HANDLES_CLOSED).
    Closed,
    /// The caller's cancel check said stop (STATUS_CANCELLED).
    Cancelled,
    /// The user buffer could not be written (the caller's copy failed).
    Fault,
}

impl Ring {
    /// A ring at `base` of `len` mapped bytes, or None when its header does not describe a ring
    /// that fits (a process never trusts more than it mapped).
    ///
    /// # Safety
    /// `base` must stay mapped for `len` bytes, readable and writable, for the Ring's life.
    pub unsafe fn from_raw(base: *mut u8, len: usize) -> Option<Ring> {
        if base.is_null() || len < PAGE || !(base as usize).is_multiple_of(LINE) {
            return None;
        }
        let r = Ring { base, cap: 0 };
        if r.u64at(H_MAGIC).load(Ordering::Acquire) != MAGIC
            || r.u32at(H_VERSION).load(Ordering::Relaxed) != VERSION
        {
            return None;
        }
        let cap = r.u32at(H_CAP).load(Ordering::Relaxed);
        if !cap.is_power_of_two() || !(CAP_MIN..=CAP_MAX).contains(&cap) || size(cap) > len {
            return None;
        }
        Some(Ring { base, cap })
    }

    pub fn cap(&self) -> u32 {
        self.cap
    }

    pub fn base(&self) -> *mut u8 {
        self.base
    }

    fn u32at(&self, off: usize) -> &AtomicU32 {
        // SAFETY: off is one of the layout's aligned offsets inside the header page
        unsafe { &*(self.base.add(off) as *const AtomicU32) }
    }

    fn u64at(&self, off: usize) -> &AtomicU64 {
        // SAFETY: as u32at
        unsafe { &*(self.base.add(off) as *const AtomicU64) }
    }

    fn dir(&self, d: usize, off: usize) -> usize {
        DIR_OFF + (d & 1) * DIR_SIZE + off
    }

    pub fn state(&self) -> u32 {
        self.u32at(H_STATE).load(Ordering::Acquire)
    }

    /// Whether operations may run in the ring.
    pub fn active(&self) -> bool {
        self.state() & S_GONE == 0
    }

    pub fn generation(&self) -> u32 {
        self.u32at(H_GEN).load(Ordering::Relaxed)
    }

    /// The file options of end `end` as the server published them.
    pub fn options(&self, end: usize) -> u32 {
        self.u32at(H_OPTS + 4 * (end & 1)).load(Ordering::Relaxed)
    }

    /// The reader's quota of direction `d` (Wine's `buffer_size` of the reading end), at most
    /// the capacity.
    pub fn quota(&self, d: usize) -> u64 {
        (self.u32at(H_QUOTA + 4 * (d & 1)).load(Ordering::Relaxed) as u64).min(self.cap as u64)
    }

    pub fn peer_closed(&self, end: usize) -> bool {
        self.state() & closed_bit(1 - (end & 1)) != 0
    }

    pub fn own_closed(&self, end: usize) -> bool {
        self.state() & closed_bit(end & 1) != 0
    }

    fn mark_dead(&self) {
        self.u32at(H_STATE).fetch_or(S_DEAD, Ordering::AcqRel);
        self.wake_all_words();
    }

    /// Wakes every sleeper of both directions, the write tickets' waiters too (state changes,
    /// cancels).
    pub fn wake_all_words(&self) {
        for d in 0..2 {
            for seq in [P_SPACE_SEQ, C_DATA_SEQ] {
                let w = self.u32at(self.dir(d, seq));
                w.fetch_add(1, Ordering::SeqCst);
                crate::sync::os::wake_all(w, true);
            }
            crate::sync::os::wake_all(self.u32at(self.dir(d, P_WLOCK)), true);
        }
    }

    /// (head, tail, demoted) of direction `d`, or None for impossible indices.
    fn indices(&self, d: usize) -> Option<(u64, u64, bool)> {
        let tw = self.u64at(self.dir(d, P_TAIL)).load(Ordering::SeqCst);
        let hw = self.u64at(self.dir(d, C_HEAD)).load(Ordering::SeqCst);
        let (head, tail) = (hw & !DEMOTED, tw & !DEMOTED);
        (tail >= head && tail - head <= self.cap as u64).then_some((
            head,
            tail,
            (tw | hw) & DEMOTED != 0,
        ))
    }

    /// Unread bytes of direction `d` (0 for impossible indices).
    pub fn avail(&self, d: usize) -> u64 {
        match self.indices(d) {
            Some((h, t, _)) => t - h,
            None => 0,
        }
    }

    fn data(&self, d: usize) -> *mut u8 {
        // SAFETY: from_raw checked that both data areas are mapped
        unsafe { self.base.add(PAGE + (d & 1) * self.cap as usize) }
    }

    /// Copies `src` into direction `d`'s data at stream position `pos` (wrapping).
    fn copy_in(&self, d: usize, pos: u64, src: &[u8]) {
        let cap = self.cap as usize;
        let at = (pos as usize) & (cap - 1);
        let first = src.len().min(cap - at);
        // SAFETY: at + first <= cap and src.len() - first <= at (src.len() <= cap)
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), self.data(d).add(at), first);
            core::ptr::copy_nonoverlapping(
                src.as_ptr().add(first),
                self.data(d),
                src.len() - first,
            );
        }
    }

    fn copy_out(&self, d: usize, pos: u64, dst: &mut [u8]) {
        let cap = self.cap as usize;
        let at = (pos as usize) & (cap - 1);
        let first = dst.len().min(cap - at);
        // SAFETY: as copy_in
        unsafe {
            core::ptr::copy_nonoverlapping(self.data(d).add(at), dst.as_mut_ptr(), first);
            core::ptr::copy_nonoverlapping(
                self.data(d),
                dst.as_mut_ptr().add(first),
                dst.len() - first,
            );
        }
    }

    // ---- the write ticket ----

    /// Takes direction `d`'s write ticket for (`me`, `tid`), parked while another writer holds it
    /// (also after a demotion: that writer is finishing through Wine, and ours goes after it).
    /// False when `cancel` said stop or the own end lost its last handle.
    pub fn lock_writer(&self, d: usize, end: usize, me: u32, tid: u32, w: &Waits) -> bool {
        let word = self.u32at(self.dir(d, P_WLOCK));
        let mut since = None;
        loop {
            let owner = match word.compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed) {
                Ok(_) => {
                    self.u32at(self.dir(d, P_WTID))
                        .store(tid, Ordering::Relaxed);
                    return true;
                }
                Err(o) => o,
            };
            if (w.cancel)() || self.own_closed(end) {
                return false;
            }
            let t = (w.now_ns)();
            let t0 = *since.get_or_insert(t);
            if t.saturating_sub(t0) >= TAKEOVER_NS {
                if owner != me
                    && !(w.alive)(owner)
                    && word
                        .compare_exchange(owner, me, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                {
                    self.u32at(self.dir(d, P_WTID))
                        .store(tid, Ordering::Relaxed);
                    return true;
                }
                since = Some(t);
            }
            (w.sleep)(word, owner, w.slice_ns.min(TAKEOVER_NS));
        }
    }

    /// Waits, without taking it, until no writer holds direction `d`'s ticket (or its owner
    /// process is gone), so a write that goes through Wine after the ring left lands after the
    /// holder's rest, or until the wait is cancelled. Passes a consumed wake on to the next ticket
    /// waiter. False: cancelled while a writer still held the ticket (the caller must not write).
    #[must_use]
    pub fn wait_writer_idle(&self, d: usize, w: &Waits) -> bool {
        let word = self.u32at(self.dir(d, P_WLOCK));
        let mut slept = false;
        let mut since = None;
        let idle = loop {
            let owner = word.load(Ordering::Acquire);
            if owner == 0 {
                break true;
            }
            if (w.cancel)() {
                break false;
            }
            let t = (w.now_ns)();
            let t0 = *since.get_or_insert(t);
            if t.saturating_sub(t0) >= TAKEOVER_NS && !(w.alive)(owner) {
                break true;
            }
            (w.sleep)(word, owner, w.slice_ns.min(TAKEOVER_NS));
            slept = true;
        };
        if slept {
            crate::sync::os::wake_one(word, true);
        }
        idle
    }

    pub fn unlock_writer(&self, d: usize) {
        self.u32at(self.dir(d, P_WTID)).store(0, Ordering::Relaxed);
        let word = self.u32at(self.dir(d, P_WLOCK));
        word.store(0, Ordering::Release);
        crate::sync::os::wake_one(word, true);
    }

    /// The thread-exit hook: gives back a write ticket `tid` of process `me` still holds (a
    /// thread terminated inside a write). Returns how many it released.
    pub fn release_if_owner(&self, me: u32, tid: u32) -> u32 {
        let mut n = 0;
        for d in 0..2 {
            if self.u32at(self.dir(d, P_WLOCK)).load(Ordering::Acquire) == me
                && self.u32at(self.dir(d, P_WTID)).load(Ordering::Relaxed) == tid
            {
                self.unlock_writer(d);
                n += 1;
            }
        }
        n
    }

    // ---- producer ----

    /// One producer step on direction `d` (the caller holds its write ticket): copies what fits
    /// of `src` and publishes it. Moved(0) when full.
    pub fn put(&self, d: usize, src: &[u8]) -> Put {
        if !self.active() {
            return Put::Gone;
        }
        let Some((head, tail, demoted)) = self.indices(d) else {
            self.mark_dead();
            return Put::Gone;
        };
        if demoted {
            return Put::Gone;
        }
        let n = src.len().min((self.cap as u64 - (tail - head)) as usize);
        if n == 0 {
            return Put::Moved(0);
        }
        self.copy_in(d, tail, &src[..n]);
        // fails only when the server set DEMOTED (or a hostile writer moved the tail): then
        // nothing of this step is published
        match self.u64at(self.dir(d, P_TAIL)).compare_exchange(
            tail,
            tail + n as u64,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => {
                self.wake(d, C_RWAITERS, C_DATA_SEQ);
                Put::Moved(n)
            }
            Err(_) => Put::Gone,
        }
    }

    fn wake(&self, d: usize, waiters: usize, seq: usize) {
        fence(Ordering::SeqCst);
        if self.u32at(self.dir(d, waiters)).load(Ordering::SeqCst) != 0 {
            let w = self.u32at(self.dir(d, seq));
            w.fetch_add(1, Ordering::SeqCst);
            crate::sync::os::wake_all(w, true);
        }
    }

    // ---- consumer ----

    /// One consumer step on direction `d`: copies up to `dst.len()` unread bytes (`peek`:
    /// without consuming them). Lock-free: a step that loses its CAS to another reader retries.
    pub fn take(&self, d: usize, dst: &mut [u8], peek: bool) -> Take {
        self.take_at(d, dst, peek, None).0
    }

    /// [`Ring::take`] that, with `at`, takes only while the unread bytes start at `at`: a read's
    /// next step continues its own run, and another reader's step in between ends it (Empty).
    /// Also returns where the step left the head.
    fn take_at(&self, d: usize, dst: &mut [u8], peek: bool, at: Option<u64>) -> (Take, u64) {
        loop {
            if !self.active() {
                return (Take::Gone, 0);
            }
            let Some((head, tail, demoted)) = self.indices(d) else {
                self.mark_dead();
                return (Take::Gone, 0);
            };
            if demoted {
                return (Take::Gone, head);
            }
            let n = dst.len().min((tail - head) as usize);
            if n == 0 || at.is_some_and(|a| a != head) {
                return (Take::Empty, head);
            }
            self.copy_out(d, head, &mut dst[..n]);
            let hw = self.u64at(self.dir(d, C_HEAD));
            if peek {
                // the copy is good when nobody consumed or demoted meanwhile; the fence keeps the
                // copy's plain loads before the re-check (a seqlock reader's fence: LDAR alone does
                // not order earlier loads)
                core::sync::atomic::fence(Ordering::Acquire);
                if hw.load(Ordering::SeqCst) == head {
                    return (Take::Got(n), head);
                }
                continue;
            }
            match hw.compare_exchange(head, head + n as u64, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => {
                    self.wake(d, P_WWAITERS, P_SPACE_SEQ);
                    return (Take::Got(n), head + n as u64);
                }
                Err(v) if v & DEMOTED != 0 => return (Take::Gone, head),
                Err(_) if at.is_some() => return (Take::Empty, head),
                Err(_) => {}
            }
        }
    }

    /// Sleeps until `ready(head, tail)` may hold for direction `d` (`data`: as a reader, else
    /// as a writer), the state changed, or the wait's slice ended. Returns at once when the
    /// condition already holds.
    fn wait_for(
        &self,
        d: usize,
        data: bool,
        end: usize,
        w: &Waits,
        ready: &dyn Fn(u64, u64) -> bool,
    ) {
        let (waiters, seq) = if data {
            (C_RWAITERS, C_DATA_SEQ)
        } else {
            (P_WWAITERS, P_SPACE_SEQ)
        };
        let seqw = self.u32at(self.dir(d, seq));
        let s = seqw.load(Ordering::SeqCst);
        let cnt = self.u32at(self.dir(d, waiters));
        cnt.fetch_add(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
        let now = !self.active()
            || self.peer_closed(end)
            || self.own_closed(end)
            || (w.cancel)()
            || match self.indices(d) {
                None => true,
                Some((h, t, dem)) => dem || ready(h, t),
            };
        if !now {
            (w.sleep)(seqw, s, w.slice_ns);
        }
        cnt.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What the blocking calls need from their environment (tests pass their own).
pub struct Waits<'a> {
    /// Sleeps on `word` while it holds `expect`, at most `ns` nanoseconds.
    pub sleep: &'a dyn Fn(&AtomicU32, u32, u64),
    /// A monotonic nanosecond clock.
    pub now_ns: &'a dyn Fn() -> u64,
    /// Whether process `pid` exists.
    pub alive: &'a dyn Fn(u32) -> bool,
    /// Whether the call must stop (CancelSynchronousIo, CancelIoEx).
    pub cancel: &'a dyn Fn() -> bool,
    /// The longest single sleep (a cancel or a dead ticket owner is noticed after at most this).
    pub slice_ns: u64,
}

/// Writes `len` bytes from end `end` (the caller holds the direction's write ticket, see
/// [`Ring::lock_writer`]): `fill(off, buf)` copies the caller's bytes `off..off + buf.len()` into
/// `buf` (the user buffer was probed before), `bounce` is the staging buffer. Blocks while the
/// ring is full and, at the end, until the unread bytes up to the last one written fit the
/// reader's quota. Returns the bytes published and why it stopped; with [`Stop::Gone`] the caller
/// writes the rest through Wine before it gives the ticket back.
pub fn write(
    r: &Ring,
    end: usize,
    len: usize,
    fill: &mut dyn FnMut(usize, &mut [u8]),
    bounce: &mut [u8],
    w: &Waits,
) -> (usize, Stop) {
    let d = end & 1;
    if !r.active() {
        return (0, Stop::Gone);
    }
    if r.peer_closed(end) {
        return (0, Stop::PeerClosed);
    }
    if len == 0 {
        // Wine: a zero-length byte-mode write succeeds at once
        return (0, Stop::Done);
    }
    let mut done = 0;
    let mut staged = 0..0;
    let mut last = 0;
    loop {
        if staged.is_empty() {
            if done == len {
                break;
            }
            let n = (len - done).min(bounce.len());
            fill(done, &mut bounce[..n]);
            staged = 0..n;
        }
        match r.put(d, &bounce[staged.clone()]) {
            Put::Gone => return (done, Stop::Gone),
            Put::Moved(0) => {
                if let Some(s) = stopped(r, end, w) {
                    return (
                        done,
                        if s == Stop::PeerClosed {
                            Stop::PeerClosed
                        } else {
                            s
                        },
                    );
                }
                let cap = r.cap as u64;
                r.wait_for(d, false, end, w, &|h, t| t - h < cap);
            }
            Put::Moved(n) => {
                staged.start += n;
                done += n;
                last = r.indices(d).map_or(0, |(_, t, _)| t);
            }
        }
    }
    // Wine completes a write once the unread bytes up to its last one fit the reader's quota
    let quota = r.quota(d);
    loop {
        match r.indices(d) {
            None => return (done, Stop::Gone),
            Some((h, _, dem)) => {
                if dem || !r.active() {
                    // the bytes are published: the server took them, the write is complete
                    return (done, Stop::Done);
                }
                if last.saturating_sub(h) <= quota {
                    return (done, Stop::Done);
                }
            }
        }
        if let Some(s) = stopped(r, end, w) {
            // a reader that closes with our bytes unread: Wine terminates the write
            return (done, s);
        }
        r.wait_for(d, false, end, w, &|h, _| last.saturating_sub(h) <= quota);
    }
}

fn stopped(r: &Ring, end: usize, w: &Waits) -> Option<Stop> {
    if r.own_closed(end) {
        Some(Stop::Closed)
    } else if r.peer_closed(end) {
        Some(Stop::PeerClosed)
    } else if (w.cancel)() {
        Some(Stop::Cancelled)
    } else {
        None
    }
}

/// Reads into end `end`'s caller: up to `len` bytes, as soon as any are there (byte mode), in
/// bounce-sized steps while the unread bytes continue this read's run (one call takes what a
/// 64 KiB write left, not one bounce of it); `sink(bytes)` copies them to the user buffer (false:
/// it faulted). A zero-length read waits
/// for data and returns 0 bytes (Wine and NPFS: libuv polls that way). `wait` false: an empty
/// ring returns (0, Done) at once.
pub fn read(
    r: &Ring,
    end: usize,
    len: usize,
    sink: &mut dyn FnMut(&[u8]) -> bool,
    bounce: &mut [u8],
    wait: bool,
    w: &Waits,
) -> (usize, Stop) {
    let d = 1 - (end & 1);
    loop {
        let n = len.min(bounce.len());
        let (got, mut at) = if n == 0 {
            let got = match r.indices(d) {
                _ if !r.active() => Take::Gone,
                None => Take::Gone,
                Some((_, _, true)) => Take::Gone,
                Some((h, t, false)) => {
                    if t > h {
                        Take::Got(0)
                    } else {
                        Take::Empty
                    }
                }
            };
            (got, 0)
        } else {
            r.take_at(d, &mut bounce[..n], false, None)
        };
        match got {
            Take::Gone => return (0, Stop::Gone),
            Take::Got(k) => {
                // the bytes left the ring: a faulting user buffer loses them (Windows writes
                // the buffer in the kernel and fails the call the same way)
                if !sink(&bounce[..k]) {
                    return (k, Stop::Fault);
                }
                let mut total = k;
                while total < len {
                    let n = (len - total).min(bounce.len());
                    match r.take_at(d, &mut bounce[..n], false, Some(at)) {
                        (Take::Got(k), h) => {
                            if !sink(&bounce[..k]) {
                                return (total + k, Stop::Fault);
                            }
                            total += k;
                            at = h;
                        }
                        _ => break,
                    }
                }
                return (total, Stop::Done);
            }
            Take::Empty => {
                if r.peer_closed(end) {
                    // drained after the writer's last close: STATUS_PIPE_BROKEN, unless a last
                    // write landed before the closed bit
                    if r.avail(d) == 0 {
                        return (0, Stop::PeerClosed);
                    }
                    continue;
                }
                if !wait {
                    return (0, Stop::Done);
                }
                if let Some(s) = stopped(r, end, w) {
                    return (0, s);
                }
                r.wait_for(d, true, end, w, &|h, t| t > h);
            }
        }
    }
}

/// Waits until everything end `end` wrote has been read, the peer closed or the ring left
/// (FlushFileBuffers on a pipe). Wine: a peer already gone is [`Stop::Done`] (nothing to wait
/// for), a peer that closes during the wait is [`Stop::PeerClosed`] (the wait ends broken).
pub fn flush(r: &Ring, end: usize, w: &Waits) -> Stop {
    let d = end & 1;
    let mut first = true;
    loop {
        if !r.active() {
            return Stop::Gone;
        }
        if r.avail(d) == 0 {
            return Stop::Done;
        }
        if r.peer_closed(end) {
            return if first { Stop::Done } else { Stop::PeerClosed };
        }
        first = false;
        if let Some(s) = stopped(r, end, w) {
            return s;
        }
        // a reader wakes the writers' word after every read
        r.wait_for(d, false, end, w, &|h, t| t == h);
    }
}

// ---- the server's side ----

/// The server's own record of a ring (embedded in the C glue's struct; it never trusts the
/// shared header's capacity).
#[repr(C)]
pub struct Srv {
    pub ring: *mut u8,
    pub cap: u32,
    pub flags: u32,
}

/// Srv.flags: the unread bytes went to Wine's queue.
pub const SRV_MOVED: u32 = 1;
/// Srv.flags: FSCTL_PIPE_DISCONNECT dropped the data (the server keeps its own record: a peer can
/// write the shared state word).
pub const SRV_DISCONNECTED: u32 = 2;

/// Initialises a fresh (zeroed) ring of [`size`]`(cap)` bytes at `base`; `quota` is the reader's
/// quota per direction (Wine's `buffer_size` of the client end for direction 0, of the server
/// end for direction 1).
///
/// # Safety
/// `base` must be a writable mapping of at least size(cap) bytes, not yet shared.
pub unsafe fn srv_init(base: *mut u8, cap: u32, opts: [u32; 2], quota: [u32; 2], generation: u32) {
    debug_assert!(cap.is_power_of_two() && (CAP_MIN..=CAP_MAX).contains(&cap));
    let r = Ring { base, cap };
    r.u32at(H_VERSION).store(VERSION, Ordering::Relaxed);
    r.u32at(H_CAP).store(cap, Ordering::Relaxed);
    r.u32at(H_GEN).store(generation, Ordering::Relaxed);
    for e in 0..2 {
        r.u32at(H_OPTS + 4 * e).store(opts[e], Ordering::Relaxed);
        r.u32at(H_QUOTA + 4 * e).store(quota[e], Ordering::Relaxed);
    }
    r.u64at(H_MAGIC).store(MAGIC, Ordering::Release);
}

/// The server's view (its own capacity).
fn srv_ring(s: &Srv) -> Option<Ring> {
    (!s.ring.is_null() && s.cap.is_power_of_two()).then_some(Ring {
        base: s.ring,
        cap: s.cap,
    })
}

/// The last handle of end `end` was closed (Wine's `pipe_end_destroy`).
pub fn srv_end_closed(s: &Srv, end: usize) {
    if let Some(r) = srv_ring(s) {
        r.u32at(H_STATE).fetch_or(closed_bit(end), Ordering::AcqRel);
        r.wake_all_words();
    }
}

/// `FSCTL_PIPE_DISCONNECT`: both ends' unread data is dropped (Wine frees it) and every
/// operation goes to Wine from now on.
/// The indices are frozen as in [`srv_demote`], so no reader takes bytes Wine dropped.
pub fn srv_disconnect(s: &mut Srv) {
    s.flags |= SRV_DISCONNECTED;
    if let Some(r) = srv_ring(s) {
        r.u32at(H_STATE).fetch_or(S_DISCONNECTED, Ordering::AcqRel);
        for d in 0..2 {
            r.u64at(r.dir(d, P_TAIL))
                .fetch_or(DEMOTED, Ordering::SeqCst);
            r.u64at(r.dir(d, C_HEAD))
                .fetch_or(DEMOTED, Ordering::SeqCst);
        }
        r.wake_all_words();
    }
}

/// Whether the ring still owns the connection's data (the server demotes before it serves a
/// data operation itself).
pub fn srv_owns_data(s: &Srv) -> bool {
    s.flags & (SRV_MOVED | SRV_DISCONNECTED) == 0 && srv_ring(s).is_some()
}

/// Direction `d`'s unread bytes while the ring owns the data (0 otherwise), at most the server's
/// own capacity: Wine's available byte counts for every process.
pub fn srv_avail(s: &Srv, d: usize) -> u64 {
    if !srv_owns_data(s) {
        return 0;
    }
    srv_ring(s).map_or(0, |r| r.avail(d & 1).min(s.cap as u64))
}

/// The demotion callback: direction, then the unread bytes as up to two slices.
pub type Emit<'a> = dyn FnMut(usize, &[u8], &[u8]) + 'a;

/// Demotes the ring, lock-free (the server never waits). `emit(d, a, b)` receives direction
/// `d`'s unread bytes as up to two slices, oldest first, at most once per direction. Idempotent.
pub fn srv_demote(s: &mut Srv, emit: &mut Emit<'_>) {
    if s.flags & SRV_MOVED != 0 {
        return;
    }
    s.flags |= SRV_MOVED;
    let Some(r) = srv_ring(s) else {
        return;
    };
    r.u32at(H_STATE).fetch_or(S_DEMOTING, Ordering::AcqRel);
    // freeze: producers' and consumers' CASes fail from here on, so [head, tail) is final
    let mut frozen = [(0u64, 0u64); 2];
    for (d, f) in frozen.iter_mut().enumerate() {
        let t = r
            .u64at(r.dir(d, P_TAIL))
            .fetch_or(DEMOTED, Ordering::SeqCst)
            & !DEMOTED;
        let h = r
            .u64at(r.dir(d, C_HEAD))
            .fetch_or(DEMOTED, Ordering::SeqCst)
            & !DEMOTED;
        *f = (h, t);
    }
    // a disconnected pipe's data was dropped by Wine; impossible indices hand over nothing
    if s.flags & SRV_DISCONNECTED == 0 {
        for (d, &(head, tail)) in frozen.iter().enumerate() {
            let cap = s.cap as usize;
            if tail < head || tail - head > cap as u64 || tail == head {
                continue;
            }
            let n = (tail - head) as usize;
            let at = head as usize & (cap - 1);
            let first = n.min(cap - at);
            // SAFETY: the data areas are the server's own mapping of size(s.cap) bytes
            let (a, b) = unsafe {
                (
                    core::slice::from_raw_parts(r.data(d).add(at), first),
                    core::slice::from_raw_parts(r.data(d), n - first),
                )
            };
            emit(d, a, b);
        }
    }
    r.u32at(H_STATE).fetch_or(S_MOVED, Ordering::AcqRel);
    r.wake_all_words();
}

#[cfg(test)]
mod tests;
