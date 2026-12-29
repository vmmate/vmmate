//! `VMMATE_D3D_DYNPOOL=1` (default off): a device-wide pool of the regions Direct3D 11
//! dynamic buffers are mapped into (`Map(WRITE_DISCARD | WRITE_NO_OVERWRITE)`, protocol 1.4
//! `BufferMemory`), in size classes, so a discard takes any free region of its class instead
//! of waiting for one of its buffer's own 8 (docs/designs/d3d11-dynpool.md).
//!
//! - A discard takes a free region of the class whose fence has completed, preferring the
//!   buffer's own (the executor keeps one no-copy `MTLBuffer` per region and owner).
//! - Else the pool grows, within a budget: every live buffer brings the 8 regions main gives
//!   it, plus [`HEADROOM`] shared.
//! - After [`SUBMIT_BYTES`] released since the last submission the pool submits (DXVK's
//!   `ThrottleDiscard`): the GPU starts on the batch and its regions come back sooner.
//! - At the budget, a class whose oldest region waits for work not submitted yet submits
//!   and overdraws by an eighth of the budget instead of waiting; past that it waits for the
//!   oldest region, a submitted fence.
//!
//! A region leaves its buffer at the Unmap that records the buffer's move off it: commands
//! recorded until then may read it, none after. The GPU side is [`Timeline`] (the
//! recorder, or a test double), so the policy is tested on the host. [`stats`] is the
//! per-buffer histogram (`VMMATE_D3D_DYNPOOL_STATS=<seconds>`) for both this pool and the
//! per-buffer path.

use std::collections::VecDeque;
use std::sync::OnceLock;

use crate::fasthash::{FastMap, FastSet};
use crate::recorder::{Mapping, Recorder};

/// The switch, read once (tests: [`force`] on the calling thread).
pub fn enabled() -> bool {
    #[cfg(test)]
    if let Some(v) = FORCE.with(|f| f.get()) {
        return v;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::allon::on("VMMATE_D3D_DYNPOOL"))
}

