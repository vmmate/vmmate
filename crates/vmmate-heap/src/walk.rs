// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
//! RtlWalkHeap and the whole-heap RtlValidateHeap.
//!
//! Walk order (matching Wine/Windows):
//! 1. Each back-end [`Subheap`]: `ENTRY_REGION` (`cbData <= 0x1000`), its blocks in address order
//!    (busy and free [`SubBlock`]s with Wine's free-block overhead and last-free-block clamp),
//!    and a trailing `ENTRY_UNCOMMITTED` entry (even when `cbData == 0`).
//! 2. Each LFH slab [`Segment`] (if any): `ENTRY_LFH | ENTRY_REGION`, free unit runs and each
//!    slab's busy slots (`ENTRY_LFH | ENTRY_BUSY`) and coalesced free-slot runs (`ENTRY_LFH`),
//!    and a trailing `ENTRY_UNCOMMITTED` entry.
//! 3. Each [`Large`] block last in FIFO order (`region_index = 64`).
//!
//! The next entry is computed from the previous entry's address and flags alone, so a walk
//! survives blocks changing between calls.

use crate::class::{self, UNIT_SHIFT};
use crate::heap::{self, ALIGN, Blk, Heap, M_ALLOC, M_SLACK, PTR, Segment};
use crate::subheap::{self, SUB_HDR, Subheap};
use crate::sync::Guard;
use crate::*;

pub const ENTRY_BUSY: u16 = 0x0001;
pub const ENTRY_REGION: u16 = 0x0002;
pub const ENTRY_BLOCK: u16 = 0x0010;
pub const ENTRY_UNCOMMITTED: u16 = 0x1000;
pub const ENTRY_COMMITTED: u16 = 0x4000;
pub const ENTRY_LFH: u16 = 0x8000;

/// Wine's undocumented `struct rtl_heap_entry` (RtlWalkHeap's argument).
#[repr(C)]
pub struct Entry {
    pub data: *mut u8,
    pub size: usize,
    pub overhead: u8,
    pub region_index: u8,
    pub flags: u16,
    pub region: Region,
}

/// The union's region view; its first word is the block view's `hMem`.
#[repr(C)]
pub struct Region {
    pub committed: u32,
    pub uncommitted: u32,
    pub first: *mut u8,
    pub last: *mut u8,
}

const _: () = assert!(core::mem::size_of::<Entry>() == if heap::PTR == 8 { 48 } else { 28 });

fn sub_region(e: &mut Entry, sub: &Subheap) -> u32 {
    let committed = sub.committed();
    e.data = sub.base as *mut u8;
    e.size = sub.overhead();
    e.overhead = 0;
    e.region_index = 0;
    e.flags = ENTRY_REGION;
    e.region = Region {
        committed: committed as u32,
        uncommitted: (sub.size - committed) as u32,
        first: sub.data() as *mut u8,
        last: sub.reserved_end() as *mut u8,
    };
    STATUS_SUCCESS
}

fn seg_region(e: &mut Entry, s: &Segment) -> u32 {
    e.data = s.base as *mut u8;
    e.size = s.data - s.base;
    e.overhead = 0;
    e.region_index = 0;
    e.flags = ENTRY_LFH | ENTRY_REGION;
    e.region = Region {
        committed: s.committed() as u32,
        uncommitted: (s.size - s.committed()) as u32,
        first: s.data as *mut u8,
        last: (s.base + s.size) as *mut u8,
    };
    STATUS_SUCCESS
}

fn block(e: &mut Entry, data: usize, size: usize, overhead: usize, flags: u16) -> u32 {
    e.data = data as *mut u8;
    e.size = size;
    e.overhead = overhead.min(255) as u8;
    e.region_index = 0;
    e.flags = flags;
    e.region = Region {
        committed: 0,
        uncommitted: 0,
        first: core::ptr::null_mut(),
        last: core::ptr::null_mut(),
    };
    STATUS_SUCCESS
}

