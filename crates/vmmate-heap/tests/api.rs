// Semantics of every export against the behaviour Wine 11.0's heap.c implements (and its tests
// encode for Windows): sizes, flags, realloc, invalid pointers and handles, user info, walk,
// validate, fixed heaps, debug fills, information classes.

mod common;

use std::ptr::null_mut;

use vmmate_heap::heap;
use vmmate_heap::walk::{self, Entry, Region};
use vmmate_heap::*;

fn new_heap(flags: u32, init: usize, max: usize) -> *mut u8 {
    common::init();
    let h = heap::create(flags, null_mut(), max, init, 0);
    assert!(!h.is_null());
    h
}

fn a(h: *mut u8, f: u32, n: usize) -> *mut u8 {
    heap::alloc(h, f, n).unwrap_or_else(|s| panic!("alloc {n}: {s:#x}"))
}

fn sz(h: *mut u8, p: *const u8) -> usize {
    heap::size(h, 0, p).unwrap_or(usize::MAX)
}

fn fill(p: *mut u8, n: usize, seed: u8) {
    for i in 0..n {
        // SAFETY: p has n bytes.
        unsafe { *p.add(i) = seed.wrapping_add(i as u8) };
    }
}

fn check(p: *const u8, n: usize, seed: u8) -> bool {
    // SAFETY: p has n bytes.
    (0..n).all(|i| unsafe { *p.add(i) } == seed.wrapping_add(i as u8))
}

const SIZES: [usize; 22] = [
    0,
    1,
    7,
    8,
    15,
    16,
    17,
    100,
    255,
    256,
    257,
    1000,
    4095,
    4096,
    8191,
    16384,
    16385,
    40000,
    100_000,
    0xfe000,
    0x100000,
    3 << 20,
];

#[test]
fn sizes_are_exact_and_blocks_hold_their_data() {
    let h = new_heap(0, 0, 0);
    let ptrs: Vec<_> = SIZES.iter().map(|&n| (a(h, 0, n), n)).collect();
    for (i, &(p, n)) in ptrs.iter().enumerate() {
        assert_eq!(p as usize % 16, 0, "alignment of {n}");
        assert_eq!(sz(h, p), n);
        fill(p, n, i as u8);
    }
    for (i, &(p, n)) in ptrs.iter().enumerate() {
        assert!(check(p, n, i as u8), "data of {n}");
        assert!(heap::validate(h, 0, p));
    }
    assert_eq!(walk::check(h), Ok(()));
    for &(p, _) in &ptrs {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

#[test]
fn zero_memory_zeroes_reused_blocks() {
    let h = new_heap(0, 0, 0);
    for &n in &SIZES[..19] {
        let p = a(h, 0, n);
        fill(p, n, 0x5a);
        heap::free(h, 0, p);
        let q = a(h, HEAP_ZERO_MEMORY, n);
        // SAFETY: q has n bytes.
        assert!((0..n).all(|i| unsafe { *q.add(i) } == 0), "size {n}");
        heap::free(h, 0, q);
    }
    heap::destroy(h);
}

#[test]
fn invalid_pointers_are_refused() {
    let h = new_heap(0, 0, 0);
    let h2 = new_heap(0, 0, 0);
    let p = a(h, 0, 32);
    let m = a(h, 0, 50_000);
    let l = a(h, 0, 2 << 20);
    let mut x = 0u64;
    let stack = &mut x as *mut u64 as *mut u8;
    for bad in [
        stack,
        3usize as *mut u8,
        0x10 as *mut u8,
        p.wrapping_add(16),
        m.wrapping_add(16),
        l.wrapping_add(16),
        h,
        h.wrapping_add(0x100),
    ] {
        assert_eq!(
            heap::free(h, 0, bad),
            STATUS_INVALID_PARAMETER,
            "free {bad:p}"
        );
        assert_eq!(heap::size(h, 0, bad), Err(STATUS_INVALID_PARAMETER));
        assert!(!heap::validate(h, 0, bad));
        assert_eq!(realloc(h, 0, bad, 10), Err(STATUS_INVALID_PARAMETER));
    }
    // another heap's blocks
    for q in [p, m, l] {
        assert_eq!(heap::free(h2, 0, q), STATUS_INVALID_PARAMETER);
        assert_eq!(heap::size(h2, 0, q), Err(STATUS_INVALID_PARAMETER));
        assert!(!heap::validate(h2, 0, q));
    }
    // double frees
    for q in [p, m, l] {
        assert_eq!(heap::free(h, 0, q), STATUS_SUCCESS);
        assert_eq!(heap::free(h, 0, q), STATUS_INVALID_PARAMETER);
        assert_eq!(heap::size(h, 0, q), Err(STATUS_INVALID_PARAMETER));
    }
    heap::destroy(h);
    heap::destroy(h2);
}

#[test]
fn invalid_handles_are_refused() {
    common::init();
    let mut x = [0u8; 4096];
    let bogus = ((x.as_mut_ptr() as usize + 127) & !127) as *mut u8;
    assert_eq!(heap::alloc(bogus, 0, 10), Err(STATUS_INVALID_HANDLE));
    assert_eq!(heap::alloc(null_mut(), 0, 10), Err(STATUS_INVALID_HANDLE));
    assert_eq!(heap::destroy(bogus), bogus);
    assert!(!heap::validate(bogus, 0, std::ptr::null()));
    assert!(!heap::lock(bogus));
    assert!(!heap::is_ours(bogus));
    let process = common::init();
    assert_eq!(
        heap::destroy(process),
        process,
        "the process heap is never destroyed"
    );
    let h = new_heap(0, 0, 0);
    assert!(heap::destroy(h).is_null());
    assert_eq!(heap::destroy(h), h, "destroyed twice");
    assert!(!heap::is_ours(h));
}

#[test]
fn realloc_grows_shrinks_and_moves_between_kinds() {
    let h = new_heap(0, 0, 0);
    let mut p = a(h, 0, 10);
    fill(p, 10, 3);
    let mut n = 10;
    for next in [
        20,
        300,
        5000,
        20000,
        70_000,
        2 << 20,
        3 << 20,
        50_000,
        900,
        16,
        0,
        40,
    ] {
        p = realloc(h, 0, p, next).unwrap();
        assert_eq!(sz(h, p), next);
        assert!(check(p, n.min(next), 3), "{n} -> {next}");
        fill(p, next, 3);
        n = next;
    }
    heap::free(h, 0, p);
    // zeroing the grown part
    let p = a(h, 0, 100);
    fill(p, 100, 9);
    let q = realloc(h, HEAP_ZERO_MEMORY, p, 20000).unwrap();
    assert!(check(q, 100, 9));
    // SAFETY: q has 20000 bytes.
    assert!((100..20000).all(|i| unsafe { *q.add(i) } == 0));
    heap::free(h, 0, q);
    heap::destroy(h);
}

#[test]
fn realloc_in_place_only() {
    let h = new_heap(0, 0, 0);
    let p = a(h, 0, 100);
    let _p_blocker = a(h, 0, 100);
    fill(p, 100, 1);
    // within block's 112-byte allocation (8-byte header + 104 bytes data): in place
    assert_eq!(realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, p, 104), Ok(p));
    // shrinking stays in place when asked (splits off tail into free block)
    assert_eq!(realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, p, 20), Ok(p));
    assert_eq!(sz(h, p), 20);
    // growing past the blocker cannot
    assert_eq!(
        realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, p, 1000),
        Err(STATUS_NO_MEMORY)
    );
    assert_eq!(sz(h, p), 20, "a failed in-place realloc leaves the block");
    assert!(check(p, 20, 1));
    // a medium block grows into free units behind it, shrinks in place
    let m = a(h, 0, 20000);
    assert_eq!(realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, m, 30000), Ok(m));
    assert_eq!(realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, m, 17000), Ok(m));
    assert_eq!(sz(h, m), 17000);
    let blocker = a(h, 0, 20000);
    let _ = blocker;
    // large: in place within the reservation
    let l = a(h, 0, 2 << 20);
    assert_eq!(
        realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, l, (2 << 20) + 100),
        Ok(l)
    );
    assert_eq!(realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, l, 1 << 20), Ok(l));
    assert_eq!(
        realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, l, 8 << 20),
        Err(STATUS_NO_MEMORY)
    );
    heap::destroy(h);
}