#[cfg(test)]
thread_local! {
    static FORCE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Tests: the switch on this thread (None: the environment's).
#[cfg(all(test, windows))]
pub(crate) fn force(on: Option<bool>) {
    FORCE.with(|f| f.set(on));
}

/// Region granularity: the 16 KiB page `BufferMemory` regions are aligned to.
pub const PAGE: usize = vmmate_gpucmd::cmd::BUFFER_MEMORY_ALIGN as usize;
/// Regions of its class each live buffer may always have (main's per-buffer count).
pub const FLOOR_PER_BUFFER: usize = 8;
/// Bytes released since the last submission after which the pool submits (DXVK's
/// `MaxMemoryPerSubmission`; 32-bit processes: address space is scarce).
pub const SUBMIT_BYTES: usize = if cfg!(target_pointer_width = "32") {
    12 << 20
} else {
    48 << 20
};
/// Shared bytes beyond every live buffer's floor (DXVK's `MaxMemoryInFlight`).
pub const HEADROOM: usize = 4 * SUBMIT_BYTES;
/// Free regions looked at for one of the asking buffer's own.
const SCAN: usize = 32;
/// Addresses remembered as stale for a live buffer ([`Pool`] ghosts) at most.
const GHOSTS: usize = 4096;
/// Regions a buffer's destruction frees at most (the rest go at later maps and unmaps).
const TRIM_ON_REMOVE: usize = 16;

/// The size class of a `len`-byte buffer, in bytes: whole pages, exact below 16, then
/// 8 steps per power of two (under an eighth more than needed: 32-bit address space).
pub fn class_of(len: usize) -> usize {
    let pages = len.max(1).div_ceil(PAGE);
    let step = if pages <= 8 {
        1
    } else {
        1 << (usize::BITS - 1 - pages.leading_zeros() - 3)
    };
    // ByteWidth is a u32: on 32-bit, lengths near 4 GiB saturate to a class no allocation
    // satisfies (Map then fails with E_OUTOFMEMORY)
    pages
        .checked_next_multiple_of(step)
        .and_then(|p| p.checked_mul(PAGE))
        .unwrap_or(usize::MAX & !(PAGE - 1))
}

/// The GPU as the pool sees it.
pub trait Timeline {
    /// The last fence the GPU completed.
    fn completed(&self) -> u64;
    /// The last fence submitted.
    fn submitted(&self) -> u64;
    /// The fence after which no work recorded so far reads anything
    /// ([`Recorder::work_fence`]).
    fn work(&self) -> u64;
    /// Submits everything recorded (a flush).
    fn submit(&mut self);
    /// A render pass is open (a submission now splits it: tile stores and reloads).
    fn pass_open(&self) -> bool;
    /// Waits until fence `value` completed, submitting it first if needed.
    fn wait(&mut self, value: u64) -> bool;
    /// The command stream is broken (waits fail at once, nothing recorded is read any more).
    fn broken(&self) -> bool {
        false
    }
    /// Buffer `id`'s contents now live at `mem` (`BufferMemory`).
    fn switch(&mut self, id: u32, mem: &Mapping);
    /// Frees `mem` once all work recorded so far has completed.
    fn retire(&mut self, mem: Mapping);
}

impl Timeline for Recorder {
    fn completed(&self) -> u64 {
        self.completed_fence()
    }
    fn submitted(&self) -> u64 {
        self.submitted_fence()
    }
    fn work(&self) -> u64 {
        self.work_fence()
    }
    fn submit(&mut self) {
        self.flush();
    }
    fn pass_open(&self) -> bool {
        self.in_pass()
    }
    fn wait(&mut self, value: u64) -> bool {
        self.wait_completed(value)
    }
    fn broken(&self) -> bool {
        self.stream_broken()
    }
    fn switch(&mut self, id: u32, mem: &Mapping) {
        self.buffer_memory(id, mem);
    }
    fn retire(&mut self, mem: Mapping) {
        self.retire_memory(mem);
    }
}

/// How a map got its region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum How {
    /// A free region this buffer used last.
    Reuse,
    /// A free region another buffer used last.
    Take,
    /// A new region.
    Grow,
    /// At the budget, behind work not submitted yet: submitted, then a new region.
    SubmitGrow,
    /// Waited for the GPU.
    Wait(WaitWhy),
}

/// What a map waited for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WaitWhy {
    /// Every region was pinned by submitted work (the GPU is behind).
    Submitted,
    /// The oldest region was pinned by work not submitted yet: the wait flushed and
    /// drained the GPU (the per-buffer path's FFXIV stall).
    Unsubmitted,
    /// The pool's budget was spent.
    Budget,
}

/// One region of producer memory.
pub struct Slot {
    mem: Mapping,
    class: usize,
    /// No queued GPU work reads it after this fence.
    fence: u64,
    /// The buffer that held it last (0: none).
    user: u32,
    /// The buffer the executor's cached `MTLBuffer` for this address names (it last sent
    /// `BufferMemory` with it and still lives).
    wrapped: Option<u32>,
    /// Never hand to this buffer: the executor still caches a wrap of an earlier, freed
    /// region at this address for it (a ghost).
    avoid: Option<u32>,
}

impl Slot {
    pub fn ptr(&self) -> *mut u8 {
        self.mem.as_ptr()
    }
    pub fn len(&self) -> usize {
        self.class
    }
    pub fn is_empty(&self) -> bool {
        self.class == 0
    }
    fn addr(&self) -> u64 {
        self.mem.as_ptr() as u64
    }
}

#[derive(Default)]
struct Class {
    /// Free regions, oldest fence first.
    free: VecDeque<Slot>,
    /// Bytes of every region of the class (free and held).
    bytes: usize,
    /// [`FLOOR_PER_BUFFER`] regions per live buffer of the class.
    floor: usize,
}

/// Counters over the pool's life (stats and tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub reuse: u64,
    pub take: u64,
    pub grow: u64,
    pub submit_grow: u64,
    pub waits: u64,
    pub throttle_submits: u64,
    /// The pool's submissions (throttle, submit+grow) that ended an open render pass.
    pub pass_splits: u64,
    pub evicted: u64,
    /// New regions at an address a ghost kept from the asking buffer.
    pub avoided: u64,
}

