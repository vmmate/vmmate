// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-nt/LICENSE)
//! K4.3-wide (docs/designs/k4-file-io.md §K4.3): the shared state that lets a process open a file
//! itself and rename it itself, in the view-queue file after K5.4f's catalogue
//! (`super::super::section::views::FILES_OFF`).
//!
//! **What an open has to know.** Windows decides an open's share mode against every other open of
//! the same file (NT `IoCheckShareAccess`: an open asking for read, write or delete access fails
//! with `STATUS_SHARING_VIOLATION` when an earlier open's share mode does not allow it, and when
//! its own share mode does not allow what an earlier open asked for; opens asking for none of the
//! three take no part). The process learns the earlier opens from two places:
//! - **the server's opens**, published by the wineserver per inode whenever an inode's open list
//!   changes: the union of their access, the intersection of the share modes of those that take
//!   part, whether the inode has any open, whether a delete is pending ([`Srv`], a hash table
//!   under one sequence lock, written only by the server);
//! - **the opens other processes made themselves and the server has not applied yet**, counted
//!   per inode in a table every process adds to ([`Pend`]): six 10-bit counters (opens with read,
//!   write, delete access; opens that take part without sharing read, write, delete). A process
//!   adds its open's counts with one atomic add and reads the old value from it, so of two racing
//!   opens of one inode the later one always sees the earlier one. The server subtracts the counts
//!   when it applies the open (after the open is in its own lists).
//!
//! **The epoch.** The server's own sharing check does not see opens queued while a request handler
//! runs. The server makes its epoch odd before it drains the queues for a request and even when the
//! handler returned; a process that queued an open waits until the handler that was running when it
//! queued has returned, then reads the server's table. Every later handler applies the queued open
//! first, so its check sees it ([`fence`]; the classic store-then-load pairing, a sequentially
//! consistent fence on each side).
//!
//! **Names.** An open's or rename's Unix and NT names travel in a per-process slot area next to the
//! record (32 slots of 2 KiB per K2 region; a bitmap word per region, the process allocates with a
//! compare-and-swap and the server frees after applying).
//!
//! Nothing in the mapping is trusted by the server beyond bounds checks: a forged count only makes
//! processes take the request path, a forged slot index is rejected.

use crate::obj::layout::REGIONS;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

/// The layout's version: VMMFILE2 since K4.6 (umask word, creation slots, request epoch). A
/// process or server built for another layout finds no valid area and keeps every file operation
/// on the request path.
pub const MAGIC: u64 = u64::from_le_bytes(*b"VMMFILE2");
const H_MAGIC: usize = 0;
const H_EPOCH: usize = 64;
const H_SEQ: usize = 128;
const H_FLAGS: usize = 192;
const H_COUNT: usize = 196;
const H_STATS: usize = 256;
/// K4.6: the wineserver's umask | `UMASK_KNOWN` (0: not published), written at format.
const H_UMASK: usize = 512;
pub const UMASK_KNOWN: u32 = 0x1_0000;
/// K4.6: creations in flight: a count, then `CREATING_N` slots of `(region + 1) << 48 | ms`
/// (the creator's K2 region and when it began, in milliseconds of the Mach clock).
const H_CREATING: usize = 520;
const H_CREATING_SLOTS: usize = 1024;
/// K4.6: per creation slot, the made file's key ([`pend_key`] of its device and inode) once the
/// creator has made it; 0 while unknown (an opener then waits whatever file it opened). An area
/// formatted by a server without this word reads 0: openers wait as before.
const H_CREATING_KEYS: usize = H_CREATING_SLOTS + CREATING_N * 8;
const _: () = assert!(
    H_CREATING_KEYS + CREATING_N * 8 <= HEADER,
    "the slots fit the header"
);
/// K4.6: the request epoch, odd only while a request handler runs (not while the doorbell's drain
/// applies queued records): only a handler makes opens of its own.
const H_EPOCH_REQ: usize = 576;
pub const CREATING_N: usize = 64;
/// A creation slot older than this is taken for a stopped creator and no longer waited for
/// (milliseconds). The creator holds its slot with every signal blocked from before the name is
/// made to its decision; a creation not kept holds it on over the request path's open
/// (`vmm_file_create_done`), with signals unblocked, so a thread suspended or ended there leaves
/// the slot live until it goes stale. Only openers of that file wait for it: an opener waits for a
/// slot only when it began no later than the opener's own `open` and its key is the opened file's
/// (or not known yet: the microseconds between `creating_begin` and the made file's `fstat`),
/// for at most `SETTLE_MS` (just past this), then takes the request path. An opener that ignored
/// a stale slot may have kept its open: the creator checks its own slot's age after adding its
/// counts and then takes the request path too ([`Creating::stale`]), where the server decides
/// between the two.
pub const CREATING_STALE_MS: u64 = 1000;
/// A slot older than this may be taken over by a new creation (a slot whose creator can no
/// longer end it; `creating_end` compares the value, so a late end never frees the new owner's).
pub const CREATING_RECLAIM_MS: u64 = 10_000;
const MS_MASK: u64 = (1 << 48) - 1;

/// A creation slot taken by [`Area::creating_begin`]: its index and the value it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Creating {
    i: usize,
    v: u64,
}

impl Creating {
    /// The slot as two words for a caller to keep (index + 1, value; 0, 0 for none).
    pub fn to_words(self) -> [u64; 2] {
        [self.i as u64 + 1, self.v]
    }

    /// A slot from [`Creating::to_words`]; a forged one ends nothing ([`Area::creating_end`]
    /// checks the index and frees only a slot that still holds the value).
    pub fn from_words(w: [u64; 2]) -> Option<Creating> {
        (w[0] != 0 && w[0] <= CREATING_N as u64).then(|| Creating {
            i: (w[0] - 1) as usize,
            v: w[1],
        })
    }

    /// Whether openers have stopped waiting for this creation (its slot is stale at `now_ms`).
    pub fn stale(self, now_ms: u64) -> bool {
        age_ms(now_ms, self.v) > CREATING_STALE_MS
    }
}

/// How old a creation slot's value `v` is at `now_ms` (0 for one from the future).
fn age_ms(now_ms: u64, v: u64) -> u64 {
    (now_ms & MS_MASK).saturating_sub(v & MS_MASK)
}
pub const HEADER: usize = 4096;

/// The server's table: dev u32, state u32 (1 used), ino u64, value u64, spare u64.
pub const SRV_N: usize = 16384;
const SRV_ENTRY: usize = 32;
const SRV_OFF: usize = HEADER;
/// The pending table: key u64, counts u64.
pub const PEND_N: usize = 4096;
const PEND_ENTRY: usize = 16;
const PEND_OFF: usize = SRV_OFF + SRV_N * SRV_ENTRY;
/// Positions an inode's pending entries may take (from its hash).
pub const PEND_WINDOW: usize = 16;
/// Name slots: a bitmap word per region, then per region `NAME_SLOTS` slots of `NAME_SIZE`.
pub const NAME_SLOTS: usize = 32;
pub const NAME_SIZE: usize = 2048;
const BITS_OFF: usize = PEND_OFF + PEND_N * PEND_ENTRY;
const NAMES_OFF: usize = (BITS_OFF + REGIONS * 8 + 4095) & !4095;
/// Outcomes of applied op 6 records: per region and name slot, `tag << 8 | outcome`, written only
/// by the server (before it frees the slot).
const RES_OFF: usize = NAMES_OFF + REGIONS * NAME_SLOTS * NAME_SIZE;
/// K4.5: console objects, written only by the server: per entry a word with a 24-bit sequence (odd
/// while the server writes it), the kind (`con::*`) and the mode, then the object's identity (0
/// never used, 1 removed).
const CON_OFF: usize = RES_OFF + REGIONS * NAME_SLOTS * 8;
pub const CON_N: usize = 1024;
const _: () = assert!(CON_N <= 1 << 10, "a token keeps the slot in 10 bits");
const CON_ENTRY: usize = 16;
/// Positions an object's entry may take (from its identity's hash).
pub const CON_WINDOW: usize = 16;
/// K4.5: each process's console (its object identity, 0 none), by K2 region, written by the server.
const CONPROC_OFF: usize = CON_OFF + CON_N * CON_ENTRY;
pub const SIZE: usize = CONPROC_OFF + REGIONS * 8;