#[test]
fn realloc_null_and_huge() {
    let h = new_heap(0, 0, 0);
    assert_eq!(realloc(h, 0, null_mut(), 10), Ok(null_mut()));
    let p = a(h, 0, 10);
    assert_eq!(realloc(h, 0, p, usize::MAX - 100), Err(STATUS_NO_MEMORY));
    assert_eq!(heap::alloc(h, 0, usize::MAX), Err(STATUS_NO_MEMORY));
    assert_eq!(heap::alloc(h, 0, usize::MAX / 2), Err(STATUS_NO_MEMORY));
    assert_eq!(sz(h, p), 10);
    heap::destroy(h);
}

#[test]
fn in_place_shrink_keeps_size_and_user_value_inside_the_block() {
    let h = new_heap(0, 0, 0);
    let p = a(h, 0, 16384);
    let q = a(h, 0, 16384);
    // a shrink whose slack does not fit the slot metadata: in place it must fail or keep exact size
    match realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, p, 14328) {
        Ok(r) => {
            assert_eq!(r, p);
            assert_eq!(sz(h, p), 14328);
        }
        Err(e) => {
            assert_eq!(e, STATUS_NO_MEMORY);
            assert_eq!(sz(h, p), 16384);
        }
    }
    let (mut uv, mut uf) = (0usize, 0u32);
    let _ = heap::get_user_info(h, 0, p, &mut uv, &mut uf);
    assert_eq!(uf & HEAP_ADD_USER_INFO, 0);
    // SAFETY: q is a live 16384-byte block next to p.
    unsafe { q.write_bytes(0x5a, 16384) };
    heap::set_user_value(h, 0, p, 0xdead_beef);
    // SAFETY: as above.
    assert!((0..16384).all(|i| unsafe { *q.add(i) } == 0x5a));
    for n in (0..=16384).rev().step_by(97) {
        let r = a(h, 0, 16384);
        if let Ok(s) = realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, r, n) {
            assert_eq!(sz(h, s), n);
        }
        heap::free(h, 0, r);
    }
    heap::free(h, 0, p);
    heap::free(h, 0, q);
    assert_eq!(walk::check(h), Ok(()));
    heap::destroy(h);
}