/// The device's pool. Every call runs under the device's recorder lock.
pub struct Pool {
    /// [`HEADROOM`] and [`SUBMIT_BYTES`] (smaller in tests).
    headroom: usize,
    submit_bytes: usize,
    classes: FastMap<usize, Class>,
    /// Bytes of every region (free and held).
    bytes: usize,
    /// Sum of the classes' floors.
    floor: usize,
    /// Bytes released since the submission [`Pool::seen`].
    released: usize,
    seen: u64,
    /// Freed addresses the executor may still cache for a live buffer: address -> buffer.
    ghosts: FastMap<u64, u32>,
    /// Live buffers.
    live: FastSet<u32>,
    /// Ghost addresses by buffer (some may be gone from `ghosts` already).
    ghosts_of: FastMap<u32, Vec<u64>>,
    /// A budget wait timed out (logged once).
    timed_out: bool,
    /// Regions, and their bytes, made for busy ones since the last successful budget wait
    /// (capped: [`DYN_TIMEOUT_REGIONS`], [`DYN_TIMEOUT_BYTES`]).
    timeout_grows: (usize, usize),
    pub totals: Totals,
}

impl Default for Pool {
    fn default() -> Pool {
        Pool::with_limits(HEADROOM, SUBMIT_BYTES)
    }
}

impl Pool {
    /// A pool with `headroom` bytes beyond the buffers' floors that submits after
    /// `submit_bytes` released per submission.
    pub fn with_limits(headroom: usize, submit_bytes: usize) -> Pool {
        Pool {
            headroom,
            submit_bytes,
            classes: FastMap::default(),
            bytes: 0,
            floor: 0,
            released: 0,
            seen: 0,
            ghosts: FastMap::default(),
            live: FastSet::default(),
            ghosts_of: FastMap::default(),
            timed_out: false,
            timeout_grows: (0, 0),
            totals: Totals::default(),
        }
    }

