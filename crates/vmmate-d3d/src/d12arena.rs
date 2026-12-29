//! Command allocator arenas for native D3D12 lists (docs/designs/d3d12-mtl4.md §5.3,
//! §13.1 H2): the memory a closed list's Cmd12 records live in, which the executor reads in place.
//!
//! - A [`Page`] is 64 KiB at a stable address. A record never spans two pages, so a list is a few
//!   byte ranges ([`ArenaRange`]), sent with its `Ext::ListClosed`.
//! - An [`AllocArena`] is one ID3D12CommandAllocator's memory: the pages of its current epoch,
//!   filled list after list, and its retired pages. A Reset starts a new epoch; when the executor
//!   saw any list of the old one, the old pages wait until the executor stores the new epoch in
//!   the allocator's acknowledgement word (`Ext::AllocReset`'s `ack`, a slot of the device's
//!   [`AckTable`]). Until then a list takes fresh pages from the device's bounded [`Pool`]; when
//!   the pool is spent the list falls back to the replay (nothing ever waits).
//! - An allocator released with unacknowledged pages hands them to the pool as orphans, reclaimed
//!   (with the acknowledgement slot) once acknowledged.
//!
//! Host-testable and 32-bit clean: addresses travel as u64, sizes as u32.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use vmmate_gpucmd::cmd::ArenaRange;
use vmmate_gpucmd::cmd12::{Cmd12, EncodeError, QUERY_TIMESTAMP, Shape, Writer};
use vmmate_gpucmd::wire::Sink;

use crate::d12native::Cause;

/// Bytes of an arena page.
pub const PAGE: usize = 64 * 1024;
/// A device's page budget (256 MiB of commands, 32 MiB in a 32-bit process; a list past it
/// falls back to the replay).
pub const DEVICE_PAGES: usize = if cfg!(target_pointer_width = "32") {
    512
} else {
    4096
};
/// A device's acknowledgement words (allocators that sent native lists).
pub const DEVICE_ACKS: u32 = 4096;

fn lock(p: &Mutex<Pool>) -> MutexGuard<'_, Pool> {
    p.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One arena page: 64 KiB, 4-aligned (u32 storage), at an address that never moves.
pub struct Page(Box<[u32]>);

impl Page {
    fn new() -> Page {
        Page(vec![0u32; PAGE / 4].into_boxed_slice())
    }

    /// The page's address in this process (what the executor reads).
    pub fn addr(&self) -> u64 {
        self.0.as_ptr() as usize as u64
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        let n = self.0.len() * 4;
        // SAFETY: a u32 slice is valid as a byte slice four times as long (alignment 1, every
        // bit pattern a valid u8), borrowed mutably for no longer than the page itself.
        unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr().cast::<u8>(), n) }
    }
}

/// The device's acknowledgement words: one per allocator that sent lists, at stable addresses,
/// written by the executor (Release) and read here (Acquire).
pub struct AckTable {
    slots: Box<[AtomicU64]>,
    free: Mutex<Vec<u32>>,
}

impl AckTable {
    pub fn new(n: u32) -> AckTable {
        AckTable {
            slots: (0..n).map(|_| AtomicU64::new(0)).collect(),
            free: Mutex::new((0..n).rev().collect()),
        }
    }

    /// Leaks the slots (they are never freed): the executor may still acknowledge into them
    /// after the device is gone, for records still in its ring.
    pub fn leak(&mut self) {
        std::mem::forget(std::mem::take(&mut self.slots));
    }

    /// A free slot, reset to 0 (None: every slot taken).
    pub fn take(&self) -> Option<u32> {
        let i = self
            .free
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()?;
        self.slots.get(i as usize)?.store(0, Ordering::Relaxed);
        Some(i)
    }

    fn give(&self, i: u32) {
        self.free
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(i);
    }

    /// The executor's last acknowledged epoch in slot `i`.
    pub fn acked(&self, i: u32) -> u64 {
        self.slots
            .get(i as usize)
            .map_or(0, |s| s.load(Ordering::Acquire))
    }