fn emit_sub_uncommitted(e: &mut Entry, sub: &Subheap) -> u32 {
    let commit_end = sub.commit_end();
    block(
        e,
        commit_end,
        sub.reserved_end().saturating_sub(commit_end),
        0,
        ENTRY_UNCOMMITTED,
    )
}

fn emit_sub_block(e: &mut Entry, sub: &Subheap, addr: usize) -> u32 {
    let Some(blk) = subheap::block_at(sub, addr) else {
        return emit_sub_uncommitted(e, sub);
    };
    let bs = blk.block_bytes();
    if bs < subheap::MIN_BLOCK_SIZE {
        return emit_sub_uncommitted(e, sub);
    }
    if blk.is_free() {
        let lp_data = blk.addr() + blk.overhead();
        let mut cb_data = bs.saturating_sub(blk.overhead());
        let limit = sub.commit_end().saturating_sub(4 * ALIGN);
        if blk.addr().saturating_add(bs) > limit {
            cb_data = limit.saturating_sub(lp_data);
        }
        block(e, lp_data, cb_data, 2 * ALIGN, 0)
    } else {
        block(
            e,
            blk.user_ptr(),
            blk.user_size(),
            blk.overhead(),
            ENTRY_COMMITTED | ENTRY_BLOCK | ENTRY_BUSY,
        )
    }
}

fn next_sub_or_seg(e: &mut Entry, heap: &Heap, sub: &Subheap) -> u32 {
    // SAFETY: heap lock held.
    if let Some(next) = unsafe { sub.next.as_ref() } {
        return sub_region(e, next);
    }
    // SAFETY: heap lock held.
    if let Some(seg) = unsafe { (*heap.segs.get()).as_ref() } {
        return seg_region(e, seg);
    }
    // SAFETY: heap lock held.
    large(e, unsafe { *heap.large.get() })
}

/// Units below this are committed (blocks are walked only there).
fn committed_units(s: &Segment) -> usize {
    (s.committed().saturating_sub(s.data - s.base) >> UNIT_SHIFT).min(s.units)
}

/// The entry at position (unit `u`, slot `slot`) of LFH segment `s`, or the next one after it.
fn at_seg(e: &mut Entry, s: &Segment, mut u: usize, mut slot: usize) -> u32 {
    let limit = committed_units(s);
    while u < limit {
        let r = s.run(u);
        match s.run_start(u) {
            None => {
                let mut end = u + 1;
                while end < limit && s.run_start(end).is_none() {
                    end += 1;
                }
                return block(e, s.unit_addr(u), (end - u) << UNIT_SHIFT, 0, 0);
            }
            Some((start, entry)) if start == u && entry == r => {
                let c = ((r >> 16) & 0xff) as usize;
                // SAFETY: a slab run starts with its header.
                let sl = unsafe { &*(s.unit_addr(u) as *const heap::Slab) };
                if slot < class::nslots(c) {
                    let m = sl.meta(slot).load(core::sync::atomic::Ordering::Acquire);
                    let cs = class::class_size(c);
                    let addr = sl.slot_addr(slot);
                    if m & M_ALLOC != 0 {
                        let size = cs - (m & M_SLACK) as usize;
                        return block(e, addr, size, cs - size, ENTRY_LFH | ENTRY_BUSY);
                    }
                    let mut end = slot + 1;
                    while end < class::nslots(c)
                        && sl.meta(end).load(core::sync::atomic::Ordering::Acquire) & M_ALLOC == 0
                    {
                        end += 1;
                    }
                    return block(e, addr, (end - slot) * cs, 0, ENTRY_LFH);
                }
                u += class::slab_units(c);
                slot = 0;
            }
            Some(_) => {
                u += 1;
                slot = 0;
            }
        }
    }
    block(
        e,
        s.base + s.committed(),
        s.size - s.committed(),
        0,
        ENTRY_UNCOMMITTED,
    )
}

