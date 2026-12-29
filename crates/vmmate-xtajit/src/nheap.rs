//! N3: a native heap behind ntdll's `RtlAllocateHeap` family for i386 guests
//! (docs/designs/native-dlls.md section 4, increment N3; bound by [`crate::ndll`]).
//!
//! Our own code (native-dlls.md section 7). Sources,
//! Windows' documented behaviour:
//! - Microsoft Learn: `HeapAlloc`, `HeapFree`, `HeapReAlloc`, `HeapSize`, `HeapValidate`,
//!   `HeapCreate`, `HeapDestroy` (flags `HEAP_NO_SERIALIZE` 0x1, `HEAP_GROWABLE` 0x2,
//!   `HEAP_GENERATE_EXCEPTIONS` 0x4, `HEAP_ZERO_MEMORY` 0x8, `HEAP_REALLOC_IN_PLACE_ONLY` 0x10,
//!   `HEAP_CREATE_ENABLE_EXECUTE` 0x40000; `MEMORY_ALLOCATION_ALIGNMENT` is 8 on x86), "Low
//!   Fragmentation Heap" (the LFH is not used for `HEAP_NO_SERIALIZE` heaps, fixed-size heaps
//!   or debug heaps; it serves a size bucket once the bucket is in heavy use);
//! - the public x86 `_HEAP` layout (Windows debug symbols, also what anti-debugging references
//!   document): the segment signature 0xffeeffee at +0x08, `Flags` at +0x40, `ForceFlags` at
//!   +0x44; heaps start on 64 KiB boundaries;
//! - winnt.h/winternl.h: `HEAP_SETTABLE_USER_FLAGS` 0xe00, TEB32 `LastErrorValue` +0x34 and
//!   `LastStatusValue` +0xbf4, `STATUS_NO_MEMORY`, `ERROR_NOT_ENOUGH_MEMORY`.
//!
//! Wine's tests (kernel32:heap, ntdll:rtl, msvcrt:heap) check the behaviour,
//! run in both modes.
//!
//! **Ownership.** A block belongs to the native heap when its address lies in a span this
//! module allocated ([`SPANMAP`], one entry per 64 KiB). Every bound export that takes a block
//! pointer checks that first: a native block is served here, anything else (Wine's blocks,
//! NULL, garbage, a freed native block) is declined, so Wine's own code answers exactly as it
//! would. New blocks are native only for heaps whose flags this heap reproduces (growable,
//! serialized, no debug flags, not executable) and only for sizes up to [`MAX_SMALL`]: larger
//! requests decline to Wine's heap, as the LFH leaves large blocks to the back end.
//!
//! **LFH activation.** As Windows' LFH, a size class of a heap goes native only after
//! [`warm`] allocations of it (default 64): a heap used for a handful of blocks stays entirely
//! Wine's (its walk, its layout), and a hot size class moves to the native heap.
//!
//! **Layout.** Each size class of a heap owns runs of 64 KiB spans (1 to 8 spans) carved into
//! equal blocks: an 8-byte header (requested size and the settable user flags; the user value)
//! and the payload, 8-byte aligned. Freed blocks go on a per-class list threaded through guest
//! memory; every link is validated against the span map before it is followed, so an app that
//! scribbles on freed memory loses those blocks but never steers the allocator outside its
//! spans. Blocks that grow past [`MAX_SMALL`] by `HeapReAlloc` get their own virtual-memory
//! region. Spans come from 1 MiB arenas of `NtAllocateVirtualMemory` below 2 GiB and go back to
//! a pool when their heap is destroyed.
//!
//! **Serialization.** One spin lock per heap (a holder never blocks: it runs native code with
//! the guest thread's signals deferred, see native-dlls.md section 2.4).

use std::cell::UnsafeCell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};

pub const HEAP_NO_SERIALIZE: u32 = 0x1;
pub const HEAP_GROWABLE: u32 = 0x2;
pub const HEAP_GENERATE_EXCEPTIONS: u32 = 0x4;
pub const HEAP_ZERO_MEMORY: u32 = 0x8;
pub const HEAP_REALLOC_IN_PLACE_ONLY: u32 = 0x10;
pub const HEAP_SETTABLE_USER_FLAGS: u32 = 0xe00;
const HEAP_CLASS_MASK: u32 = 0xf000;
pub const STATUS_NO_MEMORY: u32 = 0xc000_0017;
pub const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
pub const ERROR_INVALID_PARAMETER: u32 = 87;

/// Largest request served by a size class (larger new blocks decline to Wine's heap).
pub const MAX_SMALL: u32 = 262_144;
/// Size classes: 8..128 in steps of 8, then 4 per power of two up to [`MAX_SMALL`].
pub const NCLASS: usize = 60;
const HDR: u32 = 8;
const SPAN_SHIFT: u32 = 16;
const SPAN: u32 = 1 << SPAN_SHIFT;
/// Header word 0 of a free block (allocated blocks never set bit 31).
const FREE: u32 = 0xffff_ffff;
const ARENA: u32 = 1 << 20;
/// Runs are 1..=32 spans (2 MiB); runs larger than an arena get their own region.
const MAX_RUN_SPANS: u32 = 32;
const MAX_HEAPS: usize = 4096;
const DECLINED: u16 = 0xffff;

// span map entry: kind (2 bits) | heap id (14) | class (8) | piece within the run (8)
const K_SMALL: u32 = 1;
const K_LARGE: u32 = 2;
/// A span of a destroyed heap waiting in [`LIMBO`]: no export serves its blocks (they decline).
const K_DEAD: u32 = 3;

// ---- guest memory: blocks, runs and heap headers (crate::guest) ----

#[cfg(test)]
use crate::guest::gp;
use crate::guest::{copy, rd32 as rd, wr32 as wr, zero};

// ---- virtual memory backend ----

/// Where spans come from: the process's `NtAllocateVirtualMemory` (below 2 GiB, committed,
/// read-write, zeroed) in production; a host reservation in the unit tests.
pub struct Vm {
    pub alloc: fn(u32) -> Option<u32>,
    pub free: fn(u32),
    /// Is `[a, a+n)` committed and readable (a heap handle about to be read)?
    pub readable: fn(u32, u32) -> bool,
}

static VM: std::sync::OnceLock<Vm> = std::sync::OnceLock::new();

/// Install the backend (first call wins).
pub fn init(vm: Vm) {
    let _ = VM.set(vm);
}

fn vm() -> Option<&'static Vm> {
    VM.get()
}

// ---- size classes ----

#[inline]
pub fn class_of(size: u32) -> usize {
    if size <= 128 {
        return (size.max(1) as usize).div_ceil(8) - 1;
    }
    let s = size - 1;
    let e = 31 - s.leading_zeros();
    16 + (e as usize - 7) * 4 + ((s >> (e - 2)) & 3) as usize
}

#[inline]
pub const fn payload(c: usize) -> u32 {
    if c < 16 {
        8 * (c as u32 + 1)
    } else {
        let g = (c - 16) / 4;
        let sub = ((c - 16) % 4) as u32;
        let base = 128u32 << g;
        base + (sub + 1) * (base / 4)
    }
}

#[inline]
const fn block(c: usize) -> u32 {
    payload(c) + HDR
}

/// Spans per run: at least 8 blocks, at most 8 spans.
const fn run_spans(c: usize) -> u32 {
    let b = block(c);
    let mut s = 1;
    while s * SPAN < b * 8 && s < MAX_RUN_SPANS {
        s *= 2;
    }
    s
}

const fn per_run(c: usize) -> u32 {
    run_spans(c) * SPAN / block(c)
}

// ---- the span map ----

static SPANMAP: [AtomicU32; 1 << 16] = [const { AtomicU32::new(0) }; 1 << 16];

#[inline]
fn span(a: u32) -> u32 {
    SPANMAP[(a >> SPAN_SHIFT) as usize].load(Ordering::Acquire)
}
#[inline]
fn e_kind(e: u32) -> u32 {
    e >> 30
}
#[inline]
fn e_heap(e: u32) -> usize {
    ((e >> 16) & 0x3fff) as usize
}
#[inline]
fn e_class(e: u32) -> usize {
    ((e >> 8) & 0xff) as usize
}
#[inline]
fn e_piece(e: u32) -> u32 {
    e & 0xff
}
fn entry(kind: u32, heap: usize, class: usize, piece: u32) -> u32 {
    kind << 30 | (heap as u32) << 16 | (class as u32) << 8 | piece
}

/// Is `p` the payload address of a block slot of a small run (allocated or free)? Returns
/// (heap id, class).
#[inline]
fn small_slot(p: u32) -> Option<(usize, usize)> {
    let e = span(p);
    if e_kind(e) != K_SMALL || p & 7 != 0 {
        return None;
    }
    let c = e_class(e);
    let run = (p & !(SPAN - 1)) - e_piece(e) * SPAN;
    let off = p.wrapping_sub(run + HDR);
    let t = &CLASS_TABLE[c];
    // off / block by a multiply: exact for offsets inside a run (< 2^21 bytes)
    let q = ((off as u64 * t.recip) >> 40) as u32;
    (off < t.run_bytes && q * t.block == off).then_some((e_heap(e), c))
}

/// Per class: block size, the bytes of a run that hold blocks, and ceil(2^40 / block).
struct ClassInfo {
    block: u32,
    run_bytes: u32,
    recip: u64,
}

const CLASS_TABLE: [ClassInfo; NCLASS] = {
    let mut t = [const {
        ClassInfo {
            block: 0,
            run_bytes: 0,
            recip: 0,
        }
    }; NCLASS];
    let mut c = 0;
    while c < NCLASS {
        let b = block(c);
        t[c] = ClassInfo {
            block: b,
            run_bytes: per_run(c) * b,
            recip: (1u64 << 40).div_ceil(b as u64),
        };
        c += 1;
    }
    t
};

// ---- arenas ----

struct Arena {
    cur: u32,
    end: u32,
    /// released runs by size (1, 2, 4, 8 spans); not zeroed
    free: [Vec<u32>; 6],
}

static ARENA_STATE: Mutex<Arena> = Mutex::new(Arena {
    cur: 0,
    end: 0,
    free: [const { Vec::new() }; 6],
});

/// A zeroed run of `spans` spans (1, 2, 4 or 8).
fn get_run(spans: u32) -> Option<u32> {
    let idx = spans.trailing_zeros() as usize;
    let mut a = ARENA_STATE.lock().unwrap();
    if let Some(b) = a.free[idx].pop() {
        drop(a);
        zero(b, spans * SPAN);
        return Some(b);
    }
    if spans * SPAN > ARENA {
        drop(a);
        return (vm()?.alloc)(spans * SPAN);
    }
    if a.end - a.cur < spans * SPAN {
        // the tail of the old arena becomes single-span runs
        while a.end - a.cur >= SPAN {
            let b = a.cur;
            a.free[0].push(b);
            a.cur += SPAN;
        }
        let base = (vm()?.alloc)(ARENA)?;
        a.cur = base;
        a.end = base + ARENA;
    }
    let b = a.cur;
    a.cur += spans * SPAN;
    Some(b)
}

fn put_run(base: u32, spans: u32) {
    for k in 0..spans {
        SPANMAP[((base >> SPAN_SHIFT) + k) as usize].store(0, Ordering::Release);
    }
    ARENA_STATE.lock().unwrap().free[spans.trailing_zeros() as usize].push(base);
}