/// Kinds of console table entries.
pub mod con {
    /// a screen buffer: its mode
    pub const BUFFER: u32 = 1;
    /// a console: its active screen buffer's mode
    pub const CONSOLE: u32 = 2;
    /// a console output object (`\Device\ConDrv\Output`): it acts on the caller's console's
    /// active screen buffer (no mode of its own)
    pub const OUTPUT: u32 = 3;
}
/// Longest Unix name (bytes, no NUL) and NT name (bytes of UTF-16) a slot carries.
pub const UNIX_MAX: usize = 1024;
pub const NT_MAX: usize = NAME_SIZE - 8 - UNIX_MAX;

/// Flags: the server's table filled up (no process opens locally any more).
pub const F_BROKEN: u32 = 1;

/// How the server applied an op 6 record (`Area::result`).
pub mod outcome {
    /// placed; the server's own share check passed (it saw every open before this one)
    pub const CLEAN: u32 = 1;
    /// placed although the server's share check refused it (a race the process lost: withdraw)
    pub const FORCED: u32 = 2;
    /// not placed (the index is a tombstone)
    pub const FAILED: u32 = 3;
}

/// Server statistics (header words).
pub mod stat {
    pub const OPENED: usize = 0;
    pub const FORCED: usize = 1;
    pub const FAILED: usize = 2;
    pub const RENAMED: usize = 3;
    pub const DROPPED: usize = 4;
    pub const N: usize = 5;
}

// ---------------------------------------------------------------- deadlines

/// Mach ticks per millisecond (0: not known yet).
static TICKS_PER_MS: AtomicU64 = AtomicU64::new(0);

/// The time the waits of one decision may not pass (they run with signals blocked: a time bound,
/// not a spin count, which can stretch to seconds under contention).
#[derive(Clone, Copy, Debug)]
pub struct Deadline(u64);

impl Deadline {
    pub fn after_ms(ms: u64) -> Deadline {
        let mut t = TICKS_PER_MS.load(Ordering::Relaxed);
        if t == 0 {
            let tb = crate::mach::timebase();
            t = (1_000_000u64 * tb.denom as u64 / tb.numer as u64).max(1);
            TICKS_PER_MS.store(t, Ordering::Relaxed);
        }
        Deadline(crate::mach::now().saturating_add(ms.saturating_mul(t)))
    }

    pub fn passed(&self) -> bool {
        crate::mach::now() >= self.0
    }
}

/// Milliseconds of the Mach clock (K4.6's creation slots).
pub fn now_ms() -> u64 {
    let _ = Deadline::after_ms(0); // the tick rate
    crate::mach::now() / TICKS_PER_MS.load(Ordering::Relaxed).max(1)
}

// ---------------------------------------------------------------- the server's value

/// Access bits that take part in sharing (Wine's `check_sharing`, NT's share access check).
pub const READ_ACCESS: u32 = 0x0001 | 0x0020; // FILE_READ_DATA | FILE_EXECUTE
pub const WRITE_ACCESS: u32 = 0x0002 | 0x0004; // FILE_WRITE_DATA | FILE_APPEND_DATA
pub const DELETE: u32 = 0x0001_0000;
pub const ALL_ACCESS: u32 = READ_ACCESS | WRITE_ACCESS | DELETE;
pub const SHARE_READ: u32 = 1;
pub const SHARE_WRITE: u32 = 2;
pub const SHARE_DELETE: u32 = 4;
/// The server's pseudo access bits of mapping descriptors (server/file.h).
pub const MAPPING_IMAGE: u32 = 0x8000_0000;
pub const MAPPING_WRITE: u32 = 0x4000_0000;
pub const MAPPING_ACCESS: u32 = 0x2000_0000;
pub const MAPPING_ANY: u32 = MAPPING_IMAGE | MAPPING_WRITE | MAPPING_ACCESS;
pub const FILE_WRITE_DATA: u32 = 2;

/// The server's summary of an inode: `access_or | share_and << 32 | open << 35 | unlink << 36`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Srv {
    pub access: u32,
    pub share: u32,
    pub open: bool,
    pub unlink: bool,
}

impl Srv {
    pub const NONE: Srv = Srv {
        access: 0,
        share: 7,
        open: false,
        unlink: false,
    };
    pub fn pack(self) -> u64 {
        self.access as u64
            | ((self.share & 7) as u64) << 32
            | (self.open as u64) << 35
            | (self.unlink as u64) << 36
    }
    pub fn unpack(v: u64) -> Srv {
        Srv {
            access: v as u32,
            share: ((v >> 32) & 7) as u32,
            open: v >> 35 & 1 != 0,
            unlink: v >> 36 & 1 != 0,
        }
    }
}

// ---------------------------------------------------------------- the pending counts

/// Six 10-bit counters: opens with read / write / delete access, opens taking part that do not
/// share read / write / delete; then a 4-bit counter (`n[MAP]`, bits 60-63) of read-only data
/// sections made in a process whose record the server has not applied yet (K5.6a,
/// `section::data`): a mapping the server's summary does not show yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pend {
    pub n: [u32; 7],
}

const FIELD: u32 = 10;
const FIELD_MASK: u64 = (1 << FIELD) - 1;
/// A field this high means too many open at once: the process takes the request path.
const FIELD_LIMIT: u32 = 900;
/// The pending-mappings counter (`n[MAP]`).
pub const MAP: usize = 6;
const MAP_SHIFT: u32 = 60;
/// The pending-mappings counter is 4 bits wide: this many means the request path (the margin
/// up to 15 covers processes adding at the same time before they see the limit).
const MAP_LIMIT: u32 = 8;

impl Pend {
    /// What one open with `access` and `sharing` adds (0 when it takes no part in sharing).
    pub fn contrib(access: u32, sharing: u32) -> u64 {
        if access & ALL_ACCESS == 0 {
            return 0;
        }
        let bits = [
            access & READ_ACCESS != 0,
            access & WRITE_ACCESS != 0,
            access & DELETE != 0,
            sharing & SHARE_READ == 0,
            sharing & SHARE_WRITE == 0,
            sharing & SHARE_DELETE == 0,
        ];
        bits.iter()
            .enumerate()
            .fold(0, |v, (i, &b)| v | (b as u64) << (i as u32 * FIELD))
    }
    /// What one pending mapping (a data section not applied yet) adds.
    pub const fn map_contrib() -> u64 {
        1 << MAP_SHIFT
    }
    pub fn unpack(v: u64) -> Pend {
        let mut n = [0; 7];
        for (i, f) in n.iter_mut().take(MAP).enumerate() {
            *f = ((v >> (i as u32 * FIELD)) & FIELD_MASK) as u32;
        }
        n[MAP] = (v >> MAP_SHIFT) as u32;
        Pend { n }
    }
    pub fn plus(self, o: Pend) -> Pend {
        let mut n = self.n;
        for (a, b) in n.iter_mut().zip(o.n) {
            *a = a.saturating_add(b);
        }
        Pend { n }
    }
    fn saturated(self) -> bool {
        self.n[..MAP].iter().any(|&f| f >= FIELD_LIMIT) || self.n[MAP] >= MAP_LIMIT
    }
}

/// Whether an open with `access` and `sharing` (no delete-on-close, no truncation) passes the
/// share check against the server's opens `srv` and the pending opens `pend`: exactly the rules of
/// the server's `check_sharing` over the union of both.
pub fn shares(access: u32, sharing: u32, srv: Srv, pend: Pend) -> bool {
    let mut existing_sharing = if srv.open { srv.share & 7 } else { 7 };
    if pend.n[3] > 0 {
        existing_sharing &= !SHARE_READ;
    }
    if pend.n[4] > 0 {
        existing_sharing &= !SHARE_WRITE;
    }
    if pend.n[5] > 0 {
        existing_sharing &= !SHARE_DELETE;
    }
    let mut existing_access = srv.access;
    if pend.n[0] > 0 {
        existing_access |= READ_ACCESS & 1;
    }
    if pend.n[1] > 0 {
        existing_access |= FILE_WRITE_DATA;
    }
    if pend.n[2] > 0 {
        existing_access |= DELETE;
    }
    if (access & READ_ACCESS != 0 && existing_sharing & SHARE_READ == 0)
        || (access & WRITE_ACCESS != 0 && existing_sharing & SHARE_WRITE == 0)
        || (access & DELETE != 0 && existing_sharing & SHARE_DELETE == 0)
    {
        return false;
    }
    if (existing_access & MAPPING_WRITE != 0 && sharing & SHARE_WRITE == 0)
        || (existing_access & MAPPING_IMAGE != 0 && access & FILE_WRITE_DATA != 0)
    {
        return false;
    }
    if access & ALL_ACCESS == 0 {
        return true;
    }
    !((existing_access & READ_ACCESS != 0 && sharing & SHARE_READ == 0)
        || (existing_access & WRITE_ACCESS != 0 && sharing & SHARE_WRITE == 0)
        || (existing_access & DELETE != 0 && sharing & SHARE_DELETE == 0))
}