fn next_seg_or_large(e: &mut Entry, heap: &Heap, s: &Segment) -> u32 {
    // SAFETY: heap lock held.
    match unsafe { (*s.next.get()).as_ref() } {
        Some(n) => seg_region(e, n),
        // SAFETY: heap lock held.
        None => large(e, unsafe { *heap.large.get() }),
    }
}

fn large(e: &mut Entry, l: *mut heap::Large) -> u32 {
    // SAFETY: linked large headers are live (heap lock held).
    let Some(l) = (unsafe { l.as_ref() }) else {
        return STATUS_NO_MORE_ENTRIES;
    };
    block(
        e,
        l as *const heap::Large as usize + heap::LARGE_HDR,
        l.size,
        0,
        ENTRY_BUSY | ENTRY_BLOCK | ENTRY_COMMITTED,
    );
    e.region_index = 64;
    STATUS_SUCCESS
}

/// Wine's RtlWalkHeap.
///
/// # Safety
/// `e` is null or points to a writable entry.
pub unsafe fn walk(h: *mut u8, e: *mut Entry) -> u32 {
    if e.is_null() {
        return STATUS_INVALID_PARAMETER;
    }
    let Some(heap) = heap::heap_ref(h) else {
        return STATUS_INVALID_HANDLE;
    };
    // SAFETY: the caller's entry.
    let e = unsafe { &mut *e };
    let _g = Guard::new(&heap.lock, heap.serialized());
    let d = e.data as usize;
    if d == 0 {
        return heap
            .subheaps()
            .next()
            .map_or(STATUS_NO_MORE_ENTRIES, |sub| sub_region(e, sub));
    }

    // Handle trailing uncommitted entries first: when a region is 100% committed,
    // `commit_end == reserved_end` lies on the next 64 KiB granule outside the region's radix range.
    if e.flags & ENTRY_UNCOMMITTED != 0 {
        for sub in heap.subheaps() {
            if d == sub.commit_end() {
                return next_sub_or_seg(e, heap, sub);
            }
        }
        for s in heap.segments() {
            if d == s.base + s.committed() {
                return next_seg_or_large(e, heap, s);
            }
        }
        return STATUS_INVALID_PARAMETER;
    }

    if let Some(l) = heap::large_of(d) {
        if l.heap == heap.ptr() && d == l as *const heap::Large as usize + heap::LARGE_HDR {
            return large(e, l.next);
        }
        return STATUS_INVALID_PARAMETER;
    }

    if let Some(sub) = subheap::subheap_of(d).filter(|s| s.heap == heap.ptr()) {
        if e.flags & ENTRY_REGION != 0 {
            if d != sub.base {
                return STATUS_INVALID_PARAMETER;
            }
            return emit_sub_block(e, sub, sub.data());
        }
        let blk = if e.flags & ENTRY_BUSY != 0 {
            d.checked_sub(SUB_HDR)
                .and_then(|a| subheap::walk_block_at(sub, a, true))
        } else if e.flags == 0 {
            d.checked_sub(SUB_HDR + 2 * PTR)
                .and_then(|a| subheap::walk_block_at(sub, a, false))
        } else {
            None
        };
        let Some(blk) = blk else {
            return STATUS_INVALID_PARAMETER;
        };
        return match subheap::next_block(sub, blk) {
            Some(next) => emit_sub_block(e, sub, next as usize),
            None => emit_sub_uncommitted(e, sub),
        };
    }

    let Some(s) = heap::segment_of(d).filter(|s| s.heap == heap.ptr()) else {
        return STATUS_INVALID_PARAMETER;
    };
    if e.flags & ENTRY_REGION != 0 {
        return at_seg(e, s, 0, 0);
    }
    if d < s.data {
        return next_seg_or_large(e, heap, s);
    }
    let u = (d - s.data) >> UNIT_SHIFT;
    if u >= s.units {
        return next_seg_or_large(e, heap, s);
    }
    match s.run_start(u) {
        None => {
            let limit = committed_units(s);
            let mut end = u + 1;
            while end < limit && s.run_start(end).is_none() {
                end += 1;
            }
            at_seg(e, s, end, 0)
        }
        Some((start, r)) => {
            let c = ((r >> 16) & 0xff) as usize;
            let base = s.unit_addr(start) + class::first_off(c);
            let slab_end = s.unit_addr(start) + (class::slab_units(c) << UNIT_SHIFT) - 1;
            let last = if e.flags & ENTRY_BUSY == 0 {
                d.saturating_add(e.size.max(1) - 1).min(slab_end)
            } else {
                d
            };
            let slot = if last < base {
                0
            } else {
                class::slot_div(c, last - base) + 1
            };
            at_seg(e, s, start, slot)
        }
    }
}

