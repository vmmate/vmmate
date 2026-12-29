// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! Wine-compatible subheap back-end for non-LFH allocations.
//!
//! Serves fixed heaps (`!HEAP_GROWABLE`), `HEAP_NO_SERIALIZE` heaps, debug heaps (tail/free
//! checking, parameter/full validation), medium blocks (`16 KiB < size < LARGE_MIN`), and cold
//! small classes (the first `0x11` allocations per size class before LFH activates).
//!
//! Layout matches Wine 11.0 / Windows back-end expectations:
//! - Each [`Subheap`] owns a contiguous reservation registered in [`crate::radix`] under
//!   [`SUBHEAP_MAGIC`] (distinct from `SEG_MAGIC`, so the x64 assembly leaves miss cleanly).
//! - Subheap #0 sits immediately after [`Heap`] in the heap's initial reservation; secondary
//!   subheaps start at `0x100000` and double up to `0xfd0000`.
//! - Blocks carry an 8-byte [`SubBlock`] header right before the `ALIGN`-aligned user pointer.
//! - Free blocks sit in `0x3d` (61) size-segregated doubly-linked free lists with a `u64`
//!   non-empty bitmask for O(1) lookup, coalesce bidirectionally (within committed memory), and
//!   decommit trailing free pages past a 64 KiB hysteresis margin.

use core::mem::size_of;
use core::ptr::{self, null_mut};
use core::sync::atomic::{AtomicUsize, Ordering};

use crate::heap::{self, ALIGN, FILL_FREE, Heap, LARGE_MIN, PTR};
use crate::os;
use crate::radix;
use crate::*;

/// Radix owner magic for [`Subheap`] (distinct from `SEG_MAGIC`, `SLAB_MAGIC`, `LARGE_MAGIC`).
pub(crate) const SUBHEAP_MAGIC: usize = 0x5355_4248_4d56_0004u64 as usize;

/// Region commit and subheap reservation granularity (64 KiB, matching Windows).
pub(crate) const REGION_ALIGN: usize = radix::GRAN;
/// Initial secondary subheap reservation size (1 MiB).
pub(crate) const SUB_GROW_INIT: usize = 0x10_0000;
/// Maximum secondary subheap reservation size (matching Wine/Windows `0xfd0000`).
pub(crate) const SUB_GROW_MAX: usize = 0xfd_0000;
/// Maximum single subheap reservation size (under 4 GiB, matching Wine `0xffff0000`).
const MAX_SUBHEAP_SIZE: usize = 0xffff_0000;

/// Size of the in-band block header preceding the user pointer.
pub(crate) const SUB_HDR: usize = size_of::<SubBlock>();
/// Size of a free block's header + intrusive links, rounded to `ALIGN`.
pub(crate) const FREE_ENTRY_SIZE: usize = 2 * ALIGN;
/// Minimum total block size (header + free links + trailing back-pointer, matching Wine).
pub(crate) const MIN_BLOCK_SIZE: usize = 3 * ALIGN;
/// Maximum total size of a used [`SubBlock`] (`size_lo: u16` in `ALIGN` units; matches Wine's
/// `HEAP_MAX_USED_BLOCK_SIZE`). Exceeds [`LARGE_MIN`] by `0x1000`, so absorbing a `< MIN_BLOCK_SIZE`
/// remainder on a near-`LARGE_MIN` allocation or in-place resize always fits.
pub(crate) const MAX_USED_BLOCK_SIZE: usize = u16::MAX as usize * ALIGN;

// Block kind tags (matching Wine `dlls/ntdll/heap.c:139-141`).
pub(crate) const KIND_USED: u8 = b'u';
pub(crate) const KIND_DEAD: u8 = b'D';
pub(crate) const KIND_FREE: u8 = b'F';

/// Delayed-free ring capacity for growable `HEAP_FREE_CHECKING_ENABLED` heaps
/// (matching Wine `MAX_FREE_PENDING`, `dlls/ntdll/heap.c:325`).
pub(crate) const MAX_FREE_PENDING: usize = 1024;

// Block flag bits.
pub(crate) const BF_FREE: u8 = 0x01;
pub(crate) const BF_PREV_FREE: u8 = 0x02;
pub(crate) const BF_USER_MASK: u8 = 0x78;

const PADD_FLAGS: u32 =
    HEAP_VALIDATE | HEAP_VALIDATE_ALL | HEAP_VALIDATE_PARAMS | HEAP_ADD_USER_INFO;
const CHECK_FLAGS: u32 =
    HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED | HEAP_CHECKING_ENABLED;

// Free-list bucket parameters (matching Wine's 0x3d = 61 buckets).
const LINEAR_BITS: u32 = 2;
const LINEAR_MASK: usize = (1 << LINEAR_BITS) - 1;
pub(crate) const FREE_LIST_COUNT: usize = 61;

const _: () = {
    assert!(SUB_HDR == 8);
    assert!(FREE_LIST_COUNT <= 64);
    assert!(size_of::<FreeLinks>() == 2 * PTR);
    assert!(SUB_HDR + size_of::<FreeLinks>() + PTR <= MIN_BLOCK_SIZE);
    assert!(LARGE_MIN + MIN_BLOCK_SIZE <= MAX_USED_BLOCK_SIZE);
};

/// Convert Win32 `HEAP_USER_FLAGS_MASK` (`0xf00`) to `SubBlock::flags` bits (`0x78`).
#[inline]
pub(crate) const fn block_user_flags(heap_flags: u32) -> u8 {
    ((heap_flags >> 5) as u8) & BF_USER_MASK
}

/// Convert `SubBlock::flags` bits (`0x78`) back to Win32 `HEAP_USER_FLAGS_MASK` (`0xf00`).
#[inline]
pub(crate) const fn heap_user_flags(block_flags: u8) -> u32 {
    ((block_flags & BF_USER_MASK) as u32) << 5
}

/// Compute the total block size (including header, alignment, debug tail, and user-info/validate
/// padding) matching Wine's `heap_get_block_size` (`dlls/ntdll/heap.c:1696-1714`).
/// Returns `None` on overflow.
#[inline]
pub(crate) fn block_size(flags: u32, size: usize) -> Option<usize> {
    let mut overhead = if flags & CHECK_FLAGS != 0 {
        ALIGN
    } else {
        SUB_HDR
    };
    if flags & HEAP_TAIL_CHECKING_ENABLED != 0 {
        overhead += ALIGN;
    }
    if flags & PADD_FLAGS != 0 {
        overhead += ALIGN;
    }
    let s = size.max(ALIGN);
    let total = s.checked_add(overhead)?;
    let rounded = total.checked_add(ALIGN - 1)? & !(ALIGN - 1);
    if rounded < size {
        return None;
    }
    Some(rounded.max(MIN_BLOCK_SIZE))
}

/// Offset of the first [`SubBlock`] inside subheap #0 (relative to the `Heap` base).
/// Chosen so `first_block + SUB_HDR` (the first user pointer) is `ALIGN`-aligned.
pub(crate) const FIRST_SUB_OFF: usize =
    size_of::<Heap>() + size_of::<Subheap>() + (ALIGN - SUB_HDR);