#[test]
fn empty_secondary_segments_stay_reserved_and_are_reused() {
    let h = new_heap(0, 0, 0);
    let first: Vec<_> = (0..48).map(|_| a(h, 0, 60_000)).collect();
    for &p in &first {
        heap::free(h, 0, p);
    }
    // a stale pointer into an emptied secondary segment is refused, not a fault
    assert!(heap::size(h, 0, first[47]).is_err());
    assert!(heap::free(h, 0, first[47]) != STATUS_SUCCESS);
    assert_eq!(walk::check(h), Ok(()));
    let again: Vec<_> = (0..48).map(|_| a(h, 0, 60_000)).collect();
    assert!(
        again.iter().any(|p| first.contains(p)),
        "the kept segment is reused"
    );
    for &p in &again {
        heap::free(h, 0, p);
    }
    heap::destroy(h);
}

#[test]
fn user_info_values_and_flags() {
    let h = new_heap(0, 0, 0);
    for &n in &[0usize, 5, 100, 16384 - 32, 16384, 30000, 2 << 20] {
        let p = a(h, HEAP_ADD_USER_INFO | 0x200, n);
        assert_eq!(sz(h, p), n);
        let (mut uv, mut uf) = (0usize, 0u32);
        assert_eq!(
            heap::get_user_info(h, 0, p, &mut uv, &mut uf),
            (true, STATUS_SUCCESS)
        );
        assert_eq!((uv, uf), (0, 0x200), "size {n}");
        assert!(heap::set_user_value(h, 0, p, 0xdead_beef));
        assert_eq!(
            heap::set_user_flags(h, 0, p, 0x200, 0x400),
            (true, STATUS_SUCCESS)
        );
        assert_eq!(
            heap::get_user_info(h, 0, p, &mut uv, &mut uf),
            (true, STATUS_SUCCESS)
        );
        assert_eq!((uv, uf), (0xdead_beef, 0x400), "size {n}");
        assert_eq!(
            heap::set_user_flags(h, 0, p, 0x100, 0),
            (false, STATUS_INVALID_PARAMETER)
        );
        fill(p, n, 7);
        // realloc keeps the value, in place and moving
        let q = realloc(h, HEAP_ADD_USER_INFO, p, n + 1).unwrap();
        assert!(check(q, n, 7));
        assert_eq!(
            heap::get_user_info(h, 0, q, &mut uv, &mut uf),
            (true, STATUS_SUCCESS)
        );
        assert_eq!(uv, 0xdead_beef, "realloc {n}");
        let q2 = realloc(h, HEAP_ADD_USER_INFO, q, n + 40000).unwrap();
        assert_eq!(
            heap::get_user_info(h, 0, q2, &mut uv, &mut uf),
            (true, STATUS_SUCCESS)
        );
        assert_eq!(uv, 0xdead_beef, "moving realloc {n}");
        assert!(heap::validate(h, 0, q2));
        heap::free(h, 0, q2);
    }
    // without user info: flags-only blocks keep flags, values cannot be set
    let p = a(h, 0x800, 10);
    let (mut uv, mut uf) = (0x1234usize, 0u32);
    assert_eq!(
        heap::get_user_info(h, 0, p, &mut uv, &mut uf),
        (true, STATUS_SUCCESS)
    );
    assert_eq!((uv, uf), (0x1234, 0x800));
    assert!(!heap::set_user_value(h, 0, p, 1));
    assert_eq!(
        heap::set_user_flags(h, 0, p, 0, 0x200),
        (false, STATUS_SUCCESS)
    );
    let q = a(h, 0, 10);
    assert_eq!(
        heap::get_user_info(h, 0, q, &mut uv, &mut uf),
        (true, STATUS_SUCCESS)
    );
    assert_eq!(uf, 0);
    let x = 0u8;
    assert_eq!(
        heap::get_user_info(h, 0, &x, &mut uv, &mut uf),
        (false, STATUS_INVALID_PARAMETER)
    );
    assert_eq!(uv, 0);
    heap::destroy(h);
}