// ---- heaps ----

#[derive(Clone, Copy, Default)]
struct Cls {
    free: u32,
    bump: u32,
    end: u32,
}

struct Large {
    p: u32,
    /// bytes reserved from the block's base (header included)
    reserve: u32,
    user_flags: u32,
}

struct Inner {
    cls: [Cls; NCLASS],
    runs: Vec<(u32, u32)>,
    large: Vec<Large>,
}

impl Default for Inner {
    fn default() -> Self {
        Inner {
            cls: [Cls::default(); NCLASS],
            runs: Vec::new(),
            large: Vec::new(),
        }
    }
}

/// The heap lock alone on a 128-byte line (Apple cores' line size): every allocating thread
/// CASes it, so it must not share a line with the neighbouring heap's `Inner` or its own epoch.
#[repr(align(128))]
struct LockLine(AtomicU32);

#[repr(align(128))]
struct Heap {
    lock: LockLine,
    handle: AtomicU32,
    /// bumped when the heap is destroyed: thread caches of an older epoch are dropped
    epoch: AtomicU32,
    warm: [AtomicU32; NCLASS],
    inner: UnsafeCell<Inner>,
}

// SAFETY: `inner` is only touched with `lock` held.
unsafe impl Sync for Heap {}

impl Heap {
    #[inline]
    fn lock(&self) {
        let mut spins = 0u32;
        while self
            .lock
            .0
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            spins += 1;
            if spins < 64 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
    }
    #[inline]
    fn unlock(&self) {
        self.lock.0.store(0, Ordering::Release);
    }
    /// # Safety
    /// The lock is held.
    #[allow(
        clippy::mut_from_ref,
        reason = "the heap lock makes the returned &mut exclusive; the caller holds it (see # Safety)"
    )]
    unsafe fn inner(&self) -> &mut Inner {
        // SAFETY: caller holds the lock.
        unsafe { &mut *self.inner.get() }
    }
}

static HEAPS: std::sync::OnceLock<Box<[Heap]>> = std::sync::OnceLock::new();
/// Heap handle >> 16 (heaps are 64 KiB aligned) -> heap id; 0 unknown, [`DECLINED`] not ours.
static HEAPMAP: [AtomicU16; 1 << 16] = [const { AtomicU16::new(0) }; 1 << 16];
/// Free heap ids and the next never-used one.
static IDS: Mutex<(Vec<u16>, u16)> = Mutex::new((Vec::new(), 1));
static WARM: AtomicU32 = AtomicU32::new(u32::MAX);

fn heaps() -> &'static [Heap] {
    HEAPS.get_or_init(|| {
        (0..MAX_HEAPS)
            .map(|_| Heap {
                lock: LockLine(AtomicU32::new(0)),
                handle: AtomicU32::new(0),
                epoch: AtomicU32::new(0),
                warm: [const { AtomicU32::new(0) }; NCLASS],
                inner: UnsafeCell::new(Inner::default()),
            })
            .collect()
    })
}

/// Allocations of a size class a heap serves from Wine's heap before the class goes native
/// (`VMMATE_X86_NDLL_HEAP_WARM`, default 64).
pub fn warm() -> u32 {
    let w = WARM.load(Ordering::Relaxed);
    if w != u32::MAX {
        return w;
    }
    let w = std::env::var("VMMATE_X86_NDLL_HEAP_WARM")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(64u32)
        .min(u32::MAX - 1);
    WARM.store(w, Ordering::Relaxed);
    w
}

/// For the unit tests.
pub fn set_warm(w: u32) {
    WARM.store(w, Ordering::Relaxed);
}

/// The native id of heap `h`, registering it on first use; None when the heap is not one this
/// heap reproduces.
#[inline]
fn heap_id(h: u32) -> Option<usize> {
    if h == 0 || h & (SPAN - 1) != 0 {
        return None;
    }
    match HEAPMAP[(h >> 16) as usize].load(Ordering::Acquire) {
        0 => register(h),
        DECLINED => None,
        id => Some(id as usize),
    }
}

#[cold]
fn register(h: u32) -> Option<usize> {
    let mut ids = IDS.lock().unwrap();
    let slot = &HEAPMAP[(h >> 16) as usize];
    match slot.load(Ordering::Acquire) {
        0 => {}
        DECLINED => return None,
        id => return Some(id as usize),
    }
    let vm = vm()?;
    let ok = (vm.readable)(h, 0x48) && rd(h + 8) == 0xffee_ffee && {
        let (flags, force) = (rd(h + 0x40), rd(h + 0x44));
        // growable, serialized, no debug or tracing flags, not executable
        // (HEAP_NO_SERIALIZE heaps too: the native heap always serializes, a superset)
        force & !(HEAP_NO_SERIALIZE | HEAP_GENERATE_EXCEPTIONS) == 0
            && flags & HEAP_GROWABLE != 0
            && flags
                & !(HEAP_NO_SERIALIZE | HEAP_GROWABLE | HEAP_GENERATE_EXCEPTIONS | HEAP_CLASS_MASK)
                == 0
    };
    if !ok {
        slot.store(DECLINED, Ordering::Release);
        return None;
    }
    let id = match ids.0.pop() {
        Some(id) => id,
        None if (ids.1 as usize) < MAX_HEAPS => {
            ids.1 += 1;
            ids.1 - 1
        }
        None => return None,
    };
    let hp = &heaps()[id as usize];
    hp.lock();
    // SAFETY: lock held. A reused id starts empty whatever reached its previous heap's
    // state after that heap's destroy (its spans went back to the pool).
    let stale = std::mem::take(unsafe { hp.inner() });
    hp.unlock();
    debug_assert!(
        stale.runs.is_empty() && stale.large.is_empty() && stale.cls.iter().all(|c| c.free == 0)
    );
    hp.handle.store(h, Ordering::Relaxed);
    for w in &hp.warm {
        w.store(0, Ordering::Relaxed);
    }
    slot.store(id, Ordering::Release);
    Some(id as usize)
}

impl Inner {
    /// A free block of class `c` (payload address, and whether it is known to be zeroed).
    fn take(&mut self, id: usize, c: usize) -> Option<(u32, bool)> {
        let cl = &mut self.cls[c];
        if cl.free != 0 {
            let p = cl.free;
            let next = rd(p);
            cl.free = if next == 0 || (small_slot(next) == Some((id, c)) && rd(next - HDR) == FREE)
            {
                next
            } else {
                // the app wrote to a freed block: drop the rest of the list
                0
            };
            return Some((p, false));
        }
        let b = block(c);
        if cl.end - cl.bump < b {
            let spans = run_spans(c);
            let base = get_run(spans)?;
            for k in 0..spans {
                SPANMAP[((base >> SPAN_SHIFT) + k) as usize]
                    .store(entry(K_SMALL, id, c, k), Ordering::Release);
            }
            self.runs.push((base, spans));
            let cl = &mut self.cls[c];
            cl.bump = base;
            cl.end = base + per_run(c) * b;
        }
        let cl = &mut self.cls[c];
        let p = cl.bump + HDR;
        cl.bump += b;
        Some((p, true))
    }

    fn put(&mut self, c: usize, p: u32) {
        let cl = &mut self.cls[c];
        wr(p, cl.free);
        wr(p - HDR, FREE);
        cl.free = p;
    }

    fn large_index(&self, p: u32) -> Option<usize> {
        self.large.iter().position(|l| l.p == p)
    }
}

/// What a native heap export did.
#[derive(Debug, PartialEq, Eq)]
pub enum Done {
    /// return this value
    Ret(u32),
    /// fail: set the thread's last error / status, return 0 (or raise when asked to)
    Fail { raise: bool },
}

// ---- the exports ----

/// `RtlAllocateHeap(heap, flags, size)`: None declines to Wine's heap.
#[inline]
pub fn alloc(tc: Tc, h: u32, flags: u32, size: u32) -> Option<u32> {
    if flags & !(HEAP_NO_SERIALIZE | HEAP_GENERATE_EXCEPTIONS | HEAP_ZERO_MEMORY) != 0
        || size > MAX_SMALL
    {
        return None;
    }
    let id = heap_id(h)?;
    let hp = &heaps()[id];
    let c = class_of(size);
    if hp.warm[c].load(Ordering::Relaxed) < warm() {
        hp.warm[c].fetch_add(1, Ordering::Relaxed);
        WARMING.set(true);
        return None;
    }
    let (p, fresh) = match tc_pop(tc, id, c) {
        Some(p) => (p, false),
        None => tc_refill(tc, id, c)?,
    };
    wr(p - HDR, size);
    wr(p - 4, 0);
    if flags & HEAP_ZERO_MEMORY != 0 && !fresh {
        zero(p, payload(c));
    }
    Some(p)
}

// ---- per-thread caches (malloc+free without the heap lock) ----
//
// Each thread caches free blocks of up to TC_WAYS heaps, per size class: up to TC_MAX blocks,
// threaded through the blocks themselves (free headers, validated links, as the heap's own
// lists). An allocation pops one, a free pushes one; the heap lock is taken only to refill
// (TC_REFILL blocks at once), to give a full bin back, or for another heap. A thread's cache
// goes back to its heap when the thread exits.
//
// Way 0 is also the T0 fast block (HFB, native-dlls.md 4.3): its layout below is an ABI the
// JIT's inline malloc/free paths read and write directly (no call), so it is `repr(C)` with
// fixed offsets ([`hfb`]). Destroying a heap resets every thread's ways of that heap through
// the registry of thread caches ([`REGISTRY`]), so the inline paths never need the epoch.

const TC_MAX: u32 = 64;
const TC_REFILL: u32 = 16;
/// Size classes the inline T0 paths serve (sizes up to 128 bytes: `c = (size + 7) / 8 - 1`).
pub const T0_CLASSES: usize = 16;

#[derive(Clone, Copy)]
#[repr(C)]
pub struct Bin {
    /// the first cached block (payload address; its first word links the next)
    pub head: u32,
    /// blocks in the bin
    pub n: u32,
}

const EMPTY: Bin = Bin { head: 0, n: 0 };

/// One way of a thread cache. Way 0's leading fields are the T0 ABI (v1):
/// `+0 handle` (the guest heap handle served, 0: none), `+4 heap_id`, `+8 tag` (the span-map
/// entry of this heap's small blocks without class and piece: `kind << 30 | heap_id << 16`),
/// `+12 epoch` (T1 only), `+16 bins[class] = { head, n }` (8 bytes each; T0 uses classes
/// 0..16).
#[repr(C)]
pub struct Way {
    pub handle: u32,
    pub heap_id: u32,
    pub tag: u32,
    epoch: u32,
    pub bins: [Bin; NCLASS],
}

/// Offsets of the T0 ABI inside a thread cache (= way 0).
pub mod hfb_off {
    pub const HANDLE: u32 = 0;
    pub const HEAP_ID: u32 = 4;
    pub const TAG: u32 = 8;
    /// the heap generation the way adopted (compare with `HeapT0::gens`)
    pub const GEN: u32 = 12;
    pub const BINS: u32 = 16;
    pub const BIN_SIZE: u32 = 8;
    /// a bin's fields
    pub const HEAD: u32 = 0;
    pub const N: u32 = 4;
}