    /// Bytes the pool grows to before a buffer beyond its floor waits.
    pub fn budget(&self) -> usize {
        self.floor.saturating_add(self.headroom)
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Live buffer `id` of `len` bytes joins (its class's floor grows).
    pub fn add_buffer(&mut self, id: u32, len: usize) {
        self.live.insert(id);
        let class = class_of(len);
        let f = FLOOR_PER_BUFFER.saturating_mul(class);
        let c = self.classes.entry(class).or_default();
        c.floor = c.floor.saturating_add(f);
        self.floor = self.floor.saturating_add(f);
    }

    /// Buffer `id` of `len` bytes is gone (its destruction is recorded): the executor
    /// forgot its wraps, and memory beyond the budget is freed as it completes.
    pub fn remove_buffer(&mut self, t: &mut impl Timeline, id: u32, len: usize) {
        let class = class_of(len);
        let f = FLOOR_PER_BUFFER.saturating_mul(class);
        if let Some(c) = self.classes.get_mut(&class) {
            c.floor = c.floor.saturating_sub(f);
        }
        self.floor = self.floor.saturating_sub(f);
        // O(this buffer's ghosts): slots naming it (`wrapped`, `avoid`) are read only against
        // `live`, and buffer ids are never reused, so they need no pass
        self.live.remove(&id);
        for addr in self.ghosts_of.remove(&id).into_iter().flatten() {
            if self.ghosts.get(&addr) == Some(&id) {
                self.ghosts.remove(&addr);
            }
        }
        self.trim(t, TRIM_ON_REMOVE);
        if self
            .classes
            .get(&class)
            .is_some_and(|c| c.bytes == 0 && c.floor == 0)
        {
            self.classes.remove(&class);
        }
    }

    /// A region of at least `len` bytes for buffer `owner` that no queued GPU work reads.
    /// `own`: regions the buffer made so far; below [`FLOOR_PER_BUFFER`] it may always make
    /// one (main's per-buffer count). None: out of memory.
    pub fn acquire(
        &mut self,
        t: &mut impl Timeline,
        owner: u32,
        len: usize,
        own: usize,
        alloc: &mut dyn FnMut(usize) -> Option<Mapping>,
    ) -> Option<(Slot, How)> {
        let class = class_of(len);
        self.note_submission(t);
        if self.bytes > self.budget() {
            self.trim(t, 2);
        }
        if let Some(s) = self.take_done(class, owner, t.completed()) {
            let how = if s.user == owner {
                How::Reuse
            } else {
                How::Take
            };
            self.count(how);
            return Some((s, how));
        }
        if let Some(s) = self.grow(t, class, owner, alloc, own < FLOOR_PER_BUFFER, false) {
            self.count(How::Grow);
            return Some((s, How::Grow));
        }
        // at the budget: the oldest region of the class this buffer may take
        let oldest = self
            .classes
            .get(&class)
            .and_then(|c| c.free.iter().find(|s| s.avoid != Some(owner)))
            .map(|s| s.fence);
        if let Some(f) = oldest
            && f > t.submitted()
        {
            self.submit(t);
            if let Some(s) = self.grow(t, class, owner, alloc, false, true) {
                self.count(How::SubmitGrow);
                return Some((s, How::SubmitGrow));
            }
        }
        if let Some(f) = oldest {
            // a timeout means the GPU stopped completing fences (lost): as main, go on, but the
            // region may still be read (and may be another buffer's): say so once
            let waited = t.wait(f);
            if !waited && !std::mem::replace(&mut self.timed_out, true) {
                eprintln!(
                    "vmmate-d3d: dynpool: a budget wait for fence {f} timed out (GPU not completing \
                     fences); new regions are made instead of reusing queued ones"
                );
            }
            // after a timeout the region may still be read: only what completed is free, and
            // a new region is made instead (bounded; on a broken stream or with the executor
            // gone, or at the cap, as before: the oldest goes on)
            let (regions, bytes) = self.timeout_grows;
            let done = if waited {
                self.timeout_grows = (0, 0);
                t.completed().max(f)
            } else if t.broken()
                || regions >= crate::recorder::DYN_TIMEOUT_REGIONS
                || bytes + class > crate::recorder::DYN_TIMEOUT_BYTES
            {
                t.completed().max(f)
            } else {
                self.timeout_grows = (regions + 1, bytes + class);
                t.completed()
            };
            if let Some(s) = self.take_done(class, owner, done) {
                self.count(How::Wait(WaitWhy::Budget));
                return Some((s, How::Wait(WaitWhy::Budget)));
            }
        }
        // nothing of the class is free (every region is held): one more
        let s = self.new_slot(class, owner, alloc)?;
        self.count(How::Grow);
        Some((s, How::Grow))
    }

    /// `s` is free once fence `fence` (from [`Timeline::work`]) completes. Submits after
    /// [`SUBMIT_BYTES`] released since the last submission.
    pub fn release(&mut self, t: &mut impl Timeline, mut s: Slot, fence: u64) {
        self.note_submission(t);
        s.fence = fence;
        self.released += s.class;
        let c = self.classes.entry(s.class).or_default();
        // fences come from `Timeline::work`, which never decreases: the queue stays ordered
        let at = c.free.partition_point(|x| x.fence <= fence);
        c.free.insert(at, s);
        if self.bytes > self.budget() {
            self.trim(t, 2);
        }
        if self.released >= self.submit_bytes && fence > t.submitted() {
            self.submit(t);
            self.totals.throttle_submits += 1;
            stats::throttle();
        }
        stats::pool_bytes(self.bytes, self.budget());
    }

    /// Every region, for the device's teardown (retire each).
    pub fn drain(&mut self) -> Vec<Mapping> {
        self.bytes = 0;
        self.ghosts.clear();
        self.ghosts_of.clear();
        self.live.clear();
        self.classes
            .drain()
            .flat_map(|(_, c)| c.free.into_iter().map(|s| s.mem))
            .collect()
    }

    /// The pool's own submission, counted when it splits an open render pass.
    fn submit(&mut self, t: &mut impl Timeline) {
        if t.pass_open() {
            self.totals.pass_splits += 1;
            stats::pass_split();
        }
        t.submit();
        self.note_submission(t);
    }

    fn note_submission(&mut self, t: &impl Timeline) {
        let s = t.submitted();
        if s != self.seen {
            self.seen = s;
            self.released = 0;
        }
    }

    fn count(&mut self, how: How) {
        match how {
            How::Reuse => self.totals.reuse += 1,
            How::Take => self.totals.take += 1,
            How::Grow => self.totals.grow += 1,
            How::SubmitGrow => self.totals.submit_grow += 1,
            How::Wait(_) => self.totals.waits += 1,
        }
    }

    /// A free region of `class` done by fence `done` that `owner` may take, its own first.
    fn take_done(&mut self, class: usize, owner: u32, done: u64) -> Option<Slot> {
        let c = self.classes.get_mut(&class)?;
        let ready = c.free.partition_point(|s| s.fence <= done);
        let mut any = None;
        for (i, s) in c.free.iter().take(ready.min(SCAN)).enumerate() {
            if s.avoid == Some(owner) {
                continue;
            }
            if s.user == owner {
                return c.free.remove(i);
            }
            any.get_or_insert(i);
        }
        if any.is_none() {
            any = (ready.min(SCAN)..ready).find(|&i| c.free[i].avoid != Some(owner));
        }
        c.free.remove(any?)
    }

    /// A new region when the budget allows one (freeing done regions of classes over their
    /// floor to make room) or `floor` (the buffer made fewer than its floor); `overdraft`: an
    /// eighth of the budget more.
    fn grow(
        &mut self,
        t: &mut impl Timeline,
        class: usize,
        owner: u32,
        alloc: &mut dyn FnMut(usize) -> Option<Mapping>,
        floor: bool,
        overdraft: bool,
    ) -> Option<Slot> {
        let budget = self.budget();
        let limit = if overdraft {
            budget.saturating_add(budget / 8)
        } else {
            budget
        };
        let over = |p: &Pool| p.bytes.checked_add(class).is_none_or(|b| b > limit);
        if !floor && over(self) {
            self.trim(t, usize::MAX);
            if over(self) {
                return None;
            }
        }
        self.new_slot(class, owner, alloc)
    }

    /// Allocates a region for `owner`. One at an address `owner` has a ghost at goes to
    /// the free list for the others, and the next is tried.
    fn new_slot(
        &mut self,
        class: usize,
        owner: u32,
        alloc: &mut dyn FnMut(usize) -> Option<Mapping>,
    ) -> Option<Slot> {
        // a collision stays in the free list for the other buffers; the allocator tends to hand
        // back recently freed addresses, so allow many before giving up
        for _ in 0..64 {
            let mem = alloc(class)?;
            let addr = mem.as_ptr() as u64;
            let avoid = self.ghosts.remove(&addr);
            self.bytes = self.bytes.saturating_add(class);
            let c = self.classes.entry(class).or_default();
            c.bytes = c.bytes.saturating_add(class);
            let s = Slot {
                mem,
                class,
                fence: 0,
                user: 0,
                wrapped: None,
                avoid,
            };
            if avoid == Some(owner) {
                c.free.push_front(s);
                self.totals.avoided += 1;
                continue;
            }
            stats::pool_bytes(self.bytes, self.budget());
            return Some(s);
        }
        None
    }

    /// The live buffer the executor's entry at `s`'s address names: `wrapped`, or still the
    /// owner of an earlier region there (`avoid`) if no buffer re-pointed it since.
    fn ghost_owner(&self, s: &Slot) -> Option<u32> {
        s.wrapped.or(s.avoid).filter(|o| self.live.contains(o))
    }

    /// Frees up to `max` done free regions of classes over their floor while the pool is
    /// over its budget. A freed region whose address the executor caches for a live buffer
    /// leaves a ghost.
    fn trim(&mut self, t: &mut impl Timeline, max: usize) {
        let done = t.completed();
        let budget = self.budget();
        let mut n = 0;
        while self.bytes > budget && n < max {
            let Some((&class, _)) = self.classes.iter().find(|(_, c)| {
                c.bytes > c.floor
                    && c.free.front().is_some_and(|s| {
                        s.fence <= done
                            && (self.ghost_owner(s).is_none() || self.ghosts.len() < GHOSTS)
                    })
            }) else {
                break;
            };
            let Some(c) = self.classes.get_mut(&class) else {
                break;
            };
            let Some(s) = c.free.pop_front() else { break };
            c.bytes -= class;
            self.bytes -= class;
            if let Some(owner) = self.ghost_owner(&s) {
                self.ghosts.insert(s.addr(), owner);
                self.ghosts_of.entry(owner).or_default().push(s.addr());
            }
            self.totals.evicted += 1;
            t.retire(s.mem);
            n += 1;
        }
    }
}

/// One dynamic buffer's regions.
pub struct PoolBuf {
    id: u32,
    len: usize,
    /// The region the app maps.
    cur: Option<Slot>,
    /// The executor reads `cur` (its `BufferMemory` was recorded).
    sent: bool,
    /// While `cur` is not sent: the region the executor reads.
    old: Option<Slot>,
    /// Regions this buffer made (the pool grew for it).
    made: usize,
}

impl PoolBuf {
    /// Buffer `id` of `len` bytes, joining `pool`.
    pub fn new(pool: &mut Pool, id: u32, len: usize) -> PoolBuf {
        pool.add_buffer(id, len);
        PoolBuf {
            id,
            len,
            cur: None,
            sent: false,
            old: None,
            made: 0,
        }
    }

    /// Mapped in place at least once (the first map copies the buffer's contents).
    pub fn started(&self) -> bool {
        self.cur.is_some()
    }

    /// The region to write: `discard` moves to one no queued GPU work reads (unless the
    /// current one was never sent); otherwise (NO_OVERWRITE) the current one. The first
    /// map gets one holding `initial`. Returns how the region was got, if a new one was.
    pub fn map(
        &mut self,
        pool: &mut Pool,
        t: &mut impl Timeline,
        discard: bool,
        initial: &[u8],
        alloc: &mut dyn FnMut(usize) -> Option<Mapping>,
    ) -> Option<(*mut u8, Option<How>)> {
        let Some(cur) = &self.cur else {
            let (mut s, how) = self.acquire(pool, t, alloc)?;
            s.user = self.id;
            let n = initial.len().min(self.len);
            // SAFETY: `s` is `s.len()` >= `self.len` writable bytes no queued GPU work
            // reads; `initial` is the caller's. A recycled region holds stale bytes: the rest
            // of the buffer starts zeroed, as fresh memory does.
            unsafe {
                std::ptr::copy_nonoverlapping(initial.as_ptr(), s.ptr(), n);
                std::ptr::write_bytes(s.ptr().add(n), 0, self.len - n);
            }
            let p = s.ptr();
            self.cur = Some(s);
            self.sent = false;
            return Some((p, Some(how)));
        };
        if !discard || !self.sent {
            return Some((cur.ptr(), None));
        }
        let (mut s, how) = self.acquire(pool, t, alloc)?;
        s.user = self.id;
        let p = s.ptr();
        self.old = self.cur.replace(s);
        self.sent = false;
        Some((p, Some(how)))
    }

    fn acquire(
        &mut self,
        pool: &mut Pool,
        t: &mut impl Timeline,
        alloc: &mut dyn FnMut(usize) -> Option<Mapping>,
    ) -> Option<(Slot, How)> {
        let got = pool.acquire(t, self.id, self.len, self.made, alloc)?;
        if matches!(got.1, How::Grow | How::SubmitGrow) {
            self.made += 1;
        }
        Some(got)
    }

    /// After Unmap: records the buffer's move to the region it was mapped at, then frees
    /// the region it left once the GPU is done with everything recorded so far.
    pub fn unmap(&mut self, pool: &mut Pool, t: &mut impl Timeline) {
        let Some(cur) = &mut self.cur else { return };
        if self.sent {
            return;
        }
        t.switch(self.id, &cur.mem);
        cur.user = self.id;
        cur.wrapped = Some(self.id);
        cur.avoid = None;
        self.sent = true;
        if let Some(old) = self.old.take() {
            let f = t.work();
            pool.release(t, old, f);
        }
    }

    /// The buffer's destruction is recorded: its regions go back to the pool.
    pub fn retire(&mut self, pool: &mut Pool, t: &mut impl Timeline) {
        let f = t.work();
        for s in [self.cur.take(), self.old.take()].into_iter().flatten() {
            pool.release(t, s, f);
        }
        pool.remove_buffer(t, self.id, self.len);
    }
}

/// The per-buffer histogram (`VMMATE_D3D_DYNPOOL_STATS=<seconds>`): per dynamic buffer
/// mapped in place, its size, discards per frame, how each was served and its waits by
/// reason, one block of lines in the D3D log per period (both paths). Frames are Presents of
/// every swap chain of the process (one per frame for a game with one).
pub mod stats {
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use super::{How, WaitWhy};
    use crate::fasthash::FastMap;

    #[derive(Default, Clone, Copy)]
    struct Buf {
        len: usize,
        discards: u64,
        reuse: u64,
        take: u64,
        grow: u64,
        submit_grow: u64,
        /// Waits: submitted, unsubmitted, budget.
        waits: [u64; 3],
        wait_ns: u64,
    }

    struct State {
        since: Instant,
        bufs: FastMap<u32, Buf>,
    }

    static PERIOD: OnceLock<Option<Duration>> = OnceLock::new();
    static STATE: Mutex<Option<State>> = Mutex::new(None);
    static FRAMES: AtomicU64 = AtomicU64::new(0);
    static THROTTLE: AtomicU64 = AtomicU64::new(0);
    static SPLITS: AtomicU64 = AtomicU64::new(0);
    static POOL_BYTES: AtomicUsize = AtomicUsize::new(0);
    static POOL_BUDGET: AtomicUsize = AtomicUsize::new(0);

    fn period() -> Option<Duration> {
        *PERIOD.get_or_init(|| {
            std::env::var("VMMATE_D3D_DYNPOOL_STATS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&s| s > 0)
                .map(Duration::from_secs)
        })
    }

    #[inline]
    pub fn on() -> bool {
        period().is_some()
    }

    fn wait_index(w: WaitWhy) -> usize {
        match w {
            WaitWhy::Submitted => 0,
            WaitWhy::Unsubmitted => 1,
            WaitWhy::Budget => 2,
        }
    }

    /// Buffer `id` (`len` bytes) got a region by `how`, waiting `wait`.
    pub fn discard(id: u32, len: usize, how: How, wait: Duration) {
        if !on() {
            return;
        }
        let Ok(mut st) = STATE.lock() else { return };
        let st = st.get_or_insert_with(|| State {
            since: Instant::now(),
            bufs: FastMap::default(),
        });
        let b = st.bufs.entry(id).or_default();
        b.len = len;
        b.discards += 1;
        match how {
            How::Reuse => b.reuse += 1,
            How::Take => b.take += 1,
            How::Grow => b.grow += 1,
            How::SubmitGrow => b.submit_grow += 1,
            How::Wait(w) => {
                b.waits[wait_index(w)] += 1;
                b.wait_ns += wait.as_nanos() as u64;
            }
        }
    }

    /// The pool submitted to cap the memory in flight.
    pub fn throttle() {
        if on() {
            THROTTLE.fetch_add(1, Relaxed);
        }
    }

    /// A pool submission ended an open render pass.
    pub fn pass_split() {
        if on() {
            SPLITS.fetch_add(1, Relaxed);
        }
    }

    pub(super) fn pool_bytes(bytes: usize, budget: usize) {
        if on() {
            POOL_BYTES.store(bytes, Relaxed);
            POOL_BUDGET.store(budget, Relaxed);
        }
    }

    /// A Present: counts the frame; the period's lines when due.
    pub fn frame() -> Option<Vec<String>> {
        let period = period()?;
        FRAMES.fetch_add(1, Relaxed);
        let mut g = STATE.lock().ok()?;
        let st = g.as_mut()?;
        let el = st.since.elapsed();
        if el < period {
            return None;
        }
        st.since = Instant::now();
        let bufs = std::mem::take(&mut st.bufs);
        drop(g);
        Some(lines(
            el,
            FRAMES.swap(0, Relaxed),
            (THROTTLE.swap(0, Relaxed), SPLITS.swap(0, Relaxed)),
            bufs,
            (POOL_BYTES.load(Relaxed), POOL_BUDGET.load(Relaxed)),
        ))
    }

    fn lines(
        el: Duration,
        frames: u64,
        (throttle, splits): (u64, u64),
        bufs: FastMap<u32, Buf>,
        pool: (usize, usize),
    ) -> Vec<String> {
        let secs = el.as_secs_f64().max(1e-9);
        let (per, unit) = if frames > 0 {
            (frames as f64, "frame")
        } else {
            (secs, "s")
        };
        let mut t = Buf::default();
        for b in bufs.values() {
            t.discards += b.discards;
            t.reuse += b.reuse;
            t.take += b.take;
            t.grow += b.grow;
            t.submit_grow += b.submit_grow;
            for i in 0..3 {
                t.waits[i] += b.waits[i];
            }
            t.wait_ns += b.wait_ns;
        }
        let waits = |b: &Buf| b.waits.iter().sum::<u64>();
        let mib = |n: usize| n as f64 / (1 << 20) as f64;
        let mut out = vec![format!(
            "dynmap {secs:.1}s {frames} frames: {} discards ({:.1}/{unit}), {} waits \
             {:.2} ms/{unit} [submitted {}, unsubmitted {}, budget {}]; reuse {} take {} grow {} \
             submit+grow {}; throttle submits {throttle}; render-pass splits {splits} \
             ({:.2}/{unit}); pool {:.1}/{:.1} MiB",
            t.discards,
            t.discards as f64 / per,
            waits(&t),
            t.wait_ns as f64 / 1e6 / per,
            t.waits[0],
            t.waits[1],
            t.waits[2],
            t.reuse,
            t.take,
            t.grow,
            t.submit_grow,
            splits as f64 / per,
            mib(pool.0),
            mib(pool.1),
        )];
        let mut v: Vec<(u32, Buf)> = bufs.into_iter().collect();
        v.sort_by(|a, b| {
            (b.1.wait_ns, b.1.discards)
                .cmp(&(a.1.wait_ns, a.1.discards))
                .then(a.0.cmp(&b.0))
        });
        for (id, b) in v.iter().take(8) {
            out.push(format!(
                "dynmap  buf {id} {} KiB: {:.1} discards/{unit}, {:.1} waits/{unit} {:.2} ms/{unit} \
                 [submitted {}, unsubmitted {}, budget {}]; reuse {} take {} grow {} submit+grow {}",
                b.len >> 10,
                b.discards as f64 / per,
                waits(b) as f64 / per,
                b.wait_ns as f64 / 1e6 / per,
                b.waits[0],
                b.waits[1],
                b.waits[2],
                b.reuse,
                b.take,
                b.grow,
                b.submit_grow,
            ));
        }
        out
    }

    #[cfg(test)]
    pub(crate) fn lines_for_test(frames: u64) -> Vec<String> {
        let mut bufs = FastMap::default();
        bufs.insert(
            7,
            Buf {
                len: 64 << 10,
                discards: 40,
                reuse: 30,
                grow: 2,
                waits: [0, 8, 0],
                wait_ns: 4_000_000,
                ..Buf::default()
            },
        );
        lines(
            Duration::from_secs(1),
            frames,
            (1, 5),
            bufs,
            (1 << 20, 8 << 20),
        )
    }
}

#[cfg(test)]
#[path = "dynpool_tests.rs"]
mod tests;
