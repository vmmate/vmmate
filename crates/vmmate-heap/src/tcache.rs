// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! Per-thread caches of free small blocks: the lock-free fast path.
//!
//! A thread's cache has 4 ways, each bound to one heap (pointer + serial); a way holds a bounded bin
//! of free slots per size class. Bins refill with half their capacity of consecutive slots (one
//! heap-lock round trip) and flush their oldest half when full. A fifth heap a thread uses evicts
//! the least recently used way, flushing its blocks into their heap when that heap's lock is free
//! (a busy one keeps its way, and the new heap goes through the heap lock this time). HeapCompact
//! bumps the heap's flush generation: every thread's way for it flushes on that thread's next use.
//! Blocks of 256 bytes and more count against a per-thread budget (BUDGET) across all ways: a full
//! budget makes a free flush half its bin, so a thread hoards at most about 1.6 MiB.
//!
//! Heap destroy never touches other threads' caches. A way whose heap was destroyed is detected by
//! its serial (a new heap at the same address has another one) or, when a thread runs out of ways,
//! by a liveness check under GLOBAL after the destroy epoch moved; its blocks are dropped with the
//! heap's memory, never dereferenced. A thread's exit flushes its ways into heaps that are still
//! alive, pinning each so that a concurrent destroy waits (heap.rs `destroy`).

use core::mem::size_of;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicU32, Ordering};

use crate::class::{self, NCLASS};
use crate::heap::{self, EPOCH, GLOBAL, Heap};
use crate::os;

pub mod x64;

const WAYS: usize = 4;
/// The slot value of a thread that already detached: no cache any more.
const DEAD: usize = 1;

/// Bin capacity per class: deep for the small classes the fast path lives on.
const fn cap(c: usize) -> usize {
    if c < 16 {
        64
    } else if c < 32 {
        32
    } else if c < 48 {
        8
    } else {
        2
    }
}

/// Classes from here on (256 bytes and up) count against BUDGET.
const BIG: usize = 16;
/// Bytes of BIG-class blocks one thread caches across its ways (one heap's full bins fit; the
/// classes below BIG hold at most 139 KiB per way).
const BUDGET: usize = 1 << 20;

/// Bytes of BIG-class blocks in bins `count`.
fn big_bytes(count: &[u8; NCLASS]) -> usize {
    (BIG..NCLASS)
        .map(|c| count[c] as usize * class::class_size(c))
        .sum()
}

const fn bases() -> [usize; NCLASS + 1] {
    let mut b = [0; NCLASS + 1];
    let mut c = 0;
    while c < NCLASS {
        b[c + 1] = b[c] + cap(c);
        c += 1;
    }
    b
}

const BASE: [usize; NCLASS + 1] = bases();
const TOTAL: usize = BASE[NCLASS];

#[repr(C, align(128))]
struct Way {
    heap: *mut Heap,
    serial: u64,
    /// EPOCH when the slow path last validated `heap` through this way ([`hit`]).
    epoch: u32,
    /// The heap's flush generation the bins were last flushed at (Heap::fast_ok).
    fgen: u32,
    /// TCache::clock when the thread last switched to this way (least recently used is evicted).
    used: u32,
    count: [u8; NCLASS],
    slots: [*mut u8; TOTAL],
}

#[repr(C, align(128))]
pub struct TCache {
    /// Bytes of BIG-class blocks cached in all ways.
    big: usize,
    /// The way the last hit used.
    mru: u32,
    clock: u32,
    epoch: u32,
    /// This thread's slab affinity (heap::NAFF), assigned round robin.
    aff: u32,
    next: *mut TCache,
    /// The x64 leaf's constants (`x64::CTX`), reached through the leaf's TCache argument.
    ctx: *const u8,
    /// Where the x64 leaves keep x3-x5 (the guest's R9-R11) until they know they hit.
    spill: [usize; 3],
    ways: [Way; WAYS],
}

/// The heaps the calling thread's cache ways hold (null: free way) and its BIG byte count, for
/// tests of eviction order and budget accounting.
#[doc(hidden)]
pub fn probe() -> ([*mut u8; WAYS], usize) {
    current(false).map_or(([null_mut(); WAYS], 0), |tc| {
        (tc.ways.each_ref().map(|w| w.heap as *mut u8), tc.big)
    })
}

/// The next affinity to hand out.
static NEXT_AFF: AtomicU32 = AtomicU32::new(0);

/// The calling thread's slab affinity (0 without a cache).
pub(crate) fn aff() -> usize {
    current(false).map_or(0, |tc| tc.aff as usize)
}

struct Pool(core::cell::UnsafeCell<*mut TCache>);
// SAFETY: guarded by GLOBAL.
unsafe impl Sync for Pool {}
static POOL: Pool = Pool(core::cell::UnsafeCell::new(null_mut()));

