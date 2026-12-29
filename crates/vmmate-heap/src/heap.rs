// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! Heaps, segments, slabs, medium runs and large blocks: everything behind the Rtl*Heap exports.
//!
//! Locking: [`GLOBAL`] guards the heap list, the serial/epoch counters and the thread-cache pool;
//! nothing holds it while taking a heap lock. A heap's lock guards its segments (unit bitmaps, run
//! maps, medium descriptors), its slab lists and bitmaps, and its large-block list. The per-slot
//! metadata of small blocks is atomic and written without the lock by the thread that owns the slot
//! (the allocating thread, or the freeing thread through one `swap`).

use core::cell::UnsafeCell;
use core::mem::size_of;
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicPtr, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::class::{self, NCLASS, SMALL_MAX, UNIT, UNIT_SHIFT};
use crate::lcache::{Evicted, Region};
use crate::os::{self, Os};
use crate::radix;
use crate::subheap::{self, FreeLists, SubBlock, Subheap};
use crate::sync::{Guard, Lock};
use crate::tcache;
use crate::*;

pub(crate) const PTR: usize = size_of::<usize>();
/// Wine's BLOCK_ALIGN: the tail-check and user-info sizes, and the allocation alignment.
pub(crate) const ALIGN: usize = 2 * PTR;
/// Blocks whose size (plus an 8-byte header, as Wine counts) reaches this get their own reservation
/// (Wine's HEAP_MIN_LARGE_BLOCK_SIZE: 0xfeff0 on 64-bit, 0x7eff8 on 32-bit).
pub const LARGE_MIN: usize = 0xffff * ALIGN - 0x1000;
/// Requests above this fail at once (no size arithmetic below can overflow).
/// The largest request served. 32-bit: just under 2 GiB, so large-address-aware apps get 1-2 GiB
/// blocks as on Windows, and every size computation (request + header rounded to 64 KiB) still
/// fits in 32 bits.
const MAX_REQUEST: usize = if PTR == 4 {
    0x7fff_0000
} else {
    isize::MAX as usize / 2
};
const SEG_FIRST: usize = 1 << 20;
const SEG_MAX: usize = 16 << 20;
/// Largest fixed heap (Wine: 0xffff0000).
const MAX_FIXED: usize = 0xffff_0000;

/// Out-of-line table of partial slabs per affinity and class (allocated lazily on first LFH slab).
type PartialTable = [[*mut Slab; NCLASS]; NAFF];

const HEAP_MAGIC: usize = 0x5041_4548_4d4d_5600u64 as usize; // "\0VMMHEAP"
const SEG_MAGIC: usize = 0x5345_474d_4d56_0001u64 as usize;
const SLAB_MAGIC: usize = 0x534c_4142_4d56_0002u64 as usize;
const LARGE_MAGIC: usize = 0x4c41_5247_4d56_0003u64 as usize;

// run map entries (one u32 per unit)
const R_KIND: u32 = 3 << 30;
const R_FREE: u32 = 0;
const R_SLAB: u32 = 1 << 30;
const R_CONT: u32 = 3 << 30;
const R_LEN: u32 = (1 << 30) - 1;

// small-block metadata (one u16 per slot)
pub(crate) const M_ALLOC: u16 = 0x8000;
const M_UFLAGS_SHIFT: u32 = 11;
pub(crate) const M_SLACK: u16 = 0x7ff;

pub(crate) const FILL_FREE: u32 = 0xfeee_feee;
pub(crate) const FILL_USED: u32 = 0xbaad_f00d;
pub(crate) const FILL_TAIL: u8 = 0xab;

/// The Windows 10 `_HEAP` prefix apps and CRTs read (signature, Flags, ForceFlags).
#[repr(C)]
pub struct WinPrefix {
    unknown1: [usize; 2],
    pub ffeeffee: u32,
    pub auto_flags: u32,
    unknown2: [usize; 7],
    unknown3: [u32; 2],
    unknown4: [usize; 3],
    pub flags: u32,
    pub force_flags: u32,
}

const _: () =
    assert!(core::mem::offset_of!(WinPrefix, flags) == if PTR == 8 { 0x70 } else { 0x40 });

#[repr(C, align(128))]
pub struct Heap {
    pub win: WinPrefix,
    magic: usize,
    pub(crate) serial: u64,
    /// Effective heap flags (creation flags, debug flags from the global flags).
    pub(crate) flags: u32,
    pub(crate) compat: AtomicU32,
    /// Nonzero once [`destroy`] started: thread-exit flushes give up.
    pub(crate) dying: AtomicU32,
    /// Thread-exit flushes in progress ([`tcache`]); destroy waits for 0.
    pub(crate) pins: AtomicU32,
    /// RtlLockHeap depth: while nonzero the thread-cache fast paths take the heap lock too, so
    /// HeapLock blocks other threads' HeapAlloc/HeapFree as on Windows.
    user_locks: AtomicU32,
    /// Bumped by HeapCompact: every thread's cache way for this heap flushes on its next use.
    pub(crate) flush_gen: AtomicU32,
    /// Blocks each size class handed out, until the heap turns LFH ([`lfh_count`]).
    lfh_taken: UnsafeCell<[u32; NCLASS]>,
    grow: UnsafeCell<usize>,
    /// Committed bytes the first segment keeps (the creation commit size).
    pub(crate) min_commit: usize,
    pub(crate) segs: UnsafeCell<*mut Segment>,
    pub(crate) large: UnsafeCell<*mut Large>,
    /// Slabs with free slots, per affinity and class ([`NAFF`]); allocated lazily on first LFH slab.
    partial: UnsafeCell<*mut PartialTable>,
    /// Empty slabs kept for reuse instead of decommitted ([`EMPTY_KEEP`]).
    empty_kept: UnsafeCell<u32>,
    next: UnsafeCell<*mut Heap>,
    pub(crate) lock: Lock,
    /// J3: large regions this heap released, kept for reuse ([`crate::lcache`]).
    lcache: UnsafeCell<crate::lcache::LCache>,
    // --- New fields appended strictly at the end so all abi::H_* offsets stay unchanged ---
    /// Wine-compatible back-end subheaps (subheap #0 first).
    pub(crate) subheaps: UnsafeCell<*mut Subheap>,
    /// Reservation size for the next secondary subheap (0x100000 doubling up to 0xfd0000).
    pub(crate) sub_grow: UnsafeCell<usize>,
    /// Per-class LFH activation bitmask (bit `c` set once class `c` crosses 0x11 allocations).
    pub(crate) lfh_classes: AtomicU64,
    /// Segregated free lists for [`Subheap`] blocks.
    pub(crate) free_lists: UnsafeCell<FreeLists>,
    /// Delayed-free ring buffer (`MAX_FREE_PENDING` pointers), allocated from the heap itself
    /// when `HEAP_GROWABLE | HEAP_FREE_CHECKING_ENABLED` are both set (Wine `heap->pending_free`).
    pub(crate) pending_free: UnsafeCell<*mut *mut SubBlock>,
    /// Next write cursor in `pending_free` (`0..MAX_FREE_PENDING`).
    pub(crate) pending_pos: UnsafeCell<usize>,
}

#[repr(C, align(128))]
pub struct Segment {
    magic: usize,
    pub(crate) heap: *mut Heap,
    pub(crate) base: usize,
    pub(crate) size: usize,
    /// Address of unit 0.
    pub(crate) data: usize,
    pub(crate) units: usize,
    pub(crate) free_units: UnsafeCell<usize>,
    pub(crate) committed: UnsafeCell<usize>,
    pub(crate) next: UnsafeCell<*mut Segment>,
    external: bool,
    bitmap: *mut u64,
    /// Units whose pages a freed run gave back ([`free_run`]; 1 = decommitted, below `committed`).
    dbits: *mut u64,
    /// Units marked in `dbits`.
    dunits: UnsafeCell<usize>,
    runmap: *const AtomicU32,
    med: *mut Med,
}

/// Reserved slot keeping [`Segment`] layout unchanged (medium blocks now live in [`Subheap`]).
#[repr(C)]
pub(crate) struct Med {
    _unused: [usize; 3],
}

/// Written once by [`slab_new`]; atomics because the free path's lookup and HeapSize read them
/// without the lock, and a stale pointer may race the run's reuse as a new slab.
#[repr(C, align(128))]
struct SlabRo {
    magic: AtomicUsize,
    heap: AtomicPtr<Heap>,
    class: AtomicU32,
    /// The affinity whose threads refill from this slab ([`NAFF`]).
    aff: AtomicU32,
}

#[repr(C, align(128))]
struct SlabRw {
    nfree: u32,
    scan: u32,
    next: *mut Slab,
    prev: *mut Slab,
    listed: bool,
    /// Empty and kept as the heap's reserve ([`slab_put`]).
    kept: bool,
}

/// A slab's header (2 cache lines: read-mostly, then lock-protected), followed by the free bitmap
/// (1 = free in the slab) and the per-slot metadata.
#[repr(C)]
pub struct Slab {
    ro: SlabRo,
    rw: UnsafeCell<SlabRw>,
}

const _: () = assert!(size_of::<Slab>() == class::SLAB_HDR);

#[repr(C)]
pub struct Large {
    magic: usize,
    pub(crate) heap: *mut Heap,
    pub(crate) size: usize,
    pub(crate) reserved: usize,
    pub(crate) uv: usize,
    pub(crate) uflags: usize,
    pub(crate) next: *mut Large,
    /// J3: the largest size this region ever handed out (bytes past it were never written).
    hw: usize,
}

/// Wine's ARENA_LARGE is 4 * BLOCK_ALIGN: large blocks start at the same offset of their region.
pub(crate) const LARGE_HDR: usize = size_of::<Large>();
const _: () = assert!(LARGE_HDR == 4 * ALIGN);

/// Field offsets and constants of [`Heap`], [`Segment`] and [`Slab`] that the x64 leaf
/// (`tcache::x64`) reads.
#[cfg_attr(
    not(any(target_arch = "aarch64", target_arch = "arm64ec")),
    allow(dead_code, reason = "read only by the aarch64 leaves")
)]
pub(crate) mod abi {
    use super::*;
    use core::mem::offset_of;

    pub(crate) const H_FLAGS: usize = offset_of!(Heap, flags);
    pub(crate) const H_USER_LOCKS: usize = offset_of!(Heap, user_locks);
    pub(crate) const H_FLUSH_GEN: usize = offset_of!(Heap, flush_gen);
    pub(crate) const S_HEAP: usize = offset_of!(Segment, heap);
    pub(crate) const S_DATA: usize = offset_of!(Segment, data);
    pub(crate) const S_UNITS: usize = offset_of!(Segment, units);
    pub(crate) const S_RUNMAP: usize = offset_of!(Segment, runmap);
    pub(crate) const SL_CLASS: usize = offset_of!(Slab, ro) + offset_of!(SlabRo, class);
    pub(crate) const SEG_MAGIC: usize = super::SEG_MAGIC;
    pub(crate) const SLAB_MAGIC: usize = super::SLAB_MAGIC;
    pub(crate) const R_SLAB: u32 = super::R_SLAB >> 30;
    pub(crate) const R_CONT: u32 = super::R_CONT >> 30;
    pub(crate) const R_LEN: u32 = super::R_LEN;