    /// Slot `i`'s address (`Ext::AllocReset::ack`); 0 for a slot out of range.
    pub fn addr(&self, i: u32) -> u64 {
        self.slots
            .get(i as usize)
            .map_or(0, |s| s.as_ptr() as usize as u64)
    }

    /// Tests and the in-process oracle: what the executor does when it acknowledges.
    pub fn ack(&self, i: u32, epoch: u64) {
        if let Some(s) = self.slots.get(i as usize) {
            s.fetch_max(epoch, Ordering::Release);
        }
    }
}

/// The device's page budget: free pages, pages live in arenas, and orphans of released
/// allocators waiting for their acknowledgement.
pub struct Pool {
    free: Vec<Page>,
    /// (ack slot, epoch needed, page).
    orphans: Vec<(u32, u64, Page)>,
    /// Pages that exist (free, in arenas, retired or orphaned).
    live: usize,
    max: usize,
}

impl Pool {
    /// A pool of at most `max` pages.
    pub fn new(max: usize) -> Pool {
        Pool {
            free: Vec::new(),
            orphans: Vec::new(),
            live: 0,
            max,
        }
    }

    /// Pages that exist.
    pub fn live(&self) -> usize {
        self.live
    }

    /// A page: a free one, an acknowledged orphan, or a new one under the budget.
    fn take(&mut self, acks: &AckTable) -> Option<Page> {
        if self.free.is_empty() {
            self.reclaim(acks);
        }
        if let Some(p) = self.free.pop() {
            return Some(p);
        }
        if self.live >= self.max {
            return None;
        }
        self.live += 1;
        Some(Page::new())
    }

    fn give(&mut self, p: Page) {
        self.free.push(p);
    }

    /// Orphans whose epoch was acknowledged go back to the free list; a slot no orphan waits on
    /// any more is freed.
    pub fn reclaim(&mut self, acks: &AckTable) {
        let mut done: Vec<u32> = Vec::new();
        let mut i = 0;
        while i < self.orphans.len() {
            let (slot, need, _) = self.orphans[i];
            if acks.acked(slot) >= need {
                let (slot, _, p) = self.orphans.swap_remove(i);
                self.free.push(p);
                done.push(slot);
            } else {
                i += 1;
            }
        }
        done.sort_unstable();
        done.dedup();
        for s in done {
            if !self.orphans.iter().any(|o| o.0 == s) {
                acks.give(s);
            }
        }
    }
}

impl Pool {
    /// Device teardown: orphans not acknowledged yet are leaked (never freed), since records
    /// still in the executor's ring read them in place; the acknowledged ones are freed.
    pub fn leak(&mut self, acks: &AckTable) {
        self.reclaim(acks);
        std::mem::forget(std::mem::take(&mut self.orphans));
    }

    /// Tests: orphan pages still waiting for an acknowledgement.
    pub fn orphans(&self) -> usize {
        self.orphans.len()
    }
}

/// One command allocator's arena.
pub struct AllocArena {
    /// Ack slot (taken when the first list is sent to the executor).
    slot: Option<u32>,
    /// The current epoch (1 at creation; each Reset adds one).
    epoch: u64,
    /// Whether the executor saw a list of the current epoch (its pages wait for an ack).
    sent: bool,
    /// Pages of the current epoch in fill order, and the bytes used in the last one.
    pages: Vec<Page>,
    used: usize,
    /// Pages of earlier epochs: (epoch the executor must acknowledge, page).
    retired: Vec<(u64, Page)>,
}

impl Default for AllocArena {
    fn default() -> Self {
        AllocArena::new()
    }
}

/// A closed list's place in its arena.
#[derive(Clone, Debug, PartialEq)]
pub struct Closed {
    pub ranges: Vec<ArenaRange>,
    pub records: u32,
    /// The records' shape (`Cmd12::shape`).
    pub shape: u64,
    /// The D3D12_RENDER_PASS_FLAGS of its `BeginPass` records, or-ed.
    pub passes: u32,
    /// Its timestamp queries (`EndQuery` of `cmd12::QUERY_TIMESTAMP`).
    pub stamps: u32,
}