impl Way {
    /// Unbind the way, dropping its blocks (their heap is gone or flushed them); returns the BIG
    /// bytes it held.
    fn reset(&mut self) -> usize {
        let b = big_bytes(&self.count);
        self.heap = null_mut();
        self.serial = 0;
        self.count = [0; NCLASS];
        b
    }

    /// Return every cached slot to its slab and the BIG bytes they were. The heap's lock is held.
    fn flush(&mut self, heap: &Heap) -> usize {
        let b = big_bytes(&self.count);
        for (c, count) in self.count.iter_mut().enumerate() {
            for &p in &self.slots[BASE[c]..BASE[c] + *count as usize] {
                let (s, slot) = heap::slab_of(c, p as usize);
                heap::slab_put(heap, s, slot);
            }
            *count = 0;
        }
        b
    }
}

#[inline]
fn slot() -> Option<*mut *mut u8> {
    let s = os::tls_slot();
    (!s.is_null()).then_some(s)
}

fn current(create: bool) -> Option<&'static mut TCache> {
    let s = slot()?;
    // SAFETY: the slot is this thread's.
    let p = unsafe { *s };
    if p as usize == DEAD {
        return None;
    }
    if !p.is_null() {
        // SAFETY: only this thread uses its cache.
        return Some(unsafe { &mut *(p as *mut TCache) });
    }
    if !create {
        return None;
    }
    let tc = new_cache()?;
    // SAFETY: as above.
    unsafe { *s = tc as *mut TCache as *mut u8 };
    Some(tc)
}

fn new_cache() -> Option<&'static mut TCache> {
    GLOBAL.lock();
    // SAFETY: GLOBAL held.
    let pooled = unsafe {
        let head = *POOL.0.get();
        if !head.is_null() {
            *POOL.0.get() = (*head).next;
        }
        head
    };
    GLOBAL.unlock();
    let p = if pooled.is_null() {
        let os = os::get()?;
        let bytes = size_of::<TCache>().next_multiple_of(os.page_size);
        // SAFETY: plain OS calls; zeroed memory is a valid empty cache.
        unsafe {
            let p = (os.reserve)(bytes, 0);
            if p.is_null() {
                return None;
            }
            if (os.commit)(p, bytes, 0) == 0 {
                (os.release)(p, bytes);
                return None;
            }
            p as *mut TCache
        }
    } else {
        pooled
    };
    // SAFETY: ours alone now.
    let tc = unsafe { &mut *p };
    tc.next = null_mut();
    tc.big = 0;
    tc.mru = 0;
    tc.epoch = EPOCH.0.load(Ordering::Acquire);
    tc.aff = NEXT_AFF.fetch_add(1, Ordering::Relaxed) % heap::NAFF as u32;
    tc.ctx = x64::ctx();
    Some(tc)
}

/// Make way `i` the thread's most recently used one.
#[inline]
fn touch(tc: &mut TCache, i: usize) {
    tc.clock = tc.clock.wrapping_add(1);
    tc.ways[i].used = tc.clock;
    tc.mru = i as u32;
}

/// The way for `heap`, a heap the caller just validated (heap_ref), stamped with the current EPOCH
/// so later calls on this thread take [`hit`] without validating the handle again. Flushes the
/// way first when a HeapCompact asked for it. Returns its index.
fn way_for(tc: &mut TCache, heap: &Heap) -> Option<usize> {
    let e = EPOCH.0.load(Ordering::Acquire);
    let hp = heap.ptr();
    let mut idx = (0..WAYS).find(|&i| tc.ways[i].heap == hp);
    if let Some(i) = idx {
        let w = &mut tc.ways[i];
        let fgen = heap.flush_gen.load(Ordering::Acquire);
        if w.serial != heap.serial {
            // a destroyed heap's way: its blocks died with it
            tc.big -= w.reset();
            w.heap = hp;
            w.serial = heap.serial;
        } else if w.fgen != fgen {
            heap.lock.lock();
            tc.big -= w.flush(heap);
            heap.lock.unlock();
        }
        w.fgen = fgen;
        w.epoch = e;
        touch(tc, i);
        return Some(i);
    }
    idx = (0..WAYS).find(|&i| tc.ways[i].heap.is_null());
    if idx.is_none() && e != tc.epoch {
        tc.epoch = e;
        GLOBAL.lock();
        for w in tc.ways.iter_mut() {
            if !heap::alive_locked(w.heap, w.serial) {
                tc.big -= w.reset();
            }
        }
        GLOBAL.unlock();
        idx = (0..WAYS).find(|&i| tc.ways[i].heap.is_null());
    }
    let i = match idx {
        Some(i) => i,
        None => {
            // the way used longest ago: the largest age since its last switch
            let v = (0..WAYS).max_by_key(|&i| tc.clock.wrapping_sub(tc.ways[i].used))?;
            let (free, dropped) = release(&mut tc.ways[v], false);
            tc.big -= dropped;
            if !free {
                return None;
            }
            v
        }
    };
    let w = &mut tc.ways[i];
    w.heap = hp;
    w.serial = heap.serial;
    w.epoch = e;
    w.fgen = heap.flush_gen.load(Ordering::Acquire);
    touch(tc, i);
    Some(i)
}