fn entry() -> Entry {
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

fn walk_all(h: *mut u8) -> Vec<(usize, usize, u16, u8)> {
    let mut e = entry();
    let mut out = vec![];
    loop {
        match walk_(h, &mut e) {
            STATUS_SUCCESS => out.push((e.data as usize, e.size, e.flags, e.region_index)),
            STATUS_NO_MORE_ENTRIES => return out,
            s => panic!("walk: {s:#x}"),
        }
        assert!(out.len() < 1_000_000);
    }
}

#[test]
fn walk_lists_every_block_once() {
    let h = new_heap(0, 0, 0);
    let mut live = vec![];
    for (i, &n) in SIZES.iter().enumerate() {
        let p = a(h, 0, n);
        live.push((p as usize, n));
        if i % 3 == 0 {
            let t = a(h, 0, n);
            heap::free(h, 0, t);
        }
    }
    let entries = walk_all(h);
    assert_eq!(entries[0].2, walk::ENTRY_REGION);
    for &(p, n) in &live {
        let hits: Vec<_> = entries.iter().filter(|e| e.0 == p).collect();
        assert_eq!(hits.len(), 1, "block {p:#x} size {n}");
        assert_eq!(hits[0].1, n);
        assert_ne!(hits[0].2 & walk::ENTRY_BUSY, 0);
        if n >= 0x100000 {
            assert_eq!(hits[0].3, 64);
        }
    }
    let busy = entries
        .iter()
        .filter(|e| e.2 & walk::ENTRY_BUSY != 0)
        .count();
    assert_eq!(busy, live.len());
    // Compare (addr, flags): a fully committed subheap's 0-byte ENTRY_UNCOMMITTED at reserved_end
    // can share an address with the immediately following adjacent subheap's ENTRY_REGION.
    let mut sorted: Vec<_> = entries
        .iter()
        .filter(|e| e.3 != 64)
        .map(|e| (e.0, e.2))
        .collect();
    let n = sorted.len();
    sorted.dedup();
    assert_eq!(sorted.len(), n, "no entry twice");
    // bad entries
    let mut e = entry();
    e.data = 0x1000 as *mut u8;
    assert_eq!(walk_(h, &mut e), STATUS_INVALID_PARAMETER);
    assert_eq!(walk_(h, null_mut()), STATUS_INVALID_PARAMETER);
    heap::destroy(h);
}

#[test]
fn fixed_heaps_stay_within_their_size() {
    let h = new_heap(0, 0x10000, 0x40000);
    let mut got = 0;
    let mut v = vec![];
    while let Ok(p) = heap::alloc(h, 0, 1000) {
        v.push(p);
        got += 1000;
        assert!(got < 0x40000);
    }
    assert!(got > 0x40000 / 2, "{got:#x}");
    assert_eq!(
        heap::alloc(h, 0, 2 << 20),
        Err(STATUS_NO_MEMORY),
        "no large blocks in a fixed heap"
    );
    for p in v {
        heap::free(h, 0, p);
    }
    assert!(heap::alloc(h, 0, 0x20000).is_ok());
    assert_eq!(walk::check(h), Ok(()));
    heap::destroy(h);
}

#[test]
fn no_serialize_heaps_work_and_refuse_lfh() {
    let h = new_heap(HEAP_NO_SERIALIZE, 0, 0);
    let p = a(h, 0, 100);
    assert_eq!(sz(h, p), 100);
    assert!(heap::lock(h) && heap::unlock(h));
    let v: u32 = HEAP_LFH;
    assert_eq!(
        set_info(h, 0, &v as *const u32 as *const u8, 4),
        STATUS_INVALID_PARAMETER
    );
    heap::free(h, 0, p);
    heap::destroy(h);
}

#[test]
fn compatibility_information() {
    let h = new_heap(0, 0, 0);
    let mut v = 0xffu32;
    let mut out = 0usize;
    assert_eq!(
        query_info(h, 0, &mut v as *mut u32 as *mut u8, 4, &mut out),
        STATUS_SUCCESS
    );
    assert_eq!((v, out), (HEAP_STD, 4));
    assert_eq!(
        query_info(h, 0, &mut v as *mut u32 as *mut u8, 3, &mut out),
        STATUS_BUFFER_TOO_SMALL
    );
    assert_eq!(
        query_info(h, 5, &mut v as *mut u32 as *mut u8, 4, &mut out),
        STATUS_INVALID_INFO_CLASS
    );
    let one = 1u32;
    assert_eq!(
        set_info(h, 0, &one as *const u32 as *const u8, 4),
        STATUS_UNSUCCESSFUL
    );
    let lfh = HEAP_LFH;
    assert_eq!(
        set_info(h, 0, &lfh as *const u32 as *const u8, 4),
        STATUS_SUCCESS
    );
    assert_eq!(
        set_info(h, 0, &lfh as *const u32 as *const u8, 4),
        STATUS_UNSUCCESSFUL
    );
    assert_eq!(
        query_info(h, 0, &mut v as *mut u32 as *mut u8, 4, &mut out),
        STATUS_SUCCESS
    );
    assert_eq!(v, HEAP_LFH);
    assert_eq!(set_info(h, 1, std::ptr::null(), 0), STATUS_SUCCESS);
    heap::destroy(h);
}

#[test]
fn windows_header_fields() {
    let h = new_heap(HEAP_NO_SERIALIZE, 0, 0);
    // SAFETY: our heap header.
    let w = unsafe { &(*(h as *const heap::Heap)).win };
    assert_eq!(w.ffeeffee, 0xffee_ffee);
    assert_eq!(w.flags, HEAP_NO_SERIALIZE | HEAP_GROWABLE | HEAP_PRIVATE);
    assert_eq!(w.force_flags, HEAP_NO_SERIALIZE);
    heap::destroy(h);
}

#[test]
fn process_heaps_lists_live_heaps() {
    let process = common::init();
    let h = new_heap(0, 0, 0);
    let mut buf = vec![null_mut(); 4096];
    let n = heap::process_heaps(&mut buf);
    assert!(n >= 2);
    assert_eq!(buf[0], process);
    assert!(buf[..n].contains(&h));
    // other tests create and destroy heaps concurrently: only a lower bound is stable
    assert!(heap::process_heaps(&mut []) >= 2);
    heap::destroy(h);
    let n = heap::process_heaps(&mut buf);
    // listed again only when a concurrent test's new heap landed at the same address
    assert!(!buf[..n].contains(&h) || heap::is_ours(h));
}

#[test]
fn lock_is_recursive() {
    let h = new_heap(0, 0, 0);
    assert!(heap::lock(h));
    assert!(heap::lock(h));
    let p = a(h, 0, 50_000);
    assert!(heap::unlock(h));
    assert!(heap::unlock(h));
    heap::free(h, 0, p);
    heap::destroy(h);
}

#[test]
fn compact_decommits_and_keeps_working() {
    let h = new_heap(0, 0, 0);
    let v: Vec<_> = (0..200).map(|_| a(h, 0, 30000)).collect();
    for p in v {
        heap::free(h, 0, p);
    }
    assert!(heap::compact(h, 0) >= 30000);
    let p = a(h, 0, 30000);
    fill(p, 30000, 1);
    assert!(check(p, 30000, 1));
    assert_eq!(walk::check(h), Ok(()));
    heap::destroy(h);
}

#[test]
fn many_heaps_come_and_go() {
    common::init();
    for round in 0..3 {
        let hs: Vec<_> = (0..300).map(|_| new_heap(0, 0, 0)).collect();
        for (i, &h) in hs.iter().enumerate() {
            let p = a(h, 0, 64 + i);
            fill(p, 64 + i, round);
        }
        for h in hs {
            assert!(heap::destroy(h).is_null());
        }
    }
}

#[test]
fn caches_never_hand_out_a_destroyed_heaps_blocks() {
    common::init();
    for _ in 0..50 {
        let h = new_heap(0, 0, 0) as usize;
        let t = std::thread::spawn(move || {
            let h = h as *mut u8;
            let ps: Vec<_> = (0..50).map(|_| a(h, 0, 24)).collect();
            for p in ps {
                heap::free(h, 0, p);
            }
        });
        t.join().unwrap();
        // the same thread caches blocks of h, h dies, a new heap may land at the same address
        let ps: Vec<_> = (0..20).map(|_| a(h as *mut u8, 0, 24)).collect();
        for p in &ps {
            heap::free(h as *mut u8, 0, *p);
        }
        assert!(heap::destroy(h as *mut u8).is_null());
        let h2 = new_heap(0, 0, 0);
        for _ in 0..40 {
            let p = a(h2, 0, 24);
            assert!(heap::validate(h2, 0, p));
            // a dead heap's old address may lie in h2's own reservation now (released memory is
            // reused): validate says h2 owns p, so only a block below h2's base is suspect
            assert!(
                !ps.contains(&p) || h2 as usize == h || p as usize > h2 as usize,
                "a block of a dead heap: h {h:#x} h2 {:#x} p {:#x}",
                h2 as usize,
                p as usize
            );
            heap::free(h2, 0, p);
        }
        heap::destroy(h2);
    }
}

#[allow(dead_code, reason = "a subset per test file")]
fn realloc(h: *mut u8, f: u32, p: *mut u8, n: usize) -> Result<*mut u8, u32> {
    // SAFETY: the tests own their blocks.
    unsafe { vmmate_heap::heap::realloc(h, f, p, n) }
}

#[allow(dead_code, reason = "a subset per test file")]
fn query_info(h: *mut u8, c: u32, info: *mut u8, n: usize, out: *mut usize) -> u32 {
    // SAFETY: test buffers.
    unsafe { vmmate_heap::heap::query_info(h, c, info, n, out) }
}

#[allow(dead_code, reason = "a subset per test file")]
fn set_info(h: *mut u8, c: u32, info: *const u8, n: usize) -> u32 {
    // SAFETY: test buffers.
    unsafe { vmmate_heap::heap::set_info(h, c, info, n) }
}

#[allow(dead_code, reason = "a subset per test file")]
fn walk_(h: *mut u8, e: *mut vmmate_heap::walk::Entry) -> u32 {
    // SAFETY: a test entry.
    unsafe { vmmate_heap::walk::walk(h, e) }
}

#[test]
fn create_refuses_overflowing_sizes() {
    common::init();
    assert!(heap::create(0, null_mut(), 0, usize::MAX - 10, 0).is_null());
    assert!(heap::create(HEAP_GROWABLE, null_mut(), 0, usize::MAX, 0).is_null());
    // a caller-supplied base whose size runs past the end of the address space
    let base = (usize::MAX / 2 + 1) as *mut u8;
    assert!(heap::create(0, base, usize::MAX - 0x100, 0, 0).is_null());
    assert!(heap::create(0, base, usize::MAX / 2 + 0x10000, 0, 0).is_null());
}

#[test]
fn more_heaps_than_cache_ways_evict_and_keep_their_blocks() {
    std::thread::spawn(|| {
        let hs: Vec<_> = (0..7).map(|_| new_heap(0, 0, 0)).collect();
        let mut live: Vec<(usize, *mut u8, usize, u8)> = Vec::new();
        for round in 0..40usize {
            for (k, &h) in hs.iter().enumerate() {
                for j in 0..24 {
                    let n = 8 + (round * 7 + j * 13 + k) % 500;
                    let p = a(h, 0, n);
                    let seed = (round + j + k) as u8;
                    fill(p, n, seed);
                    live.push((k, p, n, seed));
                }
            }
            // free every other block, across heaps, so each way flushes and refills
            let mut keep = Vec::new();
            for (i, b) in live.drain(..).enumerate() {
                if i % 2 == 0 {
                    assert!(check(b.1, b.2, b.3), "block content");
                    assert_eq!(heap::free(hs[b.0], 0, b.1), STATUS_SUCCESS);
                } else {
                    keep.push(b);
                }
            }
            live = keep;
        }
        for b in live.drain(..) {
            assert!(check(b.1, b.2, b.3));
            assert_eq!(heap::free(hs[b.0], 0, b.1), STATUS_SUCCESS);
        }
        for &h in &hs {
            assert_eq!(walk::check(h), Ok(()));
        }
        for &h in &hs {
            assert!(heap::destroy(h).is_null());
        }
    })
    .join()
    .unwrap();
}

#[test]
fn compact_from_another_thread_flushes_caches_safely() {
    let h = new_heap(0, 0, 0) as usize;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let workers: Vec<_> = (0..3)
        .map(|t| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let h = h as *mut u8;
                let mut live = Vec::new();
                let mut i = 0usize;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) || i < 20_000 {
                    let n = 8 + (i * 31 + t) % 700;
                    let p = a(h, 0, n);
                    fill(p, n, i as u8);
                    live.push((p, n, i as u8));
                    if live.len() > 300 {
                        let (p, n, s) = live.swap_remove(i % live.len());
                        assert!(check(p, n, s));
                        heap::free(h, 0, p);
                    }
                    i += 1;
                }
                for (p, n, s) in live {
                    assert!(check(p, n, s));
                    heap::free(h, 0, p);
                }
            })
        })
        .collect();
    for _ in 0..200 {
        heap::compact(h as *mut u8, 0);
        std::thread::yield_now();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    for w in workers {
        w.join().unwrap();
    }
    assert_eq!(walk::check(h as *mut u8), Ok(()));
    heap::destroy(h as *mut u8);
}