impl AllocArena {
    pub fn new() -> AllocArena {
        AllocArena {
            slot: None,
            epoch: 1,
            sent: false,
            pages: Vec::new(),
            used: 0,
            retired: Vec::new(),
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Tests: (pages, bytes used in the last) of the current epoch.
    #[cfg(test)]
    pub fn fill(&self) -> (usize, usize) {
        (self.pages.len(), self.used)
    }

    /// The arena's ack slot, if it took one.
    pub fn slot(&self) -> Option<u32> {
        self.slot
    }

    /// The executor is about to see a list of this epoch (its `ListClosed` goes out): the arena
    /// needs an ack slot for its next Reset. None: no slot left (the list falls back).
    pub fn note_sent(&mut self, acks: &AckTable) -> Option<u32> {
        let slot = self.ack_slot(acks)?;
        self.sent = true;
        Some(slot)
    }

    /// The arena's ack slot, taken now if it has none (None: no slot left), without marking the
    /// epoch sent: take it before a @ListClosed@ goes out, mark it once the recorder sent it.
    pub fn ack_slot(&mut self, acks: &AckTable) -> Option<u32> {
        if self.slot.is_none() {
            self.slot = Some(acks.take()?);
        }
        self.slot
    }

    /// ID3D12CommandAllocator::Reset: a new epoch. Returns (epoch, ack address) for the
    /// `Ext::AllocReset` to send when the executor saw lists of the old epoch (their pages then
    /// wait for that epoch's acknowledgement); otherwise the pages are free at once.
    pub fn reset(&mut self, acks: &AckTable) -> Option<(u64, u64)> {
        self.epoch += 1;
        let pages = std::mem::take(&mut self.pages);
        self.used = 0;
        let reset = match (self.sent, self.slot) {
            (true, Some(slot)) => {
                self.retired
                    .extend(pages.into_iter().map(|p| (self.epoch, p)));
                Some((self.epoch, acks.addr(slot)))
            }
            _ => {
                self.retired.extend(pages.into_iter().map(|p| (0, p)));
                None
            }
        };
        self.sent = false;
        reset
    }

    /// A page for the current epoch: an acknowledged retired page, else one from the pool (its
    /// lock held only for the take).
    fn page(&mut self, pool: &Mutex<Pool>, acks: &AckTable) -> Option<Page> {
        let acked = self.slot.map_or(0, |s| acks.acked(s));
        if let Some(i) = self.retired.iter().position(|(need, _)| *need <= acked) {
            return Some(self.retired.swap_remove(i).1);
        }
        lock(pool).take(acks)
    }

    /// A writer for one list's records, appended after the epoch's earlier lists.
    pub fn writer<'a>(&'a mut self, pool: &'a Mutex<Pool>, acks: &'a AckTable) -> ListWriter<'a> {
        let start = (self.pages.len(), self.used);
        ListWriter {
            arena: self,
            pool,
            acks,
            ranges: Vec::new(),
            records: 0,
            shape: Shape::default(),
            passes: 0,
            stamps: 0,
            start,
        }
    }

    /// The allocator is released: acknowledged pages go back to the pool, the others wait in it
    /// as orphans of the ack slot (which is freed once they are reclaimed). Some((epoch, ack
    /// address)): the caller sends that `AllocReset`, else the orphans never come back.
    #[must_use]
    pub fn release(mut self, pool: &Mutex<Pool>, acks: &AckTable) -> Option<(u64, u64)> {
        let reset = self.reset(acks);
        let mut pool = lock(pool);
        let acked = self.slot.map_or(0, |s| acks.acked(s));
        let mut waiting = false;
        for (need, p) in self.retired.drain(..) {
            match self.slot {
                Some(s) if need > acked => {
                    pool.orphans.push((s, need, p));
                    waiting = true;
                }
                _ => pool.give(p),
            }
        }
        if let (Some(s), false) = (self.slot, waiting) {
            acks.give(s);
        }
        reset
    }
}