/// Hand way `w`'s blocks back to its heap if that heap is still alive, pinning it so that a
/// concurrent destroy waits, and empty the way. `wait`: block on the heap lock (thread exit);
/// otherwise give up when another thread holds the lock (eviction may run while this thread holds
/// the new heap's lock, so waiting could deadlock against a thread holding them the other way
/// round). Returns whether the way is free now and the BIG bytes it gave up.
fn release(w: &mut Way, wait: bool) -> (bool, usize) {
    if w.heap.is_null() {
        return (true, 0);
    }
    GLOBAL.lock();
    let alive = heap::alive_locked(w.heap, w.serial);
    if alive {
        // SAFETY: alive under GLOBAL: the heap cannot be released before we unpin.
        unsafe { (*w.heap).pins.fetch_add(1, Ordering::AcqRel) };
    }
    GLOBAL.unlock();
    if !alive {
        return (true, w.reset());
    }
    // SAFETY: pinned.
    let heap = unsafe { &*w.heap };
    let locked = if wait {
        heap.lock.lock_unless(&heap.dying)
    } else {
        heap.dying.load(Ordering::Acquire) == 0 && heap.lock.try_lock()
    };
    let mut dropped = 0;
    if locked {
        dropped = w.flush(heap);
        heap.lock.unlock();
    }
    heap.pins.fetch_sub(1, Ordering::SeqCst);
    // the heap may be gone from here on: destroy waits on UNPINS, not on the heap
    heap::UNPINS.fetch_add(1, Ordering::SeqCst);
    if heap::DESTROYS_WAITING.load(Ordering::SeqCst) != 0
        && let Some(os) = os::get()
    {
        // SAFETY: a static word.
        unsafe { (os.wake)(heap::UNPINS.as_ptr()) };
    }
    if locked || wait {
        (true, dropped + w.reset())
    } else {
        (false, 0)
    }
}

/// The calling thread's way for handle `h` (and its BIG byte count) when the slow path validated
/// `h` through it and no heap was destroyed since (EPOCH unchanged): `h` is then a live heap with
/// thread caches, so the fast paths skip the handle's radix lookup. A HeapDestroy racing the call
/// itself is the app's use-after-destroy, as with the slow path's validation. The most recently
/// used way first.
#[inline]
fn hit(h: *mut u8) -> Option<(&'static mut Way, &'static mut usize)> {
    let tc = current(false)?;
    let e = EPOCH.0.load(Ordering::Acquire);
    let h = h as *mut Heap;
    let mut i = tc.mru as usize;
    if tc.ways[i].heap != h || tc.ways[i].epoch != e {
        i = (0..WAYS).find(|&i| tc.ways[i].heap == h && tc.ways[i].epoch == e)?;
        touch(tc, i);
    }
    Some((&mut tc.ways[i], &mut tc.big))
}

/// The fast HeapAlloc: a cached block of class `c` from this thread's way for `h`, or None for
/// the slow path (no way hit, empty bin, or a HeapLock in progress).
#[inline]
pub(crate) fn fast_alloc(h: *mut u8, c: usize) -> Option<(*mut u8, &'static Heap)> {
    let (w, big) = hit(h)?;
    let n = w.count[c] as usize;
    if n == 0 {
        return None;
    }
    // SAFETY: a hit way's heap is live.
    let heap = unsafe { &*w.heap };
    if !heap.fast_ok(w.fgen) {
        return None;
    }
    w.count[c] = (n - 1) as u8;
    if c >= BIG {
        *big -= class::class_size(c);
    }
    Some((w.slots[BASE[c] + n - 1], heap))
}

/// The fast HeapFree's way: this thread's way for `h` and its live heap, or None for the slow path.
#[inline]
pub(crate) fn fast_way(h: *mut u8) -> Option<(FastWay, &'static Heap)> {
    let (w, big) = hit(h)?;
    // SAFETY: a hit way's heap is live.
    let heap = unsafe { &*w.heap };
    heap.fast_ok(w.fgen).then_some((FastWay(w, big), heap))
}

/// A way found by [`fast_way`]; [`FastWay::push`] caches a freed block in it.
pub(crate) struct FastWay(&'static mut Way, &'static mut usize);