    const _: () = {
        assert!(offset_of!(Segment, magic) == 0);
        assert!(offset_of!(Slab, ro) + offset_of!(SlabRo, magic) == 0);
        // Pin exact 64-bit offsets read by the x64 assembly leaves (tcache/x64.rs) so no struct
        // change can silently break the leaf ABI.
        if PTR == 8 {
            assert!(H_FLAGS == 0x88);
            assert!(H_USER_LOCKS == 0x98);
            assert!(H_FLUSH_GEN == 0x9c);
            assert!(S_HEAP == 0x08);
            assert!(S_DATA == 0x20);
            assert!(S_UNITS == 0x28);
            assert!(S_RUNMAP == 0x68);
            assert!(SL_CLASS == 0x10);
        }
        // the leaf: run kinds in bits 30..32, the run's class in bits 16..24, a u32 class word,
        // M_ALLOC as bit 15, 4 KiB units (and on 64-bit, 16-byte alignment)
        assert!(super::R_KIND == 3 << 30 && NCLASS <= 256);
        assert!(super::M_ALLOC == 1 << 15);
        assert!(UNIT_SHIFT == 12 && (PTR != 8 || super::ALIGN == 16));
    };
}

// SAFETY: the cells are only touched under the heap's lock (or by the single thread an unserialized
// heap promises), as documented on each function.
unsafe impl Sync for Heap {}
// SAFETY: as above.
unsafe impl Sync for Segment {}
// SAFETY: as above.
unsafe impl Sync for Slab {}

struct Global {
    head: UnsafeCell<*mut Heap>,
    process: UnsafeCell<*mut Heap>,
}
// SAFETY: guarded by GLOBAL.
unsafe impl Sync for Global {}

pub(crate) static GLOBAL: Lock = Lock::new();
static HEAPS: Global = Global {
    head: UnsafeCell::new(null_mut()),
    process: UnsafeCell::new(null_mut()),
};
static SERIAL: AtomicU64 = AtomicU64::new(1);
/// Bumped by every destroy: thread caches look for dead ways when it moved. Read by every fast
/// path, written only by destroy: alone on its line.
#[repr(C, align(128))]
pub(crate) struct Epoch(pub(crate) AtomicU32);
pub(crate) static EPOCH: Epoch = Epoch(AtomicU32::new(0));
/// Bumped after every unpin (tcache), which [`destroy`] waits on.
pub(crate) static UNPINS: AtomicU32 = AtomicU32::new(0);
/// Destroys waiting on UNPINS: an unpin wakes them only when this is nonzero (SeqCst on both
/// sides, so either the unpin sees the waiter or the waiter sees the unpin).
pub(crate) static DESTROYS_WAITING: AtomicU32 = AtomicU32::new(0);

#[inline]
fn os() -> Option<&'static Os> {
    os::get()
}

#[inline]
const fn round_up(x: usize, a: usize) -> usize {
    (x + a - 1) & !(a - 1)
}

/// [`round_up`] of an app-controlled size: None when it overflows.
#[inline]
fn round_up_checked(x: usize, a: usize) -> Option<usize> {
    Some(x.checked_add(a - 1)? & !(a - 1))
}

// ---------------------------------------------------------------- handles

/// The heap behind a handle, validated through the radix map (never dereferences a handle that is
/// not ours).
pub fn heap_ref(h: *mut u8) -> Option<&'static Heap> {
    let a = h as usize;
    if a == 0 || !a.is_multiple_of(128) {
        return None;
    }
    let owner = radix::lookup(a);
    if owner == 0 {
        return None;
    }
    // SAFETY: radix owners are live subheap, segment or large headers of ours; all start with a
    // magic word, and a Subheap's `heap` field is only read after its magic matched.
    unsafe {
        let magic = *(owner as *const usize);
        if magic != subheap::SUBHEAP_MAGIC ^ owner {
            return None;
        }
        let sub = &*(owner as *const Subheap);
        if sub.heap as usize != a {
            return None;
        }
        let heap = &*(a as *const Heap);
        (heap.magic == HEAP_MAGIC ^ a).then_some(heap)
    }
}

/// Is this handle one of our heaps?
pub fn is_ours(h: *mut u8) -> bool {
    heap_ref(h).is_some()
}

impl Heap {
    #[inline]
    pub(crate) fn ptr(&self) -> *mut Heap {
        self as *const Heap as *mut Heap
    }

    /// The thread-cache fast paths may serve a way stamped with flush generation `fgen`: no thread
    /// holds RtlLockHeap and no HeapCompact asked the caches to flush since.
    #[inline]
    pub(crate) fn fast_ok(&self, fgen: u32) -> bool {
        self.user_locks.load(Ordering::Relaxed) == 0
            && self.flush_gen.load(Ordering::Relaxed) == fgen
    }

    /// Another thread may hold RtlLockHeap: the fast paths serialize behind it, as Windows'
    /// back end does; once the heap is LFH they do not (Wine's kernel32 heap test checks both).
    #[inline]
    pub(crate) fn user_locked(&self) -> bool {
        self.user_locks.load(Ordering::Relaxed) != 0
            && self.serialized()
            && self.compat.load(Ordering::Relaxed) == HEAP_STD
    }

    #[inline]
    pub(crate) fn serialized(&self) -> bool {
        self.flags & HEAP_NO_SERIALIZE == 0
    }

    #[inline]
    /// Thread caches serve the heap: growable, serialized, and no debug checks (a whole-heap check
    /// under the lock must not see slots that other threads' caches are changing).
    pub(crate) fn cached(&self) -> bool {
        self.flags
            & (HEAP_NO_SERIALIZE
                | HEAP_GROWABLE
                | HEAP_TAIL_CHECKING_ENABLED
                | HEAP_FREE_CHECKING_ENABLED
                | HEAP_VALIDATE_ALL
                | HEAP_VALIDATE_PARAMS)
            == HEAP_GROWABLE
    }

    #[inline]
    pub(crate) fn exec(&self) -> i32 {
        i32::from(self.flags & HEAP_CREATE_ENABLE_EXECUTE != 0)
    }

    #[inline]
    pub(crate) fn tail(&self) -> usize {
        if self.flags & HEAP_TAIL_CHECKING_ENABLED != 0 {
            ALIGN
        } else {
            0
        }
    }

    /// Wine's heap_get_flags: the call's flags that matter, on top of the heap's.
    #[inline]
    pub(crate) fn eff(&self, flags: u32) -> u32 {
        let mut f = flags;
        if f & (HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED) != 0 {
            f |= HEAP_CHECKING_ENABLED;
        }
        f &= HEAP_GENERATE_EXCEPTIONS
            | HEAP_NO_SERIALIZE
            | HEAP_ZERO_MEMORY
            | HEAP_REALLOC_IN_PLACE_ONLY
            | HEAP_CHECKING_ENABLED
            | HEAP_USER_FLAGS_MASK;
        self.flags | f
    }

    pub(crate) fn segments(&self) -> SegIter {
        // SAFETY: the list is read under the heap lock by every caller.
        SegIter(unsafe { *self.segs.get() })
    }

    pub(crate) fn subheaps(&self) -> SubIter {
        // SAFETY: the list is read under the heap lock by every caller.
        SubIter(unsafe { *self.subheaps.get() })
    }
}

pub(crate) struct SubIter(*mut Subheap);

impl Iterator for SubIter {
    type Item = &'static Subheap;
    fn next(&mut self) -> Option<&'static Subheap> {
        // SAFETY: subheaps stay alive while linked; callers hold the heap lock.
        let s = unsafe { self.0.as_ref()? };
        self.0 = s.next;
        Some(s)
    }
}

pub(crate) struct SegIter(*mut Segment);

impl Iterator for SegIter {
    type Item = &'static Segment;
    fn next(&mut self) -> Option<&'static Segment> {
        // SAFETY: segments stay alive while linked; callers hold the heap lock.
        let s = unsafe { self.0.as_ref()? };
        // SAFETY: as above.
        self.0 = unsafe { *s.next.get() };
        Some(s)
    }
}

// ---------------------------------------------------------------- segments

impl Segment {
    #[inline]
    pub(crate) fn run(&self, u: usize) -> u32 {
        // SAFETY: callers pass u < units.
        unsafe { (*self.runmap.add(u)).load(Ordering::Acquire) }
    }

    #[inline]
    fn set_run(&self, u: usize, v: u32) {
        // SAFETY: callers pass u < units and hold the heap lock.
        unsafe { (*self.runmap.add(u)).store(v, Ordering::Release) }
    }

    #[inline]
    pub(crate) fn unit_addr(&self, u: usize) -> usize {
        self.data + (u << UNIT_SHIFT)
    }

    /// Start unit of the run containing unit `u`, and its entry.
    pub(crate) fn run_start(&self, u: usize) -> Option<(usize, u32)> {
        let e = self.run(u);
        let s = if e & R_KIND == R_CONT {
            u.checked_sub((e & R_LEN) as usize)?
        } else {
            u
        };
        let e = self.run(s);
        (e & R_KIND == R_SLAB).then_some((s, e))
    }

    #[inline]
    fn free_bit(&self, u: usize) -> bool {
        // SAFETY: u < units; the heap lock is held.
        unsafe { *self.bitmap.add(u / 64) >> (u % 64) & 1 != 0 }
    }

    fn set_free(&self, u: usize, n: usize, free: bool) {
        for i in u..u + n {
            // SAFETY: i < units; the heap lock is held.
            unsafe {
                let w = &mut *self.bitmap.add(i / 64);
                if free {
                    *w |= 1 << (i % 64);
                } else {
                    *w &= !(1u64 << (i % 64));
                }
            }
        }
    }

    /// Mark units `[u, u + n)` decommitted or committed. Heap lock held.
    fn set_dbits(&self, u: usize, n: usize, on: bool) {
        for i in u..(u + n).min(self.units) {
            // SAFETY: i < units; the heap lock is held.
            unsafe {
                let w = &mut *self.dbits.add(i / 64);
                let was = *w >> (i % 64) & 1 != 0;
                if on {
                    *w |= 1 << (i % 64);
                } else {
                    *w &= !(1u64 << (i % 64));
                }
                match (was, on) {
                    (false, true) => *self.dunits.get() += 1,
                    (true, false) => *self.dunits.get() -= 1,
                    _ => {}
                }
            }
        }
    }

    /// Lower the commit mark to `end` bytes from `base` after decommitting above it. Heap lock held.
    fn lower_commit(&self, end: usize) {
        // SAFETY: heap lock held.
        unsafe { *self.committed.get() = end };
        let first = (self.base + end).saturating_sub(self.data).div_ceil(UNIT);
        self.set_dbits(first, self.units.saturating_sub(first), false);
    }

    /// Bytes of free units that are committed (free and not given back, below the commit mark).
    fn free_committed(&self) -> usize {
        let cu =
            (self.committed().saturating_sub(self.data - self.base) >> UNIT_SHIFT).min(self.units);
        // SAFETY: heap lock held by callers.
        let d = unsafe { *self.dunits.get() };
        (self.free_units() - d).saturating_sub(self.units - cu) << UNIT_SHIFT
    }

    fn any_dbit(&self, u: usize, n: usize) -> bool {
        // SAFETY: as above.
        (u..u + n).any(|i| unsafe { *self.dbits.add(i / 64) >> (i % 64) & 1 != 0 })
    }

    /// Commit again the pages of `[u, u + n)` that a freed run gave back. Heap lock held.
    fn recommit(&self, u: usize, n: usize, exec: i32) -> bool {
        if !self.any_dbit(u, n) {
            return true;
        }
        let Some(os) = os() else { return false };
        let a = (self.unit_addr(u) & !(os.page_size - 1)).max(self.base);
        let b = round_up(self.unit_addr(u + n), os.page_size).min(self.base + self.committed());
        // SAFETY: [a, b) lies in the committed part of our reservation; committing pages again
        // keeps the contents of those already committed.
        if a < b && unsafe { (os.commit)(a as *mut u8, b - a, exec) } == 0 {
            return false;
        }
        let first = a.saturating_sub(self.data) >> UNIT_SHIFT;
        self.set_dbits(first, (b - self.data.max(a)) >> UNIT_SHIFT, false);
        true
    }