#[test]
fn freed_runs_decommit_and_come_back_writable() {
    // one 16 MiB segment, so the frees below pass its retained free commit
    let h = new_heap(0, 16 << 20, 0);
    let n = 200 << 10;
    for round in 0..4u8 {
        // 8 MiB freed at once: past the segment's retained free commit, so frees decommit
        let ps: Vec<_> = (0..40).map(|_| a(h, 0, n)).collect();
        for &p in &ps {
            fill(p, n, round);
        }
        for &p in &ps {
            assert!(check(p, n, round));
            heap::free(h, 0, p);
        }
    }
    // grow in place into a neighbour whose pages a free gave back
    let x = a(h, 0, 64 << 10);
    let y = a(h, 0, 256 << 10);
    // Subheap blocks carry an 8-byte header rounded to 16 bytes (ALIGN), so y sits +0x10 past x + 64 KiB.
    assert_eq!(
        y as usize,
        x as usize + (64 << 10) + 16,
        "first fit puts y right after x's subheap block"
    );
    let filler: Vec<_> = (0..40).map(|_| a(h, 0, n)).collect();
    for &p in &filler {
        heap::free(h, 0, p);
    }
    heap::free(h, 0, y);
    let g = realloc(h, HEAP_REALLOC_IN_PLACE_ONLY, x, 300 << 10).expect("in place");
    assert_eq!(g, x);
    fill(g, 300 << 10, 7);
    assert!(check(g, 300 << 10, 7));
    heap::free(h, 0, x);
    // small slabs too: many classes emptied at once
    let small: Vec<_> = (0..64)
        .flat_map(|c| (0..200).map(move |j| (c, j)))
        .map(|(c, _)| a(h, 0, 16 + c * 200))
        .collect();
    for &p in &small {
        heap::free(h, 0, p);
    }
    let again: Vec<_> = (0..64).map(|c| a(h, 0, 16 + c * 200)).collect();
    for (c, &p) in again.iter().enumerate() {
        fill(p, 16 + c * 200, 3);
        heap::free(h, 0, p);
    }
    assert_eq!(walk::check(h), Ok(()));
    heap::destroy(h);
}