const _: () = {
    // Subheap #0 header must stay within Windows/Wine bounds (kernel32/tests/heap.c):
    // - > 0x200 + 0x80 * PTR (heap.c:455 must reject alloc_size - 0x600 on 64-bit / 0x400 on 32-bit)
    // - <= 0x400 + 0x100 * PTR - 0x20 (heap.c:446 must fit alloc_size - 0xc00 / 0x800)
    // - <= 0x1000 (heap.c:575, 963, 985, 1061 region cbData <= 0x1000)
    // - fits inside the smallest fixed heap (0x400 * PTR: 0x2000 on 64-bit, 0x1000 on 32-bit)
    assert!(FIRST_SUB_OFF > 0x200 + 0x80 * PTR);
    assert!(FIRST_SUB_OFF + MIN_BLOCK_SIZE <= 0x400 + 0x100 * PTR);
    assert!(FIRST_SUB_OFF <= 0x1000);
    assert!(FIRST_SUB_OFF + MIN_BLOCK_SIZE < 0x400 * PTR);
    assert!((FIRST_SUB_OFF + SUB_HDR).is_multiple_of(ALIGN));
};

/// Header for a contiguous subheap reservation.
///
/// `magic` sits at offset 0 (XORed with `self as usize`), matching [`crate::heap::Segment`] and
/// [`crate::heap::Large`] so `radix::lookup` dispatches all three uniformly and `vmh_x64_free`
/// misses cleanly on `Subheap` pointers.
#[repr(C, align(16))]
pub struct Subheap {
    magic: usize,
    pub(crate) heap: *mut Heap,
    /// Reservation base (`== heap` for subheap #0, `== self` for secondary subheaps).
    pub(crate) base: usize,
    /// Total reserved bytes.
    pub(crate) size: usize,
    /// Committed bytes from `base` (atomic so lock-free `locate` reads a consistent upper bound).
    committed: AtomicUsize,
    /// Next subheap in the heap's singly-linked list (newest secondary subheaps at head, or
    /// subheap #0 first — see [`Heap::subheaps`]).
    pub(crate) next: *mut Subheap,
    /// Caller-supplied backing buffer (never released on destroy).
    pub(crate) external: bool,
}

const _: () = {
    assert!(core::mem::offset_of!(Subheap, magic) == 0);
    assert!(size_of::<Subheap>() == 4 * ALIGN);
};

impl Subheap {
    /// Address of the first [`SubBlock`] in this subheap.
    #[inline]
    pub(crate) fn data(&self) -> usize {
        (self as *const Self as usize) + size_of::<Self>() + (ALIGN - SUB_HDR)
    }

    /// Header overhead before the first [`SubBlock`]: `self.data() - self.base`.
    #[inline]
    pub(crate) fn overhead(&self) -> usize {
        self.data() - self.base
    }

    /// Committed byte count from `self.base`.
    #[inline]
    pub(crate) fn committed(&self) -> usize {
        self.committed.load(Ordering::Acquire)
    }

    /// End of the committed region (`self.base + self.committed()`).
    #[inline]
    pub(crate) fn commit_end(&self) -> usize {
        self.base + self.committed()
    }

    /// End of the reserved region (`self.base + self.size`).
    #[inline]
    pub(crate) fn reserved_end(&self) -> usize {
        self.base + self.size
    }

    /// Maximum aligned byte span available for blocks starting at `self.data()`.
    #[inline]
    pub(crate) fn usable_reserved(&self) -> usize {
        (self.reserved_end().saturating_sub(self.data())) & !(ALIGN - 1)
    }

    /// Check that `self.magic` matches `SUBHEAP_MAGIC ^ self_addr`.
    #[inline]
    pub(crate) fn valid_magic(&self) -> bool {
        self.magic == SUBHEAP_MAGIC ^ (self as *const Self as usize)
    }

    /// Initialize a [`Subheap`] header in committed memory at `at` and write its initial single
    /// free block spanning `usable_reserved()`. Does NOT link it into `heap.subheaps` or insert
    /// the free block into `free_lists`.
    ///
    /// # Safety
    /// `[base, base + committed)` is committed memory owned by the heap, `at >= base`, and
    /// `at + size_of::<Subheap>() + (ALIGN - SUB_HDR) + MIN_BLOCK_SIZE <= base + committed`.
    pub(crate) unsafe fn init(
        at: usize,
        base: usize,
        size: usize,
        committed: usize,
        heap: *mut Heap,
        flags: u32,
        external: bool,
    ) -> Option<*mut Subheap> {
        let data = at + size_of::<Subheap>() + (ALIGN - SUB_HDR);
        if data + MIN_BLOCK_SIZE > base.checked_add(committed)? || committed > size {
            return None;
        }
        let sub = at as *mut Subheap;
        // SAFETY: caller guarantees committed writable memory at `at`.
        unsafe {
            ptr::write(
                sub,
                Subheap {
                    magic: SUBHEAP_MAGIC ^ at,
                    heap,
                    base,
                    size,
                    committed: AtomicUsize::new(committed),
                    next: null_mut(),
                    external,
                },
            );
            let sub_ref = &*sub;
            let init_bytes = sub_ref.usable_reserved();
            if init_bytes < MIN_BLOCK_SIZE {
                return None;
            }
            let first = data as *mut SubBlock;
            init_free_block(sub_ref, first, init_bytes, flags);
        }
        Some(sub)
    }
}

/// 8-byte in-band header preceding every subheap block's user data (or [`FreeLinks`]).
#[repr(C, align(8))]
pub struct SubBlock {
    /// Block size in multiples of `ALIGN` (low 16 bits for free blocks; full size for used blocks).
    size_lo: u16,
    /// Used block: unused bytes (`block_bytes - SUB_HDR - user_size`).
    /// Free block: high 16 bits of `block_bytes / ALIGN`.
    tail_or_hi: u16,
    /// Granule distance `(align_down(self, REGION_ALIGN) - subheap.base) / REGION_ALIGN`.
    base_off: u16,
    /// `KIND_USED` or `KIND_FREE`.
    kind: u8,
    /// `BF_*` flags (free, prev_free, user flags).
    flags: u8,
}

#[repr(C)]
struct FreeLinks {
    prev: *mut SubBlock,
    next: *mut SubBlock,
}

impl SubBlock {
    #[inline]
    pub(crate) fn addr(&self) -> usize {
        self as *const Self as usize
    }

    #[inline]
    pub(crate) fn user_ptr(&self) -> usize {
        self.addr() + SUB_HDR
    }

    #[inline]
    pub(crate) fn is_free(&self) -> bool {
        self.flags & BF_FREE != 0
    }

    #[inline]
    pub(crate) fn prev_free(&self) -> bool {
        self.flags & BF_PREV_FREE != 0
    }

    /// Total block size in bytes (including the 8-byte header).
    #[inline]
    pub(crate) fn block_bytes(&self) -> usize {
        let mut units = self.size_lo as usize;
        if self.is_free() {
            units |= (self.tail_or_hi as usize) << 16;
        }
        units * ALIGN
    }

    /// Requested user size of a used block.
    #[inline]
    pub(crate) fn user_size(&self) -> usize {
        self.block_bytes()
            .saturating_sub(SUB_HDR + self.tail_or_hi as usize)
    }

    /// Overhead of a used block (`SUB_HDR + tail_size`) or free block (`SUB_HDR + size_of::<FreeLinks>()`).
    #[inline]
    pub(crate) fn overhead(&self) -> usize {
        if self.is_free() {
            SUB_HDR + size_of::<FreeLinks>()
        } else {
            SUB_HDR + self.tail_or_hi as usize
        }
    }

    #[inline]
    pub(crate) fn user_flags(&self) -> u32 {
        heap_user_flags(self.flags)
    }