    /// First run of `n` free units whose address is aligned to `align` bytes.
    fn find(&self, n: usize, align: usize) -> Option<usize> {
        let a = (align >> UNIT_SHIFT).max(1);
        let skew = (self.data >> UNIT_SHIFT) % a;
        let mut i = (a - skew) % a;
        while i + n <= self.units {
            match (i..i + n).rev().find(|&k| !self.free_bit(k)) {
                None => return Some(i),
                Some(used) => {
                    let next = used + 1;
                    i = next + (a - (next + skew) % a) % a;
                }
            }
        }
        None
    }

    /// Commit up to `end` (an address in the segment). Heap lock held.
    fn commit_to(&self, end: usize, exec: i32) -> bool {
        let Some(os) = os() else { return false };
        // SAFETY: the heap lock is held.
        let committed = unsafe { &mut *self.committed.get() };
        let need = end - self.base;
        if need <= *committed {
            return true;
        }
        let new = round_up(need, os.page_size.max(0x10000)).min(self.size);
        // SAFETY: [base + committed, base + new) lies in our reservation.
        if unsafe { (os.commit)((self.base + *committed) as *mut u8, new - *committed, exec) } == 0
        {
            return false;
        }
        *committed = new;
        true
    }

    #[inline]
    pub(crate) fn committed(&self) -> usize {
        // SAFETY: a plain read; callers hold the heap lock.
        unsafe { *self.committed.get() }
    }

    #[inline]
    pub(crate) fn free_units(&self) -> usize {
        // SAFETY: as above.
        unsafe { *self.free_units.get() }
    }

    /// Lay out a segment header at `at` for the reservation `[base, base + size)`, of which
    /// `committed` bytes are committed. None when the header does not fit the committed part.
    ///
    /// # Safety
    /// `at` is 128-aligned, in the reservation, and `[base, base + committed)` is writable.
    unsafe fn init(
        at: usize,
        base: usize,
        size: usize,
        committed: usize,
        heap: *mut Heap,
        external: bool,
    ) -> Option<*mut Segment> {
        let tables = at + size_of::<Segment>();
        let end = base + size;
        let mut units = end.saturating_sub(tables) >> UNIT_SHIFT;
        let (bitmap_at, dbits_at, runmap_at, data) = loop {
            let bm = tables;
            let db = bm + units.div_ceil(64) * 8;
            let rm = round_up(db + units.div_ceil(64) * 8, 8);
            let data = round_up(rm + units * 4, UNIT);
            if data + (units << UNIT_SHIFT) <= end {
                break (bm, db, rm, data);
            }
            if units == 0 {
                return None;
            }
            units -= 1;
        };
        let hdr_end = runmap_at + units * 4;
        if hdr_end > base + committed {
            return None;
        }
        let seg = at as *mut Segment;
        // SAFETY: the header region is committed (checked above) and ours.
        unsafe {
            ptr::write(
                seg,
                Segment {
                    magic: SEG_MAGIC ^ at,
                    heap,
                    base,
                    size,
                    data,
                    units,
                    free_units: UnsafeCell::new(units),
                    committed: UnsafeCell::new(committed),
                    next: UnsafeCell::new(null_mut()),
                    external,
                    bitmap: bitmap_at as *mut u64,
                    dbits: dbits_at as *mut u64,
                    dunits: UnsafeCell::new(0),
                    runmap: runmap_at as *const AtomicU32,
                    med: null_mut(),
                },
            );
            ptr::write_bytes(bitmap_at as *mut u8, 0, hdr_end - bitmap_at);
            (*seg).set_free(0, units, true);
        }
        Some(seg)
    }
}

/// Reserve and lay out a new segment for `heap` with room for `need` bytes of units. Heap lock held.
fn new_segment(heap: &Heap, need: usize) -> Option<&'static Segment> {
    let os = os()?;
    // SAFETY: heap lock held.
    let grow = unsafe { &mut *heap.grow.get() };
    let size = round_up((need + need / 32 + 0x20000).max(*grow), radix::GRAN);
    // SAFETY: plain OS calls on memory we own until linked.
    unsafe {
        let base = (os.reserve)(size, heap.exec()) as usize;
        if base == 0 {
            return None;
        }
        let hdr = round_up(
            size_of::<Segment>() + (size >> UNIT_SHIFT) * 5,
            os.page_size,
        );
        if (os.commit)(base as *mut u8, hdr, heap.exec()) == 0 {
            (os.release)(base as *mut u8, size);
            return None;
        }
        let Some(seg) = Segment::init(base, base, size, hdr, heap.ptr(), false) else {
            (os.release)(base as *mut u8, size);
            return None;
        };
        if !radix::set(base, size, seg as usize) {
            (os.release)(base as *mut u8, size);
            return None;
        }
        *grow = (*grow * 2).min(SEG_MAX);
        let mut tail = heap.segs.get();
        while !(*tail).is_null() {
            tail = (**tail).next.get();
        }
        *tail = seg;
        Some(&*seg)
    }
}

/// Take `n` units aligned to `align` bytes from any segment (growing the heap when allowed) and
/// mark them as one run with the start entry `start`. Heap lock held.
fn alloc_run(heap: &Heap, n: usize, align: usize, start: u32) -> Option<(&'static Segment, usize)> {
    let found = heap.segments().find_map(|s| {
        (s.free_units() >= n)
            .then(|| s.find(n, align))
            .flatten()
            .map(|u| (s, u))
    });
    let (seg, u) = match found {
        Some(x) => x,
        None if heap.flags & HEAP_GROWABLE != 0 => {
            let s = new_segment(heap, n * UNIT + align)?;
            (s, s.find(n, align)?)
        }
        None => return None,
    };
    if !seg.commit_to(seg.unit_addr(u + n), heap.exec()) || !seg.recommit(u, n, heap.exec()) {
        return None;
    }
    seg.set_free(u, n, false);
    // SAFETY: heap lock held.
    unsafe { *seg.free_units.get() -= n };
    seg.set_run(u, start);
    for k in 1..n {
        seg.set_run(u + k, R_CONT | k as u32);
    }
    Some((seg, u))
}

/// Freed runs of at least this many bytes give their whole pages back ([`free_run`]) once their
/// segment holds more than RETAIN_MIN and a quarter of its commit in free committed units: a heap
/// that churns blocks reuses committed memory instead of paying a decommit and a commit each time
/// (both are system calls, under Wine each takes the virtual memory lock).
const DECOMMIT_MIN: usize = 0x10000;
const RETAIN_MIN: usize = 1 << 20;

/// Give a run's units back. Heap lock held. A run of DECOMMIT_MIN bytes or more decommits its
/// whole pages (free-checking heaps keep theirs: they hold the free fill); a secondary segment
/// left empty decommits all its data.
fn free_run(heap: &Heap, seg: &Segment, u: usize, n: usize) {
    for k in 0..n {
        seg.set_run(u + k, R_FREE);
    }
    seg.set_free(u, n, true);
    // SAFETY: heap lock held.
    let free = unsafe {
        *seg.free_units.get() += n;
        *seg.free_units.get()
    };
    if free == seg.units && seg.base != heap.ptr() as usize && !seg.external {
        decommit_data(seg);
        return;
    }
    if n << UNIT_SHIFT < DECOMMIT_MIN
        || heap.flags & HEAP_FREE_CHECKING_ENABLED != 0
        || seg.free_committed() <= RETAIN_MIN.max(seg.committed() / 4)
    {
        return;
    }
    let Some(os) = os() else { return };
    let a = round_up(seg.unit_addr(u), os.page_size);
    let b = (seg.unit_addr(u + n) & !(os.page_size - 1)).min(seg.base + seg.committed());
    if a < b {
        // SAFETY: [a, b) holds whole pages of free units of ours; heap lock held.
        unsafe { (os.decommit)(a as *mut u8, b - a) };
        seg.set_dbits((a - seg.data) >> UNIT_SHIFT, (b - a) >> UNIT_SHIFT, true);
    }
}

/// An empty secondary segment gives its data pages back but stays reserved and linked until
/// HeapDestroy: a racing lookup of a stale pointer (a double free, HeapSize after free) then still
/// finds a valid header and a free run map instead of released memory, and the next growth reuses
/// it. Heap lock held.
fn decommit_data(seg: &Segment) {
    let Some(os) = os() else { return };
    let end = round_up(seg.data - seg.base, os.page_size);
    // SAFETY: heap lock held; the segment holds no live block.
    unsafe {
        let committed = &mut *seg.committed.get();
        if end < *committed {
            (os.decommit)((seg.base + end) as *mut u8, *committed - end);
            seg.lower_commit(end);
        }
    }
}

// ---------------------------------------------------------------- slabs

impl Slab {
    #[inline]
    pub(crate) fn class(&self) -> usize {
        self.ro.class.load(Ordering::Relaxed) as usize
    }

    #[inline]
    fn aff(&self) -> usize {
        self.ro.aff.load(Ordering::Relaxed) as usize
    }

    #[inline]
    fn words(&self) -> usize {
        class::nslots(self.class()).div_ceil(64)
    }

    #[inline]
    pub(crate) fn bitmap(&self) -> *mut u64 {
        (self as *const Slab as usize + class::SLAB_HDR) as *mut u64
    }

    #[inline]
    pub(crate) fn meta(&self, slot: usize) -> &AtomicU16 {
        self.meta_c(self.class(), slot)
    }

    /// [`Slab::meta`] for a slab the caller knows is of class `c` (no header read).
    #[inline]
    pub(crate) fn meta_c(&self, c: usize, slot: usize) -> &AtomicU16 {
        let at = self as *const Slab as usize + class::meta_off(c) + slot * 2;
        // SAFETY: slot < nslots(c), inside the slab header area (class::geometry).
        unsafe { &*(at as *const AtomicU16) }
    }

    #[inline]
    pub(crate) fn slot_addr(&self, slot: usize) -> usize {
        self as *const Slab as usize
            + class::first_off(self.class())
            + slot * class::class_size(self.class())
    }

    #[inline]
    pub(crate) fn is_free_in_slab(&self, slot: usize) -> bool {
        // SAFETY: slot < nslots; heap lock held by callers.
        unsafe { *self.bitmap().add(slot / 64) >> (slot % 64) & 1 != 0 }
    }

    #[allow(
        clippy::mut_from_ref,
        reason = "the lock-protected half of the header; callers hold the heap lock"
    )]
    fn rw(&self) -> &mut SlabRw {
        // SAFETY: heap lock held by callers.
        unsafe { &mut *self.rw.get() }
    }

    #[inline]
    pub(crate) fn heap(&self) -> *mut Heap {
        self.ro.heap.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn valid(&self) -> bool {
        self.ro.magic.load(Ordering::Acquire) == SLAB_MAGIC ^ (self as *const Slab as usize)
            && self.class() < NCLASS
    }
}

/// The slab and slot of a block pointer of class `c` (no validation).
#[inline]
pub(crate) fn slab_of(c: usize, p: usize) -> (&'static Slab, usize) {
    let s = p & !(class::slab_bytes(c) - 1);
    // SAFETY: callers pass a pointer handed out from a class-`c` slab.
    (
        unsafe { &*(s as *const Slab) },
        class::slot_div(c, p - s - class::first_off(c)),
    )
}

#[allow(
    clippy::mut_from_ref,
    reason = "lock-protected slab lists; callers hold the heap lock"
)]
/// Affinity lists per heap and class: a thread refills only from slabs of its affinity (assigned
/// round robin when its cache is made), so threads do not share slabs, and with them the lines of
/// slot metadata every HeapAlloc and HeapFree writes; Wine's LFH (bin affinity groups) and
/// Windows' LFH (affinity slots) bound their per-thread groups the same way. More affinities than
/// this buy little and cost one partial slab per class each.
pub(crate) const NAFF: usize = if PTR == 8 { 8 } else { 4 };