// ---------------------------------------------------------------- the area

#[derive(Clone, Copy)]
pub struct Area {
    pub base: *mut u8,
}

// SAFETY: a shared mapping of the process's lifetime; every access is atomic or bounds-checked.
unsafe impl Send for Area {}
// SAFETY: as for Send above: the shared mapping lives as long as the process and is only
// touched through atomics or bounds-checked accessors, so sharing `&Area` across threads is sound.
unsafe impl Sync for Area {}

fn srv_hash(dev: u64, ino: u64) -> usize {
    let h = (ino ^ dev.rotate_left(29)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    (h >> 32) as usize
}

/// The pending table's key of an inode (never 0; two inodes sharing a key only make processes
/// more careful).
pub fn pend_key(dev: u64, ino: u64) -> u64 {
    let k = (ino ^ dev.rotate_left(40)).wrapping_mul(0xff51_afd7_ed55_8ccd);
    k | 1
}

impl Area {
    pub fn a32(&self, off: usize) -> &AtomicU32 {
        debug_assert!(off + 4 <= SIZE && off.is_multiple_of(4));
        // SAFETY: inside the area, aligned; the mapping lives for the process.
        unsafe { &*self.base.add(off).cast::<AtomicU32>() }
    }
    pub fn a64(&self, off: usize) -> &AtomicU64 {
        debug_assert!(off + 8 <= SIZE && off.is_multiple_of(8));
        // SAFETY: as a32.
        unsafe { &*self.base.add(off).cast::<AtomicU64>() }
    }

    /// Server: formats the area (the magic last).
    pub fn format(&self) {
        self.a64(H_EPOCH).store(0, Ordering::Relaxed);
        self.a64(H_SEQ).store(0, Ordering::Relaxed);
        self.a32(H_FLAGS).store(0, Ordering::Relaxed);
        self.a32(H_COUNT).store(0, Ordering::Relaxed);
        self.a32(H_UMASK).store(0, Ordering::Relaxed);
        self.a32(H_CREATING).store(0, Ordering::Relaxed);
        self.a64(H_EPOCH_REQ).store(0, Ordering::Relaxed);
        for i in 0..CREATING_N {
            self.a64(H_CREATING_SLOTS + i * 8)
                .store(0, Ordering::Relaxed);
            self.a64(H_CREATING_KEYS + i * 8)
                .store(0, Ordering::Relaxed);
        }
        self.a64(H_MAGIC).store(MAGIC, Ordering::Release);
    }

    /// Server: publishes its umask (K4.6: a process creates files itself only when its own umask
    /// is the same, so the new file's mode bits are the ones the server would give it).
    pub fn set_umask(&self, mask: u32) {
        self.a32(H_UMASK)
            .store((mask & 0o777) | UMASK_KNOWN, Ordering::Release);
    }

    /// Client: the server's umask, when published.
    pub fn umask(&self) -> Option<u32> {
        let v = self.a32(H_UMASK).load(Ordering::Acquire);
        (v & UMASK_KNOWN != 0).then_some(v & 0o777)
    }

    pub fn valid(&self) -> bool {
        self.a64(H_MAGIC).load(Ordering::Acquire) == MAGIC
    }

    pub fn broken(&self) -> bool {
        self.a32(H_FLAGS).load(Ordering::SeqCst) & F_BROKEN != 0
    }

    /// Server: the table filled up; from now on no process opens locally.
    pub fn set_broken(&self) {
        self.a32(H_FLAGS).fetch_or(F_BROKEN, Ordering::SeqCst);
    }

    pub fn stat_add(&self, which: usize) {
        if which < stat::N {
            self.a64(H_STATS + which * 8)
                .fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn stat(&self, which: usize) -> u64 {
        self.a64(H_STATS + which * 8).load(Ordering::Relaxed)
    }

    // ------------------------------------------------------------ K4.6: creations in flight

    /// Client: a creation by `region` begins (before its name is made). The slot to end it with,
    /// or None (all slots busy: no local creation).
    ///
    /// **Why.** A new name is visible from the creator's `open(O_CREAT)` on, but its open counts
    /// only from its pending add a few system calls later. A local opener that opened the new file
    /// in between would see no open and keep its own; the creator would then find the opener's
    /// counts and lose, where Windows makes the creation and its open one step. So the slot is
    /// taken before the name is made and given back after the creator's decision (kept), or after
    /// the request path's answer (not kept, `vmm_file_create_done`); its key is set once the file
    /// is made ([`Area::creating_set_key`]). An opener of that file that finds the slot after its
    /// own `open` ([`Area::creations_settled_for`]) waits for it, then sees the creator's counts or
    /// the server's open. An opener that finds none opened a file that existed before any creation
    /// in flight began (sequentially consistent on both sides; the system calls order the rest).
    pub fn creating_begin(&self, region: usize, now_ms: u64) -> Option<Creating> {
        let v = ((region as u64 + 1) << 48) | (now_ms & MS_MASK);
        self.a32(H_CREATING).fetch_add(1, Ordering::SeqCst);
        for i in 0..CREATING_N {
            let slot = self.a64(H_CREATING_SLOTS + i * 8);
            let old = slot.load(Ordering::SeqCst);
            // a free slot, or one whose creator can no longer end it (its count goes with it)
            let reclaim = old != 0 && age_ms(now_ms, old) > CREATING_RECLAIM_MS;
            if reclaim {
                // the old creator's key goes (an opener of any file waits until this one's is set)
                self.a64(H_CREATING_KEYS + i * 8).store(0, Ordering::SeqCst);
            }
            if (old == 0 || reclaim)
                && slot
                    .compare_exchange(old, v, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
            {
                if reclaim {
                    self.creating_count_dec();
                }
                return Some(Creating { i, v });
            }
        }
        self.creating_count_dec();
        None
    }

    /// Client: the creation of `c` has its pending counts (or gave up). Frees the slot only while
    /// it still holds this creation (not after a takeover).
    pub fn creating_end(&self, c: Creating) {
        if c.i < CREATING_N && self.a64(H_CREATING_SLOTS + c.i * 8).load(Ordering::SeqCst) == c.v {
            // the key goes first: a slot seen live with key 0 is waited for by every opener
            // (a takeover in between only loses the new owner's key, which is the same)
            self.a64(H_CREATING_KEYS + c.i * 8)
                .store(0, Ordering::SeqCst);
        }
        if c.i < CREATING_N
            && self
                .a64(H_CREATING_SLOTS + c.i * 8)
                .compare_exchange(c.v, 0, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
        {
            self.creating_count_dec();
        }
    }

    /// The count of creations in flight, one less, never below 0 (a forged count must not wrap:
    /// it only decides whether openers look at the slots).
    fn creating_count_dec(&self) {
        let c = self.a32(H_CREATING);
        let mut n = c.load(Ordering::SeqCst);
        while n != 0 {
            match c.compare_exchange_weak(n, n - 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return,
                Err(now) => n = now,
            }
        }
    }

    /// Client, the creator of `c`, once the name is made: the made file's key ([`pend_key`]).
    /// Written only while the slot still holds this creation (a takeover in between leaves 0).
    pub fn creating_set_key(&self, c: Creating, key: u64) {
        if c.i >= CREATING_N {
            return;
        }
        let slot = self.a64(H_CREATING_SLOTS + c.i * 8);
        let k = self.a64(H_CREATING_KEYS + c.i * 8);
        if slot.load(Ordering::SeqCst) == c.v {
            k.store(key, Ordering::SeqCst);
            if slot.load(Ordering::SeqCst) != c.v {
                k.store(0, Ordering::SeqCst);
            }
        }
    }

    /// Whether no creation in flight concerns any opener (every fresh slot counts, whatever its
    /// key). See [`Area::creations_settled_for`].
    pub fn creations_settled(&self, now_ms: u64) -> bool {
        self.creations_settled_for(now_ms, MS_MASK, 0)
    }

    /// Client, after an opener's own `open` (at `open_ms`) of the file with key `key` (0: any):
    /// whether no creation of that file is still in flight. A slot counts while fresh (see
    /// [`CREATING_STALE_MS`]), when it began no later than the open (a creation begun after it
    /// cannot have made the file the opener already had: its `O_EXCL` would have failed), and
    /// when its key is `key` or not known yet. One load when no creation is in flight.
    pub fn creations_settled_for(&self, now_ms: u64, open_ms: u64, key: u64) -> bool {
        if self.a32(H_CREATING).load(Ordering::SeqCst) == 0 {
            return true;
        }
        (0..CREATING_N).all(|i| {
            let v = self.a64(H_CREATING_SLOTS + i * 8).load(Ordering::SeqCst);
            if v == 0 || age_ms(now_ms, v) > CREATING_STALE_MS || v & MS_MASK > open_ms & MS_MASK {
                return true;
            }
            let k = self.a64(H_CREATING_KEYS + i * 8).load(Ordering::SeqCst);
            key != 0 && k != 0 && k != key
        })
    }

    /// Server: a gone process's creations in flight end with it.
    pub fn creating_region_gone(&self, region: usize) {
        for i in 0..CREATING_N {
            let slot = self.a64(H_CREATING_SLOTS + i * 8);
            let v = slot.load(Ordering::SeqCst);
            if v >> 48 == region as u64 + 1 {
                self.a64(H_CREATING_KEYS + i * 8).store(0, Ordering::SeqCst);
            }
            if v >> 48 == region as u64 + 1
                && slot
                    .compare_exchange(v, 0, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
            {
                self.creating_count_dec();
            }
        }
    }

    // ------------------------------------------------------------ the epoch

    /// Server: a request handler starts (before the queues are drained for it).
    pub fn epoch_enter(&self) {
        self.enter_at(H_EPOCH);
    }

    /// Server: the handler returned.
    pub fn epoch_leave(&self) {
        self.leave_at(H_EPOCH);
    }

    /// Server: a request handler starts (K4.6: the request epoch too).
    pub fn epoch_enter_req(&self) {
        self.enter_at(H_EPOCH_REQ);
        self.enter_at(H_EPOCH);
    }

    /// Server: the request handler returned.
    pub fn epoch_leave_req(&self) {
        self.leave_at(H_EPOCH);
        self.leave_at(H_EPOCH_REQ);
    }

    fn enter_at(&self, off: usize) {
        let e = self.a64(off);
        let v = e.load(Ordering::Relaxed);
        e.store(v | 1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
    }

    fn leave_at(&self, off: usize) {
        let e = self.a64(off);
        let v = e.load(Ordering::Relaxed);
        if v & 1 != 0 {
            e.store(v + 1, Ordering::Release);
        }
    }

    /// Client, after queuing: waits until no handler that may have started before the queuing is
    /// still running. False when `deadline` passes first (the caller withdraws).
    pub fn fence(&self, deadline: Deadline) -> bool {
        self.fence_at(H_EPOCH, deadline)
    }

    /// Client, after queuing an open (K4.6): waits only for a request handler that may have
    /// started before the queuing (the only place the server opens a name itself); the doorbell's
    /// drains of queued records do not count (a queued open counts in the pending table until the
    /// server has published it, and closes only take opens away).
    pub fn fence_req(&self, deadline: Deadline) -> bool {
        self.fence_at(H_EPOCH_REQ, deadline)
    }

    fn fence_at(&self, off: usize, deadline: Deadline) -> bool {
        fence(Ordering::SeqCst);
        let e = self.a64(off);
        let v = e.load(Ordering::SeqCst);
        if v & 1 == 0 {
            return true;
        }
        let mut i = 0u32;
        loop {
            if e.load(Ordering::Acquire) != v {
                return true;
            }
            if i < 64 {
                core::hint::spin_loop();
                i += 1;
            } else if deadline.passed() {
                return false;
            } else {
                // SAFETY: plain libc call.
                unsafe { libc::sched_yield() };
            }
        }
    }

    // ------------------------------------------------------------ the server's table

    fn srv_at(i: usize) -> usize {
        SRV_OFF + (i % SRV_N) * SRV_ENTRY
    }

    /// Server: sets the summary of `(dev, ino)` (`val` 0 removes it).
    pub fn srv_set(&self, dev: u64, ino: u64, val: u64) {
        if self.broken() {
            return;
        }
        let dev32 = dev as u32;
        let h = srv_hash(dev, ino);
        let mut found = None;
        let mut free = None;
        for p in 0..SRV_N {
            let e = Self::srv_at(h + p);
            if self.a32(e + 4).load(Ordering::Relaxed) == 0 {
                free = Some(h + p);
                break;
            }
            if self.a32(e).load(Ordering::Relaxed) == dev32
                && self.a64(e + 8).load(Ordering::Relaxed) == ino
            {
                found = Some(h + p);
                break;
            }
        }
        let seq = self.a64(H_SEQ);
        let s = seq.load(Ordering::Relaxed);
        match (found, val) {
            (None, 0) => {}
            // unchanged: the sequence stays (verify mode reads it as "nothing came or went")
            (Some(i), v)
                if v != 0 && self.a64(Self::srv_at(i) + 16).load(Ordering::Relaxed) == v => {}
            (Some(i), v) if v != 0 => {
                seq.store(s + 1, Ordering::Relaxed);
                fence(Ordering::Release);
                self.a64(Self::srv_at(i) + 16).store(v, Ordering::Relaxed);
                seq.store(s + 2, Ordering::Release);
            }
            (None, v) => {
                let count = self.a32(H_COUNT).load(Ordering::Relaxed) as usize;
                let Some(i) = free.filter(|_| count < SRV_N * 3 / 4) else {
                    // full: from now on no process opens locally
                    self.set_broken();
                    return;
                };
                let e = Self::srv_at(i);
                seq.store(s + 1, Ordering::Relaxed);
                fence(Ordering::Release);
                self.a32(e).store(dev32, Ordering::Relaxed);
                self.a64(e + 8).store(ino, Ordering::Relaxed);
                self.a64(e + 16).store(v, Ordering::Relaxed);
                self.a32(e + 4).store(1, Ordering::Relaxed);
                seq.store(s + 2, Ordering::Release);
                self.a32(H_COUNT).store(count as u32 + 1, Ordering::Relaxed);
            }
            (Some(i), _) => {
                // remove with a backward shift (no tombstones)
                seq.store(s + 1, Ordering::Relaxed);
                fence(Ordering::Release);
                let mut hole = i;
                let mut j = i;
                loop {
                    j += 1;
                    let ej = Self::srv_at(j);
                    if self.a32(ej + 4).load(Ordering::Relaxed) == 0 {
                        break;
                    }
                    let home = srv_hash(
                        self.a32(ej).load(Ordering::Relaxed) as u64,
                        self.a64(ej + 8).load(Ordering::Relaxed),
                    ) % SRV_N;
                    // j's entry may move to the hole when its home is not in (hole, j]
                    let (hm, jm) = (hole % SRV_N, j % SRV_N);
                    let in_between = if hm <= jm {
                        hm < home && home <= jm
                    } else {
                        hm < home || home <= jm
                    };
                    if !in_between {
                        let eh = Self::srv_at(hole);
                        self.a32(eh)
                            .store(self.a32(ej).load(Ordering::Relaxed), Ordering::Relaxed);
                        self.a64(eh + 8)
                            .store(self.a64(ej + 8).load(Ordering::Relaxed), Ordering::Relaxed);
                        self.a64(eh + 16)
                            .store(self.a64(ej + 16).load(Ordering::Relaxed), Ordering::Relaxed);
                        hole = j;
                    }
                }
                let eh = Self::srv_at(hole);
                self.a32(eh + 4).store(0, Ordering::Relaxed);
                self.a32(eh).store(0, Ordering::Relaxed);
                self.a64(eh + 8).store(0, Ordering::Relaxed);
                self.a64(eh + 16).store(0, Ordering::Relaxed);
                seq.store(s + 2, Ordering::Release);
                self.a32(H_COUNT).store(
                    self.a32(H_COUNT).load(Ordering::Relaxed).saturating_sub(1),
                    Ordering::Relaxed,
                );
            }
        }
    }

    /// Client: the server's summary of `(dev, ino)` (`Srv::NONE` when it has no entry); None when
    /// no consistent read was possible.
    pub fn srv_get(&self, dev: u64, ino: u64) -> Option<Srv> {
        let dev32 = dev as u32;
        let h = srv_hash(dev, ino);
        let seq = self.a64(H_SEQ);
        for _ in 0..1000 {
            let s1 = seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                core::hint::spin_loop();
                continue;
            }
            let mut val = 0;
            for p in 0..SRV_N {
                let e = Self::srv_at(h + p);
                if self.a32(e + 4).load(Ordering::Relaxed) == 0 {
                    break;
                }
                if self.a32(e).load(Ordering::Relaxed) == dev32
                    && self.a64(e + 8).load(Ordering::Relaxed) == ino
                {
                    val = self.a64(e + 16).load(Ordering::Relaxed);
                    break;
                }
            }
            fence(Ordering::Acquire);
            if seq.load(Ordering::Relaxed) == s1 {
                return Some(if val == 0 {
                    Srv::NONE
                } else {
                    Srv::unpack(val)
                });
            }
        }
        None
    }

    // ------------------------------------------------------------ the pending table

    fn pend_at(i: usize) -> usize {
        PEND_OFF + (i % PEND_N) * PEND_ENTRY
    }

    /// Client: adds `contrib` (non-zero) to the pending counts of `key`. Returns the entry's index
    /// and what the other pending opens of the inode counted before (this add excluded), or None
    /// (no room, or too many: the caller takes the request path; nothing was added).
    pub fn pend_add(&self, key: u64, contrib: u64) -> Option<(usize, Pend)> {
        debug_assert!(key != 0 && contrib != 0);
        let h = (key >> 20) as usize;
        for _attempt in 0..8 {
            // an entry of this key, else a free one, else one nobody counts in any more
            let mut slot = None;
            for p in 0..PEND_WINDOW {
                let e = Self::pend_at(h + p);
                if self.a64(e).load(Ordering::Acquire) == key {
                    slot = Some(h + p);
                    break;
                }
            }
            if slot.is_none() {
                for p in 0..PEND_WINDOW {
                    let e = Self::pend_at(h + p);
                    let k = self.a64(e).load(Ordering::Acquire);
                    let free = k == 0 || self.a64(e + 8).load(Ordering::Acquire) == 0;
                    if free
                        && self
                            .a64(e)
                            .compare_exchange(k, key, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                    {
                        slot = Some(h + p);
                        break;
                    }
                }
            }
            let i = slot? % PEND_N;
            let e = Self::pend_at(i);
            let old = self.a64(e + 8).fetch_add(contrib, Ordering::SeqCst);
            if self.a64(e).load(Ordering::SeqCst) != key {
                // the entry was taken for another inode meanwhile: undo, try again
                self.a64(e + 8).fetch_sub(contrib, Ordering::SeqCst);
                continue;
            }
            // other entries of the same key (two processes may have made one each)
            let mut seen = Pend::unpack(old);
            for p in 0..PEND_WINDOW {
                let j = (h + p) % PEND_N;
                let ej = Self::pend_at(j);
                if j != i && self.a64(ej).load(Ordering::SeqCst) == key {
                    seen = seen.plus(Pend::unpack(self.a64(ej + 8).load(Ordering::SeqCst)));
                }
            }
            if seen.plus(Pend::unpack(contrib)).saturated() {
                self.a64(e + 8).fetch_sub(contrib, Ordering::SeqCst);
                return None;
            }
            return Some((i, seen));
        }
        None
    }

    /// Client or server: takes `contrib` back from entry `slot`.
    pub fn pend_sub(&self, slot: usize, contrib: u64) {
        if slot < PEND_N && contrib != 0 {
            self.a64(Self::pend_at(slot) + 8)
                .fetch_sub(contrib, Ordering::SeqCst);
        }
    }

    /// The current pending counts of `key` (every entry of it).
    pub fn pend_get(&self, key: u64) -> Pend {
        let h = (key >> 20) as usize;
        let mut seen = Pend::default();
        for p in 0..PEND_WINDOW {
            let e = Self::pend_at(h + p);
            if self.a64(e).load(Ordering::SeqCst) == key {
                seen = seen.plus(Pend::unpack(self.a64(e + 8).load(Ordering::SeqCst)));
            }
        }
        seen
    }

    // ------------------------------------------------------------ name slots

    fn bits(&self, region: usize) -> &AtomicU32 {
        self.a32(BITS_OFF + region * 8)
    }

    /// Client: how many of `region`'s name slots wait for the server.
    pub fn names_in_use(&self, region: usize) -> u32 {
        if region >= REGIONS {
            return 0;
        }
        self.bits(region).load(Ordering::Relaxed).count_ones()
    }

    fn name_off(region: usize, slot: usize) -> usize {
        NAMES_OFF + (region * NAME_SLOTS + slot) * NAME_SIZE
    }

    /// Client: takes a free name slot of `region` and writes `unix` and `nt` into it.
    pub fn name_put(&self, region: usize, unix: &[u8], nt: &[u8]) -> Option<usize> {
        if region >= REGIONS || unix.len() > UNIX_MAX || nt.len() > NT_MAX {
            return None;
        }
        let bits = self.bits(region);
        let slot = loop {
            let b = bits.load(Ordering::Acquire);
            if b == u32::MAX {
                return None;
            }
            let s = (!b).trailing_zeros() as usize;
            if bits
                .compare_exchange(b, b | 1 << s, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break s;
            }
        };
        let off = Self::name_off(region, slot);
        // SAFETY: the slot is ours until the server frees it; inside the area.
        unsafe {
            let p = self.base.add(off);
            core::ptr::copy_nonoverlapping((unix.len() as u32).to_le_bytes().as_ptr(), p, 4);
            core::ptr::copy_nonoverlapping((nt.len() as u32).to_le_bytes().as_ptr(), p.add(4), 4);
            core::ptr::copy_nonoverlapping(unix.as_ptr(), p.add(8), unix.len());
            core::ptr::copy_nonoverlapping(nt.as_ptr(), p.add(8 + unix.len()), nt.len());
        }
        fence(Ordering::Release);
        Some(slot)
    }

    /// Server: copies slot `slot` of `region` out: (Unix name, NT name) lengths written into the
    /// buffers. None for an invalid slot or lengths.
    pub fn name_get(
        &self,
        region: usize,
        slot: usize,
        unix: &mut [u8; UNIX_MAX + 1],
        nt: &mut [u8; NT_MAX],
    ) -> Option<(usize, usize)> {
        if region >= REGIONS || slot >= NAME_SLOTS {
            return None;
        }
        fence(Ordering::Acquire);
        let off = Self::name_off(region, slot);
        let mut w = [0u8; 8];
        // SAFETY: inside the area; the contents are checked below.
        unsafe { core::ptr::copy_nonoverlapping(self.base.add(off), w.as_mut_ptr(), 8) };
        let ul = u32::from_le_bytes([w[0], w[1], w[2], w[3]]) as usize;
        let nl = u32::from_le_bytes([w[4], w[5], w[6], w[7]]) as usize;
        if ul == 0 || ul > UNIX_MAX || nl > NT_MAX || !nl.is_multiple_of(2) {
            return None;
        }
        // SAFETY: bounded copies inside the slot.
        unsafe {
            core::ptr::copy_nonoverlapping(self.base.add(off + 8), unix.as_mut_ptr(), ul);
            core::ptr::copy_nonoverlapping(self.base.add(off + 8 + ul), nt.as_mut_ptr(), nl);
        }
        unix[ul] = 0;
        if unix[..ul].contains(&0) {
            return None;
        }
        Some((ul, nl))
    }

    /// Server: records how the op 6 record of `region` with name slot `slot` and descriptor tag
    /// `tag` was applied (before the slot is freed).
    pub fn result_set(&self, region: usize, slot: usize, tag: u32, outcome: u32) {
        if region < REGIONS && slot < NAME_SLOTS {
            self.a64(RES_OFF + (region * NAME_SLOTS + slot) * 8).store(
                (tag as u64) << 8 | (outcome & 0xff) as u64,
                Ordering::SeqCst,
            );
        }
    }

    /// Client: the outcome of this process's record with `slot` and `tag`, None while it is not
    /// applied (or the slot was reused since: unknown).
    pub fn result(&self, region: usize, slot: usize, tag: u32) -> Option<u32> {
        if region >= REGIONS || slot >= NAME_SLOTS {
            return None;
        }
        let v = self
            .a64(RES_OFF + (region * NAME_SLOTS + slot) * 8)
            .load(Ordering::SeqCst);
        (v >> 8 == tag as u64).then_some((v & 0xff) as u32)
    }

    // ------------------------------------------------------------ console modes (K4.5)

    fn con_at(i: usize) -> usize {
        CON_OFF + (i % CON_N) * CON_ENTRY
    }

    fn con_home(obj: u64) -> usize {
        (obj.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) as usize
    }

    /// Server: the entry of the console object with identity `obj`: of `kind` with `mode` while
    /// `known`, else removed (a mode change is queued, the object goes). False when the table has
    /// no room (the object then takes the request path).
    pub fn con_set(&self, kind: u32, obj: u64, mode: u32, known: bool) -> bool {
        if obj <= 1 {
            return false;
        }
        let h = Self::con_home(obj);
        let mut free = None;
        let mut found = None;
        for p in 0..CON_WINDOW {
            let e = Self::con_at(h + p);
            let o = self.a64(e + 8).load(Ordering::Relaxed);
            if o == obj {
                found = Some(e);
                break;
            }
            if o <= 1 && free.is_none() {
                free = Some(e);
            }
        }
        let write = |e: usize, o: u64, k: u32, m: u32| {
            let w = self.a64(e);
            let seq = (w.load(Ordering::Relaxed) as u32 & 0xff_ffff) | 1;
            w.store(seq as u64, Ordering::Relaxed);
            fence(Ordering::Release);
            self.a64(e + 8).store(o, Ordering::Relaxed);
            let next = seq.wrapping_add(1) & 0xff_ffff;
            w.store(
                next as u64 | ((k & 0xff) as u64) << 24 | (m as u64) << 32,
                Ordering::Release,
            );
        };
        match (found, known) {
            (Some(e), true) => write(e, obj, kind, mode),
            (Some(e), false) => write(e, 1, 0, 0),
            (None, true) => match free {
                Some(e) => write(e, obj, kind, mode),
                None => return false,
            },
            (None, false) => {}
        }
        true
    }

    /// Server: the console of the process with K2 region `region` (its identity, 0 none).
    pub fn con_proc_set(&self, region: usize, console: u64) {
        if region < REGIONS {
            self.a64(CONPROC_OFF + region * 8)
                .store(console, Ordering::SeqCst);
        }
    }

    /// Client: this process's console (identity), None when it has none or it is not published.
    pub fn con_proc(&self, region: usize) -> Option<u64> {
        if region >= REGIONS {
            return None;
        }
        let c = self.a64(CONPROC_OFF + region * 8).load(Ordering::SeqCst);
        (c > 1).then_some(c)
    }

    /// Client: the published (kind, mode) of the console object with identity `obj` (None: not
    /// known).
    pub fn con_get(&self, obj: u64) -> Option<(u32, u32)> {
        self.con_get_seq(obj).map(|(k, m, _)| (k, m))
    }

    /// Client: as [`Area::con_get`], with a token of the entry (its slot and sequence: it changes
    /// with every write of the entry, and differs between entries).
    pub fn con_get_seq(&self, obj: u64) -> Option<(u32, u32, u32)> {
        if obj <= 1 {
            return None;
        }
        let h = Self::con_home(obj);
        for p in 0..CON_WINDOW {
            let e = Self::con_at(h + p);
            let w1 = self.a64(e).load(Ordering::Acquire);
            let o = self.a64(e + 8).load(Ordering::Relaxed);
            fence(Ordering::Acquire);
            let w2 = self.a64(e).load(Ordering::Relaxed);
            if w1 != w2 || w1 & 1 != 0 {
                // being written: the request path
                return None;
            }
            if o == obj {
                // the token: the entry's slot (10 bits) and its sequence's low 22 bits
                let slot = ((h + p) % CON_N) as u32;
                return Some((
                    (w1 >> 24) as u32 & 0xff,
                    (w1 >> 32) as u32,
                    slot << 22 | (w1 as u32 & 0x3f_ffff),
                ));
            }
            if o == 0 {
                return None;
            }
        }
        None
    }

    /// Frees name slot `slot` of `region` (server after applying; client when it did not queue).
    pub fn name_free(&self, region: usize, slot: usize) {
        if region < REGIONS && slot < NAME_SLOTS {
            self.bits(region).fetch_and(!(1 << slot), Ordering::AcqRel);
        }
    }

    /// Server: the region's process is gone (its slots are free again).
    pub fn region_reset(&self, region: usize) {
        if region < REGIONS {
            // the outcomes first: a process that gets the region next must not find the gone
            // one's (its slots and tags start over)
            for slot in 0..NAME_SLOTS {
                self.a64(RES_OFF + (region * NAME_SLOTS + slot) * 8)
                    .store(0, Ordering::SeqCst);
            }
            self.con_proc_set(region, 0);
            self.creating_region_gone(region);
            self.bits(region).store(0, Ordering::Release);
        }
    }

    /// The server table's sequence (it changes with every change of a summary).
    pub fn seq(&self) -> u64 {
        self.a64(H_SEQ).load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    fn area() -> (Vec<u64>, Area) {
        let mut v = std::vec![0u64; SIZE / 8];
        let a = Area {
            base: v.as_mut_ptr().cast(),
        };
        a.format();
        (v, a)
    }

    /// Wine's check_sharing, over a list of existing opens (access, sharing).
    fn wine(access: u32, sharing: u32, existing: &[(u32, u32)]) -> bool {
        let mut es = 7;
        let mut ea = 0;
        for &(a, s) in existing {
            if a & ALL_ACCESS != 0 {
                es &= s;
            }
            ea |= a;
        }
        if (access & READ_ACCESS != 0 && es & SHARE_READ == 0)
            || (access & WRITE_ACCESS != 0 && es & SHARE_WRITE == 0)
            || (access & DELETE != 0 && es & SHARE_DELETE == 0)
        {
            return false;
        }
        if (ea & MAPPING_WRITE != 0 && sharing & SHARE_WRITE == 0)
            || (ea & MAPPING_IMAGE != 0 && access & FILE_WRITE_DATA != 0)
        {
            return false;
        }
        if access & ALL_ACCESS == 0 {
            return true;
        }
        !((ea & READ_ACCESS != 0 && sharing & SHARE_READ == 0)
            || (ea & WRITE_ACCESS != 0 && sharing & SHARE_WRITE == 0)
            || (ea & DELETE != 0 && sharing & SHARE_DELETE == 0))
    }

    fn srv_of(existing: &[(u32, u32)]) -> Srv {
        let mut s = Srv::NONE;
        for &(a, sh) in existing {
            s.open = true;
            s.access |= a;
            if a & ALL_ACCESS != 0 {
                s.share &= sh;
            }
        }
        s
    }

    fn pend_of(existing: &[(u32, u32)]) -> Pend {
        existing.iter().fold(Pend::default(), |p, &(a, s)| {
            p.plus(Pend::unpack(Pend::contrib(a, s)))
        })
    }

    const ACCESSES: [u32; 10] = [
        0,
        0x80,           // read attributes
        0x0010_0000,    // synchronize
        1,              // read data
        0x20,           // execute
        2,              // write data
        4,              // append
        DELETE,         // delete
        1 | 2 | DELETE, // all three
        MAPPING_WRITE | MAPPING_ACCESS | 1 | 2,
    ];

    #[test]
    fn the_check_is_wines_over_server_and_pending_opens() {
        // every pair of earlier opens, split between server and pending in every way
        let mut n = 0;
        for &a1 in &ACCESSES {
            for s1 in 0..8 {
                for &a2 in &ACCESSES[..9] {
                    for s2 in 0..8 {
                        let existing = [(a1, s1), (a2, s2)];
                        for &a in &ACCESSES[..9] {
                            for s in 0..8 {
                                let want = wine(a, s, &existing);
                                // both on the server
                                assert_eq!(shares(a, s, srv_of(&existing), Pend::default()), want);
                                // the second pending (pending opens never map)
                                assert_eq!(
                                    shares(a, s, srv_of(&existing[..1]), pend_of(&existing[1..])),
                                    want,
                                    "a1 {a1:x} s1 {s1} a2 {a2:x} s2 {s2} a {a:x} s {s}"
                                );
                                // both pending when neither maps
                                if a1 & MAPPING_ACCESS == 0 {
                                    assert_eq!(shares(a, s, Srv::NONE, pend_of(&existing)), want);
                                }
                                n += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(n > 100_000);
    }

    #[test]
    fn server_table_set_get_remove() {
        let (_v, a) = area();
        assert_eq!(a.srv_get(1, 2), Some(Srv::NONE));
        let s = Srv {
            access: 0x12_0089,
            share: 5,
            open: true,
            unlink: false,
        };
        a.srv_set(1, 2, s.pack());
        assert_eq!(a.srv_get(1, 2), Some(s));
        assert_eq!(a.srv_get(1, 3), Some(Srv::NONE));
        assert_eq!(a.srv_get(2, 2), Some(Srv::NONE));
        // many entries, removals keep every other one findable (backward shift)
        for i in 0..5000u64 {
            a.srv_set(
                7,
                i * 16384,
                Srv {
                    open: true,
                    ..Srv::NONE
                }
                .pack()
                    | i,
            );
        }
        for i in (0..5000u64).step_by(3) {
            a.srv_set(7, i * 16384, 0);
        }
        for i in 0..5000u64 {
            let got = a.srv_get(7, i * 16384).unwrap();
            if i % 3 == 0 {
                assert_eq!(got, Srv::NONE, "{i}");
            } else {
                assert!(got.open && got.access == i as u32, "{i}");
            }
        }
        assert!(!a.broken());
        a.srv_set(1, 2, 0);
        assert_eq!(a.srv_get(1, 2), Some(Srv::NONE));
    }

    #[test]
    fn creations_in_flight() {
        let (_v, a) = area();
        assert!(a.creations_settled(1000));
        let s1 = a.creating_begin(3, 1000).unwrap();
        let s2 = a.creating_begin(4, 1010).unwrap();
        assert_ne!(s1, s2);
        assert!(!a.creations_settled(1020));
        a.creating_end(s1);
        assert!(!a.creations_settled(1020), "region 4's creation still runs");
        // a slot left by a stopped creator goes stale
        assert!(a.creations_settled(1010 + CREATING_STALE_MS + 1));
        // a gone process's creations end with it; ending twice counts once
        a.creating_region_gone(4);
        assert!(a.creations_settled(1020));
        a.creating_end(s2);
        assert_eq!(a.a32(H_CREATING).load(Ordering::SeqCst), 0);
        // all slots busy: no local creation
        let all: Vec<Creating> = (0..CREATING_N)
            .map(|_| a.creating_begin(1, 5).unwrap())
            .collect();
        assert!(a.creating_begin(1, 5).is_none());
        assert_eq!(a.a32(H_CREATING).load(Ordering::SeqCst), CREATING_N as u32);
        for i in all {
            a.creating_end(i);
        }
        assert!(a.creations_settled(5));
        // the umask is published by the server
        assert_eq!(a.umask(), None);
        a.set_umask(0o022);
        assert_eq!(a.umask(), Some(0o022));
    }

    #[test]
    fn only_opens_of_the_file_being_created_wait() {
        // unrelated opens never wait for a creation, and an open made before a
        // creation began never waits for it
        let (_v, a) = area();
        let mine = pend_key(1, 42);
        let other = pend_key(1, 43);
        let c = a.creating_begin(2, 100).unwrap();
        // the key is not known yet (between the slot and the made file's fstat): every open waits
        assert!(!a.creations_settled_for(100, 100, other));
        assert!(!a.creations_settled_for(100, 100, mine));
        // an open made before the creation began cannot have opened its file
        assert!(a.creations_settled_for(100, 99, mine));
        a.creating_set_key(c, mine);
        assert!(
            a.creations_settled_for(100, 100, other),
            "another file's open goes on"
        );
        assert!(
            !a.creations_settled_for(100, 100, mine),
            "an open of the new file waits"
        );
        assert!(!a.creations_settled_for(100, 100, 0), "key 0: any file");
        assert!(!a.creations_settled(100));
        // stale: nobody waits
        assert!(a.creations_settled_for(101 + CREATING_STALE_MS, 100, mine));
        // the key goes with the slot; a reused slot starts unknown again
        a.creating_end(c);
        assert!(a.creations_settled_for(100, 100, mine));
        let d = a.creating_begin(3, 200).unwrap();
        assert_eq!(d.to_words()[0], c.to_words()[0], "the same slot");
        assert!(
            !a.creations_settled_for(200, 200, other),
            "no key left over"
        );
        // a late key from the slot's previous owner is not written
        a.creating_set_key(c, other);
        assert!(!a.creations_settled_for(200, 200, mine));
        a.creating_end(d);
        // a taken-over slot loses the old creator's key
        let lost = a.creating_begin(4, 300).unwrap();
        a.creating_set_key(lost, other);
        let mut rest: Vec<Creating> = (1..CREATING_N)
            .map(|_| a.creating_begin(1, 300).unwrap())
            .collect();
        for r in &rest {
            a.creating_set_key(*r, other);
        }
        let new = a.creating_begin(5, 301 + CREATING_RECLAIM_MS).unwrap();
        assert!(!a.creations_settled_for(
            301 + CREATING_RECLAIM_MS,
            301 + CREATING_RECLAIM_MS,
            mine
        ));
        rest.push(new);
        rest.push(lost);
        for r in rest {
            a.creating_end(r);
        }
        // a gone process's slots and keys go
        let g = a.creating_begin(6, 400).unwrap();
        a.creating_set_key(g, mine);
        a.creating_region_gone(5);
        assert!(
            !a.creations_settled_for(400, 400, mine),
            "region 5 is not region 6"
        );
        a.creating_region_gone(6);
        assert!(a.creations_settled_for(400, 400, mine));
    }

    #[test]
    fn creation_slots_are_reclaimed_and_counts_never_wrap() {
        let (_v, a) = area();
        // a creator that never ends its slot (it can no longer: the review's terminated thread)
        let lost = a.creating_begin(2, 100).unwrap();
        assert!(!lost.stale(100 + CREATING_STALE_MS));
        assert!(
            lost.stale(100 + CREATING_STALE_MS + 1),
            "the creator sees what openers see"
        );
        // fresh for an opener until it goes stale, then ignored
        assert!(!a.creations_settled(100 + CREATING_STALE_MS));
        assert!(a.creations_settled(100 + CREATING_STALE_MS + 1));
        // fill every other slot: the lost one is taken over only once it is old enough
        let mut held: Vec<Creating> = (1..CREATING_N)
            .map(|_| a.creating_begin(1, 200).unwrap())
            .collect();
        assert!(a.creating_begin(1, 100 + CREATING_RECLAIM_MS).is_none());
        let new = a.creating_begin(5, 100 + CREATING_RECLAIM_MS + 1).unwrap();
        assert_eq!(a.a32(H_CREATING).load(Ordering::SeqCst), CREATING_N as u32);
        // the lost creator's late end does not free the new owner's slot
        a.creating_end(lost);
        assert!(!a.creations_settled(100 + CREATING_RECLAIM_MS + 2));
        assert_eq!(a.a32(H_CREATING).load(Ordering::SeqCst), CREATING_N as u32);
        held.push(new);
        for c in held {
            a.creating_end(c);
        }
        assert_eq!(a.a32(H_CREATING).load(Ordering::SeqCst), 0);
        // a forged count of 0 under live slots: ends stop at 0 instead of wrapping
        let c = a.creating_begin(3, 50).unwrap();
        a.a32(H_CREATING).store(0, Ordering::SeqCst);
        a.creating_end(c);
        a.creating_region_gone(3);
        assert_eq!(a.a32(H_CREATING).load(Ordering::SeqCst), 0);
        // and a forged slot with no count is still ignored once stale, cleared with its region
        a.a64(H_CREATING_SLOTS)
            .store((7 << 48) | 10, Ordering::SeqCst);
        a.a32(H_CREATING).store(1, Ordering::SeqCst);
        assert!(!a.creations_settled(20));
        a.creating_region_gone(6);
        assert_eq!(a.a32(H_CREATING).load(Ordering::SeqCst), 0);
        assert!(a.creations_settled(20));
    }

    #[test]
    fn a_full_server_table_stops_local_opens() {
        let (_v, a) = area();
        for i in 0..(SRV_N as u64) {
            a.srv_set(
                1,
                i,
                Srv {
                    open: true,
                    ..Srv::NONE
                }
                .pack(),
            );
        }
        assert!(a.broken());
    }

    #[test]
    fn pending_adds_see_earlier_ones() {
        let (_v, a) = area();
        let k = pend_key(5, 77);
        let r = Pend::contrib(1, 1);
        let w = Pend::contrib(2, 7);
        let (i, before) = a.pend_add(k, r).unwrap();
        assert_eq!(before, Pend::default());
        let (j, before) = a.pend_add(k, w).unwrap();
        assert_eq!(i, j);
        assert!(
            !shares(2, 7, Srv::NONE, before),
            "a writer after a reader that denies write"
        );
        a.pend_sub(i, r);
        a.pend_sub(j, w);
        assert_eq!(a.pend_get(k), Pend::default());
        // another key reuses the entry once nobody counts in it
        let k2 = pend_key(5, 78);
        let (i2, _) = a.pend_add(k2, r).unwrap();
        assert!(a.pend_get(k2).n[0] == 1);
        a.pend_sub(i2, r);
        assert_eq!(
            Pend::contrib(0x80, 0),
            0,
            "attribute-only opens take no part"
        );
    }

    #[test]
    fn pending_mappings_are_counted_apart() {
        // K5.6 review F1: a data section made in a process counts as a pending mapping until the
        // server applied its record; it takes no part in the share check, and its 4-bit field
        // neither spills into nor takes from the six open counters
        let (_v, a) = area();
        let k = pend_key(3, 33);
        let m = Pend::map_contrib();
        let (i, before) = a.pend_add(k, m).unwrap();
        assert_eq!(before, Pend::default());
        let p = a.pend_get(k);
        assert_eq!(p.n[MAP], 1);
        assert_eq!(&p.n[..MAP], &[0; 6]);
        assert!(
            shares(7, 0, Srv::NONE, p),
            "a mapping does not deny sharing"
        );
        let w = Pend::contrib(2, 7);
        let (j, seen) = a.pend_add(k, w).unwrap();
        assert_eq!(
            seen.n[MAP], 1,
            "an overwrite registered later sees the mapping"
        );
        assert_eq!(Pend::unpack(Pend::contrib(2, 7) | m).n[1], 1);
        // the field saturates well before it could carry out of the word
        let mut held = vec![];
        while let Some((e, _)) = a.pend_add(k, m) {
            held.push(e);
            assert!(held.len() < 16);
        }
        assert_eq!(held.len() + 1, MAP_LIMIT as usize - 1);
        assert_eq!(a.pend_get(k).n[MAP], MAP_LIMIT - 1);
        for e in held {
            a.pend_sub(e, m);
        }
        a.pend_sub(i, m);
        a.pend_sub(j, w);
        assert_eq!(a.pend_get(k), Pend::default());
    }

    #[test]
    fn duplicate_entries_of_one_key_are_summed() {
        let (_v, a) = area();
        let k = pend_key(9, 9);
        let h = (k >> 20) as usize;
        // a second entry of the same key further along the window (as two racing inserts make)
        let e1 = Area::pend_at(h);
        let e2 = Area::pend_at(h + 3);
        a.a64(e1).store(k, Ordering::SeqCst);
        a.a64(e1 + 8).store(Pend::contrib(1, 1), Ordering::SeqCst);
        a.a64(e2).store(k, Ordering::SeqCst);
        a.a64(e2 + 8).store(Pend::contrib(2, 7), Ordering::SeqCst);
        let (_, before) = a.pend_add(k, Pend::contrib(1, 7)).unwrap();
        assert_eq!(before.n[0], 1);
        assert_eq!(before.n[1], 1);
        assert_eq!(before.n[4], 1);
    }

    #[test]
    fn racing_opens_one_wins() {
        // 8 threads add a conflicting open (read data, sharing read only) to one inode; each
        // keeps it only when nobody counted before it: at most one keeps it at a time
        let (_v, a) = area();
        let base = a.base as usize;
        let k = pend_key(3, 3);
        let kept = std::sync::Arc::new(AtomicU32::new(0));
        let mut ts = Vec::new();
        for _ in 0..8 {
            let kept = kept.clone();
            ts.push(std::thread::spawn(move || {
                let a = Area {
                    base: base as *mut u8,
                };
                let c = Pend::contrib(1 | 2, 1);
                for _ in 0..2000 {
                    let (i, before) = a.pend_add(k, c).unwrap();
                    if shares(1 | 2, 1, Srv::NONE, before) {
                        assert_eq!(kept.fetch_add(1, Ordering::SeqCst), 0, "two kept at once");
                        kept.fetch_sub(1, Ordering::SeqCst);
                    }
                    a.pend_sub(i, c);
                }
            }));
        }
        for t in ts {
            t.join().unwrap();
        }
        assert_eq!(a.pend_get(k), Pend::default());
    }

    #[test]
    fn names_travel_and_free() {
        let (_v, a) = area();
        let s = a.name_put(4, b"/tmp/a b", &[b'a', 0, b'b', 0]).unwrap();
        let mut u = [0u8; UNIX_MAX + 1];
        let mut n = [0u8; NT_MAX];
        assert_eq!(a.name_get(4, s, &mut u, &mut n), Some((8, 4)));
        assert_eq!(&u[..8], b"/tmp/a b");
        assert_eq!(&n[..4], &[b'a', 0, b'b', 0]);
        let mut taken = std::vec![s];
        while let Some(t) = a.name_put(4, b"/x", &[]) {
            taken.push(t);
        }
        assert_eq!(taken.len(), NAME_SLOTS);
        a.name_free(4, s);
        assert_eq!(a.name_put(4, b"/y", &[]), Some(s));
        assert!(a.name_put(4, &[b'x'; UNIX_MAX + 1], &[]).is_none());
        assert!(a.name_get(4, NAME_SLOTS, &mut u, &mut n).is_none());
        a.region_reset(4);
        assert!(a.name_put(4, b"/z", &[]).is_some());
    }

    #[test]
    fn outcomes_are_found_by_slot_and_tag() {
        let (_v, a) = area();
        assert_eq!(a.result(3, 5, 77), None, "not applied yet");
        a.result_set(3, 5, 77, outcome::CLEAN);
        assert_eq!(a.result(3, 5, 77), Some(outcome::CLEAN));
        assert_eq!(a.result(3, 5, 78), None, "another record's tag");
        assert_eq!(a.result(3, 6, 77), None);
        a.result_set(3, 5, 78, outcome::FORCED);
        assert_eq!(a.result(3, 5, 77), None, "the slot was reused");
        assert_eq!(a.result(3, 5, 78), Some(outcome::FORCED));
        a.result_set(REGIONS, 0, 1, outcome::FAILED);
        assert_eq!(a.result(REGIONS, 0, 1), None, "out of range");
        assert_eq!(a.result(0, NAME_SLOTS, 1), None);
    }

    #[test]
    fn a_reused_region_keeps_no_outcomes() {
        // a relaunched process gets the gone one's region; its first open takes slot 0 again
        let (_v, a) = area();
        a.result_set(9, 0, 1, outcome::CLEAN);
        a.result_set(9, 31, 5, outcome::FAILED);
        a.result_set(10, 0, 1, outcome::FORCED);
        a.region_reset(9);
        assert_eq!(a.result(9, 0, 1), None);
        assert_eq!(a.result(9, 31, 5), None);
        assert_eq!(
            a.result(10, 0, 1),
            Some(outcome::FORCED),
            "other regions keep theirs"
        );
    }

    #[test]
    fn console_modes_by_identity() {
        let (_v, a) = area();
        let b = con::BUFFER;
        assert_eq!(a.con_get(0x1234_5000), None);
        assert!(a.con_set(b, 0x1234_5000, 7, true));
        assert_eq!(a.con_get(0x1234_5000), Some((b, 7)));
        assert!(a.con_set(b, 0x1234_5000, 3, true));
        assert_eq!(a.con_get(0x1234_5000), Some((b, 3)));
        // a mode change queued: not known until conhost did it
        assert!(a.con_set(b, 0x1234_5000, 0, false));
        assert_eq!(a.con_get(0x1234_5000), None);
        // a removed entry is reused; others are found past it
        assert!(a.con_set(con::CONSOLE, 0x9999_0000, 1, true));
        assert!(a.con_set(b, 0x1234_5000, 5, true));
        assert_eq!(a.con_get(0x1234_5000), Some((b, 5)));
        assert_eq!(a.con_get(0x9999_0000), Some((con::CONSOLE, 1)));
        // the window fills: the request path, nothing wrong published
        let mut placed = 0;
        for i in 0..(CON_N as u64 * 2) {
            placed += a.con_set(b, 0x10_0000 + i * 0x1000, i as u32, true) as u32;
        }
        assert!(placed > 0);
        for i in 0..(CON_N as u64 * 2) {
            let got = a.con_get(0x10_0000 + i * 0x1000);
            assert!(got.is_none() || got == Some((b, i as u32)));
        }
        assert_eq!(a.con_get(0), None);
        assert_eq!(a.con_get(1), None);
        // a process's console, cleared with its region
        assert_eq!(a.con_proc(3), None);
        a.con_proc_set(3, 0x9999_0000);
        assert_eq!(a.con_proc(3), Some(0x9999_0000));
        a.region_reset(3);
        assert_eq!(a.con_proc(3), None);
    }

    #[test]
    fn the_epoch_lets_a_client_pass_only_after_the_handler() {
        let (_v, a) = area();
        assert!(a.fence(Deadline::after_ms(1)), "idle server");
        a.epoch_enter();
        assert!(!a.fence(Deadline::after_ms(2)), "a handler runs");
        a.epoch_leave();
        assert!(a.fence(Deadline::after_ms(1)));
        a.epoch_enter();
        let base = a.base as usize;
        let t = std::thread::spawn(move || {
            let a = Area {
                base: base as *mut u8,
            };
            a.fence(Deadline::after_ms(60_000))
        });
        std::thread::sleep(std::time::Duration::from_millis(20));
        a.epoch_leave();
        assert!(t.join().unwrap());
    }
}