    #[inline]
    fn set_base_off(&mut self, sub_base: usize) {
        let gran = self.addr() & !(REGION_ALIGN - 1);
        self.base_off = ((gran - sub_base) / REGION_ALIGN) as u16;
    }

    #[inline]
    fn expected_base_off(blk_addr: usize, sub_base: usize) -> Option<u16> {
        let gran = blk_addr & !(REGION_ALIGN - 1);
        let diff = gran.checked_sub(sub_base)?;
        u16::try_from(diff / REGION_ALIGN).ok()
    }

    #[inline]
    fn set_free_size(&mut self, bytes: usize) {
        let units = bytes / ALIGN;
        self.size_lo = units as u16;
        self.tail_or_hi = (units >> 16) as u16;
    }

    #[inline]
    fn set_used_size(&mut self, bytes: usize, user_size: usize) {
        debug_assert!(bytes <= MAX_USED_BLOCK_SIZE);
        debug_assert!(bytes - SUB_HDR - user_size <= u16::MAX as usize);
        let units = bytes / ALIGN;
        self.size_lo = units as u16;
        self.tail_or_hi = (bytes - SUB_HDR - user_size) as u16;
    }

    #[inline]
    pub(crate) fn set_user_flags(&mut self, uf: u32) {
        self.flags = (self.flags & !BF_USER_MASK) | block_user_flags(uf);
    }

    #[inline]
    fn links_mut(&mut self) -> *mut FreeLinks {
        (self.addr() + SUB_HDR) as *mut FreeLinks
    }

    #[inline]
    fn links(&self) -> *const FreeLinks {
        (self.addr() + SUB_HDR) as *const FreeLinks
    }

    /// Address of the `user_value` slot (`user_ptr + user_size + tail + PTR`) for a used block
    /// with `HEAP_ADD_USER_INFO`, matching Wine (`dlls/ntdll/heap.c:2694`) and
    /// `kernel32/tests/heap.c:3168`.
    #[inline]
    pub(crate) fn uv_slot(&self, tail: usize) -> usize {
        self.user_ptr() + self.user_size() + tail + PTR
    }

    /// Read the user value of a used block with `HEAP_ADD_USER_INFO`.
    #[inline]
    pub(crate) fn user_value(&self, tail: usize) -> usize {
        let at = self.uv_slot(tail);
        if at + PTR > self.addr() + self.block_bytes() {
            return 0;
        }
        // SAFETY: bounds checked above against the block's own committed extent.
        unsafe { (at as *const usize).read_unaligned() }
    }

    /// Write the user value of a used block with `HEAP_ADD_USER_INFO`.
    #[inline]
    pub(crate) fn set_user_value(&self, tail: usize, v: usize) {
        let at = self.uv_slot(tail);
        if at + PTR > self.addr() + self.block_bytes() {
            return;
        }
        // SAFETY: bounds checked above against the block's own committed extent.
        unsafe { (at as *mut usize).write_unaligned(v) };
    }

    /// Zero the `ALIGN`-byte user-info padding slot at `user_ptr + user_size + tail`, and
    /// optionally write `uv` at `+PTR`.
    #[inline]
    pub(crate) fn init_user_info(&self, tail: usize, uv: usize) {
        let base = self.user_ptr() + self.user_size() + tail;
        if base + ALIGN > self.addr() + self.block_bytes() {
            return;
        }
        // SAFETY: bounds checked above against the block's own committed extent.
        unsafe {
            ptr::write_bytes(base as *mut u8, 0, ALIGN);
            if uv != 0 {
                ((base + PTR) as *mut usize).write_unaligned(uv);
            }
        }
    }
}

/// Next block in `sub` after `blk`, ONLY if its header lies before `commit_end - SUB_HDR`
/// (matching Wine's `last_block = commit_end - sizeof(struct block)`, skipping the trailing
/// `ALIGN - SUB_HDR` alignment pad at the end of a subheap).
#[inline]
pub(crate) fn next_block(sub: &Subheap, blk: &SubBlock) -> Option<*mut SubBlock> {
    let cur = blk.addr();
    let bs = blk.block_bytes();
    if bs < MIN_BLOCK_SIZE || !bs.is_multiple_of(ALIGN) {
        return None;
    }
    let next = cur.checked_add(bs)?;
    let last = sub.commit_end().saturating_sub(SUB_HDR);
    if next < sub.data() || next.checked_add(SUB_HDR)? > last {
        return None;
    }
    Some(next as *mut SubBlock)
}

/// Safe checked read of a `SubBlock` at `addr` within `sub`'s committed range.
#[inline]
pub(crate) fn block_at(sub: &Subheap, addr: usize) -> Option<&'static SubBlock> {
    let last = sub.commit_end().saturating_sub(SUB_HDR);
    if addr < sub.data()
        || !addr.is_multiple_of(SUB_HDR)
        || !(addr + SUB_HDR).is_multiple_of(ALIGN)
        || addr.checked_add(SUB_HDR)? > last
    {
        return None;
    }
    // SAFETY: `addr..addr + SUB_HDR` is aligned and inside `sub`'s committed range.
    Some(unsafe { &*(addr as *const SubBlock) })
}

// ---------------------------------------------------------------- free lists

#[repr(C)]
#[derive(Copy, Clone)]
struct FreeHead {
    head: *mut SubBlock,
    tail: *mut SubBlock,
}

/// 61 size-segregated doubly-linked free lists with a 64-bit non-empty mask for O(1) lookup.
#[repr(C)]
pub(crate) struct FreeLists {
    heads: [FreeHead; FREE_LIST_COUNT],
    nonempty: u64,
}

impl FreeLists {
    pub(crate) const fn new() -> Self {
        Self {
            heads: [FreeHead {
                head: null_mut(),
                tail: null_mut(),
            }; FREE_LIST_COUNT],
            nonempty: 0,
        }
    }

    /// Bucket index for `bytes` (matches Wine's `get_free_list_index`).
    #[inline]
    fn bucket(bytes: usize) -> usize {
        let units = bytes / ALIGN;
        if units < (1 << LINEAR_BITS) {
            return units;
        }
        let bit = (usize::BITS - 1 - units.leading_zeros()) as usize;
        let log = bit - LINEAR_BITS as usize + 1;
        let linear = (units >> (bit - LINEAR_BITS as usize)) & LINEAR_MASK;
        let idx = (log << LINEAR_BITS) + linear;
        idx.min(FREE_LIST_COUNT - 1)
    }

    /// Insert `blk` into its size bucket (at front if interior free block, at back if trailing).
    ///
    /// # Safety
    /// Heap lock held; `blk` is a committed free block not currently linked.
    unsafe fn insert(&mut self, blk: *mut SubBlock, at_back: bool) {
        // SAFETY: `blk` is valid and committed.
        let b = Self::bucket(unsafe { (*blk).block_bytes() });
        let h = &mut self.heads[b];
        // SAFETY: `FreeLinks` lies inside `blk` (committed).
        let links = unsafe { &mut *(*blk).links_mut() };
        if h.head.is_null() {
            links.prev = null_mut();
            links.next = null_mut();
            h.head = blk;
            h.tail = blk;
            self.nonempty |= 1u64 << b;
        } else if at_back {
            links.prev = h.tail;
            links.next = null_mut();
            // SAFETY: `h.tail` is a live free block in this list.
            unsafe { (*(*h.tail).links_mut()).next = blk };
            h.tail = blk;
        } else {
            links.prev = null_mut();
            links.next = h.head;
            // SAFETY: `h.head` is a live free block in this list.
            unsafe { (*(*h.head).links_mut()).prev = blk };
            h.head = blk;
        }
    }