#[test]
fn eviction_flushes_the_least_recently_used_way() {
    std::thread::spawn(|| {
        let hs: Vec<_> = (0..5).map(|_| new_heap(0, 0, 0)).collect();
        // Warm class 64 past the 0x11 LFH threshold on each heap so allocations use tcache ways.
        for &h in &hs {
            let warm: Vec<_> = (0..18).map(|_| a(h, 0, 64)).collect();
            for p in warm {
                assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
            }
        }
        let touch = |h: *mut u8| {
            let p = a(h, 0, 64);
            assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
        };
        for k in [0, 1, 2, 3, 0, 1, 4] {
            touch(hs[k]);
        }
        let (ways, _) = tcache::probe();
        let mut held: Vec<_> = ways
            .iter()
            .map(|&w| hs.iter().position(|&h| h == w))
            .collect();
        held.sort();
        assert_eq!(
            held,
            [Some(0), Some(1), Some(3), Some(4)],
            "C (2) was used longest ago"
        );
        for &h in &hs {
            assert!(heap::destroy(h).is_null());
        }
    })
    .join()
    .unwrap();
}

#[test]
fn evicted_ways_give_their_big_bytes_back_to_the_budget() {
    std::thread::spawn(|| {
        let hs: Vec<_> = (0..8).map(|_| new_heap(0, 0, 0)).collect();
        for _ in 0..4 {
            for &h in &hs {
                let v: Vec<_> = (0..8).map(|_| a(h, 0, 3000)).collect();
                for p in v {
                    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
                }
            }
        }
        for &h in &hs {
            heap::compact(h, 0);
        }
        assert_eq!(
            tcache::probe().1,
            0,
            "BIG bytes left after every way was emptied"
        );
        for &h in &hs {
            assert!(heap::destroy(h).is_null());
        }
    })
    .join()
    .unwrap();
}