#[inline]
fn partial_bytes(page_size: usize) -> usize {
    round_up(size_of::<PartialTable>(), page_size)
}

#[allow(
    clippy::mut_from_ref,
    reason = "the heap lock serializes every user of the lists"
)]
fn partial_opt(heap: &Heap) -> Option<&mut PartialTable> {
    // SAFETY: heap lock held by callers.
    unsafe { (*heap.partial.get()).as_mut() }
}

/// Lazily allocate the out-of-line [`PartialTable`] on first LFH slab creation. Heap lock held.
#[allow(
    clippy::mut_from_ref,
    reason = "the heap lock serializes every user of the lists"
)]
fn ensure_partial(heap: &Heap) -> Option<&mut PartialTable> {
    // SAFETY: heap lock held.
    let slot = unsafe { &mut *heap.partial.get() };
    if !slot.is_null() {
        // SAFETY: allocated and committed by us, freed only in destroy.
        return Some(unsafe { &mut **slot });
    }
    let os = os()?;
    let bytes = partial_bytes(os.page_size);
    // SAFETY: plain OS calls; fresh committed pages are zeroed (all null pointers).
    let p = unsafe {
        let p = (os.reserve)(bytes, 0);
        if p.is_null() {
            return None;
        }
        if (os.commit)(p, bytes, 0) == 0 {
            (os.release)(p, bytes);
            return None;
        }
        p as *mut PartialTable
    };
    *slot = p;
    // SAFETY: committed and ours until destroy.
    Some(unsafe { &mut *p })
}

fn list(heap: &Heap, s: &Slab) {
    let rw = s.rw();
    if rw.listed {
        return;
    }
    let Some(tbl) = partial_opt(heap) else {
        return;
    };
    let head = &mut tbl[s.aff()][s.class()];
    rw.prev = null_mut();
    rw.next = *head;
    if let Some(n) = unsafe_ref(*head) {
        n.rw().prev = s as *const Slab as *mut Slab;
    }
    *head = s as *const Slab as *mut Slab;
    rw.listed = true;
}

fn unlist(heap: &Heap, s: &Slab) {
    let rw = s.rw();
    if !rw.listed {
        return;
    }
    if let Some(n) = unsafe_ref(rw.next) {
        n.rw().prev = rw.prev;
    }
    match unsafe_ref(rw.prev) {
        Some(p) => p.rw().next = rw.next,
        None => {
            if let Some(tbl) = partial_opt(heap) {
                tbl[s.aff()][s.class()] = rw.next;
            }
        }
    }
    rw.listed = false;
}

#[inline]
fn unsafe_ref(s: *mut Slab) -> Option<&'static Slab> {
    // SAFETY: list pointers are null or live slabs of the same heap (heap lock held).
    unsafe { s.as_ref() }
}

fn slab_new(heap: &Heap, c: usize, aff: usize) -> Option<&'static Slab> {
    let units = class::slab_units(c);
    let (seg, u) = alloc_run(
        heap,
        units,
        units * UNIT,
        R_SLAB | (c as u32) << 16 | units as u32,
    )?;
    let at = seg.unit_addr(u);
    let n = class::nslots(c);
    let words = n.div_ceil(64);
    // SAFETY: the run is committed and ours; only lookups of stale pointers may read the header
    // (its atomic half) while we write it.
    unsafe {
        let ro = &(*(at as *const Slab)).ro;
        ro.heap.store(heap.ptr(), Ordering::Relaxed);
        ro.class.store(c as u32, Ordering::Relaxed);
        ro.aff.store(aff as u32, Ordering::Relaxed);
        ro.magic.store(SLAB_MAGIC ^ at, Ordering::Release);
        ptr::write(
            (*(at as *const Slab)).rw.get(),
            SlabRw {
                nfree: n as u32,
                scan: 0,
                next: null_mut(),
                prev: null_mut(),
                listed: false,
                kept: false,
            },
        );
        let bm = (at + class::SLAB_HDR) as *mut u64;
        for w in 0..words {
            let bits = if (w + 1) * 64 <= n {
                !0u64
            } else {
                (1u64 << (n % 64)) - 1
            };
            *bm.add(w) = bits;
        }
        ptr::write_bytes(bm.add(words) as *mut u8, 0, n * 2);
        if heap.flags & HEAP_FREE_CHECKING_ENABLED != 0 {
            fill32(
                at + class::first_off(c),
                n * class::class_size(c),
                FILL_FREE,
            );
        }
        let s = &*(at as *const Slab);
        list(heap, s);
        Some(s)
    }
}

/// Take up to `out.len()` free slots of class `c` (consecutive slots of one slab first). Heap lock
/// held (or an unserialized heap). Slabs of affinity `aff` first, then a new one of that
/// affinity, then (out of memory) any affinity's. Returns how many were taken.
pub(crate) fn slab_take(heap: &Heap, c: usize, aff: usize, out: &mut [*mut u8]) -> usize {
    if ensure_partial(heap).is_none() {
        return 0;
    }
    let mut n = 0;
    while n < out.len() {
        let head = partial_opt(heap).map_or(null_mut(), |t| t[aff][c]);
        let s = match unsafe_ref(head) {
            Some(s) => s,
            None => match slab_new(heap, c, aff).or_else(|| {
                let tbl = partial_opt(heap)?;
                (0..NAFF).find_map(|a| unsafe_ref(tbl[a][c]))
            }) {
                Some(s) => s,
                None => break,
            },
        };
        let rw = s.rw();
        if rw.kept {
            rw.kept = false;
            // SAFETY: heap lock held.
            unsafe { *heap.empty_kept.get() -= 1 };
        }
        let words = s.words();
        let bm = s.bitmap();
        let mut w = rw.scan as usize;
        while w < words && n < out.len() {
            // SAFETY: w < words.
            let word = unsafe { &mut *bm.add(w) };
            while *word != 0 && n < out.len() {
                let b = word.trailing_zeros() as usize;
                *word &= *word - 1;
                out[n] = s.slot_addr(w * 64 + b) as *mut u8;
                n += 1;
                rw.nfree -= 1;
            }
            if *word == 0 {
                w += 1;
            }
        }
        rw.scan = w as u32;
        if rw.nfree == 0 {
            unlist(heap, s);
        }
    }
    n
}

/// Empty slabs a heap keeps (each the only one of its class and affinity with free slots); others
/// go back to the segment, which decommits their pages (Wine's heap keeps every free block
/// committed; ours bounds an idle heap's commit instead).
const EMPTY_KEEP: u32 = 4;

/// Return slot `slot` of `s` to its slab. Heap lock held. An empty slab is released unless it is
/// the only slab of its class and affinity with free slots and the heap keeps fewer than
/// EMPTY_KEEP empty slabs.
pub(crate) fn slab_put(heap: &Heap, s: &Slab, slot: usize) {
    let rw = s.rw();
    // SAFETY: slot < nslots.
    unsafe { *s.bitmap().add(slot / 64) |= 1 << (slot % 64) };
    rw.nfree += 1;
    rw.scan = rw.scan.min((slot / 64) as u32);
    list(heap, s);
    if rw.nfree as usize != class::nslots(s.class()) || rw.kept {
        return;
    }
    // SAFETY: heap lock held.
    let kept = unsafe { &mut *heap.empty_kept.get() };
    // free-checking heaps keep every lone empty slab, so HeapValidate still sees its free fill
    if rw.next.is_null()
        && rw.prev.is_null()
        && (*kept < EMPTY_KEEP || heap.flags & HEAP_FREE_CHECKING_ENABLED != 0)
    {
        rw.kept = true;
        *kept += 1;
    } else {
        unlist(heap, s);
        let at = s as *const Slab as usize;
        let units = class::slab_units(s.class());
        if let Some(seg) = segment_of(at) {
            free_run(heap, seg, (at - seg.data) >> UNIT_SHIFT, units);
        }
    }
}

/// The segment (of any heap) containing `p`, through the radix map.
#[inline]
pub(crate) fn segment_of(p: usize) -> Option<&'static Segment> {
    let owner = radix::lookup(p);
    if owner == 0 {
        return None;
    }
    // SAFETY: radix owners start with a magic word (segment or large header).
    unsafe { (*(owner as *const usize) == SEG_MAGIC ^ owner).then(|| &*(owner as *const Segment)) }
}

#[inline]
pub(crate) fn large_of(p: usize) -> Option<&'static Large> {
    let owner = radix::lookup(p);
    if owner == 0 {
        return None;
    }
    // SAFETY: as above.
    unsafe { (*(owner as *const usize) == LARGE_MAGIC ^ owner).then(|| &*(owner as *const Large)) }
}

pub(crate) fn fill32(at: usize, bytes: usize, v: u32) {
    let p = at as *mut u32;
    for i in 0..bytes / 4 {
        // SAFETY: callers pass memory of ours of at least `bytes` bytes, 4-aligned.
        unsafe { p.add(i).write(v) };
    }
}

// ---------------------------------------------------------------- blocks

/// A located, allocated block.
#[derive(Clone, Copy)]
pub(crate) enum Blk {
    Small {
        slab: &'static Slab,
        slot: usize,
    },
    Sub {
        sub: &'static Subheap,
        blk: *mut SubBlock,
    },
    Large(&'static Large),
}

/// Fast lock-free lookup for a live small (LFH) block of `heap` at `p`. Never reads in-band
/// [`SubBlock`] headers, so it is safe without holding `heap.lock`.
#[inline]
fn locate_small(heap: &Heap, p: usize) -> Option<(&'static Slab, usize)> {
    if p == 0 || !p.is_multiple_of(ALIGN) {
        return None;
    }
    let seg = segment_of(p)?;
    if seg.heap != heap.ptr() || p < seg.data || p >= seg.unit_addr(seg.units) {
        return None;
    }
    let (start, e) = seg.run_start((p - seg.data) >> UNIT_SHIFT)?;
    let run = seg.unit_addr(start);
    let c = ((e >> 16) & 0xff) as usize;
    if c >= NCLASS || run & (class::slab_bytes(c) - 1) != 0 {
        return None;
    }
    // SAFETY: a slab run starts with its header.
    let slab = unsafe { &*(run as *const Slab) };
    if !slab.valid() || slab.class() != c {
        return None;
    }
    let off = p.checked_sub(run + class::first_off(c))?;
    let slot = class::slot_div(c, off);
    if slot >= class::nslots(c) || slot * class::class_size(c) != off {
        return None;
    }
    (slab.meta_c(c, slot).load(Ordering::Acquire) & M_ALLOC != 0).then_some((slab, slot))
}

/// True if `p` points inside a [`Subheap`] reservation (checked via the radix owner's magic word;
/// safe without holding `heap.lock` because subheaps stay reserved until `destroy`).
#[inline]
fn is_subheap_ptr(p: usize) -> bool {
    p != 0 && p.is_multiple_of(ALIGN) && subheap::subheap_of(p).is_some()
}

/// The allocated block of `heap` starting at `p`, or None for anything else (another heap's
/// block, an interior or freed pointer, garbage). Never touches memory that is not ours.
/// Callers touching [`Blk::Sub`] must hold `heap.lock` (unless `HEAP_NO_SERIALIZE`).
pub(crate) fn locate(heap: &Heap, p: usize) -> Option<Blk> {
    if p == 0 || !p.is_multiple_of(ALIGN) {
        return None;
    }
    let owner = radix::lookup(p);
    if owner == 0 {
        return None;
    }
    // SAFETY: radix owners are our subheap, segment or large headers, all starting with a magic word.
    let magic = unsafe { *(owner as *const usize) };
    if magic == subheap::SUBHEAP_MAGIC ^ owner {
        return subheap::locate(heap, p).map(|(sub, blk)| Blk::Sub { sub, blk });
    }
    if magic == LARGE_MAGIC ^ owner {
        // SAFETY: magic matched.
        let l = unsafe { &*(owner as *const Large) };
        return (l.heap == heap.ptr() && p == owner + LARGE_HDR).then_some(Blk::Large(l));
    }
    if magic != SEG_MAGIC ^ owner {
        return None;
    }
    locate_small(heap, p).map(|(slab, slot)| Blk::Small { slab, slot })
}

/// [`locate`] with strict validation when `HEAP_VALIDATE` is set on `f` (matching Wine's
/// `unsafe_block_from_ptr`).
fn locate_checked(heap: &Heap, f: u32, p: usize) -> Option<Blk> {
    if f & HEAP_VALIDATE != 0 {
        let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
        let b = locate(heap, p)?;
        let ok = match b {
            Blk::Sub { .. } => subheap::validate_ptr(heap, p),
            _ => tail_ok(b, heap.tail()),
        };
        return ok.then_some(b);
    }
    locate(heap, p)
}

impl Blk {
    pub(crate) fn addr(self) -> usize {
        match self {
            Blk::Small { slab, slot } => slab.slot_addr(slot),
            // SAFETY: `blk` was validated inside a committed subheap.
            Blk::Sub { blk, .. } => unsafe { (*blk).user_ptr() },
            Blk::Large(l) => l as *const Large as usize + LARGE_HDR,
        }
    }