    /// Unlink `blk` from its size bucket.
    ///
    /// # Safety
    /// Heap lock held; `blk` is currently linked in its size bucket.
    unsafe fn remove(&mut self, blk: *mut SubBlock) {
        // SAFETY: `blk` is valid and committed.
        let b = Self::bucket(unsafe { (*blk).block_bytes() });
        let h = &mut self.heads[b];
        // SAFETY: `FreeLinks` lies inside `blk`.
        let links = unsafe { &*(*blk).links() };
        let prev = links.prev;
        let next = links.next;
        if !prev.is_null() {
            // SAFETY: `prev` is a live linked free block.
            unsafe { (*(*prev).links_mut()).next = next };
        } else {
            h.head = next;
        }
        if !next.is_null() {
            // SAFETY: `next` is a live linked free block.
            unsafe { (*(*next).links_mut()).prev = prev };
        } else {
            h.tail = prev;
        }
        if h.head.is_null() {
            self.nonempty &= !(1u64 << b);
        }
        // SAFETY: clear stale link pointers.
        unsafe {
            let m = &mut *(*blk).links_mut();
            m.prev = null_mut();
            m.next = null_mut();
        }
    }

    /// Find a free block of at least `need` bytes (without unlinking it).
    ///
    /// # Safety
    /// Heap lock held; all linked free blocks are committed.
    unsafe fn find(&self, need: usize) -> Option<*mut SubBlock> {
        let b = Self::bucket(need);
        if (self.nonempty >> b) & 1 != 0 {
            let mut cur = self.heads[b].head;
            while !cur.is_null() {
                // SAFETY: `cur` is a committed linked free block.
                if unsafe { (*cur).block_bytes() } >= need {
                    return Some(cur);
                }
                // SAFETY: as above.
                cur = unsafe { (*(*cur).links()).next };
            }
        }
        if b + 1 >= FREE_LIST_COUNT {
            return None;
        }
        let mask = self.nonempty & (!0u64 << (b + 1));
        if mask == 0 {
            return None;
        }
        let b2 = mask.trailing_zeros() as usize;
        let head = self.heads[b2].head;
        (!head.is_null()).then_some(head)
    }
}

// ---------------------------------------------------------------- commit / decommit

#[inline]
pub(crate) fn round_up_checked(x: usize, a: usize) -> Option<usize> {
    debug_assert!(a.is_power_of_two());
    Some(x.checked_add(a - 1)? & !(a - 1))
}

#[inline]
fn commit_gran(page_size: usize) -> usize {
    page_size.max(REGION_ALIGN)
}

/// Ensure `[blk, blk + need + FREE_ENTRY_SIZE)` is committed in `sub` (clamped to `sub.size`).
/// Heap lock held.
fn subheap_commit(heap: &Heap, sub: &Subheap, blk_addr: usize, need: usize) -> bool {
    let Some(os) = os::get() else { return false };
    let gran = commit_gran(os.page_size);
    if blk_addr
        .checked_add(need)
        .is_none_or(|end| end > sub.reserved_end())
    {
        return false;
    }
    let want_addr = blk_addr
        .saturating_add(need)
        .saturating_add(FREE_ENTRY_SIZE);
    let want_off = want_addr.saturating_sub(sub.base).min(sub.size);
    let Some(new_commit) = round_up_checked(want_off, gran).map(|c| c.min(sub.size)) else {
        return false;
    };
    let cur_commit = sub.committed();
    if new_commit <= cur_commit {
        return true;
    }
    let delta = new_commit - cur_commit;
    // SAFETY: `[sub.base + cur_commit, sub.base + new_commit)` lies inside our reservation.
    if unsafe { (os.commit)((sub.base + cur_commit) as *mut u8, delta, heap.exec()) } == 0 {
        return false;
    }
    sub.committed.store(new_commit, Ordering::Release);
    true
}

/// Decommit committed memory in `sub` above `keep_addr` (rounded up to `commit_gran`, never
/// lowering subheap #0 below `heap.min_commit`). Heap lock held.
fn subheap_decommit(heap: &Heap, sub: &Subheap, keep_addr: usize) {
    let Some(os) = os::get() else { return };
    let gran = commit_gran(os.page_size);
    let Some(mut keep_off) = round_up_checked(keep_addr.saturating_sub(sub.base), gran) else {
        return;
    };
    if sub.base == heap.ptr() as usize {
        keep_off = keep_off.max(heap.min_commit);
    } else {
        keep_off = keep_off.max(gran);
    }
    let cur_commit = sub.committed();
    if keep_off >= cur_commit {
        return;
    }
    // Lower `committed` BEFORE decommitting so no reader can observe the higher bound after the
    // pages stop being committed.
    sub.committed.store(keep_off, Ordering::Release);
    // SAFETY: `committed` was lowered first; no live block or free header lies at or past `sub.base + keep_off`.
    unsafe { (os.decommit)((sub.base + keep_off) as *mut u8, cur_commit - keep_off) };
}

// ---------------------------------------------------------------- block primitives

#[inline]
fn fill_free(start: usize, end: usize, flags: u32) {
    if flags & HEAP_FREE_CHECKING_ENABLED == 0 || end <= start {
        return;
    }
    let n = (end - start) / 4;
    let mut p = start as *mut u32;
    for _ in 0..n {
        // SAFETY: `[start, end)` is committed free-block payload.
        unsafe {
            p.write_unaligned(FILL_FREE);
            p = p.add(1);
        }
    }
}

/// Initialize a free block header at `blk` of size `bytes`, filling committed payload if
/// `HEAP_FREE_CHECKING_ENABLED`. Never writes past `sub.commit_end()`.
///
/// # Safety
/// `[blk, blk + SUB_HDR + size_of::<FreeLinks>())` is committed inside `sub`.
unsafe fn init_free_block(sub: &Subheap, blk: *mut SubBlock, bytes: usize, flags: u32) {
    // SAFETY: header is inside committed memory.
    let b = unsafe { &mut *blk };
    b.kind = KIND_FREE;
    b.flags = BF_FREE;
    b.set_base_off(sub.base);
    b.set_free_size(bytes);
    let payload_start = b.addr() + SUB_HDR + size_of::<FreeLinks>();
    let payload_end = b.addr().saturating_add(bytes).min(sub.commit_end());
    fill_free(payload_start, payload_end, flags);
}

/// Link a freshly initialized free block into `heap.free_lists` and update the following block's
/// `BF_PREV_FREE` flag + trailing back-pointer (if a committed next block exists).
///
/// # Safety
/// Heap lock held; `blk` is initialized via [`init_free_block`] and not yet linked.
pub(crate) unsafe fn insert_free_block(heap: &Heap, sub: &Subheap, blk: *mut SubBlock) {
    // SAFETY: `blk` is valid and committed.
    let next = next_block(sub, unsafe { &*blk });
    if let Some(n) = next {
        // SAFETY: `n` is a committed block after `blk`, so `(n - PTR)..n` lies inside `blk`'s
        // committed payload (at least `MIN_BLOCK_SIZE >= SUB_HDR + FreeLinks + PTR`).
        unsafe {
            (*n).flags |= BF_PREV_FREE;
            *((n as *mut *mut SubBlock).sub(1)) = blk;
        }
    }
    // SAFETY: heap lock held.
    unsafe { (*heap.free_lists.get()).insert(blk, next.is_none()) };
}