const _: () = {
    assert!(std::mem::offset_of!(Way, handle) == hfb_off::HANDLE as usize);
    assert!(std::mem::offset_of!(Way, heap_id) == hfb_off::HEAP_ID as usize);
    assert!(std::mem::offset_of!(Way, tag) == hfb_off::TAG as usize);
    assert!(std::mem::offset_of!(Way, epoch) == hfb_off::GEN as usize);
    assert!(std::mem::offset_of!(Way, bins) == hfb_off::BINS as usize);
    assert!(std::mem::size_of::<Bin>() == hfb_off::BIN_SIZE as usize);
    assert!(std::mem::offset_of!(TCache, ways) == 0);
    assert!(std::mem::align_of::<Heap>() == 128 && std::mem::size_of::<Heap>().is_multiple_of(128));
    assert!(std::mem::size_of::<LockLine>() == 128);
};

impl Way {
    const fn new() -> Self {
        Way {
            handle: 0,
            heap_id: 0,
            tag: 0,
            epoch: 0,
            bins: [EMPTY; NCLASS],
        }
    }

    // Ways are owner-only: no other thread writes them (a destroyed heap's ways are found
    // stale by their owner through the generation, T1 in `way`, T0 by comparing `+12` with the
    // heap's generation word). The identity fields are still accessed through atomics, so a
    // reader such as `HeapWalk` statistics could look at them without a data race.
    #[inline]
    fn field(f: *mut u32) -> &'static AtomicU32 {
        // SAFETY: a field of a live thread cache (aligned u32), accessed only atomically.
        unsafe { AtomicU32::from_ptr(f) }
    }
    #[inline]
    fn get_id(&self) -> u32 {
        Self::field(std::ptr::addr_of!(self.heap_id) as *mut u32).load(Ordering::Acquire)
    }
    /// Clear the identity (handle first: the inline paths match the guest handle).
    #[inline]
    fn clear_identity(w: *mut Way) {
        // SAFETY: `w` points at a way of a live thread cache.
        unsafe {
            Self::field(std::ptr::addr_of_mut!((*w).handle)).store(0, Ordering::Release);
            Self::field(std::ptr::addr_of_mut!((*w).heap_id)).store(0, Ordering::Release);
            Self::field(std::ptr::addr_of_mut!((*w).tag)).store(0, Ordering::Release);
        }
    }

    #[inline]
    fn id(&self) -> usize {
        self.get_id() as usize
    }

    /// Does this way hold live blocks of a heap (its epoch still current)?
    #[inline]
    fn live(&self) -> bool {
        self.get_id() != 0 && self.epoch == heaps()[self.id()].epoch.load(Ordering::Acquire)
    }

    fn empty(&self) -> bool {
        self.bins.iter().all(|b| b.n == 0)
    }

    /// Forget the blocks (they are gone with a destroyed heap, or given back) and the heap.
    fn reset(&mut self) {
        Self::clear_identity(self);
        self.bins = [EMPTY; NCLASS];
    }

    /// Give the cached blocks back to their heap. The epoch is compared under the heap's lock:
    /// a `HeapDestroy` racing with this (a thread exiting while another destroys the heap) has
    /// either not started (the blocks go back) or bumped the epoch with the lock held (they
    /// went with the heap, and must not reach the id's next heap).
    fn flush(&mut self) {
        let id = self.id();
        if id == 0 {
            return;
        }
        let hp = &heaps()[id];
        #[cfg(test)]
        flush_hook::pause();
        hp.lock();
        if self.get_id() as usize == id && self.epoch == hp.epoch.load(Ordering::Acquire) {
            // SAFETY: lock held.
            let inner = unsafe { hp.inner() };
            for c in 0..NCLASS {
                give_back(inner, id, c, self.bins[c]);
            }
        }
        hp.unlock();
        self.reset();
    }
}