    pub(crate) fn size(self) -> usize {
        match self {
            Blk::Small { slab, slot } => {
                class::class_size(slab.class())
                    - (slab.meta(slot).load(Ordering::Acquire) & M_SLACK) as usize
            }
            // SAFETY: `blk` was validated inside a committed subheap.
            Blk::Sub { blk, .. } => unsafe { (*blk).user_size() },
            Blk::Large(l) => l.size,
        }
    }

    /// The block's user flags (0x100 = has user info, 0x200-0x800 settable).
    pub(crate) fn uflags(self) -> u32 {
        match self {
            Blk::Small { slab, slot } => {
                (((slab.meta(slot).load(Ordering::Acquire) >> M_UFLAGS_SHIFT) & 0xf) as u32) << 8
            }
            // SAFETY: `blk` was validated inside a committed subheap.
            Blk::Sub { blk, .. } => unsafe { (*blk).user_flags() },
            Blk::Large(l) => l.uflags as u32,
        }
    }

    /// Where a small block keeps its user value: the second word after its data and tail, where
    /// Windows keeps it.
    fn uv_slot(self, tail: usize) -> Option<*mut usize> {
        match self {
            Blk::Small { .. } => {
                Some((self.addr() + round_up(self.size() + tail, PTR) + PTR) as *mut usize)
            }
            _ => None,
        }
    }

    pub(crate) fn user_value(self, tail: usize) -> usize {
        match self {
            // SAFETY: the slot is inside the block (isz counted it).
            Blk::Small { .. } => unsafe { self.uv_slot(tail).map_or(0, |p| p.read()) },
            // SAFETY: `blk` was validated inside a committed subheap.
            Blk::Sub { blk, .. } => unsafe { (*blk).user_value(tail) },
            Blk::Large(l) => l.uv,
        }
    }

    /// Store the user value. Heap lock held for subheap and large blocks.
    pub(crate) fn set_user_value(self, tail: usize, v: usize) {
        match self {
            // SAFETY: inside the block.
            Blk::Small { .. } => unsafe {
                if let Some(p) = self.uv_slot(tail) {
                    p.write(v)
                }
            },
            // SAFETY: heap lock held; `blk` is a live used subheap block.
            Blk::Sub { blk, .. } => unsafe { (*blk).set_user_value(tail, v) },
            // SAFETY: heap lock held; the header is ours.
            Blk::Large(l) => unsafe { (*(l as *const Large as *mut Large)).uv = v },
        }
    }

    /// Replace the user flags. Heap lock held for subheap and large blocks.
    pub(crate) fn set_uflags(self, uf: u32) {
        match self {
            Blk::Small { slab, slot } => {
                let m = slab.meta(slot);
                let old = m.load(Ordering::Acquire);
                let new =
                    (old & !(0xf << M_UFLAGS_SHIFT)) | (((uf >> 8) & 0xf) as u16) << M_UFLAGS_SHIFT;
                let _ = m.compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire);
            }
            // SAFETY: heap lock held; `blk` is a live used subheap block.
            Blk::Sub { blk, .. } => unsafe {
                (*blk).set_user_flags(uf);
            },
            // SAFETY: as above.
            Blk::Large(l) => unsafe { (*(l as *const Large as *mut Large)).uflags = uf as usize },
        }
    }
}

#[inline]
fn small_meta(c: usize, user: usize, uflags: u32) -> u16 {
    debug_assert!(class::class_size(c) - user <= M_SLACK as usize);
    M_ALLOC
        | (((uflags >> 8) & 0xf) as u16) << M_UFLAGS_SHIFT
        | (class::class_size(c) - user) as u16
}

/// Internal size of a small block: data, tail check bytes, user value.
#[inline]
fn small_isz(user: usize, tail: usize, ui: bool) -> usize {
    if ui {
        round_up(user + tail, PTR) + ALIGN
    } else {
        user + tail
    }
}

/// Fill a new or grown block's bytes `[from, to)` and its tail, as Wine's initialize_block and
/// mark_block_tail do.
fn init_block(p: usize, from: usize, to: usize, f: u32, tail: usize) {
    if to > from {
        if f & HEAP_ZERO_MEMORY != 0 {
            let end = round_up(to, PTR);
            // SAFETY: the block holds at least round_up(to, PTR) bytes (sizes are counted that way).
            unsafe { ptr::write_bytes((p + from) as *mut u8, 0, end - from) };
        } else if f & HEAP_FREE_CHECKING_ENABLED != 0 {
            let first = round_up(from, 4) / 4;
            for i in first..to / 4 {
                // SAFETY: inside the block.
                unsafe { ((p + i * 4) as *mut u32).write_unaligned(FILL_USED) };
            }
        }
    }
    if tail != 0 {
        // SAFETY: the block has `tail` bytes after its data (counted in its internal size).
        unsafe { ptr::write_bytes((p + to) as *mut u8, FILL_TAIL, tail) };
    }
}

/// Is the tail check intact (always true without tail checking, and for large blocks, which
/// carry no tail pattern, as on Windows)?
pub(crate) fn tail_ok(b: Blk, tail: usize) -> bool {
    if matches!(b, Blk::Large(_)) {
        return true;
    }
    let end = b.addr() + b.size();
    // SAFETY: the tail bytes are inside the block.
    tail == 0 || (0..tail).all(|i| unsafe { *((end + i) as *const u8) } == FILL_TAIL)
}

// ---------------------------------------------------------------- the exports

/// Wine's RtlCreateHeap. `global_flags` are the NT global flags (`RtlGetNtGlobalFlags`).
/// Returns the heap handle or null.
pub fn create(
    flags: u32,
    addr: *mut u8,
    total: usize,
    commit: usize,
    global_flags: u32,
) -> *mut u8 {
    let Some(os) = os() else { return null_mut() };
    GLOBAL.lock();
    // SAFETY: GLOBAL held.
    let first = unsafe { (*HEAPS.process.get()).is_null() };
    GLOBAL.unlock();

    let mut flags = flags & !(HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED);
    if !first {
        flags |= HEAP_PRIVATE;
    }
    if first || total == 0 || flags & HEAP_SHARED != 0 {
        flags |= HEAP_GROWABLE;
    }
    // app-controlled sizes: an overflow fails the create, as an allocation that size would
    let initial_align = (0x400 * PTR).max(os.page_size);
    let Some(mut commit) = round_up_checked(commit, initial_align) else {
        return null_mut();
    };
    let mut total = if total == 0 {
        let Some(t) = commit
            .checked_add(1)
            .and_then(|c| round_up_checked(c, radix::GRAN))
        else {
            return null_mut();
        };
        t
    } else {
        total
    };
    if addr.is_null() {
        if commit == 0 {
            commit = radix::GRAN;
        }
        total = total.max(commit).min(MAX_FIXED);
        commit = total.min(round_up(commit, radix::GRAN));
    }

    let mut dbg = 0;
    if global_flags & FLG_HEAP_ENABLE_TAIL_CHECK != 0 {
        dbg |= HEAP_TAIL_CHECKING_ENABLED;
    }
    if global_flags & FLG_HEAP_ENABLE_FREE_CHECK != 0 {
        dbg |= HEAP_FREE_CHECKING_ENABLED;
    }
    if global_flags & FLG_HEAP_VALIDATE_PARAMETERS != 0 {
        dbg |= HEAP_VALIDATE_PARAMS | HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED;
    }
    if global_flags & FLG_HEAP_VALIDATE_ALL != 0 {
        dbg |= HEAP_VALIDATE_ALL | HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED;
    }
    if global_flags & FLG_HEAP_DISABLE_COALESCING != 0 {
        dbg |= HEAP_DISABLE_COALESCE_ON_FREE;
    }
    if global_flags & FLG_HEAP_PAGE_ALLOCS != 0 {
        dbg |= HEAP_PAGE_ALLOCS;
    }
    let base_flags = flags & !HEAP_SHARED;
    let mut force = (base_flags | dbg) & !(HEAP_SHARED | HEAP_DISABLE_COALESCE_ON_FREE);
    if global_flags & FLG_HEAP_PAGE_ALLOCS == 0 {
        force &= !(HEAP_GROWABLE | HEAP_PRIVATE);
    }
    let mut eff = base_flags | dbg;
    if global_flags & FLG_HEAP_ENABLE_TAGGING != 0 {
        eff |= HEAP_SHARED;
    }
    let exec = i32::from(flags & HEAP_CREATE_ENABLE_EXECUTE != 0);
    let growable = flags & HEAP_GROWABLE != 0;

    // the first reservation: the heap header and subheap #0 (LFH segments are allocated lazily)
    let (base, size, external) = if addr.is_null() {
        // total <= MAX_FIXED here
        let size = if growable {
            round_up(total, radix::GRAN)
        } else {
            round_up(total, initial_align)
        };
        // SAFETY: plain OS call.
        let base = unsafe { (os.reserve)(size, exec) } as usize;
        if base == 0 {
            return null_mut();
        }
        (base, size, false)
    } else {
        let a = addr as usize;
        if !a.is_multiple_of(radix::GRAN) {
            return null_mut();
        }
        let align = if growable { radix::GRAN } else { initial_align };
        let Some(size) = round_up_checked(total, align).filter(|&s| a.checked_add(s).is_some())
        else {
            return null_mut();
        };
        (a, size, true)
    };
    let heap_at = base;
    let sub_at = base + size_of::<Heap>();
    let min_hdr = subheap::FIRST_SUB_OFF + subheap::MIN_BLOCK_SIZE;
    if size < min_hdr {
        if !external {
            // SAFETY: we reserved it.
            unsafe { (os.release)(base as *mut u8, size) };
        }
        return null_mut();
    }
    let initial = round_up(min_hdr.max(commit.min(size)), os.page_size).min(size);
    // SAFETY: the reservation is ours (or the caller's, handed to us).
    if unsafe { (os.commit)(base as *mut u8, initial, exec) } == 0 {
        if !external {
            // SAFETY: we reserved it.
            unsafe { (os.release)(base as *mut u8, size) };
        }
        return null_mut();
    }
    let serial = SERIAL.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the header pages are committed and ours.
    unsafe {
        ptr::write_bytes(base as *mut u8, 0, size_of::<Heap>());
        let heap = heap_at as *mut Heap;
        ptr::write(
            heap,
            Heap {
                win: WinPrefix {
                    unknown1: [0; 2],
                    ffeeffee: 0xffee_ffee,
                    auto_flags: flags & HEAP_GROWABLE,
                    unknown2: [0; 7],
                    unknown3: [0; 2],
                    unknown4: [0; 3],
                    flags: eff,
                    force_flags: force,
                },
                magic: HEAP_MAGIC ^ heap_at,
                serial,
                flags: eff,
                compat: AtomicU32::new(HEAP_STD),
                dying: AtomicU32::new(0),
                pins: AtomicU32::new(0),
                user_locks: AtomicU32::new(0),
                flush_gen: AtomicU32::new(0),
                lfh_taken: UnsafeCell::new([0; NCLASS]),
                grow: UnsafeCell::new(SEG_FIRST),
                min_commit: initial,
                segs: UnsafeCell::new(null_mut()),
                large: UnsafeCell::new(null_mut()),
                partial: UnsafeCell::new(null_mut()),
                empty_kept: UnsafeCell::new(0),
                next: UnsafeCell::new(null_mut()),
                lock: Lock::new(),
                lcache: UnsafeCell::new(crate::lcache::LCache::new()),
                subheaps: UnsafeCell::new(null_mut()),
                sub_grow: UnsafeCell::new(subheap::SUB_GROW_INIT),
                lfh_classes: AtomicU64::new(0),
                free_lists: UnsafeCell::new(FreeLists::new()),
                pending_free: UnsafeCell::new(null_mut()),
                pending_pos: UnsafeCell::new(0),
            },
        );
        let Some(sub) = Subheap::init(sub_at, base, size, initial, heap, eff, external) else {
            if !external {
                (os.release)(base as *mut u8, size);
            }
            return null_mut();
        };
        *(*heap).subheaps.get() = sub;
        subheap::insert_free_block(&*heap, &*sub, (*sub).data() as *mut SubBlock);
        if !radix::set(base, size, sub as usize) {
            if !external {
                (os.release)(base as *mut u8, size);
            }
            return null_mut();
        }
        // Wine `heap_set_debug_flags` (`dlls/ntdll/heap.c:1492-1498`): growable heaps with
        // `HEAP_FREE_CHECKING_ENABLED` allocate their delayed-free ring buffer from the heap
        // itself so freed blocks are quarantined (filled with `0xfeeefeee`) until evicted.
        if eff & HEAP_GROWABLE != 0
            && eff & HEAP_FREE_CHECKING_ENABLED != 0
            && let Ok(ring) = alloc_in(
                &*heap,
                eff | HEAP_ZERO_MEMORY,
                subheap::MAX_FREE_PENDING * PTR,
            )
        {
            *(*heap).pending_free.get() = ring.cast::<*mut SubBlock>();
            *(*heap).pending_pos.get() = 0;
        }
        GLOBAL.lock();
        if (*HEAPS.process.get()).is_null() {
            *HEAPS.process.get() = heap;
        } else {
            *(*heap).next.get() = *HEAPS.head.get();
            *HEAPS.head.get() = heap;
        }
        GLOBAL.unlock();
        heap as *mut u8
    }
}