/// Create a new secondary subheap for `heap` able to hold a block of `need` bytes. Heap lock held.
fn create_subheap(heap: &Heap, flags: u32, need: usize) -> Option<&'static Subheap> {
    if heap.flags & HEAP_GROWABLE == 0 {
        return None;
    }
    let os = os::get()?;
    let gran = commit_gran(os.page_size);
    let hdr_and_min = size_of::<Subheap>() + (ALIGN - SUB_HDR);
    let min_total = hdr_and_min
        .checked_add(need)?
        .checked_add(FREE_ENTRY_SIZE)?;
    if min_total > MAX_SUBHEAP_SIZE {
        return None;
    }
    let commit_size = round_up_checked(min_total.max(gran), gran)?;
    if commit_size > MAX_SUBHEAP_SIZE {
        return None;
    }

    // SAFETY: heap lock held.
    let sub_grow = unsafe { &mut *heap.sub_grow.get() };
    let mut try_grow = *sub_grow;
    let (base, total_size, committed) = loop {
        let total = round_up_checked(try_grow.max(commit_size), gran)?.min(MAX_SUBHEAP_SIZE);
        let commit = commit_size.min(total);
        // SAFETY: plain OS calls.
        let p = unsafe { (os.reserve)(total, heap.exec()) } as usize;
        if p != 0 {
            // SAFETY: reservation succeeded.
            if unsafe { (os.commit)(p as *mut u8, commit, heap.exec()) } != 0 {
                *sub_grow = (try_grow.saturating_mul(2)).min(SUB_GROW_MAX);
                break (p, total, commit);
            }
            // SAFETY: commit failed; release reservation.
            unsafe { (os.release)(p as *mut u8, total) };
        }
        // Shrink grow size on address-space pressure (matches Wine dlls/ntdll/heap.c:1146-1151).
        if try_grow <= min_total || try_grow <= 4 * 1024 * 1024 {
            return None;
        }
        try_grow /= 2;
        *sub_grow = try_grow;
    };

    // SAFETY: `[base, base + committed)` is committed and ours alone.
    let sub = unsafe { Subheap::init(base, base, total_size, committed, heap.ptr(), flags, false) };
    let Some(sub) = sub else {
        // SAFETY: init failed; release reservation.
        unsafe { (os.release)(base as *mut u8, total_size) };
        return None;
    };
    if !radix::set(base, total_size, sub as usize) {
        // SAFETY: radix registration failed; release reservation.
        unsafe { (os.release)(base as *mut u8, total_size) };
        return None;
    }
    // Append to `heap.subheaps` (keeps subheap #0 at index 0 for HeapWalk region order).
    // SAFETY: heap lock held; `sub` is valid and live.
    unsafe {
        let mut tail = heap.subheaps.get();
        while !(*tail).is_null() {
            tail = &raw mut (**tail).next;
        }
        *tail = sub;
        Some(&*sub)
    }
}

/// Look up the [`Subheap`] owning `blk_addr` via the radix map.
#[inline]
pub(crate) fn subheap_of(addr: usize) -> Option<&'static Subheap> {
    let owner = radix::lookup(addr);
    if owner == 0 {
        return None;
    }
    // SAFETY: radix owners start with a magic word; we check `SUBHEAP_MAGIC` before reading more.
    unsafe {
        if *(owner as *const usize) != SUBHEAP_MAGIC ^ owner {
            return None;
        }
        Some(&*(owner as *const Subheap))
    }
}

// ---------------------------------------------------------------- public operations

/// Allocate a block of `block_bytes` (computed by [`block_size`]) for `user_size` from `heap`'s
/// subheaps. Returns the user pointer (does NOT run `init_block`, caller initializes data & tail).
/// Heap lock held (when serialized).
pub(crate) fn alloc(
    heap: &Heap,
    f: u32,
    block_bytes: usize,
    user_size: usize,
) -> Result<usize, u32> {
    debug_assert!((MIN_BLOCK_SIZE..LARGE_MIN).contains(&block_bytes));
    let tail = heap.tail();

    // SAFETY: heap lock held.
    let found = unsafe { (*heap.free_lists.get()).find(block_bytes) };
    let (sub, blk) = if let Some(blk) = found {
        let sub = subheap_of(blk as usize).ok_or(STATUS_NO_MEMORY)?;
        if !subheap_commit(heap, sub, blk as usize, block_bytes) {
            return Err(STATUS_NO_MEMORY);
        }
        // SAFETY: heap lock held; `blk` is linked in `free_lists`.
        unsafe { (*heap.free_lists.get()).remove(blk) };
        (sub, blk)
    } else {
        let sub = create_subheap(heap, f, block_bytes).ok_or(STATUS_NO_MEMORY)?;
        (sub, sub.data() as *mut SubBlock)
    };

    // SAFETY: `blk` is committed inside `sub` and unlinked from `free_lists`.
    unsafe {
        let old_bytes = (*blk).block_bytes();
        let rem = old_bytes.saturating_sub(block_bytes);
        let used_bytes = if rem >= MIN_BLOCK_SIZE {
            let split = (blk as usize + block_bytes) as *mut SubBlock;
            init_free_block(sub, split, rem, f);
            insert_free_block(heap, sub, split);
            block_bytes
        } else {
            if let Some(next) = next_block(sub, &*blk) {
                (*next).flags &= !BF_PREV_FREE;
            }
            old_bytes
        };

        let b = &mut *blk;
        b.kind = KIND_USED;
        b.flags = block_user_flags(f);
        b.set_base_off(sub.base);
        b.set_used_size(used_bytes, user_size);

        if f & HEAP_ADD_USER_INFO != 0 {
            b.init_user_info(tail, 0);
        }
        Ok(b.user_ptr())
    }
}

/// Validate a committed free block header inside `sub` before coalescing with it.
///
/// A legitimate free block either ends within `sub.commit_end()` (interior free block, or any
/// block in a fixed/fully-committed subheap) or spans to the exact aligned end of `sub`'s
/// reservation (`sub.data() + sub.usable_reserved()`, the trailing free block of a growable
/// subheap). Any header failing these checks is treated as corrupted and must not be merged.
#[inline]
fn valid_free_block(sub: &Subheap, blk: &SubBlock) -> Option<usize> {
    let addr = blk.addr();
    if blk.kind != KIND_FREE || blk.flags != BF_FREE {
        return None;
    }
    if Some(blk.base_off) != SubBlock::expected_base_off(addr, sub.base) {
        return None;
    }
    let bs = blk.block_bytes();
    if bs < MIN_BLOCK_SIZE || !bs.is_multiple_of(ALIGN) {
        return None;
    }
    let end = addr.checked_add(bs)?;
    let usable_end = sub.data().checked_add(sub.usable_reserved())?;
    if end > usable_end {
        return None;
    }
    if end > sub.commit_end() && end != usable_end {
        return None;
    }
    Some(bs)
}

/// Check that every 4-byte word of a `KIND_DEAD` block's payload (`SUB_HDR..bs`) still holds
/// `FILL_FREE` (`0xfeeefeee`), detecting use-after-free writes (Wine `check_block_free`).
///
/// # Safety
/// `[blk_addr + SUB_HDR, blk_addr + bs)` is committed memory inside a live subheap.
unsafe fn dead_fill_ok(blk_addr: usize, bs: usize) -> bool {
    let mut p = blk_addr + SUB_HDR;
    let end = blk_addr + bs;
    while p + 4 <= end {
        // SAFETY: caller guarantees `[blk_addr + SUB_HDR, blk_addr + bs)` is committed.
        if unsafe { (p as *const u32).read_unaligned() } != FILL_FREE {
            return false;
        }
        p += 4;
    }
    true
}