/// The unit tests' pause point in [`Way::flush`] before it takes the heap's lock (where a
/// thread exit can meet a `HeapDestroy` of another thread).
#[cfg(test)]
pub(crate) mod flush_hook {
    use std::sync::atomic::{AtomicBool, Ordering};
    thread_local! {
        pub static HOOKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    pub static AT: AtomicBool = AtomicBool::new(false);
    pub static RELEASE: AtomicBool = AtomicBool::new(false);
    pub fn pause() {
        if HOOKED.try_with(|h| h.get()).unwrap_or(false) {
            AT.store(true, Ordering::SeqCst);
            while !RELEASE.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
        }
    }
}

/// Put a bin's blocks on the heap's lists (lock held), stopping at a link the app broke.
fn give_back(inner: &mut Inner, id: usize, c: usize, bin: Bin) {
    let mut p = bin.head;
    for _ in 0..bin.n {
        if p == 0 || small_slot(p) != Some((id, c)) || rd(p - HDR) != FREE {
            break;
        }
        let next = rd(p);
        inner.put(c, p);
        p = next;
    }
}

const TC_WAYS: usize = 4;

#[repr(C)]
pub struct TCache {
    ways: [Way; TC_WAYS],
    /// Bumped when the thread enters the native heap through T1 while destroyed spans wait in
    /// [`LIMBO`] (a quiescent point: none of its inline T0 operations is in flight then), each
    /// bump followed by a full fence: with the destroy's fence between its generation bump and
    /// its read of this counter (store-buffering pattern), either the thread's later inline
    /// generation checks see the new generation, or the destroy sees this bump and waits for a
    /// later one. [`LIMBO`] waits for it to move.
    quiet: std::sync::atomic::AtomicU64,
}

impl TCache {
    const fn new() -> Self {
        TCache {
            ways: [const { Way::new() }; TC_WAYS],
            quiet: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// The way caching heap `id`: the one already serving it, else an empty or stale one,
    /// adopted (None: every way serves another live heap). Way 0 is taken first, so a
    /// thread's first heap (usually its hottest: the process heap or its CRT's) is the one
    /// the inline T0 paths serve.
    #[inline]
    fn way(&mut self, id: usize) -> Option<&mut Way> {
        // a quiescent point while spans wait (the owner's own counter; others only read it)
        if LIMBO_ANY.load(Ordering::Relaxed) {
            self.quiet
                .store(self.quiet.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
            std::sync::atomic::fence(Ordering::SeqCst);
        }
        let epoch = heaps()[id].epoch.load(Ordering::Acquire);
        for k in 0..TC_WAYS {
            let w = &self.ways[k];
            if w.get_id() as usize == id && w.epoch == epoch {
                return Some(&mut self.ways[k]);
            }
        }
        self.adopt(id, epoch)
    }

    #[cold]
    fn adopt(&mut self, id: usize, epoch: u32) -> Option<&mut Way> {
        let k = (0..TC_WAYS).find(|&k| {
            let w = &self.ways[k];
            w.get_id() == 0 || !w.live() || w.empty()
        })?;
        register_cache(self);
        let w = &mut self.ways[k];
        // a stale way's blocks went with their destroyed heap; an empty one has none
        w.reset();
        w.epoch = epoch;
        let wp: *mut Way = w;
        // SAFETY: this thread's way; the identity fields are written atomically
        unsafe {
            Way::field(std::ptr::addr_of_mut!((*wp).tag))
                .store(K_SMALL << 30 | (id as u32) << 16, Ordering::Release);
            Way::field(std::ptr::addr_of_mut!((*wp).heap_id)).store(id as u32, Ordering::Release);
            Way::field(std::ptr::addr_of_mut!((*wp).handle)).store(
                heaps()[id].handle.load(Ordering::Relaxed),
                Ordering::Release,
            );
        }
        // a HeapDestroy between the generation read and here: drop the way again
        if heaps()[id].epoch.load(Ordering::Acquire) != epoch {
            Way::clear_identity(wp);
            return None;
        }
        Some(w)
    }
}

/// The thread caches in use (host addresses): [`LIMBO`] reads their quiescence counters. A
/// thread registers when it first adopts a heap and leaves at its exit.
static REGISTRY: Mutex<Vec<usize>> = Mutex::new(Vec::new());

thread_local! {
    static REGISTERED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cold]
fn register_cache(t: &TCache) {
    if REGISTERED.replace(true) {
        return;
    }
    REGISTRY.lock().unwrap().push(t as *const TCache as usize);
    // the thread's exit gives the cache back and leaves the registry
    let _ = TC_GUARD.try_with(|_| ());
}

struct TCacheCell(UnsafeCell<TCache>);

/// Gives the thread's cache back when the thread exits. The cache itself has no destructor,
/// so reaching it costs a plain thread-local access; the guard is touched once, when the
/// thread first caches a heap.
struct TCacheGuard;

impl Drop for TCacheGuard {
    fn drop(&mut self) {
        let _ = TC.try_with(|t| {
            let p = t.0.get();
            // out of the registry (a destroyed heap's spans no longer wait for this thread),
            // and the registry's lock released before the give-back takes heap locks; a
            // destroyed heap's ways are dropped by their generation
            REGISTRY.lock().unwrap().retain(|&x| x != p as usize);
            // SAFETY: this thread's cache, at its exit, out of the registry
            for w in unsafe { &mut *p }.ways.iter_mut() {
                w.flush();
            }
        });
    }
}

thread_local! {
    static TC: TCacheCell = const { TCacheCell(UnsafeCell::new(TCache::new())) };
    static TC_GUARD: TCacheGuard = const { TCacheGuard };
}

/// This thread's cache.
#[inline]
fn tc() -> Option<*mut TCache> {
    TC.try_with(|t| t.0.get()).ok()
}

/// The calling thread's cache as its caller holds it: ndll keeps the address [`hfb`] returned
/// in the guest thread's XtThread, so a native allocation reaches its cache with a load instead
/// of a thread-local access (a call into dyld on macOS).
#[derive(Clone, Copy)]
pub struct Tc(Option<*mut TCache>);

impl Tc {
    /// The calling thread's cache, through its thread-local.
    pub fn here() -> Tc {
        Tc(tc())
    }

    /// # Safety
    /// `a` is 0 or what [`hfb`] returned on the calling thread.
    pub unsafe fn from_hfb(a: u64) -> Tc {
        if a == 0 {
            Tc::here()
        } else {
            Tc(Some(a as *mut TCache))
        }
    }
}

/// The host address of this thread's T0 fast block (way 0 of its cache; [`hfb_off`]), for
/// `CpuState::ndll_hfb`. 0 when the thread is exiting.
/// The inline heap paths' view of the heap (lane B's emitters; native-dlls.md 4.3): the span
/// map, the T0 classes' slot-check constants and where the JIT finds the fast block.
pub fn t0_registration() -> vmmate_x86::jit::native::HeapT0 {
    static CLASSES: [vmmate_x86::jit::native::ClassT0; T0_CLASSES] = {
        let mut t = [vmmate_x86::jit::native::ClassT0 {
            recip: 0,
            block: 0,
            run_bytes: 0,
        }; T0_CLASSES];
        let mut c = 0;
        while c < T0_CLASSES {
            t[c] = vmmate_x86::jit::native::ClassT0 {
                recip: CLASS_TABLE[c].recip,
                block: CLASS_TABLE[c].block,
                run_bytes: CLASS_TABLE[c].run_bytes,
            };
            c += 1;
        }
        t
    };
    vmmate_x86::jit::native::HeapT0 {
        spanmap: SPANMAP.as_ptr() as u64,
        classes: CLASSES.as_ptr() as u64,
        hfb_off: crate::NDLL_HFB_OFF as u32,
        way_size: std::mem::size_of::<Way>() as u32,
        ways: TC_WAYS as u32,
        gens: &heaps()[0].epoch as *const AtomicU32 as u64,
        gen_stride: std::mem::size_of::<Heap>() as u32,
    }
}

pub fn hfb() -> u64 {
    tc().map_or(0, |t| t as u64)
}

/// A cached block of class `c` of heap `id`.
#[inline]
fn tc_pop(tc: Tc, id: usize, c: usize) -> Option<u32> {
    // SAFETY: this thread's own cache; no reentrancy (native code only).
    let t = unsafe { &mut *tc.0? }.way(id)?;
    pop(&mut t.bins[c], id, c)
}

/// Pop a bin (the T0 inline path does the same; [`model`]).
#[inline]
fn pop(bin: &mut Bin, id: usize, c: usize) -> Option<u32> {
    if bin.n == 0 || bin.head == 0 {
        *bin = EMPTY;
        return None;
    }
    let p = bin.head;
    if bin.n > 1 {
        let next = rd(p);
        if small_slot(next) == Some((id, c)) && rd(next - HDR) == FREE {
            bin.head = next;
            bin.n -= 1;
        } else {
            // the app wrote to a cached free block: drop the rest of the bin
            *bin = EMPTY;
        }
    } else {
        *bin = EMPTY;
    }
    Some(p)
}

/// A block of class `c` from the heap itself, under its lock, refilling this thread's bin
/// with up to TC_REFILL more. Returns the block and whether it is known to be zeroed.
#[cold]
fn tc_refill(tc: Tc, id: usize, c: usize) -> Option<(u32, bool)> {
    reclaim(false);
    let hp = &heaps()[id];
    let t = tc.0.map(|t| {
        // SAFETY: as tc_pop.
        unsafe { &mut *t }
    });
    let t = t.and_then(|t| t.way(id));
    hp.lock();
    // SAFETY: lock held.
    let inner = unsafe { hp.inner() };
    let r = inner.take(id, c);
    // the way is still this heap's (no HeapDestroy since it was looked up): checked under the lock
    let t = t.filter(|t| t.get_id() as usize == id && t.epoch == hp.epoch.load(Ordering::Acquire));
    if r.is_some()
        && let Some(t) = t
    {
        let bin = &mut t.bins[c];
        for _ in 0..TC_REFILL {
            if bin.n >= TC_MAX {
                break;
            }
            let Some((q, _)) = inner.take(id, c) else {
                break;
            };
            wr(q - HDR, FREE);
            wr(q, bin.head);
            bin.head = q;
            bin.n += 1;
        }
    }
    hp.unlock();
    r
}

/// Cache a freed block of class `c` of heap `id` in this thread (false: the heap takes it).
#[inline]
fn tc_push(tc: Tc, id: usize, c: usize, p: u32) -> bool {
    let Some(t) = tc.0 else {
        return false;
    };
    // SAFETY: as tc_pop.
    let Some(t) = unsafe { &mut *t }.way(id) else {
        return false;
    };
    if t.bins[c].n >= TC_MAX {
        // a full bin goes back to the heap at once (one lock per TC_MAX frees)
        let hp = &heaps()[id];
        hp.lock();
        if t.get_id() as usize == id && t.epoch == hp.epoch.load(Ordering::Acquire) {
            // SAFETY: lock held.
            give_back(unsafe { hp.inner() }, id, c, t.bins[c]);
        }
        hp.unlock();
        t.bins[c] = EMPTY;
    }
    push(&mut t.bins[c], p);
    true
}

#[inline]
fn push(bin: &mut Bin, p: u32) {
    wr(p, bin.head);
    wr(p - HDR, FREE);
    bin.head = p;
    bin.n += 1;
}

/// Reference semantics of the inline T0 paths (native-dlls.md 4.3) over a thread's fast
/// block: what the JIT's emitted code must do, step by step, with the same reads and writes.
/// The unit tests drive these interleaved with the T1 paths; lane B's emitters are checked
/// against them. `None`: the inline path gives up and the T1 entry runs.
pub mod model {
    use super::*;

    /// `RtlAllocateHeap(h, flags, size)` / a CRT `malloc(size)` whose heap is `h`.
    pub fn alloc(hfb: &mut Way, h: u32, flags: u32, size: u32) -> Option<u32> {
        if flags & !HEAP_NO_SERIALIZE != 0 || size > 128 || h == 0 || h != hfb.handle {
            return None;
        }
        if !gen_ok(hfb) {
            return None;
        }
        let c = (size.max(1) as usize).div_ceil(8) - 1;
        let bin = hfb.bins[c];
        let p = bin.head;
        if bin.n == 0 || p == 0 {
            return None;
        }
        let next = if bin.n > 1 {
            let next = rd(p);
            // the span tag of class c of this heap, and a free header
            let ok = next != 0
                && span(next) & 0xffff_ff00 == hfb.tag | (c as u32) << 8
                && slot_ok(next, c)
                && rd(next - HDR) == FREE;
            if !ok {
                return None;
            }
            next
        } else {
            0
        };
        hfb.bins[c] = Bin {
            head: next,
            n: bin.n - 1,
        };
        wr(p - HDR, size);
        wr(p - 4, 0);
        Some(p)
    }

    /// `RtlFreeHeap(h, 0, p)` / a CRT `free(p)`: `Some(1)` when the block went to the bin.
    pub fn free(hfb: &mut Way, p: u32) -> Option<u32> {
        if p == 0 || p & 7 != 0 || hfb.heap_id == 0 {
            return None;
        }
        let e = span(p);
        let c = ((e >> 8) & 0xff) as usize;
        if e & 0xffff_0000 != hfb.tag || c >= T0_CLASSES || !slot_ok(p, c) || !gen_ok(hfb) {
            return None;
        }
        if rd(p - HDR) & 0x8000_0000 != 0 || hfb.bins[c].n >= TC_MAX {
            return None;
        }
        push(&mut hfb.bins[c], p);
        Some(1)
    }

    /// The way's generation is its heap's current one (`HeapT0::gens`, way `+12`).
    fn gen_ok(w: &Way) -> bool {
        let g = &heaps()[w.heap_id as usize].epoch;
        w.epoch == g.load(Ordering::Acquire)
    }

    /// The slot check of the inline free (`CLASS_TABLE` reciprocal, as [`small_slot`]).
    fn slot_ok(p: u32, c: usize) -> bool {
        let e = span(p);
        let run = (p & !(SPAN - 1)) - (e & 0xff) * SPAN;
        let off = p.wrapping_sub(run + HDR);
        let t = &CLASS_TABLE[c];
        let q = ((off as u64 * t.recip) >> 40) as u32;
        off < t.run_bytes && q * t.block == off
    }

    /// This thread's fast block (way 0).
    pub fn this_thread() -> &'static mut Way {
        // SAFETY: the thread's own cache, live for the thread.
        unsafe { &mut (*tc().unwrap()).ways[0] }
    }
}

thread_local! {
    static WARMING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Was this thread's last declined `alloc` a size class still warming up (not a decline of
/// the binding, for the adaptive unbinding in `ndll`)? Reading clears it.
pub fn was_warming() -> bool {
    WARMING.replace(false)
}

/// The heap id of a native block (small or large), None if `p` is not native.
#[inline]
pub fn owner(p: u32) -> Option<usize> {
    let e = span(p);
    match e_kind(e) {
        K_SMALL | K_LARGE => Some(e_heap(e)),
        _ => None,
    }
}

/// The span map's host address (the post-prologue peeks: kind of `p` at `[p >> 16]`).
pub fn spanmap_addr() -> u64 {
    SPANMAP.as_ptr() as u64
}

/// Is `p` a native block (allocated or not)? Cheap pre-check for the callers.
#[inline]
pub fn is_native(p: u32) -> bool {
    p != 0 && e_kind(span(p)) != 0
}

/// `RtlFreeHeap(heap, flags, p)`: Some(TRUE) freed; None declines (NULL, Wine's blocks, an
/// invalid or already freed native pointer: Wine's code reports those).
#[inline]
pub fn free(tc: Tc, p: u32) -> Option<u32> {
    let e = span(p);
    if e_kind(e) == K_SMALL {
        let (id, c) = small_slot(p)?;
        if rd(p - HDR) & 0x8000_0000 != 0 {
            // already free (or cached): Wine's code reports the double free
            return None;
        }
        if tc_push(tc, id, c, p) {
            return Some(1);
        }
        let hp = &heaps()[id];
        hp.lock();
        let ok = rd(p - HDR) & 0x8000_0000 == 0;
        if ok {
            // SAFETY: lock held.
            unsafe { hp.inner() }.put(c, p);
        }
        hp.unlock();
        return ok.then_some(1);
    }
    if e_kind(e) == K_LARGE {
        return free_large(e_heap(e), p).then_some(1);
    }
    None
}

fn free_large(id: usize, p: u32) -> bool {
    let hp = &heaps()[id];
    hp.lock();
    // SAFETY: lock held.
    let inner = unsafe { hp.inner() };
    let l = inner.large_index(p).map(|i| inner.large.swap_remove(i));
    hp.unlock();
    let Some(l) = l else {
        return false;
    };
    release_large(l.p - HDR, l.reserve);
    true
}

fn release_large(base: u32, reserve: u32) {
    for k in 0..reserve.div_ceil(SPAN) {
        SPANMAP[((base >> SPAN_SHIFT) + k) as usize].store(0, Ordering::Release);
    }
    if let Some(vm) = vm() {
        (vm.free)(base);
    }
}

/// The requested size of an allocated native block.
fn block_size(p: u32) -> Option<(usize, Option<usize>, u32)> {
    let e = span(p);
    match e_kind(e) {
        K_SMALL => {
            let (id, c) = small_slot(p)?;
            let w = rd(p - HDR);
            (w & 0x8000_0000 == 0).then_some((id, Some(c), w & 0x00ff_ffff))
        }
        K_LARGE => {
            let id = e_heap(e);
            let hp = &heaps()[id];
            hp.lock();
            // SAFETY: lock held.
            let found = unsafe { hp.inner() }.large_index(p).is_some();
            hp.unlock();
            found.then(|| (id, None, rd(p - HDR)))
        }
        _ => None,
    }
}

/// `RtlSizeHeap(heap, flags, p)`.
#[inline]
pub fn size(p: u32) -> Option<u32> {
    block_size(p).map(|b| b.2)
}

/// `RtlValidateHeap(heap, flags, p)` for one block: Some(TRUE) for an allocated native block;
/// None declines (the whole heap, or anything else: Wine answers).
pub fn validate(p: u32) -> Option<u32> {
    (p != 0 && block_size(p).is_some()).then_some(1)
}

/// `RtlReAllocateHeap(heap, flags, p, size)` of a native block; None declines (not native).
pub fn realloc(tc: Tc, flags: u32, p: u32, new: u32) -> Option<Done> {
    let (id, c, old) = block_size(p)?;
    let raise = flags & HEAP_GENERATE_EXCEPTIONS != 0
        || heaps()[id].handle.load(Ordering::Relaxed) != 0
            && rd(heaps()[id].handle.load(Ordering::Relaxed) + 0x40) & HEAP_GENERATE_EXCEPTIONS
                != 0;
    let fail = Some(Done::Fail { raise });
    if new >= 0x7fff_0000 {
        return fail;
    }
    let zero_tail = |p: u32, upto: u32| {
        if flags & HEAP_ZERO_MEMORY != 0 && upto > old {
            zero(p + old, upto - old);
        }
    };
    match c {
        Some(c) => {
            // in place: fits the class, and not a big waste (unless it must stay)
            if new <= payload(c)
                && (flags & HEAP_REALLOC_IN_PLACE_ONLY != 0 || class_of(new) + 4 >= c)
            {
                zero_tail(p, new);
                let w = rd(p - HDR);
                wr(p - HDR, (w & !0x00ff_ffff) | new);
                return Some(Done::Ret(p));
            }
        }
        None => {
            let hp = &heaps()[id];
            hp.lock();
            // SAFETY: lock held.
            let inner = unsafe { hp.inner() };
            let fits = inner.large_index(p).is_some_and(|i| {
                new.checked_add(HDR)
                    .is_some_and(|n| n <= inner.large[i].reserve)
            });
            hp.unlock();
            if fits {
                zero_tail(p, new);
                wr(p - HDR, new);
                return Some(Done::Ret(p));
            }
        }
    }
    if flags & HEAP_REALLOC_IN_PLACE_ONLY != 0 {
        return fail;
    }
    let q = if new <= MAX_SMALL {
        let nc = class_of(new);
        let hp = &heaps()[id];
        hp.lock();
        // SAFETY: lock held.
        let r = unsafe { hp.inner() }.take(id, nc);
        hp.unlock();
        let Some((q, fresh)) = r else {
            return fail;
        };
        if flags & HEAP_ZERO_MEMORY != 0 && !fresh {
            zero(q + old.min(new), payload(nc) - old.min(new));
        }
        q
    } else {
        let Some(q) = alloc_large(id, new) else {
            return fail;
        };
        q
    };
    let user = if let Some(_c) = c {
        rd(p - HDR) & !0x00ff_ffff
    } else {
        0
    };
    let value = rd(p - 4);
    copy(q, p, old.min(new));
    if new > MAX_SMALL {
        wr(q - HDR, new);
    } else {
        wr(q - HDR, new | user);
    }
    wr(q - 4, value);
    match c {
        Some(_) => {
            free(tc, p);
        }
        None => {
            free_large(id, p);
        }
    }
    Some(Done::Ret(q))
}

/// A block of its own (zeroed virtual memory) for `size` bytes in heap `id`.
fn alloc_large(id: usize, size: u32) -> Option<u32> {
    let reserve = (size.checked_add(HDR)?).checked_next_multiple_of(SPAN)?;
    let base = (vm()?.alloc)(reserve)?;
    for k in 0..reserve / SPAN {
        SPANMAP[((base >> SPAN_SHIFT) + k) as usize]
            .store(entry(K_LARGE, id, 0, 0), Ordering::Release);
    }
    let p = base + HDR;
    wr(p - HDR, size);
    wr(p - 4, 0);
    let hp = &heaps()[id];
    hp.lock();
    // SAFETY: lock held.
    unsafe { hp.inner() }.large.push(Large {
        p,
        reserve,
        user_flags: 0,
    });
    hp.unlock();
    Some(p)
}

/// `RtlGetUserInfoHeap(heap, flags, p, &value, &flags)`: (value, user flags) of a native block.
pub fn user_info(p: u32) -> Option<(u32, u32)> {
    let (id, c, _) = block_size(p)?;
    let value = rd(p - 4);
    let flags = match c {
        Some(_) => (rd(p - HDR) >> 24 & 7) << 9,
        None => {
            let hp = &heaps()[id];
            hp.lock();
            // SAFETY: lock held.
            let inner = unsafe { hp.inner() };
            let f = inner
                .large_index(p)
                .map_or(0, |i| inner.large[i].user_flags);
            hp.unlock();
            f
        }
    };
    Some((value, flags))
}

/// `RtlSetUserValueHeap(heap, flags, p, value)`.
pub fn set_user_value(p: u32, value: u32) -> Option<u32> {
    block_size(p)?;
    wr(p - 4, value);
    Some(1)
}

/// `RtlSetUserFlagsHeap(heap, flags, p, clear, set)`: Some(Ret(TRUE)), or Fail for flags
/// outside `HEAP_SETTABLE_USER_FLAGS` (ERROR_INVALID_PARAMETER).
pub fn set_user_flags(p: u32, clear: u32, set: u32) -> Option<Result<u32, u32>> {
    let (id, c, _) = block_size(p)?;
    if (clear | set) & !HEAP_SETTABLE_USER_FLAGS != 0 {
        return Some(Err(ERROR_INVALID_PARAMETER));
    }
    match c {
        Some(_) => {
            let w = rd(p - HDR);
            let f = (((w >> 24 & 7) << 9) & !clear | set) & HEAP_SETTABLE_USER_FLAGS;
            wr(p - HDR, (w & 0x00ff_ffff) | (f >> 9) << 24);
        }
        None => {
            let hp = &heaps()[id];
            hp.lock();
            // SAFETY: lock held.
            let inner = unsafe { hp.inner() };
            if let Some(i) = inner.large_index(p) {
                let f = &mut inner.large[i].user_flags;
                *f = (*f & !clear | set) & HEAP_SETTABLE_USER_FLAGS;
            }
            hp.unlock();
        }
    }
    Some(Ok(1))
}

/// `RtlDestroyHeap(heap)` is about to run (Wine's code destroys the heap itself): give the
/// native blocks of `h` back. The process heap (`process_heap`) is never destroyed.
pub fn destroy(h: u32, process_heap: u32) {
    if h == 0 || h & (SPAN - 1) != 0 || h == process_heap {
        return;
    }
    let mut ids = IDS.lock().unwrap();
    let slot = &HEAPMAP[(h >> 16) as usize];
    let id = slot.load(Ordering::Acquire);
    slot.store(0, Ordering::Release);
    if id == 0 || id == DECLINED {
        return;
    }
    let hp = &heaps()[id as usize];
    hp.lock();
    // SAFETY: lock held.
    let inner = std::mem::take(unsafe { hp.inner() });
    hp.handle.store(0, Ordering::Relaxed);
    // the new generation: every thread's ways of the heap are stale from here (their owners
    // see it in `way` and the inline paths at +12; the exit's give-back under this lock)
    hp.epoch.fetch_add(1, Ordering::SeqCst);
    hp.unlock();
    // the spans: dead at once (no export serves their blocks: a use after destroy declines),
    // back to the pool only once every other thread has passed a quiescent point
    for &(base, spans) in &inner.runs {
        for k in 0..spans {
            SPANMAP[((base >> SPAN_SHIFT) + k) as usize]
                .store(entry(K_DEAD, 0, 0, 0), Ordering::Release);
        }
    }
    // blocks of their own are never cached: unmapped at once (a racing call faults and declines)
    for l in inner.large {
        release_large(l.p - HDR, l.reserve);
    }
    defer_runs(inner.runs);
    // the id serves the next heap at once: its generation tells the two apart
    ids.0.push(id);
}

// ---- deferred reclamation of destroyed heaps' spans ----
//
// A destroyed heap's runs wait here until every thread that was registered at the destroy has
// passed a quiescent point (`TCache::quiet` moved: it entered the native heap through T1 since,
// so no inline T0 operation of it that started before the destroy is still running) or exited,
// or for at most [`GRACE`]. Only then do the spans go back to the pool, where another heap may
// get them.
//
// What this protects: only an app that races its own heap's destroy with operations on that
// heap (undefined on Windows too): a T0/T1 operation that passed the generation check just
// before the destroy still finds the dead heap's spans, not another heap's blocks. Everything
// else is safe without the wait: a destroyed heap's ways are inert (every path compares the
// way's generation before touching a block: `way`, the inline paths at +12, the exit's
// give-back under the heap lock), and its spans are marked dead at once. The grace bounds the
// memory an idle thread (which passes no quiescent point) would otherwise keep waiting.
//
// The guarantee is bounded by GRACE: an operation still running on the destroyed heap's span
// more than GRACE after the destroy (a thread descheduled in the middle of an inline path, or
// one that keeps using the heap without ever entering T1) may find the span given to another
// heap. That is only the app's own race between HeapDestroy and the heap's use, which is
// undefined on Windows too (the destroyed heap's memory is released to the system there).

/// The longest a destroyed heap's spans wait for quiescence.
const GRACE: std::time::Duration = std::time::Duration::from_millis(200);

struct Dead {
    runs: Vec<(u32, u32)>,
    at: std::time::Instant,
    /// (thread cache, its quiescence counter at the destroy)
    waits: Vec<(usize, u64)>,
}

static LIMBO: Mutex<Vec<Dead>> = Mutex::new(Vec::new());
static LIMBO_ANY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn quiet_of(t: usize) -> u64 {
    // SAFETY: a registered cache (the caller holds the registry's lock).
    unsafe { (*(t as *const TCache)).quiet.load(Ordering::Acquire) }
}

fn defer_runs(runs: Vec<(u32, u32)>) {
    if runs.is_empty() {
        return;
    }
    let me = tc().map_or(0, |t| t as usize);
    {
        // lock order: registry, then limbo (as `reclaim`); the flag is published before the
        // counters are read (threads bump them only while it is set), the fence pairing with
        // theirs (see `TCache::quiet`), and cleared only under these locks with limbo empty
        let reg = REGISTRY.lock().unwrap();
        let mut limbo = LIMBO.lock().unwrap();
        LIMBO_ANY.store(true, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        let waits = reg
            .iter()
            .filter(|&&t| t != me)
            .map(|&t| (t, quiet_of(t)))
            .collect();
        limbo.push(Dead {
            runs,
            at: std::time::Instant::now(),
            waits,
        });
    }
    reclaim(true);
}

/// Give the spans whose waits are over back to the pool (`block`: wait for the locks, else
/// only when they are free: the allocation slow path's call).
fn reclaim(block: bool) {
    if !LIMBO_ANY.load(Ordering::Acquire) {
        return;
    }
    let (reg, mut limbo) = if block {
        (REGISTRY.lock().unwrap(), LIMBO.lock().unwrap())
    } else {
        let (Ok(r), Ok(l)) = (REGISTRY.try_lock(), LIMBO.try_lock()) else {
            return;
        };
        (r, l)
    };
    let mut free = Vec::new();
    limbo.retain_mut(|d| {
        d.waits
            .retain(|&(t, q)| reg.contains(&t) && quiet_of(t) == q);
        if d.waits.is_empty() || d.at.elapsed() >= GRACE {
            free.append(&mut d.runs);
            false
        } else {
            true
        }
    });
    if limbo.is_empty() {
        LIMBO_ANY.store(false, Ordering::Release);
    }
    drop(limbo);
    drop(reg);
    for (base, spans) in free {
        put_run(base, spans);
    }
}

/// Runs waiting for quiescence (the tests).
pub fn limbo_runs() -> usize {
    LIMBO.lock().unwrap().iter().map(|d| d.runs.len()).sum()
}

// ---- HeapWalk, HeapValidate (whole heap) ----
//
// The walk reports the native part of a heap in `RTL_HEAP_WALK_ENTRY` form (the 32-bit layout
// of `RtlWalkHeap`, which kernelbase's `HeapWalk` and `HeapSummary` read): one segment entry
// per run (its spans, all committed), then the run's blocks in address order (allocated:
// busy, the requested size, header and rounding as overhead; free or cached: the slot's
// payload), the never-used tail of a class's current run as one free block, then the blocks
// of their own (busy). The flag values are those the engine's x86 code reports for its own
// entries (observed with bindings off): segment 0x0002, busy 0x4011, free 0.

/// `RTL_HEAP_WALK_ENTRY.Flags` of a segment (region) entry.
pub const WALK_SEGMENT: u16 = 0x0002;
/// `RTL_HEAP_WALK_ENTRY.Flags` of an allocated block.
pub const WALK_BUSY: u16 = 0x4011;

/// One native walk entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkEntry {
    pub data: u32,
    pub size: u32,
    pub overhead: u8,
    pub flags: u16,
    /// segment entries: CommittedSize, UnCommittedSize, FirstEntry, LastEntry
    pub segment: Option<[u32; 4]>,
}

/// The native id of a heap already registered (never registers).
fn known_id(h: u32) -> Option<usize> {
    if h == 0 || h & (SPAN - 1) != 0 {
        return None;
    }
    match HEAPMAP[(h >> 16) as usize].load(Ordering::Acquire) {
        0 | DECLINED => None,
        id => Some(id as usize),
    }
}

impl Inner {
    /// Header addresses of run `(b, c)` below the limit are blocks handed out at least once.
    fn run_limit(&self, b: u32, c: usize) -> u32 {
        let end = b + CLASS_TABLE[c].run_bytes;
        let cl = &self.cls[c];
        if cl.end == end && cl.bump >= b && cl.bump <= end {
            cl.bump
        } else {
            end
        }
    }

    fn walk_region(&self, r: usize) -> Option<WalkEntry> {
        if let Some(&(b, s)) = self.runs.get(r) {
            return Some(WalkEntry {
                data: b,
                size: 0,
                overhead: 0,
                flags: WALK_SEGMENT,
                segment: Some([s * SPAN, 0, b, b + s * SPAN]),
            });
        }
        let l = self.large.get(r - self.runs.len())?;
        let size = rd(l.p - HDR);
        Some(WalkEntry {
            data: l.p,
            size,
            overhead: (l.reserve - size).min(255) as u8,
            flags: WALK_BUSY,
            segment: None,
        })
    }

    fn walk_slot(c: usize, p: u32) -> WalkEntry {
        let w = rd(p - HDR);
        if w & 0x8000_0000 != 0 {
            WalkEntry {
                data: p,
                size: payload(c),
                overhead: HDR as u8,
                flags: 0,
                segment: None,
            }
        } else {
            let size = w & 0x00ff_ffff;
            WalkEntry {
                data: p,
                size,
                overhead: (block(c).saturating_sub(size)).min(255) as u8,
                flags: WALK_BUSY,
                segment: None,
            }
        }
    }

    /// The entry after `prev` (0: the first); Some(None) after the last; None when `prev` is
    /// not an entry of this heap's native part.
    fn walk_next(&self, prev: u32) -> Option<Option<WalkEntry>> {
        if prev == 0 {
            return Some(self.walk_region(0));
        }
        if let Some(r) = self
            .runs
            .iter()
            .position(|&(b, s)| prev >= b && prev < b + s * SPAN)
        {
            let b = self.runs[r].0;
            let c = e_class(span(b));
            let blk = block(c);
            let limit = self.run_limit(b, c);
            let end = b + CLASS_TABLE[c].run_bytes;
            let next = if prev == b {
                b + HDR
            } else {
                let off = prev.checked_sub(b + HDR)?;
                if off % blk != 0 {
                    return None;
                }
                if prev - HDR >= limit {
                    // the never-used tail (the run's last entry)
                    return Some(self.walk_region(r + 1));
                }
                prev + blk
            };
            if next - HDR < limit {
                return Some(Some(Self::walk_slot(c, next)));
            }
            if limit < end {
                return Some(Some(WalkEntry {
                    data: limit + HDR,
                    size: end - limit - HDR,
                    overhead: HDR as u8,
                    flags: 0,
                    segment: None,
                }));
            }
            return Some(self.walk_region(r + 1));
        }
        let i = self.large.iter().position(|l| l.p == prev)?;
        Some(self.walk_region(self.runs.len() + i + 1))
    }
}

/// `RtlWalkHeap` over the native part of heap `h`: the entry after `prev` (0: the first),
/// Some(None) when the native part is done, None when `h` has no native part or `prev` is not
/// one of its entries (Wine's walk).
pub fn walk_next(h: u32, prev: u32) -> Option<Option<WalkEntry>> {
    let id = known_id(h)?;
    let hp = &heaps()[id];
    hp.lock();
    // SAFETY: lock held.
    let inner = unsafe { hp.inner() };
    let r = if prev == 0 && inner.runs.is_empty() && inner.large.is_empty() {
        None
    } else {
        inner.walk_next(prev)
    };
    hp.unlock();
    r
}

/// `RtlValidateHeap(h, flags, NULL)` over the native part: Some(false) when a block header
/// is damaged (an allocated header holds its size, at most the slot's payload, and the user
/// flags; a free one the free mark; a block of its own its size within its reservation), None
/// when it is sound or `h` has none (Wine's code validates its own part).
pub fn validate_heap(h: u32) -> Option<bool> {
    let id = known_id(h)?;
    let hp = &heaps()[id];
    hp.lock();
    // SAFETY: lock held.
    let inner = unsafe { hp.inner() };
    let mut ok = true;
    'runs: for &(b, _) in &inner.runs {
        let c = e_class(span(b));
        let limit = inner.run_limit(b, c);
        let mut q = b;
        while q < limit {
            let w = rd(q);
            if w != FREE && (w & 0x7800_0000 != 0 || (w & 0x00ff_ffff) > payload(c)) {
                ok = false;
                break 'runs;
            }
            q += block(c);
        }
    }
    if ok {
        ok = inner.large.iter().all(|l| {
            rd(l.p - HDR)
                .checked_add(HDR)
                .is_some_and(|n| n <= l.reserve)
        });
    }
    hp.unlock();
    (!ok).then_some(false)
}

/// Native heap statistics: (heaps, runs, bytes in runs, large blocks).
pub fn stats() -> (usize, usize, u64, usize) {
    let Some(hs) = HEAPS.get() else {
        return (0, 0, 0, 0);
    };
    let mut r = (0, 0, 0u64, 0);
    for hp in hs.iter() {
        if hp.handle.load(Ordering::Relaxed) == 0 {
            continue;
        }
        hp.lock();
        // SAFETY: lock held.
        let inner = unsafe { hp.inner() };
        if !inner.runs.is_empty() || !inner.large.is_empty() {
            r.0 += 1;
        }
        r.1 += inner.runs.len();
        r.2 += inner.runs.iter().map(|x| (x.1 * SPAN) as u64).sum::<u64>();
        r.3 += inner.large.len();
        hp.unlock();
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    // the tests' calls reach the thread cache through its thread-local (ndll passes the one its
    // XtThread keeps)
    fn alloc(h: u32, flags: u32, size: u32) -> Option<u32> {
        super::alloc(Tc::here(), h, flags, size)
    }

    fn free(p: u32) -> Option<u32> {
        super::free(Tc::here(), p)
    }

    fn realloc(flags: u32, p: u32, new: u32) -> Option<Done> {
        super::realloc(Tc::here(), flags, p, new)
    }

    /// Guest memory is the host reservation of `guest::test_base`; guest addresses from
    /// 0x1000_0000 on are handed out in 64 KiB-aligned pieces.
    static NEXT: AtomicU32 = AtomicU32::new(0x1000_0000);
    static FREED: AtomicU32 = AtomicU32::new(0);
    const TEST_HEAP: u32 = 0x0100_0000;

    fn setup() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            crate::guest::test_base();
            init(Vm {
                alloc: |n| Some(NEXT.fetch_add(n.next_multiple_of(SPAN), Ordering::SeqCst)),
                free: |_| {
                    FREED.fetch_add(1, Ordering::SeqCst);
                },
                readable: |_, _| true,
            });
            set_warm(0);
            // fake heaps: signature and flags as the public x86 _HEAP layout has them
            for k in 0..24 {
                let (h, flags) = (
                    TEST_HEAP + k * SPAN,
                    match k {
                        1 => 0x1000,
                        9 => 0x1003,
                        _ => 0x1002,
                    },
                );
                wr(h + 8, 0xffee_ffee);
                wr(h + 0x40, flags);
                wr(h + 0x44, if k == 9 { 1 } else { 0 });
            }
        });
    }