/// The whole-heap check of RtlValidateHeap(heap, 0, NULL): subheap headers and block chains,
/// LFH segment and slab headers, run maps against unit bitmaps, slot metadata against slab
/// bitmaps, tail checks, free fills, and large blocks.
pub fn check_heap(heap: &Heap) -> Result<(), u32> {
    let _g = Guard::new(&heap.lock, heap.serialized());
    subheap::validate_all(heap)?;
    let tail = heap.tail();
    let free_check = heap.flags & HEAP_FREE_CHECKING_ENABLED != 0;
    for s in heap.segments() {
        if s.heap != heap.ptr() {
            return Err(1);
        }
        let mut u = 0;
        let mut free = 0;
        while u < s.units {
            let Some((start, r)) = s.run_start(u) else {
                if s.run(u) != 0 {
                    return Err(2);
                }
                free += 1;
                u += 1;
                continue;
            };
            if start != u {
                return Err(3);
            }
            let len = (r & 0xffff) as usize;
            if len == 0 || u + len > s.units {
                return Err(4);
            }
            let c = ((r >> 16) & 0xff) as usize;
            // SAFETY: a slab run starts with its header.
            let sl = unsafe { &*(s.unit_addr(u) as *const heap::Slab) };
            if !sl.valid()
                || sl.class() != c
                || sl.heap() != heap.ptr()
                || len != class::slab_units(c)
            {
                return Err(6);
            }
            let cs = class::class_size(c);
            for slot in 0..class::nslots(c) {
                let m = sl.meta(slot).load(core::sync::atomic::Ordering::Acquire);
                if m & M_ALLOC != 0 {
                    if sl.is_free_in_slab(slot) || (m & M_SLACK) as usize > cs {
                        return Err(7);
                    }
                    if !heap::tail_ok(Blk::Small { slab: sl, slot }, tail) {
                        return Err(8);
                    }
                } else if free_check {
                    let p = sl.slot_addr(slot) as *const u32;
                    // SAFETY: inside the slab.
                    if (0..cs / 4).any(|i| unsafe { p.add(i).read() } != heap::FILL_FREE) {
                        return Err(9);
                    }
                }
            }
            u += len;
        }
        if free != s.free_units() {
            return Err(10);
        }
    }
    // SAFETY: heap lock held; linked large headers are live.
    let mut l = unsafe { *heap.large.get() };
    // SAFETY: as above.
    while let Some(lr) = unsafe { l.as_ref() } {
        if heap::large_of(l as usize).is_none_or(|x| !core::ptr::eq(x, lr)) || lr.heap != heap.ptr()
        {
            return Err(11);
        }
        if !heap::tail_ok(Blk::Large(lr), tail) {
            return Err(12);
        }
        l = lr.next;
    }
    Ok(())
}

/// RtlValidateHeap(heap, 0, NULL).
pub fn validate_heap(heap: &Heap) -> bool {
    check_heap(heap).is_ok()
}

/// The first inconsistency [`check_heap`] finds (its check number), for tests and diagnostics.
pub fn check(h: *mut u8) -> Result<(), u32> {
    heap::heap_ref(h).map_or(Err(0), check_heap)
}