/// Immediately free and coalesce a committed block (`KIND_USED` or evicted `KIND_DEAD`) in `sub`,
/// inserting the resulting free block into `heap.free_lists` and decommitting trailing free pages
/// past the hysteresis margin.
///
/// # Safety
/// Heap lock held (or heap is being destroyed with no concurrent users); `blk` is a committed
/// non-free block inside `sub`.
unsafe fn free_block_now(heap: &Heap, sub: &Subheap, f: u32, mut blk: *mut SubBlock) {
    // SAFETY: caller guarantees heap lock is held and `blk` is committed inside `sub`.
    unsafe {
        let mut bytes = (*blk).block_bytes();
        let prev_free = (*blk).prev_free();
        let mut next = next_block(sub, &*blk);

        // Invalidate the freed block's own header before coalescing into `prev`, so a double free
        // of `user_ptr` cannot see a stale `KIND_USED` header inside the coalesced free block.
        (*blk).kind = 0;
        (*blk).flags = BF_FREE;

        // Coalesce with following committed free block only if its header is valid and in bounds.
        // On corruption, skip the merge (matching the backward-coalesce path below) rather than
        // unlinking from a bogus free-list bucket or extending `blk` past the subheap bounds.
        if let Some(n) = next
            && let Some(n_bs) = valid_free_block(sub, &*n)
            && let Some(merged) = bytes.checked_add(n_bs)
        {
            (*heap.free_lists.get()).remove(n);
            bytes = merged;
            next = next_block(sub, &*n);
        }

        // Coalesce with preceding committed free block.
        if prev_free {
            let prev_ptr_addr = blk as usize - PTR;
            if prev_ptr_addr >= sub.data() {
                let prev = *(prev_ptr_addr as *const *mut SubBlock);
                if let Some(p_ref) = block_at(sub, prev as usize)
                    && let Some(p_bs) = valid_free_block(sub, p_ref)
                    && (prev as usize).checked_add(p_bs) == Some(blk as usize)
                    && let Some(merged) = bytes.checked_add(p_bs)
                {
                    (*heap.free_lists.get()).remove(prev);
                    bytes = merged;
                    blk = prev;
                }
            }
        }

        init_free_block(sub, blk, bytes, f);
        insert_free_block(heap, sub, blk);

        // Decommit trailing free pages (keep a REGION_ALIGN hysteresis margin, matching Wine).
        // Empty secondary subheaps stay reserved & decommitted until compact/destroy so stale
        // pointers hit valid free headers instead of unmapped memory and subsequent allocations
        // reuse the reservation.
        if next.is_none() {
            let keep = (blk as usize)
                .saturating_add(FREE_ENTRY_SIZE)
                .saturating_add(REGION_ALIGN);
            subheap_decommit(heap, sub, keep);
        }
    }
}

/// Release a previously quarantined `KIND_DEAD` block (either evicted from `pending_free` or
/// drained during `heap::destroy`). Defensively re-validates ownership and header before coalescing.
///
/// # Safety
/// Heap lock held (or heap is being destroyed with no concurrent users).
pub(crate) unsafe fn free_dead_block(heap: &Heap, f: u32, blk: *mut SubBlock) {
    let addr = blk as usize;
    let Some(sub) = subheap_of(addr) else { return };
    if sub.heap != heap.ptr() {
        return;
    }
    let Some(b_ref) = block_at(sub, addr) else {
        return;
    };
    if b_ref.kind != KIND_DEAD || b_ref.is_free() {
        return;
    }
    if Some(b_ref.base_off) != SubBlock::expected_base_off(addr, sub.base) {
        return;
    }
    let bs = b_ref.block_bytes();
    if bs < MIN_BLOCK_SIZE
        || !bs.is_multiple_of(ALIGN)
        || addr.checked_add(bs).is_none_or(|e| e > sub.commit_end())
    {
        return;
    }
    // SAFETY: caller holds heap lock (or destroys heap); `blk` was verified committed `KIND_DEAD`.
    unsafe { free_block_now(heap, sub, f, blk) };
}

/// Free a used [`SubBlock`] at `user_ptr`. Revalidates under the lock; when `heap.pending_free`
/// is active (growable + `HEAP_FREE_CHECKING_ENABLED`, Wine `heap_delay_free` at
/// `dlls/ntdll/heap.c:894-912`), marks the block `KIND_DEAD`, fills its payload with `0xfeeefeee`,
/// and pushes it into the ring buffer, only coalescing the evicted slot. Heap lock held (when
/// serialized).
pub(crate) fn free(heap: &Heap, f: u32, user_ptr: usize) -> u32 {
    let Some((sub, blk)) = locate(heap, user_ptr) else {
        return STATUS_INVALID_PARAMETER;
    };
    // SAFETY: heap lock held; `blk` validated as a live used block in `sub`.
    unsafe {
        let pending = *heap.pending_free.get();
        if !pending.is_null() {
            let bs = (*blk).block_bytes();
            (*blk).kind = KIND_DEAD;
            fill_free(
                blk as usize + SUB_HDR,
                blk as usize + bs,
                f | HEAP_FREE_CHECKING_ENABLED,
            );
            let pos = *heap.pending_pos.get() % MAX_FREE_PENDING;
            let evicted = *pending.add(pos);
            *pending.add(pos) = blk;
            *heap.pending_pos.get() = (pos + 1) % MAX_FREE_PENDING;
            if !evicted.is_null() {
                free_dead_block(heap, f, evicted);
            }
            return STATUS_SUCCESS;
        }
        free_block_now(heap, sub, f, blk);
    }
    STATUS_SUCCESS
}

/// Resize a used [`SubBlock`] in place if possible (growing into a following committed/committable
/// free block, or shrinking and splitting off the tail). Caller must still run `init_block` and
/// restore `user_value` on `true`. Heap lock held (when serialized).
pub(crate) fn resize_in_place(
    heap: &Heap,
    sub: &Subheap,
    blk_mut: *mut SubBlock,
    f: u32,
    new_bytes: usize,
    new_size: usize,
    new_uf: u32,
) -> bool {
    if !(MIN_BLOCK_SIZE..LARGE_MIN).contains(&new_bytes) {
        return false;
    }
    // SAFETY: heap lock held; `blk_mut` is a live used block in `sub`.
    unsafe {
        if (*blk_mut).kind != KIND_USED || (*blk_mut).is_free() {
            return false;
        }
        let old_bytes = (*blk_mut).block_bytes();
        let next = next_block(sub, &*blk_mut);
        let next_free = next.and_then(|n| valid_free_block(sub, &*n).map(|bs| (n, bs)));

        if new_bytes > old_bytes {
            let Some((_, n_bs)) = next_free else {
                return false;
            };
            if old_bytes.checked_add(n_bs).is_none_or(|a| a < new_bytes) {
                return false;
            }
            if !subheap_commit(heap, sub, blk_mut as usize, new_bytes) {
                return false;
            }
        }

        let mut avail = old_bytes;
        if let Some((n, n_bs)) = next_free
            && let Some(merged) = avail.checked_add(n_bs)
        {
            (*heap.free_lists.get()).remove(n);
            avail = merged;
        }

        let prev_free_bit = (*blk_mut).flags & BF_PREV_FREE;
        let rem = avail.saturating_sub(new_bytes);
        let final_bytes = if rem >= MIN_BLOCK_SIZE {
            let split = (blk_mut as usize + new_bytes) as *mut SubBlock;
            init_free_block(sub, split, rem, f);
            insert_free_block(heap, sub, split);
            new_bytes
        } else {
            // Clear BF_PREV_FREE on any following committed block since we absorbed the gap.
            (*blk_mut).size_lo = (avail / ALIGN) as u16;
            if let Some(after) = next_block(sub, &*blk_mut) {
                (*after).flags &= !BF_PREV_FREE;
            }
            avail
        };

        let b = &mut *blk_mut;
        b.kind = KIND_USED;
        b.flags = prev_free_bit | block_user_flags(new_uf);
        b.set_used_size(final_bytes, new_size);
    }
    true
}