    /// `cargo test --release -p vmmate-xtajit --lib nheap::tests::bench_pair -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn bench_pair() {
        setup();
        let h = TEST_HEAP + 11 * SPAN;
        for _ in 0..100 {
            free(alloc(h, 0, 32).unwrap());
        }
        let n = 20_000_000u32;
        let t0 = std::time::Instant::now();
        for _ in 0..n {
            let p = alloc(h, 0, 32).unwrap();
            free(p);
        }
        let ns = t0.elapsed().as_nanos() as f64 / n as f64;
        println!("native alloc+free 32 B: {ns:.2} ns");
        let p = alloc(h, 0, 32).unwrap();
        let time = |name: &str, f: &dyn Fn() -> u64| {
            let t0 = std::time::Instant::now();
            let mut acc = 0u64;
            for _ in 0..n {
                acc = acc.wrapping_add(std::hint::black_box(f()));
            }
            let ns = t0.elapsed().as_nanos() as f64 / n as f64;
            println!("  {name}: {ns:.2} ns ({acc})");
        };
        time("tc()", &|| tc().map_or(0, |t| t as u64));
        time("heap_id", &|| {
            heap_id(std::hint::black_box(h)).unwrap_or(0) as u64
        });
        time("small_slot", &|| {
            small_slot(std::hint::black_box(p)).map_or(0, |x| x.1 as u64)
        });
        time("way", &|| {
            // SAFETY: test thread's cache
            unsafe { &mut *tc().unwrap() }
                .way(1)
                .map_or(0, |w| w.bins[0].n as u64)
        });
        time("warm", &|| warm() as u64);
        time("class_of", &|| class_of(std::hint::black_box(32)) as u64);
        free(p);
    }