impl FastWay {
    #[inline]
    pub(crate) fn push(self, heap: &Heap, c: usize, p: *mut u8) {
        push(self.0, self.1, heap, c, p);
    }
}

/// Pop a free block of class `c` for `heap`, refilling the bin from the slabs when it is empty.
/// None when the heap is not cached, the thread has no cache or way, or the heap is out of memory.
#[inline]
pub(crate) fn alloc(heap: &Heap, c: usize) -> Option<*mut u8> {
    if !heap.cached() {
        return None;
    }
    let tc = current(true)?;
    let tcache_aff = tc.aff as usize;
    let i = way_for(tc, heap)?;
    let w = &mut tc.ways[i];
    let mut n = w.count[c] as usize;
    if n == 0 {
        let base = BASE[c];
        // small refills until the heap turns LFH, so HeapCompatibilityInformation switches after
        // about as many allocations as Wine's (heap::lfh_count counts blocks handed out)
        let want = if heap.compat.load(Ordering::Relaxed) == crate::HEAP_STD {
            (cap(c) / 2).clamp(1, 8)
        } else {
            (cap(c) / 2).max(1)
        };
        heap.lock.lock();
        n = heap::slab_take(heap, c, tcache_aff, &mut w.slots[base..base + want]);
        heap.lock.unlock();
        if n == 0 {
            return None;
        }
        w.slots[base..base + n].reverse();
        if c >= BIG {
            tc.big += n * class::class_size(c);
        }
    }
    n -= 1;
    w.count[c] = n as u8;
    if c >= BIG {
        tc.big -= class::class_size(c);
    }
    Some(w.slots[BASE[c] + n])
}

/// Cache a freed block of class `c` (its metadata already cleared). False when it must go back to
/// its slab instead.
#[inline]
pub(crate) fn free(heap: &Heap, c: usize, p: *mut u8) -> bool {
    if !heap.cached() {
        return false;
    }
    let Some(tc) = current(true) else {
        return false;
    };
    let Some(i) = way_for(tc, heap) else {
        return false;
    };
    push(&mut tc.ways[i], &mut tc.big, heap, c, p);
    true
}

/// Put `p` in `w`'s bin for class `c`, handing half the bin back to the slabs when it is full or,
/// for a BIG class, when the thread's BUDGET is.
#[inline]
fn push(w: &mut Way, big: &mut usize, heap: &Heap, c: usize, p: *mut u8) {
    let base = BASE[c];
    let mut n = w.count[c] as usize;
    let cs = if c >= BIG { class::class_size(c) } else { 0 };
    if n == cap(c) || (n > 0 && *big + cs > BUDGET) {
        let half = (n / 2).max(1);
        heap.lock.lock();
        for k in 0..half {
            let (s, slot) = heap::slab_of(c, w.slots[base + k] as usize);
            heap::slab_put(heap, s, slot);
        }
        heap.lock.unlock();
        w.slots.copy_within(base + half..base + n, base);
        n -= half;
        *big -= half * cs;
    }
    w.slots[base + n] = p;
    w.count[c] = (n + 1) as u8;
    *big += cs;
}

/// Give this thread's cached blocks of `heap` back to the slabs now (HeapCompact, after it bumped
/// the heap's flush generation for the other threads).
pub(crate) fn flush_own(heap: &Heap) {
    let Some(tc) = current(false) else { return };
    for w in tc.ways.iter_mut() {
        if w.heap == heap.ptr() && w.serial == heap.serial {
            let fgen = heap.flush_gen.load(Ordering::Acquire);
            heap.lock.lock();
            tc.big -= w.flush(heap);
            heap.lock.unlock();
            w.fgen = fgen;
        }
    }
}

/// Drop this thread's way for a heap being destroyed (its blocks die with the heap).
pub(crate) fn forget(heap: &Heap) {
    let Some(tc) = current(false) else { return };
    for w in tc.ways.iter_mut() {
        if w.heap == heap.ptr() {
            tc.big -= w.reset();
        }
    }
}

/// The thread is exiting: flush its ways into the heaps still alive and pool the cache. Later
/// allocations on this thread go through the heap locks.
pub fn thread_detach() {
    let Some(s) = slot() else { return };
    // SAFETY: the slot is this thread's.
    let p = unsafe { *s };
    // SAFETY: as above.
    unsafe { *s = DEAD as *mut u8 };
    if p.is_null() || p as usize == DEAD {
        return;
    }
    // SAFETY: this thread's cache, no longer reachable through the slot.
    let tc = unsafe { &mut *(p as *mut TCache) };
    for w in tc.ways.iter_mut() {
        release(w, true);
    }
    GLOBAL.lock();
    // SAFETY: GLOBAL held.
    unsafe {
        tc.next = *POOL.0.get();
        *POOL.0.get() = tc;
    }
    GLOBAL.unlock();
}
