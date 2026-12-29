// SPDX-License-Identifier: LGPL-2.1-or-later (see crates/vmmate-heap/LICENSE)
// Wine kernel32:heap compatibility tests covering clusters C4-C9 of the x64-heap-on plan.
// Each test cites the corresponding lines in Wine's `dlls/kernel32/tests/heap.c`.

mod common;

use std::mem::size_of;
use std::ptr::{null, null_mut};

use vmmate_heap::heap::{self, Heap};
use vmmate_heap::os;
use vmmate_heap::walk::{
    self, ENTRY_BLOCK, ENTRY_BUSY, ENTRY_COMMITTED, ENTRY_LFH, ENTRY_REGION, ENTRY_UNCOMMITTED,
    Entry, Region,
};
use vmmate_heap::*;

const PTR: usize = size_of::<usize>();
const ALIGN: usize = 2 * PTR;
const REGION_ALIGN: usize = 0x10000;

fn round_up(x: usize, a: usize) -> usize {
    (x + a - 1) & !(a - 1)
}

fn page_size() -> usize {
    common::init();
    os::get().unwrap().page_size
}

fn new_heap(flags: u32, init: usize, max: usize, gflags: u32) -> *mut u8 {
    common::init();
    let h = heap::create(flags, null_mut(), max, init, gflags);
    assert!(!h.is_null(), "heap::create failed");
    assert_eq!(h as usize & 0xffff, 0, "heap must be 64 KiB aligned");
    h
}