#[test]
fn cross_thread_frees_validate_and_reuse() {
    let h = new_heap(0, 0, 0) as usize;
    let sizes = [16usize, 64, 1000, 20_000, 300_000];
    let blocks: Vec<(usize, usize)> = std::thread::spawn(move || {
        let h = h as *mut u8;
        sizes
            .iter()
            .cycle()
            .take(200)
            .enumerate()
            .map(|(i, &n)| {
                let p = a(h, 0, n);
                fill(p, n, i as u8);
                (p as usize, n)
            })
            .collect()
    })
    .join()
    .unwrap();
    let hp = h as *mut u8;
    for (i, &(p, n)) in blocks.iter().enumerate() {
        let p = p as *mut u8;
        assert_eq!(sz(hp, p), n);
        assert!(check(p, n, i as u8), "data of {n} on the freeing thread");
        assert!(heap::validate(hp, 0, p));
        assert_eq!(heap::free(hp, 0, p), STATUS_SUCCESS);
        assert!(!heap::validate(hp, 0, p));
        assert_eq!(heap::free(hp, 0, p), STATUS_INVALID_PARAMETER);
    }
    assert!(heap::validate(hp, 0, std::ptr::null()));
    assert_eq!(walk::check(hp), Ok(()));
    let again: Vec<_> = sizes.iter().map(|&n| (a(hp, 0, n), n)).collect();
    for (i, &(p, n)) in again.iter().enumerate() {
        fill(p, n, i as u8);
        let q = realloc(hp, 0, p, n * 2).expect("realloc after a cross-thread free");
        assert_eq!(sz(hp, q), n * 2);
        assert!(check(q, n, i as u8));
        assert_eq!(heap::free(hp, 0, q), STATUS_SUCCESS);
    }
    assert_eq!(walk::check(hp), Ok(()));
    assert!(heap::destroy(hp).is_null());
}

// C1 (ntdll/tests/rtl.c:3616-3645): verify WinPrefix::flags sits at the exact Windows _HEAP.Flags
// offset that vmh_RtlDestroyHeap inspects when BeingDebugged is set (0x70 on 64-bit, 0x40 on
// 32-bit), and that an invalid rtl.c-shaped fake heap is rejected by is_ours/destroy while the
// real process heap is recognized as ours (so it never triggers the invalid-heap breakpoint).
#[test]
fn destroy_invalid_heap_prefix_offset_and_ownership() {
    let process = common::init();
    let expected_off = if size_of::<usize>() == 8 { 0x70 } else { 0x40 };
    assert_eq!(
        core::mem::offset_of!(heap::Heap, win) + core::mem::offset_of!(heap::WinPrefix, flags),
        expected_off
    );
    // Fake _HEAP buffer matching dlls/ntdll/tests/rtl.c:3616-3632 with HEAP_VALIDATE_PARAMS set.
    #[repr(C, align(128))]
    struct FakeHeap([u8; 256]);
    let mut fake = FakeHeap([0u8; 256]);
    fake.0[expected_off..expected_off + 4].copy_from_slice(&HEAP_VALIDATE_PARAMS.to_ne_bytes());
    let fake_ptr = fake.0.as_mut_ptr();
    assert!(!heap::is_ours(fake_ptr));
    assert_eq!(heap::destroy(fake_ptr), fake_ptr);
    // Real process heap is ours and cannot be destroyed (must not hit the invalid-heap path).
    assert!(heap::is_ours(process));
    assert_eq!(heap::destroy(process), process);
}

