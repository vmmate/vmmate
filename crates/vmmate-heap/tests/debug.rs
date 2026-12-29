// Debug heaps (NT global flags): tail checks, free fills, used fills, validation.

mod common;

use vmmate_heap::heap;
use vmmate_heap::walk;
use vmmate_heap::*;

fn dbg_heap() -> *mut u8 {
    common::init();
    let h = heap::create(
        0,
        std::ptr::null_mut(),
        0,
        0,
        FLG_HEAP_ENABLE_TAIL_CHECK | FLG_HEAP_ENABLE_FREE_CHECK,
    );
    assert!(!h.is_null());
    h
}

#[test]
fn global_flags_set_heap_flags() {
    let h = dbg_heap();
    // SAFETY: our heap header.
    let w = unsafe { &(*(h as *const heap::Heap)).win };
    assert_eq!(
        w.flags & (HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED),
        HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED
    );
    assert_eq!(
        w.force_flags & (HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED),
        HEAP_TAIL_CHECKING_ENABLED | HEAP_FREE_CHECKING_ENABLED
    );
    // flags passed by the caller are not honoured (only the global flags enable checking)
    let h2 = heap::create(HEAP_TAIL_CHECKING_ENABLED, std::ptr::null_mut(), 0, 0, 0);
    // SAFETY: our heap header.
    let flags2 = unsafe { (*(h2 as *const heap::Heap)).win.flags };
    assert_eq!(flags2 & HEAP_TAIL_CHECKING_ENABLED, 0);
    heap::destroy(h);
    heap::destroy(h2);
}

const TAIL: usize = 2 * size_of::<usize>();

#[test]
fn tails_and_fills() {
    let h = dbg_heap();
    // large blocks: fresh zeroed pages, no used fill and no tail pattern (Wine's
    // heap_allocate_large; kernel32 heap test test_heap_checks)
    let n = 0x200000;
    let p = heap::alloc(h, 0, n).unwrap();
    // SAFETY: n bytes, and the rest of the block's reservation, belong to the block.
    assert!((0..n + TAIL).all(|i| unsafe { *p.add(i) } == 0));
    assert!(heap::validate(h, 0, p));
    heap::free(h, 0, p);
    for &n in &[1usize, 13, 100, 5000, 16000, 30000] {
        let p = heap::alloc(h, 0, n).unwrap();
        // SAFETY: n bytes plus the tail (BLOCK_ALIGN: 16 on 64-bit, 8 on 32-bit) belong to the block.
        unsafe {
            assert!((0..TAIL).all(|i| *p.add(n + i) == 0xab), "tail of {n}");
            if n >= 8 {
                assert_eq!((p as *const u32).read(), 0xbaad_f00d, "used fill of {n}");
            }
        }
        assert!(heap::validate(h, 0, p));
        // SAFETY: corrupt one tail byte.
        unsafe { *p.add(n) = 0 };
        assert!(!heap::validate(h, 0, p), "tail damage at {n}");
        assert!(!heap::validate(h, 0, std::ptr::null()));
        // SAFETY: repair it.
        unsafe { *p.add(n) = 0xab };
        assert_eq!(walk::check(h), Ok(()));
        let z = heap::alloc(h, HEAP_ZERO_MEMORY, n).unwrap();
        // SAFETY: n bytes.
        assert!((0..n).all(|i| unsafe { *z.add(i) } == 0));
        heap::free(h, 0, z);
        heap::free(h, 0, p);
        if n <= 16384 {
            // SAFETY: in a Subheap free block, intrusive prev/next links occupy `p..p + 2*PTR`
            // and the 0xfeeefeee free fill begins immediately after them (Wine heap.c:872).
            let fill = unsafe { (p.add(2 * size_of::<usize>()) as *const u32).read() };
            assert_eq!(fill, 0xfeee_feee, "free fill of {n}");
        }
        assert_eq!(walk::check(h), Ok(()));
    }
    // a write after free into the filled region is caught by the whole-heap check
    let p = heap::alloc(h, 0, 40).unwrap();
    heap::free(h, 0, p);
    let uaf = 2 * size_of::<usize>() + 3;
    // SAFETY: use after free on purpose (the memory stays mapped).
    unsafe { *p.add(uaf) = 1 };
    assert!(!heap::validate(h, 0, std::ptr::null()));
    // SAFETY: restore.
    unsafe { *p.add(uaf) = 0xfe };
    assert_eq!(walk::check(h), Ok(()));
    heap::destroy(h);
}

#[test]
fn realloc_keeps_tails() {
    let h = dbg_heap();
    let mut p = heap::alloc(h, 0, 10).unwrap();
    for n in [20usize, 200, 3, 20000, 18000, 70000, 50] {
        p = realloc(h, 0, p, n).unwrap();
        assert!(heap::validate(h, 0, p), "after realloc to {n}");
    }
    assert_eq!(walk::check(h), Ok(()));
    heap::destroy(h);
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