/// Validate the whole heap first when it asks for it (HEAP_VALIDATE_ALL).
#[inline]
fn checked(h: *mut u8) -> Option<&'static Heap> {
    let heap = heap_ref(h)?;
    if heap.flags & HEAP_VALIDATE_ALL != 0 && !crate::walk::validate_heap(heap) {
        return None;
    }
    Some(heap)
}

/// Wine's RtlDestroyHeap: null on success, the handle when it cannot be destroyed.
pub fn destroy(h: *mut u8) -> *mut u8 {
    let Some(heap) = heap_ref(h) else { return h };
    GLOBAL.lock();
    // SAFETY: GLOBAL held.
    unsafe {
        if *HEAPS.process.get() == heap.ptr() {
            GLOBAL.unlock();
            return h;
        }
        let mut link = HEAPS.head.get();
        while !(*link).is_null() && *link != heap.ptr() {
            link = (**link).next.get();
        }
        if (*link).is_null() {
            GLOBAL.unlock();
            return h;
        }
        *link = *heap.next.get();
    }
    EPOCH.0.fetch_add(1, Ordering::Release);
    GLOBAL.unlock();

    heap.dying.store(1, Ordering::Release);
    let Some(os) = os() else { return h };
    // pinned flushes waiting for the heap lock give up (lock_unless sees dying); every unpin bumps
    // UNPINS after it last touched the heap and wakes us (tcache). A flush that checked dying just
    // before we set it may fall asleep on the lock after our kick, so kick again every round, and
    // never wait more than a millisecond: this thread may hold the heap lock (HeapLock across
    // HeapDestroy), and then only a kick lets that flush go.
    DESTROYS_WAITING.fetch_add(1, Ordering::SeqCst);
    loop {
        heap.lock.kick();
        let g = UNPINS.load(Ordering::SeqCst);
        if heap.pins.load(Ordering::SeqCst) == 0 {
            break;
        }
        // SAFETY: a static word.
        unsafe { (os.wait)(UNPINS.as_ptr(), g, 1) };
    }
    DESTROYS_WAITING.fetch_sub(1, Ordering::SeqCst);
    tcache::forget(heap);

    // SAFETY: the heap is unlinked: no new pins, and the app promises no other use.
    unsafe {
        // Wine `RtlDestroyHeap` (`dlls/ntdll/heap.c:1644-1653`): release delayed-free blocks and
        // the ring buffer itself before tearing down subheaps.
        let pending = *heap.pending_free.get();
        if !pending.is_null() {
            *heap.pending_free.get() = null_mut();
            for i in 0..subheap::MAX_FREE_PENDING {
                let blk = *pending.add(i);
                if blk.is_null() {
                    break;
                }
                subheap::free_dead_block(heap, heap.flags, blk);
            }
            let _ = subheap::free(heap, heap.flags, pending as usize);
        }
        // J3: the cached regions (no lock: this thread may hold it, see above)
        let mut ev = Evicted::new();
        (*heap.lcache.get()).drain(&mut ev);
        release_regions(os, &ev);
        let mut l = *heap.large.get();
        while !l.is_null() {
            let next = (*l).next;
            let (b, r) = (l as usize, (*l).reserved);
            radix::set(b, r, 0);
            (os.release)(b as *mut u8, r);
            l = next;
        }
        let mut s = *heap.segs.get();
        while !s.is_null() {
            let next = *(*s).next.get();
            let (b, sz, ext) = ((*s).base, (*s).size, (*s).external);
            radix::set(b, sz, 0);
            if !ext {
                (os.release)(b as *mut u8, sz);
            }
            s = next;
        }
        let partial = *heap.partial.get();
        if !partial.is_null() {
            *heap.partial.get() = null_mut();
            (os.release)(partial as *mut u8, partial_bytes(os.page_size));
        }
        let mut sub = *heap.subheaps.get();
        let mut first = None;
        while !sub.is_null() {
            let next = (*sub).next;
            let (b, sz, ext) = ((*sub).base, (*sub).size, (*sub).external);
            radix::set(b, sz, 0);
            if b == heap.ptr() as usize {
                first = Some((b, sz, ext));
            } else if !ext {
                (os.release)(b as *mut u8, sz);
            }
            sub = next;
        }
        if let Some((b, sz, ext)) = first {
            if ext {
                ptr::write_bytes(b as *mut u8, 0, size_of::<Heap>());
            } else {
                (os.release)(b as *mut u8, sz);
            }
        }
    }
    null_mut()
}

/// Wine's RtlAllocateHeap: the block, or the status to report.
pub fn alloc(h: *mut u8, flags: u32, size: usize) -> Result<*mut u8, u32> {
    // fast path: a thread-cache hit for a plain small block (cached heaps carry no tail, no debug
    // fills and no validation, so a block needs only its metadata and, maybe, zeroing)
    if size <= SMALL_MAX && flags & (HEAP_ADD_USER_INFO | HEAP_USER_FLAGS_MASK) == 0 {
        let c = class::class_of(size);
        if let Some((p, heap)) = tcache::fast_alloc(h, c) {
            let (slab, slot) = slab_of(c, p as usize);
            slab.meta_c(c, slot)
                .store(small_meta(c, size, 0), Ordering::Release);
            if (flags | heap.flags) & HEAP_ZERO_MEMORY != 0 {
                // SAFETY: the block holds class_size(c) >= round_up(size, PTR) bytes.
                unsafe { ptr::write_bytes(p, 0, round_up(size, PTR)) };
            }
            return Ok(p);
        }
    }
    let heap = checked(h).ok_or(STATUS_INVALID_HANDLE)?;
    alloc_in(heap, heap.eff(flags), size)
}