/// Locate a live used [`SubBlock`] of `heap` at `user_ptr`, validating every read against `sub`'s
/// committed range before dereference.
pub(crate) fn locate(heap: &Heap, user_ptr: usize) -> Option<(&'static Subheap, *mut SubBlock)> {
    if user_ptr == 0 || !user_ptr.is_multiple_of(ALIGN) {
        return None;
    }
    let sub = subheap_of(user_ptr)?;
    if sub.heap != heap.ptr() {
        return None;
    }
    let blk_addr = user_ptr.checked_sub(SUB_HDR)?;
    let blk = block_at(sub, blk_addr)?;
    if blk.kind != KIND_USED || blk.is_free() {
        return None;
    }
    if blk.flags & !(BF_PREV_FREE | BF_USER_MASK) != 0 {
        return None;
    }
    if Some(blk.base_off) != SubBlock::expected_base_off(blk_addr, sub.base) {
        return None;
    }
    let bs = blk.block_bytes();
    let commit_end = sub.commit_end();
    if !(MIN_BLOCK_SIZE..=MAX_USED_BLOCK_SIZE).contains(&bs)
        || !bs.is_multiple_of(ALIGN)
        || blk_addr.checked_add(bs)? > commit_end
    {
        return None;
    }
    if (blk.tail_or_hi as usize) > bs - SUB_HDR {
        return None;
    }
    Some((sub, blk_addr as *mut SubBlock))
}

/// Validate a caller-supplied subheap block address during `RtlWalkHeap` (`walk::walk`),
/// rejecting interior payload addresses and malformed headers with `None`.
pub(crate) fn walk_block_at(
    sub: &Subheap,
    blk_addr: usize,
    busy: bool,
) -> Option<&'static SubBlock> {
    let blk = block_at(sub, blk_addr)?;
    if Some(blk.base_off) != SubBlock::expected_base_off(blk_addr, sub.base) {
        return None;
    }
    let bs = blk.block_bytes();
    if bs < MIN_BLOCK_SIZE || !bs.is_multiple_of(ALIGN) {
        return None;
    }
    if busy {
        if (blk.kind != KIND_USED && blk.kind != KIND_DEAD) || blk.is_free() {
            return None;
        }
        if blk.flags & !(BF_PREV_FREE | BF_USER_MASK) != 0 {
            return None;
        }
        if bs > MAX_USED_BLOCK_SIZE || blk_addr.checked_add(bs)? > sub.commit_end() {
            return None;
        }
        if (blk.tail_or_hi as usize) > bs - SUB_HDR {
            return None;
        }
    } else {
        if blk.kind != KIND_FREE || blk.flags != BF_FREE {
            return None;
        }
        if blk_addr.checked_add(bs)? > sub.reserved_end() {
            return None;
        }
    }
    Some(blk)
}

/// O(1) validation of a single subheap block pointer (matching Wine's `heap_validate_ptr` /
/// `validate_used_block`): validates own header, immediate committed neighbours, and debug tail
/// bytes. Full chain verification stays in [`validate_all`]. Heap lock held (when serialized).
pub(crate) fn validate_ptr(heap: &Heap, user_ptr: usize) -> bool {
    let Some((sub, blk_ptr)) = locate(heap, user_ptr) else {
        return false;
    };
    // SAFETY: `locate` verified `blk_ptr` is a committed `KIND_USED` block in `sub`.
    let blk = unsafe { &*blk_ptr };
    let blk_addr = blk_ptr as usize;
    if blk.prev_free() {
        let Some(prev_ptr_addr) = blk_addr.checked_sub(PTR) else {
            return false;
        };
        if prev_ptr_addr < sub.data() {
            return false;
        }
        // SAFETY: `[sub.data(), blk_addr)` is committed inside `sub`.
        let prev_addr = unsafe { *(prev_ptr_addr as *const usize) };
        let Some(prev) = block_at(sub, prev_addr) else {
            return false;
        };
        if prev.kind != KIND_FREE
            || prev.flags != BF_FREE
            || Some(prev.base_off) != SubBlock::expected_base_off(prev_addr, sub.base)
            || prev_addr.checked_add(prev.block_bytes()) != Some(blk_addr)
        {
            return false;
        }
    }
    if let Some(n) = next_block(sub, blk) {
        // SAFETY: `next_block` verified `n` is committed inside `sub`.
        let n_ref = unsafe { &*n };
        if n_ref.prev_free()
            || (n_ref.kind != KIND_USED && n_ref.kind != KIND_DEAD && n_ref.kind != KIND_FREE)
            || Some(n_ref.base_off) != SubBlock::expected_base_off(n as usize, sub.base)
        {
            return false;
        }
    }
    let tail = heap.tail();
    if (blk.tail_or_hi as usize) < tail {
        return false;
    }
    heap::tail_ok(heap::Blk::Sub { sub, blk: blk_ptr }, tail)
}