    #[test]
    fn class_division_exact() {
        for (c, t) in CLASS_TABLE.iter().enumerate() {
            assert_eq!(t.block, block(c));
            for off in (0..t.run_bytes).step_by(8) {
                let q = ((off as u64 * t.recip) >> 40) as u32;
                assert_eq!(q, off / t.block, "class {c} off {off}");
            }
        }
    }

    #[test]
    fn classes() {
        for s in 0..=MAX_SMALL {
            let c = class_of(s);
            assert!(c < NCLASS, "size {s}");
            assert!(payload(c) >= s, "size {s} class {c}");
            assert!(c == 0 || payload(c - 1) < s.max(1), "size {s} class {c}");
        }
        assert_eq!(payload(NCLASS - 1), MAX_SMALL);
        for c in 0..NCLASS {
            assert!(
                per_run(c) >= 7 || run_spans(c) == MAX_RUN_SPANS,
                "class {c}"
            );
            assert!(
                run_spans(c) <= MAX_RUN_SPANS && per_run(c) >= 1,
                "class {c}"
            );
            assert_eq!(block(c) % 8, 0);
        }
    }

    #[test]
    fn alloc_free_size_zero() {
        setup();
        let h = TEST_HEAP + 4 * SPAN;
        let p = alloc(h, 0, 24).unwrap();
        assert_eq!(p & 7, 0);
        assert_eq!(size(p), Some(24));
        assert_eq!(validate(p), Some(1));
        // a scribble, then free, then the same slot comes back zeroed when asked
        zero(p, 24);
        wr(p, 0xdead_beef);
        assert_eq!(free(p), Some(1));
        assert_eq!(size(p), None, "freed");
        assert_eq!(free(p), None, "double free declines");
        let q = alloc(h, HEAP_ZERO_MEMORY, 20).unwrap();
        assert_eq!(q, p, "LIFO reuse");
        assert_eq!(rd(q), 0);
        assert_eq!(size(q), Some(20));
        assert_eq!(free(q), Some(1));
        // zero-size blocks
        let z = alloc(h, 0, 0).unwrap();
        assert_eq!(size(z), Some(0));
        free(z);
        // interior and foreign pointers decline
        let a = alloc(h, 0, 100).unwrap();
        assert_eq!(free(a + 8), None);
        assert_eq!(size(0x2000_0000), None);
        assert_eq!(free(0), None);
        free(a);
        // too large, unsupported flags: Wine's heap
        assert_eq!(alloc(h, 0, MAX_SMALL + 1), None);
        assert_eq!(alloc(h, 0x100, 8), None);
    }