fn alloc_in(heap: &Heap, f: u32, size: usize) -> Result<*mut u8, u32> {
    if size > MAX_REQUEST {
        return Err(STATUS_NO_MEMORY);
    }
    let Some(bs) = subheap::block_size(f, size) else {
        return Err(STATUS_NO_MEMORY);
    };
    if bs >= LARGE_MIN {
        // fresh zeroed pages with no fill and no tail pattern, as Wine's heap_allocate_large
        return alloc_large(heap, size, f & HEAP_USER_FLAGS_MASK).map(|p| p as *mut u8);
    }
    let tail = heap.tail();
    let ui = f & HEAP_ADD_USER_INFO != 0;
    let uflags = f & HEAP_USER_FLAGS_MASK;
    let isz = small_isz(size, tail, ui);
    // Growable, serialized, non-debug heaps activate per-class LFH slabs on the 18th allocation
    // of a small class (`> 0x11`), keeping cold classes on the Wine-compatible Subheap back-end.
    if heap.cached() && isz <= SMALL_MAX && f & HEAP_CHECKING_ENABLED == 0 {
        let c = class::class_of(isz);
        let warm = (heap.lfh_classes.load(Ordering::Acquire) >> c) & 1 != 0;
        let use_lfh = if warm {
            true
        } else {
            let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
            // SAFETY: heap lock held (or unserialized).
            let taken = unsafe { &mut (*heap.lfh_taken.get())[c] };
            *taken = taken.saturating_add(1);
            if *taken > 0x11 {
                // compat := HEAP_LFH happens-before lfh_classes bit `c` := 1 (Release/Acquire).
                let _ = heap.compat.compare_exchange(
                    HEAP_STD,
                    HEAP_LFH,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                heap.lfh_classes.fetch_or(1u64 << c, Ordering::Release);
                true
            } else {
                false
            }
        };
        if use_lfh {
            let _held = (heap.user_locked() && f & HEAP_NO_SERIALIZE == 0)
                .then(|| Guard::new(&heap.lock, true));
            let p = match tcache::alloc(heap, c) {
                Some(p) => p,
                None => {
                    let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
                    let mut one = [null_mut()];
                    if slab_take(heap, c, tcache::aff(), &mut one) == 0 {
                        return Err(STATUS_NO_MEMORY);
                    }
                    one[0]
                }
            } as usize;
            let (slab, slot) = slab_of(c, p);
            slab.meta(slot)
                .store(small_meta(c, size, uflags), Ordering::Release);
            init_block(p, 0, size, f, tail);
            if ui {
                // SAFETY: the user value slot is inside the block.
                unsafe {
                    ((p + round_up(size + tail, PTR)) as *mut [usize; 2]).write_unaligned([0; 2])
                };
            }
            return Ok(p as *mut u8);
        }
    }
    let p = {
        let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
        subheap::alloc(heap, f, bs, size)?
    };
    init_block(p, 0, size, f, tail);
    if ui && is_subheap_ptr(p) {
        let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
        if let Some((_, blk)) = subheap::locate(heap, p) {
            // SAFETY: heap lock held (when serialized); `blk` was just allocated by this caller.
            unsafe { (*blk).init_user_info(tail, 0) };
        }
    }
    Ok(p as *mut u8)
}

fn alloc_large(heap: &Heap, size: usize, uflags: u32) -> Result<usize, u32> {
    if heap.flags & HEAP_GROWABLE == 0 {
        return Err(STATUS_NO_MEMORY);
    }
    let os = os().ok_or(STATUS_NO_MEMORY)?;
    let need = round_up(LARGE_HDR + size, radix::GRAN);
    let mut ev = Evicted::new();
    let cached = {
        let _g = Guard::new(&heap.lock, heap.serialized());
        // SAFETY: heap lock held.
        let lc = unsafe { &mut *heap.lcache.get() };
        lc.tick(&mut ev);
        lc.take(need)
    };
    release_regions(os, &ev);
    // SAFETY: plain OS calls on memory we own until linked; a cached region is committed and ours.
    unsafe {
        let (base, reserved) = match cached {
            Some(r) => {
                // A fresh OS large block reads as zero through the end of its committed pages,
                // including alignment slack past `r.hw` (`kernel32/tests/heap.c:3496`).
                let clear = round_up(LARGE_HDR + r.hw, os.page_size).min(r.reserved) - LARGE_HDR;
                ptr::write_bytes((r.base + LARGE_HDR) as *mut u8, 0, clear);
                (r.base, r.reserved)
            }
            None => {
                let mut base = (os.reserve)(need, heap.exec()) as usize;
                if base == 0 && flush_lcache(heap) {
                    base = (os.reserve)(need, heap.exec()) as usize;
                }
                if base == 0 {
                    return Err(STATUS_NO_MEMORY);
                }
                if (os.commit)(base as *mut u8, need, heap.exec()) == 0 {
                    (os.release)(base as *mut u8, need);
                    return Err(STATUS_NO_MEMORY);
                }
                (base, need)
            }
        };
        if !radix::set(base, reserved, base) {
            (os.release)(base as *mut u8, reserved);
            return Err(STATUS_NO_MEMORY);
        }
        let l = base as *mut Large;
        let _g = Guard::new(&heap.lock, heap.serialized());
        ptr::write(
            l,
            Large {
                magic: LARGE_MAGIC ^ base,
                heap: heap.ptr(),
                size,
                reserved,
                uv: 0,
                uflags: uflags as usize,
                next: null_mut(),
                hw: size,
            },
        );
        // Append in FIFO order so RtlWalkHeap visits large blocks in allocation order
        // (kernel32/tests/heap.c:686, 721).
        let mut tail: *mut *mut Large = heap.large.get();
        while !(*tail).is_null() {
            tail = &raw mut (**tail).next;
        }
        *tail = l;
        Ok(base + LARGE_HDR)
    }
}

/// J3: a large region stays committed for reuse only in heaps without free or tail checking (there
/// a freed block must stop being accessible, as it does today).
fn lcache_ok(heap: &Heap) -> bool {
    heap.flags & (HEAP_FREE_CHECKING_ENABLED | HEAP_TAIL_CHECKING_ENABLED) == 0
}

/// Release the regions the cache let go of (heap lock not held).
fn release_regions(os: &crate::os::Os, ev: &Evicted) {
    for &(b, r) in ev.regions() {
        // SAFETY: regions the cache owned alone (their radix entries were cleared when cached).
        unsafe { (os.release)(b as *mut u8, r) };
    }
}

/// Release every region `heap`'s cache holds (HeapCompact, HeapDestroy, a failed reservation);
/// true if there was any.
fn flush_lcache(heap: &Heap) -> bool {
    let Some(os) = os() else { return false };
    let mut ev = Evicted::new();
    {
        let _g = Guard::new(&heap.lock, heap.serialized());
        // SAFETY: heap lock held.
        unsafe { (*heap.lcache.get()).drain(&mut ev) };
    }
    release_regions(os, &ev);
    !ev.regions().is_empty()
}

/// Wine's RtlFreeHeap (`p` non-null): the status to report.
pub fn free(h: *mut u8, flags: u32, p: *mut u8) -> u32 {
    if let Some((way, heap)) = tcache::fast_way(h) {
        // fast path: a live small block of this heap goes straight into this thread's cache
        // without touching in-band SubBlock headers or taking heap.lock
        if let Some((slab, slot)) = locate_small(heap, p as usize) {
            if slab.meta(slot).swap(0, Ordering::AcqRel) & M_ALLOC == 0 {
                return STATUS_INVALID_PARAMETER;
            }
            way.push(heap, slab.class(), p);
            return STATUS_SUCCESS;
        }
    }
    let Some(heap) = checked(h) else {
        return STATUS_INVALID_PARAMETER;
    };
    free_in(heap, heap.eff(flags), p as usize)
}

fn free_in(heap: &Heap, f: u32, p: usize) -> u32 {
    if is_subheap_ptr(p) {
        let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
        if f & HEAP_VALIDATE != 0 && !subheap::validate_ptr(heap, p) {
            return STATUS_INVALID_PARAMETER;
        }
        return subheap::free(heap, f, p);
    }
    match locate_checked(heap, f, p) {
        Some(b) => free_blk(heap, f, b, p),
        None => STATUS_INVALID_PARAMETER,
    }
}

/// Free block `b` at `p`, which [`locate`] just found.
fn free_blk(heap: &Heap, f: u32, b: Blk, p: usize) -> u32 {
    match b {
        Blk::Small { slab, slot } => {
            let old = slab.meta(slot).swap(0, Ordering::AcqRel);
            if old & M_ALLOC == 0 {
                return STATUS_INVALID_PARAMETER;
            }
            let c = slab.class();
            if heap.flags & HEAP_FREE_CHECKING_ENABLED != 0 {
                fill32(p, class::class_size(c), FILL_FREE);
            }
            let _held = (heap.user_locked() && f & HEAP_NO_SERIALIZE == 0)
                .then(|| Guard::new(&heap.lock, true));
            if !tcache::free(heap, c, p as *mut u8) {
                let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
                slab_put(heap, slab, slot);
            }
            STATUS_SUCCESS
        }
        Blk::Sub { .. } => {
            let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
            subheap::free(heap, f, p)
        }
        Blk::Large(l) => free_large(heap, l),
    }
}

fn free_large(heap: &Heap, l: &Large) -> u32 {
    let Some(os) = os() else {
        return STATUS_INVALID_PARAMETER;
    };
    let lp = l as *const Large as *mut Large;
    let (b, r) = (lp as usize, l.reserved);
    let mut ev = Evicted::new();
    let kept = {
        let _g = Guard::new(&heap.lock, heap.serialized());
        // SAFETY: heap lock held; revalidate that it is still linked, and unlink it.
        let hw = unsafe {
            let mut link: *mut *mut Large = heap.large.get();
            while !(*link).is_null() && *link != lp {
                link = &raw mut (**link).next;
            }
            if (*link).is_null() {
                return STATUS_INVALID_PARAMETER;
            }
            *link = (*lp).next;
            (*lp).magic = 0;
            (*lp).hw
        };
        // before the region can be handed out again (by this cache, under this lock)
        radix::set(b, r, 0);
        // SAFETY: heap lock held.
        let lc = unsafe { &mut *heap.lcache.get() };
        lc.tick(&mut ev);
        lcache_ok(heap)
            && lc.put(
                Region {
                    base: b,
                    reserved: r,
                    hw,
                },
                &mut ev,
            )
    };
    release_regions(os, &ev);
    if !kept {
        // SAFETY: unlinked and unmapped from the radix map: ours alone.
        unsafe { (os.release)(b as *mut u8, r) };
    }
    STATUS_SUCCESS
}

/// Wine's RtlReAllocateHeap: Ok(null) for a null `p` (no status), the block, or the status.
///
/// # Safety
/// When `p` is a block of `h`, no other thread uses it during the call.
pub unsafe fn realloc(h: *mut u8, flags: u32, p: *mut u8, size: usize) -> Result<*mut u8, u32> {
    if p.is_null() {
        return Ok(null_mut());
    }
    // a thread-cache hit already vouches for the handle (tcache::fast_way)
    let heap = match tcache::fast_way(h) {
        Some((_, heap)) => heap,
        None => checked(h).ok_or(STATUS_INVALID_HANDLE)?,
    };
    let f = heap.eff(flags);
    if size > MAX_REQUEST {
        return Err(STATUS_NO_MEMORY);
    }
    let pa = p as usize;
    let tail = heap.tail();
    if is_subheap_ptr(pa) {
        let (old, ui, uv, resized) = {
            let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
            let (sub, blk) = subheap::locate(heap, pa).ok_or(STATUS_INVALID_PARAMETER)?;
            if f & HEAP_VALIDATE != 0 && !subheap::validate_ptr(heap, pa) {
                return Err(STATUS_INVALID_PARAMETER);
            }
            let b = Blk::Sub { sub, blk };
            let old = b.size();
            let old_uf = b.uflags();
            let ui = old_uf & HEAP_ADD_USER_INFO != 0;
            let uv = if ui { b.user_value(tail) } else { 0 };
            let new_uf = (old_uf & HEAP_ADD_USER_INFO) | (f & HEAP_SETTABLE_USER_FLAGS);
            let eff = f | (new_uf & HEAP_ADD_USER_INFO);
            let resized = subheap::block_size(eff, size).is_some_and(|new_bs| {
                subheap::resize_in_place(heap, sub, blk, eff, new_bs, size, new_uf)
            });
            if resized {
                init_block(pa, old, size, f, tail);
                if ui {
                    // SAFETY: heap lock held (when serialized); `blk` is our resized block.
                    unsafe { (*blk).init_user_info(tail, uv) };
                }
            }
            (old, ui, uv, resized)
        };
        if resized {
            return Ok(p);
        }
        if f & HEAP_REALLOC_IN_PLACE_ONLY != 0 {
            return Err(STATUS_NO_MEMORY);
        }
        let q = alloc_in(heap, f, size)?;
        // SAFETY: both blocks are ours and at least min(old, size) bytes long; distinct blocks.
        unsafe { ptr::copy_nonoverlapping(p, q, old.min(size)) };
        if ui {
            let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
            if let Some(nb) =
                locate(heap, q as usize).filter(|nb| nb.uflags() & HEAP_ADD_USER_INFO != 0)
            {
                nb.set_user_value(tail, uv);
            }
        }
        free_in(heap, f, pa);
        return Ok(q);
    }
    let b = locate_checked(heap, f, pa).ok_or(STATUS_INVALID_PARAMETER)?;
    let old = b.size();
    let old_uf = b.uflags();
    let ui = old_uf & HEAP_ADD_USER_INFO != 0;
    let uv = if ui { b.user_value(tail) } else { 0 };
    let new_uf = (old_uf & HEAP_ADD_USER_INFO) | (f & HEAP_SETTABLE_USER_FLAGS);
    if resize_in_place(heap, b, f, old, size, new_uf) {
        let t = if matches!(b, Blk::Large(_)) { 0 } else { tail };
        init_block(pa, old, size, f, t);
        if ui {
            match b {
                Blk::Small { .. } => {
                    let at = pa + round_up(size + tail, PTR);
                    // SAFETY: inside the block (small_isz counted it).
                    unsafe { (at as *mut [usize; 2]).write_unaligned([0, uv]) };
                }
                // SAFETY: `blk` is our resized block.
                Blk::Sub { blk, .. } => unsafe { (*blk).init_user_info(tail, uv) },
                Blk::Large(_) => {}
            }
        }
        return Ok(p);
    }
    if f & HEAP_REALLOC_IN_PLACE_ONLY != 0 {
        return Err(STATUS_NO_MEMORY);
    }
    let q = alloc_in(heap, f, size)?;
    // SAFETY: both blocks are ours and at least min(old, size) bytes long; distinct blocks.
    unsafe { ptr::copy_nonoverlapping(p, q, old.min(size)) };
    if ui {
        let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
        if let Some(nb) =
            locate(heap, q as usize).filter(|nb| nb.uflags() & HEAP_ADD_USER_INFO != 0)
        {
            nb.set_user_value(tail, uv);
        }
    }
    free_blk(heap, f, b, pa);
    Ok(q)
}

fn resize_in_place(heap: &Heap, b: Blk, f: u32, old: usize, size: usize, uf: u32) -> bool {
    let tail = heap.tail();
    let ui = uf & HEAP_ADD_USER_INFO != 0;
    match b {
        Blk::Small { slab, slot } => {
            // Wine's heap_resize_block_lfh (dlls/ntdll/heap.c:2196-2210, tested by
            // kernel32/tests/heap.c:1694-1871, 2429-2543): LFH blocks refuse in-place resize
            // when growing/unchanged (size >= old) or when the ALIGN-rounded size changes
            // (including shrinking to 0).
            if heap.cached()
                && heap.compat.load(Ordering::Acquire) == HEAP_LFH
                && (size >= old || round_up(old, ALIGN) != round_up(size, ALIGN))
            {
                return false;
            }
            let c = slab.class();
            let isz = small_isz(size, tail, ui);
            let cs = class::class_size(c);
            let fits = class::class_of(isz) == c
                || (isz <= cs
                    && (isz * 2 >= cs || f & HEAP_REALLOC_IN_PLACE_ONLY != 0)
                    && cs - size <= M_SLACK as usize);
            if !fits {
                return false;
            }
            slab.meta(slot)
                .store(small_meta(c, size, uf), Ordering::Release);
            true
        }
        Blk::Sub { sub, blk } => {
            let eff = f | (uf & HEAP_ADD_USER_INFO);
            let Some(new_bs) = subheap::block_size(eff, size) else {
                return false;
            };
            let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
            subheap::resize_in_place(heap, sub, blk, eff, new_bs, size, uf)
        }
        Blk::Large(l) => {
            if LARGE_HDR + size + tail > l.reserved {
                return false;
            }
            let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
            let lp = l as *const Large as *mut Large;
            // SAFETY: heap lock held; the header is ours.
            unsafe {
                (*lp).size = size;
                (*lp).hw = (*lp).hw.max(size);
                (*lp).uflags = uf as usize;
            }
            true
        }
    }
}

/// Wine's RtlSizeHeap: the size, or the status to report (the size is then ~0).
pub fn size(h: *mut u8, flags: u32, p: *const u8) -> Result<usize, u32> {
    let heap = checked(h).ok_or(STATUS_INVALID_PARAMETER)?;
    let f = heap.eff(flags);
    let pa = p as usize;
    if is_subheap_ptr(pa) {
        let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
        let (_, blk) = subheap::locate(heap, pa).ok_or(STATUS_INVALID_PARAMETER)?;
        if f & HEAP_VALIDATE != 0 && !subheap::validate_ptr(heap, pa) {
            return Err(STATUS_INVALID_PARAMETER);
        }
        // SAFETY: heap lock held (when serialized); `blk` validated by `subheap::locate`.
        return Ok(unsafe { (*blk).user_size() });
    }
    locate_checked(heap, f, pa)
        .map(Blk::size)
        .ok_or(STATUS_INVALID_PARAMETER)
}

/// Wine's RtlValidateHeap.
pub fn validate(h: *mut u8, flags: u32, p: *const u8) -> bool {
    let Some(heap) = heap_ref(h) else {
        return false;
    };
    if p.is_null() {
        return crate::walk::validate_heap(heap);
    }
    let f = heap.eff(flags);
    let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
    match locate(heap, p as usize) {
        Some(Blk::Sub { .. }) => subheap::validate_ptr(heap, p as usize),
        Some(b) => tail_ok(b, heap.tail()),
        None => false,
    }
}

/// Wine's RtlLockHeap / RtlUnlockHeap.
pub fn lock(h: *mut u8) -> bool {
    let Some(heap) = heap_ref(h) else {
        return false;
    };
    if heap.serialized() {
        heap.lock.lock();
        heap.user_locks.fetch_add(1, Ordering::Relaxed);
    }
    true
}

pub fn unlock(h: *mut u8) -> bool {
    let Some(heap) = heap_ref(h) else {
        return false;
    };
    if heap.serialized() && heap.lock.held() {
        heap.user_locks.fetch_sub(1, Ordering::Relaxed);
        heap.lock.unlock();
    }
    true
}

/// Wine's RtlCompactHeap: hand this thread's cached blocks back (and have every other thread's
/// cache hand back its blocks of this heap on its next use of it), decommit the free tail of every
/// segment, and return the largest free run in bytes.
pub fn compact(h: *mut u8, _flags: u32) -> usize {
    let Some(heap) = checked(h) else { return 0 };
    heap.flush_gen.fetch_add(1, Ordering::AcqRel);
    tcache::flush_own(heap);
    flush_lcache(heap);
    let Some(os) = os() else { return 0 };
    let _g = Guard::new(&heap.lock, heap.serialized());
    let mut largest = subheap::compact(heap);
    for seg in heap.segments() {
        let mut run = 0;
        let mut top = 0;
        for u in 0..seg.units {
            if seg.free_bit(u) {
                run += 1;
                largest = largest.max(run << UNIT_SHIFT);
            } else {
                run = 0;
                top = u + 1;
            }
        }
        let keep = if seg.base == heap.ptr() as usize {
            heap.min_commit
        } else {
            0
        };
        let end = round_up(seg.unit_addr(top) - seg.base, os.page_size)
            .max(keep)
            .max(seg.data - seg.base);
        let end = round_up(end, os.page_size);
        // SAFETY: heap lock held; [base + end, base + committed) holds no live block.
        unsafe {
            let committed = &mut *seg.committed.get();
            if end < *committed {
                (os.decommit)((seg.base + end) as *mut u8, *committed - end);
                seg.lower_commit(end);
            }
        }
    }
    largest
}

/// Wine's RtlQueryHeapInformation (HeapCompatibilityInformation only).
///
/// # Safety
/// `info` holds `size_in` writable bytes; `size_out` is null or writable.
pub unsafe fn query_info(
    h: *mut u8,
    class: u32,
    info: *mut u8,
    size_in: usize,
    size_out: *mut usize,
) -> u32 {
    if class != HEAP_COMPATIBILITY_INFORMATION {
        return STATUS_INVALID_INFO_CLASS;
    }
    let Some(heap) = heap_ref(h) else {
        return STATUS_ACCESS_VIOLATION;
    };
    if !size_out.is_null() {
        // SAFETY: caller's out pointer.
        unsafe { *size_out = 4 };
    }
    if size_in < 4 {
        return STATUS_BUFFER_TOO_SMALL;
    }
    // SAFETY: caller's buffer of at least 4 bytes.
    unsafe { (info as *mut u32).write_unaligned(heap.compat.load(Ordering::Acquire)) };
    STATUS_SUCCESS
}

/// Wine's RtlSetHeapInformation.
///
/// # Safety
/// `info` holds `size` readable bytes.
pub unsafe fn set_info(h: *mut u8, class: u32, info: *const u8, size: usize) -> u32 {
    if class != HEAP_COMPATIBILITY_INFORMATION {
        return STATUS_SUCCESS;
    }
    if size < 4 {
        return STATUS_BUFFER_TOO_SMALL;
    }
    let Some(heap) = heap_ref(h) else {
        return STATUS_INVALID_HANDLE;
    };
    if heap.flags & HEAP_NO_SERIALIZE != 0 {
        return STATUS_INVALID_PARAMETER;
    }
    // SAFETY: caller's buffer of at least 4 bytes.
    let v = unsafe { (info as *const u32).read_unaligned() };
    if v != HEAP_STD && v != HEAP_LFH {
        return STATUS_UNSUCCESSFUL;
    }
    match heap
        .compat
        .compare_exchange(HEAP_STD, v, Ordering::AcqRel, Ordering::Acquire)
    {
        Ok(_) => STATUS_SUCCESS,
        Err(_) => STATUS_UNSUCCESSFUL,
    }
}

/// Wine's RtlGetUserInfoHeap: (return value, status to report).
pub fn get_user_info(
    h: *mut u8,
    flags: u32,
    p: *const u8,
    uv: &mut usize,
    uf: &mut u32,
) -> (bool, u32) {
    *uf = 0;
    let Some(heap) = checked(h) else {
        return (true, STATUS_SUCCESS);
    };
    let f = heap.eff(flags);
    let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
    let Some(b) = locate(heap, p as usize) else {
        *uv = 0;
        return (false, STATUS_INVALID_PARAMETER);
    };
    let flags = b.uflags();
    if flags != 0 {
        *uf = flags & !HEAP_ADD_USER_INFO;
        if flags & HEAP_ADD_USER_INFO != 0 {
            *uv = b.user_value(heap.tail());
        }
    }
    (true, STATUS_SUCCESS)
}

/// Wine's RtlSetUserValueHeap.
pub fn set_user_value(h: *mut u8, flags: u32, p: *mut u8, v: usize) -> bool {
    let Some(heap) = checked(h) else { return true };
    let f = heap.eff(flags);
    let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
    match locate(heap, p as usize) {
        Some(b) if b.uflags() & HEAP_ADD_USER_INFO != 0 => {
            b.set_user_value(heap.tail(), v);
            true
        }
        _ => false,
    }
}

/// Wine's RtlSetUserFlagsHeap: (return value, status to report).
pub fn set_user_flags(h: *mut u8, flags: u32, p: *mut u8, clear: u32, set: u32) -> (bool, u32) {
    if (clear | set) & !HEAP_SETTABLE_USER_FLAGS != 0 {
        return (false, STATUS_INVALID_PARAMETER);
    }
    let Some(heap) = checked(h) else {
        return (true, STATUS_SUCCESS);
    };
    let f = heap.eff(flags);
    let _g = Guard::new(&heap.lock, f & HEAP_NO_SERIALIZE == 0);
    match locate(heap, p as usize) {
        Some(b) if b.uflags() & HEAP_ADD_USER_INFO != 0 => {
            b.set_uflags((b.uflags() & !clear) | set);
            (true, STATUS_SUCCESS)
        }
        _ => (false, STATUS_SUCCESS),
    }
}

/// Wine's RtlGetProcessHeaps: the process heap, then the others newest first.
pub fn process_heaps(out: &mut [*mut u8]) -> usize {
    GLOBAL.lock();
    // SAFETY: GLOBAL held.
    let total = unsafe {
        let process = *HEAPS.process.get();
        let mut n = usize::from(!process.is_null());
        let mut h = *HEAPS.head.get();
        while !h.is_null() {
            n += 1;
            h = *(*h).next.get();
        }
        if n <= out.len() {
            let mut i = 0;
            if !process.is_null() {
                out[0] = process.cast();
                i = 1;
            }
            let mut h = *HEAPS.head.get();
            while !h.is_null() {
                out[i] = h.cast();
                i += 1;
                h = *(*h).next.get();
            }
        }
        n
    };
    GLOBAL.unlock();
    total
}

/// The process heap (the first heap created), or null.
pub fn process_heap() -> *mut u8 {
    GLOBAL.lock();
    // SAFETY: GLOBAL held.
    let p = unsafe { *HEAPS.process.get() };
    GLOBAL.unlock();
    p.cast()
}

/// Is `(h, serial)` a live heap? GLOBAL held by the caller.
pub(crate) fn alive_locked(h: *mut Heap, serial: u64) -> bool {
    // SAFETY: GLOBAL held; linked heaps are live.
    unsafe {
        if *HEAPS.process.get() == h {
            return (*h).serial == serial;
        }
        let mut cur = *HEAPS.head.get();
        while !cur.is_null() {
            if cur == h {
                return (*h).serial == serial;
            }
            cur = *(*cur).next.get();
        }
    }
    false
}