/// Validate every block in every subheap of `heap`. Heap lock held.
pub(crate) fn validate_all(heap: &Heap) -> Result<(), u32> {
    let tail = heap.tail();
    let free_check = heap.flags & HEAP_FREE_CHECKING_ENABLED != 0;
    for sub in heap.subheaps() {
        if !sub.valid_magic() || sub.heap != heap.ptr() {
            return Err(20);
        }
        let commit_end = sub.commit_end();
        let reserved_end = sub.reserved_end();
        if sub.data() > commit_end || commit_end > reserved_end {
            return Err(21);
        }
        let mut cur = sub.data();
        let last = commit_end.saturating_sub(SUB_HDR);
        let mut prev_free_addr: Option<usize> = None;
        while cur.checked_add(SUB_HDR).is_some_and(|e| e <= last) {
            let Some(blk) = block_at(sub, cur) else {
                return Err(22);
            };
            let bs = blk.block_bytes();
            if bs < MIN_BLOCK_SIZE || !bs.is_multiple_of(ALIGN) {
                return Err(23);
            }
            if Some(blk.base_off) != SubBlock::expected_base_off(cur, sub.base) {
                return Err(24);
            }
            if blk.is_free() {
                if blk.kind != KIND_FREE || blk.prev_free() || prev_free_addr.is_some() {
                    return Err(25);
                }
                if cur.checked_add(bs).is_none_or(|e| e > reserved_end) {
                    return Err(26);
                }
                let next = next_block(sub, blk);
                if let Some(n) = next {
                    // SAFETY: `next_block` verified `n` is committed.
                    let n_ref = unsafe { &*n };
                    if !n_ref.prev_free() {
                        return Err(27);
                    }
                    // SAFETY: `n - PTR` is inside committed free block `blk`.
                    let back = unsafe { *((n as usize - PTR) as *const usize) };
                    if back != cur {
                        return Err(28);
                    }
                }
                if free_check {
                    let start = cur + SUB_HDR + size_of::<FreeLinks>();
                    let mut end = cur.saturating_add(bs);
                    if next.is_some() {
                        end = end.saturating_sub(PTR);
                    }
                    end = end.min(commit_end);
                    let mut p = start;
                    while p + 4 <= end {
                        // SAFETY: `[start, end)` is committed.
                        if unsafe { (p as *const u32).read_unaligned() } != FILL_FREE {
                            return Err(29);
                        }
                        p += 4;
                    }
                }
                prev_free_addr = Some(cur);
            } else {
                if blk.kind != KIND_USED && blk.kind != KIND_DEAD {
                    return Err(30);
                }
                if cur.checked_add(bs).is_none_or(|e| e > commit_end) {
                    return Err(31);
                }
                if (blk.tail_or_hi as usize) > bs - SUB_HDR {
                    return Err(32);
                }
                if blk.prev_free() != prev_free_addr.is_some() {
                    return Err(33);
                }
                if let Some(pf) = prev_free_addr {
                    // SAFETY: `cur - PTR` is inside committed previous free block.
                    let back = unsafe { *((cur - PTR) as *const usize) };
                    if back != pf {
                        return Err(34);
                    }
                }
                if let Some(n) = next_block(sub, blk) {
                    // SAFETY: `next_block` verified `n` is committed.
                    if unsafe { (*n).prev_free() } {
                        return Err(35);
                    }
                }
                if blk.kind == KIND_DEAD {
                    // Wine `validate_used_block` (`dlls/ntdll/heap.c:1279-1287`): dead blocks
                    // have their entire payload (including tail) overwritten with `0xfeeefeee`.
                    // SAFETY: `cur + bs <= commit_end` verified above.
                    if unsafe { !dead_fill_ok(cur, bs) } {
                        return Err(39);
                    }
                } else {
                    if (blk.tail_or_hi as usize) < tail {
                        return Err(38);
                    }
                    if !heap::tail_ok(
                        heap::Blk::Sub {
                            sub,
                            blk: cur as *mut SubBlock,
                        },
                        tail,
                    ) {
                        return Err(36);
                    }
                }
                prev_free_addr = None;
            }
            let Some(next_addr) = cur.checked_add(bs) else {
                return Err(37);
            };
            cur = next_addr;
        }
    }
    // Wine `heap_validate` (`dlls/ntdll/heap.c:1339-1363`): validate the delayed-free ring
    // (contiguous non-null prefix of intact `KIND_DEAD` blocks, followed by all-null suffix).
    // SAFETY: heap lock held.
    let pending = unsafe { *heap.pending_free.get() };
    if !pending.is_null() {
        let Some((_, ring_blk)) = locate(heap, pending as usize) else {
            return Err(40);
        };
        // SAFETY: `locate` verified `ring_blk` is a live committed block in `heap`.
        if unsafe { (*ring_blk).user_size() } < MAX_FREE_PENDING * PTR {
            return Err(40);
        }
        let mut i = 0;
        while i < MAX_FREE_PENDING {
            // SAFETY: `pending` was verified as a live block of at least `MAX_FREE_PENDING * PTR` bytes.
            let blk_ptr = unsafe { *pending.add(i) };
            if blk_ptr.is_null() {
                break;
            }
            let addr = blk_ptr as usize;
            let Some(sub) = subheap_of(addr) else {
                return Err(40);
            };
            if sub.heap != heap.ptr() {
                return Err(40);
            }
            let Some(blk) = block_at(sub, addr) else {
                return Err(40);
            };
            let bs = blk.block_bytes();
            if blk.kind != KIND_DEAD
                || blk.is_free()
                || Some(blk.base_off) != SubBlock::expected_base_off(addr, sub.base)
                || bs < MIN_BLOCK_SIZE
                || !bs.is_multiple_of(ALIGN)
                || addr.checked_add(bs).is_none_or(|e| e > sub.commit_end())
            {
                return Err(40);
            }
            // SAFETY: `addr + bs <= sub.commit_end()` verified above.
            if unsafe { !dead_fill_ok(addr, bs) } {
                return Err(40);
            }
            i += 1;
        }
        while i < MAX_FREE_PENDING {
            // SAFETY: `i < MAX_FREE_PENDING` inside validated `pending` ring buffer.
            if unsafe { !(*pending.add(i)).is_null() } {
                return Err(41);
            }
            i += 1;
        }
    }
    Ok(())
}

/// Compact all subheaps of `heap`: decommit trailing free pages of every subheap (down to one
/// commit granule on empty secondary subheaps, or `heap.min_commit` on subheap #0) and return the
/// largest free block size across subheaps.
///
/// Empty secondary subheaps stay reserved (decommitted past their first granule) until
/// `heap::destroy` — matching [`crate::heap::Segment`]'s invariant. Because no `Subheap` header
/// is ever unmapped while the heap is alive, lock-free radix readers — including `subheap_of` and
/// the unmodified x64 assembly leaf (`tcache/x64.rs:vmh_x64_free`, which dereferences the radix
/// owner's first word and checks `SEG_MAGIC`) — can never fault on a released subheap reservation;
/// any subheap pointer sees `SUBHEAP_MAGIC != SEG_MAGIC` and misses cleanly to `RtlFreeHeap`.
/// (`heap::destroy` clears radix entries before calling `os.release`, once the app guarantees no
/// further operations on the destroyed heap.)
///
/// Heap lock held.
pub(crate) fn compact(heap: &Heap) -> usize {
    let mut largest = 0usize;
    let mut link = heap.subheaps.get();
    // SAFETY: heap lock held.
    unsafe {
        while !(*link).is_null() {
            let sub_ptr = *link;
            let sub = &*sub_ptr;
            let commit_end = sub.commit_end();
            let last = commit_end.saturating_sub(SUB_HDR);
            let mut cur = sub.data();
            let mut last_free: Option<usize> = None;

            while cur.checked_add(SUB_HDR).is_some_and(|e| e <= last) {
                let Some(blk) = block_at(sub, cur) else {
                    break;
                };
                let bs = blk.block_bytes();
                if bs < MIN_BLOCK_SIZE {
                    break;
                }
                if blk.is_free() {
                    largest = largest.max(bs);
                    last_free = Some(cur);
                } else {
                    last_free = None;
                }
                let Some(next) = cur.checked_add(bs) else {
                    break;
                };
                cur = next;
            }

            if let Some(lf) = last_free {
                subheap_decommit(heap, sub, lf.saturating_add(FREE_ENTRY_SIZE));
            }
            link = &raw mut (*sub_ptr).next;
        }
    }
    largest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_up_checked_overflow() {
        assert_eq!(round_up_checked(0, REGION_ALIGN), Some(0));
        assert_eq!(round_up_checked(1, REGION_ALIGN), Some(REGION_ALIGN));
        assert_eq!(
            round_up_checked(MAX_SUBHEAP_SIZE, REGION_ALIGN),
            Some(MAX_SUBHEAP_SIZE)
        );
        assert_eq!(round_up_checked(usize::MAX, REGION_ALIGN), None);
        assert_eq!(
            round_up_checked(usize::MAX - REGION_ALIGN + 2, REGION_ALIGN),
            None
        );
        assert_eq!(
            round_up_checked(usize::MAX - REGION_ALIGN + 1, REGION_ALIGN),
            Some(usize::MAX - REGION_ALIGN + 1)
        );
    }
}