    #[test]
    fn heap_flags_decide() {
        setup();
        assert!(alloc(TEST_HEAP + SPAN, 0, 8).is_none(), "fixed-size heap");
        let q = alloc(TEST_HEAP + 9 * SPAN, 0, 8).unwrap();
        free(q);
        let big = alloc(TEST_HEAP + 9 * SPAN, HEAP_ZERO_MEMORY, MAX_SMALL).unwrap();
        assert_eq!(size(big), Some(MAX_SMALL));
        free(big);
        assert!(alloc(TEST_HEAP + 3, 0, 8).is_none(), "unaligned handle");
        assert!(alloc(0, 0, 8).is_none());
        let p = alloc(TEST_HEAP + 2 * SPAN, 0, 8).unwrap();
        free(p);
    }

    #[test]
    fn realloc_paths() {
        setup();
        let h = TEST_HEAP + 5 * SPAN;
        let p = alloc(h, 0, 100).unwrap();
        for i in 0..100 {
            // SAFETY: test block
            unsafe { *gp(p + i) = i as u8 };
        }
        // in place within the class
        assert_eq!(realloc(0, p, 104), Some(Done::Ret(p)));
        assert_eq!(size(p), Some(104));
        // in place only, too big: fails
        assert_eq!(
            realloc(HEAP_REALLOC_IN_PLACE_ONLY, p, 5000),
            Some(Done::Fail { raise: false })
        );
        // move, zero the tail
        let Some(Done::Ret(q)) = realloc(HEAP_ZERO_MEMORY, p, 5000) else {
            panic!()
        };
        assert_ne!(q, p);
        assert_eq!(size(p), None);
        assert_eq!(size(q), Some(5000));
        for i in 0..100 {
            // SAFETY: test block
            assert_eq!(unsafe { *gp(q + i) }, i as u8);
        }
        for i in 104..5000 {
            // SAFETY: test block
            assert_eq!(unsafe { *gp(q + i) }, 0, "byte {i}");
        }
        // grow past the size classes: a block of its own
        let Some(Done::Ret(r)) = realloc(HEAP_ZERO_MEMORY, q, 400_000) else {
            panic!()
        };
        assert_eq!(size(r), Some(400_000));
        assert_eq!(validate(r), Some(1));
        // SAFETY: test block
        assert_eq!(unsafe { *gp(r + 99) }, 99);
        assert_eq!(realloc(0, r, 300_000), Some(Done::Ret(r)));
        assert_eq!(user_info(r), Some((0, 0)));
        assert_eq!(set_user_value(r, 7), Some(1));
        assert_eq!(user_info(r), Some((7, 0)));
        assert_eq!(free(r), Some(1));
        assert_eq!(size(r), None);
        assert!(
            realloc(0, 0x2000_0000, 8).is_none(),
            "foreign pointer declines"
        );
    }

    #[test]
    fn user_info_small() {
        setup();
        let p = alloc(TEST_HEAP + 6 * SPAN, 0, 64).unwrap();
        assert_eq!(user_info(p), Some((0, 0)));
        assert_eq!(set_user_value(p, 0xdead_beef), Some(1));
        assert_eq!(
            set_user_flags(p, 0, 0x1000),
            Some(Err(ERROR_INVALID_PARAMETER))
        );
        assert_eq!(set_user_flags(p, 0x400, 0x200), Some(Ok(1)));
        assert_eq!(user_info(p), Some((0xdead_beef, 0x200)));
        assert_eq!(size(p), Some(64));
        // the flags and value survive a move
        let Some(Done::Ret(q)) = realloc(0, p, 4000) else {
            panic!()
        };
        assert_eq!(user_info(q), Some((0xdead_beef, 0x200)));
        free(q);
    }

    #[test]
    fn corrupt_free_list_is_dropped() {
        setup();
        let h = TEST_HEAP + 7 * SPAN;
        let c = class_of(48);
        let a = alloc(h, 0, 48).unwrap();
        let b = alloc(h, 0, 48).unwrap();
        free(a);
        free(b);
        // use after free: b's link now points outside the heap
        wr(b, 0x1234_5678);
        assert_eq!(alloc(h, 0, 48), Some(b));
        let n = alloc(h, 0, 48).unwrap();
        assert!(small_slot(n).is_some_and(|s| s.1 == c));
        free(n);
        free(b);
    }

    #[test]
    fn destroy_releases() {
        setup();
        let h = TEST_HEAP + 3 * SPAN;
        let mut v = Vec::new();
        for i in 0..2000 {
            v.push(alloc(h, 0, (i % 700) as u32).unwrap());
        }
        let Some(Done::Ret(big)) = realloc(0, v[0], 300_000) else {
            panic!()
        };
        let before = FREED.load(Ordering::SeqCst);
        destroy(h, TEST_HEAP);
        assert!(
            FREED.load(Ordering::SeqCst) > before,
            "large block released"
        );
        assert_eq!(size(v[5]), None);
        assert_eq!(size(big), None);
        // the handle can be a heap again
        let p = alloc(h, 0, 8).unwrap();
        assert_eq!(size(p), Some(8));
        // never the process heap
        destroy(TEST_HEAP, TEST_HEAP);
    }

    /// Run `f` on a fresh thread (a thread cache of its own: the test harness reuses threads).
    fn on_thread(f: impl FnOnce() + Send + 'static) {
        std::thread::spawn(f).join().unwrap();
    }

    #[test]
    fn t0_model_interleaves_with_t1() {
        setup();
        on_thread(|| {
            let h = TEST_HEAP + 12 * SPAN;
            // the thread's first heap is way 0, the T0 fast block
            let first = alloc(h, 0, 24).unwrap();
            let hfb = model::this_thread();
            assert_eq!(hfb.handle, h);
            assert_eq!(hfb as *mut Way as u64, hfb_addr_of_this_thread());
            free(first);
            let mut live: Vec<(u32, u32)> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            let mut r = 7u32;
            for i in 0..20_000u32 {
                r = r.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let want = (r >> 8) % 129;
                let inline = (r >> 20) & 1 == 0;
                if live.len() < 200 && (r >> 4) & 3 != 0 {
                    let hfb = model::this_thread();
                    let p = if inline {
                        model::alloc(hfb, h, 0, want)
                    } else {
                        None
                    }
                    .or_else(|| alloc(h, 0, want))
                    .unwrap();
                    assert!(seen.insert(p), "block {p:#x} handed out twice (step {i})");
                    assert_eq!(size(p), Some(want));
                    wr(p, i);
                    live.push((p, want));
                } else if !live.is_empty() {
                    let (p, sz) = live.swap_remove((r as usize >> 3) % live.len());
                    assert_eq!(size(p), Some(sz));
                    let hfb = model::this_thread();
                    let freed = if inline { model::free(hfb, p) } else { None }.or_else(|| free(p));
                    assert_eq!(freed, Some(1));
                    assert!(seen.remove(&p));
                    assert_eq!(size(p), None, "freed");
                }
            }
            for (p, _) in live {
                free(p);
            }
        });
    }

    fn hfb_addr_of_this_thread() -> u64 {
        hfb()
    }

    #[test]
    fn t0_model_rejects() {
        setup();
        on_thread(|| {
            let h = TEST_HEAP + 13 * SPAN;
            let other = TEST_HEAP + 14 * SPAN;
            let ps: Vec<u32> = (0..8).map(|_| alloc(h, 0, 40).unwrap()).collect();
            for &p in &ps {
                free(p);
            }
            let hfb = model::this_thread();
            assert!(hfb.bins[class_of(40)].n >= 8);
            assert_eq!(model::alloc(hfb, other, 0, 40), None, "another heap");
            assert_eq!(
                model::alloc(hfb, h, HEAP_ZERO_MEMORY, 40),
                None,
                "zeroing: T1"
            );
            assert_eq!(model::alloc(hfb, h, 0, 129), None, "beyond the T0 classes");
            assert_eq!(model::alloc(hfb, h, 0, 8), None, "empty bin");
            let p = model::alloc(hfb, h, 0, 40).unwrap();
            assert_eq!(model::free(hfb, p + 8), None, "interior pointer");
            assert_eq!(model::free(hfb, 0x2000_0000), None, "foreign pointer");
            assert_eq!(model::free(hfb, p), Some(1));
            assert_eq!(model::free(hfb, p), None, "double free");
            // a big block of the heap: not a T0 class
            let big = alloc(h, 0, 5000).unwrap();
            assert_eq!(model::free(hfb, big), None);
            free(big);
            // the app scribbles on a cached block's link: the inline pop gives up
            let c = class_of(40);
            let head = hfb.bins[c].head;
            wr(head, 0x1234_5678);
            assert_eq!(model::alloc(hfb, h, 0, 40), None);
            // T1 takes the head and drops the rest of the bin
            assert_eq!(alloc(h, 0, 40), Some(head));
            free(head);
        });
    }