fn empty_entry() -> Entry {
    Entry {
        data: null_mut(),
        size: 0,
        overhead: 0,
        region_index: 0,
        flags: 0,
        region: Region {
            committed: 0,
            uncommitted: 0,
            first: null_mut(),
            last: null_mut(),
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct WalkRec {
    data: usize,
    size: usize,
    overhead: u8,
    region_index: u8,
    flags: u16,
    committed: u32,
    uncommitted: u32,
    first: usize,
    last: usize,
}

fn walk_all(h: *mut u8) -> Vec<WalkRec> {
    let mut e = empty_entry();
    let mut out = Vec::new();
    loop {
        // SAFETY: valid entry buffer.
        match unsafe { walk::walk(h, &mut e) } {
            STATUS_SUCCESS => out.push(WalkRec {
                data: e.data as usize,
                size: e.size,
                overhead: e.overhead,
                region_index: e.region_index,
                flags: e.flags,
                committed: e.region.committed,
                uncommitted: e.region.uncommitted,
                first: e.region.first as usize,
                last: e.region.last as usize,
            }),
            STATUS_NO_MORE_ENTRIES => return out,
            s => panic!("walk failed: {s:#x}"),
        }
        assert!(out.len() < 100_000);
    }
}

// ---------------------------------------------------------------- C4

/// C4 (`dlls/kernel32/tests/heap.c:336-364`, specifically lines 343-344 and 358-359):
/// Medium blocks (`alloc_size = 0x8000 * PTR`, i.e. 0x40000 on 64-bit) must be `2 * PTR`-aligned
/// and NOT over-aligned to `4 * PTR` across consecutive allocations (`align & (2 * PTR) != 0`),
/// while large blocks (`4 * alloc_size`) are `8 * PTR`-aligned with bit `8 * PTR` set.
#[test]
fn c4_medium_and_large_pointer_alignment() {
    let h = new_heap(0, 0, 0, 0);
    let alloc_size = 0x8000 * PTR;

    // heap.c:336-349: 128 allocations of alloc_size (0x40000 on 64-bit)
    let mut ptrs = Vec::with_capacity(16);
    let mut align = 0usize;
    for _ in 0..16 {
        let p = heap::alloc(h, 0, alloc_size).expect("medium alloc");
        align |= p as usize;
        ptrs.push(p);
    }
    assert_eq!(align & (2 * PTR - 1), 0, "heap.c:343 wrong alignment");
    assert_ne!(
        align & (2 * PTR),
        0,
        "heap.c:344 medium blocks must not all be 32-byte aligned"
    );
    for p in ptrs {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }

    // heap.c:351-364: large blocks (4 * alloc_size = 0x100000 on 64-bit)
    let mut lptrs = Vec::with_capacity(8);
    let mut lalign = 0usize;
    for _ in 0..8 {
        let p = heap::alloc(h, 0, 4 * alloc_size).expect("large alloc");
        lalign |= p as usize;
        lptrs.push(p);
    }
    assert_eq!(lalign & (8 * PTR - 1), 0, "heap.c:358 large alignment");
    assert_ne!(lalign & (8 * PTR), 0, "heap.c:359 large header offset");
    for p in lptrs {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }

    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

// ---------------------------------------------------------------- C5

/// C5 (`dlls/kernel32/tests/heap.c:439-461`, specifically lines 446, 448, 455):
/// A fixed heap of `alloc_size = 0x8000 * PTR` (0x40000 on 64-bit) must fit
/// `alloc_size - (0x400 + 0x100 * PTR)` (0x3f400) with exact HeapSize and reject
/// `alloc_size - (0x200 + 0x80 * PTR)` (0x3fa00) with `STATUS_NO_MEMORY`.
#[test]
fn c5_fixed_heap_header_overhead_bounds() {
    assert!(
        size_of::<Heap>() < 0x1000,
        "Heap header must stay well below 4 KiB (got {:#x})",
        size_of::<Heap>()
    );
    let alloc_size = 0x8000 * PTR;
    let h = new_heap(0, alloc_size, alloc_size, 0);

    let fit = alloc_size - (0x400 + 0x100 * PTR);
    let p = heap::alloc(h, 0, fit).expect("heap.c:446 must fit in fixed heap");
    assert_eq!(heap::size(h, 0, p), Ok(fit), "heap.c:448 exact HeapSize");
    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);

    let too_big = alloc_size - (0x200 + 0x80 * PTR);
    assert_eq!(
        heap::alloc(h, 0, too_big),
        Err(STATUS_NO_MEMORY),
        "heap.c:455 must reject oversized block in fixed heap"
    );

    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

// ---------------------------------------------------------------- C6

/// C6 (`dlls/kernel32/tests/heap.c:3809-3817`, specifically line 3814):
/// Fixed heaps `HeapCreate(0, i * 0x100, i * 0x100)` for `i = 1..0x100` succeed and reserve
/// `round_up(i * 0x100, (0x400 * PTR).max(page_size))` (0x2000 on 4K Wine, 0x4000 on 16K host).
#[test]
fn c6_fixed_heap_reservation_rounding() {
    let round_size = (0x400 * PTR).max(page_size());
    for i in 1..0x100usize {
        let req = i * 0x100;
        let h = new_heap(0, req, req, 0);
        let entries = walk_all(h);
        assert_eq!(entries.len(), 3, "fixed heap {req:#x} walk count");
        assert_eq!(entries[0].flags, ENTRY_REGION);
        let total = entries[0].committed as usize + entries[0].uncommitted as usize;
        let expected = round_up(req, round_size);
        assert_eq!(
            total, expected,
            "heap.c:3814 fixed heap req={req:#x} total={total:#x} expected={expected:#x}"
        );
        // Verify we can allocate, write, validate, and free inside even the smallest fixed heap.
        let p = heap::alloc(h, HEAP_ZERO_MEMORY, 64).expect("alloc in small fixed heap");
        assert_eq!(heap::size(h, 0, p), Ok(64));
        assert!(heap::validate(h, 0, p));
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
        assert_eq!(walk::check(h), Ok(()));
        assert!(heap::destroy(h).is_null());
    }
}

// ---------------------------------------------------------------- C7

/// C7 (`dlls/kernel32/tests/heap.c:3719-3807`, specifically lines 3738, 3772, 3775):
/// Growable initial reservation matches `round_up(round_up(init, initial_align) + 1, 0x10000)`;
/// secondary subheaps grow `0x100000 -> 0x200000 -> 0x400000 -> 0x800000 -> 0xfd0000`;
/// 15 allocations of `0x60000` in a secondary subheap commit exact `0x5b0000`.
#[test]
fn c7_subheap_initial_size_growth_and_commit_schedule() {
    let initial_align = (0x400 * PTR).max(page_size());
    let init_sizes = [
        0usize, 1, 0x100, 0xf00, 0xfff, 0x1000, 0xe000, 0xe001, 0xf000, 0xf001, 0xffff, 0x10000,
        0x20fff, 0x30000, 0x30001, 0x80000, 0x150000,
    ];
    for init in init_sizes {
        let h = new_heap(HEAP_NO_SERIALIZE, init, 0, 0);
        let entries = walk_all(h);
        assert_eq!(entries[0].flags, ENTRY_REGION);
        let alloc_size = entries[0].committed as usize + entries[0].uncommitted as usize;
        let commit_rounded = round_up(init, initial_align);
        let expected = round_up(commit_rounded + 1, REGION_ALIGN);
        assert_eq!(
            alloc_size, expected,
            "heap.c:3738 init={init:#x} alloc_size={alloc_size:#x} expected={expected:#x}"
        );
        assert!(heap::destroy(h).is_null());
    }

    // Secondary subheap growth & 0x5b0000 commit check (heap.c:3744-3779)
    let h = new_heap(HEAP_NO_SERIALIZE, 0, 0, 0);
    let init_grow = 0x10_0000usize;
    let max_grow = 0xfd_0000usize;
    let test_alloc = 0x6_0000usize;

    let mut current_base = h as usize;
    let mut current_sub_size = REGION_ALIGN;
    let mut initial_subheap = true;
    let mut max_reached = false;
    let mut saw_0x5b0000 = false;
    let mut commit_acc = 0usize;

    for i in 0..100usize {
        let p = heap::alloc(h, 0, test_alloc).expect("0x60000 alloc") as usize;
        let entries = walk_all(h);
        let reg = entries
            .iter()
            .find(|r| r.flags == ENTRY_REGION && p >= r.data && p < r.last)
            .expect("owning region");
        if reg.data != current_base {
            current_base = reg.data;
            if initial_subheap {
                current_sub_size = init_grow;
                initial_subheap = false;
            } else {
                current_sub_size = (current_sub_size * 2).min(max_grow);
                if current_sub_size == max_grow {
                    max_reached = true;
                }
            }
            commit_acc = 0x1000;
        }
        commit_acc += test_alloc + 0x1000;
        let reg_size = reg.committed as usize + reg.uncommitted as usize;
        assert_eq!(
            reg_size, current_sub_size,
            "heap.c:3772 iter={i} reg_size={reg_size:#x} expected={current_sub_size:#x}"
        );
        if commit_acc == 0x5b_0000 {
            assert_eq!(
                reg.committed as usize, 0x5b_0000,
                "heap.c:3775 iter={i} committed={:#x} expected=0x5b0000",
                reg.committed
            );
            saw_0x5b0000 = true;
        }
    }
    assert!(max_reached, "heap.c:3779 did not reach max_grow 0xfd0000");
    assert!(saw_0x5b0000, "never hit the 0x5b0000 commit check point");
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

// ---------------------------------------------------------------- C8

/// C8 (`dlls/kernel32/tests/heap.c:522-605, 742-824`):
/// Fresh growable heap walk layout, free-block overhead (`2 * ALIGN == 4 * PTR`),
/// mandatory trailing `ENTRY_UNCOMMITTED`, and consecutive cold small allocations
/// (123 B then 456 B) staying contiguous in Subheap #0 with exact pointer math.
#[test]
fn c8_walk_layout_and_cold_small_blocks() {
    let h = new_heap(0, 0, 0, 0);

    // heap.c:526-605: empty growable heap has exact 3 entries
    let e0 = walk_all(h);
    assert_eq!(e0.len(), 3, "heap.c:532 empty walk count");
    assert_eq!(e0[0].flags, ENTRY_REGION);
    assert_eq!(e0[0].data, h as usize);
    assert!(e0[0].size <= 0x1000, "heap.c:575 cbData={:#x}", e0[0].size);
    assert_eq!(e0[0].overhead, 0);
    assert_eq!(e0[0].region_index, 0);
    assert_eq!(
        e0[0].uncommitted as usize,
        REGION_ALIGN - e0[0].committed as usize,
        "heap.c:580"
    );
    assert_eq!(e0[0].last, e0[2].data + e0[2].size, "heap.c:587");

    assert_eq!(e0[1].flags, 0, "heap.c:590 free block flags");
    assert_ne!(e0[1].data, 0);
    assert_ne!(e0[1].size, 0);
    assert_eq!(
        e0[1].overhead as usize,
        4 * PTR,
        "heap.c:593 free block cbOverhead"
    );

    assert_eq!(e0[2].flags, ENTRY_UNCOMMITTED, "heap.c:596");
    assert_eq!(
        e0[2].data,
        e0[0].data + e0[0].committed as usize,
        "heap.c:597"
    );
    assert_eq!(
        e0[2].data,
        e0[1].data + e0[1].size + 2 * e0[1].overhead as usize,
        "heap.c:599"
    );
    assert_eq!(e0[2].size, e0[0].uncommitted as usize, "heap.c:601");

    // heap.c:742-782: allocate 123 bytes -> count == 4
    let p1 = heap::alloc(h, HEAP_ZERO_MEMORY, 123).expect("alloc 123");
    let e1 = walk_all(h);
    assert_eq!(e1.len(), 4, "heap.c:752 count after 123 B alloc");
    assert_eq!(
        e1[0].uncommitted as usize,
        REGION_ALIGN - e1[0].committed as usize,
        "heap.c:754"
    );
    assert_eq!(e1[0], e0[0], "heap.c:756 region unchanged");
    assert_eq!(
        e1[1].flags,
        ENTRY_COMMITTED | ENTRY_BLOCK | ENTRY_BUSY,
        "heap.c:759"
    );
    assert_eq!(e1[1].data, p1 as usize, "heap.c:760");
    assert_eq!(e1[1].size, 123, "heap.c:761");
    assert_ne!(e1[1].overhead, 0, "heap.c:762");
    assert_eq!(e1[2].flags, 0, "heap.c:765");
    assert_eq!(
        e1[2].data,
        e1[1].data + e1[1].size + e1[1].overhead as usize + 2 * PTR,
        "heap.c:766"
    );
    assert_eq!(e1[2].overhead as usize, 4 * PTR, "heap.c:769");
    assert_eq!(e1[3].flags, ENTRY_UNCOMMITTED, "heap.c:772");
    assert_eq!(
        e1[3].data,
        e1[0].data + e1[0].committed as usize,
        "heap.c:773"
    );
    assert_eq!(
        e1[3].data,
        e1[2].data + e1[2].size + 2 * e1[2].overhead as usize,
        "heap.c:775"
    );

    // heap.c:783-819: allocate 456 bytes -> count == 5
    let p2 = heap::alloc(h, HEAP_ZERO_MEMORY, 456).expect("alloc 456");
    let e2 = walk_all(h);
    assert_eq!(e2.len(), 5, "heap.c:793 count after 456 B alloc");
    assert_eq!(&e2[..2], &e1[..2], "heap.c:794 prefix unchanged");
    assert_eq!(
        e2[2].flags,
        ENTRY_COMMITTED | ENTRY_BLOCK | ENTRY_BUSY,
        "heap.c:797"
    );
    assert_eq!(e2[2].data, p2 as usize, "heap.c:798");
    assert_eq!(e2[2].size, 456, "heap.c:799");
    assert_ne!(e2[2].overhead, 0, "heap.c:800");
    assert_eq!(e2[3].flags, 0, "heap.c:803");
    assert_eq!(
        e2[3].data,
        e2[2].data + e2[2].size + e2[2].overhead as usize + 2 * PTR,
        "heap.c:804"
    );
    assert_eq!(e2[3].overhead as usize, 4 * PTR, "heap.c:807");
    assert_eq!(e2[4].flags, ENTRY_UNCOMMITTED, "heap.c:810");
    assert_eq!(
        e2[4].data,
        e2[0].data + e2[0].committed as usize,
        "heap.c:811"
    );
    assert_eq!(
        e2[4].data,
        e2[3].data + e2[3].size + 2 * e2[3].overhead as usize,
        "heap.c:813"
    );

    // Free both -> coalesces back to exact initial 3-entry walk
    assert_eq!(heap::free(h, 0, p2), STATUS_SUCCESS);
    assert_eq!(heap::free(h, 0, p1), STATUS_SUCCESS);
    assert_eq!(walk_all(h), e0);
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

/// C8 (`dlls/kernel32/tests/heap.c:915-1125`, specifically lines 925-930, 949-967, 985,
/// 1024-1033, 1061, 1070-1071, 1101, 1109):
/// Per-class LFH activation happens on the 18th allocation (`> 0x11`), NOT on `HeapSetInformation`
/// or after 17 allocations; once active, LFH regions/blocks carry `ENTRY_LFH`.
#[test]
fn c8_lfh_activation_threshold_and_walk_entries() {
    // heap.c:917-933: 0x12 allocs of size 0 auto-enables LFH
    let h = new_heap(0, 0, 0, 0);
    let mut compat = 0xffu32;
    let mut out = 0usize;
    assert_eq!(
        // SAFETY: valid pointers.
        unsafe { heap::query_info(h, 0, &mut compat as *mut u32 as *mut u8, 4, &mut out) },
        STATUS_SUCCESS
    );
    assert_eq!(compat, HEAP_STD);
    let ps: Vec<_> = (0..0x12)
        .map(|_| heap::alloc(h, 0, 0).expect("alloc 0"))
        .collect();
    for p in ps {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    assert_eq!(
        // SAFETY: valid pointers.
        unsafe { heap::query_info(h, 0, &mut compat as *mut u32 as *mut u8, 4, &mut out) },
        STATUS_SUCCESS
    );
    assert_eq!(compat, HEAP_LFH, "heap.c:930");
    assert!(heap::destroy(h).is_null());

    // heap.c:938-1125: setting HEAP_LFH + 0x11 allocs/frees stays at count == 3 (no LFH segment yet)
    let h = new_heap(0, 0, 0, 0);
    let lfh = HEAP_LFH;
    assert_eq!(
        // SAFETY: valid pointer.
        unsafe { heap::set_info(h, 0, &lfh as *const u32 as *const u8, 4) },
        STATUS_SUCCESS
    );
    let sz = 24 + 2 * PTR;
    let ps: Vec<_> = (0..0x11)
        .map(|_| heap::alloc(h, 0, sz).expect("cold alloc"))
        .collect();
    for p in ps {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    let e_before = walk_all(h);
    assert_eq!(
        e_before.len(),
        3,
        "heap.c:959 must still be 3 after 0x11 allocs"
    );
    assert_eq!(e_before[0].flags, ENTRY_REGION);
    assert!(e_before[0].size <= 0x1000, "heap.c:963");
    assert_eq!(e_before[1].flags, 0, "heap.c:966");
    assert_eq!(e_before[2].flags, ENTRY_UNCOMMITTED, "heap.c:967");

    // Next 0x12 allocs/frees crosses 0x11 -> LFH segment created
    let ps: Vec<_> = (0..0x12)
        .map(|_| heap::alloc(h, 0, sz).expect("warm alloc"))
        .collect();
    for p in ps {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    let e_after_free = walk_all(h);
    assert!(e_after_free[0].size <= 0x1000, "heap.c:985");
    assert_eq!(
        e_after_free.last().unwrap().flags,
        ENTRY_UNCOMMITTED,
        "heap.c:1004"
    );
    assert!(
        e_after_free[3..]
            .iter()
            .any(|e| e.flags == (ENTRY_LFH | ENTRY_REGION)),
        "heap.c:1033 must have ENTRY_LFH | ENTRY_REGION"
    );

    // 0x12 live allocs -> LFH busy blocks carry ENTRY_LFH | ENTRY_BUSY, exact size & overhead 8
    let live: Vec<_> = (0..0x12)
        .map(|_| heap::alloc(h, 0, sz).expect("live lfh alloc"))
        .collect();
    let e_live = walk_all(h);
    assert!(e_live[0].size <= 0x1000, "heap.c:1061");
    let lfh_busy: Vec<_> = e_live
        .iter()
        .filter(|e| e.flags == (ENTRY_LFH | ENTRY_BUSY))
        .collect();
    assert_eq!(
        lfh_busy.len(),
        0x12,
        "all 0x12 live blocks walked as LFH busy"
    );
    for e in lfh_busy {
        assert_eq!(e.size, sz, "heap.c:1070");
        assert_eq!(e.overhead, 8, "heap.c:1071");
    }
    assert_eq!(
        e_live.last().unwrap().flags,
        ENTRY_UNCOMMITTED,
        "heap.c:1077"
    );
    for p in live {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

// ---------------------------------------------------------------- C9

fn run_block_layout(global_flags: u32, alloc_flags: u32) {
    let h = new_heap(HEAP_NO_SERIALIZE, 0, 0, global_flags);
    // SAFETY: `h` is a live `Heap` header we just created.
    let heap_flags = unsafe { (*(h as *const Heap)).win.flags };
    let padd_flags = HEAP_VALIDATE | HEAP_VALIDATE_ALL | HEAP_VALIDATE_PARAMS;

    let mut extra_size = if global_flags == 0 && alloc_flags == 0 {
        8
    } else {
        ALIGN
    };
    if heap_flags & HEAP_TAIL_CHECKING_ENABLED != 0 {
        extra_size += ALIGN;
    }
    if heap_flags & padd_flags != 0 {
        extra_size += ALIGN;
    }
    let tail_size = if heap_flags & HEAP_TAIL_CHECKING_ENABLED != 0 {
        ALIGN
    } else {
        0
    };

    // heap.c:3006-3045: halving from 0x20000 * PTR - 0x3000 down to >= ALIGN
    let mut alloc_size = 0x20000 * PTR - 0x3000;
    while alloc_size >= ALIGN {
        let p0 = heap::alloc(h, alloc_flags | HEAP_ZERO_MEMORY, alloc_size).expect("p0");
        let p1 = heap::alloc(h, alloc_flags | HEAP_ZERO_MEMORY, alloc_size).expect("p1");
        let p2 = heap::alloc(h, alloc_flags | HEAP_ZERO_MEMORY, alloc_size).expect("p2");

        let align = (p0 as usize) | (p1 as usize) | (p2 as usize);
        assert_eq!(align & (ALIGN - 1), 0, "heap.c:3018 alignment");

        let expect_size = round_up(alloc_size.max(ALIGN) + extra_size, ALIGN);
        let d1 = (p1 as usize).abs_diff(p0 as usize);
        let d2 = (p2 as usize).abs_diff(p1 as usize);
        let diff = d1.min(d2);
        let free_spill = (heap_flags & HEAP_FREE_CHECKING_ENABLED) != 0 && diff >= 0x10_0000;
        if !free_spill {
            assert_eq!(
                diff, expect_size,
                "heap.c:3025 gflags={global_flags:#x} aflags={alloc_flags:#x} size={alloc_size:#x}"
            );
        }
        if tail_size > 0 {
            for p in [p0, p1, p2] {
                // SAFETY: tail bytes follow user data inside the block.
                let tail = unsafe { std::slice::from_raw_parts(p.add(alloc_size), tail_size) };
                assert!(
                    tail.iter().all(|&b| b == 0xab),
                    "heap.c:3026-3028 missing tail"
                );
            }
        }
        assert_eq!(heap::free(h, 0, p2), STATUS_SUCCESS);
        assert_eq!(heap::free(h, 0, p1), STATUS_SUCCESS);
        assert_eq!(heap::free(h, 0, p0), STATUS_SUCCESS);
        if free_spill {
            // heap.c:3039-3044: Wine's delayed-free ring causes subheap spillover here.
            break;
        }

        alloc_size >>= 1;
    }

    // heap.c:3050-3060: between thresholds (0xfe000 on 64-bit) still has tail
    let mid = 0x20000 * PTR - 0x2000;
    let pm = heap::alloc(h, alloc_flags | HEAP_ZERO_MEMORY, mid).expect("mid");
    assert_eq!(pm as usize & (ALIGN - 1), 0);
    if tail_size > 0 {
        // SAFETY: tail bytes inside block.
        let tail = unsafe { std::slice::from_raw_parts(pm.add(mid), tail_size) };
        assert!(tail.iter().all(|&b| b == 0xab), "heap.c:3057");
    }
    assert_eq!(heap::free(h, 0, pm), STATUS_SUCCESS);

    // heap.c:3065-3094: large blocks (>= 0xff000 on 64-bit) are 8*PTR-aligned with no tail
    let mut lsz = 0x20000 * PTR - 0x1000;
    while lsz < 0x40_0000 {
        let p0 = heap::alloc(h, alloc_flags | HEAP_ZERO_MEMORY, lsz).expect("lp0");
        let p1 = heap::alloc(h, alloc_flags, lsz).expect("lp1");
        let p2 = heap::alloc(h, alloc_flags, lsz).expect("lp2");
        assert_eq!(
            ((p0 as usize) | (p1 as usize) | (p2 as usize)) & (8 * PTR - 1),
            0,
            "heap.c:3077"
        );
        // SAFETY: large reservation extends past lsz (rounded to 64 KiB).
        let tail = unsafe { *p0.add(lsz) | *p1.add(lsz) | *p2.add(lsz) };
        assert_eq!(tail, 0, "heap.c:3086 large block must have no tail");
        assert_eq!(heap::free(h, 0, p2), STATUS_SUCCESS);
        assert_eq!(heap::free(h, 0, p1), STATUS_SUCCESS);
        assert_eq!(heap::free(h, 0, p0), STATUS_SUCCESS);
        lsz <<= 1;
    }

    // heap.c:3111-3188: HEAP_ADD_USER_INFO spacing & direct user_ptr[1] layout
    if heap_flags & padd_flags == 0 {
        let sz = 0x1000usize;
        let p0 = heap::alloc(h, 0xc00 | HEAP_ADD_USER_INFO, sz).expect("ui p0");
        let p1 = heap::alloc(h, 0x200 | HEAP_ADD_USER_INFO, sz).expect("ui p1");
        let p2 = heap::alloc(h, HEAP_ADD_USER_INFO, sz).expect("ui p2");

        let expect_size = round_up(sz.max(ALIGN) + extra_size + ALIGN, ALIGN);
        let diff = (p2 as usize)
            .abs_diff(p1 as usize)
            .min((p1 as usize).abs_diff(p0 as usize));
        assert_eq!(
            diff, expect_size,
            "heap.c:3125 gflags={global_flags:#x} aflags={alloc_flags:#x}"
        );

        // SAFETY: padding of ALIGN bytes at p0 + sz + tail_size is zeroed.
        let padd = unsafe { std::slice::from_raw_parts(p0.add(sz + tail_size), ALIGN) };
        assert!(padd.iter().all(|&b| b == 0), "heap.c:3131");

        let (mut uv, mut uf) = (0xdead_beefusize, 0xdead_beefu32);
        assert_eq!(
            heap::get_user_info(h, 0, p0, &mut uv, &mut uf),
            (true, STATUS_SUCCESS)
        );
        assert_eq!((uv, uf), (0, 0xc00), "heap.c:3137-3138");

        assert!(heap::set_user_value(h, 0, p0, 0xdead_beef));
        assert_eq!(
            heap::set_user_flags(h, 0, p0, 0x400, 0x200),
            (true, STATUS_SUCCESS)
        );
        assert_eq!(
            heap::get_user_info(h, 0, p0, &mut uv, &mut uf),
            (true, STATUS_SUCCESS)
        );
        assert_eq!((uv, uf), (0xdead_beef, 0xa00), "heap.c:3164-3165");

        // heap.c:3168-3179: verify user_value lives directly at user_ptr[1] = *(p0 + sz + tail + PTR)
        // SAFETY: inside block's user-info slot.
        unsafe {
            let user_ptr = p0.add(sz + tail_size) as *mut usize;
            assert_eq!(user_ptr.add(1).read(), 0xdead_beef, "heap.c:3169");
            user_ptr.add(1).write(0xdead_bee0);
        }
        assert_eq!(
            heap::get_user_info(h, 0, p0, &mut uv, &mut uf),
            (true, STATUS_SUCCESS)
        );
        assert_eq!(uv, 0xdead_bee0, "heap.c:3177");

        assert_eq!(heap::free(h, 0, p2), STATUS_SUCCESS);
        assert_eq!(heap::free(h, 0, p1), STATUS_SUCCESS);
        assert_eq!(heap::free(h, 0, p0), STATUS_SUCCESS);
    }

    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

/// C9 (`dlls/kernel32/tests/heap.c:2979-3189, 3551, 3563`):
/// Block spacing, tail fills, large-block cutoff, and user-info slot layout across all debug modes.
#[test]
fn c9_block_layout_across_debug_flags() {
    run_block_layout(0, 0);
    run_block_layout(0, HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED);
    run_block_layout(FLG_HEAP_ENABLE_TAIL_CHECK, 0);
    run_block_layout(FLG_HEAP_ENABLE_FREE_CHECK, 0);
    run_block_layout(FLG_HEAP_VALIDATE_PARAMETERS, 0);
    run_block_layout(FLG_HEAP_VALIDATE_ALL, 0);
}

/// C9 (`dlls/kernel32/tests/heap.c:3239-3260`):
/// Corrupted tail fails `HeapValidate`, and when `HEAP_VALIDATE` is set also fails `HeapSize`,
/// `HeapReAlloc`, and `HeapFree`.
#[test]
fn c9_corrupted_tail_caught_by_validate() {
    let h = new_heap(HEAP_VALIDATE, 0, 0, FLG_HEAP_ENABLE_TAIL_CHECK);
    let p = heap::alloc(h, HEAP_ZERO_MEMORY, 17).expect("alloc 17");
    assert!(heap::validate(h, 0, p));
    // SAFETY: tail byte at offset 17.
    let old = unsafe { *p.add(17) };
    assert_eq!(old, 0xab);
    // SAFETY: corrupt tail byte for test.
    unsafe { *p.add(17) = 0xcc };
    assert!(!heap::validate(h, 0, p), "heap.c:3247");
    assert!(
        !heap::validate(h, 0, null()),
        "whole-heap validate catches tail"
    );
    // With HEAP_VALIDATE on the heap: size/realloc/free refuse the corrupted block (heap.c:3250-3259).
    assert_eq!(heap::size(h, 0, p), Err(STATUS_INVALID_PARAMETER));
    assert_eq!(
        // SAFETY: valid live block.
        unsafe { heap::realloc(h, 0, p, 14) },
        Err(STATUS_INVALID_PARAMETER)
    );
    assert_eq!(heap::free(h, 0, p), STATUS_INVALID_PARAMETER);
    // Restore tail and clean up
    // SAFETY: restore tail byte.
    unsafe { *p.add(17) = old };
    assert!(heap::validate(h, 0, p));
    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

/// Step F item 5: `subheap::alloc` and `subheap::resize_in_place` may absorb a `< MIN_BLOCK_SIZE`
/// remainder on a near-`LARGE_MIN` block, producing a valid used block with `block_bytes >= LARGE_MIN`
/// (up to `MAX_USED_BLOCK_SIZE`). `locate`, `size`, `validate`, `realloc`, and `free` must accept it.
#[test]
fn f5_subheap_absorb_past_large_min() {
    let align = 2 * size_of::<usize>();
    let hdr = 8usize;
    let h = new_heap(0, 0, 0, 0);

    // Carve an exact free hole of size (LARGE_MIN - 2*align) + 3*align = LARGE_MIN + align.
    let sz_a = (heap::LARGE_MIN - 2 * align) - hdr;
    let sz_b = 2 * align; // rounds to MIN_BLOCK_SIZE = 3*align
    let a = heap::alloc(h, 0, sz_a).expect("alloc a");
    let b = heap::alloc(h, 0, sz_b).expect("alloc b");
    let fence = heap::alloc(h, 0, align).expect("alloc fence");
    assert_eq!(heap::free(h, 0, a), STATUS_SUCCESS);
    assert_eq!(heap::free(h, 0, b), STATUS_SUCCESS);

    // Allocate block_bytes = LARGE_MIN - align into the LARGE_MIN + align hole:
    // rem = 2*align < MIN_BLOCK_SIZE (3*align) -> absorbed -> used_bytes = LARGE_MIN + align >= LARGE_MIN!
    let sz_c = (heap::LARGE_MIN - align) - hdr;
    let c = heap::alloc(h, 0, sz_c).expect("alloc c absorbing past LARGE_MIN");
    assert_eq!(c, a, "should reuse the carved LARGE_MIN + align hole");
    assert_eq!(heap::size(h, 0, c), Ok(sz_c));
    assert!(heap::validate(h, 0, c));
    assert!(heap::validate(h, 0, null()));
    assert_eq!(walk::check(h), Ok(()));

    // In-place shrink that also absorbs a < MIN_BLOCK_SIZE remainder (keeps used_bytes >= LARGE_MIN).
    let sz_c2 = sz_c - 4;
    // SAFETY: `c` is a live block of `h`.
    let c2 = unsafe { heap::realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, c, sz_c2) }
        .expect("in-place shrink keeping absorbed remainder");
    assert_eq!(c2, c);
    assert_eq!(heap::size(h, 0, c2), Ok(sz_c2));
    assert!(heap::validate(h, 0, c2));
    assert_eq!(walk::check(h), Ok(()));

    assert_eq!(heap::free(h, 0, c2), STATUS_SUCCESS);
    assert_eq!(heap::free(h, 0, fence), STATUS_SUCCESS);
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

/// Step F item 6: concurrent `alloc`/`size`/`validate`/`realloc`/`free`/`compact` on a serialized
/// subheap (including secondary subheaps decommitted during `compact`) must be race-free.
#[test]
fn f6_subheap_concurrent_size_validate_free_compact() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let h = new_heap(0, 0, 0, FLG_HEAP_ENABLE_TAIL_CHECK) as usize;
    let stop = Arc::new(AtomicBool::new(false));
    let mut workers = Vec::new();
    for tid in 0..4usize {
        workers.push(std::thread::spawn(move || {
            let hh = h as *mut u8;
            let mut live: Vec<(*mut u8, usize)> = Vec::new();
            for i in 0..200usize {
                // Mix small and medium blocks (enough to spill into secondary subheaps).
                let sz = if (i + tid) % 13 == 0 {
                    96 * 1024 + (i % 7) * 1024
                } else {
                    32 + ((i * 29 + tid * 17) % 1024)
                };
                let p = heap::alloc(hh, HEAP_ZERO_MEMORY, sz).expect("concurrent subheap alloc");
                assert_eq!(heap::size(hh, 0, p), Ok(sz));
                assert!(heap::validate(hh, 0, p));
                live.push((p, sz));
                if live.len() > 16 {
                    let (q, qsz) = live.swap_remove((i + tid) % live.len());
                    assert_eq!(heap::size(hh, 0, q), Ok(qsz));
                    assert!(heap::validate(hh, 0, q));
                    if i % 3 == 0 {
                        let nsz = qsz + 128;
                        // SAFETY: `q` is owned by this thread.
                        let r = unsafe { heap::realloc(hh, 0, q, nsz) }.expect("realloc");
                        assert_eq!(heap::size(hh, 0, r), Ok(nsz));
                        assert_eq!(heap::free(hh, 0, r), STATUS_SUCCESS);
                    } else {
                        assert_eq!(heap::free(hh, 0, q), STATUS_SUCCESS);
                    }
                }
            }
            for (q, qsz) in live {
                assert_eq!(heap::size(hh, 0, q), Ok(qsz));
                assert_eq!(heap::free(hh, 0, q), STATUS_SUCCESS);
            }
        }));
    }
    let stop_c = stop.clone();
    let compactor = std::thread::spawn(move || {
        let hh = h as *mut u8;
        while !stop_c.load(Ordering::Relaxed) {
            let _ = heap::compact(hh, 0);
            std::thread::yield_now();
        }
    });
    for w in workers {
        w.join().expect("worker panicked");
    }
    stop.store(true, Ordering::Relaxed);
    compactor.join().expect("compactor panicked");

    let hh = h as *mut u8;
    assert_eq!(walk::check(hh), Ok(()));
    assert!(heap::destroy(hh).is_null());
}

/// Step F item 8: `walk::walk` must reject caller-supplied interior subheap payload addresses
/// (both `ENTRY_BUSY` and free `flags == 0`) with `STATUS_INVALID_PARAMETER`.
#[test]
fn f8_walk_rejects_interior_subheap_pointer() {
    let h = new_heap(0, 0, 0, 0);
    let p1 = heap::alloc(h, HEAP_ZERO_MEMORY, 256).expect("alloc p1");
    let p2 = heap::alloc(h, HEAP_ZERO_MEMORY, 256).expect("alloc p2");
    // Fill p1 payload with non-zero bytes so interior reads cannot look like valid headers.
    // SAFETY: p1 is 256 writable bytes.
    unsafe { std::ptr::write_bytes(p1, 0x55, 256) };

    for &(off, flags) in &[
        (16usize, walk::ENTRY_BUSY),
        (32usize, 0u16),
        (16usize, 0x80u16),
        (8usize, walk::ENTRY_BUSY),
    ] {
        // SAFETY: `walk::Entry` is a plain C struct.
        let mut e: walk::Entry = unsafe { std::mem::zeroed() };
        // SAFETY: interior pointer inside `p1`.
        e.data = unsafe { p1.add(off) };
        e.flags = flags;
        assert_eq!(
            // SAFETY: testing invalid interior pointer rejection.
            unsafe { walk::walk(h, &mut e) },
            STATUS_INVALID_PARAMETER,
            "interior used offset={off} flags={flags:#x} must fail"
        );
    }

    // Free p1 (between subheap start and p2) and test interior pointer inside the free block.
    assert_eq!(heap::free(h, 0, p1), STATUS_SUCCESS);
    for &(off, flags) in &[(48usize, 0u16), (48usize, walk::ENTRY_BUSY)] {
        // SAFETY: `walk::Entry` is a plain C struct.
        let mut e: walk::Entry = unsafe { std::mem::zeroed() };
        // SAFETY: interior pointer inside the freed p1 region.
        e.data = unsafe { p1.add(off) };
        e.flags = flags;
        assert_eq!(
            // SAFETY: testing invalid interior pointer rejection.
            unsafe { walk::walk(h, &mut e) },
            STATUS_INVALID_PARAMETER,
            "interior free offset={off} flags={flags:#x} must fail"
        );
    }

    // Legitimate walk still succeeds end-to-end.
    assert_eq!(walk::check(h), Ok(()));
    assert_eq!(heap::free(h, 0, p2), STATUS_SUCCESS);
    assert!(heap::destroy(h).is_null());
}

/// Step F item 9: O(1) `subheap::validate_ptr` validates many blocks cleanly and rejects
/// corrupted immediate neighbour metadata (bad back-pointer on `BF_PREV_FREE`, bogus
/// `BF_PREV_FREE` on the following block).
#[test]
fn f9_validate_ptr_o1_and_neighbor_checks() {
    let h = new_heap(0, 0, 0, FLG_HEAP_ENABLE_TAIL_CHECK);
    let mut ptrs = Vec::with_capacity(512);
    for i in 0..512usize {
        ptrs.push(heap::alloc(h, 0, 48 + (i % 5) * 16).expect("alloc"));
    }
    // Free every 3rd block so surviving blocks have both preceding and following free/used neighbors.
    let mut live = Vec::new();
    for (i, p) in ptrs.into_iter().enumerate() {
        if i % 3 == 0 {
            assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
        } else {
            live.push(p);
        }
    }
    for &p in &live {
        assert!(heap::validate(h, 0, p));
    }

    // Pick a live block whose preceding block was freed (index 1, after freed index 0):
    // corrupt its preceding free block's trailing back-pointer at `(p - 8) - PTR`.
    let p_after_free = live[0];
    let back_slot = (p_after_free as usize - 8 - size_of::<usize>()) as *mut usize;
    // SAFETY: committed memory inside the preceding free block.
    let orig_back = unsafe { *back_slot };
    // SAFETY: corrupt back-pointer for test.
    unsafe { *back_slot = orig_back.wrapping_add(0x40) };
    assert!(
        !heap::validate(h, 0, p_after_free),
        "corrupted prev-free back-pointer must fail validate_ptr"
    );
    // SAFETY: restore back-pointer.
    unsafe { *back_slot = orig_back };
    assert!(heap::validate(h, 0, p_after_free));

    // Pick a live block followed immediately by another live block (original index 1 followed by index 2):
    // set BF_PREV_FREE (0x02) on the following block's flags byte (`hdr + 7`).
    let next_live = live[1];
    let next_flags = (next_live as usize - 8 + 7) as *mut u8;
    // SAFETY: committed SubBlock flags byte.
    let orig_flags = unsafe { *next_flags };
    // SAFETY: inject bogus BF_PREV_FREE on following block.
    unsafe { *next_flags = orig_flags | 0x02 };
    assert!(
        !heap::validate(h, 0, p_after_free),
        "bogus BF_PREV_FREE on next block must fail validate_ptr"
    );
    // SAFETY: restore flags byte.
    unsafe { *next_flags = orig_flags };
    assert!(heap::validate(h, 0, p_after_free));

    for p in live {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

/// Step G: a corrupted used block with `tail_or_hi < heap.tail()` on a `HEAP_TAIL_CHECKING_ENABLED`
/// heap must fail both `validate_ptr` and `validate_all` (`Err(38)`) without reading past the
/// block or past committed memory into uncommitted pages.
#[test]
fn g_validate_rejects_tail_or_hi_below_tail() {
    let h = new_heap(0, 0x10000, 0x10000, FLG_HEAP_ENABLE_TAIL_CHECK);
    // SAFETY: `h` is a live `Heap` header we just created.
    let heap_flags = unsafe { (*(h as *const Heap)).win.flags };
    assert_ne!(
        heap_flags & HEAP_TAIL_CHECKING_ENABLED,
        0,
        "heap must have HEAP_TAIL_CHECKING_ENABLED"
    );
    // Fill the fixed 64 KiB subheap right up to the end of committed memory.
    let mut ptrs = Vec::new();
    for sz in [
        0x8000usize,
        0x4000,
        0x2000,
        0x1000,
        0x400,
        0x100,
        0x40,
        0x10,
    ] {
        while let Ok(p) = heap::alloc(h, 0, sz) {
            ptrs.push(p);
        }
    }
    let last = *ptrs.last().expect("allocated at least one block");
    assert!(heap::validate(h, 0, last));
    assert_eq!(walk::check(h), Ok(()));

    // Corrupt `SubBlock::tail_or_hi` (u16 at header offset +2, i.e., `last - 8 + 2`) to 0.
    let tail_slot = (last as usize - 8 + 2) as *mut u16;
    // SAFETY: `last - 8` is the committed SubBlock header of `last`.
    let orig_tail = unsafe { *tail_slot };
    assert!(
        orig_tail as usize >= 2 * size_of::<usize>(),
        "well-formed tail-checked block has tail_or_hi >= ALIGN"
    );
    // SAFETY: corrupt `tail_or_hi` to 0 for test.
    unsafe { *tail_slot = 0 };

    assert!(
        !heap::validate(h, 0, last),
        "validate_ptr must reject tail_or_hi < heap.tail() without faulting"
    );
    assert!(
        !heap::validate(h, 0, null()),
        "whole-heap validate must reject tail_or_hi < heap.tail()"
    );
    assert_eq!(walk::check(h), Err(38));

    // Restore header and verify everything cleans up.
    // SAFETY: restore original `tail_or_hi`.
    unsafe { *tail_slot = orig_tail };
    assert!(heap::validate(h, 0, last));
    assert_eq!(walk::check(h), Ok(()));
    for p in ptrs {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

/// Step I: corrupting a trailing free block's size past `commit_end` must
/// not cause forward coalesce in `subheap::free` or `subheap::resize_in_place` to merge with it,
/// corrupt free lists, or write past `commit_end`.
#[test]
fn i_corrupted_next_free_not_merged_past_commit_end() {
    // Part 1: forward coalesce in `subheap::free`.
    let h = new_heap(0, 0x10000, 0x10000, FLG_HEAP_ENABLE_FREE_CHECK);
    let mut ptrs = Vec::new();
    for sz in [
        0x8000usize,
        0x4000,
        0x2000,
        0x1000,
        0x400,
        0x100,
        0x40,
        0x10,
    ] {
        while let Ok(p) = heap::alloc(h, 0, sz) {
            ptrs.push(p);
        }
    }
    assert!(ptrs.len() >= 2, "need at least two trailing blocks A and B");
    let a = ptrs[ptrs.len() - 2];
    let b = ptrs[ptrs.len() - 1];
    assert!(a < b);

    let a_size_lo_ptr = (a as usize - 8) as *const u16;
    let a_size_hi_ptr = (a as usize - 8 + 2) as *const u16;
    // SAFETY: `a - 8` is the committed SubBlock header of `a`.
    let orig_a_size_lo = unsafe { *a_size_lo_ptr };

    // Free B so it becomes the trailing free block right before `commit_end`.
    assert_eq!(heap::free(h, 0, b), STATUS_SUCCESS);
    let b_size_lo_ptr = (b as usize - 8) as *mut u16;
    let b_size_hi_ptr = (b as usize - 8 + 2) as *mut u16;
    let b_kind_ptr = (b as usize - 8 + 6) as *const u8;
    // SAFETY: `b - 8` is the committed SubBlock header of freed block `b`.
    let orig_b_kind = unsafe { *b_kind_ptr };
    assert_eq!(orig_b_kind, b'F', "freed B must carry KIND_FREE");

    // Corrupt B's free-block size (`size_lo` + `tail_or_hi`) well past `commit_end` (0x10000).
    // SAFETY: `b - 8` is committed memory inside `h`; intentionally corrupting header for test.
    unsafe {
        *b_size_lo_ptr = 0x1000;
        *b_size_hi_ptr = 0x0001;
    }

    // Free A: must NOT merge with corrupted B, must not panic/fault or write past `commit_end`.
    assert_eq!(heap::free(h, 0, a), STATUS_SUCCESS);
    // SAFETY: `a - 8` is the committed SubBlock header of freed block `a`.
    let (after_a_lo, after_a_hi) = unsafe { (*a_size_lo_ptr, *a_size_hi_ptr) };
    assert_eq!(
        (after_a_lo, after_a_hi),
        (orig_a_size_lo, 0),
        "free(A) must not coalesce with corrupted next free block B"
    );
    // SAFETY: `b - 8` is committed memory inside `h`.
    let after_b_kind = unsafe { *b_kind_ptr };
    assert_eq!(
        after_b_kind, b'F',
        "corrupted B header must not be overwritten by merged free fill"
    );
    assert!(
        walk::check(h).is_err(),
        "walk::check must report the corruption"
    );
    assert!(heap::destroy(h).is_null());

    // Part 2: forward merge in `subheap::resize_in_place` (grow-in-place into corrupted B).
    let h2 = new_heap(0, 0x10000, 0x10000, FLG_HEAP_ENABLE_FREE_CHECK);
    let mut ptrs2 = Vec::new();
    for sz in [
        0x8000usize,
        0x4000,
        0x2000,
        0x1000,
        0x400,
        0x100,
        0x40,
        0x10,
    ] {
        while let Ok(p) = heap::alloc(h2, 0, sz) {
            ptrs2.push(p);
        }
    }
    let a2 = ptrs2[ptrs2.len() - 2];
    let b2 = ptrs2[ptrs2.len() - 1];
    let orig_a2_sz = heap::size(h2, 0, a2).expect("size of a2");
    assert_eq!(heap::free(h2, 0, b2), STATUS_SUCCESS);
    // Corrupt B2's free-block size past `commit_end`.
    // SAFETY: `b2 - 8` is committed memory inside `h2`; intentionally corrupting header for test.
    unsafe {
        *((b2 as usize - 8) as *mut u16) = 0x1000;
        *((b2 as usize - 8 + 2) as *mut u16) = 0x0001;
    }
    // Growing A2 in place into corrupted B2 must be refused cleanly.
    // SAFETY: `a2` is a live block of `h2`.
    let grow = unsafe { heap::realloc(h2, HEAP_REALLOC_IN_PLACE_ONLY, a2, orig_a2_sz + 0x20) };
    assert_eq!(
        grow,
        Err(STATUS_NO_MEMORY),
        "resize_in_place must refuse to merge with corrupted next free block B2"
    );
    assert_eq!(heap::size(h2, 0, a2), Ok(orig_a2_sz));
    assert_eq!(walk::check(h2), Err(26));
    assert!(heap::destroy(h2).is_null());
}

/// Step J2 (`dlls/kernel32/tests/heap.c:2979-3045, 3536-3566`):
/// Replays Wine's `test_block_layout` halving loop (`0x20000 * PTR - 0x3000` down to `1`, three
/// allocs per size, freed in `p2, p1, p0` order, breaking on `diff != expect_size`) across every
/// global/alloc flag combination `test_child_heap` runs, asserting the exact pass / `todo_wine`
/// break outcome Wine's `heap.c` gives (including the delayed-free `pending_free` spill at
/// `size 0x3f40` under `HEAP_FREE_CHECKING_ENABLED`, and `todo_wine` at `size 0xf` under `gflags=0`).
/// Also exercises `pending_free` ring wrap-around (`MAX_FREE_PENDING = 1024`), double-free
/// rejection, and use-after-free detection.
#[test]
fn j1_block_layout_and_pending_free_match_wine() {
    #[derive(Debug, PartialEq, Eq)]
    enum Outcome {
        AllPass,
        TodoBreak { size: usize, min_diff: usize },
    }

    let cases: &[(u32, u32, Outcome)] = &[
        // gflags=0: MIN_BLOCK_SIZE = 3*ALIGN gives diff 0x30 vs exp 0x20 at size 0xf,
        // covered by `todo_wine_if(!global_flags && alloc_size < ALIGN)` (heap.c:3023).
        (
            0,
            0,
            Outcome::TodoBreak {
                size: 0xf,
                min_diff: 3 * ALIGN,
            },
        ),
        (
            0,
            HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED,
            Outcome::TodoBreak {
                size: 0xf,
                min_diff: 3 * ALIGN,
            },
        ),
        // gflags=0x10 (TAIL only, no FREE_CHECK -> no pending_free): passes all sizes down to 1.
        (FLG_HEAP_ENABLE_TAIL_CHECK, 0, Outcome::AllPass),
        (
            FLG_HEAP_ENABLE_TAIL_CHECK,
            HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED,
            Outcome::AllPass,
        ),
        // gflags=0x20 (FREE_CHECK), 0x40 (VALIDATE_PARAMS), 0x80 (VALIDATE_ALL):
        // pending_free keeps freed blocks out of reuse, so size 0x3f40 spills into a new subheap
        // (diff >= 0x100000), hitting `todo_wine_if((heap_flags & HEAP_FREE_CHECKING_ENABLED) && diff >= 0x100000)`.
        (
            FLG_HEAP_ENABLE_FREE_CHECK,
            0,
            Outcome::TodoBreak {
                size: 0x3f40,
                min_diff: 0x10_0000,
            },
        ),
        (
            FLG_HEAP_ENABLE_FREE_CHECK,
            HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED,
            Outcome::TodoBreak {
                size: 0x3f40,
                min_diff: 0x10_0000,
            },
        ),
        (
            FLG_HEAP_VALIDATE_PARAMETERS,
            0,
            Outcome::TodoBreak {
                size: 0x3f40,
                min_diff: 0x10_0000,
            },
        ),
        (
            FLG_HEAP_VALIDATE_PARAMETERS,
            HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED,
            Outcome::TodoBreak {
                size: 0x3f40,
                min_diff: 0x10_0000,
            },
        ),
        (
            FLG_HEAP_VALIDATE_ALL,
            0,
            Outcome::TodoBreak {
                size: 0x3f40,
                min_diff: 0x10_0000,
            },
        ),
        (
            FLG_HEAP_VALIDATE_ALL,
            HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED,
            Outcome::TodoBreak {
                size: 0x3f40,
                min_diff: 0x10_0000,
            },
        ),
    ];
    let padd_flags = HEAP_VALIDATE | HEAP_VALIDATE_ALL | HEAP_VALIDATE_PARAMS;

    for &(global_flags, alloc_flags, ref want) in cases {
        let h = new_heap(HEAP_NO_SERIALIZE, 0, 0, global_flags);
        // SAFETY: `h` is a live `Heap` header we just created.
        let heap_flags = unsafe { (*(h as *const Heap)).win.flags };

        let mut extra_size = if global_flags == 0 && alloc_flags == 0 {
            8
        } else {
            ALIGN
        };
        if heap_flags & HEAP_TAIL_CHECKING_ENABLED != 0 {
            extra_size += ALIGN;
        }
        if heap_flags & padd_flags != 0 {
            extra_size += ALIGN;
        }

        let mut got = Outcome::AllPass;
        let mut alloc_size = 0x20000 * PTR - 0x3000;
        while alloc_size > 0 {
            let p0 = heap::alloc(h, alloc_flags | HEAP_ZERO_MEMORY, alloc_size).expect("p0");
            let p1 = heap::alloc(h, alloc_flags | HEAP_ZERO_MEMORY, alloc_size).expect("p1");
            let p2 = heap::alloc(h, alloc_flags | HEAP_ZERO_MEMORY, alloc_size).expect("p2");

            let expect_size = round_up(alloc_size.max(ALIGN) + extra_size, ALIGN);
            let diff = (p1 as usize)
                .abs_diff(p0 as usize)
                .min((p2 as usize).abs_diff(p1 as usize));
            let todo_wine = (global_flags == 0 && alloc_size < ALIGN)
                || ((heap_flags & HEAP_FREE_CHECKING_ENABLED) != 0 && diff >= 0x10_0000);

            assert_eq!(heap::free(h, 0, p2), STATUS_SUCCESS);
            assert_eq!(heap::free(h, 0, p1), STATUS_SUCCESS);
            assert_eq!(heap::free(h, 0, p0), STATUS_SUCCESS);

            if diff != expect_size {
                assert!(
                    todo_wine,
                    "heap.c:3025 unexpected non-todo failure gflags={global_flags:#x} hflags={heap_flags:#x} aflags={alloc_flags:#x} size={alloc_size:#x}: got diff {diff:#x} exp {expect_size:#x}"
                );
                got = Outcome::TodoBreak {
                    size: alloc_size,
                    min_diff: diff,
                };
                break;
            } else {
                assert!(
                    !todo_wine,
                    "heap.c:3025 unexpected pass inside todo_wine gflags={global_flags:#x} aflags={alloc_flags:#x} size={alloc_size:#x}"
                );
            }
            alloc_size >>= 1;
        }

        match (want, &got) {
            (Outcome::AllPass, Outcome::AllPass) => {}
            (
                Outcome::TodoBreak {
                    size: ws,
                    min_diff: wd,
                },
                Outcome::TodoBreak {
                    size: gs,
                    min_diff: gd,
                },
            ) => {
                assert_eq!(
                    *gs, *ws,
                    "gflags={global_flags:#x} aflags={alloc_flags:#x}: broke at {gs:#x}, expected {ws:#x}"
                );
                assert!(
                    *gd >= *wd,
                    "gflags={global_flags:#x} aflags={alloc_flags:#x}: diff {gd:#x} < {wd:#x}"
                );
            }
            _ => panic!(
                "gflags={global_flags:#x} aflags={alloc_flags:#x}: got {got:?}, expected {want:?}"
            ),
        }

        assert_eq!(walk::check(h), Ok(()));
        assert!(heap::destroy(h).is_null());
    }

    // Verify `pending_free` ring semantics directly: delayed free keeps blocks out of reuse for
    // MAX_FREE_PENDING (1024) frees, fills from offset 0 with 0xfeeefeee, rejects double-free and
    // per-pointer validate, catches UAF in whole-heap validate, and evicts on the 1025th free.
    let h = new_heap(0, 0, 0, FLG_HEAP_ENABLE_FREE_CHECK);
    let first = heap::alloc(h, 0, 64).expect("first");
    let live = heap::alloc(h, 0, 64).expect("live");
    assert_eq!(heap::free(h, 0, first), STATUS_SUCCESS);
    // Double free and per-pointer validate must reject a pending `KIND_DEAD` block.
    assert_eq!(heap::free(h, 0, first), STATUS_INVALID_PARAMETER);
    assert!(!heap::validate(h, 0, first));
    // Live neighbour right next to a `KIND_DEAD` block must still validate cleanly.
    assert!(heap::validate(h, 0, live));
    // Entire user area (including offset 0) is filled with 0xfeeefeee.
    // SAFETY: `first` is a committed `KIND_DEAD` block still held in `pending_free`.
    let word0 = unsafe { (first as *const u32).read() };
    assert_eq!(word0, 0xfeee_feee, "dead block filled from offset 0");
    // Use-after-free write at offset 0 is caught by whole-heap validate.
    // SAFETY: intentional UAF write into committed `KIND_DEAD` block.
    unsafe { *first = 0x42 };
    assert!(!heap::validate(h, 0, null()), "UAF in dead block caught");
    // SAFETY: restore fill byte.
    unsafe { *first = 0xee };
    assert!(heap::validate(h, 0, null()));
    // HeapWalk sees the `KIND_DEAD` block as ENTRY_BUSY (matching Wine `heap.c:2440-2474`) and
    // completes cleanly.
    {
        let mut e = empty_entry();
        let mut saw_first = false;
        loop {
            // SAFETY: `e` is a valid writable `walk::Entry`.
            let st = unsafe { walk::walk(h, &raw mut e) };
            if st == STATUS_NO_MORE_ENTRIES {
                break;
            }
            assert_eq!(st, STATUS_SUCCESS, "walk over KIND_DEAD failed");
            if e.data == first {
                assert_ne!(e.flags & ENTRY_BUSY, 0, "KIND_DEAD walked as ENTRY_BUSY");
                saw_first = true;
            }
        }
        assert!(saw_first, "walk must visit pending KIND_DEAD block");
    }

    // Fill the remaining 1023 slots of the 1024-entry ring: `first` must not be reused yet.
    for _ in 0..1023 {
        let p = heap::alloc(h, 0, 64).expect("fill ring");
        assert_ne!(p, first, "pending block must not be reused before eviction");
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    // One more free evicts `first` from the ring and really frees it; the very next 64-byte
    // allocation should reuse `first` (from the segregated free list), and whole-heap check stays OK.
    let evictor = heap::alloc(h, 0, 64).expect("evictor");
    assert_eq!(heap::free(h, 0, evictor), STATUS_SUCCESS);
    assert_eq!(walk::check(h), Ok(()));
    let reused = heap::alloc(h, 0, 64).expect("reused");
    assert_eq!(reused, first, "evicted block must become reusable");
    assert_eq!(heap::free(h, 0, reused), STATUS_SUCCESS);
    assert_eq!(heap::free(h, 0, live), STATUS_SUCCESS);
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

/// Step J item 2 (`dlls/kernel32/tests/heap.c:3460-3500`, line 3496):
/// After filling a block through `round_up(size + 1, PTR)` with `0xcc` and freeing it, a
/// subsequent `HEAP_ZERO_MEMORY` allocation of `size + 1` bytes must zero the `PTR`-alignment
/// slack past `size + 1` across every path: cold small (Subheap), warm small (LFH/slab),
/// medium (Subheap), and large (`lcache` reuse at 1 MiB+1 and 2 MiB+1).
#[test]
fn j2_heap_tail_zeroing_across_all_paths() {
    let check_tail = |h: *mut u8, tail_check: bool, size: usize| {
        let req = size + 1;
        let size_aligned = round_up(req, PTR);

        let p1 = heap::alloc(h, 0, req).expect("p1 alloc");
        // SAFETY: block holds at least `round_up(req, PTR)` writable bytes.
        unsafe { std::ptr::write_bytes(p1, 0xcc, size_aligned) };
        assert_eq!(heap::free(h, 0, p1), STATUS_SUCCESS);

        let p2 = heap::alloc(h, HEAP_ZERO_MEMORY, req).expect("p2 zero alloc");
        let mut v = 0usize;
        let n = size_aligned - size;
        // SAFETY: `p2 + size..p2 + size_aligned` is inside the allocated block; `n <= PTR`.
        unsafe {
            std::ptr::copy_nonoverlapping(p2.add(size), (&raw mut v).cast::<u8>(), n);
        }
        let mut expected = 0usize;
        if n > 1 && req < heap::LARGE_MIN && tail_check {
            // SAFETY: writing `n - 1 < PTR` tail-check bytes into local `expected`.
            unsafe {
                std::ptr::write_bytes((&raw mut expected).cast::<u8>().add(1), 0xab, n - 1);
            }
        }
        assert_eq!(
            v, expected,
            "heap.c:3496 tail_check={tail_check} size={size}: got {v:#x}, expected {expected:#x}"
        );
        assert_eq!(heap::free(h, 0, p2), STATUS_SUCCESS);
    };

    // Normal growable heap (matching GetProcessHeap(), heap_flags = 0): exercises Subheap cold
    // small, Subheap medium, and `lcache` large-block reuse at 1 MiB+1 and 2 MiB+1.
    let h = new_heap(0, 0, 0, 0);
    let mut size = 1usize;
    while size <= 2 * 1024 * 1024 {
        check_tail(h, false, size);
        size *= 2;
    }

    // Explicitly warm a small class (> 0x11 allocs) so the LFH / slab + thread-cache fast path
    // is exercised as well.
    let warm: Vec<_> = (0..0x20)
        .map(|_| heap::alloc(h, 0, 33).expect("warm lfh"))
        .collect();
    for p in warm {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    check_tail(h, false, 32);

    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());

    // Tail-checked heap (`FLG_HEAP_ENABLE_TAIL_CHECK`): slack bytes past `size + 1` carry `0xab`
    // below `LARGE_MIN` and `0x00` for large blocks.
    let ht = new_heap(0, 0, 0, FLG_HEAP_ENABLE_TAIL_CHECK);
    for size in [1usize, 16, 1024, 32768, 1024 * 1024, 2 * 1024 * 1024] {
        check_tail(ht, true, size);
    }
    assert_eq!(walk::check(ht), Ok(()));
    assert!(heap::destroy(ht).is_null());
}