/// Writes one list's Cmd12 records into its allocator's arena.
pub struct ListWriter<'a> {
    arena: &'a mut AllocArena,
    pool: &'a Mutex<Pool>,
    acks: &'a AckTable,
    ranges: Vec<ArenaRange>,
    records: u32,
    shape: Shape,
    passes: u32,
    stamps: u32,
    /// The arena's (pages, used) when the writer started: [`ListWriter::rollback`] goes back.
    start: (usize, usize),
}

/// The tail of a page as a sink (the writer checked the record fits).
struct Tail<'p> {
    bytes: &'p mut [u8],
    at: usize,
}

impl Sink for Tail<'_> {
    fn put(&mut self, b: &[u8]) {
        let end = self.at + b.len();
        if let Some(d) = self.bytes.get_mut(self.at..end) {
            d.copy_from_slice(b);
        }
        self.at = end;
    }
}

impl ListWriter<'_> {
    /// Appends one record. Err: the list cannot be native (the arena is out of pages, or the
    /// record is invalid or larger than a page); what was written stays until the next Reset.
    pub fn push(&mut self, c: &Cmd12<'_>) -> Result<(), Cause> {
        let len = c.encoded_len();
        if len > PAGE {
            return Err(Cause::Invalid);
        }
        let a = &mut *self.arena;
        if a.pages.is_empty() || PAGE - a.used < len {
            let p = a.page(self.pool, self.acks).ok_or(Cause::Arena)?;
            a.pages.push(p);
            a.used = 0;
        }
        let at = a.used;
        let page = a.pages.last_mut().ok_or(Cause::Arena)?;
        let addr = page.addr() + at as u64;
        let mut tail = Tail {
            bytes: page.bytes_mut(),
            at,
        };
        let n = match Writer::new(&mut tail).push(c) {
            Ok(n) => n,
            Err(EncodeError::TooLarge { .. } | EncodeError::Invalid(_)) => {
                return Err(Cause::Invalid);
            }
        };
        a.used = at + n;
        self.records += 1;
        c.shape(&mut self.shape);
        match c {
            Cmd12::BeginPass { flags } => self.passes |= flags,
            Cmd12::EndQuery {
                kind: QUERY_TIMESTAMP,
                ..
            } => self.stamps = self.stamps.saturating_add(1),
            _ => {}
        }
        let n = n as u32;
        match self.ranges.last_mut() {
            // one range never spans two pages (separate allocations, even when adjacent)
            Some(r) if at > 0 && r.addr + u64::from(r.len) == addr => r.len += n,
            _ => self.ranges.push(ArenaRange { addr, len: n }),
        }
        Ok(())
    }

    /// Records written so far.
    pub fn records(&self) -> u32 {
        self.records
    }

    /// The shape of the records written so far (`Cmd12::shape`).
    pub fn shape(&self) -> u64 {
        self.shape.0
    }

    /// The byte ranges written so far.
    pub fn ranges(&self) -> &[ArenaRange] {
        &self.ranges
    }

    /// The arena's ack slot, taken now if it has none ([`AllocArena::ack_slot`]).
    pub fn ack_slot(&mut self) -> Option<u32> {
        self.arena.ack_slot(self.acks)
    }

    /// Takes back what this writer wrote (no `ListClosed` named it): the epoch's arena ends where
    /// it began, and the pages it took wait, free, for the next list (a close the
    /// producer does not send leaves no records behind).
    pub fn rollback(self) {
        let a = self.arena;
        let (pages, used) = self.start;
        let taken = a.pages.split_off(pages.min(a.pages.len()));
        a.retired.extend(taken.into_iter().map(|p| (0, p)));
        a.used = if a.pages.is_empty() { 0 } else { used };
    }

    /// The list's ranges and record count.
    pub fn finish(self) -> Closed {
        Closed {
            ranges: self.ranges,
            records: self.records,
            shape: self.shape.0,
            passes: self.passes,
            stamps: self.stamps,
        }
    }
}

#[cfg(test)]
mod tests;