    /// Owner-only caches and deferred reclamation: another thread's way of a destroyed heap
    /// is never written by the destroy; it is stale by its generation (the inline paths and
    /// T1 refuse it, also when the handle's next heap reuses the id); the destroyed spans stay
    /// dead and out of the pool until that thread passes a quiescent point.
    #[test]
    fn t0_destroy_resets_other_threads() {
        setup();
        let h = TEST_HEAP + 15 * SPAN;
        let (tx, rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let (fin_tx, fin_rx) = std::sync::mpsc::channel::<()>();
        let t = std::thread::spawn(move || {
            let ps: Vec<u32> = (0..32).map(|_| alloc(h, 0, 16).unwrap()).collect();
            for &p in &ps {
                free(p);
            }
            let hfb = model::this_thread();
            assert_eq!(hfb.handle, h);
            tx.send(ps[0]).unwrap();
            go_rx.recv().unwrap();
            // destroyed meanwhile, and the handle's next heap (same id) is live: the way still
            // names the handle, but its generation is old
            let hfb = model::this_thread();
            assert_eq!(hfb.handle, h);
            assert_eq!(model::alloc(hfb, h, 0, 16), None);
            // the T1 path drops the stale way and serves the next heap (a quiescent point)
            let q = alloc(h, 0, 16).unwrap();
            assert_eq!(size(q), Some(16));
            free(q).unwrap();
            done_tx.send(()).unwrap();
            fin_rx.recv().unwrap();
        });
        let p0 = rx.recv().unwrap();
        destroy(h, TEST_HEAP);
        assert_eq!(e_kind(span(p0)), K_DEAD, "dead at once");
        assert_eq!(
            size(p0),
            None,
            "a destroyed heap's block is served by no export"
        );
        let n = alloc(h, 0, 16).unwrap();
        reclaim(true);
        assert_eq!(e_kind(span(p0)), K_DEAD, "waits for the other thread");
        go_tx.send(()).unwrap();
        done_rx.recv().unwrap();
        // the other thread passed a quiescent point (other tests' threads may still hold the
        // run for a moment)
        let t0 = std::time::Instant::now();
        while e_kind(span(p0)) == K_DEAD && t0.elapsed().as_secs() < 10 {
            reclaim(true);
            std::thread::yield_now();
        }
        assert_ne!(
            e_kind(span(p0)),
            K_DEAD,
            "reclaimed after the quiescent point"
        );
        fin_tx.send(()).unwrap();
        t.join().unwrap();
        assert_eq!(size(n), Some(16));
        free(n).unwrap();
    }

    #[test]
    fn thread_cache_epochs() {
        setup();
        let h = TEST_HEAP + 10 * SPAN;
        // a thread caches freed blocks and gives them back when it exits
        let blocks: Vec<u32> = (0..300).map(|_| alloc(h, 0, 40).unwrap()).collect();
        let b2 = blocks.clone();
        std::thread::spawn(move || {
            for p in b2 {
                assert_eq!(free(p), Some(1));
            }
        })
        .join()
        .unwrap();
        for &p in &blocks {
            assert_eq!(size(p), None, "freed by the other thread");
        }
        let again: Vec<u32> = (0..300).map(|_| alloc(h, 0, 40).unwrap()).collect();
        for &p in &again {
            assert_eq!(size(p), Some(40));
        }
        // this thread caches its frees; the heap is destroyed with them cached; a new heap at
        // the same handle never sees the old blocks through the cache
        for p in again {
            free(p);
        }
        destroy(h, TEST_HEAP);
        let fresh: Vec<u32> = (0..50).map(|_| alloc(h, 0, 40).unwrap()).collect();
        let mut seen = std::collections::HashSet::new();
        for &p in &fresh {
            assert!(seen.insert(p), "a block handed out twice");
            assert_eq!(size(p), Some(40));
        }
        for p in fresh {
            free(p);
        }
    }

    #[test]
    fn threads() {
        setup();
        let h = TEST_HEAP + 8 * SPAN;
        let ts: Vec<_> = (0..4)
            .map(|t| {
                std::thread::spawn(move || {
                    let mut live = Vec::new();
                    for i in 0..20_000u32 {
                        let s = (i * 7 + t * 13) % 300;
                        let p = alloc(h, 0, s).unwrap();
                        wr(p, i);
                        live.push((p, i, s));
                        if live.len() > 50 {
                            let (q, v, s) = live.swap_remove((i as usize * 31) % live.len());
                            assert_eq!(rd(q), v);
                            assert_eq!(size(q), Some(s));
                            assert_eq!(free(q), Some(1));
                        }
                    }
                    for (q, _, _) in live {
                        free(q);
                    }
                })
            })
            .collect();
        for t in ts {
            t.join().unwrap();
        }
    }

    /// The walk reports every live block once (busy, its size), freed ones as free, one
    /// segment per run, and ends; a damaged header fails the whole-heap validation.
    #[test]
    fn walk_and_validate() {
        setup();
        on_thread(|| {
            let h = TEST_HEAP + 16 * SPAN;
            assert_eq!(walk_next(h, 0), None, "unknown heap");
            let mut live = std::collections::BTreeMap::new();
            let mut v = Vec::new();
            for i in 0..600u32 {
                let n = (i * 37) % 900 + (i % 3);
                v.push((alloc(h, 0, n).unwrap(), n));
            }
            for (k, &(p, n)) in v.iter().enumerate() {
                if k % 3 == 0 {
                    free(p).unwrap();
                } else {
                    live.insert(p, n);
                }
            }
            let Some(Done::Ret(big)) = realloc(0, v[1].0, 300_000) else {
                panic!()
            };
            live.remove(&v[1].0);
            live.insert(big, 300_000);
            let (mut prev, mut busy, mut free_n, mut segs) =
                (0, std::collections::BTreeMap::new(), 0, 0);
            for _ in 0..100_000 {
                match walk_next(h, prev).unwrap() {
                    None => break,
                    Some(e) => {
                        match e.flags {
                            WALK_SEGMENT => {
                                segs += 1;
                                let s = e.segment.unwrap();
                                assert_eq!((s[2], s[3]), (e.data, e.data + s[0]));
                            }
                            WALK_BUSY => assert!(busy.insert(e.data, e.size).is_none()),
                            0 => free_n += 1,
                            f => panic!("flags {f:#x}"),
                        }
                        prev = e.data;
                    }
                }
            }
            assert_eq!(busy, live);
            assert!(free_n >= 200, "{free_n}");
            // SAFETY: the test heap's id is registered.
            let runs = {
                let hp = &heaps()[known_id(h).unwrap()];
                hp.lock();
                // SAFETY: the heap's lock is held (taken just above, released after)
                let n = unsafe { hp.inner() }.runs.len();
                hp.unlock();
                n
            };
            assert_eq!(segs, runs);
            // a foreign address is not a native entry
            assert_eq!(walk_next(h, 0x1234), None);
            assert_eq!(validate_heap(h), None, "sound");
            let p = v[2].0;
            let w = rd(p - HDR);
            wr(p - HDR, 0x0100_0000 | 5000);
            assert_eq!(validate_heap(h), Some(false));
            wr(p - HDR, w);
            assert_eq!(validate_heap(h), None);
        });
    }

    /// A thread exits (giving its cached blocks of a private heap back) exactly while the main
    /// thread destroys that heap, registers the handle's next heap on the same id and spans,
    /// and frees blocks of it: the stale give-back must not reach the next heap, or its blocks
    /// are handed out twice. (The pause point sits where the exit's give-back takes the lock.)
    #[test]
    fn destroy_races_thread_exit() {
        setup();
        let (h, h2) = (TEST_HEAP + 18 * SPAN, TEST_HEAP + 19 * SPAN);
        let mut live = std::collections::HashSet::new();
        for round in 0..20u32 {
            flush_hook::AT.store(false, Ordering::SeqCst);
            flush_hook::RELEASE.store(false, Ordering::SeqCst);
            let t = std::thread::spawn(move || {
                flush_hook::HOOKED.with(|x| x.set(true));
                let v: Vec<u32> = (0..60).map(|_| alloc(h, 0, 24).unwrap()).collect();
                for p in v {
                    free(p).unwrap();
                }
                // exits now: its cache's way of h is flushed (and pauses before the lock)
            });
            while !flush_hook::AT.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
            // destroy runs while the exit's give-back waits for the heap's lock (it then waits
            // for the exiting thread's registry lock itself, so on another thread)
            let id = known_id(h).unwrap();
            let gen0 = heaps()[id].epoch.load(Ordering::SeqCst);
            let d = std::thread::spawn(move || destroy(h, TEST_HEAP));
            while heaps()[id].epoch.load(Ordering::SeqCst) == gen0 {
                std::thread::yield_now();
            }
            flush_hook::RELEASE.store(true, Ordering::SeqCst);
            t.join().unwrap();
            d.join().unwrap();
            let take = |hh: u32, n: usize, live: &mut std::collections::HashSet<u32>| {
                for _ in 0..n {
                    let p = alloc(hh, 0, 24).unwrap();
                    assert!(
                        live.insert(p),
                        "block {p:#x} handed out twice (round {round})"
                    );
                }
            };
            // another heap takes the pooled spans, the handle's next heap the reused id
            take(h2, 300, &mut live);
            take(h, 400, &mut live);
            take(h2, 50, &mut live);
            for &p in live.iter() {
                free(p);
            }
            live.clear();
        }
    }

    /// Free-running version: worker threads cache blocks of a private heap and exit while the
    /// main thread destroys it, and two threads keep allocating from other heaps (which get the
    /// destroyed heap's spans): no block is ever live twice.
    #[test]
    fn destroy_stress() {
        setup();
        use std::collections::HashSet;
        use std::sync::atomic::AtomicBool;
        use std::sync::{Arc, Mutex};
        let (h, others) = (
            TEST_HEAP + 20 * SPAN,
            [TEST_HEAP + 21 * SPAN, TEST_HEAP + 22 * SPAN],
        );
        let live = Arc::new(Mutex::new(HashSet::<u32>::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let bg: Vec<_> = others
            .iter()
            .map(|&oh| {
                let (live, stop) = (live.clone(), stop.clone());
                std::thread::spawn(move || {
                    let mut mine = Vec::new();
                    let mut k = 0u32;
                    while !stop.load(Ordering::Relaxed) {
                        k += 1;
                        let p = alloc(oh, 0, 24).unwrap();
                        assert!(live.lock().unwrap().insert(p), "block {p:#x} live twice");
                        mine.push(p);
                        if mine.len() > 300 || k.is_multiple_of(3) {
                            let q = mine.swap_remove((k as usize * 7) % mine.len());
                            live.lock().unwrap().remove(&q);
                            free(q).unwrap();
                        }
                    }
                    for q in mine {
                        live.lock().unwrap().remove(&q);
                        free(q).unwrap();
                    }
                })
            })
            .collect();
        for round in 0..40u32 {
            let (tx, rx) = std::sync::mpsc::channel();
            let ws: Vec<_> = (0..4)
                .map(|_| {
                    let tx = tx.clone();
                    std::thread::spawn(move || {
                        let v: Vec<u32> = (0..100).map(|_| alloc(h, 0, 24).unwrap()).collect();
                        for p in v {
                            free(p).unwrap();
                        }
                        tx.send(()).unwrap();
                    })
                })
                .collect();
            for _ in 0..4 {
                rx.recv().unwrap();
            }
            if round % 3 == 0 {
                std::thread::yield_now();
            }
            destroy(h, TEST_HEAP);
            for w in ws {
                w.join().unwrap();
            }
            // the handle's next heap (often the same id) hands out only blocks no one holds
            let v: Vec<u32> = (0..200).map(|_| alloc(h, 0, 24).unwrap()).collect();
            {
                let mut l = live.lock().unwrap();
                for &p in &v {
                    assert!(l.insert(p), "block {p:#x} live twice (round {round})");
                }
            }
            {
                let mut l = live.lock().unwrap();
                for &p in &v {
                    l.remove(&p);
                }
            }
            for p in v {
                free(p).unwrap();
            }
        }
        stop.store(true, Ordering::Relaxed);
        for t in bg {
            t.join().unwrap();
        }
    }
}