// C2 (kernel32/tests/heap.c:1368, 1685-1875, 2420-2547; Wine dlls/ntdll/heap.c:2196-2210):
// once a serialized growable non-debug heap is in LFH mode (compat == HEAP_LFH), small-block
// in-place realloc must fail when new_size >= old_size or when the ALIGN-rounded size changes
// (including shrinking to 0), forcing GlobalReAlloc/LocalReAlloc with GMEM_MOVEABLE to relocate
// and without GMEM_MOVEABLE (HEAP_REALLOC_IN_PLACE_ONLY) to fail with STATUS_NO_MEMORY.
#[test]
fn lfh_small_realloc_matches_wine_semantics() {
    let h = new_heap(0, 0, 0);
    // Process/fresh heap starts HEAP_STD until > 0x10 blocks of one class or HeapSetInformation.
    let mut compat = 0xffu32;
    let mut out = 0usize;
    assert_eq!(
        query_info(h, 0, &mut compat as *mut u32 as *mut u8, 4, &mut out),
        STATUS_SUCCESS
    );
    assert_eq!(compat, HEAP_STD);

    // Warm up LFH just as kernel32/tests/heap.c:1368 does (0x12 allocs of small_size = 12).
    let flags = HEAP_ADD_USER_INFO | 0x200;
    let small_size = 12usize;
    let warm: Vec<_> = (0..0x12).map(|_| a(h, flags, small_size)).collect();
    for p in warm {
        assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);
    }
    assert_eq!(
        query_info(h, 0, &mut compat as *mut u32 as *mut u8, 4, &mut out),
        STATUS_SUCCESS
    );
    assert_eq!(compat, HEAP_LFH);

    // heap.c:1693-1695, 2428-2430: same-size in-place realloc on LFH must fail with STATUS_NO_MEMORY.
    let p = a(h, flags, small_size);
    fill(p, small_size, 0x33);
    assert!(heap::set_user_value(h, 0, p, 0x1234_5678));
    assert_eq!(
        realloc(h, flags | HEAP_REALLOC_IN_PLACE_ONLY, p, small_size),
        Err(STATUS_NO_MEMORY)
    );
    assert_eq!(sz(h, p), small_size);
    assert!(check(p, small_size, 0x33));

    // heap.c:1851-1856, 1871, 2534-2537, 2543: shrink to 0 in-place must fail and keep old size.
    assert_eq!(
        realloc(h, flags | HEAP_REALLOC_IN_PLACE_ONLY, p, 0),
        Err(STATUS_NO_MEMORY)
    );
    assert_eq!(sz(h, p), small_size);

    // Wine heap_resize_block_lfh (heap.c:1797-1798, 2503-2504): shrink within same ALIGN bucket
    // (12 -> 10, both round to 16 on 64-bit) still succeeds in place.
    assert_eq!(realloc(h, flags | HEAP_REALLOC_IN_PLACE_ONLY, p, 10), Ok(p));
    assert_eq!(sz(h, p), 10);
    assert!(check(p, 10, 0x33));
    assert_eq!(heap::free(h, 0, p), STATUS_SUCCESS);

    // heap.c:1706-1710, 2441-2445: growing by 1 byte without IN_PLACE_ONLY (GMEM_MOVEABLE) must
    // relocate to a new pointer and preserve data + user value.
    let p2 = a(h, flags, small_size);
    fill(p2, small_size, 0x77);
    assert!(heap::set_user_value(h, 0, p2, 0xabcd_ef01));
    let q = realloc(h, flags, p2, small_size + 1).expect("moving realloc");
    assert_ne!(q, p2, "LFH grow must relocate (heap.c:1710, 2445)");
    assert_eq!(sz(h, q), small_size + 1);
    assert!(check(q, small_size, 0x77));
    let (mut uv, mut uf) = (0usize, 0u32);
    assert_eq!(
        heap::get_user_info(h, 0, q, &mut uv, &mut uf),
        (true, STATUS_SUCCESS)
    );
    assert_eq!(uv, 0xabcd_ef01);

    // heap.c:1851-1857, 2534-2538: shrinking to 0 without IN_PLACE_ONLY (GMEM_MOVEABLE) must relocate.
    let q2 = realloc(h, flags, q, 0).expect("moving shrink to 0");
    assert_ne!(
        q2, q,
        "LFH shrink across ALIGN boundary must relocate (heap.c:1857, 2538)"
    );
    assert_eq!(sz(h, q2), 0);
    assert_eq!(heap::free(h, 0, q2), STATUS_SUCCESS);

    // heap.c:1759-1887: non-LFH medium block (0x20000) on the same LFH heap still resizes in place.
    let nolfh_size = 0x20000usize;
    let m = a(h, flags, nolfh_size);
    assert_eq!(
        realloc(h, flags | HEAP_REALLOC_IN_PLACE_ONLY, m, nolfh_size + 512),
        Ok(m)
    );
    assert_eq!(realloc(h, flags | HEAP_REALLOC_IN_PLACE_ONLY, m, 10), Ok(m));
    assert_eq!(realloc(h, flags | HEAP_REALLOC_IN_PLACE_ONLY, m, 0), Ok(m));
    assert_eq!(heap::free(h, 0, m), STATUS_SUCCESS);

    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}

// C3 (kernel32/tests/heap.c:607-726, lines 686 and 721): RtlWalkHeap must list large blocks
// (region_index == 64) in FIFO allocation order so adding a second large block preserves the
// prefix entries and appends the new block after the earlier ones.
#[test]
fn walk_lists_large_blocks_in_fifo_order() {
    let h = new_heap(0, 0, 0);
    let large_size = 5 * 0x40000; // matches 5 * alloc_size on 64-bit (heap.c:607, 667)

    let p1 = a(h, HEAP_ZERO_MEMORY, large_size);
    let before = walk_all(h);
    let large_before: Vec<_> = before
        .iter()
        .copied()
        .filter(|e| e.3 == 64)
        .map(|e| e.0)
        .collect();
    assert_eq!(large_before, vec![p1 as usize]);

    let p2 = a(h, HEAP_ZERO_MEMORY, large_size);
    let after = walk_all(h);
    // heap.c:686: earlier walk entries (including p1) are unchanged in order.
    assert_eq!(&after[..before.len()], &before[..]);
    let large_after: Vec<_> = after
        .iter()
        .copied()
        .filter(|e| e.3 == 64)
        .map(|e| e.0)
        .collect();
    // heap.c:721: p2 follows p1.
    assert_eq!(large_after, vec![p1 as usize, p2 as usize]);

    let p3 = a(h, HEAP_ZERO_MEMORY, large_size);
    let large_3: Vec<_> = walk_all(h)
        .into_iter()
        .filter(|e| e.3 == 64)
        .map(|e| e.0)
        .collect();
    assert_eq!(large_3, vec![p1 as usize, p2 as usize, p3 as usize]);

    // Unlinking the middle block keeps the remaining blocks in FIFO order, and a new block appends.
    assert_eq!(heap::free(h, 0, p2), STATUS_SUCCESS);
    let p4 = a(h, HEAP_ZERO_MEMORY, large_size);
    let large_final: Vec<_> = walk_all(h)
        .into_iter()
        .filter(|e| e.3 == 64)
        .map(|e| e.0)
        .collect();
    assert_eq!(large_final, vec![p1 as usize, p3 as usize, p4 as usize]);

    assert_eq!(heap::free(h, 0, p4), STATUS_SUCCESS);
    assert_eq!(heap::free(h, 0, p3), STATUS_SUCCESS);
    assert_eq!(heap::free(h, 0, p1), STATUS_SUCCESS);
    assert_eq!(walk::check(h), Ok(()));
    assert!(heap::destroy(h).is_null());
}
